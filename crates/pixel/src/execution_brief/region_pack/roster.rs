// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! The roster of a region pack: every code site of the symbols the pack is
//! about, one line each, for the sites no block of the brief shows.
//!
//! The pack shows a few usage sites in full and counts the rest in its header
//! (`8 usage block(s) of 49 code site(s)`). A count alone sends an agent back
//! to a text search for the other 41; the roster lists them instead, as
//! `path:line in function: `source``, production code before test code, as
//! many as the size limit allows, and says how many were left out and which
//! command lists them. A site is any line that names the symbol (a call, an
//! import, a type use, a comment), so the list says "code site", and the
//! command it gives is the text search that finds them all. A line under the header says how much of the count is
//! covered. The sites in test files are not in the count and not listed: the
//! pack names the tests.
//!
//! [`place`] is a pure function of the brief's text: it removes a roster it
//! placed before, finds the lines the blocks of the text show, and lists the
//! sites they miss. It runs on the pack's own text and again on the brief the
//! probes rewrote, whose blocks may show other lines.

use std::collections::{HashMap, HashSet};

/// What the roster blocks are called.
const TITLE: &str = "every other code site";
/// What the roster block's head starts with.
const HEAD: &str = "every other code site of ";
/// How the first roster block's head ends.
const HEAD_END: &str = " one line each)";
/// How a later roster block's head ends.
const CONTINUED: &str = ", continued";
/// What the coverage line under the header starts with.
const COVERAGE: &str = "code sites of ";
/// The header line of a region pack, after which the coverage line goes.
const PACK_HEADER: &str = "region pack — ";
/// Lines that close a brief and stay last.
const FOOTER_PREFIXES: &[&str] = &[
    "Answer from this context.",
    "These are the regions closest",
    "pack incomplete",
    "confidence:",
];
/// Characters of the source shown on one roster line.
const LINE_CHARS: usize = 160;
/// Characters of one roster block: a block is never cut across parts, so a
/// short one wastes little of a part it does not fill.
const CHUNK_CHARS: usize = 2_400;
/// Entries a roster holds at most.
pub(crate) const MAX_ENTRIES: usize = 200;

/// One site of the roster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) path: String,
    pub(crate) line: u64,
    /// The function that holds the site, when one does.
    pub(crate) func: Option<String>,
    /// The source line, when it could be read.
    pub(crate) text: Option<String>,
    /// The site sits in test code (an inline test module, a test function).
    pub(crate) test: bool,
    /// The code sites of the header's count this line stands for: one per
    /// searched name it holds.
    pub(crate) weight: usize,
    /// The file was read: the function is the one around the line, and the
    /// source is the file's. A line of a file past the read budget is the
    /// search's, unverified.
    pub(crate) read: bool,
}

/// The sites of the symbols a pack is about.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Roster {
    /// The symbols, in order.
    pub(crate) names: Vec<String>,
    /// Code sites: production first, then test code.
    pub(crate) entries: Vec<Entry>,
    /// Code sites found past [`MAX_ENTRIES`]: never listed, always counted.
    pub(crate) dropped: usize,
}

impl Roster {
    /// The roster of `entries`, ordered: production code, then test code;
    /// each file by file, in the order the files first appear. At most
    /// [`MAX_ENTRIES`] are kept; the code sites cut are still counted.
    pub(crate) fn new(names: Vec<String>, mut entries: Vec<Entry>) -> Self {
        // One file after another, in the order they were first found.
        let mut files: HashMap<String, usize> = HashMap::new();
        for entry in &entries {
            let next = files.len();
            files.entry(entry.path.clone()).or_insert(next);
        }
        entries.sort_by_key(|entry| (entry.test, files.get(&entry.path).copied(), entry.line));
        let dropped = entries
            .iter()
            .skip(MAX_ENTRIES)
            .map(|entry| entry.weight)
            .sum();
        entries.truncate(MAX_ENTRIES);
        Self {
            names,
            entries,
            dropped,
        }
    }

