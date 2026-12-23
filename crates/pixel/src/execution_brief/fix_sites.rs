// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! The brief of a bug to fix: few lines, chosen for where the fault may be.
//!
//! A bug report names what fails, seldom the code that fails: the names in it
//! are an error text, an option, an example value. The region pack followed
//! those names and spent up to three hook parts on them. An agent finds the
//! fault in three or four calls by itself, and one call saved pays for about
//! 1,000 tokens of brief, so a long brief made a fix dearer than none. This
//! one interleaves the pack's code blocks with the code closest to the report
//! by meaning, stops at [`FIX_CHARS`], and names the next files on one line.

use std::fmt::Write as _;
use std::sync::LazyLock;
use std::time::Instant;

use regex::Regex;

use super::answer;
use super::chain::{BRIEF_TAG, Evidence, MeaningHit};
use super::region_pack::{self, Limit};

/// Characters of the whole brief.
const FIX_CHARS: usize = 6_000;
/// A block with less room than this left is not started.
const MIN_ROOM: usize = 600;
/// Hits asked for: tests, docs and data files are dropped from them.
const HITS: usize = 24;
/// Chunks quoted at most, before the pack's own blocks are counted.
const CHUNKS: usize = 4;
/// Files whose place is given on the last line.
const NEXT: usize = 5;

const LEAD: &str =
    "leads for the fault, best first, not the whole fix; numbered lines are exact source.";
/// Not [`region_pack::DIRECTIVE`]: told to answer from these lines, an agent
/// stopped at the first fault and left the second place of the fix out.
const CLOSING: &str = "Do not reread these lines. Search only for what they leave open: another code path that shows the same fault needs the fix too.";
/// Files that hold no code to fix unless the prompt names them.
const DATA: &[&str] = &["json", "lock", "md", "rst", "toml", "txt", "yaml", "yml"];

static FIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:^|[.!?:;,\n]\s*|\b(?:please|to|and|then|you|let's|must|should|peux-tu|de|à|et|puis|faut)\s+)(?:fix|repair|debug|corrige[rz]?|répare[rz]?)\b",
        // "tu peux me corriger ça", "vas-y corrige", "tu me fixes ça".
        r"|\b(?:tu|vas[-\s]y|peux|pourrais|faudrait|faut|te\s+laisse|merci\s+de)\s+(?:(?:me|m'y|le|la|les|nous|bien|vouloir)\s+)*(?:corrige[rs]?|r[ée]pare[rs]?|fixe[rs]?|d[ée]bugue[rs]?)\b",
        // Verbs with another common sense need what they are asked about.
        r"|(?:^|[.!?:;,\n]\s*|\b(?:tu|peux|pourrais|me|vas[-\s]y|et|puis|merci\s+de|bien\s+vouloir)\s+)(?:fixe[rs]?|r[ée]pare[rs]?|r[èée]gle[rs]?|arrange[rs]?|r[ée]sou(?:s|dre))(?:[-\s]+(?:moi|nous))?[-\s]+(?:[çc]a\b|(?:le|la|les|ce|cette|ces)\s+(?:bugs?|probl[èe]mes?|soucis?|erreurs?|crashs?)\b)",
    ))
    .expect("the fix pattern is a literal")
});

/// Whether `typed` asks for a fix. "Which commit fixed it" and "what fails
/// when" ask a question the ordinary brief answers.
pub(crate) fn asks_to_fix(typed: &str) -> bool {
    FIX.is_match(typed)
}

/// Lines of one file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Block {
    path: String,
    first: u64,
    title: String,
    lines: Vec<String>,
}

impl Block {
    fn last(&self) -> u64 {
        self.first + (self.lines.len() as u64).saturating_sub(1)
    }

    fn meets(&self, path: &str, first: u64, last: u64) -> bool {
        self.path == path && self.first <= last && first <= self.last()
    }
}

/// The code closest to a report by meaning.
#[derive(Clone, Debug, Default)]
pub(crate) struct Leads {
    chunks: Vec<Block>,
    /// `path`, `path:first-last symbol` of the best files, quoted or not.
    places: Vec<(String, String)>,
}

