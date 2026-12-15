// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Sniper-target candidate generators — the graph-side signals behind
//! `gitpixel targets`. Each generator returns path-keyed rows in a total
//! deterministic order (strength desc, path asc) so fusion upstream is
//! byte-stable across runs.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::params;

use crate::impact::{file_path_by_id, split_ident_words, symbol_by_id};
use crate::store::{Envelope, GraphStore, StoreError, SymbolRow};

/// A file that defines symbols whose split words intersect the task keywords.
#[derive(Debug, Clone)]
pub struct SymbolHit {
    pub path: String,
    /// Matched (symbol, matched-keyword) pairs, capped at 5 per file.
    pub symbols: Vec<(SymbolRow, String)>,
    /// Distinct task keywords matched anywhere in this file's symbol names.
    pub distinct_keywords: usize,
    /// True when an exact token (backticked identifier) equals the name of a
    /// symbol that defines code. An external `mod foo;` names a file, so it
    /// does not count: the declaring file is not where the module's code is.
    /// An inline `mod foo { … }` defines code here, so it does count.
    pub exact_name_hit: bool,
}

const MAX_SYMBOLS_PER_FILE: usize = 5;

struct HitAcc {
    symbols: Vec<(SymbolRow, String)>,
    matched_words: BTreeSet<String>,
    exact_name_hit: bool,
}

/// Pins a multi-statement read to one SQLite read snapshot.
///
/// When the connection is in autocommit mode (no active caller transaction),
/// opens a deferred read transaction (`BEGIN`) so SQLite acquires one WAL read
/// mark on the first `SELECT` and holds it across every pass, then releases it
/// via `ROLLBACK` on drop. When the caller already holds a transaction (e.g. a
/// daemon read replica), reuses it without issuing a nested `BEGIN` or
/// premature `ROLLBACK`.
#[must_use = "hold the snapshot until the final graph read"]
pub struct ReadSnapshot<'a> {
    conn: &'a rusqlite::Connection,
    owns_tx: bool,
}

impl<'a> ReadSnapshot<'a> {
    /// Keep candidate selection and all subsequent symbol lookups on the same graph.
    ///
    /// # Errors
    /// Returns the SQLite error if the read transaction cannot be started.
    pub fn begin(store: &'a GraphStore) -> Result<Self, StoreError> {
        let conn = store.conn();
        let owns_tx = conn.is_autocommit();
        if owns_tx {
            conn.execute_batch("BEGIN")?;
        }
        Ok(Self { conn, owns_tx })
    }
}

