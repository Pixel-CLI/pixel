// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Source declarations for questions about a named tool's checked-in policy.
//! Keep profile names on every citation: defaults and overrides may disagree.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;
use toml_edit::{Document, Table};

use super::{Repo, SECRETISH};

const NEXTEST: &str = ".config/nextest.toml";
const DENY: &str = "deny.toml";
const TEST_KEYS: &[&str] = &[
    "inherits",
    "slow-timeout",
    "retries",
    "flaky-result",
    "fail-fast",
];
const BAN_KEYS: &[&str] = &[
    "multiple-versions",
    "wildcards",
    "workspace-default-features",
    "external-default-features",
];
const MAX_BYTES: usize = 2400;

static TOOL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(nextest|cargo[- ]deny)\b").expect("literal regex"));
static TEST_POLICY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(slow\w*|time.?outs?|kill\w*|terminat\w*|retr\w+|flak\w+|fail\w*|profile\w*)\b",
    )
    .expect("literal regex")
});
static BAN_POLICY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(duplicate\w*|versions?|wildcards?|bans?|features?)\b")
        .expect("literal regex")
});

pub(super) fn evidence(repo: &Repo, prompt: &str) -> Option<String> {
    let tool = TOOL.find(prompt)?;
    let nextest = tool.as_str().eq_ignore_ascii_case("nextest");
    let (path, intent) = if nextest {
        (NEXTEST, &*TEST_POLICY)
    } else {
        (DENY, &*BAN_POLICY)
    };
    if !intent.is_match(prompt) || !repo.tracked().iter().any(|tracked| tracked == path) {
        return None;
    }
    let text = repo.source_text(path)?;
    let doc = Document::parse(text.as_str()).ok()?;
    let mut out = String::new();
    if nextest {
        nextest_settings(
            repo,
            prompt,
            &text,
            doc.get("profile")?.as_table()?,
            &mut out,
        )?;
    } else {
        write_settings(
            &mut out,
            &text,
            path,
            "bans",
            doc.get("bans")?.as_table()?,
            BAN_KEYS,
        );
    }
    (!out.is_empty() && out.len() <= MAX_BYTES).then_some(out)
}

fn nextest_settings(
    repo: &Repo,
    prompt: &str,
    text: &str,
    profiles: &Table,
    out: &mut String,
) -> Option<()> {
    // Cite each named profile and its ancestors. Always label the source,
    // even for a default: these are declarations, not resolved values.
    let words: Vec<_> = prompt
        .split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .collect();
    let mut names: Vec<_> = profiles
        .iter()
        .map(|(name, _)| name)
        .filter(|name| words.iter().any(|word| word.eq_ignore_ascii_case(name)))
        .collect();
    names.push("default");
    let mut seen = std::collections::HashSet::new();
    for mut name in names {
        while seen.insert(name) {
            if repo.timed_out() || out.len() > MAX_BYTES {
                return None;
            }
            let Some(table) = profiles.get(name).and_then(toml_edit::Item::as_table) else {
                break;
            };
            let section = format!("profile.{name}");
            write_settings(out, text, NEXTEST, &section, table, TEST_KEYS);
            let conditional = table
                .get("overrides")
                .and_then(toml_edit::Item::as_array_of_tables)
                .and_then(|entries| {
                    entries
                        .iter()
                        .find(|entry| TEST_KEYS.iter().any(|key| entry.contains_key(key)))
                });
            if let Some(span) = conditional.and_then(Table::span) {
                let line = line_at(text, span.start);
                let _ = writeln!(
                    out,
                    "### {NEXTEST}:{line} — [{section}.overrides]\nConditional settings apply to matching tests."
                );
            }
            let Some(parent) = table.get("inherits").and_then(toml_edit::Item::as_str) else {
                break;
            };
            name = parent;
        }
    }
    Some(())
}

fn line_at(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

fn write_settings(
    out: &mut String,
    text: &str,
    path: &str,
    section: &str,
    table: &Table,
    keys: &[&str],
) {
    if section.chars().any(char::is_control) {
        return;
    }
    let mut rows = BTreeMap::new();
    let lines: Vec<_> = text.lines().collect();
    for &key in keys {
        let Some(span) = table
            .get(key)
            .filter(|item| item.is_value())
            .and_then(toml_edit::Item::span)
        else {
            continue;
        };
        let value = &text[span.clone()];
        if value.len() > 160 || value.contains(['\n', '\r', '#']) {
            continue;
        }
        let line = line_at(text, span.start);
        rows.insert(line, format!("{key} = {value}"));
        // The maintainer's adjacent explanation often carries the unit or
        // consequence of a policy. Inline annotations are outside the value.
        for (i, comment) in lines[..line - 1].iter().enumerate().rev().take(3) {
            let comment = comment.trim();
            if !comment.starts_with('#') || comment.len() > 160 || SECRETISH.is_match(comment) {
                break;
            }
            rows.insert(i + 1, comment.to_owned());
        }
    }
    if let (Some((first, _)), Some((last, _))) = (rows.first_key_value(), rows.last_key_value()) {
        let _ = writeln!(out, "### {path}:{first}-{last} — [{section}]");
        for (line, content) in rows {
            let _ = writeln!(out, "{line}| {content}");
        }
    }
}
