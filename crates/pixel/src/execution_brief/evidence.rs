// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! The live evidence source of the prompt-start brief.
//!
//! A warm daemon answers when one serves the repository; otherwise the same
//! facts come from read-only readers over the published index and graph.
//! Neither route builds an index or a graph, refreshes one, or starts a
//! daemon (`autostart.rs` does that, beside the brief, for the next prompt):
//! local graph reads require freshness; daemon graph reads opt into the
//! published generation and preserve its staleness notice. Hook requests share one daemon deadline so
//! a slow reply leaves time for text evidence from the published shard.

use std::collections::{HashMap, HashSet};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pixel_daemon::Request;
use pixel_daemon::relevance::{keyword_df, relevance_on, row_weight};
use pixel_graph::GraphStore;
use pixel_graph::build::{
    EXTRACTOR_VERSION, EXTRACTOR_VERSION_KEY, FRESHNESS_KEY, FRESHNESS_WITHHELD,
    freshness_signature_trusting_stat,
};
use pixel_index::delta::{DeltaState, delta_shard_path};
use pixel_index::indexset::IndexSet;
use pixel_index::shard::Shard;
use pixel_index::{GramExtractor, TrigramExtractor, gitsync};
use pixel_proto::{MeaningResult, Relevance};
use serde_json::Value;

use super::chain::{
    CONCEPT_ROWS, CallerHit, Evidence, Flow, Found, HistoryHit, MAX_TARGETS, MeaningHit,
    RelevanceAnswer, RichFound, RichHit, SEARCH_ROWS, SYMBOL_ROWS, Staleness, StatusProbe,
    SymbolHit,
};
use super::git_changes;
use super::graph_reads;
use super::kinds::{ChangeScope, Changes, FlowNode, RepoMap};
use super::relevance::{CoFileStat, KeywordStat, RelevanceInput};

/// The path search's bound: the daemon's `evaluate` default and its
/// `trace` depth, so the local route searches the same radius the
/// daemon's does.
const FLOW_DEPTH: u32 = 8;

/// Targets the relevance probe asks `targets_facts` for: as many files as a
/// brief lists. It asks for the relevance block alone (`relevance_only`); a
/// daemon that predates the flag ignores it and ranks this many targets too.
const RELEVANCE_TARGETS: usize = 8;

/// First `targets_facts` algorithm version that carries `facts.relevance`.
const RELEVANCE_ALGORITHM_VERSION: u64 = 2;

/// Repo-map file count up to which every indexed file is verified against its
/// stored `blob_oid` on the daemon route.
const REPO_MAP_FULL_VERIFY_FILES: usize = 256;

/// Bound re-selection when removing stale files exposes more stale declarations.
/// One full overview shows at most 30 areas × 4 faces plus 6 entry points.
const REPO_MAP_SAMPLE_VERIFY_FILES: usize = 160;

/// Where the facts come from, decided once per brief.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    /// A current daemon is serving this repository.
    Daemon,
    /// Read-only readers over the published index and graph.
    Local,
}

/// The evidence source of one brief.
struct Live {
    staleness: Staleness,
    root: PathBuf,
    route: Route,
    /// Hook requests reserve the tail of the window for local text reads.
    daemon_until: Option<Instant>,
    /// The graph, opened read-only and checked for currency on first use;
    /// the failure is kept so the next operation does not repeat the check.
    graph: Mutex<Option<Result<GraphStore, String>>>,
    /// The text index, opened once for the several searches of one brief
    /// (the region pack makes a handful); the failure is kept too.
    set: Mutex<Option<Result<Arc<IndexSet>, String>>>,
    /// Per-file `blob_oid` verification cache for direct graph reads on the
    /// daemon route, so repeated reads in one brief never re-hash a file.
    verified_files: Mutex<HashMap<String, bool>>,
}

/// The live source for `root`: the daemon when its socket answers a ping on
/// this build's protocol within `deadline`, the local readers otherwise.
pub(super) fn open(
    root: &Path,
    deadline: Instant,
    daemon_until: Option<Instant>,
) -> Box<dyn Evidence> {
    let route = if daemon_serves(root, daemon_until.map_or(deadline, |end| end.min(deadline))) {
        Route::Daemon
    } else {
        Route::Local
    };
    let mut live = Live::new(root, route);
    // No listener is the normal local route. A stalled ping, like a stalled
    // request, should never spend the recovery time checking the graph.
    if route == Route::Daemon || daemon_until.is_some_and(|end| Instant::now() >= end) {
        live.daemon_until = daemon_until;
    }
    Box::new(live)
}

impl Live {
    fn new(root: &Path, route: Route) -> Self {
        Self {
            staleness: Staleness::default(),
            root: root.to_path_buf(),
            route,
            daemon_until: None,
            graph: Mutex::new(None),
            set: Mutex::new(None),
            verified_files: Mutex::new(HashMap::new()),
        }
    }

    fn text_only(&self) -> bool {
        self.daemon_until.is_some_and(|end| Instant::now() >= end)
    }

    /// One request to the daemon on its own connection.
    fn ask(&self, request: &Request, deadline: Instant) -> Result<Value, String> {
        let deadline = self.daemon_until.map_or(deadline, |end| end.min(deadline));
        let mut stream = connect(&self.root, deadline)
            .ok_or_else(|| "no daemon answered within the window".to_string())?;
        let response = crate::roundtrip_by(&mut stream, request, Some(unix_ms_at(deadline)))
            .ok_or_else(|| "the daemon did not answer within the window".to_string())?;
        if response.ok
            && response
                .epistemics
                .as_ref()
                .is_some_and(|e| e.staleness_ms.is_some())
        {
            self.staleness.mark();
        }
        crate::unwrap_response(response)
    }

    /// Never label new working-tree text with an old graph location.
    fn caller_source(&self, store: &GraphStore, path: &str, deadline: Instant) -> Option<String> {
        if Instant::now() >= deadline {
            return None;
        }
        let file = store.file_by_path(path).ok()??;
        let bytes = pixel_index::index::read_regular_bounded(
            &self.root.join(path),
            pixel_index::index::MAX_FILE_BYTES,
        )
        .ok()?;
        if pixel_graph::build::content_oid(&bytes) != file.blob_oid {
            self.staleness.mark();
            return None;
        }
        String::from_utf8(bytes).ok()
    }

    /// Run `read` on the graph once it is open and valid for this route:
    /// on the daemon route, trust the published graph signature (no full-tree
    /// stat walk inside the hook); on the local route, verify the working tree
    /// against the stored freshness signature.
    fn with_graph<T>(
        &self,
        read: impl FnOnce(&GraphStore) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.text_only() {
            return Err("daemon window ended".into());
        }
        let mut slot = self.graph.lock().unwrap_or_else(PoisonError::into_inner);
        match slot.get_or_insert_with(|| match self.route {
            Route::Daemon => open_published_graph(&self.root),
            Route::Local => open_current_graph(&self.root),
        }) {
            Ok(store) => read(store),
            Err(reason) => Err(reason.clone()),
        }
    }

    /// Whether `path` on disk is still a regular file whose bytes match the
    /// `blob_oid` recorded in `store`. Only runs on [`Route::Daemon`], where
    /// [`open_published_graph`] skips the full-tree freshness walk; caches
    /// each path for the lifetime of this brief.
    fn file_matches_graph(&self, store: &GraphStore, path: &str) -> bool {
        if self.route != Route::Daemon {
            return true;
        }
        let mut cache = self
            .verified_files
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(&fresh) = cache.get(path) {
            return fresh;
        }
        let fresh = store
            .file_by_path(path)
            .ok()
            .flatten()
            .and_then(|row| {
                let bytes = pixel_index::index::read_regular_bounded(
                    &self.root.join(&row.path),
                    pixel_index::index::MAX_FILE_BYTES,
                )
                .ok()?;
                Some(pixel_graph::build::content_oid(&bytes) == row.blob_oid)
            })
            .unwrap_or(false);
        cache.insert(path.to_owned(), fresh);
        fresh
    }

    fn verified_word_leads(
        &self,
        store: &GraphStore,
        query: &str,
        limit: usize,
        deadline: Instant,
    ) -> Result<Vec<MeaningHit>, String> {
        let mut leads = super::words::leads(store, query, limit, deadline)?;
        if self.route != Route::Daemon || leads.is_empty() {
            return Ok(leads);
        }
        let before = leads.len();
        leads.retain(|lead| self.file_matches_graph(store, &lead.path));
        if leads.len() < before {
            self.staleness.mark();
            if leads.is_empty() {
                return Err("the graph is stale".into());
            }
        }
        Ok(leads)
    }

    fn verified_repo_map(
        &self,
        store: &GraphStore,
        mut map: RepoMap,
        deadline: Instant,
    ) -> Result<RepoMap, String> {
        if self.route != Route::Daemon || map.files.is_empty() {
            return Ok(map);
        }
        let full = map.files.len() <= REPO_MAP_FULL_VERIFY_FILES;
        let mut checked = HashSet::new();
        loop {
            let mut stale = HashSet::new();
            let mut verify = |path: &str| {
                if Instant::now() >= deadline {
                    return Err("out of time".to_owned());
                }
                if checked.insert(path.to_owned()) {
                    if !full && checked.len() > REPO_MAP_SAMPLE_VERIFY_FILES {
                        return Err("the graph is stale".to_owned());
                    }
                    if !self.file_matches_graph(store, path) {
                        self.staleness.mark();
                        stale.insert(path.to_owned());
                    }
                }
                Ok(())
            };
            if full {
                for file in &map.files {
                    verify(&file.path)?;
                }
            } else {
                // Selection depends on scores and primary-file area boundaries.
                // Re-run the renderer after removal to check any replacements.
                super::kinds::map_lines_with_paths(&map, &mut verify)?;
            }
            if stale.is_empty() {
                return Ok(map);
            }
            map.files.retain(|file| !stale.contains(&file.path));
            map.tops.retain(|top| !stale.contains(&top.path));
            map.mains.retain(|top| !stale.contains(&top.path));
            map.symbols = map.files.iter().map(|file| file.symbols).sum();
            if map.files.is_empty() {
                return Err("the graph is stale".into());
            }
            if full {
                return Ok(map);
            }
        }
    }

    /// The plain-word leads from the graph: the one this brief already opened,
    /// or, on the daemon route, the published graph verified by its stored
    /// freshness signature plus per-file `blob_oid` checks on returned leads.
    fn graph_word_leads(
        &self,
        query: &str,
        limit: usize,
        deadline: Instant,
    ) -> Result<Vec<MeaningHit>, String> {
        let opened = self
            .graph
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        if opened || self.route == Route::Local {
            return self
                .with_graph(|store| self.verified_word_leads(store, query, limit, deadline));
        }
        let store = open_published_graph(&self.root)?;
        self.verified_word_leads(&store, query, limit, deadline)
    }

    /// The text index, once proven to only need reading.
    fn index_set(&self) -> Result<Arc<IndexSet>, String> {
        let mut slot = self.set.lock().unwrap_or_else(PoisonError::into_inner);
        slot.get_or_insert_with(|| {
            if !index_current(&self.root) {
                return Err("the text index does not cover HEAD".to_string());
            }
            IndexSet::open_or_build(&self.root, Box::new(TrigramExtractor))
                .map(Arc::new)
                .map_err(|error| error.to_string())
        })
        .clone()
    }

    /// The rows of the local text index whose line matches `pattern`.
    fn local_grep(&self, pattern: &str, limit: usize) -> Result<RichFound, String> {
        let set = self.index_set()?;
        let (rows, stats) = set
            .search_page_filtered(pattern, 0, Some(limit), None, None)
            .map_err(|error| error.to_string())?;
        Ok(RichFound {
            hits: rows
                .into_iter()
                .filter(|row| !pixel_index::index::credential_path(Path::new(&row.path)))
                .map(|row| RichHit {
                    path: row.path,
                    line: row.line_number,
                    text: (!row.line.is_empty()).then_some(row.line),
                })
                .collect(),
            capped: stats.truncated,
        })
    }

    /// The concept index on the already-open graph store: same cascade as
    /// the daemon's `find-code`, defaults only — never an `ensure_graph`
    /// or a signal build.
    fn local_concept(&self, phrase: &str) -> Result<RichFound, String> {
        self.with_graph(|store| {
            let outcome = pixel_graph::concept_resolve::resolve(
                store,
                phrase,
                &pixel_graph::concept_resolve::ResolveOptions {
                    limit: CONCEPT_ROWS,
                    ..Default::default()
                },
            )
            .map_err(|error| error.to_string())?;
            Ok(RichFound {
                hits: outcome
                    .matches
                    .iter()
                    .map(|m| RichHit {
                        path: m.path.clone(),
                        line: u64::from(m.start_line),
                        text: concept_text(m),
                    })
                    .collect(),
                capped: outcome.scan_capped,
            })
        })
    }

    /// The picked definition's body from the file itself, bounded to the
    /// token budget's ~4 chars each — the local `pack-context`.
    fn local_context(&self, hit: &SymbolHit, budget_tokens: usize) -> Result<String, String> {
        let text = std::fs::read_to_string(self.root.join(&hit.path)).map_err(|e| e.to_string())?;
        let max_chars = budget_tokens.saturating_mul(4);
        let start = (hit.start_line as usize).saturating_sub(1);
        let rows = (hit.end_line.max(hit.start_line) as usize).saturating_sub(start);
        let mut body = String::new();
        for line in text.lines().skip(start).take(rows.max(1)) {
            if body.len() + line.len() + 1 > max_chars {
                break;
            }
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(line);
        }
        if body.is_empty() {
            return Err("empty definition".to_string());
        }
        Ok(body)
    }

