// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Change detection — `git diff --unified=0` hunk ranges mapped onto indexed
//! symbols, each judged against its file's base symbols, with affected
//! processes, the call sites that may be affected, and the depth-1 upstream
//! callers outside each changed symbol's own file feeding risk.

mod declared;
mod lost;

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::collections::btree_map::Entry as BTreeEntry;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use serde::Serialize;

use crate::build::{
    Indexability, content_oid, graph_file_cap, indexability, read_source_file, symbol_uids,
};
use crate::concept::is_test_path;
use crate::extract::{extract_file, lang_of};
use crate::impact::{file_path_by_id, processes_for_symbol, symbol_by_id};
use crate::resolve::UnresolvedReach;
use crate::store::{EdgeKind, Envelope, GraphStore, SymbolRow, UnresolvedRow};
use pixel_git::GitRunner;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Cap on `suggested_tests` entries (T2: the cap must surface in the report).
const SUGGESTED_TESTS_CAP: usize = 100;

/// Max upstream BFS depth when walking callers looking for test files.
const SUGGESTED_TESTS_MAX_DEPTH: u8 = 3;

/// Cap on `uncovered_changes` entries. A freshly added file contributes
/// one entry per run of lines between its symbols, so a large import
/// block alone can produce dozens; the cap keeps the report bounded and
/// surfaces in `uncovered_lower_bound` (T2: every cap surfaces).
const UNCOVERED_CAP: usize = 200;

/// Cap on the files whose base content is fetched and re-extracted to
/// judge the diff's old side. Each one costs a parse;
/// beyond the cap the old side is reported as uncovered rather than
/// assumed anchored, which abstains instead of over-claiming.
const BASE_EXTRACTION_CAP: usize = 200;
const BASE_CACHE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct ChangedSymbol {
    pub uid: String,
    pub name: String,
    pub path: String,
    /// "modified" | "added" | "deleted"
    pub change: String,
    /// What `change` was judged from: "symbol" when the file's base side was
    /// re-extracted and this symbol looked up in it, "file" when only the
    /// file's status is known (an added or deleted file, or a base side past
    /// the read cap, unreadable or without a grammar).
    pub change_basis: String,
    /// Whether the signature differs from the base symbol's, whitespace
    /// aside. Absent when there is no base symbol to compare with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature_changed: Option<bool>,
    /// An unvisited caller remains beyond the test walk for this symbol.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub test_depth_limited: bool,
    pub processes: Vec<String>,
}

/// A call site that may be affected by a changed or deleted symbol. A
/// consumer is potentially affected, never proven broken: a body change can
/// leave every caller's contract intact, and a same-name site may call
/// something else.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Consumer {
    /// uid of the changed or deleted symbol the site depends on.
    pub of: String,
    /// Repo-relative path of the site.
    pub path: String,
    /// Line of the call site.
    pub line: u32,
    /// uid of the symbol enclosing the site; absent when none does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    /// "calls" for a resolved call edge to a symbol the graph holds,
    /// "unresolved_name" for an unresolved site whose name matches a symbol
    /// the change deleted.
    pub basis: String,
    /// Resolution tier of a "calls" edge; absent for an unresolved site.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// Whether the site sits in the file of the symbol it depends on. A
    /// review of the change reads that file anyway, so such a site stays
    /// listed here but does not count toward the report's `risk`.
    pub same_file: bool,
}

/// A test file suggested for the current working-tree change set, found by
/// walking UPSTREAM callers of each affected symbol (tests call the code) or
/// because a changed symbol lives in a test file itself.
#[derive(Debug, Clone, Serialize)]
pub struct SuggestedTest {
    /// Repo-relative test file path.
    pub file: String,
    /// Changed symbols this test file was reached from (sorted, deduped).
    pub matched_symbols: Vec<String>,
    /// One changed input named by a repository rule, independent of call edges.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_input: Option<String>,
    /// "declared" (a file dependency, depth 1)
    /// | "direct" (a changed symbol lives in this test file, depth 0)
    /// | "direct-caller" (a test symbol calls a changed symbol, depth 1)
    /// | "transitive" (depth 2-3 through intermediate callers).
    pub via: String,
    /// Minimal call-graph distance from any changed symbol to this file.
    pub depth: u8,
}

/// Why a changed range carries no symbolic anchor. Mirrors
/// `pixel_proto::evaluate::UncoveredMotif`, which is what a `diff-reaches`
/// evaluation prints: the vocabulary is fixed by the contract, and the
/// daemon maps one onto the other with an exhaustive match, so a motif
/// added here cannot reach the wire unnamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UncoveredMotif {
    /// Inside an indexed file, but between its symbols: a module constant,
    /// an import, a comment, an attribute.
    OutsideSymbol,
    /// No grammar for this extension.
    UnsupportedLanguage,
    /// An indexable file the build's file cap left out.
    ExcludedByFileCap,
    /// Over the build's per-file size cap.
    ExcludedBySize,
    /// Indexable but absent from the graph for another reason (added since
    /// the build, a generated blob, or a base side that was not examined).
    NotIndexed,
    /// A binary patch or a mode-only change: no text to map.
    NonTextChange,
}

/// A changed range with no symbolic anchor. `old_lines` and `new_lines` are
/// both optional and at most one is set per entry: a range exists either in
/// the base (a deletion) or in the working tree (an addition). One entry
/// covers one hunk, or the part of one hunk no symbol covers, so a range
/// never spans lines the diff left untouched: a file with several hunks has
/// several entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UncoveredChange {
    pub path: String,
    pub motif: UncoveredMotif,
    /// `[start, end]`, inclusive, in the base file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_lines: Option<[u32; 2]>,
    /// `[start, end]`, inclusive, in the working-tree file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_lines: Option<[u32; 2]>,
}

/// A symbol the change touched in the base state that the current graph has
/// no anchor for: a deleted function, or one whose file is gone. Reported
/// apart from `uncovered_changes` because the cause differs — the range was
/// mappable, the symbol it mapped to no longer exists — and because a
/// reachability answer about it cannot be repaired by indexing anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnanchoredSymbol {
    /// `path#qualified#kind`, built exactly as the build builds it, so a
    /// reader can confirm the absence with a uid lookup.
    pub uid: String,
    pub name: String,
    pub path: String,
    /// `[start, end]` of the symbol in the base file.
    pub old_lines: [u32; 2],
}

/// One prior caller and, when only tests still use the function, a test witness.
#[derive(Debug, Clone, Serialize)]
pub struct LostUse {
    pub uid: String,
    pub file: String,
    pub line: u32,
    pub previous_file: String,
    pub previous_line: u32,
    pub remaining_test: Option<String>,
}

/// Shared by change and review responses when sampling lost uses.
pub const LOST_USE_CAP: &str = "lost_uses incomplete (candidate or result limit)";

#[derive(Debug, Clone, Serialize)]
pub struct ChangesReport {
    pub base: String,
    pub changed_files: u64,
    pub symbols: Vec<ChangedSymbol>,
    pub affected_processes: Vec<String>,
    /// Call sites that may be affected by the change, sorted by
    /// (`of`, `path`, `line`): the resolved callers of every changed symbol,
    /// and the unresolved same-name sites of every deleted one.
    pub consumers: Vec<Consumer>,
    pub risk: String,
    /// Counts unresolved call sites once per distinct affected name, including
    /// deleted symbols. A positive count sets `lower_bound`, which drives the
    /// assessed risk step, the envelope note and the daemon's epistemics.
    pub envelope: Envelope,
    pub envelope_note: String,
    /// Test files that exercise the changed symbols (empty unless
    /// `include_tests` was requested). Sorted by (depth, file).
    pub suggested_tests: Vec<SuggestedTest>,
    /// File truncation affects every seed, unlike a per-symbol depth limit.
    pub suggested_tests_file_cap: bool,
    /// The test walk left callers unexplored or omitted matching files.
    pub suggested_tests_lower_bound: bool,
    /// Honest limitations of the mapping (caps hit, extraction blind spots).
    pub suggested_tests_note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_reads_warning: Option<String>,
    /// Changed ranges this report maps to no symbol, with the motif that
    /// explains each one. Empty means every changed line sits inside an
    /// indexed symbol on both sides of the diff — the only case in which
    /// a consumer may speak about "the whole change".
    pub uncovered_changes: Vec<UncoveredChange>,
    /// Symbols the change touched in the base state with no anchor in the
    /// current graph (deleted symbols, and symbols of deleted files).
    pub unanchored: Vec<UnanchoredSymbol>,
    pub lost_uses: Vec<LostUse>,
    pub lost_uses_capped: bool,
    /// True when a cap truncated `uncovered_changes`, or when the old side
    /// of some file was not examined: more uncovered ranges may exist.
    pub uncovered_lower_bound: bool,
    /// Which cap or blind spot `uncovered_lower_bound` stands for.
    pub uncovered_note: String,
}

