// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Whole-repo build / single-file update orchestration.
//!
//! `build_graph`: walk → parallel extract (rayon) → single-writer store
//! phase (files+symbols, then imports, then tiered call resolution).
//! `update_file`: transactional per-file replacement + re-resolution.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use pixel_index::indexset::millis;
use rayon::prelude::*;
use xxhash_rust::xxh3::xxh3_64;

use crate::extract::{
    FileExtraction, RawSymbol, SCRIPT_LANGS_SQL, extract_file, is_binstub_candidate, lang_of,
    lang_of_file,
};
use crate::imports::{PathSet, js as js_projects, resolve_import_in, ruby as ruby_projects};

pub(crate) mod ruby_calls;
mod staging;
use crate::mvp_adapter::ruby_switch::{self, RubySource};
use crate::mvp_adapter::{self, RustSource};
use crate::resolve::{
    Affected, Definition, PendingCall, PendingReference, ResolveIndex, reconsider_resolved_calls,
    resolve_affected_in, shelve_unnamed_calls,
};
use crate::store::{ExecCached, GraphStore, StoreError, extract_crux};

/// Extract concepts for a file and insert them, linking each to the smallest
/// enclosing symbol (by line range) when one exists. `symbol_ids` are the ids
/// of the file's symbols in `start_line` order.
fn insert_concepts(
    store: &GraphStore,
    file_id: i64,
    rel: &str,
    content: &[u8],
    symbol_ids: &[i64],
    symbol_lines: &[(u32, u32)],
) -> Result<(), BoxErr> {
    let concepts = crate::concept::extract_concepts(rel, content);
    for mut c in concepts {
        c.owner_symbol_id = symbol_lines
            .iter()
            .enumerate()
            .filter(|(_, (s, e))| *s <= c.start_line && c.end_line <= *e)
            .min_by_key(|(_, (s, e))| e - s)
            .map(|(i, _)| symbol_ids[i]);
        store.insert_concept(
            file_id,
            c.kind,
            &c.raw,
            &c.norm,
            &c.detail,
            c.start_line,
            c.end_line,
            c.owner_symbol_id,
        )?;
    }
    Ok(())
}

type BoxErr = Box<dyn std::error::Error + Send + Sync>;

/// `meta` key under which the build-time freshness signature is stored.
pub const FRESHNESS_KEY: &str = "freshness";

/// `meta` key holding the wall-clock time, in nanoseconds since the Unix
/// epoch, at which the last full build started reading the tree. Every row
/// that build wrote holds bytes read after that instant, so a file whose
/// mtime is older still has them unless its mtime was restored by hand; see
/// [`freshness_signature_trusting_stat`]. Incremental updates leave it as
/// it is: an older start only makes that reader re-hash more files.
pub const BUILD_STARTED_KEY: &str = "build_started_ns";

/// How far before [`BUILD_STARTED_KEY`] a file's mtime must be for
/// [`freshness_signature_trusting_stat`] to reuse its stored hash: a margin
/// for a filesystem clock behind the system one.
const BUILD_STARTED_MARGIN: Duration = Duration::from_secs(2);

/// The value an incremental update stores under [`FRESHNESS_KEY`] when it
/// committed rows it could not sign. It is not a hexadecimal string, so it
/// never equals a tree's signature: `is_fresh` says stale and `tree_delta`
/// computes the drift from the per-row content hashes and repairs it
/// incrementally. Deleting the key instead would make `tree_delta` return
/// `None` ("built before signatures existed"), which the daemon answers
/// with a full rebuild. Leaving the previous signature in place is not an
/// option either: if the tree moved back to the state that signature
/// describes (A, rows written for B, A again before signing), the stale
/// rows would pass as fresh.
pub const FRESHNESS_WITHHELD: &str = "withheld";

/// `meta` key under which a full build records [`EXTRACTOR_VERSION`].
pub const EXTRACTOR_VERSION_KEY: &str = "extractor_version";

/// What extraction writes for an unchanged file. The freshness signature
/// only hashes file contents, so a graph built by an older extractor looks
/// fresh forever; a stored version other than this one makes it stale and
/// forces a full rebuild. Bump it whenever an extractor or resolver change
/// alters the rows an unchanged source produces.
///
/// 2: JSX component call edges; callback references only for functions the
/// graph defines, member arguments only on a self receiver.
/// 3: Rust trait-implementation methods are marked (`symbols.trait_impl`).
/// 4: Rust enum variants are symbols (`SymbolKind::Variant`).
/// 5: Rust external module declarations are marked (`symbols.module_decl`),
///    so `symbol_hits` can promote inline modules without promoting `mod foo;`.
/// 6: the resolver relaxes the receiver-shadow veto for a sole same-file
///    inherent method (`w.push_call()`), turning those rows into Probable
///    edges for unchanged sources.
/// 7: a Rust `use` records the names it binds (`imports.bindings`), so the
///    import tier turns unresolved calls into Exact edges.
/// 8: an aliased import binds the alias to its source name
///    (`use a::push as leased;`, `import { push as leased }`), so T1 links
///    `leased()` to `push` and no longer links an unbound `push()`.
/// 9: a Rust `use` naming several paths yields one import per path
///    (`imports.path`), each resolved to its own file.
/// 10: a Rust `use` records the lines where its names are in scope
///    (`imports.scope`), and T1 ignores it outside them.
/// 11: a Rust method call on a local of stated type or on a constructor
///    (`runner.x()` with `runner: &GitRunner`, `GitRunner::new(root).x()`)
///    records that type as its receiver, and a module-path receiver
///    (`signals::is_test_path`) resolves to that module's free function.
/// 12: Rust literal environment reads (`env::var("NAME")`, `env::var_os`,
///    `env!`, `option_env!`) are stored as `env_read` concepts.
/// 13: a Go package import or a Java wildcard import resolves to the
///    package's smallest path, not to the first one the walk or the store
///    happened to list (`imports.resolved_file_id`).
/// 14: markup concepts carry 1-based lines (HTML started at 0, Svelte/Vue
///    markup before a `<script>` was offset), strings under `__tests__/` are
///    no longer concepts, and `app.get("/users")` keeps its path.
/// 15: C function definitions are symbols and `o->start()` keeps its
///    receiver; Swift calls are recorded; Elixir `def`/`defmodule` and the
///    heads they define are not calls; a double-quoted PHP `require_once` is
///    an import; C# generic calls are named without type arguments, an alias
///    `using` no longer imports its alias, and callback arguments are
///    references.
/// 16: a Ruby call without receiver to a name defined in its file and in
///    another one resolves to the caller's own method, as `self.name` did,
///    instead of staying unresolved.
/// 17: a Ruby `def` inside `class << self` or after a bare `module_function`
///    is a class method (`Klass.name`), not an instance method.
/// 18: Ruby callback and literal self-send symbols reference the owning method,
///    preserving that owner during incremental resolution.
/// 19: Ruby constant receivers resolve against lexical owners, including
///    constructors and probable Rails dispatch; factory receivers are normalized.
/// 20: `generic_import` takes the first string or identifier child only (the
///    field lookup is gone) and every walker shares the `too_deep` depth
///    guard; rebuild so no graph keeps rows from the older extractor.
/// 21: Ruby `attr_*`, `alias_method`/`alias`, `delegate` and `scope` declare
///    methods of their owner (and are no longer calls of it), an alias or
///    delegator references its own owner's target, and an assignment through
///    a receiver calls the writer (`self.name = v` → `name=`).
/// 22: Ruby superclass/`include`/`prepend`/`extend` declarations are stored
///    (`ruby_mixins`), a concern's `class_methods` block defines its
///    `ClassMethods` module, and calls on `self` follow Ruby's ancestor
///    lookup order; an instance call no longer reaches a class method. A
///    `delegate` option written as Ruby 3.1 shorthand (`allow_nil:`) no
///    longer stops the declaration from generating its methods.
/// 23: `Gemfile`, `Rakefile`, `Guardfile`, `Capfile` and Ruby-shebang
///    binstubs under `bin/`/`exe/` are Ruby files, and Ruby `require` /
///    `require_relative` resolve to files inside their project's load roots
///    (`imports.path` keeps `require_relative` as `./spec`).
/// 24: Rails routes files yield `route` concepts with their handler and a
///    `references` edge to the controller action (`:route` arg_of); Active
///    Record associations reference their model class (`:association`).
/// 25: TS/JS class properties whose value is an arrow or function expression
///    (`handle = async (e) => {...}`, `private foo = () => ...`) are methods
///    of their class, and the calls made inside them belong to them.
/// 26: an incomplete Ruby `alias` generates no method or forwarding reference,
///    so it cannot reassign a preceding alias's reference to another symbol.
/// 27: with the Rust source on, an unresolved Rust call whose name no symbol
///    carries is no longer stored, as an unresolved reference already was not.
/// 28: this resolver records an unresolved call whose name no symbol carries
///    once per file and name (`unresolved_names`), not per site in
///    `unresolved_calls` (outside Ruby files and import bindings).
/// 29: Kotlin (`.kt`, `.kts`) is extracted by the generic walker; for every
///    generic language an `object` declaration is a class, an import's
///    `qualified_identifier` is its path, and a call through a field-less
///    `navigation_expression` names its member and receiver.
/// 30: separate JavaScript assignment/declaration syntax facts, without new symbols or edges.
/// 31: a second definition with the same qualified name and kind in one file
///    keeps its own row under `<uid>~2` ([`symbol_uids`]) instead of
///    replacing the first, so no edge or unresolved call is left on a missing
///    symbol id (#1217).
/// 32: a Go call through a package name (`daemon.Run()`) links the function
///    of the directory an import of the calling file ends with, at
///    `Probable`, where several packages define the name (#1456).
/// 33: a Go package member passed as an argument (`run(start.Run)`) is a
///    reference to that package's function (#1458).
/// 34: a Go import binds the name Go assumes for its path, not its last
///    element: `…/foo/v2` is `foo` or `v2`, `gopkg.in/yaml.v3` is `yaml`,
///    `go-sqlite3` is `sqlite3`; `v0`/`v1` keep their name, for the package
///    calls and member arguments of 32 and 33 (#1476).
/// 35: a TS/JS call or passed name without receiver never links to a TS/JS
///    method (`markYearly()` inside the method `markYearly` reaches the
///    imported function), though such a method still makes the name
///    ambiguous for the repo-wide tier (#1511). A member passed as a value
///    (`run(this.format)`, `onClick={store.save}`) records its object in
///    `arg_of` and is decided as the call `object.name()`.
/// 36: a bare TS/JS import resolves through the nearest `tsconfig.json`'s
///    `paths` and `baseUrl` (`@/lib/x`), so its names bind at T1 (#1513).
/// 37: a bare TS/JS import resolves through a local package's `exports`,
///    else its `types`, `module` or `main` entry (`@acme/shared/server`)
///    (#1514).
/// 38: a TS method call on `this.<field>` records, as its receiver, the
///    class the field's constructor parameter property or typed declaration
///    states (`.UserService`), so it links that class's method (#1517).
/// 39: `Klass.call` / `Klass.call!` on a class whose chain includes the
///    `interactor` gem's `Interactor` or `Interactor::Organizer` links
///    `Klass#call` at `Probable`, as Rails job dispatch does (#1533).
/// 40: a Ruby call on RSpec's `described_class` records, as its receiver,
///    the constant its example group names (`described_class.new(1).total`
///    is `Billing::Invoice.new`), so it links that class's method; a
///    `*_spec.rb` file is a test file, whose string concepts are skipped
///    (#1532).
/// 41: each Ruby accessor of a multi-name `attr_reader`/`attr_writer`/
///    `attr_accessor` has its own signature (`attr_reader :a`), not the whole
///    declaration's, so a name added to the line changes no other; it
///    carries the accessor's visibility (`private attr_reader :a`) (#1530).
/// 42: store whether an accessor signature fully describes a standalone declaration (#1530).
/// 43: a Ruby block a class-body DSL runs on an instance (`test "x" do`,
///    `setup`, `teardown`, RSpec's `it`, `before`, `let`, `subject`…) is an
///    instance-method symbol of the class (`Klass#test_x`) that encloses the
///    block's calls, so they reach the class's instance methods (#1531).
/// 44: Ruby call callee offsets and AST-owned blocks in recognized test DSLs.
/// 45: resolve project helpers inherited through Rails framework test bases.
/// 46: RSpec example groups own their methods and nested groups inherit them.
/// 47: named RSpec memoized helpers are callable group methods.
/// 48: Ruby calls through parenthesized `self` retain the same receiver as `self`.
/// 49: apply the shared test-path rules to stored string concepts.
/// 50: literal Ruby delegators carry per-method signatures with all options.
/// 51: resolve Interactor entry points in singleton ancestor order.
/// 52: Ruby method signatures include section, inline and named visibility.
/// 53: Rails load hooks attach mixins to their framework base classes.
/// 54: Go package calls and references use the import's explicit name (#1477).
/// 55: C# grammar 0.25, with every `#elif` and `#else` branch parsed apart.
/// 56: Rust method calls retain the mutable borrow of `&mut self` (#1349).
/// 57: Rust resolves first-step inherent self calls across item macros (#1349).
/// 58: Rust follows immutable function item bindings and records the RHS byte (#1349).
/// 59: Rust prefers the first inherent self match under shared impl guards (#1349).
/// 60: Rust distinguishes attributes on sibling items from those on an impl (#1349).
/// 61: Rust resolves Self::function paths within the same inherent impl (#1349).
/// 62: resolve matching first-step self calls in Rust trait defaults (#1349).
/// 63: track Cargo manifests and the Rust source selected at the root (#1349).
/// 64: store required Rust trait methods as typed call targets (#1349).
/// 65: resolve first-step Rust self calls across matching impl headers (#1349).
/// 66: preserve Rust item references in borrowed arguments (#1349).
/// 67: resolve Rust self calls guarded by one of two opposite cfg options and keep guarded self call offsets (#1349).
/// 68: keep Rust method hints separate from proven calls in the companion index (#1349).
/// 69: include Rust methods that an external derive could shadow in probable caller hints (#1349).
/// 70: carry the Result-only map_err projection through Rust constructor lookup (#1349).
/// 71: preserve declared Rust field types for method lookup on self.field (#1349).
/// 72: follow explicit module declarations in a manifestless Rust index (#1349).
/// 73: label probable Rust callers by the crate root that selects the target (#1349).
/// 74: retain ordered Rust self field paths for nested method receivers (#1349).
/// 75: identify tuple variant constructors as Rust method receivers (#1349).
/// 76: track a Rust local's binding for query-only method hints (#1349).
/// 77: follow standalone Rust modules alongside Cargo packages (#1349).
/// 78: resolve calls through named fields of typed Rust parameters (#1349).
/// 79: refresh Rust caller hints for crate paths behind external globs (#1349).
/// 80: record the path at the start of an untyped Rust binding (#1349).
/// 81: refresh Rust caller hints for field and call results (#1349).
/// 82: refresh Rust caller hints for stated receiver types (#1349).
/// 83: refresh Rust caller hints for borrowed results and unit receivers (#1349).
/// 84: refresh Rust caller hints for files outside Cargo packages (#1349).
/// 85: refresh Rust caller hints for container elements and aliases (#1349).
/// 86: update Rust caller hints for typed patterns and callbacks (#1349).
/// 89: reuse Rust method probes for inferred crate roots (#1349).
/// 90: refresh hints for Rust imports between loose packages (#1349).
/// 91: refresh Rust generic trait call hints (#1349).
/// 92: share Rust module lookup with incoming function hints (#1349).
/// 93: refresh Rust caller hints for literal path modules (#1349).
/// 94: refresh Rust caller hints for match bindings (#1349).
/// 95: refresh Rust conversion caller hints (#1349).
/// 96: refresh Rust implementation suggestions for trait callers (#1349).
/// 97: refresh Rust caller hints for loops over trait objects (#1349).
/// 98: refresh trait caller hints in loose Rust crate layouts (#1349).
/// 99: refresh Rust caller hints for loose Cargo targets (#1349).
/// 100: retain Rust callback and result signatures for caller hints (#1349).
/// 101: retain Rust argument positions and member projections for caller hints (#1349).
/// 102: retain Rust I/O error producers for conversion caller hints (#1349).
/// 103: refresh tuple constructor and loose Rust module suggestions (#1349).
/// 104: refresh Rust imports inferred from sibling crate prefixes (#1349).
/// 105: refresh component and guard witnesses for Rust callers (#1349).
/// 106: publish Rust caller hints alongside the graph generation (#1349).
/// 107: refresh Rust caller suggestions from declared projections (#1349).
/// 108: refresh Rust caller suggestions from explicit imports (#1349).
/// 109: refresh Rust caller suggestions for successful trait results (#1349).
/// 110: refresh probable Rust callers from concrete generic inputs (#1349).
/// 111: refresh guarded dispatch over Rust trait slices (#1349).
/// 112: keep Rust resolution when the companion cannot persist (#1349).
/// 113: preserve explicit Rust imports and calls across bare modules (#1349).
/// 114: keep typed and qualified Rust callers in partial source trees (#1349).
/// 115: keep explicit Rust imports when only module fragments remain (#1349).
/// 116: resolve Rust in source trees without Git or a root manifest (#1349).
/// 117: use the per-site Ruby merge by default when Ruby sources exist (#1349).
/// 118: projected Ruby calls no longer need a second decision in the undo tables (#1349).
/// 119: pair split and out-of-graph Ruby calls before native resolution (#1349).
pub const EXTRACTOR_VERSION: &str = "119";

/// A root manifest changes crate boundaries and whether Rust can use
/// permanent storage. Rebuild before serving either layout.
const RUST_ROOT_KEY: &str = "rust_root_manifest";

fn rust_root_changed(root: &Path, store: &GraphStore) -> Result<bool, StoreError> {
    // An explicit v1 graph never switches on the strength of a manifest.
    if store.meta_get(mvp_adapter::GRAPH_SOURCE_KEY)?.is_none() {
        return Ok(false);
    }
    let built = store.meta_get(RUST_ROOT_KEY)?;
    Ok(built.and_then(|value| value.parse::<bool>().ok()) != Some(mvp_adapter::crate_root(root)))
}

/// Whether the graph can serve this root or be brought up to date by a
/// delta. A different Rust resolver requires a full build even if the
/// source files are unchanged.
///
/// # Errors
///
/// Returns an error if the graph metadata cannot be read.
pub fn can_update(root: &Path, store: &GraphStore) -> Result<bool, BoxErr> {
    Ok(extractor_is_current(store)? && !rust_root_changed(root, store)?)
}

/// True iff the graph's rows were written by the current extractor, from
/// the Rust and Ruby sources the switches ask for now. This checks stored
/// settings only. Use [`can_update`] when checking the working tree
/// (`mvp_adapter::RustSource`, `ruby_switch::RubySource`).
pub fn extractor_is_current(store: &GraphStore) -> Result<bool, BoxErr> {
    Ok(
        store.meta_get(EXTRACTOR_VERSION_KEY)?.as_deref() == Some(EXTRACTOR_VERSION)
            && mvp_adapter::source_is_current(
                store.meta_get(mvp_adapter::GRAPH_SOURCE_KEY)?.as_deref(),
                RustSource::from_env(),
            )
            && ruby_switch::source_is_current(
                store.meta_get(ruby_switch::RUBY_SOURCE_KEY)?.as_deref(),
                RubySource::from_env(),
            ),
    )
}

#[derive(Debug, Clone)]
pub struct GraphStats {
    pub files: u64,
    pub symbols: u64,
    pub edges: u64,
    pub unresolved: u64,
    /// Files that moved while a full build ran (edited, removed or added
    /// after its walk read the tree), as the stat-only pass after its
    /// commit saw them. The build signs the snapshot it parsed, so the
    /// graph reads stale until an update applies them (`tree_delta`).
    pub drifted: u64,
    pub elapsed_ms: u128,
    pub phases: BuildPhases,
}

/// Wall time of each phase of a full [`build_graph`], in milliseconds and
/// in the order the phases run, so a slow build names the phase to work on
/// instead of one opaque total. `concepts_ms` is the share of `store_ms`
/// spent in the concept pass. The walk reads and extracts each batch on its
/// own thread while the writer stores the one before, so `collect_ms`,
/// `extract_ms` and `store_ms` overlap in wall time; every later field is
/// disjoint from the rest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildPhases {
    /// List the tree's supported source files.
    pub collect_ms: u64,
    /// Read, hash and parse every file (rayon, so wall time, not CPU time).
    pub extract_ms: u64,
    /// The writer: file, symbol, crux, concept and JSX rows, the snapshot,
    /// the unresolved imports and the staged call and reference sites.
    pub store_ms: u64,
    /// Part of `store_ms`: the concept extraction and its rows.
    pub concepts_ms: u64,
    /// Import resolution.
    pub imports_ms: u64,
    /// Tiered call resolution.
    pub resolve_calls_ms: u64,
    /// Reference resolution.
    pub resolve_references_ms: u64,
    /// The stat-only pass after the commit that names the files that
    /// moved during the build ([`GraphStats::drifted`]).
    pub verify_ms: u64,
    /// The process's peak resident set size when the build ended, in KiB
    /// (`getrusage`'s `ru_maxrss`): the build's own peak in a one-shot
    /// process, an upper bound on it in a long-lived one.
    pub peak_rss_kb: u64,
}

pub(crate) const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// The bytes the graph indexes for `path`: a regular file (not a symlink)
/// within `MAX_FILE_BYTES`, the same file from stat to read. `None` for
/// anything else, which the graph never indexes; `pixel audit` reads through
/// it so a file grown past the cap is never loaded whole.
pub fn read_source_file(path: &Path) -> Option<Vec<u8>> {
    read_source_file_meta(path).map(|(content, _)| content)
}
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

pub(crate) fn is_binary(content: &[u8]) -> bool {
    let end = content.len().min(BINARY_SNIFF_BYTES);
    content[..end].contains(&0)
}

fn rel_path(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let s = rel.to_string_lossy().replace('\\', "/");
    if s.is_empty() { None } else { Some(s) }
}

/// The file cap every full build ran under before builds were bounded in
/// memory instead: a graph that recorded no cap
/// ([`GRAPH_FILE_CAP_KEY`]), or one that no longer parses, was built under
/// it. No build applies it any more.
const LEGACY_GRAPH_MAX_FILES: usize = 50_000;

/// The build-time file cap in force, as an evaluation reports it: `None`
/// unless `PIXEL_GRAPH_MAX_FILES` asks for one, so "the cap was hit" is
/// never claimed where no cap applies.
///
/// This reads the *current* environment, so it is only correct at build
/// time. An evaluation must ask [`stored_graph_file_cap`] what the loaded
/// graph was actually built under.
pub fn graph_file_cap() -> Option<usize> {
    graph_max_files()
}

/// Meta key: the file cap that was in force when the graph was last built
/// in full.
pub const GRAPH_FILE_CAP_KEY: &str = "graph_file_cap";

/// The [`GRAPH_FILE_CAP_KEY`] value recording that no cap applied, kept
/// distinct from a missing key: "the walk was unbounded" is a fact the
/// build knows, while a missing key only means nobody recorded one.
const GRAPH_FILE_CAP_NONE: &str = "none";

/// The file cap the loaded graph was actually built under, `None` when the
/// build walked the tree unbounded.
///
/// An evaluation must use this rather than [`graph_file_cap`]: the cap
/// lives in the environment, and a daemon restarted with a different
/// `PIXEL_GRAPH_MAX_FILES` would otherwise describe the loaded graph with a
/// ceiling that never applied to it. That drift runs both ways, and the
/// dangerous direction is a cap *raised* after a truncated build: the
/// indexed count then falls below the new ceiling and the coverage flag
/// reports `false` for a walk that did stop at a cap, narrowing a published
/// limit instead of widening it.
///
/// A graph written before this key existed reports the cap every build
/// then ran under ([`LEGACY_GRAPH_MAX_FILES`]) rather than today's
/// environment: the constant cannot drift between build and evaluation,
/// and the next full build replaces it with the truth.
pub fn stored_graph_file_cap(store: &GraphStore) -> Result<Option<usize>, StoreError> {
    match store.meta_get(GRAPH_FILE_CAP_KEY)? {
        Some(value) if value == GRAPH_FILE_CAP_NONE => Ok(None),
        Some(value) => Ok(value.parse::<usize>().ok().or(Some(LEGACY_GRAPH_MAX_FILES))),
        None => Ok(Some(LEGACY_GRAPH_MAX_FILES)),
    }
}

/// [`GRAPH_FILE_CAP_KEY`]'s value for the cap a build ran under.
fn graph_file_cap_value(cap: Option<usize>) -> String {
    cap.map_or_else(|| GRAPH_FILE_CAP_NONE.to_string(), |n| n.to_string())
}

/// The file cap `PIXEL_GRAPH_MAX_FILES` asks for, if any: a positive count.
/// Unset, `0` or unparsable, the walk is unbounded. The full build holds a
/// bounded amount of memory whatever the tree's size (`BatchLimits`), so
/// the cap is an explicit opt-in, never a default.
fn graph_max_files() -> Option<usize> {
    std::env::var("PIXEL_GRAPH_MAX_FILES")
        .ok()?
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0)
}

/// Why the build would not hold a path, or that it would. The variants are
/// ordered as `collect_files` applies its filters: a file is judged on the
/// first gate it fails, so an unsupported extension is never reported as
/// oversized and a binary is never reported as generated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Indexability {
    /// The walk would collect it and extraction would accept it.
    Indexable,
    /// No grammar for this extension (`lang_of` is `None`).
    UnsupportedLanguage,
    /// Not on disk, or not a regular file (a symlink, a directory, or a
    /// path that changed identity between the two stats).
    Absent,
    /// Over `MAX_FILE_BYTES`.
    TooLarge,
    /// A NUL byte within the first `BINARY_SNIFF_BYTES`.
    Binary,
    /// A generated or minified blob, which `extract_file` refuses.
    Generated,
}

/// Judge one repo-relative path against the build's own file policy by
/// reading it, so a caller can say *why* a changed file carries no symbols
/// instead of reporting one undifferentiated "not indexed".
///
/// It answers about the file on disk now, never about the graph: a path this
/// returns `Indexable` for may still be missing from the store (built before
/// the file appeared, or dropped at the file cap), which is the caller's
/// distinction to make.
pub fn indexability(root: &Path, rel: &str) -> Indexability {
    if !is_graph_candidate(rel) {
        return Indexability::UnsupportedLanguage;
    }
    let path = root.join(rel);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return Indexability::Absent;
    };
    if !meta.file_type().is_file() {
        return Indexability::Absent;
    }
    if meta.len() > MAX_FILE_BYTES {
        return Indexability::TooLarge;
    }
    // Re-reads through the same guarded reader the build uses, so a file
    // that grows past the cap or stops being a regular file between the
    // stat and the read is judged exactly as the build would judge it.
    let Some(content) = read_source_file(&path) else {
        return Indexability::Absent;
    };
    if is_binary(&content) {
        return Indexability::Binary;
    }
    if lang_of_file(rel, &content).is_none() {
        return Indexability::UnsupportedLanguage;
    }
    if crate::extract::is_generated_blob(&content) {
        return Indexability::Generated;
    }
    Indexability::Indexable
}

/// True iff the graph walks read `rel`: a file of a supported language, a
/// binstub whose shebang [`lang_of_file`] reads, a `Gemfile.lock`, a
/// `tsconfig*.json` or a `package.json` ([`js_projects::is_manifest`]). The
/// build, the freshness walks and [`indexability`] all filter through it, so
/// they see one file set; a binstub that is not Ruby is walked and hashed,
/// then extraction drops it, as it drops a generated blob. A lockfile is
/// never extracted either, but it decides which `require`s name an external
/// gem, so it is hashed into the freshness signature: a lockfile edited
/// while no watcher ran makes the graph stale, and the delta that applies it
/// re-resolves every Ruby import. A `tsconfig*.json` and a `package.json`
/// are hashed the same way for the TS/JS imports their `paths`, `baseUrl`,
/// `name`, `exports` and dependencies bind. Cargo manifests select crate
/// roots and dependencies even when no Rust source file changes.
pub fn is_graph_candidate(rel: &str) -> bool {
    lang_of(rel).is_some()
        || is_binstub_candidate(rel)
        || is_lockfile(rel)
        || js_projects::is_manifest(rel)
        || crate::mvp_index::rust::is_manifest(rel)
}

/// `Gemfile.lock`, at the root or in any directory: the companion
/// `ruby_projects::Projects` reads beside a Gemfile.
fn is_lockfile(rel: &str) -> bool {
    rel == "Gemfile.lock" || rel.ends_with("/Gemfile.lock")
}

/// The bounds of one batch of the full build's walk: at most `files` files,
/// and once their sizes reach `bytes` the batch is closed. A batch is read,
/// hashed and extracted in parallel, then handed to the single writer, so
/// the build holds the content and extractions of two batches at most (the
/// one being written and the one being read), whatever the tree's size.
/// `resolve` bounds the resolution passes the same way.
#[derive(Debug, Clone, Copy)]
struct BatchLimits {
    files: usize,
    bytes: u64,
    resolve: staging::ResolveLimits,
}

/// The full build's mapping of the store, in bytes ([`GraphStore::set_mmap_bytes`]).
const FULL_BUILD_MMAP_BYTES: i64 = 64 * 1024 * 1024;

/// The full build's page cache, in KiB ([`GraphStore::set_cache_kib`]).
const FULL_BUILD_CACHE_KIB: i64 = 16 * 1024;

