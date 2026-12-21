// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! The search the scripts did with `rg`: every non-hidden, non-ignored file of
//! the working tree, in the order `rg --sort path` walks it (path component by
//! component), searched line by line. Binary files (a NUL byte) are skipped.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::rc::Rc;

use ignore::WalkBuilder;

use super::Ctx;
use super::text::splitlines_owned;

/// Bytes of a file that is searched; `rg` has no limit, a generated bundle
/// must not stop the walk.
const MAX_SEARCH_BYTES: u64 = 16_777_216; // 16 MiB
/// Bytes of a file whose lines are quoted.
const MAX_READ_BYTES: u64 = 67_108_864; // 64 MiB
/// Bytes of searched text kept for the next search of the run.
const MAX_CACHED_BYTES: usize = 100_663_296; // 96 MiB

/// A line that matched: the 1-based line as `rg -n` prints it.
#[derive(Clone)]
pub(super) struct Hit {
    pub(super) path: String,
    pub(super) line: usize,
    pub(super) text: String,
}

/// The lines of a searched file, and the same lines lowercased once asked.
pub(super) struct Doc {
    rows: Vec<String>,
    lower: OnceCell<Vec<String>>,
}

impl Doc {
    fn lower(&self) -> &[String] {
        self.lower
            .get_or_init(|| self.rows.iter().map(|row| row.to_lowercase()).collect())
    }
}

pub(super) struct Walk<'a, 'b> {
    ctx: &'a Ctx<'b>,
    paths: Option<Vec<String>>,
    /// Complete single-page counts can supply the rare seed lines in this walk.
    counted: HashMap<(String, Vec<String>), Vec<Hit>>,
    docs: HashMap<String, Option<Rc<Doc>>>,
    cached: usize,
    /// Where `cached` stops growing; a field so a test sets a small one.
    cache_cap: usize,
    lines: HashMap<String, Rc<Vec<String>>>,
}

/// Map extension suffixes (`.rs`, `.py`) to `Request::Search` globs (`*.rs`).
fn ext_globs(exts: &[&str]) -> Vec<String> {
    exts.iter().map(|ext| format!("*{ext}")).collect()
}

/// Initial page size when `count_ci` tries a single combined daemon query.
const DAEMON_COUNT_CAP: usize = 500;
/// Page size when `count_ci` counts one needle across daemon pages.
const DAEMON_COUNT_PAGE: usize = 1_000;
/// Page size when a filtered regex search fetches candidate lines from the
/// warm daemon before applying a caller predicate.
const DAEMON_FILTERED_CAP: usize = 400;

/// Result of querying the warm daemon for a search operation.
enum DaemonOutcome<T> {
    /// Complete answer within the requested limit or exhausted search.
    Done(T),
    /// The step deadline expired before the search completed.
    TimedOut,
    /// No daemon answered or pagination could not advance; run local walk.
    Fallback,
}

impl<'a, 'b> Walk<'a, 'b> {
    pub(super) fn new(ctx: &'a Ctx<'b>) -> Self {
        Self {
            ctx,
            paths: None,
            counted: HashMap::new(),
            docs: HashMap::new(),
            cached: 0,
            cache_cap: MAX_CACHED_BYTES,
            lines: HashMap::new(),
        }
    }

    /// The lines of `path` as the scripts' `read` gives them (`splitlines`);
    /// empty when it cannot be read.
    pub(super) fn lines(&mut self, path: &str) -> Rc<Vec<String>> {
        if let Some(found) = self.lines.get(path) {
            return Rc::clone(found);
        }
        let rows = Rc::new(
            self.ctx
                .read(path, MAX_READ_BYTES)
                .map_or_else(Vec::new, |text| splitlines_owned(&text)),
        );
        self.lines.insert(path.to_owned(), Rc::clone(&rows));
        rows
    }

