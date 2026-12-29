// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Transport-agnostic service: one `Request` in, one `Response` out.
//!
//! All cross-crate contract calls (graph analyses, context rendering) are
//! centralized in the `bridge` module at the bottom so integration drift is
//! a one-line fix per call site.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::cycles;
use crate::daemon::WatchReport;
use crate::meaning::Meaning;
use crate::plane::Plane;
use crate::relevance;
use pixel_context::estimate_tokens;
use pixel_facts::FactsStore;
use pixel_graph::{EdgeKind, EdgeRow, FileRow, GraphStore, SymbolRow};
use pixel_index::TrigramExtractor;
use pixel_index::index::{MAX_FILE_BYTES, credential_path, open_regular_bounded};
use pixel_index::indexset::{
    IndexSet, IndexSetError, OpenTimings, RefreshOutcome, StagedRefresh, millis,
};
use pixel_proto::{
    Envelope, Epistemics, ErrorCode, PixelError, SnapshotInfo, TargetsFactsInputs,
    TargetsFactsResult, TargetsFactsUnavailableReason, Warning,
};
use pixel_recall::code_search::{CODE_SEARCH_MODEL_REPO, code_model_on_disk, open_code_embedder};
use pixel_recall::embed::{EmbedKind, Embedder};

pub const GRAPH_DB_FILE: &str = "graph.v2.db";
/// Increment whenever the daemon request/response contract changes in a way
/// that an older process cannot safely serve to a newer CLI. Bumped from 6
/// to 7 with the Envelope v2 migration: the wire shape changed from
/// `{ok, error, data}` to the full `Envelope` (`ok, op, protocol, requestId,
/// snapshot, epistemics, budget, result, error, warnings`), gated by
/// `pixel_proto::ENVELOPE_PROTOCOL_VERSION`. 10: the `plan` op, which a
/// daemon of an older build rejects as an unknown variant. 12 adds the
/// deterministic `targets_facts` request (older daemons reject it as an
/// unknown variant) and `search` names each cap that fired by kind
/// (`cap_hits`), which the CLI reads instead of matching the cap sentences.
/// 13: `search` takes `globs` and `types` and filters candidate files
/// itself; an older daemon would ignore them and answer unfiltered.
/// 14: `targets` takes `regions` and attaches the symbol-level regions
/// manifest; an older daemon would ignore the flag and answer without it.
/// 15: `history`, `excavate`/`dig-history` and `lifecycle` take
/// `read_only`, and `status` reports `embedding`; an older daemon would
/// drop the flag and run the facts-ingest path a prompt hook must never
/// start.
/// 16: the `meaning` request, which an older daemon rejects as an unknown
/// variant.
/// 17: a request line may carry `deadline_unix_ms`
/// (`pixel_proto::REQUEST_DEADLINE_FIELD`), the instant its answer stops
/// being wanted; the daemon runs nothing for a queued request past it. An
/// older daemon ignores the member and runs the request to the end, so the
/// CLI sends it only to a daemon that answered a ping on this version.
/// 18: the caller view can label indirect results with `via`. An older
/// daemon silently treats that role as a direct-only caller request.
pub const PROTOCOL_VERSION: u64 = 18;

/// Rows a `search` returns when the request names no `limit`.
pub const SEARCH_DEFAULT_ROWS: usize = 100;
/// The most rows one `search` page returns, whatever `limit` asks for.
pub const SEARCH_MAX_ROWS: usize = 10_000;

// `targets` (S3 probes, graph expansion and evidence): the caps keep the op
// ms-scale; every cap that fires is named in the epistemics envelope.
const CONTENT_PROBE_LIMIT: usize = 1000;
/// Lines longer than this are minified or generated and carry no evidence.
const EVIDENCE_MAX_LINE_BYTES: usize = 1_000;
/// Characters of a matching line shown as evidence, centred on the keyword.
const EVIDENCE_WINDOW_CHARS: usize = 160;

/// The part of a matching line around its first occurrence of `keyword`, at most
/// [`EVIDENCE_WINDOW_CHARS`] characters, with `…` where the line was cut.
fn keyword_window(line: &str, keyword: &str) -> String {
    let trimmed = line.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= EVIDENCE_WINDOW_CHARS {
        return trimmed.to_string();
    }
    let lower = trimmed.to_lowercase();
    let at = lower
        .find(&keyword.to_lowercase())
        .map_or(0, |byte| lower[..byte].chars().count());
    let start = at
        .saturating_sub(EVIDENCE_WINDOW_CHARS / 2)
        .min(chars.len() - EVIDENCE_WINDOW_CHARS);
    let end = start + EVIDENCE_WINDOW_CHARS;
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}
const MAX_SEED_FILES: usize = 8;
const MAX_SEED_SYMBOLS: usize = 24;
/// P0 is the only tier the doctrine mandates checking before the first
/// edit, so it is the only tier worth spending tokens to pre-justify.
const EVIDENCE_MAX_LINES_PER_TARGET: usize = 2;
/// Most keywords a `targets` content probe runs, expansions included.
const MAX_PROBE_KEYWORDS: usize = 6;
/// Identifies the `targets_facts` algorithm in `inputs.algorithm_version`,
/// so a reader knows which `facts` keys to expect. 1: the target list. 2:
/// adds `facts.relevance` (per-keyword document frequency and co-files).
const TARGETS_FACTS_ALGORITHM_VERSION: u32 = 2;

/// `context` and `uses`: edges returned per direction before elision.
const EDGE_LIMIT: usize = 20;
/// `impact`: traversal depth when the caller names none, on the daemon path
/// and `pixel impact --no-refresh` alike.
pub const IMPACT_DEFAULT_DEPTH: u32 = 3;
/// `impact`: items listed per depth. 3 depths × 20 = 60 items at ~300 bytes
/// each is about 18 KB; the counts stay exact, only the list is capped.
const IMPACT_LIMIT_PER_DEPTH: usize = 20;
// `context` budget shape: item count and source bytes, per target and per
// neighbour snippet.
const MAX_CONTEXT_ITEMS: usize = 41;
const MAX_CONTEXT_SOURCE_BYTES: usize = 262_144; // 256 KiB
const MAX_TARGET_SNIPPET_BYTES: usize = 32_768; // 32 KiB
const MAX_NEIGHBOR_SNIPPET_BYTES: usize = 4_096; // 4 KiB
/// The longest `context_layer` label `bridge::render_context` can return
/// (crux target, neighbours at both signature and name), reserved before
/// the text is fitted.
const WIDEST_CONTEXT_LAYER: &str = "L1+crux+L1/L0";
/// Refits of the context text after measuring its escaped JSON size; the
/// second one lands in practice, the rest bound a pathological case.
const CONTEXT_REFIT_ATTEMPTS: usize = 4;

/// Hard cap so `map` on a pathological repo stays bounded; the flag
/// surfaces in the output so a truncated map is never passed off as
/// complete.
const MAP_FILE_CAP: usize = 2000;

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum ServeError {
    Index(IndexSetError),
    Io(std::io::Error),
    Msg(String),
}

impl std::fmt::Display for ServeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServeError::Index(e) => write!(f, "{e}"),
            ServeError::Io(e) => write!(f, "io error: {e}"),
            ServeError::Msg(m) => write!(f, "{m}"),
        }
    }
}
impl std::error::Error for ServeError {}

impl From<IndexSetError> for ServeError {
    fn from(e: IndexSetError) -> Self {
        ServeError::Index(e)
    }
}
impl From<std::io::Error> for ServeError {
    fn from(e: std::io::Error) -> Self {
        ServeError::Io(e)
    }
}

// ---------------------------------------------------------------------------
// wire types — now derived from pixel-proto (the single contract crate)
// ---------------------------------------------------------------------------

/// The daemon request type. Re-exported from `pixel_proto::Op` so the daemon,
/// and CLI share one enum — per PLAN.md A1, this kills the
/// N-touchpoint op-registration problem (adding an op is one variant here,
/// not edits across 4+ crates).
pub use pixel_proto::Op as Request;

use crate::evaluate;
use pixel_proto::evaluate as wire;

/// The daemon response type: a `pixel_proto::Envelope<serde_json::Value>`.
/// Success → `Envelope::success(op_name, result)`; failure →
/// `Envelope::failure(op_name, error)`. The old ad-hoc `{ok, error, data}`
/// struct is gone; `resp.data()` reads the envelope's `result` field.
pub type Response = Envelope<Value>;

/// Classify an operation error string into the best-fit `ErrorCode`.
///
/// The message is always preserved verbatim in the envelope's `error.message`;
/// the code is for programmatic handling, so it is read from what the message
/// already carries instead of being guessed from prose:
///
/// - `pixel-ops` prefixes the messages it types itself with the code it means
///   (`NON_FAST_FORWARD: merge-base … is not an ancestor of …`,
///   `STALE_STATE: expected head …`, `REF_EXISTS: branch … already exists`,
///   `GIT_FAILED: …`, `NETWORK_AMBIGUITY: …`, `UNSUPPORTED_STATE: …`), so a
///   leading token that names an [`ErrorCode`] IS that code. The markers it
///   writes that name no code (`REFUSED:`, `STALE_REMOTE:`,
///   `FILE_NOT_TRACKED:`, `PROVENANCE_BAD_ARGS:`, …) stay unclassified.
/// - the repository lock reports `repository is busy…`, and the lookups in
///   this file report `no symbol named …` / `no symbol with uid …` (each
///   followed by a `pixel find-symbol` recovery hint the classifier ignores).
///
/// Everything else — a malformed regex, a bad parameter, an opaque message
/// forwarded from another crate — stays `InvalidInput`, the correct default
/// for "the request itself was not satisfiable". The codes with no producer
/// anywhere in the tree (listed on [`ErrorCode`]) are not pretended to be
/// reachable: `IndexBuilding`/`NotIndexed` never surface because
/// `ensure_graph` and `IndexSet::open_or_build` build lazily instead of
/// failing, and the one ambiguous case (`resolve_symbol`'s multi-candidate
/// result) is returned as `Ok(candidates_value(...))`, never an error.
fn classify_error(msg: &str) -> ErrorCode {
    if let Some(code) = code_named_in_prefix(msg) {
        return code;
    }
    let lower = msg.to_lowercase();
    if lower.starts_with("no symbol named") || lower.starts_with("no symbol with uid") {
        ErrorCode::NotFound
    } else if lower.starts_with("repository is busy") {
        ErrorCode::BusyRepository
    } else {
        ErrorCode::InvalidInput
    }
}

/// The code a message names in its leading `"<CODE>: …"` token, when that
/// token is one of [`ErrorCode`]'s wire names.
fn code_named_in_prefix(msg: &str) -> Option<ErrorCode> {
    let (head, _) = msg.split_once(':')?;
    serde_json::from_str(&format!("\"{}\"", head.trim())).ok()
}

/// Lock acquisition that survives a poisoned lock. A request that panicked
/// while holding the index or publication lock poisons it, and an `expect`
/// on every later acquisition turned that one failed answer into a daemon
/// that panics on every request. Both guarded values stay consistent across
/// a panic: the index is replaced by a single assignment, and a publication
/// is marked unhealthy before any work that can fail, so a recovered lock
/// at worst answers "unhealthy; retry after refresh".
pub(crate) trait RecoverLock<T> {
    fn read_or_recover(&self) -> RwLockReadGuard<'_, T>;
    fn write_or_recover(&self) -> RwLockWriteGuard<'_, T>;
}

impl<T> RecoverLock<T> for RwLock<T> {
    fn read_or_recover(&self) -> RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(PoisonError::into_inner)
    }
    fn write_or_recover(&self) -> RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Build a failure envelope from a plain error string (the shape `dispatch`
/// returns). Used by `handle` and the daemon transport for pre-parse errors.
pub fn failure_response(op: &str, msg: impl Into<String>) -> Response {
    let msg = msg.into();
    let code = classify_error(&msg);
    Envelope::failure(op, PixelError::new(code, msg))
}

// ---------------------------------------------------------------------------
// service
// ---------------------------------------------------------------------------

/// Facts/history visibility for `op_status`, and for a CLI that talks to a
/// daemon too old to send it: enough counters to tell a
/// healthy db from a dead or poisoned one at a glance, and its size
/// against the budget. Read-only — never triggers ingest (status must
/// stay cheap) and never creates the db: history is built on the first
/// history query, not on a status call.
pub fn facts_visibility(root: &Path) -> Value {
    let facts = match FactsStore::open_existing(root) {
        Ok(Some(f)) => f,
        Ok(None) => return json!({"present": false}),
        Err(e) => return json!({"present": false, "error": e.to_string()}),
    };
    let refs = facts.refs_hash().ok();
    let total = pixel_git::GitRunner::new(root)
        .rev_list_count_all()
        .unwrap_or(0);
    visibility_of(
        &facts,
        refs.as_deref(),
        total,
        count_text_hunks(&facts).unwrap_or_default(),
    )
}

/// [`facts_visibility`] of an open store, its freshness judged against
/// `refs` and `rev_list_total` the repository's `rev-list --all` count.
fn visibility_of(
    facts: &FactsStore,
    refs: Option<&str>,
    rev_list_total: u64,
    text_hunks: i64,
) -> Value {
    let state = facts.index_state_at(refs);
    let phase_a_done: bool = facts
        .conn()
        .query_row(
            "SELECT status FROM ingest_jobs WHERE phase = 'A'",
            [],
            |r| r.get::<_, String>(0),
        )
        .is_ok_and(|s| s == "done");
    // Full repo commit count via rev-list so a frozen enumeration is
    // visible as commits_indexed < total_commits. The facts universe also
    // covers stash/reflog-only commits that `--all` doesn't count, so take
    // the max — indexed exceeding rev-list is healthy, not suspicious.
    let total_commits = rev_list_total.max(state.total_commits);
    json!({
        "present": true,
        "schema_version": state.schema_version,
        "phase": state.phase,
        "phase_a_done": phase_a_done,
        "commits_indexed": state.commits_indexed,
        "total_commits": total_commits,
        "diff_indexed_pct": state.diff_indexed_pct,
        "hunks_with_text": text_hunks,
        "used_bytes": facts.used_bytes().unwrap_or(0),
        "budget_bytes": pixel_facts::store::HistoryLimits::from_env().budget_bytes,
        "diffs_evicted": state.diffs_evicted,
        "diff_coverage_since": state.diff_coverage_since,
        "fresh": state.fresh,
    })
}

/// The semantic code-search warmth fields of `status`: whether the
/// code-search model and this repo's persisted chunk vectors are already on
/// disk, and whether this daemon holds a loaded embedder. Reads download
/// markers and the vector store's manifest only — never loads a model,
/// embeds, downloads or writes, so `status` stays cheap.
fn embedding_status(
    root: &Path,
    resident_model: Option<&str>,
    error: Option<&str>,
    downloading: bool,
    semantic_searches: u64,
) -> Value {
    let probe = pixel_recall::code_search::warm_probe(root);
    json!({
        "model_on_disk": probe.model_on_disk,
        "vectors_present": probe.vectors_present,
        "vectors_chunks": probe.vectors_chunks,
        "embedder_resident": resident_model.is_some(),
        "resident_model": resident_model,
        "model": CODE_SEARCH_MODEL_REPO,
        "error": error,
        "downloading": downloading,
        "semantic_searches": semantic_searches,
    })
}

/// An open history store and the identity of the db file it was opened on.
struct OpenFacts {
    store: FactsStore,
    file: (u64, u64),
    text_hunks: Option<TextHunkCount>,
    #[cfg(test)]
    hunk_scans: usize,
}

struct TextHunkCount {
    data_version: i64,
    local_changes: u64,
    count: i64,
}

fn count_text_hunks(store: &FactsStore) -> Option<i64> {
    store
        .conn()
        .query_row(
            "SELECT count(*) FROM hunks WHERE length(added) > 0 OR length(removed) > 0",
            [],
            |row| row.get(0),
        )
        .ok()
}

impl OpenFacts {
    /// Reuse the text scan only on this connection. The data version catches
    /// other writers and total_changes catches ingestion on this connection.
    /// Sample before counting so a racing commit forces another scan next time.
    fn text_hunks(&mut self) -> i64 {
        let conn = self.store.conn();
        let data_version = conn
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .ok()
            .filter(|_| conn.is_autocommit());
        let local_changes = conn.total_changes();
        if let Some(saved) = &self.text_hunks
            && Some(saved.data_version) == data_version
            && saved.local_changes == local_changes
        {
            return saved.count;
        }
        #[cfg(test)]
        {
            self.hunk_scans += 1;
        }
        let count = count_text_hunks(&self.store);
        self.text_hunks = data_version
            .zip(count)
            .map(|(data_version, count)| TextHunkCount {
                data_version,
                local_changes,
                count,
            });
        count.unwrap_or_default()
    }
}

/// Request-local read-only graph handle held inside one SQLite read
/// transaction (`BEGIN`..`ROLLBACK`), so a `stale_ok` request on a cold
/// writer reads a coherent snapshot without populating `self.graph`.
struct LocalReadGraph {
    store: GraphStore,
}

impl LocalReadGraph {
    fn open(db: &Path) -> Option<Self> {
        let store = GraphStore::open_read_only(db).ok()?;
        store.conn().execute_batch("BEGIN").ok()?;
        Some(Self { store })
    }

    fn store(&self) -> &GraphStore {
        &self.store
    }
}

impl Drop for LocalReadGraph {
    fn drop(&mut self) {
        let _ = self.store.conn().execute_batch("ROLLBACK");
    }
}

/// Mode for [`Service::op_targets_mode`]: either a regular ranked `targets`
/// request or a deterministic `targets_facts` packet, optionally pinned to a
/// request-local read-only graph transaction.
enum TargetsMode<'a> {
    Ranked { regions: bool },
    Facts { store: Option<&'a GraphStore> },
}

/// Cached outcome of the 90-day `git log` activity scan.
type CachedActivity = Result<rustc_hash::FxHashMap<String, f64>, String>;

/// SQLite's data_version is comparable only on the same connection. Keep a
/// dedicated reader so every write comes from another connection. Opening and
/// closing raw DB or SHM descriptors can release other readers' POSIX locks.
struct GraphCountsCache {
    identity: (u64, u64),
    reader: GraphStore,
    version: i64,
    counts: (u64, u64, u64, u64),
}

fn data_version(reader: &GraphStore) -> rusqlite::Result<i64> {
    reader
        .conn()
        .pragma_query_value(None, "data_version", |row| row.get(0))
}

/// Device and inode of the history db, `None` when it does not exist.
fn history_db_identity(root: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(pixel_facts::store::history_db_path(root))
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

/// Paths a HEAD move may change for [`Service::catch_up_head`] to refresh
/// them on the serving path; a wider move (a branch switch across a large
/// refactor) is left to the watcher and the next open, and the index stays
/// `index_stale` meanwhile.
const HEAD_CATCH_UP_MAX_PATHS: usize = 2_000;

pub struct Service {
    root: PathBuf,
    index: Arc<RwLock<IndexSet>>,
    pub(crate) publication: Arc<RwLock<Publication>>,
    read_only: bool,
    reader_generation: u64,
    graph: Option<GraphStore>,
    /// Captured at validation, never inferred from an arbitrary DB on disk.
    verified_signature: Option<String>,
    /// The generation [`Self::verify_stored_graph`] last looked at.
    graph_checked: Option<u64>,
    /// Watcher-driven graph updates that failed (a locked db, an unreadable
    /// row). Counted so `status` shows a daemon that is serving an index it
    /// could not keep in sync.
    graph_failures: FailureLog,
    /// `notify` backend errors reported by the transport loop: a watcher
    /// that stopped seeing changes leaves the same stale answers.
    watcher_failures: FailureLog,
    /// The registered watch, once the transport loop reports it live: until
    /// then edits are caught up from `git status`, not observed.
    watch: Option<WatchReport>,
    /// Lazily opened on first `scope: "hybrid"` search; kept warm for the
    /// daemon's lifetime. `None` = not yet loaded (not tried, download in
    /// progress, or load failed transiently).
    embedder: Option<Box<dyn Embedder>>,
    /// Permanent: the model IS cached but the load itself errors (corrupt
    /// download, incompatible build). Never set for "not cached yet" —
    /// that's transient and retried on every call until
    /// an opted-in download writes the marker.
    embedder_unavailable: bool,
    /// [`EMBEDDER_HINT`] was printed or the opted-in download spawned: each
    /// happens once per daemon.
    embedder_hinted: bool,
    /// The one opted-in download, polled without blocking by searches and status.
    embedder_download: Option<std::thread::JoinHandle<Result<(), String>>>,
    /// Latest load/download failure, exposed even when the daemon has no stderr.
    embedder_error: Option<String>,
    /// Searches whose semantic ranking completed, not just model loads.
    semantic_searches: u64,
    /// The history store, kept open between facts and status requests:
    /// opening it runs the `.pixel` trust check (a `git ls-files` spawn),
    /// the DDL and the pragmas. Reopened, and so re-checked, whenever the
    /// db file is another one than the store holds (a rebuild by another
    /// process, a replaced or relinked `.pixel/`).
    facts: Option<OpenFacts>,
    /// `git rev-list --count --all` for `status`, under the refs hash it
    /// was counted at: it can only change when a ref moves.
    commit_total: Option<(String, u64)>,
    /// History-store opens and `rev-list` counts run, for the tests that
    /// pin them to the first request and to a moved db or ref.
    #[cfg(test)]
    facts_opens: usize,
    #[cfg(test)]
    rev_list_runs: usize,
    /// The facts/history warm loop is demand-driven: spawned on the first
    /// facts-consuming request, not at daemon start — users who never touch
    /// history commands never pay for the index.
    facts_warmer_started: AtomicBool,
    /// The keep-fresh warmer this service started, stopped and joined on drop.
    facts_warmer: Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>,
    /// Fan-in queries run, for the tests that pin which ops count fan-in.
    #[cfg(test)]
    fan_in_queries: usize,
    /// Caches of what `repo_snapshot` reports, one git subprocess each: a
    /// burst of scope-task+impact+find-code costs one round-trip. A writing
    /// op or a HEAD move seen under `.git` drops all three; a watcher batch
    /// drops only the dirty list, since a working-tree edit moves neither
    /// HEAD nor the branch. HEAD is also the one the graph check reads.
    git_state: GitStateCache,
    /// Short-TTL cache of the `git log --since=90.days` activity map behind
    /// `engine_signals`. Both a successful map and a failure (e.g. a large
    /// repository whose 90-day log exceeds the stdout cap) are cached for
    /// [`ACTIVITY_CACHE_TTL`] and cleared on repo writes or HEAD moves, so a
    /// permanently capped scan reports `activity_unavailable` without
    /// re-spawning git on every `find-code` call.
    activity_cache: Option<(Instant, CachedActivity)>,
    /// `git log` activity scans actually spawned, for tests that verify cache
    /// hits on both successes and failures.
    #[cfg(test)]
    activity_scans: usize,
    /// Cached status counts from one SQLite snapshot.
    graph_counts_cache: Option<GraphCountsCache>,
    /// `GraphStore::counts()` queries actually run by `status`, for tests that
    /// verify cache hits and external WAL invalidation.
    #[cfg(test)]
    graph_count_scans: usize,
    /// Per-file stat→hash memo for `tree_delta`: after a watcher batch
    /// drops the graph handle, the re-walk hashes only files whose
    /// (mtime, len) changed instead of the whole tree.
    hash_cache: pixel_graph::build::TreeHashCache,
    /// The resident chunk vectors behind `meaning`, built on a background
    /// thread. Shared with every read replica, which ranks from it and never
    /// builds it.
    meaning: Arc<Meaning>,
    /// The snapshot the writer last computed, with the generation it was
    /// computed at; replicas attach it instead of running git (#1151).
    published_snapshot: Arc<RwLock<Option<PublishedSnapshot>>>,
    /// On a replica, the published snapshot the read in progress attaches.
    reader_snapshot: Option<SnapshotInfo>,
    /// Runs inside a watcher batch's graph transaction, right before the
    /// swap: the tests hold the batch open there.
    #[cfg(test)]
    before_swap: Option<Box<dyn FnMut() + Send>>,
}

/// How long a cached HEAD, branch or dirty list may be served. One
/// concurrent burst of retrieval ops (scope-task + impact + find-code back
/// to back) shares one git round-trip; staleness inside the window (a
/// commit made outside pixel) is the accepted trade, and writing ops and
/// watcher batches invalidate anyway.
const SNAPSHOT_CACHE_TTL: Duration = Duration::from_millis(1000);

/// How long HEAD, the branch and the dirty list may be served once the watch
/// is live: watcher batches invalidate `dirty` and `.git` events drop HEAD and
/// the branch, so the TTL only bounds an event the backend lost or an ignored
/// tracked file.
const WATCHED_REF_TTL: Duration = Duration::from_secs(60);

/// The git state a snapshot reports, each value cached on its own.
struct GitStateCache {
    /// For the dirty list: `SNAPSHOT_CACHE_TTL` until a live watch is
    /// registered (then `WATCHED_REF_TTL` unless a caller overrode `ttl`).
    ttl: Duration,
    /// For HEAD and the branch: `SNAPSHOT_CACHE_TTL` until the watch
    /// covers `.git`, then `WATCHED_REF_TTL`.
    ref_ttl: Duration,
    /// True while a filesystem watch is actively reporting edits and no
    /// backend error has been observed.
    watched: bool,
    head: Option<(Instant, Option<String>)>,
    branch: Option<(Instant, Option<String>)>,
    dirty: Option<(Instant, Vec<String>)>,
    /// Git lookups actually run, for the tests that count them.
    #[cfg(test)]
    lookups: usize,
}

impl GitStateCache {
    fn new() -> Self {
        Self {
            ttl: SNAPSHOT_CACHE_TTL,
            ref_ttl: SNAPSHOT_CACHE_TTL,
            watched: false,
            head: None,
            branch: None,
            dirty: None,
            #[cfg(test)]
            lookups: 0,
        }
    }

    /// Forget everything: a writing op may have moved any of it.
    fn clear(&mut self) {
        self.head = None;
        self.branch = None;
        self.dirty = None;
    }

    fn effective_dirty_ttl(&self) -> Duration {
        if self.watched && self.ttl == SNAPSHOT_CACHE_TTL {
            WATCHED_REF_TTL
        } else {
            self.ttl
        }
    }

    fn head(&mut self, root: &Path) -> Option<String> {
        let ttl = self.ref_ttl;
        self.lookup(
            |cache| &mut cache.head,
            ttl,
            || pixel_index::gitsync::rev_parse_head(root),
        )
    }

    /// HEAD read now, whatever the cache holds, and kept for the rest of
    /// the request: the answer to a freshness gate, which a commit made
    /// outside pixel a moment ago must not pass.
    fn fresh_head(&mut self, root: &Path) -> Option<String> {
        self.head = None;
        self.head(root)
    }

    fn branch(&mut self, root: &Path) -> Option<String> {
        let ttl = self.ref_ttl;
        self.lookup(
            |cache| &mut cache.branch,
            ttl,
            || pixel_index::gitsync::current_branch(root),
        )
    }

    fn dirty(&mut self, root: &Path) -> Vec<String> {
        let ttl = self.effective_dirty_ttl();
        self.dirty_within(root, ttl)
    }

    fn dirty_within(&mut self, root: &Path, ttl: Duration) -> Vec<String> {
        self.lookup(
            |cache| &mut cache.dirty,
            ttl,
            || {
                pixel_index::gitsync::status_porcelain(root)
                    .into_iter()
                    .map(|(_xy, path)| path)
                    .collect()
            },
        )
    }

    fn dirty_sampled_at(&self) -> Option<Instant> {
        self.dirty.as_ref().map(|(at, _)| *at)
    }

    /// Dirty paths read now, refreshing the cache for subsequent snapshots in
    /// the same startup/batch flow.
    fn fresh_dirty(&mut self, root: &Path) -> Vec<String> {
        self.dirty = None;
        self.dirty(root)
    }

    /// The value in `slot` while younger than `ttl`, else a fresh `run`.
    fn lookup<T: Clone>(
        &mut self,
        slot: impl Fn(&mut Self) -> &mut Option<(Instant, T)>,
        ttl: Duration,
        run: impl FnOnce() -> T,
    ) -> T {
        if let Some((at, value)) = slot(self)
            && at.elapsed() < ttl
        {
            return value.clone();
        }
        #[cfg(test)]
        {
            self.lookups += 1;
        }
        let value = run();
        *slot(self) = Some((Instant::now(), value.clone()));
        value
    }
}

/// How long the `git log` activity map may be served. Churn decays on a
/// 14-day half-life, so a minute of reuse never moves a ranking; the TTL
/// only bounds how fast a just-landed commit starts counting.
const ACTIVITY_CACHE_TTL: Duration = Duration::from_secs(60);

/// A compact `SnapshotInfo` the writer computed while the published
/// generation was `generation`, along with when its dirty list was sampled:
/// what a replica answering from that generation attaches, and what a watched
/// idle writer may reuse within its effective dirty TTL.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PublishedSnapshot {
    pub generation: u64,
    pub snapshot: SnapshotInfo,
    pub sampled_at: Instant,
    pub graph_signature: Option<String>,
    /// The writer looked for a signature in this generation: `None` above is
    /// then an answer, not a question still open.
    pub graph_checked: bool,
}

/// Version of a coherently published index/graph pair, not a filesystem snapshot.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Publication {
    pub generation: u64,
    pub healthy: bool,
    /// A graph write failed after the index moved on: the graph on disk may
    /// not match the index until the writer's next graph op repairs it, so
    /// readers answer from the text index alone.
    pub graph_lagging: bool,
}

impl Publication {
    /// A write that kept index and graph in step.
    fn publish(&mut self) {
        self.generation += 1;
        self.healthy = true;
    }

    /// A graph (re)build whose drift check left the graph matching the tree.
    fn publish_fresh_graph(&mut self) {
        self.publish();
        self.graph_lagging = false;
    }

    /// A write that failed part-way still publishes: readers must not be
    /// refused until some later write happens to succeed. The index they
    /// share stays usable; the graph is marked lagging.
    fn publish_after_failure(&mut self) {
        self.publish();
        self.graph_lagging = true;
    }
}

/// The moment a watcher batch becomes what readers see. Until
/// [`Swap::open`], replicas answer from the published generation; `open`
/// takes the publication's write lock, marks it unhealthy (a panic before
/// the publish leaves it refusing reads, not answering from a half-applied
/// batch) and applies the staged index. The lock is held until the swap is
/// dropped, after the caller committed the graph and published.
struct Swap<'a> {
    publication: &'a RwLock<Publication>,
    index: &'a RwLock<IndexSet>,
    staged: Option<StagedRefresh>,
    state: Option<RwLockWriteGuard<'a, Publication>>,
}

impl Swap<'_> {
    /// The publication, write-locked, with the staged index applied: taken
    /// on the first call, returned as is on the next ones.
    fn open(&mut self) -> &mut Publication {
        let publication = self.publication;
        let state = self.state.get_or_insert_with(|| {
            let mut state = publication.write_or_recover();
            state.healthy = false;
            state
        });
        if let Some(staged) = self.staged.take() {
            self.index.write_or_recover().apply_refresh(staged);
        }
        state
    }
}

/// Counts watcher-side failures and decides which ones are logged: the
/// first, then every doubling (1, 2, 4, 8 …). A permanently broken graph.db
/// or watch stays visible in `status` without one stderr line per filesystem
/// event.
#[derive(Debug, Default)]
struct FailureLog {
    failures: u64,
}

impl FailureLog {
    /// Count one failure; `true` when this one is due a log line.
    fn record(&mut self) -> bool {
        self.failures += 1;
        self.failures.is_power_of_two()
    }

    fn count(&self) -> u64 {
        self.failures
    }
}

/// Log one failure line. stderr diagnostics only, so it is skipped by the
/// mutation gate: `FailureLog::record` holds the rate-limit decision and its
/// unit test pins it.
#[cfg_attr(test, mutants::skip)]
fn note_failure(log: &mut FailureLog, what: &str) {
    if log.record() {
        eprintln!("pixel daemon: {what} ({} failure(s) this run)", log.count());
    }
}

impl crate::daemon::ReadReplica for Service {
    fn read(&mut self, req: &Request, behind: &dyn Fn() -> Option<Duration>) -> Option<Response> {
        self.read_answer(req, behind)
    }
}

impl Service {
    /// Open (building layers if needed) the text index; graph db is lazy.
    pub fn open(root: &Path) -> Result<Self, ServeError> {
        let root = root
            .canonicalize()
            .map_err(|e| ServeError::Msg(format!("bad root {}: {e}", root.display())))?;
        let index = IndexSet::open_or_build(&root, Box::new(TrigramExtractor))?;
        let meaning = Meaning::new(&root);
        Ok(Service {
            root,
            index: Arc::new(RwLock::new(index)),
            publication: Arc::new(RwLock::new(Publication {
                generation: 1,
                healthy: true,
                graph_lagging: false,
            })),
            read_only: false,
            reader_generation: 0,
            graph: None,
            verified_signature: None,
            graph_checked: None,
            graph_failures: FailureLog::default(),
            watcher_failures: FailureLog::default(),
            watch: None,
            embedder: None,
            embedder_unavailable: false,
            embedder_hinted: false,
            embedder_download: None,
            embedder_error: None,
            semantic_searches: 0,
            facts: None,
            commit_total: None,
            #[cfg(test)]
            facts_opens: 0,
            #[cfg(test)]
            rev_list_runs: 0,
            facts_warmer_started: AtomicBool::new(false),
            facts_warmer: None,
            #[cfg(test)]
            fan_in_queries: 0,
            git_state: GitStateCache::new(),
            activity_cache: None,
            #[cfg(test)]
            activity_scans: 0,
            graph_counts_cache: None,
            #[cfg(test)]
            graph_count_scans: 0,
            hash_cache: pixel_graph::build::TreeHashCache::default(),
            meaning,
            published_snapshot: Arc::new(RwLock::new(None)),
            reader_snapshot: None,
            #[cfg(test)]
            before_swap: None,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// What `ping` answers: constant for the life of the service, so the
    /// daemon loop can answer it without the writer.
    pub(crate) fn pong_value(&self) -> Value {
        json!({
            "pong": true,
            "root": self.root.display().to_string(),
            "protocol_version": PROTOCOL_VERSION,
        })
    }

    /// A persistent reader shares the warm text index, but never a SQLite connection.
    pub(crate) fn read_replica(&self) -> Self {
        Self {
            root: self.root.clone(),
            index: Arc::clone(&self.index),
            publication: Arc::clone(&self.publication),
            read_only: true,
            reader_generation: 0,
            graph: None,
            verified_signature: None,
            graph_checked: None,
            graph_failures: FailureLog::default(),
            watcher_failures: FailureLog::default(),
            watch: None,
            embedder: None,
            embedder_unavailable: true,
            embedder_hinted: false,
            embedder_download: None,
            embedder_error: None,
            semantic_searches: 0,
            facts: None,
            commit_total: None,
            #[cfg(test)]
            facts_opens: 0,
            #[cfg(test)]
            rev_list_runs: 0,
            facts_warmer_started: AtomicBool::new(true),
            facts_warmer: None,
            #[cfg(test)]
            fan_in_queries: 0,
            git_state: GitStateCache::new(),
            activity_cache: None,
            #[cfg(test)]
            activity_scans: 0,
            graph_counts_cache: None,
            #[cfg(test)]
            graph_count_scans: 0,
            hash_cache: pixel_graph::build::TreeHashCache::default(),
            meaning: Arc::clone(&self.meaning),
            published_snapshot: Arc::clone(&self.published_snapshot),
            reader_snapshot: None,
            #[cfg(test)]
            before_swap: None,
        }
    }

    /// Read-plane allowlist: no writes, model downloads, history ingest, or repo snapshot subprocesses.
    pub(crate) fn read_evidence(
        &mut self,
        kind: &str,
        query: &str,
        limit: usize,
    ) -> (Publication, Result<Value, String>) {
        let publication = Arc::clone(&self.publication);
        let state = publication.read_or_recover();
        if !state.healthy {
            return (
                *state,
                Err("index/graph publication unhealthy; retry after refresh".into()),
            );
        }
        if self.reader_generation != state.generation {
            self.graph = None;
            self.reader_generation = state.generation;
        }
        if self.graph.is_none() && !state.graph_lagging {
            self.graph = GraphStore::open_read_only(&self.graph_db_path()).ok();
        }
        if let Some(graph) = &self.graph
            && let Err(error) = graph.conn().execute_batch("BEGIN")
        {
            return (*state, Err(error.to_string()));
        }
        let result = match crate::plane::evidence_request(kind, query, limit) {
            Some(req) if crate::plane::plane(&req) != Plane::Read => {
                Err(format!("unsupported evidence query kind: {kind}"))
            }
            // Ranks from the resident vectors the writable service builds;
            // a replica never builds, embeds a chunk or reads a file. The
            // generation is the one held above, not a second lock.
            Some(Request::Meaning {
                query,
                limit,
                stale_ok: _,
            }) => self.meaning.answer(state.generation, &query, limit),
            Some(req) => self.dispatch(req),
            None => Err(format!("unsupported evidence query kind: {kind}")),
        };
        if let Some(graph) = &self.graph {
            let _ = graph.conn().execute_batch("ROLLBACK");
        }
        (*state, result)
    }

    /// Answer a read-plane request on a replica, from the generation the
    /// writer last published, or `None` when the writer must: not an op a
    /// replica may answer (`plane::replica_may_answer`), not a replica, an unhealthy or graph-lagging
    /// publication, no graph on disk to read (the writer builds it), no
    /// snapshot published for this generation, or a generation that moved
    /// while the answer was computed. The graph is read inside one
    /// transaction, so the answer sees one database state, and the answer
    /// carries the snapshot published with that generation: a replica runs
    /// no git. A `stale_ok` answer given while a watcher batch is unfinished
    /// (`behind`, sampled once the answer is computed) states it
    /// ([`stamp_stale`]).
    pub(crate) fn read_answer(
        &mut self,
        req: &Request,
        behind: &dyn Fn() -> Option<Duration>,
    ) -> Option<Response> {
        if !self.read_only || !crate::plane::replica_may_answer(req) {
            return None;
        }
        let before = *self.publication.read_or_recover();
        if !before.healthy || before.graph_lagging {
            return None;
        }
        if self.reader_generation != before.generation {
            self.graph = None;
            self.reader_generation = before.generation;
        }
        if self.graph.is_none() {
            self.graph = GraphStore::open_read_only(&self.graph_db_path()).ok();
        }
        let published = self.published_snapshot.read_or_recover().clone()?;
        if published.generation != before.generation {
            return None;
        }
        // Only the writer can verify the graph these facts are bound to.
        if matches!(req, Request::TargetsFacts { .. })
            && published.graph_signature.is_none()
            && !published.graph_checked
        {
            return None;
        }
        self.graph.as_ref()?.conn().execute_batch("BEGIN").ok()?;
        self.verified_signature = published.graph_signature;
        self.reader_snapshot = Some(published.snapshot);
        let response = self.handle(req.clone());
        self.reader_snapshot = None;
        self.verified_signature = None;
        if let Some(graph) = &self.graph {
            let _ = graph.conn().execute_batch("ROLLBACK");
        }
        // Sample batch state before validating the generation. If a batch
        // publishes between the two checks, the generation comparison sends
        // this response back to the writer instead of returning it unstamped.
        let stale_lag = req.stale_ok().then(behind).flatten();
        let after = *self.publication.read_or_recover();
        if !after.healthy || after.generation != before.generation {
            return None;
        }
        Some(match stale_lag {
            Some(lag) => stamp_stale(response, before.generation, lag),
            _ => response,
        })
    }

    /// Semantic leads for a lexical miss. The read plane never embeds: a
    /// corpus embed is the heavy, cache-writing work its allowlist keeps on
    /// the maintenance lane, so a replica reports the fallback as disabled.
    fn semantic_fallback(
        &self,
        query: &str,
        limit: usize,
    ) -> pixel_recall::code_search::SemanticFallback {
        if self.read_only {
            return pixel_recall::code_search::SemanticFallback {
                disabled: true,
                ..Default::default()
            };
        }
        pixel_recall::code_search::semantic_fallback(&self.root, query, limit)
    }

    pub(crate) fn admitted_paths(&self) -> Vec<String> {
        self.index.read_or_recover().paths()
    }

    /// The files a task can rank: the admitted paths without generated, minified or
    /// vendored bundles. A bundle names its own words in its filename and matches every
    /// keyword it contains, so it is never the answer to a question about the code.
    /// Only files past the graph's size floor are read.
    pub(crate) fn ranked_paths(&self) -> Vec<String> {
        self.admitted_paths()
            .into_iter()
            .filter(|rel| {
                let full = self.root.join(rel);
                match std::fs::metadata(&full) {
                    Ok(meta) if meta.len() >= pixel_graph::extract::GENERATED_MIN_BYTES as u64 => {
                        std::fs::read(&full).map_or(true, |bytes| {
                            // A vendored bundle can average short lines and still carry a
                            // multi-hundred-kilobyte minified line; no written source does.
                            let longest = bytes
                                .split(|b| *b == b'\n')
                                .map(<[u8]>::len)
                                .max()
                                .unwrap_or(0);
                            !pixel_graph::extract::is_generated_blob(&bytes)
                                && longest < pixel_graph::extract::GENERATED_MIN_BYTES
                        })
                    }
                    _ => true,
                }
            })
            .collect()
    }

    pub fn graph_db_path(&self) -> PathBuf {
        self.root
            .join(pixel_index::index::SHARD_DIR)
            .join(GRAPH_DB_FILE)
    }

    /// Watcher hook: refresh one file in index + graph.
    pub fn refresh_file(&mut self, rel: &str) {
        self.refresh_files(&[(rel, false)]);
    }

    /// Watcher hook: file deleted.
    pub fn remove_file(&mut self, rel: &str) {
        self.refresh_files(&[(rel, true)]);
    }

    /// Watcher hook: refresh a batch of files in index + graph.
    ///
    /// Readers keep the published generation while the batch is read and
    /// extracted: the index is staged under its read lock and the graph rows
    /// are written in an uncommitted transaction, which SQLite readers do not
    /// see. Only the swap takes the publication's write lock: applying the
    /// staged index, the graph `COMMIT` and the generation bump, so a replica
    /// never waits for the extraction and never answers from the new index
    /// or rows under the old generation.
    pub fn refresh_files(&mut self, files: &[(&str, bool)]) {
        self.refresh_files_inner(files, true);
    }

    /// Startup catch-up helper for `watch_ready`: runs one fresh `git status`
    /// through `git_state`, refreshes those paths + overlay paths without
    /// running `git status` a second time, and guarantees a published snapshot
    /// even when nothing was dirty.
    pub(crate) fn catch_up_dirty_on_watch_ready(&mut self) {
        let root = self.root.clone();
        let (_opened_head, mut paths) = self.index_catch_up();
        paths.extend(self.git_state.fresh_dirty(&root));
        let owned: Vec<(String, bool)> = paths
            .into_iter()
            .filter(|path| !path.is_empty())
            .map(|path| {
                let removed = !root.join(&path).exists();
                (path, removed)
            })
            .collect();
        let slice: Vec<(&str, bool)> = owned
            .iter()
            .map(|(path, removed)| (path.as_str(), *removed))
            .collect();
        if slice.is_empty() {
            self.ensure_snapshot_published();
        } else {
            self.refresh_files_inner(&slice, false);
        }
    }

    /// Check the graph on disk against the tree for a `stale_ok` read that
    /// needs its signature, catch up a small drift, and tell the replicas.
    ///
    /// Such a read pairs the index with the graph only under a verified
    /// signature. A daemon that just started, or whose last batch left the
    /// graph unsigned, has none: without this it answered `graph_stale` until
    /// some strict graph op ran, and the prompt brief sends none. One walk per
    /// generation, whatever it finds.
    ///
    /// Files that changed while no daemon ran are in no watcher batch, and a
    /// batch signs nothing while they differ, so they are refreshed here, as a
    /// batch of their own. A drift a strict op would answer with a full
    /// rebuild, or one wider than [`HEAD_CATCH_UP_MAX_PATHS`], is left to it:
    /// a prompt waits for neither.
    fn verify_stored_graph(&mut self) {
        let state = *self.publication.read_or_recover();
        let db = self.graph_db_path();
        if self.verified_signature.is_some()
            || self.graph_checked == Some(state.generation)
            || state.graph_lagging
            || !db.exists()
        {
            return;
        }
        self.graph_checked = Some(state.generation);
        match bridge::tree_delta_cached(&self.root, &db, &mut self.hash_cache) {
            Ok(Some(delta)) if delta.fresh => self.verified_signature = Some(delta.signature),
            Ok(Some(delta)) if catches_up_inline(&delta, incremental_max_pct()) => {
                self.refresh_drifted(&delta);
                return;
            }
            _ => {}
        }
        if let Some(published) = self.published_snapshot.write_or_recover().as_mut()
            && published.generation == state.generation
        {
            published.graph_signature = self.verified_signature.clone();
            published.graph_checked = true;
        }
    }

    /// Refresh the files of `delta` like a watcher batch, which publishes the
    /// graph's signature and the snapshot the replicas read. The generation it
    /// publishes counts as checked even unsigned (another writer holds the
    /// graph): the next batch gets the next walk, not the next read.
    fn refresh_drifted(&mut self, delta: &pixel_graph::build::TreeDelta) {
        let changed = delta.changed.iter().map(|(path, _)| (path.as_str(), false));
        let removed = delta.removed.iter().map(|path| (path.as_str(), true));
        let files: Vec<(&str, bool)> = changed.chain(removed).collect();
        self.refresh_files_inner(&files, false);
        let generation = self.publication_generation();
        self.graph_checked = Some(generation);
        if let Some(published) = self.published_snapshot.write_or_recover().as_mut()
            && published.generation == generation
        {
            published.graph_checked = true;
        }
    }

    fn refresh_files_inner(&mut self, files: &[(&str, bool)], invalidate_dirty: bool) {
        if files.is_empty() {
            return;
        }
        // A watcher batch means the working tree changed: the cached dirty
        // list is stale as of right now. HEAD and the branch are not.
        if invalidate_dirty {
            self.git_state.dirty = None;
        }
        // Stage the envelope alongside the index, outside the publication
        // lock. Every batch publishes it so a subsequent batch can serve
        // replicas without an intervening writer request to warm a snapshot.
        let snapshot = self.repo_snapshot().compact();
        let sampled_at = self
            .git_state
            .dirty_sampled_at()
            .unwrap_or_else(Instant::now);
        let staged = self.index.read_or_recover().stage_refresh(files);
        let db = self.graph_db_path();
        let outcomes = staged.outcomes();
        let mut graph_files_owned: Vec<(String, bool)> = Vec::new();
        let mut seen_graph_paths: HashSet<String> = HashSet::default();
        let mut removed_paths: Vec<&str> = Vec::new();
        for (path, outcome) in &outcomes {
            let excluded = *outcome == RefreshOutcome::Excluded;
            if excluded {
                removed_paths.push(path.as_str());
            }
            if pixel_graph::build::is_graph_candidate(path) {
                seen_graph_paths.insert(path.clone());
                graph_files_owned.push((path.clone(), excluded));
            }
        }
        // A directory removal or rename (`("folder", true)`) is not itself a
        // graph candidate; expand any indexed descendants under `folder/` via
        // the `files`/`walked_files` B-tree indexes so vanished subtrees are
        // dropped while ordinary non-source files stay on the fast path.
        if !removed_paths.is_empty() && db.exists() {
            let local_store = if self.graph.is_none() {
                GraphStore::open_read_only(&db).ok()
            } else {
                None
            };
            if let Some(store) = self.graph.as_ref().or(local_store.as_ref()) {
                for dir in removed_paths {
                    if let Ok(descendants) = store.paths_under_dir(dir) {
                        for desc in descendants {
                            if seen_graph_paths.insert(desc.clone()) {
                                graph_files_owned.push((desc, true));
                            }
                        }
                    }
                }
            }
        }
        self.hash_cache.invalidate(
            files
                .iter()
                .map(|(path, _)| *path)
                .chain(graph_files_owned.iter().map(|(path, _)| path.as_str())),
        );
        let graph_files: Vec<(&str, bool)> = graph_files_owned
            .iter()
            .map(|(path, removed)| (path.as_str(), *removed))
            .collect();
        let publication = Arc::clone(&self.publication);
        let index = Arc::clone(&self.index);
        let mut swap = Swap {
            publication: &publication,
            index: &index,
            staged: Some(staged),
            state: None,
        };
        #[cfg(test)]
        let mut before_swap = self.before_swap.take();
        let mut signed_fresh_graph = false;
        if !graph_files.is_empty() {
            self.verified_signature = None;
            self.graph = None;
        }
        if !graph_files.is_empty() && db.exists() {
            let lock = GraphLock::try_acquire(&db);
            // If another writer holds the lock, the next graph op checks drift.
            if lock.is_some() {
                // Never incrementally sign or retain a graph written by an
                // older extractor or mismatched source switch: leave it on the
                // rebuild path so `ensure_graph` / `graph --if-stale` rebuilds.
                let incompatible = GraphStore::open_read_only(&db)
                    .ok()
                    .and_then(|store| pixel_graph::build::can_update(&self.root, &store).ok())
                    == Some(false);
                if !incompatible {
                    let updated = bridge::update_files_gated(
                        &self.root,
                        &db,
                        &graph_files,
                        &mut self.hash_cache,
                        &mut || {
                            #[cfg(test)]
                            if let Some(hold) = before_swap.as_mut() {
                                hold();
                            }
                            swap.open();
                        },
                    );
                    self.graph_counts_cache = None;
                    match updated {
                        Ok(pixel_graph::build::Publication::Signed) => {
                            let store = GraphStore::open(&db).ok();
                            self.verified_signature = store.as_ref().and_then(published_signature);
                            signed_fresh_graph = self.verified_signature.is_some();
                            self.graph = store.filter(|_| signed_fresh_graph);
                        }
                        Ok(pixel_graph::build::Publication::Withheld) => {}
                        Err(error) => {
                            self.note_graph_update_failure(
                                &format!("batch of {} file(s) from {}", files.len(), files[0].0),
                                &error,
                            );
                            let state = swap.open();
                            state.publish_after_failure();
                            self.meaning.nudge(state.generation);
                            return;
                        }
                    }
                }
            }
        }
        let state = swap.open();
        if signed_fresh_graph {
            state.publish_fresh_graph();
        } else {
            state.publish();
        }
        *self.published_snapshot.write_or_recover() = Some(PublishedSnapshot {
            generation: state.generation,
            snapshot,
            sampled_at,
            graph_signature: self.verified_signature.clone(),
            graph_checked: self.graph_checked == Some(state.generation),
        });
        self.meaning.nudge(state.generation);
    }

    /// Count a watcher-driven graph update that failed. The cached handle is
    /// dropped either way, so the next graph op walks the tree and repairs
    /// the drift — but the failure itself must not be invisible.
    fn note_graph_update_failure(&mut self, rel: &str, error: &str) {
        note_failure(
            &mut self.graph_failures,
            &format!("graph update failed for {rel}: {error}"),
        );
    }

    /// The HEAD the text index was opened at and every path its overlay
    /// answers for: what a watch registered late must re-read besides
    /// `git status`.
    pub(crate) fn index_catch_up(&self) -> (Option<String>, BTreeSet<String>) {
        let index = self.index.read_or_recover();
        (
            index.opened_head().map(str::to_owned),
            index.overlay_paths(),
        )
    }

    /// The HEAD the text index covers, for the watch tests of `daemon`.
    #[cfg(test)]
    pub(crate) fn index_covered_head(&self) -> Option<String> {
        self.index
            .read_or_recover()
            .covered_head()
            .map(str::to_owned)
    }

    /// Bring the text index's content to HEAD after a ref move: refresh every
    /// path that changed between the HEAD the index covers and HEAD now, then
    /// record HEAD as covered. Whether the index covers HEAD afterwards. A
    /// failed diff, or a move wider than [`HEAD_CATCH_UP_MAX_PATHS`], leaves
    /// the covered HEAD where it was: the freshness gate goes on saying
    /// `index_stale` rather than vouch for content nothing refreshed.
    pub(crate) fn catch_up_head(&mut self) -> bool {
        self.catch_up_head_within(HEAD_CATCH_UP_MAX_PATHS)
    }

    /// [`Service::catch_up_head`] with the widest move it refreshes.
    fn catch_up_head_within(&mut self, max_paths: usize) -> bool {
        let root = self.root.clone();
        let Some(head) = pixel_index::gitsync::rev_parse_head(&root) else {
            return false;
        };
        let covered = self
            .index
            .read_or_recover()
            .covered_head()
            .map(str::to_owned);
        if covered.as_deref() == Some(head.as_str()) {
            return true;
        }
        let from = covered.unwrap_or_else(|| crate::daemon::EMPTY_TREE.to_string());
        let Ok(changed) = pixel_index::gitsync::diff_name_status_or_err(&root, &from, &head) else {
            return false;
        };
        if changed.len() > max_paths {
            return false;
        }
        let files: Vec<(&str, bool)> = changed
            .iter()
            .map(|(_status, path)| (path.as_str(), !root.join(path).exists()))
            .collect();
        self.refresh_files(&files);
        self.index.write_or_recover().note_caught_up(&head);
        true
    }

    /// Record the watch the transport loop registered, for `status`. Once
    /// live, edits reach `refresh_files` directly so `dirty` uses
    /// `WATCHED_REF_TTL`; when it covers `.git`, HEAD and the branch do too.
    pub(crate) fn note_watch_ready(&mut self, report: WatchReport) {
        self.watch = Some(report);
        self.git_state.watched = true;
        if report.git_dir {
            self.git_state.ref_ttl = WATCHED_REF_TTL;
        }
    }

    /// HEAD or a branch moved: the cached git state describes another commit,
    /// and so does the snapshot published for the replicas.
    pub(crate) fn note_git_moved(&mut self) {
        self.git_state.clear();
        self.activity_cache = None;
        self.unpublish_snapshot();
    }

    /// Count a `notify` backend error reported by the transport loop.
    pub(crate) fn note_watcher_error(&mut self, error: &str) {
        // A lost event may have been an edit or a HEAD move: stop trusting
        // the watch for either.
        self.git_state.watched = false;
        self.git_state.ref_ttl = SNAPSHOT_CACHE_TTL;
        note_failure(
            &mut self.watcher_failures,
            &format!("watcher error: {error}"),
        );
    }

    /// Make sure `self.graph` is populated. Builds graph.db on first use;
    /// when the working tree has drifted from the built state (detected via
    /// the build-time freshness signature) it re-extracts only the files
    /// whose content hash changed and drops the removed ones, falling back
    /// to a full rebuild when the db carries no signature or the drift
    /// exceeds `PIXEL_GRAPH_INCREMENTAL_MAX_PCT` (default 20 %) of the
    /// indexed files. Returns build info (stats, timing, `incremental`)
    /// when a build/update happened.
    ///
    /// Without a git anchor (no `.git`) the same path applies: the walk
    /// (`policy_walk`, which respects .gitignore in gitless trees) is capped
    /// only when `PIXEL_GRAPH_MAX_FILES` asks for it, and the signature is
    /// file-hash-based, so drift detection works without git.
    fn ensure_graph(&mut self) -> Result<Option<Value>, String> {
        if self.graph.is_some() {
            return Ok(None);
        }
        if self.read_only {
            return Err(
                "graph unavailable in read plane; build it through the maintenance lane".into(),
            );
        }
        let publication = Arc::clone(&self.publication);
        let mut state = publication.write_or_recover();
        state.healthy = false;
        let result = self.ensure_graph_inner();
        if result.is_ok() {
            state.publish_fresh_graph();
        } else {
            state.publish_after_failure();
        }
        result
    }

    fn ensure_graph_inner(&mut self) -> Result<Option<Value>, String> {
        let db = self.graph_db_path();
        let gitless = self.git_state.head(&self.root).is_none();
        let mut built = None;
        if !db.exists() {
            built = Some(self.full_rebuild_info("missing")?);
        } else {
            // One walk answers both "fresh?" and "which files drifted?".
            // The stat→hash memo keeps files unchanged since the last walk
            // from being re-read and re-hashed (the post-edit hot path).
            match bridge::tree_delta_cached(&self.root, &db, &mut self.hash_cache) {
                Ok(Some(delta)) if delta.fresh => {
                    self.verified_signature = Some(delta.signature);
                }
                Ok(Some(delta)) => {
                    let pct = incremental_max_pct();
                    if incremental_allowed(delta.changed_count(), delta.indexed_files, pct) {
                        built = Some(self.incremental_update_info(&delta)?);
                    } else {
                        built = Some(self.full_rebuild_info("threshold")?);
                    }
                }
                Ok(None) => built = Some(self.full_rebuild_info("no_signature")?),
                Err(_) => built = Some(self.full_rebuild_info("unreadable")?),
            }
        }
        if self.graph.is_none() {
            self.graph = Some(GraphStore::open(&db).map_err(|e| e.to_string())?);
        }
        if gitless && let Some(obj) = built.as_mut().and_then(Value::as_object_mut) {
            obj.insert("gitless".into(), json!(true));
        }
        Ok(built)
    }

    /// Full rebuild plus its `graph_build` record. If the build fails (e.g.
    /// file-count cap hit on a huge gitless directory), the error is
    /// returned so callers can degrade from it — same pattern as
    /// `op_targets`.
    fn full_rebuild_info(&mut self, reason: &str) -> Result<Value, String> {
        let (stats, build_ms) = self.rebuild_graph()?;
        Ok(json!({
            "graph_built": true,
            "incremental": false,
            "reason": reason,
            "build_ms": build_ms,
            "stats": stats,
        }))
    }

    /// Apply a tree delta in place. An incremental update that fails
    /// (concurrent edit, unreadable row, sqlite busy) degrades to a full
    /// rebuild rather than surfacing an error: the full path is always
    /// available and the caller only asked for a fresh graph.
    fn incremental_update_info(
        &mut self,
        delta: &pixel_graph::build::TreeDelta,
    ) -> Result<Value, String> {
        let db = self.graph_db_path();
        self.graph.take();
        self.verified_signature = None;
        let started = Instant::now();
        // Released before a fallback rebuild, which takes it again.
        let applied = {
            let _lock = GraphLock::acquire(&db)?;
            bridge::apply_tree_delta(&self.root, &db, delta)
        };
        if let Err(error) = applied {
            let mut info = self.full_rebuild_info("incremental_failed")?;
            info["incremental_error"] = json!(error);
            return Ok(info);
        }
        let build_ms = started.elapsed().as_millis() as u64;
        let store = GraphStore::open(&db).map_err(|e| e.to_string())?;
        let (files, symbols, edges, unresolved) = store.counts().map_err(|e| e.to_string())?;
        self.verified_signature = Some(delta.signature.clone());
        self.graph = Some(store);
        Ok(json!({
            "graph_built": true,
            "incremental": true,
            "changed_files": delta.changed.len(),
            "removed_files": delta.removed.len(),
            "build_ms": build_ms,
            "stats": {
                "files": files,
                "symbols": symbols,
                "edges": edges,
                "unresolved": unresolved,
                "elapsed_ms": build_ms,
            },
        }))
    }

    fn rebuild_graph(&mut self) -> Result<(Value, u64), String> {
        let db = self.graph_db_path();
        let tmp = db.with_file_name(format!(".graph-rebuild-{}.db", std::process::id()));
        // Held through the swap: no other writer, in this process or
        // another, builds into the same temporary file or renames over the
        // database while this one does.
        let _lock = GraphLock::acquire(&db)?;
        self.graph.take();
        self.verified_signature = None;
        self.graph_counts_cache = None;
        remove_sqlite_files(&tmp)?;
        let started = Instant::now();
        let mut stats = bridge::build_graph(&self.root, &tmp)?;
        let publish = Instant::now();
        {
            let checkpoint = GraphStore::open(&tmp).map_err(|error| error.to_string())?;
            checkpoint
                .conn()
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .map_err(|error| error.to_string())?;
        }
        // Fold the live database's WAL into it and empty it before the
        // sidecars go: a reader still on the old file loses no committed
        // page, and the new file never meets a WAL that is not its own.
        if db.exists()
            && let Ok(live) = GraphStore::open(&db)
        {
            let _ = live.conn().execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
        remove_sqlite_sidecars(&db)?;
        std::fs::rename(&tmp, &db).map_err(|error| {
            format!(
                "publish graph {} -> {}: {error}",
                tmp.display(),
                db.display()
            )
        })?;
        remove_sqlite_sidecars(&tmp)?;
        self.graph = Some(GraphStore::open(&db).map_err(|error| error.to_string())?);
        self.verified_signature = self.graph.as_ref().and_then(published_signature);
        stats["phases"]["publish_ms"] = json!(millis(publish.elapsed()));
        Ok((stats, started.elapsed().as_millis() as u64))
    }

    /// Open a fresh, on-disk `GraphStore` handle purely for the search
    /// ranking symbol signal (Bug 2 fix). Deliberately independent of
    /// `self.graph`: that field is populated only as a side effect of some
    /// OTHER op (`targets`, `symbol`, `impact`, ...) having called
    /// `ensure_graph()` earlier in this same daemon process, so reading it
    /// here would make ranking depend on which unrelated ops happened to
    /// run first — the exact non-determinism this fixes (and it is always
    /// `None` for `--no-daemon`/in-process CLI runs, since a fresh
    /// `Service::open` never populates it). Basing the decision solely on
    /// "does graph.db exist on disk" makes the same search call produce the
    /// same ranking regardless of prior daemon activity or transport.
    ///
    /// This never builds or rebuilds the graph — mirrors `op_status`'s
    /// existing pattern of opening the db directly without going through
    /// `ensure_graph()`. A search must stay within its latency budget and
    /// can never pay graph-build cost (which can take minutes on a large or
    /// dirty repo); when no graph.db exists yet, ranking simply proceeds
    /// without the symbol signal, same as today.
    fn open_graph_for_ranking(&self) -> Option<GraphStore> {
        let db = self.graph_db_path();
        if db.exists() {
            GraphStore::open_read_only(&db).ok()
        } else {
            None
        }
    }

    /// Lazy-load the code embedding model; download it only on opt-in:
    ///
    /// 1. **Cached** (marker file exists for v2): load now with
    ///    `download=false` — fast (~100ms for a static model). On load
    ///    failure (corrupt download, incompatible build), set
    ///    `embedder_unavailable` permanently — re-downloading won't fix a
    ///    corrupt file; the user must clear the model cache.
    ///
    /// 2. **Not cached, [`EMBED_DOWNLOAD_ENV`] unset**: print
    ///    [`EMBEDDER_HINT`] once and degrade this call to `code` ranking (the
    ///    semantic channel returns `None`). No network request is made.
    ///
    /// 3. **Not cached, opted in**: spawn one detached thread that downloads
    ///    and caches the model (the opener prints the repository, revision
    ///    and destination as it starts, and writes the marker on success);
    ///    degrade this call. The next call finds the marker and loads it.
    ///
    /// `embedder_unavailable` is NEVER set for "not cached": a model cached
    /// later is picked up by the next `--scope hybrid` search without a
    /// restart.
    #[cfg_attr(test, mutants::skip)] // adapter reading the process environment and real model cache
    fn ensure_embedder(&mut self) {
        self.ensure_embedder_with(
            code_model_on_disk(),
            embed_download_opted_in(std::env::var(EMBED_DOWNLOAD_ENV).ok().as_deref()),
            open_code_embedder,
        );
    }

    fn ensure_embedder_with(
        &mut self,
        cached: bool,
        opted_in: bool,
        open: impl FnOnce(bool) -> Result<Box<dyn Embedder>, String> + Send + 'static,
    ) {
        self.poll_embedder_download();
        if self.embedder.is_some() || self.embedder_unavailable || self.embedder_download.is_some()
        {
            return;
        }
        match embedder_step(cached, self.embedder_hinted, opted_in) {
            EmbedderStep::Load => match open(false) {
                Ok(embedder) => {
                    self.embedder = Some(embedder);
                    self.embedder_error = None;
                }
                Err(error) => {
                    self.embedder_unavailable = true;
                    self.embedder_error = Some(error);
                }
            },
            EmbedderStep::Hint => {
                self.embedder_hinted = true;
                eprintln!("{EMBEDDER_HINT}");
            }
            EmbedderStep::Download => {
                self.embedder_hinted = true;
                match std::thread::Builder::new()
                    .name("pixel-code-model".into())
                    .spawn(move || open(true).map(drop))
                {
                    Ok(download) => self.embedder_download = Some(download),
                    Err(error) => {
                        self.embedder_error = Some(format!("start code-model download: {error}"))
                    }
                }
            }
            EmbedderStep::Degrade => {}
        }
    }

    fn poll_embedder_download(&mut self) {
        if self
            .embedder_download
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
        {
            let download = self
                .embedder_download
                .take()
                .expect("finished download is present");
            self.embedder_error = download
                .join()
                .unwrap_or_else(|_| Err("code-model download thread panicked".into()))
                .err();
        }
    }

    /// Compute a semantic file ranking over the matched pool: embed the
    /// pattern and each file's matched lines (concatenated), then rank files
    /// by max cosine similarity. Returns `None` when the model is unavailable
    /// — the caller skips the semantic channel (graceful degradation, same
    /// pattern as graph-unavailable).
    ///
    /// Latency: static embeddings process the pool (~100 files × a few lines
    /// each) in single-digit milliseconds on CPU when the model is warm.
    fn semantic_rank_for_search(
        &mut self,
        matches: &[pixel_index::verify::MatchLine],
        pattern: &str,
    ) -> Option<Vec<String>> {
        self.ensure_embedder();
        let embedder = self.embedder.as_deref_mut()?;
        // Group matched lines by file.
        let mut by_file: HashMap<String, String> = HashMap::default();
        for m in matches {
            by_file.entry(m.path.clone()).or_default().push_str(&m.line);
            by_file.entry(m.path.clone()).or_default().push('\n');
        }
        if by_file.is_empty() {
            return Some(Vec::new());
        }
        let files: Vec<String> = by_file.keys().cloned().collect();
        let texts: Vec<String> = files.iter().map(|f| by_file[f].clone()).collect();
        // Embed the pattern (query) and the per-file matched-line blobs.
        let qvec = embedder
            .embed_batch(&[pattern], EmbedKind::Query)
            .ok()?
            .into_iter()
            .next()?;
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let cvecs = embedder.embed_batch(&refs, EmbedKind::Passage).ok()?;
        if cvecs.len() != files.len() {
            return Some(Vec::new());
        }
        // Rank files by cosine similarity to the query.
        let mut scored: Vec<(f32, String)> = files
            .iter()
            .zip(&cvecs)
            .map(|(f, v)| (cosine_sim(&qvec, v), f.clone()))
            .collect();
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.1.cmp(&b.1))
        });
        self.semantic_searches += 1;
        Some(scored.into_iter().map(|(_, f)| f).collect())
    }

    pub fn handle(&mut self, req: Request) -> Response {
        let resp = self.handle_inner(req);
        // Envelope choke point: every response leaves through here, so a
        // structurally broken envelope (success without result, failure
        // without error, wrong protocol) cannot reach the wire unnoticed in
        // debug builds. Release builds skip the check; the contract tests
        // cover them.
        debug_assert!(
            resp.validate().is_ok(),
            "invalid envelope for op {}: {}",
            resp.op,
            resp.validate().unwrap_err()
        );
        resp
    }

    fn handle_inner(&mut self, req: Request) -> Response {
        let op_name = req.op_name();
        // Ops that return repo state attach a `snapshot` envelope field so
        // callers can correlate the answer with the exact working-tree state
        // it was computed against (HEAD, branch, dirty file list). This
        // covers the git-state ops AND every retrieval-class op: a retrieval
        // answer is only meaningful relative to the repo state it was
        // computed against.
        let explicit_state_op = matches!(
            op_name,
            "inspect" | "review" | "diff" | "status" | "changes"
        );
        let attach_snapshot = explicit_state_op || is_retrieval_op(op_name);
        // Only the ops whose job is to report the working tree carry the
        // dirty path list. Everything else gets `dirty_count`: a retrieval
        // answer needs to say WHICH tree state it was computed against, not
        // enumerate 15 000 untracked `vendor/bundle` paths on every call.
        let full_dirty_list = matches!(op_name, "inspect" | "review");
        // Ops that write repo state (commit/push/branch/sync/rename/…) make
        // any cached HEAD/branch/dirty triple stale the moment they return.
        let plane = crate::plane::plane(&req);
        let mutates_repo = plane.mutates_repo();
        let stale_ok = req.stale_ok();
        // A repository write can run for minutes (a `sync` is several git
        // calls of up to 120 s) while replicas answer reads: give them a
        // snapshot of the generation they read before it starts. Other ops
        // publish the snapshot they attach, at no extra git cost.
        if !self.read_only && plane == Plane::RepoWrite {
            self.ensure_snapshot_published();
        }
        let result = self.dispatch(req);
        if mutates_repo {
            // HEAD, a branch or the tree may have moved, failure or not.
            self.unpublish_snapshot();
            self.verified_signature = None;
            self.graph = None;
            self.activity_cache = None;
        }
        match result {
            Ok(v) => {
                if mutates_repo {
                    self.git_state.clear();
                }
                let mut env = Envelope::success(op_name, v);
                if attach_snapshot {
                    let dirty_ttl = if explicit_state_op {
                        self.git_state.ttl
                    } else {
                        self.git_state.effective_dirty_ttl()
                    };
                    let (snapshot, reused) =
                        if stale_ok && !mutates_repo && !full_dirty_list && !explicit_state_op {
                            match self.reusable_published_snapshot() {
                                Some(snapshot) => (snapshot, true),
                                None => (self.repo_snapshot_with_dirty_ttl(dirty_ttl), false),
                            }
                        } else {
                            (self.repo_snapshot_with_dirty_ttl(dirty_ttl), false)
                        };
                    if !self.read_only && !mutates_repo && !reused {
                        self.publish_snapshot(&snapshot);
                    }
                    env = env.with_snapshot(if full_dirty_list {
                        snapshot
                    } else {
                        snapshot.compact()
                    });
                }
                // Epistemics choke point: EVERY successful retrieval-class
                // response carries an `epistemics` object — this is the ONLY
                // place retrieval envelopes are built, so an op cannot ship
                // without one. Ops that fired caps have them named in
                // `basis` and mirrored as envelope warnings; ops that
                // attested nothing get a conservative not-closed-world
                // default rather than an implied claim of completeness.
                if is_retrieval_op(op_name) {
                    let (epistemics, cap_warnings) =
                        derive_epistemics(op_name, env.result.as_ref().unwrap_or(&Value::Null));
                    env = env.with_epistemics(epistemics);
                    if !cap_warnings.is_empty() {
                        env = env.with_warnings(cap_warnings);
                    }
                }
                env
            }
            Err(msg) => failure_response(op_name, msg),
        }
    }

    /// Build an Envelope v2 `SnapshotInfo` from the current working-tree
    /// state: HEAD oid, branch name, and the list of dirty (modified /
    /// staged / untracked) repo-relative paths. `token` is left `None`
    /// here — pixel-ops computes the validated snapshot token separately.
    fn repo_snapshot(&mut self) -> SnapshotInfo {
        let ttl = self.git_state.effective_dirty_ttl();
        self.repo_snapshot_with_dirty_ttl(ttl)
    }

    fn repo_snapshot_with_dirty_ttl(&mut self, dirty_ttl: Duration) -> SnapshotInfo {
        // A replica never runs git: it attaches what the writer published
        // for the generation it reads ([`Service::read_answer`]).
        if self.read_only {
            return self.reader_snapshot.clone().unwrap_or_default();
        }
        SnapshotInfo {
            token: None,
            head: self.git_state.head(&self.root),
            branch: self.git_state.branch(&self.root),
            dirty: self.git_state.dirty_within(&self.root, dirty_ttl),
            dirty_count: None,
        }
    }

    /// Publish `snapshot`, compact, for the current generation (writer only).
    fn publish_snapshot(&self, snapshot: &SnapshotInfo) {
        let generation = self.publication_generation();
        let sampled_at = self
            .git_state
            .dirty_sampled_at()
            .unwrap_or_else(Instant::now);
        *self.published_snapshot.write_or_recover() = Some(PublishedSnapshot {
            generation,
            snapshot: snapshot.clone().compact(),
            sampled_at,
            graph_signature: self.verified_signature.clone(),
            graph_checked: self.graph_checked == Some(generation),
        });
    }

    /// Return the compact snapshot already published for the current
    /// generation while the filesystem watch is live and the sample is younger
    /// than the effective dirty TTL, so a `stale_ok` read on an idle writer
    /// avoids spawning git without bypassing the fallback TTL after a watcher
    /// error.
    fn reusable_published_snapshot(&self) -> Option<SnapshotInfo> {
        if !self.git_state.watched {
            return None;
        }
        let generation = self.publication_generation();
        let ttl = self.git_state.effective_dirty_ttl();
        self.published_snapshot
            .read_or_recover()
            .as_ref()
            .filter(|published| {
                published.generation == generation && published.sampled_at.elapsed() < ttl
            })
            .map(|published| published.snapshot.clone())
    }

    /// Publish a snapshot unless one already describes the current
    /// generation; the cached git state keeps this to one lookup.
    fn ensure_snapshot_published(&mut self) {
        let generation = self.publication_generation();
        let current = self
            .published_snapshot
            .read_or_recover()
            .as_ref()
            .is_some_and(|published| published.generation == generation);
        if !current {
            let snapshot = self.repo_snapshot();
            self.publish_snapshot(&snapshot);
        }
    }

    fn unpublish_snapshot(&self) {
        *self.published_snapshot.write_or_recover() = None;
    }

    fn dispatch(&mut self, req: Request) -> Result<Value, String> {
        match req {
            Request::Ping => Ok(self.pong_value()),
            Request::Shutdown => Ok(json!({"shutting_down": true})),
            Request::Recall { .. } => Err(
                "recall ops are served by the recall daemon (`pixel recall daemon start`), not a repository daemon"
                    .to_string(),
            ),
            Request::Search {
                pattern,
                json: _,
                limit,
                offset,
                paths,
                scope,
                globs,
                types,
                stale_ok: _,
            } => pixel_index::path_filter::PathFilter::new(&globs, &types).and_then(|filter| {
                self.op_search(
                    &pattern,
                    limit,
                    offset,
                    paths.as_deref(),
                    scope.as_deref(),
                    filter.as_ref(),
                )
            }),
            Request::Targets { task, limit, max_tier, precision, regions } => self.op_targets(&task, limit, max_tier.as_deref(), precision, regions),
            // `stale_ok` chose who answers (`Queued::route`); the op is the
            // same on the writer and on a replica.
            Request::TargetsFacts {
                task,
                limit,
                relevance_only,
                stale_ok,
            } => self.op_targets_facts(&task, limit, relevance_only, stale_ok),
            Request::Meaning { query, limit, stale_ok: _ } => self.op_meaning(&query, limit),
            Request::Symbol { name, stale_ok: _ } => self.op_symbol(&name),
            Request::Skeleton { file, .. } => self.op_skeleton(&file),
            Request::Context { uid, budget_tokens, .. } => self.op_context(&uid, budget_tokens),
            Request::Impact {
                uid_or_name,
                direction,
                depth,
                ..
            } => self.op_impact(&uid_or_name, &direction, depth),
            Request::Uses {
                uid_or_name,
                role,
                offset,
                ..
            } => self.op_uses(&uid_or_name, &role, offset),
            Request::Trace { from, to, .. } => self.op_trace(&from, &to),
            Request::Processes { offset } => self.op_processes(offset),
            Request::Clusters { offset } => self.op_clusters(offset),
            Request::Changes {
                base,
                offset,
                include_tests,
            } => self.op_changes(base.as_deref(), offset, include_tests),
            Request::ReviewGate { base } => self.op_review_gate(base.as_deref()),
            Request::Graph { if_stale } => self.op_graph(if_stale),
            Request::Status {} => self.op_status(),
            Request::Reindex {} => self.op_reindex(),
            Request::Resolve {
                phrase,
                limit,
                stale_ok,
            } => self.op_resolve(&phrase, limit, stale_ok),
            Request::History { query, facet, limit, read_only } => {
                self.op_history(&query, facet.as_deref(), limit, read_only)
            }
            Request::Lifecycle { path, token, read_only } => {
                self.op_lifecycle(path.as_deref(), token.as_deref(), read_only)
            }
            Request::Excavate { phrase, path, from, to, limit, read_only } => {
                self.op_excavate(phrase.as_deref(), path.as_deref(), from.as_deref(), to.as_deref(), limit, read_only)
            }
            Request::Reconcile { strategy, push, into, request_id } => {
                self.op_reconcile(strategy.as_deref(), push.as_deref(), into.as_deref(), request_id.as_deref())
            }
            Request::Journal { kind, path, detail } => {
                self.op_journal(&kind, path.as_deref(), detail.as_deref())
            }
            Request::Inspect { .. } => {
                pixel_ops::inspect::inspect(&self.root)
            }
            Request::Review { cursor, byte_cap } => {
                pixel_ops::review::review(&self.root, cursor.as_deref(), byte_cap)
            }
            Request::Diff { from, to, paths, byte_cap } => {
                pixel_ops::diff::diff(&self.root, &from, to.as_deref(), paths.as_deref(), byte_cap)
            }
            Request::HistoryOp { ref_name, limit, detail, cursor, byte_cap } => {
                pixel_ops::history::history(
                    &self.root,
                    ref_name.as_deref(),
                    limit,
                    detail.as_deref().unwrap_or("compact"),
                    cursor.as_deref(),
                    byte_cap,
                )
            }
            Request::Publish {
                message,
                files,
                expected_head,
                push,
                amend,
                request_id,
            } => {
                let opts = pixel_ops::publish::PublishOptions {
                    message,
                    files,
                    expected_head,
                    expected_fingerprints: std::collections::BTreeMap::new(),
                    push: push.unwrap_or(false),
                    amend: amend.unwrap_or(false),
                    request_id,
                };
                pixel_ops::publish::publish(&self.root, &opts, None)
            }
            Request::Push {
                remote,
                refspec,
                force_with_lease,
                request_id,
            } => {
                let opts = pixel_ops::push::PushOptions {
                    remote,
                    refspec,
                    request_id,
                    force_with_lease: force_with_lease.unwrap_or(false),
                };
                pixel_ops::push::push(&self.root, &opts, None)
            }
            Request::Ship {
                message,
                files,
                remote,
                refspec,
                request_id,
            } => {
                pixel_ops::ship::ship(&self.root, &message, &files, &remote, &refspec, &request_id)
            }
            Request::BranchOp { name, from, request_id } => {
                let opts = pixel_ops::branch::BranchOptions {
                    name,
                    from,
                    request_id,
                };
                pixel_ops::branch::branch(&self.root, &opts)
            }
            Request::Update {
                expected_head,
                target_oid,
                request_id,
            } => {
                let opts = pixel_ops::update::UpdateOptions {
                    expected_head,
                    target_oid,
                    request_id,
                };
                pixel_ops::update::update(&self.root, &opts)
            }
            Request::Sync { remote, refspec } => {
                pixel_ops::sync::sync(&self.root, &remote, refspec.as_deref())
            }
            Request::Note { action, file, target, note } => {
                self.op_note(&action, file.as_deref(), target.as_deref(), note.as_deref())
            }
            Request::Map { markdown } => self.op_map(markdown),
            Request::Rename {
                name,
                new_name,
                file,
                uid,
                dry_run,
            } => self.op_rename(&name, &new_name, file.as_deref(), uid.as_deref(), dry_run),
            Request::Plan {
                prompt,
                query,
                tag,
                limit,
            } => self.op_plan(prompt.as_deref(), query.as_deref(), tag.as_deref(), limit),
            Request::Evaluate {
                from,
                to,
                traversal,
                tiers,
                max_depth,
                time_budget_ms,
                scope,
                at_snapshot,
                stale_ok,
            } => self.op_evaluate_with_staleness(
                EvaluateRequest {
                    from,
                    to,
                    traversal,
                    tiers,
                    max_depth,
                    time_budget_ms,
                    scope,
                    at_snapshot,
                },
                stale_ok,
                &mut || {},
            ),
            Request::Cycles {
                tiers,
                max_nodes,
                max_edges,
                time_budget_ms,
                max_components,
            } => self.op_cycles(CyclesRequest {
                tiers,
                max_nodes,
                max_edges,
                time_budget_ms,
                max_components,
            }),
        }
    }

    // -- ops ---------------------------------------------------------------

    fn op_search(
        &mut self,
        pattern: &str,
        limit: Option<usize>,
        offset: Option<usize>,
        paths: Option<&[String]>,
        scope: Option<&str>,
        // `-g`/`-t`: drops candidate files before verification, like `paths`,
        // so `limit`, `offset` and `truncated` count kept matches and a
        // filtered page is as long as an unfiltered one.
        filter: Option<&pixel_index::path_filter::PathFilter>,
    ) -> Result<Value, String> {
        // Default row limit and byte cap protect against broad patterns
        // (`.*`, short literals that hit every file) returning unbounded
        // output. A caller-provided limit overrides the row cap; the byte cap
        // always applies as a safety valve.
        const BYTE_CAP: usize = 64 * 1024;
        /// Per-match text cap: a single match line is truncated to this many
        /// bytes so one oversized line cannot bypass the byte cap.
        const PER_MATCH_TEXT_CAP: usize = 4096;
        let row_limit = limit
            .unwrap_or(SEARCH_DEFAULT_ROWS)
            .clamp(1, SEARCH_MAX_ROWS);
        let offset = offset.unwrap_or(0);

        // `scope` selects match ORDER, not a different data source. `None`/
        // `""` is unranked path/line order; `"code"` (case-insensitive) is
        // ranked via pixel-rank-family RRF (M1 gate per PLAN.md). Any other
        // value used to fall through silently to unranked search (Bug 5) —
        // a typo'd or unimplemented scope gave the caller zero signal their
        // request wasn't honored.
        let scope_normalized = scope.map(str::to_lowercase);
        let (ranked, hybrid) = match scope_normalized.as_deref() {
            None | Some("") => (false, false),
            Some("code") => (true, false),
            Some("hybrid") => (true, true),
            Some(other) => {
                return Err(format!(
                    "unsupported search scope {other:?}; supported values are \"code\" \
                     (rank matches by file-level signals), \"hybrid\" \
                     (code + semantic embedding channel), or omitting `scope` for unranked \
                     path/line order"
                ));
            }
        };

        // Epistemics: the ranked branch's candidate pool is itself capped —
        // when it fires, ranking never even saw the overflow candidates.
        let mut ranked_pool_capped = false;
        let (matches, stats) = if ranked {
            // Ranked search cannot simply rerank the (offset, limit)-sliced
            // page the unranked branch fetches below: that page is sliced
            // in PATH order BEFORE ranking exists, so (a) the single
            // best-ranked match is invisible unless it happens to land
            // inside that slice (e.g. an exact filename match sorting
            // alphabetically last is never even fetched at `--limit 5`),
            // and (b) `next_offset` walks pre-rank order while the emitted
            // rows are in post-rank order — a page boundary and a rank
            // reordering disagreeing means paging duplicates or drops rows
            // (confirmed: 31 true matches paged via limit=40/offset=40
            // previously yielded 31 rows but only 30 distinct).
            //
            // Fix: fetch one bounded candidate POOL (bounded by
            // RANK_CANDIDATE_CAP — the same style of safety cap `row_limit`
            // already enforces everywhere else in this function; never
            // "fetch everything"), rank that whole pool ONCE, then serve
            // `offset`/`row_limit` as a plain slice over the resulting
            // stable array. Because the pool and its rank order are
            // recomputed identically on every call against the same repo
            // state (see `open_graph_for_ranking` for the accompanying
            // determinism fix), `offset` now indexes one coherent sequence:
            // paging through it can neither skip nor repeat a row.
            const RANK_CANDIDATE_CAP: usize = SEARCH_MAX_ROWS;
            let (pool, pool_stats) = self
                .index
                .read_or_recover()
                .search_page_filtered(pattern, 0, Some(RANK_CANDIDATE_CAP), paths, filter)
                .map_err(|e| e.to_string())?;
            if pool_stats.truncated {
                ranked_pool_capped = true;
            }
            let ranking_graph = self.open_graph_for_ranking();
            // Precision 1: semantic channel. When `scope: "hybrid"` and the
            // embedding model is warm, compute a cosine-similarity file ranking
            // over the matched pool and fuse it as the 6th RRF channel. Degrades
            // gracefully: if the model is unavailable, `semantic_rank` is `None`
            // and the fusion is identical to `scope: "code"` (no regression).
            let semantic_rank: Option<Vec<String>> = if hybrid {
                self.semantic_rank_for_search(&pool, pattern)
            } else {
                None
            };
            let ranked_pool =
                rank_search_matches(&pool, pattern, &ranking_graph, semantic_rank.as_deref());

            let start = offset.min(ranked_pool.len());
            // More ranked rows remain beyond this page (independent of the
            // byte cap, which is applied below). Folded into `stats.truncated`
            // — the same meaning the unranked branch's `stats.truncated`
            // already carries: "the candidate/index layer says this page
            // isn't everything."
            let more_beyond_page = start.saturating_add(row_limit) < ranked_pool.len();
            let mut stats = pool_stats;
            stats.truncated = stats.truncated || more_beyond_page;
            (ranked_pool[start..].to_vec(), stats)
        } else {
            self.index
                .read_or_recover()
                .search_page_filtered(pattern, offset, Some(row_limit), paths, filter)
                .map_err(|e| e.to_string())?
        };

        // Drop matches whose path is credential-shaped before any byte or row
        // accounting runs. Every `search-content` request reaches `op_search`,
        // so filtering here covers each output mode without the CLI having
        // to duplicate the predicate.
        // The hidden count is surfaced below in the `caps` array — the same
        // channel `derive_epistemics` turns into `epistemics.basis` content
        // AND a `RESULT_CAPPED` envelope warning, so a partial answer is
        // never silently shrunk (CONTRIBUTING.md: every cap is named in
        // `basis` and mirrored as a warning).
        let (matches, credential_hidden) = partition_credential_matches(matches);

        // Render matches until either the row limit or the byte cap is hit.
        let mut arr: Vec<Value> = Vec::with_capacity(matches.len().min(row_limit));
        let mut bytes = 0usize;
        let mut byte_capped = false;
        for m in &matches {
            // Cap per-match text so a single oversized line cannot dominate.
            let text = if m.line.len() > PER_MATCH_TEXT_CAP {
                let mut end = PER_MATCH_TEXT_CAP;
                while !m.line.is_char_boundary(end) {
                    end -= 1;
                }
                format!("{}…[truncated]", &m.line[..end])
            } else {
                m.line.clone()
            };
            let entry = json!({"path": m.path, "line": m.line_number, "text": text});
            let entry_bytes = serde_json::to_vec(&entry)
                .map_err(|error| error.to_string())?
                .len();
            if bytes.saturating_add(entry_bytes) > BYTE_CAP {
                byte_capped = true;
                break;
            }
            bytes += entry_bytes;
            arr.push(entry);
            if arr.len() >= row_limit {
                break;
            }
        }
        // `truncated` is authoritative from the index layer (which knows if
        // more candidates exist) OR from the byte cap. Do NOT use
        // `arr.len() < matches.len()` alone — it can be true when exactly
        // `limit` matches were found but the byte cap reduced the output.
        let truncated = stats.truncated || byte_capped;
        let next_offset = truncated.then_some(offset.saturating_add(arr.len()));
        // Named caps for the envelope epistemics: every bound that actually
        // fired on THIS response, so a partial answer is explicitly bounded
        // instead of silently truncated. Each carries its kind, so a reader
        // that already stated a bound can drop it without matching the
        // sentence (`cap_hits`); `caps` keeps the sentences the envelope's
        // `basis` names.
        let mut cap_hits: Vec<(&str, String)> = Vec::new();
        if byte_capped {
            cap_hits.push((
                "byte_cap",
                format!(
                    "output truncated by the {BYTE_CAP}-byte response cap; continue via next_offset"
                ),
            ));
        }
        if stats.truncated {
            cap_hits.push((
                "row_limit",
                format!(
                    "match list truncated at row limit {row_limit}; more matches exist — continue \
                     via next_offset"
                ),
            ));
        }
        if ranked_pool_capped {
            cap_hits.push((
                "ranked_pool",
                format!(
                    "ranked candidate pool capped at {SEARCH_MAX_ROWS} matches; ranking never saw \
                     candidates beyond the cap"
                ),
            ));
        }
        if let Some(line) = Self::credential_hidden_cap_line(credential_hidden) {
            cap_hits.push(("credential_hidden", line));
        }
        let caps: Vec<&str> = cap_hits.iter().map(|(_, text)| text.as_str()).collect();
        let cap_kinds: Vec<Value> = cap_hits
            .iter()
            .map(|(kind, text)| json!({"kind": kind, "text": text}))
            .collect();
        Ok(json!({
            "matches": arr,
            "caps": caps,
            "cap_hits": cap_kinds,
            "truncated": truncated,
            "offset": offset,
            "next_offset": next_offset,
            "limit": row_limit,
            "byte_cap": BYTE_CAP,
            "match_count": arr.len(),
            "ranked": ranked,
            "stats": {
                "candidates": stats.candidates,
                "scanned_all": stats.scanned_all,
                "matches": stats.matches,
                "elapsed_us": stats.elapsed_us as u64,
                "truncated": stats.truncated,
            }
        }))
    }
    /// Cap line that names the count of credential-shaped matches the
    /// daemon silently hid. Returns `None` when nothing was hidden so the
    /// caller can `push` the line conditionally. The boundary is strictly
    /// greater than zero: at zero the caller's response is already
    /// complete and naming "0 hidden" would be misleading; at one or more
    /// the user has lost a result and the envelope must say so.
    fn credential_hidden_cap_line(credential_hidden: usize) -> Option<String> {
        if credential_hidden > 0 {
            Some(format!(
                "{credential_hidden} match(es) in credential-shaped files hidden by the \
                 daemon; continue via next_offset for adjacent matches"
            ))
        } else {
            None
        }
    }

    /// Sniper target list: tokenize the task, gather lexical + graph signals,
    /// fuse, tier. Graph failure degrades to lexical-only (envelope says so)
    /// instead of erroring — a scoping request must never die on a broken
    /// graph build.
    fn op_targets(
        &mut self,
        task: &str,
        limit: Option<usize>,
        max_tier: Option<&str>,
        precision: bool,
        regions: bool,
    ) -> Result<Value, String> {
        self.op_targets_mode(
            task,
            limit,
            max_tier,
            precision,
            TargetsMode::Ranked { regions },
        )
    }

    /// Serve deterministic targets facts only from a fresh published snapshot.
    /// With `relevance_only` the facts are the relevance block and its caps.
    /// When `stale_ok` is set, answers from the published graph generation
    /// without walking the working tree (matching a read replica), but for the
    /// one walk per generation of [`Self::verify_stored_graph`].
    fn op_targets_facts(
        &mut self,
        task: &str,
        limit: Option<usize>,
        relevance_only: bool,
        stale_ok: bool,
    ) -> Result<Value, String> {
        if stale_ok && !self.read_only {
            self.verify_stored_graph();
        }
        let limit = limit.unwrap_or(pixel_rank::DEFAULT_LIMIT);
        let publication = Arc::clone(&self.publication);
        let state = publication.read_or_recover();
        let unavailable = |reason| {
            serde_json::to_value(TargetsFactsResult::Unavailable { reason })
                .map_err(|error| error.to_string())
        };
        if !state.healthy {
            return unavailable(TargetsFactsUnavailableReason::PublicationUnhealthy);
        }
        if state.graph_lagging {
            return unavailable(TargetsFactsUnavailableReason::GraphStale);
        }

        let index_status = match self.index.read() {
            Ok(index) => index.status(),
            Err(_) => return unavailable(TargetsFactsUnavailableReason::IndexUnavailable),
        };
        // The HEAD the content covers, not the base shard's commit: a delta
        // and the overlay carry the content past the base, which is rebuilt
        // rarely (#1032). A replica runs no git: it compares with the HEAD
        // the writer published with the generation it reads; a `stale_ok`
        // request on an idle writer uses the cached HEAD for the same reason.
        let head = if self.read_only {
            self.reader_snapshot.as_ref().and_then(|s| s.head.clone())
        } else if stale_ok {
            self.reusable_published_snapshot()
                .and_then(|s| s.head)
                .or_else(|| self.git_state.head(&self.root))
        } else {
            self.git_state.fresh_head(&self.root)
        };
        if index_status.covered_head != head {
            return unavailable(TargetsFactsUnavailableReason::IndexStale);
        }

        let graph_path = self.graph_db_path();
        if !graph_path.is_file() {
            return unavailable(TargetsFactsUnavailableReason::GraphMissing);
        }
        let mut local_graph: Option<LocalReadGraph> = None;
        let graph_signature = if self.read_only || stale_ok {
            // At restart the index can already cover a new HEAD while the
            // graph still describes the previous one. Only the writer's
            // verified signature binds these two sources. A replica already
            // holds a read transaction. Pin the writer's reads as well.
            let Some(expected) = &self.verified_signature else {
                return unavailable(TargetsFactsUnavailableReason::GraphStale);
            };
            let store = if self.read_only {
                self.graph.as_ref()
            } else {
                local_graph = LocalReadGraph::open(&graph_path);
                local_graph.as_ref().map(LocalReadGraph::store)
            };
            match store.and_then(published_signature) {
                Some(signature) if signature == *expected => signature,
                _ => return unavailable(TargetsFactsUnavailableReason::GraphStale),
            }
        } else {
            self.verified_signature = None;
            self.graph = None;
            let graph = match GraphStore::open_read_only(&graph_path) {
                Ok(graph) => graph,
                Err(_) => return unavailable(TargetsFactsUnavailableReason::GraphStale),
            };
            match bridge::tree_delta_cached(&self.root, &graph_path, &mut self.hash_cache) {
                Ok(Some(delta)) if delta.fresh => {
                    self.graph = Some(graph);
                    self.verified_signature = Some(delta.signature.clone());
                    delta.signature
                }
                _ => return unavailable(TargetsFactsUnavailableReason::GraphStale),
            }
        };

        let inputs = TargetsFactsInputs {
            task: task.to_owned(),
            limit,
            index_commit_oid: index_status.commit_oid,
            index_base_files: index_status.base_files,
            index_delta_files: index_status.delta_files,
            index_overlay_files: index_status.overlay_files,
            index_tombstones: index_status.tombstones,
            graph_generation: state.generation,
            graph_signature,
            algorithm_version: TARGETS_FACTS_ALGORITHM_VERSION,
            activity_reranking: false,
            semantic_fallback: false,
        };
        let facts = if relevance_only {
            let index = self.index.read_or_recover();
            let store = local_graph
                .as_ref()
                .map(LocalReadGraph::store)
                .or(self.graph.as_ref());
            relevance::facts_of_relevance_only(&index, store, task)?
        } else {
            self.op_targets_mode(
                task,
                Some(limit),
                None,
                false,
                TargetsMode::Facts {
                    store: local_graph.as_ref().map(LocalReadGraph::store),
                },
            )?
        };
        serde_json::to_value(TargetsFactsResult::Available { inputs, facts })
            .map_err(|error| error.to_string())
    }

    fn op_targets_mode(
        &mut self,
        task: &str,
        limit: Option<usize>,
        max_tier: Option<&str>,
        precision: bool,
        mode: TargetsMode<'_>,
    ) -> Result<Value, String> {
        use pixel_graph::targets as graph_targets;
        use pixel_rank as engine;

        let fact_mode = matches!(mode, TargetsMode::Facts { .. });
        let regions_mode = matches!(mode, TargetsMode::Ranked { regions: true });
        let store_override = match mode {
            TargetsMode::Facts { store } => store,
            TargetsMode::Ranked { .. } => None,
        };
        let started = Instant::now();
        // `PIXEL_TARGETS_PROFILE=1` prints one line per stage to stderr; the
        // m1 bench header names it. Warm-stage numbers here are how a
        // regression gets attributed before it is fixed.
        let profile = std::env::var_os("PIXEL_TARGETS_PROFILE").is_some();
        let mut last = Instant::now();
        let query = engine::tokenize_task(task)?;

        let (graph_available, build_info) = if fact_mode {
            (true, None)
        } else {
            let ensured = self.ensure_graph();
            (ensured.is_ok(), ensured.ok().flatten())
        };

        let all_paths = self.ranked_paths();
        // S6: explicit file paths named in the task, matched against the
        // live tree before any lexical probe runs.
        let path_hits = engine::path_rank(&all_paths, &query.path_tokens);
        if profile {
            eprintln!("TGT setup {}us", last.elapsed().as_micros());
            last = Instant::now();
        }

        // S3: per-keyword content match counts (capped probes keep this
        // ms-scale). Every probe cap that fires is NAMED in the report
        // envelope and forces lower_bound: a truncated probe must never feed
        // an "exhaustive" claim.
        let probe_keywords = probe_keywords(
            &query.keywords,
            engine::expand_keywords(&query.keywords, query.language),
        );
        let probes = probe_content(&self.index.read_or_recover(), &probe_keywords);
        if profile {
            eprintln!("TGT probes {}us", last.elapsed().as_micros());
            last = Instant::now();
        }

        let mut symbol_hits = Vec::new();
        let mut graph_neighbors: Vec<(String, String)> = Vec::new();
        let mut cluster_neighbors: Vec<(String, String)> = Vec::new();
        let mut envelope = None;
        if graph_available {
            let store = store_override.or(self.graph.as_ref()).unwrap();
            let index = self.index.read_or_recover();
            symbol_hits = relevance::symbol_hits_via_index(
                &index,
                store,
                &probe_keywords,
                &query.exact_tokens,
                &all_paths,
            )?;
            drop(index);

            // Graph expansion is seeded from the lexical pre-fuse so every
            // P1/P2 neighbor traces back to a lexical anchor.
            let seed_paths: Vec<String> = engine::lexical_rank(
                &all_paths,
                &probe_keywords,
                query.language,
                &symbol_hits,
                &probes.hits,
            )
            .into_iter()
            .take(MAX_SEED_FILES)
            .collect();
            let seed_set: HashSet<&str> = seed_paths.iter().map(String::as_str).collect();
            let mut seed_symbol_ids: Vec<i64> = Vec::new();
            for hit in &symbol_hits {
                if seed_set.contains(hit.path.as_str()) {
                    for (sym, _) in &hit.symbols {
                        if seed_symbol_ids.len() < MAX_SEED_SYMBOLS {
                            seed_symbol_ids.push(sym.id);
                        }
                    }
                }
            }

            let mut seen: HashSet<String> = HashSet::default();
            for (path, reason) in graph_targets::neighbor_files(store, &seed_symbol_ids)
                .map_err(|e| e.to_string())?
                .into_iter()
                .chain(
                    graph_targets::import_adjacent_files(store, &seed_paths)
                        .map_err(|e| e.to_string())?,
                )
            {
                if seen.insert(path.clone()) {
                    graph_neighbors.push((path, reason));
                }
            }
            cluster_neighbors =
                graph_targets::cluster_co_files(store, &seed_symbol_ids, &probe_keywords)
                    .map_err(|e| e.to_string())?;

            let mut names: Vec<&str> = query.exact_tokens.iter().map(String::as_str).collect();
            for hit in &symbol_hits {
                for (sym, _) in &hit.symbols {
                    names.push(sym.name.as_str());
                }
            }
            envelope =
                Some(graph_targets::envelope_for_names(store, &names).map_err(|e| e.to_string())?);
        }

        // Fact packets also say how widely the task's words occur here; the
        // probes above are reused, only what they did not run is probed.
        if profile {
            eprintln!("TGT graph {}us", last.elapsed().as_micros());
            last = Instant::now();
        }
        let relevance = if fact_mode {
            let graph = if graph_available {
                store_override.or(self.graph.as_ref())
            } else {
                None
            };
            let index = self.index.read_or_recover();
            Some(relevance::relevance_for(
                &index,
                graph,
                &query,
                &all_paths,
                Some(&probes),
            )?)
        } else {
            None
        };
        let probe_caps = probes.caps(&probe_keywords);
        let ContentProbes {
            hits: content_hits,
            lines: evidence,
            ..
        } = probes;

        // The same universe for every channel: a file the candidate set left out (a
        // generated bundle) must not come back through the symbol or content probes.
        let (symbol_hits, content_hits) = {
            let ranked: HashSet<&str> = all_paths.iter().map(String::as_str).collect();
            let symbol_hits: Vec<_> = symbol_hits
                .into_iter()
                .filter(|hit| ranked.contains(hit.path.as_str()))
                .collect();
            let content_hits = content_hits
                .into_iter()
                .map(|(kw, files)| {
                    (
                        kw,
                        files
                            .into_iter()
                            .filter(|(p, _)| ranked.contains(p.as_str()))
                            .collect(),
                    )
                })
                .collect();
            (symbol_hits, content_hits)
        };

        let opts = engine::TargetsOptions {
            limit: limit.unwrap_or(engine::DEFAULT_LIMIT),
            max_tier: max_tier.map(String::from),
            precision_mode: precision,
        };
        let mut report = engine::compute_targets(
            task,
            &query,
            engine::SignalInputs {
                all_paths,
                content_hits,
                symbol_hits,
                path_hits,
                graph_neighbors,
                cluster_neighbors,
                graph_available,
                envelope,
                caps: probe_caps,
            },
            &opts,
        );
        if profile {
            eprintln!("TGT compute {}us", last.elapsed().as_micros());
            last = Instant::now();
        }
        // Phase 1c: rerank within tiers via the Engine-3 reranker (first
        // production call site). v1 = activity-only signals (the session and
        // error-sink channels are not wired here). The per-path test penalty
        // demotes test files only when the task does NOT mention tests/specs
        // (a test file is a worse target for a non-test task).
        let mut fan_in_gap = None;
        if !fact_mode {
            let target_paths: Vec<String> = report.targets.iter().map(|t| t.path.clone()).collect();
            let signals = self.engine_signals(&target_paths);
            fan_in_gap.clone_from(&signals.fan_in_unavailable);
            // Per-path test penalty: demote a test file only when the task does
            // NOT mention tests/specs (a test file is a *worse* target for a
            // non-test task, but a *better* one for a test task).
            let mentions_tests = task_mentions_tests(task);
            let penalty = |path: &str| -> f64 { test_penalty(path, mentions_tests) };
            let weights =
                engine::rerank::RerankWeights::from(&engine::signals::SignalOptions::default());
            report.targets =
                engine::rerank::rerank_targets(report.targets, &signals, &weights, penalty);
            let has_p0_p1 = report
                .targets
                .iter()
                .any(|t| matches!(t.tier.as_str(), "P0" | "P1"));
            if semantic_fallback_wanted(has_p0_p1, max_tier) {
                let eff_limit = limit.unwrap_or(engine::DEFAULT_LIMIT);
                let fallback = self.semantic_fallback(task, eff_limit);
                apply_semantic_leads(&mut report, &fallback, eff_limit);
            }
        }
        let mut out = serde_json::to_value(&report).map_err(|e| e.to_string())?;
        if let Some(gap) = fan_in_gap {
            // Named as a cap so the envelope's epistemics and warnings carry
            // it: the ranking ran without fan-in.
            let cap = format!("fan-in signal unavailable: {gap}");
            match out.get_mut("caps").and_then(Value::as_array_mut) {
                Some(caps) => caps.push(json!(cap)),
                None => out["caps"] = json!([cap]),
            }
        }
        if profile {
            eprintln!("TGT signals+serialize {}us", last.elapsed().as_micros());
            last = Instant::now();
        }
        // Phase 3 item 1: attach per-file content evidence to each target so
        // the caller can trust a content match without re-searching (S2).
        //
        // Capped to P0 targets, 2 lines total per target (not per keyword):
        // measured 2026-08-30 on a 6-keyword, 20-target `targets` response,
        // uncapped evidence was 7.6KB of a 18.3KB response (42%) — ~1900
        // extra tokens injected into the conversation on every scoping call,
        // most of it justifying P1/P2 files the rule text already calls
        // "peripheral and droppable". P0 is the only tier the doctrine
        // mandates checking before the first edit, so it's the only tier
        // worth spending the token budget to pre-justify.
        if let Some(targets) = out.get_mut("targets").and_then(Value::as_array_mut) {
            for t in targets {
                let is_p0 = t.get("tier").and_then(Value::as_str) == Some("P0");
                if !is_p0 {
                    continue;
                }
                if let Some(path) = t.get("path").and_then(Value::as_str)
                    && let Some(ev) = evidence.get(path)
                {
                    t["evidence"] = json!(ev);
                }
            }
        }
        // P2·2: merge durable human notes per target file — a human who
        // corrected the map sees the correction land in the closed list.
        // Notes are human-authored and rare, so no tier gate here (unlike
        // evidence): a note on a P2 file is still worth its few tokens.
        if let Some(store) = store_override.or(self.graph.as_ref())
            && let Some(targets) = out.get_mut("targets").and_then(Value::as_array_mut)
        {
            for t in targets.iter_mut() {
                let Some(path) = t.get("path").and_then(Value::as_str) else {
                    continue;
                };
                if let Ok(notes) = store.annotations_for_file(path)
                    && !notes.is_empty()
                {
                    t["notes"] = json!(
                        notes
                            .iter()
                            .map(|a| json!({"target": a.target, "note": a.note}))
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
        if let Some(stats) = out.get_mut("stats") {
            if !fact_mode {
                stats["elapsed_ms"] = json!(started.elapsed().as_millis() as u64);
            }
            stats["commit_oid"] = json!(self.index.read_or_recover().status().commit_oid);
        }
        // The regular targets command owns an enforcement manifest and keeps
        // its legacy closed-list explanation. Fact packets never enforce a
        // read/edit boundary, so do not carry that imperative prose forward.
        if fact_mode && let Some(object) = out.as_object_mut() {
            object.remove("closed_world");
        }
        if let Some(relevance) = &relevance {
            relevance::attach(&mut out, relevance)?;
        }
        // Issue #814: the symbol-level regions manifest. The daemon gathers
        // the P0 symbols and the call/import edges between them; the analysis
        // is pure (pixel_rank::regions). The manifest is evidence for a
        // harness, never an action recommendation.
        if regions_mode && !fact_mode {
            match self.regions_manifest(&report) {
                Ok(regions) => {
                    out["regions"] = regions;
                }
                Err(e) => {
                    out["regions"] = json!({ "error": e });
                }
            }
        }
        merge_build_info(&mut out, build_info);
        if profile {
            eprintln!("TGT tail {}us", last.elapsed().as_micros());
        }
        Ok(out)
    }

    /// Issue #814: gather the P0 symbols and the call/import edges between
    /// them from the graph store, then run the pure regions analysis. With
    /// no graph the analysis takes its conservative floor (every pair of
    /// regions conflicts).
    fn regions_manifest(&self, report: &pixel_rank::TargetsReport) -> Result<Value, String> {
        use pixel_graph::store::EdgeKind;
        use pixel_rank::regions::{CallEdge, ImportEdge, RegionInput, RegionsInputs};

        let unresolved_same_name = report
            .envelope
            .get("unresolved_same_name")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let caps: Vec<String> = report
            .envelope
            .get("caps")
            .and_then(Value::as_array)
            .map_or_default(|arr| {
                arr.iter()
                    .filter_map(|c| c.as_str().map(str::to_string))
                    .collect()
            });

        let Some(store) = self.graph.as_ref() else {
            let inputs = RegionsInputs {
                graph_available: false,
                unresolved_same_name,
                caps,
                ..Default::default()
            };
            let rep = pixel_rank::regions::compute_regions(inputs);
            return serde_json::to_value(rep).map_err(|e| e.to_string());
        };

        // P0 symbols with full line ranges (the report carries start_line
        // only; the region territory needs both ends).
        let mut syms: Vec<SymbolRow> = Vec::new();
        for target in report.targets.iter().filter(|t| t.tier == "P0") {
            for sym in &target.symbols {
                let Some(uid) = sym.get("uid").and_then(Value::as_str) else {
                    continue;
                };
                if let Ok(Some(row)) = store.symbol_by_uid(uid) {
                    syms.push(row);
                }
            }
        }
        let regions: Vec<RegionInput> = syms
            .iter()
            .map(|r| RegionInput {
                uid: r.uid.clone(),
                name: r.name.clone(),
                kind: r.kind.as_str().to_string(),
                file: store
                    .file_by_id(r.file_id)
                    .ok()
                    .flatten()
                    .map_or_default(|f| f.path),
                start_line: r.start_line,
                end_line: r.end_line,
            })
            .collect();

        // Call edges between region symbols: outgoing edges only, so each
        // edge is collected exactly once.
        let id_to_uid: HashMap<i64, &str> = syms.iter().map(|s| (s.id, s.uid.as_str())).collect();
        let mut call_edges: Vec<CallEdge> = Vec::new();
        for s in &syms {
            let outgoing = store
                .edges_from(s.id, Some(EdgeKind::Calls))
                .map_err(|e| e.to_string())?;
            for edge in outgoing {
                if let Some(callee) = id_to_uid.get(&edge.dst_id) {
                    call_edges.push(CallEdge {
                        caller: s.uid.clone(),
                        callee: callee.to_string(),
                    });
                }
            }
        }

        // Import edges: region-to-region (both directions) and
        // region-to-external (imports_from only, so shared-file detection
        // finds files imported by multiple region files even when the
        // imported file is not itself P0).
        let mut file_rows: Vec<(i64, String)> = Vec::new();
        for target in report.targets.iter().filter(|t| t.tier == "P0") {
            if let Ok(Some(f)) = store.file_by_path(&target.path) {
                file_rows.push((f.id, target.path.clone()));
            }
        }
        let file_id_set: HashSet<i64> = file_rows.iter().map(|(id, _)| *id).collect();
        let file_id_to_path: HashMap<i64, &str> =
            file_rows.iter().map(|(id, p)| (*id, p.as_str())).collect();
        let mut import_edges: Vec<ImportEdge> = Vec::new();
        // Track non-P0 files imported by multiple region files for the
        // epistemics cap. Keys are owned Strings since the file row is
        // dropped at the end of each loop iteration.
        let mut non_p0_importers: BTreeMap<String, usize> = BTreeMap::new();
        for (file_id, path) in &file_rows {
            for imp in store.imports_from(*file_id).map_err(|e| e.to_string())? {
                if let Some(resolved) = imp.resolved_file_id {
                    if file_id_set.contains(&resolved) {
                        // Region-to-region: both files are P0.
                        import_edges.push(ImportEdge {
                            importer: path.clone(),
                            imported: file_id_to_path[&resolved].to_string(),
                        });
                    } else {
                        // Region-to-external: the imported file is not P0,
                        // but a second region file importing it makes it
                        // shared. Resolve its path for the witness.
                        if let Ok(Some(f)) = store.file_by_id(resolved) {
                            import_edges.push(ImportEdge {
                                importer: path.clone(),
                                imported: f.path.clone(),
                            });
                            *non_p0_importers.entry(f.path.clone()).or_default() += 1;
                        }
                    }
                }
            }
            for imp in store.imports_to_file(*file_id).map_err(|e| e.to_string())? {
                if file_id_set.contains(&imp.file_id) {
                    import_edges.push(ImportEdge {
                        importer: file_id_to_path[&imp.file_id].to_string(),
                        imported: path.clone(),
                    });
                }
            }
        }
        let external_shared_file_count = non_p0_importers
            .values()
            .filter(|&&count| count >= 2)
            .count() as u64;

        let inputs = RegionsInputs {
            regions,
            call_edges,
            import_edges,
            graph_available: true,
            unresolved_same_name,
            caps,
            external_shared_file_count,
        };
        let rep = pixel_rank::regions::compute_regions(inputs);
        serde_json::to_value(rep).map_err(|e| e.to_string())
    }

    fn op_symbol(&mut self, name: &str) -> Result<Value, String> {
        let built = self.ensure_graph()?;
        let store = self.graph.as_ref().unwrap();
        let mut files = ResponseFiles::new(store);
        let syms = store
            .symbols_named(name, None, 50)
            .map_err(|e| e.to_string())?;
        // A qualified name (`ActionLog::finish`) matched on its leaf: the
        // unresolved call sites that bound the answer are counted under it.
        let called = syms.first().map_or(name, |s| s.name.as_str());
        let envelope = store.envelope_for_name(called).map_err(|e| e.to_string())?;
        let mut out = json!({
            "symbols": syms.iter().map(|s| files.symbol(s)).collect::<Result<Vec<_>, _>>()?,
            "envelope": envelope,
        });
        merge_build_info(&mut out, built);
        Ok(out)
    }

    /// `pixel list-signatures <file>` — all signatures in a file at ~10% of Read cost.
    /// The user-supplied path is converted to repo-relative before lookup.
    fn op_skeleton(&mut self, file: &str) -> Result<Value, String> {
        let built = self.ensure_graph()?;
        let store = self.graph.as_ref().unwrap();
        // Normalize the user path to repo-relative (strip root, forward slashes).
        let rel = normalize_file_arg(&self.root, file);
        let file_row = store
            .file_by_path(&rel)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no indexed file matching '{file}' (looked for '{rel}')"))?;
        let syms = store
            .symbols_in_file(file_row.id)
            .map_err(|e| e.to_string())?;
        let mut out = json!({
            "file": file_row.path,
            "lang": file_row.lang,
            "symbols": syms.iter().map(|s| symbol_json(s, &file_row.path)).collect::<Vec<_>>(),
        });
        merge_build_info(&mut out, built);
        Ok(out)
    }

    fn op_context(&mut self, uid: &str, budget_tokens: Option<usize>) -> Result<Value, String> {
        let built = self.ensure_graph()?;
        let store = self.graph.as_ref().unwrap();
        let mut files = ResponseFiles::new(store);
        let budget = budget_tokens.unwrap_or(2000);
        let value_tokens =
            |value: &Value| estimate_tokens(&serde_json::to_string(value).unwrap_or_default());
        // Same `uid_or_name` protocol as `impact`: an agent that passes the
        // name it just read (`pack-context renderStories`) gets the symbol,
        // not an error teaching the uid format.
        let sym = match resolve_symbol(store, uid)? {
            Resolved::One(s) => s,
            // The whole-response budget covers the ambiguous answer too: the
            // candidate list would otherwise return up to 50 full signatures
            // even under a budget too small to hold them.
            Resolved::Many(v) => {
                let response = candidates_value(store, &v)?;
                budget_fit_error(value_tokens(&response), budget, v.len())?;
                return Ok(response);
            }
        };
        let envelope = store
            .envelope_for_name(&sym.name)
            .map_err(|e| e.to_string())?;
        let sym_json = files.symbol(&sym)?;

        // `budget_basis` declares the approximation behind the token cap:
        // `estimate_tokens` is a bytes/4 heuristic, not a real tokenizer, so
        // the fit is approximate and the response says so instead of
        // presenting the heuristic as an exact token count.
        let minimum_response = json!({
            "budget_tokens": budget,
            "budget_basis": pixel_context::BUDGET_BASIS,
            "rendered_tokens": 0,
            "budgeted": true,
            "truncated": false,
            "text": "",
        });
        let minimum = value_tokens(&minimum_response);
        if budget < minimum {
            return Err(format!(
                "context budget {budget} is below the minimum response size of {minimum} tokens"
            ));
        }

        // Verify only files whose source will be returned, once per request.
        // Reuse these exact bytes for excerpts; never pair fresh file contents
        // with stale graph spans or stored Crux. No repository freshness sweep.
        let mut sources = HashMap::default();
        let stale_response = |mut response: Value| -> Result<Value, String> {
            response["truncated"] = json!(true);
            response["caps"] = json!([
                "context truncated: source differs from graph snapshot or is unavailable; stale excerpts and Crux omitted"
            ]);
            if value_tokens(&response) > budget {
                return Err("context source is stale or unavailable; budget cannot fit the freshness warning".to_owned());
            }
            Ok(response)
        };
        let Some(file) = files.row(sym.file_id)? else {
            return stale_response(minimum_response);
        };
        let Some(source) = validated_context_source(&self.root, file, &mut sources) else {
            return stale_response(minimum_response);
        };

        let mut incoming = store.edges_to(sym.id, None).map_err(|e| e.to_string())?;
        let mut outgoing = store.edges_from(sym.id, None).map_err(|e| e.to_string())?;
        let edge_order = |a: &EdgeRow, b: &EdgeRow| {
            a.kind
                .as_str()
                .cmp(b.kind.as_str())
                .then(a.tier.as_str().cmp(b.tier.as_str()))
                .then(a.site_line.cmp(&b.site_line))
                .then(a.src_id.cmp(&b.src_id))
                .then(a.dst_id.cmp(&b.dst_id))
        };
        incoming.sort_by(edge_order);
        outgoing.sort_by(edge_order);
        incoming.dedup_by(|a, b| same_context_edge(a, b));
        outgoing.dedup_by(|a, b| same_context_edge(a, b));

        // Bound source retained before rendering. The target gets priority;
        // neighbors share only the remaining aggregate allowance.
        let mut source_remaining = budget.saturating_mul(4).min(MAX_CONTEXT_SOURCE_BYTES);
        let mut items = Vec::new();
        let target_cap = source_remaining.min(MAX_TARGET_SNIPPET_BYTES);
        let target = context_item(
            source,
            &sym,
            &file.path,
            target_cap,
            &store
                .symbol_crux_by_id(sym.id)
                .map_err(|e| e.to_string())?
                .iter()
                .map(|c| (c.line, c.text.clone()))
                .collect::<Vec<_>>(),
        );
        source_remaining = source_remaining.saturating_sub(target.snippet.len());
        items.push(target);
        let mut seen_context = rustc_hash::FxHashSet::from_iter([sym.id]);
        let neighbors = incoming
            .iter()
            .map(|edge| edge.src_id)
            .chain(outgoing.iter().map(|edge| edge.dst_id));
        let mut source_elided_items = 0usize;
        for symbol_id in neighbors {
            if !seen_context.insert(symbol_id) {
                continue;
            }
            // Past the source allowance a neighbour still gets its name and
            // signature (an empty, cut snippet); only the item cap drops one.
            if items.len() >= MAX_CONTEXT_ITEMS {
                source_elided_items += 1;
                continue;
            }
            if let Some(other) = store.symbol_by_id(symbol_id).map_err(|e| e.to_string())? {
                let Some(file) = files.row(other.file_id)? else {
                    return stale_response(minimum_response);
                };
                let Some(source) = validated_context_source(&self.root, file, &mut sources) else {
                    return stale_response(minimum_response);
                };
                let cap = source_remaining.min(MAX_NEIGHBOR_SNIPPET_BYTES);
                let item = context_item(
                    source,
                    &other,
                    &file.path,
                    cap,
                    &store
                        .symbol_crux_by_id(symbol_id)
                        .map_err(|e| e.to_string())?
                        .iter()
                        .map(|c| (c.line, c.text.clone()))
                        .collect::<Vec<_>>(),
                );
                source_remaining = source_remaining.saturating_sub(item.snippet.len());
                items.push(item);
            }
        }

        let incoming_total = incoming.len();
        let outgoing_total = outgoing.len();
        let incoming_compact = compact_edges(&incoming, &mut files, false, EDGE_LIMIT)?;
        let outgoing_compact = compact_edges(&outgoing, &mut files, true, EDGE_LIMIT)?;
        let mut response = minimum_response;
        response["truncated"] = json!(
            incoming_total > EDGE_LIMIT || outgoing_total > EDGE_LIMIT || source_elided_items > 0
        );
        for (key, value) in [
            ("symbol", sym_json),
            (
                "envelope",
                serde_json::to_value(envelope).unwrap_or(Value::Null),
            ),
            ("incoming", incoming_compact),
            ("outgoing", outgoing_compact),
            ("incoming_total", json!(incoming_total)),
            ("outgoing_total", json!(outgoing_total)),
            ("context_items_total", json!(seen_context.len())),
            ("context_items_loaded", json!(items.len())),
        ] {
            let mut candidate = response.clone();
            candidate[key] = value;
            if value_tokens(&candidate) <= budget {
                response = candidate;
            } else {
                response["truncated"] = json!(true);
            }
        }
        if let Some(build_info) = built {
            let mut candidate = response.clone();
            candidate["graph_build"] = build_info;
            if value_tokens(&candidate) <= budget {
                response = candidate;
            } else {
                response["truncated"] = json!(true);
            }
        }

        // Reserve the two fields the rendering fills in at their widest, so
        // the text never has to be clipped afterwards to make room for them.
        let mut reserved = Vec::new();
        for (key, value) in [
            ("context_layer", json!(WIDEST_CONTEXT_LAYER)),
            (
                "elided_items",
                json!(source_elided_items.saturating_add(items.len())),
            ),
        ] {
            let mut candidate = response.clone();
            candidate[key] = value;
            if value_tokens(&candidate) <= budget {
                response = candidate;
                reserved.push(key);
            } else {
                response["truncated"] = json!(true);
            }
        }
        // The text is fitted to what is left, then refitted by the excess
        // its JSON escaping adds, so items are dropped whole (and named)
        // rather than the text clipped mid-line by the safety loop below.
        let mut text_budget = budget.saturating_sub(value_tokens(&response));
        let mut rendered = bridge::render_context(&items, text_budget);
        for _ in 0..CONTEXT_REFIT_ATTEMPTS {
            let mut probe = response.clone();
            probe["text"] = json!(rendered.text);
            probe["rendered_tokens"] = json!(estimate_tokens(&rendered.text));
            let excess = value_tokens(&probe).saturating_sub(budget);
            if excess == 0 {
                break;
            }
            // Shrink from what the text used, not from the budget it had:
            // slack left by the last fit would otherwise absorb the cut.
            text_budget = estimate_tokens(&rendered.text)
                .min(text_budget)
                .saturating_sub(excess);
            rendered = bridge::render_context(&items, text_budget);
        }
        if reserved.contains(&"context_layer") {
            response["context_layer"] = json!(rendered.layer);
        }
        if reserved.contains(&"elided_items") {
            response["elided_items"] = json!(source_elided_items.saturating_add(rendered.omitted));
        }
        if rendered.is_partial() {
            response["truncated"] = json!(true);
        }
        let mut text = rendered.text;
        loop {
            response["text"] = json!(text);
            response["rendered_tokens"] = json!(estimate_tokens(
                response["text"].as_str().unwrap_or_default()
            ));
            if value_tokens(&response) <= budget {
                break;
            }
            let chars = response["text"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .count();
            if chars == 0 {
                break;
            }
            response["truncated"] = json!(true);
            text = text.chars().take(chars.saturating_sub(1)).collect();
        }
        Ok(response)
    }

    fn op_impact(
        &mut self,
        uid_or_name: &str,
        direction: &str,
        depth: Option<u32>,
    ) -> Result<Value, String> {
        let built = self.ensure_graph()?;
        let store = self.graph.as_ref().unwrap();
        let sym = match resolve_symbol(store, uid_or_name)? {
            Resolved::One(s) => s,
            Resolved::Many(v) => return candidates_value(store, &v),
        };
        let mut out = bridge::impact(
            store,
            &sym.uid,
            direction,
            depth.unwrap_or(IMPACT_DEFAULT_DEPTH),
        )?;
        merge_build_info(&mut out, built);
        Ok(out)
    }

    fn op_uses(
        &mut self,
        uid_or_name: &str,
        role: &str,
        offset: Option<usize>,
    ) -> Result<Value, String> {
        let built = self.ensure_graph()?;
        let store = self.graph.as_ref().unwrap();
        let sym = match resolve_symbol(store, uid_or_name)? {
            Resolved::One(s) => s,
            Resolved::Many(v) => return candidates_value(store, &v),
        };
        let mut files = ResponseFiles::new(store);
        let (edges, other_is_src) = match role {
            "callees" => (store.edges_from(sym.id, Some(EdgeKind::Calls)), false),
            _ => (store.edges_to(sym.id, Some(EdgeKind::Calls)), true),
        };
        let mut edges: Vec<_> = edges
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|edge| (edge, None))
            .collect();
        if role == pixel_proto::op::CALLERS_WITH_VIA {
            let mut forwarded =
                pixel_graph::mvp_adapter::ruby_via::via_super(&self.root, store, &sym)
                    .map_err(|e| e.to_string())?;
            forwarded.extend(
                pixel_graph::mvp_adapter::ruby_via::via_view_context(&self.root, store, &sym)
                    .map_err(|e| e.to_string())?,
            );
            forwarded.extend(
                pixel_graph::mvp_adapter::rust_via::indirect_callers(&self.root, store, &sym)
                    .map_err(|e| e.to_string())?,
            );
            edges.extend(forwarded.into_iter().map(|(edge, via)| (edge, Some(via))));
        }
        edges.sort_by(|(a, _), (b, _)| {
            a.site_line
                .cmp(&b.site_line)
                .then(a.src_id.cmp(&b.src_id))
                .then(a.dst_id.cmp(&b.dst_id))
                .then(a.tier.as_str().cmp(b.tier.as_str()))
        });
        let total_edges = edges.len();
        let offset = offset.unwrap_or(0).min(total_edges);
        let mut arr = Vec::with_capacity(total_edges.min(EDGE_LIMIT));
        for (e, via) in edges.iter().skip(offset).take(EDGE_LIMIT) {
            let other_id = if other_is_src { e.src_id } else { e.dst_id };
            let other = store.symbol_by_id(other_id).map_err(|e| e.to_string())?;
            let mut item = json!({
                "symbol": other.as_ref().map(|s| files.symbol(s)).transpose()?,
                "tier": e.tier.as_str(),
                "site_line": e.site_line,
            });
            if let Some(wrapper) = via {
                item["via"] = json!(wrapper);
                item["tier"] = json!(pixel_graph::Tier::Probable);
            }
            arr.push(item);
        }
        let mut envelope = json!(
            store
                .envelope_for_name(&sym.name)
                .map_err(|e| e.to_string())?
        );
        if role == "callees" {
            // Name-based uncertainty describes incoming calls. Outgoing queries
            // must also account for unresolved calls enclosed by this symbol.
            // Only calls: an unresolved callback argument is a reference the
            // symbol passes on, not a callee it invokes.
            let unresolved: u64 = store
                .unresolved_outgoing(sym.id)
                .map_err(|e| e.to_string())?;
            envelope["unresolved_outgoing"] = json!(unresolved);
            if unresolved > 0 {
                envelope["lower_bound"] = json!(true);
                envelope["caps"] = json!([format!(
                    "graph lower bound: {unresolved} unresolved outgoing call site(s) — \
                     callees beyond this answer may exist"
                )]);
            }
        }
        let returned_edges = arr.len();
        let has_more = page_has_more(offset, returned_edges, total_edges);
        let mut out = json!({
            "symbol": files.symbol(&sym)?,
            "role": if role == "callees" { "callees" } else { "callers" },
            "edges": arr,
            "total_edges": total_edges,
            "returned_edges": returned_edges,
            "edge_limit": EDGE_LIMIT,
            "offset": offset,
            "next_offset": has_more.then_some(offset.saturating_add(returned_edges)),
            "truncated": has_more,
            "envelope": envelope,
        });
        if role != "callees" {
            note_unindexed_callers(&mut out, &sym.uid);
        }
        merge_build_info(&mut out, built);
        Ok(out)
    }

    fn op_trace(&mut self, from: &str, to: &str) -> Result<Value, String> {
        let built = self.ensure_graph()?;
        let store = self.graph.as_ref().unwrap();
        let from_sym = match resolve_symbol(store, from)? {
            Resolved::One(s) => s,
            Resolved::Many(v) => return candidates_value(store, &v),
        };
        let to_sym = match resolve_symbol(store, to)? {
            Resolved::One(s) => s,
            Resolved::Many(v) => return candidates_value(store, &v),
        };
        let mut out = bridge::trace(store, &from_sym.uid, &to_sym.uid)?;
        merge_build_info(&mut out, built);
        Ok(out)
    }

    fn op_processes(&mut self, offset: Option<usize>) -> Result<Value, String> {
        let built = self.ensure_graph()?;
        let store = self.graph.as_mut().unwrap();
        let mut out = bridge::processes(store, offset.unwrap_or(0))?;
        merge_build_info(&mut out, built);
        Ok(out)
    }

    /// `pixel plan`: the findings of the requested plan queries over the
    /// daemon's graph, brought up to date first like every graph op.
    fn op_plan(
        &mut self,
        prompt: Option<&str>,
        query: Option<&str>,
        tag: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value, String> {
        let queries = pixel_graph::plan::plan_queries(prompt, query, tag, limit)?;
        let built = self.ensure_graph()?;
        let runner = pixel_git::GitRunner::new(&self.root);
        let store = self.graph.as_ref().unwrap();
        let findings = pixel_graph::plan::run_plan_queries(store, &self.root, &runner, &queries)
            .map_err(|e| format!("plan: {e}"))?;
        // Verification preconditions ride along: the client turns them into
        // blocking gate items (auth session, env keys, real data) ahead of the
        // findings. Always computed — the CLI decides whether to render them.
        let mut files: Vec<String> = findings.iter().map(|f| f.file.clone()).collect();
        files.sort();
        files.dedup();
        let prereqs = pixel_graph::plan::detect_prereqs(store, &self.root, &files)
            .map_err(|e| format!("plan: {e}"))?;
        let names: Vec<&str> = queries
            .iter()
            .map(pixel_graph::plan::PlanQuery::name)
            .collect();
        let mut out = json!({ "queries": names, "findings": findings, "prereqs": prereqs });
        merge_build_info(&mut out, built);
        Ok(out)
    }

    /// `evaluate`: does a path exist from `from` to `to`, and what proves it.
    ///
    /// The answer is attributed to a graph generation, so the op does more
    /// than run the traversal: it refuses to answer from a graph it cannot
    /// name (no database, drift past the incremental threshold, a withheld
    /// signature), and it brackets the traversal with a whole-tree check so
    /// a negative cannot come from a tree that had already grown the edge.
    #[cfg(test)]
    fn op_evaluate(&mut self, req: EvaluateRequest) -> Result<Value, String> {
        self.op_evaluate_with_staleness(req, false, &mut || {})
    }

    /// [`Self::op_evaluate`] with a seam for tests: `probe` runs after the
    /// before-check and before the after-check, which is exactly the window
    /// a concurrent edit has to slip through.
    #[cfg(test)]
    fn op_evaluate_probed(
        &mut self,
        req: EvaluateRequest,
        probe: &mut dyn FnMut(),
    ) -> Result<Value, String> {
        self.op_evaluate_with_staleness(req, false, probe)
    }

    fn op_evaluate_with_staleness(
        &mut self,
        req: EvaluateRequest,
        stale_ok: bool,
        probe: &mut dyn FnMut(),
    ) -> Result<Value, String> {
        let mut args = req.parse()?;
        // A replica's transaction — or a `stale_ok` read on an idle writer —
        // names the published graph, not today's working tree. Never run the
        // whole-tree freshness walk on either route.
        if self.read_only || stale_ok {
            args.at_snapshot = true;
        }
        let epistemics =
            |caps: Vec<String>| derive_epistemics("evaluate", &json!({ "caps": caps })).0;

        // Nothing to attribute an answer to: report it, never build one.
        // A rebuild is a decision the caller makes with a command of its own.
        let local_graph = match self.evaluate_gate(stale_ok)? {
            Ok(local) => local,
            Err(reason) => {
                let halted = evaluate::halted(reason, None, &args, false, epistemics(Vec::new()));
                return serde_json::to_value(wire::Output::Evaluation(Box::new(halted)))
                    .map_err(|e| e.to_string());
            }
        };

        let db = self.graph_db_path();
        if local_graph.is_none() && self.graph.is_none() {
            self.graph = Some(GraphStore::open(&db).map_err(|e| e.to_string())?);
        }
        let root = self.root.clone();
        let store = local_graph
            .as_ref()
            .map(LocalReadGraph::store)
            .or(self.graph.as_ref())
            .expect("opened above");

        // Identity and rows come from one handle, so they are one
        // generation: the incremental writers commit rows and signature in
        // a single transaction, so no interleaving can show one without the
        // other.
        let identity = match evaluate::identity(store) {
            Ok(identity) => identity,
            // A store that could not be read is a technical failure, not an
            // absence: it leaves as `Err` and exits 3 rather than being
            // published as a reason the caller would read as an answer.
            Err(evaluate::Failure::Store(error)) => return Err(format!("evaluate: {error}")),
            Err(evaluate::Failure::Halt(evaluate::Halt(reason))) => {
                let halted = evaluate::halted(reason, None, &args, false, epistemics(Vec::new()));
                return serde_json::to_value(wire::Output::Evaluation(Box::new(halted)))
                    .map_err(|e| e.to_string());
            }
        };

        let resolved =
            evaluate::resolve_argument(store, "--from", &args.from, args.scope.as_deref())
                .and_then(|from| {
                    evaluate::resolve_argument(store, "--to", &args.to, args.scope.as_deref())
                        .map(|to| (from, to))
                });
        let (from, to) = match resolved {
            Ok(pair) => pair,
            Err(evaluate::Failure::Store(error)) => return Err(format!("evaluate: {error}")),
            Err(evaluate::Failure::Halt(evaluate::Halt(reason))) => {
                let halted =
                    evaluate::halted(reason, Some(&identity), &args, true, epistemics(Vec::new()));
                return serde_json::to_value(wire::Output::Evaluation(Box::new(halted)))
                    .map_err(|e| e.to_string());
            }
        };

        probe();

        let (traversal, tiers) = evaluate::request_shape(&args);
        let mut clock = pixel_graph::predicate::WallClock::start();
        let evaluation = pixel_graph::predicate::evaluate(
            store,
            pixel_graph::predicate::Request {
                sources: &[from.id],
                targets: &[to.id],
                traversal,
                tiers,
                budget: pixel_graph::predicate::Budget {
                    max_depth: args.max_depth,
                    time_budget: std::time::Duration::from_millis(args.time_budget_ms),
                },
            },
            &mut clock,
        )
        .map_err(|e| format!("evaluate: {e}"))?;

        // The after-check. Skipped only under `--at-snapshot`, where the
        // envelope says so and the answer is explicitly about the stored
        // snapshot rather than the tree on disk.
        if !args.at_snapshot && !evaluate::tree_matches(&root, &identity.signature) {
            let halted = evaluate::halted(
                wire::Reason::SnapshotChanged,
                Some(&identity),
                &args,
                false,
                epistemics(Vec::new()),
            );
            return serde_json::to_value(wire::Output::Evaluation(Box::new(halted)))
                .map_err(|e| e.to_string());
        }

        let caps = evaluate_caps(&evaluation);
        // The cap the loaded graph was built under, not the one this
        // process happens to have in its environment: a daemon restarted
        // with a different `PIXEL_GRAPH_MAX_FILES` must not describe an
        // older graph with a ceiling that never applied to it.
        let built_cap = pixel_graph::build::stored_graph_file_cap(store)
            .map_err(|error| format!("evaluate: {error}"))?;
        let file_cap_hit = graph_file_cap_hit_for(Some(store), built_cap);
        let envelope = evaluate::envelope(
            store,
            &evaluation,
            &identity,
            &args,
            epistemics(caps),
            file_cap_hit,
        );
        serde_json::to_value(wire::Output::Evaluation(Box::new(envelope)))
            .map_err(|e| e.to_string())
    }

    /// Enumerate recursion cycles in the call graph, bounded by the four
    /// budgets. The answer carries explicit coverage so an incomplete graph
    /// is never read as proof of safety.
    fn op_cycles(&mut self, req: CyclesRequest) -> Result<Value, String> {
        let args = req.parse()?;

        // Nothing to attribute an answer to: report it, never build one.
        if let Err(reason) = self.evaluate_gate(false)? {
            let reason_str = match reason {
                wire::Reason::GraphUnavailable => "graph_unavailable",
                wire::Reason::GraphStale => "graph_stale",
                _ => "graph_unavailable",
            };
            let result = json!({
                "op": "cycles",
                "components": [],
                "coverage": {
                    "enumeration_exhausted": false,
                    "stopped_by": null,
                    "reason": reason_str,
                },
            });
            return serde_json::to_value(result).map_err(|e| e.to_string());
        }

        let db = self.graph_db_path();
        if self.graph.is_none() {
            self.graph = Some(GraphStore::open(&db).map_err(|e| e.to_string())?);
        }
        let store = self.graph.as_ref().expect("opened above");

        let enumeration = cycles::run(store, &args)?;

        let caps = cycles_caps(&enumeration);
        let result = json!({
            "op": "cycles",
            "components": enumeration.components,
            "coverage": enumeration.coverage,
            "caps": caps,
        });
        serde_json::to_value(result).map_err(|e| e.to_string())
    }

    /// Bring the graph to a generation an answer can name, or say why not.
    ///
    /// Drift under the incremental threshold is applied, as every graph op
    /// does. Above it, and for a graph with no usable signature, the answer
    /// is `graph_stale`: a full rebuild can take minutes and is never a side
    /// effect of a question.
    fn evaluate_gate(
        &mut self,
        stale_ok: bool,
    ) -> Result<Result<Option<LocalReadGraph>, wire::Reason>, String> {
        if self.read_only {
            return Ok(
                if self.graph.as_ref().and_then(published_signature).is_some() {
                    Ok(None)
                } else {
                    Err(wire::Reason::GraphStale)
                },
            );
        }
        let db = self.graph_db_path();
        if !db.exists() {
            return Ok(Err(wire::Reason::GraphUnavailable));
        }
        if stale_ok {
            if let Some(store) = self.graph.as_ref() {
                if published_signature(store).is_some() {
                    return Ok(Ok(None));
                }
                self.graph = None;
                return Ok(Err(wire::Reason::GraphStale));
            }
            let Some(local) = LocalReadGraph::open(&db) else {
                return Ok(Err(wire::Reason::GraphStale));
            };
            return Ok(if published_signature(local.store()).is_some() {
                Ok(Some(local))
            } else {
                Err(wire::Reason::GraphStale)
            });
        }
        let delta = match bridge::tree_delta_cached(&self.root, &db, &mut self.hash_cache) {
            Ok(delta) => delta,
            Err(error) => return Err(format!("evaluate: {error}")),
        };
        self.verified_signature = delta
            .as_ref()
            .filter(|d| d.fresh)
            .map(|d| d.signature.clone());
        match gate_action(delta.as_ref(), incremental_max_pct()) {
            GateAction::Ready => Ok(Ok(None)),
            GateAction::Incremental => {
                // `Incremental` is only ever returned for a `Some` delta.
                if let Some(delta) = delta {
                    self.incremental_update_info(&delta)?;
                }
                Ok(Ok(None))
            }
            GateAction::Stale => Ok(Err(wire::Reason::GraphStale)),
        }
    }

    /// Whether the graph holds at least as many files as the build cap
    /// admits, which is when the walk stopped at the cap rather than at the
    /// end of the tree. Conservative: it can only over-report, and an
    /// over-report widens the stated limits of an absence rather than
    /// narrowing them.
    ///
    /// `cap` is passed in rather than read from the environment here so a
    /// test can reach all three cases — no cap, under it, at or over it —
    /// without setting `PIXEL_GRAPH_MAX_FILES`, which is process-global and
    /// would cap the walk of every graph another test builds concurrently
    /// in the same binary.
    #[cfg(test)]
    fn graph_file_cap_hit(&self, cap: Option<usize>) -> bool {
        graph_file_cap_hit_for(self.graph.as_ref(), cap)
    }

    fn op_graph(&mut self, if_stale: bool) -> Result<Value, String> {
        if if_stale {
            return self.op_graph_if_stale();
        }
        let publication = Arc::clone(&self.publication);
        let mut state = publication.write_or_recover();
        state.healthy = false;
        let rebuilt = self.rebuild_graph();
        if rebuilt.is_ok() {
            state.publish_fresh_graph();
        } else {
            state.publish_after_failure();
        }
        let (stats, build_ms) = rebuilt?;
        Ok(json!({
            "files": stats.get("files").cloned().unwrap_or(Value::Null),
            "symbols": stats.get("symbols").cloned().unwrap_or(Value::Null),
            "edges": stats.get("edges").cloned().unwrap_or(Value::Null),
            "unresolved": stats.get("unresolved").cloned().unwrap_or(Value::Null),
            "drifted": stats.get("drifted").cloned().unwrap_or(Value::Null),
            "elapsed_ms": build_ms,
            "build": {"mode": "full", "reason": "requested"},
            "phases": stats.get("phases").cloned().unwrap_or(Value::Null),
        }))
    }

    /// `graph` with `if_stale`: [`Self::ensure_graph`] keeps, updates or
    /// rebuilds the stored graph — the decision every graph query already
    /// takes — and the answer names the one it took and what it cost, so a
    /// restored graph that was rebuilt anyway shows up as `mode: full`.
    fn op_graph_if_stale(&mut self) -> Result<Value, String> {
        let started = Instant::now();
        let built = self.ensure_graph()?;
        let elapsed_ms = millis(started.elapsed());
        let store = self
            .graph
            .as_ref()
            .expect("ensure_graph leaves the graph open on success");
        let (files, symbols, edges, unresolved) = store.counts().map_err(|e| e.to_string())?;
        let (build, phases) = graph_build_outcome(built.as_ref(), elapsed_ms);
        Ok(json!({
            "files": files,
            "symbols": symbols,
            "edges": edges,
            "unresolved": unresolved,
            "elapsed_ms": elapsed_ms,
            "build": build,
            "phases": phases,
        }))
    }

    fn op_clusters(&mut self, offset: Option<usize>) -> Result<Value, String> {
        let built = self.ensure_graph()?;
        let store = self.graph.as_mut().unwrap();
        let mut out = bridge::clusters(store, offset.unwrap_or(0))?;
        merge_build_info(&mut out, built);
        Ok(out)
    }

    fn op_changes(
        &mut self,
        base: Option<&str>,
        offset: Option<usize>,
        include_tests: bool,
    ) -> Result<Value, String> {
        const SYMBOL_LIMIT: usize = 20;
        const PROCESS_LIMIT: usize = 20;
        const CONSUMER_LIMIT: usize = 20;
        const PROCESSES_PER_SYMBOL_LIMIT: usize = 10;
        let offset = offset.unwrap_or(0);
        let built = self.ensure_graph()?;
        let root = self.root.clone();
        let store = self.graph.as_ref().unwrap();
        let mut out = bridge::changes(store, &root, base, include_tests)?;
        let mut nested_processes_truncated = false;
        let symbols_total = out["symbols"].as_array().map_or(0, Vec::len);
        if let Some(symbols) = out["symbols"].as_array_mut() {
            symbols.sort_by(|a, b| {
                a["path"]
                    .as_str()
                    .cmp(&b["path"].as_str())
                    .then(a["uid"].as_str().cmp(&b["uid"].as_str()))
            });
            let start = offset.min(symbols.len());
            let end = start.saturating_add(SYMBOL_LIMIT).min(symbols.len());
            *symbols = symbols.drain(start..end).collect();
            for symbol in symbols {
                let process_total = symbol["processes"].as_array().map_or(0, Vec::len);
                if let Some(processes) = symbol["processes"].as_array_mut() {
                    processes.truncate(PROCESSES_PER_SYMBOL_LIMIT);
                }
                if let Some(object) = symbol.as_object_mut() {
                    object.insert("processes_total".into(), json!(process_total));
                    object.insert(
                        "processes_truncated".into(),
                        json!(process_total > PROCESSES_PER_SYMBOL_LIMIT),
                    );
                }
                nested_processes_truncated |= process_total > PROCESSES_PER_SYMBOL_LIMIT;
            }
        }
        let affected_processes_total = out["affected_processes"].as_array().map_or(0, Vec::len);
        if let Some(processes) = out["affected_processes"].as_array_mut() {
            let start = offset.min(processes.len());
            let end = start.saturating_add(PROCESS_LIMIT).min(processes.len());
            *processes = processes.drain(start..end).collect();
        }
        // Already sorted by (of, path, line) in the report.
        let consumers_total = out["consumers"].as_array().map_or(0, Vec::len);
        if let Some(consumers) = out["consumers"].as_array_mut() {
            let start = offset.min(consumers.len());
            let end = start.saturating_add(CONSUMER_LIMIT).min(consumers.len());
            *consumers = consumers.drain(start..end).collect();
        }
        let returned_symbols = out["symbols"].as_array().map_or(0, Vec::len);
        let returned_processes = out["affected_processes"].as_array().map_or(0, Vec::len);
        let returned_consumers = out["consumers"].as_array().map_or(0, Vec::len);
        let has_more = page_has_more(offset, returned_symbols, symbols_total)
            || page_has_more(offset, returned_processes, affected_processes_total)
            || page_has_more(offset, returned_consumers, consumers_total);
        if let Some(object) = out.as_object_mut() {
            object.insert("symbols_total".into(), json!(symbols_total));
            object.insert("returned_symbols".into(), json!(returned_symbols));
            object.insert("symbol_limit".into(), json!(SYMBOL_LIMIT));
            object.insert("offset".into(), json!(offset));
            object.insert(
                "next_offset".into(),
                json!(
                    has_more.then_some(
                        offset.saturating_add(
                            returned_symbols
                                .max(returned_processes)
                                .max(returned_consumers)
                        )
                    )
                ),
            );
            object.insert(
                "affected_processes_total".into(),
                json!(affected_processes_total),
            );
            object.insert("process_limit".into(), json!(PROCESS_LIMIT));
            object.insert(
                "returned_affected_processes".into(),
                json!(returned_processes),
            );
            object.insert("consumers_total".into(), json!(consumers_total));
            object.insert("consumer_limit".into(), json!(CONSUMER_LIMIT));
            object.insert("returned_consumers".into(), json!(returned_consumers));
            object.insert(
                "truncated".into(),
                json!(has_more || nested_processes_truncated),
            );
        }
        merge_build_info(&mut out, built);
        Ok(out)
    }

    /// The deterministic pre-review: the full `changes` verdict (uncovered,
    /// suggested tests, risk, lower bound) plus the two extra passes that
    /// need the raw diff — credential-shaped added lines, and the changed
    /// symbols' callers outside the change set. Envelope handling is the
    /// same as `op_changes`: the graph build for this answer is merged so
    /// epistemics can read a 0 ms staleness signal, and the caps the pass
    /// fired ride the `caps` array up to `derive_epistemics`.
    fn op_review_gate(&mut self, base: Option<&str>) -> Result<Value, String> {
        // Findings anchor at working-tree lines; a cached graph predating
        // an unprocessed watcher event would anchor them at the producer's
        // old line. Dropping the handle forces ensure_graph's freshness
        // walk before the review reads a single symbol.
        self.graph = None;
        let built = self.ensure_graph()?;
        let root = self.root.clone();
        let store = self.graph.as_ref().unwrap();
        let mut out = bridge::review(store, &root, base)?;
        merge_build_info(&mut out, built);
        Ok(out)
    }

    /// `meaning`: ranked leads for a natural-language question, from the
    /// resident chunk vectors. It starts the background build when they are
    /// cold or stale and answers without waiting for it, so a caller on a
    /// deadline gets `unavailable` and a reason instead of a slow answer.
    fn op_meaning(&mut self, query: &str, limit: Option<usize>) -> Result<Value, String> {
        let generation = self.publication_generation();
        if !self.read_only {
            self.meaning.ensure(generation);
        }
        self.meaning.answer(generation, query, limit)
    }

    /// Start the background build of the `meaning` vectors if they are cold
    /// or stale. The evidence bridge calls it for a bundle that asks for
    /// them: its read replicas rank from the vectors and never build.
    pub(crate) fn warm_meaning(&self) {
        self.meaning.ensure(self.publication_generation());
    }

    fn publication_generation(&self) -> u64 {
        self.publication.read_or_recover().generation
    }

    /// Replace the `meaning` index, so a test never loads the real model.
    #[cfg(test)]
    pub(crate) fn set_meaning(&mut self, meaning: Arc<Meaning>) {
        self.meaning = meaning;
    }

    fn status_counts(&mut self, db: &Path) -> Result<(u64, u64, u64, u64), String> {
        use std::os::unix::fs::MetadataExt;

        let meta = std::fs::metadata(db).map_err(|e| e.to_string())?;
        let identity = (meta.dev(), meta.ino());
        let reader = match self.graph_counts_cache.take() {
            Some(cache) if cache.identity == identity => {
                if data_version(&cache.reader).map_err(|e| e.to_string())? == cache.version {
                    let counts = cache.counts;
                    self.graph_counts_cache = Some(cache);
                    return Ok(counts);
                }
                cache.reader
            }
            _ => GraphStore::open_read_only(db).map_err(|e| e.to_string())?,
        };
        #[cfg(test)]
        {
            self.graph_count_scans += 1;
        }
        // Pin the version and all four counts to the same WAL snapshot.
        let tx = reader
            .conn()
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;
        let version = data_version(&reader).map_err(|e| e.to_string())?;
        let counts = reader.counts().map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        self.graph_counts_cache = Some(GraphCountsCache {
            identity,
            reader,
            version,
            counts,
        });
        Ok(counts)
    }

    fn op_status(&mut self) -> Result<Value, String> {
        self.poll_embedder_download();
        let s = self.index.read_or_recover().status();
        let db = self.graph_db_path();
        let graph = if db.exists() {
            match self.status_counts(&db) {
                Ok((files, symbols, edges, unresolved)) => json!({
                    "present": true,
                    "files": files,
                    "symbols": symbols,
                    "edges": edges,
                    "unresolved_calls": unresolved,
                }),
                Err(error) => json!({"present": true, "error": error}),
            }
        } else {
            self.graph_counts_cache = None;
            json!({"present": false})
        };
        Ok(json!({
            "root": self.root.display().to_string(),
            "index": {
                "commit_oid": s.commit_oid,
                "base_files": s.base_files,
                "delta_files": s.delta_files,
                "overlay_files": s.overlay_files,
                "tombstones": s.tombstones,
                "open": open_timings_json(
                    self.index.read_or_recover().open_timings(),
                ),
            },
            "graph": graph,
            "watcher": {
                // Failures that used to be swallowed: a non-zero count here
                // means answers may have been served from a stale index.
                "graph_update_failures": self.graph_failures.count(),
                "notify_errors": self.watcher_failures.count(),
                "ready": self.watch.is_some(),
                "recursive": self.watch.map(|w| w.recursive),
                "watched_dirs": self.watch.map(|w| w.dirs),
                "registration_ms": self.watch.map(|w| w.elapsed.as_millis()),
                "git_dir": self.watch.map(|w| w.git_dir),
            },
            "facts": self.facts_status(),
            "embedding": embedding_status(&self.root, self.embedder.as_ref().map(|model| model.model_id()), self.embedder_error.as_deref(), self.embedder_download.is_some(), self.semantic_searches),
        }))
    }

    /// Force-rebuild the text index shard via the daemon (singleton path:
    /// no concurrent build races because the daemon serializes requests).
    fn op_reindex(&mut self) -> Result<Value, String> {
        let publication = Arc::clone(&self.publication);
        let mut state = publication.write_or_recover();
        state.healthy = false;
        // Remove the existing shard so open_or_build is forced to rebuild.
        let gpx = self.root.join(pixel_index::index::SHARD_DIR);
        let base = gpx.join(pixel_index::index::SHARD_FILE);
        std::fs::remove_file(&base).ok();
        std::fs::remove_file(pixel_index::delta::delta_shard_path(&gpx)).ok();
        std::fs::remove_file(pixel_index::delta::state_path(&gpx)).ok();

        // Re-open the index (the build lock ensures no race even if a
        // concurrent CLI also tries to build).
        let extractor: Box<dyn pixel_index::GramExtractor> =
            Box::new(pixel_index::TrigramExtractor);
        let rebuilt =
            pixel_index::indexset::IndexSet::open_or_build_bypass_cache(&self.root, extractor);
        let new_index = match rebuilt {
            Ok(index) => index,
            Err(error) => {
                // Nothing was swapped in: readers keep the index they had.
                state.healthy = true;
                return Err(error.to_string());
            }
        };
        *self.index.write_or_recover() = new_index;
        let s = self.index.read_or_recover().status();
        state.publish();
        Ok(json!({
            "root": self.root.display().to_string(),
            "index": {
                "commit_oid": s.commit_oid,
                "base_files": s.base_files,
                "delta_files": s.delta_files,
                "overlay_files": s.overlay_files,
                "tombstones": s.tombstones,
            },
        }))
    }

    /// `pixel rename` — graph-driven, tree-sitter-verified identifier rename.
    /// `uid` or `file` disambiguate a shared name; `dry_run` returns the same
    /// verified edit set without touching files.
    fn op_rename(
        &mut self,
        name: &str,
        new_name: &str,
        file: Option<&str>,
        uid: Option<&str>,
        dry_run: bool,
    ) -> Result<Value, String> {
        let built = self.ensure_graph()?;
        let store = self.graph.as_ref().unwrap();
        let mut files = ResponseFiles::new(store);
        if !new_name
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
            || !new_name.chars().all(|c| c.is_alphanumeric() || c == '_')
        {
            return Err(format!(
                "rename: {new_name:?} is not an identifier (letters, digits, `_`, non-digit first)"
            ));
        }

        let sym = if let Some(uid) = uid {
            match store.symbol_by_uid(uid).map_err(|e| e.to_string())? {
                Some(sym) => sym,
                None => return Err(uid_not_found(store, uid)?),
            }
        } else {
            let mut syms = store
                .symbols_named(name, None, 50)
                .map_err(|e| e.to_string())?;
            if let Some(file) = file {
                let rel = normalize_file_arg(&self.root, file);
                let file_row = store
                    .file_by_path(&rel)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("no indexed file matching '{file}'"))?;
                syms.retain(|s| s.file_id == file_row.id);
            }
            match syms.len() {
                0 => {
                    return Err(format!(
                        "no symbol named {name:?}{}",
                        file.map_or_default(|f| format!(" in {f}"))
                    ));
                }
                1 => syms.into_iter().next().unwrap(),
                _ => {
                    let mut out = candidates_value(store, &syms)?;
                    out["hint"] =
                        json!("ambiguous name; re-call with --file <path> or --uid <uid>");
                    return Ok(out);
                }
            }
        };

        let plan = pixel_graph::rename::plan(store, &self.root, &sym, new_name)?;
        let mut out = json!({
            "symbol": files.symbol(&sym)?,
            "old_name": sym.name,
            "new_name": new_name,
            "dry_run": dry_run,
            "edits": plan
                .files
                .iter()
                .map(|(path, edits)| json!({
                    "path": path,
                    "edits": edits
                        .iter()
                        .map(|e| json!({
                            "line": e.line,
                            "kind": e.kind.as_str(),
                        }))
                        .collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>(),
            "edit_count": plan.files.values().map(Vec::len).sum::<usize>(),
            "skipped": plan.skipped,
            "unclaimed_text": plan.unclaimed_text,
        });
        if !dry_run {
            let applied = pixel_graph::rename::apply(&self.root, &plan, &sym.name, new_name);
            // The store may be stale whatever `apply` returned (a failed
            // write can leave earlier files rewritten): drop the handle so
            // the next op re-syncs via the tree delta instead of serving
            // pre-rename spans.
            self.graph = None;
            out["applied"] = json!(applied?);
        }
        merge_build_info(&mut out, built);
        Ok(out)
    }

    // -- Engine 1 / M3 / M4 / M5 ops --------------------------------------

    /// Engine 1: concept-index resolution cascade.
    fn op_resolve(
        &mut self,
        phrase: &str,
        limit: Option<usize>,
        stale_ok: bool,
    ) -> Result<Value, String> {
        let mut local_graph: Option<LocalReadGraph> = None;
        let build_info = if self.read_only {
            None
        } else if stale_ok {
            if self.graph.is_some() {
                if self.graph.as_ref().and_then(published_signature).is_none() {
                    self.graph = None;
                }
            } else {
                let db = self.graph_db_path();
                local_graph = LocalReadGraph::open(&db)
                    .filter(|local| published_signature(local.store()).is_some());
            }
            None
        } else {
            self.ensure_graph().ok().flatten()
        };
        // Phase 1c: feed activity-only rerank signals (git churn) over the
        // candidate universe; session/error channels land in Phase 3.
        // Computed BEFORE borrowing `self.graph`: `engine_signals` needs
        // `&mut self` for its snapshot/activity caches. `stale_ok` reads
        // (brief fallbacks) skip git history enrichment, matching replicas.
        let signals = if self.read_only || stale_ok {
            pixel_rank::signals::SignalBundle {
                activity_unavailable: Some(
                    "history enrichment excluded from interactive evidence reads".into(),
                ),
                ..Default::default()
            }
        } else {
            let all_paths = self.admitted_paths();
            self.signals_for(&all_paths, FanIn::Skip)
        };
        let store = match local_graph
            .as_ref()
            .map(LocalReadGraph::store)
            .or(self.graph.as_ref())
        {
            Some(s) => s,
            None => {
                // Graph unavailable (e.g. non-git dir where build was refused
                // or capped). The semantic fallback needs no graph — try it
                // before returning the empty unresolved outcome.
                let semantic = self.semantic_fallback(phrase, limit.unwrap_or(8));
                let matches: Vec<Value> = semantic
                    .hits
                    .iter()
                    .map(|(path, score)| {
                        json!({
                            "path": path,
                            "start_line": 0,
                            "end_line": 0,
                            "kind": null,
                            "raw": phrase,
                            "norm": phrase,
                            "owner": null,
                            "symbol_kind": null,
                            "score": score,
                            "tier": "semantic",
                            "reasons": ["semantic lead (no graph, unverified)"],
                        })
                    })
                    .collect();
                let confidence = if matches.is_empty() {
                    "unresolved"
                } else {
                    "ranked"
                };
                let tier: Option<&str> = if matches.is_empty() {
                    None
                } else {
                    Some("semantic")
                };
                return Ok(serde_json::json!({
                    "confidence": confidence,
                    "tier": tier,
                    "matches": matches,
                    "tiers_attempted": [],
                    "scan_capped": false,
                    "basis": if matches.is_empty() {
                        "graph unavailable — no concept index to resolve against. Use `pixel search-content` for text matching."
                    } else {
                        "graph unavailable; semantic fallback via multilingual embeddings"
                    },
                    "index_state": {
                        "concepts": 0,
                        "concepts_version": null,
                        "fresh": false,
                    },
                    "caps": semantic.caps(),
                    "envelope": {
                        "graph": "unavailable",
                        "lower_bound": true,
                    },
                }));
            }
        };
        let opts = pixel_graph::concept_resolve::ResolveOptions {
            limit: limit.unwrap_or(8),
            // Phase 1c: wire the real Engine-3 reranker (per-path test
            // penalty) instead of the default LexicalReranker.
            reranker: Some(Box::new(EngineReranker::new(phrase))),
            signals: pixel_graph::concept_resolve::SignalBundle {
                activity: signals.activity,
                session: signals.session,
                session_reasons: signals.session_reasons,
                error_reasons: signals.error_reasons,
            },
        };
        let outcome = pixel_graph::concept_resolve::resolve(store, phrase, &opts)
            .map_err(|e| e.to_string())?;
        let mut out = serde_json::to_value(&outcome).map_err(|e| e.to_string())?;
        // Cross-lingual semantic fallback: when lexical matching returns 0
        // matches (e.g. a French task against English code), embed the query
        // with the multilingual potion-code model and match against code
        // files. This is a fallback, not a replacement — English queries
        // that resolve lexically never hit this path.
        let matches_empty = out
            .get("matches")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        if matches_empty {
            // A zero limit asks for no match: nothing to embed.
            if let Some(limit) = std::num::NonZeroUsize::new(limit.unwrap_or(8)) {
                let fallback = self.semantic_fallback(phrase, limit.get());
                let hits = &fallback.hits;
                if !hits.is_empty() {
                    // Emit the full ConceptMatch shape so downstream consumers
                    // (enrich_resolve_matches_with_context, notes merge) can
                    // process semantic hits the same way as lexical ones.
                    let semantic_matches: Vec<Value> = hits
                        .iter()
                        .map(|(path, score)| {
                            json!({
                                "path": path,
                                "start_line": 0,
                                "end_line": 0,
                                "kind": null,
                                "raw": phrase,
                                "norm": phrase,
                                "owner": null,
                                "symbol_kind": null,
                                "score": score,
                                "tier": "semantic",
                                "reasons": ["semantic lead (unverified)"],
                            })
                        })
                        .collect();
                    out["matches"] = json!(semantic_matches);
                    out["confidence"] = json!("ranked");
                    out["tier"] = json!("semantic");
                    // Record the fallback in tiers_attempted for the audit
                    // trail — a consumer reconciling which tiers ran sees it.
                    if let Some(tiers) =
                        out.get_mut("tiers_attempted").and_then(Value::as_array_mut)
                    {
                        tiers.push(json!("semantic"));
                    }
                    out["basis"] = json!(
                        "lexical matching returned 0 results; semantic fallback via multilingual embeddings"
                    );
                    out["caps"] = json!(fallback.caps());
                }
            }
        }
        // P2·2: merge durable human notes onto matches — keyed by concept
        // norm or owner symbol name inside the match's file, so a human
        // correction surfaces exactly where the agent lands.
        if let Some(matches) = out.get_mut("matches").and_then(Value::as_array_mut) {
            for m in matches.iter_mut() {
                let path = m.get("path").and_then(Value::as_str).unwrap_or("");
                if path.is_empty() {
                    continue;
                }
                let mut keys: Vec<&str> = Vec::new();
                if let Some(n) = m.get("norm").and_then(Value::as_str) {
                    keys.push(n);
                }
                if let Some(o) = m.get("owner").and_then(Value::as_str) {
                    keys.push(o);
                }
                if keys.is_empty() {
                    continue;
                }
                if let Ok(notes) = store.annotations_for_symbols(path, &keys)
                    && !notes.is_empty()
                {
                    m["notes"] = json!(
                        notes
                            .iter()
                            .map(|a| json!({"target": a.target, "note": a.note}))
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
        merge_build_info(&mut out, build_info);
        Ok(out)
    }

    /// Lazy ingest on the query path: when the facts index is not fresh
    /// (never built, poisoned-and-rebuilt, or refs moved), run bounded ingest
    /// ticks before serving so a CLI with no daemon still gets real answers.
    /// Budget: `PIXEL_FACTS_QUERY_BUDGET_MS` (default 3000ms) — a query is
    /// never blocked longer than that; the attached `index_state` tells the
    /// caller whether coverage is complete.
    fn facts_open_and_catch_up(&mut self) -> Result<&mut FactsStore, String> {
        {
            let facts = self
                .cached_facts(true)?
                .ok_or("history db vanished on open")?;
            if !facts.index_state().fresh {
                pixel_facts::ingest::lazy_ingest(facts)
                    .map_err(|e| format!("facts lazy ingest failed: {e}"))?;
            }
        }
        // First facts use: start the keep-fresh warm loop. `lazy_ingest` above
        // serves this request within its budget; the warmer finishes the job
        // in the background and keeps the index fresh for later queries.
        if self.facts_warmer_needed() {
            let stop = Arc::new(AtomicBool::new(false));
            let handle = crate::daemon::spawn_facts_ingest(&self.root, Arc::clone(&stop));
            self.facts_warmer = Some((stop, handle));
        }
        // A rebuild during the ingest replaced the file: this reopens it.
        self.cached_facts(true)?
            .ok_or_else(|| "history db vanished on open".to_string())
    }

    /// The kept history store, opened (`create`: built when absent) unless
    /// the one held is still on the db file that exists now. `Ok(None)`
    /// only without `create`, when there is no db.
    fn cached_facts(&mut self, create: bool) -> Result<Option<&mut FactsStore>, String> {
        let current = history_db_identity(&self.root);
        let reusable =
            matches!((&self.facts, current), (Some(open), Some(file)) if open.file == file);
        if !reusable {
            self.facts = None;
            #[cfg(test)]
            {
                self.facts_opens += 1;
            }
            let store = if create {
                FactsStore::open(&self.root).map_err(|e| e.to_string())?
            } else {
                match FactsStore::open_existing(&self.root).map_err(|e| e.to_string())? {
                    Some(store) => store,
                    None => return Ok(None),
                }
            };
            let file = history_db_identity(&self.root)
                .ok_or_else(|| "history db vanished on open".to_string())?;
            self.facts = Some(OpenFacts {
                store,
                file,
                text_hunks: None,
                #[cfg(test)]
                hunk_scans: 0,
            });
        }
        Ok(self.facts.as_mut().map(|open| &mut open.store))
    }

    /// `git rev-list --count --all` for the `facts` block of `status`.
    fn count_commits(&mut self) -> Option<u64> {
        #[cfg(test)]
        {
            self.rev_list_runs += 1;
        }
        pixel_git::GitRunner::new(&self.root).rev_list_count_all()
    }

    /// The `facts` block of `status`, from the kept store: no trust-check
    /// spawn once it is open, the refs read once, and `rev-list` run only
    /// when they moved.
    fn facts_status(&mut self) -> Value {
        let refs = match self.cached_facts(false) {
            Ok(Some(store)) => store.refs_hash().ok(),
            Ok(None) => return json!({"present": false}),
            Err(e) => return json!({"present": false, "error": e}),
        };
        let total = match (&self.commit_total, refs.as_deref()) {
            (Some((at, total)), Some(refs)) if at == refs => *total,
            _ => match self.count_commits() {
                Some(total) => {
                    self.commit_total = refs.clone().map(|refs| (refs, total));
                    total
                }
                None => 0,
            },
        };
        let open = self
            .facts
            .as_mut()
            .expect("cached_facts just returned the open store");
        let text_hunks = open.text_hunks();
        visibility_of(&open.store, refs.as_deref(), total, text_hunks)
    }

    /// The facts db exactly as it stands, for a `read_only` history
    /// request: `open_existing` never creates the file and this path never
    /// ingests, rebuilds or spawns the warmer — `Ok(None)` (no db) is an
    /// error because the read-only contract forbids the open-and-catch-up
    /// that would serve it. The answer's `index_state` says how stale the
    /// index it came from was.
    fn facts_open_read_only(&mut self) -> Result<&mut FactsStore, String> {
        self.cached_facts(false)?
            .ok_or_else(|| "facts index absent or not built".to_string())
    }

    /// The facts store an op sees: `read_only` takes the index as it
    /// stands, otherwise the open-and-catch-up path that built today's
    /// behaviour.
    fn facts_for(&mut self, read_only: bool) -> Result<&mut FactsStore, String> {
        if read_only {
            self.facts_open_read_only()
        } else {
            self.facts_open_and_catch_up()
        }
    }

    /// True exactly once per Service: the first facts-consuming request.
    /// Claims the flag atomically so a second caller never double-spawns.
    fn facts_warmer_needed(&self) -> bool {
        !self.facts_warmer_started.swap(true, Ordering::SeqCst)
    }

    /// M3 / Engine 2: history-wide fact + diff search.
    fn op_history(
        &mut self,
        query: &str,
        facet: Option<&str>,
        limit: Option<usize>,
        read_only: bool,
    ) -> Result<Value, String> {
        let facts = self.facts_for(read_only)?;
        let result = pixel_facts::search::search(
            facts,
            query,
            facet.unwrap_or("all").into(),
            limit.unwrap_or(200),
        )
        .map_err(|e| e.to_string())?;
        let mut value = serde_json::to_value(&result).map_err(|e| e.to_string())?;
        value["index_state"] =
            serde_json::to_value(facts.index_state()).map_err(|e| e.to_string())?;
        Ok(value)
    }

    /// Engine 2: lifecycle of a path or token.
    fn op_lifecycle(
        &mut self,
        path: Option<&str>,
        token: Option<&str>,
        read_only: bool,
    ) -> Result<Value, String> {
        let facts = self.facts_for(read_only)?;
        let result = match (path, token) {
            (Some(p), _) => facts.path_lifecycle(p).map_err(|e| e.to_string())?,
            (None, Some(t)) => facts.token_lifecycle(t).map_err(|e| e.to_string())?,
            (None, None) => return Err("lifecycle requires a path or token".to_string()),
        };
        let mut value = serde_json::to_value(&result).map_err(|e| e.to_string())?;
        // A token found nowhere is as partial as one found late: the diffs
        // the index lacks may hold it, and the answer says so.
        if let (None, None, Some(t)) = (&result, path, token) {
            let coverage = facts.token_coverage(t, None).map_err(|e| e.to_string())?;
            value["coverage"] = serde_json::to_value(coverage).map_err(|e| e.to_string())?;
        }
        value["index_state"] =
            serde_json::to_value(facts.index_state()).map_err(|e| e.to_string())?;
        Ok(value)
    }

    /// Engine 2: history-wide discovery (rescue v2).
    fn op_excavate(
        &mut self,
        phrase: Option<&str>,
        path: Option<&str>,
        from: Option<&str>,
        to: Option<&str>,
        limit: Option<usize>,
        read_only: bool,
    ) -> Result<Value, String> {
        let facts = self.facts_for(read_only)?;
        // Default cut from 200 to 15: only the top SNIPPET_TOP_N=5 candidates
        // ever carry a code snippet, so the other ~195 were pure metadata
        // rows a caller almost never needs — measured 2026-08-30, a 31-hit
        // query returned ~8,200 tokens of JSON where the useful signal
        // (5 ranked, snippet-bearing candidates) was under 3,500. `--limit`
        // still overrides for a caller that genuinely wants the long tail.
        let result = facts
            .excavate(phrase, path, from, to, limit.unwrap_or(15))
            .map_err(|e| e.to_string())?;
        serde_json::to_value(&result).map_err(|e| e.to_string())
    }

    /// Engine 4: one-call deterministic branch sync (delegates to pixel-ops).
    fn op_reconcile(
        &mut self,
        strategy: Option<&str>,
        push: Option<&str>,
        into: Option<&str>,
        request_id: Option<&str>,
    ) -> Result<Value, String> {
        let opts = pixel_ops::reconcile::ReconcileOptions {
            strategy: strategy.unwrap_or("report").to_string(),
            push: push.unwrap_or("auto").to_string(),
            request_id: request_id.unwrap_or("").to_string(),
            into_target: into.map(str::to_string),
        };
        pixel_ops::reconcile::reconcile(&self.root, &opts)
    }

    /// M5: journal a session event into the session db (fire-and-forget).
    fn op_journal(
        &mut self,
        kind: &str,
        path: Option<&str>,
        detail: Option<&str>,
    ) -> Result<Value, String> {
        let store = pixel_session::store::Store::open(&self.root).map_err(|e| e.to_string())?;
        let data = match (path, detail) {
            (Some(p), Some(d)) => Some(json!({"path": p, "detail": d})),
            (Some(p), None) => Some(json!({"path": p})),
            (None, Some(d)) => Some(json!({"detail": d})),
            (None, None) => None,
        };
        let id = store
            .record_event_raw(kind, data.as_ref(), None)
            .map_err(|e| e.to_string())?;
        Ok(json!({"recorded": true, "id": id, "kind": kind}))
    }

    /// P2·2: human notes — set/get/rm/list durable annotations keyed by
    /// `file` + `target` (a symbol `name` or concept `norm`). Notes are
    /// human-owned: they survive rebuilds and are merged into
    /// `resolve`/`targets` results.
    ///
    /// Opens `graph.db` directly (schema-only when absent) — a note must be
    /// writable before any graph build. Deliberately does NOT cache the
    /// opened store in `self.graph`: an annotations-only store would poison
    /// `ensure_graph`'s `is_some()` short-circuit and graph ops would read
    /// an empty graph instead of building it.
    fn op_note(
        &mut self,
        action: &str,
        file: Option<&str>,
        target: Option<&str>,
        note: Option<&str>,
    ) -> Result<Value, String> {
        // Normalize to the repo-relative convention used by every other op
        // (and by the resolve/targets merge) — an absolute path from the
        // CLI must still key the same row.
        let norm_file = file.map(|f| {
            let p = Path::new(f);
            if p.is_absolute() {
                p.strip_prefix(&self.root)
                    .map_or_else(|_| f.to_string(), |r| r.to_string_lossy().into_owned())
            } else {
                f.trim_start_matches("./").to_string()
            }
        });
        // Fresh handle when the graph isn't already open; never cached (see
        // doc comment — caching an annotations-only store would starve the
        // graph build path).
        let owned = match self.graph.as_ref() {
            Some(_) => None,
            None => Some(GraphStore::open(&self.graph_db_path()).map_err(|e| e.to_string())?),
        };
        let store = owned.as_ref().or(self.graph.as_ref()).unwrap();
        match action {
            "set" => {
                let (file, target, note) = match (norm_file.as_deref(), target, note) {
                    (Some(f), Some(t), Some(n))
                        if !f.is_empty() && !t.is_empty() && !n.is_empty() =>
                    {
                        (f, t, n)
                    }
                    _ => return Err("note set requires <file> <target> <note>".to_string()),
                };
                store
                    .set_annotation(file, target, note)
                    .map_err(|e| e.to_string())?;
                Ok(json!({"ok": true, "file": file, "target": target, "note": note}))
            }
            "get" => {
                let (file, target) = match (norm_file.as_deref(), target) {
                    (Some(f), Some(t)) if !f.is_empty() && !t.is_empty() => (f, t),
                    _ => return Err("note get requires <file> <target>".to_string()),
                };
                let note = store
                    .get_annotation(file, target)
                    .map_err(|e| e.to_string())?;
                Ok(json!({"file": file, "target": target, "note": note}))
            }
            "rm" | "delete" => {
                let (file, target) = match (norm_file.as_deref(), target) {
                    (Some(f), Some(t)) if !f.is_empty() && !t.is_empty() => (f, t),
                    _ => return Err("note rm requires <file> <target>".to_string()),
                };
                let existed = store
                    .get_annotation(file, target)
                    .map_err(|e| e.to_string())?
                    .is_some();
                store
                    .delete_annotation(file, target)
                    .map_err(|e| e.to_string())?;
                Ok(json!({"ok": true, "removed": existed, "file": file, "target": target}))
            }
            "list" => {
                const NOTE_LIST_CAP: u32 = 500;
                let rows = match norm_file.as_deref() {
                    Some(f) => store.annotations_for_file(f).map_err(|e| e.to_string())?,
                    None => store
                        .all_annotations(NOTE_LIST_CAP)
                        .map_err(|e| e.to_string())?,
                };
                let capped = norm_file.is_none() && rows.len() as u32 >= NOTE_LIST_CAP;
                Ok(json!({
                    "notes": rows,
                    "total": rows.len(),
                    "capped": capped,
                }))
            }
            other => Err(format!(
                "unknown note action '{other}' — expected set|get|rm|list"
            )),
        }
    }

    /// P2·2: structural repo map — every indexed file with its symbols,
    /// sorted by path. `markdown` additionally emits the exportable document
    /// (`markdown` field): directory sections, per-file headings, one bullet
    /// per symbol. This is the human-editable projection of the graph — the
    /// notes written via `note set` key on the same `file`/`target` pairs
    /// the map prints, so a human can correct the map and the correction
    /// merges back into `resolve`/`targets`.
    fn op_map(&mut self, markdown: bool) -> Result<Value, String> {
        let ensured = self.ensure_graph();
        let build_info = ensured.ok().flatten();
        let Some(store) = self.graph.as_ref() else {
            return Err(
                "graph unavailable — no index to map. Run `pixel rebuild-graph .` first"
                    .to_string(),
            );
        };
        let files = store.files().map_err(|e| e.to_string())?;
        let truncated = map_truncated(files.len());
        let mut grouped: Vec<(&FileRow, Vec<SymbolRow>)> = Vec::new();
        let mut symbol_total = 0usize;
        for f in files.iter().take(MAP_FILE_CAP) {
            let mut syms = store.symbols_in_file(f.id).map_err(|e| e.to_string())?;
            syms.sort_by_key(|s| s.start_line);
            symbol_total += syms.len();
            grouped.push((f, syms));
        }
        grouped.sort_by(|a, b| a.0.path.cmp(&b.0.path));

        let mut md = String::new();
        if markdown {
            use std::fmt::Write;
            let root_name = self.root.file_name().map_or_else(
                || self.root.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            let _ = writeln!(
                md,
                "# pixel repo-map — {root_name}\n\n{} files · {} symbols",
                grouped.len(),
                symbol_total
            );
            // `None` until the first file: the root directory is `""`, so a
            // `""` start would give root files that sort first no heading.
            let mut cur_dir: Option<&str> = None;
            for (f, syms) in &grouped {
                let dir = f.path.rsplit_once('/').map_or("", |(d, _)| d);
                if cur_dir != Some(dir) {
                    let _ = writeln!(md, "\n## {}", if dir.is_empty() { "." } else { dir });
                    cur_dir = Some(dir);
                }
                let _ = writeln!(md, "\n### `{}`", f.path);
                for s in syms {
                    let sig = s.sig.trim();
                    if sig.is_empty() {
                        let _ = writeln!(
                            md,
                            "- `{}` **{}** (L{}–{})",
                            s.kind.as_str(),
                            s.name,
                            s.start_line,
                            s.end_line
                        );
                    } else {
                        let _ = writeln!(
                            md,
                            "- `{}` **{}** (L{}–{}) — `{}`",
                            s.kind.as_str(),
                            s.name,
                            s.start_line,
                            s.end_line,
                            sig
                        );
                    }
                }
            }
            if truncated {
                let _ = writeln!(
                    md,
                    "\n> truncated at {MAP_FILE_CAP} files — narrow with `pixel list-signatures <file>`"
                );
            }
        }

        let mut out = json!({
            "files": grouped.iter().map(|(f, syms)| json!({
                "path": f.path,
                "lang": f.lang,
                "symbols": syms.iter().map(|s| json!({
                    "name": s.name,
                    "kind": s.kind.as_str(),
                    "start_line": s.start_line,
                    "end_line": s.end_line,
                    "sig": s.sig,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "file_count": grouped.len(),
            "symbol_count": symbol_total,
            "truncated": truncated,
        });
        if markdown {
            out["markdown"] = json!(md);
        }
        merge_build_info(&mut out, build_info);
        Ok(out)
    }

    /// Engine-3 rerank signals shared by `op_resolve` and `op_targets`.
    /// Activity-only: git churn over the last 90 days (via the one-shot
    /// `git log --name-only` fallback) plus the current dirty set. The session
    /// and error-sink channels are NOT wired here (`session_store: None`, no
    /// events), so `session` and the error reasons stay empty for every
    /// production caller. Deterministic for a fixed repo state; a failed or
    /// capped activity scan degrades to an empty `activity` map whose reason
    /// is named in `SignalBundle::activity_unavailable` (the reranker then
    /// applies only the per-path test penalty).
    fn engine_signals(&mut self, candidates: &[String]) -> pixel_rank::signals::SignalBundle {
        self.signals_for(candidates, FanIn::Count)
    }

    /// [`Service::engine_signals`], with the graph's fan-in counted or not:
    /// `resolve` hands only activity and session to the concept resolver, so
    /// counting fan-in over its whole admitted universe was work for nothing.
    fn signals_for(
        &mut self,
        candidates: &[String],
        fan_in: FanIn,
    ) -> pixel_rank::signals::SignalBundle {
        use pixel_rank::signals::{SignalOptions, compute_signals};
        if self.read_only {
            return pixel_rank::signals::SignalBundle {
                activity_unavailable: Some(
                    "history enrichment excluded from interactive evidence reads".into(),
                ),
                ..Default::default()
            };
        }
        let runner = pixel_git::GitRunner::new(&self.root);
        let profile = std::env::var_os("PIXEL_TARGETS_PROFILE").is_some();
        let mut siglast = Instant::now();
        // The dirty set is the same `status_porcelain` walk `repo_snapshot`
        // already pays for on this request path — reuse its cache instead
        // of spawning a second git subprocess per op.
        let dirty: Vec<String> = self.repo_snapshot().dirty;
        if profile {
            eprintln!("TGTSIG snapshot {}us", siglast.elapsed().as_micros());
            siglast = Instant::now();
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        // `git log --since=90.days` used to run on EVERY signals call; the
        // decay weights it feeds move on a 14-day half-life, so a short
        // reuse window changes nothing observable while saving a subprocess
        // per find-code/scope-task. Both successes and failures (e.g. an
        // unborn repo or a stdout-capped history) are cached for
        // `ACTIVITY_CACHE_TTL` and invalidated on repo writes or HEAD moves.
        // The scan runs at most once per call either way: a failure is handed
        // on as an empty map so `compute_signals` does not spawn the same
        // `git log` a second time.
        let (activity, activity_error) = match &self.activity_cache {
            Some((at, Ok(map))) if at.elapsed() < ACTIVITY_CACHE_TTL => (map.clone(), None),
            Some((at, Err(err))) if at.elapsed() < ACTIVITY_CACHE_TTL => {
                (rustc_hash::FxHashMap::default(), Some(err.clone()))
            }
            _ => {
                #[cfg(test)]
                {
                    self.activity_scans += 1;
                }
                match pixel_rank::signals::activity_from_git_log(
                    &runner,
                    now_ms,
                    SignalOptions::default().activity_half_life_days,
                ) {
                    Ok(map) => {
                        self.activity_cache = Some((Instant::now(), Ok(map.clone())));
                        (map, None)
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if profile {
                            eprintln!("TGTSIG activity_err {msg}");
                        }
                        self.activity_cache = Some((Instant::now(), Err(msg.clone())));
                        (rustc_hash::FxHashMap::default(), Some(msg))
                    }
                }
            }
        };
        // Fan-in (in-degree): count incoming `calls` edges per candidate
        // file via the graph.db escape hatch (`GraphStore::conn`). The graph
        // is lazily built by `ensure_graph` earlier in the request; if it is
        // unavailable, fan-in degrades to empty (the reranker then applies
        // only activity + session + test penalty).
        if profile {
            eprintln!("TGTSIG activity {}us", siglast.elapsed().as_micros());
            siglast = Instant::now();
        }
        let counted = match (fan_in, self.graph.as_ref()) {
            (FanIn::Count, Some(store)) => {
                #[cfg(test)]
                {
                    self.fan_in_queries += 1;
                }
                fan_in_counts(store.conn(), candidates)
            }
            _ => Ok(rustc_hash::FxHashMap::default()),
        };
        let (fan_in_raw, fan_in_error) = match counted {
            Ok(counts) => (counts, None),
            Err(error) => (rustc_hash::FxHashMap::default(), Some(error)),
        };
        if profile {
            eprintln!("TGTSIG fan_in {}us", siglast.elapsed().as_micros());
            siglast = Instant::now();
        }
        let opts = SignalOptions {
            now_ms,
            ..Default::default()
        };
        let out = compute_signals(
            &runner,
            None,
            &[],
            Some(&activity),
            &dirty,
            &fan_in_raw,
            candidates,
            &opts,
        )
        .unwrap_or_default();
        let mut out = out;
        out.activity_unavailable = activity_error;
        out.fan_in_unavailable = fan_in_error;
        self.profile_end("compute_signals", siglast);
        out
    }

    /// TEMP (#1081) note: `PIXEL_TARGETS_PROFILE=1` prints `TGTSIG` stage
    /// lines to stderr.
    fn profile_end(&self, label: &str, since: Instant) {
        if std::env::var_os("PIXEL_TARGETS_PROFILE").is_some() {
            eprintln!("TGTSIG {label} {}us", since.elapsed().as_micros());
        }
    }
}

/// A failed fan-in query, named without its SQL: the statement carries one
/// placeholder per candidate, thousands of them, and this lands in a cap.
fn fan_in_error(error: rusqlite::Error) -> String {
    match error {
        rusqlite::Error::SqlInputError { msg, .. } => format!("fan-in query: {msg}"),
        other => format!("fan-in query: {other}"),
    }
}

/// Whether [`Service::signals_for`] counts the graph's fan-in.
#[derive(Clone, Copy)]
enum FanIn {
    Count,
    Skip,
}

/// Most candidates `fan_in_counts` binds into one IN-list. Above it, one
/// aggregate over every file, filtered in memory, costs no more (40 000-file
/// graph, 20 000 candidates: 44 ms as an IN-list, 31 ms as the aggregate),
/// and an IN-list past SQLite's `SQLITE_MAX_VARIABLE_NUMBER` (32 766 in the
/// bundled build) cannot even be prepared.
const FAN_IN_IN_LIST_MAX: usize = 8_192;

/// The fan-in aggregate: incoming `calls` edges per file path.
const FAN_IN_SQL: &str = "SELECT f.path, COUNT(*) AS fan_in \
     FROM edges e \
     JOIN symbols s ON e.dst_id = s.id \
     JOIN files f ON s.file_id = f.id \
     WHERE e.kind = 'calls'";

/// Count incoming `calls` edges per candidate file from the graph.db.
/// `conn` is the `GraphStore::conn()` escape hatch. Returns a path → count
/// map; paths with no incoming calls edges are absent (treated as 0 by the
/// scorer). Up to `FAN_IN_IN_LIST_MAX` candidates are bound in the query;
/// more are kept from one aggregate over every file.
///
/// # Errors
///
/// The query failed: the caller names the gap instead of reading an empty
/// map as "nothing calls these files".
fn fan_in_counts(
    conn: &rusqlite::Connection,
    candidates: &[String],
) -> Result<rustc_hash::FxHashMap<String, u64>, String> {
    let read = |r: &rusqlite::Row<'_>| {
        // COUNT(*) is an integer; rusqlite has no `FromSql` for `u64`, so
        // read it as `i64` and cast (counts are non-negative).
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
    };
    let mut out = rustc_hash::FxHashMap::default();
    if candidates.is_empty() {
        return Ok(out);
    }
    if candidates.len() <= FAN_IN_IN_LIST_MAX {
        let placeholders = vec!["?"; candidates.len()].join(", ");
        let sql = format!("{FAN_IN_SQL} AND f.path IN ({placeholders}) GROUP BY f.path");
        let mut statement = conn.prepare(&sql).map_err(fan_in_error)?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(candidates), read)
            .map_err(fan_in_error)?;
        for row in rows {
            let (path, count) = row.map_err(fan_in_error)?;
            out.insert(path, count);
        }
        return Ok(out);
    }
    let wanted: rustc_hash::FxHashSet<&str> = candidates.iter().map(String::as_str).collect();
    let mut statement = conn
        .prepare(&format!("{FAN_IN_SQL} GROUP BY f.path"))
        .map_err(fan_in_error)?;
    let rows = statement.query_map([], read).map_err(fan_in_error)?;
    for row in rows {
        let (path, count) = row.map_err(fan_in_error)?;
        if wanted.contains(path.as_str()) {
            out.insert(path, count);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// epistemics — the honesty layer every retrieval-class response carries
// ---------------------------------------------------------------------------

/// The retrieval-class ops: answers computed FROM repo state (index/graph/
/// working tree) whose completeness can silently degrade under caps. Every
/// one of these MUST ship an `epistemics` object (enforced in
/// `Service::handle` + the `every_retrieval_op_response_carries_epistemics`
/// test). Mutation and admin ops (publish/push/ping/…) are not listed: they
/// report what they DID, not what exists, so completeness honesty does not
/// apply the same way.
/// Whether `targets` may add semantic leads: only when the lexical pass found
/// nothing in P0/P1, and only when the caller accepts P2 (the tier the leads
/// land in).
/// The keywords `targets` probes the content index with: the task's own
/// keywords, then expansions not already present, up to
/// [`MAX_PROBE_KEYWORDS`] in all (the task's own keywords are never cut).
fn probe_keywords(keywords: &[String], expansions: Vec<String>) -> Vec<String> {
    let mut probe = keywords.to_vec();
    for exp in expansions {
        if !probe.contains(&exp) && probe.len() < MAX_PROBE_KEYWORDS {
            probe.push(exp);
        }
    }
    probe
}

/// One line that matched a content probe, kept so a reader can check the match
/// without searching again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ProbeLine {
    pub line: u64,
    pub text: String,
    pub keyword: String,
}

/// What the bounded content probes of a keyword list found. `targets` ranks
/// and justifies files with it; `relevance` counts documents with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ContentProbes {
    /// Every keyword probed, with or without a match.
    pub probed: BTreeSet<String>,
    /// keyword → matches per file, path ascending. Only keywords with a match.
    pub hits: BTreeMap<String, Vec<(String, u32)>>,
    /// Keywords whose probe stopped at [`CONTENT_PROBE_LIMIT`]: their `hits`
    /// are the files of a path-ordered prefix, not all of them.
    pub truncated: BTreeSet<String>,
    /// path → the first lines that matched, at most
    /// [`EVIDENCE_MAX_LINES_PER_TARGET`], across keywords in probe order.
    pub lines: BTreeMap<String, Vec<ProbeLine>>,
}

impl ContentProbes {
    /// The cap sentences of the probes that truncated, in `order`.
    pub(crate) fn caps(&self, order: &[String]) -> Vec<String> {
        order
            .iter()
            .filter(|keyword| self.truncated.contains(*keyword))
            .map(|keyword| probe_cap(keyword))
            .collect()
    }

    /// Only what the probes of `keywords` found. A second consumer reuses
    /// these without inheriting the first one's choice of extra probes.
    pub(crate) fn restricted_to(&self, keywords: &[String]) -> Self {
        let wanted = |keyword: &String| keywords.contains(keyword);
        let mut lines: BTreeMap<String, Vec<ProbeLine>> = BTreeMap::new();
        for (path, kept) in &self.lines {
            let kept: Vec<ProbeLine> = kept
                .iter()
                .filter(|line| wanted(&line.keyword))
                .cloned()
                .collect();
            if !kept.is_empty() {
                lines.insert(path.clone(), kept);
            }
        }
        Self {
            probed: self.probed.iter().filter(|k| wanted(k)).cloned().collect(),
            hits: self
                .hits
                .iter()
                .filter(|(keyword, _)| wanted(keyword))
                .map(|(keyword, files)| (keyword.clone(), files.clone()))
                .collect(),
            truncated: self
                .truncated
                .iter()
                .filter(|k| wanted(k))
                .cloned()
                .collect(),
            lines,
        }
    }

    /// Fold the probes of other keywords in; each path keeps at most
    /// [`EVIDENCE_MAX_LINES_PER_TARGET`] lines, the earlier ones first.
    pub(crate) fn absorb(&mut self, other: ContentProbes) {
        self.probed.extend(other.probed);
        self.hits.extend(other.hits);
        self.truncated.extend(other.truncated);
        for (path, lines) in other.lines {
            let kept = self.lines.entry(path).or_default();
            let room = EVIDENCE_MAX_LINES_PER_TARGET.saturating_sub(kept.len());
            kept.extend(lines.into_iter().take(room));
        }
    }
}

/// The cap sentence for a probe that stopped at [`CONTENT_PROBE_LIMIT`].
pub(crate) fn probe_cap(keyword: &str) -> String {
    format!(
        "content probe truncated at {CONTENT_PROBE_LIMIT} matches for keyword \
         '{keyword}'; files beyond the cap carry no content signal"
    )
}

/// Run a bounded, word-bounded content probe per keyword over `index`.
///
/// Word-bounded so "auth" cannot count every "author" as signal. A probe the
/// index cannot run is skipped: it is not recorded in `probed`.
pub(crate) fn probe_content(index: &IndexSet, keywords: &[String]) -> ContentProbes {
    let mut probes = ContentProbes::default();
    for keyword in keywords {
        probes.probed.insert(keyword.clone());
    }
    if keywords.is_empty() {
        return probes;
    }
    // One alternation for every keyword. The old loop gave each keyword its
    // own index scan and regex compile: a six-word task paid six scans of the
    // same candidate set, and the four parallel probes of one brief paid that
    // again. One scan returns the union and each line is attributed to the
    // keyword it carries below. The retention cap grows with the keyword
    // count so each keyword can still keep `CONTENT_PROBE_LIMIT` matches.
    let alternation = keywords
        .iter()
        .map(|k| regex_escape_keyword(k))
        .collect::<Vec<_>>()
        .join("|");
    let pattern = format!(r"(?i)\b({alternation})\b");
    let cap = CONTENT_PROBE_LIMIT.saturating_mul(keywords.len());
    let Ok((matches, stats)) = index.search_page_in(&pattern, 0, Some(cap), None) else {
        return probes;
    };
    let mut counts: BTreeMap<&str, BTreeMap<String, u32>> = BTreeMap::new();
    let mut retained: BTreeMap<&str, usize> = BTreeMap::new();
    // Keyword-major, so each keyword's evidence fills its first two lines per
    // path before the next keyword's does (the order the per-keyword scans
    // produced) even though one page now carries every keyword's matches.
    for keyword in keywords {
        let mut per_file: BTreeMap<String, u32> = BTreeMap::new();
        for m in &matches {
            let kept = retained.get(keyword.as_str()).copied().unwrap_or(0);
            if kept >= CONTENT_PROBE_LIMIT {
                break;
            }
            // A minified or generated line is not a readable match: it can run to
            // megabytes (a bundled script carries whole wordlists on one line) and
            // would be the evidence for every keyword it contains.
            if m.line.len() > EVIDENCE_MAX_LINE_BYTES || !line_has_keyword(&m.line, keyword) {
                continue;
            }
            *per_file.entry(m.path.clone()).or_default() += 1;
            *retained.entry(keyword.as_str()).or_default() += 1;
            // Phase 3 item 1 (targets evidence): keep the first ~2 match
            // lines per file so the caller can verify a content match without
            // re-searching. Near-zero cost: the lines are already fetched.
            let lines = probes.lines.entry(m.path.clone()).or_default();
            if lines.len() < EVIDENCE_MAX_LINES_PER_TARGET {
                lines.push(ProbeLine {
                    line: m.line_number,
                    text: keyword_window(&m.line, keyword),
                    keyword: keyword.clone(),
                });
            }
        }
        if per_file.is_empty() {
            continue;
        }
        // A retained cap, or a page that stopped before the candidates ran
        // out, means this keyword may have matches the caller cannot see:
        // name it so the op reports a lower bound instead of completeness.
        // A page-wide stop flags every keyword that matched, which is
        // conservative where only one of them filled the page.
        if stats.truncated
            || retained.get(keyword.as_str()).copied().unwrap_or(0) >= CONTENT_PROBE_LIMIT
        {
            probes.truncated.insert(keyword.clone());
        }
        counts.insert(keyword, per_file);
    }
    for (keyword, per_file) in counts {
        probes
            .hits
            .insert(keyword.to_string(), per_file.into_iter().collect());
    }
    probes
}

/// Whether `line` contains `keyword` as a whole word, ASCII
/// case-insensitively — the attribution the combined probe cannot get from
/// the shared `MatchLine`. `[a-z0-9_]` keywords make ASCII folding exact for
/// the characters that can differ.
fn line_has_keyword(line: &str, keyword: &str) -> bool {
    let needle = keyword.as_bytes();
    let hay = line.as_bytes();
    if needle.is_empty() || hay.len() < needle.len() {
        return false;
    }
    let word = |c: char| c.is_alphanumeric() || c == '_';
    (0..=hay.len() - needle.len()).any(|start| {
        hay[start..start + needle.len()].eq_ignore_ascii_case(needle)
            && line[..start].chars().next_back().is_none_or(|c| !word(c))
            && line[start + needle.len()..]
                .chars()
                .next()
                .is_none_or(|c| !word(c))
    })
}

/// Whether a task names tests or specs as a word: the per-path test
/// penalty is lifted for such a task.
fn task_mentions_tests(task: &str) -> bool {
    task.split(|c: char| !c.is_ascii_alphanumeric()).any(|t| {
        matches!(
            t.to_ascii_lowercase().as_str(),
            "test" | "tests" | "spec" | "specs"
        )
    })
}

/// Whether `map` over `files` indexed files cuts the list at
/// [`MAP_FILE_CAP`] (a repository of exactly the cap is complete).
fn map_truncated(files: usize) -> bool {
    files > MAP_FILE_CAP
}

/// Two edges `context` lists once: same endpoints, kind, tier and site
/// line (the receiver and the written callee name do not split them).
fn same_context_edge(a: &EdgeRow, b: &EdgeRow) -> bool {
    a.src_id == b.src_id
        && a.dst_id == b.dst_id
        && a.kind == b.kind
        && a.tier == b.tier
        && a.site_line == b.site_line
}

fn semantic_fallback_wanted(has_p0_p1: bool, max_tier: Option<&str>) -> bool {
    !has_p0_p1 && max_tier.is_none_or(|m| m == "P2")
}

/// Append `fallback`'s new leads (see [`semantic_leads`]) after `report`'s
/// targets, capped at `limit`, and record the fallback: `stats.fallback`,
/// `envelope.lower_bound` and the caps. A fallback that adds no lead leaves
/// the report as the lexical pass wrote it.
fn apply_semantic_leads(
    report: &mut pixel_rank::TargetsReport,
    fallback: &pixel_recall::code_search::SemanticFallback,
    limit: usize,
) {
    let leads = semantic_leads(fallback, &report.targets);
    if leads.is_empty() {
        return;
    }
    let hits_count = leads.len();
    report.targets.extend(leads);
    report.targets.truncate(limit);
    if let Some(stats) = report.stats.as_object_mut() {
        stats.insert(
            "fallback".to_string(),
            json!({
                "channel": "semantic",
                "reason": "no_p0_p1",
                "hits": hits_count,
                "searched_files": fallback.searched_files,
                "file_limit_reached": fallback.file_limit_reached,
            }),
        );
    }
    if let Some(envelope) = report.envelope.as_object_mut() {
        envelope.insert("lower_bound".to_string(), json!(true));
        if let Some(caps) = envelope
            .entry("caps")
            .or_insert_with(|| json!([]))
            .as_array_mut()
        {
            caps.extend(fallback.caps().into_iter().map(Value::from));
        }
    }
}

/// The semantic hits not already targeted, as P2 targets appended after the
/// lexical ones: their similarity cannot tell a related file from an
/// unrelated one, so they are leads to check, never a likely (P1) target.
fn semantic_leads(
    fallback: &pixel_recall::code_search::SemanticFallback,
    targets: &[pixel_rank::TargetFile],
) -> Vec<pixel_rank::TargetFile> {
    let existing: HashSet<&str> = targets.iter().map(|t| t.path.as_str()).collect();
    fallback
        .hits
        .iter()
        .filter(|(path, _)| !existing.contains(path.as_str()))
        .map(|(path, score)| pixel_rank::TargetFile {
            path: path.clone(),
            tier: "P2".to_string(),
            score: *score,
            reasons: vec![format!("semantic lead (similarity {score:.2}, unverified)")],
            symbols: Vec::new(),
        })
        .collect()
}

pub const RETRIEVAL_OPS: &[&str] = &[
    "search",
    "resolve",
    "targets",
    "targets_facts",
    "meaning",
    "impact",
    "uses",
    "trace",
    "changes",
    "review_gate",
    "context",
    "symbol",
    "processes",
    "clusters",
    "plan",
    "cycles",
];

fn graph_file_cap_hit_for(store: Option<&GraphStore>, cap: Option<usize>) -> bool {
    let Some(cap) = cap else {
        return false;
    };
    store
        .and_then(|store| store.counts().ok())
        .is_some_and(|(files, _, _, _)| files >= cap as u64)
}

/// The freshness signature stored in `graph`, `None` when it is missing,
/// empty, withheld (`FRESHNESS_WITHHELD`), or written by another extractor or
/// graph source (the writer would rebuild): what a replica or `stale_ok`
/// writer vouches for without walking the tree.
fn published_signature(graph: &GraphStore) -> Option<String> {
    if !pixel_graph::build::extractor_is_current(graph).ok()? {
        return None;
    }
    graph
        .meta_get(pixel_graph::build::FRESHNESS_KEY)
        .ok()
        .flatten()
        .filter(|sig| !sig.is_empty() && sig != pixel_graph::build::FRESHNESS_WITHHELD)
}

/// Say that `response` comes from `generation` while watcher batches queued
/// `lag` ago are unpublished: `epistemics.staleness_ms` and a
/// `STALE_GENERATION` warning naming the generation. A failure is left as it
/// is: it states nothing about the corpus.
fn stamp_stale(mut response: Response, generation: u64, lag: Duration) -> Response {
    if !response.ok {
        return response;
    }
    let ms = u64::try_from(lag.as_millis()).unwrap_or(u64::MAX);
    response
        .epistemics
        .get_or_insert_with(Epistemics::default)
        .staleness_ms = Some(ms);
    response.warnings.push(Warning {
        code: "STALE_GENERATION".to_string(),
        message: format!(
            "answered from generation {generation}, which predates watcher batches queued {ms} ms ago and not yet published"
        ),
    });
    response
}

fn is_retrieval_op(op_name: &str) -> bool {
    RETRIEVAL_OPS.contains(&op_name)
}

/// Backslash-escape regex metacharacters in a probe keyword. Keywords from
/// `tokenize_task` are `[a-z0-9_]+` by construction, so this is a no-op in
/// practice, but the probe must stay literal even if that invariant ever
/// changes upstream. Equivalent to `regex::escape` for the ASCII range
/// without pulling the `regex` crate into this crate's dependency set.
fn regex_escape_keyword(kw: &str) -> String {
    let mut out = String::with_capacity(kw.len());
    for c in kw.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else if c.is_ascii() {
            out.push('\\');
            out.push(c);
        } else {
            out.push(c);
        }
    }
    out
}

/// Derive the envelope [`Epistemics`] (and mirrored cap warnings) for a
/// retrieval-class response from the completeness markers the op's result
/// carries.
///
/// Why derivation-at-the-choke-point instead of a compile-time typed builder
/// per op: `dispatch` funnels 30+ ops through `Result<Value, String>`, and
/// several result shapes are produced by crates other agents own
/// (pixel-ops) — a full typed-response refactor ripples across ownership
/// boundaries. This function plus the response-walk test gives the same
/// guarantee mechanically: a retrieval response cannot ship without
/// epistemics, and an op that attests nothing is published as
/// `closed_world: false` (conservative) rather than silently complete.
///
/// Markers consumed (ops embed these in their result JSON):
/// - `caps: [string]` — named caps the op fired (search, targets via
///   `envelope.caps`).
/// - `truncated: bool` + `next_offset` — pagination/byte caps.
/// - `envelope.lower_bound` / `envelope.unresolved_same_name` — the graph
///   honesty envelope (impact/uses/symbol/context/targets).
/// - `confidence` (top-level or `envelope.confidence`) — epistemic label such
///   as `resolved`/`ranked`/`unresolved` from resolve and ranked results.
/// - `scan_capped` + `basis` — resolve's bounded fallback scans.
/// - `graph_build.build_ms` presence — the graph was rebuilt for THIS answer,
///   so staleness is 0ms (the one cheap staleness signal available).
fn derive_epistemics(op_name: &str, v: &Value) -> (Epistemics, Vec<Warning>) {
    let mut caps: Vec<String> = Vec::new();

    // Op-declared named caps (top-level, inside the targets envelope, and
    // inside the envelope of a `targets_facts` packet).
    for path in ["/caps", "/envelope/caps", "/facts/envelope/caps"] {
        if let Some(arr) = v.pointer(path).and_then(Value::as_array) {
            caps.extend(arr.iter().filter_map(Value::as_str).map(String::from));
        }
    }

    // Generic pagination / byte-cap truncation.
    if v.get("truncated").and_then(Value::as_bool) == Some(true) {
        // Search already names its caps in `caps`; avoid a duplicate
        // generic entry when specific ones exist for this marker.
        let already_named = caps.iter().any(|c| c.contains("truncated"));
        if !already_named {
            if v.get("next_offset").is_some_and(|n| !n.is_null()) {
                caps.push(
                    "results truncated by row/byte cap; more exist — continue via next_offset"
                        .to_string(),
                );
            } else {
                caps.push("results truncated by an output cap".to_string());
            }
        }
    }

    // Graph honesty envelope (impact/uses/symbol/context; targets folds its
    // graph state into envelope.caps + note instead).
    let graph_lower = v.pointer("/envelope/lower_bound").and_then(Value::as_bool) == Some(true);
    if graph_lower {
        let unresolved = v
            .pointer("/envelope/unresolved_same_name")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if unresolved > 0 {
            caps.push(format!(
                "graph lower bound: {unresolved} unresolved same-name call site(s) — \
                 edges beyond this answer may exist"
            ));
        } else if caps.is_empty() {
            caps.push("graph lower bound: resolver could not close the world".to_string());
        }
    }

    // Resolve's bounded fallback scans.
    if v.get("scan_capped").and_then(Value::as_bool) == Some(true) {
        caps.push(
            "fallback table scan hit its row cap; unscanned rows were never considered".to_string(),
        );
    }

    let source = match op_name {
        "search" => "text index",
        "targets" | "resolve" => "text index + code graph",
        "changes" | "review_gate" => "code graph + working-tree diff",
        "meaning" => "resident code-chunk embeddings + chunk BM25",
        _ => "code graph",
    };
    let mut basis = String::from(source);
    if let Some(tier_basis) = v.get("basis").and_then(Value::as_str) {
        // resolve: which tier produced the answer.
        basis.push_str("; ");
        basis.push_str(tier_basis);
    }
    if !caps.is_empty() {
        basis.push_str("; caps: ");
        basis.push_str(&caps.join("; "));
    }

    // Static analysis (tree-sitter) cannot guarantee it found every call
    // site: callbacks passed as arguments, dynamic dispatch, macro-generated
    // calls, and eval are all invisible to it. This is an *extraction* limit
    // — distinct from the *resolution* uncertainty (`lower_bound`) the
    // envelope already tracks (same-name unresolved calls). Because
    // extraction limits always apply, `closed_world` is never true: a
    // "0 callers" answer means "no callers found", not "this symbol has no
    // callers". This is Pixel's "I say when I don't know" value prop.
    let extraction_limits = extraction_limits_for(op_name);
    if caps.is_empty() {
        basis.push_str(
            "; static analysis cannot guarantee completeness: tree-sitter may miss callbacks, \
             dynamic dispatch, and macro-generated calls",
        );
    }

    // The one cheap staleness signal: a graph rebuilt for this very answer
    // is 0ms stale. Anything else is left unmeasured (None), never guessed.
    let staleness_ms = v
        .get("graph_build")
        .and_then(|b| b.get("build_ms"))
        .and_then(Value::as_u64)
        .map(|_| 0u64);

    // Epistemic confidence label: resolve places it at the top level;
    // targets and other ranked results place it inside `envelope`.
    let confidence = v
        .get("confidence")
        .and_then(Value::as_str)
        .or_else(|| v.pointer("/envelope/confidence").and_then(Value::as_str))
        .map(String::from);

    let epistemics = Epistemics {
        // extraction_limits is never empty, so closed_world is always false:
        // static analysis is never complete.
        closed_world: caps.is_empty() && extraction_limits.is_empty(),
        lower_bound: !caps.is_empty(),
        basis,
        staleness_ms,
        confidence,
        extraction_limits,
    };
    let warnings = caps
        .into_iter()
        .map(|message| Warning {
            code: "RESULT_CAPPED".to_string(),
            message,
        })
        .collect();
    (epistemics, warnings)
}

/// The blind spots an op's answer carries into `epistemics.extraction_limits`.
/// Graph answers share the static-analysis ones; `meaning` ranks embeddings
/// and names its own.
fn extraction_limits_for(op_name: &str) -> Vec<String> {
    if op_name == "meaning" {
        return vec![
            "embedding similarity ranks chunks; it does not separate related from unrelated code"
                .to_string(),
            "only eligible source and document files are embedded (extension, size and ignore rules)"
                .to_string(),
        ];
    }
    vec![
        "callbacks passed as arguments (e.g. schema.plugin(fn), emitter.on('event', fn))"
            .to_string(),
        "dynamic dispatch (e.g. obj[methodName]())".to_string(),
        "macro-generated calls".to_string(),
        "eval / new Function".to_string(),
    ]
}

/// Drop matches whose path is credential-shaped before any byte or row
/// accounting runs in `op_search`. The canonical predicate
/// (`pixel_index::index::credential_path`) is shared with the search-compat
/// guard and the task sandbox — change-propagation: a named constant is the
/// only spelling. The returned count is the number of matches the daemon
/// silently hid so the caller can name the cap in the envelope and surface
/// a `RESULT_CAPPED` warning via `derive_epistemics`. Pagination stays
/// correct: a filtered match still consumes an index row, so the existing
/// `next_offset = offset + arr.len()` resume point skips past it.
fn partition_credential_matches(
    matches: Vec<pixel_index::verify::MatchLine>,
) -> (Vec<pixel_index::verify::MatchLine>, usize) {
    let mut kept = Vec::with_capacity(matches.len());
    let mut hidden = 0usize;
    for m in matches {
        if credential_path(Path::new(&m.path)) {
            hidden += 1;
        } else {
            kept.push(m);
        }
    }
    (kept, hidden)
}

/// The per-path test-penalty multiplier shared by `op_targets_mode`'s inline
/// rerank and `EngineReranker`: a test/spec file is demoted only when the task
/// does not itself name tests/specs (a test file is a *worse* target for a
/// non-test task, a *better* one for a test task). Kept as a single operator
/// line so a unit test can pin the ``&& !mentions_tests`` guard against a
/// `||`/`!` flip.
fn test_penalty(path: &str, mentions_tests: bool) -> f64 {
    if pixel_rank::signals::is_test_path(path) && !mentions_tests {
        0.7
    } else {
        1.0
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Adapter wiring pixel-rank's Engine-3 reranker into pixel-graph's pluggable
/// `Reranker` trait. pixel-graph cannot depend on pixel-rank (circular), so
/// the daemon adapts `pixel_rank::rerank::rerank` into the trait here.
///
/// v1 = activity-only signals: the bundle is passed through as-is, and only
/// the activity map of it is populated (`engine_signals` fills it from the
/// git log; the session and error-sink channels are not wired).
#[derive(Clone)]
struct EngineReranker {
    /// Whether the resolve phrase mentions tests/specs — gates the per-path
    /// test penalty (a test file is demoted only when the task is NOT about
    /// tests).
    mentions_tests: bool,
    /// The test-penalty multiplier (0.7).
    test_penalty: f64,
}

impl EngineReranker {
    fn new(task: &str) -> Self {
        EngineReranker {
            mentions_tests: task.split(|c: char| !c.is_ascii_alphanumeric()).any(|t| {
                matches!(
                    t.to_ascii_lowercase().as_str(),
                    "test" | "tests" | "spec" | "specs"
                )
            }),
            test_penalty: 0.7,
        }
    }
}

impl pixel_graph::concept_resolve::Reranker for EngineReranker {
    fn rerank(
        &self,
        candidates: Vec<pixel_graph::concept_resolve::RankedCandidate>,
        signals: &pixel_graph::concept_resolve::SignalBundle,
    ) -> Vec<pixel_graph::concept_resolve::RankedCandidate> {
        use pixel_rank::rerank::RankedCandidate as PrCandidate;

        let pr_candidates: Vec<PrCandidate> = candidates
            .iter()
            .map(|c| PrCandidate {
                id: c.id,
                path: c.path.clone(),
                rrf_score: c.rrf_score,
                tier: c.tier.clone(),
            })
            .collect();
        let pr_signals = pixel_rank::signals::SignalBundle {
            activity: signals.activity.clone(),
            session: signals.session.clone(),
            fan_in: rustc_hash::FxHashMap::default(),
            session_reasons: signals.session_reasons.clone(),
            error_reasons: signals.error_reasons.clone(),
            // `op_resolve` mirrors the activity maps out of the bundle
            // `engine_signals` returned; pixel-graph's own bundle has no field
            // for the git-log scan's availability, so it is not carried here.
            activity_unavailable: None,
            fan_in_unavailable: None,
        };
        // Per-candidate test penalty: demote a test/spec file only when the
        // phrase itself is NOT about tests (per-path, via `is_test_path`).
        let penalty = |path: &str| -> f64 {
            if pixel_rank::signals::is_test_path(path) && !self.mentions_tests {
                self.test_penalty
            } else {
                1.0
            }
        };
        let reordered = pixel_rank::rerank::rerank(
            pr_candidates,
            &pr_signals,
            &pixel_rank::rerank::RerankWeights::from(&pixel_rank::signals::SignalOptions::default()),
            penalty,
        );

        // Restore the pixel-graph candidate shape (incl. `id`) by id — the
        // reranker only reorders, it never adds/removes candidates. Keying by
        // id (not path) keeps same-file concepts distinct (concept_resolve.rs
        // requires the adapter to preserve `id` through the round-trip).
        let by_id: HashMap<u64, &pixel_graph::concept_resolve::RankedCandidate> =
            candidates.iter().map(|c| (c.id, c)).collect();
        reordered
            .into_iter()
            .map(|c| {
                let orig = by_id[&c.id];
                pixel_graph::concept_resolve::RankedCandidate {
                    id: orig.id,
                    path: orig.path.clone(),
                    rrf_score: c.rrf_score,
                    tier: orig.tier.clone(),
                }
            })
            .collect()
    }

    fn clone_box(&self) -> Box<dyn pixel_graph::concept_resolve::Reranker> {
        Box::new(self.clone())
    }
}

/// The `evaluate` op's arguments as they arrive on the wire, before the
/// strings are parsed into the types the evaluation runs on.
pub(crate) struct EvaluateRequest {
    pub from: String,
    pub to: String,
    pub traversal: Option<String>,
    pub tiers: Option<String>,
    pub max_depth: Option<u32>,
    pub time_budget_ms: Option<u64>,
    pub scope: Option<String>,
    pub at_snapshot: bool,
}

/// Default traversal depth, matching `call-path`'s long-standing cap: deep
/// enough for the call chains people ask about, shallow enough that an
/// answer arrives.
pub(crate) const DEFAULT_EVALUATE_MAX_DEPTH: u32 = 8;
/// Default wall-clock budget for the traversal itself, excluding the
/// whole-tree checks that bracket it.
pub(crate) const DEFAULT_EVALUATE_TIME_BUDGET_MS: u64 = 250;

impl EvaluateRequest {
    /// Parse the wire strings. An unknown `traversal` or `tiers` is a usage
    /// error, never a silent fallback to a different relation: answering a
    /// question the caller did not ask is the failure this whole command
    /// exists to avoid.
    fn parse(self) -> Result<evaluate::Args, String> {
        let traversal = match self.traversal.as_deref() {
            None | Some("callees") => wire::Traversal::Callees,
            Some("callers") => wire::Traversal::Callers,
            Some(other) => {
                return Err(format!(
                    "evaluate: unknown --traversal {other:?} (callees | callers)"
                ));
            }
        };
        let tiers = match self.tiers.as_deref() {
            None => evaluate::TierSelection::Exact,
            Some(value) => evaluate::TierSelection::parse(value).ok_or_else(|| {
                format!("evaluate: unknown --tiers {value:?} (exact | exact,probable)")
            })?,
        };
        Ok(evaluate::Args {
            from: self.from,
            to: self.to,
            traversal,
            tiers,
            max_depth: self.max_depth.unwrap_or(DEFAULT_EVALUATE_MAX_DEPTH),
            time_budget_ms: self
                .time_budget_ms
                .unwrap_or(DEFAULT_EVALUATE_TIME_BUDGET_MS),
            scope: self.scope,
            at_snapshot: self.at_snapshot,
        })
    }
}

/// The `cycles` op's arguments as they arrive on the wire, before the
/// strings are parsed into the types the enumeration runs on.
pub(crate) struct CyclesRequest {
    pub tiers: Option<String>,
    pub max_nodes: Option<u32>,
    pub max_edges: Option<u32>,
    pub time_budget_ms: Option<u64>,
    pub max_components: Option<u32>,
}

/// Default node cap for cycle enumeration.
pub(crate) const DEFAULT_CYCLES_MAX_NODES: u32 = 10_000;
/// Default edge cap for cycle enumeration.
pub(crate) const DEFAULT_CYCLES_MAX_EDGES: u32 = 100_000;
/// Default wall-clock budget for cycle enumeration.
pub(crate) const DEFAULT_CYCLES_TIME_BUDGET_MS: u64 = 500;
/// Default component cap for cycle enumeration.
pub(crate) const DEFAULT_CYCLES_MAX_COMPONENTS: u32 = 1_000;

impl CyclesRequest {
    /// Parse the wire strings. An unknown `tiers` is a usage error, never a
    /// silent fallback to a different relation.
    fn parse(self) -> Result<cycles::Args, String> {
        let tiers = match self.tiers.as_deref() {
            None => cycles::TierSelection::Exact,
            Some(value) => pixel_graph::cycles::TierSelection::parse(value).ok_or_else(|| {
                format!("cycles: unknown --tiers {value:?} (exact | exact,probable)")
            })?,
        };
        Ok(cycles::Args {
            tiers,
            max_nodes: self.max_nodes.unwrap_or(DEFAULT_CYCLES_MAX_NODES),
            max_edges: self.max_edges.unwrap_or(DEFAULT_CYCLES_MAX_EDGES),
            time_budget_ms: self.time_budget_ms.unwrap_or(DEFAULT_CYCLES_TIME_BUDGET_MS),
            max_components: self.max_components.unwrap_or(DEFAULT_CYCLES_MAX_COMPONENTS),
        })
    }
}

/// The caps a cycle enumeration hit, in the words `derive_epistemics` turns
/// into `lower_bound`. An enumeration that stopped early is a bounded answer
/// and the envelope must say so.
fn cycles_caps(enumeration: &pixel_graph::cycles::Enumeration) -> Vec<String> {
    let mut caps = Vec::new();
    if !enumeration.coverage.enumeration_exhausted
        && let Some(param) = enumeration.coverage.stopped_by
    {
        match param {
            pixel_graph::cycles::BudgetParameter::MaxNodes => {
                caps.push(format!(
                    "node cap {} stopped the enumeration; cycles beyond it were not found",
                    enumeration.coverage.max_nodes
                ));
            }
            pixel_graph::cycles::BudgetParameter::MaxEdges => {
                caps.push(format!(
                    "edge cap {} stopped the enumeration; cycles beyond it were not found",
                    enumeration.coverage.max_edges
                ));
            }
            pixel_graph::cycles::BudgetParameter::TimeBudgetMs => {
                caps.push(format!(
                    "time budget {}ms expired with nodes still queued",
                    enumeration.coverage.time_budget_ms
                ));
            }
            pixel_graph::cycles::BudgetParameter::MaxComponents => {
                caps.push(format!(
                    "component cap {} stopped the enumeration; further cycles were not reported",
                    enumeration.coverage.max_components
                ));
            }
        }
    }
    caps
}

/// The caps an evaluation hit, in the words `derive_epistemics` turns into
/// `lower_bound`. A traversal that stopped early is a bounded answer and
/// the envelope must say so twice: once in `coverage`, once here.
fn evaluate_caps(evaluation: &pixel_graph::predicate::Evaluation) -> Vec<String> {
    let mut caps = Vec::new();
    if evaluation.coverage.depth_cap_dropped_frontier {
        let depth = evaluation.coverage.depth_cap;
        caps.push(format!(
            "traversal depth cap {depth} dropped a frontier node; paths beyond it were never walked"
        ));
    }
    if evaluation.coverage.time_budget_hit {
        let ms = evaluation.coverage.time_budget_ms;
        caps.push(format!(
            "traversal time budget {ms}ms expired with nodes still queued"
        ));
    }
    caps
}

enum Resolved {
    One(SymbolRow),
    Many(Vec<SymbolRow>),
}

/// Look up a uid verbatim, then a pathless qualified or bare name, with the
/// disambiguation protocol (`{candidates: [...], hint}`) on ambiguity.
///
/// A qualified name (`ActionLog::finish`, `Builder.finish`) resolves
/// through [`GraphStore::symbols_named`], like `find-symbol`. When nothing
/// matches, the error names the recovery (`pixel find-symbol`) instead of
/// only restating the input, so an agent that guessed the identifier wrong
/// learns the lookup that answers.
fn resolve_symbol(store: &GraphStore, uid_or_name: &str) -> Result<Resolved, String> {
    if uid_or_name.contains('#') {
        if let Some(symbol) = store
            .symbol_by_uid(uid_or_name)
            .map_err(|e| e.to_string())?
        {
            return Ok(Resolved::One(symbol));
        }
        if pixel_graph::store::qualified_leaf(uid_or_name).is_none() {
            return Err(uid_not_found(store, uid_or_name)?);
        }
    }
    let syms = store
        .symbols_named(uid_or_name, None, 50)
        .map_err(|e| e.to_string())?;
    match syms.len() {
        0 => Err(not_found_hint(uid_or_name)),
        1 => Ok(Resolved::One(syms.into_iter().next().unwrap())),
        _ => Ok(Resolved::Many(syms)),
    }
}

/// The not-found error for `name`, whose `find-symbol` hint can answer: a
/// qualified name that matched nothing would miss again under
/// `find-symbol`, so the hint searches its leaf, which lists every owner.
/// The not-found error for a uid that matched no row. A guessed uid usually
/// has the right file and name but the wrong qualifier or kind
/// (`store.rs#insert_edge#function` for
/// `store.rs#GraphStore::insert_edge#method`), so the uids of that file
/// with the same leaf name are offered: the next call can be the right
/// one instead of a `find-symbol` round trip. The message keeps its
/// `no symbol with uid` prefix, which [`classify_error`] maps to
/// `NOT_FOUND`.
fn uid_not_found(store: &GraphStore, uid: &str) -> Result<String, String> {
    let near = same_file_uids(store, uid)?;
    if near.is_empty() {
        return Ok(format!(
            "no symbol with uid {uid:?}; run `pixel find-symbol <name>` to list uids"
        ));
    }
    let near: Vec<String> = near.iter().map(|u| format!("{u:?}")).collect();
    Ok(format!(
        "no symbol with uid {uid:?}; did you mean {}",
        near.join(" or ")
    ))
}

/// At most [`NEAR_UID_LIMIT`] uids, sorted, of the symbols in `uid`'s file
/// whose name is its leaf (`insert_edge` for `GraphStore::insert_edge`).
fn same_file_uids(store: &GraphStore, uid: &str) -> Result<Vec<String>, String> {
    let mut parts = uid.split('#');
    let (Some(path), Some(qualified)) = (parts.next(), parts.next()) else {
        return Ok(Vec::new());
    };
    let leaf = qualified
        .rsplit("::")
        .next()
        .and_then(|last| last.rsplit('.').next())
        .unwrap_or_default();
    if path.is_empty() || leaf.is_empty() {
        return Ok(Vec::new());
    }
    let mut uids: Vec<String> = store
        .symbols_named(leaf, None, 50)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|row| row.uid.split('#').next() == Some(path))
        .map(|row| row.uid)
        .collect();
    uids.sort();
    uids.dedup();
    uids.truncate(NEAR_UID_LIMIT);
    Ok(uids)
}

/// How many same-file uids a not-found uid error offers.
const NEAR_UID_LIMIT: usize = 3;

fn not_found_hint(name: &str) -> String {
    let search = pixel_graph::store::qualified_leaf(name).unwrap_or(name);
    format!("no symbol named {name:?}; run `pixel find-symbol {search}` to list matching symbols")
}

/// `impact` on a graph the caller already opened and checked, answered as
/// the daemon's `op_impact` answers it: the same name resolution and
/// `{candidates, hint}` reply on an ambiguous name, the same default depth
/// and per-depth limit. `pixel impact --no-refresh` reads through it.
///
/// # Errors
///
/// No symbol matches, or the graph cannot be read.
pub fn impact_on_graph(
    store: &GraphStore,
    uid_or_name: &str,
    direction: &str,
    depth: Option<u32>,
) -> Result<Value, String> {
    let sym = match resolve_symbol(store, uid_or_name)? {
        Resolved::One(s) => s,
        Resolved::Many(v) => return candidates_value(store, &v),
    };
    bridge::impact(
        store,
        &sym.uid,
        direction,
        depth.unwrap_or(IMPACT_DEFAULT_DEPTH),
    )
}

fn candidates_value(store: &GraphStore, syms: &[SymbolRow]) -> Result<Value, String> {
    let mut files = ResponseFiles::new(store);
    Ok(json!({
        "candidates": syms.iter().map(|s| files.symbol(s)).collect::<Result<Vec<_>, _>>()?,
        "hint": "ambiguous name; re-call with uid",
    }))
}

/// The whole-response budget applies to the ambiguous-name answer too: the
/// candidate list would otherwise return up to 50 full signatures even under
/// a budget too small to hold them. `used` and `budget` are token counts;
/// `symbols` is only the count named in the recovery message. A response
/// exactly at the budget fits; one token over does not.
fn budget_fit_error(used: usize, budget: usize, symbols: usize) -> Result<(), String> {
    if used > budget {
        return Err(format!(
            "ambiguous name matches {symbols} symbols; the candidate response needs {used} tokens, above budget {budget}: re-call with a uid"
        ));
    }
    Ok(())
}

/// Load file metadata only for the symbols in this response. Request scope
/// reuses a single row for a path and its source hash.
struct ResponseFiles<'a> {
    store: &'a GraphStore,
    rows: HashMap<i64, Option<FileRow>>,
}

impl<'a> ResponseFiles<'a> {
    fn new(store: &'a GraphStore) -> Self {
        Self {
            store,
            rows: HashMap::default(),
        }
    }

    fn row(&mut self, id: i64) -> Result<Option<&FileRow>, String> {
        use std::collections::hash_map::Entry;
        let row = match self.rows.entry(id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                entry.insert(self.store.file_by_id(id).map_err(|e| e.to_string())?)
            }
        };
        Ok(row.as_ref())
    }

    fn path(&mut self, id: i64) -> Result<&str, String> {
        Ok(self.row(id)?.map_or("", |row| row.path.as_str()))
    }

    fn symbol(&mut self, s: &SymbolRow) -> Result<Value, String> {
        Ok(symbol_json(s, self.path(s.file_id)?))
    }
}

/// Normalize a user-supplied file path to repo-relative form (strip root,
/// forward slashes, no leading slash) — matching how `build.rs::rel_path`
/// stores paths in the `files` table.
fn normalize_file_arg(root: &Path, file: &str) -> String {
    let p = Path::new(file);
    match p.strip_prefix(root) {
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => {
            // Not rooted — treat as already relative.
            file.replace('\\', "/").trim_start_matches('/').to_string()
        }
    }
}

fn symbol_json(s: &SymbolRow, path: &str) -> Value {
    json!({
        "uid": s.uid,
        "name": s.name,
        "qualified": s.qualified,
        "kind": s.kind.as_str(),
        "path": path,
        "start_line": s.start_line,
        "end_line": s.end_line,
        "sig": s.sig,
    })
}

#[expect(
    dead_code,
    reason = "retained for the full-detail graph response shape while context uses compact edges"
)]
#[cfg_attr(test, mutants::skip)] // no caller: a mutation here is unobservable by design
fn edges_by_kind(
    edges: &[EdgeRow],
    files: &mut ResponseFiles<'_>,
    other_is_dst: bool,
) -> Result<Value, String> {
    let mut grouped: BTreeMap<&'static str, Vec<Value>> = BTreeMap::new();
    for e in edges {
        let other_id = if other_is_dst { e.dst_id } else { e.src_id };
        let other = files
            .store
            .symbol_by_id(other_id)
            .map_err(|e| e.to_string())?;
        grouped.entry(e.kind.as_str()).or_default().push(json!({
            "symbol": other.as_ref().map(|s| files.symbol(s)).transpose()?,
            "tier": e.tier.as_str(),
            "site_line": e.site_line,
        }));
    }
    Ok(serde_json::to_value(grouped).unwrap_or(Value::Null))
}

/// Compact edge representation for budgeted responses: just name, path, and
/// tier per edge, grouped by kind. Preserves relationship metadata without
/// the full symbol JSON (no sig, no uid, no line range).
fn compact_edges(
    edges: &[EdgeRow],
    files: &mut ResponseFiles<'_>,
    other_is_dst: bool,
    limit: usize,
) -> Result<Value, String> {
    let mut grouped: BTreeMap<&'static str, Vec<Value>> = BTreeMap::new();
    let mut seen = HashSet::default();
    for e in edges {
        if seen.len() >= limit {
            break;
        }
        let other_id = if other_is_dst { e.dst_id } else { e.src_id };
        let other = files
            .store
            .symbol_by_id(other_id)
            .map_err(|e| e.to_string())?;
        let entry = if let Some(s) = &other {
            let path = files.path(s.file_id)?.to_owned();
            if !seen.insert((
                e.kind.as_str(),
                s.name.clone(),
                path.clone(),
                e.tier.as_str(),
            )) {
                continue;
            }
            json!({
                "name": s.name,
                "path": path,
                "tier": e.tier.as_str(),
            })
        } else {
            if !seen.insert((
                e.kind.as_str(),
                String::new(),
                String::new(),
                e.tier.as_str(),
            )) {
                continue;
            }
            json!({ "tier": e.tier.as_str() })
        };
        grouped.entry(e.kind.as_str()).or_default().push(entry);
    }
    Ok(serde_json::to_value(grouped).unwrap_or(Value::Null))
}

/// Whether a list paged from `offset` holds entries past the `returned` ones.
fn page_has_more(offset: usize, returned: usize, total: usize) -> bool {
    offset.saturating_add(returned) < total
}

/// One bounded read and stored-hash comparison per distinct returned file.
/// Failed/unavailable files are cached too, so neighbors never retry a bad read.
fn validated_context_source<'a>(
    root: &Path,
    row: &FileRow,
    sources: &'a mut HashMap<i64, Option<String>>,
) -> Option<&'a str> {
    sources
        .entry(row.id)
        .or_insert_with(|| {
            let file = open_regular_bounded(&root.join(&row.path), MAX_FILE_BYTES).ok()?;
            let mut bytes = Vec::new();
            file.take(MAX_FILE_BYTES.saturating_add(1))
                .read_to_end(&mut bytes)
                .ok()?;
            if bytes.len() as u64 > MAX_FILE_BYTES
                || format!("{:016x}", xxhash_rust::xxh3::xxh3_64(&bytes)) != row.blob_oid
            {
                return None;
            }
            String::from_utf8(bytes).ok()
        })
        .as_deref()
}

fn context_item(
    source: &str,
    s: &SymbolRow,
    path: &str,
    max_snippet_bytes: usize,
    crux: &[(u32, String)],
) -> bridge::Item {
    let (snippet, snippet_cut) =
        read_snippet(source, s.start_line, s.end_line, 60, max_snippet_bytes);
    bridge::Item {
        name: s.name.clone(),
        kind: s.kind.as_str().to_string(),
        path: path.to_owned(),
        start_line: s.start_line,
        end_line: s.end_line,
        sig: s.sig.clone(),
        snippet,
        snippet_cut,
        // Storage keeps body-relative lines for stable fingerprints. Rendering
        // uses file coordinates, just like the symbol header and source excerpt.
        // Reject invalid/overflowing offsets rather than inventing a location.
        crux: crux
            .iter()
            .filter_map(|(relative, text)| {
                let offset = relative.checked_sub(1)?;
                let line = s.start_line.checked_add(offset)?;
                (s.start_line > 0 && line <= s.end_line).then(|| (line, text.clone()))
            })
            .collect(),
    }
}

/// Whole source lines `start_line..=end_line`, at most `max_lines` lines
/// and `max_bytes` bytes, and whether that excerpt stops short of the span.
/// A line that does not fit ends the excerpt rather than being cut, so the
/// last line shown is always complete.
fn read_snippet(
    source: &str,
    start_line: u32,
    end_line: u32,
    max_lines: usize,
    max_bytes: usize,
) -> (String, bool) {
    let start = start_line.saturating_sub(1) as usize;
    let span = (end_line as usize).saturating_sub(start).max(1);
    let mut snippet = String::new();
    let mut whole_lines = 0usize;
    for line in source.lines().skip(start).take(span.min(max_lines)) {
        let separator = usize::from(whole_lines > 0);
        if snippet.len() + separator + line.len() > max_bytes {
            break;
        }
        if separator == 1 {
            snippet.push('\n');
        }
        snippet.push_str(line);
        whole_lines += 1;
    }
    (snippet, whole_lines < span)
}

/// Default share of indexed files above which a drifted graph is rebuilt
/// from scratch instead of updated file by file. Re-extracting one file is
/// cheap; re-resolving calls after a large drift is not much cheaper than a
/// fresh parallel build, and a rebuild is the path with no state to trust.
pub const DEFAULT_GRAPH_INCREMENTAL_MAX_PCT: u64 = 20;

/// `PIXEL_GRAPH_INCREMENTAL_MAX_PCT`: percentage of indexed files (0-100)
/// up to which drift is applied incrementally. `0` disables the incremental
/// path (always rebuild); `100` never rebuilds for drift alone. Unset,
/// empty, non-numeric or out-of-range values fall back to the default.
fn incremental_max_pct() -> u64 {
    std::env::var("PIXEL_GRAPH_INCREMENTAL_MAX_PCT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|pct| *pct <= 100)
        .unwrap_or(DEFAULT_GRAPH_INCREMENTAL_MAX_PCT)
}

/// What [`Service::evaluate_gate`] must do with the delta it measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateAction {
    /// The stored graph already describes the tree: answer from it.
    Ready,
    /// Drift small enough to apply before answering.
    Incremental,
    /// Too much drift, or no signature to compare against: refuse. A full
    /// rebuild can take minutes and is never a side effect of a question.
    Stale,
}

/// The gate's decision, separated from the I/O around it so that each
/// branch is reachable from a test.
///
/// "Is the graph fresh" is not the same question as "is the drift small
/// enough to apply". A fresh graph must be answered from directly: routing
/// it through the incremental path would make a question rewrite the graph
/// it is asking about, and `apply_tree_delta` re-signs the store even when
/// it has no rows to change. A drifted graph must never be treated as
/// fresh, which would answer from rows the tree no longer matches.
fn gate_action(delta: Option<&pixel_graph::build::TreeDelta>, max_pct: u64) -> GateAction {
    match delta {
        Some(delta) if delta.fresh => GateAction::Ready,
        Some(delta) if incremental_allowed(delta.changed_count(), delta.indexed_files, max_pct) => {
            GateAction::Incremental
        }
        // Drift past the threshold, or no usable signature at all: built
        // before signatures existed, or written by an update that could
        // not sign what it committed.
        Some(_) | None => GateAction::Stale,
    }
}

/// Whether `changed` drifted files out of `indexed` may be applied
/// incrementally under a `pct` threshold. A graph that indexed nothing has
/// no incremental state to reuse; a threshold of 0 means "never".
fn incremental_allowed(changed: usize, indexed: usize, pct: u64) -> bool {
    if pct == 0 || indexed == 0 {
        return false;
    }
    (changed as u128) * 100 <= (indexed as u128) * (pct as u128)
}

/// Whether the drift is small enough to refresh while a prompt waits: one a
/// strict op would apply incrementally, and no wider than a HEAD move's.
fn catches_up_inline(delta: &pixel_graph::build::TreeDelta, pct: u64) -> bool {
    let changed = delta.changed_count();
    changed <= HEAD_CATCH_UP_MAX_PATHS && incremental_allowed(changed, delta.indexed_files, pct)
}

/// The `build` and `phases` blocks of a `graph` answer out of the record
/// [`Service::ensure_graph`] returned (`None`: the stored graph was kept).
/// Whatever the build did not spend of `elapsed_ms` went to the check that
/// chose it: the tree walk and hash against the stored signature.
fn graph_build_outcome(built: Option<&Value>, elapsed_ms: u64) -> (Value, Value) {
    let Some(info) = built else {
        return (json!({"mode": "fresh"}), json!({"check_ms": elapsed_ms}));
    };
    let build_ms = info["build_ms"].as_u64().unwrap_or(0);
    let check_ms = elapsed_ms.saturating_sub(build_ms);
    if info["incremental"] == json!(true) {
        return (
            json!({
                "mode": "incremental",
                "changed_files": info["changed_files"],
                "removed_files": info["removed_files"],
            }),
            json!({"check_ms": check_ms, "apply_ms": build_ms}),
        );
    }
    let mut phases = info["stats"]["phases"].clone();
    if let Some(obj) = phases.as_object_mut() {
        obj.insert("check_ms".into(), json!(check_ms));
    } else {
        phases = json!({"check_ms": check_ms});
    }
    (json!({"mode": "full", "reason": info["reason"]}), phases)
}

/// Say, on an answer about the callers of a Rust symbol, that the ones in test
/// code are not in it: the graph holds no symbol for `#[test]` functions and
/// `#[cfg(test)]` modules, so `total_edges` counts none of them and nothing
/// else in the answer says so. Carries the search that finds them.
fn note_unindexed_callers(out: &mut Value, uid: &str) {
    let mut parts = uid.split('#');
    let (Some(path), Some(qualified)) = (parts.next(), parts.next()) else {
        return;
    };
    if !path.ends_with(".rs") {
        return;
    }
    let name = qualified.rsplit("::").next().unwrap_or(qualified);
    if let Some(obj) = out.as_object_mut() {
        obj.insert(
            "callers_not_indexed".into(),
            json!(format!(
                "callers in Rust test code (#[test], #[cfg(test)]) are not in the graph; \
                 list them with: pixel search-content -F '{name}('"
            )),
        );
    }
}

fn merge_build_info(out: &mut Value, built: Option<Value>) {
    if let (Some(info), Some(obj)) = (built, out.as_object_mut()) {
        obj.insert("graph_build".into(), info);
    }
}

/// The file beside the graph database whose `flock` serializes every
/// write to the graph across processes.
const GRAPH_LOCK_FILE: &str = "graph.lock";

/// An exclusive hold on [`GRAPH_LOCK_FILE`] for one graph write: a full
/// rebuild and its swap, an incremental update, a watcher batch. The text
/// index has had `pixel_index::BuildLock` for this; the graph had none, so
/// a `--no-daemon` run beside a live daemon could unlink the daemon's
/// `-wal`/`-shm` and rename a database over the file it was writing
/// (#1104). Released on drop, or by the kernel when the process dies.
struct GraphLock(std::fs::File);

impl GraphLock {
    fn open(db: &Path) -> Result<std::fs::File, String> {
        let path = db.with_file_name(GRAPH_LOCK_FILE);
        pixel_git::nofollow::open_lock(&path)
            .map_err(|error| format!("open graph lock {}: {error}", path.display()))
    }

    /// Wait for the lock: what a graph op does, since it owes a fresh graph.
    fn acquire(db: &Path) -> Result<Self, String> {
        let file = Self::open(db)?;
        fs2::FileExt::lock_exclusive(&file).map_err(|error| format!("lock graph: {error}"))?;
        Ok(Self(file))
    }

    /// Take the lock only if it is free: what a watcher batch does, since
    /// the loop must not wait out another process's rebuild. `None` when it
    /// is held; the next graph op walks the tree and repairs the drift.
    fn try_acquire(db: &Path) -> Option<Self> {
        let file = Self::open(db).ok()?;
        fs2::FileExt::try_lock_exclusive(&file).ok()?;
        Some(Self(file))
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        // The warmer writes under `root`; the store must not be removed while it runs.
        if let Some((stop, handle)) = self.facts_warmer.take() {
            stop.store(true, Ordering::SeqCst);
            let _ = handle.join();
        }
    }
}

impl Drop for GraphLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

fn sqlite_sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn remove_sqlite_sidecars(path: &Path) -> Result<(), String> {
    for sidecar in [sqlite_sidecar(path, "-wal"), sqlite_sidecar(path, "-shm")] {
        match std::fs::remove_file(&sidecar) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("remove {}: {error}", sidecar.display())),
        }
    }
    Ok(())
}

/// The `index.open` block of a status answer: which layer the open reused
/// or rebuilt, and what each one cost.
fn open_timings_json(t: OpenTimings) -> Value {
    json!({
        "base": t.base.as_str(),
        "base_ms": t.base_ms,
        "delta": t.delta.as_str(),
        "delta_ms": t.delta_ms,
        "overlay_ms": t.overlay_ms,
        "overlay_files": t.overlay_files,
    })
}

fn remove_sqlite_files(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("remove {}: {error}", path.display())),
    }
    remove_sqlite_sidecars(path)
}

// ---------------------------------------------------------------------------
// bridge — the ONLY place that calls concurrently-developed crate APIs.
// Each fn is one call deep so contract drift is a one-line fix.
// ---------------------------------------------------------------------------

mod bridge {
    use super::{Value, es, to_val};
    use pixel_graph::GraphStore;
    use std::path::Path;

    /// Neutral mirror of `pixel_context::ContextItem`.
    #[derive(Clone)]
    pub struct Item {
        pub name: String,
        pub kind: String,
        pub path: String,
        pub start_line: u32,
        pub end_line: u32,
        pub sig: String,
        pub snippet: String,
        /// Content-anchored crux lines, each `(line_number, trimmed_text)`
        /// (P2·3). Empty when none were extracted.
        pub crux: Vec<(u32, String)>,
        /// True when `snippet` stops before `end_line`.
        pub snippet_cut: bool,
    }

    pub fn build_graph(root: &Path, db: &Path) -> Result<Value, String> {
        let s = pixel_graph::build::build_graph(root, db).map_err(es)?;
        let p = &s.phases;
        Ok(serde_json::json!({
            "files": s.files,
            "symbols": s.symbols,
            "edges": s.edges,
            "unresolved": s.unresolved,
            "drifted": s.drifted,
            "elapsed_ms": s.elapsed_ms as u64,
            "phases": {
                "collect_ms": p.collect_ms,
                "extract_ms": p.extract_ms,
                "store_ms": p.store_ms,
                "concepts_ms": p.concepts_ms,
                "imports_ms": p.imports_ms,
                "resolve_calls_ms": p.resolve_calls_ms,
                "resolve_references_ms": p.resolve_references_ms,
                "verify_ms": p.verify_ms,
                "peak_rss_kb": p.peak_rss_kb,
            },
        }))
    }

    /// One walk of `root`: freshness verdict plus the files that drifted
    /// from the on-disk graph. `None` when the db has no signature to trust.
    /// [`pixel_graph::build::tree_delta`] backed by the daemon's per-file
    /// stat→hash memo: same
    /// delta, but unchanged files are not re-read or re-hashed.
    pub fn tree_delta_cached(
        root: &Path,
        db: &Path,
        cache: &mut pixel_graph::build::TreeHashCache,
    ) -> Result<Option<pixel_graph::build::TreeDelta>, String> {
        pixel_graph::build::tree_delta_cached(root, db, cache).map_err(es)
    }

    /// Re-extract the drifted files only and publish the delta's signature.
    pub fn apply_tree_delta(
        root: &Path,
        db: &Path,
        delta: &pixel_graph::build::TreeDelta,
    ) -> Result<(), String> {
        pixel_graph::build::apply_tree_delta(root, db, delta).map_err(es)
    }

    /// The same for a debounced batch of watcher events, reusing the
    /// caller's stat memo: a batch re-reads only the files whose stat moved
    /// since the last walk. `before_commit` runs right before the rows
    /// become visible to other connections.
    pub fn update_files_gated(
        root: &Path,
        db: &Path,
        files: &[(&str, bool)],
        cache: &mut pixel_graph::build::TreeHashCache,
        before_commit: &mut dyn FnMut(),
    ) -> Result<pixel_graph::build::Publication, String> {
        pixel_graph::build::update_files_gated(root, db, files, cache, before_commit).map_err(es)
    }

    pub fn impact(
        store: &GraphStore,
        uid: &str,
        direction: &str,
        depth: u32,
    ) -> Result<Value, String> {
        use pixel_graph::impact::{Direction, impact};
        let dir = if direction == "downstream" {
            Direction::Downstream
        } else {
            Direction::Upstream
        };
        // The previous 50-per-depth (150 total) could hit ~75KB+ with
        // process lists, more than an agent needs from an impact scan.
        let mut out = impact(store, uid, dir, depth, super::IMPACT_LIMIT_PER_DEPTH)
            .map(to_val)
            .map_err(es)?;
        if direction != "downstream" {
            super::note_unindexed_callers(&mut out, uid);
        }
        Ok(out)
    }

    pub fn trace(store: &GraphStore, from_uid: &str, to_uid: &str) -> Result<Value, String> {
        pixel_graph::trace::trace(store, from_uid, to_uid, 8)
            .map(to_val)
            .map_err(es)
    }

    pub fn processes(store: &mut GraphStore, offset: usize) -> Result<Value, String> {
        use pixel_graph::process;
        const PROCESS_LIMIT: usize = 5;
        const STEP_LIMIT: usize = 10;
        let (listed, persisted_total) =
            process::list(store, PROCESS_LIMIT, STEP_LIMIT, offset).map_err(es)?;
        let (mut v, total_processes) = if persisted_total == 0 {
            const DISCOVERY_LIMIT: usize = 100;
            let discovered = process::discover(store, 6, 3, 3, DISCOVERY_LIMIT).map_err(es)?;
            let total = discovered.len();
            (
                discovered
                    .into_iter()
                    .skip(offset)
                    .take(PROCESS_LIMIT)
                    .collect(),
                total,
            )
        } else {
            (listed, persisted_total)
        };
        v.truncate(PROCESS_LIMIT);
        let mut steps_truncated = v
            .iter()
            .any(|summary| summary.step_count as usize > STEP_LIMIT);
        for summary in &mut v {
            if summary.steps.len() > STEP_LIMIT {
                summary.steps.truncate(STEP_LIMIT);
                steps_truncated = true;
            }
        }
        let returned_processes = v.len();
        let has_more = super::page_has_more(offset, returned_processes, total_processes);
        Ok(serde_json::json!({
            "list-flows": to_val(v),
            "total_processes": total_processes,
            "returned_processes": returned_processes,
            "process_limit": PROCESS_LIMIT,
            "step_limit": STEP_LIMIT,
            "offset": offset,
            "next_offset": has_more.then_some(offset.saturating_add(returned_processes)),
            "truncated": has_more || steps_truncated,
        }))
    }

    pub fn clusters(store: &mut GraphStore, offset: usize) -> Result<Value, String> {
        use pixel_graph::cluster;
        const CLUSTER_LIMIT: usize = 50;
        let (listed, persisted_total) = cluster::list(store, CLUSTER_LIMIT, offset).map_err(es)?;
        let (mut v, total_clusters) = if persisted_total == 0 {
            let computed = cluster::compute(store).map_err(es)?;
            let total = computed.len();
            (
                computed
                    .into_iter()
                    .skip(offset)
                    .take(CLUSTER_LIMIT)
                    .collect(),
                total,
            )
        } else {
            (listed, persisted_total)
        };
        v.truncate(CLUSTER_LIMIT);
        let returned_clusters = v.len();
        let has_more = super::page_has_more(offset, returned_clusters, total_clusters);
        Ok(serde_json::json!({
            "list-areas": to_val(v),
            "total_clusters": total_clusters,
            "returned_clusters": returned_clusters,
            "cluster_limit": CLUSTER_LIMIT,
            "offset": offset,
            "next_offset": has_more.then_some(offset.saturating_add(returned_clusters)),
            "truncated": has_more,
        }))
    }

    pub fn changes(
        store: &GraphStore,
        root: &Path,
        base: Option<&str>,
        include_tests: bool,
    ) -> Result<Value, String> {
        let report = pixel_graph::changes::detect(store, root, base, include_tests).map_err(es)?;
        // These lists stay incomplete even on the last page. Name them
        // separately from the symbol/process/consumer pagination warning.
        let mut caps = Vec::new();
        if report.uncovered_lower_bound {
            caps.push("uncovered_changes incomplete (range cap or unexamined base)".to_string());
        }
        if let Some(warning) = &report.test_reads_warning {
            caps.push(warning.to_owned());
        }
        if report.lost_uses_capped {
            caps.push(pixel_graph::changes::LOST_USE_CAP.into());
        }
        if let Some(cap) = report.test_cap() {
            caps.push(cap);
        }
        let mut out = to_val(report);
        out["caps"] = serde_json::json!(caps);
        Ok(out)
    }

    /// The deterministic review verdict, findings included.
    /// As with `changes`, pixel-graph owns the rule semantics.
    pub fn review(store: &GraphStore, root: &Path, base: Option<&str>) -> Result<Value, String> {
        pixel_graph::review::review(store, root, base)
            .map(to_val)
            .map_err(es)
    }

    /// A budget-fitted context rendering and how much of it was kept.
    #[derive(Debug, Default)]
    pub struct Rendered {
        pub text: String,
        /// The target's form, then the layers its neighbours got
        /// (`L2+L1/L0`: target body, neighbours mixing signatures and names).
        pub layer: String,
        /// Items the budget could not hold even as a name.
        pub omitted: usize,
        /// True when the target's body is not shown whole: cut excerpt,
        /// crux lines instead of the body, or no body at all.
        pub target_condensed: bool,
    }

    impl Rendered {
        /// True unless the target's whole body is shown and no neighbour
        /// was left out or shown as less than its body.
        pub fn is_partial(&self) -> bool {
            self.layer != "L2" || self.omitted > 0 || self.target_condensed
        }
    }

    /// `target` followed by the distinct layers the neighbours got, richest first.
    fn layer_label(target: &str, neighbors: &[Option<pixel_context::Layer>]) -> String {
        let mut present: Vec<pixel_context::Layer> = neighbors.iter().flatten().copied().collect();
        present.sort_unstable_by(|a, b| b.cmp(a));
        present.dedup();
        if present.is_empty() {
            return target.to_owned();
        }
        let names: Vec<&str> = present.iter().map(|layer| layer.as_str()).collect();
        format!("{target}+{}", names.join("/"))
    }

    /// Budget-fitted text rendering via pixel-context: the target's body
    /// first, else its crux lines, else everything by priority without
    /// bodies; neighbours each get the richest layer the rest holds, up to
    /// a signature, and the ones left out are named.
    pub fn render_context(items: &[Item], budget_tokens: usize) -> Rendered {
        use pixel_context::{ContextItem, Layer, estimate_tokens, fit_items, render, render_crux};
        let mapped: Vec<ContextItem> = items
            .iter()
            .map(|i| ContextItem {
                name: i.name.clone(),
                kind: i.kind.clone(),
                path: i.path.clone(),
                start_line: i.start_line,
                end_line: i.end_line,
                sig: i.sig.clone(),
                snippet: i.snippet.clone(),
                crux: i.crux.clone(),
                snippet_cut: i.snippet_cut,
            })
            .collect();
        let Some((target, neighbors)) = mapped.split_first() else {
            return Rendered::default();
        };
        let body = render(std::slice::from_ref(target), Layer::L2);
        let body_tokens = estimate_tokens(&body);
        if body_tokens <= budget_tokens {
            let fit = fit_items(neighbors, budget_tokens - body_tokens, Layer::L1);
            return Rendered {
                layer: layer_label("L2", &fit.layers),
                omitted: fit.omitted(),
                text: format!("{body}{}", fit.text),
                target_condensed: target.snippet_cut,
            };
        }
        // P2·3 distilled-body fallback: when the target's L2 body exceeds
        // the budget, its crux lines (guards, mutations, early bails —
        // content-anchored, so still right when the file moved) carry the
        // logic at a fraction of the span's cost. Try sig + crux before
        // degrading to signatures-only.
        if !target.crux.is_empty() {
            let mut distilled = render(std::slice::from_ref(target), Layer::L1);
            let crux: Vec<(u32, &str)> = target
                .crux
                .iter()
                .map(|(line, text)| (*line, text.as_str()))
                .collect();
            render_crux(&mut distilled, &crux);
            let distilled_tokens = estimate_tokens(&distilled);
            if distilled_tokens <= budget_tokens {
                let fit = fit_items(neighbors, budget_tokens - distilled_tokens, Layer::L1);
                return Rendered {
                    layer: layer_label("L1+crux", &fit.layers),
                    omitted: fit.omitted(),
                    text: format!("{distilled}{}", fit.text),
                    target_condensed: true,
                };
            }
        }
        let fit = fit_items(&mapped, budget_tokens, Layer::L1);
        let target_layer = fit.layers[0].map_or("elided", Layer::as_str);
        Rendered {
            layer: layer_label(target_layer, &fit.layers[1..]),
            omitted: fit.omitted(),
            text: fit.text,
            target_condensed: true,
        }
    }
}

fn to_val<T: Serialize>(t: T) -> Value {
    serde_json::to_value(t).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
// ranked search — `--scope code` reranking via pixel-rank's RRF
// ---------------------------------------------------------------------------

/// Rerank search matches by file-level signals WITHOUT changing the hit set.
///
/// The hit set (set of (path, line) pairs from the index) is preserved
/// exactly — only the order changes. Per PLAN.md's M1 gate: "identical hit
/// sets; order may differ deliberately due to ranking."
///
/// Signals (same RRF family as `targets`, K=60):
/// - **Filename**: a word of the search pattern appears in the file's
///   basename (per-word via `split_ident_words`, so "gain ledger" matches
///   `ledger.ts`). Weight 3.0 (matches `targets`'s filename signal).
/// - **Symbol**: the search pattern matches a symbol name in that file
///   (via the graph, if available). Weight 2.5.
/// - **Content density**: files with more matches rank higher. Weight 1.5.
/// - **Graph adjacency** (S4): matched files graph-adjacent to sibling
///   symbol-match files rank higher (only reorders existing matches). 1.0.
/// - **Cluster co-membership** (S5): matched files sharing a functional
///   cluster with a symbol-match file rank higher (reorders only). 0.5.
///
/// Files are ranked by fused RRF score; within a file, matches keep their
/// original line-number order (stable, deterministic). Graph failure
/// degrades to filename + content density only (same graceful-degradation
/// pattern as `op_targets`).
/// Tokenize free text into comparable words for the BM25 content channel.
///
/// `split_ident_words` is an IDENTIFIER splitter: it breaks on `_ - . : #`
/// and camelCase humps only. Applied to a raw regex pattern or a line of
/// source it yields one giant token — `"index|disambiguation"` stays whole,
/// and `"let index = compute(index);"` becomes a single word — so every term
/// frequency comes out zero. BM25 needs real text tokens, so split on any
/// non-alphanumeric boundary FIRST, then hand each run to the identifier
/// splitter so `snake_case` and `camelCase` still separate.
///
/// Used for both BM25 query terms and matched-line text.
fn tokenize_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|run| !run.is_empty())
        .flat_map(pixel_graph::split_ident_words)
        .map(|w| w.to_lowercase())
        .filter(|w| !w.is_empty())
        .collect()
}

/// Split conversational words and alternatives without inventing identifier
/// terms from regex escape letters (for example the `b` in `\bimports\b`).
/// Complex regex syntax stays attached, as with the original identifier splitter.
fn search_signal_words(pattern: &str) -> Vec<String> {
    pattern
        .split(|c: char| c.is_whitespace() || c == '|')
        .flat_map(pixel_graph::split_ident_words)
        .map(|word| word.to_lowercase())
        .filter(|word| !word.is_empty())
        .collect()
}

fn rank_search_matches(
    matches: &[pixel_index::verify::MatchLine],
    pattern: &str,
    graph: &Option<GraphStore>,
    semantic_rank: Option<&[String]>,
) -> Vec<pixel_index::verify::MatchLine> {
    use std::collections::BTreeMap;

    // Group matches by file, preserving within-file line order.
    let mut by_file: BTreeMap<String, Vec<pixel_index::verify::MatchLine>> = BTreeMap::new();
    for m in matches {
        by_file.entry(m.path.clone()).or_default().push(m.clone());
    }
    let files: Vec<String> = by_file.keys().cloned().collect();
    if files.is_empty() {
        return Vec::new();
    }

    // --- Signal 1: per-word filename match ---
    // Split the pattern into identifier words; a file whose basename contains
    // any of those words ranks by how many distinct words match. This fixes
    // S1: "gain ledger" now matches `ledger.ts` (the word "ledger" is a
    // basename component), whereas whole-pattern basename containment
    // (`basename.contains("gain ledger")`) matched nothing. Within a tier, a
    // shorter/more-specific basename outranks a longer one (Bug 4: previously
    // sorted by length DESCENDING, so the longest matching filename won).
    let words = search_signal_words(pattern);
    let mut filename_rank: Vec<(String, usize)> = files
        .iter()
        .filter_map(|f| {
            let basename = std::path::Path::new(f)
                .file_name()
                .map_or_default(|s| s.to_string_lossy().to_lowercase());
            let matched = words
                .iter()
                .filter(|w| !w.is_empty() && basename.contains(w.as_str()))
                .count();
            if matched > 0 {
                Some((f.clone(), matched))
            } else {
                None
            }
        })
        .collect();
    filename_rank.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| {
                std::path::Path::new(&a.0)
                    .file_name()
                    .map_or(0, |s| s.to_string_lossy().len())
                    .cmp(
                        &std::path::Path::new(&b.0)
                            .file_name()
                            .map_or(0, |s| s.to_string_lossy().len()),
                    )
            })
            .then_with(|| a.0.cmp(&b.0))
    });

    // --- Signal 2: symbol match (graph, if available) ---
    let pat_lower = pattern.to_lowercase();
    let symbol_rank: Vec<String> = if let Some(store) = graph {
        // For each file, check if any symbol name contains the pattern.
        let mut hits: Vec<(String, usize)> = files
            .iter()
            .filter_map(|f| {
                let file = store.file_by_path(f).ok().flatten()?;
                let syms = store.symbols_in_file(file.id).ok()?;
                let count = syms
                    .iter()
                    .filter(|s| {
                        let name_lc = s.name.to_lowercase();
                        name_lc.contains(&pat_lower)
                    })
                    .count();
                if count > 0 {
                    Some((f.clone(), count))
                } else {
                    None
                }
            })
            .collect();
        hits.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        hits.into_iter().map(|(f, _)| f).collect()
    } else {
        Vec::new()
    };

    // --- Signal 4 & 5 (graph): graph-adjacency and cluster co-membership ---
    // Same RRF family as `targets`'s S4/S5, but restricted to the matched
    // set: search is a LITERAL contract, so graph evidence may only REORDER
    // files that already have content matches — never introduce new files.
    // Seeds are the matched files' symbol-name hits, so a file that both
    // contains a match and is graph-adjacent to a sibling match file (or
    // shares a functional cluster with it) ranks higher.
    let (graph_rank, cluster_rank): (Vec<String>, Vec<String>) = if let Some(store) = graph {
        use pixel_graph::targets as graph_targets_th;
        let matched: HashSet<&str> = files.iter().map(String::as_str).collect();
        let kw = search_signal_words(pattern);
        let matched_sym_ids: Vec<i64> = graph_targets_th::symbol_hits(store, &kw, &[])
            .ok()
            .into_iter()
            .flatten()
            .filter(|h| matched.contains(h.path.as_str()))
            .flat_map(|h| h.symbols.into_iter().map(|(s, _)| s.id))
            .collect();
        if matched_sym_ids.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let neighbor: Vec<String> = graph_targets_th::neighbor_files(store, &matched_sym_ids)
                .unwrap_or_default()
                .into_iter()
                .map(|(p, _)| p)
                .filter(|p| matched.contains(p.as_str()))
                .collect();
            let cluster: Vec<String> =
                graph_targets_th::cluster_co_files(store, &matched_sym_ids, &kw)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(p, _)| p)
                    .filter(|p| matched.contains(p.as_str()))
                    .collect();
            (neighbor, cluster)
        }
    } else {
        (Vec::new(), Vec::new())
    };

    // --- Signal 3: content relevance (BM25 over the matched pool) ---
    // Was: raw match count per file. Raw counts have none of BM25's three
    // properties — a long file matching a common term 200 times buried a
    // short file matching the rare term 3 times. BM25 adds IDF, TF
    // saturation and length normalization over the SAME matched pool, so
    // this still only reorders candidates that already matched.
    //
    // tf/len are measured over each file's MATCHED LINES (the evidence we
    // actually retrieved), not whole file contents — reading full files at
    // query time would break the latency contract. Tokenization reuses
    // `split_ident_words`, the same splitter applied to the query, so
    // camelCase/snake_case segments line up on both sides.
    let mut density_rank: Vec<(String, usize)> = files
        .iter()
        .map(|f| (f.clone(), by_file.get(f).map_or(0, Vec::len)))
        .collect();
    density_rank.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let bm25_terms: Vec<String> = {
        let mut seen: HashSet<String> = HashSet::default();
        tokenize_words(pattern)
            .into_iter()
            .filter(|w| seen.insert(w.clone()))
            .collect()
    };
    let bm25_docs: Vec<pixel_rank::Bm25Doc> = files
        .iter()
        .map(|f| {
            let mut term_freqs = vec![0u32; bm25_terms.len()];
            let mut len: u32 = 0;
            for m in by_file.get(f).map_or(&[][..], Vec::as_slice) {
                for tok in tokenize_words(&m.line) {
                    len = len.saturating_add(1);
                    if let Some(j) = bm25_terms.iter().position(|t| *t == tok) {
                        term_freqs[j] = term_freqs[j].saturating_add(1);
                    }
                }
            }
            pixel_rank::Bm25Doc {
                path: f.clone(),
                term_freqs,
                len,
            }
        })
        .collect();
    // Fall back to raw density when BM25 has no usable signal — e.g. a regex
    // pattern with no identifier words, or one whose words never appear
    // literally in the matched lines. Never emit an arbitrary path order.
    let content_rank: Vec<String> = pixel_rank::bm25_rank(&bm25_terms, &bm25_docs)
        .unwrap_or_else(|| density_rank.iter().map(|(f, _)| f.clone()).collect());

    // --- RRF fusion (K=60, same as targets) ---
    // Phase 1c: use the shared `pixel_rank::rrf_fuse` primitive instead of a
    // third independent reimplementation of weighted RRF. The weights are
    // pixel-rank's own pub constants, so a drift here can no longer silently
    // desync search ranking from `targets` ranking.
    //
    // Precision 1: the semantic channel (S6) is fused only when the caller
    // passed a semantic ranking (`scope: "hybrid"` and the model was warm).
    // It uses `W_SEMANTIC` — stronger than content density, weaker than
    // filename/symbol. When absent, the fusion is identical to the 5-channel
    // path (no latency regression, no behavior change for `scope: "code"`).
    let s1: Vec<String> = filename_rank.iter().map(|(f, _)| f.clone()).collect();
    let s2: Vec<String> = symbol_rank;
    let s3: Vec<String> = content_rank;

    let mut lists: Vec<(&[String], f64)> = vec![
        (&s1, pixel_rank::W_FILENAME),
        (&s2, pixel_rank::W_SYMBOL),
        (&s3, pixel_rank::W_CONTENT),
        (&graph_rank, pixel_rank::W_GRAPH),
        (&cluster_rank, pixel_rank::W_CLUSTER),
    ];
    if let Some(sem) = semantic_rank {
        lists.push((sem, pixel_rank::W_SEMANTIC));
    }

    let mut file_order = pixel_rank::rrf_fuse(&lists, pixel_rank::RRF_K);

    // Preserve the full hit set: files with no signal still appear (score
    // 0.0), sorted by path — matching the pre-fusion behavior where every
    // file in the pool was emitted.
    let fused_set: HashSet<&str> = file_order.iter().map(|(p, _)| p.as_str()).collect();
    let mut rest: Vec<String> = files
        .iter()
        .filter(|f| !fused_set.contains(f.as_str()))
        .cloned()
        .collect();
    rest.sort();
    for f in rest {
        file_order.push((f, 0.0));
    }

    // Emit matches in file order, preserving within-file line order.
    let mut out: Vec<pixel_index::verify::MatchLine> = Vec::with_capacity(matches.len());
    for (f, _) in file_order {
        if let Some(file_matches) = by_file.remove(&f) {
            out.extend(file_matches);
        }
    }
    out
}

fn es<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// Cosine similarity between two embedding vectors (defensive normalize).
fn cosine_sim(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na * nb).sqrt();
    if denom > 0.0 { dot / denom } else { 0.0 }
}

/// The environment variable that lets a `--scope hybrid` search download
/// the code embedding model in the background: `1` or `true`, read by the
/// process that serves the search (the daemon keeps the environment it was
/// started with). Unset, a search never makes a network request.
const EMBED_DOWNLOAD_ENV: &str = "PIXEL_EMBED_DOWNLOAD";

/// What a `--scope hybrid` search tells the user, once, when the code
/// embedding model is not cached and no download was opted into.
const EMBEDDER_HINT: &str = "pixel: semantic channel unavailable — the code embedding model minishlab/potion-code-16M-v2 is not cached, and a search downloads it only on opt-in. \
Start pixel (and its daemon: `pixel daemon stop` first) with PIXEL_EMBED_DOWNLOAD=1 to fetch it from Hugging Face in the background. \
Degrading to `code` ranking.";

/// Whether [`EMBED_DOWNLOAD_ENV`]'s value opts into the background download.
fn embed_download_opted_in(value: Option<&str>) -> bool {
    matches!(value, Some("1" | "true"))
}

/// What [`Service::ensure_embedder`] does about the code embedding model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmbedderStep {
    /// The model is cached: load it from disk.
    Load,
    /// Not cached, not opted in, not said yet: print [`EMBEDDER_HINT`].
    Hint,
    /// Not cached and opted in, not started yet: download in the background.
    Download,
    /// Not cached, already hinted or downloading: rank without it.
    Degrade,
}

/// The step for a model that is `cached` or not, once the hint or the
/// download already happened (`hinted`), with the download `opted_in` or not.
fn embedder_step(cached: bool, hinted: bool, opted_in: bool) -> EmbedderStep {
    match (cached, hinted, opted_in) {
        (true, _, _) => EmbedderStep::Load,
        (false, true, _) => EmbedderStep::Degrade,
        (false, false, false) => EmbedderStep::Hint,
        (false, false, true) => EmbedderStep::Download,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pixel_graph::SymbolKind;
    use pixel_graph::Tier;
    use pixel_graph::concept_resolve::{RankedCandidate, Reranker, SignalBundle};
    use pixel_index::verify::MatchLine;
    use std::path::PathBuf;

    struct CodeTestEmbedder;

    impl Embedder for CodeTestEmbedder {
        fn model_id(&self) -> &str {
            CODE_SEARCH_MODEL_REPO
        }
        fn dims(&self) -> usize {
            1
        }
        fn embed_batch(
            &mut self,
            texts: &[&str],
            _kind: EmbedKind,
        ) -> Result<Vec<Vec<f32>>, String> {
            Ok(texts.iter().map(|_| vec![1.0]).collect())
        }
    }

    fn finish_code_download(service: &mut Service) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while service
            .embedder_download
            .as_ref()
            .is_some_and(|job| !job.is_finished())
        {
            assert!(Instant::now() < deadline, "fixture download did not finish");
            std::thread::yield_now();
        }
    }

    #[test]
    fn hybrid_should_load_a_model_cached_after_its_hint_without_restarting() {
        let (_scratch, root) = login_repo("hybrid-late-cache");
        let mut service = Service::open(&root).unwrap();
        service.ensure_embedder_with(false, false, |_| {
            panic!("a search must not download without opt-in")
        });
        assert!(service.embedder_hinted);
        assert!(!service.embedder_unavailable);
        service.ensure_embedder_with(true, false, |download| {
            assert!(!download, "a cached model must load offline");
            Ok(Box::new(CodeTestEmbedder))
        });
        let status = service.op_status().unwrap();
        assert_eq!(status["embedding"]["model"], CODE_SEARCH_MODEL_REPO);
        assert_eq!(status["embedding"]["embedder_resident"], true);
        assert_eq!(status["embedding"]["semantic_searches"], 0);
        let matches = vec![MatchLine {
            path: "login.rs".into(),
            line_number: 1,
            line: "login".into(),
        }];
        assert_eq!(
            service.semantic_rank_for_search(&matches, "login"),
            Some(vec!["login.rs".into()])
        );
        assert_eq!(
            service.op_status().unwrap()["embedding"]["semantic_searches"],
            1
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hybrid_should_report_failed_download_in_status_once_and_allow_external_recovery() {
        let (_scratch, root) = login_repo("hybrid-download-error");
        let mut service = Service::open(&root).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        service.ensure_embedder_with(false, true, move |download| {
            assert!(download);
            wait.recv_timeout(Duration::from_secs(2)).unwrap();
            Err("fixture hub rejected download".into())
        });
        assert_eq!(
            service.op_status().unwrap()["embedding"]["downloading"],
            true
        );
        service.ensure_embedder_with(false, true, |_| panic!("must not start a second download"));
        release.send(()).unwrap();
        finish_code_download(&mut service);
        let status = service.op_status().unwrap();
        assert_eq!(
            status["embedding"]["error"],
            "fixture hub rejected download"
        );
        assert_eq!(status["embedding"]["downloading"], false);
        assert_eq!(status["embedding"]["embedder_resident"], false);
        service.ensure_embedder_with(false, true, |_| {
            panic!("a failed download must not be retried on every request")
        });
        assert_eq!(
            service.op_status().unwrap()["embedding"]["error"],
            "fixture hub rejected download"
        );
        service.ensure_embedder_with(true, false, |_| Ok(Box::new(CodeTestEmbedder)));
        assert_eq!(
            service.op_status().unwrap()["embedding"]["error"],
            Value::Null
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hybrid_should_load_after_background_download_and_report_a_corrupt_cache() {
        let (_scratch, root) = login_repo("hybrid-download-ready");
        let mut service = Service::open(&root).unwrap();
        service.ensure_embedder_with(false, true, |download| {
            assert!(download);
            Ok(Box::new(CodeTestEmbedder))
        });
        finish_code_download(&mut service);
        service.ensure_embedder_with(true, false, |download| {
            assert!(!download);
            Ok(Box::new(CodeTestEmbedder))
        });
        assert_eq!(
            service.op_status().unwrap()["embedding"]["resident_model"],
            CODE_SEARCH_MODEL_REPO
        );
        let mut service = Service::open(&root).unwrap();
        service.ensure_embedder_with(true, false, |_| Err("fixture corrupt weights".into()));
        let status = service.op_status().unwrap();
        assert_eq!(status["embedding"]["error"], "fixture corrupt weights");
        assert_eq!(status["embedding"]["downloading"], false);
        service.ensure_embedder_with(true, false, |_| {
            panic!("corrupt caches must not be reopened every request")
        });
        assert_eq!(
            service.op_status().unwrap()["embedding"]["embedder_resident"],
            false
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn embedder_step_should_download_only_when_opted_in() {
        for opted_in in [false, true] {
            assert_eq!(embedder_step(true, false, opted_in), EmbedderStep::Load);
            assert_eq!(embedder_step(true, true, opted_in), EmbedderStep::Load);
            assert_eq!(embedder_step(false, true, opted_in), EmbedderStep::Degrade);
        }
        assert_eq!(embedder_step(false, false, false), EmbedderStep::Hint);
        assert_eq!(embedder_step(false, false, true), EmbedderStep::Download);
        assert!(
            EMBEDDER_HINT.contains("downloads it only on opt-in")
                && EMBEDDER_HINT.contains("PIXEL_EMBED_DOWNLOAD=1")
                && EMBEDDER_HINT.contains(CODE_SEARCH_MODEL_REPO),
            "{EMBEDDER_HINT}"
        );
    }

    #[test]
    fn embed_download_should_be_opted_in_only_by_one_or_true() {
        assert!(embed_download_opted_in(Some("1")));
        assert!(embed_download_opted_in(Some("true")));
        for value in [None, Some(""), Some("0"), Some("false"), Some("yes")] {
            assert!(!embed_download_opted_in(value), "{value:?}");
        }
    }

    #[test]
    fn read_plane_shares_index_and_observes_published_refresh() {
        let (_scratch, root) = tmpdir("read-plane-shared");
        std::fs::write(root.join("app.rs"), "fn initial_name() {}\n").unwrap();
        let mut writer = Service::open(&root).unwrap();
        let mut first = writer.read_replica();
        let mut second = writer.read_replica();
        assert!(Arc::ptr_eq(&writer.index, &first.index));
        assert!(Arc::ptr_eq(&first.index, &second.index));
        let (before, result) = first.read_evidence("search", "initial_name", 8);
        assert!(result.unwrap().to_string().contains("initial_name"));
        std::fs::write(root.join("app.rs"), "fn updated_name() {}\n").unwrap();
        writer.refresh_file("app.rs");
        let (after, result) = second.read_evidence("search", "updated_name", 8);
        assert!(after.generation > before.generation);
        assert!(result.unwrap().to_string().contains("updated_name"));
        writer.publication.write().unwrap().healthy = false;
        assert!(first.read_evidence("search", "updated_name", 8).1.is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn publication_outcomes_advance_the_generation_and_track_the_graph() {
        let mut state = Publication {
            generation: 7,
            healthy: false,
            graph_lagging: false,
        };
        state.publish_after_failure();
        assert_eq!(
            (state.generation, state.healthy, state.graph_lagging),
            (8, true, true),
            "a failed write still publishes, with the graph marked lagging"
        );
        state.healthy = false;
        state.publish();
        assert_eq!(
            (state.generation, state.healthy, state.graph_lagging),
            (9, true, true),
            "an index-only write cannot vouch for a lagging graph"
        );
        state.publish_fresh_graph();
        assert_eq!(
            (state.generation, state.healthy, state.graph_lagging),
            (10, true, false)
        );
    }

    fn search_request(pattern: &str) -> Request {
        Request::Search {
            pattern: pattern.into(),
            json: false,
            limit: None,
            offset: None,
            paths: None,
            scope: None,
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        }
    }

    /// A replica answers a read-plane op from the published generation and
    /// gives back everything else to the writer: a write-plane op, a read on
    /// the writer itself, a repository whose graph is not built yet, and a
    /// graph that lags the index (#1150).
    #[test]
    fn read_answer_should_serve_only_read_ops_from_a_published_graph() {
        let (_scratch, root) = login_repo("read-answer");
        let mut writer = Service::open(&root).unwrap();
        let mut cold = writer.read_replica();
        assert!(
            cold.read_answer(&search_request("login"), &|| None)
                .is_none(),
            "no graph on disk: the writer builds it"
        );
        writer.ensure_graph().unwrap();
        // The writer's own answer publishes the snapshot replicas attach.
        assert!(writer.handle(search_request("login")).ok);
        let mut reader = writer.read_replica();

        let found = reader
            .read_answer(&search_request("login"), &|| None)
            .expect("a read-plane op");
        assert!(found.ok, "{found:?}");
        assert!(found.data().to_string().contains("login.rs"), "{found:?}");
        assert!(reader.read_answer(&Request::Status {}, &|| None).is_none());
        assert!(
            writer
                .read_answer(&search_request("login"), &|| None)
                .is_none(),
            "only a replica answers on the read plane"
        );

        std::fs::write(root.join("login.rs"), "pub fn login_v2() {}\n").unwrap();
        writer.refresh_file("login.rs");
        assert!(writer.handle(search_request("login_v2")).ok);
        let fresh = reader
            .read_answer(&search_request("login_v2"), &|| None)
            .expect("next generation");
        assert!(fresh.data().to_string().contains("login_v2"), "{fresh:?}");

        writer.publication.write_or_recover().graph_lagging = true;
        assert!(
            reader
                .read_answer(&search_request("login_v2"), &|| None)
                .is_none(),
            "a lagging graph sends the read to the writer, which repairs it"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A replica's answer carries the snapshot the writer published with
    /// the generation it read, and the replica runs no git for it; with no
    /// snapshot for that generation (a HEAD move or repository write), the
    /// read goes back to the writer (#1151). Watcher batches publish their own.
    #[test]
    fn a_replica_should_attach_the_published_snapshot_and_run_no_git() {
        let (_scratch, root) = login_repo("published-snapshot");
        let mut writer = Service::open(&root).unwrap();
        writer.ensure_graph().unwrap();
        let mut reader = writer.read_replica();
        assert!(
            reader
                .read_answer(&search_request("login"), &|| None)
                .is_none(),
            "nothing published yet"
        );

        let written = writer.handle(search_request("login"));
        let published = writer.published_snapshot.read_or_recover().clone().unwrap();
        assert_eq!(published.generation, writer.publication_generation());
        assert_eq!(Some(&published.snapshot), written.snapshot.as_ref());
        assert!(published.snapshot.head.is_some(), "{published:?}");

        let read = reader
            .read_answer(&search_request("login"), &|| None)
            .unwrap();
        assert_eq!(read.snapshot, Some(published.snapshot.clone()));
        assert_eq!(reader.git_state.lookups, 0, "a replica spawned git");

        // A watcher batch publishes its snapshot with the new generation;
        // no writer request is needed before a replica can answer.
        std::fs::write(root.join("login.rs"), "pub fn login_v3() {}\n").unwrap();
        writer.refresh_file("login.rs");
        assert_eq!(
            reader
                .read_answer(&search_request("login_v3"), &|| None)
                .expect("the batch published its snapshot")
                .snapshot
                .and_then(|s| s.dirty_count),
            Some(1)
        );
        let next = reader
            .read_answer(&search_request("login_v3"), &|| None)
            .unwrap();
        assert_eq!(next.snapshot.and_then(|s| s.dirty_count), Some(1));

        // A HEAD move unpublishes it.
        writer.note_git_moved();
        assert!(writer.published_snapshot.read_or_recover().is_none());
        assert!(
            reader
                .read_answer(&search_request("login_v3"), &|| None)
                .is_none()
        );
        assert_eq!(reader.git_state.lookups, 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A repository write publishes the snapshot of the generation readers
    /// see before it runs, and withdraws it afterwards, success or not.
    #[test]
    fn a_repo_write_should_publish_before_and_withdraw_after() {
        let (_scratch, root) = login_repo("repo-write-snapshot");
        let mut writer = Service::open(&root).unwrap();
        let generation = writer.publication_generation();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let shared = Arc::clone(&writer.published_snapshot);
        let watcher = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if let Some(published) = shared.read_or_recover().clone() {
                    let _ = seen_tx.send(published);
                    return;
                }
                std::thread::yield_now();
            }
        });
        // A remote that does not exist: the sync fails, after the snapshot
        // the replicas would read while it ran was published.
        let synced = writer.handle(Request::Sync {
            remote: "nowhere".into(),
            refspec: None,
        });
        watcher.join().unwrap();
        let seen = seen_rx
            .try_recv()
            .expect("a snapshot was published before the sync");
        assert_eq!(seen.generation, generation);
        assert!(!synced.ok, "{synced:?}");
        assert!(
            writer.published_snapshot.read_or_recover().is_none(),
            "withdrawn after the write"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A watcher batch held open inside its graph transaction, right before
    /// it swaps, leaves the published generation readable: a replica answers
    /// within a second, from the index and the rows of before the edit, under
    /// the generation it read. Once the batch swaps, the next read sees the
    /// edit (#1225). Before, the batch held the publication's write lock from
    /// its first line, and the replica waited for the whole update.
    #[test]
    fn a_replica_should_answer_from_the_last_generation_while_a_batch_is_held() {
        let (_scratch, root) = login_repo("held-batch");
        let mut writer = Service::open(&root).unwrap();
        writer.ensure_graph().unwrap();
        assert!(writer.handle(search_request("login")).ok);
        let generation = writer.publication_generation();
        let mut reader = writer.read_replica();
        let (held_tx, held) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        writer.before_swap = Some(Box::new(move || {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        }));
        std::fs::write(root.join("login.rs"), "pub fn login_v2() {}\n").unwrap();
        let mut paths = vec!["login.rs".to_string()];
        for n in 0..96 {
            let path = format!("part{n}.ts");
            std::fs::write(root.join(&path), "export function batch_marker() {}\n").unwrap();
            paths.push(path);
        }
        let db = writer.graph_db_path();
        let marker_count = || {
            GraphStore::open_read_only(&db)
                .unwrap()
                .symbols_named("batch_marker", None, 100)
                .unwrap()
                .len()
        };
        let batch = std::thread::spawn(move || {
            let changes: Vec<_> = paths.iter().map(|p| (p.as_str(), false)).collect();
            writer.refresh_files(&changes);
            writer
        });
        held.recv_timeout(Duration::from_secs(10))
            .expect("the batch reaches its swap");

        let started = Instant::now();
        let old = reader
            .read_answer(&search_request("login"), &|| None)
            .expect("the replica answers during the batch");
        let renamed = reader
            .read_answer(&search_request("login_v2"), &|| None)
            .expect("the replica answers during the batch");
        let resolve = Request::Resolve {
            phrase: "login_v2".into(),
            limit: Some(5),

            stale_ok: false,
        };
        let symbol = reader
            .read_answer(&resolve, &|| None)
            .expect("the replica answers during the batch");
        let elapsed = started.elapsed();
        let before_commit = marker_count();
        release.send(()).unwrap();
        let mut writer = batch.join().unwrap();

        assert!(
            elapsed < Duration::from_secs(1),
            "the replica waited {elapsed:?} for the batch"
        );
        assert!(
            old.ok && renamed.ok && symbol.ok,
            "{old:?} {renamed:?} {symbol:?}"
        );
        assert!(
            old.data().to_string().contains("login.rs"),
            "the published index still holds login: {old:?}"
        );
        assert!(
            !renamed.data().to_string().contains("login.rs"),
            "the staged index leaked before the swap: {renamed:?}"
        );
        assert_ne!(
            symbol.data()["confidence"],
            json!("resolved"),
            "uncommitted rows leaked before the swap: {symbol:?}"
        );
        assert_eq!(
            before_commit, 0,
            "another connection saw uncommitted file rows"
        );
        assert_eq!(
            marker_count(),
            96,
            "every file becomes visible at the same commit"
        );
        assert_eq!(writer.publication_generation(), generation + 1);
        assert!(writer.handle(search_request("login_v2")).ok);
        let fresh = reader
            .read_answer(&search_request("login_v2"), &|| None)
            .expect("the next generation");
        assert!(fresh.data().to_string().contains("login.rs"), "{fresh:?}");
        let resolved = reader
            .read_answer(&resolve, &|| None)
            .expect("the next generation");
        assert_eq!(
            resolved.data()["confidence"],
            json!("resolved"),
            "the committed rows: {resolved:?}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A second edit must not need an intervening writer request to make
    /// the previous generation available to a deadline-bound brief.
    #[test]
    fn stale_brief_should_answer_during_a_second_batch_without_a_writer_read() {
        let (_scratch, root) = login_repo("consecutive-stale-brief");
        let mut writer = Service::open(&root).unwrap();
        writer.ensure_graph().unwrap();
        assert!(writer.handle(search_request("login")).ok);
        let mut reader = writer.read_replica();
        std::fs::write(root.join("login.rs"), "pub fn login_v2() {}\n").unwrap();
        writer.refresh_file("login.rs");
        let generation = writer.publication_generation();
        let (held_tx, held) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        writer.before_swap = Some(Box::new(move || {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        }));
        std::fs::write(root.join("login.rs"), "pub fn login_v3() {}\n").unwrap();
        let batch = std::thread::spawn(move || {
            writer.refresh_file("login.rs");
            writer
        });
        held.recv_timeout(Duration::from_secs(10)).unwrap();
        let started = Instant::now();
        let response = reader.read_answer(&relevance_request(true), &|| {
            Some(Duration::from_millis(1000))
        });
        let elapsed = started.elapsed();
        release.send(()).unwrap();
        let _writer = batch.join().unwrap();
        let response =
            response.expect("the second batch must leave the previous snapshot readable");
        assert!(elapsed < Duration::from_secs(1), "brief waited {elapsed:?}");
        assert!(response.ok, "{response:?}");
        assert_eq!(response.data()["inputs"]["graph_generation"], generation);
        assert_eq!(response.snapshot.and_then(|s| s.dirty_count), Some(1));
        assert_eq!(response.epistemics.and_then(|e| e.staleness_ms), Some(1000));
        assert_eq!(reader.git_state.lookups, 0, "replicas never spawn git");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A writer over `login_repo(tag)` that answered once (so a snapshot is
    /// published), then holds a watcher batch renaming `login` to
    /// `login_v2` right before its swap, with a replica of it.
    struct HeldBatch {
        /// Owns the repository's directory; removed with the batch.
        scratch: tempfile::TempDir,
        root: PathBuf,
        reader: Service,
        generation: u64,
        /// The graph signature the writer's own gate vouched for before.
        signature: Value,
        release: std::sync::mpsc::Sender<()>,
        batch: std::thread::JoinHandle<Service>,
    }

    impl HeldBatch {
        fn start(tag: &str) -> Self {
            let (scratch, root) = login_repo(tag);
            let mut writer = Service::open(&root).unwrap();
            writer.ensure_graph().unwrap();
            assert!(writer.handle(search_request("login")).ok);
            let generation = writer.publication_generation();
            let signature =
                writer.handle(relevance_request(false)).data()["inputs"]["graph_signature"].clone();
            assert!(signature.is_string(), "the writer's gate: {signature:?}");
            let reader = writer.read_replica();
            let (held_tx, held) = std::sync::mpsc::channel();
            let (release, release_rx) = std::sync::mpsc::channel::<()>();
            writer.before_swap = Some(Box::new(move || {
                held_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            }));
            std::fs::write(root.join("login.rs"), "pub fn login_v2() {}\n").unwrap();
            let batch = std::thread::spawn(move || {
                writer.refresh_file("login.rs");
                writer
            });
            held.recv_timeout(Duration::from_secs(10))
                .expect("the batch reaches its swap");
            HeldBatch {
                scratch,
                root,
                reader,
                generation,
                signature,
                release,
                batch,
            }
        }

        /// Let the batch publish; the writer, now one generation on.
        fn finish(self) -> (tempfile::TempDir, PathBuf, Service, Service) {
            self.release.send(()).unwrap();
            let mut writer = self.batch.join().unwrap();
            assert_eq!(writer.publication_generation(), self.generation + 1);
            assert!(
                writer.handle(search_request("login_v2")).ok,
                "publish a snapshot"
            );
            (self.scratch, self.root, writer, self.reader)
        }
    }

    /// Every brief graph read must keep the published rows available during
    /// a batch, without pretending that those rows describe the edited tree.
    fn stale_brief_read(op: &str) {
        let mut held = HeldBatch::start(&format!("stale-brief-{op}"));
        let mut value = json!({"op": op, "stale_ok": true,
            "pattern": "login", "phrase": "login", "query": "login", "file": "login.rs", "uid": "login", "uid_or_name": "login",
            "direction": "upstream", "role": "callers", "depth": 1,
            "from": "go", "to": "login"});
        let request: Request = serde_json::from_value(value.clone()).unwrap();
        let response = held.reader.read_answer(&request, &|| Some(HELD_LAG));
        let generation = held.generation;
        let signature = held.signature.clone();
        let (_scratch, root, mut writer, mut reader) = held.finish();
        let response = response.expect("stale_ok graph read must reach the replica");
        assert!(response.ok, "{op}: {response:?}");
        assert_eq!(
            stated_lag(&response),
            (
                Some(1500),
                vec![format!(
                    "answered from generation {generation}, which predates watcher batches queued 1500 ms ago and not yet published"
                )]
            )
        );
        let data = response.data();
        match op {
            "search" => assert!(
                data["matches"].as_array().unwrap().iter().any(|r| r["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("pub fn login_v2()")),
                "{data}"
            ),
            "resolve" => assert!(data.to_string().contains("login.rs"), "{data}"),
            "meaning" => assert_eq!(
                data["status"], "unavailable",
                "cold replica must not build embeddings"
            ),
            "skeleton" => assert_eq!(data["symbols"][0]["name"], "login"),
            "context" => {
                assert_eq!(data["text"], "", "changed source must not be quoted");
                assert_eq!(data["truncated"], true);
                assert_eq!(
                    data["caps"],
                    json!([
                        "context truncated: source differs from graph snapshot or is unavailable; stale excerpts and Crux omitted"
                    ])
                );
            }
            "uses" => assert_eq!(data["edges"][0]["symbol"]["name"], "go"),
            "impact" => assert_eq!(data["d1_will_break"][0]["name"], "go"),
            "trace" => assert_eq!(data["found"], true),
            "evaluate" => {
                assert_eq!(data["status"], "established", "{data}");
                assert_eq!(data["snapshot"]["signature"], signature);
            }
            _ => panic!("unknown test op {op}"),
        }
        value["uid"] = json!("login_v2");
        value["uid_or_name"] = json!("login_v2");
        value["to"] = json!("login_v2");
        let request = serde_json::from_value(value.clone()).unwrap();
        let fresh = reader
            .read_answer(&request, &|| None)
            .expect("fresh replica");
        assert!(fresh.ok, "{fresh:?}");
        assert_eq!(stated_lag(&fresh), (None, Vec::new()));
        if op == "skeleton" {
            assert_eq!(fresh.data()["symbols"][0]["name"], "login_v2");
        }
        value["stale_ok"] = json!(false);
        let ordinary: Request = serde_json::from_value(value).unwrap();
        assert!(!ordinary.stale_ok());
        let current = writer.handle(ordinary);
        assert!(current.ok, "{current:?}");
        assert_eq!(stated_lag(&current), (None, Vec::new()));
        assert_eq!(reader.git_state.lookups, 0, "replica must not spawn git");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_brief_skeleton_should_answer_the_published_generation() {
        stale_brief_read("skeleton");
    }

    #[test]
    fn stale_brief_context_should_answer_the_published_generation() {
        stale_brief_read("context");
    }

    #[test]
    fn stale_brief_uses_should_answer_the_published_generation() {
        stale_brief_read("uses");
    }

    #[test]
    fn stale_brief_impact_should_answer_the_published_generation() {
        stale_brief_read("impact");
    }

    #[test]
    fn stale_brief_trace_should_answer_the_published_generation() {
        stale_brief_read("trace");
    }

    #[test]
    fn stale_brief_evaluate_should_answer_the_published_generation() {
        stale_brief_read("evaluate");
    }

    #[test]
    fn stale_brief_search_should_answer_the_published_generation() {
        stale_brief_read("search");
    }

    #[test]
    fn stale_brief_resolve_should_answer_the_published_generation() {
        stale_brief_read("resolve");
    }

    #[test]
    fn stale_brief_meaning_should_answer_the_published_generation() {
        stale_brief_read("meaning");
    }

    fn relevance_request(stale_ok: bool) -> Request {
        Request::TargetsFacts {
            task: "fix the login check".into(),
            limit: Some(8),
            relevance_only: true,
            stale_ok,
        }
    }

    /// What a held batch makes `Busy::behind` say.
    const HELD_LAG: Duration = Duration::from_millis(1_500);

    /// The lag a `stale_ok` answer states, and its `STALE_GENERATION`
    /// warnings: none at all on an answer that is not stale.
    fn stated_lag(response: &Response) -> (Option<u64>, Vec<String>) {
        (
            response.epistemics.as_ref().and_then(|e| e.staleness_ms),
            response
                .warnings
                .iter()
                .filter(|w| w.code == "STALE_GENERATION")
                .map(|w| w.message.clone())
                .collect(),
        )
    }

    fn symbol_names(response: &Response) -> Vec<String> {
        response.data()["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_owned())
            .collect()
    }

    /// While a batch is held, a `symbol` that sets `stale_ok` is answered by
    /// the replica at once, from the generation before the batch, and says
    /// so; without the flag the replica refuses and the writer answers after
    /// the batch (read-after-write). Once the batch is published, the same
    /// request reads the new rows and states no lag.
    #[test]
    fn a_stale_ok_symbol_should_be_answered_from_the_last_generation_and_say_so() {
        let mut held = HeldBatch::start("stale-ok-symbol");
        let symbol = |name: &str, stale_ok| Request::Symbol {
            name: name.into(),
            stale_ok,
        };
        let lag = || Some(HELD_LAG);

        assert!(
            held.reader
                .read_answer(&symbol("login", false), &lag)
                .is_none(),
            "without stale_ok the writer answers, after the batch"
        );
        let started = Instant::now();
        let old = held
            .reader
            .read_answer(&symbol("login", true), &lag)
            .expect("the replica answers during the batch");
        let renamed = held
            .reader
            .read_answer(&symbol("login_v2", true), &lag)
            .expect("the replica answers during the batch");
        let elapsed = started.elapsed();
        let generation = held.generation;
        let (_scratch, root, _writer, mut reader) = held.finish();

        assert!(elapsed < Duration::from_secs(1), "waited {elapsed:?}");
        assert!(old.ok && renamed.ok, "{old:?} {renamed:?}");
        assert_eq!(symbol_names(&old), ["login"], "the published rows");
        assert_eq!(
            symbol_names(&renamed),
            Vec::<String>::new(),
            "no uncommitted row"
        );
        let stated = (
            Some(1_500),
            vec![format!(
                "answered from generation {generation}, which predates watcher batches queued 1500 ms ago and not yet published"
            )],
        );
        assert_eq!(stated_lag(&old), stated);
        assert_eq!(stated_lag(&renamed), stated);

        let fresh = reader
            .read_answer(&symbol("login_v2", true), &|| None)
            .expect("the next generation");
        assert_eq!(symbol_names(&fresh), ["login_v2"]);
        assert_eq!(
            stated_lag(&fresh),
            (None, Vec::new()),
            "nothing pending: not stale"
        );
        assert_eq!(reader.git_state.lookups, 0, "a replica spawned git");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The relevance probe the brief sends on every prompt: during a held
    /// batch a `stale_ok` `targets_facts` is available on the replica, its
    /// inputs name the generation before the batch, and the envelope states
    /// the lag. The replica runs no git and walks no tree, which the batch
    /// has already moved (the writer's gate would say `graph_stale`).
    #[test]
    fn a_stale_ok_targets_facts_should_be_answered_from_the_last_generation_and_say_so() {
        let mut held = HeldBatch::start("stale-ok-facts");
        let facts = relevance_request;
        let lag = || Some(HELD_LAG);

        assert!(
            held.reader.read_answer(&facts(false), &lag).is_none(),
            "without stale_ok the writer answers, after the batch"
        );
        let started = Instant::now();
        let stale = held
            .reader
            .read_answer(&facts(true), &lag)
            .expect("the replica answers during the batch");
        let elapsed = started.elapsed();
        let generation = held.generation;
        let signature = held.signature.clone();
        let (_scratch, root, _writer, mut reader) = held.finish();

        assert!(elapsed < Duration::from_secs(1), "waited {elapsed:?}");
        assert_eq!(stale.data()["status"], "available", "{stale:?}");
        assert_eq!(
            stale.data()["inputs"]["graph_generation"],
            json!(generation)
        );
        assert_eq!(
            stale.data()["inputs"]["graph_signature"],
            signature,
            "the signature the writer vouched for before the batch"
        );
        assert!(
            stale.data()["facts"].get("relevance").is_some(),
            "the relevance block: {stale:?}"
        );
        assert_eq!(stated_lag(&stale).0, Some(1_500));
        assert_eq!(stated_lag(&stale).1.len(), 1, "{stale:?}");

        let fresh = reader
            .read_answer(&facts(true), &|| None)
            .expect("the next generation");
        assert_eq!(fresh.data()["status"], "available", "{fresh:?}");
        assert_eq!(
            fresh.data()["inputs"]["graph_generation"],
            json!(generation + 1)
        );
        assert_ne!(
            fresh.data()["inputs"]["graph_signature"],
            stale.data()["inputs"]["graph_signature"],
            "the stale answer vouched for the old graph, not the edited tree"
        );
        assert_eq!(stated_lag(&fresh), (None, Vec::new()));
        assert_eq!(reader.git_state.lookups, 0, "a replica spawned git");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_facts_should_reject_an_unpublished_signature_even_with_the_same_extractor() {
        let (_scratch, root) = login_repo("stale-ok-signature");
        let mut writer = Service::open(&root).unwrap();
        writer.ensure_graph().unwrap();
        let req = relevance_request(true);
        assert_eq!(writer.handle(req.clone()).data()["status"], "available");
        let mut reader = writer.read_replica();
        let db = GraphStore::open(&writer.graph_db_path()).unwrap();
        db.meta_set(pixel_graph::build::FRESHNESS_KEY, "0000000000000000")
            .unwrap();
        for answer in [
            reader.read_answer(&req, &|| None).unwrap(),
            writer.handle(req),
        ] {
            assert_eq!(
                answer.data(),
                &json!({"status":"unavailable","reason":"graph_stale"})
            );
        }
    }

    /// A restarted daemon finds a graph an earlier process built. The prompt
    /// brief only sends `stale_ok` reads, so one of them has to get the graph
    /// verified without waiting for a strict graph op.
    #[test]
    fn a_restarted_daemon_should_verify_its_stored_graph_for_a_stale_ok_read() {
        let (_scratch, root) = login_repo("stale-ok-restart");
        Service::open(&root).unwrap().ensure_graph().unwrap();
        let req = relevance_request(true);

        let mut restarted = Service::open(&root).unwrap();
        restarted.ensure_snapshot_published();
        let lookups = restarted.git_state.lookups;
        let mut replica = restarted.read_replica();
        assert!(
            replica.read_answer(&req, &|| None).is_none(),
            "nobody looked at the graph yet: the writer has to"
        );
        let answers = [
            restarted.handle(req.clone()),
            replica.read_answer(&req, &|| None).unwrap(),
        ];
        for answer in answers {
            assert_eq!(answer.data()["status"], "available", "{answer:?}");
        }
        assert!(restarted.graph.is_none(), "no unchecked handle is kept");
        assert_eq!(restarted.git_state.lookups, lookups, "verifying ran git");
    }

    /// Nothing reports a file changed while no daemon ran. Left alone, it kept
    /// every later batch from signing the graph too, so plain-language prompts
    /// got no brief until someone ran a graph command.
    #[test]
    fn a_restarted_daemon_should_catch_up_the_files_that_changed_while_it_was_stopped() {
        let (_scratch, root) = login_repo("stale-ok-restart-catch-up");
        for n in 0..12 {
            let source = format!("pub fn filler_{n}() {{}}\n");
            std::fs::write(root.join(format!("filler_{n}.rs")), source).unwrap();
        }
        Service::open(&root).unwrap().ensure_graph().unwrap();
        std::fs::write(root.join("filler_0.rs"), "pub fn while_stopped() {}\n").unwrap();
        std::fs::remove_file(root.join("filler_1.rs")).unwrap();
        let req = relevance_request(true);

        let mut restarted = Service::open(&root).unwrap();
        restarted.ensure_snapshot_published();
        let mut replica = restarted.read_replica();
        assert!(replica.read_answer(&req, &|| None).is_none());
        let answers = [
            restarted.handle(req.clone()),
            replica.read_answer(&req, &|| None).unwrap(),
        ];
        for answer in answers {
            assert_eq!(answer.data()["status"], "available", "{answer:?}");
        }
        let delta = pixel_graph::build::tree_delta(&root, &restarted.graph_db_path());
        assert!(delta.unwrap().unwrap().fresh, "rows, not only a signature");

        // An edit seen by the watch signs the graph again.
        std::fs::write(root.join("filler_2.rs"), "pub fn later() {}\n").unwrap();
        restarted.refresh_files(&[("filler_2.rs", false)]);
        assert_eq!(restarted.handle(req).data()["status"], "available");
    }

    #[test]
    fn catches_up_inline_should_leave_a_wide_drift_to_a_strict_op() {
        let delta = |changed: usize, removed: usize, indexed_files| pixel_graph::build::TreeDelta {
            fresh: false,
            changed: vec![("a.rs".into(), 0); changed],
            removed: vec!["b.rs".into(); removed],
            indexed_files,
            signature: String::new(),
        };
        assert!(catches_up_inline(&delta(1, 1, 10), 20));
        assert!(!catches_up_inline(&delta(2, 1, 10), 20), "a full rebuild");
        let huge = HEAD_CATCH_UP_MAX_PATHS * 100;
        assert!(catches_up_inline(
            &delta(HEAD_CATCH_UP_MAX_PATHS, 0, huge),
            20
        ));
        assert!(!catches_up_inline(
            &delta(HEAD_CATCH_UP_MAX_PATHS, 1, huge),
            20
        ));
    }

    #[test]
    fn a_restarted_daemon_should_walk_once_for_a_drifted_graph_and_not_build_a_missing_one() {
        let (_scratch, root) = login_repo("stale-ok-restart-drift");
        let req = relevance_request(true);
        let mut missing = Service::open(&root).unwrap();
        assert_eq!(missing.handle(req.clone()).data()["status"], "unavailable");
        assert!(
            !missing.graph_db_path().exists(),
            "a stale read built a graph"
        );

        missing.ensure_graph().unwrap();
        let original = std::fs::read(root.join("login.rs")).unwrap();
        std::fs::write(root.join("login.rs"), "pub fn sign_in() {}\n").unwrap();
        let stale = json!({"status":"unavailable","reason":"graph_stale"});
        let mut restarted = Service::open(&root).unwrap();
        restarted.ensure_snapshot_published();
        assert_eq!(restarted.handle(req.clone()).data(), &stale);
        let mut replica = restarted.read_replica();
        let answer = replica.read_answer(&req, &|| None);
        assert_eq!(answer.expect("the writer looked already").data(), &stale);

        // No event tells the daemon the file is back: a second walk in the
        // same generation would find the graph fresh.
        std::fs::write(root.join("login.rs"), original).unwrap();
        assert_eq!(restarted.handle(req.clone()).data(), &stale);
        restarted.publication.write_or_recover().generation += 1;
        assert_eq!(restarted.handle(req).data()["status"], "available");
    }

    /// A replica vouches only for a graph the current extractor wrote: one
    /// another extractor built is the writer's to rebuild, so the replica
    /// says `graph_stale` rather than serve its rows.
    #[test]
    fn a_replica_should_not_vouch_for_a_graph_another_extractor_built() {
        let (_scratch, root) = login_repo("stale-ok-extractor");
        let mut writer = Service::open(&root).unwrap();
        writer.ensure_graph().unwrap();
        assert!(writer.handle(search_request("login")).ok);
        let mut reader = writer.read_replica();
        let current = reader
            .read_answer(&relevance_request(true), &|| None)
            .expect("a published generation");
        assert_eq!(current.data()["status"], "available", "{current:?}");

        GraphStore::open(&writer.graph_db_path())
            .unwrap()
            .meta_set(pixel_graph::build::EXTRACTOR_VERSION_KEY, "0")
            .unwrap();
        let older = reader
            .read_answer(&relevance_request(true), &|| None)
            .expect("a published generation");
        assert_eq!(older.data()["status"], "unavailable", "{older:?}");
        assert_eq!(older.data()["reason"], "graph_stale", "{older:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A failure says nothing about the corpus, so it carries no lag; a
    /// success gets the lag in `staleness_ms` and one warning naming the
    /// generation it was read from.
    #[test]
    fn stamp_stale_should_state_the_lag_on_a_success_only() {
        let failed = failure_response("symbol", "no graph");
        assert_eq!(
            stamp_stale(failed.clone(), 7, HELD_LAG),
            failed,
            "a failure is left as it is"
        );
        let stamped = stamp_stale(Response::success("symbol", json!({})), 7, HELD_LAG);
        assert_eq!(
            stated_lag(&stamped),
            (
                Some(1_500),
                vec!["answered from generation 7, which predates watcher batches queued 1500 ms ago and not yet published".to_owned()]
            )
        );
    }

    /// If a queued batch publishes after the generation check but before its
    /// lag is sampled, the old-generation response must not escape unstamped.
    #[test]
    fn a_replica_should_requeue_when_publication_advances_before_lag_sampling() {
        let (_scratch, root) = login_repo("stale-ok-publish-before-lag");
        let mut writer = Service::open(&root).unwrap();
        writer.ensure_graph().unwrap();
        assert!(writer.handle(search_request("login")).ok);
        let publication = Arc::clone(&writer.publication);
        let queued_lag = Arc::new(std::sync::Mutex::new(Some(HELD_LAG)));
        assert_eq!(*queued_lag.lock().unwrap(), Some(HELD_LAG));
        let lag_after_publish = Arc::clone(&queued_lag);
        let mut reader = writer.read_replica();

        let response = reader.read_answer(&relevance_request(true), &|| {
            publication.write_or_recover().generation += 1;
            assert_eq!(lag_after_publish.lock().unwrap().take(), Some(HELD_LAG));
            None
        });

        assert!(
            response.is_none(),
            "the replica must not return a response after its generation changed"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    fn login_repo(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let (scratch, root) = tmpdir(tag);
        std::fs::write(
            root.join("login.rs"),
            "pub fn login(user: &str) -> bool { !user.is_empty() }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("caller.rs"),
            "use crate::login::login;\npub fn go() { login(\"a\"); }\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        (scratch, root)
    }

    #[test]
    fn read_plane_answers_each_allowed_kind_and_refuses_any_other() {
        let (_scratch, root) = login_repo("read-plane-kinds");
        let mut writer = Service::open(&root).unwrap();
        writer.ensure_graph().unwrap();
        let mut reader = writer.read_replica();
        for kind in ["search", "resolve", "impact", "execution_brief"] {
            let (_, result) = reader.read_evidence(kind, "login", 4);
            let value = result.unwrap_or_else(|_| panic!("replica failed to answer {kind}"));
            assert!(value.to_string().contains("login.rs"), "{kind}: {value}");
        }
        let (_, refused) = reader.read_evidence("reindex", "login", 4);
        assert_eq!(
            refused,
            Err("unsupported evidence query kind: reindex".to_string())
        );
        assert!(
            reader.semantic_fallback("login", 4).disabled,
            "a replica never embeds the corpus"
        );
        assert!(
            reader
                .engine_signals(&["login.rs".into()])
                .activity_unavailable
                .is_some(),
            "a replica never runs history enrichment"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_graph_update_leaves_readers_text_answers_until_the_graph_is_repaired() {
        let (_scratch, root) = login_repo("read-plane-lagging");
        let mut writer = Service::open(&root).unwrap();
        writer.ensure_graph().unwrap();
        let mut reader = writer.read_replica();
        let (before, impact) = reader.read_evidence("impact", "login", 4);
        assert!(impact.is_ok(), "{impact:?}");

        // The next graph write fails: graph.db is no longer a database.
        writer.graph = None;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", writer.graph_db_path().display()));
        }
        std::fs::write(writer.graph_db_path(), b"not a sqlite database").unwrap();
        std::fs::write(root.join("login.rs"), "pub fn login_v2() {}\n").unwrap();
        writer.refresh_file("login.rs");

        let (after, search) = reader.read_evidence("search", "login_v2", 4);
        assert!(
            after.healthy,
            "readers are not refused after a failed write"
        );
        assert!(after.generation > before.generation);
        assert!(after.graph_lagging);
        assert!(search.unwrap().to_string().contains("login_v2"));
        let (_, impact) = reader.read_evidence("impact", "login", 4);
        assert!(
            impact.is_err_and(|e| e.contains("graph unavailable")),
            "the cached graph from the previous generation is not reused"
        );

        writer.ensure_graph().unwrap();
        let (repaired, impact) = reader.read_evidence("impact", "login_v2", 4);
        assert!(!repaired.graph_lagging);
        assert!(impact.is_ok(), "{impact:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    fn tmpdir(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let scratch = tempfile::Builder::new()
            .prefix(&format!("pixel-daemon-{tag}-"))
            .tempdir()
            .unwrap();
        let d = scratch.path().to_path_buf();
        (scratch, d)
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            // The machine's global config can sign (`commit.gpgsign`), which
            // makes every fixture commit depend on an SSH agent: a locked
            // one failed the whole suite. The test-hygiene pin makes the
            // fixture's commits deterministic.
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// `Service::open` must stay cold: the history index is demand-driven,
    /// so opening the daemon service cannot create `.pixel/history.db`.
    #[test]
    fn service_open_does_not_create_the_history_index() {
        let (_scratch, root) = tmpdir("lazy-facts-open");
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("a.rs"), "fn a() {}\n").unwrap();
        let service = Service::open(&root).unwrap();
        drop(service);
        assert!(!root.join(".pixel/history.db").exists());
    }

    /// The facts warm loop is claimed exactly once: the first
    /// facts-consuming request spawns it, later ones must not.
    #[test]
    fn facts_warmer_is_claimed_once() {
        let (_scratch, root) = tmpdir("lazy-facts-warmer");
        git(&root, &["init", "-q"]);
        let service = Service::open(&root).unwrap();
        assert!(service.facts_warmer_needed());
        assert!(!service.facts_warmer_needed());
        assert!(!service.facts_warmer_needed());
    }

    /// The codes an agent acts on (`BUSY_REPOSITORY` → retry later,
    /// `NON_FAST_FORWARD` → fetch and reconcile, `NOT_FOUND` → widen the
    /// query) must be the ones the message actually names. Each entry below
    /// is a message a real call site writes; the two unclassified markers
    /// pin that a prefix naming no `ErrorCode` is not force-fitted to one.
    #[test]
    fn classify_error_reads_the_code_the_message_names() {
        let cases: &[(&str, ErrorCode)] = &[
            // pixel-ops prefixes the code it means.
            (
                "NON_FAST_FORWARD: merge-base is aaa, expected bbb to be an ancestor of ccc",
                ErrorCode::NonFastForward,
            ),
            (
                "STALE_STATE: expected head aaa, got Some(\"bbb\")",
                ErrorCode::StaleState,
            ),
            (
                "UNSUPPORTED_STATE: detached HEAD; --into requires a checked-out feature branch",
                ErrorCode::UnsupportedState,
            ),
            (
                "REF_EXISTS: branch 'fix/x' already exists",
                ErrorCode::RefExists,
            ),
            (
                "GIT_FAILED: crash detected at index_staged; cannot safely determine whether the commit ran to completion",
                ErrorCode::GitFailed,
            ),
            (
                "NETWORK_AMBIGUITY: push may have started, cannot safely retry",
                ErrorCode::NetworkAmbiguity,
            ),
            // The repository lock and the lookups in this file.
            (
                "repository is busy (locked by another process)",
                ErrorCode::BusyRepository,
            ),
            ("repository is busy", ErrorCode::BusyRepository),
            ("no symbol named \"nope\"", ErrorCode::NotFound),
            // The recovery hint appended to a lookup miss must not move the
            // code off `NotFound`: it is what an agent branches on.
            (
                "no symbol named \"nope\"; run `pixel find-symbol nope` to list matching symbols",
                ErrorCode::NotFound,
            ),
            (
                "no symbol with uid \"#42\"; run `pixel find-symbol <name>` to list uids",
                ErrorCode::NotFound,
            ),
            // Markers that name no code, and messages that carry no code at all.
            (
                "REFUSED: main is the repository default branch; rewriting it is forbidden",
                ErrorCode::InvalidInput,
            ),
            (
                "STALE_REMOTE: leased push rejected — the remote no longer matches the pre-rewrite OID",
                ErrorCode::InvalidInput,
            ),
            (
                "unsupported search scope \"banana\"; supported values are \"code\"",
                ErrorCode::InvalidInput,
            ),
            (
                "bad path /nope: No such file or directory",
                ErrorCode::InvalidInput,
            ),
        ];
        for &(message, expected) in cases {
            assert_eq!(classify_error(message), expected, "{message}");
        }
    }

    /// A failure envelope must carry the classified code AND the message
    /// verbatim — the message is what the user reads on stderr, the code is
    /// what an agent switches on.
    #[test]
    fn failure_response_carries_the_code_and_the_message_verbatim() {
        let message = "repository is busy (locked by another process)";
        let resp = failure_response("publish", message);

        assert!(!resp.ok);
        assert_eq!(resp.op, "publish");
        let error = resp.error.as_ref().unwrap();
        assert_eq!(error.code, ErrorCode::BusyRepository);
        assert_eq!(error.message, message);
        assert_eq!(resp.validate(), Ok(()));
    }

    /// Every envelope the daemon emits must satisfy `Envelope::validate`,
    /// for success and failure alike, across the whole read-only op
    /// surface. Without this, an op can return `ok: true` with a null
    /// result (the CLI would print `null` as an answer) or `ok: false`
    /// with no message (the agent would retry blind).
    #[test]
    fn every_read_op_emits_a_valid_envelope() {
        let (_scratch, root) = tmpdir("envelope-contract");
        std::fs::write(
            root.join("login.rs"),
            "pub fn login(user: &str) -> bool { !user.is_empty() }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("caller.rs"),
            "use crate::login::login;\npub fn go() { login(\"a\"); }\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        let reqs: Vec<Request> = vec![
            Request::Ping,
            Request::Status {},
            Request::Graph { if_stale: false },
            serde_json::from_value(json!({"op":"search","pattern":"login"})).unwrap(),
            serde_json::from_value(json!({"op":"search","pattern":"("})).unwrap(),
            serde_json::from_value(json!({"op":"symbol","name":"login"})).unwrap(),
            serde_json::from_value(json!({"op":"symbol","name":"does_not_exist"})).unwrap(),
            serde_json::from_value(
                json!({"op":"impact","uid_or_name":"login","direction":"upstream"}),
            )
            .unwrap(),
            serde_json::from_value(json!({"op":"context","uid":"nope"})).unwrap(),
            serde_json::from_value(json!({"op":"skeleton","file":"login.rs"})).unwrap(),
            serde_json::from_value(json!({"op":"targets","task":"fix login"})).unwrap(),
            serde_json::from_value(json!({"op":"processes"})).unwrap(),
            serde_json::from_value(json!({"op":"clusters"})).unwrap(),
            serde_json::from_value(json!({"op":"inspect"})).unwrap(),
            serde_json::from_value(json!({"op":"recall","action":"search"})).unwrap(),
        ];
        let mut saw_failure = false;
        for req in reqs {
            let op = req.op_name();
            let resp = svc.handle(req);
            assert_eq!(resp.op, op, "envelope op must echo the request op");
            assert_eq!(resp.validate(), Ok(()), "op {op}: {resp:?}");
            saw_failure |= !resp.ok;
            // Round trip through the NDJSON wire: one line, parses back to
            // a still-valid envelope with the same verdict. (Payloads are
            // not compared: f32 scores widen to f64 on the way through
            // `Value`, which is a float detail, not a contract break.)
            let line = serde_json::to_string(&resp).unwrap();
            assert!(
                !line.contains('\n'),
                "op {op}: wire line must be single-line"
            );
            let back: Response = serde_json::from_str(&line).unwrap();
            assert_eq!(back.validate(), Ok(()), "op {op}: wire line re-validates");
            assert_eq!(
                (back.ok, back.op, back.error),
                (resp.ok, resp.op, resp.error)
            );
        }
        assert!(saw_failure, "battery must include at least one failing op");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `pixel list-signatures <file>` must render every symbol's signature — kind +
    /// sig — ordered by start_line, without pulling the file bodies in
    /// (that's what makes it ~10% of a Read). The lang is surfaced so the
    /// renderer can keep the `//` comment prefix mute per language.
    #[test]
    fn skeleton_renders_signatures_without_bodies() {
        let (_scratch, root) = tmpdir("skeleton-render");
        std::fs::write(
            root.join("mod.rs"),
            concat!(
                "//! module doc\n",
                "pub struct Config { pub port: u16 }\n",
                "pub fn bootstrap(seed: u64) -> u64 {\n",
                "    seed + 1\n",
                "}\n",
                "mod inner { pub fn helper() -> i32 {\n",
                "    42\n",
                "} }\n",
                "pub trait Render { fn draw(&self); }\n",
            ),
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(Request::Skeleton {
            file: "mod.rs".into(),

            stale_ok: false,
        });
        assert!(resp.ok, "{resp:?}");
        assert_eq!(resp.validate(), Ok(()));

        let data = resp.data();
        // Path is echoed back repo-relative and lang is detected.
        assert_eq!(data["file"], "mod.rs");
        assert_eq!(
            data["lang"].as_str(),
            Some("rust"),
            "skeleton must surface the detected lang: {data:?}"
        );
        let syms = data["symbols"].as_array().cloned().unwrap_or_default();
        assert!(!syms.is_empty(), "skeleton must find the indexed symbols");

        // Ordered by start_line: writers appear before the trait.
        let mut prev_line: i64 = -1;
        for s in &syms {
            let start = s["start_line"]
                .as_i64()
                .expect("every symbol has a start_line");
            assert!(
                start >= prev_line,
                "skeleton symbols must be ordered by start_line: {s:?}"
            );
            prev_line = start;
            // The skeleton contract: kind + sig (no body, no source text).
            let kind = s["kind"].as_str().unwrap_or("");
            let sig = s["sig"].as_str().map_or("", str::trim);
            assert!(!kind.is_empty(), "skeleton symbol missing kind: {s:?}");
            assert!(!sig.is_empty(), "skeleton symbol missing sig: {s:?}");
            // No `body`/source-text field survives on any skeleton symbol.
            assert!(
                !s.as_object().unwrap().contains_key("body"),
                "skeleton must not emit bodies: {s:?}"
            );
            // The stable id and line span survive so the skeleton can be `context`
            // drawn on via a follow-up op — that's the ~10%-cost value.
            assert!(
                !s["uid"].as_str().unwrap_or("").is_empty(),
                "skeleton symbol missing stable uid: {s:?}"
            );
            assert!(
                s["end_line"].as_i64().is_some(),
                "skeleton symbol missing end_line span: {s:?}"
            );
        }
        // Spot-check: the struct and fn are both signatures, not bodies.
        let names: rustc_hash::FxHashSet<&str> =
            syms.iter().filter_map(|s| s["name"].as_str()).collect();
        assert!(
            names.contains("bootstrap"),
            "skeleton must contain bootstrap: {names:?}"
        );
        assert!(
            names.contains("Config"),
            "skeleton must contain Config: {names:?}"
        );
        let bootstrap = syms
            .iter()
            .find(|s| s["name"] == "bootstrap")
            .expect("bootstrap");
        let sig = bootstrap["sig"].as_str().unwrap_or("");
        assert!(
            sig.contains("seed"),
            "skeleton sig must be the signature, not the body: {sig:?}"
        );
        assert!(
            !sig.contains("seed + 1"),
            "skeleton sig must NOT leak the body expression: {sig:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `plan` answers from the daemon's own graph: an explicit query or the
    /// prompt's classification picks the queries, the answer names them, and
    /// an unknown query is an error rather than an empty plan.
    #[test]
    fn plan_runs_the_requested_queries_over_the_daemon_graph() {
        let (_scratch, root) = tmpdir("plan-op");
        std::fs::write(
            root.join("app.ts"),
            "export function used() { return 1; }\n\
             export function orphan() { return 2; }\n\
             export function main() { return used(); }\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "plan fixture"]);

        let mut svc = Service::open(&root).unwrap();
        let plan = |svc: &mut Service, prompt: Option<&str>, query: Option<&str>| {
            svc.handle(Request::Plan {
                prompt: prompt.map(str::to_string),
                query: query.map(str::to_string),
                tag: None,
                limit: None,
            })
        };
        let dead = plan(&mut svc, None, Some("dead-code"));
        assert!(dead.ok, "{:?}", dead.error);
        assert_eq!(dead.data()["queries"], json!(["dead-code"]));
        let findings = dead.data()["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0]["file"], "app.ts");
        assert_eq!(findings[0]["line"], 2);
        assert!(
            findings[0]["label"].as_str().unwrap().contains("`orphan`"),
            "{findings:?}"
        );
        assert_eq!(dead.op, "plan");
        assert!(dead.epistemics.is_some() && dead.snapshot.is_some());

        let classified = plan(&mut svc, Some("remove unused code"), None);
        assert!(classified.ok, "{:?}", classified.error);
        assert_eq!(classified.data()["queries"], json!(["dead-code"]));
        assert_eq!(classified.data()["findings"], dead.data()["findings"]);

        let unknown = plan(&mut svc, None, Some("everything"));
        assert!(!unknown.ok);
        assert!(
            unknown
                .error_message()
                .contains("unknown query 'everything'"),
            "{:?}",
            unknown.error
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `review_gate` answers with the finding list, not an empty default:
    /// the daemon-side mutants (`op_review_gate` / `bridge::review` →
    /// `Ok(Default::default())`) both collapse to a missing/empty report.
    #[test]
    fn review_gate_reports_the_uncommitted_secret() {
        let (_scratch, root) = tmpdir("review-gate-op");
        std::fs::write(root.join("a.rs"), "pub fn idle() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        std::fs::write(
            root.join("a.rs"),
            "pub fn idle() {}\nconst K: &str = \"ghp_abcdef1234567890\";\n",
        )
        .unwrap();
        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(Request::ReviewGate { base: None });
        assert!(resp.ok, "{resp:?}");
        let findings = resp.data()["findings"].as_array().unwrap();
        assert!(
            findings.iter().any(|f| f["rule"] == "possible-secret"),
            "{:?}",
            resp.data()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ping_reports_daemon_protocol_version() {
        let (_scratch, root) = tmpdir("protocol-version");
        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(Request::Ping);
        assert!(resp.ok);
        assert_eq!(
            resp.data().get("protocol_version").and_then(Value::as_u64),
            Some(super::PROTOCOL_VERSION)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn uses_callees_reports_outgoing_uncertainty_without_changing_callers() {
        let (_scratch, root) = tmpdir("uses-outgoing-uncertainty");
        std::fs::write(
            root.join("calls.ts"),
            "export function known() { return 1; }\n\
             export function entry() { known(); missing(); missing(); }\n\
             export function relay() { known(handler); }\n",
        )
        .unwrap();
        // Two files define `handler` and calls.ts imports neither: the
        // argument stays an unresolved reference.
        std::fs::write(root.join("a.ts"), "export function handler() {}\n").unwrap();
        std::fs::write(root.join("b.ts"), "export function handler() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "outgoing fixture"]);

        let mut svc = Service::open(&root).unwrap();
        let outgoing = svc.handle(Request::Uses {
            uid_or_name: "entry".into(),
            role: "callees".into(),
            offset: None,

            stale_ok: false,
        });
        assert!(outgoing.ok);
        assert_eq!(outgoing.data()["total_edges"], 1);
        assert_eq!(outgoing.data()["envelope"]["unresolved_outgoing"], 2);
        assert_eq!(outgoing.data()["envelope"]["lower_bound"], true);
        let epistemics = outgoing.epistemics.as_ref().unwrap();
        assert!(epistemics.lower_bound);
        assert!(!epistemics.closed_world);
        assert!(
            epistemics
                .basis
                .contains("2 unresolved outgoing call site(s)")
        );

        // `relay` passes an unresolved callback on but invokes only `known`:
        // the reference is not an outgoing call site the answer may miss.
        let relay = svc.handle(Request::Uses {
            uid_or_name: "relay".into(),
            role: "callees".into(),
            offset: None,

            stale_ok: false,
        });
        assert!(relay.ok);
        assert_eq!(relay.data()["total_edges"], 1, "{:?}", relay.data());
        assert_eq!(relay.data()["envelope"]["unresolved_outgoing"], 0);
        assert!(!relay.epistemics.as_ref().unwrap().lower_bound);

        for (symbol, role, count) in [
            ("entry", "callers", 0),
            ("known", "callees", 0),
            ("known", "callers", 2),
        ] {
            let response = svc.handle(Request::Uses {
                uid_or_name: symbol.into(),
                role: role.into(),
                offset: None,

                stale_ok: false,
            });
            assert!(response.ok);
            assert_eq!(response.data()["total_edges"], count);
            assert!(!response.epistemics.as_ref().unwrap().lower_bound);
            // closed_world is always false now: static analysis (tree-sitter)
            // cannot guarantee completeness — callbacks, dynamic dispatch,
            // and macro-generated calls are invisible to it.
            assert!(!response.epistemics.as_ref().unwrap().closed_world);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The `uid_or_name` protocol is the contract `impact`, `uses` and
    /// `context` share: a bare name resolves, and a miss is an Err naming
    /// the recovery — not an Ok with empty fields, which a caller would
    /// read as a valid answer about a symbol that does not exist.
    #[test]
    fn resolve_symbol_misses_are_errors_and_hits_resolve() {
        let (_scratch, root) = tmpdir("resolve-protocol");
        std::fs::write(
            root.join("a.ts"),
            "export function alpha(x: number): number { return x + 1 }\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "resolve fixture"]);

        let mut svc = Service::open(&root).unwrap();
        // Miss by name: an error, with the recovery the next call needs.
        let miss = svc.handle(Request::Uses {
            uid_or_name: "no_such_symbol_anywhere".into(),
            role: "callers".into(),
            offset: None,

            stale_ok: false,
        });
        assert!(!miss.ok, "{miss:?}");
        let error = miss.error.as_ref().expect("a miss is an error");
        assert_eq!(error.code, ErrorCode::NotFound, "{error:?}");
        assert!(
            error
                .message
                .contains("run `pixel find-symbol no_such_symbol_anywhere`"),
            "{error:?}"
        );

        // Miss by uid: the same recovery protocol.
        let miss = svc.handle(Request::Impact {
            uid_or_name: "a.ts#ghost#function".into(),
            direction: "upstream".into(),
            depth: Some(2),

            stale_ok: false,
        });
        assert!(!miss.ok, "{miss:?}");
        let error = miss.error.as_ref().unwrap();
        assert_eq!(error.code, ErrorCode::NotFound, "{error:?}");
        assert!(
            error.message.contains("run `pixel find-symbol <name>`"),
            "{error:?}"
        );

        // Unique bare name resolves to the one symbol.
        let hit = svc.handle(Request::Impact {
            uid_or_name: "alpha".into(),
            direction: "upstream".into(),
            depth: Some(2),

            stale_ok: false,
        });
        assert!(hit.ok, "{hit:?}");
        assert_eq!(hit.data()["target"], "a.ts#alpha#function", "{hit:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A method written the way the graph prints it in a uid
    /// (`ActionLog::finish`, `Builder.finish`) resolves on every route the
    /// name reaches: `impact`, `uses`, `symbol` (`find-symbol`) and the
    /// in-process `impact_on_graph`. Before, only the bare leaf or the uid
    /// answered, and the miss hint sent the agent to a `find-symbol` that
    /// failed the same way.
    #[test]
    fn qualified_method_names_resolve_on_every_route_and_misses_hint_the_leaf() {
        let (_scratch, root) = tmpdir("qualified-names");
        std::fs::write(
            root.join("log.rs"),
            [
                "pub struct ActionLog;",
                "impl ActionLog { pub fn finish(&self) {} }",
                "pub struct Hasher;",
                "impl Hasher { pub fn finish(&self) {} }",
                "",
            ]
            .join("\n"),
        )
        .unwrap();
        std::fs::write(
            root.join("snap_a.rs"),
            "pub struct Snapshot;\nimpl Snapshot { pub fn finish(self) {} }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("snap_b.rs"),
            "pub struct Snapshot;\nimpl Snapshot { pub fn finish(self) {} }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("build.py"),
            "class Builder:\n    def finish(self):\n        return 1\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "qualified fixture"]);
        let action_log = "log.rs#ActionLog::finish#method";

        let mut svc = Service::open(&root).unwrap();
        for name in ["ActionLog::finish", "ActionLog.finish"] {
            let impact = svc.handle(Request::Impact {
                uid_or_name: name.into(),
                direction: "upstream".into(),
                depth: Some(2),

                stale_ok: false,
            });
            assert!(impact.ok, "{name}: {impact:?}");
            assert_eq!(impact.data()["target"], action_log, "{name}");
        }
        let uses = svc.handle(Request::Uses {
            uid_or_name: "ActionLog::finish".into(),
            role: "callers".into(),
            offset: None,

            stale_ok: false,
        });
        assert!(uses.ok, "{uses:?}");
        assert_eq!(uses.data()["symbol"]["uid"], action_log, "{uses:?}");

        let uids = |response: &Response| -> Vec<String> {
            let key = if response.data()["candidates"].is_array() {
                "candidates"
            } else {
                "symbols"
            };
            let mut uids: Vec<String> = response.data()[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["uid"].as_str().unwrap().to_string())
                .collect();
            uids.sort();
            uids
        };
        let found = svc.handle(Request::Symbol {
            name: "ActionLog::finish".into(),
            stale_ok: false,
        });
        assert!(found.ok, "{found:?}");
        assert_eq!(uids(&found), vec![action_log.to_string()]);
        // The dotted spelling a Python uid carries, and the Rust one for it.
        for name in ["Builder.finish", "Builder::finish"] {
            let found = svc.handle(Request::Symbol {
                name: name.into(),
                stale_ok: false,
            });
            assert_eq!(
                uids(&found),
                vec!["build.py#Builder.finish#method".to_string()],
                "{name}"
            );
        }

        // Two `Snapshot::finish`: the disambiguation answer, both listed.
        let ambiguous = svc.handle(Request::Impact {
            uid_or_name: "Snapshot::finish".into(),
            direction: "upstream".into(),
            depth: Some(2),

            stale_ok: false,
        });
        assert!(ambiguous.ok, "{ambiguous:?}");
        assert_eq!(
            uids(&ambiguous),
            vec![
                "snap_a.rs#Snapshot::finish#method".to_string(),
                "snap_b.rs#Snapshot::finish#method".to_string(),
            ]
        );

        // A qualified miss points at the leaf, which `find-symbol` can list.
        let miss = svc.handle(Request::Impact {
            uid_or_name: "Nothing::finish".into(),
            direction: "upstream".into(),
            depth: Some(2),

            stale_ok: false,
        });
        let error = miss.error.as_ref().expect("a qualified miss is an error");
        assert_eq!(error.code, ErrorCode::NotFound, "{error:?}");
        assert_eq!(
            error.message,
            "no symbol named \"Nothing::finish\"; run `pixel find-symbol finish` to list matching symbols"
        );

        let store = GraphStore::open_read_only(&svc.graph_db_path()).unwrap();
        let in_process = impact_on_graph(&store, "ActionLog::finish", "upstream", Some(2)).unwrap();
        assert_eq!(in_process["target"], action_log);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rust_callers_should_say_that_test_code_is_not_listed_and_others_should_not() {
        let (_scratch, root) = tmpdir("rust-test-callers");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub struct Log;\nimpl Log {\n    pub fn finish(&self) {}\n}\n\
             pub fn ship(log: &Log) { log.finish(); }\n\
             #[cfg(test)]\nmod tests {\n    #[test]\n    fn closes() { super::Log.finish(); }\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("a.ts"),
            "export function load() {}\nexport function go() { load(); }\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "fixture"]);
        let mut svc = Service::open(&root).unwrap();

        let callers = svc.op_uses("Log::finish", "callers", None).unwrap();
        assert_eq!(callers["total_edges"], 1, "the test caller is not counted");
        let note = callers["callers_not_indexed"].as_str().unwrap();
        assert!(note.contains("Rust test code"), "{note}");
        assert!(
            note.ends_with("pixel search-content -F 'finish('"),
            "the search must name the function, not its type: {note}"
        );
        let upstream = svc.op_impact("Log::finish", "upstream", Some(1)).unwrap();
        assert_eq!(upstream["callers_not_indexed"], note);

        for complete in [
            svc.op_uses("ship", "callees", None).unwrap(),
            svc.op_impact("ship", "downstream", Some(1)).unwrap(),
            svc.op_uses("load", "callers", None).unwrap(),
            svc.op_impact("load", "upstream", Some(1)).unwrap(),
        ] {
            assert!(complete.get("callers_not_indexed").is_none(), "{complete}");
        }
    }

    #[test]
    fn ruby_method_names_should_resolve_on_every_route_without_reinterpreting_uids() {
        let (_scratch, root) = tmpdir("ruby-qualified-names");
        std::fs::write(root.join("owner.rb"), "module Mod\n  class Owner\n    def run; 1; end\n    def caller; run; end\n    def self.run; 2; end\n  end\nend\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "Ruby fixture"]);
        let mut svc = Service::open(&root).unwrap();
        let uid = "owner.rb#Mod::Owner#run#method";
        for name in ["Owner#run", "Mod::Owner#run", uid] {
            let uses = svc.handle(Request::Uses {
                uid_or_name: name.into(),
                role: "callers".into(),
                offset: None,
                stale_ok: false,
            });
            assert!(uses.ok, "{uses:?}");
            assert_eq!(uses.data()["symbol"]["uid"], uid, "{uses:?}");
            let impact = svc.handle(Request::Impact {
                uid_or_name: name.into(),
                direction: "upstream".into(),
                depth: Some(1),
                stale_ok: false,
            });
            assert!(impact.ok, "{impact:?}");
            assert_eq!(impact.data()["target"], uid);
        }
        let found = svc.handle(Request::Symbol {
            name: "Mod::Owner#run".into(),
            stale_ok: false,
        });
        assert!(found.ok, "{found:?}");
        assert_eq!(found.data()["symbols"].as_array().unwrap().len(), 1);
        assert_eq!(found.data()["symbols"][0]["uid"], uid);
        let store = GraphStore::open_read_only(&svc.graph_db_path()).unwrap();
        assert_eq!(
            impact_on_graph(&store, "Owner#run", "upstream", Some(1)).unwrap()["target"],
            uid
        );
        assert_eq!(
            crate::evaluate::resolve_argument(&store, "from", "Owner#run", None)
                .unwrap()
                .uid,
            uid
        );
        for name in [
            "missing.rb#Mod::Owner#run#method",
            "dir/Owner#run",
            r"dir\Owner#run",
            "Owner##run",
        ] {
            assert!(resolve_symbol(&store, name).is_err(), "{name}");
            assert!(
                crate::evaluate::resolve_argument(&store, "from", name, None).is_err(),
                "{name}"
            );
        }
        let miss = resolve_symbol(&store, "Absent#run").err().unwrap();
        assert!(miss.contains("pixel find-symbol run"));
    }

    #[test]
    fn symbol_pages_should_read_only_the_files_they_return() {
        let (_scratch, root) = rename_root("sparse-page");
        let mut svc = Service::open(&root).unwrap();
        svc.ensure_graph().unwrap();
        // This unrelated row cannot decode as a FileRow. It will trip a
        // full table read even on a tiny graph, without a timing assertion.
        svc.graph
            .as_ref()
            .unwrap()
            .conn()
            .execute(
                "INSERT INTO files(path,blob_oid,lang) VALUES (x'ff', 'unused', 'rust')",
                [],
            )
            .unwrap();
        let incoming = svc.op_uses("loginUser", "callers", None).unwrap();
        assert_eq!(incoming["symbol"]["path"], "login.ts");
        assert_eq!(incoming["edges"][0]["symbol"]["path"], "caller.ts");
        let outgoing = svc.op_uses("go", "callees", None).unwrap();
        assert_eq!(outgoing["edges"][0]["symbol"]["path"], "login.ts");
        assert_eq!(
            svc.op_symbol("go").unwrap()["symbols"][0]["path"],
            "caller.ts"
        );
        assert_eq!(
            svc.op_skeleton("login.ts").unwrap()["symbols"][0]["path"],
            "login.ts"
        );
        let context = svc.op_context("loginUser", None).unwrap();
        assert_eq!(context["symbol"]["path"], "login.ts");
        assert_eq!(context["context_items_loaded"], 2);
    }

    #[test]
    fn uses_pages_cover_all_edges_without_overlap() {
        let (_scratch, root) = tmpdir("uses-pages");
        let mut source = String::from("export function target(): number { return 1 }\n");
        for index in 0..25 {
            source.push_str(&format!(
                "export function caller{index:02}(): number {{ return target() }}\n"
            ));
        }
        std::fs::write(root.join("calls.ts"), source).unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "calls"]);

        let mut svc = Service::open(&root).unwrap();
        let first = svc.handle(Request::Uses {
            uid_or_name: "target".into(),
            role: "callers".into(),
            offset: Some(0),

            stale_ok: false,
        });
        let second = svc.handle(Request::Uses {
            uid_or_name: "target".into(),
            role: "callers".into(),
            offset: Some(20),

            stale_ok: false,
        });
        assert!(first.ok && second.ok);
        let edge_uids = |response: &Response| {
            response.data()["edges"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|edge| edge["symbol"]["uid"].as_str().map(str::to_string))
                .collect::<rustc_hash::FxHashSet<_>>()
        };
        let first_uids = edge_uids(&first);
        let second_uids = edge_uids(&second);
        assert_eq!(first_uids.len(), 20);
        assert_eq!(second_uids.len(), 5);
        assert!(first_uids.is_disjoint(&second_uids));
        assert_eq!(first.data()["next_offset"].as_u64(), Some(20));
        assert!(second.data()["next_offset"].is_null());
        assert_eq!(second.data()["total_edges"].as_u64(), Some(25));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn changes_pages_cover_all_symbols_without_overlap() {
        let (_scratch, root) = tmpdir("changes-pages");
        let make_source = |increment: usize| {
            (0..25)
                .map(|index| {
                    format!(
                        "export function changed{index:02}(x: number): number {{ return x + {increment} }}\n"
                    )
                })
                .collect::<String>()
        };
        std::fs::write(root.join("changed.ts"), make_source(1)).unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "baseline"]);
        std::fs::write(root.join("changed.ts"), make_source(2)).unwrap();

        let mut svc = Service::open(&root).unwrap();
        let first = svc.handle(Request::Changes {
            base: None,
            offset: Some(0),
            include_tests: false,
        });
        let second = svc.handle(Request::Changes {
            base: None,
            offset: Some(20),
            include_tests: false,
        });
        assert!(first.ok && second.ok, "first={first:?} second={second:?}");
        let symbol_uids = |response: &Response| {
            response.data()["symbols"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|symbol| symbol["uid"].as_str().map(str::to_string))
                .collect::<rustc_hash::FxHashSet<_>>()
        };
        let first_uids = symbol_uids(&first);
        let second_uids = symbol_uids(&second);
        assert_eq!(first_uids.len(), 20);
        assert_eq!(second_uids.len(), 5);
        assert!(first_uids.is_disjoint(&second_uids));
        assert_eq!(first.data()["next_offset"].as_u64(), Some(20));
        assert!(second.data()["next_offset"].is_null());
        assert_eq!(second.data()["symbols_total"].as_u64(), Some(25));

        let _ = std::fs::remove_dir_all(&root);
    }

    fn assert_changes_cap(resp: &Response, list: &str, count: usize) {
        assert!(resp.ok, "{resp:?}");
        let data = resp.data();
        assert_eq!(data[list].as_array().unwrap().len(), count);
        let caps = data["caps"].as_array().expect("named list caps");
        assert_eq!(caps.len(), 1);
        let cap = caps[0].as_str().unwrap();
        assert!(cap.contains(list), "{cap}");
        let epistemics = resp.epistemics.as_ref().unwrap();
        assert!(epistemics.lower_bound && epistemics.basis.contains(cap));
        assert!(
            resp.warnings
                .iter()
                .any(|w| w.code == "RESULT_CAPPED" && w.message == cap)
        );
    }

    #[test]
    fn changes_epistemics_names_uncovered_cap_even_without_pagination() {
        let (_scratch, root) = tmpdir("uncovered-cap");
        git(&root, &["init", "-q"]);
        git(&root, &["commit", "--allow-empty", "-qm", "base"]);
        for i in 0..201 {
            std::fs::write(root.join(format!("note{i}.md")), "new text\n").unwrap();
        }
        git(&root, &["add", "."]);
        let resp = Service::open(&root).unwrap().handle(Request::Changes {
            base: Some("HEAD".into()),
            offset: None,
            include_tests: false,
        });
        assert_eq!(resp.data()["uncovered_lower_bound"], true);
        assert_eq!(resp.data()["truncated"], false);
        assert_changes_cap(&resp, "uncovered_changes", 200);
    }

    #[test]
    fn changes_epistemics_names_suggested_tests_cap_on_every_page() {
        let (_scratch, root) = tmpdir("tests-cap");
        git(&root, &["init", "-q"]);
        git(&root, &["commit", "--allow-empty", "-qm", "base"]);
        for i in 0..101 {
            std::fs::write(
                root.join(format!("case{i}.test.ts")),
                format!("export function test{i}() {{ return {i}; }}\n"),
            )
            .unwrap();
        }
        git(&root, &["add", "."]);
        let mut svc = Service::open(&root).unwrap();
        // Paging to the last symbol cannot recover the missing test.
        for offset in [0, 100] {
            let resp = svc.handle(Request::Changes {
                base: Some("HEAD".into()),
                offset: Some(offset),
                include_tests: true,
            });
            assert_eq!(resp.data()["suggested_tests_lower_bound"], true);
            assert_eq!(resp.data()["truncated"], offset == 0);
            assert_changes_cap(&resp, "suggested_tests", 100);
            assert_eq!(
                resp.warnings
                    .iter()
                    .any(|w| w.message.contains("next_offset")),
                offset == 0
            );
        }
    }

    /// `changes` states its completeness three times: the risk step for
    /// unresolved same-name sites, the `lower bound:` note, and the
    /// envelope's `epistemics.lower_bound` an agent is told to read. They
    /// must agree, or the envelope calls an answer complete whose risk label
    /// says it is not (#1528). `produce` has two definitions and one
    /// importless call site, so editing one leaves that site unresolved;
    /// editing the uniquely named `helper` leaves nothing unresolved.
    #[test]
    fn changes_epistemics_lower_bound_agrees_with_risk_and_note() {
        let (_scratch, root) = tmpdir("changes-lower-bound");
        std::fs::create_dir_all(root.join("src")).unwrap();
        for (name, body) in [
            ("a", "pub fn produce() -> i32 { 1 }\n"),
            ("b", "pub fn produce() -> i32 { 2 }\n"),
            ("c", "pub fn consumer() -> i32 { produce() }\n"),
            ("d", "pub fn helper() -> i32 { 4 }\n"),
        ] {
            std::fs::write(root.join(format!("src/{name}.rs")), body).unwrap();
        }
        std::fs::write(
            root.join("src/lib.rs"),
            "pub mod a;\npub mod b;\npub mod c;\npub mod d;\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "base"]);
        let changes = |svc: &mut Service| {
            let resp = svc.handle(Request::Changes {
                base: None,
                offset: None,
                include_tests: false,
            });
            assert!(resp.ok, "{resp:?}");
            resp
        };

        std::fs::write(root.join("src/d.rs"), "pub fn helper() -> i32 { 5 }\n").unwrap();
        let mut svc = Service::open(&root).unwrap();
        let complete = changes(&mut svc);
        let data = complete.data();
        assert_eq!(data["risk"], "LOW", "{data}");
        assert_eq!(
            data["envelope_note"],
            "all call sites for changed symbols resolved"
        );
        assert!(
            !complete.epistemics.as_ref().unwrap().lower_bound,
            "{:?}",
            complete.epistemics
        );

        let review = svc.handle(Request::ReviewGate {
            base: Some("HEAD".into()),
        });
        assert!(review.ok, "{review:?}");
        assert!(!review.epistemics.as_ref().unwrap().lower_bound);
        assert_eq!(review.data()["caps"], json!([]));
        assert!(
            review.data()["findings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|finding| finding["rule"] != "unresolved-callers-lower-bound")
        );

        drop(svc);
        git(&root, &["checkout", "--", "src/d.rs"]);
        std::fs::write(root.join("src/a.rs"), "pub fn produce() -> i32 { 3 }\n").unwrap();
        let mut svc = Service::open(&root).unwrap();
        let bounded = changes(&mut svc);
        let data = bounded.data();
        assert_eq!(
            data["risk"], "MEDIUM",
            "no resolved caller is LOW, raised one step: {data}"
        );
        assert_eq!(
            data["envelope_note"],
            "lower bound: unresolved same-name call sites exist for produce"
        );
        let epistemics = bounded.epistemics.as_ref().unwrap();
        assert!(epistemics.lower_bound, "{epistemics:?}");
        assert!(
            epistemics
                .basis
                .contains("1 unresolved same-name call site(s)"),
            "{epistemics:?}"
        );
        assert_eq!(
            complete.data()["envelope"],
            json!({"lower_bound": false, "unresolved_same_name": 0})
        );
        assert_eq!(
            data["envelope"],
            json!({"lower_bound": true, "unresolved_same_name": 1})
        );

        // A consumer reading only the response envelope must see the
        // same uncertainty as a reviewer reading the actual finding.
        let review = svc.handle(Request::ReviewGate {
            base: Some("HEAD".into()),
        });
        assert!(review.ok, "{review:?}");
        let findings: Vec<_> = review.data()["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|finding| finding["rule"] == "unresolved-callers-lower-bound")
            .collect();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0]["evidence"], data["envelope_note"]);
        let cap = "graph lower bound: 1 unresolved same-name call site(s)";
        let epistemics = review.epistemics.as_ref().unwrap();
        assert!(epistemics.lower_bound, "{epistemics:?}");
        assert!(epistemics.basis.contains(cap));
        assert_eq!(review.data()["caps"], json!([cap]));
        assert!(
            review
                .warnings
                .iter()
                .any(|w| w.code == "RESULT_CAPPED" && w.message == cap)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Regression: a `Context` request with a small token budget must produce
    /// a response whose total serialized size is bounded by the budget (in
    /// tokens), not just the inner `text` field. Previously `--budget 50`
    /// could emit thousands of bytes because the structured incoming/outgoing
    /// sections were not counted.
    #[test]
    fn context_budget_covers_whole_response() {
        let (_scratch, root) = tmpdir("ctx-budget");
        std::fs::write(
            root.join("a.ts"),
            "export function alpha(x: number): number { return x + 1 }\n\
             export function beta(x: number): number { return alpha(x) }\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        // Find the uid for `alpha`.
        let sym = svc.handle(Request::Symbol {
            name: "alpha".into(),
            stale_ok: false,
        });
        assert!(sym.ok, "symbol lookup: {sym:?}");
        let uid = sym
            .data()
            .get("symbols")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|v| v.get("uid"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("no uid in {sym:?}"))
            .to_string();

        // Request a tiny budget. The whole response must be bounded.
        let resp = svc.handle(Request::Context {
            uid: uid.clone(),
            budget_tokens: Some(50),

            stale_ok: false,
        });
        assert!(resp.ok, "context: {resp:?}");
        let serialized = serde_json::to_string(resp.data()).unwrap();
        let tokens = pixel_context::estimate_tokens(&serialized);
        assert!(
            tokens <= 50,
            "whole-response budget exceeded: {tokens} tokens for budget 50 ({} bytes)",
            serialized.len()
        );
        // Text must be empty or very small when budget < overhead.
        let text = resp
            .data()
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            text.is_empty() || pixel_context::estimate_tokens(text) <= 50,
            "text should be empty or tiny when budget is 50, got {} tokens",
            pixel_context::estimate_tokens(text)
        );
        // budgeted flag must be set so callers know the cap applied.
        assert_eq!(
            resp.data().get("budgeted").and_then(Value::as_bool),
            Some(true),
            "budgeted flag must be true when a budget is set"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Regression: an ambiguous bare name must obey the same whole-response
    /// budget as a resolved uid. The candidate list (up to 50 full
    /// signatures) used to return before the budget check, so a tiny budget
    /// still emitted all of them; now an answer that does not fit is an
    /// error, never an over-budget response.
    #[test]
    fn context_ambiguous_name_obeys_whole_response_budget() {
        let (_scratch, root) = tmpdir("ctx-budget-candidates");
        // Eight same-named declarations: the candidate response is well
        // above a 100-token budget yet comfortably inside the 2000-token
        // default, so the small-budget case exercises the fit check and the
        // omitted-budget case pins the default.
        for i in 0..8 {
            std::fs::write(
                root.join(format!("f{i:02}.ts")),
                format!("export function sharedName(x: number): number {{ return x + {i} }}\n"),
            )
            .unwrap();
        }
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        // Zero budget: below even the minimum response, an error, not a
        // candidate list.
        let zero = svc.handle(Request::Context {
            uid: "sharedName".into(),
            budget_tokens: Some(0),

            stale_ok: false,
        });
        assert!(!zero.ok, "zero budget must not return candidates: {zero:?}");
        // A budget above the minimum response but below the candidate
        // response must error too, not emit the over-budget list.
        let small = svc.handle(Request::Context {
            uid: "sharedName".into(),
            budget_tokens: Some(100),

            stale_ok: false,
        });
        assert!(
            !small.ok,
            "a budget too small for the candidates must error: {small:?}"
        );
        assert!(
            small.error_message().contains("8 symbols"),
            "the recovery names the match count: {small:?}"
        );
        // A generous budget still resolves the ambiguity to the candidates.
        let ok = svc.handle(Request::Context {
            uid: "sharedName".into(),
            budget_tokens: Some(100_000),

            stale_ok: false,
        });
        assert!(ok.ok, "generous budget: {ok:?}");
        assert!(
            ok.data()["candidates"]
                .as_array()
                .is_some_and(|c| c.len() >= 2),
            "a fitting budget still lists the candidates: {ok:?}"
        );
        // Omitting the budget falls back to the 2000-token default: a mutant
        // that shrinks the default would reject this fitting answer.
        let default = svc.handle(Request::Context {
            uid: "sharedName".into(),
            budget_tokens: None,

            stale_ok: false,
        });
        assert!(
            default.ok,
            "the default budget must hold the candidates: {default:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The candidates budget check is the boundary the ambiguous response
    /// used to skip: exactly at budget is a fit, one token over is not.
    #[test]
    fn budget_fit_error_rejects_only_answers_over_budget() {
        assert!(budget_fit_error(99, 100, 2).is_ok());
        assert!(
            budget_fit_error(100, 100, 2).is_ok(),
            "a response exactly at budget fits"
        );
        let over = budget_fit_error(101, 100, 2).expect_err("one token over must error");
        assert!(over.contains("101"), "{over}");
        assert!(over.contains("2 symbols"), "{over}");
    }

    /// Regression: a `Context` request with a moderate budget must produce a
    /// response whose total serialized size (including metadata + text) does
    /// not exceed the budget by more than a small rounding factor.
    #[test]
    fn context_moderate_budget_covers_whole_response() {
        let (_scratch, root) = tmpdir("ctx-budget-moderate");
        std::fs::write(
            root.join("a.ts"),
            "export function alpha(x: number): number { return x + 1 }\n\
             export function beta(x: number): number { return alpha(x) }\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        let sym = svc.handle(Request::Symbol {
            name: "alpha".into(),
            stale_ok: false,
        });
        let uid = sym
            .data()
            .get("symbols")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|v| v.get("uid"))
            .and_then(Value::as_str)
            .unwrap()
            .to_string();

        // Budget 500: metadata and text together must fit the hard limit.
        let resp = svc.handle(Request::Context {
            uid: uid.clone(),
            budget_tokens: Some(500),

            stale_ok: false,
        });
        assert!(resp.ok, "context: {resp:?}");
        let serialized = serde_json::to_string(resp.data()).unwrap();
        let tokens = pixel_context::estimate_tokens(&serialized);
        assert!(
            tokens <= 500,
            "whole-response budget exceeded: {tokens} tokens for budget 500 ({} bytes)",
            serialized.len()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Regression: a broad search (`.*` or a short literal hitting every file)
    /// must be bounded by a default row limit and a byte cap, not return
    /// unbounded output.
    #[test]
    fn search_broad_pattern_is_bounded() {
        let (_scratch, root) = tmpdir("search-bound");
        git(&root, &["init", "-q"]);
        // 120 files, each with a common needle, so the default 100-row page
        // is exercised rather than merely reported.
        for i in 0..120 {
            std::fs::write(
                root.join(format!("f{i:03}.rs")),
                format!("fn commonBroadNeedle{i:03}() {{}}\n"),
            )
            .unwrap();
        }
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "many"]);

        let mut svc = Service::open(&root).unwrap();
        // Broad pattern with no explicit limit: default limit applies.
        let resp = svc.handle(Request::Search {
            paths: None,
            pattern: "commonBroadNeedle".into(),
            json: true,
            limit: None,
            offset: None,
            scope: None,
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        });
        assert!(resp.ok, "search: {resp:?}");
        let matches = resp
            .data()
            .get("matches")
            .and_then(Value::as_array)
            .unwrap();
        // Default limit is 100; 120 matching files must return one full page
        // with an exact continuation offset.
        assert_eq!(
            resp.data().get("limit").and_then(Value::as_u64),
            Some(100),
            "default limit must be reported"
        );
        assert_eq!(matches.len(), 100, "default limit must cap matches");
        assert_eq!(
            resp.data().get("next_offset").and_then(Value::as_u64),
            Some(100)
        );
        // Now request a tiny limit: must truncate.
        let resp = svc.handle(Request::Search {
            paths: None,
            pattern: "commonBroadNeedle".into(),
            json: true,
            limit: Some(5),
            offset: None,
            scope: None,
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        });
        assert!(resp.ok);
        let matches = resp
            .data()
            .get("matches")
            .and_then(Value::as_array)
            .unwrap();
        let truncated = resp
            .data()
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        assert!(matches.len() <= 5, "explicit limit must cap matches");
        assert!(truncated, "truncated must be true when more matches exist");
        let first_page = matches.clone();

        let resp = svc.handle(Request::Search {
            paths: None,
            pattern: "commonBroadNeedle".into(),
            json: true,
            limit: Some(5),
            offset: Some(5),
            scope: None,
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        });
        assert!(resp.ok);
        let second_page = resp
            .data()
            .get("matches")
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(second_page.len(), 5);
        assert!(
            first_page.iter().all(|item| !second_page.contains(item)),
            "offset page must not repeat prior matches"
        );
        assert_eq!(resp.data().get("offset").and_then(Value::as_u64), Some(5));
        assert_eq!(
            resp.data().get("next_offset").and_then(Value::as_u64),
            Some(10)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `search --scope code` must preserve the hit set (same (path, line)
    /// pairs as unranked) while reranking by file-level signals. A file
    /// whose basename matches the pattern should rank ahead of a file with
    /// the same match count but no filename/symbol signal.
    #[test]
    fn search_scope_code_preserves_hit_set_and_reranks() {
        let (_scratch, root) = tmpdir("search-scope-code");
        // login.rs: basename matches "login", defines `login` symbol.
        std::fs::write(
            root.join("login.rs"),
            "pub fn login(user: &str) -> bool { !user.is_empty() }\n",
        )
        .unwrap();
        // caller.rs: contains "login" in content but not in filename/symbol.
        std::fs::write(
            root.join("caller.rs"),
            "use crate::login::login;\npub fn go() { login(\"a\"); }\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();

        // Unranked: path/line order → caller.rs before login.rs (alphabetical).
        let unranked = svc.handle(Request::Search {
            paths: None,
            pattern: "login".into(),
            json: true,
            limit: Some(50),
            offset: None,
            scope: None,
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        });
        assert!(unranked.ok, "unranked: {:?}", unranked.error);
        assert_eq!(
            unranked.data().get("ranked").and_then(Value::as_bool),
            Some(false)
        );
        let unranked_matches = unranked
            .data()
            .get("matches")
            .and_then(Value::as_array)
            .unwrap();
        let unranked_set: rustc_hash::FxHashSet<(String, u64)> = unranked_matches
            .iter()
            .map(|m| {
                (
                    m["path"].as_str().unwrap().to_string(),
                    m["line"].as_u64().unwrap(),
                )
            })
            .collect();

        // Ranked: same hit set, but login.rs should rank first (filename +
        // symbol signal), ahead of caller.rs.
        let ranked = svc.handle(Request::Search {
            paths: None,
            pattern: "login".into(),
            json: true,
            limit: Some(50),
            offset: None,
            scope: Some("code".into()),
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        });
        assert!(ranked.ok, "ranked: {:?}", ranked.error);
        assert_eq!(
            ranked.data().get("ranked").and_then(Value::as_bool),
            Some(true)
        );
        let ranked_matches = ranked
            .data()
            .get("matches")
            .and_then(Value::as_array)
            .unwrap();
        let ranked_set: rustc_hash::FxHashSet<(String, u64)> = ranked_matches
            .iter()
            .map(|m| {
                (
                    m["path"].as_str().unwrap().to_string(),
                    m["line"].as_u64().unwrap(),
                )
            })
            .collect();

        // Hit set must be identical (M1 parity gate).
        assert_eq!(
            unranked_set, ranked_set,
            "ranked search must preserve the hit set exactly"
        );

        // login.rs must rank first (filename + symbol signal beats content-only).
        let first_path = ranked_matches
            .first()
            .and_then(|m| m["path"].as_str())
            .unwrap_or("");
        assert_eq!(
            first_path, "login.rs",
            "filename+symbol signal must rank login.rs first, got {first_path}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Pins the tokenizer bug that made the BM25 channel silently inert:
    /// `split_ident_words` alone does not split on `|`, spaces or punctuation,
    /// so a regex-alternation pattern stayed one token and every term
    /// frequency came out zero.
    #[test]
    fn semantic_fallback_only_when_lexical_pass_is_empty_and_p1_is_allowed() {
        assert!(semantic_fallback_wanted(false, None));
        assert!(
            !semantic_fallback_wanted(false, Some("P1")),
            "semantic leads are P2: a P1 cap excludes them"
        );
        assert!(semantic_fallback_wanted(false, Some("P2")));
        assert!(
            !semantic_fallback_wanted(false, Some("P0")),
            "a P0-only caller must not receive semantic leads"
        );
        assert!(
            !semantic_fallback_wanted(true, None),
            "lexical P0/P1 hits make the fallback redundant"
        );
        assert!(!semantic_fallback_wanted(true, Some("P0")));
    }

    /// Semantic hits join `targets` as unverified P2 leads after the lexical
    /// targets, never duplicating a file already targeted.
    #[test]
    fn semantic_leads_are_unverified_p2_targets_not_already_present() {
        let fallback = pixel_recall::code_search::SemanticFallback {
            hits: vec![
                ("src/a.rs".to_string(), 0.391),
                ("src/b.rs".to_string(), 0.2),
            ],
            searched_files: 2,
            file_limit_reached: false,
            disabled: false,
        };
        let present = pixel_rank::TargetFile {
            path: "src/b.rs".to_string(),
            tier: "P2".to_string(),
            score: 0.1,
            reasons: Vec::new(),
            symbols: Vec::new(),
        };
        let leads = semantic_leads(&fallback, std::slice::from_ref(&present));
        assert_eq!(leads.len(), 1);
        assert_eq!(leads[0].path, "src/a.rs");
        assert_eq!(leads[0].tier, "P2");
        assert!((leads[0].score - 0.391).abs() < f64::EPSILON);
        assert_eq!(
            leads[0].reasons,
            ["semantic lead (similarity 0.39, unverified)"]
        );
        assert_eq!(semantic_leads(&fallback, &[]).len(), 2);
    }

    fn report_with(
        targets: Vec<pixel_rank::TargetFile>,
        caps: Option<Value>,
    ) -> pixel_rank::TargetsReport {
        let mut envelope = json!({ "lower_bound": false });
        if let Some(caps) = caps {
            envelope["caps"] = caps;
        }
        pixel_rank::TargetsReport {
            task: "t".to_string(),
            keywords: Vec::new(),
            exact_tokens: Vec::new(),
            path_tokens: Vec::new(),
            targets,
            envelope,
            closed_world: "false".to_string(),
            stats: json!({}),
        }
    }

    fn p2(path: &str) -> pixel_rank::TargetFile {
        pixel_rank::TargetFile {
            path: path.to_string(),
            tier: "P2".to_string(),
            score: 0.1,
            reasons: Vec::new(),
            symbols: Vec::new(),
        }
    }

    /// The fallback leaves a report untouched unless it adds a lead; a lead
    /// is appended within the limit and makes the answer a lower bound that
    /// names its caveats.
    #[test]
    fn apply_semantic_leads_records_the_fallback_only_when_it_adds_a_lead() {
        use pixel_recall::code_search::SemanticFallback;
        let mut report = report_with(vec![p2("src/a.rs")], None);
        apply_semantic_leads(&mut report, &SemanticFallback::default(), 5);
        let only_known = SemanticFallback {
            hits: vec![("src/a.rs".to_string(), 0.3)],
            ..SemanticFallback::default()
        };
        apply_semantic_leads(&mut report, &only_known, 5);
        assert_eq!(report.targets.len(), 1);
        assert!(report.stats.get("fallback").is_none(), "{}", report.stats);
        assert_eq!(report.envelope, json!({ "lower_bound": false }));

        let fallback = SemanticFallback {
            hits: vec![
                ("src/b.rs".to_string(), 0.4),
                ("src/c.rs".to_string(), 0.3),
                ("src/d.rs".to_string(), 0.2),
            ],
            searched_files: 2000,
            file_limit_reached: true,
            disabled: false,
        };
        let mut report = report_with(vec![p2("src/a.rs")], Some(json!(["probe capped"])));
        apply_semantic_leads(&mut report, &fallback, 3);
        let paths: Vec<&str> = report.targets.iter().map(|t| t.path.as_str()).collect();
        assert_eq!(
            paths,
            ["src/a.rs", "src/b.rs", "src/c.rs"],
            "lexical first, capped at 3"
        );
        assert_eq!(
            report.stats["fallback"],
            json!({"channel": "semantic", "reason": "no_p0_p1", "hits": 3, "searched_files": 2000, "file_limit_reached": true})
        );
        assert_eq!(report.envelope["lower_bound"], true);
        let caps: Vec<&str> = report.envelope["caps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap())
            .collect();
        assert_eq!(caps.len(), 3, "{caps:?}");
        assert_eq!(caps[0], "probe capped");
        assert!(caps[1].starts_with("semantic leads are unverified"));
        assert!(caps[2].contains("sample of 2000"));

        let mut no_caps = report_with(Vec::new(), None);
        apply_semantic_leads(&mut no_caps, &fallback, 10);
        assert_eq!(no_caps.envelope["caps"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn tokenize_words_splits_on_punctuation_and_case() {
        assert_eq!(
            tokenize_words("index|disambiguation"),
            vec!["index", "disambiguation"],
            "regex alternation must split into terms"
        );
        assert_eq!(
            tokenize_words("let index = compute(index, index);"),
            vec!["let", "index", "compute", "index", "index"],
            "a source line must tokenize into words, not stay one blob"
        );
        assert_eq!(
            tokenize_words("resolveConceptPhrase snake_case"),
            vec!["resolve", "concept", "phrase", "snake", "case"],
            "camelCase and snake_case must still split"
        );
        assert!(
            tokenize_words("   ;;;   ").is_empty(),
            "punctuation-only yields no terms"
        );
    }

    /// Content channel is BM25, not raw match count. `index` appears in BOTH
    /// files (df = 2, so low IDF) and `alpha.rs` repeats it 90 times; `beta.rs`
    /// carries the rare `disambiguation` (df = 1, high IDF) 3 times in a far
    /// shorter document. Raw density
    /// ranks `alpha.rs` first on volume, and so does the path tie-break — so
    /// `beta.rs` landing first can only be BM25's IDF + length normalization.
    /// Neither basename contains a query word and there is no graph, so S1/S2
    /// are empty and S3 alone decides the fused order.
    #[test]
    fn rank_search_matches_content_channel_is_bm25_not_raw_count() {
        use pixel_index::verify::MatchLine;
        let mut matches: Vec<MatchLine> = (0..30)
            .map(|i| MatchLine {
                path: "alpha.rs".into(),
                line_number: i + 1,
                line: "let index = compute(index, index);".into(),
            })
            .collect();
        for i in 0..3 {
            matches.push(MatchLine {
                path: "beta.rs".into(),
                line_number: i + 1,
                line: "index disambiguation".into(),
            });
        }
        // Sanity: raw density really does favour alpha.rs here.
        let alpha_hits = matches.iter().filter(|m| m.path == "alpha.rs").count();
        let beta_hits = matches.iter().filter(|m| m.path == "beta.rs").count();
        assert!(
            alpha_hits > beta_hits,
            "precondition: alpha has more raw matches"
        );

        let ranked = rank_search_matches(&matches, "index|disambiguation", &None, None);
        assert_eq!(
            ranked[0].path, "beta.rs",
            "rare-term short doc must outrank common-term volume — BM25 content channel is not wired in"
        );
    }

    #[test]
    fn rank_search_matches_splits_filename_query_terms() {
        use pixel_index::verify::MatchLine;
        let matches = vec![
            MatchLine {
                path: "src/a_noise.rs".into(),
                line_number: 1,
                line: "imports edge".into(),
            },
            MatchLine {
                path: "src/z_imports.rs".into(),
                line_number: 1,
                line: "imports edge".into(),
            },
        ];
        for query in ["imports edge", "imports|edge"] {
            let ranked = rank_search_matches(&matches, query, &None, None);
            assert_eq!(
                ranked[0].path, "src/z_imports.rs",
                "filename terms must contribute for {query}"
            );
        }
    }

    #[test]
    fn rank_search_matches_does_not_promote_regex_escape_letters() {
        use pixel_index::verify::MatchLine;
        let matches = vec![
            MatchLine {
                path: "src/a_imports.rs".into(),
                line_number: 1,
                line: "imports".into(),
            },
            MatchLine {
                path: "src/z_bogus.rs".into(),
                line_number: 1,
                line: "imports".into(),
            },
        ];
        let ranked = rank_search_matches(&matches, r"\bimports\b", &None, None);
        assert_eq!(
            ranked[0].path, "src/a_imports.rs",
            "regex boundary b must not boost bogus"
        );
    }

    /// S1 fix: per-word filename scoring — "gain ledger" must match
    /// `ledger.ts` (the word "ledger" is a basename component), which
    /// whole-pattern basename containment (`basename.contains("gain ledger")`)
    /// never matched.
    #[test]
    fn rank_search_matches_scores_filename_per_word() {
        use pixel_index::verify::MatchLine;
        let matches = vec![
            MatchLine {
                path: "src/other.ts".into(),
                line_number: 1,
                line: "gain".into(),
            },
            MatchLine {
                path: "src/ledger.ts".into(),
                line_number: 1,
                line: "ledger".into(),
            },
        ];
        let ranked = rank_search_matches(&matches, "gain ledger", &None, None);
        assert_eq!(ranked[0].path, "src/ledger.ts");
        assert_eq!(ranked[1].path, "src/other.ts");
    }

    /// Bug 1a + Bug 4 regression: ranked search must consider the FULL
    /// bounded candidate pool, not just a path-order-sliced page, so a
    /// filename-signal match that sorts after every other candidate in
    /// plain path order still surfaces at a small `--limit`. Also pins the
    /// exact-basename-stem > longer-substring tie-break (Bug 4): before the
    /// fix, `bb.len().cmp(&ba.len())` sorted the LONGEST matching filename
    /// first, so `zzz_needle.rs` would have outranked `needle.rs`.
    #[test]
    fn search_scope_code_ranks_globally_beyond_small_page_and_prefers_exact_filename() {
        let (_scratch, root) = tmpdir("search-scope-global-rank");
        for i in 0..30 {
            std::fs::write(
                root.join(format!("f{i:02}.rs")),
                format!("// needle mention {i}\n"),
            )
            .unwrap();
        }
        // Both sort AFTER all 30 `f*.rs` files alphabetically, so a
        // path-order bounded probe at `--limit 3` never even reaches them
        // pre-fix (candidates are visited in sorted path order and the
        // probe stops as soon as `limit + 1` matches are found among the
        // `f*.rs` files alone).
        std::fs::write(root.join("needle.rs"), "pub fn other() { /* needle */ }\n").unwrap();
        std::fs::write(
            root.join("zzz_needle.rs"),
            "pub fn another() { /* needle */ }\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(Request::Search {
            paths: None,
            pattern: "needle".into(),
            json: true,
            limit: Some(3),
            offset: None,
            scope: Some("code".into()),
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        });
        assert!(resp.ok, "ranked search: {:?}", resp.error);
        let matches = resp
            .data()
            .get("matches")
            .and_then(Value::as_array)
            .unwrap();
        let paths: Vec<&str> = matches.iter().filter_map(|m| m["path"].as_str()).collect();
        assert_eq!(
            paths.len(),
            3,
            "expected a full page of 3 ranked matches, got {paths:?}"
        );
        assert_eq!(
            &paths[..2],
            &["needle.rs", "zzz_needle.rs"],
            "exact filename match must surface first, substring match second, despite \
             both sorting after every `f*.rs` file in plain path order; got {paths:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Bug 1b regression: walking every ranked page via `next_offset` must
    /// cover every true match exactly once — no duplicates (previously
    /// possible when a byte/row-limit page boundary disagreed with a rank
    /// reordering computed only within that already-sliced page) and no
    /// gaps.
    #[test]
    fn search_scope_code_pagination_has_no_duplicates_or_gaps() {
        const TOTAL: usize = 37;
        let (_scratch, root) = tmpdir("search-scope-pagination");
        for i in 0..TOTAL {
            std::fs::write(
                root.join(format!("file{i:03}.rs")),
                format!("// banana occurrence {i}\n"),
            )
            .unwrap();
        }
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        let mut seen: Vec<String> = Vec::new();
        let mut offset = Some(0usize);
        let mut pages = 0;
        while let Some(o) = offset {
            let resp = svc.handle(Request::Search {
                paths: None,
                pattern: "banana".into(),
                json: true,
                limit: Some(5),
                offset: Some(o),
                scope: Some("code".into()),
                globs: Vec::new(),
                types: Vec::new(),

                stale_ok: false,
            });
            assert!(resp.ok, "page at offset {o}: {:?}", resp.error);
            let matches = resp
                .data()
                .get("matches")
                .and_then(Value::as_array)
                .unwrap();
            for m in matches {
                seen.push(m["path"].as_str().unwrap().to_string());
            }
            offset = resp
                .data()
                .get("next_offset")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            pages += 1;
            assert!(
                pages <= TOTAL,
                "pagination did not terminate: seen={seen:?}"
            );
        }

        let unique: rustc_hash::FxHashSet<&String> = seen.iter().collect();
        assert_eq!(
            seen.len(),
            unique.len(),
            "ranked pagination must not repeat a row: {seen:?}"
        );
        assert_eq!(
            unique.len(),
            TOTAL,
            "ranked pagination must cover every match exactly once: got {} of {TOTAL}: {seen:?}",
            unique.len()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Bug 2 regression: the symbol-signal must be deterministic based on
    /// "does graph.db exist on disk", never on whether some unrelated op
    /// happened to warm `self.graph` earlier in this same daemon process.
    #[test]
    fn search_scope_code_ranking_is_deterministic_regardless_of_prior_daemon_activity() {
        let (_scratch, root) = tmpdir("search-scope-determinism");
        // Defines a symbol literally named `needle` -- its rank depends
        // entirely on the graph symbol signal (no filename hit).
        std::fs::write(
            root.join("b_defines.rs"),
            "pub fn needle() -> bool { true }\n",
        )
        .unwrap();
        // Sorts first alphabetically; mentions "needle" once in a comment
        // -- same content-density score as the line inside `b_defines.rs`,
        // no symbol, no filename signal.
        std::fs::write(root.join("a_mentions.rs"), "// needle mentioned here\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        // Build graph.db via a throwaway Service so THIS test's Service
        // starts with `graph: None` in memory while graph.db already
        // exists on disk -- the `--no-daemon` / daemon-restart scenario
        // Bug 2 describes.
        {
            let mut builder = Service::open(&root).unwrap();
            let built = builder.handle(Request::Graph { if_stale: false });
            assert!(built.ok, "graph build: {:?}", built.error);
        }

        let mut svc = Service::open(&root).unwrap();
        let search = |svc: &mut Service| -> Vec<String> {
            let resp = svc.handle(Request::Search {
                paths: None,
                pattern: "needle".into(),
                json: true,
                limit: Some(10),
                offset: None,
                scope: Some("code".into()),
                globs: Vec::new(),
                types: Vec::new(),

                stale_ok: false,
            });
            assert!(resp.ok, "search: {:?}", resp.error);
            resp.data()
                .get("matches")
                .and_then(Value::as_array)
                .unwrap()
                .iter()
                .map(|m| m["path"].as_str().unwrap().to_string())
                .collect()
        };

        // Call 1: `svc.graph` is still `None` in memory; only graph.db on
        // disk. The symbol signal must already apply.
        let first = search(&mut svc);
        assert_eq!(
            first.first().map(String::as_str),
            Some("b_defines.rs"),
            "symbol signal must apply from an on-disk graph.db even with no prior \
             in-process graph activity on this Service, got {first:?}"
        );

        // Unrelated daemon activity that happens to populate `self.graph`.
        let targets = svc.handle(Request::Targets {
            task: "needle".into(),
            limit: Some(5),
            max_tier: None,
            precision: false,
            regions: false,
        });
        assert!(targets.ok, "targets: {:?}", targets.error);

        // Call 2: identical repo, identical query -- must be byte-for-byte
        // the same ranking as call 1, regardless of the intervening
        // `targets` call.
        let second = search(&mut svc);
        assert_eq!(
            first, second,
            "ranking must not depend on unrelated prior daemon activity"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Bug 5 regression: an unrecognized `scope` value must be a clear
    /// error, not a silent fallback to unranked search. Valid values stay
    /// case-insensitive.
    #[test]
    fn search_rejects_unknown_scope_instead_of_silently_falling_back() {
        let (_scratch, root) = tmpdir("search-bad-scope");
        std::fs::write(root.join("a.rs"), "// needle\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(Request::Search {
            paths: None,
            pattern: "needle".into(),
            json: true,
            limit: Some(5),
            offset: None,
            scope: Some("banana".into()),
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        });
        assert!(!resp.ok, "unknown scope must fail, not silently succeed");
        assert_eq!(
            resp.error.as_ref().map(|e| e.code),
            Some(pixel_proto::ErrorCode::InvalidInput)
        );

        let unranked = svc.handle(Request::Search {
            paths: None,
            pattern: "needle".into(),
            json: true,
            limit: Some(5),
            offset: None,
            scope: None,
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        });
        assert!(
            unranked.ok,
            "no scope must remain valid: {:?}",
            unranked.error
        );

        let upper = svc.handle(Request::Search {
            paths: None,
            pattern: "needle".into(),
            json: true,
            limit: Some(5),
            offset: None,
            scope: Some("CODE".into()),
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        });
        assert!(
            upper.ok,
            "scope must be case-insensitive: {:?}",
            upper.error
        );
        assert_eq!(
            upper.data().get("ranked").and_then(Value::as_bool),
            Some(true)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Phase 3 item 1: `op_targets` must attach per-file content evidence
    /// (first ~2 match lines per keyword) so a caller can verify a target's
    /// content match without re-searching (S2 distrust loop).
    #[test]
    fn targets_attach_content_evidence() {
        let (_scratch, root) = tmpdir("targets-evidence");
        std::fs::write(
            root.join("ledger.rs"),
            "// gain ledger entry\npub fn ledger() {}\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(Request::Targets {
            task: "gain ledger".into(),
            limit: Some(5),
            max_tier: None,
            precision: false,
            regions: false,
        });
        assert!(resp.ok, "targets: {:?}", resp.error);
        let targets = resp
            .data()
            .get("targets")
            .and_then(Value::as_array)
            .unwrap();
        let ledger = targets
            .iter()
            .find(|t| t["path"].as_str() == Some("ledger.rs"))
            .expect("ledger.rs should be a target");
        let evidence = ledger.get("evidence").and_then(Value::as_array).unwrap();
        assert!(
            !evidence.is_empty(),
            "expected content evidence on ledger.rs"
        );
        assert!(
            evidence.iter().any(|e| {
                e["keyword"].as_str() == Some("ledger")
                    && e["text"].as_str().is_some_and(|t| t.contains("ledger"))
            }),
            "expected a 'ledger' evidence entry, got {evidence:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Evidence is capped per target, not per keyword: a P0 file with many
    /// matching lines carries exactly the first two.
    #[test]
    fn targets_cap_content_evidence_at_two_lines_per_target() {
        let (_scratch, root) = tmpdir("targets-evidence-cap");
        std::fs::write(
            root.join("ledger.rs"),
            "// ledger one\n// ledger two\n// ledger three\npub fn ledger() {}\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(Request::Targets {
            task: "gain ledger".into(),
            limit: Some(5),
            max_tier: None,
            precision: false,
            regions: false,
        });
        assert!(resp.ok, "targets: {:?}", resp.error);
        let targets = resp
            .data()
            .get("targets")
            .and_then(Value::as_array)
            .unwrap();
        let ledger = targets
            .iter()
            .find(|t| t["path"].as_str() == Some("ledger.rs"))
            .expect("ledger.rs should be a target");
        let lines: Vec<u64> = ledger["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["line"].as_u64().unwrap())
            .collect();
        assert_eq!(lines, vec![1, 2]);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `op_targets_mode`의 rerank 블록(`if !fact_mode`)과 그 안의
    /// `mentions_tests` 토큰화 게이트를 데몬 응답 수준에서 고정한다.
    /// 내용이 동일하고 파일명에 같은 키워드("login")를 포함한 두 파일은
    /// 기저 점수가 같으므로, 페널티가 적용되는가("tests"를 언급하지 않은
    /// 과제 → test 파일 강등), 언급 시 게이트가 꺼지는가(경로 오름차순
    /// 동순위 → 알파벳상 앞선 test 파일이 1위)만 순서를 바꾼다.
    #[test]
    fn targets_rerank_demotes_test_path_only_when_task_is_not_about_tests() {
        let (_scratch, root) = tmpdir("targets-test-penalty");
        std::fs::write(root.join("a_login_test.rs"), "pub fn login() {}\n").unwrap();
        std::fs::write(root.join("z_login.rs"), "pub fn login() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        let mut top_path = |task: &str| {
            let resp = svc.handle(Request::Targets {
                task: task.into(),
                limit: Some(5),
                max_tier: None,
                precision: false,
                regions: false,
            });
            assert!(resp.ok, "targets({task}): {:?}", resp.error);
            resp.data()
                .get("targets")
                .and_then(Value::as_array)
                .and_then(|t| t.first())
                .and_then(|t| t["path"].as_str())
                .map(String::from)
                .expect("at least one target")
        };

        // 과제가 tests/specs를 언급하지 않으면: test 파일은 0.7로 강등되어
        // 동점이던 prod 파일 아래로 내려간다.
        assert_eq!(
            top_path("change login"),
            "z_login.rs",
            "non-test task must demote the test file below the tied production file"
        );

        // 과제가 tests를 언급하면: 페널티가 게이트 OFF되어 동순위가 경로
        // 오름차순으로 결정된다(a_login_test.rs < z_login.rs).
        assert_eq!(
            top_path("change login tests"),
            "a_login_test.rs",
            "test-naming task must gate the penalty off, leaving the path-ascending tie order"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn targets_facts_refuse_missing_graph_without_building_it() {
        let (_scratch, root) = tmpdir("targets-facts-missing-graph");
        std::fs::write(root.join("login.rs"), "pub fn login() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut service = Service::open(&root).unwrap();
        let graph_path = service.graph_db_path();
        assert!(!graph_path.exists(), "fixture starts with no graph file");
        let response = service.handle(Request::TargetsFacts {
            task: "change login".into(),
            limit: Some(8),
            relevance_only: false,
            stale_ok: false,
        });

        assert!(response.ok, "availability is a typed result: {response:?}");
        assert_eq!(response.data()["status"], "unavailable");
        assert_eq!(response.data()["reason"], "graph_missing");
        let relevance_only = service.handle(Request::TargetsFacts {
            task: "change login".into(),
            limit: Some(8),
            relevance_only: true,
            stale_ok: false,
        });
        assert_eq!(
            relevance_only.data(),
            response.data(),
            "the relevance-only path refuses on the same gate, with the same reason"
        );
        assert!(
            !graph_path.exists(),
            "a fact request must not create a missing graph"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn targets_facts_refuse_stale_graph_without_refreshing_it() {
        let (_scratch, root) = tmpdir("targets-facts-stale-graph");
        std::fs::write(root.join("login.rs"), "pub fn login() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut service = Service::open(&root).unwrap();
        let built = service.handle(Request::Targets {
            task: "change login".into(),
            limit: Some(8),
            max_tier: None,
            precision: false,
            regions: false,
        });
        assert!(built.ok, "fixture graph build: {built:?}");
        let graph_path = service.graph_db_path();
        let graph_before = std::fs::read(&graph_path).unwrap();
        std::fs::write(root.join("login.rs"), "pub fn login_v2() {}\n").unwrap();

        let response = service.handle(Request::TargetsFacts {
            task: "change login".into(),
            limit: Some(8),
            relevance_only: false,
            stale_ok: false,
        });

        assert!(response.ok, "availability is a typed result: {response:?}");
        assert_eq!(response.data()["status"], "unavailable");
        assert_eq!(response.data()["reason"], "graph_stale");
        let relevance_only = service.handle(Request::TargetsFacts {
            task: "change login".into(),
            limit: Some(8),
            relevance_only: true,
            stale_ok: false,
        });
        assert_eq!(
            relevance_only.data(),
            response.data(),
            "the relevance-only path refuses on the same gate, with the same reason"
        );
        assert_eq!(
            std::fs::read(&graph_path).unwrap(),
            graph_before,
            "a fact request must not refresh a stale graph"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// HEAD of the fixture repository at `root`.
    fn head_of(root: &Path) -> String {
        pixel_index::gitsync::rev_parse_head(root).expect("a committed fixture")
    }

    /// A `targets_facts` request for `task`, full or relevance-only.
    fn facts(service: &mut Service, task: &str, relevance_only: bool) -> Value {
        service
            .handle(Request::TargetsFacts {
                task: task.into(),
                limit: Some(8),
                relevance_only,
                stale_ok: false,
            })
            .data()
            .clone()
    }

    /// The case behind 214 of 474 unbriefed prompts (#1032): the daemon
    /// brought its content to the new HEAD, but the gate compared HEAD with
    /// the base shard's commit, which only a rebuild moves, and closed every
    /// prompt as `index_stale`.
    #[test]
    fn targets_facts_should_open_once_the_index_caught_up_with_a_commit() {
        let (_scratch, root) = tmpdir("targets-facts-caught-up");
        std::fs::write(root.join("login.rs"), "pub fn login() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let base = head_of(&root);
        let mut service = Service::open(&root).unwrap();
        let built = service.handle(Request::Targets {
            task: "change login".into(),
            limit: Some(8),
            max_tier: None,
            precision: false,
            regions: false,
        });
        assert!(built.ok, "fixture graph build: {built:?}");
        std::fs::write(root.join("session.rs"), "pub fn session() {}\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "add session"]);
        let moved = head_of(&root);
        // Before the catch-up the gate is right to refuse.
        assert_eq!(
            facts(&mut service, "change session", false)["reason"],
            "index_stale"
        );

        crate::daemon::Corpus::git_moved(&mut service);

        let status = service.index.read_or_recover().status();
        assert_eq!(
            status.commit_oid.as_deref(),
            Some(base.as_str()),
            "the base did not move"
        );
        assert_eq!(status.covered_head.as_deref(), Some(moved.as_str()));
        let full = facts(&mut service, "change session", false);
        assert_eq!(full["status"], "available", "{full}");
        let relevance_only = facts(&mut service, "change session", true);
        assert_eq!(relevance_only["status"], "available", "{relevance_only}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A daemon opened after the commit covers HEAD through its delta, while
    /// the base shard stays at the commit it was built at.
    #[test]
    fn targets_facts_should_open_on_a_delta_over_an_older_base() {
        let (_scratch, root) = tmpdir("targets-facts-delta");
        std::fs::write(root.join("login.rs"), "pub fn login() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let base = head_of(&root);
        drop(Service::open(&root).unwrap());
        std::fs::write(root.join("session.rs"), "pub fn session() {}\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "add session"]);
        let moved = head_of(&root);

        let mut service = Service::open(&root).unwrap();
        let built = service.handle(Request::Targets {
            task: "change session".into(),
            limit: Some(8),
            max_tier: None,
            precision: false,
            regions: false,
        });
        assert!(built.ok, "fixture graph build: {built:?}");
        let status = service.index.read_or_recover().status();
        assert_eq!(status.commit_oid.as_deref(), Some(base.as_str()));
        assert_eq!(status.covered_head.as_deref(), Some(moved.as_str()));
        let answer = facts(&mut service, "change session", false);
        assert_eq!(answer["status"], "available", "{answer}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A move wider than the bound is not refreshed on the serving path, and
    /// the index does not claim a HEAD it did not read.
    #[test]
    fn catch_up_head_should_leave_a_move_wider_than_its_bound_uncovered() {
        let (_scratch, root, mut service) = cached_git_service("catch-up-bound");
        let opened = head_of(&root);
        std::fs::write(root.join("a.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(root.join("b.rs"), "pub fn b() {}\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "two files"]);
        assert!(!service.catch_up_head_within(1));
        assert_eq!(
            service.index.read_or_recover().covered_head(),
            Some(opened.as_str())
        );
        // Two paths fit a bound of two, exactly.
        assert!(service.catch_up_head_within(2));
        assert_eq!(
            service.index.read_or_recover().covered_head(),
            Some(head_of(&root).as_str())
        );
        // Nothing moved since: covered, with nothing to refresh.
        assert!(service.catch_up_head_within(0));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A committed `login.rs` in a git fixture, served by a service whose
    /// git-state cache outlives the test (no TTL expiry mid-assertion).
    fn cached_git_service(tag: &str) -> (tempfile::TempDir, PathBuf, Service) {
        let (scratch, root) = tmpdir(tag);
        std::fs::write(root.join("login.rs"), "pub fn login() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let mut service = Service::open(&root).unwrap();
        service.git_state.ttl = Duration::from_secs(600);
        service.git_state.ref_ttl = Duration::from_secs(600);
        (scratch, root, service)
    }

    /// The agent rhythm is edit, then ask: the watcher batch in between
    /// leaves HEAD and the branch cached, and only `git status` runs again,
    /// so the snapshot still lists the edited file.
    #[test]
    fn an_edit_should_refresh_only_the_dirty_list_of_the_snapshot() {
        let (_scratch, root, mut service) = cached_git_service("snapshot-after-edit");
        let before = service.repo_snapshot();
        assert_eq!(service.git_state.lookups, 3, "head, branch, dirty");
        assert!(before.dirty.is_empty(), "{before:?}");

        std::fs::write(root.join("login.rs"), "pub fn login_edited() {}\n").unwrap();
        service.refresh_files(&[("login.rs", false)]);
        let after = service.repo_snapshot();
        assert_eq!(
            service.git_state.lookups, 4,
            "only the dirty list is looked up again"
        );
        assert_eq!(after.dirty, ["login.rs"]);
        assert_eq!(after.head, before.head);
        assert_eq!(after.branch, before.branch);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A writing op may move HEAD, the branch and the tree: all three are
    /// looked up again. Within the TTL nothing is.
    #[test]
    fn git_state_cache_should_serve_within_its_ttl_until_cleared() {
        let (_scratch, root, mut service) = cached_git_service("snapshot-clear");
        let first = service.repo_snapshot();
        let again = service.repo_snapshot();
        assert_eq!(service.git_state.lookups, 3);
        assert_eq!(first, again);
        service.git_state.clear();
        let _ = service.repo_snapshot();
        assert_eq!(service.git_state.lookups, 6);
        service.git_state.ttl = Duration::ZERO;
        service.git_state.ref_ttl = Duration::ZERO;
        let _ = service.repo_snapshot();
        assert_eq!(
            service.git_state.lookups, 9,
            "an expired value is looked up again"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A commit the watcher saw under `.git` drops HEAD and the branch, so
    /// the next snapshot names the new commit at once, whatever the TTL.
    #[test]
    fn a_head_move_should_drop_the_cached_head() {
        let (_scratch, root, mut service) = cached_git_service("snapshot-head-moved");
        let primed = service.repo_snapshot();
        std::fs::write(root.join("session.rs"), "pub fn session() {}\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "add session"]);
        assert_eq!(
            service.repo_snapshot().head,
            primed.head,
            "cached until told"
        );
        crate::daemon::Corpus::git_moved(&mut service);
        let moved = service.repo_snapshot();
        assert_ne!(moved.head, primed.head);
        assert_eq!(service.git_state.lookups, 6, "head, branch and dirty again");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// HEAD outlives the one-second TTL only while the watch covers `.git`,
    /// and stops as soon as the watcher may have lost an event.
    #[test]
    fn head_should_be_cached_longer_only_while_the_watch_covers_git() {
        let (_scratch, root, mut service) = cached_git_service("snapshot-ref-ttl");
        let report = |git_dir| crate::daemon::WatchReport {
            dirs: 1,
            recursive: true,
            elapsed: Duration::ZERO,
            git_dir,
        };
        service.git_state.ref_ttl = SNAPSHOT_CACHE_TTL;
        service.note_watch_ready(report(false));
        assert_eq!(service.git_state.ref_ttl, SNAPSHOT_CACHE_TTL);
        service.note_watch_ready(report(true));
        assert_eq!(service.git_state.ref_ttl, WATCHED_REF_TTL);
        assert_eq!(
            service.git_state.ttl,
            Duration::from_secs(600),
            "the dirty list keeps its own"
        );
        service.note_watcher_error("queue overflow");
        assert_eq!(service.git_state.ref_ttl, SNAPSHOT_CACHE_TTL);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The targets-facts gate reads HEAD fresh, so a commit made outside
    /// pixel stales the index at once, and the snapshot of that same answer
    /// carries the HEAD the gate judged, not the one cached before the
    /// commit: one read per request, shared.
    #[test]
    fn targets_facts_should_share_its_fresh_head_with_the_snapshot() {
        let (_scratch, root, mut service) = cached_git_service("targets-facts-one-head");
        let primed = service.repo_snapshot();
        std::fs::write(root.join("session.rs"), "pub fn session() {}\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "add session"]);
        let moved = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&root)
            .output()
            .unwrap();
        let moved = String::from_utf8(moved.stdout).unwrap().trim().to_string();
        assert_ne!(primed.head.as_deref(), Some(moved.as_str()));

        let response = service.handle(Request::TargetsFacts {
            task: "change session".into(),
            limit: Some(8),
            relevance_only: false,
            stale_ok: false,
        });
        assert_eq!(response.data()["reason"], "index_stale", "{response:?}");
        assert_eq!(
            response.snapshot.as_ref().and_then(|s| s.head.as_deref()),
            Some(moved.as_str()),
            "the snapshot must describe the HEAD the gate judged"
        );
        assert_eq!(service.git_state.lookups, 4, "primed 3, then one HEAD read");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn targets_facts_refuse_stale_index_without_reopening_it() {
        let (_scratch, root) = tmpdir("targets-facts-stale-index");
        std::fs::write(root.join("login.rs"), "pub fn login() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut service = Service::open(&root).unwrap();
        let built = service.handle(Request::Targets {
            task: "change login".into(),
            limit: Some(8),
            max_tier: None,
            precision: false,
            regions: false,
        });
        assert!(built.ok, "fixture graph build: {built:?}");
        let graph_path = service.graph_db_path();
        let graph_before = std::fs::read(&graph_path).unwrap();
        std::fs::write(root.join("session.rs"), "pub fn session() {}\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "add session"]);

        let response = service.handle(Request::TargetsFacts {
            task: "change session".into(),
            limit: Some(8),
            relevance_only: false,
            stale_ok: false,
        });

        assert!(response.ok, "availability is a typed result: {response:?}");
        assert_eq!(response.data()["status"], "unavailable");
        assert_eq!(response.data()["reason"], "index_stale");
        let relevance_only = service.handle(Request::TargetsFacts {
            task: "change session".into(),
            limit: Some(8),
            relevance_only: true,
            stale_ok: false,
        });
        assert_eq!(
            relevance_only.data(),
            response.data(),
            "the relevance-only path refuses on the same gate, with the same reason"
        );
        assert_eq!(
            std::fs::read(&graph_path).unwrap(),
            graph_before,
            "a fact request must not refresh a stale index or graph"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn targets_facts_repeat_identically_and_declare_fixed_inputs() {
        let (_scratch, root) = tmpdir("targets-facts-deterministic");
        std::fs::write(
            root.join("login.rs"),
            "pub fn login() {}\n#[cfg(test)] mod tests {}\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut service = Service::open(&root).unwrap();
        let built = service.handle(Request::Targets {
            task: "change login".into(),
            limit: Some(8),
            max_tier: None,
            precision: false,
            regions: false,
        });
        assert!(built.ok, "fixture graph build: {built:?}");
        let graph_path = service.graph_db_path();
        let graph_before = std::fs::read(&graph_path).unwrap();
        let request = || Request::TargetsFacts {
            task: "change login".into(),
            limit: Some(8),
            relevance_only: false,
            stale_ok: false,
        };
        let first = service.handle(request());
        let second = service.handle(request());

        assert!(first.ok, "first fact result: {first:?}");
        assert!(second.ok, "second fact result: {second:?}");
        assert_eq!(first.data(), second.data(), "same inputs yield same facts");
        assert_eq!(first.data()["status"], "available");
        let inputs = &first.data()["inputs"];
        assert_eq!(inputs["task"], "change login");
        assert_eq!(inputs["limit"], 8);
        assert_eq!(inputs["algorithm_version"], TARGETS_FACTS_ALGORITHM_VERSION);
        assert_eq!(
            inputs["algorithm_version"], 2,
            "version 2 is the first with `facts.relevance`"
        );
        assert_eq!(
            first.data()["facts"]["relevance"]["files_considered"],
            1,
            "the block is part of the deterministic facts"
        );
        assert!(!inputs["activity_reranking"].as_bool().unwrap());
        assert!(!inputs["semantic_fallback"].as_bool().unwrap());
        assert_eq!(
            inputs["graph_signature"],
            pixel_graph::build::freshness_signature(&root)
        );
        assert!(
            first.data()["facts"]["stats"].get("elapsed_ms").is_none(),
            "wall-clock timing is not part of deterministic facts"
        );
        assert!(
            first.data()["facts"].get("closed_world").is_none(),
            "fact packets must not carry the targets-manifest read/edit boundary"
        );
        let only = || Request::TargetsFacts {
            task: "change login".into(),
            limit: Some(8),
            relevance_only: true,
            stale_ok: false,
        };
        let (fast, fast_again) = (service.handle(only()), service.handle(only()));
        assert_eq!(fast.data(), fast_again.data(), "the fast path repeats too");
        assert_eq!(fast.data()["status"], "available");
        assert_eq!(
            fast.data()["inputs"],
            *inputs,
            "same gate, same declared inputs"
        );
        assert_eq!(
            fast.data()["facts"]["relevance"],
            first.data()["facts"]["relevance"],
            "the block is the one the full answer carries"
        );
        assert!(
            fast.data()["facts"].get("targets").is_none(),
            "the fast path ranks no targets"
        );
        assert_eq!(
            fast.epistemics.as_ref().map(|e| e.lower_bound),
            first.epistemics.as_ref().map(|e| e.lower_bound),
        );
        assert_eq!(
            std::fs::read(&graph_path).unwrap(),
            graph_before,
            "fact queries leave the published graph unchanged"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// S1 fix: ranked search must match a file whose basename contains a
    /// single word of a multi-word pattern ("gain ledger" → `ledger.ts`),
    /// not require the whole phrase to be a basename substring. Without the
    /// per-word filename signal, `ledger.ts` and `zzz_other.ts` (identical
    /// content) would tie on content density and sort by path — `zzz_other.ts`
    /// first. With it, `ledger.ts` ranks first on the filename word.
    #[test]
    fn search_scope_code_matches_per_word_filename() {
        let (_scratch, root) = tmpdir("search-per-word-filename");
        std::fs::write(root.join("ledger.ts"), "// gain ledger here\n").unwrap();
        std::fs::write(root.join("zzz_other.ts"), "// gain ledger here\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(Request::Search {
            paths: None,
            pattern: "gain ledger".into(),
            json: true,
            limit: Some(10),
            offset: None,
            scope: Some("code".into()),
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        });
        assert!(resp.ok, "ranked search: {:?}", resp.error);
        let matches = resp
            .data()
            .get("matches")
            .and_then(Value::as_array)
            .unwrap();
        let paths: Vec<&str> = matches.iter().filter_map(|m| m["path"].as_str()).collect();
        assert_eq!(
            paths.first().copied(),
            Some("ledger.ts"),
            "per-word filename signal must rank ledger.ts first, got {paths:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Phase 3 item 1 — the epistemics choke point: EVERY retrieval-class
    /// op's successful response must carry an `epistemics` object and a
    /// repo `snapshot`. This is the mechanical walk over `RETRIEVAL_OPS`
    /// that makes shipping a retrieval answer without epistemics a test
    /// failure, given the choke-point enforcement in `Service::handle`.
    #[test]
    fn every_retrieval_op_response_carries_epistemics_and_snapshot() {
        let (_scratch, root) = tmpdir("epistemics-walk");
        std::fs::write(
            root.join("a.ts"),
            "export function alpha(x: number): number { return x + 1 }\n\
             export function beta(x: number): number { return alpha(x) }\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        // Dirty edit so `changes` has something to report.
        std::fs::write(
            root.join("a.ts"),
            "export function alpha(x: number): number { return x + 2 }\n\
             export function beta(x: number): number { return alpha(x) }\n",
        )
        .unwrap();

        let mut svc = Service::open(&root).unwrap();
        // Never the real model: this walk only needs the envelope.
        svc.set_meaning(crate::meaning::testing::meaning(&root));
        let uid = {
            let sym = svc.handle(Request::Symbol {
                name: "alpha".into(),
                stale_ok: false,
            });
            sym.data()["symbols"][0]["uid"]
                .as_str()
                .unwrap()
                .to_string()
        };

        let requests: Vec<(&str, Request)> = vec![
            (
                "search",
                Request::Search {
                    pattern: "alpha".into(),
                    json: true,
                    limit: Some(10),
                    offset: None,
                    paths: None,
                    scope: None,
                    globs: Vec::new(),
                    types: Vec::new(),

                    stale_ok: false,
                },
            ),
            (
                "resolve",
                Request::Resolve {
                    phrase: "alpha".into(),
                    limit: Some(5),

                    stale_ok: false,
                },
            ),
            (
                "targets",
                Request::Targets {
                    task: "alpha beta".into(),
                    limit: Some(5),
                    max_tier: None,
                    precision: false,
                    regions: false,
                },
            ),
            (
                "targets_facts",
                Request::TargetsFacts {
                    task: "alpha beta".into(),
                    limit: Some(5),
                    relevance_only: false,
                    stale_ok: false,
                },
            ),
            (
                "meaning",
                Request::Meaning {
                    query: "alpha beta".into(),
                    limit: Some(5),

                    stale_ok: false,
                },
            ),
            (
                "impact",
                Request::Impact {
                    uid_or_name: "alpha".into(),
                    direction: "upstream".into(),
                    depth: Some(2),

                    stale_ok: false,
                },
            ),
            (
                "uses",
                Request::Uses {
                    uid_or_name: "alpha".into(),
                    role: "callers".into(),
                    offset: None,

                    stale_ok: false,
                },
            ),
            (
                "trace",
                Request::Trace {
                    from: "beta".into(),
                    to: "alpha".into(),

                    stale_ok: false,
                },
            ),
            (
                "changes",
                Request::Changes {
                    base: None,
                    offset: None,
                    include_tests: false,
                },
            ),
            ("review_gate", Request::ReviewGate { base: None }),
            (
                "context",
                Request::Context {
                    uid,
                    budget_tokens: Some(2000),

                    stale_ok: false,
                },
            ),
            (
                "symbol",
                Request::Symbol {
                    name: "alpha".into(),
                    stale_ok: false,
                },
            ),
            ("processes", Request::Processes { offset: None }),
            ("clusters", Request::Clusters { offset: None }),
            (
                "plan",
                Request::Plan {
                    prompt: None,
                    query: Some("dead-code".into()),
                    tag: None,
                    limit: None,
                },
            ),
            (
                "cycles",
                Request::Cycles {
                    tiers: Some("exact".into()),
                    max_nodes: None,
                    max_edges: None,
                    time_budget_ms: None,
                    max_components: None,
                },
            ),
        ];

        // The walk itself must cover the registry exactly — a new retrieval
        // op added to RETRIEVAL_OPS without a row here fails loudly.
        let walked: rustc_hash::FxHashSet<&str> = requests.iter().map(|(name, _)| *name).collect();
        for op in super::RETRIEVAL_OPS {
            assert!(
                walked.contains(op),
                "RETRIEVAL_OPS entry {op:?} not exercised by this test"
            );
        }

        for (name, req) in requests {
            assert_eq!(req.op_name(), name, "walk row mislabeled");
            let resp = svc.handle(req);
            assert!(resp.ok, "{name}: {:?}", resp.error);
            let epistemics = resp
                .epistemics
                .as_ref()
                .unwrap_or_else(|| panic!("{name}: retrieval response shipped WITHOUT epistemics"));
            assert!(
                !epistemics.basis.is_empty(),
                "{name}: epistemics.basis must name the answer's source"
            );
            // closed_world is always false: static analysis (tree-sitter)
            // is never complete — callbacks, dynamic dispatch, and
            // macro-generated calls are invisible to it. lower_bound still
            // flags resolution uncertainty (same-name unresolved calls).
            assert!(
                !epistemics.closed_world,
                "{name}: closed_world must always be false — static analysis is never complete: {epistemics:?}"
            );
            // The basis names the store the answer came from, per op: a
            // reader of `search` must not be told "code graph".
            let source = match name {
                "search" => "text index",
                "targets" | "resolve" => "text index + code graph",
                "changes" => "code graph + working-tree diff",
                "meaning" => "resident code-chunk embeddings",
                _ => "code graph",
            };
            assert!(
                epistemics.basis.starts_with(source),
                "{name}: basis must open with {source:?}: {:?}",
                epistemics.basis
            );
            let snapshot = resp
                .snapshot
                .as_ref()
                .unwrap_or_else(|| panic!("{name}: retrieval response shipped WITHOUT snapshot"));
            assert!(snapshot.head.is_some(), "{name}: snapshot must carry HEAD");
            // Retrieval answers carry the compact form: the dirty tree is
            // counted, never enumerated (one untracked vendor tree used to
            // turn every `symbol` answer into 240 KB).
            assert!(
                snapshot.dirty.is_empty(),
                "{name}: retrieval snapshot must not enumerate dirty paths, got {:?}",
                snapshot.dirty
            );
            let expected = pixel_index::gitsync::status_porcelain(&root).len() as u64;
            assert!(expected >= 1, "fixture must have a dirty file");
            assert_eq!(
                snapshot.dirty_count,
                Some(expected),
                "{name}: snapshot must count every dirty path"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    fn delta(fresh: bool, changed: usize, indexed: usize) -> pixel_graph::build::TreeDelta {
        pixel_graph::build::TreeDelta {
            fresh,
            changed: (0..changed)
                .map(|i| (format!("src/f{i}.ts"), i as u64))
                .collect(),
            removed: Vec::new(),
            indexed_files: indexed,
            signature: "cafe".to_string(),
        }
    }

    /// The gate turns a measured delta into one of three actions, and each
    /// pair of them is a different promise to the caller.
    ///
    /// A fresh graph must be `Ready`, not `Incremental`: the incremental
    /// path takes the store away, calls `apply_tree_delta` — which re-signs
    /// it even with nothing to change — and reopens it, so treating fresh
    /// as drifted makes a question write to the graph it is asking about.
    /// A drifted graph must never be `Ready`, which would answer from rows
    /// the tree no longer matches. And drift past the threshold is `Stale`
    /// rather than a minutes-long rebuild nobody asked for.
    #[test]
    fn the_evaluate_gate_should_answer_from_a_fresh_graph_and_never_rewrite_it() {
        assert_eq!(
            gate_action(Some(&delta(true, 0, 10)), DEFAULT_GRAPH_INCREMENTAL_MAX_PCT),
            GateAction::Ready,
            "a fresh graph is answered from directly"
        );
        // Fresh wins even where the drift would also have been applicable:
        // the two questions are not the same one.
        assert_eq!(
            gate_action(
                Some(&delta(true, 1, 100)),
                DEFAULT_GRAPH_INCREMENTAL_MAX_PCT
            ),
            GateAction::Ready
        );
    }

    #[test]
    fn the_evaluate_gate_should_apply_drift_under_the_threshold_before_answering() {
        assert_eq!(
            gate_action(
                Some(&delta(false, 1, 100)),
                DEFAULT_GRAPH_INCREMENTAL_MAX_PCT
            ),
            GateAction::Incremental,
            "a drifted graph must not be answered from as-is"
        );
    }

    #[test]
    fn the_evaluate_gate_should_refuse_rather_than_rebuild_past_the_threshold() {
        assert_eq!(
            gate_action(
                Some(&delta(false, 99, 100)),
                DEFAULT_GRAPH_INCREMENTAL_MAX_PCT
            ),
            GateAction::Stale,
            "a full rebuild is never a side effect of a question"
        );
        assert_eq!(
            gate_action(Some(&delta(false, 1, 100)), 0),
            GateAction::Stale,
            "the incremental path disabled means stale, not ready"
        );
    }

    /// No delta at all is "built before signatures existed", or written by
    /// an update that withheld its signature. Either way the graph cannot
    /// be shown to describe the tree, so it is stale — never ready.
    #[test]
    fn a_graph_with_no_usable_signature_should_be_stale() {
        assert_eq!(
            gate_action(None, DEFAULT_GRAPH_INCREMENTAL_MAX_PCT),
            GateAction::Stale
        );
        assert_eq!(gate_action(None, 100), GateAction::Stale);
    }

    fn evaluation_with(
        depth_cap: u32,
        depth_cap_dropped_frontier: bool,
        time_budget_ms: u64,
        time_budget_hit: bool,
    ) -> pixel_graph::predicate::Evaluation {
        pixel_graph::predicate::Evaluation {
            status: pixel_graph::predicate::Status::AbsentInSnapshot,
            traversal: pixel_graph::predicate::Traversal::Callees,
            coverage: pixel_graph::predicate::Coverage {
                traversal_exhausted: true,
                depth_cap,
                depth_cap_dropped_frontier,
                time_budget_ms,
                time_budget_hit,
                visited: 3,
                unresolved_same_name_sites: 0,
                tiers: vec![pixel_graph::Tier::Exact],
                edge_kinds: Vec::new(),
            },
            witness: pixel_graph::predicate::Witness::None,
        }
    }

    /// A cap that fired is what turns an answer into a lower bound, and
    /// `derive_epistemics` reads exactly this list: empty means
    /// `lower_bound: false`, i.e. "nothing cut this answer short". So the
    /// list has to be empty when no cap fired and has to name the cap that
    /// did, with the number that would raise it — a placeholder string
    /// would set the flag while telling the caller nothing to act on.
    #[test]
    fn an_evaluation_that_hit_no_cap_should_claim_none() {
        assert!(evaluate_caps(&evaluation_with(8, false, 2_000, false)).is_empty());
    }

    #[test]
    fn a_dropped_frontier_should_be_named_as_a_cap_with_the_depth_to_raise() {
        let caps = evaluate_caps(&evaluation_with(8, true, 2_000, false));
        assert_eq!(caps.len(), 1, "{caps:?}");
        assert!(caps[0].contains("depth cap 8"), "{caps:?}");
        assert!(caps[0].contains("frontier"), "{caps:?}");
    }

    #[test]
    fn an_expired_time_budget_should_be_named_as_a_cap_with_its_duration() {
        let caps = evaluate_caps(&evaluation_with(8, false, 2_000, true));
        assert_eq!(caps.len(), 1, "{caps:?}");
        assert!(caps[0].contains("2000ms"), "{caps:?}");
        assert!(caps[0].contains("budget"), "{caps:?}");
    }

    /// Both caps firing must both be reported: a reader raising only the
    /// one they were told about would get the same truncated answer again.
    #[test]
    fn both_caps_firing_should_both_be_reported() {
        let caps = evaluate_caps(&evaluation_with(4, true, 50, true));
        assert_eq!(caps.len(), 2, "{caps:?}");
        assert!(caps.iter().any(|c| c.contains("depth cap 4")), "{caps:?}");
        assert!(caps.iter().any(|c| c.contains("50ms")), "{caps:?}");
    }

    /// The incremental/full decision is what keeps an agent's
    /// edit-then-`impact` loop at seconds instead of a full rebuild per
    /// cycle; the threshold is the documented `PIXEL_GRAPH_INCREMENTAL_MAX_PCT`
    /// contract (percentage of indexed files, `0` = always rebuild).
    #[test]
    fn incremental_allowed_follows_the_percentage_threshold() {
        // 2 of 10 files = 20 %: at the default threshold, incremental.
        assert!(incremental_allowed(
            2,
            10,
            DEFAULT_GRAPH_INCREMENTAL_MAX_PCT
        ));
        // 3 of 10 = 30 %: rebuild.
        assert!(!incremental_allowed(
            3,
            10,
            DEFAULT_GRAPH_INCREMENTAL_MAX_PCT
        ));
        // 1 of 5 = 20 % still incremental; 3 of 5 (the test fixture) is not.
        assert!(incremental_allowed(1, 5, 20));
        assert!(!incremental_allowed(3, 5, 20));
        // `0` disables the incremental path even for a single file.
        assert!(!incremental_allowed(1, 10_000, 0));
        // `100` never rebuilds for drift alone.
        assert!(incremental_allowed(10_000, 10_000, 100));
        // An empty graph has nothing to update incrementally.
        assert!(!incremental_allowed(1, 0, 20));
        // Removals count as drift too: 2 000 of 10 000 is the last
        // incremental size at 20 %, 2 001 is not.
        assert!(incremental_allowed(2_000, 10_000, 20));
        assert!(!incremental_allowed(2_001, 10_000, 20));
    }

    /// `impact`'s named caps must reach `derive_epistemics`: a report whose
    /// symbol lists were cut at the cap is a lower-bound answer with a
    /// `RESULT_CAPPED` warning, never a silently sampled one. A report with
    /// nothing cut adds neither.
    #[test]
    fn impact_caps_reach_epistemics() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let fid = store.replace_file("src/a.ts", "oid", "ts").unwrap();
        let handler = store
            .insert_symbol(
                fid,
                "src/a.ts#handler#function",
                "handler",
                "handler",
                SymbolKind::Function,
                1,
                5,
                "",
            )
            .unwrap();
        // 25 distinct referrers against the 20-item cap: the report lists 20
        // and names the cut with the real total.
        for i in 0..25u32 {
            let name = format!("caller{i}");
            let src = store
                .insert_symbol(
                    fid,
                    &format!("src/a.ts#{name}#function"),
                    &name,
                    &name,
                    SymbolKind::Function,
                    10 + i,
                    12 + i,
                    "",
                )
                .unwrap();
            store
                .insert_edge(&EdgeRow {
                    src_id: src,
                    dst_id: handler,
                    kind: EdgeKind::References,
                    tier: Tier::Probable,
                    site_line: 11 + i,
                    site_byte: None,
                    receiver: Some("on".to_string()),
                    callee: None,
                })
                .unwrap();
        }
        let other = store
            .insert_symbol(
                fid,
                "src/a.ts#other#function",
                "other",
                "other",
                SymbolKind::Function,
                100,
                105,
                "",
            )
            .unwrap();
        let single = store
            .insert_symbol(
                fid,
                "src/a.ts#single#function",
                "single",
                "single",
                SymbolKind::Function,
                110,
                115,
                "",
            )
            .unwrap();
        store
            .insert_edge(&EdgeRow {
                src_id: other,
                dst_id: single,
                kind: EdgeKind::References,
                tier: Tier::Probable,
                site_line: 106,
                site_byte: None,
                receiver: None,
                callee: None,
            })
            .unwrap();

        let cut = bridge::impact(&store, "src/a.ts#handler#function", "upstream", 3).unwrap();
        assert_eq!(cut["truncated"].as_bool(), Some(true), "{cut}");
        assert_eq!(cut["referenced_by_total"], 25, "{cut}");
        assert_eq!(
            cut["caps"],
            json!(["referenced_by truncated at 20 of 25 referencing symbols"]),
            "{cut}"
        );
        let (epistemics, warnings) = derive_epistemics("impact", &cut);
        assert!(epistemics.lower_bound, "{epistemics:?}");
        assert!(
            epistemics.basis.contains("truncated at 20 of 25"),
            "{epistemics:?}"
        );
        assert!(
            warnings.iter().any(|w| w.code == "RESULT_CAPPED"),
            "{warnings:?}"
        );

        // Nothing cut: no cap, no warning, no lower-bound downgrade.
        let plain = bridge::impact(&store, "src/a.ts#single#function", "upstream", 3).unwrap();
        assert_eq!(plain["truncated"].as_bool(), Some(false), "{plain}");
        assert_eq!(plain["referenced_by_total"], 1, "{plain}");
        assert_eq!(plain["caps"], json!([]), "{plain}");
        let (epistemics, warnings) = derive_epistemics("impact", &plain);
        assert!(!epistemics.lower_bound, "{epistemics:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// Phase 3 item 2 — targets honesty: when the bounded content probe
    /// cap fires for a keyword, the targets envelope must say lower_bound
    /// and NAME the cap; the "exhaustive" sentence must not be emitted.
    #[test]
    fn targets_probe_cap_sets_lower_bound_and_names_the_cap() {
        let (_scratch, root) = tmpdir("targets-probe-cap");
        // 12 files x 100 lines = 1,200 word-bounded matches of "needle" —
        // comfortably beyond CONTENT_PROBE_LIMIT (currently 1,000).
        for f in 0..12 {
            let body: String = (0..100)
                .map(|i| format!("// needle occurrence {f}-{i}\n"))
                .collect();
            std::fs::write(root.join(format!("f{f}.rs")), body).unwrap();
        }
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "many"]);

        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(Request::Targets {
            task: "needle probe".into(),
            limit: Some(20),
            max_tier: None,
            precision: false,
            regions: false,
        });
        assert!(resp.ok, "targets: {:?}", resp.error);
        let envelope = &resp.data()["envelope"];
        assert_eq!(
            envelope["lower_bound"].as_bool(),
            Some(true),
            "probe cap must force lower_bound: {envelope:?}"
        );
        let caps = envelope["caps"].as_array().unwrap();
        assert!(
            caps.iter().any(|c| {
                let s = c.as_str().unwrap_or_default();
                s.contains(&format!("content probe truncated at {CONTENT_PROBE_LIMIT}"))
                    && s.contains("'needle'")
            }),
            "the fired probe cap must be NAMED with its keyword: {caps:?}"
        );
        let closed_world = resp.data()["closed_world"].as_str().unwrap();
        assert!(
            !closed_world.contains("This list is exhaustive"),
            "capped probe must not claim exhaustiveness: {closed_world}"
        );
        assert!(
            closed_world.contains(&format!("content probe truncated at {CONTENT_PROBE_LIMIT}")),
            "the bounded phrasing must name the cap: {closed_world}"
        );
        // And the envelope-level epistemics must agree.
        let epistemics = resp.epistemics.as_ref().unwrap();
        assert!(!epistemics.closed_world && epistemics.lower_bound);
        assert!(
            epistemics
                .basis
                .contains(&format!("content probe truncated at {CONTENT_PROBE_LIMIT}"))
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Phase 3 item 2 — the content probe is word-bounded: keyword "auth"
    /// must not count "authorized"/"oauthToken" mentions as content signal.
    #[test]
    fn targets_content_probe_is_word_bounded() {
        let (_scratch, root) = tmpdir("targets-word-bound");
        // Only substring mentions of "auth" — no word-bounded occurrence.
        std::fs::write(
            root.join("substr.rs"),
            "// authorized oauthToken authentication\n",
        )
        .unwrap();
        // A real word-bounded occurrence.
        std::fs::write(root.join("word.rs"), "// auth flow lives here\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(Request::Targets {
            task: "auth handling".into(),
            limit: Some(10),
            max_tier: None,
            precision: false,
            regions: false,
        });
        assert!(resp.ok, "targets: {:?}", resp.error);
        let targets = resp.data()["targets"].as_array().unwrap();
        let content_reason = |path: &str| -> bool {
            targets
                .iter()
                .filter(|t| t["path"].as_str() == Some(path))
                .flat_map(|t| t["reasons"].as_array().cloned().unwrap_or_default())
                .any(|r| {
                    r.as_str().unwrap_or_default().contains("content matches")
                        && r.as_str().unwrap_or_default().contains("auth")
                })
        };
        assert!(
            content_reason("word.rs"),
            "word-bounded 'auth' occurrence must count as content signal: {targets:?}"
        );
        assert!(
            !content_reason("substr.rs"),
            "substring-only mentions must NOT count as 'auth' content signal: {targets:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Phase 3 item 3 — resolve surfaces the tier and scan-cap state in its
    /// serialized output, and an exact-unique identifier resolves as
    /// `resolved` (not permanently `ranked`).
    #[test]
    fn resolve_reports_tier_basis_and_resolved_confidence() {
        let (_scratch, root) = tmpdir("resolve-honesty");
        std::fs::write(
            root.join("a.ts"),
            "export function uniqueTargetFn(): number { return 1 }\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(Request::Resolve {
            phrase: "uniqueTargetFn".into(),
            limit: Some(5),

            stale_ok: false,
        });
        assert!(resp.ok, "resolve: {:?}", resp.error);
        let data = resp.data();
        assert_eq!(
            data["confidence"].as_str(),
            Some("resolved"),
            "exact-unique identifier must resolve: {data:?}"
        );
        assert_eq!(data["scan_capped"].as_bool(), Some(false));
        assert!(
            data["basis"].as_str().unwrap_or_default().contains("ident"),
            "output must say which tier matched: {data:?}"
        );
        let epistemics = resp.epistemics.as_ref().unwrap();
        assert!(
            epistemics.basis.contains("ident"),
            "envelope epistemics must carry the tier basis: {epistemics:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn facts_lazy_ingest_failure_is_returned() {
        let (_scratch, root) = tmpdir("facts-lazy-ingest-failure");
        std::fs::write(root.join("a.rs"), "pub fn a() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut svc = Service::open(&root).unwrap();
        std::fs::remove_dir_all(root.join(".git")).unwrap();

        let error = match svc.facts_open_and_catch_up() {
            Ok(_) => panic!("lazy ingest must report a missing Git repository"),
            Err(error) => error,
        };
        assert!(error.contains("facts lazy ingest failed"), "{error}");

        let _ = std::fs::remove_dir_all(&root);
    }

    fn history_query(read_only: bool) -> Request {
        Request::History {
            query: "login".into(),
            facet: None,
            limit: Some(5),
            read_only,
        }
    }

    /// Every facts request after the first reads the store already open:
    /// no `.pixel` trust check, no DDL. A db another process replaced (a
    /// rebuild, a reset) is reopened, so its trust check runs again.
    #[test]
    fn facts_requests_should_reuse_the_open_store_until_the_db_file_changes() {
        let (_scratch, root) = tmpdir("facts-store-kept");
        std::fs::write(root.join("login.rs"), "pub fn login() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let mut svc = Service::open(&root).unwrap();
        svc.facts_warmer_started.store(true, Ordering::SeqCst);

        assert!(svc.handle(history_query(false)).ok);
        assert!(svc.handle(history_query(true)).ok);
        assert!(svc.handle(Request::Status {}).ok);
        assert!(svc.handle(history_query(false)).ok);
        assert_eq!(svc.facts_opens, 1, "one open serves every later request");

        let db = pixel_facts::store::history_db_path(&root);
        let moved = db.with_extension("moved");
        std::fs::copy(&db, &moved).unwrap();
        std::fs::remove_file(&db).unwrap();
        std::fs::rename(&moved, &db).unwrap();
        assert!(svc.handle(history_query(true)).ok);
        assert_eq!(svc.facts_opens, 2, "a replaced db file is opened again");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The kept store does not keep the trust verdict past its file: a
    /// `.pixel/` the repository now tracks is refused as soon as the db the
    /// store was opened on is replaced, as a checkout of it would.
    #[test]
    fn a_replaced_db_should_be_refused_when_the_repository_tracks_pixel() {
        let (_scratch, root) = tmpdir("facts-store-tracked");
        std::fs::write(root.join("login.rs"), "pub fn login() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let mut svc = Service::open(&root).unwrap();
        svc.facts_warmer_started.store(true, Ordering::SeqCst);
        assert!(svc.handle(history_query(false)).ok);

        let db = pixel_facts::store::history_db_path(&root);
        let copy = db.with_extension("copy");
        std::fs::copy(&db, &copy).unwrap();
        std::fs::remove_file(&db).unwrap();
        std::fs::rename(&copy, &db).unwrap();
        git(&root, &["add", "-f", ".pixel/history.db"]);
        let refused = svc.handle(history_query(true));
        assert!(!refused.ok, "{refused:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn status_should_recount_text_hunks_after_local_and_external_commits() {
        let (_scratch, root) = signals_repo("status-text-count");
        let mut svc = Service::open(&root).unwrap();
        let peer = FactsStore::open(&root).unwrap();
        peer.conn()
            .execute_batch(
                "INSERT INTO commits (id,oid) VALUES (1,'sample');
             INSERT INTO hunks (commit_id,path,added,removed)
             VALUES (1,'a.rs','text',''),(1,'b.rs','','text'),(1,'empty.rs','','');",
            )
            .unwrap();
        let count = |svc: &mut Service| {
            let response = svc.handle(Request::Status {});
            assert!(response.ok, "{response:?}");
            response.data()["facts"]["hunks_with_text"]
                .as_u64()
                .unwrap()
        };
        assert_eq!(count(&mut svc), 2);
        assert_eq!(count(&mut svc), 2);
        assert_eq!(svc.facts.as_ref().unwrap().hunk_scans, 1);
        peer.conn()
            .execute("UPDATE hunks SET added='new' WHERE path='empty.rs'", [])
            .unwrap();
        assert_eq!(count(&mut svc), 3);
        let open = svc.facts.as_mut().unwrap();
        open.store
            .conn()
            .execute("UPDATE hunks SET added='',removed=''", [])
            .unwrap();
        assert_eq!(count(&mut svc), 0);
        assert_eq!(count(&mut svc), 0);
        assert_eq!(svc.facts.as_ref().unwrap().hunk_scans, 3);

        // A count from an uncommitted transaction must not outlive rollback.
        let open = svc.facts.as_mut().unwrap();
        open.store
            .conn()
            .execute_batch("BEGIN; UPDATE hunks SET removed='text';")
            .unwrap();
        assert_eq!(open.text_hunks(), 3);
        open.store.conn().execute_batch("ROLLBACK").unwrap();
        assert_eq!(open.text_hunks(), 0);
    }

    /// `status` counts the repository's commits once per refs state: the
    /// prompt hook asks for it on every prompt, and `rev-list --all` only
    /// changes when a ref moves.
    #[test]
    fn status_should_count_commits_again_only_after_a_ref_moves() {
        let (_scratch, root) = tmpdir("facts-status-total");
        std::fs::write(root.join("login.rs"), "pub fn login() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let mut svc = Service::open(&root).unwrap();
        svc.facts_warmer_started.store(true, Ordering::SeqCst);
        assert!(svc.handle(history_query(false)).ok);
        let total = |svc: &mut Service| {
            svc.handle(Request::Status {}).data()["facts"]["total_commits"].clone()
        };

        assert_eq!(total(&mut svc), 1);
        assert_eq!(total(&mut svc), 1);
        assert_eq!(svc.rev_list_runs, 1, "the refs did not move");

        std::fs::write(root.join("session.rs"), "pub fn session() {}\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "add session"]);
        assert_eq!(total(&mut svc), 2);
        assert_eq!(svc.rev_list_runs, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Issue #487 at the op: with the oldest diff outside the window, a
    /// token found only there is reported as not found *within the indexed
    /// diffs*, and one found later says its first_seen may not be the
    /// origin. A path answer reads metadata only and carries no coverage.
    #[test]
    fn op_lifecycle_states_the_diff_coverage_of_every_token_answer() {
        let (_scratch, root) = tmpdir("lifecycle-coverage");
        std::fs::write(root.join("old.rs"), "fn legacy_token() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        let old_date = format!(
            "{} +0000",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                - 400 * 86_400
        );
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["commit", "-qm", "old"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("GIT_AUTHOR_DATE", &old_date)
            .env("GIT_COMMITTER_DATE", &old_date)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        std::fs::write(root.join("new.rs"), "fn fresh_token() {}\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "new"]);
        let mut facts = FactsStore::open(&root).unwrap();
        let options = pixel_facts::ingest::IngestOptions {
            limits: pixel_facts::store::HistoryLimits {
                budget_bytes: u64::MAX,
                window_days: Some(365),
            },
            ..pixel_facts::ingest::IngestOptions::default()
        };
        let report = pixel_facts::ingest::ingest_until_fresh_within(
            &mut facts,
            &options,
            std::time::Duration::from_secs(30),
        )
        .unwrap();
        assert!(report.fresh, "{report:?}");
        let mut svc = Service::open(&root).unwrap();
        // No warm loop outliving the test: the index is already fresh.
        svc.facts_warmer_started.store(true, Ordering::SeqCst);

        let missing = svc.op_lifecycle(None, Some("legacy_token"), false).unwrap();
        assert_eq!(missing["first_seen"], Value::Null, "{missing}");
        assert_eq!(
            missing["coverage"],
            serde_json::to_value(pixel_facts::lifecycle::DiffCoverage::from_counts(
                "legacy_token",
                false,
                1,
                1
            ))
            .unwrap(),
            "{missing}"
        );
        assert_eq!(missing["index_state"]["diffs_evicted"], 1, "{missing}");

        let found = svc.op_lifecycle(None, Some("fresh_token"), false).unwrap();
        assert_eq!(found["total_touches"], 1, "{found}");
        assert_eq!(found["coverage"]["lower_bound"], true, "{found}");
        assert_eq!(found["coverage"]["first_seen_exact"], false, "{found}");

        let by_path = svc
            .op_lifecycle(Some("old.rs"), Some("legacy_token"), false)
            .unwrap();
        assert_eq!(by_path["what"], "old.rs", "{by_path}");
        assert!(by_path.get("coverage").is_none(), "{by_path}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two files, one commit, `login.rs` edited in a second commit and
    /// dirty in the tree: enough history for the signals and the facts
    /// index to have something to report.
    fn signals_repo(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let (scratch, root) = tmpdir(tag);
        std::fs::write(
            root.join("login.rs"),
            "pub fn login(user: &str) -> bool { !user.is_empty() }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("caller.rs"),
            "use crate::login::login;\npub fn go() { login(\"a\"); }\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        std::fs::write(
            root.join("login.rs"),
            "pub fn login(user: &str) -> bool { user.len() > 1 }\n",
        )
        .unwrap();
        git(&root, &["commit", "-qam", "tighten login"]);
        std::fs::write(
            root.join("login.rs"),
            "pub fn login(user: &str) -> bool { user.len() > 2 }\n",
        )
        .unwrap();
        (scratch, root)
    }

    /// `status.facts` is how an agent sees whether history queries are
    /// answerable: phase A done, commit counts, diff text present.
    #[test]
    fn facts_visibility_reports_the_history_index_before_and_after_ingest() {
        let (_scratch, root) = signals_repo("facts-visibility");
        // An open service must not have created the db either.
        let _svc = Service::open(&root).unwrap();
        let before = facts_visibility(&root);
        assert_eq!(before, json!({"present": false}), "{before}");
        assert!(
            !pixel_facts::store::history_db_path(&root).exists(),
            "status must not create history.db"
        );

        let mut facts = FactsStore::open(&root).unwrap();
        let report = pixel_facts::ingest::ingest_until_fresh_within(
            &mut facts,
            &pixel_facts::ingest::IngestOptions::default(),
            std::time::Duration::from_secs(30),
        )
        .unwrap();
        assert!(report.fresh, "{report:?}");
        let after = facts_visibility(&root);
        assert_eq!(after["phase_a_done"], true, "{after}");
        assert_eq!(after["commits_indexed"], 2, "{after}");
        assert_eq!(after["total_commits"], 2, "{after}");
        assert_eq!(after["fresh"], true, "{after}");
        assert!(after["hunks_with_text"].as_i64().unwrap() >= 1, "{after}");
        assert_eq!(
            after["used_bytes"].as_u64(),
            Some(facts.used_bytes().unwrap()),
            "{after}"
        );
        assert_eq!(after["budget_bytes"].as_u64(), Some(268_435_456), "{after}");
        assert_eq!(after["diffs_evicted"], 0, "{after}");
        assert!(after["diff_coverage_since"].is_string(), "{after}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn op_note_sets_gets_lists_and_removes_annotations_keyed_by_repo_path() {
        let (_scratch, root) = signals_repo("op-note");
        let mut svc = Service::open(&root).unwrap();
        // The service keys rows by the canonical root (macOS's temp dir is
        // a symlink), so the absolute form must be canonical too.
        let abs = root.canonicalize().unwrap().join("login.rs");
        let set = svc
            .op_note(
                "set",
                Some(abs.to_str().unwrap()),
                Some("login"),
                Some("guard first"),
            )
            .unwrap();
        assert_eq!(set["ok"], true);
        assert_eq!(
            set["file"], "login.rs",
            "absolute paths key the repo-relative row"
        );
        let got = svc
            .op_note("get", Some("./login.rs"), Some("login"), None)
            .unwrap();
        assert_eq!(got["note"], "guard first");
        let list = svc.op_note("list", None, None, None).unwrap();
        assert_eq!(list["total"], 1, "{list}");
        assert_eq!(list["capped"], false);
        let listed = svc.op_note("list", Some("caller.rs"), None, None).unwrap();
        assert_eq!(listed["total"], 0);
        let rm = svc
            .op_note("rm", Some("login.rs"), Some("login"), None)
            .unwrap();
        assert_eq!(rm["removed"], true);
        let rm_again = svc
            .op_note("rm", Some("login.rs"), Some("login"), None)
            .unwrap();
        assert_eq!(rm_again["removed"], false);
        assert!(
            svc.op_note("get", Some("login.rs"), Some("login"), None)
                .unwrap()["note"]
                .is_null()
        );
        assert!(svc.op_note("set", Some("login.rs"), None, None).is_err());
        for (file, target) in [("", "login"), ("login.rs", ""), ("", "")] {
            for action in ["get", "rm"] {
                let err = svc
                    .op_note(action, Some(file), Some(target), None)
                    .unwrap_err();
                assert_eq!(
                    err,
                    format!("note {action} requires <file> <target>"),
                    "{action} {file:?} {target:?}"
                );
            }
        }
        assert!(svc.op_note("teleport", None, None, None).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn admitted_paths_lists_the_indexed_tree() {
        let (_scratch, root) = signals_repo("admitted-paths");
        let svc = Service::open(&root).unwrap();
        let mut paths = svc.admitted_paths();
        paths.sort();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(paths, vec!["caller.rs".to_string(), "login.rs".to_string()]);
    }

    /// `reconcile` runs the real reconciliation, never an empty answer: a
    /// repository whose remote cannot be fetched reports the fetch failure.
    #[test]
    fn op_reconcile_reports_a_fetch_it_cannot_make() {
        let (_scratch, root) = signals_repo("op-reconcile");
        let mut svc = Service::open(&root).unwrap();
        let out = svc.op_reconcile(None, None, None, None);
        let _ = std::fs::remove_dir_all(&root);
        let error = out.unwrap_err();
        assert!(error.starts_with("git fetch: "), "{error}");
    }

    #[test]
    fn op_map_lists_every_file_with_its_symbols_in_line_order() {
        let (_scratch, root) = signals_repo("op-map");
        let mut svc = Service::open(&root).unwrap();
        let map = svc.op_map(false).unwrap();
        assert_eq!(map["file_count"], 2, "{map}");
        assert_eq!(map["truncated"], false);
        assert!(map["symbol_count"].as_u64().unwrap() >= 2, "{map}");
        let files = map["files"].as_array().unwrap();
        let login = files
            .iter()
            .find(|f| f["path"] == "login.rs")
            .expect("login.rs");
        assert_eq!(login["symbols"][0]["name"], "login", "{login}");
        assert!(map.get("markdown").is_none());
        let md = svc.op_map(true).unwrap();
        assert!(md["markdown"].as_str().unwrap().contains("login"), "{md}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The reranker's signals: a file with commits behind it scores
    /// activity, an untouched candidate does not.
    #[test]
    fn engine_signals_scores_activity_for_files_with_history() {
        let (_scratch, root) = signals_repo("engine-signals");
        let mut svc = Service::open(&root).unwrap();
        let bundle = svc.engine_signals(&["login.rs".to_string(), "caller.rs".to_string()]);
        let login = bundle.activity.get("login.rs").copied().unwrap_or(0.0);
        let caller = bundle.activity.get("caller.rs").copied().unwrap_or(0.0);
        assert!(login > 0.0, "{:?}", bundle.activity);
        assert!(login >= caller, "{:?}", bundle.activity);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A repository with no commits has no `git log`: the failure is handed
    /// on as an empty map and still named, so the caller reports
    /// `activity_unavailable` instead of "this repository has no history".
    /// Before the hand-on, `compute_signals` re-ran the same failing scan.
    #[test]
    fn engine_signals_names_the_activity_failure_instead_of_rescanning() {
        let (_scratch, root) = tmpdir("engine-signals-commitless");
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("a.rs"), "fn a() {}\n").unwrap();
        let mut svc = Service::open(&root).unwrap();
        let bundle = svc.engine_signals(&["a.rs".to_string()]);
        assert!(
            bundle.activity_unavailable.is_some(),
            "a commitless repo must name the failed scan: {bundle:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A failure log speaks on the first failure and every doubling after
    /// it, so a permanently broken watcher cannot write one line per event.
    #[test]
    fn failure_log_reports_one_line_per_doubling() {
        let mut log = FailureLog::default();
        assert_eq!(log.count(), 0);
        let logged: Vec<bool> = (0..9).map(|_| log.record()).collect();
        assert_eq!(
            logged,
            [true, true, false, true, false, false, false, true, false]
        );
        assert_eq!(log.count(), 9);
    }

    #[test]
    fn ignore_control_refresh_reconciles_text_and_graph_stores() {
        let (_scratch, root) = tmpdir("watcher-ignore-transition");
        std::fs::write(root.join("visible.rb"), "def visible\nend\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let mut svc = Service::open(&root).unwrap();
        let db = svc.graph_db_path();
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        pixel_graph::build::build_graph(&root, &db).unwrap();

        std::fs::write(root.join("secret.rb"), "def watcherSecretNeedle\nend\n").unwrap();
        svc.refresh_file("secret.rb");
        assert_eq!(
            svc.index
                .read()
                .unwrap()
                .search("watcherSecretNeedle", None)
                .unwrap()
                .0
                .len(),
            1
        );
        assert!(
            GraphStore::open(&db)
                .unwrap()
                .file_by_path("secret.rb")
                .unwrap()
                .is_some()
        );

        std::fs::write(root.join(".gitignore"), "secret.rb\n").unwrap();
        svc.refresh_file(".gitignore");
        assert!(
            svc.index
                .read()
                .unwrap()
                .search("watcherSecretNeedle", None)
                .unwrap()
                .0
                .is_empty()
        );
        assert!(
            GraphStore::open(&db)
                .unwrap()
                .file_by_path("secret.rb")
                .unwrap()
                .is_none()
        );

        std::fs::write(root.join(".gitignore"), "").unwrap();
        svc.refresh_file(".gitignore");
        assert_eq!(
            svc.index
                .read()
                .unwrap()
                .search("watcherSecretNeedle", None)
                .unwrap()
                .0
                .len(),
            1
        );
        assert!(
            GraphStore::open(&db)
                .unwrap()
                .file_by_path("secret.rb")
                .unwrap()
                .is_some()
        );

        std::fs::write(root.join(".git/info/exclude"), "secret.rb\n").unwrap();
        svc.refresh_file(".git/info/exclude");
        assert!(
            svc.index
                .read()
                .unwrap()
                .search("watcherSecretNeedle", None)
                .unwrap()
                .0
                .is_empty()
        );
        assert!(
            GraphStore::open(&db)
                .unwrap()
                .file_by_path("secret.rb")
                .unwrap()
                .is_none()
        );
        std::fs::write(root.join(".git/info/exclude"), "").unwrap();
        svc.refresh_file(".git/info/exclude");
        assert_eq!(
            svc.index
                .read()
                .unwrap()
                .search("watcherSecretNeedle", None)
                .unwrap()
                .0
                .len(),
            1
        );
        assert!(
            GraphStore::open(&db)
                .unwrap()
                .file_by_path("secret.rb")
                .unwrap()
                .is_some()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The answer of an `if_stale` graph names what the call did, and the
    /// cost a kept or updated graph still pays is the check that chose it.
    #[test]
    fn graph_build_outcome_should_name_the_mode_and_split_off_the_check() {
        assert_eq!(
            graph_build_outcome(None, 900),
            (json!({"mode": "fresh"}), json!({"check_ms": 900}))
        );
        let incremental = json!({
            "incremental": true, "changed_files": 3, "removed_files": 1, "build_ms": 200,
        });
        assert_eq!(
            graph_build_outcome(Some(&incremental), 900),
            (
                json!({"mode": "incremental", "changed_files": 3, "removed_files": 1}),
                json!({"check_ms": 700, "apply_ms": 200}),
            )
        );
        let full = json!({
            "incremental": false, "reason": "threshold", "build_ms": 800,
            "stats": {"phases": {"extract_ms": 500}},
        });
        assert_eq!(
            graph_build_outcome(Some(&full), 900),
            (
                json!({"mode": "full", "reason": "threshold"}),
                json!({"extract_ms": 500, "check_ms": 100}),
            )
        );
        // A build longer than the measured total (clock skew between the
        // two reads) never wraps, and a record without phases still reports
        // the check.
        let bare = json!({"incremental": false, "reason": "missing", "build_ms": 1000});
        assert_eq!(
            graph_build_outcome(Some(&bare), 900),
            (
                json!({"mode": "full", "reason": "missing"}),
                json!({"check_ms": 0})
            )
        );
    }

    /// `prepare-repo` asks for `if_stale`: a graph that still matches the
    /// tree is kept as it is (same file on disk), a small drift is applied in
    /// place, a missing graph is built; without the flag the graph is always
    /// rebuilt (`rebuild-graph`, `prepare-repo --rebuild-graph`).
    #[test]
    fn graph_if_stale_should_keep_update_or_build_the_stored_graph() {
        use std::os::unix::fs::MetadataExt;
        let (_scratch, root) = tmpdir("graph-if-stale");
        for i in 0..10 {
            std::fs::write(
                root.join(format!("m{i}.rs")),
                format!("pub fn f{i}() -> u32 {{ {i} }}\n"),
            )
            .unwrap();
        }
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let graph = |if_stale: bool| {
            let mut svc = Service::open(&root).unwrap();
            let resp = svc.handle(Request::Graph { if_stale });
            assert!(resp.ok, "{resp:?}");
            resp.into_data()
        };
        let inode = |svc_root: &Path| {
            std::fs::metadata(
                svc_root
                    .join(pixel_index::index::SHARD_DIR)
                    .join(GRAPH_DB_FILE),
            )
            .unwrap()
            .ino()
        };

        let first = graph(true);
        assert_eq!(first["build"], json!({"mode": "full", "reason": "missing"}));
        assert_eq!(first["symbols"], 10, "{first}");
        assert!(first["phases"]["extract_ms"].is_u64(), "{first}");
        let built = inode(&root);

        let kept = graph(true);
        assert_eq!(kept["build"], json!({"mode": "fresh"}), "{kept}");
        assert_eq!(kept["symbols"], 10, "{kept}");
        assert!(kept["phases"]["check_ms"].is_u64(), "{kept}");
        assert_eq!(inode(&root), built, "a fresh graph is not rewritten");

        std::fs::write(root.join("m0.rs"), "pub fn g0() -> u32 { 0 }\n").unwrap();
        let updated = graph(true);
        assert_eq!(
            updated["build"],
            json!({"mode": "incremental", "changed_files": 1, "removed_files": 0}),
            "{updated}"
        );
        assert!(updated["phases"]["apply_ms"].is_u64(), "{updated}");

        let forced = graph(false);
        assert_eq!(
            forced["build"],
            json!({"mode": "full", "reason": "requested"})
        );
        assert_ne!(
            inode(&root),
            built,
            "a requested rebuild publishes a new file"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `prepare-repo --json` is how a CI log tells a reused index from a
    /// rebuilt one and names the slow graph phase: `status` carries the
    /// index open's layers, `graph` every build phase plus the publish.
    #[test]
    fn status_and_graph_should_report_where_the_time_went() {
        let (_scratch, root) = tmpdir("phase-timings");
        std::fs::write(root.join("login.rs"), "pub fn login() -> bool { true }\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        // A message no other fixture writes: the same tree committed in the
        // same second by another test gets the same OID, and the shared
        // shard cache then answers `shared_cache` instead of a build.
        let message = format!("init {}", root.display());
        git(&root, &["commit", "-qm", &message]);
        let open_of = |svc: &mut Service| {
            let status = svc.handle(Request::Status {});
            assert!(status.ok, "{status:?}");
            status.into_data()["index"]["open"].clone()
        };
        let first = open_of(&mut Service::open(&root).unwrap());
        assert_eq!(first["base"], "built_from_git", "{first}");
        assert_eq!(first["delta"], "none", "{first}");
        assert_eq!(first["overlay_files"], 0, "{first}");
        for key in ["base_ms", "delta_ms", "overlay_ms"] {
            assert!(first[key].is_u64(), "{key} in {first}");
        }
        let mut svc = Service::open(&root).unwrap();
        assert_eq!(open_of(&mut svc)["base"], "reused");

        let graph = svc.handle(Request::Graph { if_stale: false });
        assert!(graph.ok, "{graph:?}");
        let phases = graph.into_data()["phases"].clone();
        for key in [
            "collect_ms",
            "extract_ms",
            "store_ms",
            "concepts_ms",
            "imports_ms",
            "resolve_calls_ms",
            "resolve_references_ms",
            "verify_ms",
            "publish_ms",
        ] {
            assert!(phases[key].is_u64(), "{key} in {phases}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A graph update that fails under the watcher is counted and surfaced
    /// in `status` instead of being dropped: the daemon serves a stale index
    /// until the next tree walk, so the failure must be visible.
    #[test]
    fn failed_graph_update_is_counted_in_status() {
        let (_scratch, root) = tmpdir("watcher-failures");
        std::fs::write(root.join("login.rs"), "pub fn login() -> bool { true }\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let mut svc = Service::open(&root).unwrap();
        let graph_db = svc.graph_db_path();
        // The daemon graph path exists but is not a database (it is a
        // directory), so the update fails the way a locked or corrupt db
        // does while `graph_db_path().exists()` stays true.
        std::fs::create_dir_all(graph_db).unwrap();
        svc.refresh_file("login.rs");
        svc.refresh_files(&[("login.rs", false)]);
        // Through the transport hook the daemon loop calls, so the counting
        // path is covered end to end.
        crate::daemon::Corpus::watcher_error(&mut svc, "queue overflow");

        let status = svc.handle(Request::Status {});
        assert!(status.ok, "{status:?}");
        let data = status.into_data();
        assert_eq!(data["watcher"]["graph_update_failures"], 2, "{data}");
        assert_eq!(data["watcher"]["notify_errors"], 1, "{data}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The daemon adapter is the only wire between pixel-rank's Engine-3
    /// reranker and pixel-graph's pluggable `Reranker` — `resolve` reaches it
    /// through the trait object (invisible to the call graph), so nothing
    /// else covers it. An adapter that returned an empty vec would leave
    /// `resolve` reporting success with no matches at all; a no-op one would
    /// leave the candidate order pre-rerank. Pinned here: every candidate
    /// survives with its graph-side `id`/`tier`, and the order follows the
    /// weights table the adapter reads live.
    #[test]
    fn engine_reranker_preserves_candidates_and_applies_live_weights() {
        let signals = SignalBundle {
            activity: HashMap::from_iter([("hot.rs".to_string(), 1.0)]),
            ..SignalBundle::default()
        };
        let candidates = vec![
            RankedCandidate {
                id: 11,
                path: "cold.rs".into(),
                rrf_score: 1.0,
                tier: "P0".into(),
            },
            RankedCandidate {
                id: 22,
                path: "hot.rs".into(),
                rrf_score: 1.0,
                tier: "P0".into(),
            },
            RankedCandidate {
                id: 33,
                path: "cold.rs".into(),
                rrf_score: 0.5,
                tier: "P1".into(),
            },
        ];

        let reranked = EngineReranker::new("tighten the login path").rerank(candidates, &signals);

        let ids: Vec<u64> = reranked.iter().map(|c| c.id).collect();
        assert_eq!(
            ids,
            vec![22, 11, 33],
            "activity must lift hot.rs over an equal-rrf cold.rs, and a P1 candidate stays below \
             P0 whatever its score: {reranked:?}"
        );
        assert_eq!(reranked[0].path, "hot.rs", "{reranked:?}");
        assert_eq!(reranked[0].tier, "P0", "{reranked:?}");
        assert_eq!(reranked[2].tier, "P1", "{reranked:?}");
        // The score is the shared formula applied through the live weights
        // table, not a constant that happens to sort the same way.
        let weights =
            pixel_rank::rerank::RerankWeights::from(&pixel_rank::signals::SignalOptions::default());
        let expected = 1.0 * (1.0 + weights.activity * 1.0);
        assert!(
            (reranked[0].rrf_score - expected).abs() < 1e-9,
            "expected 1.0 * (1 + activity_weight * 1.0) = {expected}, got {}",
            reranked[0].rrf_score
        );
    }

    /// The per-path test penalty is gated on the phrase: a task that is not
    /// about tests demotes a test file (enough to fall below a production
    /// file with a lower rrf), a task that names tests does not.
    #[test]
    fn engine_reranker_test_penalty_follows_the_phrase() {
        let candidates = vec![
            RankedCandidate {
                id: 1,
                path: "tests/login_test.rs".into(),
                rrf_score: 1.2,
                tier: "P0".into(),
            },
            RankedCandidate {
                id: 2,
                path: "login.rs".into(),
                rrf_score: 1.0,
                tier: "P0".into(),
            },
        ];
        let paths = |reranked: Vec<RankedCandidate>| -> Vec<String> {
            reranked.into_iter().map(|c| c.path).collect()
        };

        assert_eq!(
            paths(
                EngineReranker::new("tighten the login path")
                    .rerank(candidates.clone(), &SignalBundle::default())
            ),
            vec!["login.rs".to_string(), "tests/login_test.rs".to_string()],
            "1.2 * 0.7 = 0.84 must fall below 1.0 when the phrase is not about tests"
        );
        assert_eq!(
            paths(
                EngineReranker::new("tighten the login tests")
                    .rerank(candidates, &SignalBundle::default())
            ),
            vec!["tests/login_test.rs".to_string(), "login.rs".to_string()],
            "a phrase naming tests gates the penalty off, so the higher rrf wins"
        );
    }

    /// The per-path test penalty shared by `op_targets_mode`'s rerank and
    /// `EngineReranker`. A test path is demoted (0.7) only when the task does
    /// not itself name tests/specs: a test file is a *worse* target for a
    /// production task but a *better* one for a task that names tests. Pins
    /// the ``&& !mentions_tests`` guard against both flips the gate can make
    /// (``&&``↔``||`` and deleting the ``!``).
    #[test]
    fn probe_keywords_add_new_expansions_up_to_the_cap() {
        let own = |words: &[&str]| words.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            probe_keywords(&own(&["a", "b"]), own(&["b", "c", "d", "e", "f", "g"])),
            own(&["a", "b", "c", "d", "e", "f"])
        );
        assert_eq!(
            probe_keywords(&own(&["a", "b", "c", "d", "e", "f", "g"]), own(&["h"])),
            own(&["a", "b", "c", "d", "e", "f", "g"])
        );
        assert_eq!(probe_keywords(&own(&["a"]), own(&["x"])), own(&["a", "x"]));
    }

    #[test]
    fn same_context_edge_needs_every_identifying_field_equal() {
        use pixel_graph::store::{EdgeKind, Tier};
        let base = EdgeRow {
            src_id: 1,
            dst_id: 2,
            kind: EdgeKind::Calls,
            tier: Tier::Exact,
            site_line: 3,
            site_byte: None,
            receiver: None,
            callee: None,
        };
        let receiver = EdgeRow {
            receiver: Some("x".into()),
            callee: Some("y".into()),
            ..base.clone()
        };
        assert!(same_context_edge(&base, &receiver));
        for other in [
            EdgeRow {
                src_id: 9,
                ..base.clone()
            },
            EdgeRow {
                dst_id: 9,
                ..base.clone()
            },
            EdgeRow {
                kind: EdgeKind::Imports,
                ..base.clone()
            },
            EdgeRow {
                tier: Tier::Probable,
                ..base.clone()
            },
            EdgeRow {
                site_line: 9,
                ..base.clone()
            },
        ] {
            assert!(!same_context_edge(&base, &other), "{other:?}");
        }
    }

    #[test]
    fn map_truncates_only_past_the_file_cap() {
        assert!(!map_truncated(MAP_FILE_CAP - 1));
        assert!(!map_truncated(MAP_FILE_CAP));
        assert!(map_truncated(MAP_FILE_CAP + 1));
    }

    #[test]
    fn task_mentions_tests_matches_whole_words_only() {
        assert!(task_mentions_tests("fix the login tests"));
        assert!(task_mentions_tests("update Spec, please"));
        assert!(!task_mentions_tests("fix the latest login"));
        assert!(!task_mentions_tests("contest attestation"));
    }

    #[test]
    fn op_targets_test_penalty_follows_the_phrase() {
        let test_path = "tests/login_test.rs";
        let prod_path = "login.rs";
        // Task not about tests: the test path is demoted, production untouched.
        assert_eq!(
            test_penalty(test_path, false),
            0.7,
            "non-test task demotes test file"
        );
        assert_eq!(test_penalty(prod_path, false), 1.0);
        // Task that names tests: the test path is the better target, no demotion.
        assert_eq!(
            test_penalty(test_path, true),
            1.0,
            "test-naming task keeps test file"
        );
        assert_eq!(test_penalty(prod_path, true), 1.0);
    }

    /// Rename fixture: a TS definition plus a caller that imports it.
    fn rename_root(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let (scratch, root) = tmpdir(tag);
        std::fs::write(
            root.join("login.ts"),
            "export function loginUser(name: string): boolean {\n    return name.length > 0;\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("caller.ts"),
            "import { loginUser } from \"./login\";\nexport function go(): boolean {\n    return loginUser(\"x\");\n}\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        (scratch, root)
    }

    fn rename_req(name: &str, new_name: &str) -> Request {
        Request::Rename {
            name: name.to_string(),
            new_name: new_name.to_string(),
            file: None,
            uid: None,
            dry_run: false,
        }
    }

    /// The happy path end to end through the service: dry-run plans without
    /// writing, a real call rewrites the files and drops the cached graph.
    #[test]
    fn op_rename_dry_run_then_apply() {
        let (_scratch, root) = rename_root("rename-apply");
        let mut svc = Service::open(&root).unwrap();
        let before = std::fs::read_to_string(root.join("caller.ts")).unwrap();

        let mut dry = rename_req("loginUser", "authenticate");
        if let Request::Rename { dry_run, .. } = &mut dry {
            *dry_run = true;
        }
        let resp = svc.handle(dry);
        assert!(resp.ok, "{resp:?}");
        let result = resp.result.unwrap();
        assert_eq!(result["dry_run"], json!(true));
        assert!(result["edit_count"].as_u64().unwrap() >= 3);
        assert_eq!(
            std::fs::read_to_string(root.join("caller.ts")).unwrap(),
            before,
            "dry-run must not write"
        );

        let resp = svc.handle(rename_req("loginUser", "authenticate"));
        assert!(resp.ok, "{resp:?}");
        let result = resp.result.unwrap();
        assert_eq!(result["dry_run"], json!(false));
        assert_eq!(result["applied"].as_array().unwrap().len(), 2);
        let caller = std::fs::read_to_string(root.join("caller.ts")).unwrap();
        assert!(caller.contains("import { authenticate }"), "{caller}");
        assert!(caller.contains("return authenticate("), "{caller}");
        // The graph handle was dropped: a follow-up symbol lookup sees the
        // new name, not the pre-rename snapshot.
        let sym = svc.handle(Request::Symbol {
            name: "authenticate".to_string(),
            stale_ok: false,
        });
        assert!(sym.ok, "{sym:?}");
        assert!(
            !sym.result.unwrap()["symbols"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    /// Identifier validation rejects names no grammar could emit.
    #[test]
    fn op_rename_rejects_non_identifiers() {
        let (_scratch, root) = rename_root("rename-ident");
        let mut svc = Service::open(&root).unwrap();
        for bad in ["9bad", "a-b", "has space", ""] {
            let resp = svc.handle(rename_req("loginUser", bad));
            assert!(!resp.ok, "{bad:?} must fail: {resp:?}");
        }
        // And nothing was written on any rejection.
        assert!(
            std::fs::read_to_string(root.join("caller.ts"))
                .unwrap()
                .contains("loginUser")
        );
    }

    /// A shared name without disambiguation answers candidates; `--file`
    /// picks the declaration in that file only.
    #[test]
    fn op_rename_ambiguity_and_file_disambiguation() {
        let (_scratch, root) = rename_root("rename-amb");
        std::fs::write(
            root.join("other.ts"),
            "export function loginUser(id: number): boolean { return id > 0; }\n",
        )
        .unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "other"]);
        let mut svc = Service::open(&root).unwrap();

        let resp = svc.handle(rename_req("loginUser", "authenticate"));
        assert!(resp.ok, "{resp:?}");
        let result = resp.result.unwrap();
        assert!(result["candidates"].as_array().unwrap().len() >= 2);

        let resp = svc.handle(Request::Rename {
            name: "loginUser".to_string(),
            new_name: "authenticate".to_string(),
            file: Some("other.ts".to_string()),
            uid: None,
            dry_run: false,
        });
        assert!(resp.ok, "{resp:?}");
        let other = std::fs::read_to_string(root.join("other.ts")).unwrap();
        assert!(other.contains("function authenticate("), "{other}");
        let login = std::fs::read_to_string(root.join("login.ts")).unwrap();
        assert!(login.contains("function loginUser("), "{login}");
    }

    /// Renaming a name that is not in the graph is an error, not a no-op.
    #[test]
    fn op_rename_unknown_name_errors() {
        let (_scratch, root) = rename_root("rename-unknown");
        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(rename_req("no_such_fn", "x"));
        assert!(!resp.ok, "{resp:?}");
        let resp = svc.handle(Request::Rename {
            name: "loginUser".to_string(),
            new_name: "x".to_string(),
            file: Some("missing.ts".to_string()),
            uid: None,
            dry_run: false,
        });
        assert!(!resp.ok, "{resp:?}");
        let resp = svc.handle(Request::Rename {
            name: "loginUser".to_string(),
            new_name: "x".to_string(),
            file: None,
            uid: Some("nope#1".to_string()),
            dry_run: false,
        });
        assert!(!resp.ok, "{resp:?}");
    }

    /// `partition_credential_matches` is the unit the daemon's cap line at
    /// `op_search` reports back to the caller; if either the count or the
    /// predicate goes wrong, the basis string (`text index; caps: N match(es)
    /// in credential-shaped files hidden…`) silently lies. The two assertions
    /// pin both halves: every credential-shaped path drops, every safe path
    /// survives, and the count matches the number of drops exactly.
    #[test]
    fn partition_credential_matches_drops_credential_paths_and_counts_them() {
        let mk = |path: &str, line: u64| MatchLine {
            path: path.into(),
            line_number: line,
            line: "needle".into(),
        };
        let (kept, hidden) = partition_credential_matches(vec![
            mk(".env", 1),
            mk("secrets/real.pem", 5),
            mk("src/safe.rs", 9),
        ]);
        assert_eq!(
            hidden, 2,
            "two credential-shaped matches were filtered: {kept:?}"
        );
        let paths: Vec<&str> = kept.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(paths, vec!["src/safe.rs"], "safe match must survive");
    }

    /// The cap line `op_search` emits when `credential_hidden` is positive
    /// is the truth behind the `RESULT_CAPPED` warning the envelope
    /// surfaces. `partition_credential_matches` returning `(_, 0)` must
    /// produce no cap (a healthy search with no hidden matches is not a
    /// partial answer); a non-zero hidden count must produce a cap the
    /// envelope surfaces, with the exact count visible in the line.
    /// `globs` and `types` travel in the request and the daemon filters
    /// candidate files before paging: a limited page holds kept matches
    /// only, and a malformed rule is an error, never an unfiltered answer.
    #[test]
    fn search_should_filter_files_by_glob_and_type_before_paging() {
        let (_scratch, root) = tmpdir("search-filter");
        git(&root, &["init", "-q"]);
        for name in ["a.md", "b.rs", "c.md", "d.rs"] {
            std::fs::write(root.join(name), "filterWireNeedle\n").unwrap();
        }
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "fixture"]);
        let mut svc = Service::open(&root).unwrap();
        let mut search = |globs: &[&str], types: &[&str], limit| {
            svc.handle(Request::Search {
                paths: None,
                pattern: "filterWireNeedle".into(),
                json: true,
                limit,
                offset: None,
                scope: None,
                globs: globs.iter().map(ToString::to_string).collect(),
                types: types.iter().map(ToString::to_string).collect(),

                stale_ok: false,
            })
        };
        let paths = |resp: &Response| -> Vec<String> {
            resp.data()["matches"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["path"].as_str().unwrap().to_string())
                .collect()
        };

        let md = search(&["*.md"], &[], Some(1));
        assert!(md.ok, "{md:?}");
        assert_eq!(paths(&md), ["a.md"]);
        assert_eq!(md.data()["truncated"], true, "c.md is still to come");
        assert_eq!(md.data()["next_offset"], 1);
        let rust = search(&[], &["rust"], None);
        assert_eq!(paths(&rust), ["b.rs", "d.rs"]);
        let none_md = search(&["!*.md"], &[], None);
        assert_eq!(paths(&none_md), ["b.rs", "d.rs"]);

        let bad = search(&["["], &[], None);
        assert!(!bad.ok, "a malformed glob must fail, not answer unfiltered");
        let unknown = search(&[], &["cobol"], None);
        assert!(!unknown.ok, "an unknown type must fail");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A reader that already stated a bound (the CLI's `⚠ results
    /// truncated` line) drops it by kind; `cap_hits` must name every cap
    /// `caps` names, in the same order, with the same text.
    #[test]
    fn search_should_name_each_cap_that_fired_by_kind() {
        let (_scratch, root) = tmpdir("search-cap-kinds");
        git(&root, &["init", "-q"]);
        for i in 0..4 {
            std::fs::write(root.join(format!("f{i}.rs")), "fn capKindNeedle() {}\n").unwrap();
        }
        std::fs::write(root.join(".env"), "capKindNeedle=1\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "fixture"]);
        let mut svc = Service::open(&root).unwrap();
        let resp = svc.handle(Request::Search {
            paths: None,
            pattern: "capKindNeedle".into(),
            json: true,
            limit: Some(2),
            offset: None,
            scope: None,
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        });
        assert!(resp.ok, "search: {resp:?}");
        let data = resp.data();
        let kinds: Vec<&str> = data["cap_hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["row_limit", "credential_hidden"], "{data}");
        let texts: Vec<&Value> = data["cap_hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| &hit["text"])
            .collect();
        let caps: Vec<&Value> = data["caps"].as_array().unwrap().iter().collect();
        assert_eq!(texts, caps, "{data}");
        assert_eq!(
            data["cap_hits"][0]["text"],
            "match list truncated at row limit 2; more matches exist — continue via next_offset"
        );

        let resp = svc.handle(Request::Search {
            paths: Some(vec!["f0.rs".into()]),
            pattern: "capKindNeedle".into(),
            json: true,
            limit: None,
            offset: None,
            scope: None,
            globs: Vec::new(),
            types: Vec::new(),

            stale_ok: false,
        });
        assert_eq!(
            resp.data()["cap_hits"],
            json!([]),
            "a complete answer names no cap"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn op_search_surfaces_a_credential_cap_only_when_hidden_is_positive() {
        // Zero hidden → no cap line. A healthy search is not a partial
        // answer, so naming "0 hidden" would be misleading.
        assert_eq!(
            Service::credential_hidden_cap_line(0),
            None,
            "no cap on a clean search"
        );

        // One hidden → cap line that names the exact count.
        let line = Service::credential_hidden_cap_line(1).expect("one hidden must produce a cap");
        assert!(
            line.starts_with("1 match(es)"),
            "expected cap to name the count: {line:?}"
        );
        assert!(
            line.contains("next_offset"),
            "expected cap to point at next_offset: {line:?}"
        );

        // Two hidden → cap line that names the exact count.
        let line = Service::credential_hidden_cap_line(2).expect("two hidden must produce a cap");
        assert!(
            line.starts_with("2 match(es)"),
            "expected cap to name the count: {line:?}"
        );
    }

    fn context_fixture(tag: &str, source: &str) -> (tempfile::TempDir, PathBuf, Service) {
        let (scratch, root) = tmpdir(tag);
        std::fs::write(root.join("sample.rs"), source).unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let svc = Service::open(&root).unwrap();
        (scratch, root, svc)
    }

    fn context_of(svc: &mut Service, uid: &str, budget: usize) -> Value {
        let resp = svc.handle(Request::Context {
            uid: uid.to_owned(),
            budget_tokens: Some(budget),

            stale_ok: false,
        });
        assert!(resp.ok, "context: {resp:?}");
        resp.data().clone()
    }

    #[test]
    fn context_should_declare_a_cut_target_body_when_it_runs_past_the_line_cap() {
        let mut source = String::from("pub fn long_fn(x: i32) -> i32 {\n");
        for i in 0..78 {
            source.push_str(&format!("    let v{i} = x + {i};\n"));
        }
        source.push_str("    x\n}\n\npub fn short_fn(x: i32) -> i32 {\n    x + 1\n}\n");
        let (_scratch, root, mut svc) = context_fixture("ctx-cut", &source);

        let long = context_of(&mut svc, "long_fn", 4000);
        let text = long["text"].as_str().unwrap();
        assert!(
            text.contains("    … body cut after line 60; full body: sample.rs:1-81\n"),
            "{text}"
        );
        // The excerpt stops at line 60; later lines only appear as crux lines.
        assert!(text.contains("        let v58 = x + 58;\n"));
        assert!(!text.contains("        let v59 = x + 59;\n"));
        assert_eq!(long["context_layer"], "L2");
        assert_eq!(
            long["truncated"], true,
            "a cut body is not the whole answer"
        );

        let short = context_of(&mut svc, "short_fn", 4000);
        assert!(!short["text"].as_str().unwrap().contains("body cut"));
        assert_eq!(short["context_layer"], "L2");
        assert_eq!(short["truncated"], false);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn context_should_name_every_neighbour_it_cannot_show_at_any_budget() {
        let mut source = String::from("pub fn target(x: i32) -> i32 {\n    x\n}\n");
        let callers: Vec<String> = (0..8).map(|i| format!("caller_number_{i}")).collect();
        for name in &callers {
            source.push_str(&format!(
                "\npub fn {name}(first_argument: i32, second_argument: &str) -> Result<i32, String> {{\n    Ok(target(first_argument))\n}}\n"
            ));
        }
        let (_scratch, root, mut svc) = context_fixture("ctx-named", &source);
        let mut mixed = 0;
        let mut omitting = 0;
        for budget in (300..1400).step_by(25) {
            let data = context_of(&mut svc, "target", budget);
            let text = data["text"].as_str().unwrap();
            assert!(
                pixel_context::estimate_tokens(&serde_json::to_string(&data).unwrap()) <= budget,
                "budget {budget} exceeded"
            );
            assert!(
                text.is_empty() || text.ends_with('\n'),
                "budget {budget}: text clipped mid-line: {text:?}"
            );
            // When not even an elision line fits, the header's edge list names them.
            let edges = data["incoming"].to_string();
            let marker = text.lines().find(|line| line.starts_with("… "));
            for name in &callers {
                let shown = text
                    .lines()
                    .any(|line| line.contains(&format!(" {name}")) && !line.starts_with("… "));
                let named = marker.is_some_and(|line| line.contains(&format!("{name} sample.rs:")));
                let counted =
                    marker.is_some_and(|line| line.contains(" more\n") || line.ends_with(" more"));
                let listed = edges.contains(&format!("\"{name}\""));
                assert!(
                    shown || named || counted || listed,
                    "budget {budget}: {name} vanished: {data}"
                );
            }
            let layer = data["context_layer"].as_str().unwrap_or_default();
            mixed += usize::from(layer.ends_with("+L1/L0"));
            omitting += usize::from(marker.is_some());
        }
        assert!(mixed > 0, "no budget mixed signatures and names");
        assert!(
            omitting > 0,
            "no budget was tight enough to omit a neighbour"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_snippet_should_report_a_cut_when_a_line_or_byte_cap_stops_it() {
        let source = "a1\nb22\nc333\nd4444\n";
        assert_eq!(
            read_snippet(source, 1, 4, 60, 1000),
            ("a1\nb22\nc333\nd4444".to_owned(), false)
        );
        assert_eq!(
            read_snippet(source, 2, 3, 60, 1000),
            ("b22\nc333".to_owned(), false)
        );
        assert_eq!(
            read_snippet(source, 1, 4, 2, 1000),
            ("a1\nb22".to_owned(), true)
        );
        // Exactly enough bytes for two lines and their separator: not cut.
        assert_eq!(
            read_snippet(source, 1, 2, 60, 6),
            ("a1\nb22".to_owned(), false)
        );
        // One byte short: the second line is left out whole, never cut.
        assert_eq!(read_snippet(source, 1, 2, 60, 5), ("a1".to_owned(), true));
        assert_eq!(read_snippet(source, 1, 3, 60, 3), ("a1".to_owned(), true));
        assert_eq!(read_snippet(source, 1, 4, 60, 0), (String::new(), true));
        // A multi-byte character is never split.
        assert_eq!(read_snippet("é\n", 1, 1, 60, 1), (String::new(), true));
    }

    #[test]
    fn render_context_should_label_each_fallback_and_say_when_the_body_is_condensed() {
        let item = |name: &str, snippet: &str, crux: Vec<(u32, String)>| bridge::Item {
            name: name.to_owned(),
            kind: "function".to_owned(),
            path: "src/a.rs".to_owned(),
            start_line: 1,
            end_line: 40,
            sig: format!("pub fn {name}(input: &str) -> Result<(), Error>"),
            snippet: snippet.to_owned(),
            crux,
            snippet_cut: false,
        };
        let body = "let step = parse(input)?;\n".repeat(30);
        let crux = vec![(3, "if input.is_empty() {".to_owned())];
        let items = vec![
            item("target", &body, crux),
            item("neighbour", "x", Vec::new()),
        ];

        let whole = bridge::render_context(&items, 5000);
        assert_eq!(whole.layer, "L2+L1");
        assert!(!whole.target_condensed);
        assert_eq!(whole.omitted, 0);

        let mut cut = items.clone();
        cut[0].snippet_cut = true;
        assert!(bridge::render_context(&cut, 5000).target_condensed);

        let distilled = bridge::render_context(&items, 60);
        assert_eq!(distilled.layer, "L1+crux+L1");
        assert!(distilled.target_condensed);
        assert!(distilled.text.contains("crux:3 if input.is_empty() {"));

        let mut no_crux = items.clone();
        no_crux[0].crux.clear();
        let bare = bridge::render_context(&no_crux, 60);
        assert_eq!(bare.layer, "L1+L1");
        assert!(bare.target_condensed);

        // The neighbours get exactly what the target's form leaves.
        let body = pixel_context::estimate_tokens(&bridge::render_context(&items[..1], 5000).text);
        let distilled_alone = bridge::render_context(&items[..1], 60);
        assert_eq!(distilled_alone.layer, "L1+crux");
        let crux_form = pixel_context::estimate_tokens(&distilled_alone.text);
        let neighbour_name = pixel_context::estimate_tokens("src/a.rs:1-40 function neighbour\n");
        assert_eq!(
            bridge::render_context(&items, body + neighbour_name).layer,
            "L2+L0"
        );
        assert_eq!(
            bridge::render_context(&items, crux_form + neighbour_name).layer,
            "L1+crux+L0"
        );

        let starved = bridge::render_context(&items, 0);
        assert_eq!(starved.layer, "elided");
        assert_eq!(starved.omitted, 2);

        let partial = |layer: &str, omitted: usize, target_condensed: bool| {
            bridge::Rendered {
                text: String::new(),
                layer: layer.to_owned(),
                omitted,
                target_condensed,
            }
            .is_partial()
        };
        assert!(!partial("L2", 0, false), "whole body, nothing left out");
        assert!(
            partial("L2+L1", 0, false),
            "neighbours shown without their bodies"
        );
        assert!(partial("L2", 1, false), "every neighbour left out");
        assert!(partial("L2", 0, true), "the body itself was cut");

        let empty = bridge::render_context(&[], 100);
        assert_eq!(
            (empty.text.as_str(), empty.layer.as_str(), empty.omitted),
            ("", "", 0)
        );
    }

    #[test]
    fn changes_should_page_consumers_with_the_shared_offset() {
        let (_scratch, root) = tmpdir("changes-consumers");
        std::fs::write(
            root.join("lib.ts"),
            "export function target(x: number): number { return x + 1 }\n",
        )
        .unwrap();
        let callers: String = (0..25)
            .map(|index| {
                format!(
                    "export function caller{index:02}(x: number): number {{ return target(x) }}\n"
                )
            })
            .collect();
        std::fs::write(
            root.join("use.ts"),
            format!("import {{ target }} from './lib'\n{callers}"),
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "baseline"]);
        std::fs::write(
            root.join("lib.ts"),
            "export function target(x: number): number { return x + 2 }\n",
        )
        .unwrap();

        let mut svc = Service::open(&root).unwrap();
        let mut page = |offset| {
            let resp = svc.handle(Request::Changes {
                base: None,
                offset: Some(offset),
                include_tests: false,
            });
            assert!(resp.ok, "{resp:?}");
            resp.data().clone()
        };
        let first = page(0);
        let second = page(20);
        let lines = |data: &Value| {
            data["consumers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["line"].as_u64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(lines(&first), (2..22).collect::<Vec<u64>>());
        assert_eq!(lines(&second), (22..27).collect::<Vec<u64>>());
        assert_eq!(first["consumers_total"], 25);
        assert_eq!(first["returned_consumers"], 20);
        assert_eq!(first["consumer_limit"], 20);
        assert_eq!(first["next_offset"], 20);
        assert_eq!(first["truncated"], true);
        assert!(second["next_offset"].is_null(), "{second}");
        assert_eq!(second["returned_consumers"], 5);
        assert_eq!(second["base"], "index");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn page_has_more_should_stop_exactly_at_the_last_entry() {
        assert!(page_has_more(0, 20, 25));
        assert!(!page_has_more(20, 5, 25));
        assert!(
            !page_has_more(0, 3, 3),
            "a page ending on the last entry is the last page"
        );
        assert!(!page_has_more(0, 0, 0));
        assert!(page_has_more(0, 2, 3));
    }

    #[test]
    fn dirty_list_should_use_watched_ttl_while_live_and_reset_on_error() {
        let (_scratch, root) = tmpdir("watched-dirty-ttl");
        std::fs::write(root.join("a.rs"), "pub fn a() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let mut service = Service::open(&root).unwrap();
        let report = crate::daemon::WatchReport {
            dirs: 1,
            recursive: true,
            elapsed: Duration::ZERO,
            git_dir: true,
        };
        assert_eq!(service.git_state.effective_dirty_ttl(), SNAPSHOT_CACHE_TTL);
        service.note_watch_ready(report);
        assert_eq!(service.git_state.effective_dirty_ttl(), WATCHED_REF_TTL);
        service.note_watcher_error("overflow");
        assert_eq!(service.git_state.effective_dirty_ttl(), SNAPSHOT_CACHE_TTL);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refresh_files_rebuilds_after_cargo_changes_the_rust_layout() {
        use pixel_graph::mvp_adapter::{
            GRAPH_SOURCE_KEY, RUST_TEMPORARY_KEY, RustSource, mvp_source,
        };

        if RustSource::from_env() != RustSource::Mvp {
            return;
        }
        let (_scratch, root) = tmpdir("manifest-transition");
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn work() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let mut service = Service::open(&root).unwrap();
        let initial = service.handle(Request::Graph { if_stale: true });
        assert!(initial.ok, "{initial:?}");
        for removed in [false, true] {
            let path = root.join("Cargo.toml");
            if removed {
                std::fs::remove_file(path).unwrap();
            } else {
                std::fs::write(path, "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n").unwrap();
            }
            service.refresh_files(&[("Cargo.toml", removed)]);
            assert!(service.graph.is_none());
            assert!(service.verified_signature.is_none());
            let response = service.handle(Request::Graph { if_stale: true });
            assert!(response.ok, "{response:?}");
            assert_eq!(response.data()["build"]["mode"], "full");
            let store = GraphStore::open_read_only(&service.graph_db_path()).unwrap();
            assert_eq!(
                store.meta_get(GRAPH_SOURCE_KEY).unwrap(),
                Some(mvp_source())
            );
            assert_eq!(
                store.meta_get(RUST_TEMPORARY_KEY).unwrap(),
                Some(removed.to_string())
            );
        }
    }

    #[test]
    fn refresh_files_should_skip_graph_update_for_non_graph_paths() {
        let (_scratch, root) = tmpdir("skip-non-graph-refresh");
        std::fs::write(root.join("lib.rs"), "pub fn work() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let mut service = Service::open(&root).unwrap();
        service.note_watch_ready(crate::daemon::WatchReport {
            dirs: 1,
            recursive: true,
            elapsed: Duration::ZERO,
            git_dir: true,
        });
        let sym = service.handle(Request::Symbol {
            name: "work".into(),
            stale_ok: false,
        });
        assert!(sym.ok, "{sym:?}");
        assert!(service.graph.is_some());
        service.hash_cache = pixel_graph::build::TreeHashCache::default();

        std::fs::create_dir_all(root.join(".scratch")).unwrap();
        std::fs::write(root.join(".scratch/meta.json"), "{}\n").unwrap();
        std::fs::write(root.join("README.md"), "# readme\n").unwrap();
        service.refresh_files(&[(".scratch/meta.json", false), ("README.md", false)]);

        assert!(
            service.graph.is_some(),
            "non-graph edits must keep the open graph handle"
        );
        assert!(
            service.hash_cache.is_empty(),
            "non-graph edits must not walk the source tree to re-sign the graph"
        );
        assert!(service.reusable_published_snapshot().is_some());

        // Removing non-source files also stays on the fast path.
        std::fs::remove_file(root.join(".scratch/meta.json")).unwrap();
        std::fs::remove_file(root.join("README.md")).unwrap();
        service.refresh_files(&[(".scratch/meta.json", true), ("README.md", true)]);
        assert!(service.graph.is_some());
        assert!(service.hash_cache.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn watch_ready_should_run_git_status_once_and_not_walk_graph_for_non_graph_untracked() {
        let (_scratch, root) = tmpdir("watch-ready-one-status");
        std::fs::write(root.join("lib.rs"), "pub fn work() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let db = root.join(pixel_index::index::SHARD_DIR).join(GRAPH_DB_FILE);
        pixel_graph::build::build_graph(&root, &db).unwrap();
        std::fs::create_dir_all(root.join(".scratch")).unwrap();
        std::fs::write(root.join(".scratch/meta.json"), "{}\n").unwrap();

        let mut service = Service::open(&root).unwrap();
        crate::daemon::Corpus::watch_ready(
            &mut service,
            &crate::daemon::WatchReport {
                dirs: 1,
                recursive: true,
                elapsed: Duration::ZERO,
                git_dir: true,
            },
        );
        assert_eq!(
            service.git_state.lookups, 3,
            "watch_ready should run head, branch and dirty once each, not status twice"
        );
        assert!(
            service.hash_cache.is_empty(),
            "non-graph untracked files must not trigger a full-tree graph hash walk"
        );
        assert!(
            service.reusable_published_snapshot().is_some(),
            "watch_ready publishes a snapshot for subsequent stale_ok reads"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_ok_reads_on_idle_writer_reuse_published_snapshot_and_skip_tree_walk() {
        let (_scratch, root) = tmpdir("stale-ok-idle-writer");
        std::fs::write(
            root.join("login.rs"),
            "pub fn login() { verify(); }\npub fn verify() {}\n",
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let mut service = Service::open(&root).unwrap();
        service.note_watch_ready(crate::daemon::WatchReport {
            dirs: 1,
            recursive: true,
            elapsed: Duration::ZERO,
            git_dir: true,
        });
        let sym = service.handle(Request::Symbol {
            name: "login".into(),
            stale_ok: false,
        });
        assert!(sym.ok, "{sym:?}");
        // Drop the in-memory git_state slots so only PublishedSnapshot reuse
        // can satisfy the stale_ok reads without spawning git.
        service.git_state.clear();
        let lookups_before = service.git_state.lookups;

        std::fs::write(root.join("login.rs"), "pub fn login_v2() {}\n").unwrap();

        let search = service.handle(Request::Search {
            pattern: "login".into(),
            json: true,
            limit: Some(5),
            offset: None,
            paths: None,
            scope: None,
            globs: Vec::new(),
            types: Vec::new(),
            stale_ok: true,
        });
        assert!(search.ok, "{search:?}");
        assert_eq!(service.git_state.lookups, lookups_before);

        let facts_stale = service.handle(Request::TargetsFacts {
            task: "login".into(),
            limit: Some(8),
            relevance_only: true,
            stale_ok: true,
        });
        assert!(facts_stale.ok, "{facts_stale:?}");
        assert_eq!(facts_stale.data()["status"], "available", "{facts_stale:?}");
        assert_eq!(service.git_state.lookups, lookups_before);

        let resolve_stale = service.handle(Request::Resolve {
            phrase: "login".into(),
            limit: Some(5),
            stale_ok: true,
        });
        assert!(resolve_stale.ok, "{resolve_stale:?}");
        assert_eq!(service.git_state.lookups, lookups_before);

        let eval_stale = service.handle(Request::Evaluate {
            from: "login".into(),
            to: "verify".into(),
            traversal: None,
            tiers: None,
            max_depth: None,
            time_budget_ms: Some(100),
            scope: None,
            at_snapshot: true,
            stale_ok: true,
        });
        assert!(eval_stale.ok, "{eval_stale:?}");
        assert_eq!(
            eval_stale.data()["status"],
            "established",
            "stale_ok evaluate answers from published graph without tree walk: {eval_stale:?}"
        );
        assert_eq!(eval_stale.data()["answer"], true);
        assert_eq!(service.git_state.lookups, lookups_before);

        let strict = service.handle(Request::TargetsFacts {
            task: "login".into(),
            limit: Some(8),
            relevance_only: true,
            stale_ok: false,
        });
        assert_eq!(strict.data()["status"], "unavailable", "{strict:?}");
        assert_eq!(strict.data()["reason"], "graph_stale", "{strict:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn status_should_preserve_a_live_readers_wal_lock() {
        const CHILD_DB: &str = "PIXEL_TEST_STATUS_CHECKPOINT_DB";
        const BUSY: &str = "PIXEL_TEST_STATUS_CHECKPOINT_BUSY";
        // A second connection in this process shares SQLite's lock bookkeeping.
        // Only a different process can tell if the kernel still holds the lock.
        if let Some(db) = std::env::var_os(CHILD_DB) {
            let store = GraphStore::open(Path::new(&db)).unwrap();
            store.conn().busy_timeout(Duration::ZERO).unwrap();
            let busy: i64 = store
                .conn()
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
                .unwrap();
            assert_eq!(busy.to_string(), std::env::var(BUSY).unwrap());
            return;
        }

        let (_scratch, root) = login_repo("status-reader-lock");
        let mut service = Service::open(&root).unwrap();
        service.ensure_graph().unwrap();
        let db = service.graph_db_path();
        let check = |busy: bool| {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "api::tests::status_should_preserve_a_live_readers_wal_lock",
                ])
                .env(CHILD_DB, &db)
                .env(BUSY, u8::from(busy).to_string())
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
        };
        let writer = GraphStore::open(&db).unwrap();
        writer.meta_set("probe", "before").unwrap();
        let reader = GraphStore::open_read_only(&db).unwrap();
        reader.conn().execute_batch("BEGIN").unwrap();
        assert_eq!(reader.meta_get("probe").unwrap().as_deref(), Some("before"));
        writer.meta_set("probe", "after").unwrap();
        check(true);
        assert_eq!(
            service.handle(Request::Status {}).data()["graph"]["files"],
            2
        );
        check(true);
        reader.conn().execute_batch("ROLLBACK").unwrap();
        check(false);
    }

    #[test]
    fn status_should_cache_graph_counts_until_graph_changes() {
        let (_scratch, root) = tmpdir("status-counts-cache");
        std::fs::write(root.join("a.rs"), "pub fn alpha() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        let mut service = Service::open(&root).unwrap();
        let built = service.handle(Request::Symbol {
            name: "alpha".into(),
            stale_ok: false,
        });
        assert!(built.ok, "{built:?}");

        let first = service.handle(Request::Status {});
        assert!(first.ok, "{first:?}");
        assert_eq!(first.data()["graph"]["files"], 1);
        assert_eq!(service.graph_count_scans, 1);
        assert!(service.graph_counts_cache.is_some());

        let second = service.handle(Request::Status {});
        assert!(second.ok, "{second:?}");
        assert_eq!(second.data()["graph"], first.data()["graph"]);
        assert_eq!(service.graph_count_scans, 1, "unchanged db hits cache");

        // External WAL commit from a second connection (held open without
        // checkpointing) must invalidate the cached counts.
        let db = service.graph_db_path();
        let mut external = GraphStore::open(&db).unwrap();
        external
            .replace_file("ext.rs", "deadbeef00000001", "rust")
            .unwrap();
        let after_wal = service.handle(Request::Status {});
        assert!(after_wal.ok, "{after_wal:?}");
        assert_eq!(after_wal.data()["graph"]["files"], 2);
        assert_eq!(
            service.graph_count_scans, 2,
            "external WAL commit invalidates cached counts"
        );
        let cached_after_wal = service.handle(Request::Status {});
        assert_eq!(cached_after_wal.data()["graph"]["files"], 2);
        assert_eq!(service.graph_count_scans, 2);
        drop(external);

        std::fs::write(root.join("b.rs"), "pub fn beta() {}\n").unwrap();
        service.refresh_files(&[("b.rs", false)]);
        let third = service.handle(Request::Status {});
        assert!(third.ok, "{third:?}");
        assert_eq!(third.data()["graph"]["files"], 3);
        assert_eq!(service.graph_count_scans, 3);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn activity_failure_should_cache_until_head_moves() {
        let (_scratch, root) = tmpdir("activity-failure-cache");
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("a.rs"), "pub fn a() {}\n").unwrap();
        let mut service = Service::open(&root).unwrap();

        let first = service.signals_for(&["a.rs".to_string()], FanIn::Skip);
        assert!(first.activity_unavailable.is_some());
        assert_eq!(service.activity_scans, 1);
        assert!(matches!(service.activity_cache, Some((_, Err(_)))));
        let lookups_after_first = service.git_state.lookups;

        // Second failed scan within TTL hits the cache and spawns 0 git calls.
        let repeated = service.signals_for(&["a.rs".to_string()], FanIn::Skip);
        assert_eq!(repeated.activity_unavailable, first.activity_unavailable);
        assert_eq!(
            service.activity_scans, 1,
            "repeated failed activity scan must hit cache without spawning git"
        );
        assert_eq!(service.git_state.lookups, lookups_after_first);

        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        service.note_git_moved();
        assert!(service.activity_cache.is_none());
        let second = service.signals_for(&["a.rs".to_string()], FanIn::Skip);
        assert!(second.activity_unavailable.is_none(), "{second:?}");
        assert_eq!(service.activity_scans, 2);
        let cached_ok = service.signals_for(&["a.rs".to_string()], FanIn::Skip);
        assert!(cached_ok.activity_unavailable.is_none(), "{cached_ok:?}");
        assert_eq!(service.activity_scans, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_ok_reads_on_cold_writer_must_not_poison_subsequent_strict_reads() {
        fn symbol_count(service: &mut Service, name: &str) -> usize {
            let resp = service.handle(Request::Symbol {
                name: name.into(),
                stale_ok: false,
            });
            assert!(resp.ok, "{resp:?}");
            resp.data()["symbols"].as_array().unwrap().len()
        }

        for mode in [
            "control",
            "facts_full",
            "facts_relevance",
            "eval",
            "resolve",
        ] {
            let (_scratch, root) = tmpdir(&format!("stale-isolation-{mode}"));
            std::fs::create_dir(root.join("folder")).unwrap();
            let a = root.join("folder/a.rs");
            std::fs::write(&a, "pub fn alpha() { beta(); }\npub fn beta() {}\n").unwrap();
            std::fs::write(root.join("b.rs"), "pub fn other() {}\n").unwrap();
            git(&root, &["init", "-q"]);
            git(&root, &["add", "."]);
            git(&root, &["commit", "-qm", "init"]);

            let mut service = Service::open(&root).unwrap();
            assert_eq!(symbol_count(&mut service, "alpha"), 1);
            drop(service);

            std::fs::write(&a, "pub fn gamma_new() {}\n").unwrap();
            git(&root, &["commit", "-qam", "offline commit"]);

            let mut service = Service::open(&root).unwrap();
            crate::daemon::Corpus::watch_ready(
                &mut service,
                &crate::daemon::WatchReport {
                    dirs: 1,
                    recursive: true,
                    elapsed: Duration::ZERO,
                    git_dir: true,
                },
            );
            assert!(service.graph.is_none(), "{mode}: starts cold");
            let lookups_before = service.git_state.lookups;

            if mode != "control" {
                let req = match mode {
                    "facts_full" => Request::TargetsFacts {
                        task: "alpha".into(),
                        limit: Some(5),
                        relevance_only: false,
                        stale_ok: true,
                    },
                    "facts_relevance" => Request::TargetsFacts {
                        task: "alpha".into(),
                        limit: Some(5),
                        relevance_only: true,
                        stale_ok: true,
                    },
                    "eval" => Request::Evaluate {
                        from: "alpha".into(),
                        to: "beta".into(),
                        traversal: None,
                        tiers: None,
                        max_depth: None,
                        time_budget_ms: Some(100),
                        scope: None,
                        at_snapshot: true,
                        stale_ok: true,
                    },
                    "resolve" => Request::Resolve {
                        phrase: "alpha".into(),
                        limit: Some(5),
                        stale_ok: true,
                    },
                    _ => unreachable!(),
                };
                let resp = service.handle(req.clone());
                assert!(resp.ok, "{mode}: {resp:?}");
                assert!(
                    resp.data()["graph_build"].is_null(),
                    "{mode}: stale_ok must not trigger a rebuild: {resp:?}"
                );
                assert!(
                    service.graph.is_none(),
                    "{mode}: stale_ok must not retain an unchecked handle on Service"
                );
                assert_eq!(
                    service.git_state.lookups, lookups_before,
                    "{mode}: stale_ok reuses published snapshot"
                );
                match mode {
                    "facts_full" | "facts_relevance" => {
                        // The index covers the new commit but the stored graph
                        // still defines alpha. Neither route may pair them.
                        let replica = service.read_replica().read_answer(&req, &|| None).unwrap();
                        for answer in [&resp, &replica] {
                            assert_eq!(
                                answer.data(),
                                &json!({"status":"unavailable","reason":"graph_stale"})
                            );
                        }
                    }
                    "eval" => {
                        assert_eq!(resp.data()["status"], "established", "{mode}: {resp:?}");
                    }
                    "resolve" => {
                        let matches = resp.data()["matches"].as_array().unwrap();
                        assert!(
                            matches.iter().any(|m| m["path"] == "folder/a.rs"),
                            "cold stale resolve reads published graph: {resp:?}"
                        );
                    }
                    _ => unreachable!(),
                }
            }

            assert_eq!(
                symbol_count(&mut service, "gamma_new"),
                1,
                "{mode}: strict lookup must see offline commit"
            );
            let recovered = service.handle(relevance_request(true));
            assert_eq!(
                recovered.data()["status"],
                "available",
                "{mode}: {recovered:?}"
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn resolve_stale_ok_handles_cold_withheld_and_prewarmed_ranking_difference() {
        let (_scratch, root) = tmpdir("resolve-stale-cold-and-prewarmed");
        // Name the quiet file alphabetically before the active file so any
        // promotion of `zzz_active.rs` to rank 0 comes solely from activity/dirty
        // signals, not lexical tie-breaking.
        std::fs::write(root.join("aaa_quiet.rs"), "pub fn shared_token() {}\n").unwrap();
        std::fs::write(root.join("zzz_active.rs"), "pub fn shared_token() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        for i in 0..3 {
            std::fs::write(
                root.join("zzz_active.rs"),
                format!("pub fn shared_token() {{ let _ = {i}; }}\n"),
            )
            .unwrap();
            git(&root, &["commit", "-qam", &format!("touch active {i}")]);
        }

        // Prewarmed handle: strict resolve uses git churn/dirty signals while
        // stale_ok skips them (matching replica behavior) and triggers no rebuild.
        let mut service = Service::open(&root).unwrap();
        crate::daemon::Corpus::watch_ready(
            &mut service,
            &crate::daemon::WatchReport {
                dirs: 1,
                recursive: true,
                elapsed: Duration::ZERO,
                git_dir: true,
            },
        );
        let warm = service.handle(Request::Symbol {
            name: "shared_token".into(),
            stale_ok: false,
        });
        assert!(warm.ok, "{warm:?}");
        assert!(service.graph.is_some());

        // Make zzz_active.rs dirty too so strict resolve boosts it above aaa_quiet.rs.
        std::fs::write(
            root.join("zzz_active.rs"),
            "pub fn shared_token() { let _ = 99; }\n",
        )
        .unwrap();
        service.refresh_files(&[("zzz_active.rs", false)]);
        let strict_res = service.handle(Request::Resolve {
            phrase: "shared_token".into(),
            limit: Some(5),
            stale_ok: false,
        });
        assert!(strict_res.ok, "{strict_res:?}");
        let strict_paths: Vec<&str> = strict_res.data()["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["path"].as_str())
            .collect();
        assert_eq!(
            strict_paths,
            vec!["zzz_active.rs", "aaa_quiet.rs"],
            "strict resolve promotes active/dirty file via git signals"
        );

        let lookups_before = service.git_state.lookups;
        let activity_before = service.activity_scans;
        let stale_res = service.handle(Request::Resolve {
            phrase: "shared_token".into(),
            limit: Some(5),
            stale_ok: true,
        });
        assert!(stale_res.ok, "{stale_res:?}");
        assert!(stale_res.data()["graph_build"].is_null());
        assert_eq!(service.git_state.lookups, lookups_before);
        assert_eq!(service.activity_scans, activity_before);
        let stale_paths: Vec<&str> = stale_res.data()["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["path"].as_str())
            .collect();
        assert_eq!(
            stale_paths,
            vec!["aaa_quiet.rs", "zzz_active.rs"],
            "stale_ok resolve skips activity/dirty signals (lexical tie-break, matching replica)"
        );

        // Cold handle with withheld signature: stale_ok resolve degrades
        // without rebuilding or caching, and strict lookup still repairs.
        let db = service.graph_db_path();
        drop(service);
        GraphStore::open(&db)
            .unwrap()
            .meta_set(
                pixel_graph::build::FRESHNESS_KEY,
                pixel_graph::build::FRESHNESS_WITHHELD,
            )
            .unwrap();
        let mut cold = Service::open(&root).unwrap();
        let degraded = cold.handle(Request::Resolve {
            phrase: "shared_token".into(),
            limit: Some(5),
            stale_ok: true,
        });
        assert!(degraded.ok, "{degraded:?}");
        assert!(degraded.data()["graph_build"].is_null());
        assert_eq!(degraded.data()["envelope"]["graph"], "unavailable");
        assert!(cold.graph.is_none());

        let repaired = cold.handle(Request::Symbol {
            name: "shared_token".into(),
            stale_ok: false,
        });
        assert!(repaired.ok, "{repaired:?}");
        assert_eq!(repaired.data()["symbols"].as_array().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn withheld_signature_is_rejected_for_both_facts_modes_on_writer_and_replica() {
        let (_scratch, root) = tmpdir("withheld-signature-rejection");
        std::fs::create_dir(root.join("folder")).unwrap();
        let a = root.join("folder/a.rs");
        let b = root.join("b.rs");
        std::fs::write(&a, "pub fn alpha() { beta(); }\npub fn beta() {}\n").unwrap();
        std::fs::write(&b, "pub fn other() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut service = Service::open(&root).unwrap();
        crate::daemon::Corpus::watch_ready(
            &mut service,
            &crate::daemon::WatchReport {
                dirs: 1,
                recursive: true,
                elapsed: Duration::ZERO,
                git_dir: true,
            },
        );
        let built = service.handle(Request::Symbol {
            name: "alpha".into(),
            stale_ok: false,
        });
        assert!(built.ok, "{built:?}");
        let mut replica = service.read_replica();

        // Edit both sources, refresh only one: DB signature is withheld.
        std::fs::write(&a, "pub fn alpha2() {}\n").unwrap();
        std::fs::write(&b, "pub fn other2() {}\n").unwrap();
        service.refresh_files(&[("folder/a.rs", false)]);
        assert!(service.graph.is_none());

        for relevance_only in [true, false] {
            let req = Request::TargetsFacts {
                task: "alpha".into(),
                limit: Some(5),
                relevance_only,
                stale_ok: true,
            };
            let writer_resp = service.handle(req.clone());
            assert_eq!(
                writer_resp.data()["status"],
                "unavailable",
                "writer relevance_only={relevance_only}: {writer_resp:?}"
            );
            assert_eq!(writer_resp.data()["reason"], "graph_stale");

            let replica_resp = replica
                .read_answer(&req, &|| None)
                .expect("replica answers stale_ok facts while healthy");
            assert_eq!(
                replica_resp.data()["status"],
                "unavailable",
                "replica relevance_only={relevance_only}: {replica_resp:?}"
            );
            assert_eq!(replica_resp.data()["reason"], "graph_stale");
        }

        // Completing the batch signs the graph so both modes recover on writer and replica.
        service.refresh_files(&[("b.rs", false)]);
        assert!(service.graph.is_some());
        for relevance_only in [true, false] {
            let req = Request::TargetsFacts {
                task: "alpha2".into(),
                limit: Some(5),
                relevance_only,
                stale_ok: true,
            };
            let writer_resp = service.handle(req.clone());
            assert_eq!(
                writer_resp.data()["status"],
                "available",
                "writer after sign relevance_only={relevance_only}: {writer_resp:?}"
            );
            let replica_resp = replica
                .read_answer(&req, &|| None)
                .expect("replica answers after sign");
            assert_eq!(
                replica_resp.data()["status"],
                "available",
                "replica after sign relevance_only={relevance_only}: {replica_resp:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn first_strict_reads_after_restart_detect_mtime_preserving_rename_and_in_place_rewrite() {
        for mode in ["atomic_rename", "in_place_rewrite"] {
            let (_scratch, root) = tmpdir(&format!("strict-first-read-{mode}"));
            std::fs::create_dir(root.join("folder")).unwrap();
            let a = root.join("folder/a.rs");
            std::fs::write(&a, "pub fn alpha() { beta(); }\npub fn beta() {}\n").unwrap();
            git(&root, &["init", "-q"]);
            git(&root, &["add", "."]);
            git(&root, &["commit", "-qm", "init"]);

            let mut service = Service::open(&root).unwrap();
            let built = service.handle(Request::Symbol {
                name: "alpha".into(),
                stale_ok: false,
            });
            assert!(built.ok, "{built:?}");
            assert_eq!(built.data()["symbols"].as_array().unwrap().len(), 1);
            drop(service);

            let mtime = std::fs::metadata(&a).unwrap().modified().unwrap();
            let replacement = "pub fn gamma() { beta(); }\npub fn beta() {}\n";
            if mode == "atomic_rename" {
                let temp = root.join("temp");
                std::fs::write(&temp, replacement).unwrap();
                std::fs::File::open(&temp)
                    .unwrap()
                    .set_modified(mtime)
                    .unwrap();
                std::fs::rename(&temp, &a).unwrap();
            } else {
                std::fs::write(&a, replacement).unwrap();
                std::fs::File::open(&a)
                    .unwrap()
                    .set_modified(mtime)
                    .unwrap();
            }

            let mut reopened = Service::open(&root).unwrap();
            let strict_facts = reopened.handle(Request::TargetsFacts {
                task: "alpha".into(),
                limit: Some(5),
                relevance_only: true,
                stale_ok: false,
            });
            assert_eq!(
                strict_facts.data()["status"],
                "unavailable",
                "{mode}: first strict facts must detect offline edit: {strict_facts:?}"
            );
            assert_eq!(strict_facts.data()["reason"], "graph_stale");

            let sym = reopened.handle(Request::Symbol {
                name: "gamma".into(),
                stale_ok: false,
            });
            assert!(sym.ok, "{mode}: {sym:?}");
            assert_eq!(sym.data()["symbols"].as_array().unwrap().len(), 1);

            // On the now-warm service, a notified in-place mtime-restored rewrite
            // must also be caught because refresh_files evicts notified paths.
            let warm_mtime = std::fs::metadata(&a).unwrap().modified().unwrap();
            std::fs::write(&a, "pub fn delta() { beta(); }\npub fn beta() {}\n").unwrap();
            std::fs::File::open(&a)
                .unwrap()
                .set_modified(warm_mtime)
                .unwrap();
            reopened.refresh_files(&[("folder/a.rs", false)]);
            let warm_sym = reopened.handle(Request::Symbol {
                name: "delta".into(),
                stale_ok: false,
            });
            assert!(warm_sym.ok, "{mode}: {warm_sym:?}");
            assert_eq!(warm_sym.data()["symbols"].as_array().unwrap().len(), 1);
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn refresh_files_must_not_retain_or_sign_incompatible_extractor_graph() {
        for (label, key, value) in [
            (
                "extractor_version",
                pixel_graph::build::EXTRACTOR_VERSION_KEY,
                "old",
            ),
            (
                "graph_source",
                pixel_graph::mvp_adapter::GRAPH_SOURCE_KEY,
                "rust=other",
            ),
        ] {
            let (_scratch, root) = tmpdir(&format!("incompatible-{label}"));
            std::fs::create_dir(root.join("folder")).unwrap();
            let a = root.join("folder/a.rs");
            std::fs::write(&a, "pub fn alpha() {}\n").unwrap();
            git(&root, &["init", "-q"]);
            git(&root, &["add", "."]);
            git(&root, &["commit", "-qm", "init"]);

            let mut service = Service::open(&root).unwrap();
            let built = service.handle(Request::Symbol {
                name: "alpha".into(),
                stale_ok: false,
            });
            assert!(built.ok, "{label}: {built:?}");
            let db = service.graph_db_path();
            drop(service);

            GraphStore::open(&db).unwrap().meta_set(key, value).unwrap();
            std::fs::write(&a, "pub fn afteredit() {}\n").unwrap();

            let mut service = Service::open(&root).unwrap();
            crate::daemon::Corpus::watch_ready(
                &mut service,
                &crate::daemon::WatchReport {
                    dirs: 1,
                    recursive: true,
                    elapsed: Duration::ZERO,
                    git_dir: true,
                },
            );
            assert!(
                service.graph.is_none(),
                "{label}: incompatible store must not be retained after watch catch-up"
            );

            let graph_resp = service.handle(Request::Graph { if_stale: true });
            assert!(graph_resp.ok, "{label}: {graph_resp:?}");
            assert_eq!(graph_resp.data()["build"]["mode"], "full");
            assert!(
                pixel_graph::build::extractor_is_current(&GraphStore::open_read_only(&db).unwrap())
                    .unwrap()
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn refresh_files_expands_removed_and_renamed_directories_in_graph() {
        let (_scratch, root) = tmpdir("dir-removal-and-rename");
        std::fs::create_dir(root.join("folder")).unwrap();
        std::fs::write(root.join("folder/a.rs"), "pub fn alpha() {}\n").unwrap();
        std::fs::write(root.join("b.rs"), "pub fn other() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut service = Service::open(&root).unwrap();
        let init = service.handle(Request::Symbol {
            name: "alpha".into(),
            stale_ok: false,
        });
        assert_eq!(init.data()["symbols"].as_array().unwrap().len(), 1);

        // Directory rename: old dir arrives as ("folder", true), new file as ("renamed/a.rs", false).
        std::fs::rename(root.join("folder"), root.join("renamed")).unwrap();
        service.refresh_files(&[("folder", true), ("renamed/a.rs", false)]);
        assert!(
            service.graph.is_some(),
            "dir rename should expand descendants and sign cleanly"
        );
        let after_rename = service.handle(Request::Symbol {
            name: "alpha".into(),
            stale_ok: false,
        });
        let syms = after_rename.data()["symbols"].as_array().unwrap();
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0]["path"], "renamed/a.rs");

        // Directory deletion: only ("renamed", true) delivered.
        std::fs::remove_dir_all(root.join("renamed")).unwrap();
        service.refresh_files(&[("renamed", true)]);
        assert!(
            service.graph.is_some(),
            "dir deletion should expand descendants and sign cleanly"
        );
        let after_remove = service.handle(Request::Symbol {
            name: "alpha".into(),
            stale_ok: false,
        });
        assert_eq!(after_remove.data()["symbols"].as_array().unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn signed_watcher_repair_clears_graph_lag_for_writer_and_replica() {
        let (_scratch, root) = tmpdir("clear-graph-lag-after-repair");
        std::fs::create_dir(root.join("folder")).unwrap();
        let a = root.join("folder/a.rs");
        std::fs::write(&a, "pub fn alpha() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut service = Service::open(&root).unwrap();
        let init = service.handle(Request::Symbol {
            name: "alpha".into(),
            stale_ok: false,
        });
        assert!(init.ok, "{init:?}");
        let db = service.graph_db_path();
        drop(service);

        let mut service = Service::open(&root).unwrap();
        let mut replica = service.read_replica();
        let backup = root.join("backup.db");
        std::fs::rename(&db, &backup).unwrap();
        std::fs::write(&db, "broken").unwrap();
        std::fs::write(&a, "pub fn afteredit() {}\n").unwrap();
        service.refresh_files(&[("folder/a.rs", false)]);
        assert!(service.publication.read_or_recover().graph_lagging);

        // Non-graph batch while lagging must NOT clear graph_lagging.
        std::fs::write(root.join("README.md"), "# note\n").unwrap();
        service.refresh_files(&[("README.md", false)]);
        assert!(service.publication.read_or_recover().graph_lagging);
        assert!(
            replica
                .read_answer(
                    &Request::TargetsFacts {
                        task: "afteredit".into(),
                        limit: Some(5),
                        relevance_only: true,
                        stale_ok: true,
                    },
                    &|| None,
                )
                .is_none(),
            "replica refuses to answer while graph_lagging"
        );

        // Restoring the DB and replaying the edit repairs and clears graph_lagging.
        std::fs::rename(&backup, &db).unwrap();
        service.refresh_files(&[("folder/a.rs", false)]);
        assert!(!service.publication.read_or_recover().graph_lagging);

        let sym = service.handle(Request::Symbol {
            name: "afteredit".into(),
            stale_ok: false,
        });
        assert_eq!(sym.data()["symbols"].as_array().unwrap().len(), 1);
        let strict_facts = service.handle(Request::TargetsFacts {
            task: "afteredit".into(),
            limit: Some(5),
            relevance_only: true,
            stale_ok: false,
        });
        assert_eq!(
            strict_facts.data()["status"],
            "available",
            "{strict_facts:?}"
        );

        let replica_facts = replica
            .read_answer(
                &Request::TargetsFacts {
                    task: "afteredit".into(),
                    limit: Some(5),
                    relevance_only: true,
                    stale_ok: true,
                },
                &|| None,
            )
            .expect("replica recovers once graph_lagging clears");
        assert_eq!(
            replica_facts.data()["status"],
            "available",
            "{replica_facts:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn replica_should_not_extend_the_writers_dirty_sample() {
        let (_scratch, root) = login_repo("replica-dirty-expiry");
        let mut writer = Service::open(&root).unwrap();
        writer.ensure_graph().unwrap();
        writer.note_watch_ready(WatchReport {
            dirs: 1,
            recursive: true,
            elapsed: Duration::ZERO,
            git_dir: true,
        });
        let mut req = search_request("login");
        if let Request::Search { stale_ok, .. } = &mut req {
            *stale_ok = true;
        }
        let before = writer
            .handle(req.clone())
            .snapshot
            .unwrap()
            .dirty_count
            .unwrap();
        std::fs::create_dir(root.join("vendor")).unwrap();
        std::fs::write(root.join("vendor/new.txt"), "not watched").unwrap();
        let expired = Instant::now() - WATCHED_REF_TTL - Duration::from_secs(1);
        writer.git_state.dirty.as_mut().unwrap().0 = expired;
        writer
            .published_snapshot
            .write_or_recover()
            .as_mut()
            .unwrap()
            .sampled_at = expired;
        let mut replica = writer.read_replica();
        let borrowed = replica.read_answer(&req, &|| None).unwrap();
        assert_eq!(borrowed.snapshot.unwrap().dirty_count, Some(before));
        assert_eq!(
            writer
                .published_snapshot
                .read_or_recover()
                .as_ref()
                .unwrap()
                .sampled_at,
            expired
        );
        assert_eq!(
            writer.handle(req).snapshot.unwrap().dirty_count,
            Some(before + 1)
        );
    }

    #[test]
    fn stale_snapshot_reuse_expires_after_watcher_error_and_ttl() {
        let (_scratch, root) = tmpdir("stale-snapshot-ttl-and-error");
        std::fs::create_dir(root.join("vendor")).unwrap();
        std::fs::write(root.join("vendor/x.txt"), "clean").unwrap();
        std::fs::write(root.join("a.rs"), "pub fn alpha() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut service = Service::open(&root).unwrap();
        crate::daemon::Corpus::watch_ready(
            &mut service,
            &crate::daemon::WatchReport {
                dirs: 1,
                recursive: true,
                elapsed: Duration::ZERO,
                git_dir: true,
            },
        );
        let initial = service.handle(Request::Status {});
        assert_eq!(initial.snapshot.unwrap().dirty_count, Some(0));

        // Repeated stale reads while watched must NOT advance sampled_at.
        let orig_sampled = service
            .published_snapshot
            .read_or_recover()
            .as_ref()
            .unwrap()
            .sampled_at;
        let search_req = Request::Search {
            pattern: "alpha".into(),
            limit: Some(5),
            json: true,
            paths: None,
            scope: None,
            globs: Vec::new(),
            types: Vec::new(),
            offset: None,
            stale_ok: true,
        };
        let _ = service.handle(search_req.clone());
        assert_eq!(
            service
                .published_snapshot
                .read_or_recover()
                .as_ref()
                .unwrap()
                .sampled_at,
            orig_sampled
        );

        // Watcher error disables PublishedSnapshot reuse and restores 1 s dirty TTL.
        std::fs::write(root.join("vendor/x.txt"), "now changed").unwrap();
        service.note_watcher_error("registration failed");
        assert!(service.reusable_published_snapshot().is_none());

        // Simulate 1.15 s elapsed since the dirty sample (controllable clock).
        let expired = Instant::now() - SNAPSHOT_CACHE_TTL - Duration::from_millis(150);
        if let Some((at, _)) = service.git_state.dirty.as_mut() {
            *at = expired;
        }
        let after_error = service.handle(search_req);
        assert_eq!(after_error.snapshot.unwrap().dirty_count, Some(1));

        // Even while watched, an expired PublishedSnapshot sample (> WATCHED_REF_TTL)
        // is not reused.
        service.note_watch_ready(crate::daemon::WatchReport {
            dirs: 1,
            recursive: true,
            elapsed: Duration::ZERO,
            git_dir: true,
        });
        if let Some(published) = service.published_snapshot.write_or_recover().as_mut() {
            published.sampled_at = Instant::now() - WATCHED_REF_TTL - Duration::from_secs(1);
        }
        assert!(service.reusable_published_snapshot().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn explicit_status_keeps_short_dirty_ttl_while_retrieval_ops_keep_watched_ttl() {
        let (_scratch, root) = tmpdir("explicit-status-short-dirty-ttl");
        std::fs::create_dir(root.join("vendor")).unwrap();
        std::fs::write(root.join("vendor/x.txt"), "clean").unwrap();
        std::fs::write(root.join("a.rs"), "pub fn alpha() {}\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut service = Service::open(&root).unwrap();
        crate::daemon::Corpus::watch_ready(
            &mut service,
            &crate::daemon::WatchReport {
                dirs: 1,
                recursive: true,
                elapsed: Duration::ZERO,
                git_dir: true,
            },
        );
        let initial = service.handle(Request::Status {});
        assert_eq!(initial.snapshot.unwrap().dirty_count, Some(0));

        // Edit a tracked file under watcher-skipped vendor/ and age the cached
        // dirty sample past SNAPSHOT_CACHE_TTL (1 s) but within WATCHED_REF_TTL (60 s).
        std::fs::write(root.join("vendor/x.txt"), "now changed").unwrap();
        let past_short_ttl = Instant::now() - SNAPSHOT_CACHE_TTL - Duration::from_millis(150);
        if let Some((at, _)) = service.git_state.dirty.as_mut() {
            *at = past_short_ttl;
        }
        if let Some(published) = service.published_snapshot.write_or_recover().as_mut() {
            published.sampled_at = past_short_ttl;
        }

        // Retrieval ops keep WATCHED_REF_TTL (60 s) and avoid spawning git.
        let lookups_before = service.git_state.lookups;
        let search = service.handle(Request::Search {
            pattern: "alpha".into(),
            limit: Some(5),
            json: true,
            paths: None,
            scope: None,
            globs: Vec::new(),
            types: Vec::new(),
            offset: None,
            stale_ok: false,
        });
        assert!(search.ok, "{search:?}");
        assert_eq!(search.snapshot.unwrap().dirty_count, Some(0));
        assert_eq!(service.git_state.lookups, lookups_before);

        // Explicit `status` uses SNAPSHOT_CACHE_TTL (1 s) and sees the edit.
        let status = service.handle(Request::Status {});
        assert!(status.ok, "{status:?}");
        assert_eq!(status.snapshot.unwrap().dirty_count, Some(1));
        assert_eq!(service.git_state.lookups, lookups_before + 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn targets_facts_preserves_ruby_script_path_symbols_under_narrowing() {
        let (_scratch, root) = tmpdir("targets-facts-ruby-script");
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("app/payout_ledger.rb"), "class Payout; end\n").unwrap();
        std::fs::write(root.join("src/ledger_note.rs"), "pub fn ledger_sync() {}\n").unwrap();
        for i in 0..30 {
            std::fs::write(
                root.join(format!("src/filler_{i:02}.rs")),
                format!("pub fn filler_helper_{i}() {{}}\n"),
            )
            .unwrap();
        }
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut service = Service::open(&root).unwrap();
        let built = service.handle(Request::Targets {
            task: "ledger".into(),
            limit: Some(8),
            max_tier: None,
            precision: false,
            regions: false,
        });
        assert!(built.ok, "fixture graph build: {built:?}");

        let full = facts(&mut service, "ledger", false);
        assert_eq!(full["status"], "available", "{full}");
        let rel_only = facts(&mut service, "ledger", true);
        assert_eq!(rel_only["status"], "available", "{rel_only}");
        assert_eq!(full["facts"]["relevance"], rel_only["facts"]["relevance"]);

        let ledger = full["facts"]["relevance"]["keywords"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["keyword"] == "ledger")
            .expect("ledger relevance row");
        assert_eq!(ledger["symbol_files"], 2, "{full}");
        let target_paths: Vec<&str> = full["facts"]["targets"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["path"].as_str())
            .collect();
        assert!(
            target_paths.contains(&"app/payout_ledger.rb"),
            "expected app/payout_ledger.rb in targets: {target_paths:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn targets_facts_counts_symbol_keywords_beyond_five_symbols_in_one_file() {
        let (_scratch, root) = tmpdir("targets-facts-past-five");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/batch.rs"),
            [
                "pub fn batch_a() {}",
                "pub fn batch_b() {}",
                "pub fn batch_c() {}",
                "pub fn batch_d() {}",
                "pub fn batch_e() {}",
                "pub fn quota_check() {}",
                "",
            ]
            .join("\n"),
        )
        .unwrap();
        for i in 0..30 {
            std::fs::write(
                root.join(format!("src/other_{i:02}.rs")),
                format!("pub fn other_fn_{i}() {{}}\n"),
            )
            .unwrap();
        }
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);

        let mut service = Service::open(&root).unwrap();
        let built = service.handle(Request::Targets {
            task: "batch quota".into(),
            limit: Some(8),
            max_tier: None,
            precision: false,
            regions: false,
        });
        assert!(built.ok, "fixture graph build: {built:?}");

        let full = facts(&mut service, "batch quota", false);
        assert_eq!(full["status"], "available", "{full}");
        let rel_only = facts(&mut service, "batch quota", true);
        assert_eq!(rel_only["status"], "available", "{rel_only}");
        assert_eq!(full["facts"]["relevance"], rel_only["facts"]["relevance"]);

        let keywords = full["facts"]["relevance"]["keywords"].as_array().unwrap();
        let batch = keywords
            .iter()
            .find(|row| row["keyword"] == "batch")
            .expect("batch row");
        let quota = keywords
            .iter()
            .find(|row| row["keyword"] == "quota")
            .expect("quota row");
        assert_eq!(batch["symbol_files"], 1, "{full}");
        assert_eq!(quota["symbol_files"], 1, "{full}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
#[path = "evaluate_tests.rs"]
mod evaluate_tests;

#[cfg(test)]
mod context_crux_coordinate_tests {
    use super::*;

    fn symbol(start_line: u32, end_line: u32) -> SymbolRow {
        SymbolRow {
            id: 1,
            uid: "sample.rs#check#function".to_owned(),
            file_id: 1,
            name: "check".to_owned(),
            qualified: "check".to_owned(),
            kind: pixel_graph::SymbolKind::Function,
            start_line,
            end_line,
            sig: "pub fn check(flag: bool) -> i32 {".to_owned(),
        }
    }

    #[test]
    fn context_crux_coordinates_match_real_source_after_shift() {
        let scratch = tempfile::Builder::new()
            .prefix("pixel-crux-coordinates-")
            .tempdir()
            .unwrap();
        let dir = scratch.path().to_path_buf();
        let body = "pub fn check(flag: bool) -> i32 {\n    if flag {\n        return 1;\n    }\n    0\n}\n";
        let crux = vec![(2, "if flag {".to_owned()), (3, "return 1;".to_owned())];
        for padding in [10, 20] {
            let source = format!("{}{body}", "// padding\n".repeat(padding));
            std::fs::write(dir.join("sample.rs"), &source).unwrap();
            let item = context_item(
                &source,
                &symbol(padding as u32 + 1, padding as u32 + 6),
                "sample.rs",
                4096,
                &crux,
            );
            for (line, text) in &item.crux {
                assert_eq!(source.lines().nth(*line as usize - 1).unwrap().trim(), text);
            }
            let rendered = bridge::render_context(&[item], 2000).text;
            assert!(rendered.contains(&format!("crux:{} if flag {{", padding + 2)));
            assert!(rendered.contains(&format!("crux:{} return 1;", padding + 3)));
        }
    }

    #[test]
    fn context_crux_rejects_zero_out_of_span_and_overflow_coordinates() {
        let crux = vec![
            (0, "invalid".to_owned()),
            (2, "valid".to_owned()),
            (9, "outside".to_owned()),
        ];
        let item = context_item("", &symbol(11, 16), "sample.rs", 0, &crux);
        assert_eq!(item.crux, vec![(12, "valid".to_owned())]);
        assert!(
            context_item("", &symbol(0, 6), "sample.rs", 0, &crux)
                .crux
                .is_empty()
        );
        assert!(
            context_item("", &symbol(u32::MAX, u32::MAX), "sample.rs", 0, &crux)
                .crux
                .is_empty()
        );
    }

    #[test]
    fn context_warm_graph_omits_stale_source_and_crux_with_truthful_warning() {
        let scratch = tempfile::Builder::new()
            .prefix("pixel-crux-freshness-")
            .tempdir()
            .unwrap();
        let root = scratch.path().to_path_buf();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let body = "pub fn check(flag: bool) -> i32 {\n    if flag {\n        return 1;\n    }\n    0\n}\n";
        let original = format!("{}{body}", "// padding\n".repeat(10));
        std::fs::write(root.join("sample.rs"), &original).unwrap();
        let request = || Request::Context {
            uid: "sample.rs#check#function".to_owned(),
            budget_tokens: Some(2000),

            stale_ok: false,
        };
        let mut service = Service::open(&root).unwrap();
        let before = service.handle(request());
        assert!(before.ok, "{before:?}");
        assert!(
            before.data()["text"]
                .as_str()
                .unwrap()
                .contains("crux:13 return 1;")
        );

        std::fs::write(
            root.join("sample.rs"),
            format!(
                "{}{}",
                "// shifted\n".repeat(10),
                original.replace("return 1;", "return 2;")
            ),
        )
        .unwrap();
        let stale = service.handle(request());
        assert!(stale.ok, "{stale:?}");
        assert_eq!(stale.data()["text"], "");
        assert!(stale.data().get("symbol").is_none());
        let wire = serde_json::to_value(&stale).unwrap();
        assert_eq!(wire["epistemics"]["lower_bound"], true);
        assert_eq!(wire["epistemics"]["closed_world"], false);
        assert!(wire["warnings"].as_array().unwrap().iter().any(|warning| {
            warning["message"]
                .as_str()
                .unwrap()
                .contains("source differs")
        }));

        // A fresh graph snapshot recovers normal excerpts and absolute lines.
        let mut refreshed = Service::open(&root).unwrap();
        let after = refreshed.handle(request());
        assert!(after.ok, "{after:?}");
        assert_eq!(after.data()["symbol"]["start_line"], 21);
        assert!(
            after.data()["text"]
                .as_str()
                .unwrap()
                .contains("crux:23 return 2;")
        );
        assert!(!after.data()["text"].as_str().unwrap().contains("return 1;"));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod contract_tests;

#[cfg(test)]
mod keyword_window_tests {
    use super::{EVIDENCE_WINDOW_CHARS, keyword_window};

    #[test]
    fn a_long_line_is_shown_as_a_window_around_the_keyword() {
        let line = format!("{}needle{}", "a".repeat(500), "b".repeat(500));
        let shown = keyword_window(&line, "needle");
        assert!(shown.contains("needle"), "{shown}");
        assert!(
            shown.chars().count() <= EVIDENCE_WINDOW_CHARS + 2,
            "{}",
            shown.len()
        );
        assert!(shown.starts_with('…') && shown.ends_with('…'));
    }

    #[test]
    fn a_short_line_is_shown_whole_and_trimmed() {
        assert_eq!(
            keyword_window("   const needle = 1;  ", "needle"),
            "const needle = 1;"
        );
    }
}