impl ChangesReport {
    /// Name the test limits separately from the paginated results.
    pub fn test_cap(&self) -> Option<String> {
        let reason = match (
            self.suggested_tests_file_cap,
            self.symbols.iter().any(|s| s.test_depth_limited),
        ) {
            (false, false) => return None,
            (true, false) => "test file cap".to_owned(),
            (false, true) => format!("depth {SUGGESTED_TESTS_MAX_DEPTH}"),
            (true, true) => format!("test file cap and depth {SUGGESTED_TESTS_MAX_DEPTH}"),
        };
        Some(format!("suggested_tests incomplete ({reason})"))
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum FileStatus {
    Added,
    Deleted,
    Modified,
}

/// One changed file's mapping. Field visibility is `pub(crate)` because the
/// `review` pass re-reads the same parsed diff for its own two walks
/// (added-line secret scan, caller containment); it changes nothing here.
#[derive(Debug)]
pub(crate) struct FileDiff {
    pub(crate) path: String,
    /// Where the file's base content lives, which a rename moves: the old
    /// side of the diff is read from this path, not from `path`.
    old_path: String,
    pub(crate) status: FileStatus,
    /// Changed line ranges in the NEW file's coordinates (inclusive),
    /// including the one-line anchor a pure deletion leaves behind so an
    /// adjacent symbol is still reported as changed.
    new_ranges: Vec<(u32, u32)>,
    /// The subset of `new_ranges` that genuinely holds added lines. Coverage
    /// of the new side is computed from these, so a deletion's anchor —
    /// which points at a line the hunk did not write — never turns into an
    /// uncovered addition.
    pub(crate) added_ranges: Vec<(u32, u32)>,
    /// Removed line ranges in the OLD file's coordinates (inclusive). Empty
    /// for a pure addition.
    old_ranges: Vec<(u32, u32)>,
    /// False when git described the change without a text hunk: a binary
    /// patch, or a mode-only change. Both are `non_text_change`.
    pub(crate) text: bool,
}

impl FileDiff {
    /// A change git reported with no `---`/`+++` pair: nothing to map.
    fn non_text(path: String) -> Self {
        FileDiff {
            old_path: path.clone(),
            path,
            status: FileStatus::Modified,
            new_ranges: Vec::new(),
            added_ranges: Vec::new(),
            old_ranges: Vec::new(),
            text: false,
        }
    }
}

/// The path a `diff --git a/<p> b/<p>` header names, taken from the `b`
/// side so a rename resolves to its destination.
///
/// The header is ambiguous when the path itself contains ` b/`, and neither
/// the first nor the last separator is right in every case. Prefer the split
/// whose two sides name the same path — which every change but a rename has
/// — and fall back to the last one, where the sides genuinely differ. `None`
/// for a header in another shape (`--no-prefix`, or a path git quoted),
/// where guessing would name a file the diff never mentioned.
fn header_path(rest: &str) -> Option<String> {
    let usable = |p: &str| (!p.is_empty() && !p.starts_with('"')).then(|| p.to_string());
    let mut last: Option<&str> = None;
    for (at, _) in rest.match_indices(" b/") {
        let new = &rest[at + 3..];
        if rest[..at].strip_prefix("a/") == Some(new) {
            return usable(new);
        }
        last = Some(new);
    }
    last.and_then(usable)
}

/// Parse one `@@` hunk-header side (`-a,b` or `+c,d`) into its inclusive
/// range, or `None` when that side of the hunk holds no line: a pure
/// addition has `-a,0` and a pure deletion `+c,0`.
fn hunk_range(spec: &str) -> Option<(u32, u32)> {
    let mut it = spec.splitn(2, ',');
    let start: u32 = it.next().and_then(|s| s.parse().ok())?;
    let len: u32 = it.next().map_or(Some(1), |s| s.parse().ok())?;
    if start == 0 || len == 0 {
        return None;
    }
    Some((start, start + len - 1))
}

/// Parse `git diff --unified=0` output into per-file changed ranges, on
/// both sides of the diff.
///
/// A `diff --git` header that never produces a `---`/`+++` pair described a
/// change with no text hunk — a binary patch, or a mode-only change — and is
/// kept as a `text: false` entry. Without it such a file is invisible to
/// change detection, which would let a report claim to cover a change it
/// never saw.
pub(crate) fn parse_diff(output: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut old_path: Option<String> = None;
    // The header being read, and whether it has produced a text hunk yet.
    let mut header: Option<String> = None;
    let mut header_has_text = false;
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(path) = header.take().filter(|_| !header_has_text) {
                files.push(FileDiff::non_text(path));
            }
            header = header_path(rest);
            header_has_text = false;
        } else if let Some(rest) = line.strip_prefix("--- ") {
            old_path = Some(
                rest.trim()
                    .strip_prefix("a/")
                    .unwrap_or(rest.trim())
                    .to_string(),
            );
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            header_has_text = true;
            let new = rest.trim();
            let (path, status) = if new == "/dev/null" {
                (old_path.clone().unwrap_or_default(), FileStatus::Deleted)
            } else {
                let p = new.strip_prefix("b/").unwrap_or(new).to_string();
                let status = if old_path.as_deref() == Some("/dev/null") {
                    FileStatus::Added
                } else {
                    FileStatus::Modified
                };
                (p, status)
            };
            // A rename leaves the base content under the old path; anything
            // else reads its own path back.
            let old = old_path
                .clone()
                .filter(|p| p != "/dev/null")
                .unwrap_or_else(|| path.clone());
            files.push(FileDiff {
                path,
                old_path: old,
                status,
                new_ranges: Vec::new(),
                added_ranges: Vec::new(),
                old_ranges: Vec::new(),
                text: true,
            });
        } else if line.starts_with("@@") {
            // @@ -a[,b] +c[,d] @@
            if let Some(cur) = files.last_mut() {
                let mut sides = line.split(' ').skip(1);
                if let Some(minus) = sides.next().and_then(|t| t.strip_prefix('-'))
                    && let Some(range) = hunk_range(minus)
                {
                    cur.old_ranges.push(range);
                }
                if let Some(plus) = line.split(' ').find(|t| t.starts_with('+')) {
                    match hunk_range(&plus[1..]) {
                        Some(range) => {
                            cur.new_ranges.push(range);
                            cur.added_ranges.push(range);
                        }
                        None => {
                            // pure deletion: mark the position after which
                            // lines were removed so adjacent symbols are
                            // caught. Not an added range: nothing was
                            // written at that line.
                            let start: u32 = plus[1..]
                                .split(',')
                                .next()
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(0);
                            let anchor = start.max(1);
                            cur.new_ranges.push((anchor, anchor));
                        }
                    }
                }
            }
        }
    }
    if let Some(path) = header.take().filter(|_| !header_has_text) {
        files.push(FileDiff::non_text(path));
    }
    files
}

/// The parts of `[start, end]` that no span covers, in order. `spans` may
/// overlap and need not be sorted. An empty result means the range is fully
/// covered; the whole range comes back when nothing covers it.
fn residues(start: u32, end: u32, spans: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut covering: Vec<(u32, u32)> = spans
        .iter()
        .copied()
        .filter(|&(a, b)| a <= end && start <= b)
        .collect();
    covering.sort_unstable();
    let mut out = Vec::new();
    let mut cursor = start;
    for (a, b) in covering {
        if a > cursor {
            out.push((cursor, a - 1));
        }
        cursor = cursor.max(b.saturating_add(1));
        if cursor > end {
            return out;
        }
    }
    out.push((cursor, end));
    out
}

/// Whether a graph holding `files` files stopped at `cap` rather than at
/// the end of the tree. Conservative: a graph that exactly fills the cap is
/// reported as capped, because the walk cannot tell "the last file" from
/// "the first file it refused". Over-reporting widens the stated limits of
/// an absence; under-reporting would narrow them.
fn cap_reached(files: u64, cap: Option<usize>) -> bool {
    cap.is_some_and(|c| files >= c as u64)
}

/// Why a changed file the graph does not hold carries no symbol. Asks the
/// build's own policy (`indexability`) so the answer cannot drift from what
/// the build would actually do with the file.
fn absent_motif(root: &Path, rel: &str, file_cap_hit: bool) -> UncoveredMotif {
    match indexability(root, rel) {
        Indexability::UnsupportedLanguage => UncoveredMotif::UnsupportedLanguage,
        Indexability::TooLarge => UncoveredMotif::ExcludedBySize,
        Indexability::Binary => UncoveredMotif::NonTextChange,
        Indexability::Generated | Indexability::Absent => UncoveredMotif::NotIndexed,
        // Indexable and still absent: the cap is the only cause the build
        // records, and only when it was reached.
        Indexability::Indexable if file_cap_hit => UncoveredMotif::ExcludedByFileCap,
        Indexability::Indexable => UncoveredMotif::NotIndexed,
    }
}

/// The base-side contents, read from the same side the diff used:
/// a commit when `--base` named one, the index otherwise (a plain
/// `git diff` compares the working tree against the index).
struct BaseBlobs<'a> {
    runner: &'a GitRunner,
    base: Option<&'a str>,
    cached: HashMap<&'a str, Vec<u8>>,
}

impl<'a> BaseBlobs<'a> {
    /// Share the old side across signature and coverage passes. Bound retained
    /// bytes independently of the per-file and per-pass extraction limits.
    fn load(
        runner: &'a GitRunner,
        base: Option<&'a str>,
        paths: impl Iterator<Item = &'a str>,
        mut remaining: usize,
    ) -> Self {
        let mut blobs = Self {
            runner,
            base,
            cached: HashMap::default(),
        };
        let paths: Vec<_> = paths.collect::<BTreeSet<_>>().into_iter().collect();
        // Two git processes for a batch. Keep the cheaper single-file path.
        if paths.len() < 2 || base.is_some_and(|r| pixel_git::validate_ref(r).is_err()) {
            return blobs;
        }
        let prefix = base.unwrap_or_default();
        let specs: Vec<_> = paths
            .iter()
            .map(|path| format!("{prefix}:{path}"))
            .collect();
        // Partial failures, unrepresentable names and over-budget files
        // retain the original individual read and its failure semantics.
        let _ = runner.cat_file_blobs(&specs, crate::build::MAX_FILE_BYTES, |i, object| {
            if let pixel_git::BatchObject::Blob(bytes) = object
                && bytes.len() <= remaining
            {
                remaining -= bytes.len();
                blobs.cached.insert(paths[i], bytes.to_vec());
            }
        });
        blobs
    }

    fn get(&self, rel: &str) -> Option<std::borrow::Cow<'_, [u8]>> {
        if let Some(bytes) = self.cached.get(rel) {
            return Some(std::borrow::Cow::Borrowed(bytes));
        }
        match self.base {
            Some(r) => self.runner.show_blob(r, rel),
            None => self.runner.show_index_blob(rel),
        }
        .map(std::borrow::Cow::Owned)
    }
}