    /// The files of the tree, in walking order. `None` when the clock ran out.
    fn walk(&mut self) -> Option<Vec<String>> {
        if let Some(paths) = &self.paths {
            return Some(paths.clone());
        }
        let root = self.ctx.root();
        let walker = WalkBuilder::new(root).sort_by_file_path(Ord::cmp).build();
        let mut paths = Vec::new();
        for entry in walker.flatten() {
            if self.ctx.timed_out() {
                return None;
            }
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            if let Some(relative) = entry
                .path()
                .strip_prefix(root)
                .ok()
                .and_then(|path| path.to_str())
            {
                paths.push(relative.to_owned());
            }
        }
        self.paths = Some(paths.clone());
        Some(paths)
    }

    /// The files whose name ends in one of `exts`.
    pub(super) fn files(&mut self, exts: &[&str]) -> Option<Vec<String>> {
        Some(
            self.walk()?
                .into_iter()
                .filter(|path| exts.iter().any(|ext| path.ends_with(ext)))
                .collect(),
        )
    }

    fn doc(&mut self, path: &str) -> Option<Rc<Doc>> {
        if let Some(found) = self.docs.get(path) {
            return found.clone();
        }
        let text = self
            .ctx
            .read(path, MAX_SEARCH_BYTES)
            .filter(|text| !text.contains('\0'));
        let found = text.as_ref().map(|text| {
            let mut rows: Vec<String> = text
                .split('\n')
                .map(|row| row.strip_suffix('\r').unwrap_or(row).to_owned())
                .collect();
            if text.ends_with('\n') {
                rows.pop();
            }
            Rc::new(Doc {
                rows,
                lower: OnceCell::new(),
            })
        });
        let size = text.map_or(0, |text| text.len());
        if self.cached + size <= self.cache_cap {
            self.cached += size;
            self.docs.insert(path.to_owned(), found.clone());
        }
        found
    }

    /// The lines of the files ending in `exts` that `matches(path, line)`,
    /// at most `limit` of them. `None` when the clock ran out.
    pub(super) fn grep(
        &mut self,
        exts: &[&str],
        limit: usize,
        matches: &dyn Fn(&str, &str) -> bool,
    ) -> Option<Vec<Hit>> {
        let mut hits = Vec::new();
        for path in self.files(exts)? {
            if self.ctx.timed_out() {
                return None;
            }
            let Some(doc) = self.doc(&path) else {
                continue;
            };
            for (i, row) in doc.rows.iter().enumerate() {
                if matches(&path, row) {
                    hits.push(Hit {
                        path: path.clone(),
                        line: i + 1,
                        text: row.clone(),
                    });
                    if hits.len() >= limit {
                        return Some(hits);
                    }
                }
            }
        }
        Some(hits)
    }

    fn daemon_grep_regex(
        &self,
        limit: usize,
        pattern: &str,
        globs: &[String],
        matches: &dyn Fn(&str, &str) -> bool,
    ) -> DaemonOutcome<Vec<Hit>> {
        let mut fetch = limit.saturating_mul(16).clamp(1, DAEMON_FILTERED_CAP);
        let mut hits = Vec::new();
        let mut offset = 0;
        loop {
            if self.ctx.timed_out() {
                return DaemonOutcome::TimedOut;
            }
            let Some(page) = self.ctx.search_page(pattern, globs, fetch, offset) else {
                return if self.ctx.timed_out() {
                    DaemonOutcome::TimedOut
                } else {
                    DaemonOutcome::Fallback
                };
            };
            for (path, line, text) in page.matches {
                if matches(&path, &text) {
                    hits.push(Hit { path, line, text });
                    if hits.len() >= limit {
                        return DaemonOutcome::Done(hits);
                    }
                }
            }
            if !page.truncated {
                return DaemonOutcome::Done(hits);
            }
            if self.ctx.timed_out() {
                return DaemonOutcome::TimedOut;
            }
            let Some(next) = page.next_offset.filter(|&next| next > offset) else {
                return DaemonOutcome::Fallback;
            };
            offset = next;
            fetch = fetch.saturating_mul(2).min(DAEMON_FILTERED_CAP);
        }
    }

