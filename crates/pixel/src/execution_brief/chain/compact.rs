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