/// Retain the first range per path, then the earliest extra ranges that
/// fit. Both the sample and its bookkeeping stay bounded by the cap.
#[derive(Default)]
struct UncoveredRanges {
    entries: Vec<UncoveredChange>,
    extra_indices: Vec<usize>,
    total: usize,
}

impl UncoveredRanges {
    fn record(&mut self, path: &str, entry: impl FnOnce(String) -> UncoveredChange) {
        self.total += 1;
        let full = self.entries.len() == UNCOVERED_CAP;
        if full && self.extra_indices.is_empty() {
            return;
        }
        // Hunks of the same path normally arrive together.
        let represented = self.entries.iter().rev().any(|e| e.path == path);
        if full {
            if represented {
                return;
            }
            // Evict the last extra so earlier indices and diff order hold.
            if let Some(index) = self.extra_indices.pop() {
                self.entries.remove(index);
            }
        } else if represented {
            self.extra_indices.push(self.entries.len());
        }
        self.entries.push(entry(path.to_owned()));
    }

    fn truncated_total(&self) -> Option<usize> {
        (self.total > self.entries.len()).then_some(self.total)
    }
}

/// A bare call can lose its coordinates when the last definition goes
/// away. Re-extract only the deletion's destination, once per file, from
/// the exact indexed bytes. Keep compact storage and resolution unchanged.
fn compacted_sites(
    store: &GraphStore,
    root: &Path,
    gone: &[(UnanchoredSymbol, &str)],
) -> Result<HashMap<String, Vec<UnresolvedRow>>, BoxError> {
    let mut sites = HashMap::<String, Vec<UnresolvedRow>>::default();
    for group in gone.chunk_by(|a, b| a.1 == b.1) {
        let path = group[0].1;
        let Some(file) = store.file_by_path(path)? else {
            continue;
        };
        let mut names = HashSet::default();
        for (symbol, _) in group {
            if store.has_unnamed_call(file.id, &symbol.name)? {
                names.insert(symbol.name.as_str());
            }
        }
        if names.is_empty() {
            continue;
        }
        let Some(extraction) = read_source_file(&root.join(path))
            .filter(|bytes| content_oid(bytes) == file.blob_oid)
            .and_then(|bytes| extract_file(path, &bytes))
        else {
            continue;
        };
        for call in extraction.calls {
            if call.receiver.is_none() && names.contains(call.callee_name.as_str()) {
                sites
                    .entry(call.callee_name)
                    .or_default()
                    .push(UnresolvedRow {
                        file_id: file.id,
                        site_line: call.site_line,
                        kind: "calls".into(),
                    });
            }
        }
    }
    Ok(sites)
}

/// What the change touches that no symbol covers.
struct Uncovered<'diff> {
    lost_uses: Vec<LostUse>,
    lost_uses_capped: bool,
    changes: Vec<UncoveredChange>,
    /// Base symbol identity paired with the diff's destination path.
    unanchored: Vec<(UnanchoredSymbol, &'diff str)>,
    lower_bound: bool,
    note: String,
}

/// Map every changed range onto the symbols that cover it, on both sides of
/// the diff, and report what is left over.
///
/// The new side is compared against the graph, whose line ranges are
/// working-tree coordinates. The old side cannot be: the graph never held
/// the base state. It is re-extracted from the base blob instead, which is
/// also the only way to name a symbol the change deleted.
fn scan_uncovered<'diff>(
    store: &GraphStore,
    root: &Path,
    blobs: &BaseBlobs<'_>,
    file_diffs: &'diff [FileDiff],
) -> Result<Uncovered<'diff>, BoxError> {
    let mut changes = UncoveredRanges::default();
    let mut prior = lost::Candidates::default();
    let mut unanchored = Vec::new();
    let mut seen_uids: BTreeSet<String> = BTreeSet::new();
    let mut notes: Vec<String> = Vec::new();
    let mut base_reads = 0usize;
    let mut base_capped = 0usize;
    let cap_hit = cap_reached(store.counts()?.0, graph_file_cap());

    for fd in file_diffs {
        if !fd.text {
            changes.record(&fd.path, |path| UncoveredChange {
                path,
                motif: UncoveredMotif::NonTextChange,
                old_lines: None,
                new_lines: None,
            });
            continue;
        }

        // --- new side: the graph's own coordinates.
        if !fd.added_ranges.is_empty() {
            match store.file_by_path(&fd.path)? {
                Some(file) => {
                    let spans: Vec<(u32, u32)> = store
                        .symbols_in_file(file.id)?
                        .iter()
                        .map(|s| (s.start_line, s.end_line))
                        .collect();
                    for &(start, end) in &fd.added_ranges {
                        for (a, b) in residues(start, end, &spans) {
                            changes.record(&fd.path, |path| UncoveredChange {
                                path,
                                motif: UncoveredMotif::OutsideSymbol,
                                old_lines: None,
                                new_lines: Some([a, b]),
                            });
                        }
                    }
                }
                None => {
                    let motif = absent_motif(root, &fd.path, cap_hit);
                    for &(start, end) in &fd.added_ranges {
                        changes.record(&fd.path, |path| UncoveredChange {
                            path,
                            motif,
                            old_lines: None,
                            new_lines: Some([start, end]),
                        });
                    }
                }
            }
        }

        // --- old side: re-extracted from the base blob.
        if fd.old_ranges.is_empty() {
            continue;
        }
        let unexamined = |changes: &mut UncoveredRanges, motif| {
            for &(start, end) in &fd.old_ranges {
                changes.record(&fd.old_path, |path| UncoveredChange {
                    path,
                    motif,
                    old_lines: Some([start, end]),
                    new_lines: None,
                });
            }
        };
        if base_reads >= BASE_EXTRACTION_CAP {
            base_capped += 1;
            unexamined(&mut changes, UncoveredMotif::NotIndexed);
            continue;
        }
        base_reads += 1;
        let Some(content) = blobs.get(&fd.old_path) else {
            unexamined(&mut changes, UncoveredMotif::NotIndexed);
            continue;
        };
        let Some(extraction) = extract_file(&fd.old_path, &content) else {
            let motif = if lang_of(&fd.old_path).is_none() {
                UncoveredMotif::UnsupportedLanguage
            } else {
                UncoveredMotif::NotIndexed
            };
            unexamined(&mut changes, motif);
            continue;
        };
        // Numbered over the whole old file, as the build numbers a second
        // same-named definition, so the uid looked up is the one it wrote.
        let uids = symbol_uids(&fd.old_path, &extraction.symbols);
        if !cap_hit {
            prior.record(fd, &extraction, &uids);
        }
        for &(start, end) in &fd.old_ranges {
            // Same overlap rule the new side uses, so a range touching a
            // symbol's first or last line anchors on it either way.
            let hits: Vec<(&crate::extract::RawSymbol, &String)> = extraction
                .symbols
                .iter()
                .zip(&uids)
                .filter(|(s, _)| overlaps(&[(s.start_line, s.end_line)], start, end))
                .collect();
            if hits.is_empty() {
                changes.record(&fd.old_path, |path| UncoveredChange {
                    path,
                    motif: UncoveredMotif::OutsideSymbol,
                    old_lines: Some([start, end]),
                    new_lines: None,
                });
                continue;
            }
            for (sym, uid) in hits {
                // A deleted file's symbols are unanchored whatever the graph
                // still holds: a graph built before the deletion answers for
                // a file that is gone.
                let gone = fd.status == FileStatus::Deleted || store.symbol_by_uid(uid)?.is_none();
                if gone && seen_uids.insert(uid.clone()) {
                    unanchored.push((
                        UnanchoredSymbol {
                            uid: uid.clone(),
                            name: sym.name.clone(),
                            path: fd.old_path.clone(),
                            old_lines: [sym.start_line, sym.end_line],
                        },
                        fd.path.as_str(),
                    ));
                }
            }
        }
    }

    let truncated = changes.truncated_total();
    if let Some(total) = truncated {
        notes.push(format!(
            "lower bound: {total} uncovered ranges found, truncated to {UNCOVERED_CAP}"
        ));
    }
    if base_capped > 0 {
        notes.push(format!(
            "lower bound: the base side of {base_capped} file(s) was not examined \
             (cap {BASE_EXTRACTION_CAP}); their removed ranges are reported as not_indexed"
        ));
    }
    let (lost_uses, lost_uses_capped) = prior.finish(store, blobs, file_diffs)?;
    Ok(Uncovered {
        lost_uses,
        lost_uses_capped,
        lower_bound: truncated.is_some() || base_capped > 0,
        note: notes.join("; "),
        changes: changes.entries,
        unanchored,
    })
}

fn overlaps(ranges: &[(u32, u32)], start: u32, end: u32) -> bool {
    ranges.iter().any(|&(a, b)| a <= end && start <= b)
}

/// `qualified#kind`: a symbol's identity within its file, which a rename
/// of the file keeps (the uid's path part does not).
fn symbol_key(qualified: &str, kind: &str) -> String {
    format!("{qualified}#{kind}")
}

struct BaseSymbols {
    signatures: HashMap<String, (String, bool)>,
    containers: HashMap<String, Container>,
}

#[derive(Default)]
struct Container {
    members: Vec<String>,
    own_edit: bool,
}