    fn daemon_files_matching_regex(
        &self,
        limit: usize,
        pattern: &str,
        globs: &[String],
        matches: &dyn Fn(&str) -> bool,
    ) -> DaemonOutcome<Vec<String>> {
        let mut fetch = limit.saturating_mul(4).clamp(1, DAEMON_FILTERED_CAP);
        let mut found = Vec::new();
        let mut offset = 0;
        loop {
            if self.ctx.timed_out() {
                return DaemonOutcome::TimedOut;
            }
            let Some(page) = self.ctx.search_page(pattern, globs, fetch, offset) else {
                return if self.ctx.timed_out() {
                    DaemonOutcome::TimedOut
                } else {
                    DaemonOutcome::Fallback
                };
            };
            for (path, _, text) in page.matches {
                if matches(&text) && !found.contains(&path) {
                    found.push(path);
                    if found.len() >= limit {
                        return DaemonOutcome::Done(found);
                    }
                }
            }
            if !page.truncated {
                return DaemonOutcome::Done(found);
            }
            if self.ctx.timed_out() {
                return DaemonOutcome::TimedOut;
            }
            let Some(next) = page.next_offset.filter(|&next| next > offset) else {
                return DaemonOutcome::Fallback;
            };
            offset = next;
            fetch = fetch.saturating_mul(2).min(DAEMON_FILTERED_CAP);
        }
    }

    fn daemon_grep_ci(
        &self,
        limit: usize,
        pattern: &str,
        globs: &[String],
    ) -> DaemonOutcome<Vec<Hit>> {
        let mut hits = Vec::new();
        let mut offset = 0;
        loop {
            if self.ctx.timed_out() {
                return DaemonOutcome::TimedOut;
            }
            let remaining = limit - hits.len();
            let Some(page) = self.ctx.search_page(pattern, globs, remaining, offset) else {
                return if self.ctx.timed_out() {
                    DaemonOutcome::TimedOut
                } else {
                    DaemonOutcome::Fallback
                };
            };
            for (path, line, text) in page.matches {
                hits.push(Hit { path, line, text });
                if hits.len() >= limit {
                    return DaemonOutcome::Done(hits);
                }
            }
            if !page.truncated {
                return DaemonOutcome::Done(hits);
            }
            if self.ctx.timed_out() {
                return DaemonOutcome::TimedOut;
            }
            let Some(next) = page.next_offset.filter(|&next| next > offset) else {
                return DaemonOutcome::Fallback;
            };
            offset = next;
        }
    }

    fn daemon_count_needle(&mut self, needle: &str, globs: &[String]) -> DaemonOutcome<usize> {
        let pattern = format!("(?i){}", regex::escape(needle));
        let mut total = 0_usize;
        let mut offset = 0_usize;
        loop {
            if self.ctx.timed_out() {
                return DaemonOutcome::TimedOut;
            }
            // A byte-limited page can contain very few rows. Only an exhausted
            // search gives an exact frequency for seed selection and IDF.
            let Some(page) = self
                .ctx
                .search_page(&pattern, globs, DAEMON_COUNT_PAGE, offset)
            else {
                return if self.ctx.timed_out() {
                    DaemonOutcome::TimedOut
                } else {
                    DaemonOutcome::Fallback
                };
            };
            total += page.matches.len();
            if !page.truncated {
                // Keep at most eight daemon pages. A truncated prefix or a final
                // page on its own cannot answer a subsequent seed query.
                const MAX_PAGES: usize = 8;
                if offset == 0 && self.counted.len() < MAX_PAGES {
                    let hits = page
                        .matches
                        .into_iter()
                        .map(|(path, line, text)| Hit { path, line, text })
                        .collect();
                    self.counted.insert((pattern, globs.to_vec()), hits);
                }
                return DaemonOutcome::Done(total);
            }
            if self.ctx.timed_out() {
                return DaemonOutcome::TimedOut;
            }
            let Some(next) = page.next_offset.filter(|&next| next > offset) else {
                return DaemonOutcome::Fallback;
            };
            offset = next;
        }
    }