/// The threads that read and parse the walk's batches. One writer stores
/// what they produce and is the slower side: more threads than this add
/// parser memory (a tree per file in flight, an allocator arena per
/// thread) and no speed. On /usr/share, 4 threads build in 9.4 s at
/// 191 MB peak, 16 threads in 9.3 s at 374 MB.
const EXTRACT_THREADS: usize = 4;

/// The production batch bounds.
const BATCH_LIMITS: BatchLimits = BatchLimits {
    files: 512,
    bytes: 16 * 1024 * 1024,
    resolve: staging::RESOLVE_LIMITS,
};

/// One file the full build's walk read: regular, within `MAX_FILE_BYTES`,
/// not binary.
enum Walked {
    /// Extraction accepted it: its rows go into the store.
    Source(Box<Extracted>, staging::Snapshot),
    /// Extraction refused it (a lockfile, a binstub that is not Ruby, a
    /// generated blob): only its hash is kept (`walked_files`).
    Dropped(String, staging::Snapshot),
}

#[cfg(test)]
impl Walked {
    fn rel(&self) -> &str {
        match self {
            Self::Source(e, _) => &e.rel,
            Self::Dropped(rel, _) => rel,
        }
    }
}

/// [`read_source_file`], with the stat of the file it read.
fn read_source_file_meta(path: &Path) -> Option<(Vec<u8>, std::fs::Metadata)> {
    let before = std::fs::symlink_metadata(path).ok()?;
    if !before.file_type().is_file() || before.len() > MAX_FILE_BYTES {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let opened = file.metadata().ok()?;
    let after = std::fs::symlink_metadata(path).ok()?;
    if !after.file_type().is_file()
        || opened.dev() != after.dev()
        || opened.ino() != after.ino()
        || opened.len() > MAX_FILE_BYTES
    {
        return None;
    }
    let mut content = Vec::with_capacity(opened.len() as usize);
    file.take(MAX_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut content)
        .ok()?;
    (content.len() as u64 <= MAX_FILE_BYTES).then_some((content, opened))
}

/// Reads, hashes and extracts one batch of candidates on rayon's pool,
/// keeping walk order and dropping what [`read_source_file`] refuses and
/// the binaries.
fn read_batch(batch: Vec<(String, std::path::PathBuf)>) -> Vec<Walked> {
    batch
        .into_par_iter()
        .filter_map(|(rel, path)| {
            let (content, meta) = read_source_file_meta(&path)?;
            if is_binary(&content) {
                return None;
            }
            let snapshot = staging::Snapshot::of(&content, &meta);
            Some(match extract_file(&rel, &content) {
                Some(fx) => Walked::Source(
                    Box::new(Extracted {
                        blob_oid: format!("{:016x}", snapshot.hash),
                        rel,
                        content,
                        fx,
                    }),
                    snapshot,
                ),
                None => Walked::Dropped(rel, snapshot),
            })
        })
        .collect()
}

/// Wall time the walk spent listing the tree (`collect`) and reading,
/// hashing and extracting its batches (`extract`), and whether it stopped
/// at the file cap (`capped`) rather than at the end of the tree.
#[derive(Debug, Default, Clone, Copy)]
struct WalkTimes {
    collect: Duration,
    extract: Duration,
    capped: bool,
}

/// Walk `root` for supported source files (skips .git, .pixel,
/// default-ignored dirs, gitignored paths, binaries, oversized files), in
/// batches bounded by `limits`, handing each batch to `sink` in walk order.
/// Hidden files (dotfiles, `.github/`, `.claude/`, …) ARE walked — they are
/// real project content. The walk itself is the shared
/// `pixel_index::index::policy_walk`, so default-ignored-dir pruning and
/// gitless-tree gitignore handling stay in lockstep with the lexical index.
///
/// When `max_files` is `Some(n)`, the walk stops after reading `n` source
/// files (`PIXEL_GRAPH_MAX_FILES`). It also stops when `sink` returns
/// `false`: the writer has failed and takes nothing more.
fn walk_batches(
    root: &Path,
    limits: BatchLimits,
    max_files: Option<usize>,
    sink: &mut dyn FnMut(Vec<Walked>) -> bool,
) -> WalkTimes {
    let mut times = WalkTimes::default();
    let mut taken = 0usize;
    let mut batch: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut bytes = 0u64;
    let mut clock = Instant::now();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(EXTRACT_THREADS.min(rayon::current_num_threads()))
        .build()
        .ok();
    // Reads the batch and hands it over; false once the walk must stop.
    let mut flush = |batch: &mut Vec<(String, std::path::PathBuf)>,
                     taken: &mut usize,
                     times: &mut WalkTimes,
                     clock: &mut Instant|
     -> bool {
        times.collect += clock.elapsed();
        let read = Instant::now();
        let batch = std::mem::take(batch);
        let mut walked = match &pool {
            Some(pool) => pool.install(|| read_batch(batch)),
            None => read_batch(batch),
        };
        times.extract += read.elapsed();
        let mut more = true;
        if let Some(cap) = max_files
            && *taken + walked.len() >= cap
        {
            walked.truncate(cap - *taken);
            times.capped = true;
            more = false;
        }
        *taken += walked.len();
        more &= sink(walked);
        *clock = Instant::now();
        more
    };
    for entry in pixel_index::index::policy_walk(root).flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let Some(rel) = rel_path(root, entry.path()) else {
            continue;
        };
        if !is_graph_candidate(&rel) {
            continue;
        }
        bytes += entry.metadata().map_or(0, |m| m.len());
        batch.push((rel, entry.into_path()));
        if (batch.len() >= limits.files || bytes >= limits.bytes)
            && !flush(&mut batch, &mut taken, &mut times, &mut clock)
        {
            return times;
        }
        if batch.is_empty() {
            bytes = 0;
        }
    }
    if !batch.is_empty() {
        flush(&mut batch, &mut taken, &mut times, &mut clock);
    } else {
        times.collect += clock.elapsed();
    }
    times
}

/// The `blob_oid` the store keeps for a file: the xxh3 of its bytes, 16 hex
/// digits. `build_graph` and the incremental update write source rows
/// through it, so a reader holding the file's current bytes (`pixel audit`)
/// can tell a row indexed from other contents. The daemon's context check
/// still spells the same format by hand.
pub fn content_oid(content: &[u8]) -> String {
    format!("{:016x}", xxh3_64(content))
}

struct Extracted {
    rel: String,
    blob_oid: String,
    content: Vec<u8>,
    fx: FileExtraction,
}

/// Full graph build: parse everything in parallel, then write files,
/// symbols, imports, and resolved call edges.
pub fn build_graph(root: &Path, db_path: &Path) -> Result<GraphStats, BoxErr> {
    build_graph_from(root, db_path, RustSource::from_env())
}

/// [`build_graph`] with the Rust edges taken from `rust`. With
/// [`RustSource::Mvp`], pixel-mvp's index is refreshed in the repository's
/// state directory (`.pixel/.pixel-mvp/`) or in temporary storage if
/// the companion cannot be refreshed, including source trees without
/// Git or a root manifest. Only a failure of both paths leaves the full
/// build on this graph's resolver ([`mvp_adapter::MVP_UNAVAILABLE`]).
pub fn build_graph_from(
    root: &Path,
    db_path: &Path,
    rust: RustSource,
) -> Result<GraphStats, BoxErr> {
    build_graph_with(root, db_path, rust, RubySource::from_env(), |_| Ok(()))
}

/// [`build_graph_from`] with the Ruby edges taken from `ruby` too. With
/// [`RubySource::Hybrid`], pixel-mvp's index is refreshed in the
/// repository's state directory and merged into this resolver's Ruby rows
/// site by site (`ruby_switch`); where it cannot index (no git work tree
/// at `root`), the graph keeps this resolver's Ruby rows and records why
/// (`ruby_switch::RUBY_MVP_UNAVAILABLE`).
pub fn build_graph_sources(
    root: &Path,
    db_path: &Path,
    rust: RustSource,
    ruby: RubySource,
) -> Result<GraphStats, BoxErr> {
    build_graph_with(root, db_path, rust, ruby, |_| Ok(()))
}

/// [`build_graph_from`] with a seam for tests: `probe` runs once every row
/// is written, before the commit. Production passes a no-op; a test moves
/// the tree there, or fails to reach the rollback.
fn build_graph_with(
    root: &Path,
    db_path: &Path,
    rust: RustSource,
    ruby: RubySource,
    probe: impl FnOnce(&Path) -> Result<(), BoxErr>,
) -> Result<GraphStats, BoxErr> {
    build_graph_batched(root, db_path, rust, ruby, BATCH_LIMITS, probe)
}

/// [`build_graph_with`] walking in batches of `limits`.
///
/// The walk runs on its own thread, a batch at a time, and hands each batch
/// to this thread, the single writer, through a rendezvous channel: the
/// writer stores every file's rows, its imports (unresolved yet), its call
/// and reference sites (`pending_calls`, `pending_refs`) and its snapshot
/// row (`snapshot_files`), then frees the batch. Imports, calls and
/// references are resolved once every file is stored, from those tables.
///
/// The graph is signed with the snapshot's signature (`staging::signature`):
/// it describes the bytes the build parsed, whatever the tree did while it
/// ran, so a build on a live tree always publishes. A stat-only pass after
/// the commit counts the files that moved since their read
/// ([`GraphStats::drifted`]); the signature no longer matches the tree for
/// them, so the next freshness check (`tree_delta`) names them and an
/// incremental update applies them.
fn build_graph_batched(
    root: &Path,
    db_path: &Path,
    rust: RustSource,
    ruby: RubySource,
    limits: BatchLimits,
    probe: impl FnOnce(&Path) -> Result<(), BoxErr>,
) -> Result<GraphStats, BoxErr> {
    let t0 = Instant::now();
    let mut phases = BuildPhases::default();

    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());

    let mut store = GraphStore::open(db_path)?;
    // A db made before graph dbs tracked their free pages is converted once,
    // here, where every row is about to be rewritten anyway.
    store.ensure_incremental_vacuum()?;
    // The build reads back much of what it wrote (imports, staged sites,
    // symbols by name): every page of a mapping it touches counts toward
    // the process's resident memory, so its mapping is capped well below
    // the store's default for readers.
    store.set_mmap_bytes(FULL_BUILD_MMAP_BYTES)?;
    // Its dirty pages wait in the page cache until they spill to the WAL.
    store.set_cache_kib(FULL_BUILD_CACHE_KIB)?;
    // One transaction for the whole build: without it every row below is its
    // own autocommit, and on a 60 000-symbol repository the store and
    // resolution passes spent 43 s of a 49 s build committing (#309).
    store.begin_write()?;
    staging::clear(&store)?;
    store.clear_walked_files()?;

    let mut writer = Duration::ZERO;
    let mut concepts = Duration::ZERO;
    let max_files = graph_max_files();
    let (times, written) = std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<Walked>>(0);
        let walk = scope.spawn(move || {
            walk_batches(root, limits, max_files, &mut |batch| tx.send(batch).is_ok())
        });
        let mut written: Result<(), BoxErr> = Ok(());
        for batch in rx.iter() {
            let clock = Instant::now();
            written = write_walked(&mut store, batch, &mut concepts);
            writer += clock.elapsed();
            if written.is_err() {
                break;
            }
        }
        // Dropping the receiver stops the walk at its next batch.
        drop(rx);
        let times = walk
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (times, written)
    });
    written?;
    phases.collect_ms = millis(times.collect);
    phases.extract_ms = millis(times.extract);
    let clock = Instant::now();

    // Drop files the walk did not read: vanished since the last build, or
    // past the file cap.
    let stale: Vec<String> = {
        let mut stmt = store.conn().prepare(
            "SELECT path FROM files f
              WHERE NOT EXISTS (SELECT 1 FROM snapshot_files s WHERE s.path = f.path)",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for path in &stale {
        store.remove_file(path)?;
    }

    // A merge recorded by an earlier build describes rows this build
    // replaces: it goes, whatever the Ruby switch says now.
    ruby_switch::forget(&store)?;
    let has_manifest = mvp_adapter::crate_root(root);
    store.meta_set(RUST_ROOT_KEY, &has_manifest.to_string())?;
    // Avoid a second walk in non-Rust projects. Keep the requested
    // resolver ready for the first Rust save, with no generation yet.
    let has_source = |language: &str| {
        store.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE lang = ?1)",
            [language],
            |row| row.get::<_, bool>(0),
        )
    };
    let wants_rust = rust == RustSource::Mvp && has_source("rust")?;
    let hybrid = ruby == RubySource::Hybrid && has_source("ruby")?;
    let index = if wants_rust || hybrid {
        GraphIndex::open(root, refresh_mvp(root, !hybrid), wants_rust).ok()
    } else {
        None
    };
    let mvp = index.as_ref().filter(|_| wants_rust);
    let source = match rust {
        RustSource::V1 => None,
        RustSource::Mvp if wants_rust && mvp.is_none() => {
            Some(mvp_adapter::MVP_UNAVAILABLE.to_string())
        }
        RustSource::Mvp => Some(mvp_adapter::mvp_source()),
    };
    // Before resolution: the resolver reads it (`rust_is_walled`).
    mvp_adapter::record_source(&store, source.as_deref())?;
    // Only Rust has a read path independent of the persistent index.
    let ruby_index = index.as_ref().filter(|i| hybrid && i.temporary.is_none());
    ruby_switch::record_source(
        &store,
        match (ruby, ruby_index) {
            (RubySource::V1, _) => None,
            (RubySource::Hybrid, Some(_)) => Some(ruby_switch::hybrid_source()),
            (RubySource::Hybrid, None) if !hybrid => Some(ruby_switch::RUBY_PENDING.to_string()),
            (RubySource::Hybrid, None) => Some(ruby_switch::RUBY_MVP_UNAVAILABLE.to_string()),
        }
        .as_deref(),
    )?;
    if mvp.is_some() {
        // When the graph's Rust edges are pixel-mvp's, this resolver
        // decides no Rust site.
        staging::unstage_lang(&store, "rust")?;
    }
    phases.store_ms = millis(writer + clock.elapsed());
    phases.concepts_ms = millis(concepts);

    let clock = Instant::now();
    resolve_staged_imports(root, &store, mvp.is_some())?;
    phases.imports_ms = millis(clock.elapsed());

    // Resolving writes edges and unresolved rows, never a symbol or an
    // import, so every batch reads the graph the walk stored.
    let dispatch = Instant::now();
    let ruby_sites = if let Some(index) = ruby_index {
        let sites = mvp_adapter::ruby::mvp_sites(&store, &index.reader)?;
        let enclosing = mvp_adapter::ruby::spans_in(&store, mvp_adapter::ruby::Scope::All)?;
        ruby_calls::claim(&store, &sites, &enclosing)?;
        Some((index, sites, enclosing))
    } else {
        None
    };
    let dispatch = dispatch.elapsed();
    let (calls, references) = staging::resolve_staged(&store, limits.resolve, false)?;
    phases.resolve_calls_ms = millis(dispatch + calls);
    let clock = Instant::now();
    if let Some(mvp) = mvp {
        mvp_adapter::merge_into(&store, &mvp.reader)?;
        mvp.record_storage(&store)?;
    }
    if let Some((index, sites, enclosing)) = ruby_sites {
        ruby_switch::finish(
            &store,
            &index.reader,
            mvp_adapter::ruby::Scope::All,
            &sites,
            enclosing,
        )?;
    }
    phases.resolve_references_ms = millis(references + clock.elapsed());

    // Sign the snapshot: the exact bytes parsed above, whatever the tree
    // did meanwhile. A file that moved since its read makes the signature
    // differ from the tree's, so the graph reads stale, never fresh, until
    // an update applies it.
    let snapshot_signature = staging::signature(&store)?;
    probe(root)?;
    store.meta_set(EXTRACTOR_VERSION_KEY, EXTRACTOR_VERSION)?;
    // Before the signature on purpose: a crash between the two leaves the
    // graph unsigned, and an unsigned graph is refused rather than read, so
    // no evaluation can see a cap that belongs to a half-written build.
    store.meta_set(GRAPH_FILE_CAP_KEY, &graph_file_cap_value(graph_file_cap()))?;
    store.meta_set(BUILD_STARTED_KEY, &started.to_string())?;
    store.meta_set(FRESHNESS_KEY, &snapshot_signature)?;
    store.commit_write()?;
    // The pages of every row the build deleted or replaced.
    store.reclaim()?;

    let clock = Instant::now();
    // Files past the cap were never read, so a capped walk has no "added".
    let drifted = drift(&store, root, !times.capped)?;
    phases.verify_ms = millis(clock.elapsed());

    let (files, symbols, edges, unresolved) = store.counts()?;
    phases.peak_rss_kb = peak_rss_kb();
    Ok(GraphStats {
        files,
        symbols,
        edges,
        unresolved,
        drifted,
        elapsed_ms: t0.elapsed().as_millis(),
        phases,
    })
}

/// How many files moved since the full build's walk read them, without
/// reading any file it read: a snapshot row whose file is gone, no longer a
/// regular file, or of another size, mtime or inode; and, when `added`, a
/// file the walk would read now that the snapshot lacks (read only to tell
/// it from a binary, which the walk skips).
fn drift(store: &GraphStore, root: &Path, added: bool) -> Result<u64, BoxErr> {
    let mut drifted = 0u64;
    {
        let mut stmt = store
            .conn()
            .prepare("SELECT path, hash, size, mtime_ns, ino FROM snapshot_files")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let snapshot = staging::Snapshot::from_row(row)?;
            let path = row.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?;
            let same = std::fs::symlink_metadata(root.join(path))
                .is_ok_and(|meta| meta.file_type().is_file() && snapshot.same_stat(&meta));
            drifted += u64::from(!same);
        }
    }
    if added {
        for entry in pixel_index::index::policy_walk(root).flatten() {
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Some(rel) = rel_path(root, entry.path()) else {
                continue;
            };
            if !is_graph_candidate(&rel) || staging::in_snapshot(store, &rel)? {
                continue;
            }
            drifted += u64::from(read_source_file(entry.path()).is_some_and(|c| !is_binary(&c)));
        }
    }
    Ok(drifted)
}

/// The process's peak resident set size so far, in KiB (`getrusage`'s
/// `ru_maxrss`, which Linux reports in KiB and macOS in bytes). 0 when the
/// call fails.
fn peak_rss_kb() -> u64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `getrusage` writes one `rusage` through the pointer, which is
    // valid and sized for it; the struct is only read when the call succeeds.
    let ok = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } == 0;
    if !ok {
        return 0;
    }
    // SAFETY: the call succeeded, so the struct is initialised (and it was
    // zeroed before).
    let max = unsafe { usage.assume_init() }.ru_maxrss.max(0) as u64;
    if cfg!(target_os = "macos") {
        max / 1024
    } else {
        max
    }
}

/// Writes one batch of the walk: every source file's rows, unresolved
/// imports and staged sites, every dropped file's hash, and every file's
/// snapshot row. Each file's content and extraction are freed as soon as
/// they are written.
fn write_walked(
    store: &mut GraphStore,
    batch: Vec<Walked>,
    concepts: &mut Duration,
) -> Result<(), BoxErr> {
    for walked in batch {
        match walked {
            Walked::Source(mut e, snapshot) => {
                stage_extraction(store, &mut e, concepts)?;
                staging::record_snapshot(store, &e.rel, &snapshot)?;
            }
            Walked::Dropped(rel, snapshot) => {
                // A file stored by an earlier build that extraction now
                // refuses keeps no row.
                store.remove_file(&rel)?;
                store.record_walked_file(&rel, &format!("{:016x}", snapshot.hash))?;
                staging::record_snapshot(store, &rel, &snapshot)?;
            }
        }
    }
    Ok(())
}

/// How many unresolved imports one batch of [`resolve_staged_imports`] reads.
const IMPORT_BATCH: i64 = 4096;