impl Drop for ReadSnapshot<'_> {
    fn drop(&mut self) {
        if self.owns_tx {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn matched_name_words(
    name: &str,
    kw: &HashSet<&str>,
    kw_bytes: &[&[u8]],
    all_ascii_kw: bool,
    exact: &HashSet<&str>,
) -> Option<(bool, Vec<String>)> {
    let exact_name = exact.contains(name);
    // Only use the ASCII case-insensitive prefilter when both the symbol name
    // and every keyword are pure ASCII; non-ASCII identifiers (e.g. `Kernel`
    // U+212A) or non-ASCII keywords go straight to Unicode-aware splitting.
    if !exact_name
        && all_ascii_kw
        && name.is_ascii()
        && !kw_bytes
            .iter()
            .any(|needle| contains_ascii_ci(name.as_bytes(), needle))
    {
        return None;
    }
    let matched: Vec<String> = split_ident_words(name)
        .into_iter()
        .filter(|w| kw.contains(w.as_str()))
        .collect();
    if matched.is_empty() && !exact_name {
        None
    } else {
        Some((exact_name, matched))
    }
}

fn record_symbol_hit(
    by_path: &mut BTreeMap<String, HitAcc>,
    path: String,
    sym: SymbolRow,
    module_decl: bool,
    exact_name: bool,
    matched: &[String],
) {
    // An external module declaration (`mod foo;`) names a file rather
    // than defining what is in it: an exact token matching it must not
    // grant the declaring file the exact-name promotion. An inline
    // `mod foo { … }` defines code here and keeps the promotion. Either
    // form still counts as a plain keyword symbol hit below.
    let is_exact = !module_decl && exact_name;
    if matched.is_empty() && !is_exact {
        return;
    }
    let acc = by_path.entry(path).or_insert_with(|| HitAcc {
        symbols: Vec::new(),
        matched_words: BTreeSet::new(),
        exact_name_hit: false,
    });
    acc.exact_name_hit |= is_exact;
    for w in matched {
        acc.matched_words.insert(w.clone());
    }
    if acc.symbols.len() < MAX_SYMBOLS_PER_FILE {
        let matched_kw = if is_exact {
            sym.name.clone()
        } else {
            matched.first().cloned().unwrap_or_default()
        };
        acc.symbols.push((sym, matched_kw));
    }
}

fn finalize_symbol_hits(by_path: BTreeMap<String, HitAcc>) -> Vec<SymbolHit> {
    let mut out: Vec<SymbolHit> = by_path
        .into_iter()
        .map(|(path, acc)| SymbolHit {
            path,
            distinct_keywords: acc.matched_words.len(),
            exact_name_hit: acc.exact_name_hit,
            symbols: acc.symbols,
        })
        .collect();
    out.sort_by(|a, b| {
        b.exact_name_hit
            .cmp(&a.exact_name_hit)
            .then(b.distinct_keywords.cmp(&a.distinct_keywords))
            .then(b.symbols.len().cmp(&a.symbols.len()))
            .then(a.path.cmp(&b.path))
    });
    out
}

/// Two-phase pass over the symbols table inside a single SQLite read snapshot:
/// first scan only `(id, name)` via the covering `idx_symbols_name` index, then
/// fetch full symbol columns and file paths in ascending rowid order solely for
/// rows whose `split_ident_words(name)` intersects `keywords` (or matches
/// `exact_tokens`), streaming each match directly into per-file accumulators.
/// Output sorted: exact hits first, then distinct-keyword count desc, then
/// matched-symbol count desc, then path asc.
pub fn symbol_hits(
    store: &GraphStore,
    keywords: &[String],
    exact_tokens: &[String],
) -> Result<Vec<SymbolHit>, StoreError> {
    symbol_hits_with_hook(store, keywords, exact_tokens, || {})
}

fn symbol_hits_with_hook<F: FnOnce()>(
    store: &GraphStore,
    keywords: &[String],
    exact_tokens: &[String],
    between_passes: F,
) -> Result<Vec<SymbolHit>, StoreError> {
    let kw: HashSet<&str> = keywords.iter().map(String::as_str).collect();
    let kw_bytes: Vec<&[u8]> = kw.iter().map(|w| w.as_bytes()).collect();
    let all_ascii_kw = kw_bytes.iter().all(|b| b.is_ascii());
    let exact: HashSet<&str> = exact_tokens.iter().map(String::as_str).collect();
    if kw.is_empty() && exact.is_empty() {
        return Ok(Vec::new());
    }

    let _snapshot = ReadSnapshot::begin(store)?;

    let mut matched_ids: Vec<(i64, bool, Vec<String>)> = Vec::new();
    {
        let mut scan = store.conn().prepare("SELECT id, name FROM symbols")?;
        let mut rows = scan.query([])?;
        while let Some(r) = rows.next()? {
            let name = r.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
            if let Some((exact_name, words)) =
                matched_name_words(name, &kw, &kw_bytes, all_ascii_kw, &exact)
            {
                matched_ids.push((r.get(0)?, exact_name, words));
            }
        }
    }
    between_passes();
    if matched_ids.is_empty() {
        return Ok(Vec::new());
    }
    // Fetch in ascending rowid order so large match sets read B-tree leaves
    // sequentially and each file's symbols arrive in extraction order,
    // streaming directly into `by_path` without materializing every matched
    // `SymbolRow` in memory at once.
    matched_ids.sort_unstable_by_key(|(id, _, _)| *id);

    let mut fetch = store.conn().prepare_cached(
        "SELECT s.id, s.uid, s.file_id, s.name, s.qualified, s.kind,
                s.start_line, s.end_line, s.sig, f.path, s.module_decl
         FROM symbols s JOIN files f ON f.id = s.file_id
         WHERE s.id = ?1",
    )?;
    let mut by_path: BTreeMap<String, HitAcc> = BTreeMap::new();
    for (id, exact_name, words) in matched_ids {
        let mut rows = fetch.query(params![id])?;
        if let Some(r) = rows.next()? {
            let sym = SymbolRow {
                id: r.get(0)?,
                uid: r.get(1)?,
                file_id: r.get(2)?,
                name: r.get(3)?,
                qualified: r.get(4)?,
                kind: crate::store::SymbolKind::parse(&r.get::<_, String>(5)?),
                start_line: r.get(6)?,
                end_line: r.get(7)?,
                sig: r.get(8)?,
            };
            let path: String = r.get(9)?;
            let module_decl: bool = r.get(10)?;
            record_symbol_hit(&mut by_path, path, sym, module_decl, exact_name, &words);
        }
    }
    Ok(finalize_symbol_hits(by_path))
}

/// [`symbol_hits`] restricted to `candidate_paths` inside a single SQLite read
/// snapshot. Resolves each candidate via `files(path)` and `idx_symbols_file`
/// (visiting the `symbols` table for candidate files' names) and fetches full
/// symbol columns only for matching rows.
pub fn symbol_hits_in_paths(
    store: &GraphStore,
    keywords: &[String],
    exact_tokens: &[String],
    candidate_paths: &[String],
) -> Result<Vec<SymbolHit>, StoreError> {
    symbol_hits_in_paths_with_hook(store, keywords, exact_tokens, candidate_paths, || {})
}

fn symbol_hits_in_paths_with_hook<F: FnMut()>(
    store: &GraphStore,
    keywords: &[String],
    exact_tokens: &[String],
    candidate_paths: &[String],
    mut after_file_scan: F,
) -> Result<Vec<SymbolHit>, StoreError> {
    let kw: HashSet<&str> = keywords.iter().map(String::as_str).collect();
    let kw_bytes: Vec<&[u8]> = kw.iter().map(|w| w.as_bytes()).collect();
    let all_ascii_kw = kw_bytes.iter().all(|b| b.is_ascii());
    let exact: HashSet<&str> = exact_tokens.iter().map(String::as_str).collect();
    if (kw.is_empty() && exact.is_empty()) || candidate_paths.is_empty() {
        return Ok(Vec::new());
    }

    let _snapshot = ReadSnapshot::begin(store)?;

    let mut file_stmt = store
        .conn()
        .prepare_cached("SELECT id FROM files WHERE path = ?1")?;
    let mut sym_scan = store
        .conn()
        .prepare_cached("SELECT id, name FROM symbols WHERE file_id = ?1 ORDER BY id")?;
    let mut sym_fetch = store.conn().prepare_cached(
        "SELECT id, uid, file_id, name, qualified, kind, start_line, end_line, sig, module_decl
         FROM symbols WHERE id = ?1",
    )?;

    let mut seen_paths: HashSet<&str> = HashSet::default();
    let mut by_path: BTreeMap<String, HitAcc> = BTreeMap::new();
    for path in candidate_paths {
        if !seen_paths.insert(path.as_str()) {
            continue;
        }
        let mut file_rows = file_stmt.query(params![path])?;
        let Some(file_row) = file_rows.next()? else {
            continue;
        };
        let file_id: i64 = file_row.get(0)?;
        drop(file_rows);

        let mut matched_ids: Vec<(i64, bool, Vec<String>)> = Vec::new();
        {
            let mut rows = sym_scan.query(params![file_id])?;
            while let Some(r) = rows.next()? {
                let name = r.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
                if let Some((exact_name, words)) =
                    matched_name_words(name, &kw, &kw_bytes, all_ascii_kw, &exact)
                {
                    matched_ids.push((r.get(0)?, exact_name, words));
                }
            }
        }
        after_file_scan();
        for (id, exact_name, words) in matched_ids {
            let mut rows = sym_fetch.query(params![id])?;
            if let Some(r) = rows.next()? {
                let sym = SymbolRow {
                    id: r.get(0)?,
                    uid: r.get(1)?,
                    file_id: r.get(2)?,
                    name: r.get(3)?,
                    qualified: r.get(4)?,
                    kind: crate::store::SymbolKind::parse(&r.get::<_, String>(5)?),
                    start_line: r.get(6)?,
                    end_line: r.get(7)?,
                    sig: r.get(8)?,
                };
                let module_decl: bool = r.get(9)?;
                record_symbol_hit(
                    &mut by_path,
                    path.clone(),
                    sym,
                    module_decl,
                    exact_name,
                    &words,
                );
            }
        }
    }
    Ok(finalize_symbol_hits(by_path))
}

/// Threshold above which [`symbol_word_files`] maps matched `file_id`s to
/// paths via one sequential covering scan of `files(id, path)` instead of
/// per-id primary-key lookups.
const FILE_PATH_BULK_SCAN_THRESHOLD: usize = 2_000;

/// Covering-index-only symbol-word lookup for relevance scoring, executed
/// inside a single SQLite read snapshot: returns each file path and every
/// matched lowercase word across all of its symbols' names (uncapped, unlike
/// [`symbol_hits`]'s five-symbol display cap) without touching the `symbols`
/// table heap.
///
/// Pass 1 scans `idx_symbols_name` `(id, name)` zero-copy to find matching
/// symbol ids. Pass 2 scans `idx_symbols_file` `(id, file_id)` to map matched
/// symbol ids to file ids. Pass 3 resolves only the matched file ids to paths.
pub fn symbol_word_files(
    store: &GraphStore,
    keywords: &[String],
) -> Result<Vec<(String, BTreeSet<String>)>, StoreError> {
    symbol_word_files_with_hook(store, keywords, || {})
}

fn symbol_word_files_with_hook<F: FnOnce()>(
    store: &GraphStore,
    keywords: &[String],
    between_passes: F,
) -> Result<Vec<(String, BTreeSet<String>)>, StoreError> {
    let kw: HashSet<&str> = keywords.iter().map(String::as_str).collect();
    if kw.is_empty() {
        return Ok(Vec::new());
    }
    let kw_bytes: Vec<&[u8]> = kw.iter().map(|w| w.as_bytes()).collect();
    let all_ascii_kw = kw_bytes.iter().all(|b| b.is_ascii());
    let empty_exact: HashSet<&str> = HashSet::default();

    let _snapshot = ReadSnapshot::begin(store)?;

    let mut by_sym: HashMap<i64, Vec<String>> = HashMap::default();
    {
        let mut scan = store.conn().prepare("SELECT id, name FROM symbols")?;
        let mut rows = scan.query([])?;
        while let Some(r) = rows.next()? {
            let name = r.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
            if let Some((_, words)) =
                matched_name_words(name, &kw, &kw_bytes, all_ascii_kw, &empty_exact)
            {
                by_sym.insert(r.get(0)?, words);
            }
        }
    }
    between_passes();
    if by_sym.is_empty() {
        return Ok(Vec::new());
    }

    let mut by_file: HashMap<i64, BTreeSet<String>> = HashMap::default();
    {
        let mut scan = store.conn().prepare("SELECT id, file_id FROM symbols")?;
        let mut rows = scan.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            if let Some(words) = by_sym.get(&id) {
                let file_id: i64 = r.get(1)?;
                let entry = by_file.entry(file_id).or_default();
                for word in words {
                    entry.insert(word.clone());
                }
            }
        }
    }

    let mut out: Vec<(String, BTreeSet<String>)> = Vec::with_capacity(by_file.len());
    if by_file.len() <= FILE_PATH_BULK_SCAN_THRESHOLD {
        let mut stmt = store
            .conn()
            .prepare_cached("SELECT path FROM files WHERE id = ?1")?;
        for (file_id, words) in by_file {
            let mut rows = stmt.query(params![file_id])?;
            if let Some(row) = rows.next()? {
                out.push((row.get(0)?, words));
            }
        }
    } else {
        let mut stmt = store.conn().prepare("SELECT id, path FROM files")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let file_id: i64 = row.get(0)?;
            if let Some(words) = by_file.remove(&file_id) {
                out.push((row.get(1)?, words));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// [`symbol_word_files`] restricted to `candidate_paths` inside a single
/// SQLite read snapshot. Resolves each candidate via `files(path)` and
/// `idx_symbols_file`; `SELECT name FROM symbols WHERE file_id = ?1` still
/// visits the `symbols` table for candidate files to collect every matching
/// symbol word (uncapped).
pub fn symbol_word_files_in_paths(
    store: &GraphStore,
    keywords: &[String],
    candidate_paths: &[String],
) -> Result<Vec<(String, BTreeSet<String>)>, StoreError> {
    symbol_word_files_in_paths_with_hook(store, keywords, candidate_paths, || {})
}

fn symbol_word_files_in_paths_with_hook<F: FnMut()>(
    store: &GraphStore,
    keywords: &[String],
    candidate_paths: &[String],
    mut after_file_lookup: F,
) -> Result<Vec<(String, BTreeSet<String>)>, StoreError> {
    let kw: HashSet<&str> = keywords.iter().map(String::as_str).collect();
    if kw.is_empty() || candidate_paths.is_empty() {
        return Ok(Vec::new());
    }
    let kw_bytes: Vec<&[u8]> = kw.iter().map(|w| w.as_bytes()).collect();
    let all_ascii_kw = kw_bytes.iter().all(|b| b.is_ascii());
    let empty_exact: HashSet<&str> = HashSet::default();

    let _snapshot = ReadSnapshot::begin(store)?;

    let mut file_stmt = store
        .conn()
        .prepare_cached("SELECT id FROM files WHERE path = ?1")?;
    let mut sym_stmt = store
        .conn()
        .prepare_cached("SELECT name FROM symbols WHERE file_id = ?1")?;

    let mut seen: HashSet<&str> = HashSet::default();
    let mut out: Vec<(String, BTreeSet<String>)> = Vec::new();
    for path in candidate_paths {
        if !seen.insert(path.as_str()) {
            continue;
        }
        let mut file_rows = file_stmt.query(params![path])?;
        let Some(file_row) = file_rows.next()? else {
            continue;
        };
        let file_id: i64 = file_row.get(0)?;
        drop(file_rows);

        after_file_lookup();

        let mut words: BTreeSet<String> = BTreeSet::new();
        let mut sym_rows = sym_stmt.query(params![file_id])?;
        while let Some(r) = sym_rows.next()? {
            let name = r.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?;
            if let Some((_, matched)) =
                matched_name_words(name, &kw, &kw_bytes, all_ascii_kw, &empty_exact)
            {
                words.extend(matched);
            }
        }
        if !words.is_empty() {
            out.push((path.clone(), words));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// 1-hop expansion from seed symbol ids over ALL edge kinds: files containing
/// callers (incoming) and callees (outgoing) of the seeds, excluding the seed
/// files themselves. Returns `(path, reason)` preserving seed order, deduped
/// on path keeping the first reason.
pub fn neighbor_files(
    store: &GraphStore,
    seed_symbol_ids: &[i64],
) -> Result<Vec<(String, String)>, StoreError> {
    let mut seed_files: HashSet<i64> = HashSet::default();
    let mut seeds: Vec<(i64, String)> = Vec::new();
    for &id in seed_symbol_ids {
        if let Some(sym) = symbol_by_id(store, id)? {
            seed_files.insert(sym.file_id);
            seeds.push((id, sym.name));
        }
    }

    let mut seen: HashSet<String> = HashSet::default();
    let mut out: Vec<(String, String)> = Vec::new();
    for (id, name) in &seeds {
        for (edges, label) in [
            (store.edges_to(*id, None)?, "caller of"),
            (store.edges_from(*id, None)?, "callee of"),
        ] {
            // Deterministic within a seed: neighbor symbol id ascending.
            let mut nbrs: Vec<i64> = edges
                .iter()
                .map(|e| {
                    if label == "caller of" {
                        e.src_id
                    } else {
                        e.dst_id
                    }
                })
                .collect();
            nbrs.sort_unstable();
            nbrs.dedup();
            for nbr in nbrs {
                let Some(sym) = symbol_by_id(store, nbr)? else {
                    continue;
                };
                if seed_files.contains(&sym.file_id) {
                    continue;
                }
                let path = file_path_by_id(store, sym.file_id)?;
                if path.is_empty() || !seen.insert(path.clone()) {
                    continue;
                }
                out.push((path, format!("{label} `{name}`")));
            }
        }
    }
    Ok(out)
}

/// Files import-adjacent to the seed files, both directions, via
/// `imports.resolved_file_id`. Returns `(path, reason)`, seed order preserved,
/// deduped on path, seed files excluded.
pub fn import_adjacent_files(
    store: &GraphStore,
    seed_file_paths: &[String],
) -> Result<Vec<(String, String)>, StoreError> {
    let mut seed_ids: Vec<(i64, String)> = Vec::new();
    let mut seed_set: HashSet<String> = HashSet::default();
    for p in seed_file_paths {
        if let Some(f) = store.file_by_path(p)? {
            seed_ids.push((f.id, p.clone()));
            seed_set.insert(p.clone());
        }
    }

    let mut seen: HashSet<String> = HashSet::default();
    let mut out: Vec<(String, String)> = Vec::new();
    for (fid, seed_path) in &seed_ids {
        // Files this seed imports.
        let mut stmt = store.conn().prepare(
            "SELECT DISTINCT f.path FROM imports i JOIN files f ON f.id = i.resolved_file_id
             WHERE i.file_id = ?1 ORDER BY f.path",
        )?;
        let imported: Vec<String> = stmt
            .query_map(params![fid], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<_, _>>()?;
        for p in imported {
            if !seed_set.contains(&p) && seen.insert(p.clone()) {
                out.push((p, format!("imported by {seed_path}")));
            }
        }
        // Files that import this seed.
        let mut stmt = store.conn().prepare(
            "SELECT DISTINCT f.path FROM imports i JOIN files f ON f.id = i.file_id
             WHERE i.resolved_file_id = ?1 ORDER BY f.path",
        )?;
        let importers: Vec<String> = stmt
            .query_map(params![fid], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<_, _>>()?;
        for p in importers {
            if !seed_set.contains(&p) && seen.insert(p.clone()) {
                out.push((p, format!("imports {seed_path}")));
            }
        }
    }
    Ok(out)
}

/// Files sharing a cluster with any seed symbol (excluding the "misc" bucket
/// — it is noise by construction). Reason names the cluster and, when the
/// cluster's stored keywords intersect the task keywords, says so.
pub fn cluster_co_files(
    store: &GraphStore,
    seed_symbol_ids: &[i64],
    task_keywords: &[String],
) -> Result<Vec<(String, String)>, StoreError> {
    let kw: HashSet<&str> = task_keywords.iter().map(String::as_str).collect();
    let mut seed_files: HashSet<i64> = HashSet::default();
    for &id in seed_symbol_ids {
        if let Some(sym) = symbol_by_id(store, id)? {
            seed_files.insert(sym.file_id);
        }
    }

    let mut seen: HashSet<String> = HashSet::default();
    let mut out: Vec<(String, String)> = Vec::new();
    for &id in seed_symbol_ids {
        let mut stmt = store.conn().prepare(
            "SELECT c.id, c.label, c.keywords FROM clusters c
             JOIN cluster_members cm ON cm.cluster_id = c.id
             WHERE cm.symbol_id = ?1 AND c.label != 'misc' ORDER BY c.id",
        )?;
        let clusters: Vec<(i64, String, String)> = stmt
            .query_map(params![id], |r| {
                Ok((r.get(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?
            .collect::<std::result::Result<_, _>>()?;
        for (cid, label, keywords) in clusters {
            let kw_overlap = keywords
                .split(',')
                .map(str::trim)
                .any(|k| !k.is_empty() && kw.contains(k));
            let mut stmt = store.conn().prepare(
                "SELECT DISTINCT f.path FROM cluster_members cm
                 JOIN symbols s ON s.id = cm.symbol_id
                 JOIN files f ON f.id = s.file_id
                 WHERE cm.cluster_id = ?1 ORDER BY f.path",
            )?;
            let paths: Vec<String> = stmt
                .query_map(params![cid], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<_, _>>()?;
            for p in paths {
                let in_seed = store
                    .file_by_path(&p)?
                    .is_some_and(|f| seed_files.contains(&f.id));
                if in_seed || !seen.insert(p.clone()) {
                    continue;
                }
                let mut reason = format!("same cluster '{label}'");
                if kw_overlap {
                    reason.push_str(" (cluster keywords match task)");
                }
                out.push((p, reason));
            }
        }
    }
    Ok(out)
}

/// Aggregate epistemic envelope over all matched symbol names — the sum of
/// same-name unresolved call sites (mirrors `GraphStore::envelope_for_name`).
pub fn envelope_for_names(store: &GraphStore, names: &[&str]) -> Result<Envelope, StoreError> {
    let unique: BTreeSet<&str> = names.iter().copied().collect();
    let mut total: u64 = 0;
    for name in unique {
        total += store.envelope_for_name(name)?.unresolved_same_name;
    }
    Ok(Envelope {
        lower_bound: total > 0,
        unresolved_same_name: total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{EdgeKind, EdgeRow, GraphStore, SymbolKind, Tier};

    fn sym(store: &GraphStore, file_id: i64, file: &str, name: &str) -> i64 {
        store
            .insert_symbol(
                file_id,
                &format!("{file}#{name}#function"),
                name,
                name,
                SymbolKind::Function,
                1,
                5,
                "",
            )
            .unwrap()
    }

    fn call(store: &GraphStore, src: i64, dst: i64) {
        store
            .insert_edge(&EdgeRow {
                src_id: src,
                dst_id: dst,
                kind: EdgeKind::Calls,
                tier: Tier::Exact,
                site_line: 1,
                site_byte: None,
                receiver: None,
                callee: None,
            })
            .unwrap();
    }

    #[test]
    fn symbol_hits_matches_split_words_and_exact_tokens() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let fa = store
            .replace_file("src/auth/login.ts", "oid", "ts")
            .unwrap();
        let fb = store
            .replace_file("src/util/strings.ts", "oid", "ts")
            .unwrap();
        sym(&store, fa, "src/auth/login.ts", "loginUser");
        sym(&store, fa, "src/auth/login.ts", "login_session");
        sym(&store, fb, "src/util/strings.ts", "padLeft");

        let hits = symbol_hits(
            &store,
            &["login".into(), "session".into()],
            &["loginUser".into()],
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "src/auth/login.ts");
        assert!(hits[0].exact_name_hit);
        assert_eq!(hits[0].distinct_keywords, 2);
        assert_eq!(hits[0].symbols.len(), 2);
    }

    #[test]
    fn symbol_hits_exact_matches_inline_modules_but_not_external_declarations() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let main = store.replace_file("src/main.rs", "oid", "rs").unwrap();
        let lib = store.replace_file("src/lib.rs", "oid", "rs").unwrap();
        // `mod search_compat;` in main.rs names another file …
        let decl = store
            .insert_symbol(
                main,
                "src/main.rs#search_compat#module",
                "search_compat",
                "search_compat",
                SymbolKind::Module,
                1,
                1,
                "mod search_compat;",
            )
            .unwrap();
        store.mark_module_decl(decl).unwrap();
        // … while `mod search_compat { … }` in lib.rs defines code there.
        store
            .insert_symbol(
                lib,
                "src/lib.rs#search_compat#module",
                "search_compat",
                "search_compat",
                SymbolKind::Module,
                1,
                10,
                "mod search_compat {",
            )
            .unwrap();

        let hits = symbol_hits(
            &store,
            &["search".into(), "compat".into()],
            &["search_compat".into()],
        )
        .unwrap();
        let declaring_file = hits.iter().find(|h| h.path == "src/main.rs").unwrap();
        assert!(
            !declaring_file.exact_name_hit,
            "an external `mod` declaration must not exact-match: {declaring_file:?}"
        );
        let inline_file = hits.iter().find(|h| h.path == "src/lib.rs").unwrap();
        assert!(
            inline_file.exact_name_hit,
            "an inline module defines the code an exact probe names: {inline_file:?}"
        );
    }

    #[test]
    fn neighbor_files_returns_callers_and_callees_excluding_seeds() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let fa = store.replace_file("src/a.ts", "oid", "ts").unwrap();
        let fb = store.replace_file("src/b.ts", "oid", "ts").unwrap();
        let fc = store.replace_file("src/c.ts", "oid", "ts").unwrap();
        let a = sym(&store, fa, "src/a.ts", "alpha");
        let b = sym(&store, fb, "src/b.ts", "beta");
        let c = sym(&store, fc, "src/c.ts", "gamma");
        call(&store, b, a); // b calls a  → b is a caller of alpha
        call(&store, a, c); // a calls c  → c is a callee of alpha

        let nbrs = neighbor_files(&store, &[a]).unwrap();
        assert_eq!(nbrs.len(), 2);
        assert_eq!(nbrs[0], ("src/b.ts".into(), "caller of `alpha`".into()));
        assert_eq!(nbrs[1], ("src/c.ts".into(), "callee of `alpha`".into()));
    }

    #[test]
    fn import_adjacency_both_directions() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let fa = store.replace_file("src/a.ts", "oid", "ts").unwrap();
        let fb = store.replace_file("src/b.ts", "oid", "ts").unwrap();
        let fc = store.replace_file("src/c.ts", "oid", "ts").unwrap();
        // a imports b; c imports a.
        store.insert_import(fa, "./b", Some(fb), &[]).unwrap();
        store.insert_import(fc, "./a", Some(fa), &[]).unwrap();

        let adj = import_adjacent_files(&store, &["src/a.ts".into()]).unwrap();
        assert_eq!(adj.len(), 2);
        assert_eq!(adj[0], ("src/b.ts".into(), "imported by src/a.ts".into()));
        assert_eq!(adj[1], ("src/c.ts".into(), "imports src/a.ts".into()));
    }

    #[test]
    fn cluster_co_files_skips_misc_and_seed_files() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let fa = store.replace_file("src/a.ts", "oid", "ts").unwrap();
        let fb = store.replace_file("src/b.ts", "oid", "ts").unwrap();
        let fm = store.replace_file("src/m.ts", "oid", "ts").unwrap();
        let a = sym(&store, fa, "src/a.ts", "alpha");
        let b = sym(&store, fb, "src/b.ts", "beta");
        let m = sym(&store, fm, "src/m.ts", "mu");
        let conn = store.conn();
        conn.execute(
            "INSERT INTO clusters (id, label, cohesion, keywords) VALUES (1, 'auth', 0.9, 'login,session')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO clusters (id, label, cohesion, keywords) VALUES (2, 'misc', 0.1, '')",
            [],
        )
        .unwrap();
        for (cid, sid) in [(1, a), (1, b), (2, m)] {
            conn.execute(
                "INSERT INTO cluster_members (cluster_id, symbol_id) VALUES (?1, ?2)",
                params![cid, sid],
            )
            .unwrap();
        }

        let co = cluster_co_files(&store, &[a], &["login".into()]).unwrap();
        assert_eq!(co.len(), 1);
        assert_eq!(co[0].0, "src/b.ts");
        assert!(co[0].1.contains("same cluster 'auth'"));
        assert!(co[0].1.contains("keywords match task"));
    }

    #[test]
    fn envelope_sums_unresolved_over_names() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let fa = store.replace_file("src/a.ts", "oid", "ts").unwrap();
        store
            .insert_unresolved_call(fa, "alpha", None, 3, None, "calls")
            .unwrap();
        store
            .insert_unresolved_call(fa, "alpha", None, 9, None, "calls")
            .unwrap();
        store
            .insert_unresolved_call(fa, "beta", None, 4, None, "calls")
            .unwrap();

        let env = envelope_for_names(&store, &["alpha", "beta", "alpha"]).unwrap();
        assert!(env.lower_bound);
        assert_eq!(env.unresolved_same_name, 3);

        let env = envelope_for_names(&store, &["nope"]).unwrap();
        assert!(!env.lower_bound);
        assert_eq!(env.unresolved_same_name, 0);
    }

    #[test]
    fn symbol_hits_in_paths_matches_full_scan_on_candidate_superset() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let mut candidates = Vec::new();
        for i in 0..40 {
            let path = format!("pkg/mod_{i:02}.rs");
            let fid = store.replace_file(&path, "oid", "rust").unwrap();
            let name = if i % 10 == 0 {
                candidates.push(path.clone());
                format!("batchReader{i}")
            } else {
                format!("otherWorker{i}")
            };
            store
                .insert_symbol(
                    fid,
                    &format!("{path}#{name}#function"),
                    &name,
                    &name,
                    SymbolKind::Function,
                    1,
                    5,
                    &format!("fn {name}()"),
                )
                .unwrap();
        }
        // Include a decoy candidate and duplicate path to verify dedup & filtering.
        candidates.push("pkg/mod_01.rs".to_string());
        candidates.push("pkg/mod_00.rs".to_string());
        candidates.push("pkg/missing.rs".to_string());

        let kw = vec!["batch".to_string()];
        let exact = vec!["batchReader20".to_string()];
        let full = symbol_hits(&store, &kw, &exact).unwrap();
        let narrowed = symbol_hits_in_paths(&store, &kw, &exact, &candidates).unwrap();
        let summary = |hits: &[SymbolHit]| -> Vec<(String, bool, usize, Vec<String>)> {
            hits.iter()
                .map(|h| {
                    (
                        h.path.clone(),
                        h.exact_name_hit,
                        h.distinct_keywords,
                        h.symbols.iter().map(|(s, _)| s.name.clone()).collect(),
                    )
                })
                .collect()
        };
        assert_eq!(summary(&narrowed), summary(&full));
        assert_eq!(narrowed.len(), 4);
        assert_eq!(narrowed[0].path, "pkg/mod_20.rs");
        assert!(narrowed[0].exact_name_hit);

        let wf_full = symbol_word_files(&store, &kw).unwrap();
        let wf_narrow = symbol_word_files_in_paths(&store, &kw, &candidates).unwrap();
        assert_eq!(wf_narrow, wf_full);
        assert_eq!(wf_full.len(), 4);
        assert!(wf_full.iter().all(|(_, words)| words.contains("batch")));
    }

    #[test]
    fn unicode_symbol_matching_preserves_kelvin_sign_and_non_ascii_keywords() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let f_kelvin = store.replace_file("src/kelvin.rs", "oid", "rust").unwrap();
        let f_ascii = store.replace_file("src/ascii.rs", "oid", "rust").unwrap();
        let f_cafe = store.replace_file("src/cafe.rs", "oid", "rust").unwrap();
        let f_other = store.replace_file("src/other.rs", "oid", "rust").unwrap();
        sym(&store, f_kelvin, "src/kelvin.rs", "\u{212A}ernel");
        sym(&store, f_ascii, "src/ascii.rs", "Kernel");
        sym(&store, f_cafe, "src/cafe.rs", "CaféMaker");
        sym(&store, f_other, "src/other.rs", "other_fn");

        let all_paths: Vec<String> = vec![
            "src/kelvin.rs".into(),
            "src/ascii.rs".into(),
            "src/cafe.rs".into(),
            "src/other.rs".into(),
        ];

        // U+212A Kelvin sign (`Kernel`) lowercases to `kernel` under Unicode
        // splitting and must match alongside ASCII `Kernel`.
        let kw = vec!["kernel".to_string()];
        let hits = symbol_hits(&store, &kw, &[]).unwrap();
        let hit_paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(hit_paths, vec!["src/ascii.rs", "src/kelvin.rs"]);
        assert_eq!(hits[0].symbols[0].0.name, "Kernel");
        assert_eq!(hits[1].symbols[0].0.name, "\u{212A}ernel");

        let hits_narrow = symbol_hits_in_paths(&store, &kw, &[], &all_paths).unwrap();
        let narrow_paths: Vec<&str> = hits_narrow.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(narrow_paths, hit_paths);

        let wf = symbol_word_files(&store, &kw).unwrap();
        let wf_narrow = symbol_word_files_in_paths(&store, &kw, &all_paths).unwrap();
        let expected_wf = vec![
            (
                "src/ascii.rs".to_string(),
                BTreeSet::from(["kernel".into()]),
            ),
            (
                "src/kelvin.rs".to_string(),
                BTreeSet::from(["kernel".into()]),
            ),
        ];
        assert_eq!(wf, expected_wf);
        assert_eq!(wf_narrow, expected_wf);

        // Non-ASCII keyword must also bypass the ASCII prefilter.
        let non_ascii_kw = vec!["café".to_string()];
        let cafe_hits = symbol_hits(&store, &non_ascii_kw, &[]).unwrap();
        assert_eq!(cafe_hits.len(), 1);
        assert_eq!(cafe_hits[0].path, "src/cafe.rs");
        assert_eq!(cafe_hits[0].symbols[0].0.name, "CaféMaker");
        assert_eq!(
            symbol_word_files(&store, &non_ascii_kw).unwrap(),
            vec![("src/cafe.rs".to_string(), BTreeSet::from(["café".into()]))]
        );
        assert_eq!(
            symbol_word_files_in_paths(&store, &non_ascii_kw, &all_paths).unwrap(),
            vec![("src/cafe.rs".to_string(), BTreeSet::from(["café".into()]))]
        );
    }

    #[test]
    fn symbol_hits_pins_one_wal_snapshot_across_concurrent_rowid_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let mut writer = GraphStore::open(&db).unwrap();
        let fa = writer.replace_file("src/a.rs", "oid", "rust").unwrap();
        let id = sym(&writer, fa, "src/a.rs", "batch_runner");
        assert_eq!(id, 1);

        let reader = GraphStore::open_read_only(&db).unwrap();
        let kw = vec!["batch".to_string()];
        let hits = symbol_hits_with_hook(&reader, &kw, &[], || {
            // Replace rowid 1 with an unrelated symbol on a second WAL
            // connection between Pass 1 and Pass 2.
            let conn = writer.conn();
            conn.execute("DELETE FROM symbols WHERE id = 1", [])
                .unwrap();
            conn.execute(
                "INSERT INTO symbols (id, uid, file_id, name, qualified, kind, start_line, end_line, sig)
                 VALUES (1, 'src/a.rs#unrelated#function', ?1, 'unrelated', 'unrelated', 'function', 1, 5, '')",
                params![fa],
            )
            .unwrap();
        })
        .unwrap();

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "src/a.rs");
        assert_eq!(hits[0].symbols.len(), 1);
        assert_eq!(hits[0].symbols[0].0.name, "batch_runner");
        assert!(
            reader.conn().is_autocommit(),
            "ReadSnapshot must release its read transaction on return"
        );
        // Subsequent reads see the committed replacement.
        assert!(symbol_hits(&reader, &kw, &[]).unwrap().is_empty());
        let after = symbol_hits(&reader, &["unrelated".into()], &[]).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].symbols[0].0.name, "unrelated");
    }

    #[test]
    fn symbol_word_files_pins_one_wal_snapshot_across_concurrent_rowid_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let mut writer = GraphStore::open(&db).unwrap();
        let fa = writer.replace_file("src/a.rs", "oid", "rust").unwrap();
        let fb = writer.replace_file("src/b.rs", "oid", "rust").unwrap();
        let id = sym(&writer, fa, "src/a.rs", "batch_runner");
        assert_eq!(id, 1);
        sym(&writer, fb, "src/b.rs", "other_worker");

        let reader = GraphStore::open_read_only(&db).unwrap();
        let kw = vec!["batch".to_string()];
        let wf = symbol_word_files_with_hook(&reader, &kw, || {
            // Reassign rowid 1 to `src/b.rs` with name `unrelated` between
            // Pass 1 (idx_symbols_name) and Pass 2 (idx_symbols_file).
            let conn = writer.conn();
            conn.execute("DELETE FROM symbols WHERE id = 1", [])
                .unwrap();
            conn.execute(
                "INSERT INTO symbols (id, uid, file_id, name, qualified, kind, start_line, end_line, sig)
                 VALUES (1, 'src/b.rs#unrelated#function', ?1, 'unrelated', 'unrelated', 'function', 1, 5, '')",
                params![fb],
            )
            .unwrap();
        })
        .unwrap();

        assert_eq!(
            wf,
            vec![("src/a.rs".to_string(), BTreeSet::from(["batch".into()]))],
            "Pass 2 must see the same WAL snapshot as Pass 1, never `src/b.rs` / `unrelated`"
        );
        assert!(reader.conn().is_autocommit());
        assert!(symbol_word_files(&reader, &kw).unwrap().is_empty());
    }

    #[test]
    fn in_paths_reads_pin_one_wal_snapshot_across_concurrent_writes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let mut writer = GraphStore::open(&db).unwrap();
        let fa = writer.replace_file("src/a.rs", "oid", "rust").unwrap();
        let id = sym(&writer, fa, "src/a.rs", "batch_runner");
        assert_eq!(id, 1);

        let reader = GraphStore::open_read_only(&db).unwrap();
        let kw = vec!["batch".to_string()];
        let candidates = vec!["src/a.rs".to_string()];

        // Mutate between sym_scan and sym_fetch in `symbol_hits_in_paths`.
        let mut mutated = false;
        let hits = symbol_hits_in_paths_with_hook(&reader, &kw, &[], &candidates, || {
            if !mutated {
                mutated = true;
                let conn = writer.conn();
                conn.execute("DELETE FROM symbols WHERE id = 1", [])
                    .unwrap();
                conn.execute(
                    "INSERT INTO symbols (id, uid, file_id, name, qualified, kind, start_line, end_line, sig)
                     VALUES (1, 'src/a.rs#unrelated#function', ?1, 'unrelated', 'unrelated', 'function', 1, 5, '')",
                    params![fa],
                )
                .unwrap();
            }
        })
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].symbols[0].0.name, "batch_runner");
        assert!(reader.conn().is_autocommit());

        // Restore `batch_runner`, then mutate between file lookup and symbol
        // scan in `symbol_word_files_in_paths`.
        writer
            .conn()
            .execute("UPDATE symbols SET name = 'batch_runner' WHERE id = 1", [])
            .unwrap();
        let mut mutated = false;
        let wf = symbol_word_files_in_paths_with_hook(&reader, &kw, &candidates, || {
            if !mutated {
                mutated = true;
                writer
                    .conn()
                    .execute("UPDATE symbols SET name = 'unrelated' WHERE id = 1", [])
                    .unwrap();
            }
        })
        .unwrap();
        assert_eq!(
            wf,
            vec![("src/a.rs".to_string(), BTreeSet::from(["batch".into()]))]
        );
        assert!(reader.conn().is_autocommit());
    }

    #[test]
    fn multi_pass_reads_reuse_caller_transaction_without_nested_begin() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let mut writer = GraphStore::open(&db).unwrap();
        let fa = writer.replace_file("src/a.rs", "oid", "rust").unwrap();
        sym(&writer, fa, "src/a.rs", "batch_runner");

        let reader = GraphStore::open_read_only(&db).unwrap();
        // Caller opens a read transaction and pins a WAL snapshot (the pattern
        // daemon read replicas use).
        reader.conn().execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .conn()
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))
            .unwrap();
        assert!(!reader.conn().is_autocommit());

        // Writer commits a replacement after the caller pinned its snapshot.
        writer
            .conn()
            .execute("UPDATE symbols SET name = 'unrelated' WHERE id = 1", [])
            .unwrap();

        let kw = vec!["batch".to_string()];
        let candidates = vec!["src/a.rs".to_string()];
        let hits = symbol_hits(&reader, &kw, &[]).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].symbols[0].0.name, "batch_runner");
        assert!(!reader.conn().is_autocommit());

        let hits_in = symbol_hits_in_paths(&reader, &kw, &[], &candidates).unwrap();
        assert_eq!(hits_in.len(), 1);
        assert_eq!(hits_in[0].symbols[0].0.name, "batch_runner");
        assert!(!reader.conn().is_autocommit());

        let wf = symbol_word_files(&reader, &kw).unwrap();
        assert_eq!(
            wf,
            vec![("src/a.rs".to_string(), BTreeSet::from(["batch".into()]))]
        );
        assert!(!reader.conn().is_autocommit());

        let wf_in = symbol_word_files_in_paths(&reader, &kw, &candidates).unwrap();
        assert_eq!(
            wf_in,
            vec![("src/a.rs".to_string(), BTreeSet::from(["batch".into()]))]
        );
        assert!(!reader.conn().is_autocommit());

        reader.conn().execute_batch("ROLLBACK").unwrap();
        assert!(reader.conn().is_autocommit());
        // After the caller's transaction ends, a fresh read sees `unrelated`.
        assert!(symbol_hits(&reader, &kw, &[]).unwrap().is_empty());
    }
}

#[cfg(test)]
mod contract_tests;