    fn daemon_count_ci(
        &mut self,
        needles: &[String],
        alternatives: &[String],
        globs: &[String],
    ) -> DaemonOutcome<Vec<usize>> {
        // Fast path: when every match across all needles fits in one untruncated
        // page (neither row-limited nor 64 KiB byte-capped), one RPC is exact.
        // If that combined page truncates, a common term could crowd out a rare
        // term, so re-query each needle individually.
        if needles.len() > 1 {
            if self.ctx.timed_out() {
                return DaemonOutcome::TimedOut;
            }
            let pattern = format!("(?i)({})", alternatives.join("|"));
            let Some(page) = self.ctx.search_page(&pattern, globs, DAEMON_COUNT_CAP, 0) else {
                return if self.ctx.timed_out() {
                    DaemonOutcome::TimedOut
                } else {
                    DaemonOutcome::Fallback
                };
            };
            if !page.truncated {
                let mut totals = vec![0; needles.len()];
                for (_, _, text) in page.matches {
                    let lower = text.to_lowercase();
                    for (count, needle) in totals.iter_mut().zip(needles) {
                        *count += usize::from(lower.contains(needle.as_str()));
                    }
                }
                return DaemonOutcome::Done(totals);
            }
        }
        let mut cached: HashMap<&str, usize> = HashMap::new();
        let mut totals = Vec::with_capacity(needles.len());
        for needle in needles {
            if let Some(&count) = cached.get(needle.as_str()) {
                totals.push(count);
                continue;
            }
            match self.daemon_count_needle(needle, globs) {
                DaemonOutcome::Done(count) => {
                    cached.insert(needle.as_str(), count);
                    totals.push(count);
                }
                DaemonOutcome::TimedOut => return DaemonOutcome::TimedOut,
                DaemonOutcome::Fallback => return DaemonOutcome::Fallback,
            }
        }
        DaemonOutcome::Done(totals)
    }

    /// Search files ending in `exts` for regex `pattern`, filtered by
    /// `matches`, using the warm daemon's trigram index when available and
    /// falling back to the local tree walk otherwise.
    pub(super) fn grep_regex(
        &mut self,
        exts: &[&str],
        limit: usize,
        pattern: &str,
        matches: &dyn Fn(&str, &str) -> bool,
    ) -> Option<Vec<Hit>> {
        if limit == 0 {
            return Some(Vec::new());
        }
        let globs = ext_globs(exts);
        match self.daemon_grep_regex(limit, pattern, &globs, matches) {
            DaemonOutcome::Done(hits) => Some(hits),
            DaemonOutcome::TimedOut => None,
            DaemonOutcome::Fallback => self.grep(exts, limit, matches),
        }
    }

    /// `rg -l` backed by the warm daemon's trigram index for `pattern` when
    /// available, falling back to [`Self::files_matching`] otherwise.
    pub(super) fn files_matching_regex(
        &mut self,
        exts: &[&str],
        limit: usize,
        pattern: &str,
        matches: &dyn Fn(&str) -> bool,
    ) -> Option<Vec<String>> {
        if limit == 0 {
            return Some(Vec::new());
        }
        let globs = ext_globs(exts);
        match self.daemon_files_matching_regex(limit, pattern, &globs, matches) {
            DaemonOutcome::Done(found) => Some(found),
            DaemonOutcome::TimedOut => None,
            DaemonOutcome::Fallback => self.files_matching(exts, limit, matches),
        }
    }

    /// `rg -i -F needle`: the lines that hold `needle` (lowercase) in any case.
    pub(super) fn grep_ci(
        &mut self,
        exts: &[&str],
        limit: usize,
        needle: &str,
    ) -> Option<Vec<Hit>> {
        if limit == 0 {
            return Some(Vec::new());
        }
        let pattern = format!("(?i){}", regex::escape(needle));
        let globs = ext_globs(exts);
        if let Some(hits) = self.counted.get(&(pattern.clone(), globs.clone())) {
            return Some(hits.iter().take(limit).cloned().collect());
        }
        match self.daemon_grep_ci(limit, &pattern, &globs) {
            DaemonOutcome::Done(hits) => return Some(hits),
            DaemonOutcome::TimedOut => return None,
            DaemonOutcome::Fallback => {}
        }
        let mut hits = Vec::new();
        for path in self.files(exts)? {
            if self.ctx.timed_out() {
                return None;
            }
            let Some(doc) = self.doc(&path) else {
                continue;
            };
            for (i, row) in doc.lower().iter().enumerate() {
                if row.contains(needle) {
                    hits.push(Hit {
                        path: path.clone(),
                        line: i + 1,
                        text: doc.rows[i].clone(),
                    });
                    if hits.len() >= limit {
                        return Some(hits);
                    }
                }
            }
        }
        Some(hits)
    }