/// The brief of a fix, the files it cites and the ranges it quotes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Fixed {
    pub(crate) text: String,
    pub(crate) paths: Vec<String>,
    pub(crate) ranges: Vec<(String, u64, u64)>,
}

fn code(path: &str, typed: &str) -> bool {
    let (tests, docs) = answer::cues(typed);
    let extension = path.rsplit_once('.').map_or("", |(_, extension)| extension);
    !region_pack::is_noise_path(path)
        && !answer::demoted(path, tests, docs)
        && (typed.contains(path) || !DATA.contains(&extension.to_ascii_lowercase().as_str()))
}

/// Ask the meaning search for the report's code; empty when it cannot answer.
pub(crate) fn leads(typed: &str, evidence: &dyn Evidence, deadline: Instant) -> Leads {
    let hits: Vec<MeaningHit> = evidence
        .meaning(typed, HITS, deadline)
        .unwrap_or_default()
        .into_iter()
        .filter(|hit| code(&hit.path, typed))
        .collect();
    let mut leads = Leads::default();
    for (rank, hit) in hits.iter().enumerate() {
        let (first, last) = (u64::from(hit.start_line), u64::from(hit.end_line));
        let symbol = hit.symbol.as_deref();
        leads.places.push((
            hit.path.clone(),
            format!(
                "{}:{first}-{last}{}",
                hit.path,
                symbol.map_or_else(String::new, |name| format!(" {name}"))
            ),
        ));
        if rank < CHUNKS
            && let Ok(lines) = evidence.lines_at(&hit.path, first, last, deadline)
            && !lines.is_empty()
        {
            leads.chunks.push(Block {
                path: hit.path.clone(),
                first,
                title: format!(
                    "closest code by meaning{}",
                    symbol.map_or_else(String::new, |name| format!(" ({name})"))
                ),
                lines: lines
                    .iter()
                    .map(|line| super::locator::mask_line(line))
                    .collect(),
            });
        }
    }
    leads
}

/// The numbered blocks of a rendered pack.
fn blocks(packed: &str) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    let mut open = false;
    for row in packed.lines() {
        if let Some(header) = row.strip_prefix("### ") {
            let (place, title) = header.split_once(" — ").unwrap_or((header, ""));
            let range = place.rsplit_once(':').and_then(|(path, range)| {
                let first = range.split_once('-')?.0.parse().ok()?;
                Some((path, first))
            });
            open = range.is_some();
            if let Some((path, first)) = range {
                out.push(Block {
                    path: path.to_owned(),
                    first,
                    title: title.to_owned(),
                    lines: Vec::new(),
                });
            }
        } else if let Some((number, source)) = row.split_once("| ").filter(|_| open)
            && let Some(block) = out.last_mut()
            && number.trim().parse() == Ok(block.first + block.lines.len() as u64)
        {
            block.lines.push(source.to_owned());
        } else {
            open = false;
        }
    }
    out.retain(|block| !block.lines.is_empty());
    out
}

