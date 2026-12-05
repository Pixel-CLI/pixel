// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Pair paths from retrieved source with the repository's deployment exclusions.
//! Quote the rules as evidence. Slug builders differ in how they interpret patterns.

use std::fmt::Write;
use std::sync::LazyLock;

use pixel_plugin::ProbeMode;
use regex::Regex;

use super::{Ctx, Step};

pub(super) const STEP: Step = Step {
    name: "runtime-packaging",
    when_kinds: &[],
    skip_kinds: &[],
    when_prompt: Some(r"(?i)\b(deploy(?:ed|ment|ing)?|packag(?:e|ed|ing)|production|slug)\b"),
    when_gate_closed: false,
    budget_ms: 250,
    mode: ProbeMode::Lead,
    run,
};

const MANIFEST: &str = ".slugignore";
const MAX_PATHS: usize = 3;
const MAX_RULES: usize = 6;
static CODE_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\.(?:rb|js|ts|mjs|cjs|tsx|jsx|rs):[0-9]+").expect("literal source header pattern")
});
static READ: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\b(?:File\.(?:binread|read)|Rails\.root\.join|readFile(?:Sync)?|fs::read(?:_to_string)?)\(\s*(?:"([a-zA-Z0-9_./ -]+)"|'([a-zA-Z0-9_./ -]+)')\s*[,)]"#)
        .expect("literal runtime path pattern")
});

fn run(ctx: &Ctx) -> String {
    let Some(manifest) = ctx.read(MANIFEST, 16_384) else {
        return String::new();
    };
    let Some(tracked) = ctx.files() else {
        return String::new();
    };
    if !tracked.iter().any(|file| file == MANIFEST) {
        return String::new();
    }
    let paths = runtime_paths(ctx, tracked);
    if paths.is_empty() || ctx.timed_out() {
        return String::new();
    }
    rule_block(&manifest, &paths)
}

fn runtime_paths<'a>(ctx: &'a Ctx, tracked: &[String]) -> Vec<&'a str> {
    let mut paths = Vec::new();
    let mut code = false;
    for line in ctx.brief.lines() {
        if ctx.timed_out() {
            break;
        }
        if line.starts_with("### ") {
            code = CODE_HEADER.is_match(line);
            continue;
        }
        let Some((number, source)) = line.split_once('|') else {
            continue;
        };
        if !code || number.parse::<u32>().is_err() {
            continue;
        }
        for hit in READ.captures_iter(source) {
            let Some(literal) = hit.get(1).or_else(|| hit.get(2)) else {
                continue;
            };
            let path = literal
                .as_str()
                .strip_prefix("./")
                .unwrap_or(literal.as_str());
            if !path.split('/').any(|p| matches!(p, "" | "." | ".."))
                && !paths.contains(&path)
                && tracked.iter().any(|file| is_path_or_child(file, path))
            {
                paths.push(path);
                if paths.len() == MAX_PATHS {
                    return paths;
                }
            }
        }
    }
    paths
}

fn is_path_or_child(file: &str, path: &str) -> bool {
    file == path
        || file
            .strip_prefix(path)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn rule_block(manifest: &str, paths: &[&str]) -> String {
    let mut rules: Vec<_> = manifest
        .lines()
        .enumerate()
        .filter(|(_, s)| {
            let rule = s.trim();
            !rule.is_empty() && !rule.starts_with('#')
        })
        .collect();
    let total = rules.len();
    // In a long manifest retain direct path rules ahead of unrelated entries.
    // Restore source order before quoting them, including the original line numbers.
    rules.sort_by_key(|(_, s)| {
        let rule = s.trim().trim_start_matches('!').trim_matches('/');
        !paths.iter().any(|path| {
            is_path_or_child(path, rule)
                || rule.strip_prefix("*.").is_some_and(|ext| {
                    path.rsplit_once('.')
                        .is_some_and(|(_, suffix)| suffix == ext)
                })
        })
    });
    rules.truncate(MAX_RULES);
    rules.sort_by_key(|(i, _)| *i);
    let (Some((first, _)), Some((last, _))) = (rules.first(), rules.last()) else {
        return String::new();
    };
    let mut block = format!(
        "### {MANIFEST}:{}-{} — packaging rules for {} ({} of {total} rules)",
        first + 1,
        last + 1,
        paths.join(", "),
        rules.len()
    );
    for (i, rule) in rules {
        let _ = write!(block, "\n{}| {}", i + 1, rule);
    }
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_brief::steps::testing::{repo, run};
    const SOURCE: &str = "### app/receipt.rb:5-5 — handler\n5| File.binread(\"docs/receipt.txt\")";

    #[test]
    fn changing_only_the_rule_changes_the_evidence_beside_the_same_reader() {
        let root = repo(&[
            (MANIFEST, "# build\n/docs\n"),
            ("docs/receipt.txt", "payload"),
        ]);
        for rule in ["/docs", "/other"] {
            std::fs::write(root.path().join(MANIFEST), format!("# build\n{rule}\n")).unwrap();
            assert_eq!(
                run(&STEP, root.path(), "deployed?", SOURCE),
                format!(
                    "### .slugignore:2-2 — packaging rules for docs/receipt.txt (1 of 1 rules)\n2| {rule}"
                )
            );
        }
        assert!(!STEP.applies(None, "who calls the handler?", false));
    }

    #[test]
    fn preserves_relevant_directory_beyond_the_excerpt_without_claiming_full_coverage() {
        let root = repo(&[
            (MANIFEST, "a\nb\nc\nd\ne\nf\ng\n/docs\n"),
            ("docs/a.txt", "x"),
        ]);
        let source = "### app/receipt.rb:9-9 — source\n9| Rails.root.join('docs', name).binread";
        assert_eq!(
            run(&STEP, root.path(), "packaging", source),
            "### .slugignore:1-8 — packaging rules for docs (6 of 8 rules)\n1| a\n2| b\n3| c\n4| d\n5| e\n8| /docs"
        );
    }

    #[test]
    fn keeps_an_extension_rule_and_its_exception_in_source_order() {
        let root = repo(&[
            (MANIFEST, "a\nb\nc\nd\ne\nf\n*.txt\n!/docs/receipt.txt"),
            ("docs/receipt.txt", "x"),
        ]);
        assert_eq!(
            run(&STEP, root.path(), "deployed?", SOURCE),
            "### .slugignore:1-8 — packaging rules for docs/receipt.txt (6 of 8 rules)\n1| a\n2| b\n3| c\n4| d\n7| *.txt\n8| !/docs/receipt.txt"
        );
    }

    #[test]
    fn omits_docs_examples_untracked_inputs_and_dynamic_reads() {
        let root = repo(&[(MANIFEST, "/docs"), ("docs/receipt.txt", "x")]);
        for block in [
            SOURCE.replace(".rb:", ".md:"),
            SOURCE.replace("docs/", "../docs/"),
            SOURCE.replace("docs/receipt.txt", "missing"),
            SOURCE.replace("\"docs/receipt.txt\"", "name"),
        ] {
            assert!(run(&STEP, root.path(), "production", &block).is_empty());
        }
        let loose = repo(&[("docs/receipt.txt", "x")]);
        std::fs::write(loose.path().join(MANIFEST), "/docs").unwrap();
        assert!(run(&STEP, loose.path(), "deploy", SOURCE).is_empty());
    }
}