/// Attribute each side of the diff in its own coordinates. A class owns
/// its header and mixins, but a hunk wholly within an existing method
/// belongs to the method. Only direct children determine membership.
fn containers<'a>(
    symbols: impl Iterator<Item = (&'a str, crate::store::SymbolKind, u32, u32)>,
    ranges: &[(u32, u32)],
) -> HashMap<String, Container> {
    use crate::store::SymbolKind::{Class, Function, Method, Module, Script};
    use std::cmp::Reverse;

    let mut spans: Vec<_> = symbols.collect();
    spans.sort_by_key(|&(_, kind, start, end)| (start, Reverse(end), kind != Script));
    let mut owners: Vec<(usize, u32)> = Vec::new();
    let mut members = HashMap::<usize, Vec<usize>>::default();
    for (i, &(_, kind, start, end)) in spans.iter().enumerate() {
        while owners.last().is_some_and(|&(owner, limit)| {
            limit < end || (limit == end && spans[owner].2 == start && spans[owner].1 != Script)
        }) {
            owners.pop();
        }
        if let Some(&(parent, _)) = owners.last()
            && let Some(children) = members.get_mut(&parent)
        {
            children.push(i);
        }
        if matches!(kind, Class | Module | Script) {
            members.entry(i).or_default();
        }
        // A function added inside a method is not a class member.
        if matches!(kind, Class | Module | Script | Method | Function) {
            owners.push((i, end));
        }
    }

    let mut result = HashMap::<String, Container>::default();
    for (i, children) in members {
        let (name, kind, start, end) = spans[i];
        let container = result.entry(symbol_key(name, kind.as_str())).or_default();
        let mut covered = Vec::new();
        for index in children {
            let (child, child_kind, first, last) = spans[index];
            container
                .members
                .push(symbol_key(child, child_kind.as_str()));
            covered.push((first, last));
        }
        container.own_edit |= residues(start, end, &covered)
            .into_iter()
            .any(|(a, b)| overlaps(ranges, a, b));
    }
    for container in result.values_mut() {
        container.members.sort_unstable();
    }
    result
}

/// Base signatures and direct membership, captured in one extraction.
fn base_signatures(blobs: &BaseBlobs<'_>, fd: &FileDiff) -> Option<BaseSymbols> {
    let content = blobs.get(&fd.old_path)?;
    let extraction = extract_file(&fd.old_path, &content)?;
    let containers = containers(
        extraction
            .symbols
            .iter()
            .map(|s| (s.qualified.as_str(), s.kind, s.start_line, s.end_line)),
        &fd.old_ranges,
    );
    let signatures = extraction
        .symbols
        .into_iter()
        .map(|s| {
            (
                symbol_key(&s.qualified, s.kind.as_str()),
                (s.sig, s.sig_is_definition),
            )
        })
        .collect();
    Some(BaseSymbols {
        signatures,
        containers,
    })
}

/// A prefix change renames the exported method. Compare the new signature
/// to the missing one only for a one-to-one match on owner and original
/// method. The independent unanchored scan still reports the old UID.
fn pair_renamed_delegates(
    base: &mut HashMap<String, (String, bool)>,
    symbols: &[SymbolRow],
    complete: &HashSet<i64>,
) {
    use crate::extract::ruby_generated::delegated_name;

    let mut added = HashMap::<_, Vec<String>>::default();
    for s in symbols.iter().filter(|s| complete.contains(&s.id)) {
        let Some(name) = delegated_name(&s.sig) else {
            continue;
        };
        let key = symbol_key(&s.qualified, s.kind.as_str());
        if !base.contains_key(&key)
            && let Some(i) = s.qualified.rfind(['#', '.'])
        {
            added
                .entry(format!("{}{name}", &s.qualified[..=i]))
                .or_default()
                .push(key);
        }
    }
    if added.is_empty() {
        return;
    }
    let current: HashSet<_> = symbols
        .iter()
        .map(|s| symbol_key(&s.qualified, s.kind.as_str()))
        .collect();
    let mut removed = HashMap::<_, Vec<String>>::default();
    for (key, (sig, full)) in base.iter() {
        if *full
            && !current.contains(key)
            && let Some(name) = delegated_name(sig)
            && let Some(q) = key.strip_suffix("#method")
            && let Some(i) = q.rfind(['#', '.'])
        {
            removed
                .entry(format!("{}{name}", &q[..=i]))
                .or_default()
                .push(key.clone());
        }
    }
    for (identity, keys) in added {
        if let [new] = keys.as_slice()
            && let Some([old]) = removed.get(&identity).map(Vec::as_slice)
            && let Some(previous) = base.remove(old)
        {
            base.insert(new.clone(), previous);
        }
    }
}

/// How a symbol the diff touched changed: `(change, change_basis,
/// signature_changed)`. A modified file's symbols are judged against its
/// base symbols when they are known; otherwise the file status stands in.
/// `None` when both signatures are complete definitions and the diff left
/// them equal, so the touched line belongs to
/// another symbol that shares it (`attr_reader :a, :b` gaining `, :c`).
fn classify(
    status: &FileStatus,
    base: Option<&HashMap<String, (String, bool)>>,
    key: &str,
    sig: &str,
    sig_is_definition: bool,
) -> Option<(&'static str, &'static str, Option<bool>)> {
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(match (status, base) {
        (FileStatus::Added, _) => ("added", "file", None),
        (FileStatus::Deleted, _) => ("deleted", "file", None),
        (FileStatus::Modified, None) => ("modified", "file", None),
        (FileStatus::Modified, Some(base)) => match base.get(key) {
            None => ("added", "symbol", None),
            Some((old, definition)) => {
                let changed = words(old) != words(sig);
                if *definition && sig_is_definition && !changed {
                    return None;
                }
                ("modified", "symbol", Some(changed))
            }
        },
    })
}

/// The innermost symbol whose span holds `line`, the first on a tie.
fn innermost(symbols: &[SymbolRow], line: u32) -> Option<&SymbolRow> {
    symbols
        .iter()
        .filter(|s| s.start_line <= line && line <= s.end_line)
        .min_by_key(|s| s.end_line - s.start_line)
}

/// Validate a user-supplied git ref for `changes --base`. A ref may be a
/// commit oid, branch/tag name, or a rev expression (`HEAD~1`, `main@{1}`),
/// but it must never be parsed by git as an option: anything starting with
/// `-` is rejected to block option injection (e.g. `--output=/etc/passwd`).
///
/// Now delegates to `pixel_git::validate_ref`, which is the single shared
/// validator (and accepts mid-string dashes like `fix-bug`). The production
/// path (`detect`) uses `GitRunner::diff_unified0` which validates inline;
/// this wrapper is retained so the existing test
/// (`validate_base_ref_rejects_leading_dash`) continues to exercise the
/// contract without depending on pixel-git's internal error type.
#[cfg(test)]
fn validate_base_ref(r: &str) -> Result<&str, BoxError> {
    pixel_git::validate_ref(r)
        .map_err(|e| -> BoxError { format!("invalid base ref {r:?}: {e}").into() })?;
    Ok(r)
}

pub fn detect(
    store: &GraphStore,
    root: &Path,
    base_ref: Option<&str>,
    include_tests: bool,
) -> Result<ChangesReport, BoxError> {
    let runner = GitRunner::new(root);
    let diff_bytes = match runner.diff_unified0(base_ref) {
        Ok(bytes) => bytes,
        // Only a tree that is not a git repository has "no changes" to
        // report; any other git failure (a bad base, a timeout) is an error,
        // never a LOW verdict.
        Err(e) if runner.run(&["rev-parse", "--git-dir"]).is_ok() => return Err(e.into()),
        Err(_) => {
            return Ok(ChangesReport {
                base: base_ref.unwrap_or("index").to_string(),
                changed_files: 0,
                symbols: Vec::new(),
                affected_processes: Vec::new(),
                consumers: Vec::new(),
                risk: "LOW".to_string(),
                envelope: Envelope {
                    lower_bound: false,
                    unresolved_same_name: 0,
                },
                envelope_note: "clean or non-git tree; no changes detected".to_string(),
                suggested_tests: Vec::new(),
                suggested_tests_lower_bound: false,
                suggested_tests_file_cap: false,
                suggested_tests_note: String::new(),
                test_reads_warning: None,
                uncovered_changes: Vec::new(),
                unanchored: Vec::new(),
                lost_uses: vec![],
                lost_uses_capped: false,
                uncovered_lower_bound: false,
                uncovered_note: String::new(),
            });
        }
    };
    let diff = String::from_utf8_lossy(&diff_bytes).into_owned();
    let file_diffs = parse_diff(&diff);
    detect_diffs(store, root, base_ref, &file_diffs, include_tests)
}

/// Whether the working-tree diff removed a call site at `line` (old-file
/// coordinates) in `path`. An indexed `calls` edge is stale once its site no
/// longer exists; counting it after the edit deleted both a symbol and its
/// only call would re-raise a finished deletion to CONCERN on nothing but
/// stale index state.
fn call_site_removed(file_diffs: &[FileDiff], path: &str, line: u32) -> bool {
    // A deleted file's diff reports its whole old side as `old_ranges`, so
    // this covers a caller file removed outright and a modified file whose
    // call line the hunk actually wrote over.
    file_diffs
        .iter()
        .any(|fd| fd.old_path == path && fd.old_ranges.iter().any(|&(s, e)| line >= s && line <= e))
}

/// A fresh edge can have the same coordinates as the removed call on
/// the old side. Check the indexed bytes once per overlapping caller file.
fn indexed_caller_is_current(
    store: &GraphStore,
    root: &Path,
    file_id: i64,
    cache: &mut HashMap<i64, bool>,
) -> Result<bool, BoxError> {
    if let Some(&current) = cache.get(&file_id) {
        return Ok(current);
    }
    let current = store.file_by_id(file_id)?.is_some_and(|row| {
        crate::build::read_source_file(&root.join(row.path))
            .is_some_and(|bytes| crate::build::content_oid(&bytes) == row.blob_oid)
    });
    cache.insert(file_id, current);
    Ok(current)
}

/// Risk from external direct callers, affected processes, and plausible unresolved callers.
fn change_risk(d1: usize, nproc: usize, lower_bound: bool) -> String {
    let d1 = u64::try_from(d1).unwrap_or(u64::MAX);
    crate::impact::risk_label(crate::impact::risk_level(d1, nproc), lower_bound)
}

