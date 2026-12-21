// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Optional post step. Search only files the region pack already points at.
//! The script in probes/method-excerpt is the reference implementation.

use super::{Ctx, Step, text::re};
use pixel_plugin::ProbeMode;
use regex::Regex;
use std::{fmt::Write, path::Path, sync::LazyLock};

pub(super) const STEP: Step = Step {
    name: "method-excerpt",
    when_kinds: &[],
    skip_kinds: &[],
    when_prompt: None,
    when_gate_closed: false,
    budget_ms: 250,
    mode: ProbeMode::Lead,
    run,
};

const MAX_FILES: usize = 12;
const FILE_BYTES: u64 = 500_000;
const BODY_LINES: usize = 12;
const BLOCK_BYTES: usize = 512;
static DECL: LazyLock<Regex> =
    LazyLock::new(|| re(r"^ *(?:(?:pub )?fn |def )([a-z][a-z_0-9]*[?!]?)(?:\s|\(|$)"));
static SHOWN: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?m)^\d+\| +(?:def |(?:pub )?fn )([a-z][a-z_0-9]*)"));

fn covers(key: &str, word: &str) -> bool {
    word == key
        || (key == "set" && matches!(word, "setter" | "setting" | "sets"))
        || (key.len() >= 4
            && matches!(
                word.strip_prefix(key.trim_end_matches('e')),
                Some("s" | "es" | "ing" | "ed" | "ion" | "ation" | "er" | "ting" | "tions")
            ))
}

// Prefer longer names, adjacent words, exact terms, then predicates.
type Score = (usize, bool, usize, bool);

fn score(name: &str, words: &[&str]) -> Option<Score> {
    let mut keys = Vec::new();
    for key in name.trim_end_matches(['?', '!']).split('_') {
        match key {
            "by" | "is" | "to" | "of" | "in" | "get" | "new" | "the" | "for" | "from" | "with" => {
                continue;
            }
            _ if key.len() < 3 || !words.iter().any(|w| covers(key, w)) => return None,
            _ => keys.push(key),
        }
    }
    let first = *keys.first()?;
    if keys.len() == 1 {
        if name.ends_with('?') && !words.contains(&first) {
            return None;
        }
        if !name.ends_with(['?', '!'])
            && !name.starts_with("get_")
            && !words.iter().any(|w| w.strip_suffix("ing") == Some(first))
        {
            return None;
        }
    }
    let adjacent = words.windows(keys.len()).any(|window| {
        window
            .iter()
            .zip(&keys)
            .all(|(w, k)| w.starts_with(k.trim_end_matches('e')))
    });
    Some((
        keys.len(),
        adjacent,
        keys.iter().filter(|k| words.contains(k)).count(),
        name.ends_with('?'),
    ))
}

fn candidate(
    lines: &[&str],
    i: usize,
    path: &str,
    words: &[&str],
    brief: &str,
) -> Option<(Score, String)> {
    let line = lines[i];
    let captures = DECL.captures(line)?;
    let name = &captures[1];
    if line.contains(" = ")
        || name.contains("test_")
        || lines[i.saturating_sub(3)..i]
            .iter()
            .any(|s| s.contains("#[test]"))
        || (line.contains("fn ")
            && !line.contains("self")
            && !name.starts_with("get_")
            && !name.starts_with("is_"))
    {
        return None;
    }
    let rank = score(name, words)?;
    if brief.contains(line.trim()) {
        return None;
    }
    let indent = &line[..line.len() - line.trim_start().len()];
    let end = if path.ends_with(".rb") { "end" } else { "}" };
    let offset = lines[i + 1..]
        .iter()
        .take(BODY_LINES)
        .position(|s| s.strip_prefix(indent) == Some(end))?;
    let last = i + 1 + offset;
    let block = &lines[i..=last];
    if offset == 0 || block.iter().map(|s| s.len() + 1).sum::<usize>() > BLOCK_BYTES + 1 {
        return None;
    }
    let mut output = format!("### {path}:{}-{} — method", i + 1, last + 1);
    for (n, s) in block.iter().enumerate() {
        let _ = write!(output, "\n{}| {s}", i + n + 1);
    }
    Some((rank, output))
}