    /// `impact d1` on the local graph kept to callers under a test path —
    /// the same rows `uses`' `caller_test_files` would keep.
    fn local_test_files(&self, uid: &str) -> Result<Vec<String>, String> {
        self.with_graph(|store| {
            let data = pixel_daemon::api::impact_on_graph(store, uid, "upstream", Some(1))?;
            if data.get("candidates").is_some() {
                return Err("the name is ambiguous, a uid is needed".into());
            }
            let mut files: Vec<String> = data
                .get("d1_will_break")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|caller| caller.get("path").and_then(Value::as_str))
                .filter(|path| pixel_proto::query::looks_like_test_path(path))
                .map(ToString::to_string)
                .collect();
            files.sort();
            files.dedup();
            Ok(files)
        })
    }

    /// A call path on the local graph: uid resolution by name, then the
    /// bounded BFS of `pixel_graph::trace`.
    fn local_flow(&self, from: &str, to: &str) -> Result<Flow, String> {
        self.with_graph(|store| {
            let from_uid = resolve_uid(store, from)?;
            let to_uid = resolve_uid(store, to)?;
            let result = pixel_graph::trace::trace(store, &from_uid, &to_uid, FLOW_DEPTH)
                .map_err(|error| error.to_string())?;
            Ok(if result.found {
                Flow::Path {
                    hops: result.hops.iter().map(|hop| hop.name.clone()).collect(),
                    notes: Vec::new(),
                }
            } else {
                Flow::Absent
            })
        })
    }

    /// `list-signatures` on the local graph: the file's symbols as the
    /// graph recorded them.
    fn local_skeleton(&self, file: &str) -> Result<Vec<SymbolHit>, String> {
        self.with_graph(|store| {
            let row = store
                .file_by_path(file)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("no indexed file matching '{file}'"))?;
            let symbols = store
                .symbols_in_file(row.id)
                .map_err(|error| error.to_string())?;
            Ok(symbols
                .into_iter()
                .map(|row_sym| SymbolHit {
                    uid: row_sym.uid,
                    name: row_sym.name,
                    kind: row_sym.kind.as_str().to_string(),
                    path: row.path.clone(),
                    start_line: u64::from(row_sym.start_line),
                    end_line: u64::from(row_sym.end_line),
                })
                .collect())
        })
    }

    /// `facts.relevance` computed in process over the published text index and,
    /// when it is current, the graph: what the daemon would have attached to
    /// `targets_facts`. Without a graph no keyword is structural and the block
    /// says so.
    fn local_relevance(&self, typed: &str) -> Result<Relevance, String> {
        let set = self.index_set()?;
        if self.with_graph(|_| Ok(())).is_ok() {
            self.with_graph(|store| relevance_on(&set, Some(store), typed))
        } else {
            relevance_on(&set, None, typed)
        }
    }

    /// `evaluate` on the daemon, `trace` when it cannot answer: an `Err`,
    /// a technical `{"kind":"error"}` and an `unknown` verdict all hand
    /// the question to the bounded BFS.
    fn daemon_flow(
        &self,
        from: &str,
        to: &str,
        budget_ms: u64,
        deadline: Instant,
    ) -> Result<Flow, String> {
        let request = Request::Evaluate {
            from: from.to_string(),
            to: to.to_string(),
            traversal: None,
            tiers: None,
            max_depth: None,
            time_budget_ms: Some(budget_ms.max(1)),
            scope: None,
            at_snapshot: true,

            stale_ok: true,
        };
        let reason = match self.ask(&request, deadline) {
            Ok(data) => match evaluate_flow(&data) {
                Verdict::Answer(flow) => return Ok(flow),
                Verdict::Unknown(reason) => reason,
                Verdict::Unreadable => "evaluate: unreadable reply".to_string(),
            },
            Err(reason) => reason,
        };
        let data = self.ask(
            &Request::Trace {
                from: from.to_string(),
                to: to.to_string(),

                stale_ok: true,
            },
            deadline,
        )?;
        if data.get("found").and_then(Value::as_bool) == Some(true) {
            let hops = data
                .get("hops")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|hop| hop.get("name").and_then(Value::as_str))
                .map(ToString::to_string)
                .collect();
            return Ok(Flow::Path {
                hops,
                notes: vec![format!("evaluate: {reason}")],
            });
        }
        // `trace` resolves names first and answers `{candidates}` on an
        // ambiguous endpoint: that is a naming problem, not a negative.
        if data
            .get("candidates")
            .and_then(Value::as_array)
            .is_some_and(|rows| !rows.is_empty())
        {
            return Err(format!("evaluate: {reason}; trace: ambiguous name"));
        }
        Err(format!(
            "evaluate: {reason}; trace found no path within depth {FLOW_DEPTH}"
        ))
    }
}

impl Evidence for Live {
    fn staleness(&self) -> Staleness {
        self.staleness.clone()
    }

    #[cfg_attr(test, mutants::skip)] // thin adapter over the process's plugin directories
    fn plugins(&self) -> pixel_plugin::Available {
        crate::plugin_cmd::available()
    }

    fn route(&self) -> &'static str {
        match self.route {
            Route::Daemon => "daemon",
            Route::Local => "local",
        }
    }

    fn files_with(&self, anchor: &str, deadline: Instant) -> Result<Found, String> {
        self.files_matching(anchor, deadline).map(Found::from)
    }

    fn files_matching(&self, anchor: &str, deadline: Instant) -> Result<RichFound, String> {
        self.grep(&regex::escape(anchor), SEARCH_ROWS, deadline)
    }

    fn grep(&self, pattern: &str, limit: usize, deadline: Instant) -> Result<RichFound, String> {
        match self.route {
            Route::Daemon => {
                let request = Request::Search {
                    pattern: pattern.to_string(),
                    json: true,
                    limit: Some(limit),
                    offset: None,
                    paths: None,
                    scope: None,
                    globs: Vec::new(),
                    types: Vec::new(),

                    stale_ok: true,
                };
                match self.ask(&request, deadline) {
                    Err(_) if self.text_only() && Instant::now() < deadline => {
                        self.local_grep(pattern, limit)
                    }
                    reply => Ok(search_rows(&reply?)),
                }
            }
            Route::Local => self.local_grep(pattern, limit),
        }
    }

    fn concept(&self, phrase: &str, deadline: Instant) -> Result<Found, String> {
        self.concept_matching(phrase, deadline).map(Found::from)
    }

    fn concept_matching(&self, phrase: &str, deadline: Instant) -> Result<RichFound, String> {
        match self.route {
            Route::Daemon => {
                let request = Request::Resolve {
                    phrase: phrase.to_string(),
                    limit: Some(CONCEPT_ROWS),

                    stale_ok: true,
                };
                Ok(resolve_rows(&self.ask(&request, deadline)?))
            }
            Route::Local => self.local_concept(phrase),
        }
    }

    fn context(
        &self,
        hit: &SymbolHit,
        budget_tokens: usize,
        deadline: Instant,
    ) -> Result<(String, Vec<String>), String> {
        match self.route {
            Route::Daemon => {
                let data = self.ask(
                    &Request::Context {
                        uid: hit.uid.clone(),
                        budget_tokens: Some(budget_tokens),

                        stale_ok: true,
                    },
                    deadline,
                )?;
                let body = context_body(&data)?;
                Ok((body, caps_of(&data)))
            }
            Route::Local => self
                .local_context(hit, budget_tokens)
                .map(|body| (body, Vec::new())),
        }
    }

    fn test_files(
        &self,
        uid: &str,
        deadline: Instant,
    ) -> Result<(Vec<String>, Vec<String>), String> {
        match self.route {
            Route::Daemon => {
                let data = self.ask(
                    &Request::Uses {
                        uid_or_name: uid.to_string(),
                        role: "callers".to_string(),
                        offset: None,

                        stale_ok: true,
                    },
                    deadline,
                )?;
                if data.get("candidates").is_some() {
                    return Err("the name is ambiguous, a uid is needed".into());
                }
                Ok((pixel_proto::query::caller_test_files(&data), caps_of(&data)))
            }
            Route::Local => self.local_test_files(uid).map(|files| (files, Vec::new())),
        }
    }

    fn flow(
        &self,
        from: &str,
        to: &str,
        budget_ms: u64,
        deadline: Instant,
    ) -> Result<Flow, String> {
        match self.route {
            Route::Daemon => self.daemon_flow(from, to, budget_ms, deadline),
            Route::Local => self.local_flow(from, to),
        }
    }

    fn skeleton(&self, file: &str, deadline: Instant) -> Result<Vec<SymbolHit>, String> {
        match self.route {
            Route::Daemon => {
                let data = self.ask(
                    &Request::Skeleton {
                        file: file.to_string(),

                        stale_ok: true,
                    },
                    deadline,
                )?;
                Ok(row_rows(&data, "symbols", "start_line"))
            }
            Route::Local => self.local_skeleton(file),
        }
    }

    fn status(&self, deadline: Instant) -> Result<StatusProbe, String> {
        match self.route {
            Route::Daemon => {
                let data = self.ask(&Request::Status {}, deadline)?;
                Ok(StatusProbe {
                    facts_fresh: data
                        .get("facts")
                        .and_then(|f| f.get("fresh"))
                        .and_then(Value::as_bool),
                })
            }
            // No daemon to ask, and the brief's own graph gate already
            // says whether the local graph is current — the facts index is
            // then a question the run names when it cannot answer it.
            Route::Local => Err("no daemon to probe".into()),
        }
    }

    fn history(
        &self,
        query: &str,
        limit: usize,
        deadline: Instant,
    ) -> Result<(Vec<HistoryHit>, Vec<String>), String> {
        match self.route {
            Route::Daemon => {
                let data = self.ask(
                    &Request::History {
                        query: query.to_string(),
                        facet: Some("all".to_string()),
                        limit: Some(limit),
                        // The facts db exactly as it stands: the request
                        // never ingests, builds or spawns the warmer — an
                        // absent db is an error, not a reason to write.
                        read_only: true,
                    },
                    deadline,
                )?;
                Ok((history_hits(&data)?, caps_of(&data)))
            }
            Route::Local => Err("history needs a running daemon".into()),
        }
    }

    fn task_facts(&self, task: &str, deadline: Instant) -> Result<Vec<String>, String> {
        match self.route {
            Route::Daemon => {
                let data = self.ask(
                    &Request::TargetsFacts {
                        task: task.to_string(),
                        limit: Some(MAX_TARGETS),
                        relevance_only: false,
                        stale_ok: true,
                    },
                    deadline,
                )?;
                targets_of(&data).ok_or_else(|| {
                    data.get("reason").and_then(Value::as_str).map_or_else(
                        || "facts did not name targets".to_string(),
                        |reason| format!("facts: {reason}"),
                    )
                })
            }
            Route::Local => Err("task facts need a running daemon".into()),
        }
    }

    fn relevance(&self, typed: &str, deadline: Instant) -> Result<RelevanceAnswer, String> {
        let reply = match self.route {
            Route::Daemon => self
                .ask(
                    &Request::TargetsFacts {
                        task: typed.to_string(),
                        limit: Some(RELEVANCE_TARGETS),
                        relevance_only: true,
                        stale_ok: true,
                    },
                    deadline,
                )
                .and_then(|data| relevance_block(&data)),
            Route::Local if self.text_only() => Err("no daemon answered within the window".into()),
            Route::Local => self.local_relevance(typed),
        };
        let block = match reply {
            Err(reason) if self.text_only() && Instant::now() < deadline => {
                let set = self.index_set().map_err(|_| reason.clone())?;
                let local = relevance_on(&set, None, typed)?;
                // Never turn a daemon miss into an empty "files: none" brief.
                if !local.cofiles.iter().any(|file| file.keywords.len() >= 2) {
                    return Err(reason);
                }
                local
            }
            reply => reply?,
        };
        Ok(relevance_answer(&block, is_french(typed)))
    }

    fn meaning(
        &self,
        query: &str,
        limit: usize,
        deadline: Instant,
    ) -> Result<Vec<MeaningHit>, String> {
        match self.route {
            Route::Daemon => {
                let data = self.ask(
                    &Request::Meaning {
                        query: query.to_string(),
                        limit: Some(limit),

                        stale_ok: true,
                    },
                    deadline,
                )?;
                meaning_hits(&data)
            }
            Route::Local => Err("meaning needs a running daemon".into()),
        }
    }

    fn word_leads(
        &self,
        query: &str,
        limit: usize,
        deadline: Instant,
    ) -> Result<Vec<MeaningHit>, String> {
        if self.text_only() {
            return Err("daemon window ended".into());
        }
        if !super::words::enabled(std::env::var(super::words::WORDS_ENV).ok().as_deref()) {
            return Err("plain-word leads are off".into());
        }
        self.graph_word_leads(query, limit, deadline)
    }

    fn semantic_hint(&self, phrase: &str) -> Option<String> {
        match self.route {
            // Read-only: the probe checks the model's on-disk marker and the
            // vector store's manifest only — it never loads a model,
            // embeds, downloads or writes. A warm index makes
            // `search-meaning` the follow-up; a cold one makes the first
            // call itself the embed step.
            Route::Daemon => {
                let probe = pixel_recall::code_search::warm_probe(&self.root);
                if !probe.model_on_disk {
                    return None;
                }
                let command = format!("pixel search-meaning {}", super::routes::q(phrase));
                Some(if probe.vectors_present {
                    format!("{command} (index warm, {} chunks)", probe.vectors_chunks)
                } else {
                    format!("{command} (model on disk; first run embeds the repo)")
                })
            }
            Route::Local => None,
        }
    }

    fn symbols(&self, name: &str, deadline: Instant) -> Result<Vec<SymbolHit>, String> {
        match self.route {
            Route::Daemon => {
                let request = Request::Symbol {
                    name: name.to_string(),
                    stale_ok: true,
                };
                Ok(symbol_hits(&self.ask(&request, deadline)?))
            }
            Route::Local => self.with_graph(|store| local_symbols(store, name)),
        }
    }

    fn scoped_calls(
        &self,
        query: &super::scoped_calls::Query,
        deadline: Instant,
    ) -> Result<super::scoped_calls::Answer, String> {
        self.with_graph(|store| {
            if Instant::now() >= deadline {
                return Err("out of time".to_owned());
            }
            if self.route == Route::Daemon {
                let target = query.file();
                let indexed = store
                    .file_by_path(target)
                    .map_err(|error| error.to_string())?
                    .is_some();
                if indexed {
                    if !self.file_matches_graph(store, target) {
                        self.staleness.mark();
                        return Err("the graph is stale".to_owned());
                    }
                } else if self.root.join(target).exists() {
                    self.staleness.mark();
                    return Err("the graph is stale".to_owned());
                }
            }
            let answer = query
                .read(store, &self.root, deadline)
                .map_err(|error| error.to_string())?;
            if self.route == Route::Daemon
                && answer
                    .paths
                    .iter()
                    .any(|path| !self.file_matches_graph(store, path))
            {
                self.staleness.mark();
                return Err("the graph is stale".to_owned());
            }
            Ok(answer)
        })
    }

    fn call_sites(
        &self,
        name: &str,
        scope: Option<&str>,
        deadline: Instant,
    ) -> Option<Vec<String>> {
        const MAX_SITES: usize = 32;
        const MAX_CALL_LINE_BYTES: usize = 240;
        self.with_graph(|store| {
            if Instant::now() >= deadline {
                return Err("out of time".into());
            }
            let uid = if let Some((module, function)) = name.split_once("::") {
                // A Rust child module adjacent to mod.rs, lib.rs or main.rs.
                let parent = Path::new(scope.ok_or("no module scope")?);
                if !matches!(
                    parent.file_name().and_then(|s| s.to_str()),
                    Some("mod.rs" | "lib.rs" | "main.rs")
                ) {
                    return Err("unknown module layout".into());
                }
                let path = parent.with_file_name(format!("{module}.rs"));
                let file = store
                    .file_by_path(path.to_str().ok_or("invalid path")?)
                    .map_err(|e| e.to_string())?
                    .ok_or("missing module")?;
                let mut matches = store
                    .symbols_in_file(file.id)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .filter(|s| s.name == function);
                let found = matches.next().ok_or("missing function")?;
                if matches.next().is_some() {
                    return Err("ambiguous function".into());
                }
                found.uid
            } else {
                resolve_uid(store, name)?
            };
            let target = store
                .symbol_by_uid(&uid)
                .map_err(|e| e.to_string())?
                .ok_or("missing target")?;
            let path_for = |id| {
                let file = store.file_by_id(id).ok()??;
                if !self.file_matches_graph(store, &file.path) {
                    self.staleness.mark();
                    return None;
                }
                (!pixel_index::index::credential_path(Path::new(&file.path))).then_some(file.path)
            };
            path_for(target.file_id).ok_or("unavailable target")?;
            let edges = store
                .edges_to(target.id, Some(pixel_graph::EdgeKind::Calls))
                .map_err(|e| e.to_string())?;
            if edges.is_empty() || edges.len() > MAX_SITES {
                return Err("no bounded roster".into());
            }
            let mut rows = Vec::new();
            for edge in edges {
                if Instant::now() >= deadline || edge.site_line == 0 {
                    return Err("incomplete call sites".into());
                }
                let caller = store
                    .symbol_by_id(edge.src_id)
                    .map_err(|e| e.to_string())?
                    .ok_or("missing caller")?;
                let path = path_for(caller.file_id).ok_or("unavailable caller")?;
                if scope.is_none_or(|file| file == path) {
                    rows.push((path, edge.site_line, caller.qualified, edge.tier.as_str()));
                }
            }
            rows.sort();
            // The roster is the answer. Read each caller file once and
            // quote only whole lines, leaving long generated lines out.
            let mut shown = Vec::with_capacity(rows.len());
            for group in rows.chunk_by(|a, b| a.0 == b.0) {
                let source = self.caller_source(store, &group[0].0, deadline);
                for (path, line, caller, tier) in group {
                    let mut row = format!("{path}:{line} {caller} [{tier}]");
                    if let Some(text) = source
                        .as_deref()
                        .and_then(|s| s.lines().nth(*line as usize - 1))
                        .filter(|s| !s.trim().is_empty() && s.len() <= MAX_CALL_LINE_BYTES)
                    {
                        row.push_str(&format!("\n{line}| {text}"));
                    }
                    shown.push(row);
                }
            }
            Ok(shown)
        })
        .ok()
    }

    fn callers(&self, target: &str, deadline: Instant) -> Result<Vec<CallerHit>, String> {
        let data = match self.route {
            Route::Daemon => self.ask(
                &Request::Impact {
                    uid_or_name: target.to_string(),
                    direction: "upstream".to_string(),
                    depth: Some(1),

                    stale_ok: true,
                },
                deadline,
            )?,
            Route::Local => self.with_graph(|store| {
                pixel_daemon::api::impact_on_graph(store, target, "upstream", Some(1))
            })?,
        };
        caller_hits(&data)
    }

    fn repo_map(&self, deadline: Instant) -> Result<RepoMap, String> {
        if Instant::now() >= deadline {
            return Err("out of time".to_string());
        }
        self.with_graph(|store| {
            let map = graph_reads::read_repo_map(store)?;
            self.verified_repo_map(store, map, deadline)
        })
    }

    fn changes(&self, scope: ChangeScope, deadline: Instant) -> Result<Changes, String> {
        git_changes::changes(&self.root, scope, deadline)
    }

    fn find_symbols(
        &self,
        terms: &[String],
        limit: usize,
        deadline: Instant,
    ) -> Result<Vec<SymbolHit>, String> {
        if Instant::now() >= deadline {
            return Err("out of time".to_string());
        }
        self.with_graph(|store| {
            let mut hits = graph_reads::read_symbols_like(store, terms, limit)?;
            if self.route != Route::Daemon || hits.is_empty() {
                return Ok(hits);
            }
            let before = hits.len();
            hits.retain(|hit| self.file_matches_graph(store, &hit.path));
            if hits.len() < before {
                self.staleness.mark();
                if hits.is_empty() {
                    return Err("the graph is stale".into());
                }
            }
            Ok(hits)
        })
    }

    fn flow_tree(
        &self,
        uid: &str,
        depth: usize,
        limit: usize,
        deadline: Instant,
    ) -> Result<Vec<FlowNode>, String> {
        if Instant::now() >= deadline {
            return Err("out of time".to_string());
        }
        self.with_graph(|store| {
            let nodes = graph_reads::read_callee_tree(store, uid, depth, limit)?;
            if self.route == Route::Daemon
                && nodes
                    .iter()
                    .any(|node| !self.file_matches_graph(store, &node.path))
            {
                self.staleness.mark();
                return Err("the graph is stale".into());
            }
            Ok(nodes)
        })
    }

    fn lines_at(
        &self,
        path: &str,
        start: u64,
        end: u64,
        deadline: Instant,
    ) -> Result<Vec<String>, String> {
        if Instant::now() >= deadline {
            return Err("out of time".to_string());
        }
        if pixel_index::index::credential_path(Path::new(path)) {
            return Err("credential-shaped path".to_string());
        }
        let text = std::fs::read_to_string(self.root.join(path)).map_err(|e| e.to_string())?;
        let skip = usize::try_from(start.saturating_sub(1)).unwrap_or(0);
        let take = usize::try_from(end.saturating_sub(start) + 1).unwrap_or(0);
        Ok(text
            .lines()
            .skip(skip)
            .take(take)
            .map(|line| line.chars().take(200).collect())
            .collect())
    }

    fn line_at(&self, path: &str, line: u64, deadline: Instant) -> Result<String, String> {
        if Instant::now() >= deadline {
            return Err("out of time".to_string());
        }
        let text = std::fs::read_to_string(self.root.join(path)).map_err(|e| e.to_string())?;
        // One line is the smallest read that answers "what is it": a header
        // like `export const X = defineMultiStyleConfig(` carries the
        // right-hand side on the line the index recorded.
        let line = text
            .lines()
            .nth(line.saturating_sub(1) as usize)
            .ok_or_else(|| "line out of range".to_string())?
            .trim();
        if line.is_empty() {
            return Err("empty line".to_string());
        }
        let mut head: String = line.chars().take(140).collect();
        if line.chars().count() > 140 {
            head.push('…');
        }
        Ok(head)
    }
}

