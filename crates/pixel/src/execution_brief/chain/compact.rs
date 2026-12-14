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
    let mut blocks = text
        .split("\n### ")
        .skip(1)
        .filter_map(|block| {
            let head = format!("### {}", block.lines().next()?);
            let definition = head.contains(" definition ");
            Some((head, block, definition))
        })
        .collect::<Vec<_>>();
    // Stable: definitions come first even if a probe prepended unrelated files.
    blocks.sort_by_key(|(_, _, definition)| !definition);
    for (head, block, definition) in blocks {
        let Some(path) = location(&head) else {
            continue;
        };
        if !push(&mut out, &head) {
            continue;
        }
        // Never introduce arbitrary plugin text into the feedback path journal.
        if known.iter().any(|p| p == path) && !paths.iter().any(|p| p == path) {
            paths.push(path.to_owned());
        }
        if definition && let Some(line) = signature(block) {
            push(&mut out, line);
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