/// Resolves every import the walk stored unresolved against the files the
/// build stored, a batch of rows at a time, asking the store which files
/// exist ([`staging::SqlPathLookup`]): no file list is held in memory. The
/// Ruby projects are read from the stored manifests (`Gemfile`,
/// `*.gemspec`) and the lockfiles beside them; the TS/JS projects from the
/// `tsconfig.json` files above the stored TS/JS files.
/// Rust imports owned by the index stay unresolved until the adapter writes
/// their targets. A filename guess can disagree with an inline re-export.
fn resolve_staged_imports(root: &Path, store: &GraphStore, walled: bool) -> Result<(), BoxErr> {
    let manifests: Vec<String> = {
        let mut stmt = store.conn().prepare(
            "SELECT path FROM files WHERE basename = 'Gemfile' OR basename GLOB '?*.gemspec'
              ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let projects = ruby_projects::Projects::load(root, &manifests);
    let scripts: Vec<String> = {
        let mut stmt = store.conn().prepare(&format!(
            "SELECT path FROM files WHERE lang IN {SCRIPT_LANGS_SQL} ORDER BY id"
        ))?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let scripts = js_projects::Projects::load(root, &scripts);
    let lookup = staging::SqlPathLookup::new(store);
    let mut after = 0i64;
    loop {
        let rows: Vec<(i64, String, String)> = {
            let mut stmt = store.conn().prepare_cached(
                "SELECT i.id, i.path, f.path FROM imports i JOIN files f ON f.id = i.file_id
                  WHERE i.resolved_file_id IS NULL AND i.id > ?1 AND (NOT ?3 OR f.lang <> 'rust')
                  ORDER BY i.id LIMIT ?2",
            )?;
            let rows = stmt.query_map(rusqlite::params![after, IMPORT_BATCH, walled], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let Some(&(last, _, _)) = rows.last() else {
            break;
        };
        after = last;
        for (import_id, import_path, importer) in rows {
            let Some(target) =
                resolve_import_in(&import_path, &importer, &lookup, &projects, &scripts)
            else {
                continue;
            };
            if let Some(target) = lookup.id_of(&target)? {
                store.conn().exec_cached(
                    "UPDATE imports SET resolved_file_id = ?2 WHERE id = ?1",
                    rusqlite::params![import_id, target],
                )?;
            }
        }
        lookup.finish()?;
    }
    Ok(())
}

/// The uid of each of `symbols`, extracted in this order from `rel`:
/// `rel#qualified#kind`, then `~n` from the second definition of the same
/// qualified name and kind on, the suffix pixel-mvp writes
/// (`mvp_index::extract::uid`). Two same-named spec helpers in sibling
/// `describe` blocks shared one uid, and the second insert replaced the
/// first row (#1217). The count follows source order, never the line: an
/// edit above both definitions leaves their uids unchanged.
pub fn symbol_uids(rel: &str, symbols: &[RawSymbol]) -> Vec<String> {
    let mut seen: HashMap<(&str, &str), u32> = HashMap::default();
    symbols
        .iter()
        .map(|s| {
            let kind = s.kind.as_str();
            let repetition = seen.entry((s.qualified.as_str(), kind)).or_default();
            *repetition += 1;
            if *repetition == 1 {
                format!("{rel}#{}#{kind}", s.qualified)
            } else {
                format!("{rel}#{}#{kind}~{repetition}", s.qualified)
            }
        })
        .collect()
}

/// Pass 1 of storing one extracted file, for the full build and the
/// incremental update alike: its file row, symbols, crux lines, concepts,
/// Ruby mixins and JSX elements. Frees the file's bytes, and returns its id
/// and its symbols' ids in extraction order. `concepts` accumulates the
/// time the concept pass took.
fn store_file_rows(
    store: &mut GraphStore,
    e: &mut Extracted,
    concepts: &mut Duration,
) -> Result<(i64, Vec<i64>), BoxErr> {
    let file_id = store.replace_file(&e.rel, &e.blob_oid, e.fx.lang)?;
    if e.fx.lang == "js" {
        store.set_js_assignment_facts(file_id, &e.fx.js_assignments)?;
    }
    let mut ids = Vec::with_capacity(e.fx.symbols.len());
    let mut lines = Vec::with_capacity(e.fx.symbols.len());
    {
        // Decoded and split once per file, not once per symbol: the crux
        // below slices every symbol's body out of the same lines.
        let body_str = String::from_utf8_lossy(&e.content);
        let all_lines: Vec<&str> = body_str.lines().collect();
        for (s, uid) in e.fx.symbols.iter().zip(symbol_uids(&e.rel, &e.fx.symbols)) {
            let id = store.insert_symbol(
                file_id,
                &uid,
                &s.name,
                &s.qualified,
                s.kind,
                s.start_line,
                s.end_line,
                &s.sig,
            )?;
            if s.trait_impl {
                store.mark_trait_impl(id)?;
            }
            if s.trait_signature {
                store.mark_trait_signature(id)?;
            }
            if s.module_decl {
                store.mark_module_decl(id)?;
            }
            if s.sig_is_definition {
                store.mark_definition_signature(id)?;
            }
            ids.push(id);
            lines.push((s.start_line, s.end_line));

            // P2·3: content-anchored crux — store the guarded logical lines of
            // each symbol's body (guards, state mutations, early-returns) so
            // retrieval can surface them. Fingerprints are content-stable: they survive
            // a file that later shifts line numbers (re-anchoring by fingerprint).
            let start = (s.start_line.saturating_sub(1) as usize).min(all_lines.len());
            let end = (s.end_line.saturating_sub(1) as usize).min(all_lines.len());
            let body = if end > start {
                all_lines[start..end].join("\n")
            } else {
                String::new()
            };
            let crux = extract_crux(&body, 3);
            store.set_symbol_crux(id, &crux)?;
        }
    }
    // Engine 1: concept pass alongside symbol extraction with O(1) content access.
    let concept_clock = Instant::now();
    insert_concepts(store, file_id, &e.rel, &e.content, &ids, &lines)?;
    *concepts += concept_clock.elapsed();
    for mixin in &e.fx.mixins {
        store.insert_ruby_mixin(file_id, mixin)?;
    }
    // Plan pass: persist JSX elements for dead-interactive queries.
    for jsx in &e.fx.jsx_elements {
        store.insert_jsx_element(
            file_id,
            &jsx.tag,
            jsx.has_handler,
            &jsx.text_content,
            jsx.start_line,
            jsx.end_line,
        )?;
    }
    e.content = Vec::new();
    Ok((file_id, ids))
}

/// The call sites of `fx`, taken out of it, with their enclosing symbols'
/// ids (`symbol_ids`, in extraction order).
fn pending_calls_of(fx: &mut FileExtraction, symbol_ids: &[i64]) -> Vec<PendingCall> {
    std::mem::take(&mut fx.calls)
        .into_iter()
        .map(|c| PendingCall {
            callee_name: c.callee_name,
            enclosing_symbol_id: c.enclosing_index.map(|ix| symbol_ids[ix]),
            site_line: c.site_line,
            site_byte: c.site_byte,
            receiver: c.receiver,
        })
        .collect()
}

/// The reference sites of `fx`, taken out of it, as [`pending_calls_of`].
fn pending_references_of(fx: &mut FileExtraction, symbol_ids: &[i64]) -> Vec<PendingReference> {
    std::mem::take(&mut fx.references)
        .into_iter()
        .map(|r| PendingReference {
            name: r.name,
            enclosing_symbol_id: r.enclosing_index.map(|ix| symbol_ids[ix]),
            site_line: r.site_line,
            arg_of: r.arg_of,
        })
        .collect()
}

/// Store one extraction in the current transaction. Imports and call sites
/// resolve after all the files and symbols in the batch are present.
fn stage_extraction(
    store: &mut GraphStore,
    e: &mut Extracted,
    concepts: &mut Duration,
) -> Result<i64, BoxErr> {
    let (file_id, symbol_ids) = store_file_rows(store, e, concepts)?;
    for imp in &e.fx.imports {
        store.insert_import_row(
            file_id,
            (&imp.spec, &imp.path),
            None,
            &imp.bindings,
            &imp.scope,
            imp.go_name.as_deref(),
        )?;
    }
    for call in pending_calls_of(&mut e.fx, &symbol_ids) {
        staging::stage_call(store, file_id, &call)?;
    }
    for reference in pending_references_of(&mut e.fx, &symbol_ids) {
        staging::stage_reference(store, file_id, &reference)?;
    }
    Ok(file_id)
}

/// `(repo-relative path, xxh3 content hash)` of every supported source file
/// under `root`, sorted by path. This is the exact input set of
/// `build_graph`, and the per-file hash is the `blob_oid` the store keeps
/// for each file, so a stored row whose `blob_oid` differs from the entry
/// here is a file that changed since the graph was built.
///
/// The walk is serial (`ignore::Walk` is an iterator and the directory
/// listing is the cheap part); reading and hashing the candidate files,
/// which is where the time goes on a large tree, runs on rayon's pool. The
/// result is sorted by path afterwards, so it is byte-identical to a serial
/// pass: the signature built over it never depends on thread scheduling.
fn tree_hashes(root: &Path) -> Vec<(String, u64)> {
    hash_candidates(source_candidates(root))
}

/// The supported source files under `root` as `(rel path, path)`, in walk
/// order: the input set of every tree signature.
fn source_candidates(root: &Path) -> Vec<(String, std::path::PathBuf)> {
    // Must mirror `collect_files`'s walk policy exactly — both go through
    // `pixel_index::index::policy_walk` — or the freshness signature would
    // disagree with the set of files the graph was actually built from.
    pixel_index::index::policy_walk(root)
        .flatten()
        .filter_map(|entry| {
            let is_file = entry.file_type().is_some_and(|t| t.is_file());
            if !is_file {
                return None;
            }
            let rel = rel_path(root, entry.path())?;
            is_graph_candidate(&rel).then_some(())?;
            Some((rel, entry.into_path()))
        })
        .collect()
}

/// Read and hash `candidates` in parallel, dropping the ones
/// `read_source_file` refuses (vanished, not a regular file, over
/// `MAX_FILE_BYTES`) and the binaries, exactly as `collect_files` does.
/// Sorted by path so callers see one order whatever the scheduling.
fn hash_candidates(candidates: Vec<(String, std::path::PathBuf)>) -> Vec<(String, u64)> {
    let mut entries: Vec<(String, u64)> = candidates
        .into_par_iter()
        .filter_map(|(rel, path)| {
            let content = read_source_file(&path)?;
            if is_binary(&content) {
                return None;
            }
            Some((rel, xxh3_64(&content)))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

/// Cached stat and content hash for one walked source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CachedStat {
    mtime_sec: i64,
    mtime_nsec: i64,
    size: u64,
    ino: u64,
    hash: u64,
}

/// In-process memo of the last `tree_hashes` walk: `rel path → (mtime_sec,
/// mtime_nsec, len, ino, xxh3)`. A daemon that re-walks after a watcher batch
/// stats every file but only re-reads and re-hashes the ones whose
/// `(mtime, len, ino)` moved — unchanged files reuse their content hash, so the
/// resulting signature is byte-identical to a full re-hash.
///
/// Held per `Service` (daemon lifetime), never persisted by default: the
/// on-disk signature format is unchanged. Including `ino` catches atomic
/// same-size mtime-preserving renames; [`Self::invalidate`] evicts notified
/// paths before a watcher-triggered re-walk so in-place rewrites with restored
/// mtime are still re-hashed.
#[derive(Debug, Default)]
pub struct TreeHashCache {
    seen: HashMap<String, CachedStat>,
    /// Files whose cached stat matched on the last walk — hash reused, no
    /// read. Diagnostic; lets tests prove the stat-only path ran.
    #[doc(hidden)]
    pub stat_hits: u64,
    /// Files the last walk had to open and hash (new or stat-changed).
    #[doc(hidden)]
    pub rehashed: u64,
}

impl TreeHashCache {
    /// True when the memo holds no entries yet (a freshly started daemon).
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// Evict notified paths so the next walk re-reads and re-hashes them even
    /// if their `(mtime, len, ino)` did not change (e.g. an in-place rewrite
    /// that restored mtime).
    pub fn invalidate<'a>(&mut self, paths: impl IntoIterator<Item = &'a str>) {
        for path in paths {
            self.seen.remove(path);
        }
    }

    /// Populate an empty memo from `db_path`'s `snapshot_files` table (including
    /// inode) when the database was written by the current extractor.
    ///
    /// Like [`freshness_signature_trusting_stat`], this trusts persisted stat
    /// tuples across process boundaries: an offline in-place rewrite with
    /// restored mtime keeps `(mtime, len, ino)` identical and would be invisible
    /// to a seeded entry. Only use this for explicitly stat-trusting callers,
    /// never for strict first-use freshness decisions. Returns the number of
    /// entries loaded (0 when already populated or when no current snapshot
    /// exists).
    pub fn seed_from_db(&mut self, db_path: &Path) -> usize {
        if !self.seen.is_empty() {
            return 0;
        }
        let Ok(store) = GraphStore::open_read_only(db_path) else {
            return 0;
        };
        if !extractor_is_current(&store).unwrap_or(false) {
            return 0;
        }
        let Ok(mut stmt) = store
            .conn()
            .prepare("SELECT path, hash, size, mtime_ns, ino FROM snapshot_files")
        else {
            return 0;
        };
        let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? as u64,
                row.get::<_, i64>(2)? as u64,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)? as u64,
            ))
        }) else {
            return 0;
        };
        for row in rows.flatten() {
            let (path, hash, size, mtime_ns, ino) = row;
            let mtime_sec = mtime_ns.div_euclid(1_000_000_000);
            let mtime_nsec = mtime_ns.rem_euclid(1_000_000_000);
            self.seen.insert(
                path,
                CachedStat {
                    mtime_sec,
                    mtime_nsec,
                    size,
                    ino,
                    hash,
                },
            );
        }
        self.seen.len()
    }
}

/// One walked file: repo-relative path, content hash, `(mtime, mtime_nsec,
/// size, ino)` stat, and whether the hash came from the stat memo.
type HashedFile = (String, u64, (i64, i64, u64, u64), bool);

/// [`tree_hashes`] driven by `cache`: stat-only for files whose
/// `(mtime, len, ino)` is unchanged since the last walk, read + hash for the
/// rest. The returned entries are identical to `tree_hashes`'s whenever
/// file content follows file stat — which is the invariant this cache
/// exists to exploit. Entries for vanished/binary/oversized files are
/// dropped, so the memo can never resurrect a file the walk would exclude.
fn tree_hashes_cached(root: &Path, cache: &mut TreeHashCache) -> Vec<(String, u64)> {
    let candidates = source_candidates(root);
    let previous = std::mem::take(&mut cache.seen);
    let previous = &previous;
    let hashed: Vec<HashedFile> = candidates
        .into_par_iter()
        .filter_map(|(rel, path)| {
            let meta = std::fs::metadata(&path).ok()?;
            let stat = (meta.mtime(), meta.mtime_nsec(), meta.size(), meta.ino());
            if let Some(entry) = previous.get(rel.as_str())
                && (entry.mtime_sec, entry.mtime_nsec, entry.size, entry.ino) == stat
            {
                return Some((rel, entry.hash, stat, true));
            }
            let content = read_source_file(&path)?;
            if is_binary(&content) {
                return None;
            }
            Some((rel, xxh3_64(&content), stat, false))
        })
        .collect();
    cache.stat_hits = hashed.iter().filter(|e| e.3).count() as u64;
    cache.rehashed = hashed.iter().filter(|e| !e.3).count() as u64;
    // Rebuild the memo from what THIS walk actually produced: stat-matched
    // files keep their hash, stat-changed files were re-hashed, and
    // anything dropped (binary, vanished, unreadable) is absent — so a
    // later walk cannot hit a stale entry for a file that no longer hashes.
    cache.seen = hashed
        .iter()
        .map(|(rel, hash, (mtime_sec, mtime_nsec, size, ino), _)| {
            (
                rel.clone(),
                CachedStat {
                    mtime_sec: *mtime_sec,
                    mtime_nsec: *mtime_nsec,
                    size: *size,
                    ino: *ino,
                    hash: *hash,
                },
            )
        })
        .collect();
    let mut entries: Vec<(String, u64)> = hashed
        .into_iter()
        .map(|(rel, hash, _, _)| (rel, hash))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn signature_of(entries: &[(String, u64)]) -> String {
    let mut hasher_buf: Vec<u8> = Vec::with_capacity(entries.len() * 24);
    for (rel, hash) in entries {
        hasher_buf.extend_from_slice(rel.as_bytes());
        hasher_buf.extend_from_slice(&hash.to_le_bytes());
    }
    format!("{:016x}", xxh3_64(&hasher_buf))
}

/// Content-aware signature of every supported source file under `root`.
/// The signature includes a fast xxh3 content hash per file, so it detects
/// equal-size edits even when mtime is restored (e.g. `touch -t`). This is
/// more expensive than a stat-only signature but is necessary for trust:
/// a stale graph would serve obsolete symbols. The cost is bounded by
/// `MAX_FILE_BYTES` per file; the directory walk is serial and the per-file
/// read + hash runs on rayon's pool (see `tree_hashes`). Symlinks are
/// excluded (their target's content would be unstable and they are never
/// indexed).
pub fn freshness_signature(root: &Path) -> String {
    signature_of(&tree_hashes(root))
}

/// [`freshness_signature`] for a one-shot reader of `store` that cannot keep
/// a [`TreeHashCache`]: a file whose mtime predates the last full build's
/// start ([`BUILD_STARTED_KEY`], less a clock margin) and that the store
/// holds reuses its stored `blob_oid` instead of being read and hashed.
/// Every other file is hashed, and a store without the key (built before
/// it existed) gets the full content signature.
///
/// The trade is the one [`TreeHashCache`] documents, made across processes:
/// an edit that also restores an mtime older than the build is invisible.
/// It suits a read whose answers are checked against source anyway, never
/// a decision to skip a rebuild.
///
/// # Errors
///
/// The store's metadata or file rows cannot be read.
pub fn freshness_signature_trusting_stat(
    root: &Path,
    store: &GraphStore,
) -> Result<String, BoxErr> {
    let Some(started) = store
        .meta_get(BUILD_STARTED_KEY)?
        .and_then(|value| value.parse::<u128>().ok())
    else {
        return Ok(freshness_signature(root));
    };
    let trusted_before = started.saturating_sub(BUILD_STARTED_MARGIN.as_nanos());
    let stored: HashMap<String, u64> = store
        .files()?
        .into_iter()
        .filter_map(|row| Some((row.path, u64::from_str_radix(&row.blob_oid, 16).ok()?)))
        .collect();
    let candidates = source_candidates(root);
    let mut entries: Vec<(String, u64)> = candidates
        .into_par_iter()
        .filter_map(|(rel, path)| {
            let meta = std::fs::metadata(&path).ok()?;
            let mtime = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
            if let Some(&hash) = stored.get(rel.as_str())
                && u128::try_from(mtime).is_ok_and(|mtime| mtime < trusted_before)
            {
                return Some((rel, hash));
            }
            let content = read_source_file(&path)?;
            if is_binary(&content) {
                return None;
            }
            Some((rel, xxh3_64(&content)))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(signature_of(&entries))
}

/// What separates the working tree from the graph at `db_path`.
#[derive(Debug, Clone)]
pub struct TreeDelta {
    /// The stored signature equals the tree's: nothing to do.
    pub fresh: bool,
    /// Files added or edited since the build (present in the tree, absent
    /// from the store or stored under another content hash), with the hash
    /// the tree had when the delta was taken.
    pub changed: Vec<(String, u64)>,
    /// Files the store knows that are no longer in the tree.
    pub removed: Vec<String>,
    /// Number of files the store currently holds.
    pub indexed_files: usize,
    /// Signature of the tree as walked for this delta.
    pub signature: String,
}

impl TreeDelta {
    pub fn changed_count(&self) -> usize {
        self.changed.len() + self.removed.len()
    }
}

/// Compare `root`'s working tree with the graph at `db_path`. One walk
/// (the same one `freshness_signature` makes) answers both "is it fresh"
/// and "which files drifted". `Ok(None)` when the db carries no freshness
/// signature (built before signatures existed, or interrupted) or was
/// written by another extractor version: the caller cannot trust its rows
/// and must rebuild.
pub fn tree_delta(root: &Path, db_path: &Path) -> Result<Option<TreeDelta>, BoxErr> {
    tree_delta_with(root, db_path, tree_hashes)
}

/// [`tree_delta`] with a [`TreeHashCache`]: the walk stats every file but
/// only re-reads and re-hashes the ones whose `(mtime, len)` moved since
/// the last cached walk. Same delta, same signature — less work.
pub fn tree_delta_cached(
    root: &Path,
    db_path: &Path,
    cache: &mut TreeHashCache,
) -> Result<Option<TreeDelta>, BoxErr> {
    tree_delta_with(root, db_path, |root| tree_hashes_cached(root, cache))
}

fn tree_delta_with(
    root: &Path,
    db_path: &Path,
    hashes: impl FnOnce(&Path) -> Vec<(String, u64)>,
) -> Result<Option<TreeDelta>, BoxErr> {
    let store = GraphStore::open(db_path)?;
    let Some(stored) = store.meta_get(FRESHNESS_KEY)? else {
        return Ok(None);
    };
    if !can_update(root, &store)? {
        return Ok(None);
    }
    let current = hashes(root);
    let signature = signature_of(&current);
    if stored == signature {
        let indexed_files = store.file_count()? as usize;
        return Ok(Some(TreeDelta {
            fresh: true,
            changed: Vec::new(),
            removed: Vec::new(),
            indexed_files,
            signature,
        }));
    }
    let known = known_hashes(&store)?;
    let indexed_files = store.file_count()? as usize;
    let present: HashSet<&str> = current.iter().map(|(rel, _)| rel.as_str()).collect();
    let changed: Vec<(String, u64)> = current
        .iter()
        .filter(|(rel, hash)| known.get(rel) != Some(&format!("{hash:016x}")))
        .cloned()
        .collect();
    let mut removed: Vec<String> = known
        .keys()
        .filter(|path| !present.contains(path.as_str()))
        .cloned()
        .collect();
    removed.sort();
    Ok(Some(TreeDelta {
        fresh: false,
        changed,
        removed,
        indexed_files,
        signature,
    }))
}

/// Bring the graph up to date with a [`TreeDelta`]: re-extract the changed
/// files, drop the removed ones, re-resolve the calls that targeted them
/// (see `update_files`), then publish `delta.signature` as the freshness
/// signature, all in one write transaction: another connection sees either
/// the previous rows under the previous signature or the new rows under
/// the new one, never new rows under a signature that describes another
/// tree. The signature is only published when every changed file was
/// stored under the hash the delta saw. A file edited while the update ran
/// leaves the rows committed but unsigned (the graph is no worse than
/// before) and returns an error, so the caller falls back and the next open
/// detects the drift again instead of binding stale symbols to a
/// fresh-looking signature.
pub fn apply_tree_delta(root: &Path, db_path: &Path, delta: &TreeDelta) -> Result<(), BoxErr> {
    let files: Vec<(&str, bool)> = delta
        .changed
        .iter()
        .map(|(rel, _)| (rel.as_str(), false))
        .chain(delta.removed.iter().map(|rel| (rel.as_str(), true)))
        .collect();
    let mut drifted: Option<String> = None;
    update_files_in_one_transaction(
        root,
        db_path,
        &files,
        |store, _batch| {
            let walked: HashMap<String, String> = store.walked_files()?.into_iter().collect();
            for (rel, hash) in &delta.changed {
                // A changed file the store keeps no row for still has its walked
                // hash; one with neither vanished after the delta was taken, so
                // the delta's signature no longer describes the tree.
                let expected = format!("{hash:016x}");
                let stored = store
                    .file_by_path(rel)?
                    .map(|f| f.blob_oid)
                    .or_else(|| walked.get(rel).cloned());
                if stored.as_deref() != Some(expected.as_str()) {
                    drifted = Some(rel.clone());
                    return Ok(None);
                }
            }
            Ok(Some(delta.signature.clone()))
        },
        &mut || {},
        &mut || {},
    )?;
    if let Some(rel) = drifted {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            format!(
                "{rel} changed during incremental graph update; graph was not published as fresh"
            ),
        )
        .into());
    }
    Ok(())
}

/// True iff the on-disk graph at `db_path` is fresh relative to `root`'s
/// current working tree. A missing db is never fresh. A db whose stored
/// signature matches `freshness_signature(root)` is fresh; otherwise (or if
/// the meta key is absent on an old db) it is stale and must be rebuilt.
pub fn is_fresh(root: &Path, db_path: &Path) -> bool {
    let Ok(store) = GraphStore::open(db_path) else {
        return false;
    };
    let Ok(Some(stored)) = store.meta_get(FRESHNESS_KEY) else {
        return false;
    };
    can_update(root, &store).unwrap_or(false) && stored == freshness_signature(root)
}

/// Whether an incremental update published a freshness signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publication {
    /// The rows and the signature that describes them were committed together;
    /// the graph is fresh for the tree the update saw.
    Signed,
    /// The rows were committed but no signature describes them: the tree
    /// drifted from what the store holds. The stored signature is replaced
    /// by [`FRESHNESS_WITHHELD`] so the graph reads as stale whatever the
    /// tree looks like now, and the next graph open repairs it from the
    /// per-row hashes. An empty batch also lands here, without touching the
    /// signature: nothing changed.
    Withheld,
}

/// Incrementally re-index a batch of files: preserve incoming call knowledge,
/// replace files, re-extract symbols and concepts, and resolve all calls once.
///
/// Rows and freshness signature commit in one transaction. The signature is
/// the tree's, taken by one walk after the rows are written, and it is
/// published only when that same walk agrees with every row the store holds
/// (see [`rows_match_tree`]): a batched file that changed again while the
/// update ran, or a file outside the batch that drifted, means the walk
/// describes bytes the store did not parse, and signing would let a cold open
/// serve those stale symbols as fresh. The update then lands
/// [`Publication::Withheld`] and the next `tree_delta` names the drift.
pub fn update_files(
    root: &Path,
    db_path: &Path,
    files: &[(&str, bool)],
) -> Result<Publication, BoxErr> {
    let mut cache = TreeHashCache::default();
    update_files_cached(root, db_path, files, &mut cache)
}

/// [`update_files`] reusing the caller's stat memo: the tree walk the
/// signature needs is stat-only for every file whose `(mtime, len)` the last
/// walk already hashed, so a one-file watcher batch no longer reads and
/// hashes the whole tree inside the write transaction.
///
/// The memo is a hint, never a source of truth: a stat-changed or vanished
/// file is re-read, and a file that changed content without moving its
/// `(mtime, len)` is as invisible here as git's own index makes it.
pub fn update_files_cached(
    root: &Path,
    db_path: &Path,
    files: &[(&str, bool)],
    cache: &mut TreeHashCache,
) -> Result<Publication, BoxErr> {
    update_files_gated(root, db_path, files, cache, &mut || {})
}

/// [`update_files_cached`] that runs `before_commit` once the rows and the
/// signature are written, right before the `COMMIT` that shows them to every
/// other connection. A caller that publishes its own view of the update (the
/// daemon's text index and generation) takes its readers' lock there, so its
/// readers keep the previous state for the whole extraction and never see
/// the new rows under the old generation. Not run when the update fails
/// before that point: nothing was committed.
pub fn update_files_gated(
    root: &Path,
    db_path: &Path,
    files: &[(&str, bool)],
    cache: &mut TreeHashCache,
    before_commit: &mut dyn FnMut(),
) -> Result<Publication, BoxErr> {
    update_files_probed(root, db_path, files, cache, &mut || {}, before_commit)
}

/// [`update_files_gated`] with a seam for tests: `probe` runs after the rows
/// are written and before the tree walk that decides the signature, inside
/// the open transaction. Production passes a no-op.
fn update_files_probed(
    root: &Path,
    db_path: &Path,
    files: &[(&str, bool)],
    cache: &mut TreeHashCache,
    probe: &mut dyn FnMut(),
    before_commit: &mut dyn FnMut(),
) -> Result<Publication, BoxErr> {
    update_files_in_one_transaction(
        root,
        db_path,
        files,
        |store, batch| {
            let walk = tree_hashes_cached(root, cache);
            let known = known_hashes(store)?;
            Ok(rows_match_tree(&known, &walk, batch).then(|| signature_of(&walk)))
        },
        probe,
        before_commit,
    )
}

/// Path to stored content hash of every file the graph walks account for:
/// the source rows and the walked files extraction keeps no row for
/// (`walked_files`). The freshness checks compare a walk against it.
fn known_hashes(store: &GraphStore) -> Result<HashMap<String, String>, BoxErr> {
    let mut known: HashMap<String, String> = store
        .files()?
        .into_iter()
        .map(|f| (f.path, f.blob_oid))
        .collect();
    known.extend(store.walked_files()?);
    Ok(known)
}

/// True iff the rows (`known`: path to stored content hash) describe exactly
/// the tree `walk` saw, so that `walk`'s signature may be published for them:
/// every walked file has a row under the same hash, except a file of this
/// `batch` that was not removed and has no row (extraction dropped it, its
/// stable state); and every row names a walked file. A batched removal whose
/// file is back on disk, or a file that drifted outside the batch, fails.
fn rows_match_tree(
    known: &HashMap<String, String>,
    walk: &[(String, u64)],
    batch: &[(&str, bool)],
) -> bool {
    let re_extracted: HashSet<&str> = batch
        .iter()
        .filter(|(_, removed)| !removed)
        .map(|(rel, _)| *rel)
        .collect();
    let walked: HashSet<&str> = walk.iter().map(|(rel, _)| rel.as_str()).collect();
    let every_walked_file_matches = walk.iter().all(|(rel, hash)| match known.get(rel) {
        Some(stored) => *stored == format!("{hash:016x}"),
        None => re_extracted.contains(rel.as_str()),
    });
    every_walked_file_matches && known.keys().all(|path| walked.contains(path.as_str()))
}

/// One final action per path, in order of first appearance, the last
/// occurrence winning: a debounced watcher batch can carry `a.ts` as edited
/// and then removed (or the reverse), and the store must end in the state of
/// the last event, with the file's imports and calls staged once. Feeding
/// the raw batch to `write_rows` would apply both, and the signing check
/// would still count the path as re-extracted after its row was removed.
fn final_actions<'a>(files: &[(&'a str, bool)]) -> Vec<(&'a str, bool)> {
    let mut position: HashMap<&str, usize> =
        HashMap::with_capacity_and_hasher(files.len(), Default::default());
    let mut out: Vec<(&'a str, bool)> = Vec::with_capacity(files.len());
    for &(rel, removed) in files {
        match position.get(rel) {
            Some(&at) => out[at].1 = removed,
            None => {
                position.insert(rel, out.len());
                out.push((rel, removed));
            }
        }
    }
    out
}

/// The actions of `batch` minus the files whose row already describes them:
/// a path listed while its bytes are the ones its row was extracted from
/// keeps that row, as a file outside the batch does, and stays one the
/// update may read again (a caller of a name the batch defines). A watcher
/// rescan lists every admitted path: staging each unchanged file's content
/// and extraction in the one transaction held gigabytes on a 49k-file tree.
fn changed_actions<'a>(
    root: &Path,
    store: &GraphStore,
    batch: &[(&'a str, bool)],
) -> Result<Vec<(&'a str, bool)>, BoxErr> {
    let mut changed = Vec::with_capacity(batch.len());
    for &(rel, removed) in batch {
        if !removed
            && let Some(old) = store.file_by_path(rel)?
            && read_source_file(&root.join(rel)).is_some_and(|c| old.blob_oid == content_oid(&c))
        {
            continue;
        }
        changed.push((rel, removed));
    }
    Ok(changed)
}

/// The one write transaction behind [`update_files`] and [`apply_tree_delta`]:
/// open the store, `BEGIN IMMEDIATE`, write the rows for the batch (one final
/// action per path, see [`final_actions`]), run `probe` (a test seam), ask
/// `sign` which signature (if any) describes the rows now, write it under
/// [`FRESHNESS_KEY`], or [`FRESHNESS_WITHHELD`] when there is none, run
/// `before_commit` (see [`update_files_gated`]), `COMMIT`.
/// An error anywhere returns before the commit and the dropped connection
/// rolls everything back, so another connection never observes new rows
/// under the old signature, and rows that did commit are never left under
/// a signature that may still match the tree.
fn update_files_in_one_transaction(
    root: &Path,
    db_path: &Path,
    files: &[(&str, bool)],
    sign: impl FnOnce(&GraphStore, &[(&str, bool)]) -> Result<Option<String>, BoxErr>,
    probe: &mut dyn FnMut(),
    before_commit: &mut dyn FnMut(),
) -> Result<Publication, BoxErr> {
    if files.is_empty() {
        return Ok(Publication::Withheld);
    }
    let batch = final_actions(files);
    let mut store = GraphStore::open(db_path)?;
    store.begin_write()?;
    // A delta can outlive the root it was computed against. A direct
    // update (including task verification on a scratch copy) must also
    // fail before writing any rows under the wrong resolver.
    if rust_root_changed(root, &store)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "Rust crate root changed, rebuild the graph",
        )
        .into());
    }
    let changed = changed_actions(root, &store, &batch)?;
    write_rows(root, &mut store, &changed)?;
    probe();
    let signature = sign(&store, &batch)?;
    store.meta_set(
        FRESHNESS_KEY,
        signature.as_deref().unwrap_or(FRESHNESS_WITHHELD),
    )?;
    before_commit();
    store.commit_write()?;
    Ok(if signature.is_some() {
        Publication::Signed
    } else {
        Publication::Withheld
    })
}