    /// Count matching lines for every lowercase literal via the warm daemon
    /// when one is serving, falling back to a single local walk.
    pub(super) fn count_ci(&mut self, exts: &[&str], needles: &[String]) -> Option<Vec<usize>> {
        if needles.is_empty() {
            return Some(Vec::new());
        }
        let alternatives: Vec<_> = needles.iter().map(|s| regex::escape(s)).collect();
        let globs = ext_globs(exts);
        match self.daemon_count_ci(needles, &alternatives, &globs) {
            DaemonOutcome::Done(totals) => return Some(totals),
            DaemonOutcome::TimedOut => return None,
            DaemonOutcome::Fallback => {}
        }
        let mut totals = vec![0; needles.len()];
        // Negative filter only. A single regex match cannot credit overlapping
        // terms, and each term counts at most once per line. If compilation
        // exceeds the regex size limit, keep the same literal comparisons.
        let any = regex::Regex::new(&alternatives.join("|")).ok();
        for path in self.files(exts)? {
            if self.ctx.timed_out() {
                return None;
            }
            let Some(doc) = self.doc(&path) else {
                continue;
            };
            for row in doc.lower() {
                if any.as_ref().is_some_and(|pattern| !pattern.is_match(row)) {
                    continue;
                }
                for (count, needle) in totals.iter_mut().zip(needles) {
                    *count += usize::from(row.contains(needle));
                }
            }
        }
        Some(totals)
    }