fn run(ctx: &Ctx) -> String {
    let Some(header) = ctx
        .brief
        .strip_prefix("[PIXEL:BRIEF]\nregion pack — searched ")
    else {
        return String::new();
    };
    let names: Vec<_> = header
        .lines()
        .next()
        .unwrap_or_default()
        .split(" in the ")
        .next()
        .unwrap_or_default()
        .split(", ")
        .collect();
    let seen: Vec<_> = ctx
        .brief
        .lines()
        .filter_map(|s| s.strip_prefix("### ")?.split_once(':').map(|x| x.0))
        .collect();
    let prompt = ctx.prompt.to_ascii_lowercase();
    let words: Vec<_> = prompt
        .split(|c: char| !c.is_ascii_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let Ok(root) = ctx.root().canonicalize() else {
        return String::new();
    };
    let mut best = None;
    let mut tied = false;
    let mut count = 0;
    for path in ctx.files().unwrap_or_default() {
        if ctx.timed_out() {
            return String::new();
        }
        if !(path.starts_with("lib/") || path.starts_with("src/") || path.starts_with("crates/"))
            || !(path.ends_with(".rb") || path.ends_with(".rs"))
            || !(seen.contains(&path.as_str())
                || names.contains(&path.rsplit('/').next().unwrap_or_default()))
            || path.chars().any(char::is_control)
            || pixel_index::index::credential_path(Path::new(path))
        {
            continue;
        }
        let full = root.join(path);
        if full.canonicalize().as_ref().ok() != Some(&full) {
            continue;
        }
        let Some(text) = ctx.read(path, FILE_BYTES) else {
            continue;
        };
        let lines: Vec<_> = text.lines().collect();
        for i in 0..lines.len() {
            if ctx.timed_out() {
                return String::new();
            }
            if let Some((rank, output)) = candidate(&lines, i, path, &words, ctx.brief) {
                match best.as_ref().map(|(r, _)| rank.cmp(r)) {
                    Some(std::cmp::Ordering::Less) => {}
                    Some(std::cmp::Ordering::Equal) => tied = true,
                    _ => {
                        best = Some((rank, output));
                        tied = false;
                    }
                }
            }
        }
        count += 1;
        if count == MAX_FILES {
            break;
        }
    }
    let Some((rank, output)) = best else {
        return String::new();
    };
    if tied
        || SHOWN.captures_iter(ctx.brief).any(|c| {
            let keys: Vec<_> = c[1].split('_').filter(|k| k.len() > 2).collect();
            keys.len() >= 2 && keys.len() >= rank.0 && keys.iter().all(|k| words.contains(k))
        })
    {
        return String::new();
    }
    output
}

#[cfg(test)]
mod tests {
    use super::{STEP, covers, score};
    use crate::execution_brief::steps::testing::{repo, run};

    const PACK: &str = "[PIXEL:BRIEF]\nregion pack — searched cache.rb in the symbol graph and text index: 1 region(s)";

    #[test]
    fn prefer_the_specific_predicate_over_a_nearby_setting() {
        let root = repo(&[(
            "lib/cache.rb",
            "def set_cache(value = true)\n  @cache = value\nend\ndef cache_expired?\n  now > deadline\nend\n",
        )]);
        assert_eq!(
            run(&STEP, root.path(), "When is the cache expired?", PACK),
            "### lib/cache.rb:4-6 — method\n4| def cache_expired?\n5|   now > deadline\n6| end"
        );
        for brief in [
            format!("{PACK}\n5| def cache_expired?"),
            format!("{PACK}\n8| def expired_cache"),
            PACK.replace("cache.rb", "other.rb"),
            "plain text".to_owned(),
        ] {
            assert_eq!(
                run(&STEP, root.path(), "When is the cache expired?", &brief),
                ""
            );
        }
    }

    #[test]
    fn decline_a_setting_when_asked_about_reading_and_unrelated_weak_names() {
        let root = repo(&[(
            "lib/cache.rb",
            "def follow_redirects(value = true)\n  @follow = value\nend\ndef parser\n  options[:parser]\nend\ndef list_path(env, path)\n  path\nend\n",
        )]);
        for prompt in [
            "When does it follow redirects?",
            "What parser format is selected?",
            "How does path escaping work?",
        ] {
            assert_eq!(run(&STEP, root.path(), prompt, PACK), "", "{prompt}");
        }
    }

    #[test]
    fn do_not_surface_credentials_or_untracked_files_even_if_named() {
        let body = "def cache_expired?\n  sensitive_value\nend\n";
        for path in ["lib/secrets/cache.rb", "lib/credentials.rb"] {
            let root = repo(&[(path, body)]);
            let brief = format!("{PACK}\n### {path}:10-14");
            assert_eq!(run(&STEP, root.path(), "cache expired", &brief), "");
            std::fs::write(root.path().join("lib/cache.rb"), body).unwrap();
            assert_eq!(run(&STEP, root.path(), "cache expired", &brief), "");
        }
    }

    #[test]
    fn refuse_ties_and_partial_methods() {
        let source = "def cache_expired?\n  false\nend\n";
        let root = repo(&[("lib/cache.rb", source), ("lib/alt/cache.rb", source)]);
        assert_eq!(run(&STEP, root.path(), "cache expired", PACK), "");
        for text in [
            "def cache_expired?\n  true\n".to_owned(),
            format!("def cache_expired?\n{}end\n", "  work\n".repeat(12)),
            format!("def cache_expired?\n  {}\nend\n", "x".repeat(512)),
        ] {
            let root = repo(&[("lib/cache.rb", &text)]);
            assert_eq!(run(&STEP, root.path(), "cache expired", PACK), "");
        }
    }

    #[test]
    fn action_beats_generic_setter_and_keeps_numbered_rust_body() {
        let root = repo(&[(
            "src/cache.rs",
            "pub fn set_limit(&mut self, n: u8) {\n    self.limit = n;\n}\n",
        )]);
        let brief = PACK.replace("cache.rb", "limit\n### src/cache.rs:6-9");
        assert_eq!(
            run(
                &STEP,
                root.path(),
                "What does setting limit change?",
                &brief
            ),
            "### src/cache.rs:1-3 — method\n1| pub fn set_limit(&mut self, n: u8) {\n2|     self.limit = n;\n3| }"
        );
        assert_eq!(run(&STEP, root.path(), "limit", &brief), "");
        assert!(covers("calculate", "calculation"));
        assert!(!covers("get", "getting"));
        assert_eq!(
            score("set_limit", &["setting", "limit"]),
            Some((2, true, 1, false))
        );
        assert_eq!(score("get", &["get"]), None);
        assert_eq!(score("cache", &["cache"]), None);
    }
}