/// `detect` over an already-parsed diff: a caller that read the diff itself
/// (`review`) shares the same change set instead of running a second
/// `git diff` that could observe a newer tree. Without `--base` the diff is
/// `git diff`: the working tree against the index, so staged edits are not
/// part of it.
pub(crate) fn detect_diffs(
    store: &GraphStore,
    root: &Path,
    base_ref: Option<&str>,
    file_diffs: &[FileDiff],
    include_tests: bool,
) -> Result<ChangesReport, BoxError> {
    let base = base_ref.unwrap_or("index").to_string();
    let runner = GitRunner::new(root);

    let mut symbols: Vec<ChangedSymbol> = Vec::new();
    let mut proc_set: BTreeSet<String> = BTreeSet::new();
    let mut caller_ids: BTreeSet<i64> = BTreeSet::new();
    let mut current_files = HashMap::default();
    let mut reach = UnresolvedReach::default();
    let mut risk_names = BTreeSet::new();
    let mut envelopes = BTreeMap::new();
    // One rowid per changed symbol in discovery order when mapping tests.
    let mut changed_seeds = Vec::new();
    let mut consumers: BTreeSet<Consumer> = BTreeSet::new();
    let mut base_reads = 0usize;

    let mut indexed = Vec::new();
    for fd in file_diffs {
        if let Some(file) = store.file_by_path(&fd.path)? {
            indexed.push((fd, file));
        }
    }
    let signatures = indexed
        .iter()
        .filter(|(fd, _)| fd.status == FileStatus::Modified)
        .map(|(fd, _)| fd.old_path.as_str())
        .take(BASE_EXTRACTION_CAP);
    let coverage = file_diffs
        .iter()
        .filter(|fd| fd.text && !fd.old_ranges.is_empty())
        .map(|fd| fd.old_path.as_str())
        .take(BASE_EXTRACTION_CAP);
    let blobs = BaseBlobs::load(
        &runner,
        base_ref,
        signatures.chain(coverage),
        BASE_CACHE_BYTES,
    );

    for (fd, file) in indexed {
        let in_file = store.symbols_in_file(file.id)?;
        // Same cap as the uncovered scan: past it a symbol is judged by its
        // file status, which `change_basis: "file"` says.
        let mut base = if fd.status == FileStatus::Modified && base_reads < BASE_EXTRACTION_CAP {
            base_reads += 1;
            base_signatures(&blobs, fd)
        } else {
            None
        };
        let mut complete_signatures = HashSet::default();
        if let Some(base) = &mut base
            && base.signatures.values().any(|(_, complete)| *complete)
        {
            let mut stmt = store.conn().prepare_cached(
                "SELECT id FROM symbols WHERE file_id = ?1 AND sig_is_definition = 1",
            )?;
            for id in stmt.query_map([file.id], |row| row.get::<_, i64>(0))? {
                complete_signatures.insert(id?);
            }
            pair_renamed_delegates(&mut base.signatures, &in_file, &complete_signatures);
        }
        let current = base.as_ref().filter(|b| !b.containers.is_empty()).map(|_| {
            containers(
                in_file
                    .iter()
                    .map(|s| (s.qualified.as_str(), s.kind, s.start_line, s.end_line)),
                &fd.added_ranges,
            )
        });
        for sym in in_file {
            let hit = match fd.status {
                FileStatus::Deleted => true,
                _ => overlaps(&fd.new_ranges, sym.start_line, sym.end_line),
            };
            let method = file.lang == "ruby" && sym.kind == crate::store::SymbolKind::Method;
            if !hit && !method {
                continue;
            }
            let key = symbol_key(&sym.qualified, sym.kind.as_str());
            if !hit
                && !base
                    .as_ref()
                    .and_then(|b| b.signatures.get(&key))
                    .is_some_and(|(old, _)| {
                        crate::extract::ruby_generated::visibility_changed(old, &sym.sig)
                    })
            {
                continue;
            }
            if let Some(old) = base.as_ref().and_then(|b| b.containers.get(&key))
                && let Some(new) = current.as_ref().and_then(|c| c.get(&key))
                && !old.own_edit
                && !new.own_edit
                && old.members == new.members
            {
                continue;
            }
            let Some((change, change_basis, signature_changed)) = classify(
                &fd.status,
                base.as_ref().map(|b| &b.signatures),
                &key,
                &sym.sig,
                complete_signatures.contains(&sym.id),
            ) else {
                continue;
            };
            let procs = processes_for_symbol(store, sym.id)?;
            for p in &procs {
                proc_set.insert(p.clone());
            }
            // depth-1 upstream callers; only those outside the changed
            // symbol's own file count toward risk (#1529)
            for e in store.edges_to(sym.id, Some(EdgeKind::Calls))? {
                let caller = symbol_by_id(store, e.src_id)?;
                if let Some(caller) = &caller {
                    let same_file = caller.file_id == file.id;
                    let caller_path = file_path_by_id(store, caller.file_id)?;
                    // Discard the stale site before counting its caller or
                    // processes. Another live edge can still count that caller.
                    if call_site_removed(file_diffs, &caller_path, e.site_line)
                        && !indexed_caller_is_current(
                            store,
                            root,
                            caller.file_id,
                            &mut current_files,
                        )?
                    {
                        continue;
                    }
                    consumers.insert(Consumer {
                        of: sym.uid.clone(),
                        path: caller_path,
                        line: e.site_line,
                        caller: Some(caller.uid.clone()),
                        basis: "calls".to_string(),
                        tier: Some(e.tier.as_str().to_string()),
                        same_file,
                    });
                }
                if caller.as_ref().is_none_or(|c| c.file_id != file.id) {
                    caller_ids.insert(e.src_id);
                }
                proc_set.extend(processes_for_symbol(store, e.src_id)?);
            }
            let env = match envelopes.entry(sym.name.clone()) {
                BTreeEntry::Occupied(entry) => entry.into_mut(),
                BTreeEntry::Vacant(entry) => entry.insert(store.envelope_for_name(&sym.name)?),
            };
            if !risk_names.contains(&sym.name) && reach.may_reach(store, &sym, env.lower_bound)? {
                risk_names.insert(sym.name.clone());
            }
            if include_tests {
                changed_seeds.push(sym.id);
            }
            symbols.push(ChangedSymbol {
                uid: sym.uid,
                name: sym.name,
                path: fd.path.clone(),
                change: change.to_string(),
                change_basis: change_basis.to_string(),
                signature_changed,
                test_depth_limited: false,
                processes: procs,
            });
        }
    }

    let uncovered = scan_uncovered(store, root, &blobs, file_diffs)?;
    // A deleted symbol has no edges left; its former callers are the
    // unresolved sites that still write its name.
    let mut file_symbols: HashMap<i64, Vec<SymbolRow>> = HashMap::default();
    let compacted = compacted_sites(store, root, &uncovered.unanchored)?;
    for (gone, destination_path) in &uncovered.unanchored {
        let extra = compacted.get(&gone.name).map_or(&[][..], Vec::as_slice);
        if let BTreeEntry::Vacant(entry) = envelopes.entry(gone.name.clone()) {
            entry.insert(store.envelope_for_name(&gone.name)?);
        }
        let stored = store.unresolved_named(&gone.name)?;
        for site in stored.iter().chain(extra) {
            // A removed definition has no graph owner to evaluate.
            risk_names.insert(gone.name.clone());
            let symbols = match file_symbols.entry(site.file_id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(store.symbols_in_file(site.file_id)?),
            };
            let caller = innermost(symbols, site.site_line);
            let path = file_path_by_id(store, site.file_id)?;
            consumers.insert(Consumer {
                of: gone.uid.clone(),
                same_file: path == *destination_path,
                path,
                line: site.site_line,
                caller: caller.map(|s| s.uid.clone()),
                basis: "unresolved_name".to_string(),
                tier: None,
            });
        }
    }

    // Count recovered sites once per name, even for multiple deleted owners.
    for (name, sites) in compacted {
        if let Some(env) = envelopes.get_mut(&name) {
            env.lower_bound = true;
            env.unresolved_same_name += sites.len() as u64;
        }
    }
    let lower_bound_names: Vec<_> = envelopes
        .iter()
        .filter_map(|(name, env)| env.lower_bound.then_some(name.as_str()))
        .collect();
    let unresolved_same_name = envelopes.values().map(|env| env.unresolved_same_name).sum();

    let affected_processes: Vec<String> = proc_set.into_iter().collect();
    let d1 = caller_ids.len();
    let nproc = affected_processes.len();
    let envelope = Envelope {
        lower_bound: !lower_bound_names.is_empty(),
        unresolved_same_name,
    };
    // No changed anchor means the graph cannot assess the diff. A clean
    // diff still has no work to assess and keeps its LOW verdict.
    let unassessed = !file_diffs.is_empty() && symbols.is_empty();
    let risk = if unassessed {
        "UNKNOWN".to_string()
    } else {
        change_risk(d1, nproc, !risk_names.is_empty())
    };
    let envelope_note = if envelope.lower_bound {
        let names = lower_bound_names.join(", ");
        let mut note = format!("lower bound: unresolved same-name call sites exist for {names}");
        if risk_names.is_empty() {
            note.push_str("; none can raise the risk");
        } else if risk_names.len() < lower_bound_names.len() {
            note.push_str("; plausible callers raise the risk for ");
            note.push_str(&risk_names.into_iter().collect::<Vec<_>>().join(", "));
        }
        note
    } else if unassessed {
        "no changed symbols mapped; inspect uncovered_changes and unanchored before assessing risk"
            .to_string()
    } else {
        "all call sites for changed symbols resolved".to_string()
    };

    let mut reads = declared::Reads::default();
    let (suggested_tests, suggested_tests_file_cap, mut suggested_tests_note) = if include_tests {
        reads = declared::Reads::load(root, file_diffs);
        suggest_tests(store, &changed_seeds, &mut symbols, reads.inputs)?
    } else {
        (Vec::new(), false, String::new())
    };

    if let Some(warning) = &reads.warning {
        if !suggested_tests_note.is_empty() {
            suggested_tests_note.push_str("; ");
        }
        suggested_tests_note.push_str(warning);
    }
    let suggested_tests_lower_bound = reads.warning.is_some()
        || suggested_tests_file_cap
        || symbols.iter().any(|s| s.test_depth_limited);
    Ok(ChangesReport {
        base,
        changed_files: file_diffs.len() as u64,
        symbols,
        affected_processes,
        consumers: consumers.into_iter().collect(),
        risk,
        envelope,
        envelope_note,
        suggested_tests,
        suggested_tests_lower_bound,
        suggested_tests_file_cap,
        suggested_tests_note,
        test_reads_warning: reads.warning,
        uncovered_changes: uncovered.changes,
        lost_uses: uncovered.lost_uses,
        lost_uses_capped: uncovered.lost_uses_capped,
        unanchored: uncovered
            .unanchored
            .into_iter()
            .map(|(gone, _)| gone)
            .collect(),
        uncovered_lower_bound: uncovered.lower_bound,
        uncovered_note: uncovered.note,
    })
}