    /// `rg -l`: the first `limit` files with a line that `matches`.
    pub(super) fn files_matching(
        &mut self,
        exts: &[&str],
        limit: usize,
        matches: &dyn Fn(&str) -> bool,
    ) -> Option<Vec<String>> {
        let mut found = Vec::new();
        for path in self.files(exts)? {
            if self.ctx.timed_out() {
                return None;
            }
            if let Some(doc) = self.doc(&path)
                && doc.rows.iter().any(|row| matches(row))
            {
                found.push(path);
                if found.len() >= limit {
                    break;
                }
            }
        }
        Some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::super::graph::testing::FakeGraph;
    use super::*;
    use serde_json::json;
    use std::time::{Duration, Instant};

    #[test]
    fn counts_should_include_overlapping_literals_once_per_line_even_without_cache() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            ("a.js", "Payload payload PAY\nPAY\r\nÉchec a.b\n"),
            ("b.json", "payload axb\n"),
            ("c.js", "payload\0binary"),
            ("d.md", "payload"),
        ] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let ctx = Ctx::new(dir.path(), "", "", Instant::now() + Duration::from_secs(5));
        let mut walk = Walk::new(&ctx);
        walk.cache_cap = 0;
        let needles = ["pay", "payload", "load", "échec", "a.b", "absent"].map(str::to_owned);
        assert_eq!(
            walk.count_ci(&[".js", ".json"], &needles),
            Some(vec![3, 2, 2, 1, 1, 0])
        );
    }

    #[test]
    fn the_byte_limits_are_16_64_and_96_mebibytes() {
        assert_eq!(MAX_SEARCH_BYTES, 16 * 1024 * 1024);
        assert_eq!(MAX_READ_BYTES, 64 * 1024 * 1024);
        assert_eq!(MAX_CACHED_BYTES, 96 * 1024 * 1024);
    }

    #[test]
    fn a_searched_file_is_kept_while_the_cache_cap_is_not_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        // Sizes against a cap of 10: 6 fits (6 held), 6 does not (12), 4 fits
        // exactly (10 held), 1 does not (11).
        for (name, text) in [("a", "aaaaaa"), ("b", "bbbbbb"), ("c", "cccc"), ("d", "d")] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let ctx = Ctx::new(
            dir.path(),
            "p",
            "b",
            Instant::now() + Duration::from_secs(30),
        );
        let mut walk = Walk::new(&ctx);
        walk.cache_cap = 10;
        let kept = |walk: &mut Walk, name: &str| {
            let first = walk.doc(name).unwrap();
            let second = walk.doc(name).unwrap();
            Rc::ptr_eq(&first, &second)
        };
        assert!(kept(&mut walk, "a"));
        assert!(!kept(&mut walk, "b"), "6 + 6 is over the cap");
        assert!(kept(&mut walk, "c"), "6 + 4 is exactly the cap");
        assert!(!kept(&mut walk, "d"), "10 + 1 is over the cap");
    }

    #[test]
    fn walk_prefers_warm_daemon_search_for_grep_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = FakeGraph::serve(dir.path(), |request| {
            assert_eq!(request["op"], "search");
            assert_eq!(request["stale_ok"], json!(true));
            json!({
                "matches": [
                    {"path": "src/err.rs", "line": 7, "text": "bail!(\"timeout exceeded\")"},
                    {"path": "src/other.rs", "line": 3, "text": "let timeout = 5;"}
                ],
                "truncated": false
            })
        });
        let ctx = Ctx::new(
            dir.path(),
            "p",
            "b",
            Instant::now() + Duration::from_secs(15),
        );
        let mut walk = Walk::new(&ctx);
        let ci = walk.grep_ci(&[".rs"], 10, "timeout").unwrap();
        assert_eq!(ci.len(), 2);
        assert_eq!(ci[0].path, "src/err.rs");
        assert_eq!(
            walk.count_ci(&[".rs"], &["timeout".to_owned()]).unwrap(),
            vec![2]
        );
        let filtered = walk
            .grep_regex(&[".rs"], 5, "timeout", &|_, line| line.contains("bail!"))
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].line, 7);
        let files = walk
            .files_matching_regex(&[".rs"], 5, "timeout", &|line| line.contains("bail!"))
            .unwrap();
        assert_eq!(files, vec!["src/err.rs".to_owned()]);
        assert_eq!(daemon.requests().len(), 4);
    }

    #[test]
    fn grep_regex_paginates_on_byte_cap_truncation_with_fewer_rows_than_limit() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = FakeGraph::serve(dir.path(), |request| {
            let offset = request
                .get("offset")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            match offset {
                0 => json!({
                    // Fewer rows than requested limit (16), simulating the 64 KiB byte cap.
                    "matches": [
                        {"path": "tests/a_test.rs", "line": 1, "text": "assert_eq!(msg, \"invalid invoice amount\")"},
                        {"path": "tests/a_test.rs", "line": 2, "text": "assert_eq!(msg, \"invalid invoice amount\")"}
                    ],
                    "truncated": true,
                    "next_offset": 2
                }),
                2 => json!({
                    "matches": [
                        {"path": "src/z.rs", "line": 14, "text": "bail!(\"invalid invoice amount\")"}
                    ],
                    "truncated": false,
                    "next_offset": null
                }),
                other => panic!("unexpected offset {other}"),
            }
        });
        let ctx = Ctx::new(
            dir.path(),
            "p",
            "b",
            Instant::now() + Duration::from_secs(15),
        );
        let mut walk = Walk::new(&ctx);
        let hits = walk
            .grep_regex(&[".rs"], 1, "invalid invoice amount", &|path, _| {
                !pixel_proto::query::is_test_path(path)
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].path.as_str(), hits[0].line), ("src/z.rs", 14));
        assert_eq!(daemon.requests().len(), 2);
        assert_eq!(daemon.requests()[1]["offset"], json!(2));
    }

    #[test]
    fn count_ci_does_not_let_a_common_term_crowd_out_a_rare_term() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = FakeGraph::serve(dir.path(), |request| {
            let pattern = request["pattern"].as_str().unwrap();
            let offset = request
                .get("offset")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            if pattern.contains('|') {
                // Combined query truncates (e.g. byte cap) after only common rows.
                json!({
                    "matches": [
                        {"path": "src/a.rs", "line": 1, "text": "common line 1"},
                        {"path": "src/a.rs", "line": 2, "text": "common line 2"}
                    ],
                    "truncated": true,
                    "next_offset": 2
                })
            } else if pattern == "(?i)common" {
                match offset {
                    0 => json!({
                        "matches": [
                            {"path": "src/a.rs", "line": 1, "text": "common line 1"},
                            {"path": "src/a.rs", "line": 2, "text": "common line 2"}
                        ],
                        "truncated": true,
                        "next_offset": 2
                    }),
                    2 => json!({
                        "matches": [
                            {"path": "src/b.rs", "line": 3, "text": "common line 3"}
                        ],
                        "truncated": false,
                        "next_offset": null
                    }),
                    other => panic!("unexpected offset {other}"),
                }
            } else if pattern == "(?i)rare" {
                json!({
                    "matches": [
                        {"path": "src/z.rs", "line": 9, "text": "rare invoice failure"},
                        {"path": "src/z.rs", "line": 12, "text": "another rare failure"}
                    ],
                    "truncated": false,
                    "next_offset": null
                })
            } else {
                panic!("unexpected pattern {pattern}");
            }
        });
        let ctx = Ctx::new(
            dir.path(),
            "p",
            "b",
            Instant::now() + Duration::from_secs(15),
        );
        let mut walk = Walk::new(&ctx);
        let needles = ["common", "rare"].map(str::to_owned);
        assert_eq!(walk.count_ci(&[".rs"], &needles), Some(vec![3, 2]));
        let seed = walk.grep_ci(&[".rs"], 1, "rare").unwrap();
        assert_eq!(seed.len(), 1);
        assert_eq!(seed[0].line, 9);
        // 1 combined truncated query + 2 pages for common + 1 page for rare.
        assert_eq!(daemon.requests().len(), 4);
        assert_eq!(walk.grep_ci(&[".rs"], 3, "common").unwrap().len(), 3);
        assert_eq!(daemon.requests().len(), 6);
        walk.grep_ci(&[".py"], 1, "rare").unwrap();
        assert_eq!(daemon.requests().len(), 7);
    }

    #[test]
    fn non_advancing_next_offset_falls_back_cleanly_without_looping() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("z.rs"), "let target = 42;\n").unwrap();
        let daemon = FakeGraph::serve(dir.path(), |_| {
            json!({
                "matches": [],
                "truncated": true,
                "next_offset": 0
            })
        });
        let ctx = Ctx::new(
            dir.path(),
            "p",
            "b",
            Instant::now() + Duration::from_secs(15),
        );
        let mut walk = Walk::new(&ctx);
        let hits = walk
            .grep_regex(&[".rs"], 1, "target", &|_, line| line.contains("target"))
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "z.rs");
        assert_eq!(daemon.requests().len(), 1);
    }

    #[test]
    fn byte_capped_pages_should_not_reverse_term_rarity() {
        let dir = tempfile::tempdir().unwrap();
        let long = format!("pearword {}\n", "x".repeat(3890));
        std::fs::write(
            dir.path().join("a.rs"),
            long.repeat(150) + &"mangoword\n".repeat(200),
        )
        .unwrap();
        let _daemon = FakeGraph::serve(dir.path(), move |req| {
            let offset = req["offset"].as_u64().unwrap_or_default() as usize;
            let mango = req["pattern"] == "(?i)mangoword";
            let (total, size, text) = if mango {
                (200, 200, "mangoword")
            } else {
                (150, 16, long.trim_end())
            };
            let end = total.min(offset + size);
            let rows: Vec<_> = (offset..end)
                .map(|i| json!({"path":"a.rs","line":i+1,"text":text}))
                .collect();
            json!({"matches": rows, "truncated": end < total, "next_offset": end})
        });
        let ctx = Ctx::new(
            dir.path(),
            "p",
            "b",
            Instant::now() + Duration::from_secs(15),
        );
        let words = ["pearword", "mangoword"].map(str::to_owned);
        assert_eq!(
            Walk::new(&ctx).count_ci(&[".rs"], &words),
            Some(vec![150, 200])
        );
    }
}
