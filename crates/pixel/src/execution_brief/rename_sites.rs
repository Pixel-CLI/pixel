// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! The brief of a rename: every line that holds the old name, and nothing
//! else.
//!
//! "Rename `GRAPH_DB_FILE` to `GRAPH_DB_FILENAME`" needs no definition body,
//! caller or test: an agent lists the lines that hold the name and replaces
//! it in place. The region pack answered it with excerpts of the code around
//! some of the sites and left out the Markdown and YAML ones, so the agent
//! read the excerpts and searched all the same. This block replaces the pack:
//! one `git grep` over the tracked files, each line whole, code or not, with
//! what a textual replacement has to know (is the new name taken, does a
//! longer name hold the old one).

use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use pixel_git::{GitOptions, GitRunner};
use regex::Regex;

use super::answer::word_in;
use super::chain::BRIEF_TAG;
use super::locator::mask_line;
use super::region_pack::{self, Limit};

/// The longest the search may take: it runs once the brief is done.
const SEARCH_BOUND: Duration = Duration::from_millis(250);
/// Bytes of `git grep` output read; a name on more lines than this holds is
/// left to the ordinary brief.
const SEARCH_BYTES: usize = 400_000;
/// Characters of one source line.
const LINE_CHARS: usize = 160;
/// Longer names spelled out in the header.
const LONGER_NAMES: usize = 5;

static RENAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(?:renam(?:e|es|ed|ing)|renomm(?:e|er|ez|ons))\b[^\n]{0,160}?[\s`'"(]([a-z_][a-z0-9_]{2,})[`'"]?\s+(?:to|into|as|en|->|→)\s+([`'"]?)([a-z_][a-z0-9_]{2,})(\S*)"#,
    )
    .expect("the rename pattern is a literal")
});

/// Asks for more work beside the rename, which needs the code it is about.
static MORE_WORK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\b(?:and|then|also|et|puis|aussi)|[,;.])\s+(?:(?:then|also|to|it)\s+)*(?:add|fix|make|change|remove|delete|extract|move|refactor|implement|split|rewrite|ajoute|corrige|change|supprime|extrais|déplace|réécris)\w*\b",
    )
    .expect("the more-work pattern is a literal")
});

/// The rename brief and the files it lists.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Renamed {
    pub(crate) text: String,
    pub(crate) paths: Vec<String>,
}

/// The old and the new name of a prompt that asks for a rename. Both have to
/// read as code (an underscore, a capital inside, a digit, or quotes): `rename
/// the helper to something clearer` names nothing to look for.
fn names(typed: &str) -> Option<(&str, &str)> {
    let found = RENAME.captures(typed)?;
    let (old, new) = (found.get(1)?, found.get(3)?);
    // `to src/new.rs`, `to Foo::bar`: a path or a member, not a name.
    let rest = found.get(4).map_or("", |rest| rest.as_str());
    let rest = rest.trim_start_matches(['`', '\'', '"', ')', ',', ';', '.', '!', '?', ':']);
    let quoted = |at: usize| {
        typed[..at]
            .chars()
            .next_back()
            .is_some_and(|ch| matches!(ch, '`' | '\'' | '"'))
    };
    let code = |name: &str, at: usize| {
        quoted(at)
            || name.contains('_')
            || name
                .chars()
                .skip(1)
                .any(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit())
    };
    (rest.is_empty()
        && !MORE_WORK.is_match(typed)
        && old.as_str() != new.as_str()
        && code(old.as_str(), old.start())
        && code(new.as_str(), new.start()))
    .then(|| (old.as_str(), new.as_str()))
}

/// The lines of the tracked files that hold a name.
#[derive(Default)]
struct Sites {
    /// `(path, line, text)` of the lines that hold the old name whole.
    old: Vec<(String, u64, String)>,
    /// Lines that hold the new name whole.
    taken: usize,
    /// Longer names that hold the old one.
    longer: Vec<String>,
}

fn sites(root: &Path, old: &str, new: &str, deadline: Instant) -> Option<Sites> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return None;
    }
    let git = GitRunner::with_options(
        root,
        GitOptions {
            timeout: Some(left.min(SEARCH_BOUND)),
            max_output_bytes: Some(SEARCH_BYTES),
        },
    );
    let out = git
        .run_isolated(&[
            "-c",
            "core.quotePath=false",
            "grep",
            "--no-color",
            "--full-name",
            "-nIF",
            "-e",
            old,
            "-e",
            new,
        ])
        .ok()?;
    let mut sites = Sites::default();
    for row in String::from_utf8_lossy(&out).lines() {
        let mut fields = row.splitn(3, ':');
        let (Some(path), Some(line), Some(text)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Ok(line) = line.parse() else {
            continue;
        };
        sites.taken += usize::from(word_in(text, new));
        if word_in(text, old) {
            let text = if region_pack::is_noise_path(path) {
                String::new()
            } else {
                mask_line(text).chars().take(LINE_CHARS).collect()
            };
            sites.old.push((path.to_owned(), line, text));
        }
        for word in text.split(|ch: char| !ch.is_alphanumeric() && ch != '_') {
            if word != new
                && word != old
                && word.contains(old)
                && !sites.longer.iter().any(|held| held == word)
            {
                sites.longer.push(word.to_owned());
            }
        }
    }
    (!sites.old.is_empty()).then_some(sites)
}