/// `deadline` as wall-clock milliseconds since the Unix epoch, the form a
/// request carries to the daemon (`pixel_proto::REQUEST_DEADLINE_FIELD`): the
/// daemon stops at the very instant this process does.
pub(super) fn unix_ms_at(deadline: Instant) -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let at = now + deadline.saturating_duration_since(Instant::now());
    u64::try_from(at.as_millis()).unwrap_or(u64::MAX)
}

/// A connection to the repository's daemon socket whose reads and writes give
/// up when `deadline` does; `None` when nothing listens or no time is left.
pub(super) fn connect(root: &Path, deadline: Instant) -> Option<UnixStream> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())?;
    let stream = UnixStream::connect(pixel_daemon::socket_path(root)).ok()?;
    stream.set_read_timeout(Some(remaining)).ok()?;
    stream.set_write_timeout(Some(remaining)).ok()?;
    Some(stream)
}

/// Whether a daemon on this build's protocol answers a ping.
fn daemon_serves(root: &Path, deadline: Instant) -> bool {
    connect(root, deadline)
        .and_then(|mut stream| crate::roundtrip(&mut stream, &Request::Ping))
        .is_some_and(|ping| {
            ping.ok
                && ping.data().get("protocol_version").and_then(Value::as_u64)
                    == Some(pixel_daemon::api::PROTOCOL_VERSION)
        })
}

/// Whether opening the text index only reads it: the base shard is this
/// extractor's and sits at HEAD, or a delta pinned to HEAD sits on a base
/// whose commit is still here. Any other state would make
/// `IndexSet::open_or_build` build or diff, which a hook never does.
fn index_current(root: &Path) -> bool {
    let dir = root.join(pixel_index::index::SHARD_DIR);
    let extractor = TrigramExtractor.id();
    let Ok(base) = Shard::open(&dir.join(pixel_index::index::SHARD_FILE)) else {
        return false;
    };
    let (Some(head), Some(base_oid)) = (gitsync::rev_parse_head(root), base.commit_oid()) else {
        return false;
    };
    if base.extractor_id() != extractor {
        return false;
    }
    if base_oid == head {
        return true;
    }
    gitsync::commit_exists(root, base_oid)
        && DeltaState::load(&dir).is_some_and(|state| {
            state.base_oid == base_oid && state.delta_oid.as_deref() == Some(head.as_str())
        })
        && Shard::open(&delta_shard_path(&dir)).is_ok_and(|delta| delta.extractor_id() == extractor)
}

/// The published graph, read-only, once its extractor version and stored
/// freshness key confirm a signed publication (no client-side tree walk).
fn open_published_graph(root: &Path) -> Result<GraphStore, String> {
    let store = open_graph(root)?;
    let stored = store
        .meta_get(FRESHNESS_KEY)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "the graph freshness is unknown".to_string())?;
    if stored.is_empty() || stored == FRESHNESS_WITHHELD {
        return Err("the graph is stale".to_string());
    }
    Ok(store)
}

/// The published graph, read-only, once its extractor version and source
/// signature match the tree; any other state is an error that names it.
fn open_current_graph(root: &Path) -> Result<GraphStore, String> {
    let store = open_graph(root)?;
    graph_current(root, &store)?;
    Ok(store)
}

/// The published graph, read-only, from the extractor this build writes;
/// whether it covers the working tree is [`graph_current`]'s question.
fn open_graph(root: &Path) -> Result<GraphStore, String> {
    let database = root
        .join(pixel_index::index::SHARD_DIR)
        .join(pixel_daemon::api::GRAPH_DB_FILE);
    if !database.is_file() {
        return Err("the graph is not built".into());
    }
    let store = GraphStore::open_read_only(&database).map_err(|error| error.to_string())?;
    store
        .conn()
        .busy_timeout(Duration::ZERO)
        .map_err(|error| error.to_string())?;
    let version = store
        .meta_get(EXTRACTOR_VERSION_KEY)
        .map_err(|error| error.to_string())?;
    if version.as_deref() != Some(EXTRACTOR_VERSION) {
        return Err("the graph extractor is outdated".into());
    }
    Ok(store)
}

/// Whether `store` covers the working tree at `root`: its freshness
/// signature is the tree's.
fn graph_current(root: &Path, store: &GraphStore) -> Result<(), String> {
    let stored = store
        .meta_get(FRESHNESS_KEY)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "the graph freshness is unknown".to_string())?;
    let current =
        freshness_signature_trusting_stat(root, store).map_err(|error| error.to_string())?;
    if stored != current {
        return Err("the graph is stale".into());
    }
    Ok(())
}

fn local_symbols(store: &GraphStore, name: &str) -> Result<Vec<SymbolHit>, String> {
    let rows = store
        .symbols_named(name, None, SYMBOL_ROWS)
        .map_err(|error| error.to_string())?;
    let mut hits = Vec::with_capacity(rows.len());
    for row in rows {
        let path = store
            .file_by_id(row.file_id)
            .map_err(|error| error.to_string())?
            .map_or_default(|file| file.path);
        hits.push(SymbolHit {
            uid: row.uid,
            name: row.name,
            kind: row.kind.as_str().to_string(),
            path,
            start_line: u64::from(row.start_line),
            end_line: u64::from(row.end_line),
        });
    }
    Ok(hits)
}

/// `search` rows (`{path, line, text}`) with the matched text kept.
fn search_rows(data: &Value) -> RichFound {
    RichFound {
        hits: rich_rows(data, "matches", "line"),
        capped: data.get("truncated").and_then(Value::as_bool) == Some(true),
    }
}

/// `resolve` matches (`{path, start_line, kind, score, raw}`) keeping the
/// raw span's text as the row's snippet.
fn resolve_rows(data: &Value) -> RichFound {
    RichFound {
        hits: rich_rows(data, "matches", "start_line"),
        capped: data
            .get("scan_capped")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

/// `list-skeleton`/`skeleton` rows (`{name, kind, path?, start_line}`).
fn row_rows(data: &Value, key: &str, line_key: &str) -> Vec<SymbolHit> {
    data.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let path = row.get("path").and_then(Value::as_str).unwrap_or_default();
            Some(SymbolHit {
                uid: row
                    .get("uid")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                name: row.get("name")?.as_str()?.to_string(),
                kind: row
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                path: path.to_string(),
                start_line: row.get(line_key).and_then(Value::as_u64).unwrap_or(0),
                end_line: row
                    .get("end_line")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| row.get(line_key).and_then(Value::as_u64).unwrap_or(0)),
            })
        })
        .collect()
}

fn rich_rows(data: &Value, key: &str, line_key: &str) -> Vec<RichHit> {
    data.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let text = row
                .get("text")
                .or_else(|| row.get("raw"))
                .or_else(|| row.get("detail"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(ToString::to_string);
            Some(RichHit {
                path: row.get("path")?.as_str()?.to_string(),
                line: row.get(line_key).and_then(Value::as_u64).unwrap_or(0),
                text,
            })
        })
        .collect()
}

/// What an `evaluate` reply means for the path question.
enum Verdict {
    /// A found path or a proven no-path.
    Answer(Flow),
    /// `verdict: "unknown"` or an error — hand `trace` the same pair.
    Unknown(String),
    /// The reply did not fit any known shape.
    Unreadable,
}