    /// Bytes the list takes when it lists every entry `wanted` accepts, and
    /// nothing when it accepts none.
    pub(crate) fn size_where(&self, wanted: impl Fn(&Entry) -> bool) -> usize {
        let names: usize = self.names.iter().map(|name| name.len() + 2).sum();
        let rows: usize = self
            .entries
            .iter()
            .filter(|entry| wanted(entry))
            .map(|entry| entry_line(entry, false).len() + 1)
            .sum();
        if rows == 0 && self.dropped == 0 {
            return 0;
        }
        // The coverage line, the heads of the blocks and the closing line.
        rows + 3 * (names + 140) + (rows / CHUNK_CHARS) * (names + 40)
    }

    /// Code sites the header counts.
    pub(crate) fn total(&self) -> usize {
        self.entries.iter().map(|entry| entry.weight).sum::<usize>() + self.dropped
    }
}

/// `text` as an inline code span: fenced by one backtick more than its
/// longest run of backticks, and padded when it starts or ends with one
/// (CommonMark).
pub(crate) fn code_span(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for ch in text.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(longest + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{text}{pad}{fence}")
}

/// A source line as a roster shows it: trimmed, control characters blanked
/// (one space each), at most [`LINE_CHARS`] characters. Spaces inside the
/// line are kept: the line is exact source.
pub(crate) fn source_line(line: &str) -> String {
    let clean: String = line
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let clean = clean.trim();
    if clean.chars().count() > LINE_CHARS {
        let head: String = clean.chars().take(LINE_CHARS).collect();
        format!("{head}…")
    } else {
        clean.to_string()
    }
}

/// The line of `entry`: with its source, or (`short`) only where it is.
fn entry_line(entry: &Entry, short: bool) -> String {
    let func = entry
        .func
        .as_deref()
        .map_or_else(String::new, |func| format!(" in {func}"));
    let test = if entry.test { " (test)" } else { "" };
    let unread = if entry.read { "" } else { " (file not read)" };
    let place = format!("{}:{}{func}{test}{unread}", entry.path, entry.line);
    match entry
        .text
        .as_deref()
        .filter(|text| !short && !text.is_empty())
    {
        Some(text) => format!("{place}: {}", code_span(text)),
        None => place,
    }
}

/// The `### path:a-b` place of a block head, when it names one.
fn head_place(line: &str) -> Option<(&str, u64, u64)> {
    let head = line.strip_prefix("### ")?;
    let place = head.split(" — ").next()?;
    let (path, range) = place.rsplit_once(':')?;
    if path.is_empty() {
        return None;
    }
    let (first, last) = range.split_once('-').unwrap_or((range, range));
    Some((path, first.parse().ok()?, last.parse().ok()?))
}

/// The number of a numbered source line (`N| text`).
fn line_number(line: &str) -> Option<u64> {
    let (number, _) = line.split_once('|')?;
    number.parse().ok()
}

/// The `(path, line)` pairs the blocks of `lines` show: the numbered lines of
/// each block, or the range its head names when it numbers none.
fn shown(lines: &[&str]) -> HashSet<(String, u64)> {
    let mut seen: HashSet<(String, u64)> = HashSet::new();
    let mut index = 0;
    while index < lines.len() {
        let Some((path, first, last)) = head_place(lines[index]) else {
            index += 1;
            continue;
        };
        let mut numbered = false;
        index += 1;
        while index < lines.len() && !lines[index].starts_with("### ") {
            if let Some(number) = line_number(lines[index]) {
                seen.insert((path.to_string(), number));
                numbered = true;
            }
            index += 1;
        }
        if !numbered && last >= first && last - first < 10_000 {
            seen.extend((first..=last).map(|number| (path.to_string(), number)));
        }
    }
    seen
}

/// Whether `line` is the head of a roster block [`place`] wrote.
fn is_roster_head(line: &str) -> bool {
    line.strip_prefix("### ").is_some_and(|head| {
        head.starts_with(HEAD) && (head.ends_with(HEAD_END) || head.ends_with(CONTINUED))
    })
}

/// Whether `line` is a line of a roster block: a site or the closing note.
fn is_roster_row(line: &str) -> bool {
    if line.starts_with("… ") && line.contains(" more site(s) not listed: ") {
        return true;
    }
    // `path:line`, then the end, a space or `: `.
    let Some((path, rest)) = line.split_once(':') else {
        return false;
    };
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    let after = &rest[digits..];
    !path.is_empty()
        && !path.starts_with("### ")
        && digits > 0
        && (after.is_empty() || after.starts_with(' ') || after.starts_with(": "))
}

/// Whether `line` is the coverage line [`place`] wrote.
fn is_coverage(line: &str) -> bool {
    line.starts_with(COVERAGE) && line.contains(&format!(" under \"{TITLE}\" at the end"))
}

/// `lines` without what [`place`] put there before: its coverage line and
/// its blocks, recognised by their exact shape.
fn strip<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(lines.len());
    let mut inside = false;
    for &line in lines {
        if line.starts_with("### ") {
            inside = is_roster_head(line);
            if inside {
                continue;
            }
        } else if inside && is_roster_row(line) {
            continue;
        } else {
            inside = false;
        }
        if !is_coverage(line) {
            out.push(line);
        }
    }
    out
}