/// The brief of the rename `typed` asks for, within `limit`; `None` when it
/// asks for none, when git finds no line in time, or when the list does not
/// fit even without the text of the lines.
pub(crate) fn brief(root: &Path, typed: &str, limit: Limit, deadline: Instant) -> Option<Renamed> {
    let (old, new) = names(typed)?;
    let sites = sites(root, old, new, deadline)?;
    let mut paths: Vec<String> = sites.old.iter().map(|(path, ..)| path.clone()).collect();
    paths.dedup();
    let fitted = [true, false]
        .into_iter()
        .map(|quoted| render(&sites, &paths, old, new, quoted))
        .find(|text| region_pack::fits(text, limit))?;
    Some(Renamed {
        text: fitted,
        paths,
    })
}

fn render(sites: &Sites, paths: &[String], old: &str, new: &str, quoted: bool) -> String {
    let count = |n: usize, noun: &str| format!("{n} {noun}{}", if n == 1 { "" } else { "s" });
    let mut text = format!(
        "{BRIEF_TAG}\nrename — `{old}` as a whole word: {} in {}, all listed (code, comments and documentation). `{new}`: {}.",
        count(sites.old.len(), "line"),
        count(paths.len(), "tracked file"),
        if sites.taken == 0 {
            "on no line yet".to_owned()
        } else {
            format!("already on {}", count(sites.taken, "line"))
        }
    );
    if sites.longer.is_empty() {
        let _ = write!(text, " No longer name holds `{old}`.");
    } else {
        let named: Vec<String> = sites
            .longer
            .iter()
            .take(LONGER_NAMES)
            .map(|name| format!("`{name}`"))
            .collect();
        let more = sites.longer.len().saturating_sub(LONGER_NAMES);
        let _ = write!(
            text,
            " Longer names that hold `{old}`, not listed: {}{}.",
            named.join(", "),
            if more == 0 {
                String::new()
            } else {
                format!(" and {more} more")
            }
        );
    }
    for path in paths {
        let held: Vec<&(String, u64, String)> =
            sites.old.iter().filter(|(at, ..)| at == path).collect();
        let _ = write!(text, "\n### {path} — {}", count(held.len(), "line"));
        if quoted {
            for (_, line, source) in held {
                let _ = write!(text, "\n{line}| {source}");
            }
        } else {
            let lines: Vec<String> = held.iter().map(|(_, line, _)| line.to_string()).collect();
            let _ = write!(text, "\nlines {}", lines.join(", "));
        }
    }
    text.push('\n');
    text.push_str(region_pack::DIRECTIVE);
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_brief::steps::testing::{git, repo};

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    #[test]
    fn a_rename_is_read_from_its_two_names_and_from_nothing_else() {
        for (typed, pair) in [
            (
                "Rename the constant `GRAPH_DB` to `GRAPH_FILE` across the repository",
                ("GRAPH_DB", "GRAPH_FILE"),
            ),
            (
                "rename parse_ms to parse_millis, tests included",
                ("parse_ms", "parse_millis"),
            ),
            (
                "please start renaming userId into accountId.",
                ("userId", "accountId"),
            ),
            ("rename 'limit' -> 'cap'", ("limit", "cap")),
            (
                "rename `max_a` to `max_b` and update the docs, without changing its value",
                ("max_a", "max_b"),
            ),
            (
                "Renomme la constante `MAX_ROWS` en `ROW_CAP` partout",
                ("MAX_ROWS", "ROW_CAP"),
            ),
        ] {
            assert_eq!(names(typed), Some(pair), "{typed}");
        }
        for typed in [
            "rename the helper to something clearer",
            "rename src/old_name.rs to src/new_name.rs",
            "rename old_name.rs to new_name.rs",
            "rename `Store::open` to `Store::connect`",
            "rename `parse_ms` to `Clock::parse`",
            "why was `GRAPH_DB` moved to `GRAPH_FILE`",
            "rename `same_name` to `same_name`",
            "rename `parse_ms` to `parse_millis` and make it reject a negative value",
            "Rename `parse_ms` to `parse_millis`. Then fix the overflow",
            "renomme `parse_ms` en `parse_millis` et ajoute les semaines",
        ] {
            assert_eq!(names(typed), None, "{typed}");
        }
    }

    #[test]
    fn every_line_that_holds_the_name_is_listed_code_or_not_and_no_other() {
        let dir = repo(&[
            (
                "src/a.rs",
                "pub const MAX_ROWS: u8 = 3;\n\nfn go() { take(MAX_ROWS); }\n",
            ),
            (
                "src/b.rs",
                "use crate::a::MAX_ROWS;\nconst MAX_ROWS_HARD: u8 = 9;\n",
            ),
            ("docs/limits.md", "`MAX_ROWS` bounds a page.\n"),
            (".github/ci.yml", "# see MAX_ROWS\n"),
        ]);
        std::fs::write(dir.path().join("untracked.rs"), "MAX_ROWS\n").unwrap();
        let out = brief(
            dir.path(),
            "rename `MAX_ROWS` to `ROW_CAP`",
            Limit::of(1),
            soon(),
        )
        .unwrap();
        assert_eq!(
            out.text,
            "[PIXEL:BRIEF]\nrename — `MAX_ROWS` as a whole word: 5 lines in 4 tracked files, all listed (code, comments and documentation). `ROW_CAP`: on no line yet. Longer names that hold `MAX_ROWS`, not listed: `MAX_ROWS_HARD`.\n\
             ### .github/ci.yml — 1 line\n1| # see MAX_ROWS\n\
             ### docs/limits.md — 1 line\n1| `MAX_ROWS` bounds a page.\n\
             ### src/a.rs — 2 lines\n1| pub const MAX_ROWS: u8 = 3;\n3| fn go() { take(MAX_ROWS); }\n\
             ### src/b.rs — 1 line\n1| use crate::a::MAX_ROWS;\n\
             Answer from this context. Use a tool only if something you need is not shown above."
        );
        assert_eq!(
            out.paths,
            [".github/ci.yml", "docs/limits.md", "src/a.rs", "src/b.rs"]
        );
    }

    #[test]
    fn a_new_name_in_use_is_said_and_is_not_a_longer_name() {
        let dir = repo(&[("a.py", "DB_FILE = 1\nDB_FILENAME = 2\nuse(DB_FILENAME)\n")]);
        let out = brief(
            dir.path(),
            "rename DB_FILE to DB_FILENAME",
            Limit::of(1),
            soon(),
        )
        .unwrap();
        assert!(
            out.text
                .contains("`DB_FILENAME`: already on 2 lines. No longer name holds `DB_FILE`."),
            "{}",
            out.text
        );
        assert!(!out.text.contains("2| "), "{}", out.text);
    }

    #[test]
    fn a_list_too_long_to_quote_keeps_its_line_numbers_and_one_too_long_for_those_is_left_out() {
        let limit = Limit {
            parts: 1,
            chars: 900,
        };
        let some = "take(MAX_ROWS, \"a fairly long line of source\");\n".repeat(40);
        let dir = repo(&[("a.rs", some.as_str())]);
        let out = brief(dir.path(), "rename MAX_ROWS to ROW_CAP", limit, soon()).unwrap();
        assert!(
            out.text.contains("### a.rs — 40 lines\nlines 1, 2, 3,"),
            "{}",
            out.text
        );
        assert!(
            out.text.contains(" 39, 40\n") && !out.text.contains("1| "),
            "{}",
            out.text
        );

        std::fs::write(dir.path().join("a.rs"), some.repeat(20)).unwrap();
        assert_eq!(
            brief(dir.path(), "rename MAX_ROWS to ROW_CAP", limit, soon()),
            None
        );
    }

    #[test]
    fn a_credential_file_is_named_without_its_text() {
        let dir = repo(&[("a.rs", "API_NAME\n"), (".env", "API_NAME=hunter2\n")]);
        git(dir.path(), &["add", "-f", ".env"]);
        let out = brief(
            dir.path(),
            "rename API_NAME to API_LABEL",
            Limit::of(1),
            soon(),
        )
        .unwrap();
        assert!(
            out.text.contains("### .env — 1 line\n1| \n"),
            "{}",
            out.text
        );
        assert!(!out.text.contains("hunter2"), "{}", out.text);
    }

    #[test]
    fn a_name_no_file_holds_a_repository_git_cannot_read_and_a_passed_deadline_give_nothing() {
        let dir = repo(&[("a.rs", "MAX_ROWS\n")]);
        let ask = "rename OTHER_NAME to ROW_CAP";
        assert_eq!(brief(dir.path(), ask, Limit::of(1), soon()), None);
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(brief(plain.path(), ask, Limit::of(1), soon()), None);
        let asked = "rename MAX_ROWS to ROW_CAP";
        assert_eq!(brief(dir.path(), asked, Limit::of(1), Instant::now()), None);
        assert!(brief(dir.path(), asked, Limit::of(1), soon()).is_some());
    }
}