/// `evaluate` replies serialize `pixel_proto::evaluate::Output`: an
/// `evaluation` envelope flattens `Outcome` into the `status`, `witness`,
/// `reason` and `next_actions` fields; `error` carries `code` +
/// `message`. `absent_in_snapshot` is an honest negative, `established`
/// carries the path witness, `unknown` and `error` hand the question to
/// `trace`. The `path`/`none`/`unknown` shapes the first fakes wrote stay
/// readable so a hand-built fixture still parses.
fn evaluate_flow(data: &Value) -> Verdict {
    match data.get("kind").and_then(Value::as_str) {
        Some("evaluation") => evaluation_flow(data),
        Some("path") => {
            let hops: Vec<String> = data
                .get("path")
                .or_else(|| data.get("hops"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|hop| {
                    hop.get("name")
                        .or_else(|| hop.get("uid"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                })
                .collect();
            let notes: Vec<String> = data
                .get("notes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect();
            Verdict::Answer(Flow::Path { hops, notes })
        }
        Some("none") => Verdict::Answer(Flow::Absent),
        Some("unknown") => Verdict::Unknown(
            data.get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
        ),
        Some("error") => Verdict::Unknown(
            data.get("message")
                .or_else(|| data.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("error")
                .to_string(),
        ),
        _ => Verdict::Unreadable,
    }
}

/// The `status` of a `{"kind":"evaluation"}` envelope. `absent_in_snapshot`
/// is a real answer — the relation was exhausted, so no `trace` round-trip
/// is spent confirming it.
fn evaluation_flow(data: &Value) -> Verdict {
    match data.get("status").and_then(Value::as_str) {
        Some("established") => Verdict::Answer(Flow::Path {
            hops: witness_hops(data.get("witness")),
            notes: Vec::new(),
        }),
        Some("absent_in_snapshot") => Verdict::Answer(Flow::Absent),
        Some("unknown") => Verdict::Unknown(evaluation_reason(data)),
        _ => Verdict::Unreadable,
    }
}

/// The witness a `path`/`identity` evaluation carries. Each `SymbolRef`
/// renders as the qualified segment of its `path#qualified#kind` uid —
/// first the `from` of the first edge, then every edge's `to`. `identity`
/// is a zero-length path: the target is itself the source.
fn witness_hops(witness: Option<&Value>) -> Vec<String> {
    let Some(witness) = witness else {
        return Vec::new();
    };
    let name = |symbol: &Value| {
        symbol
            .get("uid")
            .and_then(Value::as_str)
            .map(|uid| uid.split('#').nth(1).unwrap_or(uid).to_string())
    };
    match witness.get("kind").and_then(Value::as_str) {
        Some("path") => {
            let mut hops = Vec::new();
            for (i, edge) in witness
                .get("edges")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
            {
                if i == 0
                    && let Some(from) = edge.get("from").and_then(name)
                {
                    hops.push(from);
                }
                if let Some(to) = edge.get("to").and_then(name) {
                    hops.push(to);
                }
            }
            hops
        }
        Some("identity") => witness.get("symbol").and_then(name).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// `reason.code` names why the predicate could not be evaluated —
/// `graph_stale`, `ambiguous_symbol`, `symbol_not_found` and friends —
/// humanised for the `unresolved:` line, with the argument appended when
/// the reason names one.
fn evaluation_reason(data: &Value) -> String {
    let reason = data.get("reason");
    let Some(code) = reason.and_then(|r| r.get("code")).and_then(Value::as_str) else {
        return "unknown".to_string();
    };
    match reason
        .and_then(|r| r.get("argument"))
        .and_then(Value::as_str)
    {
        Some(argument) => format!("{}: {argument}", code.replace('_', " ")),
        None => code.replace('_', " "),
    }
}

/// The advisory strings an op's envelope or body carried under `caps` —
/// truncation, lower-bound and witness notes the brief must not drop.
fn caps_of(data: &Value) -> Vec<String> {
    let read = |list: &Value| {
        list.as_array().map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect::<Vec<String>>()
        })
    };
    let mut caps = data.get("caps").and_then(read).unwrap_or_default();
    if let Some(envelope) = data.get("envelope") {
        caps.extend(envelope.get("caps").and_then(read).unwrap_or_default());
    }
    caps
}

/// `history`/`dig-history` candidates (`{oid|sha, subject|message}`).
fn history_hits(data: &Value) -> Result<Vec<HistoryHit>, String> {
    let rows = data
        .get("candidates")
        .or_else(|| data.get("matches"))
        .or_else(|| data.get("results"))
        .and_then(Value::as_array)
        .ok_or_else(|| "the reply carries no history rows".to_string())?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let sha = row
                .get("sha")
                .or_else(|| row.get("oid"))
                .or_else(|| row.get("commit_oid"))
                .and_then(Value::as_str)?
                .chars()
                .take(10)
                .collect();
            let subject = row
                .get("subject")
                .or_else(|| row.get("message"))
                .and_then(Value::as_str)
                .map_or_default(|s| s.lines().next().unwrap_or("").trim().to_string());
            let text = |key: &str| {
                row.get(key)
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|value| !value.is_empty())
            };
            Some(HistoryHit {
                sha,
                subject,
                at: text("at")
                    .or_else(|| text("committed_at"))
                    .unwrap_or_default(),
                path: text("path"),
                snippet: text("snippet"),
            })
        })
        .collect())
}

/// `targets_facts` rows (`facts.targets[].path`) — the files the task
/// facts index names for the task.
fn targets_of(data: &Value) -> Option<Vec<String>> {
    let paths: Vec<String> = data
        .get("targets")
        .or_else(|| data.get("facts")?.get("targets"))
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|row| {
            row.get("path")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect();
    Some(paths)
}

/// The `facts.relevance` block of a `targets_facts` reply, or why there is
/// none: an unavailable result names its reason, and a result of an algorithm
/// version before [`RELEVANCE_ALGORITHM_VERSION`] is not trusted even if it
/// carries something under that name.
fn relevance_block(data: &Value) -> Result<Relevance, String> {
    if data.get("status").and_then(Value::as_str) == Some("unavailable") {
        return Err(data.get("reason").and_then(Value::as_str).map_or_else(
            || "facts are unavailable".to_string(),
            |reason| format!("facts: {reason}"),
        ));
    }
    let block = data
        .get("facts")
        .and_then(|facts| facts.get("relevance"))
        .ok_or_else(|| "facts carry no relevance".to_string())?;
    let version = data
        .get("inputs")
        .and_then(|inputs| inputs.get("algorithm_version"))
        .and_then(Value::as_u64);
    if version.is_none_or(|version| version < RELEVANCE_ALGORITHM_VERSION) {
        return Err(format!(
            "facts algorithm version {} predates relevance",
            version.map_or_else(|| "unknown".to_string(), |version| version.to_string())
        ));
    }
    serde_json::from_value(block.clone()).map_err(|error| format!("facts.relevance: {error}"))
}

/// Whether the prompt is French, as the task tokenizer decides it.
fn is_french(typed: &str) -> bool {
    pixel_rank::tokenize_task(typed)
        .is_ok_and(|query| query.language == pixel_rank::TaskLanguage::French)
}

/// The scorer's input from the daemon's block: each keyword weighs what
/// `row_weight` says, each co-file what the daemon summed, and a French word
/// the repository lacks entirely (no match as typed, none through a synonym)
/// is marked so the scorer gives it no weight. The co-files' lines ride along
/// in the daemon's order.
fn relevance_answer(block: &Relevance, french: bool) -> RelevanceAnswer {
    RelevanceAnswer {
        input: RelevanceInput {
            graph: block.graph,
            files_considered: block.files_considered,
            structural_files: block.structural_files,
            keywords: block
                .keywords
                .iter()
                .map(|row| KeywordStat {
                    keyword: row.keyword.clone(),
                    weight: row_weight(row, block.files_considered),
                    french_only: french && keyword_df(row) == 0 && row.via_expansion.is_none(),
                })
                .collect(),
            cofiles: block
                .cofiles
                .iter()
                .map(|cofile| CoFileStat {
                    path: cofile.path.clone(),
                    keywords: cofile.keywords.clone(),
                    weight: cofile.weight,
                    structural: cofile.structural,
                })
                .collect(),
        },
        lines: block
            .cofiles
            .iter()
            .map(|cofile| RichHit {
                path: cofile.path.clone(),
                line: cofile.line.map_or(0, u64::from),
                text: cofile
                    .text
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(ToString::to_string),
            })
            .collect(),
    }
}

/// The leads of a `meaning` reply; vectors that are not ready are an error
/// naming why, so the brief falls back to the relevance co-files.
fn meaning_hits(data: &Value) -> Result<Vec<MeaningHit>, String> {
    let result: MeaningResult = serde_json::from_value(data.clone())
        .map_err(|error| format!("meaning: unreadable reply: {error}"))?;
    match result {
        MeaningResult::Ready { hits, .. } => Ok(hits
            .into_iter()
            .map(|hit| MeaningHit {
                path: hit.path,
                start_line: hit.start_line,
                end_line: hit.end_line,
                symbol: hit.symbol,
                score: hit.score,
                snippet: hit.snippet,
            })
            .collect()),
        MeaningResult::Unavailable { reason, detail, .. } => Err(match detail {
            Some(detail) => format!("meaning {}: {detail}", reason.as_str()),
            None => format!("meaning {}", reason.as_str()),
        }),
    }
}

/// `pack-context`/`context` replies carry the packed source under
/// `body`/`context`/`text`; a reply that only names the uid is no
/// body at all.
fn context_body(data: &Value) -> Result<String, String> {
    if let Some(raw) = data
        .get("body")
        .or_else(|| data.get("context"))
        .and_then(Value::as_str)
        .filter(|body| !body.is_empty())
    {
        return Ok(raw.to_string());
    }
    let Some(rendered) = data
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    else {
        return Err("the reply carries no source body".to_string());
    };
    // `text` is the rendered pack; a signature-only reply carries no
    // snippet lines and yields an empty body, not an error.
    Ok(target_snippet(rendered).unwrap_or_default())
}

/// The target item's body inside pack-context's rendered text: its first
/// line is the item's own header (`path:range kind name — sig`), which a
/// caller rendering a `defined` line already prints, so only the indented
/// snippet lines that follow — including `… body cut` and `crux:` markers
/// — belong in the body. `None` when the pack carried signatures only.
fn target_snippet(rendered: &str) -> Option<String> {
    let mut lines = rendered.lines();
    let first = lines.next()?;
    let mut kept: Vec<&str> = Vec::new();
    // A pack that starts mid-body (no header line) keeps its first line.
    if first.starts_with("    ") {
        kept.push(first);
    }
    for line in lines {
        if !line.starts_with("    ") {
            break;
        }
        kept.push(line);
    }
    if kept.is_empty() {
        return None;
    }
    Some(
        kept.iter()
            .map(|line| line.trim_start())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// A concept match's best snippet: its detail when it differs from the
/// raw span, else the raw span itself.
fn concept_text(m: &pixel_graph::concept_resolve::ConceptMatch) -> Option<String> {
    let text = if m.detail.is_empty() {
        &m.raw
    } else {
        &m.detail
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.chars().take(140).collect())
}

/// Name → uid on the graph store: one exact symbol, or an ambiguity/
/// absence error that names what happened.
fn resolve_uid(store: &GraphStore, name_or_uid: &str) -> Result<String, String> {
    if store
        .symbol_by_uid(name_or_uid)
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Ok(name_or_uid.to_string());
    }
    let rows = store
        .symbols_named(name_or_uid, None, 2)
        .map_err(|error| error.to_string())?;
    match rows.len() {
        1 => Ok(rows[0].uid.clone()),
        0 => Err(format!("no symbol named '{name_or_uid}'")),
        _ => Err(format!("'{name_or_uid}' names more than one symbol")),
    }
}

/// `symbol` rows (`{uid, name, kind, path, start_line, end_line}`).
fn symbol_hits(data: &Value) -> Vec<SymbolHit> {
    data.get("symbols")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let text = |key: &str| row.get(key)?.as_str().map(ToString::to_string);
            let number = |key: &str| row.get(key).and_then(Value::as_u64).unwrap_or(0);
            Some(SymbolHit {
                uid: text("uid")?,
                name: text("name")?,
                kind: text("kind")?,
                path: text("path")?,
                start_line: number("start_line"),
                end_line: number("end_line"),
            })
        })
        .collect()
}

/// The direct callers of an `impact` reply, one per file and symbol. A name
/// that matched several symbols answers with candidates instead.
fn caller_hits(data: &Value) -> Result<Vec<CallerHit>, String> {
    if data.get("candidates").is_some() {
        return Err("the name is ambiguous, a uid is needed".into());
    }
    let direct = data
        .get("d1_will_break")
        .and_then(Value::as_array)
        .ok_or_else(|| "the reply carries no direct callers".to_string())?;
    let mut seen: HashSet<(&str, &str)> = HashSet::new();
    let mut callers = Vec::with_capacity(direct.len());
    for item in direct {
        let (Some(path), Some(via)) = (
            item.get("path").and_then(Value::as_str),
            item.get("name").and_then(Value::as_str),
        ) else {
            continue;
        };
        if seen.insert((path, via)) {
            callers.push(CallerHit {
                path: path.to_string(),
                via: via.to_string(),
                line: item.get("line").and_then(Value::as_u64).unwrap_or(0),
            });
        }
    }
    Ok(callers)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use serde_json::json;

    use super::*;

    const WINDOW: Duration = Duration::from_secs(5);

    fn scratch(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let _dir_tmp = tempfile::Builder::new()
            .prefix(&format!("pixel-brief-{tag}-"))
            .tempdir()
            .unwrap();
        let dir = _dir_tmp.path().to_path_buf();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (_dir_tmp, dir.canonicalize().unwrap())
    }

    /// A daemon on `root`'s socket that answers each request kind with a
    /// canned result and records every request it sees.
    struct FakeDaemon {
        seen: Arc<Mutex<Vec<Value>>>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeDaemon {
        fn start(root: &Path, protocol: u64) -> Self {
            Self::with_staleness(root, protocol, None)
        }

        fn with_staleness(root: &Path, protocol: u64, lag: Option<u64>) -> Self {
            let socket = pixel_daemon::socket_path(root);
            let _ = std::fs::remove_file(&socket);
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let (log, halt) = (Arc::clone(&seen), Arc::clone(&stop));
            let thread = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !halt.load(Ordering::SeqCst) && Instant::now() < deadline {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    // BSD hands back a non-blocking socket from a non-blocking listener.
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut line = String::new();
                    if BufReader::new(stream.try_clone().unwrap())
                        .read_line(&mut line)
                        .unwrap_or(0)
                        == 0
                    {
                        continue;
                    }
                    let request: Value = serde_json::from_str(&line).unwrap();
                    log.lock().unwrap().push(request.clone());
                    let result = match request["op"].as_str() {
                        Some("ping") => json!({"pong": true, "protocol_version": protocol}),
                        Some("search") => json!({"matches": [
                            {"path": "src/a.ts", "line": 4, "text": "x"},
                            {"path": "src/a.ts", "line": 9, "text": "y"},
                            {"path": "data/out.json", "line": 1, "text": "z"}
                        ], "truncated": true}),
                        Some("resolve") => json!({"matches": [
                            {"path": "src/retry.ts", "start_line": 12, "kind": "function"}
                        ]}),
                        Some("symbol") => json!({"symbols": [
                            {"uid": "src/a.ts#go#function", "name": "go", "kind": "function",
                             "path": "src/a.ts", "start_line": 3, "end_line": 8}
                        ]}),
                        Some("impact") => json!({"d1_will_break": [
                            {"path": "src/b.ts", "name": "main", "line": 7}
                        ]}),
                        Some("uses") => json!({"edges": [
                            {"symbol": {"path": "tests/a_test.rs"}},
                            {"symbol": {"path": "src/lib.rs"}},
                            {"symbol": {"path": "tests/a_test.rs"}}
                        ]}),
                        Some("context") => json!({"body": "fn go() {\n  go_body();\n}"}),
                        Some("evaluate") if request["to"] == "missing" => {
                            json!({"kind": "unknown", "reason": "budget"})
                        }
                        Some("evaluate") => json!({"kind": "evaluation",
                            "predicate": "path", "status": "established",
                            "answer": true,
                            "witness": {"kind": "path", "probable_edges": 0,
                                "edges": [
                                    {"from": {"uid": "src/a.ts#go#function"},
                                     "to": {"uid": "src/a.ts#mid#function"}},
                                    {"from": {"uid": "src/a.ts#mid#function"},
                                     "to": {"uid": "src/b.ts#stop#function"}}
                                ]},
                            "reason": null, "next_actions": []}),
                        Some("trace") => json!({"found": true, "hops": [
                            {"name": "go"}, {"name": "stop"}
                        ]}),
                        Some("skeleton") => json!({"symbols": [
                            {"uid": "cfg/x.json#top#const", "name": "top", "kind": "const",
                             "path": "cfg/x.json", "start_line": 1, "end_line": 3}
                        ]}),
                        Some("status") => json!({"facts": {"present": true, "fresh": true},
                            "embedding": {"model_on_disk": true, "vectors_present": false,
                                          "vectors_chunks": 0, "embedder_resident": false}}),
                        Some("history") => json!({"candidates": [
                            {"oid": "0123456789abcdef", "subject": "add the retry loop"}
                        ]}),
                        Some("targets_facts") => {
                            let relevance = json!({
                                "files_considered": 100,
                                "graph": true,
                                "structural_files": 12,
                                "keywords": [
                                    {"keyword": "daemon", "content_files": 4, "symbol_files": 2},
                                    {"keyword": "weather"},
                                    {"keyword": "the", "content_files": 60}
                                ],
                                "cofiles": [
                                    {"path": "src/daemon.ts", "keywords": ["daemon"],
                                     "weight": 3.006, "structural": true,
                                     "line": 280, "text": "  fn watch_ready  "},
                                    {"path": "docs/notes.md", "keywords": ["daemon"],
                                     "weight": 1.5}
                                ]
                            });
                            let inputs = json!({"algorithm_version": 2, "limit": 4});
                            // A relevance-only request gets no target list.
                            if request["relevance_only"] == true {
                                json!({"status": "available", "inputs": inputs,
                                       "facts": {"envelope": {}, "relevance": relevance}})
                            } else {
                                json!({
                                    "targets": [{"path": "src/flag.ts"}, {"path": "cfg/app.toml"}],
                                    "inputs": inputs,
                                    "facts": {"relevance": relevance}
                                })
                            }
                        }
                        Some("meaning") => json!({
                            "status": "ready",
                            "hits": [
                                {"path": "src/a.ts", "start_line": 3, "end_line": 12,
                                 "symbol": "go", "score": 0.5, "snippet": "function go() {"},
                                {"path": "src/b.ts", "start_line": 7, "end_line": 9,
                                 "score": 0.25, "snippet": ""}
                            ],
                            "pool": {"model": "m", "dims": 4, "files": 2, "chunks": 5,
                                     "eligible_files": 2, "generation": 1, "age_ms": 10,
                                     "resident_bytes": 100},
                            "caps": []
                        }),
                        _ => json!({}),
                    };
                    let mut reply = pixel_daemon::Response::success("test", result);
                    if request["name"] == "fail" {
                        reply = pixel_daemon::Response::failure(
                            "symbol",
                            pixel_proto::PixelError::new(
                                pixel_proto::ErrorCode::NotFound,
                                "no symbol",
                            ),
                        );
                    }
                    if request["op"] != "ping" {
                        reply.epistemics = Some(pixel_proto::Epistemics {
                            staleness_ms: lag,
                            ..pixel_proto::Epistemics::default()
                        });
                    }
                    let _ = writeln!(stream, "{}", serde_json::to_string(&reply).unwrap());
                }
            });
            Self {
                seen,
                stop,
                thread: Some(thread),
            }
        }

        /// The requests as the op alone: the deadline member every request
        /// carries is a separate fact (`deadline_requests`).
        fn requests(&self) -> Vec<Value> {
            let mut seen = self.deadline_requests();
            for request in &mut seen {
                if let Value::Object(members) = request {
                    members.remove(pixel_proto::REQUEST_DEADLINE_FIELD);
                }
            }
            seen
        }

        /// The requests exactly as they arrived.
        fn deadline_requests(&self) -> Vec<Value> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Drop for FakeDaemon {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[test]
    fn search_rows_should_read_text_and_the_truncation_flag() {
        let data = json!({"matches": [
            {"path": "src/a.ts", "line": 4, "text": "x"},
            {"line": 5},
            {"path": "src/b.ts"}
        ], "truncated": true});
        assert_eq!(
            search_rows(&data),
            RichFound {
                hits: vec![
                    RichHit {
                        path: "src/a.ts".into(),
                        line: 4,
                        text: Some("x".into())
                    },
                    RichHit {
                        path: "src/b.ts".into(),
                        line: 0,
                        text: None
                    }
                ],
                capped: true
            }
        );
        assert_eq!(search_rows(&json!({})), RichFound::default());
        assert!(!search_rows(&json!({"matches": [], "truncated": false})).capped);
    }

    #[test]
    fn resolve_rows_should_read_the_start_line_and_raw_text_of_each_match() {
        let data = json!({"matches": [
            {"path": "app/routes.rb", "start_line": 12, "kind": "route", "score": 0.9, "raw": "x"}
        ]});
        assert_eq!(
            resolve_rows(&data).hits,
            [RichHit {
                path: "app/routes.rb".into(),
                line: 12,
                text: Some("x".into())
            }]
        );
    }

    #[test]
    fn symbol_hits_should_read_the_daemon_symbol_shape_and_skip_incomplete_rows() {
        let data = json!({"symbols": [
            {"uid": "a.ts#go#function", "name": "go", "qualified": "go", "kind": "function",
             "path": "a.ts", "start_line": 3, "end_line": 9, "sig": "go()"},
            {"name": "orphan"}
        ], "envelope": {}});
        assert_eq!(
            symbol_hits(&data),
            [SymbolHit {
                uid: "a.ts#go#function".into(),
                name: "go".into(),
                kind: "function".into(),
                path: "a.ts".into(),
                start_line: 3,
                end_line: 9
            }]
        );
        assert_eq!(symbol_hits(&json!({})), []);
    }

    #[test]
    fn caller_hits_should_list_direct_callers_once_per_file_and_symbol() {
        let data = json!({"target": "t", "d1_will_break": [
            {"uid": "u1", "path": "src/b.ts", "name": "main", "line": 7, "tier": "exact"},
            {"uid": "u2", "path": "src/b.ts", "name": "main", "line": 9, "tier": "exact"},
            {"uid": "u3", "path": "src/c.ts", "name": "main"},
            {"uid": "u4", "name": "nameless-path"}
        ], "d2_likely_affected": [{"path": "src/d.ts", "name": "far", "line": 1}]});
        assert_eq!(
            caller_hits(&data).unwrap(),
            [
                CallerHit {
                    path: "src/b.ts".into(),
                    via: "main".into(),
                    line: 7
                },
                CallerHit {
                    path: "src/c.ts".into(),
                    via: "main".into(),
                    line: 0
                }
            ]
        );
        assert_eq!(
            caller_hits(&json!({"d1_will_break": []})).unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn caller_hits_should_refuse_an_ambiguous_name_and_a_reply_without_callers() {
        let ambiguous = json!({"candidates": [{"uid": "a"}, {"uid": "b"}], "hint": "ambiguous"});
        assert_eq!(
            caller_hits(&ambiguous).unwrap_err(),
            "the name is ambiguous, a uid is needed"
        );
        assert_eq!(
            caller_hits(&json!({"summary": "x"})).unwrap_err(),
            "the reply carries no direct callers"
        );
    }

    #[test]
    fn stalled_hooks_should_recover_text_without_querying_the_graph_or_inventing_a_match() {
        use crate::execution_brief::steps::testing::{git, repo};

        let dir = repo(&[(
            "ledger.go",
            "// disputed refunds\nfunc ChargePayment() {}\n",
        )]);
        let root = dir.path();
        for n in 0..50 {
            std::fs::write(root.join(format!("misc{n}.go")), "package unrelated\n").unwrap();
        }
        git(root, &["add", "."]);
        git(
            root,
            &[
                "-c",
                "user.name=Bench",
                "-c",
                "user.email=bench@example.org",
                "commit",
                "-qm",
                "base",
            ],
        );
        let deadline = Instant::now() + WINDOW;
        let expired = Instant::now();
        let missing = open(root, deadline, Some(expired));
        assert_eq!(
            missing.relevance("disputed refunds", deadline).unwrap_err(),
            "no daemon answered within the window"
        );
        assert!(!root.join(".pixel").exists());

        IndexSet::open_or_build(root, Box::new(TrigramExtractor)).unwrap();
        for route in [Route::Daemon, Route::Local] {
            let mut live = Live::new(root, route);
            live.daemon_until = Some(expired);
            let rows = live.files_matching("ChargePayment", deadline).unwrap();
            assert_eq!(
                rows.hits,
                [RichHit {
                    path: "ledger.go".into(),
                    line: 2,
                    text: Some("func ChargePayment() {}".into())
                }]
            );
            let found = live.relevance("disputed refunds", deadline).unwrap();
            assert!(!found.input.graph);
            assert_eq!(found.lines[0].path, "ledger.go");
            for task in ["disputed astronomy", "planet astronomy"] {
                assert_eq!(
                    live.relevance(task, deadline).unwrap_err(),
                    "no daemon answered within the window"
                );
            }
            assert_eq!(
                live.word_leads("disputed refunds", 3, deadline)
                    .unwrap_err(),
                "daemon window ended"
            );
            assert!(live.with_graph(|_| Ok(())).is_err());
            assert!(live.graph.lock().unwrap().is_none());
        }
    }

    #[test]
    fn index_current_should_be_false_without_a_shard() {
        let (_root_tmp, root) = scratch("no-shard");
        assert!(!index_current(&root));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn graph_should_be_refused_when_missing_or_not_a_current_graph() {
        let (_root_tmp, root) = scratch("no-graph");
        assert_eq!(
            open_current_graph(&root).err().as_deref(),
            Some("the graph is not built")
        );
        let dir = root.join(pixel_index::index::SHARD_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        drop(GraphStore::open(&dir.join(pixel_daemon::api::GRAPH_DB_FILE)).unwrap());
        assert_eq!(
            open_current_graph(&root).err().as_deref(),
            Some("the graph extractor is outdated")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn graph_should_be_refused_when_its_signature_no_longer_matches_the_tree() {
        let (_root_tmp, root) = scratch("stale-graph");
        let dir = root.join(pixel_index::index::SHARD_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let store = GraphStore::open(&dir.join(pixel_daemon::api::GRAPH_DB_FILE)).unwrap();
        store
            .meta_set(EXTRACTOR_VERSION_KEY, EXTRACTOR_VERSION)
            .unwrap();
        drop(store);
        assert_eq!(
            open_current_graph(&root).err().as_deref(),
            Some("the graph freshness is unknown")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn daemon_route_word_leads_should_rank_a_current_graph_and_drop_a_stale_graphs() {
        use pixel_graph::store::SymbolKind;
        let (_root_tmp, root) = scratch("word-leads");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let source = b"pub fn rename_symbol() {}\n";
        std::fs::write(root.join("src/rename.rs"), source).unwrap();
        let dir = root.join(pixel_index::index::SHARD_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = GraphStore::open(&dir.join(pixel_daemon::api::GRAPH_DB_FILE)).unwrap();
        store
            .meta_set(EXTRACTOR_VERSION_KEY, EXTRACTOR_VERSION)
            .unwrap();
        let oid = pixel_graph::build::content_oid(source);
        let file = store.replace_file("src/rename.rs", &oid, "rust").unwrap();
        store
            .insert_symbol(
                file,
                "src/rename.rs#rename_symbol#function",
                "rename_symbol",
                "rename_symbol",
                SymbolKind::Function,
                1,
                1,
                "pub fn rename_symbol() {}",
            )
            .unwrap();
        let live = Live::new(&root, Route::Daemon);
        let deadline = Instant::now() + WINDOW;
        // The corpus reads fine, but nothing says the graph covers the tree:
        // its leads could name files that changed, so there are none.
        assert_eq!(
            live.graph_word_leads("renaming symbols", 8, deadline)
                .unwrap_err(),
            "the graph freshness is unknown"
        );
        let signature = freshness_signature_trusting_stat(&root, &store).unwrap();
        store.meta_set(FRESHNESS_KEY, &signature).unwrap();
        drop(store);
        let leads = live
            .graph_word_leads("renaming symbols", 8, deadline)
            .unwrap();
        assert_eq!(
            leads
                .iter()
                .map(|lead| (lead.path.as_str(), lead.start_line))
                .collect::<Vec<_>>(),
            [("src/rename.rs", 1)]
        );
        assert_eq!(live.staleness.line(), None);
        // Read on connections of their own: the brief's graph is not opened.
        assert!(live.graph.lock().unwrap().is_none());

        // An unwatched edit drifts from files.blob_oid: the stale lead must be
        // dropped and staleness recorded.
        std::fs::write(root.join("src/rename.rs"), "pub fn other_action() {}\n").unwrap();
        let drifted = Live::new(&root, Route::Daemon);
        assert_eq!(
            drifted
                .graph_word_leads("renaming symbols", 8, deadline)
                .unwrap_err(),
            "the graph is stale"
        );
        assert!(drifted.staleness.line().is_some());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn brief_should_render_answered_daemon_evidence_without_a_local_graph_and_state_staleness() {
        use super::super::chain::{self, Brief, Plan};
        for lag in [None, Some(0), Some(1500)] {
            let (_root_tmp, root) = scratch(&format!("chain-staleness-{lag:?}"));
            let daemon =
                FakeDaemon::with_staleness(&root, pixel_daemon::api::PROTOCOL_VERSION, lag);
            let deadline = Instant::now() + WINDOW;
            let live = open(&root, deadline, None);
            let state = Mutex::new(Brief::default());
            let plan = Plan::from_prompt("Where is `go` defined?").unwrap();
            chain::run(&plan, live.as_ref(), &state, deadline);
            let text = chain::render(&state.lock().unwrap()).unwrap();
            assert!(
                text.contains("src/a.ts:3-8"),
                "daemon definition must survive: {text}"
            );
            assert_eq!(text.contains("staleness:"), lag.is_some(), "{text}");
            assert!(!text.contains("the graph is not built"), "{text}");
            let requests = daemon.requests();
            for request in requests
                .iter()
                .filter(|r| matches!(r["op"].as_str(), Some("symbol" | "impact" | "context")))
            {
                assert_eq!(request["stale_ok"], true, "{request}");
            }
            drop(daemon);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn failed_daemon_evidence_should_not_mark_the_brief_stale() {
        let (_root_tmp, root) = scratch("failed-staleness");
        let daemon =
            FakeDaemon::with_staleness(&root, pixel_daemon::api::PROTOCOL_VERSION, Some(1500));
        let live = Live::new(&root, Route::Daemon);
        assert_eq!(
            live.symbols("fail", Instant::now() + WINDOW).unwrap_err(),
            "no symbol"
        );
        assert_eq!(live.staleness.line(), None);
        drop(daemon);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn local_graph_reads_should_still_refuse_a_missing_graph() {
        let (_root_tmp, root) = scratch("graph-gate");
        let daemon = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION);
        let live = Live::new(&root, Route::Local);
        let deadline = Instant::now() + WINDOW;
        assert_eq!(
            live.symbols("go", deadline).unwrap_err(),
            "the graph is not built"
        );
        assert_eq!(
            live.callers("go", deadline).unwrap_err(),
            "the graph is not built"
        );
        assert_eq!(daemon.requests(), Vec::<Value>::new());
        drop(daemon);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn open_should_choose_the_daemon_only_for_a_ping_on_this_protocol() {
        let (_root_tmp, root) = scratch("route");
        let deadline = Instant::now() + WINDOW;
        assert!(!daemon_serves(&root, deadline));
        {
            let _daemon = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION);
            assert!(daemon_serves(&root, deadline));
        }
        {
            let _older = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION - 1);
            assert!(!daemon_serves(&root, deadline));
        }
        {
            // A newer daemon is left alone and the brief reads locally: the
            // version it does not know is never sent a request.
            let newer = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION + 1);
            assert!(!daemon_serves(&root, deadline));
            assert_eq!(open(&root, deadline, None).route(), "local");
            assert!(
                newer
                    .requests()
                    .iter()
                    .all(|request| request["op"] == "ping"),
                "only the ping reached a daemon on another version"
            );
        }
        assert!(!daemon_serves(&root, Instant::now()));
        let _ = std::fs::remove_file(pixel_daemon::socket_path(&root));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Every daemon request of a brief names the one instant the brief stops
    /// at, as wall-clock milliseconds, so the daemon stops there too instead
    /// of running a request the brief has already given up on.
    #[test]
    fn a_daemon_request_should_carry_the_briefs_deadline() {
        let (_root_tmp, root) = scratch("deadline-member");
        let daemon = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION);
        let live = Live::new(&root, Route::Daemon);
        let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let deadline = Instant::now() + WINDOW;
        live.symbols("go", deadline).unwrap();
        let after = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let requests = daemon.deadline_requests();
        let sent = requests
            .iter()
            .find(|request| request["op"] == "symbol")
            .and_then(|request| request[pixel_proto::REQUEST_DEADLINE_FIELD].as_u64())
            .expect("the symbol request names a deadline");
        let window = WINDOW.as_millis();
        // `unix_ms_at` reads the wall clock, then the monotonic one: the time
        // between the two reads is lost, and nothing bounds it but the call
        // itself, so the deadline may land up to `after - before` before
        // `before + WINDOW`, plus one millisecond of truncation (CI run
        // 45581117386: 1795597370449 against 1795597370450).
        let elapsed = after.saturating_sub(before).as_millis();
        let earliest = (before.as_millis() + window).saturating_sub(elapsed + 1);
        let latest = after.as_millis() + window;
        assert!(
            (earliest..=latest).contains(&u128::from(sent)),
            "{sent} ms is not {window} ms after the call ({earliest}..={latest})"
        );
        drop(daemon);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn open_should_name_the_route_it_chose() {
        let (_root_tmp, root) = scratch("route-name");
        let deadline = Instant::now() + WINDOW;
        assert_eq!(open(&root, deadline, None).route(), "local");
        {
            let _daemon = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION);
            assert_eq!(open(&root, deadline, None).route(), "daemon");
        }
        let _ = std::fs::remove_file(pixel_daemon::socket_path(&root));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn daemon_route_should_send_each_operation_as_its_request_and_read_the_reply() {
        let (_root_tmp, root) = scratch("daemon-route");
        let daemon = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION);
        let live = Live::new(&root, Route::Daemon);
        let deadline = Instant::now() + WINDOW;

        let files = live.files_with("a.b", deadline).unwrap();
        assert_eq!(
            files
                .hits
                .iter()
                .map(|hit| (hit.path.as_str(), hit.line))
                .collect::<Vec<_>>(),
            [("src/a.ts", 4), ("src/a.ts", 9), ("data/out.json", 1)]
        );
        assert!(files.capped);
        assert_eq!(
            live.concept("retry logic", deadline).unwrap().hits[0].path,
            "src/retry.ts"
        );
        assert_eq!(
            live.symbols("go", deadline).unwrap()[0].uid,
            "src/a.ts#go#function"
        );
        assert_eq!(
            live.callers("src/a.ts#go#function", deadline).unwrap(),
            [CallerHit {
                path: "src/b.ts".into(),
                via: "main".into(),
                line: 7
            }]
        );

        let requests = daemon.requests();
        assert_eq!(requests.len(), 4);
        for request in &requests {
            assert_eq!(request["stale_ok"], true, "{request}");
        }
        assert_eq!(requests[0]["op"], "search");
        assert_eq!(requests[0]["pattern"], r"a\.b");
        assert_eq!(requests[0]["json"], true);
        assert_eq!(requests[0]["limit"], SEARCH_ROWS);
        assert_eq!(requests[1]["op"], "resolve");
        assert_eq!(requests[1]["phrase"], "retry logic");
        assert_eq!(requests[1]["limit"], CONCEPT_ROWS);
        assert_eq!(requests[2]["op"], "symbol");
        assert_eq!(requests[2]["name"], "go");
        assert_eq!(requests[3]["op"], "impact");
        assert_eq!(requests[3]["uid_or_name"], "src/a.ts#go#function");
        assert_eq!(requests[3]["direction"], "upstream");
        assert_eq!(requests[3]["depth"], 1);
        drop(daemon);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn daemon_route_should_send_the_kind_operations_and_read_their_replies() {
        let (_root_tmp, root) = scratch("daemon-kinds");
        let daemon = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION);
        let live = Live::new(&root, Route::Daemon);
        let deadline = Instant::now() + WINDOW;
        let hit = SymbolHit {
            uid: "src/a.ts#go#function".into(),
            name: "go".into(),
            kind: "function".into(),
            path: "src/a.ts".into(),
            start_line: 3,
            end_line: 8,
        };

        assert_eq!(
            live.files_matching("a.b", deadline).unwrap().hits[0]
                .text
                .as_deref(),
            Some("x")
        );
        // A pattern search sends the pattern as it is, with the row limit
        // it was given, where a literal search escapes its anchor.
        assert_eq!(
            live.grep(r"^\s*X\d+", 7, deadline).unwrap().hits[0].path,
            "src/a.ts"
        );
        assert_eq!(
            live.context(&hit, 400, deadline).unwrap().0,
            "fn go() {\n  go_body();\n}"
        );
        assert_eq!(
            live.test_files(&hit.uid, deadline).unwrap().0,
            ["tests/a_test.rs"]
        );
        assert_eq!(
            live.flow("go", "stop", 100, deadline).unwrap(),
            Flow::Path {
                hops: vec!["go".into(), "mid".into(), "stop".into()],
                notes: vec![]
            }
        );
        assert_eq!(
            live.skeleton("cfg/x.json", deadline).unwrap()[0].name,
            "top"
        );
        assert_eq!(
            live.status(deadline).unwrap(),
            StatusProbe {
                facts_fresh: Some(true)
            }
        );
        assert_eq!(
            live.history("retry", 3, deadline).unwrap().0,
            [HistoryHit {
                sha: "0123456789".into(),
                subject: "add the retry loop".into(),
                ..HistoryHit::default()
            }]
        );
        assert_eq!(
            live.task_facts("add flag", deadline).unwrap(),
            ["src/flag.ts", "cfg/app.toml"]
        );

        let requests = daemon.requests();
        let ops: Vec<&str> = requests
            .iter()
            .map(|req| req["op"].as_str().unwrap_or("?"))
            .collect();
        assert_eq!(
            ops,
            [
                "search",
                "search",
                "context",
                "uses",
                "evaluate",
                "skeleton",
                "status",
                "history",
                "targets_facts"
            ]
        );
        for request in &requests {
            let op = request["op"].as_str().unwrap();
            if matches!(op, "status" | "history") {
                assert!(request.get("stale_ok").is_none(), "{request}");
            } else {
                assert_eq!(request["stale_ok"], true, "{request}");
            }
        }
        assert_eq!(requests[0]["pattern"], r"a\.b");
        assert_eq!(requests[0]["limit"], SEARCH_ROWS);
        assert_eq!(requests[1]["pattern"], r"^\s*X\d+");
        assert_eq!(requests[1]["limit"], 7);
        assert_eq!(requests[2]["uid"], "src/a.ts#go#function");
        assert_eq!(requests[2]["budget_tokens"], 400);
        assert_eq!(requests[3]["uid_or_name"], "src/a.ts#go#function");
        assert_eq!(requests[3]["role"], "callers");
        assert_eq!(requests[4]["from"], "go");
        assert_eq!(requests[4]["to"], "stop");
        assert_eq!(requests[4]["at_snapshot"], true);
        assert_eq!(requests[5]["file"], "cfg/x.json");
        // Read-only history: the flag rides the wire only when set, so its
        // presence here is the contract — an absent flag would let a daemon
        // take the ingest-and-warm path a hook must never start.
        assert_eq!(requests[7]["read_only"], true);
        assert_eq!(requests[8]["task"], "add flag");
        drop(daemon);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn daemon_flow_should_opt_in_when_falling_back_to_trace() {
        let (_root_tmp, root) = scratch("stale-trace-fallback");
        let daemon = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION);
        let live = Live::new(&root, Route::Daemon);
        let flow = live
            .flow("go", "missing", 100, Instant::now() + WINDOW)
            .unwrap();
        assert!(matches!(flow, Flow::Path { hops, .. } if hops == ["go", "stop"]));
        let requests = daemon.requests();
        assert_eq!(
            requests
                .iter()
                .map(|r| r["op"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["evaluate", "trace"]
        );
        for request in &requests {
            assert_eq!(request["stale_ok"], true, "{request}");
        }
        drop(daemon);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn daemon_flow_should_fall_back_to_trace_when_evaluate_cannot_answer() {
        // `evaluate` answered `unknown`; `trace` still found the path —
        // the flow carries the path and the reason evaluate gave up.
        let data = json!({"kind": "unknown", "reason": "budget"});
        assert!(matches!(evaluate_flow(&data), Verdict::Unknown(r) if r == "budget"));
        let none = json!({"kind": "none"});
        assert!(matches!(
            evaluate_flow(&none),
            Verdict::Answer(Flow::Absent)
        ));
        let err = json!({"kind": "error", "message": "no uid"});
        assert!(matches!(evaluate_flow(&err), Verdict::Unknown(r) if r == "no uid"));
        assert!(matches!(
            evaluate_flow(&json!({"unexpected": true})),
            Verdict::Unreadable
        ));
    }

    #[test]
    fn evaluate_flow_should_read_the_real_evaluation_envelope() {
        // The daemon serializes `evaluate::Output`: `established` carries
        // the witness edges, `absent_in_snapshot` is a final answer that
        // needs no trace, `unknown` carries the structured reason.
        let established = json!({"kind": "evaluation", "status": "established",
        "answer": true, "predicate": "path",
        "witness": {"kind": "path", "probable_edges": 0, "edges": [
            {"from": {"uid": "a.ts#go#function"}, "to": {"uid": "a.ts#mid#function"}},
            {"from": {"uid": "a.ts#mid#function"}, "to": {"uid": "b.ts#stop#function"}}
        ]}});
        assert!(
            matches!(evaluate_flow(&established), Verdict::Answer(Flow::Path { hops, .. }) if hops == ["go", "mid", "stop"])
        );
        let identity = json!({"kind": "evaluation", "status": "established",
            "witness": {"kind": "identity", "symbol": {"uid": "a.ts#go#function"}}});
        assert!(
            matches!(evaluate_flow(&identity), Verdict::Answer(Flow::Path { hops, .. }) if hops == ["go"])
        );
        let absent = json!({"kind": "evaluation", "status": "absent_in_snapshot",
            "answer": false});
        assert!(matches!(
            evaluate_flow(&absent),
            Verdict::Answer(Flow::Absent)
        ));
        let unknown = json!({"kind": "evaluation", "status": "unknown",
            "answer": null, "reason": {"code": "graph_stale"}});
        assert!(matches!(evaluate_flow(&unknown), Verdict::Unknown(r) if r == "graph stale"));
        let ambiguous = json!({"kind": "evaluation", "status": "unknown",
            "reason": {"code": "ambiguous_symbol", "argument": "go",
                       "candidates": []}});
        assert!(
            matches!(evaluate_flow(&ambiguous), Verdict::Unknown(r) if r == "ambiguous symbol: go")
        );
        let no_status = json!({"kind": "evaluation"});
        assert!(matches!(evaluate_flow(&no_status), Verdict::Unreadable));
    }

    #[test]
    fn history_hits_should_take_the_first_subject_line_and_a_short_sha() {
        let data = json!({"candidates": [
            {"oid": "0123456789abcdef", "subject": "first line\nsecond line"},
            {"sha": "abc", "message": "subject via message"},
            {"subject": "no sha"}
        ]});
        assert_eq!(
            history_hits(&data).unwrap(),
            [
                HistoryHit {
                    sha: "0123456789".into(),
                    subject: "first line".into(),
                    ..HistoryHit::default()
                },
                HistoryHit {
                    sha: "abc".into(),
                    subject: "subject via message".into(),
                    ..HistoryHit::default()
                }
            ]
        );
        // A diff hit says when, where and what.
        let rich = json!({"candidates": [{
            "oid": "fedcba9876543210", "subject": "skip unreachable files", "at": "2023-04-02T10:00:00Z",
            "path": "crates/ignore/src/dir.rs", "snippet": "+ if unreachable { continue }", "kind": "diff"
        }]});
        let hit = history_hits(&rich).unwrap().remove(0);
        assert_eq!(
            (hit.at.as_str(), hit.path.as_deref(), hit.snippet.as_deref()),
            (
                "2023-04-02T10:00:00Z",
                Some("crates/ignore/src/dir.rs"),
                Some("+ if unreachable { continue }")
            )
        );
        assert_eq!(
            history_hits(&json!({})).unwrap_err(),
            "the reply carries no history rows"
        );
    }

    #[test]
    fn targets_of_should_read_either_the_top_or_facts_list() {
        assert_eq!(
            targets_of(&json!({"targets": [{"path": "a.ts"}, {"nope": 1}] })).unwrap(),
            ["a.ts"]
        );
        assert_eq!(
            targets_of(&json!({"facts": {"targets": [{"path": "b.ts"}]}})).unwrap(),
            ["b.ts"]
        );
        assert!(targets_of(&json!({})).is_none());
    }

    #[test]
    fn context_body_should_take_the_packed_source_or_fail() {
        assert_eq!(
            context_body(&json!({"body": "fn go() {}"})).unwrap(),
            "fn go() {}"
        );
        assert_eq!(
            context_body(&json!({"context": "packed"})).unwrap(),
            "packed"
        );
        assert_eq!(
            context_body(&json!({"uid": "x"})).unwrap_err(),
            "the reply carries no source body"
        );
    }

    #[test]
    fn daemon_route_should_fail_instead_of_waiting_when_no_time_is_left() {
        let (_root_tmp, root) = scratch("daemon-late");
        let _daemon = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION);
        let live = Live::new(&root, Route::Daemon);
        assert_eq!(
            live.files_with("x", Instant::now()).unwrap_err(),
            "no daemon answered within the window"
        );
    }

    #[test]
    fn local_route_should_refuse_a_concept_search_and_an_uncovered_text_index() {
        let (_root_tmp, root) = scratch("local-refusals");
        let live = Live::new(&root, Route::Local);
        let deadline = Instant::now() + WINDOW;
        // The local concept cascade runs on the open graph store: no graph,
        // no answer — the error names the missing prerequisite.
        assert_eq!(
            live.concept("anything", deadline).unwrap_err(),
            "the graph is not built"
        );
        assert_eq!(
            live.files_with("anything", deadline).unwrap_err(),
            "the text index does not cover HEAD"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn daemon_route_should_ask_targets_facts_for_the_relevance_block_and_weigh_it_the_daemons_way()
    {
        let (_root_tmp, root) = scratch("daemon-relevance");
        let daemon = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION);
        let live = Live::new(&root, Route::Daemon);
        let deadline = Instant::now() + WINDOW;

        let answer = live
            .relevance("the daemon and the weather", deadline)
            .unwrap();
        assert_eq!(
            daemon.requests(),
            [
                json!({"op": "targets_facts", "task": "the daemon and the weather", "limit": 8,
                    "relevance_only": true, "stale_ok": true})
            ]
        );
        let input = &answer.input;
        assert!(input.graph);
        // `daemon` is in 4 of 100 files: ln(101 / 5); the weather is in none,
        // which weighs the cap; `the` is in 60 of 100, ubiquitous, nothing.
        let weights: Vec<(&str, f64)> = input
            .keywords
            .iter()
            .map(|stat| (stat.keyword.as_str(), stat.weight))
            .collect();
        assert_eq!(weights.len(), 3);
        assert_eq!(weights[0].0, "daemon");
        assert!(
            (weights[0].1 - (101.0_f64 / 5.0).ln()).abs() < 1e-9,
            "{weights:?}"
        );
        assert_eq!(weights[1].0, "weather");
        assert!((weights[1].1 - pixel_daemon::relevance::IDF_CAP).abs() < 1e-9);
        assert_eq!(weights[2].0, "the");
        assert!(weights[2].1.abs() < f64::EPSILON);
        assert!(input.keywords.iter().all(|stat| !stat.french_only));
        // The files carry the weight the daemon summed, in its order.
        assert_eq!(
            input.cofiles,
            [
                CoFileStat {
                    path: "src/daemon.ts".into(),
                    keywords: vec!["daemon".into()],
                    weight: 3.006,
                    structural: true,
                },
                CoFileStat {
                    path: "docs/notes.md".into(),
                    keywords: vec!["daemon".into()],
                    weight: 1.5,
                    structural: false,
                },
            ]
        );
        assert_eq!(
            answer.lines,
            [
                RichHit {
                    path: "src/daemon.ts".into(),
                    line: 280,
                    text: Some("fn watch_ready".into()),
                },
                RichHit {
                    path: "docs/notes.md".into(),
                    line: 0,
                    text: None,
                },
            ]
        );
        drop(daemon);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn daemon_route_should_ask_the_meaning_op_and_read_its_leads() {
        let (_root_tmp, root) = scratch("daemon-meaning");
        let daemon = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION);
        let live = Live::new(&root, Route::Daemon);
        let deadline = Instant::now() + WINDOW;

        let leads = live.meaning("how the daemon starts", 8, deadline).unwrap();
        assert_eq!(
            daemon.requests(),
            [
                json!({"op": "meaning", "query": "how the daemon starts", "limit": 8, "stale_ok": true})
            ]
        );
        assert_eq!(
            leads,
            [
                MeaningHit {
                    path: "src/a.ts".into(),
                    start_line: 3,
                    end_line: 12,
                    symbol: Some("go".into()),
                    score: 0.5,
                    snippet: "function go() {".into(),
                },
                MeaningHit {
                    path: "src/b.ts".into(),
                    start_line: 7,
                    end_line: 9,
                    symbol: None,
                    score: 0.25,
                    snippet: String::new(),
                },
            ]
        );
        drop(daemon);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn relevance_answer_should_mark_only_a_french_word_the_repository_lacks_entirely() {
        let row = |content: usize, symbol: usize, filename: usize, via: Option<&str>| {
            pixel_proto::KeywordEvidence {
                keyword: "mot".into(),
                content_files: content,
                symbol_files: symbol,
                filename_files: filename,
                via_expansion: via.map(str::to_string),
                ..pixel_proto::KeywordEvidence::default()
            }
        };
        let marked = |french: bool, row: pixel_proto::KeywordEvidence| {
            let block = Relevance {
                files_considered: 100,
                keywords: vec![row],
                ..Relevance::default()
            };
            relevance_answer(&block, french).input.keywords[0].french_only
        };
        assert!(marked(true, row(0, 0, 0, None)), "absent French");
        assert!(!marked(false, row(0, 0, 0, None)), "absent English");
        assert!(
            !marked(true, row(0, 0, 0, Some("login"))),
            "found through a synonym"
        );
        assert!(!marked(true, row(2, 0, 0, None)), "in the text");
        assert!(!marked(true, row(0, 3, 0, None)), "in a symbol name");
        assert!(!marked(true, row(0, 0, 1, None)), "in a path");
    }

    #[test]
    fn relevance_answer_should_weigh_a_keyword_by_its_widest_channel() {
        let block = Relevance {
            files_considered: 100,
            keywords: vec![pixel_proto::KeywordEvidence {
                keyword: "daemon".into(),
                content_files: 1,
                symbol_files: 9,
                filename_files: 2,
                ..pixel_proto::KeywordEvidence::default()
            }],
            ..Relevance::default()
        };
        let weight = relevance_answer(&block, false).input.keywords[0].weight;
        assert!((weight - (101.0_f64 / 10.0).ln()).abs() < 1e-9, "{weight}");
        // A truncated probe is a lower bound: the daemon weighs the count it
        // has, and a word it calls common weighs nothing whatever its counts.
        let row = |truncated: bool, common: bool| Relevance {
            keywords: vec![pixel_proto::KeywordEvidence {
                truncated,
                common,
                content_files: 3,
                keyword: "daemon".into(),
                ..pixel_proto::KeywordEvidence::default()
            }],
            files_considered: 100,
            ..Relevance::default()
        };
        let weight_of = |block: &Relevance| relevance_answer(block, false).input.keywords[0].weight;
        assert!((weight_of(&row(true, false)) - (101.0_f64 / 4.0).ln()).abs() < 1e-9);
        assert!(weight_of(&row(false, true)).abs() < f64::EPSILON);
        assert!(weight_of(&row(true, true)).abs() < f64::EPSILON);
    }

    #[test]
    fn relevance_block_should_name_why_facts_cannot_answer() {
        assert_eq!(
            relevance_block(&json!({"status": "unavailable", "reason": "graph_stale"}))
                .unwrap_err(),
            "facts: graph_stale"
        );
        assert_eq!(
            relevance_block(&json!({"status": "unavailable"})).unwrap_err(),
            "facts are unavailable"
        );
        assert_eq!(
            relevance_block(&json!({"status": "available", "facts": {"targets": []},
                "inputs": {"algorithm_version": 2}}))
            .unwrap_err(),
            "facts carry no relevance"
        );
        assert!(
            relevance_block(&json!({"inputs": {"algorithm_version": 2},
                "facts": {"relevance": {"files_considered": "x"}}}))
            .unwrap_err()
            .starts_with("facts.relevance: ")
        );
        // The relevance-only shape: no targets, the block and its envelope.
        let block = relevance_block(&json!({"status": "available",
            "inputs": {"algorithm_version": 2},
            "facts": {"envelope": {}, "relevance": {"files_considered": 7, "graph": true}}}))
        .unwrap();
        assert_eq!((block.files_considered, block.graph), (7, true));
    }

    #[test]
    fn relevance_block_should_not_trust_a_result_older_than_the_block() {
        let reply = |inputs: Value| json!({"inputs": inputs, "facts": {"relevance": {"files_considered": 7}}});
        assert_eq!(
            relevance_block(&reply(json!({"algorithm_version": 1}))).unwrap_err(),
            "facts algorithm version 1 predates relevance"
        );
        assert_eq!(
            relevance_block(&reply(json!({}))).unwrap_err(),
            "facts algorithm version unknown predates relevance"
        );
        assert_eq!(
            relevance_block(&json!({"facts": {"relevance": {"files_considered": 7}}})).unwrap_err(),
            "facts algorithm version unknown predates relevance"
        );
        // Version 2 is the first that carries it; later ones keep it.
        for version in [2, 3] {
            let block = relevance_block(&reply(json!({"algorithm_version": version}))).unwrap();
            assert_eq!(block.files_considered, 7, "{version}");
        }
    }

    #[test]
    fn daemon_route_should_ask_for_the_relevance_block_alone_and_the_task_facts_in_full() {
        let (_root_tmp, root) = scratch("daemon-relevance-only");
        let daemon = FakeDaemon::start(&root, pixel_daemon::api::PROTOCOL_VERSION);
        let live = Live::new(&root, Route::Daemon);
        let deadline = Instant::now() + WINDOW;
        let answer = live.relevance("the daemon", deadline).unwrap();
        assert_eq!(answer.input.structural_files, 12);
        assert_eq!(answer.input.files_considered, 100);
        let targets = live.task_facts("the daemon", deadline).unwrap();
        assert_eq!(targets, ["src/flag.ts", "cfg/app.toml"]);
        assert_eq!(
            daemon.requests(),
            [
                json!({"op": "targets_facts", "task": "the daemon", "limit": 8,
                       "relevance_only": true, "stale_ok": true}),
                json!({"op": "targets_facts", "task": "the daemon", "limit": 4, "stale_ok": true}),
            ]
        );
        drop(daemon);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn meaning_hits_should_turn_vectors_that_are_not_ready_into_an_error_with_the_reason() {
        assert_eq!(
            meaning_hits(&json!({"status": "unavailable", "reason": "cold", "caps": []}))
                .unwrap_err(),
            "meaning cold"
        );
        assert_eq!(
            meaning_hits(&json!({"status": "unavailable", "reason": "failed",
                "detail": "no model", "caps": []}))
            .unwrap_err(),
            "meaning failed: no model"
        );
        assert!(
            meaning_hits(&json!({"hits": 3}))
                .unwrap_err()
                .starts_with("meaning: unreadable reply: ")
        );
    }

    #[test]
    fn is_french_should_follow_the_task_tokenizers_language() {
        assert!(is_french(
            "pourquoi la connexion est très lente quand même ?"
        ));
        assert!(!is_french("why is the connection so slow"));
        assert!(!is_french(""));
    }

    #[test]
    fn local_route_should_refuse_meaning_and_relevance_without_a_current_index() {
        let (_root_tmp, root) = scratch("local-prose");
        let live = Live::new(&root, Route::Local);
        let deadline = Instant::now() + WINDOW;
        assert_eq!(
            live.meaning("how the daemon starts", 8, deadline)
                .unwrap_err(),
            "meaning needs a running daemon"
        );
        assert_eq!(
            live.relevance("the daemon starts", deadline).unwrap_err(),
            "the text index does not cover HEAD"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Blocks recorded from a daemon on the brief-gate fixture, with the score
    /// and tier `scripts/bench/research-gate/gate_reference.py` gives them (see
    /// `gate_parity.json`'s `why` fields for what each one covers).
    const PARITY: &str = include_str!("gate_parity.json");

    #[test]
    fn the_rust_score_should_equal_the_reference_scorers_on_recorded_blocks() {
        use crate::execution_brief::relevance::{GateInput, judge};
        let fixture: Vec<Value> = serde_json::from_str(PARITY).unwrap();
        assert!(fixture.len() >= 5, "{}", fixture.len());
        let mut tiers = Vec::new();
        for entry in &fixture {
            let raw = entry["prompt"].as_str().unwrap();
            let block: Relevance = serde_json::from_value(entry["block"].clone()).unwrap();
            // The text the brief judges, as `brief_signal` hands it over.
            let typed =
                crate::execution_brief::brief_task(&crate::execution_brief::typed_text(raw))
                    .to_string();
            let answer = relevance_answer(&block, is_french(&typed));
            let verdict = judge(&GateInput {
                relevance: &answer.input,
                typed: &typed,
            });
            let expected = entry["expected"]["score"].as_f64().unwrap();
            let score = verdict.score.unwrap();
            assert!(
                (score - expected).abs() < 1e-9,
                "{}: rust {score}, reference {expected}",
                entry["why"]
            );
            assert_eq!(
                verdict.tier.as_str(),
                entry["expected"]["tier"].as_str().unwrap(),
                "{}",
                entry["why"]
            );
            tiers.push(verdict.tier.as_str());
        }
        // The fixture covers every tier.
        for tier in ["high", "low", "off"] {
            assert!(tiers.contains(&tier), "{tier} missing from {tiers:?}");
        }
    }

    #[test]
    fn the_graph_reads_should_answer_on_both_routes_from_the_published_graph() {
        use pixel_graph::store::{EdgeRow, SymbolKind, Tier};
        let mut store = GraphStore::open_in_memory().unwrap();
        let (_temp, root) = scratch("caller-source");
        let text =
            "function onDrop() {\n  prepare();\n  check();\n  insertImage();\n  finish();\n}";
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.ts"), text).unwrap();
        let a = store
            .replace_file(
                "src/a.ts",
                &pixel_graph::build::content_oid(text.as_bytes()),
                "ts",
            )
            .unwrap();
        let b = store.replace_file("src/b.ts", "oid", "ts").unwrap();
        let on_drop = store
            .insert_symbol(
                a,
                "src/a.ts#onDrop#function",
                "onDrop",
                "onDrop",
                SymbolKind::Function,
                1,
                9,
                "function onDrop()",
            )
            .unwrap();
        let insert = store
            .insert_symbol(
                b,
                "src/b.ts#insertImage#function",
                "insertImage",
                "insertImage",
                SymbolKind::Function,
                1,
                5,
                "function insertImage()",
            )
            .unwrap();
        store
            .insert_edge(&pixel_graph::EdgeRow {
                src_id: on_drop,
                dst_id: insert,
                kind: pixel_graph::EdgeKind::Calls,
                tier: Tier::Exact,
                site_line: 4,
                site_byte: None,
                receiver: None,
                callee: None,
            })
            .unwrap();
        let _ = EdgeRow::clone;
        for route in [Route::Local, Route::Daemon] {
            let live = Live::new(Path::new("/nowhere"), route);
            *live.graph.lock().unwrap() = Some(Ok(GraphStore::open_in_memory().unwrap()));
            assert!(
                live.repo_map(Instant::now() + WINDOW)
                    .unwrap()
                    .files
                    .is_empty()
            );
        }
        let live = Live::new(&root, Route::Local);
        *live.graph.lock().unwrap() = Some(Ok(store));
        let deadline = Instant::now() + WINDOW;
        assert_eq!(
            live.call_sites("insertImage", None, deadline).unwrap(),
            ["src/a.ts:4 onDrop [exact]\n4|   insertImage();"],
            "a caller declaration starts at 1 but the invocation is on line 4"
        );
        assert_eq!(
            live.call_sites("insertImage", Some("src/a.ts"), deadline)
                .unwrap(),
            ["src/a.ts:4 onDrop [exact]\n4|   insertImage();"]
        );
        assert!(
            live.call_sites("insertImage", Some("src/b.ts"), deadline)
                .unwrap()
                .is_empty(),
            "a file scope selects the caller file, never the declaration file"
        );
        std::fs::write(
            root.join("src/a.ts"),
            text.replace("insertImage", "unrelated"),
        )
        .unwrap();
        assert_eq!(
            live.call_sites("insertImage", None, deadline).unwrap(),
            ["src/a.ts:4 onDrop [exact]"],
            "a changed line cannot corroborate an indexed call"
        );
        assert!(live.call_sites("onDrop", None, deadline).is_none());
        assert!(
            live.call_sites("insertImage", None, Instant::now())
                .is_none()
        );
        let map = live.repo_map(deadline).unwrap();
        assert_eq!(map.files.len(), 2);
        assert_eq!(map.symbols, 2);
        let found = live
            .find_symbols(&["drop".to_string()], 10, deadline)
            .unwrap();
        assert_eq!(
            found
                .iter()
                .map(|hit| hit.name.as_str())
                .collect::<Vec<_>>(),
            ["onDrop"]
        );
        let tree = live.flow_tree("onDrop", 2, 10, deadline).unwrap();
        assert_eq!(
            tree.iter()
                .map(|node| node.name.as_str())
                .collect::<Vec<_>>(),
            ["onDrop", "insertImage"]
        );
        // A window that is over asks nothing of the graph.
        let late = Instant::now().checked_sub(WINDOW).unwrap();
        assert!(live.repo_map(late).is_err());
        assert!(live.find_symbols(&["drop".to_string()], 10, late).is_err());
        assert!(live.flow_tree("onDrop", 2, 10, late).is_err());
        // A graph that is not current fails the read instead of answering.
        let stale = Live::new(Path::new("/nowhere"), Route::Local);
        *stale.graph.lock().unwrap() = Some(Err("graph is stale".into()));
        assert_eq!(stale.repo_map(deadline).unwrap_err(), "graph is stale");
    }

    /// The local route's symbol and name→uid lookups answer a qualified
    /// method as the daemon's `symbol` and `impact` do, so the brief does not
    /// depend on which route served it.
    #[test]
    fn the_local_lookups_should_resolve_a_qualified_method_name() {
        use pixel_graph::store::SymbolKind;
        let mut store = GraphStore::open_in_memory().unwrap();
        let file = store.replace_file("src/log.rs", "oid", "rust").unwrap();
        for (qualified, line) in [("ActionLog::finish", 1), ("Hasher::finish", 3)] {
            store
                .insert_symbol(
                    file,
                    &format!("src/log.rs#{qualified}#method"),
                    "finish",
                    qualified,
                    SymbolKind::Method,
                    line,
                    line,
                    "fn finish()",
                )
                .unwrap();
        }
        let hits = local_symbols(&store, "ActionLog::finish").unwrap();
        assert_eq!(
            hits.iter().map(|hit| hit.uid.as_str()).collect::<Vec<_>>(),
            ["src/log.rs#ActionLog::finish#method"]
        );
        assert_eq!(
            resolve_uid(&store, "Hasher.finish").unwrap(),
            "src/log.rs#Hasher::finish#method"
        );
    }

    #[test]
    fn audited_word_leads_should_use_the_selected_local_or_already_open_snapshot() {
        use pixel_graph::store::SymbolKind;
        let (_root_tmp, root) = scratch("audited-word-snapshot");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/rename.rs"), "pub fn rename_symbol() {}\n").unwrap();
        let dir = root.join(pixel_index::index::SHARD_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = GraphStore::open(&dir.join(pixel_daemon::api::GRAPH_DB_FILE)).unwrap();
        store
            .meta_set(EXTRACTOR_VERSION_KEY, EXTRACTOR_VERSION)
            .unwrap();
        let file = store.replace_file("src/rename.rs", "oid", "rust").unwrap();
        store
            .insert_symbol(
                file,
                "src/rename.rs#rename_symbol#function",
                "rename_symbol",
                "rename_symbol",
                SymbolKind::Function,
                1,
                1,
                "pub fn rename_symbol() {}",
            )
            .unwrap();
        let cached_failure = Live::new(&root, Route::Daemon);
        assert_eq!(
            cached_failure.with_graph(|_| Ok(())).unwrap_err(),
            "the graph freshness is unknown"
        );
        let signature = freshness_signature_trusting_stat(&root, &store).unwrap();
        store.meta_set(FRESHNESS_KEY, &signature).unwrap();
        drop(store);
        let local = Live::new(&root, Route::Local);
        let hits = local
            .graph_word_leads("renaming symbols", 8, Instant::now() + WINDOW)
            .unwrap();
        assert_eq!(
            hits.iter()
                .map(|h| (h.path.as_str(), h.start_line))
                .collect::<Vec<_>>(),
            [("src/rename.rs", 1)]
        );
        assert!(local.graph.lock().unwrap().is_some());
        assert_eq!(
            cached_failure
                .graph_word_leads("renaming symbols", 8, Instant::now() + WINDOW)
                .unwrap_err(),
            "the graph freshness is unknown"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn daemon_route_direct_graph_reads_reject_unwatched_rename_and_surface_staleness() {
        use super::super::chain::{self, Around, Gate};
        use super::super::relevance;

        let (_root_tmp, root) = scratch("daemon-published-graph");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/a.rs"),
            "pub fn legacy_dispatch() {\n    fn inner() {}\n    inner();\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("src/other.rs"), "pub fn stable_worker() {}\n").unwrap();
        let dir = root.join(pixel_index::index::SHARD_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join(pixel_daemon::api::GRAPH_DB_FILE);
        pixel_graph::build::build_graph(&root, &db).unwrap();

        // Unwatched edit on disk: local route rejects the whole graph as stale,
        // while the daemon route avoids a full-tree walk yet still verifies each
        // returned file's blob_oid so stale renamed symbols never render silently.
        std::fs::write(
            root.join("src/a.rs"),
            "pub fn modern_dispatch() {\n    fn inner() {}\n    inner();\n}\n",
        )
        .unwrap();
        let deadline = Instant::now() + WINDOW;

        let fresh_lookup = Live::new(&root, Route::Daemon);
        let kept = fresh_lookup
            .find_symbols(&["stable".into()], 10, deadline)
            .unwrap();
        assert_eq!(
            kept.iter().map(|hit| hit.name.as_str()).collect::<Vec<_>>(),
            ["stable_worker"]
        );
        assert_eq!(fresh_lookup.staleness.line(), None);

        let daemon = Live::new(&root, Route::Daemon);
        assert_eq!(
            daemon
                .find_symbols(&["legacy".into()], 10, deadline)
                .unwrap_err(),
            "the graph is stale"
        );
        assert!(daemon.staleness.line().is_some());
        assert_eq!(
            daemon
                .flow_tree("legacy_dispatch", 2, 10, deadline)
                .unwrap_err(),
            "the graph is stale"
        );
        assert_eq!(
            daemon
                .graph_word_leads("legacy dispatch", 8, deadline)
                .unwrap_err(),
            "the graph is stale"
        );
        let scoped = super::super::scoped_calls::Query::parse(
            "calls to inner declared in legacy_dispatch (src/a.rs)",
        )
        .expect("scoped query parses");
        assert_eq!(
            daemon.scoped_calls(&scoped, deadline).unwrap_err(),
            "the graph is stale"
        );

        // End-to-end rendered brief: overview map on the daemon route must drop
        // the renamed symbol from src/a.rs, keep stable_worker, and carry the
        // staleness notice so stale graph evidence never renders as current.
        let brief_root = root.clone();
        let finished = chain::try_start_with(
            "give me an overview of this repository",
            Gate {
                enabled: true,
                indexed: true,
            },
            WINDOW,
            move |_| Box::new(Live::new(&brief_root, Route::Daemon)),
            |_, _| None,
            relevance::judge,
            Around {
                pack: super::super::region_pack::Limit::of(1),
                ..Around::default()
            },
        )
        .unwrap()
        .finish_with_record();
        let rendered = finished.text.expect("overview brief rendered");
        assert!(
            !rendered.contains("legacy_dispatch"),
            "old renamed symbol must not appear silently in rendered brief: {rendered}"
        );
        assert!(rendered.contains("stable_worker"), "{rendered}");
        assert!(
            rendered.contains("staleness:"),
            "rendered brief must carry staleness notice when a file drifted: {rendered}"
        );

        // An unwatched file rename (original path removed from disk) is caught
        // the same way: old path and symbol are absent and staleness is surfaced.
        std::fs::rename(root.join("src/a.rs"), root.join("src/modern.rs")).unwrap();
        let renamed_root = root.clone();
        let after_rename = chain::try_start_with(
            "give me an overview of this repository",
            Gate {
                enabled: true,
                indexed: true,
            },
            WINDOW,
            move |_| Box::new(Live::new(&renamed_root, Route::Daemon)),
            |_, _| None,
            relevance::judge,
            Around {
                pack: super::super::region_pack::Limit::of(1),
                ..Around::default()
            },
        )
        .unwrap()
        .finish_with_record();
        let renamed_brief = after_rename.text.expect("overview brief after rename");
        assert!(
            !renamed_brief.contains("legacy_dispatch"),
            "{renamed_brief}"
        );
        assert!(!renamed_brief.contains("src/a.rs"), "{renamed_brief}");
        assert!(renamed_brief.contains("stable_worker"), "{renamed_brief}");
        assert!(renamed_brief.contains("staleness:"), "{renamed_brief}");

        let local = Live::new(&root, Route::Local);
        assert_eq!(
            local.with_graph(|_| Ok(())).unwrap_err(),
            "the graph is stale"
        );

        // A withheld signature is still rejected on the daemon route.
        let store = GraphStore::open(&db).unwrap();
        store.meta_set(FRESHNESS_KEY, FRESHNESS_WITHHELD).unwrap();
        drop(store);
        let daemon_withheld = Live::new(&root, Route::Daemon);
        assert_eq!(
            daemon_withheld.with_graph(|_| Ok(())).unwrap_err(),
            "the graph is stale"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn large_overview_should_verify_ranked_declarations_and_their_replacements() {
        let (_tmp, root) = scratch("large-overview");
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        for n in 0..252 {
            std::fs::write(
                src.join(format!("a{n:03}.rs")),
                format!("fn helper{n}() {{}}\n"),
            )
            .unwrap();
        }
        // Five public types outrank every helper. The fifth enters the rendered
        // four only after the first stale declaration is removed.
        for n in 0..5 {
            std::fs::write(
                src.join(format!("z{n}.rs")),
                format!("pub struct Model{n};\n"),
            )
            .unwrap();
        }
        let dir = root.join(pixel_index::index::SHARD_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        pixel_graph::build::build_graph(&root, &dir.join(pixel_daemon::api::GRAPH_DB_FILE))
            .unwrap();
        for n in [0, 4] {
            std::fs::write(src.join(format!("z{n}.rs")), "pub struct Renamed;\n").unwrap();
        }
        let live = Live::new(&root, Route::Daemon);
        let map = live.repo_map(Instant::now() + WINDOW).unwrap();
        let shown = super::super::kinds::map_lines(&map).join("\n");
        assert!(
            !shown.contains("Model0") && !shown.contains("Model4"),
            "{shown}"
        );
        assert!(
            shown.contains("Model1") && shown.contains("helper0"),
            "{shown}"
        );
        assert!(live.staleness.line().is_some());
    }
}