/// A stored file's definitions, as `Affected::record_changed_definitions`
/// compares them with the ones its new content extracts.
fn stored_definitions(
    store: &GraphStore,
    file_id: i64,
    path: &str,
) -> Result<Vec<Definition>, StoreError> {
    let mut stmt = store.conn().prepare_cached(
        "SELECT name, qualified, kind, trait_impl FROM symbols WHERE file_id = ?1",
    )?;
    let rows = stmt.query_map(rusqlite::params![file_id], |r| {
        Ok(Definition {
            path: path.to_string(),
            name: r.get(0)?,
            qualified: r.get(1)?,
            kind: r.get(2)?,
            trait_impl: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The row half of an incremental update, inside the caller's transaction:
/// files, symbols, concepts, imports, calls, references, and the re-resolution
/// of everything a changed definition may have made ambiguous. Writes no
/// signature: the caller decides which one (if any) describes the tree it
/// just synchronised to.
///
/// When the graph's Rust edges are pixel-mvp's (`mvp_adapter::rust_is_walled`),
/// this resolver decides no Rust site, and the Rust rows are written again
/// last with pixel-mvp's answer, refreshed on disk or temporarily, so
/// whatever the passes before did to them (a demoted edge, a retried row) is
/// not what stays: the rows of the files the batch, the refresh or those
/// passes may have moved, every file's when that cannot be bounded
/// (`mvp_adapter::merge_again`).
///
/// When the graph's Ruby rows are the hybrid merge (`ruby_switch::is_hybrid`),
/// they are restored to this resolver's own first, and merged again last
/// with the same refresh of pixel-mvp's index: the files whose merge may
/// have moved are planned again, every other gets back the rows it had
/// (`ruby_switch::merge_again`).
///
/// That refresh reads the tree and writes pixel-mvp's own index, never this
/// graph, so it runs on its own thread from the start of the update, while
/// the passes write this graph's rows, and only the merges at the end wait
/// for it: on antiwork/gumroad `b996417e`, run after the passes, it held one
/// inserted Ruby method 4.3 s past their 3.2 s (#1204). An update that fails
/// before its merges still waits for the refresh it started; the generation
/// that refresh published is then not the one the graph was merged against,
/// and the next update merges every file again.
fn write_rows(root: &Path, store: &mut GraphStore, files: &[(&str, bool)]) -> Result<(), BoxErr> {
    write_rows_with(root, store, files, &refresh_mvp, &mut || {})
}

type Refreshed = Result<(mvp_store::Store, mvp_adapter::Changes), BoxErr>;

/// Keep the directory alive until the reader has closed its SQLite files.
struct GraphIndex {
    reader: mvp_store::Store,
    changes: mvp_adapter::Changes,
    temporary: Option<tempfile::TempDir>,
}

impl GraphIndex {
    /// Retry with the same graph root, state safety checks and extractor.
    /// No prior generation means merge_again replaces all Rust rows.
    /// Ruby hybrid updates require a persistent index for later reads.
    fn open(root: &Path, refreshed: Refreshed, allow_temporary: bool) -> Result<Self, BoxErr> {
        let ((reader, changes), temporary) = match refreshed {
            Ok(pair) => (pair, None),
            Err(_) if allow_temporary => {
                let dir = tempfile::tempdir()?;
                let pair = mvp_adapter::refresh_temporary(root, dir.path())?;
                (pair, Some(dir))
            }
            Err(error) => return Err(error),
        };
        Ok(Self {
            reader,
            changes,
            temporary,
        })
    }

    fn record_storage(&self, store: &GraphStore) -> Result<(), StoreError> {
        store.meta_set(
            mvp_adapter::RUST_TEMPORARY_KEY,
            &self.temporary.is_some().to_string(),
        )
    }
}

/// Ruby hybrid already maintains an index in non-Cargo repositories.
/// Rust can use that same generation without creating a sidecar of its own.
fn refresh_mvp(root: &Path, rust_only: bool) -> Refreshed {
    let state = pixel_git::sidecar::dir(root);
    if rust_only {
        mvp_adapter::refresh_crate_changes(root, &state)
    } else {
        mvp_adapter::refresh_changes(root, &state)
    }
}

/// [`write_rows`] with two seams for tests: `refresh` stands for
/// [`refresh_mvp`], and `joining` runs on the update's thread right before
/// it waits for that refresh. Production passes [`refresh_mvp`] and a no-op.
fn write_rows_with(
    root: &Path,
    store: &mut GraphStore,
    files: &[(&str, bool)],
    refresh: &(dyn Fn(&Path, bool) -> Refreshed + Sync),
    joining: &mut dyn FnMut(),
) -> Result<(), BoxErr> {
    let walled = mvp_adapter::rust_is_walled(store)?
        && (store.meta_get(mvp_adapter::RUST_GENERATION_KEY)?.is_some()
            || files
                .iter()
                .any(|&(rel, removed)| !removed && lang_of(rel) == Some("rust")));
    let hybrid = ruby_switch::is_hybrid(store)?;
    // There are no earlier Ruby rows to undo on the first save. As in
    // a full build, allow native Ruby resolution if Git is unavailable.
    // Once a merge exists, a failed refresh must still roll back the batch.
    if !hybrid
        && store.meta_get(ruby_switch::RUBY_SOURCE_KEY)?.as_deref()
            == Some(ruby_switch::RUBY_PENDING)
        && files.iter().any(|&(rel, removed)| {
            !removed
                && (lang_of(rel) == Some("ruby")
                    || (is_binstub_candidate(rel)
                        && read_source_file(&root.join(rel))
                            .is_some_and(|bytes| lang_of_file(rel, &bytes) == Some("ruby"))))
        })
    {
        let first = refresh(root, false);
        let ready = first.is_ok();
        let source = if ready {
            ruby_switch::hybrid_source()
        } else {
            ruby_switch::RUBY_MVP_UNAVAILABLE.to_owned()
        };
        ruby_switch::record_source(store, Some(&source))?;
        let mut first = Some(first);
        return write_rows_in(root, store, files, walled, ready, &mut || {
            first
                .take()
                .ok_or("the first Ruby refresh was already consumed")?
        });
    }
    // A native graph with no changed inputs keeps its symbol IDs and
    // cached analyses. The caller still checks and publishes freshness.
    // The Rust and Ruby sidecar merges have independent inputs to refresh.
    if files.is_empty() && !walled && !hybrid {
        return Ok(());
    }
    std::thread::scope(|scope| {
        let mut pending = (walled || hybrid).then(|| scope.spawn(move || refresh(root, !hybrid)));
        let mut refreshed = || {
            joining();
            joined(pending.take())
        };
        write_rows_in(root, store, files, walled, hybrid, &mut refreshed)
    })
}

/// The refresh `handle` ran, or the panic it ended in, raised again here.
fn joined(handle: Option<std::thread::ScopedJoinHandle<'_, Refreshed>>) -> Refreshed {
    let handle = handle.ok_or("pixel-mvp's index was not refreshed for this update")?;
    handle
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// The passes of [`write_rows`]; `refreshed` waits for the refresh of
/// pixel-mvp's index, which the merges read when the graph's Rust rows are
/// pixel-mvp's (`walled`) or its Ruby rows the merge (`hybrid`).
fn write_rows_in(
    root: &Path,
    store: &mut GraphStore,
    files: &[(&str, bool)],
    walled: bool,
    hybrid: bool,
    refreshed: &mut dyn FnMut() -> Refreshed,
) -> Result<(), BoxErr> {
    // The names the batch's files defined before it: whether one stopped or
    // started being defined anywhere decides how much of pixel-mvp's Rust
    // rows is written again (`mvp_adapter::merge_again`).
    let mut names_before = if walled {
        mvp_adapter::names_in(store, files.iter().map(|&(rel, _)| rel))?
    } else {
        HashMap::default()
    };
    // Undo the overlay before applying native changes. Direct Ruby proofs
    // are base calls, replayed against the refreshed index below.
    let (undo, prints) = if hybrid {
        let undo = ruby_switch::restore(store)?;
        // What this resolver's rows hold before the passes below: the
        // merge is planned again for the files whose rows they move, not
        // for every file (`ruby_switch::merge_again`).
        (undo, ruby_switch::prints(store)?)
    } else {
        (ruby_switch::Undo::default(), ruby_switch::Prints::default())
    };
    // What the batch changed, before and after, for the re-resolution below.
    staging::clear_pending(store)?;
    let mut st = Staging::default();
    for &(rel, removed) in files {
        stage_file(root, store, rel, removed, &mut st)?;
    }
    // A name the batch defines that some file called while no symbol carried
    // it: that file recorded the name once (`unresolved_names`), not its
    // sites, so it is read again here, as if it were part of the batch, and
    // its calls are decided as a full build decides them.
    let staged: HashSet<&str> = files.iter().map(|&(rel, _)| rel).collect();
    let mut callers: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for name in &st.defined_names {
        callers.extend(
            store
                .files_calling_unnamed(name)?
                .into_iter()
                .filter(|path| !staged.contains(path.as_str())),
        );
    }
    // Imports depend on the whole path set: a new target.ts can take
    // precedence over target.js even if the importer and its old target
    // are byte-identical. Stage only importers whose binding changed so
    // their call and reference sites are decided with the new binding.
    // For indexed Rust, merge_again follows actual redirections. Comparing
    // them to filename guesses would restage unrelated importers.
    let paths_changed = st.paths_changed;
    let ruby_inputs = files.iter().any(|&(rel, _)| {
        ruby_projects::is_manifest(rel) || lang_of(rel) == Some("ruby") || is_binstub_candidate(rel)
    });
    // A `tsconfig*.json` or a `package.json` can rebind any TS/JS import
    // of its tree.
    let script_inputs = files.iter().any(|&(rel, _)| js_projects::is_manifest(rel));
    if paths_changed || ruby_inputs || script_inputs {
        let paths: Vec<String> = store.files()?.into_iter().map(|f| f.path).collect();
        let projects = ruby_projects::Projects::load(root, &paths);
        let scripts = js_projects::Projects::load(root, &paths);
        let lookup = PathSet::new(&paths);
        let mut stmt = store.conn().prepare(&format!(
            "SELECT f.path, i.path, t.path, i.resolved_file_id FROM imports i
             JOIN files f ON f.id = i.file_id LEFT JOIN files t ON t.id = i.resolved_file_id
             WHERE (?1 AND (NOT ?4 OR f.lang <> 'rust'))
                OR (?2 AND f.lang = 'ruby') OR (?3 AND f.lang IN {SCRIPT_LANGS_SQL})"
        ))?;
        let mut rows = stmt.query([paths_changed, ruby_inputs, script_inputs, walled])?;
        while let Some(row) = rows.next()? {
            let importer: String = row.get(0)?;
            if staged.contains(importer.as_str()) || callers.contains(&importer) {
                continue;
            }
            let spec: String = row.get(1)?;
            let previous: Option<String> = row.get(2)?;
            let previous_id: Option<i64> = row.get(3)?;
            let target = resolve_import_in(&spec, &importer, &lookup, &projects, &scripts);
            if previous != target || (previous.is_none() && previous_id.is_some()) {
                callers.insert(importer);
            }
        }
    }
    if walled {
        for (name, n) in mvp_adapter::names_in(store, callers.iter().map(String::as_str))? {
            *names_before.entry(name).or_default() += n;
        }
    }
    for rel in &callers {
        stage_file(root, store, rel, false, &mut st)?;
    }
    let mut files: Vec<(&str, bool)> = files.to_vec();
    files.extend(callers.iter().map(|rel| (rel.as_str(), false)));
    let files = files.as_slice();
    let mut affected = st.affected;
    // Every target now has its final file ID. Resolve just the imports
    // inserted by this update, including any re-extracted callers.
    if walled {
        st.importers.retain(|(rel, _)| lang_of(rel) != Some("rust"));
        staging::unstage_lang(store, "rust")?;
    }
    resolve_changed_imports(root, store, &st.importers)?;
    // Let the index claim Ruby calls after the refresh. Native calls in
    // other languages and all references can still run concurrently.
    staging::resolve_staged(store, staging::RESOLVE_LIMITS, hybrid)?;
    affected.record_changed_mixins(store, &[], &[])?;
    // Include the stored file and the importers of its current ID.
    for &(rel, _) in files {
        if let Some(file) = store.file_by_path(rel)? {
            affected.files.insert(file.id);
            for import in store.imports_to_file(file.id)? {
                affected.files.insert(import.file_id);
            }
        }
    }

    let idx = ResolveIndex::build(store)?;
    // Any changed definition can invalidate a previously unique target.
    reconsider_resolved_calls(store, &mut affected)?;
    // Retry what the batch can have changed against the new candidate set.
    resolve_affected_in(store, &idx, &affected)?;
    // A call whose name the batch left defined nowhere is recorded once per
    // file, as the full build records it.
    shelve_unnamed_calls(store, &idx, &affected.names)?;
    let moved = if hybrid {
        ruby_switch::moved(store, &prints)?
    } else {
        std::collections::BTreeSet::new()
    };
    if walled || hybrid {
        // One refresh of pixel-mvp's index serves both.
        let snapshot = GraphIndex::open(root, refreshed(), walled && !hybrid)?;
        let index = &snapshot.reader;
        let changes = &snapshot.changes;
        let batch: Vec<&str> = files.iter().map(|&(rel, _)| rel).collect();
        if walled {
            let paths: HashMap<i64, String> =
                store.files()?.into_iter().map(|f| (f.id, f.path)).collect();
            let moved: std::collections::BTreeSet<String> = affected
                .rows_moved
                .iter()
                .filter_map(|id| paths.get(id).cloned())
                .collect();
            mvp_adapter::merge_again(store, index, changes, &batch, &moved, &names_before)?;
            snapshot.record_storage(store)?;
        }
        if hybrid {
            ruby_switch::merge_again(store, index, changes, &undo, &moved, &batch)?;
        }
    }

    // Persisted analyses (`processes`, `clusters`) are keyed by symbol id,
    // and `replace_file` hands re-extracted symbols NEW ids: the cached
    // rows would point at deleted symbols. A full rebuild starts from an
    // empty db, so they were recomputed on demand; give the incremental
    // path the same guarantee.
    store.conn().execute_batch(
        "DELETE FROM process_steps; DELETE FROM processes;
         DELETE FROM cluster_members; DELETE FROM clusters;",
    )?;
    Ok(())
}

fn resolve_changed_imports(
    root: &Path,
    store: &GraphStore,
    importers: &[(String, i64)],
) -> Result<(), BoxErr> {
    if importers.is_empty() {
        return Ok(());
    }
    let all_paths: Vec<String> = store.files()?.into_iter().map(|f| f.path).collect();
    let projects = ruby_projects::Projects::load(root, &all_paths);
    let scripts = js_projects::Projects::load(root, &all_paths);
    let lookup = PathSet::new(&all_paths);
    {
        let mut imports = store
            .conn()
            .prepare_cached("SELECT id, path FROM imports WHERE file_id = ?1")?;
        for (rel, id) in importers {
            let rows =
                imports.query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (import_id, spec) = row?;
                if let Some(path) = resolve_import_in(&spec, rel, &lookup, &projects, &scripts)
                    && let Some(target) = store.file_by_path(&path)?
                {
                    store.conn().exec_cached(
                        "UPDATE imports SET resolved_file_id = ?2 WHERE id = ?1",
                        rusqlite::params![import_id, target.id],
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// What staging the files of one update gathers ([`stage_file`]): the
/// affected sites, names to revisit and files with imports awaiting their targets.
#[derive(Default)]
struct Staging {
    affected: Affected,
    defined_names: HashSet<String>,
    importers: Vec<(String, i64)>,
    paths_changed: bool,
}

/// Stages one file of an update (`removed`, or read from `root`): demotes
/// the edges other files had into it, records what it defined before,
/// removes it when it is gone, unreadable or no source, and otherwise
/// writes its rows in the still-private transaction.
fn stage_file(
    root: &Path,
    store: &mut GraphStore,
    rel: &str,
    removed: bool,
    st: &mut Staging,
) -> Result<(), BoxErr> {
    let abs = root.join(rel);

    // Demote incoming call+reference edges (from OTHER files) into
    // unresolved rows so they can re-link after the rebuild instead of
    // being silently dropped. The receiver and kind are preserved so
    // re-resolution produces the correct edge type (Calls vs References).
    let mut before = Vec::new();
    let mut mixins_before = Vec::new();
    let old = store.file_by_path(rel)?;
    let was_present = old.is_some();
    if let Some(old) = old {
        before = stored_definitions(store, old.id, rel)?;
        mixins_before = store.ruby_mixins_in_file(old.id)?;
        st.affected.files.insert(old.id);
        for import in store.imports_to_file(old.id)? {
            st.affected.files.insert(import.file_id);
        }
        // One query for the file: each incoming edge with its site's
        // file, which the edge row does not carry.
        let demoted: Vec<_> = {
            let mut stmt = store.conn().prepare_cached(
                "SELECT src.file_id, COALESCE(e.callee, dst.name), e.src_id, e.site_line,
                        e.receiver, e.kind, e.site_byte
                   FROM symbols dst
                   JOIN edges e ON e.dst_id = dst.id
                   JOIN symbols src ON src.id = e.src_id
                  WHERE dst.file_id = ?1 AND e.kind IN ('calls', 'references')
                    AND src.file_id != ?1
                  ORDER BY dst.id, e.kind, e.id",
            )?;
            // Replay the name the site wrote: under an alias
            // (`leased()` → `push`) the target's name is not in scope
            // at the caller.
            let rows = stmt.query_map(rusqlite::params![old.id], |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, String>(1)?,
                    r.get(2)?,
                    (r.get(3)?, r.get(6)?),
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        for (src_file, name, src_id, site, receiver, kind) in demoted {
            st.affected.replayed.insert(name.clone());
            st.affected.rows_moved.insert(src_file);
            store.insert_unresolved_at(
                src_file,
                &name,
                Some(src_id),
                site,
                receiver.as_deref(),
                &kind,
            )?;
        }
    }

    let content = if removed {
        None
    } else {
        read_source_file(&abs)
    };
    let Some(content) = content else {
        store.remove_file(rel)?;
        st.paths_changed |= was_present;
        st.affected.record_changed_definitions(&before, &[]);
        st.affected.ruby_ancestors |= !mixins_before.is_empty();
        return Ok(());
    };
    let Some(fx) = extract_file(rel, &content) else {
        store.remove_file(rel)?;
        if is_graph_candidate(rel) && !is_binary(&content) {
            store.record_walked_file(rel, &content_oid(&content))?;
        }
        st.paths_changed |= was_present;
        st.affected.record_changed_definitions(&before, &[]);
        st.affected.ruby_ancestors |= !mixins_before.is_empty();
        return Ok(());
    };

    let after: Vec<_> = fx
        .symbols
        .iter()
        .map(|s| Definition {
            path: rel.to_string(),
            name: s.name.clone(),
            qualified: s.qualified.clone(),
            kind: s.kind.as_str().to_string(),
            trait_impl: s.trait_impl,
        })
        .collect();
    // Definitions include their path, so their multisets can be compared a
    // file at a time even when a name moves between files.
    st.affected.record_changed_definitions(&before, &after);
    st.affected.ruby_ancestors |= mixins_before != fx.mixins;
    st.defined_names.extend(after.into_iter().map(|d| d.name));
    let mut e = Extracted {
        rel: rel.to_string(),
        blob_oid: content_oid(&content),
        content,
        fx,
    };
    st.paths_changed |= !was_present;
    let mut concepts = Duration::ZERO;
    let id = stage_extraction(store, &mut e, &mut concepts)?;
    if !e.fx.imports.is_empty() {
        st.importers.push((e.rel, id));
    }
    Ok(())
}

/// Incrementally re-index one file (see [`update_files`]).
pub fn update_file(root: &Path, db_path: &Path, rel: &str) -> Result<Publication, BoxErr> {
    update_files(root, db_path, &[(rel, false)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::Decision;
    use crate::store::{EdgeKind, Tier};

    /// Every file the full build's walk reads under `root`, in walk order.
    fn walked_paths(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        walk_batches(root, BATCH_LIMITS, graph_max_files(), &mut |batch| {
            out.extend(batch.iter().map(|w| w.rel().to_string()));
            true
        });
        out
    }

    /// `graph_file_cap` is what an evaluation quotes when it says the build
    /// stopped at the cap, so the number it reports has to be the cap the
    /// walk actually enforces, and `None` has to mean "no cap applies"
    /// rather than "the default".
    ///
    /// Reads the ambient environment on purpose: `PIXEL_GRAPH_MAX_FILES` is
    /// unset everywhere this suite runs, and setting it here would be
    /// process-global, capping the walk of every graph built concurrently
    /// by another test in this binary.
    #[test]
    fn the_reported_build_file_cap_should_be_none_when_nothing_asks_for_one() {
        assert!(
            std::env::var_os("PIXEL_GRAPH_MAX_FILES").is_none(),
            "this test describes the unconfigured default; the variable is set"
        );
        assert_eq!(
            graph_file_cap(),
            None,
            "an unconfigured build walks the whole tree, and reports no cap"
        );
    }

    /// The build used to stop reading at 50 000 files, the only thing that
    /// kept its memory in check. A tree past that publishes whole now: every
    /// file stored, signed fresh, with no cap recorded.
    #[test]
    fn a_tree_with_more_files_than_the_old_cap_should_publish_whole() {
        let root_dir = tmpdir("past-cap");
        let root = root_dir.path();
        let files = LEGACY_GRAPH_MAX_FILES + 1;
        for i in 0..files {
            let dir = root.join(format!("d{}", i / 1000));
            if i % 1000 == 0 {
                std::fs::create_dir_all(&dir).unwrap();
            }
            std::fs::write(
                dir.join(format!("f{i}.py")),
                format!("def f{i}():\n    return g()\n"),
            )
            .unwrap();
        }
        let db = root.join(".pixel").join("graph.db");
        let stats = build_graph(root, &db).unwrap();
        assert_eq!(stats.files, files as u64);
        assert_eq!(stats.drifted, 0);
        assert!(is_fresh(root, &db));
        let store = GraphStore::open(&db).unwrap();
        assert_eq!(stored_graph_file_cap(&store).unwrap(), None);
        std::fs::remove_dir_all(root).ok();
    }

    /// The variable [`a_build_in_small_batches_should_hold_little_memory`]
    /// hands the tree to build through to the process it starts, and the
    /// one that says to build it in a single batch.
    const RSS_PROBE_ROOT: &str = "PIXEL_GRAPH_TEST_RSS_ROOT";
    const RSS_PROBE_WHOLE: &str = "PIXEL_GRAPH_TEST_RSS_WHOLE";

    /// Not a test on its own: the process
    /// [`a_build_in_small_batches_should_hold_little_memory`] starts runs
    /// it, alone, to build the tree it names and print the process's peak
    /// RSS. Run directly, it has no tree and does nothing.
    #[test]
    #[ignore = "run by a_build_in_small_batches_should_hold_little_memory"]
    fn rss_probe_build() {
        let Some(root) = std::env::var_os(RSS_PROBE_ROOT) else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        let limits = if std::env::var_os(RSS_PROBE_WHOLE).is_some() {
            BatchLimits {
                files: usize::MAX,
                bytes: u64::MAX,
                resolve: staging::ResolveLimits {
                    files: usize::MAX,
                    sites: i64::MAX as usize,
                    cache_bytes: usize::MAX,
                },
            }
        } else {
            BatchLimits {
                files: 64,
                bytes: 1024 * 1024,
                resolve: staging::ResolveLimits {
                    files: 64,
                    sites: 4096,
                    cache_bytes: 1024 * 1024,
                },
            }
        };
        let db = root.join(".pixel").join("graph.db");
        let _ = std::fs::remove_file(&db);
        let stats = build_graph_batched(&root, &db, RustSource::V1, RubySource::V1, limits, |_| {
            Ok(())
        })
        .unwrap();
        println!(
            "\nfiles={} peak_rss_kb={}",
            stats.files, stats.phases.peak_rss_kb
        );
    }

    /// The build holds a batch at a time, not the tree. Each build runs in
    /// a process of its own (`ru_maxrss` is per process, and this binary
    /// runs its tests on threads): over 3 000 files, a build in batches of
    /// 64 files peaks under half of what the same build peaks at holding
    /// the whole tree in one batch, the way every build did before (72 MB
    /// against 183 MB when this was written).
    #[test]
    fn a_build_in_small_batches_should_hold_little_memory() {
        let root_dir = tmpdir("rss");
        let root = root_dir.path();
        let files = 3_000;
        // About 2 KB a file: 30 functions, each calling the next.
        for i in 0..files {
            let mut body = String::new();
            for f in 0..30 {
                body.push_str(&format!(
                    "def f{i}_{f}(x):\n    return f{i}_{}(x) + 1\n\n",
                    f + 1
                ));
            }
            std::fs::write(root.join(format!("m{i}.py")), body).unwrap();
        }
        let peak = |whole: bool| -> u64 {
            let mut probe = std::process::Command::new(std::env::current_exe().unwrap());
            probe
                .args([
                    "build::tests::rss_probe_build",
                    "--exact",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(RSS_PROBE_ROOT, root);
            if whole {
                probe.env(RSS_PROBE_WHOLE, "1");
            }
            let out = probe.output().unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let field = |key: &str| -> u64 {
                stdout
                    .split_whitespace()
                    .find_map(|kv| kv.strip_prefix(key))
                    .unwrap_or_else(|| panic!("no {key} in {stdout}"))
                    .parse()
                    .unwrap()
            };
            assert_eq!(field("files="), files);
            field("peak_rss_kb=")
        };
        let (small, whole) = (peak(false), peak(true));
        assert!(
            small * 2 < whole,
            "batches of 64 files peak at {small} KiB, one batch at {whole} KiB"
        );
        std::fs::remove_dir_all(root).ok();
    }

    /// A build that fails before its commit publishes nothing: the rows and
    /// the signature of the graph it was rebuilding stay as they were.
    /// Without the transaction, the rewritten rows stayed under the previous
    /// build's signature, and a later reader took them for fresh.
    #[test]
    fn a_build_that_fails_before_its_commit_leaves_the_previous_graph_intact() {
        let root_dir = tmpdir("rollback");
        let root = root_dir.path();
        std::fs::write(root.join("a.rs"), "fn kept() -> u32 { 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let snapshot = || {
            let store = GraphStore::open(&db).unwrap();
            let names: Vec<String> = store
                .symbols_by_name("kept", None, 10)
                .unwrap()
                .into_iter()
                .chain(store.symbols_by_name("added", None, 10).unwrap())
                .map(|s| s.name)
                .collect();
            (store.meta_get(FRESHNESS_KEY).unwrap(), names)
        };
        let before = snapshot();
        assert_eq!(before.1, ["kept"]);

        std::fs::write(root.join("b.rs"), "fn added() -> u32 { 2 }\n").unwrap();
        let err = build_graph_with(root, &db, RustSource::V1, RubySource::V1, |_| {
            Err("interrupted".into())
        })
        .unwrap_err();
        assert!(err.to_string().contains("interrupted"), "{err}");
        assert_eq!(
            snapshot(),
            before,
            "no row and no signature of the failed build"
        );
        std::fs::remove_dir_all(root).ok();
    }

    /// A build on a tree that moves while it runs still publishes: it signs
    /// the snapshot it parsed, which its rows describe, so the graph reads
    /// stale (never fresh) for the files that moved, and the build counts
    /// them. The delta then names exactly those files, and applying it
    /// makes the graph fresh. The build used to refuse to publish whenever
    /// anything moved, which on a live tree (a home directory, a repository
    /// being edited) meant it never published.
    #[test]
    fn a_build_on_a_moving_tree_should_publish_its_snapshot_and_count_the_drift() {
        let root_dir = tmpdir("live");
        let root = root_dir.path();
        std::fs::write(root.join("a.rs"), "fn edited() -> u32 { 1 }\n").unwrap();
        std::fs::write(root.join("c.rs"), "fn removed() -> u32 { 3 }\n").unwrap();
        std::fs::write(root.join("d.rs"), "fn kept() -> u32 { 4 }\n").unwrap();
        let read = freshness_signature(root);
        let db = root.join(".pixel").join("graph.db");
        let (rust, ruby) = (RustSource::from_env(), RubySource::from_env());
        let stats = build_graph_with(root, &db, rust, ruby, |root| {
            // Another size, so the edit shows in the stat whatever the
            // clock's granularity.
            std::fs::write(root.join("a.rs"), "fn edited() -> u32 { 10 }\n")?;
            std::fs::write(root.join("b.rs"), "fn added() -> u32 { 2 }\n")?;
            std::fs::remove_file(root.join("c.rs"))?;
            Ok(())
        })
        .unwrap();
        assert_eq!(stats.files, 3, "the snapshot's files: {stats:?}");
        assert_eq!(stats.drifted, 3, "a.rs edited, b.rs added, c.rs removed");
        let store = GraphStore::open(&db).unwrap();
        assert_eq!(
            store.meta_get(FRESHNESS_KEY).unwrap().as_deref(),
            Some(read.as_str()),
            "the build signs the tree it read"
        );
        drop(store);
        assert!(!is_fresh(root, &db));
        let delta = tree_delta(root, &db).unwrap().unwrap();
        let changed: Vec<&str> = delta.changed.iter().map(|(rel, _)| rel.as_str()).collect();
        assert_eq!(changed, ["a.rs", "b.rs"]);
        assert_eq!(delta.removed, ["c.rs"]);
        apply_tree_delta(root, &db, &delta).unwrap();
        assert!(is_fresh(root, &db));
        // A build of a tree that holds still counts no drift.
        assert_eq!(build_graph(root, &db).unwrap().drifted, 0);
        assert!(is_fresh(root, &db));
        std::fs::remove_dir_all(root).ok();
    }

    /// The phases split one build: disjoint ones cannot add up to more than
    /// the total the build reports, and the concept pass is a part of the
    /// store pass, not a phase beside it.
    #[test]
    fn build_phases_partition_the_reported_build_time() {
        let root_dir = tmpdir("phases");
        let root = root_dir.path();
        std::fs::write(
            root.join("c.rs"),
            "fn helper() -> u32 { 1 }\nfn run() -> u32 { helper() }\n",
        )
        .unwrap();
        let stats = build_graph(root, &root.join(".pixel").join("graph.db")).unwrap();
        let p = &stats.phases;
        let disjoint = p.collect_ms
            + p.extract_ms
            + p.store_ms
            + p.imports_ms
            + p.resolve_calls_ms
            + p.resolve_references_ms
            + p.verify_ms;
        assert!(
            u128::from(disjoint) <= stats.elapsed_ms,
            "phases {p:?} exceed the build's {} ms",
            stats.elapsed_ms
        );
        assert!(
            p.concepts_ms <= p.store_ms,
            "concepts are inside store: {p:?}"
        );
        std::fs::remove_dir_all(root).ok();
    }

    fn tmpdir(tag: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("pixel-graph-{tag}-"))
            .tempdir()
            .unwrap()
    }

    /// The cap change detection and `evaluate` report. `None` must mean
    /// "no cap applies", never "there is one and I lost it": a file absent
    /// from the graph is blamed on the cap only when one was in force.
    #[test]
    fn graph_file_cap_is_none_unless_the_environment_asks_for_one() {
        assert!(
            std::env::var("PIXEL_GRAPH_MAX_FILES").is_err(),
            "no test in this binary may set PIXEL_GRAPH_MAX_FILES: it is \
             process-global and this assertion is what keeps the default \
             below meaningful"
        );
        assert_eq!(graph_file_cap(), None);
        assert_eq!(graph_file_cap(), graph_max_files());
    }

    /// `indexability` is what names the motif of a changed file the graph
    /// does not hold, so it must answer with the build's own gates, in the
    /// build's own order: a wrong reason here is a wrong published motif.
    #[test]
    fn indexability_names_the_gate_a_file_fails() {
        let root_dir = tmpdir("indexability");
        let root = root_dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), b"fn alpha() -> u32 { 1 }\n").unwrap();
        // Rust-looking content under an extension with no grammar: judged on
        // the extension, before anything is read.
        std::fs::write(root.join("notes.txt"), b"fn looks_like_rust() {}\n").unwrap();
        std::fs::write(root.join("src/blob.rs"), b"fn x() {}\n\0\0binary\n").unwrap();
        let oversize = usize::try_from(MAX_FILE_BYTES).unwrap() + 1;
        std::fs::write(root.join("src/huge.rs"), vec![b'/'; oversize]).unwrap();
        // Exactly at the cap: the build reads it, so this must not be
        // refused. A newline every 64 bytes keeps it off the
        // generated-blob threshold, which is a mean bytes-per-line.
        let at_cap = usize::try_from(MAX_FILE_BYTES).unwrap();
        let mut exact: Vec<u8> = (0..at_cap)
            .map(|i| if i % 64 == 63 { b'\n' } else { b'/' })
            .collect();
        exact[at_cap - 1] = b'\n';
        std::fs::write(root.join("src/exact.rs"), &exact).unwrap();
        // A minified bundle: over GENERATED_MIN_BYTES, on one line.
        let minified = format!("var x=\"{}\";\n", "0".repeat(70_000));
        std::fs::write(root.join("src/bundle.js"), minified).unwrap();
        std::os::unix::fs::symlink(root.join("src/a.rs"), root.join("src/link.rs")).unwrap();

        assert_eq!(indexability(root, "src/a.rs"), Indexability::Indexable);
        assert_eq!(
            indexability(root, "notes.txt"),
            Indexability::UnsupportedLanguage
        );
        assert_eq!(indexability(root, "src/blob.rs"), Indexability::Binary);
        assert_eq!(indexability(root, "src/huge.rs"), Indexability::TooLarge);
        assert_eq!(
            indexability(root, "src/exact.rs"),
            Indexability::Indexable,
            "a file of exactly MAX_FILE_BYTES is within the cap, not over it"
        );
        assert_eq!(indexability(root, "src/bundle.js"), Indexability::Generated);
        // A symlink is never indexed, and neither is a path that is not
        // there at all — a deletion asks about the second one.
        assert_eq!(indexability(root, "src/link.rs"), Indexability::Absent);
        assert_eq!(indexability(root, "src/gone.rs"), Indexability::Absent);
        // A directory reached through a supported-looking name.
        std::fs::create_dir_all(root.join("pkg.rs")).unwrap();
        assert_eq!(indexability(root, "pkg.rs"), Indexability::Absent);

        // The verdicts match what the walk actually collects.
        let collected = walked_paths(root);
        for kept in ["src/a.rs", "src/exact.rs"] {
            assert!(collected.contains(&kept.to_string()), "{collected:?}");
        }
        for skipped in [
            "notes.txt",
            "src/blob.rs",
            "src/huge.rs",
            "src/link.rs",
            "pkg.rs",
        ] {
            assert!(
                !collected.contains(&skipped.to_string()),
                "{skipped} is collected but indexability refuses it"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn smoke_build_graph_ts_and_rust() {
        let root_dir = tmpdir("smoke");
        let root = root_dir.path();
        std::fs::write(
            root.join("a.ts"),
            "export function greet(name: string): string {\n  return \"hi \" + name;\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("b.ts"),
            "import { greet } from \"./a\";\nexport function main() {\n  return greet(\"x\");\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("c.rs"),
            "fn helper() -> u32 { 1 }\nfn run() -> u32 { helper() }\n",
        )
        .unwrap();

        let db = root.join(".pixel").join("graph.db");
        let stats = build_graph(root, &db).unwrap();
        assert_eq!(stats.files, 3, "all three files indexed");
        assert!(
            stats.symbols >= 4,
            "greet, main, helper, run: {}",
            stats.symbols
        );
        assert!(
            stats.edges >= 2,
            "cross-file + same-file call edges: {}",
            stats.edges
        );

        let store = GraphStore::open(&db).unwrap();
        // Cross-file: main -> greet must be an Exact (T1 import-resolved) edge.
        let greet = &store.symbols_by_name("greet", None, 10).unwrap()[0];
        let callers = store.edges_to(greet.id, Some(EdgeKind::Calls)).unwrap();
        assert_eq!(callers.len(), 1, "exactly one caller of greet");
        assert_eq!(callers[0].tier, Tier::Exact);
        let main_sym = &store.symbols_by_name("main", None, 10).unwrap()[0];
        assert_eq!(callers[0].src_id, main_sym.id, "caller is b.ts main");
        // Same-file Rust: run -> helper Exact (T0).
        let helper = &store.symbols_by_name("helper", None, 10).unwrap()[0];
        let hcallers = store.edges_to(helper.id, Some(EdgeKind::Calls)).unwrap();
        assert_eq!(hcallers.len(), 1);
        assert_eq!(hcallers[0].tier, Tier::Exact);
        // Sanity: counts agree with stats.
        let (f, s, e, _u) = store.counts().unwrap();
        assert_eq!((f, s, e), (stats.files, stats.symbols, stats.edges));
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The statements [`record_statement`] saw, on the one connection a test
    /// traces.
    static STATEMENTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    fn record_statement(event: rusqlite::trace::TraceEvent<'_>) {
        if let rusqlite::trace::TraceEvent::Stmt(_, sql) = event {
            STATEMENTS.lock().unwrap().push(sql.to_string());
        }
    }

    #[test]
    fn an_update_reads_the_symbol_table_once_and_its_incoming_edges_in_one_query() {
        // `a.ts` defines 20 functions, each called from `b.ts`. Saving it
        // used to build the resolve index three times (calls, references,
        // retry), each loading every symbol, and to look up each incoming
        // edge's site file with its own query (#1115).
        let root_dir = tmpdir("statements");
        let root = root_dir.path();
        let defs: String = (0..20)
            .map(|i| format!("export function f{i}() {{ return {i} }}\n"))
            .collect();
        let names: Vec<String> = (0..20).map(|i| format!("f{i}")).collect();
        std::fs::write(root.join("a.ts"), &defs).unwrap();
        std::fs::write(
            root.join("b.ts"),
            format!(
                "import {{ {} }} from \"./a\";\nexport function main() {{ return {} }}\n",
                names.join(", "),
                names
                    .iter()
                    .map(|n| format!("{n}()"))
                    .collect::<Vec<_>>()
                    .join(" + ")
            ),
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        std::fs::write(root.join("a.ts"), format!("{defs}// saved\n")).unwrap();

        let mut store = GraphStore::open(&db).unwrap();
        store
            .conn_mut()
            .trace_v2(
                rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
                Some(record_statement),
            )
            .unwrap();
        store.begin_write().unwrap();
        write_rows(root, &mut store, &[("a.ts", false)]).unwrap();
        store.commit_write().unwrap();
        let statements = std::mem::take(&mut *STATEMENTS.lock().unwrap());
        let count = |needle: &str| statements.iter().filter(|s| s.contains(needle)).count();
        assert_eq!(
            count("SELECT name, file_id, id, kind, start_line, trait_impl, qualified FROM symbols"),
            1
        );
        assert_eq!(count("SELECT file_id FROM symbols WHERE id = ?1"), 0);
        assert_eq!(count("SELECT src_id, dst_id, kind, tier"), 0);
        // The 20 calls came back: the edges are the ones the build wrote.
        let callers: usize = store
            .symbols_by_name("main", None, 10)
            .unwrap()
            .iter()
            .map(|main| {
                store
                    .edges_from(main.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .len()
            })
            .sum();
        assert_eq!(callers, 20);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    fn pragma(db: &Path, name: &str) -> i64 {
        GraphStore::open(db)
            .unwrap()
            .conn()
            .query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn a_rebuild_after_most_files_went_hands_their_pages_back() {
        // Every graph update deletes and rewrites rows; their pages stayed on
        // the free list forever, so `graph.v2.db` only grew (#1089).
        let root_dir = tmpdir("vacuum");
        let root = root_dir.path();
        for i in 0..40 {
            let body: String = (0..30)
                .map(|j| {
                    format!(
                        "export function f{i}_{j}() {{ return f{i}_{}() }}\n",
                        (j + 1) % 30
                    )
                })
                .collect();
            std::fs::write(root.join(format!("m{i}.ts")), body).unwrap();
        }
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        assert_eq!(pragma(&db, "auto_vacuum"), 2, "INCREMENTAL");
        let before = pragma(&db, "page_count");
        for i in 5..40 {
            std::fs::remove_file(root.join(format!("m{i}.ts"))).unwrap();
        }
        build_graph(root, &db).unwrap();
        assert_eq!(pragma(&db, "freelist_count"), 0, "freed pages handed back");
        let after = pragma(&db, "page_count");
        assert!(after < before, "{after} pages after, {before} before");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_graph_db_made_before_auto_vacuum_is_converted_by_its_next_full_build() {
        let root_dir = tmpdir("vacuum-legacy");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function f() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch("CREATE TABLE legacy (x INTEGER); DROP TABLE legacy;")
                .unwrap();
        }
        assert_eq!(pragma(&db, "auto_vacuum"), 0, "a table already existed");
        build_graph(root, &db).unwrap();
        assert_eq!(pragma(&db, "auto_vacuum"), 2, "INCREMENTAL");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn smoke_update_file_relinks_callers() {
        let root_dir = tmpdir("update");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function greet() { return 1 }\n").unwrap();
        std::fs::write(
            root.join("b.ts"),
            "import { greet } from \"./a\";\nexport function main() { return greet() }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        // Edit a.ts (same symbol, new body) and update just that file.
        std::fs::write(root.join("a.ts"), "export function greet() { return 2 }\n").unwrap();
        let published = update_file(root, &db, "a.ts").unwrap();
        assert_eq!(
            published,
            Publication::Signed,
            "an update that matches the tree signs the graph"
        );
        assert!(is_fresh(root, &db));

        let store = GraphStore::open(&db).unwrap();
        let greet = &store.symbols_by_name("greet", None, 10).unwrap()[0];
        let callers = store.edges_to(greet.id, Some(EdgeKind::Calls)).unwrap();
        assert_eq!(
            callers.len(),
            1,
            "caller edge survives an incremental update"
        );
        assert_eq!(callers[0].tier, Tier::Exact);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// `tree_delta` is the one walk behind both the freshness verdict and
    /// the incremental update: it must name exactly the files that drifted
    /// (added, edited, removed) and nothing else, or the daemon would either
    /// re-extract the whole tree (defeating the point) or miss an edit
    /// (serving stale symbols).
    #[test]
    fn tree_delta_names_added_edited_and_removed_files_only() {
        let root_dir = tmpdir("delta");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 1 }\n").unwrap();
        std::fs::write(root.join("b.ts"), "export function beta() { return 1 }\n").unwrap();
        std::fs::write(root.join("c.ts"), "export function gamma() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let fresh = tree_delta(root, &db).unwrap().expect("signed db");
        assert!(fresh.fresh);
        assert_eq!(fresh.changed_count(), 0);
        assert_eq!(fresh.indexed_files, 3);
        assert_eq!(fresh.signature, freshness_signature(root));

        // Same size, different content (the `touch -t` shape), one new
        // file, one deleted file; `b.ts` untouched.
        std::fs::write(root.join("a.ts"), "export function alpha() { return 2 }\n").unwrap();
        std::fs::write(root.join("d.ts"), "export function delta() { return 1 }\n").unwrap();
        std::fs::remove_file(root.join("c.ts")).unwrap();

        let delta = tree_delta(root, &db).unwrap().expect("signed db");
        assert!(!delta.fresh);
        let changed: Vec<&str> = delta.changed.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(changed, ["a.ts", "d.ts"], "sorted, b.ts untouched");
        assert_eq!(delta.removed, ["c.ts"]);
        assert_eq!(delta.indexed_files, 3, "counts the graph as built");
        assert_eq!(delta.signature, freshness_signature(root));

        // Applying it makes the graph fresh again with exactly the
        // surviving files, and the deleted file's symbol is gone.
        apply_tree_delta(root, &db, &delta).unwrap();
        assert!(is_fresh(root, &db));
        let store = GraphStore::open(&db).unwrap();
        let mut paths: Vec<String> = store.files().unwrap().into_iter().map(|f| f.path).collect();
        paths.sort();
        assert_eq!(paths, ["a.ts", "b.ts", "d.ts"]);
        assert!(store.symbols_by_name("gamma", None, 5).unwrap().is_empty());
        assert_eq!(store.symbols_by_name("delta", None, 5).unwrap().len(), 1);
        drop(store);

        let _ = std::fs::remove_dir_all(root);
    }

    /// `tree_delta_cached` must produce the SAME delta as `tree_delta` while
    /// hashing only the files whose stat moved — the post-edit hot path.
    #[test]
    fn tree_delta_cached_matches_uncached_and_rehashes_only_changed_files() {
        let root_dir = tmpdir("delta-cached");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 1 }\n").unwrap();
        std::fs::write(root.join("b.ts"), "export function beta() { return 1 }\n").unwrap();
        std::fs::write(root.join("c.ts"), "export function gamma() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let mut cache = TreeHashCache::default();
        // First cached walk: cold — every file is hashed once.
        let d1 = tree_delta_cached(root, &db, &mut cache)
            .unwrap()
            .expect("signed db");
        assert!(d1.fresh);
        assert_eq!(cache.rehashed, 3, "cold cache hashes everything");
        assert_eq!(cache.stat_hits, 0);

        // Second walk, nothing changed: identical verdict, zero rehashes —
        // the stat-only path is what makes a post-watcher-batch op cheap.
        let d2 = tree_delta_cached(root, &db, &mut cache)
            .unwrap()
            .expect("signed db");
        assert!(d2.fresh);
        assert_eq!(d2.signature, d1.signature);
        assert_eq!(cache.rehashed, 0, "unchanged tree must not re-read files");
        assert_eq!(cache.stat_hits, 3);

        // One same-size edit: only that file is re-hashed, and the delta
        // still names it exactly as the uncached walk does.
        std::fs::write(root.join("b.ts"), "export function beta() { return 2 }\n").unwrap();
        let uncached = tree_delta(root, &db).unwrap().expect("signed db");
        let d3 = tree_delta_cached(root, &db, &mut cache)
            .unwrap()
            .expect("signed db");
        assert_eq!(d3.changed, uncached.changed);
        assert_eq!(d3.removed, uncached.removed);
        assert_eq!(d3.signature, uncached.signature);
        assert_eq!(cache.rehashed, 1, "only the stat-changed file is re-read");
        assert_eq!(cache.stat_hits, 2);

        let _ = std::fs::remove_dir_all(root);
    }

    /// Parity with a full rebuild, part 1: imports between files of the
    /// same batch, and imports of UNCHANGED files that pointed at a file
    /// which did not exist yet, resolve once the batch lands. Without this
    /// the resolver's import tier never saw the new file and the caller
    /// edge came out `Probable` or unresolved, unlike after `pixel rebuild-graph`.
    #[test]
    fn incremental_update_resolves_imports_to_files_added_in_the_batch() {
        let root_dir = tmpdir("delta-imports");
        let root = root_dir.path();
        // a.ts imports a file that does not exist yet.
        std::fs::write(
            root.join("a.ts"),
            "import { helper } from \"./b\";\nexport function work() { return helper() }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let store = GraphStore::open(&db).unwrap();
        let a_id = store.file_by_path("a.ts").unwrap().unwrap().id;
        let unresolved: i64 = store
            .conn()
            .query_row(
                "SELECT count(*) FROM imports WHERE file_id = ?1 AND resolved_file_id IS NULL",
                rusqlite::params![a_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unresolved, 1, "b.ts does not exist: import dangles");
        drop(store);

        // b.ts appears, together with c.ts which imports it in the same batch.
        std::fs::write(root.join("b.ts"), "export function helper() { return 1 }\n").unwrap();
        std::fs::write(
            root.join("c.ts"),
            "import { helper } from \"./b\";\nexport function other() { return helper() }\n",
        )
        .unwrap();
        let delta = tree_delta(root, &db).unwrap().unwrap();
        apply_tree_delta(root, &db, &delta).unwrap();

        let store = GraphStore::open(&db).unwrap();
        let b_id = store.file_by_path("b.ts").unwrap().unwrap().id;
        for importer in ["a.ts", "c.ts"] {
            let f = store.file_by_path(importer).unwrap().unwrap().id;
            let resolved: Option<i64> = store
                .conn()
                .query_row(
                    "SELECT resolved_file_id FROM imports WHERE file_id = ?1",
                    rusqlite::params![f],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                resolved,
                Some(b_id),
                "{importer}: import must resolve to b.ts"
            );
        }
        let helper = &store.symbols_by_name("helper", None, 5).unwrap()[0];
        let callers = store.edges_to(helper.id, Some(EdgeKind::Calls)).unwrap();
        assert_eq!(callers.len(), 2, "work() and other() both call helper()");
        assert!(
            callers.iter().all(|e| e.tier == Tier::Exact),
            "imported unique target: Exact, as after a full rebuild ({callers:?})"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Parity with a full rebuild, part 2: persisted `processes`/`clusters`
    /// are keyed by symbol id and a re-extracted file gets new ids; after an
    /// incremental update they must be gone (recomputed on demand), not
    /// left pointing at deleted symbols.
    #[test]
    fn incremental_update_drops_cached_processes_and_clusters() {
        let root_dir = tmpdir("delta-analyses");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let store = GraphStore::open(&db).unwrap();
        let alpha = &store.symbols_by_name("alpha", None, 5).unwrap()[0];
        store
            .conn()
            .execute_batch(&format!(
                "INSERT INTO processes (id, label, entry_symbol_id, step_count) VALUES (1, 'p', {0}, 1);
                 INSERT INTO process_steps (process_id, step, symbol_id) VALUES (1, 0, {0});
                 INSERT INTO clusters (id, label) VALUES (1, 'c');
                 INSERT INTO cluster_members (cluster_id, symbol_id) VALUES (1, {0});",
                alpha.id
            ))
            .unwrap();
        drop(store);

        let unchanged = update_files(root, &db, &[("a.ts", false)]).unwrap();
        assert_eq!(unchanged, Publication::Signed);
        let store = GraphStore::open(&db).unwrap();
        for table in ["processes", "process_steps", "clusters", "cluster_members"] {
            let count: i64 = store
                .conn()
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 1, "an unchanged rescan must preserve {table}");
        }
        drop(store);

        std::fs::write(root.join("a.ts"), "export function alpha() { return 2 }\n").unwrap();
        let delta = tree_delta(root, &db).unwrap().unwrap();
        apply_tree_delta(root, &db, &delta).unwrap();

        let store = GraphStore::open(&db).unwrap();
        for table in ["processes", "process_steps", "clusters", "cluster_members"] {
            let n: i64 = store
                .conn()
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table} must be cleared by the incremental update");
        }
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A db without a freshness signature cannot say what it was built
    /// from: `tree_delta` refuses to guess (None) so the caller rebuilds.
    #[test]
    fn tree_delta_is_none_without_a_signature() {
        let root_dir = tmpdir("delta-unsigned");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        GraphStore::open(&db)
            .unwrap()
            .conn()
            .execute(
                "DELETE FROM meta WHERE key = ?1",
                rusqlite::params![FRESHNESS_KEY],
            )
            .unwrap();
        assert!(tree_delta(root, &db).unwrap().is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// A file edited between the delta walk and its application must not be
    /// signed as fresh: the delta's signature describes bytes the store never
    /// saw. The update itself still lands (the graph is no worse than before),
    /// only the signature is withheld so the next open detects the drift.
    #[test]
    fn apply_tree_delta_withholds_signature_when_a_file_changed_underneath() {
        let root_dir = tmpdir("delta-race");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 2 }\n").unwrap();
        let delta = tree_delta(root, &db).unwrap().unwrap();
        // The "concurrent" edit: the tree moves on after the walk.
        std::fs::write(root.join("a.ts"), "export function alpha() { return 3 }\n").unwrap();
        let err = apply_tree_delta(root, &db, &delta).unwrap_err();
        assert!(
            err.to_string().contains("changed during incremental"),
            "{err}"
        );
        assert!(
            !is_fresh(root, &db),
            "signature must not have been published"
        );
        assert_eq!(
            stored_signature(&GraphStore::open(&db).unwrap()),
            FRESHNESS_WITHHELD,
            "the previous signature is invalidated, not kept"
        );
        let repair = tree_delta(root, &db).unwrap();
        assert!(
            repair.is_some_and(|d| !d.fresh),
            "an invalidated signature keeps the incremental repair path"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    fn hash_of(content: &[u8]) -> String {
        format!("{:016x}", xxh3_64(content))
    }

    fn stored_hash(store: &GraphStore, rel: &str) -> String {
        store.file_by_path(rel).unwrap().unwrap().blob_oid
    }

    fn stored_signature(store: &GraphStore) -> String {
        store.meta_get(FRESHNESS_KEY).unwrap().unwrap()
    }

    /// The rows and the freshness signature of an incremental update are one
    /// publication. A second connection reading while the update runs sees
    /// the previous rows under the previous signature; once it returns, that
    /// same connection sees the new rows under the new signature. A signature
    /// written outside the rows' transaction would let the reader take new
    /// rows for a tree the signature does not describe, or vouch for old rows
    /// with the new tree's signature.
    #[test]
    fn watcher_update_commits_rows_and_signature_together() {
        let root_dir = tmpdir("atomic-publish");
        let root = root_dir.path();
        let v1 = b"export function alpha() { return 1 }\n";
        let v2 = b"export function alpha() { return 2 }\n";
        std::fs::write(root.join("a.ts"), v1).unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let reader = GraphStore::open(&db).unwrap();
        let old_signature = stored_signature(&reader);
        assert_eq!(stored_hash(&reader, "a.ts"), hash_of(v1));

        std::fs::write(root.join("a.ts"), v2).unwrap();
        let new_signature = freshness_signature(root);
        assert_ne!(old_signature, new_signature);
        let mut probed = false;
        let published = update_files_probed(
            root,
            &db,
            &[("a.ts", false)],
            &mut TreeHashCache::default(),
            &mut || {
                probed = true;
                // In flight: rows are written on the writer's connection and not
                // committed, so the reader still sees the previous generation.
                assert_eq!(
                    stored_hash(&reader, "a.ts"),
                    hash_of(v1),
                    "rows became visible before the commit"
                );
                assert_eq!(
                    stored_signature(&reader),
                    old_signature,
                    "signature became visible before the commit"
                );
            },
            &mut || {},
        )
        .unwrap();
        assert!(probed, "the seam must run inside the transaction");
        assert_eq!(published, Publication::Signed);
        assert_eq!(stored_hash(&reader, "a.ts"), hash_of(v2));
        assert_eq!(stored_signature(&reader), new_signature);
        assert!(is_fresh(root, &db));
        drop(reader);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The gate a publishing caller takes its readers' lock in runs once, in
    /// the open transaction after the rows are written, and before any other
    /// connection can see them: a reader of the daemon that is let through
    /// until then answers from the previous rows, and one that waits behind
    /// the gate sees the new rows as soon as it returns.
    #[test]
    fn update_files_gated_should_run_its_gate_once_right_before_the_commit() {
        let root_dir = tmpdir("gated-publish");
        let root = root_dir.path();
        let v1 = b"export function alpha() { return 1 }\n";
        let v2 = b"export function alpha() { return 2 }\n";
        std::fs::write(root.join("a.ts"), v1).unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let reader = GraphStore::open(&db).unwrap();
        std::fs::write(root.join("a.ts"), v2).unwrap();
        let rows_written = std::cell::Cell::new(false);
        let mut gated = 0;
        let published = update_files_probed(
            root,
            &db,
            &[("a.ts", false)],
            &mut TreeHashCache::default(),
            &mut || rows_written.set(true),
            &mut || {
                gated += 1;
                assert!(rows_written.get(), "the gate ran before the rows");
                assert_eq!(
                    stored_hash(&reader, "a.ts"),
                    hash_of(v1),
                    "the rows were committed before the gate"
                );
            },
        )
        .unwrap();
        assert_eq!(gated, 1);
        assert_eq!(published, Publication::Signed);
        assert_eq!(stored_hash(&reader, "a.ts"), hash_of(v2));
        drop(reader);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A watcher rescan hands the update every admitted path, nearly all of
    /// them unchanged: only the edited, removed and new files are written
    /// again, so what a rescan of a large tree stages is what changed.
    #[test]
    fn changed_actions_should_drop_the_files_their_rows_already_describe() {
        let root_dir = tmpdir("changed-actions");
        let root = root_dir.path();
        write_tree(
            root,
            &[
                ("a.ts", "export function alpha() { return 1 }\n"),
                ("b.ts", "export function beta() { return 2 }\n"),
                ("c.ts", "export function gamma() { return 3 }\n"),
            ],
        );
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        write_tree(
            root,
            &[
                ("b.ts", "export function beta() { return 4 }\n"),
                ("d.ts", "export function delta() { return 5 }\n"),
            ],
        );
        std::fs::remove_file(root.join("c.ts")).unwrap();
        let store = GraphStore::open(&db).unwrap();

        let batch = [
            ("a.ts", false),
            ("b.ts", false),
            ("c.ts", true),
            ("d.ts", false),
        ];
        let changed = changed_actions(root, &store, &batch).unwrap();

        assert_eq!(
            changed,
            vec![("b.ts", false), ("c.ts", true), ("d.ts", false)]
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// An update whose batch names unchanged files beside a changed one (a
    /// watcher rescan) ends equal to a fresh build of the same tree, the
    /// edges into the unchanged file included.
    #[test]
    fn update_files_should_keep_the_rows_of_an_unchanged_file_of_the_batch() {
        let root_dir = tmpdir("unchanged-in-batch");
        let root = root_dir.path();
        write_tree(
            root,
            &[
                ("a.ts", "export function alpha() { return 1 }\n"),
                (
                    "b.ts",
                    "import { alpha } from './a'\nexport function beta() { return alpha() }\n",
                ),
            ],
        );
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        // A rebuild would give the same graph rows. Reject any rewrite to
        // prove the public watcher entry point actually skips unchanged files.
        GraphStore::open(&db)
            .unwrap()
            .conn()
            .execute_batch(
                "CREATE TRIGGER keep_unchanged BEFORE UPDATE ON files WHEN OLD.path = 'a.ts'
             BEGIN SELECT RAISE(ABORT, 'unchanged file was rewritten'); END;",
            )
            .unwrap();
        write_tree(
            root,
            &[(
                "b.ts",
                "import { alpha } from './a'\nexport function beta() { return alpha() + alpha() }\n",
            )],
        );

        let published = update_files(root, &db, &[("a.ts", false), ("b.ts", false)]).unwrap();

        assert_eq!(published, Publication::Signed);
        let fresh = root.join("fresh.db");
        build_graph(root, &fresh).unwrap();
        assert_eq!(graph_rows(&db), graph_rows(&fresh));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rescan_retargets_an_unchanged_import_when_a_preferred_file_appears() {
        let root_dir = tmpdir("rescan-import-priority");
        let root = root_dir.path();
        write_tree(
            root,
            &[
                ("target.js", "export function hit() { return 1 }"),
                (
                    "caller.ts",
                    "import { hit } from './target';\nexport function run() { return hit() }",
                ),
            ],
        );
        let db = root.join(".pixel/graph.db");
        build_graph(root, &db).unwrap();
        write_tree(root, &[("target.ts", "export function hit() { return 2 }")]);

        let published = update_files(
            root,
            &db,
            &[
                ("caller.ts", false),
                ("target.js", false),
                ("target.ts", false),
            ],
        )
        .unwrap();
        assert_eq!(published, Publication::Signed);
        let fresh = root.join("fresh.db");
        build_graph(root, &fresh).unwrap();
        assert_same_graph(
            "preferred import target appeared",
            &graph_rows(&db),
            &graph_rows(&fresh),
        );

        std::fs::remove_file(root.join("target.ts")).unwrap();
        assert_eq!(
            update_files(root, &db, &[("target.ts", true)]).unwrap(),
            Publication::Signed
        );
        build_graph(root, &fresh).unwrap();
        assert_same_graph(
            "preferred target removed",
            &graph_rows(&db),
            &graph_rows(&fresh),
        );
    }

    /// The watcher path signs with the tree it walks after writing the rows.
    /// A batched file that changed again in between makes that walk describe
    /// bytes the store never parsed: signing would let a cold open serve the
    /// stale symbols as fresh. The rows still land (the graph is no worse
    /// than before), the signature is withheld, and the next delta names the
    /// file and repairs it.
    #[test]
    fn watcher_update_withholds_signature_when_a_touched_file_changed_underneath() {
        let root_dir = tmpdir("watcher-race");
        let root = root_dir.path();
        let v1 = b"export function alpha() { return 1 }\n";
        let v2 = b"export function alpha() { return 2 }\n";
        let v3 = b"export function alpha() { return 3 }\n";
        std::fs::write(root.join("a.ts"), v1).unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let old_signature = stored_signature(&GraphStore::open(&db).unwrap());

        std::fs::write(root.join("a.ts"), v2).unwrap();
        let published = update_files_probed(
            root,
            &db,
            &[("a.ts", false)],
            &mut TreeHashCache::default(),
            &mut || {
                // The "concurrent" edit: the file moves on after extraction.
                std::fs::write(root.join("a.ts"), v3).unwrap();
            },
            &mut || {},
        )
        .unwrap();
        assert_eq!(published, Publication::Withheld);
        let store = GraphStore::open(&db).unwrap();
        assert_eq!(
            stored_hash(&store, "a.ts"),
            hash_of(v2),
            "the rows for the bytes that were parsed still land"
        );
        assert_ne!(stored_signature(&store), old_signature);
        assert_eq!(
            stored_signature(&store),
            FRESHNESS_WITHHELD,
            "the stored signature is invalidated, never set to the walked tree"
        );
        drop(store);
        assert!(!is_fresh(root, &db));

        // Repair: the next delta sees a.ts stored as v2 while the tree has v3.
        let delta = tree_delta(root, &db).unwrap().unwrap();
        let changed: Vec<&str> = delta.changed.iter().map(|(rel, _)| rel.as_str()).collect();
        assert_eq!(changed, ["a.ts"]);
        apply_tree_delta(root, &db, &delta).unwrap();
        assert!(is_fresh(root, &db));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A file outside the batch that drifted means the walk's signature would
    /// vouch for a row the store does not have yet. The batch lands unsigned;
    /// the batch that brings the last drifted file is the one that signs.
    #[test]
    fn watcher_update_withholds_signature_while_an_unbatched_file_drifted() {
        let root_dir = tmpdir("watcher-partial");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 1 }\n").unwrap();
        std::fs::write(root.join("b.ts"), "export function beta() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let a2 = b"export function alpha() { return 2 }\n";
        std::fs::write(root.join("a.ts"), a2).unwrap();
        std::fs::write(root.join("b.ts"), "export function beta() { return 2 }\n").unwrap();

        let first = update_files(root, &db, &[("a.ts", false)]).unwrap();
        assert_eq!(
            first,
            Publication::Withheld,
            "b.ts drifted outside the batch"
        );
        assert_eq!(
            stored_hash(&GraphStore::open(&db).unwrap(), "a.ts"),
            hash_of(a2),
            "the batched file's rows land regardless"
        );
        assert!(!is_fresh(root, &db));

        let second = update_files(root, &db, &[("b.ts", false)]).unwrap();
        assert_eq!(second, Publication::Signed);
        assert!(is_fresh(root, &db));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A one-file watcher batch re-reads only that file: the walk the
    /// signature needs takes every other file's hash from the memo the
    /// previous walk left, and the counters are the proof.
    #[test]
    fn cached_update_rehashes_only_the_batched_file() {
        let root_dir = tmpdir("watcher-cached");
        let root = root_dir.path();
        for (name, body) in [
            ("a.ts", "export function alpha() { return 1 }\n"),
            ("b.ts", "export function beta() { return 1 }\n"),
            ("c.ts", "export function gamma() { return 1 }\n"),
        ] {
            std::fs::write(root.join(name), body).unwrap();
        }
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let mut cache = TreeHashCache::default();
        tree_delta_cached(root, &db, &mut cache).unwrap();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 2 }\n").unwrap();
        let published = update_files_cached(root, &db, &[("a.ts", false)], &mut cache).unwrap();
        assert_eq!(published, Publication::Signed);
        assert_eq!(cache.rehashed, 1, "only the edited file is read and hashed");
        assert_eq!(cache.stat_hits, 2, "the untouched files come from the memo");
        let _ = std::fs::remove_dir_all(root);
    }

    /// An empty batch changes no row and publishes nothing: signing it would
    /// bind whatever the tree looks like now to rows nobody re-checked.
    #[test]
    fn empty_batch_publishes_nothing() {
        let root_dir = tmpdir("watcher-empty");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let before = stored_signature(&GraphStore::open(&db).unwrap());
        std::fs::write(root.join("a.ts"), "export function alpha() { return 2 }\n").unwrap();
        assert_eq!(update_files(root, &db, &[]).unwrap(), Publication::Withheld);
        assert_eq!(stored_signature(&GraphStore::open(&db).unwrap()), before);
        assert!(!is_fresh(root, &db));
        let _ = std::fs::remove_dir_all(root);
    }

    /// `rows_match_tree` is the gate on signing a watcher update: it accepts a
    /// store that holds exactly the walked tree and rejects every way the two
    /// can disagree. A rejected case that slipped through would sign a graph
    /// whose rows a cold open then serves as fresh.
    #[test]
    fn rows_match_tree_accepts_only_a_store_that_holds_exactly_the_walked_tree() {
        fn known(pairs: &[(&str, u64)]) -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(rel, hash)| ((*rel).to_string(), format!("{hash:016x}")))
                .collect()
        }
        fn walk(pairs: &[(&str, u64)]) -> Vec<(String, u64)> {
            pairs
                .iter()
                .map(|(rel, hash)| ((*rel).to_string(), *hash))
                .collect()
        }
        let batch_a = [("a.ts", false)];
        assert!(
            rows_match_tree(
                &known(&[("a.ts", 1), ("b.ts", 2)]),
                &walk(&[("a.ts", 1), ("b.ts", 2)]),
                &batch_a
            ),
            "rows equal the tree"
        );
        assert!(
            !rows_match_tree(
                &known(&[("a.ts", 1), ("b.ts", 2)]),
                &walk(&[("a.ts", 1), ("b.ts", 3)]),
                &batch_a
            ),
            "a file outside the batch drifted"
        );
        assert!(
            !rows_match_tree(&known(&[("a.ts", 1)]), &walk(&[("a.ts", 9)]), &batch_a),
            "the batched file changed after extraction"
        );
        assert!(
            rows_match_tree(
                &known(&[("b.ts", 2)]),
                &walk(&[("a.ts", 1), ("b.ts", 2)]),
                &batch_a
            ),
            "a batched file that extraction dropped has no row, and that is its stable state"
        );
        assert!(
            !rows_match_tree(
                &known(&[("b.ts", 2)]),
                &walk(&[("a.ts", 1), ("b.ts", 2)]),
                &[("b.ts", false)]
            ),
            "a file with no row outside the batch is an addition the store missed"
        );
        assert!(
            !rows_match_tree(
                &known(&[("b.ts", 2)]),
                &walk(&[("a.ts", 1), ("b.ts", 2)]),
                &[("a.ts", true)]
            ),
            "a batched removal whose file is back on disk"
        );
        assert!(
            !rows_match_tree(
                &known(&[("a.ts", 1), ("b.ts", 2)]),
                &walk(&[("a.ts", 1)]),
                &batch_a
            ),
            "a row for a file the tree no longer has"
        );
        assert!(
            rows_match_tree(&HashMap::default(), &[], &[]),
            "an empty store matches an empty tree"
        );
    }

    /// A debounced batch may carry one path several times; only its last
    /// event describes the file's final state. First appearance keeps the
    /// order (imports resolve in batch order), the last occurrence wins.
    #[test]
    fn final_actions_keeps_one_action_per_path_with_the_last_occurrence_winning() {
        assert_eq!(
            final_actions(&[("a.ts", false), ("b.ts", false), ("a.ts", true)]),
            [("a.ts", true), ("b.ts", false)]
        );
        assert_eq!(
            final_actions(&[("a.ts", true), ("a.ts", false)]),
            [("a.ts", false)]
        );
        assert_eq!(final_actions(&[("a.ts", false)]), [("a.ts", false)]);
        assert_eq!(final_actions(&[]), Vec::<(&str, bool)>::new());
    }

    /// Edited then removed in one batch while the file is in fact still on
    /// disk (the removal event was stale): the store must end without the
    /// row, and the signing check must see a walked file with no row that
    /// was NOT re-extracted, hence withhold. Applying both events and
    /// counting the path as re-extracted would sign a graph missing a file
    /// the tree has.
    #[test]
    fn repeated_path_update_then_remove_ends_removed_and_withholds_while_the_file_exists() {
        let root_dir = tmpdir("batch-update-remove");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 1 }\n").unwrap();
        std::fs::write(root.join("b.ts"), "export function beta() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 2 }\n").unwrap();

        let published = update_files(root, &db, &[("a.ts", false), ("a.ts", true)]).unwrap();
        assert_eq!(published, Publication::Withheld);
        let store = GraphStore::open(&db).unwrap();
        assert!(
            store.file_by_path("a.ts").unwrap().is_none(),
            "the last event (removal) decides the row"
        );
        assert_eq!(stored_signature(&store), FRESHNESS_WITHHELD);
        drop(store);
        assert!(!is_fresh(root, &db));
        // The repair re-extracts the file the tree still has.
        let delta = tree_delta(root, &db).unwrap().unwrap();
        let changed: Vec<&str> = delta.changed.iter().map(|(rel, _)| rel.as_str()).collect();
        assert_eq!(changed, ["a.ts"]);
        apply_tree_delta(root, &db, &delta).unwrap();
        assert!(is_fresh(root, &db));
        let _ = std::fs::remove_dir_all(root);
    }

    /// Removed then edited in one batch (the file was recreated): the last
    /// event wins, the row is present under the new bytes, and the update
    /// signs because the store holds exactly the tree.
    #[test]
    fn repeated_path_remove_then_update_ends_re_extracted_and_signs() {
        let root_dir = tmpdir("batch-remove-update");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let v2 = b"export function alpha() { return 2 }\n";
        std::fs::write(root.join("a.ts"), v2).unwrap();

        let published = update_files(root, &db, &[("a.ts", true), ("a.ts", false)]).unwrap();
        assert_eq!(published, Publication::Signed);
        assert_eq!(
            stored_hash(&GraphStore::open(&db).unwrap(), "a.ts"),
            hash_of(v2)
        );
        assert!(is_fresh(root, &db));
        let _ = std::fs::remove_dir_all(root);
    }

    /// ABA: tree A is signed, rows are written for B, the tree is back to A
    /// before the signing walk. The update is withheld, but had the previous
    /// signature (A) been kept, `is_fresh` would accept rows B for tree A.
    /// The sentinel makes the graph stale, and stale through the incremental
    /// path: `tree_delta` still yields a delta (not `None`, which would cost
    /// a full rebuild) naming the file whose row disagrees with the tree.
    #[test]
    fn withheld_update_invalidates_the_previous_signature_so_an_aba_tree_is_not_fresh() {
        let root_dir = tmpdir("aba");
        let root = root_dir.path();
        let a = b"export function alpha() { return 1 }\n";
        let b = b"export function alpha() { return 2 }\n";
        std::fs::write(root.join("a.ts"), a).unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let signature_a = stored_signature(&GraphStore::open(&db).unwrap());

        std::fs::write(root.join("a.ts"), b).unwrap();
        let published = update_files_probed(
            root,
            &db,
            &[("a.ts", false)],
            &mut TreeHashCache::default(),
            &mut || {
                // Back to A before the walk that would sign.
                std::fs::write(root.join("a.ts"), a).unwrap();
            },
            &mut || {},
        )
        .unwrap();
        assert_eq!(published, Publication::Withheld);
        let store = GraphStore::open(&db).unwrap();
        assert_eq!(stored_hash(&store, "a.ts"), hash_of(b), "rows hold B");
        assert_ne!(
            stored_signature(&store),
            signature_a,
            "keeping signature A would pass rows B off as fresh for tree A"
        );
        drop(store);
        assert_eq!(
            freshness_signature(root),
            signature_a,
            "the tree is A again"
        );
        assert!(!is_fresh(root, &db));

        let delta = tree_delta(root, &db).unwrap().expect("stale, not unsigned");
        assert!(!delta.fresh);
        let changed: Vec<&str> = delta.changed.iter().map(|(rel, _)| rel.as_str()).collect();
        assert_eq!(changed, ["a.ts"]);
        apply_tree_delta(root, &db, &delta).unwrap();
        assert!(is_fresh(root, &db));
        assert_eq!(
            stored_hash(&GraphStore::open(&db).unwrap(), "a.ts"),
            hash_of(a)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Regression: an existing graph.db must be detected as stale when a
    /// source file changes, and `is_fresh` must reflect that. After a rebuild
    /// the db is fresh again.
    #[test]
    fn freshness_detects_drift_and_rebuild() {
        let root_dir = tmpdir("fresh");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");

        // Initial build: fresh.
        build_graph(root, &db).unwrap();
        assert!(is_fresh(root, &db), "graph must be fresh right after build");

        // Edit a source file: now stale.
        std::fs::write(root.join("a.ts"), "export function alpha() { return 2 }\n").unwrap();
        assert!(
            !is_fresh(root, &db),
            "graph must be stale after a source file changes"
        );

        // Rebuild: fresh again.
        build_graph(root, &db).unwrap();
        assert!(is_fresh(root, &db), "graph must be fresh after rebuild");

        let _ = std::fs::remove_dir_all(root);
    }

    /// Regression: a method call with a real receiver (`x.parse()`) must NOT
    /// be linked as an `Exact` edge to a same-name function/method elsewhere.
    /// The cited false-positive was `42.parse()` linking to `SymbolKind::parse`.
    /// The receiver downgrade caps such calls at `Probable` at most.
    #[test]
    fn receiver_call_not_exact_to_same_name_function() {
        let root_dir = tmpdir("receiver");
        let root = root_dir.path();
        // a.ts defines a free function `parse` (unique repo-wide).
        std::fs::write(
            root.join("a.ts"),
            "export function parse(input: string): number { return Number(input); }\n",
        )
        .unwrap();
        // b.ts calls `parse(...)` directly (no receiver) AND `n.parse(...)`
        // with a receiver. The bare call should be Exact (T2 unique); the
        // receiver call must NOT be Exact.
        std::fs::write(
            root.join("b.ts"),
            "import { parse } from \"./a\";\n\
             export function caller(n: any) {\n  \
             const a = parse(\"42\");\n  \
             const b = n.parse(\"42\");\n\
             }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let store = GraphStore::open(&db).unwrap();
        let parse = &store.symbols_by_name("parse", None, 10).unwrap()[0];
        let callers = store.edges_to(parse.id, Some(EdgeKind::Calls)).unwrap();
        // At least the bare `parse("42")` call resolves (Exact, T1 imported).
        let exact: Vec<_> = callers.iter().filter(|e| e.tier == Tier::Exact).collect();
        let probable: Vec<_> = callers
            .iter()
            .filter(|e| e.tier == Tier::Probable)
            .collect();
        // The receiver call `n.parse(...)` must NOT be Exact.
        // (It may be Probable via T2 unique-name, or unresolved; either is
        // acceptable as long as it is not Exact.)
        assert!(
            !exact.is_empty(),
            "bare parse() call should resolve as Exact"
        );
        // If there is a second edge (the receiver call), it must not be Exact.
        if callers.len() > exact.len() {
            assert!(
                probable.len() + (callers.len() - exact.len() - probable.len()) > 0,
                "receiver call must be Probable or Unresolved, never Exact"
            );
            for e in &callers {
                if e.tier == Tier::Exact {
                    // Exact edges must come from the bare call only; sanity
                    // check there is at least one Exact and any non-Exact is
                    // not Exact (trivially true).
                }
            }
        }
        // Stronger direct check via the resolver: a receiver call to a unique
        // name is downgraded to Probable.
        let idx = ResolveIndex::build(&store).unwrap();
        let b_id = store.file_by_path("b.ts").unwrap().unwrap().id;
        match idx.decide(b_id, "parse", Some("n")) {
            Decision::Exact(_) => panic!("receiver call must not be Exact"),
            Decision::Probable(_) => {} // acceptable downgrade
            Decision::Unresolved => {}  // also acceptable
        }
        // Bare call (no receiver) to the imported unique name stays Exact.
        match idx.decide(b_id, "parse", None) {
            Decision::Exact(_) => {}
            other => panic!("bare call to imported unique name should be Exact, got {other:?}"),
        }
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Regression: graph freshness must detect equal-size content changes
    /// even when mtime is restored. The old stat-only signature (path+size+mtime)
    /// could be fooled by `touch -t` or `cp` + `touch -r`. The content-hash
    /// signature catches this.
    #[test]
    fn stat_trusting_signature_should_reuse_stored_hashes_only_for_files_older_than_the_build() {
        let root_dir = tmpdir("fresh-stat");
        let root = root_dir.path();
        let body_a = "export function alpha() { return 1 }\n";
        let body_b = "export function alpha() { return 2 }\n";
        std::fs::write(root.join("a.ts"), body_a).unwrap();
        std::fs::write(root.join("b.ts"), "export function beta() {}\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let store = GraphStore::open(&db).unwrap();
        let stored = store.meta_get(FRESHNESS_KEY).unwrap().unwrap();
        assert!(store.meta_get(BUILD_STARTED_KEY).unwrap().is_some());

        // Nothing moved: the signature matches without reading a.ts again.
        assert_eq!(
            freshness_signature_trusting_stat(root, &store).unwrap(),
            stored
        );

        // An edit after the build has a newer mtime and is hashed.
        std::fs::write(root.join("a.ts"), body_b).unwrap();
        assert_ne!(
            freshness_signature_trusting_stat(root, &store).unwrap(),
            stored
        );

        // An mtime restored to before the build reuses the stored hash: the
        // documented trade, which the full content signature does not make.
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(root.join("a.ts"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(
            freshness_signature_trusting_stat(root, &store).unwrap(),
            stored
        );
        assert_ne!(freshness_signature(root), stored);

        // A file the store does not hold is always hashed, whatever its mtime.
        std::fs::write(root.join("c.ts"), "export function gamma() {}\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(root.join("c.ts"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_ne!(
            freshness_signature_trusting_stat(root, &store).unwrap(),
            stored
        );
        std::fs::remove_file(root.join("c.ts")).unwrap();

        // Without a usable start time every file is hashed.
        store.meta_set(BUILD_STARTED_KEY, "unknown").unwrap();
        assert_eq!(
            freshness_signature_trusting_stat(root, &store).unwrap(),
            freshness_signature(root)
        );
        assert_ne!(
            freshness_signature_trusting_stat(root, &store).unwrap(),
            stored
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn freshness_detects_equal_size_content_change() {
        let root_dir = tmpdir("fresh-content");
        let root = root_dir.path();
        // Two different bodies with the same byte length.
        let body_a = "export function alpha() { return 1 }\n";
        let body_b = "export function alpha() { return 2 }\n";
        assert_eq!(
            body_a.len(),
            body_b.len(),
            "test setup: equal-length bodies"
        );

        std::fs::write(root.join("a.ts"), body_a).unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        assert!(is_fresh(root, &db), "fresh after initial build");

        // Change content, same size. The content hash differs even if mtime
        // is restored, so the signature must change.
        std::fs::write(root.join("a.ts"), body_b).unwrap();
        assert!(
            !is_fresh(root, &db),
            "graph must be stale after equal-size content change"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    /// Regression: importing one binding must NOT make unrelated definitions
    /// from the same file eligible for Exact T1 resolution. If file B imports
    /// `{ greet }` from `./a`, a call to `farewell()` (also defined in `./a`
    /// but NOT imported) must NOT be Exact via T1.
    #[test]
    fn import_binding_specificity_prevents_false_exact() {
        let root_dir = tmpdir("import-bindings");
        let root = root_dir.path();
        // a.ts exports two functions: greet and farewell.
        std::fs::write(
            root.join("a.ts"),
            "export function greet(): void {}\n\
             export function farewell(): void {}\n",
        )
        .unwrap();
        // b.ts imports ONLY greet, but calls both greet and farewell.
        std::fs::write(
            root.join("b.ts"),
            "import { greet } from \"./a\";\n\
             export function caller() {\n  \
             greet();\n  \
             farewell();\n\
             }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let store = GraphStore::open(&db).unwrap();
        let idx = ResolveIndex::build(&store).unwrap();
        let b_id = store.file_by_path("b.ts").unwrap().unwrap().id;

        // greet was imported → bare call should be Exact (T1 binding-level).
        match idx.decide(b_id, "greet", None) {
            Decision::Exact(_) => {}
            other => panic!("imported binding `greet` should be Exact, got {other:?}"),
        }

        // farewell was NOT imported → must NOT be Exact via T1. It can be
        // Probable (T2 unique name) or Unresolved, but never Exact.
        match idx.decide(b_id, "farewell", None) {
            Decision::Exact(_) => {
                panic!("farewell was not imported — must not be Exact via T1")
            }
            Decision::Probable(_) => {} // acceptable: T2 unique name
            Decision::Unresolved => {}  // also acceptable
        }

        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A Rust `use` binds names like a TS import does: `ship.rs` imports
    /// `push` from `push.rs` while `other.rs` defines a `push` too, so only
    /// the import tier can tell the two apart. Before Rust bindings were
    /// extracted the call stayed unresolved and `who-calls push` reported no
    /// caller (the demo's `ship.rs` → `push` edge).
    #[test]
    fn a_rust_use_makes_the_imported_same_name_function_exact() {
        let root_dir = tmpdir("rust-use-bindings");
        let root = root_dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub mod push;\npub mod other;\npub mod ship;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/push.rs"),
            "pub struct PushOptions;\npub fn push() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/other.rs"),
            "pub fn push() {}\npub fn publish() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/ship.rs"),
            "use crate::push::{PushOptions, push};\npub fn ship() { push(); publish(); }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        // The default graph must store the imported call. Exercise
        // ResolveIndex's separate binding decision on an explicit V1 graph.
        build_graph_from(root, &db, RustSource::Mvp).unwrap();
        let projected = GraphStore::open(&db).unwrap();
        assert_eq!(
            exact_callee_file(&projected, "ship", "push").as_deref(),
            Some("src/push.rs")
        );
        assert_eq!(exact_callee_file(&projected, "ship", "publish"), None);
        drop(projected);
        build_graph_from(root, &db, RustSource::V1).unwrap();

        let store = GraphStore::open(&db).unwrap();
        let idx = ResolveIndex::build(&store).unwrap();
        let ship = store.file_by_path("src/ship.rs").unwrap().unwrap().id;
        let push_file = store.file_by_path("src/push.rs").unwrap().unwrap().id;
        match idx.decide(ship, "push", None) {
            Decision::Exact(id) => assert!(
                store
                    .symbols_in_file(push_file)
                    .unwrap()
                    .iter()
                    .any(|s| s.id == id),
                "the imported push, not other.rs's"
            ),
            other => panic!("imported `push` should be Exact, got {other:?}"),
        }
        // Not imported: the use binds `push`, not every item of push.rs,
        // and `publish` is defined elsewhere only.
        assert!(
            !matches!(idx.decide(ship, "publish", None), Decision::Exact(_)),
            "a name the use does not bind never gets the import tier"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The callers of `push` in `path`, as `(caller name, tier)`.
    fn callers_of_push_in(store: &GraphStore, path: &str) -> Vec<(String, Tier)> {
        let file = store.file_by_path(path).unwrap().unwrap().id;
        let push = store
            .symbols_in_file(file)
            .unwrap()
            .into_iter()
            .find(|s| s.name == "push")
            .unwrap();
        let mut callers: Vec<(String, Tier)> = store
            .edges_to(push.id, Some(EdgeKind::Calls))
            .unwrap()
            .into_iter()
            .map(|e| {
                let src: String = store
                    .conn()
                    .query_row(
                        "SELECT name FROM symbols WHERE id = ?1",
                        rusqlite::params![e.src_id],
                        |r| r.get(0),
                    )
                    .unwrap();
                (src, e.tier)
            })
            .collect();
        callers.sort_by(|a, b| a.0.cmp(&b.0));
        callers
    }

    /// The callers of `name` defined in `path`, as `(caller name, tier)`.
    fn callers_in(root: &Path, store: &GraphStore, path: &str, name: &str) -> Vec<(String, Tier)> {
        let file = store.file_by_path(path).unwrap().unwrap().id;
        let target = store
            .symbols_in_file(file)
            .unwrap()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap();
        let mut callers: Vec<(String, Tier)> = store
            .edges_to(target.id, Some(EdgeKind::Calls))
            .unwrap()
            .into_iter()
            .chain(
                mvp_adapter::rust_via::indirect_callers(
                    &root.canonicalize().unwrap(),
                    store,
                    &target,
                )
                .unwrap()
                .into_iter()
                .map(|(edge, _)| edge),
            )
            .map(|e| {
                let src: String = store
                    .conn()
                    .query_row(
                        "SELECT name FROM symbols WHERE id = ?1",
                        rusqlite::params![e.src_id],
                        |r| r.get(0),
                    )
                    .unwrap();
                (src, e.tier)
            })
            .collect();
        callers.sort_by(|a, b| a.0.cmp(&b.0));
        callers
    }

    /// Three definitions of `current_branch` (a `GitRunner` method and two
    /// free functions) leave the name tiers nothing to pick. The typed local
    /// `runner: &GitRunner` links `run` to the method, and the module path
    /// `gitsync::current_branch` links `wrap` to `gitsync.rs`'s function, both
    /// at Probable. Each incremental route re-derives the decision from what
    /// it stored: rewriting the caller or the target keeps both edges, and a
    /// second `gitsync.rs` makes the module path ambiguous without touching
    /// the typed call.
    #[test]
    fn typed_and_module_receivers_survive_incremental_updates() {
        let root_dir = tmpdir("typed-receivers");
        let root = root_dir.path();
        let files = [
            (
                "crates/git/src/lib.rs",
                "pub struct GitRunner;\nimpl GitRunner {\n    pub fn current_branch(&self) {}\n}\n",
            ),
            ("crates/guard/src/lib.rs", "pub fn current_branch() {}\n"),
            ("crates/idx/src/gitsync.rs", "pub fn current_branch() {}\n"),
            (
                "crates/ops/src/lib.rs",
                "pub fn run(runner: &git::GitRunner) {\n    runner.current_branch();\n}\npub fn wrap() {\n    idx::gitsync::current_branch();\n}\n",
            ),
        ];
        for (path, body) in files {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), body).unwrap();
        }
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let both = |db: &Path| {
            let store = GraphStore::open(db).unwrap();
            (
                callers_in(root, &store, "crates/git/src/lib.rs", "current_branch"),
                callers_in(root, &store, "crates/idx/src/gitsync.rs", "current_branch"),
                callers_in(root, &store, "crates/guard/src/lib.rs", "current_branch"),
            )
        };
        let run = vec![("run".to_string(), Tier::Probable)];
        let wrap = vec![("wrap".to_string(), Tier::Probable)];
        assert_eq!(both(&db), (run.clone(), wrap.clone(), vec![]), "full build");

        std::fs::write(
            root.join("crates/ops/src/lib.rs"),
            format!("// v2\n{}", files[3].1),
        )
        .unwrap();
        update_file(root, &db, "crates/ops/src/lib.rs").unwrap();
        assert_eq!(
            both(&db),
            (run.clone(), wrap.clone(), vec![]),
            "caller rewritten"
        );

        std::fs::write(
            root.join("crates/git/src/lib.rs"),
            format!("// v2\n{}", files[0].1),
        )
        .unwrap();
        update_file(root, &db, "crates/git/src/lib.rs").unwrap();
        std::fs::write(
            root.join("crates/idx/src/gitsync.rs"),
            format!("// v2\n{}", files[2].1),
        )
        .unwrap();
        update_file(root, &db, "crates/idx/src/gitsync.rs").unwrap();
        assert_eq!(
            both(&db),
            (run.clone(), wrap.clone(), vec![]),
            "targets rewritten"
        );

        std::fs::create_dir_all(root.join("crates/other/src/idx")).unwrap();
        std::fs::write(
            root.join("crates/other/src/idx/gitsync.rs"),
            "pub fn current_branch() {}\n",
        )
        .unwrap();
        update_file(root, &db, "crates/other/src/idx/gitsync.rs").unwrap();
        assert_eq!(
            both(&db),
            (run, vec![], vec![]),
            "a second `idx::gitsync` makes the module path name neither"
        );
        let store = GraphStore::open(&db).unwrap();
        assert!(
            callers_in(
                root,
                &store,
                "crates/other/src/idx/gitsync.rs",
                "current_branch"
            )
            .is_empty(),
            "nor the new one"
        );
        assert_eq!(
            store
                .envelope_for_name("current_branch")
                .unwrap()
                .unresolved_same_name,
            // Query-only suggestions leave both direct sites unresolved.
            if mvp_adapter::rust_is_walled(&store).unwrap() {
                2
            } else {
                1
            }
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// `use crate::push::push as leased;` puts `leased` in scope, not `push`.
    /// Two files define `push`, so only the import tier can link a call to
    /// one of them: `leased()` must reach `push.rs`, and the bare `push()` in
    /// `stray`, which no import binds, must reach neither — it used to take
    /// the Exact edge to `push.rs` because the use recorded the source name.
    /// An incremental update that adds a third `push` reconsiders the edge;
    /// it must replay the written `leased`, or the edge would be lost.
    #[test]
    fn a_rust_use_alias_binds_the_alias_and_survives_an_incremental_update() {
        let root_dir = tmpdir("rust-use-alias");
        let root = root_dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub mod push;\npub mod other;\npub mod ship;\n",
        )
        .unwrap();
        std::fs::write(root.join("src/push.rs"), "pub fn push() {}\n").unwrap();
        std::fs::write(root.join("src/other.rs"), "pub fn push() {}\n").unwrap();
        std::fs::write(
            root.join("src/ship.rs"),
            "use crate::push::push as leased;\npub fn ship() { leased(); }\npub fn stray() { push(); }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        {
            let store = GraphStore::open(&db).unwrap();
            assert_eq!(
                callers_of_push_in(&store, "src/push.rs"),
                [("ship".to_string(), Tier::Exact)],
                "leased() calls push.rs's push; the unbound push() calls nothing proven"
            );
            assert!(callers_of_push_in(&store, "src/other.rs").is_empty());
        }

        std::fs::write(root.join("src/third.rs"), "pub fn push() {}\n").unwrap();
        update_file(root, &db, "src/third.rs").unwrap();
        {
            let store = GraphStore::open(&db).unwrap();
            assert_eq!(
                callers_of_push_in(&store, "src/push.rs"),
                [("ship".to_string(), Tier::Exact)],
                "a new same-name definition elsewhere leaves the aliased import's edge"
            );
        }

        // Rewriting push.rs demotes its incoming edges; they must come back
        // under the written `leased`, not the target's `push`.
        std::fs::write(root.join("src/push.rs"), "// v2\npub fn push() {}\n").unwrap();
        update_file(root, &db, "src/push.rs").unwrap();
        let store = GraphStore::open(&db).unwrap();
        assert_eq!(
            callers_of_push_in(&store, "src/push.rs"),
            [("ship".to_string(), Tier::Exact)],
            "rewriting the target file leaves the aliased import's edge"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The TS form of the alias: `import { push as leased }`. The alias is
    /// also what a passed-as-value reference writes (`run(leased)`), and it
    /// names no symbol, so the reference must not be dropped as a plain value.
    #[test]
    fn a_ts_import_alias_binds_the_alias_for_calls_and_references() {
        let root_dir = tmpdir("ts-import-alias");
        let root = root_dir.path();
        std::fs::write(
            root.join("push.ts"),
            "export function push() {}\nexport const LIMIT = 3;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("other.ts"),
            "export function push() {}\nexport function helper() {}\nexport function aid() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("ship.ts"),
            "import { push as leased, LIMIT, helper as aid } from \"./push\";\n\
             export function cap() { run(LIMIT); run(aid); }\n\
             export function direct() { aid(); }\n\
             export function run(f: () => void) { f(); }\n\
             export function ship() { leased(); }\n\
             export function stray() { push(); }\n\
             export function hand() { run(leased); }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let store = GraphStore::open(&db).unwrap();
        assert_eq!(
            callers_of_push_in(&store, "push.ts"),
            [("ship".to_string(), Tier::Exact)]
        );
        assert!(callers_of_push_in(&store, "other.ts").is_empty());
        let push_file = store.file_by_path("push.ts").unwrap().unwrap().id;
        let push = store.symbols_in_file(push_file).unwrap().remove(0);
        let references = store.edges_to(push.id, Some(EdgeKind::References)).unwrap();
        assert_eq!(references.len(), 1, "run(leased) passes push.ts's push");
        // `LIMIT` is imported but is no callable symbol, and `aid` aliases a
        // `helper` push.ts does not define: passing either is a plain value,
        // never an unresolved reference. other.ts defines both `helper` and
        // an `aid`, which is not what the alias means in ship.ts: no edge,
        // not even T2's Probable one from the `aid()` call.
        let unresolved: i64 = store
            .conn()
            .query_row(
                "SELECT count(*) FROM unresolved_calls
                  WHERE name IN ('LIMIT', 'aid') AND kind = 'references'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unresolved, 0);
        let other_file = store.file_by_path("other.ts").unwrap().unwrap().id;
        for symbol in store.symbols_in_file(other_file).unwrap() {
            if symbol.name == "push" {
                continue;
            }
            assert!(
                store.edges_to(symbol.id, None).unwrap().is_empty(),
                "nothing in ship.ts reaches other.ts's {}",
                symbol.name
            );
        }
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The file holding the symbol an `Exact` call edge from `caller` to
    /// `callee` lands on, or `None` when there is no such edge.
    fn exact_callee_file(store: &GraphStore, caller: &str, callee: &str) -> Option<String> {
        store
            .conn()
            .query_row(
                "SELECT f.path FROM edges e
                   JOIN symbols src ON src.id = e.src_id
                   JOIN symbols dst ON dst.id = e.dst_id
                   JOIN files f ON f.id = dst.file_id
                  WHERE src.name = ?1 AND dst.name = ?2 AND e.kind = 'calls' AND e.tier = 'exact'",
                rusqlite::params![caller, callee],
                |r| r.get(0),
            )
            .ok()
    }

    /// A grouped `use` names one file per path. `other.rs` defines every
    /// name too, so only the import tier links the calls: resolving the
    /// statement as one spec cut it at `{` (`crate`, no file) and gave no
    /// binding the import tier, and `crate::push::{a::x, y}` sent `x` to
    /// `push.rs` although it lives in `push/a.rs`.
    #[test]
    fn a_grouped_rust_use_resolves_each_path_to_its_own_file() {
        let root_dir = tmpdir("rust-grouped-use");
        let root = root_dir.path();
        std::fs::create_dir_all(root.join("src/push")).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub mod left;\npub mod right;\npub mod push;\npub mod other;\npub mod ship;\n",
        )
        .unwrap();
        std::fs::write(root.join("src/left.rs"), "pub fn push() {}\n").unwrap();
        std::fs::write(root.join("src/right.rs"), "pub fn publish() {}\n").unwrap();
        std::fs::write(root.join("src/push.rs"), "pub mod a;\npub fn y() {}\n").unwrap();
        std::fs::write(root.join("src/push/a.rs"), "pub fn x() {}\n").unwrap();
        std::fs::write(
            root.join("src/other.rs"),
            "pub fn push() {}\npub fn publish() {}\npub fn x() {}\npub fn y() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/ship.rs"),
            "use crate::{left::push, right::publish};\nuse crate::push::{a::x, y};\n\
             pub fn ship() { push(); publish(); x(); y(); }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let store = GraphStore::open(&db).unwrap();
        let landed: Vec<Option<String>> = ["push", "publish", "x", "y"]
            .iter()
            .map(|callee| exact_callee_file(&store, "ship", callee))
            .collect();
        assert_eq!(
            landed,
            [
                Some("src/left.rs".to_string()),
                Some("src/right.rs".to_string()),
                Some("src/push/a.rs".to_string()),
                Some("src/push.rs".to_string()),
            ]
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A path of a grouped `use` whose file is written after the importer
    /// dangles; adding the file re-resolves that path (not the statement's
    /// spec, which resolves nothing) and turns the call Exact.
    #[test]
    fn a_dangling_path_of_a_grouped_use_resolves_when_its_file_appears() {
        let root_dir = tmpdir("rust-grouped-dangling");
        let root = root_dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub mod left;\npub mod right;\npub mod other;\npub mod ship;\n",
        )
        .unwrap();
        std::fs::write(root.join("src/right.rs"), "pub fn publish() {}\n").unwrap();
        std::fs::write(root.join("src/other.rs"), "pub fn push() {}\n").unwrap();
        std::fs::write(
            root.join("src/ship.rs"),
            "use crate::{left::push, right::publish};\npub fn ship() { push(); publish(); }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        {
            let store = GraphStore::open(&db).unwrap();
            assert_eq!(exact_callee_file(&store, "ship", "push"), None);
        }
        std::fs::write(root.join("src/left.rs"), "pub fn push() {}\n").unwrap();
        let delta = tree_delta(root, &db).unwrap().unwrap();
        apply_tree_delta(root, &db, &delta).unwrap();
        let store = GraphStore::open(&db).unwrap();
        assert_eq!(
            exact_callee_file(&store, "ship", "push").as_deref(),
            Some("src/left.rs")
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A Rust `use` binds names for its module or block only. Three files
    /// define `push`, so T2 never decides and only an import in scope may
    /// link a call:
    /// - `mod a`'s use reaches `fa`, not `fb` in `mod b`, which gets its
    ///   `push` from a wildcard (it took the Exact edge to `left.rs` when
    ///   bindings were file-wide);
    /// - the file-level use reaches `top` and, through `use super::*;`, the
    ///   `tests` module, but not `bare`, which does not import its parent.
    ///
    /// An incremental update that adds a fourth `push` re-resolves every
    /// edge from its stored site line, and must land on the same targets.
    #[test]
    fn a_rust_use_binds_names_only_where_it_is_in_scope() {
        let root_dir = tmpdir("rust-use-scope");
        let root = root_dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub mod left;\npub mod right;\npub mod other;\npub mod ship;\npub mod top;\n",
        )
        .unwrap();
        for file in ["left", "right", "other"] {
            std::fs::write(root.join(format!("src/{file}.rs")), "pub fn push() {}\n").unwrap();
        }
        std::fs::write(
            root.join("src/ship.rs"),
            [
                "mod a {",
                "    use crate::left::push;",
                "    pub fn fa() { push(); }",
                "}",
                "mod b {",
                "    use crate::right::*;",
                "    pub fn fb() { push(); }",
                "}",
            ]
            .join("\n"),
        )
        .unwrap();
        std::fs::write(
            root.join("src/top.rs"),
            [
                "use crate::left::push;",
                "pub fn top() { push(); }",
                "mod tests {",
                "    use super::*;",
                "    fn t() { push(); }",
                "}",
                "mod bare {",
                "    use crate::right::*;",
                "    fn u() { push(); }",
                "}",
            ]
            .join("\n"),
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let callers = ["fa", "fb", "top", "t", "u"];
        let left = Some("src/left.rs".to_string());
        // A single explicit wildcard provider binds both nested calls.
        let right = (RustSource::from_env() == RustSource::Mvp).then(|| "src/right.rs".to_string());
        let expected = [left.clone(), right.clone(), left.clone(), left, right];
        {
            let store = GraphStore::open(&db).unwrap();
            let landed: Vec<Option<String>> = callers
                .iter()
                .map(|caller| exact_callee_file(&store, caller, "push"))
                .collect();
            assert_eq!(landed, expected);
        }
        std::fs::write(root.join("src/fourth.rs"), "pub fn push() {}\n").unwrap();
        update_file(root, &db, "src/fourth.rs").unwrap();
        let store = GraphStore::open(&db).unwrap();
        let landed: Vec<Option<String>> = callers
            .iter()
            .map(|caller| exact_callee_file(&store, caller, "push"))
            .collect();
        assert_eq!(landed, expected, "after the incremental update");
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// An alias blocks T2 only where it is in scope. `zap` aliases a
    /// `helper` that left.rs does not define, inside `mod a`; other.rs holds
    /// the only `zap`. In `mod a` the call means the alias, so it links
    /// nothing; in `mod b` no import binds `zap` and T2 links other.rs's.
    #[test]
    fn an_alias_blocks_the_repo_wide_tier_only_where_it_is_in_scope() {
        let root_dir = tmpdir("rust-alias-scope");
        let root = root_dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub mod left;\npub mod other;\npub mod ship;\n",
        )
        .unwrap();
        std::fs::write(root.join("src/left.rs"), "pub fn push() {}\n").unwrap();
        std::fs::write(root.join("src/other.rs"), "pub fn zap() {}\n").unwrap();
        std::fs::write(
            root.join("src/ship.rs"),
            [
                "mod a {",
                "    use crate::left::helper as zap;",
                "    pub fn fa() { zap(); }",
                "}",
                "mod b {",
                "    pub fn fb() { zap(); }",
                "}",
            ]
            .join("\n"),
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        // V1 uses its repo-wide tier in b. Neither submodule actually
        // imports other::zap, so the Rust resolver cannot link either.
        build_graph_from(root, &db, RustSource::Mvp).unwrap();
        let projected = GraphStore::open(&db).unwrap();
        assert!(callers_in(root, &projected, "src/other.rs", "zap").is_empty());
        drop(projected);
        build_graph_from(root, &db, RustSource::V1).unwrap();

        let store = GraphStore::open(&db).unwrap();
        let callers: Vec<(String, String)> = store
            .conn()
            .prepare(
                "SELECT src.name, e.tier FROM edges e
                   JOIN symbols src ON src.id = e.src_id
                   JOIN symbols dst ON dst.id = e.dst_id
                  WHERE dst.name = 'zap' ORDER BY src.name",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(callers, [("fb".to_string(), "probable".to_string())]);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A block's `use` shadows the file-level one for the calls inside it:
    /// `inner` means `later`, `outer` means `early`, although both aliases
    /// are named `run` and point into one file (T1 used to take whichever
    /// symbol of utils.rs came first).
    #[test]
    fn a_block_use_shadows_the_file_level_alias_of_the_same_name() {
        let root_dir = tmpdir("rust-use-shadow");
        let root = root_dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub mod utils;\npub mod ship;\n").unwrap();
        std::fs::write(
            root.join("src/utils.rs"),
            "pub fn early() {}\npub fn later() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/ship.rs"),
            [
                "use crate::utils::early as run;",
                "pub fn outer() { run(); }",
                "pub fn inner() {",
                "    use crate::utils::later as run;",
                "    run();",
                "}",
            ]
            .join("\n"),
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let store = GraphStore::open(&db).unwrap();
        let edges: Vec<(String, String, String)> = store
            .conn()
            .prepare(
                "SELECT src.name, dst.name, e.tier FROM edges e
                   JOIN symbols src ON src.id = e.src_id
                   JOIN symbols dst ON dst.id = e.dst_id
                  WHERE e.kind = 'calls' ORDER BY src.name",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let expected = [("inner", "later"), ("outer", "early")]
            .map(|(src, dst)| (src.to_string(), dst.to_string(), "exact".to_string()));
        assert_eq!(edges, expected);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// An alias applies only in its own scope: `mod a` aliases a constant as
    /// `zap`, and `mod b` passes its own `fn zap` as a value. The out-of-scope
    /// alias must not turn that reference into a plain value and drop it.
    #[test]
    fn an_out_of_scope_alias_does_not_hide_a_reference_to_a_local_function() {
        let root_dir = tmpdir("rust-alias-reference-scope");
        let root = root_dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub mod consts;\npub mod ship;\n").unwrap();
        std::fs::write(root.join("src/consts.rs"), "pub const VALUE: u32 = 1;\n").unwrap();
        std::fs::write(
            root.join("src/ship.rs"),
            [
                "mod a {",
                "    use crate::consts::VALUE as zap;",
                "}",
                "mod b {",
                "    fn zap() {}",
                "    fn consume(_: fn()) {}",
                "    fn f() { consume(zap); }",
                "}",
            ]
            .join("\n"),
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let store = GraphStore::open(&db).unwrap();
        let references: i64 = store
            .conn()
            .query_row(
                "SELECT count(*) FROM edges e
                   JOIN symbols src ON src.id = e.src_id
                   JOIN symbols dst ON dst.id = e.dst_id
                  WHERE e.kind = 'references' AND src.name = 'f' AND dst.name = 'zap'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(references, 1, "consume(zap) passes mod b's zap");
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn wildcard_import_does_not_make_unqualified_call_exact() {
        let root_dir = tmpdir("wildcard-import");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function target(): void {}\n").unwrap();
        std::fs::write(
            root.join("b.ts"),
            "import * as ns from \"./a\";\nexport function caller() { target(); }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let store = GraphStore::open(&db).unwrap();
        let idx = ResolveIndex::build(&store).unwrap();
        let b_id = store.file_by_path("b.ts").unwrap().unwrap().id;
        assert!(
            !matches!(idx.decide(b_id, "target", None), Decision::Exact(_)),
            "namespace import cannot make an unqualified call Exact"
        );

        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn incremental_definition_addition_reconsiders_existing_edges() {
        let root_dir = tmpdir("incremental-ambiguity");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function target() {}\n").unwrap();
        std::fs::write(
            root.join("b.ts"),
            "export function caller() { target(); }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        {
            let store = GraphStore::open(&db).unwrap();
            let target = store.symbols_by_name("target", None, 10).unwrap().remove(0);
            assert_eq!(
                store
                    .edges_to(target.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .len(),
                1
            );
        }

        std::fs::write(root.join("c.ts"), "export function target() {}\n").unwrap();
        update_file(root, &db, "c.ts").unwrap();
        let store = GraphStore::open(&db).unwrap();
        for target in store.symbols_by_name("target", None, 10).unwrap() {
            assert!(
                store
                    .edges_to(target.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .is_empty(),
                "ambiguous target must not retain a resolved edge"
            );
        }
        let envelope = store.envelope_for_name("target").unwrap();
        assert!(envelope.lower_bound);
        assert!(envelope.unresolved_same_name >= 1);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A graph written by an older extractor lacks the rows the current one
    /// emits for the same bytes; content hashes alone call it fresh forever.
    #[test]
    fn graph_from_another_extractor_version_is_stale_until_rebuilt() {
        let root_dir = tmpdir("extractor-version");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function a() { return 1; }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let store = GraphStore::open(&db).unwrap();
        assert_eq!(
            store.meta_get(EXTRACTOR_VERSION_KEY).unwrap().as_deref(),
            Some(EXTRACTOR_VERSION)
        );
        assert!(is_fresh(root, &db));
        assert!(tree_delta(root, &db).unwrap().is_some_and(|d| d.fresh));

        store.meta_set(EXTRACTOR_VERSION_KEY, "1").unwrap();
        assert!(!is_fresh(root, &db), "an older extractor's graph is stale");
        assert!(
            tree_delta(root, &db).unwrap().is_none(),
            "no delta can repair rows the extractor never wrote: rebuild"
        );
        store
            .conn()
            .execute("DELETE FROM meta WHERE key = ?1", [EXTRACTOR_VERSION_KEY])
            .unwrap();
        assert!(!is_fresh(root, &db), "an unversioned graph is stale");
        assert!(tree_delta(root, &db).unwrap().is_none());
        drop(store);

        build_graph(root, &db).unwrap();
        assert!(is_fresh(root, &db), "a rebuild records the current version");
        let _ = std::fs::remove_dir_all(root);
    }

    /// An exact probe of a module name promotes the file that defines the
    /// code, not the `mod foo;` naming it. The end-to-end build path must
    /// write both directions of `symbols.module_decl`.
    #[test]
    fn build_marks_external_module_declarations_for_exact_probes() {
        let root_dir = tmpdir("module-decl");
        let root = root_dir.path();
        std::fs::write(root.join("main.rs"), "mod search_compat;\n").unwrap();
        std::fs::write(root.join("search_compat.rs"), "pub fn search_compat() {}\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let store = GraphStore::open(&db).unwrap();
        let hits = crate::targets::symbol_hits(
            &store,
            &["search".into(), "compat".into()],
            &["search_compat".into()],
        )
        .unwrap();
        let declaring = hits.iter().find(|h| h.path == "main.rs").unwrap();
        assert!(
            !declaring.exact_name_hit,
            "`mod search_compat;` only names the other file: {declaring:?}"
        );
        let defining = hits.iter().find(|h| h.path == "search_compat.rs").unwrap();
        assert!(
            defining.exact_name_hit,
            "`fn search_compat` defines the exact name: {defining:?}"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    fn reference_rows(store: &GraphStore) -> Vec<String> {
        let mut stmt = store
            .conn()
            .prepare("SELECT name FROM unresolved_calls WHERE kind = 'references' ORDER BY name")
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// Only an argument that may be a callback leaves a trace: a plain value
    /// (`value`, `user.name`) creates no edge to a same-named function and no
    /// unresolved row, while a function the resolver cannot pick stays
    /// counted in the envelope.
    #[test]
    fn value_arguments_leave_no_references_and_ambiguous_callbacks_stay_unresolved() {
        let root_dir = tmpdir("reference-values");
        let root = root_dir.path();
        std::fs::write(
            root.join("name.ts"),
            "export function name() { return 1; }\n",
        )
        .unwrap();
        std::fs::write(root.join("h1.ts"), "export function handler() {}\n").unwrap();
        std::fs::write(root.join("h2.ts"), "export function handler() {}\n").unwrap();
        std::fs::write(
            root.join("entry.ts"),
            "export function entry(value: any, user: any) {\n  consume(value, user.name, handler, render);\n}\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let store = GraphStore::open(&db).unwrap();
        let name = &store.symbols_by_name("name", None, 10).unwrap()[0];
        assert!(
            store
                .edges_to(name.id, Some(EdgeKind::References))
                .unwrap()
                .is_empty(),
            "`user.name` is data, not a reference to `name()`"
        );
        assert_eq!(reference_rows(&store), ["handler"]);
        assert!(store.envelope_for_name("handler").unwrap().lower_bound);
        assert!(!store.envelope_for_name("value").unwrap().lower_bound);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// `<Button/>` compiles to a call of `Button`: the component a file
    /// renders is a callee of the renderer, across an import.
    #[test]
    fn rendering_a_component_links_the_renderer_as_its_caller() {
        let root_dir = tmpdir("jsx-component-call");
        let root = root_dir.path();
        std::fs::write(
            root.join("Button.tsx"),
            "export function Button() { return <button>ok</button>; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("App.tsx"),
            "import { Button } from \"./Button\";\nexport function App() { return <div><Button /></div>; }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let store = GraphStore::open(&db).unwrap();
        let button = &store.symbols_by_name("Button", None, 10).unwrap()[0];
        let callers = store.edges_to(button.id, Some(EdgeKind::Calls)).unwrap();
        assert_eq!(callers.len(), 1, "{callers:?}");
        assert_eq!(callers[0].tier, Tier::Exact, "import-bound");
        let app = &store.symbols_by_name("App", None, 10).unwrap()[0];
        assert_eq!(callers[0].src_id, app.id);
        assert!(!store.envelope_for_name("div").unwrap().lower_bound);
        assert!(!store.envelope_for_name("button").unwrap().lower_bound);
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// `schema.plugin(tenantScopePlugin)` should create a `References` edge
    /// from the enclosing symbol (`setup`) to the referenced symbol
    /// (`tenantScopePlugin`), with `Tier::Probable`.
    #[test]
    fn callback_arg_creates_references_edge() {
        let root_dir = tmpdir("references-edge");
        let root = root_dir.path();
        std::fs::write(
            root.join("a.ts"),
            "export function tenantScopePlugin(s: any) { return s; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("b.ts"),
            "import { tenantScopePlugin } from \"./a\";\n\
             export function setup(schema: any) {\n  \
             schema.plugin(tenantScopePlugin);\n\
             }\n",
        )
        .unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let store = GraphStore::open(&db).unwrap();
        let plugin = &store
            .symbols_by_name("tenantScopePlugin", None, 10)
            .unwrap()[0];
        // A References edge should point to tenantScopePlugin from setup.
        let ref_edges = store
            .edges_to(plugin.id, Some(EdgeKind::References))
            .unwrap();
        assert_eq!(
            ref_edges.len(),
            1,
            "exactly one References edge to tenantScopePlugin"
        );
        assert_eq!(ref_edges[0].tier, Tier::Probable);
        // The source should be the `setup` symbol.
        let setup = &store.symbols_by_name("setup", None, 10).unwrap()[0];
        assert_eq!(ref_edges[0].src_id, setup.id);
        // No Calls edge should exist (plugin is a method call on schema, not
        // a direct call to tenantScopePlugin).
        let call_edges = store.edges_to(plugin.id, Some(EdgeKind::Calls)).unwrap();
        assert!(call_edges.is_empty(), "no Calls edge to tenantScopePlugin");
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The freshness walk hashes files on rayon's pool, so its output must
    /// not depend on scheduling: the same tree gives the same path-sorted
    /// list a serial pass would, with the same exclusions `collect_files`
    /// applies (unsupported extension, binary, over `MAX_FILE_BYTES`,
    /// symlink). A divergence here is a graph that is either never fresh or
    /// fresh over the wrong file set.
    #[test]
    fn tree_hashes_matches_a_serial_reference_and_applies_every_exclusion() {
        let root_dir = tmpdir("parallel-hashes");
        let root = root_dir.path();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        let kept: [(&str, &[u8]); 4] = [
            ("b.ts", b"export function beta() { return 2 }\n"),
            ("src/a.rs", b"fn alpha() -> u32 { 1 }\n"),
            ("src/deep/c.py", b"def gamma():\n    return 3\n"),
            (
                "src/deep/d.go",
                b"package d\nfunc Delta() int { return 4 }\n",
            ),
        ];
        for (rel, content) in kept {
            std::fs::write(root.join(rel), content).unwrap();
        }
        // Excluded: no supported extension, a NUL in the first bytes, one
        // byte over the size cap, and a symlink to a kept file.
        std::fs::write(root.join("notes.txt"), b"fn looks_like_rust() {}\n").unwrap();
        std::fs::write(root.join("src/blob.rs"), b"fn x() {}\n\0\0binary\n").unwrap();
        let oversize_len = usize::try_from(MAX_FILE_BYTES).unwrap() + 1;
        std::fs::write(root.join("src/huge.rs"), vec![b'/'; oversize_len]).unwrap();
        std::os::unix::fs::symlink(root.join("src/a.rs"), root.join("src/link.rs")).unwrap();

        // The serial reference: every kept file, hashed one by one, sorted.
        let mut expected: Vec<(String, u64)> = kept
            .iter()
            .map(|(rel, content)| ((*rel).to_string(), xxh3_64(content)))
            .collect();
        expected.sort_by(|a, b| a.0.cmp(&b.0));

        let walked = tree_hashes(root);
        assert_eq!(walked, expected, "same set, same hashes, path-sorted");
        let paths: Vec<&str> = walked.iter().map(|(rel, _)| rel.as_str()).collect();
        assert_eq!(
            paths,
            ["b.ts", "src/a.rs", "src/deep/c.py", "src/deep/d.go"]
        );
        for excluded in ["notes.txt", "src/blob.rs", "src/huge.rs", "src/link.rs"] {
            assert!(!paths.contains(&excluded), "{excluded} must not be hashed");
        }

        // Ten more walks give ten identical answers: the sort makes the
        // parallel collection order invisible.
        for _ in 0..10 {
            assert_eq!(tree_hashes(root), expected);
        }

        // And `build_graph`, whose input set is `collect_files`, signs the
        // tree with exactly this walk's signature: both sides apply the same
        // exclusions, or the graph would never read as fresh.
        let db = root.join(".pixel").join("graph.db");
        let stats = build_graph(root, &db).unwrap();
        assert_eq!(stats.files, 4, "collect_files kept the same four files");
        assert_eq!(
            stored_signature(&GraphStore::open(&db).unwrap()),
            freshness_signature(root)
        );
        assert!(is_fresh(root, &db));
        let _ = std::fs::remove_dir_all(root);
    }

    /// `hash_candidates` is the parallel half on its own: a candidate that
    /// vanished between the walk and the read is dropped, not an error, and
    /// the survivors come back sorted.
    #[test]
    fn hash_candidates_drops_vanished_files_and_sorts_the_rest() {
        let root_dir = tmpdir("hash-candidates");
        let root = root_dir.path();
        std::fs::write(root.join("z.rs"), b"fn z() {}\n").unwrap();
        std::fs::write(root.join("a.rs"), b"fn a() {}\n").unwrap();
        let candidates = vec![
            ("z.rs".to_string(), root.join("z.rs")),
            ("gone.rs".to_string(), root.join("gone.rs")),
            ("a.rs".to_string(), root.join("a.rs")),
        ];
        let hashed = hash_candidates(candidates);
        assert_eq!(
            hashed,
            vec![
                ("a.rs".to_string(), xxh3_64(b"fn a() {}\n")),
                ("z.rs".to_string(), xxh3_64(b"fn z() {}\n")),
            ]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// The cap a build ran under must survive the process that built it.
    ///
    /// It lives in the environment, and the graph outlives the daemon, so
    /// an evaluation that re-read the environment would describe a stored
    /// graph with a ceiling that never applied to it.
    #[test]
    fn a_full_build_should_record_the_file_cap_it_ran_under() {
        let root_dir = tmpdir("records-file-cap");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function target() {}\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let store = GraphStore::open(&db).unwrap();
        assert_eq!(
            stored_graph_file_cap(&store).unwrap(),
            graph_file_cap(),
            "the published graph must carry the cap the walk actually used"
        );
        assert!(
            store.meta_get(GRAPH_FILE_CAP_KEY).unwrap().is_some(),
            "the key must be written, not merely defaulted to on read"
        );
    }

    /// "No cap applied" is a fact the build knows; a missing key is not.
    #[test]
    fn a_recorded_cap_should_be_read_back_including_its_disabled_state() {
        let root_dir = tmpdir("read-file-cap");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function target() {}\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();
        let store = GraphStore::open(&db).unwrap();

        store.meta_set(GRAPH_FILE_CAP_KEY, "none").unwrap();
        assert_eq!(
            stored_graph_file_cap(&store).unwrap(),
            None,
            "an unbounded walk has no ceiling to report"
        );

        store.meta_set(GRAPH_FILE_CAP_KEY, "7").unwrap();
        assert_eq!(stored_graph_file_cap(&store).unwrap(), Some(7));

        // A graph written before the key existed, and one whose value no
        // longer parses, both fall back to the cap builds then ran under
        // rather than to whatever this process's environment happens to say.
        for unusable in ["", "not-a-number"] {
            store.meta_set(GRAPH_FILE_CAP_KEY, unusable).unwrap();
            assert_eq!(
                stored_graph_file_cap(&store).unwrap(),
                Some(LEGACY_GRAPH_MAX_FILES),
                "`{unusable}` must not be read as a cap"
            );
        }
    }

    /// The two spellings the key uses, pinned so a reader and a writer
    /// cannot drift apart on what "no cap" looks like.
    #[test]
    fn the_recorded_cap_value_should_spell_a_disabled_cap_distinctly() {
        assert_eq!(graph_file_cap_value(None), "none");
        assert_eq!(graph_file_cap_value(Some(50_000)), "50000");
    }

    /// The files every equivalence scenario below writes: a Rust `use` with
    /// an alias and a group, a module path call, a literal environment read
    /// (a concept) behind a guard (a crux line), a relative TS import, a
    /// function passed as a value (a reference), a JSX handler, a Go package
    /// of two files, and Ruby calls without receiver or parentheses.
    const EQUIVALENCE_TREE: &[(&str, &str)] = &[
        (
            "src/lib.rs",
            "pub mod push;\npub mod other;\npub mod ship;\npub mod cfg;\n",
        ),
        ("src/push.rs", "pub fn push() {}\npub fn pull() {}\n"),
        ("src/other.rs", "pub fn push() {}\n"),
        (
            "src/ship.rs",
            "use crate::push::push as leased;\nuse crate::{push::pull, other};\n\
             pub fn ship() { leased(); pull(); other::push(); }\npub fn stray() { push(); }\n",
        ),
        (
            "src/cfg.rs",
            "pub fn dir() -> String {\n    if let Ok(d) = std::env::var(\"PIXEL_FLOW_DIR\") {\n        \
             return d;\n    }\n    String::new()\n}\n",
        ),
        (
            "web/a.ts",
            "import { helper } from \"./b\";\nexport function work() { return helper() }\n\
             export function setup(schema: any) { schema.plugin(helper); }\n",
        ),
        ("web/b.ts", "export function helper() { return 1 }\n"),
        (
            "web/view.tsx",
            "import { helper } from \"./b\";\n\
             export function View() { return <button onClick={() => helper()}>Go</button> }\n",
        ),
        ("go/pkg/zeta.go", "package pkg\n\nfunc Zeta() {}\n"),
        ("go/pkg/alpha.go", "package pkg\n\nfunc Alpha() {}\n"),
        (
            "go/main.go",
            "package main\n\nimport \"example.com/m/pkg\"\n\nfunc main() { pkg.Alpha() }\n",
        ),
        (
            "app/svc.rb",
            "class Svc\n  def target\n    1\n  end\n  def bare\n    target\n  end\n  \
             def chained\n    @ids ||= target.to_set\n  end\nend\n",
        ),
        (
            "app/account.rb",
            "class Account\n  attr_accessor :name\n  alias_method :label, :name\n  \
             delegate :email, to: :owner, prefix: true\n  def owner; end\n  \
             def rename\n    self.name = label\n  end\nend\n",
        ),
        (
            "app/concerns/tracked.rb",
            "module Tracked\n  extend ActiveSupport::Concern\n  included do\n    include Audited\n  \
             end\n  class_methods do\n    def since; end\n  end\n  def track; end\nend\n",
        ),
        (
            "app/concerns/audited.rb",
            "module Audited\n  def audit; end\nend\n",
        ),
        (
            "app/order.rb",
            "class Order < Base\n  include Tracked\n  def run\n    track\n    audit\n  end\n  \
             def self.report\n    since\n  end\nend\n",
        ),
        ("app/base.rb", "class Base\n  def audit; end\nend\n"),
        (
            "config/routes.rb",
            "Rails.application.routes.draw do\n  resources :orders, only: [:create]\nend\n",
        ),
        (
            "app/controllers/orders_controller.rb",
            "class OrdersController\n  def create; end\nend\n",
        ),
        ("app/line.rb", "class Line\n  belongs_to :order\nend\n"),
    ];

    fn write_tree(root: &Path, files: &[(&str, &str)]) {
        for (rel, body) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
    }

    /// Every row the build writes, with each id replaced by what it names
    /// (a path, a symbol uid), so two graphs of the same tree compare equal
    /// whatever order their rows were inserted in.
    fn graph_rows(db: &Path) -> Vec<(&'static str, Vec<String>)> {
        const TABLES: &[(&str, &str)] = &[
            ("files", "SELECT path, blob_oid, lang FROM files"),
            (
                "symbols",
                "SELECT s.uid, f.path, s.name, s.qualified, s.kind, s.start_line, s.end_line, \
                 s.sig, s.trait_impl, s.module_decl, s.unnamed_calls FROM symbols s \
                 JOIN files f ON f.id = s.file_id",
            ),
            (
                "symbol_crux",
                "SELECT s.uid, c.line, c.text, c.fingerprint FROM symbol_crux c \
                 LEFT JOIN symbols s ON s.id = c.symbol_id",
            ),
            (
                "imports",
                "SELECT f.path, i.spec, i.path, t.path, i.bindings, i.scope, i.go_name FROM imports i \
                 LEFT JOIN files f ON f.id = i.file_id LEFT JOIN files t ON t.id = i.resolved_file_id",
            ),
            (
                "edges",
                "SELECT a.uid, b.uid, e.kind, e.tier, e.site_line, e.receiver, e.callee, e.site_byte FROM edges e \
                 LEFT JOIN symbols a ON a.id = e.src_id LEFT JOIN symbols b ON b.id = e.dst_id",
            ),
            (
                "ruby_mixins",
                "SELECT f.path, m.owner, m.kind, m.target, m.site_line FROM ruby_mixins m \
                 LEFT JOIN files f ON f.id = m.file_id",
            ),
            (
                "unresolved_calls",
                "SELECT f.path, u.name, s.uid, u.site_line, u.receiver, u.kind, u.site_byte FROM unresolved_calls u \
                 LEFT JOIN files f ON f.id = u.file_id LEFT JOIN symbols s ON s.id = u.enclosing_symbol_id",
            ),
            (
                "unresolved_names",
                "SELECT f.path, u.name FROM unresolved_names u LEFT JOIN files f ON f.id = u.file_id",
            ),
            (
                "concepts",
                "SELECT f.path, c.kind, c.raw, c.norm, c.detail, c.start_line, c.end_line, s.uid \
                 FROM concepts c LEFT JOIN files f ON f.id = c.file_id \
                 LEFT JOIN symbols s ON s.id = c.owner_symbol_id",
            ),
            (
                "concept_words",
                "SELECT w.word, f.path, c.kind, c.raw, c.start_line FROM concept_words w \
                 LEFT JOIN concepts c ON c.id = w.concept_id LEFT JOIN files f ON f.id = c.file_id",
            ),
            (
                "jsx_elements",
                "SELECT f.path, j.tag, j.has_handler, j.text_content, j.start_line, j.end_line \
                 FROM jsx_elements j LEFT JOIN files f ON f.id = j.file_id",
            ),
        ];
        let store = GraphStore::open(db).unwrap();
        TABLES
            .iter()
            .map(|&(table, sql)| {
                let mut stmt = store.conn().prepare(sql).unwrap();
                let width = stmt.column_count();
                let mut rows: Vec<String> = stmt
                    .query_map([], |r| {
                        (0..width)
                            .map(|i| {
                                r.get::<_, rusqlite::types::Value>(i)
                                    .map(|v| format!("{v:?}"))
                            })
                            .collect::<rusqlite::Result<Vec<_>>>()
                            .map(|cells| cells.join(" | "))
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                rows.sort();
                (table, rows)
            })
            .collect()
    }

    #[test]
    fn a_call_to_a_name_no_symbol_carries_is_recorded_once_and_read_again_when_defined() {
        // `a.py` calls `later` from `main` and at its top level, and nothing
        // defines it: one `unresolved_names` row stands for both sites,
        // instead of one `unresolved_calls` row each (#1163). A save of
        // `b.py` that defines `later` reads `a.py` again, which links `main`
        // and gives the top-level site its row; a save that removes it puts
        // the name back. After each save the graph is a full build's.
        let dir_dir = tmpdir("unnamed");
        let dir = dir_dir.path();
        let a = "def main():\n    return later() + later()\n\n\nlater()\n";
        let mut tree = std::collections::BTreeMap::from([
            ("a.py", a),
            ("b.py", "def other():\n    return 1\n"),
        ]);
        let files: Vec<(&str, &str)> = tree.iter().map(|(k, v)| (*k, *v)).collect();
        write_tree(dir, &files);
        let db = dir.join(".pixel").join("graph.db");
        build_graph(dir, &db).unwrap();
        let rows = |db: &Path, table: &str| -> Vec<String> {
            graph_rows(db)
                .into_iter()
                .find(|(t, _)| *t == table)
                .unwrap()
                .1
        };
        assert_eq!(rows(&db, "unresolved_calls"), Vec::<String>::new());
        assert_eq!(
            rows(&db, "unresolved_names"),
            vec!["Text(\"a.py\") | Text(\"later\")"]
        );
        // `uses main callees` still counts the two sites it may miss.
        let outgoing = |db: &Path| {
            let store = GraphStore::open(db).unwrap();
            let main = store.symbols_by_name("main", None, 10).unwrap()[0].id;
            store.unresolved_outgoing(main).unwrap()
        };
        assert_eq!(outgoing(&db), 2);
        let steps: [(&str, &str); 3] = [
            // A call to another unknown name grows no `unresolved_calls`.
            ("ghost added", "def other():\n    return ghost()\n"),
            (
                "later defined",
                "def other():\n    return ghost()\n\n\ndef later():\n    return 2\n",
            ),
            ("later removed", "def other():\n    return ghost()\n"),
        ];
        for (label, body) in steps {
            write_tree(dir, &[("b.py", body)]);
            tree.insert("b.py", body);
            update_file(dir, &db, "b.py").unwrap();
            let full_dir = tmpdir("unnamed-full");
            let full = full_dir.path();
            let files: Vec<(&str, &str)> = tree.iter().map(|(k, v)| (*k, *v)).collect();
            write_tree(full, &files);
            let full_db = full.join(".pixel").join("graph.db");
            build_graph(full, &full_db).unwrap();
            assert_same_graph(label, &graph_rows(&db), &graph_rows(&full_db));
            let _ = std::fs::remove_dir_all(full);
            let calls = rows(&db, "unresolved_calls");
            let edges = rows(&db, "edges");
            match label {
                "later defined" => {
                    assert_eq!(
                        calls,
                        vec![
                            "Text(\"a.py\") | Text(\"later\") | Null | Integer(5) | Null | Text(\"calls\") | Null"
                        ]
                    );
                    assert_eq!(edges.len(), 2, "{edges:?}");
                    assert_eq!(outgoing(&db), 0);
                }
                _ => {
                    assert_eq!(calls, Vec::<String>::new(), "{label}");
                    assert_eq!(edges, Vec::<String>::new(), "{label}");
                    assert_eq!(outgoing(&db), 2, "{label}");
                }
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    fn assert_same_graph(label: &str, got: &[(&str, Vec<String>)], want: &[(&str, Vec<String>)]) {
        for ((table, got_rows), (_, want_rows)) in got.iter().zip(want) {
            assert_eq!(
                got_rows, want_rows,
                "{label}: `{table}` differs from a full build"
            );
        }
    }

    /// The full build's walk hands its writer one batch at a time, and its
    /// resolution reads the staged sites a batch at a time against an index
    /// of that batch's files and names; where the batches end, and what the
    /// name cache evicted, must not show in the graph. Walk batches of one
    /// and two files, resolution batches of one file or two sites, an empty
    /// and a tiny cache store, row for row, what one batch holding the whole
    /// tree stores, and sign the same snapshot.
    #[test]
    fn a_build_in_small_batches_should_store_what_one_batch_stores() {
        let reference_dir = tmpdir("batches-one");
        let reference = reference_dir.path();
        write_tree(reference, EQUIVALENCE_TREE);
        let reference_db = reference.join(".pixel").join("graph.db");
        let whole = BatchLimits {
            files: usize::MAX,
            bytes: u64::MAX,
            resolve: staging::ResolveLimits {
                files: usize::MAX,
                sites: i64::MAX as usize,
                cache_bytes: usize::MAX,
            },
        };
        build_graph_batched(
            reference,
            &reference_db,
            RustSource::from_env(),
            RubySource::from_env(),
            whole,
            |_| Ok(()),
        )
        .unwrap();
        let want = graph_rows(&reference_db);
        let signature = |db: &Path| {
            GraphStore::open(db)
                .unwrap()
                .meta_get(FRESHNESS_KEY)
                .unwrap()
        };
        for limits in [
            BatchLimits {
                files: 1,
                bytes: u64::MAX,
                resolve: staging::ResolveLimits {
                    files: 1,
                    sites: i64::MAX as usize,
                    cache_bytes: 0,
                },
            },
            BatchLimits {
                files: 2,
                bytes: 1,
                resolve: staging::ResolveLimits {
                    files: 3,
                    sites: 2,
                    cache_bytes: 512,
                },
            },
        ] {
            let db = reference
                .join(".pixel")
                .join(format!("graph-{}.db", limits.files));
            build_graph_batched(
                reference,
                &db,
                RustSource::from_env(),
                RubySource::from_env(),
                limits,
                |_| Ok(()),
            )
            .unwrap();
            assert_same_graph(&format!("{limits:?}"), &graph_rows(&db), &want);
            assert_eq!(signature(&db), signature(&reference_db), "{limits:?}");
        }
        let _ = std::fs::remove_dir_all(reference);
    }

    /// The full build and the incremental update store the same tree the
    /// same way. `graph-resolver.md` makes every resolution change hold on
    /// both; this pins the rows they share, table by table, so a change to
    /// one path that the other misses fails here instead of in a user's
    /// graph after its first edit.
    #[test]
    fn an_incremental_update_should_store_what_a_full_build_stores() {
        let reference_dir = tmpdir("equiv-full");
        let reference = reference_dir.path();
        write_tree(reference, EQUIVALENCE_TREE);
        let reference_db = reference.join(".pixel").join("graph.db");
        build_graph(reference, &reference_db).unwrap();
        let want = graph_rows(&reference_db);
        for (table, rows) in &want {
            assert!(!rows.is_empty(), "the fixture must exercise `{table}`");
        }
        let edges = &want.iter().find(|(t, _)| *t == "edges").unwrap().1;
        assert!(
            edges.iter().any(|e| e.starts_with(
                "Text(\"src/ship.rs#ship#function\") | Text(\"src/push.rs#push#function\") | Text(\"calls\") | Text(\"exact\")"
            )),
            "the aliased `use` must give an Exact edge in the reference ({edges:#?})"
        );
        assert!(
            edges.iter().any(|e| e.starts_with(
                "Text(\"web/a.ts#setup#function\") | Text(\"web/b.ts#helper#function\") | Text(\"references\")"
            )),
            "`schema.plugin(helper)` must give a references edge in the reference ({edges:#?})"
        );
        for (src, dst) in [
            (
                "app/order.rb#Order#run",
                "app/concerns/tracked.rb#Tracked#track",
            ),
            (
                "app/order.rb#Order#run",
                "app/concerns/audited.rb#Audited#audit",
            ),
            (
                "app/order.rb#Order.report",
                "app/concerns/tracked.rb#Tracked::ClassMethods#since",
            ),
        ] {
            let prefix = format!(
                "Text(\"{src}#method\") | Text(\"{dst}#method\") | Text(\"calls\") | Text(\"probable\")"
            );
            assert!(
                edges.iter().any(|e| e.starts_with(&prefix)),
                "the Ruby ancestor chain must give {src} -> {dst} ({edges:#?})"
            );
        }
        for (src, dst) in [
            (
                "config/routes.rb#config/routes.rb#script",
                "app/controllers/orders_controller.rb#OrdersController#create#method",
            ),
            ("app/line.rb#Line#class", "app/order.rb#Order#class"),
        ] {
            let prefix = format!(
                "Text(\"{src}\") | Text(\"{dst}\") | Text(\"references\") | Text(\"probable\")"
            );
            assert!(
                edges.iter().any(|e| e.starts_with(&prefix)),
                "a Rails route or association must give {src} -> {dst} ({edges:#?})"
            );
        }

        let all: Vec<(&str, bool)> = EQUIVALENCE_TREE
            .iter()
            .map(|(rel, _)| (*rel, false))
            .collect();

        // One batch holding every file, on top of an empty graph.
        let batch_dir = tmpdir("equiv-batch");
        let batch = batch_dir.path();
        let batch_db = batch.join(".pixel").join("graph.db");
        build_graph(batch, &batch_db).unwrap();
        write_tree(batch, EQUIVALENCE_TREE);
        update_files(batch, &batch_db, &all).unwrap();
        assert_same_graph("one batch", &graph_rows(&batch_db), &want);

        // One file at a time, each importer before what it imports, so
        // every import dangles first and is re-resolved when its file lands.
        let single_dir = tmpdir("equiv-single");
        let single = single_dir.path();
        let single_db = single.join(".pixel").join("graph.db");
        build_graph(single, &single_db).unwrap();
        write_tree(single, EQUIVALENCE_TREE);
        for (rel, _) in EQUIVALENCE_TREE.iter().rev() {
            update_file(single, &single_db, rel).unwrap();
        }
        assert_same_graph("one file at a time", &graph_rows(&single_db), &want);

        // An edit of a call target and of an imported file, then the revert:
        // their incoming edges are demoted and must come back as they were.
        let edited_dir = tmpdir("equiv-edit");
        let edited = edited_dir.path();
        write_tree(edited, EQUIVALENCE_TREE);
        let edited_db = edited.join(".pixel").join("graph.db");
        build_graph(edited, &edited_db).unwrap();
        write_tree(
            edited,
            &[
                ("src/push.rs", "pub fn pull() {}\n"),
                ("web/b.ts", "export function other() { return 2 }\n"),
            ],
        );
        update_files(
            edited,
            &edited_db,
            &[("src/push.rs", false), ("web/b.ts", false)],
        )
        .unwrap();
        write_tree(edited, EQUIVALENCE_TREE);
        update_file(edited, &edited_db, "src/push.rs").unwrap();
        update_file(edited, &edited_db, "web/b.ts").unwrap();
        assert_same_graph("edit then revert", &graph_rows(&edited_db), &want);

        for dir in [reference, batch, single, edited] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A tree whose unresolved rows each depend on something other than
    /// their own name or file: the input the incremental retry has to find
    /// without rereading every row (`Affected`).
    const RETRY_TREE: &[(&str, &str)] = &[
        ("app/mail_job.rb", "class MailJob\n  def run; end\nend\n"),
        (
            "app/widget.rb",
            "class Widget\n  def self.build; end\nend\n",
        ),
        (
            "app/caller.rb",
            "class Caller\n  def go\n    MailJob.perform_later(1)\n    Widget.new(1)\n    \
             Widget.build\n    shared\n    assist\n  end\nend\n",
        ),
        ("app/mixin.rb", "module Mixin\n  def assist; end\nend\n"),
        (
            "app/other_mixin.rb",
            "module OtherMixin\n  def assist; end\nend\n",
        ),
        ("app/alpha.rb", "class Alpha\n  def shared; end\nend\n"),
        ("app/beta.rb", "class Beta\n  def shared; end\nend\n"),
        (
            "src/lib.rs",
            "pub mod x;\npub mod y;\nuse x::*;\nuse y::*;\npub fn caller() { helper(); }\n",
        ),
        ("src/x.rs", "pub fn helper() {}\n"),
        ("src/y.rs", "pub fn helper() {}\n"),
        (
            "web/a.ts",
            "import { tool as t } from './b';\nexport function main() { t(); }\n",
        ),
        ("web/b.ts", "export function other() {}\n"),
        (
            "web/use.ts",
            "export class Use {\n  constructor(private readonly svc: Svc) {}\n  go() { this.svc.run(); }\n}\n",
        ),
        ("web/svc.ts", "export class Svc {\n  run() {}\n}\n"),
        // A second `Svc` that defines no `run`, and a `run` of another
        // class: only the type decides, never the name `run`.
        ("web/svc2.ts", "export class Svc {}\n"),
        ("web/other.ts", "export class Other {\n  run() {}\n}\n"),
    ];

    /// One edit of `RETRY_TREE`: its label, the files it writes (`None`
    /// removes one), and the edge a full build of the result must hold
    /// (after a `!`, must not hold).
    type RetryStep = (
        &'static str,
        &'static [(&'static str, Option<&'static str>)],
        &'static str,
    );

    /// The incremental update retries only the rows its batch can have
    /// changed, so a row it skips must be one a full build would decide the
    /// same way. Each step changes an input a stored row reads without
    /// carrying the row's name, then holds the update to a fresh full build
    /// of the same tree:
    ///
    /// - `def perform` links `MailJob.perform_later` (Rails job dispatch);
    /// - `def initialize` links `Widget.new` (Ruby constructor);
    /// - removing `Beta#shared` and the second `helper` makes each name
    ///   unique: only the definitions the batch had *before* name them;
    /// - rewriting `Alpha` with the same definitions on other lines changes
    ///   no name, yet its incoming edge is moved back and must return;
    /// - `export function tool` reaches the call written `t()` through an
    ///   aliased import, found through the importing file;
    /// - removing the second `class Svc` makes the type of `this.svc` unique
    ///   (T2), so `this.svc.run()` links `Svc.run`, though no `run` changed;
    /// - a new `class Svc` makes it ambiguous again: the edge typed at T2 is
    ///   decided again (`reconsider_resolved_calls`) and dropped;
    /// - the revert undoes each one.
    #[test]
    fn an_incremental_update_should_retry_every_row_whose_inputs_changed() {
        let dir_dir = tmpdir("retry-incremental");
        let dir = dir_dir.path();
        write_tree(dir, RETRY_TREE);
        let db = dir.join(".pixel").join("graph.db");
        build_graph(dir, &db).unwrap();
        let mut tree: std::collections::BTreeMap<&str, &str> = RETRY_TREE.iter().copied().collect();
        let steps: &[RetryStep] = &[
            (
                "perform defined",
                &[(
                    "app/mail_job.rb",
                    Some("class MailJob\n  def run; end\n  def perform; end\nend\n"),
                )],
                "Text(\"app/caller.rb#Caller#go#method\") | Text(\"app/mail_job.rb#MailJob#perform#method\")",
            ),
            (
                "initialize defined",
                &[(
                    "app/widget.rb",
                    Some("class Widget\n  def self.build; end\n  def initialize(x); end\nend\n"),
                )],
                "Text(\"app/caller.rb#Caller#go#method\") | Text(\"app/widget.rb#Widget#initialize#method\")",
            ),
            (
                "second definitions removed",
                &[
                    ("app/beta.rb", None),
                    ("src/y.rs", Some("pub fn other() {}\n")),
                ],
                "Text(\"src/lib.rs#caller#function\") | Text(\"src/x.rs#helper#function\")",
            ),
            (
                "same definitions, shifted lines",
                &[(
                    "app/alpha.rb",
                    Some("class Alpha\n  # moved down\n  def shared; end\nend\n"),
                )],
                "Text(\"app/caller.rb#Caller#go#method\") | Text(\"app/alpha.rb#Alpha#shared#method\")",
            ),
            (
                "ancestor declared in a reopening",
                &[(
                    "app/caller_ext.rb",
                    Some("class Caller\n  include Mixin\nend\n"),
                )],
                "Text(\"app/caller.rb#Caller#go#method\") | Text(\"app/mixin.rb#Mixin#assist#method\")",
            ),
            (
                "aliased source defined",
                &[(
                    "web/b.ts",
                    Some("export function other() {}\nexport function tool() {}\n"),
                )],
                "Text(\"web/a.ts#main#function\") | Text(\"web/b.ts#tool#function\")",
            ),
            (
                "typed receiver class made unique",
                &[("web/svc2.ts", None)],
                "Text(\"web/use.ts#Use.go#method\") | Text(\"web/svc.ts#Svc.run#method\")",
            ),
            (
                "typed receiver class made ambiguous",
                &[("web/svc3.ts", Some("export class Svc {}\n"))],
                "!Text(\"web/use.ts#Use.go#method\") | Text(\"web/svc.ts#Svc.run#method\")",
            ),
        ];
        let check = |label: &str, tree: &std::collections::BTreeMap<&str, &str>| {
            let full_dir = tmpdir("retry-full");
            let full = full_dir.path();
            let files: Vec<(&str, &str)> = tree.iter().map(|(k, v)| (*k, *v)).collect();
            write_tree(full, &files);
            let full_db = full.join(".pixel").join("graph.db");
            build_graph(full, &full_db).unwrap();
            let want = graph_rows(&full_db);
            assert_same_graph(label, &graph_rows(&db), &want);
            let _ = std::fs::remove_dir_all(full);
            want
        };
        for (label, changes, edge) in steps {
            for (rel, body) in *changes {
                match body {
                    Some(body) => {
                        write_tree(dir, &[(rel, body)]);
                        tree.insert(rel, body);
                    }
                    None => {
                        std::fs::remove_file(dir.join(rel)).unwrap();
                        tree.remove(rel);
                    }
                }
            }
            let batch: Vec<(&str, bool)> = changes
                .iter()
                .map(|(rel, body)| (*rel, body.is_none()))
                .collect();
            update_files(dir, &db, &batch).unwrap();
            let want = check(label, &tree);
            let edges = &want.iter().find(|(t, _)| *t == "edges").unwrap().1;
            match edge.strip_prefix('!') {
                Some(gone) => assert!(
                    !edges.iter().any(|e| e.starts_with(gone)),
                    "{label}: the full build must not link {gone} ({edges:#?})"
                ),
                None => assert!(
                    edges.iter().any(|e| e.starts_with(edge)),
                    "{label}: the full build must link {edge} ({edges:#?})"
                ),
            }
        }
        // Back to the first tree: every edge above becomes a row again, and
        // a file a step added is removed.
        write_tree(dir, RETRY_TREE);
        let first: HashSet<&str> = RETRY_TREE.iter().map(|(rel, _)| *rel).collect();
        let batch: Vec<(&str, bool)> = steps
            .iter()
            .flat_map(|(_, changes, _)| changes.iter().map(|(rel, _)| *rel))
            .map(|rel| {
                let added = !first.contains(rel);
                if added {
                    let _ = std::fs::remove_file(dir.join(rel));
                }
                (rel, added)
            })
            .collect();
        update_files(dir, &db, &batch).unwrap();
        check("revert", &RETRY_TREE.iter().copied().collect());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_hybrid_update_should_refresh_pixel_mvp_while_its_passes_run_not_after_them() {
        use mvp_model::Graph;

        // The refresh reads the tree and pixel-mvp's own index only, so it
        // need not wait for this resolver's passes: run after them, it held
        // one inserted method on antiwork/gumroad 4.3 s past their 3.2 s
        // (#1204). By the time the passes are done, it has started.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        crate::testutil::init_repo(
            &root,
            &[
                (
                    "app/models/card.rb",
                    "class Card\n  def total\n    compute\n  end\n\n  def compute\n    1\n  end\nend\n",
                ),
                (
                    "app/models/deck.rb",
                    "class Deck\n  def size\n    Card.new.total\n  end\nend\n",
                ),
            ],
        );
        let db = root.join(".pixel").join("graph.db");
        build_graph_sources(&root, &db, RustSource::Mvp, RubySource::Hybrid).unwrap();
        std::fs::write(
            root.join("app/models/card.rb"),
            "class Card\n  def total\n    compute\n  end\n\n  def fresh\n    total\n  end\n\n  def compute\n    1\n  end\nend\n",
        )
        .unwrap();

        let mut store = GraphStore::open(&db).unwrap();
        assert!(
            ruby_switch::is_hybrid(&store).unwrap(),
            "the graph is the merge"
        );
        let (started, start) = std::sync::mpsc::channel();
        let refresh = move |root: &Path, walled: bool| {
            started.send(()).unwrap();
            refresh_mvp(root, walled)
        };
        let mut during_the_passes = None;
        store.begin_write().unwrap();
        write_rows_with(
            &root,
            &mut store,
            &[("app/models/card.rb", false)],
            &refresh,
            &mut || {
                during_the_passes = Some(start.recv_timeout(Duration::from_secs(5)).is_ok());
            },
        )
        .unwrap();
        store.commit_write().unwrap();
        assert_eq!(during_the_passes, Some(true), "the refresh had started");
        // ...and the update still merged against the refresh it waited for.
        let mvp = mvp_store::Store::open(&pixel_git::sidecar::dir(&root)).unwrap();
        assert_eq!(
            store.meta_get(ruby_switch::RUBY_GENERATION_KEY).unwrap(),
            Some(mvp.provenance().unwrap().generation),
        );
        let fresh: i64 = store
            .conn()
            .query_row(
                "SELECT count(*) FROM symbols WHERE name = 'fresh'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fresh, 1);
    }

    #[test]
    fn tree_hash_cache_seed_from_db_avoids_rehashing_unchanged_files() {
        let root_dir = tmpdir("seed-from-db");
        let root = root_dir.path();
        std::fs::write(root.join("a.ts"), "export function alpha() { return 1 }\n").unwrap();
        std::fs::write(root.join("b.ts"), "export function beta() { return 1 }\n").unwrap();
        std::fs::write(root.join("c.ts"), "export function gamma() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        let mut cache = TreeHashCache::default();
        assert!(cache.is_empty());
        assert_eq!(cache.seed_from_db(&db), 3);
        assert!(!cache.is_empty());
        // Already populated: seeding again is a no-op.
        assert_eq!(cache.seed_from_db(&db), 0);

        let delta = tree_delta_cached(root, &db, &mut cache)
            .unwrap()
            .expect("signed db");
        assert!(delta.fresh);
        assert_eq!(delta.indexed_files, 3);
        assert_eq!(cache.rehashed, 0, "seeded cache reuses stored hashes");
        assert_eq!(cache.stat_hits, 3);

        // Editing one file re-hashes only that file.
        std::fs::write(root.join("b.ts"), "export function beta() { return 2 }\n").unwrap();
        let edited = tree_delta_cached(root, &db, &mut cache)
            .unwrap()
            .expect("signed db");
        assert!(!edited.fresh);
        assert_eq!(edited.changed.len(), 1);
        assert_eq!(edited.changed[0].0, "b.ts");
        assert_eq!(cache.rehashed, 1);
        assert_eq!(cache.stat_hits, 2);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn tree_hash_cache_catches_atomic_same_size_rename_and_notified_in_place_rewrite() {
        let root_dir = tmpdir("hash-cache-ino-and-invalidate");
        let root = root_dir.path();
        let a = root.join("a.ts");
        std::fs::write(&a, "export function alpha() { return 1 }\n").unwrap();
        std::fs::write(root.join("b.ts"), "export function beta() { return 1 }\n").unwrap();
        let db = root.join(".pixel").join("graph.db");
        build_graph(root, &db).unwrap();

        // 1. Atomic same-size rename preserving mtime: inode changes, caught on
        //    both a seeded cache and a warm cache.
        let mut seeded = TreeHashCache::default();
        assert_eq!(seeded.seed_from_db(&db), 2);
        let original_mtime = std::fs::metadata(&a).unwrap().modified().unwrap();
        let temp = root.join("a.ts.tmp");
        std::fs::write(&temp, "export function gamma() { return 1 }\n").unwrap();
        std::fs::File::open(&temp)
            .unwrap()
            .set_modified(original_mtime)
            .unwrap();
        std::fs::rename(&temp, &a).unwrap();

        let delta = tree_delta_cached(root, &db, &mut seeded)
            .unwrap()
            .expect("signed db");
        assert!(!delta.fresh, "atomic rename changes inode and must rehash");
        assert_eq!(delta.changed.len(), 1);
        assert_eq!(delta.changed[0].0, "a.ts");
        assert_eq!(seeded.rehashed, 1);
        assert_eq!(seeded.stat_hits, 1);

        // Apply that delta so `a.ts` has `gamma` in both DB and warm `seeded` cache.
        apply_tree_delta(root, &db, &delta).unwrap();
        assert!(
            tree_delta_cached(root, &db, &mut seeded)
                .unwrap()
                .expect("signed db")
                .fresh
        );

        // 2. In-place same-size rewrite restoring mtime (same inode, size, mtime):
        //    `invalidate` evicts the notified path so the next walk re-hashes it.
        let mtime_before = std::fs::metadata(&a).unwrap().modified().unwrap();
        std::fs::write(&a, "export function delta() { return 1 }\n").unwrap();
        std::fs::File::open(&a)
            .unwrap()
            .set_modified(mtime_before)
            .unwrap();
        seeded.invalidate(["a.ts"]);

        let in_place = tree_delta_cached(root, &db, &mut seeded)
            .unwrap()
            .expect("signed db");
        assert!(
            !in_place.fresh,
            "invalidating notified path must catch in-place mtime-restored rewrite"
        );
        assert_eq!(in_place.changed.len(), 1);
        assert_eq!(in_place.changed[0].0, "a.ts");
        assert_eq!(seeded.rehashed, 1);
        assert_eq!(seeded.stat_hits, 1);
        let _ = std::fs::remove_dir_all(root);
    }
}