/// Map affected symbols to the test files that exercise them.
///
/// Graph sources, deduped by file with declared reads:
/// 1. depth 0, via "direct" — a changed symbol lives in a test file itself
///    (a changed test is its own suggested test);
/// 2. depth 1..=3 — UPSTREAM callers of each changed symbol (tests call the
///    code), via "direct-caller" at depth 1 and "transitive" beyond.
///
/// Honest limitation (surfaced in the note, never guessed around): the Rust
/// extractor skips `#[test]` functions and `#[cfg(test)]` modules entirely
/// (`extract::rust_is_test_container`), so in-file Rust unit tests have no
/// graph nodes and cannot be reached by the caller walk. Non-`#[test]`
/// helper symbols in `tests/` integration files ARE indexed and do resolve.
fn suggest_tests(
    store: &GraphStore,
    seeds: &[i64],
    symbols: &mut [ChangedSymbol],
    mut inputs: BTreeMap<String, String>,
) -> Result<(Vec<SuggestedTest>, bool, String), BoxError> {
    // file -> (min depth, matched changed-symbol names)
    let mut by_file: BTreeMap<String, (u8, BTreeSet<String>)> = BTreeMap::new();
    let record = |file: String,
                  depth: u8,
                  symbol: &str,
                  map: &mut BTreeMap<String, (u8, BTreeSet<String>)>| {
        let entry = map.entry(file).or_insert_with(|| (depth, BTreeSet::new()));
        entry.0 = entry.0.min(depth);
        entry.1.insert(symbol.to_string());
    };

    // Stream IDs so probing a high-fan-in boundary stops on the first
    // unvisited caller without loading another layer of edges.
    let mut callers = store
        .conn()
        .prepare_cached("SELECT src_id FROM edges WHERE dst_id = ?1 AND kind = 'calls'")?;
    for (&seed_id, symbol) in seeds.iter().zip(symbols.iter_mut()) {
        let seed_name = &symbol.name;
        let seed_path = &symbol.path;
        // Source 1: the changed symbol is itself in a test file.
        if is_test_path(seed_path) {
            record(seed_path.clone(), 0, seed_name, &mut by_file);
        }
        // Source 2: BFS upstream over `calls` edges, depth ≤ 3.
        let mut visited: HashSet<i64> = HashSet::default();
        visited.insert(seed_id);
        let mut queue: VecDeque<(i64, u8)> = VecDeque::new();
        queue.push_back((seed_id, 0));
        // BFS discovers every node within budget before probing the
        // boundary. Back edges and shared callers cannot trigger a cutoff.
        'walk: while let Some((id, depth)) = queue.pop_front() {
            let mut rows = callers.query([id])?;
            while let Some(row) = rows.next()? {
                let src_id = row.get::<_, i64>(0)?;
                if !visited.insert(src_id) {
                    continue;
                }
                if depth == SUGGESTED_TESTS_MAX_DEPTH {
                    symbol.test_depth_limited = true;
                    break 'walk;
                }
                let d = depth + 1;
                if let Some(caller) = symbol_by_id(store, src_id)? {
                    let path = file_path_by_id(store, caller.file_id)?;
                    if is_test_path(&path) {
                        record(path, d, seed_name, &mut by_file);
                    }
                }
                queue.push_back((src_id, d));
            }
        }
    }

    // A declaration can suggest an unindexed fixture's test. Keep any
    // stronger graph witness and never infer symbol coverage from a glob.
    for file in inputs.keys() {
        by_file
            .entry(file.to_owned())
            .or_insert_with(|| (1, BTreeSet::new()));
    }
    let mut out: Vec<SuggestedTest> = by_file
        .into_iter()
        .map(|(file, (depth, matched))| SuggestedTest {
            declared_input: inputs.remove(&file),
            file,
            via: match depth {
                0 => "direct",
                1 if matched.is_empty() => "declared",
                1 => "direct-caller",
                _ => "transitive",
            }
            .to_string(),
            depth,
            matched_symbols: matched.into_iter().collect(),
        })
        .collect();
    // Nearest tests first; BTreeMap already ordered by file for ties.
    out.sort_by(|a, b| a.depth.cmp(&b.depth).then(a.file.cmp(&b.file)));

    let total = out.len();
    let lower_bound = total > SUGGESTED_TESTS_CAP;
    if lower_bound {
        out.truncate(SUGGESTED_TESTS_CAP);
    }

    let mut notes: Vec<String> = Vec::new();
    if lower_bound {
        notes.push(format!(
            "lower bound: {total} test files matched, truncated to {SUGGESTED_TESTS_CAP}"
        ));
    }
    if symbols.iter().any(|s| s.test_depth_limited) {
        notes.push(format!(
            "lower bound: unvisited callers beyond depth {SUGGESTED_TESTS_MAX_DEPTH}"
        ));
    }
    if symbols.iter().any(|s| s.path.ends_with(".rs")) {
        notes.push(
            "Rust #[test] functions and #[cfg(test)] modules are not in the graph \
             (extraction skips test containers); in-file Rust unit tests cannot be \
             suggested via the caller walk — tests/ integration helpers are covered"
                .to_string(),
        );
    }
    Ok((out, lower_bound, notes.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_risk_thresholds_and_lower_bound_bump() {
        let cases = [
            (3, 0, false, "LOW"),
            (4, 0, false, "MEDIUM"),
            (15, 8, false, "MEDIUM"),
            (16, 0, false, "HIGH"),
            (0, 9, false, "HIGH"),
            (50, 20, false, "HIGH"),
            (51, 0, false, "CRITICAL"),
            (0, 21, false, "CRITICAL"),
            (0, 0, true, "MEDIUM"),
            (4, 0, true, "HIGH"),
            (16, 0, true, "CRITICAL"),
            (51, 0, true, "CRITICAL"),
        ];
        for (d1, nproc, lb, want) in cases {
            assert_eq!(change_risk(d1, nproc, lb), want, "{d1} {nproc} {lb}");
        }
    }

    /// A diff is a protocol fixture: built line by line so an escape or an
    /// indentation slip cannot silently parse as something else.
    fn diff(lines: &[&str]) -> String {
        lines.join("\n")
    }

    #[test]
    fn header_path_reads_the_destination_side() {
        assert_eq!(
            header_path("a/src/a.ts b/src/a.ts").as_deref(),
            Some("src/a.ts")
        );
        // A rename: the destination is what the working tree holds.
        assert_eq!(
            header_path("a/src/old.ts b/src/new.ts").as_deref(),
            Some("src/new.ts")
        );
        // A path that contains " b/" itself: the LAST occurrence separates.
        assert_eq!(
            header_path("a/x b/y.ts b/x b/y.ts").as_deref(),
            Some("x b/y.ts")
        );
        // Shapes this parser refuses rather than guessing at.
        assert_eq!(header_path("src/a.ts src/a.ts"), None);
        assert_eq!(header_path("a/x b/\"quoted path\""), None);
        assert_eq!(header_path(""), None);
    }

    #[test]
    fn hunk_range_is_inclusive_and_empty_sides_are_none() {
        assert_eq!(hunk_range("12"), Some((12, 12)));
        assert_eq!(hunk_range("12,1"), Some((12, 12)));
        assert_eq!(hunk_range("12,3"), Some((12, 14)));
        // An empty side: a pure addition's `-a,0`, a pure deletion's `+c,0`.
        assert_eq!(hunk_range("12,0"), None);
        assert_eq!(hunk_range("0,0"), None);
        assert_eq!(hunk_range("0"), None);
        assert_eq!(hunk_range("x,1"), None);
        assert_eq!(hunk_range("1,x"), None);
    }

    #[test]
    fn residues_are_the_lines_no_span_covers() {
        // Fully covered: nothing is left over. This is the case a covered
        // change depends on — a residue here would abstain on every edit.
        assert_eq!(residues(5, 7, &[(1, 10)]), vec![]);
        assert_eq!(residues(5, 7, &[(5, 7)]), vec![]);
        // Nothing covers it.
        assert_eq!(residues(5, 7, &[]), vec![(5, 7)]);
        assert_eq!(residues(5, 7, &[(8, 9), (1, 4)]), vec![(5, 7)]);
        // A span far past the range must not stretch the residue to reach
        // it: a symbol elsewhere in the file says nothing about these
        // lines, and a range that grew beyond `end` would name lines the
        // change never touched.
        assert_eq!(residues(5, 7, &[(20, 21)]), vec![(5, 7)]);
        assert_eq!(residues(5, 7, &[(1, 2), (20, 21)]), vec![(5, 7)]);
        // Partial: before, after, and a hole between two spans.
        assert_eq!(residues(1, 10, &[(4, 10)]), vec![(1, 3)]);
        assert_eq!(residues(1, 10, &[(1, 6)]), vec![(7, 10)]);
        assert_eq!(residues(1, 10, &[(1, 3), (8, 12)]), vec![(4, 7)]);
        // Overlapping and unsorted spans collapse; the hole they leave is
        // what comes back.
        assert_eq!(residues(1, 10, &[(6, 12), (1, 4)]), vec![(5, 5)]);
        assert_eq!(residues(1, 10, &[(6, 12), (1, 4), (3, 7)]), vec![]);
        // A single-line range against an adjacent symbol.
        assert_eq!(residues(4, 4, &[(5, 9)]), vec![(4, 4)]);
        assert_eq!(residues(4, 4, &[(4, 9)]), vec![]);
        // The last line of the range, left over by a span that stops one
        // line short: the sweep must not treat "reached the end" as "done".
        assert_eq!(residues(5, 7, &[(5, 6)]), vec![(7, 7)]);
    }

    /// The cap decides whether the report calls itself a lower bound, so
    /// the boundary matters: a list of exactly `cap` entries lost nothing
    /// and must not be announced as truncated.
    #[test]
    fn uncovered_ranges_count_dropped_entries_without_constructing_them() {
        let mut ranges = UncoveredRanges::default();
        for index in 0..UNCOVERED_CAP {
            ranges.record(&index.to_string(), |path| UncoveredChange {
                path,
                motif: UncoveredMotif::OutsideSymbol,
                old_lines: None,
                new_lines: None,
            });
            assert_eq!(ranges.truncated_total(), None);
        }
        for _ in 0..2 {
            ranges.record("overflow", |_| {
                panic!("an entry past the cap must never be materialized")
            });
        }
        assert_eq!(ranges.truncated_total(), Some(UNCOVERED_CAP + 2));
        let paths: Vec<_> = ranges.entries.into_iter().map(|u| u.path).collect();
        assert_eq!(
            paths,
            (0..UNCOVERED_CAP)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn parse_diff_reads_both_sides_of_every_status() {
        let text = diff(&[
            "diff --git a/src/mod.ts b/src/mod.ts",
            "index 1111111..2222222 100644",
            "--- a/src/mod.ts",
            "+++ b/src/mod.ts",
            "@@ -10,2 +10,3 @@",
            "-old one",
            "-old two",
            "+new one",
            "+new two",
            "+new three",
            "@@ -40,3 +41,0 @@",
            "-gone one",
            "-gone two",
            "-gone three",
            "diff --git a/src/added.ts b/src/added.ts",
            "new file mode 100644",
            "--- /dev/null",
            "+++ b/src/added.ts",
            "@@ -0,0 +1,4 @@",
            "+a",
            "diff --git a/src/gone.ts b/src/gone.ts",
            "deleted file mode 100644",
            "--- a/src/gone.ts",
            "+++ /dev/null",
            "@@ -1,7 +0,0 @@",
            "-x",
            "",
        ]);
        let files = parse_diff(&text);
        assert_eq!(files.len(), 3, "{files:?}");

        let m = &files[0];
        assert_eq!(m.path, "src/mod.ts");
        assert_eq!(m.status, FileStatus::Modified);
        assert!(m.text);
        assert_eq!(m.old_ranges, vec![(10, 11), (40, 42)]);
        // The deletion's anchor is a new range (an adjacent symbol counts as
        // changed) but never an added one (nothing was written there).
        assert_eq!(m.new_ranges, vec![(10, 12), (41, 41)]);
        assert_eq!(m.added_ranges, vec![(10, 12)]);

        let a = &files[1];
        assert_eq!(a.path, "src/added.ts");
        assert_eq!(a.status, FileStatus::Added);
        assert_eq!(a.old_ranges, vec![]);
        assert_eq!(a.added_ranges, vec![(1, 4)]);

        let d = &files[2];
        assert_eq!(d.path, "src/gone.ts");
        assert_eq!(d.status, FileStatus::Deleted);
        assert_eq!(d.old_ranges, vec![(1, 7)]);
        assert_eq!(d.added_ranges, vec![]);
    }

    #[test]
    fn parse_diff_keeps_changes_that_carry_no_hunk() {
        // A binary patch and a mode-only change: git prints no `---`/`+++`
        // pair for either, so without the header they would be invisible and
        // the report would claim to cover a change it never read.
        let text = diff(&[
            "diff --git a/assets/logo.png b/assets/logo.png",
            "index 1111111..2222222 100644",
            "Binary files a/assets/logo.png and b/assets/logo.png differ",
            "diff --git a/scripts/run.sh b/scripts/run.sh",
            "old mode 100644",
            "new mode 100755",
            "diff --git a/src/mod.ts b/src/mod.ts",
            "--- a/src/mod.ts",
            "+++ b/src/mod.ts",
            "@@ -1 +1 @@",
            "-a",
            "+b",
            "",
        ]);
        let files = parse_diff(&text);
        assert_eq!(files.len(), 3, "{files:?}");
        let non_text: Vec<&str> = files
            .iter()
            .filter(|f| !f.text)
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(non_text, vec!["assets/logo.png", "scripts/run.sh"]);
        assert!(files.iter().any(|f| f.path == "src/mod.ts" && f.text));
    }

    #[test]
    fn parse_diff_reads_the_base_side_of_a_rename_from_the_old_path() {
        let text = diff(&[
            "diff --git a/src/old.ts b/src/new.ts",
            "similarity index 80%",
            "rename from src/old.ts",
            "rename to src/new.ts",
            "--- a/src/old.ts",
            "+++ b/src/new.ts",
            "@@ -3,1 +3,1 @@",
            "-a",
            "+b",
            "",
        ]);
        let files = parse_diff(&text);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/new.ts");
        // The base blob lives under the old path: reading `path` there would
        // miss the file and report the whole removal as unexamined.
        assert_eq!(files[0].old_path, "src/old.ts");
    }

    #[test]
    fn parse_diff_gives_an_added_file_its_own_path_as_base() {
        let text = diff(&[
            "diff --git a/src/added.ts b/src/added.ts",
            "--- /dev/null",
            "+++ b/src/added.ts",
            "@@ -0,0 +1,2 @@",
            "+a",
            "",
        ]);
        let files = parse_diff(&text);
        assert_eq!(files[0].old_path, "src/added.ts");
    }

    /// Both sides of the diff anchor a range on a symbol through this
    /// predicate, so its boundaries are the boundaries of the whole
    /// mapping: a deletion that removes exactly a function's closing line
    /// belongs to that function, and one line past it belongs to nobody.
    #[test]
    fn overlaps_includes_both_end_lines_and_stops_there() {
        let sym = [(6u32, 8u32)];
        assert!(overlaps(&sym, 6, 6), "the first line is inside");
        assert!(overlaps(&sym, 8, 8), "the last line is inside");
        assert!(overlaps(&sym, 7, 7));
        assert!(overlaps(&sym, 1, 6), "a range ending on the first line");
        assert!(overlaps(&sym, 8, 99), "a range starting on the last line");
        assert!(overlaps(&sym, 1, 99), "a range swallowing the symbol");
        assert!(!overlaps(&sym, 5, 5), "one line before");
        assert!(!overlaps(&sym, 9, 9), "one line after");
        assert!(!overlaps(&sym, 1, 5));
        assert!(!overlaps(&sym, 9, 99));
        assert!(!overlaps(&[], 6, 8), "no symbol, no anchor");
    }

    /// The file cap is reported hit when the graph exactly fills it: the
    /// walk stops at the cap, so a full graph cannot be told apart from a
    /// truncated one, and claiming completeness there would be a lie.
    #[test]
    fn cap_reached_only_when_a_cap_applies() {
        assert!(!cap_reached(50_000, None), "no cap, nothing to hit");
        assert!(!cap_reached(u64::MAX, None));
        assert!(!cap_reached(9, Some(10)));
        assert!(
            cap_reached(10, Some(10)),
            "exactly at the cap counts as hit"
        );
        assert!(cap_reached(11, Some(10)));
        assert!(cap_reached(0, Some(0)));
    }

    /// The motif of a changed file the graph does not hold. Each one sends
    /// a different message to a reader — "index it", "nothing to index",
    /// "raise the cap" — so a wrong one misdirects the fix.
    #[test]
    fn absent_motif_names_the_cause_the_build_would_give() {
        let root_dir = tempfile::Builder::new()
            .prefix("pixel-motif-")
            .tempdir()
            .unwrap();
        let root = root_dir.path();
        std::fs::write(root.join("ok.rs"), b"fn alpha() -> u32 { 1 }\n").unwrap();
        std::fs::write(root.join("notes.txt"), b"fn looks_like_rust() {}\n").unwrap();
        std::fs::write(root.join("blob.rs"), b"fn x() {}\n\0\0binary\n").unwrap();
        let oversize = usize::try_from(4 * 1024 * 1024u64).unwrap() + 1;
        std::fs::write(root.join("huge.rs"), vec![b'/'; oversize]).unwrap();
        let minified = format!("var x=\"{}\";\n", "0".repeat(70_000));
        std::fs::write(root.join("bundle.js"), minified).unwrap();

        // Indexable and absent: the cap is the cause only when one was hit.
        assert_eq!(
            absent_motif(root, "ok.rs", false),
            UncoveredMotif::NotIndexed
        );
        assert_eq!(
            absent_motif(root, "ok.rs", true),
            UncoveredMotif::ExcludedByFileCap
        );
        // The cap never explains a file the build would refuse anyway.
        assert_eq!(
            absent_motif(root, "notes.txt", true),
            UncoveredMotif::UnsupportedLanguage
        );
        assert_eq!(
            absent_motif(root, "blob.rs", true),
            UncoveredMotif::NonTextChange
        );
        assert_eq!(
            absent_motif(root, "huge.rs", true),
            UncoveredMotif::ExcludedBySize
        );
        assert_eq!(
            absent_motif(root, "bundle.js", true),
            UncoveredMotif::NotIndexed
        );
        assert_eq!(
            absent_motif(root, "vanished.rs", true),
            UncoveredMotif::NotIndexed
        );
    }

    /// The motif names are the contract's, shared with
    /// `pixel_proto::evaluate::UncoveredMotif`: a rename here renames a
    /// published field value.
    #[test]
    fn motifs_serialize_as_the_wire_vocabulary() {
        let names: Vec<String> = [
            UncoveredMotif::OutsideSymbol,
            UncoveredMotif::UnsupportedLanguage,
            UncoveredMotif::ExcludedByFileCap,
            UncoveredMotif::ExcludedBySize,
            UncoveredMotif::NotIndexed,
            UncoveredMotif::NonTextChange,
        ]
        .iter()
        .map(|m| {
            serde_json::to_value(m)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
        assert_eq!(
            names,
            [
                "outside_symbol",
                "unsupported_language",
                "excluded_by_file_cap",
                "excluded_by_size",
                "not_indexed",
                "non_text_change",
            ]
        );
    }

    /// A range that no side holds is left out of the JSON entirely, so a
    /// reader never has to tell `null` from "the other side".
    #[test]
    fn an_uncovered_change_omits_the_side_it_has_no_lines_for() {
        let v = serde_json::to_value(UncoveredChange {
            path: "src/a.ts".to_string(),
            motif: UncoveredMotif::OutsideSymbol,
            old_lines: None,
            new_lines: Some([4, 9]),
        })
        .unwrap();
        assert_eq!(v["path"], "src/a.ts");
        assert_eq!(v["motif"], "outside_symbol");
        assert_eq!(v["new_lines"], serde_json::json!([4, 9]));
        assert!(v.get("old_lines").is_none(), "{v}");
    }

    #[test]
    fn classify_should_judge_a_modified_file_symbol_against_its_base() {
        let base: HashMap<String, (String, bool)> = HashMap::from_iter([(
            "keep#function".to_string(),
            (
                "export function keep(n: number):  number {".to_string(),
                false,
            ),
        )]);
        let same_sig = "export function keep(n: number): number {";
        let new_sig = "export function keep(n: number, m: number): number {";
        let modified = FileStatus::Modified;
        assert_eq!(
            classify(&modified, Some(&base), "keep#function", same_sig, false),
            Some(("modified", "symbol", Some(false))),
            "whitespace alone is no signature change, and the body may have changed"
        );
        assert_eq!(
            classify(&modified, Some(&base), "keep#function", new_sig, false),
            Some(("modified", "symbol", Some(true)))
        );
        assert_eq!(
            classify(&modified, Some(&base), "fresh#function", same_sig, false),
            Some(("added", "symbol", None))
        );
        assert_eq!(
            classify(&modified, None, "keep#function", same_sig, false),
            Some(("modified", "file", None))
        );
        assert_eq!(
            classify(
                &FileStatus::Added,
                Some(&base),
                "keep#function",
                same_sig,
                false
            ),
            Some(("added", "file", None))
        );
        assert_eq!(
            classify(
                &FileStatus::Deleted,
                Some(&base),
                "keep#function",
                same_sig,
                false
            ),
            Some(("deleted", "file", None))
        );
    }

    /// A symbol whose signature is its whole definition (one accessor of
    /// `attr_reader :a, :b`) has nothing else that could have changed: an
    /// equal signature means unchanged, a different one is still modified.
    #[test]
    fn classify_should_find_a_definition_signature_left_equal_unchanged() {
        let base: HashMap<String, (String, bool)> = HashMap::from_iter([(
            "C#a#method".to_string(),
            ("attr_reader :a".to_string(), true),
        )]);
        let modified = FileStatus::Modified;
        assert_eq!(
            classify(&modified, Some(&base), "C#a#method", "attr_reader :a", true),
            None
        );
        assert_eq!(
            classify(
                &modified,
                Some(&base),
                "C#a#method",
                "attr_accessor :a",
                true
            ),
            Some(("modified", "symbol", Some(true)))
        );
        assert_eq!(
            classify(&modified, Some(&base), "C#b#method", "attr_reader :b", true),
            Some(("added", "symbol", None))
        );
    }

    #[test]
    fn innermost_should_pick_the_narrowest_span_holding_the_line() {
        let row = |id: i64, start_line: u32, end_line: u32| SymbolRow {
            id,
            uid: format!("f.rs#s{id}#function"),
            file_id: 1,
            name: format!("s{id}"),
            qualified: format!("s{id}"),
            kind: crate::store::SymbolKind::Function,
            start_line,
            end_line,
            sig: String::new(),
        };
        let symbols = vec![row(1, 1, 10), row(2, 3, 5), row(3, 3, 5)];
        let at = |line| innermost(&symbols, line).map(|s| s.id);
        assert_eq!(at(4), Some(2), "narrowest wins, first on a tie");
        assert_eq!(at(3), Some(2));
        assert_eq!(at(5), Some(2));
        assert_eq!(at(6), Some(1));
        assert_eq!(at(1), Some(1));
        assert_eq!(at(10), Some(1));
        assert_eq!(at(11), None);
        // Narrowest by line count, not by any other ordering of the bounds.
        let overlapping = vec![row(5, 2, 5), row(6, 1, 3)];
        assert_eq!(innermost(&overlapping, 2).map(|s| s.id), Some(6));
        let inner_late = vec![row(7, 1, 10), row(8, 8, 9)];
        assert_eq!(innermost(&inner_late, 8).map(|s| s.id), Some(8));
    }

    #[test]
    fn base_batch_preserves_index_commit_and_fallback_reads() {
        use crate::testutil::{git, init_repo};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let paths = ["a space.rs", "b.rs", "line\nbreak.rs"];
        init_repo(
            root,
            &[(paths[0], "old"), (paths[1], "two"), (paths[2], "three")],
        );
        std::fs::write(root.join(paths[0]), "new").unwrap();
        git(root, &["add", "."]);
        let runner = GitRunner::new(root);
        for (base, expected) in [(None, b"new"), (Some("HEAD"), b"old")] {
            let blobs = BaseBlobs::load(&runner, base, paths.into_iter(), 6);
            assert_eq!(blobs.cached.len(), 2);
            assert!(
                matches!(blobs.get(paths[0]), Some(std::borrow::Cow::Borrowed(bytes)) if bytes == expected)
            );
            assert_eq!(blobs.cached[paths[0]].as_slice(), expected);
            assert_eq!(blobs.cached[paths[1]].as_slice(), b"two");
            assert_eq!(&*blobs.get(paths[2]).unwrap(), b"three");
            assert!(blobs.get("absent.rs").is_none());
            let bounded = BaseBlobs::load(&runner, base, paths.into_iter(), 5);
            assert_eq!(bounded.cached.len(), 1);
            assert_eq!(&*bounded.get(paths[0]).unwrap(), expected);
            assert_eq!(&*bounded.get(paths[1]).unwrap(), b"two");
        }
    }

    #[test]
    fn validate_base_ref_rejects_leading_dash() {
        // Option injection: a base ref starting with '-' must be rejected.
        assert!(validate_base_ref("--output=/etc/passwd").is_err());
        assert!(validate_base_ref("-x").is_err());
        assert!(validate_base_ref("").is_err());
        // Valid refs pass.
        assert!(validate_base_ref("HEAD").is_ok());
        assert!(validate_base_ref("HEAD~1").is_ok());
        assert!(validate_base_ref("main").is_ok());
        assert!(validate_base_ref("abcdef1234567890").is_ok());
    }

    /// Paths of the working-tree diff of `root`, read through the real runner.
    fn worktree_diff_paths(root: &Path) -> Vec<String> {
        let out = GitRunner::new(root).diff_unified0(None).unwrap();
        parse_diff(&String::from_utf8_lossy(&out))
            .into_iter()
            .map(|f| f.path)
            .collect()
    }

    /// A directory named like the prefix keeps its name; a non-ASCII name is
    /// not quoted; `diff.noprefix` in the repo config does not strip the
    /// first path component.
    #[test]
    fn worktree_diff_paths_survive_prefix_lookalikes_unicode_and_noprefix() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let files = ["b/b/x.rs", "a/a/y.rs", "é.rs", "src/z.rs"];
        crate::testutil::init_repo(root, &files.map(|f| (f, "fn f() {}\n")));
        for f in files {
            std::fs::write(root.join(f), "fn g() {}\n").unwrap();
        }
        let want: Vec<String> = ["a/a/y.rs", "b/b/x.rs", "src/z.rs", "é.rs"]
            .map(String::from)
            .into();
        let mut got = worktree_diff_paths(root);
        got.sort();
        assert_eq!(got, want);
        crate::testutil::git(root, &["config", "diff.noprefix", "true"]);
        let mut got = worktree_diff_paths(root);
        got.sort();
        assert_eq!(got, want);
    }

    /// A git failure inside a repository is an error, not "LOW, no changes";
    /// a tree that is not a repository keeps the empty LOW report.
    #[test]
    fn detect_errors_on_a_bad_base_but_not_outside_a_repository() {
        let store = GraphStore::open_in_memory().unwrap();
        let repo = tempfile::tempdir().unwrap();
        crate::testutil::init_repo(repo.path(), &[("a.rs", "fn f() {}\n")]);
        let err = detect(&store, repo.path(), Some("no-such-ref"), false).unwrap_err();
        assert!(err.to_string().contains("no-such-ref"), "{err}");
        let plain = tempfile::tempdir().unwrap();
        let report = detect(&store, plain.path(), None, false).unwrap();
        assert_eq!((report.risk.as_str(), report.changed_files), ("LOW", 0));
    }
}