/// The brief of the fix `typed` asks for: `packed` (the ordinary brief) and
/// `leads` in turn, within `limit`. `skip` says which ranges not to quote (a
/// test module, lines this session already has). `None` when there is no lead.
pub(crate) fn brief(
    typed: &str,
    packed: &str,
    leads: &Leads,
    staleness: Option<&str>,
    limit: Limit,
    skip: &dyn Fn(&str, u64, u64) -> bool,
) -> Option<Fixed> {
    if leads.chunks.is_empty() || !limit.on() {
        return None;
    }
    let budget = limit.chars.min(FIX_CHARS);
    let closing = CLOSING.len() + 1;
    let named: Vec<Block> = blocks(packed)
        .into_iter()
        .filter(|block| code(&block.path, typed))
        .collect();
    let mut text = format!("{BRIEF_TAG}\n{LEAD}");
    if let Some(line) = staleness {
        let _ = write!(text, "\n{line}");
    }
    let mut done: Vec<Block> = Vec::new();
    let turns = named.len().max(leads.chunks.len());
    let in_turn = (0..turns).flat_map(|turn| [named.get(turn), leads.chunks.get(turn)]);
    for block in in_turn.flatten() {
        if skip(&block.path, block.first, block.last())
            || done
                .iter()
                .any(|held| held.meets(&block.path, block.first, block.last()))
        {
            continue;
        }
        let header = block.path.len() + block.title.len() + 32;
        let mut room = budget.saturating_sub(text.len() + closing + header);
        if room < MIN_ROOM {
            break;
        }
        let mut kept = block.clone();
        kept.lines.clear();
        for (at, line) in block.lines.iter().enumerate() {
            let row = format!("{}| {line}", block.first + at as u64);
            if row.len() + 1 > room {
                break;
            }
            room -= row.len() + 1;
            kept.lines.push(row);
        }
        let _ = write!(
            text,
            "\n### {}:{}-{} — {}\n{}",
            kept.path,
            kept.first,
            kept.last(),
            kept.title,
            kept.lines.join("\n")
        );
        done.push(kept);
    }
    if done.is_empty() {
        return None;
    }
    let mut paths: Vec<String> = Vec::new();
    for block in &done {
        if !paths.contains(&block.path) {
            paths.push(block.path.clone());
        }
    }
    let mut next = String::new();
    let others = leads
        .places
        .iter()
        .filter(|(path, _)| !done.iter().any(|block| block.path == *path));
    for (_, place) in others.take(NEXT) {
        let lead = if next.is_empty() {
            "\nnext candidates: "
        } else {
            "; "
        };
        if text.len() + next.len() + lead.len() + place.len() + closing > budget {
            break;
        }
        next.push_str(lead);
        next.push_str(place);
    }
    text.push_str(&next);
    let _ = write!(text, "\n{CLOSING}");
    Some(Fixed {
        text,
        paths,
        ranges: done
            .iter()
            .map(|block| (block.path.clone(), block.first, block.last()))
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASK: &str = "The parser panics on `5é`. Fix it.";

    fn chunk(path: &str, first: u64, lines: usize) -> Block {
        Block {
            path: path.into(),
            first,
            title: "closest code by meaning (go)".into(),
            lines: (0..lines).map(|n| format!("lead {n}")).collect(),
        }
    }

    fn found(chunks: Vec<Block>, places: &[&str]) -> Leads {
        Leads {
            chunks,
            places: places
                .iter()
                .map(|path| ((*path).to_owned(), format!("{path}:1-9 go")))
                .collect(),
        }
    }

    fn all(_: &str, _: u64, _: u64) -> bool {
        false
    }

    #[test]
    fn a_fix_is_asked_for_and_not_asked_about() {
        for typed in [
            "Fix the crash in the parser",
            "The parser panics on `é`. Fix it.",
            "the export drops arrows, can you fix that",
            "Files go missing.\nPlease fix",
            "L'export perd les flèches, corrige ça",
            "il faut réparer le parseur",
            "l'export perd les fleches, tu peux me corriger ca",
            "vas-y fixe moi ça stp",
            "Merci de bien vouloir corriger ce comportement.",
            "Je te laisse corriger, merci d'avance.",
            "Pourrais-tu résoudre ce problème ?",
        ] {
            assert!(asks_to_fix(typed), "{typed}");
        }
        for typed in [
            "which commit fixed the link in the guide",
            "what fails when `parse` returns an error",
            "where is the prefix computed",
            "add a `--fix` flag to the command",
            "why does the fixture use a fixed port",
            "quel commit a corrigé le lien du guide",
            "où est définie la règle de tri, elle est fixe ?",
            "la prochaine version corrigera l'export",
        ] {
            assert!(!asks_to_fix(typed), "{typed}");
        }
    }

    #[test]
    fn named_code_and_close_code_take_turns_and_tests_and_docs_are_left_out() {
        let packed = "[PIXEL:BRIEF]\nregion pack — searched parse.\n\
            ### docs/parse.md:3-3 — Parsing (documentation section)\n3| prose\n\
            ### tests/parse.rs:7-7 — a test of parse\n7| assert!(x);\n\
            ### src/parse.rs:10-11 — parse definition (function)\n10| fn parse() {\n11|     a | b\n\
            ### src/other.rs:4-4 — parse usage\n4| parse();\n\
            ### every other code site of parse (1 more, one line each)\nsrc/x.rs:1: `parse`\n";
        let leads = found(
            vec![chunk("src/unit.rs", 20, 2), chunk("src/parse.rs", 11, 3)],
            &["src/unit.rs", "src/parse.rs", "src/cli.rs"],
        );
        let out = brief(ASK, packed, &leads, None, Limit::of(1), &all).unwrap();
        assert_eq!(
            out.text,
            "[PIXEL:BRIEF]\nleads for the fault, best first, not the whole fix; numbered lines are exact source.\n\
             ### src/parse.rs:10-11 — parse definition (function)\n10| fn parse() {\n11|     a | b\n\
             ### src/unit.rs:20-21 — closest code by meaning (go)\n20| lead 0\n21| lead 1\n\
             ### src/other.rs:4-4 — parse usage\n4| parse();\n\
             next candidates: src/cli.rs:1-9 go\n\
             Do not reread these lines. Search only for what they leave open: another code path that shows the same fault needs the fix too."
        );
        assert_eq!(out.paths, ["src/parse.rs", "src/unit.rs", "src/other.rs"]);
        assert_eq!(
            out.ranges,
            [
                ("src/parse.rs".to_owned(), 10, 11),
                ("src/unit.rs".to_owned(), 20, 21),
                ("src/other.rs".to_owned(), 4, 4)
            ]
        );
    }

    #[test]
    fn the_brief_stops_at_its_size_and_says_the_range_it_really_quotes() {
        let leads = found(
            (0..4)
                .map(|n| chunk(&format!("src/f{n}.rs"), 1, 900))
                .collect(),
            &["src/f0.rs", "src/f1.rs", "src/f2.rs"],
        );
        for (limit, most) in [
            (Limit::of(3), FIX_CHARS),
            (
                Limit {
                    parts: 1,
                    chars: 2_000,
                },
                2_000,
            ),
        ] {
            let out = brief(ASK, "", &leads, None, limit, &all).unwrap();
            assert!(
                out.text.len() <= most && out.text.len() > most - 700,
                "{}",
                out.text.len()
            );
            let (path, first, last) = &out.ranges[0];
            assert_eq!((path.as_str(), *first), ("src/f0.rs", 1));
            let quoted = format!("### src/f0.rs:1-{last} — ");
            assert!(*last < 900 && out.text.contains(&quoted), "{}", out.text);
            assert!(out.text.contains(&format!("\n{last}| lead {}\n", last - 1)));
            assert!(!out.text.contains(&format!("\n{}| ", last + 1)));
        }
    }

    #[test]
    fn a_skipped_range_is_not_quoted_and_nothing_to_quote_is_no_brief() {
        let leads = found(vec![chunk("src/a.rs", 5, 2), chunk("src/b.rs", 5, 2)], &[]);
        let out = brief(
            ASK,
            "",
            &leads,
            Some("staleness: old"),
            Limit::of(1),
            &|path, first, last| (path, first, last) == ("src/a.rs", 5, 6),
        )
        .unwrap();
        assert_eq!(out.paths, ["src/b.rs"]);
        assert!(
            out.text.contains("source.\nstaleness: old\n### src/b.rs"),
            "{}",
            out.text
        );
        assert_eq!(
            brief(ASK, "", &leads, None, Limit::of(1), &|_, _, _| true),
            None
        );
        assert_eq!(
            brief(ASK, "", &Leads::default(), None, Limit::of(1), &all),
            None
        );
        assert_eq!(brief(ASK, "", &leads, None, Limit::default(), &all), None);
    }
}
