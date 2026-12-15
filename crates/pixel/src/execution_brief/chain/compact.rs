// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Optional final projection after probes. Preserve complete location lines,
//! never suggest that a shortened answer still proves a claim.

use super::{BRIEF_BYTES, BRIEF_TAG, SKILL_LINE};

const NOTICE: &str = "Partial pointers. Verify the cited files before answering.";

fn push(out: &mut String, line: &str) -> bool {
    if out.len() + 1 + line.len() + 1 + SKILL_LINE.len() > BRIEF_BYTES {
        return false;
    }
    out.push('\n');
    out.push_str(line);
    true
}

fn location(header: &str) -> Option<&str> {
    let place = header.strip_prefix("### ")?.split(" — ").next()?;
    let (path, range) = place.rsplit_once(':')?;
    let (start, end) = range.split_once('-').unwrap_or((range, range));
    let first = start.parse::<u64>().ok()?;
    (!path.is_empty() && first > 0 && end.parse::<u64>().ok()? >= first).then_some(path)
}

/// Keep the target and the usage label. A transitive call needs its
/// "reaches" qualifier or the pointer would suggest a direct call.
fn short_usage(head: &str) -> &str {
    if let Some((_, label)) = head.split_once(" — ")
        && let Some((_, caller)) = label.split_once(" usage in ")
        && !caller.contains(" (reaches ")
    {
        return &head[..head.len() - caller.len() - " in ".len()];
    }
    head
}

/// Reserve every pointer the full labels would have kept. Spend savings
/// from shortening direct usages only if another complete header fits.
fn push_locations(out: &mut String, headers: &[String]) {
    let start = out.len();
    let mut kept: Vec<_> = headers.iter().map(|head| push(out, head)).collect();
    if kept.iter().all(|&shown| shown) {
        return;
    }
    let mut room = BRIEF_BYTES - out.len() - 1 - SKILL_LINE.len();
    for (head, &shown) in headers.iter().zip(&kept) {
        if shown {
            room += head.len() - short_usage(head).len();
        }
    }
    let mut recovered = false;
    for (head, shown) in headers.iter().zip(&mut kept) {
        if !*shown && short_usage(head).len() < room {
            room -= short_usage(head).len() + 1;
            *shown = true;
            recovered = true;
        }
    }
    if recovered {
        out.truncate(start);
        for (head, shown) in headers.iter().zip(kept) {
            if shown {
                push(out, short_usage(head));
            }
        }
    }
}

/// First non-comment numbered source line within a definition block.
fn signature(block: &str) -> Option<&str> {
    block.lines().skip(1).find(|line| {
        let Some((number, code)) = line.split_once('|') else {
            return false;
        };
        let code = code.trim();
        number.parse::<u64>().is_ok()
            && !code.is_empty()
            && !code.starts_with("//")
            && !code.starts_with('#')
    })
}

/// A history row starts with a short object ID and ISO date. Preserve
/// only those fields, never subjects, patch text or historical line numbers
/// that could be mistaken for locations in the current checkout.
fn history_pointer(line: &str) -> Option<String> {
    let (sha, rest) = line.split_once(' ')?;
    let date = rest.split(' ').next()?;
    if !(7..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let dated = date.len() == 10
        && date.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        });
    dated.then(|| format!("commit {sha} {date}"))
}