/// Whether `text` is a region pack, or a brief made of one: it holds the
/// pack's header line.
pub(crate) fn is_pack(text: &str) -> bool {
    text.lines().any(|line| line.starts_with(PACK_HEADER))
}

/// The command that lists every site of the roster's names: a text search
/// for the names as words. A site is any line that names the symbol, which a
/// caller lookup would not all list. A word boundary is asked for only at an
/// edge that is a word character (`$el` has none before it), and the pattern
/// is quoted for a POSIX shell, a quote in a name kept.
fn commands(names: &[String]) -> String {
    let word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let words: Vec<String> = names
        .iter()
        .filter(|name| !name.is_empty())
        .map(|name| {
            let lead = if name.starts_with(word) { "\\b" } else { "" };
            let tail = if name.ends_with(word) { "\\b" } else { "" };
            format!("{lead}{}{tail}", regex::escape(name))
        })
        .collect();
    let pattern = match words.as_slice() {
        [] => return "`pixel search-content <name>`".to_string(),
        [one] => one.clone(),
        _ => format!("(?:{})", words.join("|")),
    };
    let quoted = format!("'{}'", pattern.replace('\'', "'\\''"));
    code_span(&format!("pixel search-content {quoted}"))
}

/// What a roster of `listed` entries (the `bool` is the short form) leaves
/// in the text: the coverage line and the roster blocks.
struct Section {
    coverage: String,
    blocks: Vec<String>,
}

fn section(
    roster: &Roster,
    in_blocks: usize,
    listed: &[(&Entry, bool)],
    left: &[&Entry],
) -> Section {
    let names = roster.names.join(", ");
    let listed_code: usize = listed.iter().map(|(entry, _)| entry.weight).sum();
    let left_code: usize = left.iter().map(|entry| entry.weight).sum::<usize>() + roster.dropped;
    let total = roster.total();
    let unread: usize = listed
        .iter()
        .map(|(entry, _)| *entry)
        .chain(left.iter().copied())
        .filter(|entry| !entry.read)
        .map(|entry| entry.weight)
        .sum();
    let unverified = if unread > 0 {
        format!(" ({unread} in files not read: unverified)")
    } else {
        String::new()
    };
    // A line that names two of the symbols stands for two sites: the count
    // of lines is said when it differs from the count of sites.
    let per_line = if listed.len() == listed_code {
        " one per line".to_string()
    } else {
        format!(" on {} line(s)", listed.len())
    };
    let mark = format!("{per_line} under \"{TITLE}\" at the end");
    let coverage = if left_code == 0 {
        format!(
            "{COVERAGE}{names}: all {total} shown, {in_blocks} in the blocks and {listed_code}{mark}{unverified}."
        )
    } else {
        format!(
            "{COVERAGE}{names}: {} of {total} shown, {in_blocks} in the blocks and {listed_code}{mark}{unverified}; {left_code} left out ({} lists them).",
            in_blocks + listed_code,
            commands(&roster.names),
        )
    };
    let mut rows: Vec<String> = listed
        .iter()
        .map(|(entry, short)| entry_line(entry, *short))
        .collect();
    if left_code > 0 {
        rows.push(format!(
            "… {left_code} more site(s) not listed: {} lists them.",
            commands(&roster.names)
        ));
    }
    let mut blocks: Vec<String> = Vec::new();
    // The head counts the lines that follow, not the sites they stand for.
    let mut current = format!("### {HEAD}{names} ({} more,{HEAD_END}", listed.len());
    let mut body = 0;
    for row in rows {
        if body > 0 && current.len() + 1 + row.len() > CHUNK_CHARS {
            blocks.push(std::mem::replace(
                &mut current,
                format!("### {HEAD}{names}{CONTINUED}"),
            ));
            body = 0;
        }
        current.push('\n');
        current.push_str(&row);
        body += 1;
    }
    if body > 0 {
        blocks.push(current);
    }
    Section { coverage, blocks }
}