pub(super) fn project(
    text: &str,
    stale: Option<&str>,
    known: &[String],
) -> (Option<String>, Vec<String>) {
    let mut out = BRIEF_TAG.to_owned();
    if let Some(line) = stale {
        push(&mut out, line);
    }
    push(&mut out, NOTICE);
    let initial = out.len();
    let mut paths = Vec::new();
    let mut headers = Vec::new();
    for block in text.split("\n### ").skip(1) {
        let Some(line) = block.lines().next() else {
            continue;
        };
        let head = format!("### {line}");
        if location(&head).is_none() {
            continue;
        }
        // Give definitions and their signatures first claim on the budget.
        if head.contains(" definition ") {
            if push(&mut out, &head)
                && let Some(line) = signature(block)
            {
                push(&mut out, line);
            }
        } else {
            headers.push(head);
        }
    }
    push_locations(&mut out, &headers);
    for path in out.lines().filter_map(location) {
        // Never introduce arbitrary plugin text into the feedback path journal.
        if known.iter().any(|p| p == path) && !paths.iter().any(|p| p == path) {
            paths.push(path.to_owned());
        }
    }
    if out.len() == initial {
        // Packets and some probes have no region headers. Keep whole evidence
        // lines, excluding the packet's directives and completeness claims.
        for line in text.lines().skip(1) {
            if ["defined: ", "files: ", "read: ", "callers: ", "tests: "]
                .iter()
                .any(|prefix| line.starts_with(prefix))
            {
                push(&mut out, line);
            }
        }
        for path in known {
            if text.contains(path) && (out.contains(path) || push(&mut out, path)) {
                paths.push(path.clone());
            }
        }
    }
    if out.len() == initial {
        for block in text.split("\n### ").skip(1) {
            if block.starts_with("history — commits matching ") {
                for pointer in block.lines().skip(1).filter_map(history_pointer) {
                    push(&mut out, &pointer);
                }
            }
        }
    }
    if out.len() == initial {
        return (None, paths);
    }
    out.push('\n');
    out.push_str(SKILL_LINE);
    (Some(out), paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_brief::chain::STALENESS_LINE;

    #[test]
    fn caller_names_should_yield_to_more_locations_only_when_that_recovers_a_pointer() {
        let caller = "é".repeat(490);
        let first = format!("### usage in a.rs:2-5 — pay usage in {caller}");
        let later = format!("### b.rs:6-9 — pay usage in {caller}");
        let definition = "### pay.rs:1 — pay definition (function)\n1| fn pay() {}";
        let via = "### c.rs:8 — helper usage in caller (reaches pay)";
        let known = ["pay.rs".into(), "usage in a.rs".into(), "b.rs".into()];
        let full = format!("{BRIEF_TAG}\n{first}\n{later}\n{via}\n{definition}");
        let (brief, paths) = project(&full, Some(STALENESS_LINE), &known);
        assert_eq!(
            brief.unwrap(),
            format!(
                "{BRIEF_TAG}\n{STALENESS_LINE}\n{NOTICE}\n{definition}\n### usage in a.rs:2-5 — pay usage\n### b.rs:6-9 — pay usage\n{via}\n{SKILL_LINE}"
            )
        );
        assert_eq!(paths, known);

        // A missing unrelated block that cannot fit is no reason to drop a caller.
        let noise = "x".repeat(BRIEF_BYTES);
        let single = format!("{BRIEF_TAG}\n{first}\n### huge.rs:1 — {noise}");
        assert_eq!(
            project(&single, None, &known).0.unwrap(),
            format!("{BRIEF_TAG}\n{NOTICE}\n{first}\n{SKILL_LINE}")
        );
    }

    #[test]
    fn history_only_briefs_should_point_to_commits_without_claiming_current_lines() {
        let text = format!(
            "{BRIEF_TAG}\n### history — commits matching login\n0123abcdef 2025-12-03 fix login\n  changed src/a.rs:12 +1 -1\nnot-a-sha 2025-01-02 message\nabcdef1 bad-date message\nabcdef2 2024-02-01 subject\n### patch\nabcdef3 2024-02-02 ignore"
        );
        let (brief, paths) = project(&text, None, &[]);
        assert_eq!(
            brief.unwrap(),
            format!(
                "{BRIEF_TAG}\n{NOTICE}\ncommit 0123abcdef 2025-12-03\ncommit abcdef2 2024-02-01\n{SKILL_LINE}"
            )
        );
        assert!(paths.is_empty());
        let long = format!(
            "{BRIEF_TAG}\n### history — commits matching x\n{}",
            "abcdef1 2024-01-01 message\n".repeat(150)
        );
        let brief = project(&long, None, &[]).0.unwrap();
        assert!(brief.len() <= BRIEF_BYTES);
        assert!(brief.ends_with(&format!("commit abcdef1 2024-01-01\n{SKILL_LINE}")));
    }

    #[test]
    fn definitions_should_survive_a_probe_filling_the_budget_and_a_stale_warning() {
        let noise = "é".repeat(1100);
        let text = format!(
            "{BRIEF_TAG}\n### x.rs:5-8 — {noise}\n### dir/f é.rs:4-9 — foo definition (function)\n4| // docs\n5| fn foo() {{\n6| secret_body();\n### probe.rs:10 — usage\nAnswer from this context."
        );
        let (text, paths) = project(
            &text,
            Some(STALENESS_LINE),
            &["x.rs".into(), "dir/f é.rs".into()],
        );
        let text = text.unwrap();
        assert_eq!(
            text,
            format!(
                "{BRIEF_TAG}\n{STALENESS_LINE}\n{NOTICE}\n### dir/f é.rs:4-9 — foo definition (function)\n5| fn foo() {{\n### probe.rs:10 — usage\n{SKILL_LINE}"
            )
        );
        assert_eq!(paths, ["dir/f é.rs"]);
    }

    #[test]
    fn a_packet_without_blocks_should_keep_paths_and_never_cut_a_line() {
        let header = format!("{BRIEF_TAG}\n{NOTICE}\nfiles: ");
        let exact = "a".repeat(BRIEF_BYTES - header.len() - SKILL_LINE.len() - 1);
        let text = format!("{header}{exact}\ncallers: extra");
        assert_eq!(project(&text, None, &[]).0.unwrap().len(), BRIEF_BYTES);
        let long = format!("{BRIEF_TAG}\nfiles: foo.rs {exact}");
        let (text, paths) = project(&long, None, &["foo.rs".into(), "missing.rs".into()]);
        assert_eq!(
            text.unwrap(),
            format!("{BRIEF_TAG}\n{NOTICE}\nfoo.rs\n{SKILL_LINE}")
        );
        assert_eq!(paths, ["foo.rs"]);
        assert_eq!(project(&long, None, &[]).0, None);
    }
}