/// `text` (a region pack, or the brief made of one) with its roster: the
/// coverage line under the pack's header and one line per site no block of
/// the text shows, before the closing lines, as many as `fits` accepts.
/// Production code is listed first; a test site is shortened to its place
/// when its source does not fit. A roster placed before is replaced. The text
/// comes back without a roster when every site is shown, when it holds no
/// pack header, or when not even the coverage line fits.
pub(crate) fn place(text: &str, roster: &Roster, fits: &dyn Fn(&str) -> bool) -> String {
    if !is_pack(text) {
        return text.to_string();
    }
    let all: Vec<&str> = text.split('\n').collect();
    let lines = strip(&all);
    let base = lines.join("\n");
    let Some(header) = lines.iter().position(|line| line.starts_with(PACK_HEADER)) else {
        return base;
    };
    let shown = shown(&lines);
    let is_shown = |entry: &Entry| shown.contains(&(entry.path.clone(), entry.line));
    let in_blocks: usize = roster
        .entries
        .iter()
        .filter(|entry| is_shown(entry))
        .map(|entry| entry.weight)
        .sum();
    let missing: Vec<&Entry> = roster
        .entries
        .iter()
        .filter(|entry| !is_shown(entry))
        .collect();
    if roster.dropped == 0 && missing.is_empty() {
        return base;
    }
    let footer = lines
        .iter()
        .rposition(|line| {
            !line.is_empty()
                && !FOOTER_PREFIXES
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
        })
        .map_or(0, |index| index + 1);
    // The first `full` missing entries with their source, the `short` after
    // them (test sites) with their place only.
    let render = |full: usize, short: usize| -> String {
        let listed: Vec<(&Entry, bool)> = missing[..full]
            .iter()
            .map(|entry| (*entry, false))
            .chain(
                missing[full..full + short]
                    .iter()
                    .map(|entry| (*entry, true)),
            )
            .collect();
        let left: Vec<&Entry> = missing[full + short..].to_vec();
        let section = section(roster, in_blocks, &listed, &left);
        let mut out: Vec<&str> = Vec::with_capacity(lines.len() + section.blocks.len() + 1);
        out.extend(&lines[..=header]);
        out.push(&section.coverage);
        out.extend(&lines[header + 1..footer]);
        out.extend(section.blocks.iter().map(String::as_str));
        out.extend(&lines[footer..]);
        out.join("\n")
    };
    // Every rendering carries the line that says what was left out, so the
    // largest count that fits, found by bisection, is the answer.
    let largest = |most: usize, fits_with: &dyn Fn(usize) -> bool| -> Option<usize> {
        if !fits_with(0) {
            return None;
        }
        let (mut low, mut high) = (0, most);
        while low < high {
            let middle = (low + high).div_ceil(2);
            if fits_with(middle) {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        Some(low)
    };
    let Some(full) = largest(missing.len(), &|full| fits(&render(full, 0))) else {
        return base;
    };
    // Test sites come last: those whose source does not fit keep their place.
    let short = if missing.get(full).is_some_and(|entry| entry.test) {
        largest(missing.len() - full, &|short| fits(&render(full, short))).unwrap_or(0)
    } else {
        0
    };
    render(full, short)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, line: u64, func: Option<&str>, text: &str, test: bool) -> Entry {
        Entry {
            path: path.to_string(),
            line,
            func: func.map(ToString::to_string),
            text: Some(text.to_string()),
            test,
            weight: 1,
            read: true,
        }
    }

    fn pack(blocks: &str) -> String {
        format!(
            "[PIXEL:BRIEF]\nregion pack — searched check in the symbol graph: 1 definition(s), 1 usage block(s) of 3 code site(s) found.\n{blocks}\nAnswer from this context. Use a tool only if something you need is not shown above."
        )
    }

    fn roster() -> Roster {
        Roster::new(
            vec!["check".to_string()],
            vec![
                entry("src/a.ts", 10, Some("run"), "check(path);", false),
                entry("src/a.rs", 40, Some("works_test"), "check(\"x\");", true),
                entry(
                    "src/b.ts",
                    7,
                    Some("gate"),
                    "if (!check(`a`)) return;",
                    false,
                ),
                entry("src/c.ts", 3, None, "check(other);", false),
            ],
        )
    }

    #[test]
    fn code_span_should_fence_one_backtick_longer_than_the_longest_run() {
        assert_eq!(code_span("check(path)"), "`check(path)`");
        assert_eq!(code_span("a `b` c"), "``a `b` c``");
        assert_eq!(code_span("x ``y`` z"), "```x ``y`` z```");
        assert_eq!(code_span("`tpl`"), "`` `tpl` ``");
    }

    #[test]
    fn source_line_should_trim_blank_controls_and_cut_long_lines() {
        assert_eq!(source_line("   let a\t= 1;  "), "let a = 1;");
        // The source is exact: runs of spaces inside the line stay.
        assert_eq!(source_line("  x  =  \"a  b\";"), "x  =  \"a  b\";");
        let long = "x".repeat(LINE_CHARS + 20);
        let cut = source_line(&long);
        assert_eq!(cut.chars().count(), LINE_CHARS + 1);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn the_roster_should_list_every_site_no_block_shows_code_first() {
        let text = pack(
            "### src/a.ts:8-12 — check usage in run\n8| a\n9| b\n10| check(path);\n11| c\n12| d",
        );
        let placed = place(&text, &roster(), &|_| true);
        let lines: Vec<&str> = placed.lines().collect();
        assert_eq!(
            lines[2],
            "code sites of check: all 4 shown, 1 in the blocks and 3 one per line under \"every other code site\" at the end."
        );
        let at = lines
            .iter()
            .position(|line| line.starts_with("### every other code site of check"))
            .expect("a roster block");
        assert_eq!(
            lines[at],
            "### every other code site of check (3 more, one line each)"
        );
        assert_eq!(
            lines[at + 1],
            "src/b.ts:7 in gate: ``if (!check(`a`)) return;``"
        );
        assert_eq!(lines[at + 2], "src/c.ts:3: `check(other);`");
        assert_eq!(
            lines[at + 3],
            "src/a.rs:40 in works_test (test): `check(\"x\");`"
        );
        assert!(lines[at + 4].starts_with("Answer from this context."));
        assert!(
            !placed.contains("src/a.ts:10 in run"),
            "a shown site is not listed"
        );
    }

    #[test]
    fn placing_twice_should_give_the_same_text_and_follow_the_blocks_left() {
        let text = pack(
            "### src/a.ts:8-12 — check usage in run\n8| a\n9| b\n10| check(path);\n11| c\n12| d",
        );
        let once = place(&text, &roster(), &|_| true);
        assert_eq!(place(&once, &roster(), &|_| true), once);
        // A later stage dropped the usage block: its site is listed now.
        let dropped = once.replace(
            "### src/a.ts:8-12 — check usage in run\n8| a\n9| b\n10| check(path);\n11| c\n12| d\n",
            "",
        );
        let again = place(&dropped, &roster(), &|_| true);
        assert!(
            again.contains("src/a.ts:10 in run: `check(path);`"),
            "{again}"
        );
        assert!(again.contains("all 4 shown, 0 in the blocks and 4 one per line"));
    }

    #[test]
    fn a_tight_limit_should_keep_code_first_shorten_tests_and_name_the_command() {
        let text = pack("### src/z.ts:1-1 — other\n1| z");
        // No room for the source of the test site: its place stays.
        let placed = place(&text, &roster(), &|text| !text.contains("check(\"x\")"));
        assert!(
            placed.contains("src/a.rs:40 in works_test (test)\n"),
            "{placed}"
        );
        assert!(placed.contains("src/c.ts:3: `check(other);`"));
        // Room for one site: the first code site, and the line that says what
        // was left out and how to list it.
        let one = |text: &str| text.lines().filter(|line| line.starts_with("src/")).count() <= 1;
        let small = place(&text, &roster(), &one);
        assert!(
            small.contains("src/a.ts:10 in run: `check(path);`"),
            "{small}"
        );
        assert!(!small.contains("src/b.ts:7"));
        assert!(
            small.contains(
                "… 3 more site(s) not listed: `pixel search-content '\\bcheck\\b'` lists them."
            ),
            "{small}"
        );
        assert!(
            small.contains("code sites of check: 1 of 4 shown, 0 in the blocks and 1 one per line")
        );
        assert!(small.contains("3 left out (`pixel search-content '\\bcheck\\b'` lists them)"));
    }

    #[test]
    fn nothing_should_be_placed_when_every_code_site_is_shown_or_nothing_fits() {
        let text = pack(
            "### src/a.ts:10-10 — run\n10| check(path);\n### src/b.ts:7-7 — gate\n7| x\n### src/c.ts:1-5 — whole\n### src/a.rs:40-40 — works_test\n40| check(\"x\");",
        );
        assert_eq!(place(&text, &roster(), &|_| true), text);
        let open = pack("### src/z.ts:1-1 — other\n1| z");
        assert_eq!(
            place(&open, &roster(), &|text| text.len() <= open.len()),
            open
        );
        let no_pack = "[PIXEL:BRIEF]\n### src/z.ts:1-1 — other\n1| z";
        assert_eq!(place(no_pack, &roster(), &|_| true), no_pack);
    }

    #[test]
    fn placing_should_leave_lines_it_did_not_write_and_read_paths_with_spaces() {
        // A line of another block that starts like the coverage line, and a
        // block whose path holds a space.
        let text = pack(
            "### my dir/src/a.ts:9-11 — check usage in run\n9| a\n10| check(path);\n11| b\n### notes\ncode sites of check: written by hand",
        );
        let placed = place(&text, &roster(), &|_| true);
        assert!(
            placed.contains("code sites of check: written by hand"),
            "{placed}"
        );
        assert!(
            placed.contains("src/a.ts:10 in run: `check(path);`"),
            "{placed}"
        );
        let roster = Roster::new(
            vec!["check".to_string()],
            vec![entry(
                "my dir/src/a.ts",
                10,
                Some("run"),
                "check(path);",
                false,
            )],
        );
        assert_eq!(
            place(&text, &roster, &|_| true),
            text,
            "the spaced path is shown"
        );
        // Not a pack: nothing is touched, not even a line shaped like a roster's.
        let other =
            "[PIXEL:BRIEF]\n### every other code site of check (1 more, one line each)\nsrc/a.ts:1";
        assert_eq!(place(other, &roster, &|_| true), other);
    }

    #[test]
    fn an_unread_file_should_be_said_unverified() {
        let mut lone = entry("src/far.ts", 3, None, "check(x);", false);
        lone.read = false;
        let roster = Roster::new(vec!["check".to_string()], vec![lone]);
        let placed = place(&pack(""), &roster, &|_| true);
        assert!(
            placed.contains("src/far.ts:3 (file not read): `check(x);`"),
            "{placed}"
        );
        assert!(
            placed.contains("(1 in files not read: unverified)"),
            "{placed}"
        );
    }

    #[test]
    fn a_long_roster_should_be_cut_into_blocks_a_part_can_hold() {
        let entries: Vec<Entry> = (1..=60)
            .map(|line| {
                entry(
                    "src/many.ts",
                    line,
                    Some("caller"),
                    &"check(x); ".repeat(8),
                    false,
                )
            })
            .collect();
        let roster = Roster::new(vec!["check".to_string()], entries);
        let placed = place(&pack(""), &roster, &|_| true);
        let heads: Vec<&str> = placed
            .lines()
            .filter(|line| line.starts_with("### "))
            .collect();
        assert!(heads.len() > 1, "{heads:?}");
        assert_eq!(heads[1], "### every other code site of check, continued");
        for block in placed.split("\n### ").skip(1) {
            assert!(block.len() <= CHUNK_CHARS, "{}", block.len());
        }
        assert_eq!(
            placed
                .lines()
                .filter(|line| line.starts_with("src/many.ts:"))
                .count(),
            60
        );
    }

    #[test]
    fn the_command_should_bound_only_word_edges_and_quote_for_the_shell() {
        let names = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            commands(&names(&["check"])),
            "`pixel search-content '\\bcheck\\b'`"
        );
        assert_eq!(
            commands(&names(&["$el", "run$"])),
            "`pixel search-content '(?:\\$el\\b|\\brun\\$)'`"
        );
        assert_eq!(
            commands(&names(&["it's"])),
            "`pixel search-content '\\bit'\\''s\\b'`"
        );
    }

    #[test]
    fn the_head_should_count_the_lines_listed_not_the_sites_they_stand_for() {
        let mut twice = entry("src/b.ts", 7, Some("gate"), "check(check(a));", false);
        twice.weight = 2;
        let roster = Roster::new(
            vec!["check".to_string()],
            vec![twice, entry("src/c.ts", 3, None, "check(b);", false)],
        );
        let placed = place(&pack(""), &roster, &|_| true);
        assert!(
            placed.contains("### every other code site of check (2 more, one line each)"),
            "{placed}"
        );
        assert!(
            placed.contains("all 3 shown, 0 in the blocks and 3 on 2 line(s) under"),
            "{placed}"
        );
    }

    #[test]
    fn sites_past_the_cap_should_still_be_counted_and_said_left_out() {
        let entries: Vec<Entry> = (1..=(MAX_ENTRIES as u64 + 5))
            .map(|line| entry("src/many.ts", line, None, "check();", false))
            .collect();
        let roster = Roster::new(vec!["check".to_string()], entries);
        assert_eq!(roster.entries.len(), MAX_ENTRIES);
        assert_eq!(roster.dropped, 5);
        let placed = place(&pack(""), &roster, &|_| true);
        assert!(placed.contains(&format!("{MAX_ENTRIES} of {} shown", MAX_ENTRIES + 5)));
        assert!(placed.contains(
            "… 5 more site(s) not listed: `pixel search-content '\\bcheck\\b'` lists them."
        ));
    }
}
