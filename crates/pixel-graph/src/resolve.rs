// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Tiered call-graph resolution.
//!
//! Tiers (a name NEVER fans out to multiple definition sites as edges):
//! - T0: callee defined in the same file → `Exact`
//! - T1: callee defined in exactly one file the caller imports → `Exact`
//! - T2: callee name defined in exactly one file repo-wide → `Probable`
//! - otherwise → `unresolved_calls` row (feeds the epistemic envelope)
//!
//! Receiver honesty: a call with a real receiver expression (`x.parse()`,
//! `SymbolKind::parse`) can never be `Exact` from name-only resolution — the
//! receiver's type is not tracked, so linking it to a same-name function/
//! method would be a guess. Name-only matches are capped at `Probable`; Ruby
//! constant receivers can prove a unique owner through lexical lookup. Calls whose
//! receiver is `self`/`Self`/`this` (or absent) keep the normal tier, since
//! those resolve against the enclosing type's own methods.
//!
//! Two receiver-shaped tiebreaks extend the receiver rules, both capped at
//! `Probable`. A receiver path whose last segment names the type of exactly
//! one candidate (`pixel_git::GitRunner::new` ↔ `GitRunner::new`) links to
//! it where the name tiers would otherwise stay unresolved or shadow-vetoed;
//! the receiver names the implementing type, so a trait-impl candidate counts
//! here (`Options::default()`). And when the graph holds exactly one callable
//! definition of the name, it sits in the caller's own file as an inherent
//! method, and the receiver is a value/path (`w.push_call()`, `idx.decide()`),
//! that sole candidate is returned — no other definition exists to shadow it,
//! and a value receiver never names a trait implementor.
//!
//! A real receiver whose callee name is also defined in the caller's own file
//! is otherwise `Unresolved`: T0 would link the call
//! (`pixel_graph::build::build_graph` inside `api.rs`) to the caller's own
//! same-name symbol — a shadow, not the callee. The unresolved row keeps the
//! envelope honest (`lower_bound`, `unresolved_same_name`) instead of an edge
//! to the wrong definition.
//!
//! A third receiver rule, also capped at `Probable`, reads a receiver path as
//! a module (`pixel_rank::signals::is_test_path`, `gitsync::blob_size`): the
//! free function of that name in the one Rust file whose module path ends
//! with the receiver's segments (exactly, from the caller's module, for a
//! `crate::`/`self::`/`super::` path). The extractor also records the stated type
//! of a local receiver in place of the expression (`runner.current_branch()`
//! with `runner: &GitRunner` is stored with receiver `GitRunner`), which is
//! what lets the type tiebreak pick `GitRunner::current_branch` among
//! same-name functions.
//!
//! T1 matches on the names an import binds (`imports.bindings`), not on the
//! file it resolves to: a wildcard or file-level import proves no binding.
//! Under an alias the call site writes the importer's local name while the
//! candidate carries the source name (`use a::push as leased;` →
//! `leased()` calls `push`), so T1 looks the local name up and matches
//! candidates on the source; the source name alone is not in scope there.
//!
//! Ruby constant receivers use lexical class/module scopes instead of name tiers.
//! Their unique methods are Exact; Rails dispatch conventions remain Probable.
//!
//! A TypeScript or JavaScript call without receiver never names a method.
//! A bare identifier resolves through the lexical environment (ECMA-262,
//! `ResolveBinding`), and a class or object-literal method is a property of
//! its object, bound in no environment: inside `markYearly() { return
//! markYearly(this.model); }` the call is the imported function, and only
//! `this.markYearly()` reaches the method. No tier offers a TypeScript or
//! JavaScript method to such a call (#1511). A method of another language
//! keeps the cross-language T2 guess it had before (a JavaScript `compute()`
//! to the sole Ruby `Card#compute`).

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use rusqlite::params;

use crate::extract::ruby_associations::ASSOCIATION_REFERENCE;
use crate::extract::ruby_callbacks::{ROUTE_REFERENCE, ReferenceKind, reference_kind};
use crate::extract::{GO_PACKAGE_REFERENCE, MEMBER_REFERENCE, SCRIPT_LANGS_SQL, is_script};
use crate::store::{
    EdgeKind, EdgeRow, ExecCached, GraphStore, StoreError, SymbolKind, Tier, decode_bindings,
    decode_scope,
};

mod batch;
mod reach;
mod ruby;

pub use batch::BatchResolver;
pub use reach::UnresolvedReach;

#[derive(Debug, Default, Clone)]
pub struct ResolveStats {
    pub exact: u64,
    pub probable: u64,
    pub unresolved: u64,
}

/// One extracted call site awaiting resolution (symbol ids already assigned).
#[derive(Debug, Clone)]
pub struct PendingCall {
    pub site_byte: Option<u32>,
    pub callee_name: String,
    pub enclosing_symbol_id: Option<i64>,
    pub site_line: u32,
    /// Receiver expression text if this is a method/field call (`x.m()`,
    /// `a::b()`), else `None` for a plain call (`m()`). Used to cap
    /// non-`self` receiver calls at `Probable`.
    pub receiver: Option<String>,
}

/// All pending calls of one file.
#[derive(Debug, Clone)]
pub struct FileCalls {
    pub file_id: i64,
    pub calls: Vec<PendingCall>,
}

/// One extracted callback/reference site awaiting resolution (symbol ids
/// already assigned). A symbol passed as an argument to a call (e.g.
/// `schema.plugin(tenantScopePlugin)`). Resolves to a `References` edge,
/// which is weaker than `Calls` — it means "may be invoked", not "directly
/// called". All resolved references use `Tier::Probable`.
#[derive(Debug, Clone)]
pub struct PendingReference {
    pub name: String,
    pub enclosing_symbol_id: Option<i64>,
    pub site_line: u32,
    /// The callee that received this argument, when known.
    pub arg_of: Option<String>,
}

/// All pending references of one file.
#[derive(Debug, Clone)]
pub struct FileReferences {
    pub file_id: i64,
    pub references: Vec<PendingReference>,
}

/// Per-call resolution decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Exact(i64),
    Probable(i64),
    Unresolved,
}

#[derive(Clone, Copy)]
struct Candidate {
    file_id: i64,
    symbol_id: i64,
    kind: SymbolKind,
    start_line: u32,
    /// Method declared in a trait impl, so an implementor (or a std type the
    /// graph never sees) may be the real callee. Excluded from the receiver
    /// relaxation below.
    trait_impl: bool,
}

/// The package qualifier is separate from exact symbol imports.
struct GoImport {
    path: String,
    explicit: Option<String>,
}

impl GoImport {
    fn binds(&self, package: &str) -> bool {
        go_import_binds(&self.path, self.explicit.as_deref(), package)
    }

    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            path: row.get("path")?,
            explicit: row.get("go_name")?,
        })
    }
}

/// One import binding a name: T1 accepts a definition named `source` in
/// `file_id` for a call on a line of `scope` (empty: anywhere in the file).
struct ImportTarget {
    file_id: i64,
    source: String,
    scope: Vec<(u32, u32)>,
}

/// True iff a call on `site_line` sees names bound for `scope`. A call whose
/// line is unknown sees only the file-wide ones.
fn in_scope(scope: &[(u32, u32)], site_line: Option<u32>) -> bool {
    scope.is_empty()
        || site_line.is_some_and(|line| {
            scope
                .iter()
                .any(|&(start, end)| start <= line && line <= end)
        })
}

/// How many lines the range of `scope` holding `site_line` spans: the
/// innermost scope has the narrowest one, since a nested block or module
/// lies inside every range of the scopes around it. A file-wide scope spans
/// everything.
fn scope_width(scope: &[(u32, u32)], site_line: Option<u32>) -> u32 {
    site_line
        .and_then(|line| {
            scope
                .iter()
                .find(|&&(start, end)| start <= line && line <= end)
        })
        .map_or(u32::MAX, |&(start, end)| end - start)
}

/// Symbol-name index + import graph snapshot used for tier decisions.
pub struct ResolveIndex {
    by_name: HashMap<String, Vec<Candidate>>,
    ruby_files: HashSet<i64>,
    /// TypeScript and JavaScript files: their bare calls never name one of
    /// their methods, and their method-marked receiver is a stated class
    /// type (`typed_member_match`).
    script_files: HashSet<i64>,
    ruby_constants: std::sync::Arc<ruby::Index>,
    /// Class/module symbols supply the owner of a Ruby class-body reference.
    containers: HashSet<i64>,
    /// symbol_id → qualified name, for the type-qualified receiver tiebreak
    /// (`pixel_git::GitRunner` + `new` ↔ `GitRunner::new`). Kept beside the
    /// `Copy` candidate rows so the tier code stays copy-based.
    qualified_of: HashMap<i64, String>,
    /// (file_id, local name) → the imports binding that name. T1 requires
    /// the callee to be one of them, and the call site to sit where the
    /// import's names are in scope.
    import_bindings: HashMap<(i64, String), Vec<ImportTarget>>,
    /// file_id → the module path a Rust file defines (`rust_module_path`)
    /// and how many of its leading segments name its Cargo target's crate
    /// root (`rust_crate_depth`, `None` outside `src/`), for the module-path
    /// receiver rule (`module_match`).
    rust_modules: HashMap<i64, RustModule>,
    /// file_id → the directory of every Go file and whether it is a
    /// `_test.go` one, for the package receiver rule (`go_package_match`).
    go_files: HashMap<i64, (String, bool)>,
    /// file_id → Go package paths and their file-local names.
    go_imports: HashMap<i64, Vec<GoImport>>,
    /// The graph's Rust edges are pixel-mvp's (`mvp_adapter::rust_is_walled`).
    walled: bool,
    /// Every name some symbol carries, whatever its kind or language
    /// ([`ResolveIndex::records_once`]).
    carried: HashSet<String>,
    /// (file_id, local name) of every import binding, resolved or not: a
    /// call through one names its source, not itself.
    bound: HashSet<(i64, String)>,
}

fn callable(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Function | SymbolKind::Method | SymbolKind::Class | SymbolKind::Struct
    )
}

fn kind_priority(kind: SymbolKind) -> u8 {
    match kind {
        SymbolKind::Function => 0,
        SymbolKind::Method => 1,
        SymbolKind::Class => 2,
        SymbolKind::Struct => 3,
        _ => 9,
    }
}

fn best(cands: &[Candidate]) -> Option<i64> {
    cands
        .iter()
        .min_by_key(|c| (kind_priority(c.kind), c.start_line, c.symbol_id))
        .map(|c| c.symbol_id)
}

impl ResolveIndex {
    pub fn build(store: &GraphStore) -> Result<Self, StoreError> {
        let conn = store.conn();
        // A graph whose Rust edges are pixel-mvp's offers no Rust symbol to
        // this resolver: it decides no Rust site, and a caller of another
        // language never reaches Rust by name.
        let walled = crate::mvp_adapter::rust_is_walled(store)?;
        let ruby_files = {
            let mut stmt = conn.prepare("SELECT id FROM files WHERE lang = 'ruby'")?;
            let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
            rows.collect::<Result<HashSet<_>, _>>()?
        };
        let script_files = {
            let mut stmt = conn.prepare("SELECT id, lang FROM files")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut ids = HashSet::default();
            for row in rows {
                let (id, lang) = row?;
                if is_script(&lang) {
                    ids.insert(id);
                }
            }
            ids
        };
        let rust_modules = {
            let mut stmt = conn.prepare("SELECT id, path FROM files WHERE lang = 'rust'")?;
            let rows = stmt.query_map([], |row| {
                let path = row.get::<_, String>(1)?;
                Ok((row.get::<_, i64>(0)?, RustModule::new(&path)))
            })?;
            rows.collect::<Result<HashMap<_, _>, _>>()?
        };
        let go_files = {
            let mut stmt = conn.prepare("SELECT id, path FROM files WHERE lang = 'go'")?;
            let rows = stmt.query_map([], |row| {
                let path = row.get::<_, String>(1)?;
                Ok((
                    row.get::<_, i64>(0)?,
                    (
                        go_directory(&path).to_string(),
                        path.ends_with(GO_TEST_SUFFIX),
                    ),
                ))
            })?;
            rows.collect::<Result<HashMap<_, _>, _>>()?
        };
        let mut go_imports: HashMap<i64, Vec<GoImport>> = HashMap::default();
        {
            let mut stmt = conn.prepare("SELECT file_id, path, go_name FROM imports")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let file_id = row.get(0)?;
                if go_files.contains_key(&file_id) {
                    go_imports
                        .entry(file_id)
                        .or_default()
                        .push(GoImport::from_row(row)?);
                }
            }
        }
        let mut by_name: HashMap<String, Vec<Candidate>> = HashMap::default();
        let mut qualified_of: HashMap<i64, String> = HashMap::default();
        let mut containers = HashSet::default();
        let mut carried: HashSet<String> = HashSet::default();
        {
            // As in batch::load_name, a bare name cannot establish a
            // trait bound. Only the typed adapter sees required methods.
            let mut stmt = conn.prepare(
                "SELECT name, file_id, id, kind, start_line, trait_impl, qualified FROM symbols WHERE trait_signature = 0",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    Candidate {
                        file_id: r.get(1)?,
                        symbol_id: r.get(2)?,
                        kind: SymbolKind::parse(&r.get::<_, String>(3)?),
                        start_line: r.get(4)?,
                        trait_impl: r.get(5)?,
                    },
                    r.get::<_, String>(6)?,
                ))
            })?;
            for row in rows {
                let (name, cand, qualified) = row?;
                if matches!(cand.kind, SymbolKind::Class | SymbolKind::Module) {
                    containers.insert(cand.symbol_id);
                }
                // An anonymous group's methods are callable only through its
                // own ancestry. A value argument cannot reference them by name.
                let scoped = ruby_files.contains(&cand.file_id) && group_method(&qualified);
                qualified_of.insert(cand.symbol_id, qualified);
                if callable(cand.kind)
                    && !scoped
                    && !(walled && rust_modules.contains_key(&cand.file_id))
                {
                    by_name.entry(name.clone()).or_default().push(cand);
                }
                carried.insert(name);
            }
        }
        let mut bound: HashSet<(i64, String)> = HashSet::default();
        {
            let mut stmt = conn.prepare("SELECT file_id, bindings FROM imports")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (fid, bindings_csv) = row?;
                for b in decode_bindings(&bindings_csv) {
                    bound.insert((fid, b.local));
                }
            }
        }
        let mut import_bindings: HashMap<(i64, String), Vec<ImportTarget>> = HashMap::default();
        {
            let mut stmt = conn.prepare(
                "SELECT file_id, resolved_file_id, bindings, scope FROM imports
                  WHERE resolved_file_id IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            for row in rows {
                let (fid, dst_opt, bindings_csv, scope) = row?;
                if let Some(dst) = dst_opt {
                    let scope = decode_scope(&scope);
                    // An empty column means wildcard or unknown and grants
                    // no T1 Exact confidence.
                    for b in decode_bindings(&bindings_csv) {
                        import_bindings
                            .entry((fid, b.local))
                            .or_default()
                            .push(ImportTarget {
                                file_id: dst,
                                source: b.source,
                                scope: scope.clone(),
                            });
                    }
                }
            }
        }
        Ok(Self {
            by_name,
            ruby_files,
            script_files,
            ruby_constants: std::sync::Arc::new(ruby::Index::build(store)?),
            containers,
            qualified_of,
            import_bindings,
            rust_modules,
            go_files,
            go_imports,
            walled,
            carried,
            bound,
        })
    }

    /// True iff an unresolved call to `name` in `file_id` is recorded once
    /// per file and name (`GraphStore::insert_unresolved_name`) instead of
    /// per site: no symbol carries the name, of any kind or language, so
    /// only a later definition of that very name can link it, and the
    /// update that defines it reads the file again (`write_rows`). Not in a
    /// Ruby file, whose rules reach a callee the call does not name
    /// (`perform_later` reads `#perform`, `new` reads `#initialize`), nor
    /// through an import binding (`push as ship`), whose source may be
    /// defined later under another name.
    pub fn records_once(&self, file_id: i64, name: &str) -> bool {
        !self.carried.contains(name)
            && !self.ruby_files.contains(&file_id)
            && !self.bound.contains(&(file_id, name.to_string()))
    }

    /// True iff `file_id` is a Rust file of a graph whose Rust edges are
    /// pixel-mvp's.
    fn walled_file(&self, file_id: i64) -> bool {
        self.walled && self.rust_modules.contains_key(&file_id)
    }

    /// True iff some symbol in the graph is named `name`.
    pub fn defines(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// True iff `name` can name a symbol from `file_id`. An alias counts only
    /// when the imported file defines its source: it names no symbol itself,
    /// and a same-name definition elsewhere is not what it means there. Any
    /// other name — imported under its own name or not imported — counts
    /// when some symbol carries it, as before aliases were tracked.
    /// Only the imports that apply on `site_line` count: an alias in another
    /// module does not hide a same-name function of this one.
    fn names_a_symbol(&self, file_id: i64, name: &str, site_line: Option<u32>) -> bool {
        let targets = self.applicable_targets(file_id, name, site_line);
        if targets.is_empty() {
            return self.defines(name);
        }
        targets.iter().any(|t| {
            if t.source == name {
                self.defines(name)
            } else {
                self.defines_in_file(t.file_id, &t.source)
            }
        })
    }

    /// The imports binding `name` in `file_id` that apply on `site_line`:
    /// those in scope there, and of those only the innermost, since a nested
    /// block's or module's `use` shadows the ones around it.
    fn applicable_targets(
        &self,
        file_id: i64,
        name: &str,
        site_line: Option<u32>,
    ) -> Vec<&ImportTarget> {
        let Some(targets) = self.import_bindings.get(&(file_id, name.to_string())) else {
            return Vec::new();
        };
        let visible: Vec<&ImportTarget> = targets
            .iter()
            .filter(|t| in_scope(&t.scope, site_line))
            .collect();
        let Some(narrowest) = visible
            .iter()
            .map(|t| scope_width(&t.scope, site_line))
            .min()
        else {
            return Vec::new();
        };
        visible
            .into_iter()
            .filter(|t| scope_width(&t.scope, site_line) == narrowest)
            .collect()
    }

    /// True iff an import of `file_id` in scope on `site_line` binds `name`
    /// as an alias of another name. The alias is what `name` means there, so
    /// a same-name definition elsewhere can never be its target, even as T2's
    /// sole candidate.
    fn binds_an_alias(&self, file_id: i64, name: &str, site_line: Option<u32>) -> bool {
        self.applicable_targets(file_id, name, site_line)
            .iter()
            .any(|t| t.source != name)
    }

    /// The tier decision for one call from `caller_file_id` to `name`.
    /// `receiver` is the receiver expression text (if any) of the call site;
    /// a real receiver (not `self`/`Self`/`this`) caps the result at
    /// `Probable` because the receiver's type is unknown to the resolver.
    /// A real receiver whose name is also defined in the caller's own file is
    /// `Unresolved`: T0 would otherwise point the call at the caller's
    /// same-name symbol (the shadow) instead of the receiver's own callee.
    ///
    /// Two receiver-shaped exceptions fire before that veto:
    ///
    /// - `receiver-type-match`: the receiver is a value/path whose last
    ///   segment is the type of exactly one same-name candidate
    ///   (`pixel_git::GitRunner::new` → `GitRunner::new`). That candidate is
    ///   returned as `Probable` — the type identity is still a guess, but a
    ///   better-evidenced one than the caller's own same-name symbol. A
    ///   trait-impl candidate counts here: the receiver names the implementing
    ///   type, so `Options::default()` can only call `Options`'s `Default`
    ///   impl. Outside the shadow case it only fires where the name tiers
    ///   refused (`Unresolved`), so an import-resolved `Exact` target is never
    ///   second-guessed. A Rust module path (`module_match`) names its
    ///   function the same way. Go package qualifiers are checked first,
    ///   before a repo-wide guess can override the file's imports.
    /// - `sole-local-method`: when the graph holds exactly one callable
    ///   definition of `name`, it sits in the caller's own file, it is an
    ///   inherent method, and the receiver text is a value/path rather than a
    ///   chained expression, there is no competing definition T0 could shadow
    ///   and no trait implementor the graph cannot see. The call gets that
    ///   sole candidate as `Probable` — never `Exact`.
    ///
    /// A same-file free function (`path.exists()`), a trait-impl method on a
    /// value receiver (`x.clone()` next to `Box::clone`), a chained receiver
    /// (`words.iter().count()`), two same-name methods in one file
    /// (`A::walk` beside `B::walk`), and any name with a definition in
    /// another file keep the shadow veto.
    ///
    /// Without a site line, only the imports in scope in the whole file count
    /// for T1; [`Self::decide_at`] places the call. Without the calling
    /// symbol either, a Ruby call on `self` (bare or written) to a name
    /// defined in its file and elsewhere cannot be matched to the caller's
    /// class and stays `Unresolved`; the resolver paths pass the caller.
    /// Passed method symbols also need their receiving DSL: use
    /// [`Self::decide_reference`] for reference rows, never this call API.
    /// A relative Ruby constant needs a site line to establish lexical scope;
    /// only an absolute (`::Foo`) constant can resolve without that input.
    pub fn decide(&self, caller_file_id: i64, name: &str, receiver: Option<&str>) -> Decision {
        self.decide_from(caller_file_id, None, name, receiver, None)
    }

    /// [`Self::decide`] for a call on `site_line`, locating import bindings
    /// and Ruby lexical class/module scopes.
    pub fn decide_at(
        &self,
        caller_file_id: i64,
        name: &str,
        receiver: Option<&str>,
        site_line: u32,
    ) -> Decision {
        self.decide_from(caller_file_id, None, name, receiver, Some(site_line))
    }

    /// Resolve a passed method using its enclosing owner and receiving DSL.
    ///
    /// Rails symbol callbacks name instance methods of the declaring class/module.
    /// Literal `send` on self uses the enclosing method's kind, or the class method
    /// from a class body. A generated alias or delegator (`alias_method`,
    /// `delegate ... to:`) names a method of its own owner and kind. An unrelated class never supplies a fallback, and reopened
    /// definitions remain unresolved because their load order is unknown.
    /// Both initial references and stored references replay this rule; ordinary
    /// identifier arguments retain the name/import lookup of [`Self::decide_at`].
    ///
    /// A Go package member (`run(start.Run)`, `arg_of` carrying
    /// [`GO_PACKAGE_REFERENCE`]) is the function of that package
    /// ([`Self::go_package_match`]) or nothing: the name tiers would link a
    /// same-name function of a package the argument does not name.
    ///
    /// A TypeScript or JavaScript member passed as a value (`run(this.format)`,
    /// `onClick={store.save}`, `arg_of` carrying [`MEMBER_REFERENCE`]) is
    /// decided as the call `object.name()`; only a bare name is a lexical
    /// binding that no method answers.
    pub fn decide_reference(
        &self,
        file_id: i64,
        caller_id: Option<i64>,
        name: &str,
        arg_of: Option<&str>,
        site_line: u32,
    ) -> Decision {
        if let Some(package) = arg_of.and_then(|arg_of| arg_of.strip_prefix(GO_PACKAGE_REFERENCE)) {
            return self
                .go_package_match(file_id, package, name)
                .map_or(Decision::Unresolved, Decision::Probable);
        }
        if let Some((object, _)) = arg_of
            .and_then(|arg_of| arg_of.strip_prefix(MEMBER_REFERENCE))
            .and_then(|member| member.split_once(' '))
        {
            return self.decide_at(file_id, name, Some(object), site_line);
        }
        let Some(kind) = self.ruby_reference_kind(file_id, arg_of) else {
            return self.decide_at(file_id, name, None, site_line);
        };
        // A route names its controller, an association its model class:
        // that owner's definition or nothing, never a same-name fallback.
        match (kind, arg_of) {
            (ReferenceKind::Route, Some(arg_of)) => {
                let controller = arg_of.trim_start_matches(ROUTE_REFERENCE);
                return self.ruby_constants.instance_dispatch(controller, name);
            }
            (ReferenceKind::Association, Some(arg_of)) => {
                let path = arg_of
                    .trim_start_matches(ASSOCIATION_REFERENCE)
                    .split_once(' ')
                    .map_or("", |(_, path)| path);
                return caller_id
                    .filter(|c| self.containers.contains(c))
                    .and_then(|c| self.qualified_of.get(&c))
                    .map_or(Decision::Unresolved, |owner| {
                        self.ruby_constants.association_target(owner, path)
                    });
            }
            _ => {}
        }
        // A method its owner does not define itself may come from an
        // ancestor: a callback in a concern, an alias of an inherited method.
        if let Some((owner, separator)) = caller_id.and_then(|c| self.reference_side(c, kind)) {
            match self.ruby_constants.lookup(owner, separator, name) {
                ruby::Lookup::GroupMethod(id) | ruby::Lookup::Found(id) => {
                    return Decision::Probable(id);
                }
                ruby::Lookup::Abstain => return Decision::Unresolved,
                ruby::Lookup::Own | ruby::Lookup::NotFound => {}
            }
        }
        let target = caller_id.and_then(|caller| {
            let qualified = self.qualified_of.get(&caller)?;
            let (owner, separator) = if self.containers.contains(&caller) {
                (
                    qualified.as_str(),
                    if kind == ReferenceKind::Send {
                        '.'
                    } else {
                        '#'
                    },
                )
            } else if matches!(kind, ReferenceKind::Send | ReferenceKind::Alias) {
                ruby_owner(qualified)?
            } else {
                return None;
            };
            let mut candidates = self.by_name.get(name)?.iter().filter(|candidate| {
                self.ruby_files.contains(&candidate.file_id)
                    && self
                        .qualified_of
                        .get(&candidate.symbol_id)
                        .and_then(|q| ruby_owner(q))
                        == Some((owner, separator))
            });
            let first = candidates.next()?;
            candidates.next().is_none().then_some(first.symbol_id)
        });
        target.map_or(Decision::Unresolved, Decision::Probable)
    }

    /// The owner and side a method-symbol reference from `caller` names: a
    /// callback or alias in a class body the owner's instance methods, a
    /// `send` there the owner's own, and in a method body the method's side.
    fn reference_side(&self, caller: i64, kind: ReferenceKind) -> Option<(&str, char)> {
        let qualified = self.qualified_of.get(&caller)?;
        if self.containers.contains(&caller) {
            Some((
                qualified.as_str(),
                if kind == ReferenceKind::Send {
                    '.'
                } else {
                    '#'
                },
            ))
        } else if matches!(kind, ReferenceKind::Send | ReferenceKind::Alias) {
            ruby_owner(qualified)
        } else {
            None
        }
    }

    fn ruby_reference_kind(&self, file_id: i64, arg_of: Option<&str>) -> Option<ReferenceKind> {
        if self.ruby_files.contains(&file_id) {
            arg_of.and_then(reference_kind)
        } else {
            None
        }
    }

    fn decide_from(
        &self,
        caller_file_id: i64,
        caller_symbol_id: Option<i64>,
        name: &str,
        receiver: Option<&str>,
        site_line: Option<u32>,
    ) -> Decision {
        let (receiver, method_call) = split_method_receiver(receiver);
        // A call on `self`, bare or written, follows the caller's ancestor
        // chain: a prepended module before the owner, an included concern or
        // a superclass when the owner does not define the name.
        if self.ruby_files.contains(&caller_file_id)
            && matches!(receiver.map(str::trim), None | Some("self"))
            && let Some((owner, separator)) =
                caller_symbol_id.and_then(|id| self.ruby_self_side(id))
        {
            match self.ruby_constants.lookup(owner, separator, name) {
                ruby::Lookup::GroupMethod(id) => return Decision::Exact(id),
                ruby::Lookup::Found(id) => return Decision::Probable(id),
                ruby::Lookup::Abstain => return Decision::Unresolved,
                ruby::Lookup::Own => {}
                // `self` in an instance method never reaches a method of the
                // class itself, nor the reverse: a name only the other side's
                // chain defines is not this call's target, however unique.
                ruby::Lookup::NotFound => {
                    let other = if separator == '#' { '.' } else { '#' };
                    if self.ruby_constants.lookup(owner, other, name) != ruby::Lookup::NotFound {
                        return Decision::Unresolved;
                    }
                }
            }
        }
        if self.ruby_files.contains(&caller_file_id)
            && let Some(receiver) = receiver
            && let Some(decision) =
                self.ruby_constants
                    .decide(caller_file_id, receiver, name, site_line)
        {
            return decision;
        }
        if self.ruby_files.contains(&caller_file_id)
            && self.ambiguous_local_name(caller_file_id, name)
        {
            match receiver.map(str::trim) {
                // Ruby sends a call without receiver to `self`, so a bare
                // `access_logs(...)` names the caller's own method as surely
                // as `self.access_logs(...)` does.
                None | Some("self") => {
                    return caller_symbol_id
                        .and_then(|id| self.ruby_self_target(caller_file_id, id, name))
                        .map_or(Decision::Unresolved, Decision::Exact);
                }
                Some(_) => {}
            }
        }
        if method_call
            && self.script_files.contains(&caller_file_id)
            && let Some(ty) = receiver
        {
            if let Some(id) = self.typed_member_match(caller_file_id, ty, name, site_line) {
                return Decision::Probable(id);
            }
            // The type names no class of the graph that defines `name`: the
            // receiver is as opaque as the `this.field` it was written as.
            if self.defines_in_file(caller_file_id, name) {
                return Decision::Unresolved;
            }
            return match self.decide_raw(caller_file_id, name, site_line, false) {
                Decision::Exact(id) => Decision::Probable(id),
                raw => raw,
            };
        }
        if let Some(imports) = self.go_imports.get(&caller_file_id) {
            if let Some(package) = receiver.map(str::trim) {
                if imports.iter().any(|import| import.binds(package)) {
                    return self
                        .go_package_match(caller_file_id, package, name)
                        .map_or(Decision::Unresolved, Decision::Probable);
                }
            } else if imports.iter().any(|i| i.binds("."))
                && let Some(id) = self.go_package_match(caller_file_id, ".", name)
                && !self.by_name[name]
                    .iter()
                    .any(|c| c.file_id == caller_file_id && c.kind == SymbolKind::Function)
            {
                return Decision::Probable(id);
            }
        }
        if has_real_receiver(receiver) && self.defines_in_file(caller_file_id, name) {
            if let Some(r) = receiver
                && let Some(id) = self.receiver_match(caller_file_id, r, name, method_call)
            {
                return Decision::Probable(id);
            }
            if let Some(r) = receiver
                && is_value_receiver(r)
                && let Some(id) = self.sole_inherent_method(name)
            {
                return Decision::Probable(id);
            }
            return Decision::Unresolved;
        }
        let lexical = receiver.is_none() && self.script_files.contains(&caller_file_id);
        let raw = self.decide_raw(caller_file_id, name, site_line, lexical);
        if has_real_receiver(receiver) {
            if let Decision::Exact(id) = raw {
                // Downgrade: a non-self receiver means we cannot confirm the
                // callee is the same definition the receiver's type resolves
                // to.
                return Decision::Probable(id);
            }
            // The name tiers refused (several files define the name); the
            // receiver still names a type the graph knows, so that candidate
            // is better evidence than nothing.
            if matches!(raw, Decision::Unresolved)
                && let Some(r) = receiver
                && let Some(id) = self.receiver_match(caller_file_id, r, name, method_call)
            {
                return Decision::Probable(id);
            }
        }
        raw
    }

    /// What `self` is in the body of the Ruby symbol `caller`: an instance of
    /// its owner in a method (`Foo#run` → `(Foo, '#')`), the owner itself in
    /// a singleton method (`Foo.run`) or in a class or module body.
    fn ruby_self_side(&self, caller: i64) -> Option<(&str, char)> {
        let qualified = self.qualified_of.get(&caller)?;
        if self.containers.contains(&caller) {
            Some((qualified.as_str(), '.'))
        } else {
            ruby_owner(qualified)
        }
    }

    fn ambiguous_local_name(&self, caller_file_id: i64, name: &str) -> bool {
        let Some(candidates) = self.by_name.get(name) else {
            return false;
        };
        let local_count = candidates
            .iter()
            .filter(|candidate| candidate.file_id == caller_file_id)
            .count();
        local_count > 1
            || (local_count == 1
                && candidates
                    .iter()
                    .any(|candidate| candidate.file_id != caller_file_id))
    }

    /// The caller's own method `name`: a candidate of the caller's class and
    /// kind (`#` instance, `.` class) in the caller's file. `None` when that
    /// file has none, or when another file defines the same owner's method
    /// too: a class reopened elsewhere can redefine it, and the definition
    /// Ruby keeps is whichever loads last, which the graph cannot tell.
    fn ruby_self_target(
        &self,
        caller_file_id: i64,
        caller_symbol_id: i64,
        name: &str,
    ) -> Option<i64> {
        let caller_owner = self.ruby_self_side(caller_symbol_id)?;
        let same_owner: Vec<Candidate> = self
            .by_name
            .get(name)?
            .iter()
            .copied()
            .filter(|candidate| {
                self.qualified_of
                    .get(&candidate.symbol_id)
                    .and_then(|qualified| ruby_owner(qualified))
                    == Some(caller_owner)
            })
            .collect();
        if same_owner
            .iter()
            .any(|candidate| candidate.file_id != caller_file_id)
        {
            return None;
        }
        best(&same_owner)
    }

    /// The candidate a receiver names: the method of the type it ends with
    /// (`qualified_match`), else, for a path call (`util::run()`, never the
    /// method call `util.run()`, which calls a method of the value `util`),
    /// the free function of the module it spells (`module_match`).
    fn receiver_match(
        &self,
        caller_file_id: i64,
        receiver: &str,
        name: &str,
        method_call: bool,
    ) -> Option<i64> {
        self.qualified_match(receiver, name).or_else(|| {
            (!method_call)
                .then(|| self.module_match(caller_file_id, receiver, name))
                .flatten()
        })
    }

    /// The sole function `name` of the Go package the receiver names: in
    /// `daemon.Run()`, a [qualified identifier](https://go.dev/ref/spec#Qualified_identifiers)
    /// reads `Run` from the package block of an imported package. The
    /// package is the directory an import of the calling file ends with
    /// (`example.com/app/internal/daemon` is `internal/daemon`: the module
    /// path in front is not in the graph), the longest one when several
    /// directories holding a `name` end it. Only a function matches, never
    /// a method, and never one declared in a `_test.go` file, which no
    /// other package can import.
    ///
    /// Each import selects its own longest directory. Two dot imports
    /// exporting the name compete even if one has a longer path. A unique
    /// hit is still Probable because a local variable can shadow the name.
    fn go_package_match(&self, caller_file_id: i64, receiver: &str, name: &str) -> Option<i64> {
        if !name.starts_with(char::is_uppercase) {
            return None;
        }
        let imports = self.go_imports.get(&caller_file_id)?;
        let candidates = self.by_name.get(name)?;
        let mut target = None;
        for import in imports.iter().filter(|i| i.binds(receiver.trim())) {
            let mut longest = None;
            let mut hit = None;
            for cand in candidates {
                let Some((directory, false)) = self.go_files.get(&cand.file_id) else {
                    continue;
                };
                if cand.kind != SymbolKind::Function
                    || !go_directory_matches(&import.path, directory)
                {
                    continue;
                }
                let length = Some(directory.len());
                if length > longest {
                    longest = length;
                    hit = Some(cand.symbol_id);
                } else if length == longest {
                    hit = None;
                }
            }
            if longest.is_some() {
                let id = hit?;
                if target.replace(id).is_some() {
                    return None;
                }
            }
        }
        target
    }

    fn module_match(&self, caller_file_id: i64, receiver: &str, name: &str) -> Option<i64> {
        let caller = self.rust_modules.get(&caller_file_id)?;
        let functions = self
            .by_name
            .get(name)?
            .iter()
            .filter(|c| c.kind == SymbolKind::Function)
            .filter_map(|c| Some((c.symbol_id, self.rust_modules.get(&c.file_id)?)));
        caller.select(receiver, functions)
    }

    /// The method `name` of the TS/JS class `ty` that a call on a typed field
    /// reaches (`this.users.find()`, `users: UserService` → `UserService.find`):
    /// `ty` resolves from the caller like a call of that name would (its own
    /// file, then its imports, then the one file defining it), and must be a
    /// class; the method is the one that class's file defines under the class.
    /// `None` when the type resolves to nothing or to no class (an interface,
    /// a package type), or when the class does not define `name` itself (an
    /// inherited method: the base class is not followed). A type some import
    /// of the caller binds but does not resolve (`ConfigService` from
    /// `@nestjs/config`) is that package's: the one same-named class of the
    /// repository (T2) is not it. An aliased import (`UserService as Users`)
    /// finds the class under its own name.
    fn typed_member_match(
        &self,
        caller_file_id: i64,
        ty: &str,
        name: &str,
        site_line: Option<u32>,
    ) -> Option<i64> {
        if !is_plain_ident(ty) {
            return None;
        }
        // `import_tier` answers only `Exact`: a `Probable` here is T2.
        let class = match self.decide_raw(caller_file_id, ty, site_line, false) {
            Decision::Exact(class) => class,
            // A binding that resolved to a file (a barrel re-export) is not a package's.
            Decision::Probable(class)
                if !self.bound.contains(&(caller_file_id, ty.to_string()))
                    || self
                        .import_bindings
                        .contains_key(&(caller_file_id, ty.to_string())) =>
            {
                class
            }
            _ => return None,
        };
        let qualified = self.qualified_of.get(&class)?;
        let class_name = qualified.rsplit('.').next().unwrap_or(qualified);
        let class = self
            .by_name
            .get(class_name)?
            .iter()
            .find(|c| c.symbol_id == class && c.kind == SymbolKind::Class)?;
        let method = format!("{}.{name}", self.qualified_of.get(&class.symbol_id)?);
        let mut hits = self.by_name.get(name)?.iter().filter(|c| {
            c.file_id == class.file_id
                && c.kind == SymbolKind::Method
                && self.qualified_of.get(&c.symbol_id) == Some(&method)
        });
        let hit = hits.next()?;
        hits.next().is_none().then_some(hit.symbol_id)
    }

    /// The sole callable candidate of `name` whose qualified name starts with
    /// the receiver path's last segment (`pixel_git::GitRunner` + `new` →
    /// `GitRunner::new`). The receiver names the implementing type, so a
    /// trait-impl candidate matches too: `Options::default()` can only call
    /// `Options`'s `Default` impl, unlike `opts.default()`, which
    /// `sole_inherent_method_in` refuses. More than one matching candidate —
    /// the same type name in two files, or an inherent method beside a
    /// trait-impl one — is ambiguous and returns `None`, as does a receiver
    /// that is not a plain value/path (`get_store().open()`).
    fn qualified_match(&self, receiver: &str, name: &str) -> Option<i64> {
        if !is_value_receiver(receiver) {
            return None;
        }
        let segment = receiver.trim().rsplit("::").next()?;
        let prefix = format!("{segment}::");
        let mut hit: Option<i64> = None;
        for cand in self.by_name.get(name)? {
            let Some(qualified) = self.qualified_of.get(&cand.symbol_id) else {
                continue;
            };
            if qualified.starts_with(&prefix) {
                if hit.is_some() {
                    return None;
                }
                hit = Some(cand.symbol_id);
            }
        }
        hit
    }

    /// The symbol id of the graph's sole callable definition of `name`, when
    /// it is an inherent method. `None` when the name has no definition, or
    /// when the one definition is a trait-impl method or a free function.
    /// `decide` only calls this under the shadow veto — the name is already
    /// known to be defined in the caller's own file — so the sole definition
    /// is that file's. Two definitions (`A::walk` beside `B::walk`, a
    /// competing file) never reach the single-candidate slice.
    fn sole_inherent_method(&self, name: &str) -> Option<i64> {
        let [candidate] = self.by_name.get(name)?.as_slice() else {
            return None;
        };
        (!candidate.trait_impl && candidate.kind == SymbolKind::Method)
            .then_some(candidate.symbol_id)
    }

    /// True iff `name` has a callable definition in `file_id` — the T0 case
    /// `decide` must not use for a call with a real receiver.
    fn defines_in_file(&self, file_id: i64, name: &str) -> bool {
        self.by_name
            .get(name)
            .is_some_and(|cands| cands.iter().any(|c| c.file_id == file_id))
    }

    /// Tier decision ignoring receiver type (the original name-only logic).
    /// `lexical`: the call can only name a binding of its lexical
    /// environment (a TypeScript or JavaScript call without receiver), so no
    /// TypeScript or JavaScript method is a candidate of T0 or T2. T1 needs no
    /// filter: an import binds an export, never a method.
    fn decide_raw(
        &self,
        caller_file_id: i64,
        name: &str,
        site_line: Option<u32>,
        lexical: bool,
    ) -> Decision {
        let all = self.by_name.get(name).map_or(&[][..], Vec::as_slice);
        // What the call may reach. The methods left out still make the name
        // ambiguous for T2 below: a bare `set()` beside a method `set` may be
        // a destructured local, not the one function `set` elsewhere.
        let cands: Vec<Candidate> = all
            .iter()
            .copied()
            .filter(|c| {
                !(lexical && c.kind == SymbolKind::Method && self.script_files.contains(&c.file_id))
            })
            .collect();
        // T0: same file.
        let same_file: Vec<Candidate> = cands
            .iter()
            .copied()
            .filter(|c| c.file_id == caller_file_id)
            .collect();
        if let Some(id) = best(&same_file) {
            return Decision::Exact(id);
        }
        // T1: defined in exactly one file that explicitly imported this name.
        // File-level or wildcard imports cannot prove an unqualified binding,
        // so they remain eligible only for repo-wide T2 Probable resolution.
        if let Some(decision) = self.import_tier(caller_file_id, name, site_line) {
            return decision;
        }
        if self.binds_an_alias(caller_file_id, name, site_line) {
            return Decision::Unresolved;
        }
        // T2: unique definition file repo-wide, counting every definition.
        let files: HashSet<i64> = all.iter().map(|c| c.file_id).collect();
        if files.len() == 1
            && let Some(id) = best(&cands)
        {
            // T2 must not restore a function hidden by an explicit Go
            // import. Value receivers can still call methods.
            if let Some(imports) = self.go_imports.get(&caller_file_id)
                && let Some(c) = cands.iter().find(|c| c.symbol_id == id)
                && c.kind == SymbolKind::Function
                && let Some((directory, _)) = self.go_files.get(&c.file_id)
                && imports
                    .iter()
                    .any(|i| i.explicit.is_some() && go_directory_matches(&i.path, directory))
            {
                return Decision::Unresolved;
            }
            return Decision::Probable(id);
        }
        Decision::Unresolved
    }

    /// T1: the definitions the imports binding `name` in `caller_file_id`
    /// point at — a symbol named after the binding's source in the file the
    /// import resolved to — counting only the imports that apply on
    /// `site_line` (`applicable_targets`: in scope, innermost first). `None`
    /// when none binds `name` or none lands on a definition (T2 decides);
    /// `Unresolved` when the applicable imports name several items, even in
    /// one file, since a name never fans out and the resolver will not pick
    /// between them by symbol order.
    fn import_tier(
        &self,
        caller_file_id: i64,
        name: &str,
        site_line: Option<u32>,
    ) -> Option<Decision> {
        let targets = self.applicable_targets(caller_file_id, name, site_line);
        let items: HashSet<(i64, &str)> = targets
            .iter()
            .map(|t| (t.file_id, t.source.as_str()))
            .collect();
        let [(file_id, source)] = items.into_iter().collect::<Vec<_>>()[..] else {
            return (!targets.is_empty()).then_some(Decision::Unresolved);
        };
        let hits: Vec<Candidate> = self
            .by_name
            .get(source)?
            .iter()
            .copied()
            .filter(|c| c.file_id == file_id)
            .collect();
        best(&hits).map(Decision::Exact)
    }
}

/// File-based Rust module lookup shared by the fallback and incoming call hints.
#[derive(Clone, Debug)]
pub(crate) struct RustModule {
    path: Vec<String>,
    depth: Option<usize>,
}

impl RustModule {
    pub(crate) fn new(path: &str) -> Self {
        Self {
            path: rust_module_path(path),
            depth: rust_crate_depth(path),
        }
    }

    pub(crate) fn path(&self) -> &[String] {
        &self.path
    }

    /// The sole candidate free function defined in the Rust file whose module
    /// path the receiver spells. A path anchored at the caller (`crate::`,
    /// `self::`, `super::`) is resolved against the caller's own module and
    /// must equal the file's path; any other path names a module by its
    /// trailing segments: `pixel_rank::signals` is
    /// `crates/pixel-rank/src/signals.rs`, `gitsync` any `gitsync.rs` or
    /// `gitsync/mod.rs`. Methods never match: a module path calls a free
    /// function, and a type path is `qualified_match`'s. Two files ending the
    /// same way (`a/util.rs` and `b/util.rs` for `util::f`) are ambiguous and
    /// return `None`, as do a receiver that is not a plain path, a caller
    /// that is not a Rust file, and an anchor the caller's module cannot
    /// place (a file outside `src/`, `super` past the crate root). `crate`
    /// is the caller's Cargo target: a binary under `src/bin/` is its own
    /// crate, not the library's. The caller's module is its file's: inside an inline
    /// `mod`, `self`/`super` read one level off, which the `Probable` tier
    /// allows for.
    pub(crate) fn select<'a, T>(
        &self,
        receiver: &str,
        functions: impl Iterator<Item = (T, &'a Self)>,
    ) -> Option<T> {
        if !is_value_receiver(receiver) {
            return None;
        }
        let segments: Vec<&str> = receiver.trim().split("::").collect();
        let target = if matches!(segments[0], "crate" | "self" | "super") {
            Some(anchor_module_path(&self.path, self.depth?, &segments)?)
        } else {
            None
        };
        let mut hits = functions.filter(|(_, module)| {
            target.as_ref().map_or_else(
                || ends_with_path(&module.path, &segments),
                |t| &module.path == t,
            )
        });
        let (hit, _) = hits.next()?;
        hits.next().is_none().then_some(hit)
    }
}

/// The module path a Rust source file defines, as a `use` path spells it:
/// the crate (the directory holding `src/`, `-` read as `_`), then one
/// segment per directory and file under `src/`, where `lib.rs`, `main.rs`
/// and `mod.rs` stand for their directory's module
/// (`crates/pixel-rank/src/signals.rs` → `pixel_rank::signals`). A path
/// without `src/` keeps its directories and file stem.
fn rust_module_path(path: &str) -> Vec<String> {
    let parts: Vec<&str> = path.split('/').collect();
    let (krate, rest) = match parts.iter().rposition(|p| *p == "src") {
        Some(src) => (src.checked_sub(1).map(|i| parts[i]), &parts[src + 1..]),
        None => (None, &parts[..]),
    };
    let mut module: Vec<String> = krate.map(|k| k.replace('-', "_")).into_iter().collect();
    for (i, part) in rest.iter().enumerate() {
        let last = i + 1 == rest.len();
        let stem = if last {
            part.strip_suffix(".rs").unwrap_or(part)
        } else {
            part
        };
        if !(last && matches!(stem, "lib" | "main" | "mod")) {
            module.push(stem.to_string());
        }
    }
    module
}

/// How many leading segments of `rust_module_path(path)` name the crate root
/// of the Cargo target the file belongs to: the package directory holding
/// `src/` (when there is one), plus `bin::<name>` for a binary target under
/// `src/bin/` (`src/bin/<name>.rs`, `src/bin/<name>/main.rs` and the modules
/// beside them), which is a crate of its own, not the library's. `None` for a
/// file outside `src/` (`tests/`, `examples/`, a script), whose target root
/// the path does not tell.
/// <https://doc.rust-lang.org/cargo/reference/cargo-targets.html>
fn rust_crate_depth(path: &str) -> Option<usize> {
    let parts: Vec<&str> = path.split('/').collect();
    let src = parts.iter().rposition(|p| *p == "src")?;
    let package = usize::from(src > 0);
    let binary = parts.len() > src + 2 && parts[src + 1] == "bin";
    Some(package + if binary { 2 } else { 0 })
}

/// The suffix of a Go test file: its declarations are compiled for
/// `go test` only, so no other package reaches them.
const GO_TEST_SUFFIX: &str = "_test.go";

/// The directory of a repository-relative `path`, empty at the root.
fn go_directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

/// The names a Go import path may bind when the import gives none. The
/// package clause decides, and the graph stores none, so this follows the
/// go tool's assumption (`ImportPathToAssumedName` in
/// `golang.org/x/tools/internal/imports`) element by element
/// ([`go_assumed_name`]: `gopkg.in/yaml.v3` is `yaml`, `go-sqlite3` is
/// `sqlite3`) and returns the last element's name and, when that element is
/// a [major-version suffix](https://go.dev/ref/mod#major-version-suffixes),
/// its parent's: `example.com/foo/v2` may be `foo` or `v2`, since a `v2`
/// directory may declare `package v2`. `v0` and `v1` are never such a
/// suffix, so `k8s.io/api/core/v1` binds `v1` only, its Kubernetes package
/// clause, and never `core`.
fn go_package_names(import: &str) -> (&str, Option<&str>) {
    let mut elements = import.rsplit('/');
    let last = elements.next().unwrap_or_default();
    let parent = elements
        .next()
        .filter(|_| is_go_major_suffix(last))
        .map(go_assumed_name);
    (go_assumed_name(last), parent)
}

/// True iff a Go import path element is a major-version suffix: `v`
/// followed by a version of 2 or more, written without a leading zero.
fn is_go_major_suffix(element: &str) -> bool {
    element.strip_prefix('v').is_some_and(|n| {
        !n.starts_with('0')
            && n.bytes().all(|b| b.is_ascii_digit())
            && n.parse::<u64>().is_ok_and(|major| major >= 2)
    })
}

/// The package name the go tool assumes for one import path element: no
/// `go-` prefix, cut at the first character that cannot be in an identifier.
fn go_assumed_name(element: &str) -> &str {
    let base = element.strip_prefix("go-").unwrap_or(element);
    base.find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .map_or(base, |end| &base[..end])
}

/// [Go import declarations](https://go.dev/ref/spec#Import_declarations):
/// an explicit name replaces the assumed one. A blank import binds nothing.
/// The resolver uses `.` for unqualified access to exported names.
pub(crate) fn go_import_binds(import: &str, explicit: Option<&str>, package: &str) -> bool {
    if let Some(name) = explicit {
        return name != "_" && name == package;
    }
    let (last, parent) = go_package_names(import);
    last == package || parent == Some(package)
}

/// Match a whole directory suffix, never a partial path component.
fn go_directory_matches(import: &str, directory: &str) -> bool {
    import
        .strip_suffix(directory)
        .is_some_and(|front| front.is_empty() || front.ends_with('/'))
}

/// A Rust method call's receiver, as the extractor records it: the value's
/// text or stated type behind a leading `.` (`.runner`, `.GitRunner`), which
/// no path or expression starts with. Returns the receiver without the mark
/// and whether it was there; a path receiver (`gitsync`, `a::b`) and every
/// other language's receiver come back as they are.
fn split_method_receiver(receiver: Option<&str>) -> (Option<&str>, bool) {
    match receiver.and_then(|r| r.strip_prefix('.')) {
        Some(value) => (Some(value), true),
        None => (receiver, false),
    }
}

/// The module path an anchored `segments` names from a caller in `caller`
/// (whose first `depth` segments are the crate): `crate::a` is the crate's
/// `a`, `self::a` the caller's child `a`, each leading `super` one level up.
/// `None` when a `super` climbs past the crate root.
fn anchor_module_path(caller: &[String], depth: usize, segments: &[&str]) -> Option<Vec<String>> {
    let (base, rest) = match segments.first() {
        Some(&"crate") => (&caller[..depth.min(caller.len())], &segments[1..]),
        Some(&"self") => (caller, &segments[1..]),
        _ => {
            let ups = segments.iter().take_while(|s| **s == "super").count();
            let keep = caller.len().checked_sub(ups).filter(|k| *k >= depth)?;
            (&caller[..keep], &segments[ups..])
        }
    };
    let mut path = base.to_vec();
    path.extend(rest.iter().map(ToString::to_string));
    Some(path)
}

/// True iff `module` ends with `segments` (and `segments` is not empty).
fn ends_with_path(module: &[String], segments: &[&str]) -> bool {
    !segments.is_empty()
        && module.len() >= segments.len()
        && module[module.len() - segments.len()..]
            .iter()
            .zip(segments)
            .all(|(m, s)| m == s)
}

/// Whether a Ruby method belongs to an anonymous example group.
fn group_method(qualified: &str) -> bool {
    ruby_owner(qualified)
        .is_some_and(|(owner, _)| crate::extract::ruby_instance_blocks::is_group(owner))
}

fn ruby_owner(qualified: &str) -> Option<(&str, char)> {
    let separator = qualified.rfind(['#', '.'])?;
    Some((
        &qualified[..separator],
        qualified[separator..].chars().next()?,
    ))
}

/// True iff `receiver` is a real receiver expression (not absent and not one
/// of the self-pseudo-receivers). `self`/`Self`/`this`/`crate`/`super` resolve
/// against the enclosing type/module, so they keep the normal tier.
fn has_real_receiver(receiver: Option<&str>) -> bool {
    match receiver {
        None => false,
        Some(r) => {
            let r = r.trim();
            !r.is_empty()
                && !matches!(
                    r,
                    "self" | "Self" | "this" | "crate" | "super" | "Self::" | "self."
                )
        }
    }
}

/// True iff `receiver` is a plain identifier (`w`, `idx`, `Walker`) or a
/// `::`-separated path (`crate::store`). A chained expression
/// (`words.iter().filter(..)`) names a value produced elsewhere, so the
/// sole-local-method relaxation in `decide` must not treat it as that file's
/// method call.
fn is_value_receiver(receiver: &str) -> bool {
    let r = receiver.trim();
    !r.is_empty() && r.split("::").all(is_plain_ident)
}

fn is_plain_ident(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Resolve the given in-memory pending calls, writing edges / unresolved
/// rows into the store. Used by `build::build_graph` after extraction.
pub fn resolve_calls(
    store: &GraphStore,
    pending: &[FileCalls],
) -> Result<ResolveStats, StoreError> {
    resolve_calls_in(store, &ResolveIndex::build(store)?, pending)
}

/// [`resolve_calls`] against an index the caller built ([`ResolveIndex::build`])
/// over the symbols and imports `pending` is decided against: one update
/// builds it once for its three passes.
pub fn resolve_calls_in(
    store: &GraphStore,
    idx: &ResolveIndex,
    pending: &[FileCalls],
) -> Result<ResolveStats, StoreError> {
    let mut stats = ResolveStats::default();
    for fc in pending {
        for call in &fc.calls {
            let Some(src_id) = call.enclosing_symbol_id else {
                // Top-level call site: no source symbol to hang an edge on.
                if idx.records_once(fc.file_id, &call.callee_name) {
                    store.insert_unresolved_name(fc.file_id, &call.callee_name)?;
                    stats.unresolved += 1;
                    continue;
                }
                store.insert_unresolved_at(
                    fc.file_id,
                    &call.callee_name,
                    None,
                    (call.site_line, call.site_byte),
                    call.receiver.as_deref(),
                    "calls",
                )?;
                stats.unresolved += 1;
                continue;
            };
            match idx.decide_from(
                fc.file_id,
                Some(src_id),
                &call.callee_name,
                call.receiver.as_deref(),
                Some(call.site_line),
            ) {
                Decision::Exact(dst) => {
                    store.insert_edge(&EdgeRow {
                        src_id,
                        dst_id: dst,
                        kind: EdgeKind::Calls,
                        tier: Tier::Exact,
                        site_line: call.site_line,
                        site_byte: call.site_byte,
                        receiver: call.receiver.clone(),
                        callee: Some(call.callee_name.clone()),
                    })?;
                    stats.exact += 1;
                }
                Decision::Probable(dst) => {
                    store.insert_edge(&EdgeRow {
                        src_id,
                        dst_id: dst,
                        kind: EdgeKind::Calls,
                        tier: Tier::Probable,
                        site_line: call.site_line,
                        site_byte: call.site_byte,
                        receiver: call.receiver.clone(),
                        callee: Some(call.callee_name.clone()),
                    })?;
                    stats.probable += 1;
                }
                Decision::Unresolved if idx.records_once(fc.file_id, &call.callee_name) => {
                    // Counted on the caller: `uses … callees` still reports
                    // it as a site its answer may miss.
                    store.insert_unresolved_name(fc.file_id, &call.callee_name)?;
                    store.add_unnamed_calls(src_id, 1)?;
                    stats.unresolved += 1;
                }
                Decision::Unresolved => {
                    store.insert_unresolved_at(
                        fc.file_id,
                        &call.callee_name,
                        Some(src_id),
                        (call.site_line, call.site_byte),
                        call.receiver.as_deref(),
                        "calls",
                    )?;
                    stats.unresolved += 1;
                }
            }
        }
    }
    Ok(stats)
}

/// Resolve the given in-memory pending references (symbols passed as
/// arguments to calls), writing `References` edges / unresolved rows into
/// the store. Used by `build::build_graph` after extraction. Mirrors
/// `resolve_calls` but inserts `EdgeKind::References` edges and always
/// uses `Tier::Probable` (we don't know if the callee actually invokes
/// the arg). A reference whose name no symbol carries is a plain value
/// (`g(x)`), not a callback, and is dropped; only a named function the
/// resolver could not pick goes to `unresolved_calls`, where the epistemic
/// envelope counts it.
pub fn resolve_references(
    store: &GraphStore,
    pending: &[FileReferences],
) -> Result<ResolveStats, StoreError> {
    resolve_references_in(store, &ResolveIndex::build(store)?, pending)
}

/// [`resolve_references`] against an index the caller built, as
/// [`resolve_calls_in`].
pub fn resolve_references_in(
    store: &GraphStore,
    idx: &ResolveIndex,
    pending: &[FileReferences],
) -> Result<ResolveStats, StoreError> {
    let mut stats = ResolveStats::default();
    for fr in pending {
        for r#ref in &fr.references {
            // A known Ruby method-symbol reference must survive even before its
            // definition is indexed; resolve_all can attach a later reopened file.
            if idx
                .ruby_reference_kind(fr.file_id, r#ref.arg_of.as_deref())
                .is_none()
                && !idx.names_a_symbol(fr.file_id, &r#ref.name, Some(r#ref.site_line))
            {
                continue;
            }
            let Some(src_id) = r#ref.enclosing_symbol_id else {
                // Top-level reference site: no source symbol to hang an edge on.
                store.insert_unresolved_call(
                    fr.file_id,
                    &r#ref.name,
                    None,
                    r#ref.site_line,
                    r#ref.arg_of.as_deref(),
                    "references",
                )?;
                stats.unresolved += 1;
                continue;
            };
            match idx.decide_reference(
                fr.file_id,
                Some(src_id),
                &r#ref.name,
                r#ref.arg_of.as_deref(),
                r#ref.site_line,
            ) {
                Decision::Exact(dst) | Decision::Probable(dst) => {
                    store.insert_edge(&EdgeRow {
                        src_id,
                        dst_id: dst,
                        kind: EdgeKind::References,
                        tier: Tier::Probable,
                        site_line: r#ref.site_line,
                        site_byte: None,
                        receiver: r#ref.arg_of.clone(),
                        callee: Some(r#ref.name.clone()),
                    })?;
                    stats.probable += 1;
                }
                Decision::Unresolved => {
                    store.insert_unresolved_call(
                        fr.file_id,
                        &r#ref.name,
                        Some(src_id),
                        r#ref.site_line,
                        r#ref.arg_of.as_deref(),
                        "references",
                    )?;
                    stats.unresolved += 1;
                }
            }
        }
    }
    Ok(stats)
}

/// What an incremental batch changed that a stored decision can read, so
/// that [`resolve_affected`] and [`reconsider_resolved_calls`] re-decide only
/// the rows and edges whose answer can differ. A decision on a row (file,
/// name, receiver, caller) reads:
///
/// - the candidates of its name (`by_name`, their qualified names, kinds and
///   files) — `names` holds every symbol name a batch file defined before
///   **or** after the change: a definition that disappears can make an
///   ambiguous name unique, one that appears can make a unique one ambiguous;
/// - its own file's imports, scopes and caller symbols, and an aliased
///   import's source name, which differs from the name the call wrote —
///   `files` holds the batch's files and the files importing one of them;
/// - for a Ruby constant receiver, the class/module constants its segments
///   name, and the owner's methods the Ruby rules read (`Foo.new` reads
///   `Foo.new` and `Foo#initialize`, `perform_later` reads `#perform`) —
///   `constants` holds the last segment of the batch's classes and modules.
///   A method's owner is the class or module whose body declares it in the
///   same file, and the receiver that resolves to that owner ends with that
///   segment, so a changed `#initialize` or `#perform` retries the receiver
///   rows through its class. A `def Foo.bar` outside `Foo`'s body has no
///   owner in its qualified name, so `ruby::Index` never reads it.
///
/// `replayed` holds the names of the rows the update itself moved back to
/// `unresolved_calls` (a demoted incoming edge, a reconsidered one): under
/// an alias the name the call wrote is not the target's. `rows_moved`
/// holds the files of those rows, and of every import row the update
/// pointed elsewhere outside its batch: the files whose rows a pass below
/// changed although the batch did not touch them, which pixel-mvp's Rust
/// rows are written again for (`mvp_adapter::merge_again`).
///
/// Over-inclusion only costs time (an unchanged input gives the same
/// decision); omission leaves a stale row, which
/// `an_incremental_update_should_store_what_a_full_build_stores` rules out.
#[derive(Debug, Default)]
pub struct Affected {
    pub names: HashSet<String>,
    pub files: HashSet<i64>,
    pub constants: HashSet<String>,
    pub replayed: HashSet<String>,
    pub rows_moved: HashSet<i64>,
    /// The batch changed a Ruby ancestor declaration, or a class or module
    /// a stored declaration names: every Ruby call to `self` (bare or
    /// written) or to a constant receiver, and every Ruby method-symbol
    /// reference, may now resolve through a different chain, so all of them
    /// are replayed.
    pub ruby_ancestors: bool,
}

impl Affected {
    /// Record the definitions a batch changed. `before` and `after` list the
    /// batch files' definitions as a decision reads them — path, name,
    /// qualified name, kind, trait impl — and only those present a different
    /// number of times on each side count: a file rewritten with the same
    /// definitions changes no candidate set, so no decision outside it. Its
    /// new symbol ids and lines are the demotion's concern (`write_rows`
    /// moves every incoming edge back and records it in `replayed`).
    pub fn record_changed_definitions(&mut self, before: &[Definition], after: &[Definition]) {
        let mut count: HashMap<&Definition, i64> = HashMap::default();
        for definition in before {
            *count.entry(definition).or_default() -= 1;
        }
        for definition in after {
            *count.entry(definition).or_default() += 1;
        }
        for (definition, n) in count {
            if n != 0 {
                self.record_definition(definition);
            }
        }
    }

    /// Record the Ruby ancestor declarations a batch changed: `before` and
    /// `after` list the batch files' stored and extracted `ruby_mixins`, each
    /// with its file path and its position in that file's source order: a
    /// constant resolves in the lexical scope of its file, so a declaration
    /// moved to another file counts as changed, and the chain follows
    /// declaration order, so `include A, B` becoming `include B, A` on one
    /// line does too. A different multiset, or a changed class or module whose name a
    /// stored declaration's constant ends with (a new `Admin::Trackable`
    /// shadows `Trackable`), sets [`Self::ruby_ancestors`]. Call it after
    /// [`Self::record_changed_definitions`], once the batch is stored.
    pub fn record_changed_mixins(
        &mut self,
        store: &GraphStore,
        before: &[(String, usize, crate::extract::RawMixin)],
        after: &[(String, usize, crate::extract::RawMixin)],
    ) -> Result<(), StoreError> {
        let mut count: HashMap<&(String, usize, crate::extract::RawMixin), i64> =
            HashMap::default();
        for mixin in before {
            *count.entry(mixin).or_default() -= 1;
        }
        for mixin in after {
            *count.entry(mixin).or_default() += 1;
        }
        if count.values().any(|n| *n != 0) {
            self.ruby_ancestors = true;
            return Ok(());
        }
        if self.constants.is_empty() {
            return Ok(());
        }
        let mut stmt = store
            .conn()
            .prepare("SELECT target FROM ruby_mixins WHERE target IS NOT NULL")?;
        let targets = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for target in targets {
            if self.reads_receiver(&target?) {
                self.ruby_ancestors = true;
                break;
            }
        }
        Ok(())
    }

    /// A changed definition: its name, and the constant a Ruby receiver
    /// reaches it through. A class or module counts by its last segment
    /// (`class A::C::B` is named as written, while the receiver it shadows,
    /// `B.run` inside `A::C`, only spells `B`); a method by its owner's
    /// (`Widget#initialize` is what `Widget.new` reads).
    fn record_definition(&mut self, definition: &Definition) {
        let Definition {
            name,
            qualified,
            kind,
            ..
        } = definition;
        self.names.insert(name.clone());
        let constant = if matches!(kind.as_str(), "class" | "module") {
            Some(name.as_str())
        } else {
            ruby_owner(qualified).map(|(owner, _)| owner)
        };
        if let Some(constant) = constant {
            let segment = constant.rsplit("::").next().unwrap_or(constant);
            self.constants.insert(segment.to_string());
        }
    }

    /// The call names whose decision can read a changed name: the batch's
    /// definitions and the rows the update moved back.
    fn call_names(&self) -> HashSet<&str> {
        self.names
            .iter()
            .chain(&self.replayed)
            .map(String::as_str)
            .collect()
    }

    /// True iff a call on `receiver` can resolve differently: one of its
    /// constant segments is a changed class or module (`Gamma::Delta`,
    /// `Widget.new`), compared whole, never as a prefix.
    fn reads_receiver(&self, receiver: &str) -> bool {
        receiver
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|segment| self.constants.contains(segment))
    }
}

/// One definition as [`Affected::record_changed_definitions`] compares it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Definition {
    pub path: String,
    pub name: String,
    pub qualified: String,
    pub kind: String,
    pub trait_impl: bool,
}

struct RetryRow {
    site_byte: Option<u32>,
    id: i64,
    file_id: i64,
    name: String,
    enclosing: i64,
    site_line: u32,
    receiver: Option<String>,
    kind: String,
}

const RETRY_COLUMNS: &str =
    "SELECT u.id, u.file_id, u.name, u.enclosing_symbol_id, u.site_line, u.receiver, u.kind, u.site_byte
       FROM unresolved_calls u
       JOIN symbols s ON s.id = u.enclosing_symbol_id
      WHERE u.enclosing_symbol_id IS NOT NULL";

fn retry_rows(
    store: &GraphStore,
    filter: &str,
    param: Option<&dyn rusqlite::ToSql>,
) -> Result<Vec<RetryRow>, StoreError> {
    let mut stmt = store
        .conn()
        .prepare_cached(&format!("{RETRY_COLUMNS}{filter}"))?;
    let map = |r: &rusqlite::Row<'_>| {
        Ok(RetryRow {
            id: r.get(0)?,
            file_id: r.get(1)?,
            name: r.get(2)?,
            enclosing: r.get(3)?,
            site_line: r.get(4)?,
            site_byte: r.get(7)?,
            receiver: r.get(5)?,
            kind: r
                .get::<_, Option<String>>(6)?
                .unwrap_or_else(|| "calls".to_string()),
        })
    };
    let rows = match param {
        Some(p) => stmt.query_map([p], map)?.collect::<Result<_, _>>()?,
        None => stmt.query_map([], map)?.collect::<Result<_, _>>()?,
    };
    Ok(rows)
}

/// Re-attempt resolution of every stored `unresolved_calls` row against the
/// current index. Rows that resolve become edges and are deleted; the rest
/// stay (keeping the epistemic envelope honest). The stored `receiver` is
/// replayed so the receiver downgrade stays consistent across
/// re-resolutions. An incremental update calls [`resolve_affected`], which
/// retries only the rows its batch can have changed; this full retry is
/// the reference that one is held equal to.
pub fn resolve_all(store: &mut GraphStore) -> Result<ResolveStats, StoreError> {
    let rows = retry_rows(store, "", None)?;
    let idx = ResolveIndex::build(store)?;
    retry(store, &idx, rows)
}

/// [`resolve_all`] restricted to the rows whose decision reads something
/// `affected` changed (see [`Affected`]): rows named by a changed name, rows
/// of an affected file, and receiver rows naming a changed constant. Each
/// selection goes through an index except the receiver scan, which runs only
/// when the batch changed a class or a module.
pub fn resolve_affected(
    store: &mut GraphStore,
    affected: &Affected,
) -> Result<ResolveStats, StoreError> {
    let idx = ResolveIndex::build(store)?;
    resolve_affected_in(store, &idx, affected)
}

/// [`resolve_affected`] against an index the caller built, as
/// [`resolve_calls_in`]. Retrying writes edges and deletes rows, never a
/// symbol or an import, so the index the update's first pass read still
/// holds.
pub fn resolve_affected_in(
    store: &mut GraphStore,
    idx: &ResolveIndex,
    affected: &Affected,
) -> Result<ResolveStats, StoreError> {
    let mut rows: HashMap<i64, RetryRow> = HashMap::default();
    for name in affected.call_names() {
        for row in retry_rows(store, " AND u.name = ?1", Some(&name))? {
            rows.insert(row.id, row);
        }
    }
    for file in &affected.files {
        for row in retry_rows(store, " AND u.file_id = ?1", Some(file))? {
            rows.insert(row.id, row);
        }
    }
    if !affected.constants.is_empty() {
        for row in retry_rows(store, " AND u.receiver IS NOT NULL", None)? {
            if row
                .receiver
                .as_deref()
                .is_some_and(|r| affected.reads_receiver(r))
            {
                rows.insert(row.id, row);
            }
        }
    }
    if affected.ruby_ancestors {
        for row in retry_rows(store, RUBY_SELF_ROWS, None)? {
            rows.insert(row.id, row);
        }
    }
    let mut rows: Vec<RetryRow> = rows.into_values().collect();
    rows.sort_by_key(|row| row.id);
    retry(store, idx, rows)
}

/// Moves the `calls` rows named by one of `names` that the batch left
/// defined nowhere from `unresolved_calls` to `unresolved_names`, once per
/// file and name, where [`ResolveIndex::records_once`] holds: what a full
/// build records for such a call ([`resolve_calls_in`]). A row without an
/// enclosing symbol moves too, though no retry reads it. pixel-mvp's Rust
/// rows are left to the adapter, which drops them itself.
pub fn shelve_unnamed_calls<'a>(
    store: &GraphStore,
    idx: &ResolveIndex,
    names: impl IntoIterator<Item = &'a String>,
) -> Result<(), StoreError> {
    for name in names {
        if idx.carried.contains(name.as_str()) {
            continue;
        }
        let rows: Vec<(i64, i64, Option<i64>)> = {
            let mut stmt = store.conn().prepare_cached(
                "SELECT id, file_id, enclosing_symbol_id FROM unresolved_calls
                  WHERE name = ?1 AND kind = 'calls'",
            )?;
            let rows = stmt.query_map(params![name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        for (id, file_id, enclosing) in rows {
            if idx.walled_file(file_id) || !idx.records_once(file_id, name) {
                continue;
            }
            store.insert_unresolved_name(file_id, name)?;
            if let Some(symbol) = enclosing {
                store.add_unnamed_calls(symbol, 1)?;
            }
            store
                .conn()
                .exec_cached("DELETE FROM unresolved_calls WHERE id = ?1", params![id])?;
        }
    }
    Ok(())
}

/// The `unresolved_calls` rows a Ruby ancestor chain decides: calls on
/// `self`, bare or written, calls on a constant receiver (`Foo.bar` and
/// `Foo.new.bar` fall back to `Foo`'s ancestors), and method-symbol
/// references, in Ruby files.
const RUBY_SELF_ROWS: &str = " AND u.file_id IN (SELECT id FROM files WHERE lang = 'ruby')
       AND (u.kind = 'references' OR u.receiver IS NULL OR TRIM(u.receiver) = 'self'
            OR substr(TRIM(u.receiver), 1, 1) BETWEEN 'A' AND 'Z'
            OR TRIM(u.receiver) LIKE '::%')";

fn retry(
    store: &mut GraphStore,
    idx: &ResolveIndex,
    rows: Vec<RetryRow>,
) -> Result<ResolveStats, StoreError> {
    let mut stats = ResolveStats::default();
    for row in &rows {
        // pixel-mvp's row: this resolver does not decide it again.
        if idx.walled_file(row.file_id) {
            stats.unresolved += 1;
            continue;
        }
        let decision = if row.kind == "references" {
            idx.decide_reference(
                row.file_id,
                Some(row.enclosing),
                &row.name,
                row.receiver.as_deref(),
                row.site_line,
            )
        } else {
            idx.decide_from(
                row.file_id,
                Some(row.enclosing),
                &row.name,
                row.receiver.as_deref(),
                Some(row.site_line),
            )
        };
        let (dst, tier) = match decision {
            Decision::Exact(d) => (d, Tier::Exact),
            Decision::Probable(d) => (d, Tier::Probable),
            Decision::Unresolved => {
                stats.unresolved += 1;
                continue;
            }
        };
        let edge_kind = if row.kind == "references" {
            EdgeKind::References
        } else {
            EdgeKind::Calls
        };
        // References are always Probable — we don't know if the callee
        // actually invokes the passed arg.
        let tier = if edge_kind == EdgeKind::References {
            Tier::Probable
        } else {
            tier
        };
        store.insert_edge(&EdgeRow {
            src_id: row.enclosing,
            dst_id: dst,
            kind: edge_kind,
            tier,
            site_line: row.site_line,
            site_byte: row.site_byte,
            receiver: row.receiver.clone(),
            callee: Some(row.name.clone()),
        })?;
        store.conn().exec_cached(
            "DELETE FROM unresolved_calls WHERE id = ?1",
            params![row.id],
        )?;
        match tier {
            Tier::Exact => stats.exact += 1,
            Tier::Probable => stats.probable += 1,
        }
    }
    Ok(stats)
}

/// Reconsider resolved calls whose target names a changed definition
/// carries ([`Affected::record_changed_definitions`]). Adding a same-name definition can make a previously unique target
/// ambiguous. A Ruby receiver call is also replayed when it reads what the
/// batch changed ([`Affected`]): a new constant can shadow its owner, and a
/// new `Foo.new` can take its dispatch, without redefining the callee's
/// name. Both `Calls` and `References` edges are reconsidered — a
/// reference to a previously-unique `handler` is just as stale when a second
/// definition appears. The names of the rows it moves back are recorded in
/// `affected.replayed` for [`resolve_affected`].
pub fn reconsider_resolved_calls(
    store: &mut GraphStore,
    affected: &mut Affected,
) -> Result<(), StoreError> {
    struct ResolvedCall {
        site_byte: Option<u32>,
        file_id: i64,
        name: String,
        enclosing: i64,
        site_line: u32,
        receiver: Option<String>,
        kind: String,
    }
    let mut calls = Vec::new();
    let mut replay: Vec<i64> = Vec::new();
    // An edge whose target's name changed is the loop below's; a Ruby
    // receiver edge also reads its owner's constant, which no name carries,
    // and a TS/JS typed receiver (`.UserService`) the class it names.
    if !affected.constants.is_empty() {
        let mut stmt = store.conn().prepare(&format!(
            "SELECT e.id, src.file_id, COALESCE(e.callee, dst.name), e.src_id,
                    e.site_line, e.receiver, e.kind, e.site_byte
               FROM edges e JOIN symbols src ON src.id=e.src_id
               JOIN symbols dst ON dst.id=e.dst_id JOIN files f ON f.id=src.file_id
              WHERE (f.lang='ruby'
                     OR (f.lang IN {SCRIPT_LANGS_SQL} AND e.receiver LIKE '.%'))
                AND e.kind='calls' AND e.receiver IS NOT NULL"
        ))?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                ResolvedCall {
                    file_id: row.get(1)?,
                    name: row.get(2)?,
                    enclosing: row.get(3)?,
                    site_line: row.get(4)?,
                    site_byte: row.get(7)?,
                    receiver: row.get(5)?,
                    kind: row.get(6)?,
                },
            ))
        })?;
        for row in rows {
            let (id, call) = row?;
            let receiver = call.receiver.as_deref().unwrap_or_default();
            if affected.reads_receiver(receiver) {
                replay.push(id);
                calls.push(call);
            }
        }
    }
    // A changed ancestor chain can move every Ruby call to `self` and every
    // method-symbol reference, whatever their names.
    if affected.ruby_ancestors {
        let mut stmt = store.conn().prepare(
            "SELECT e.id, src.file_id, COALESCE(e.callee, dst.name), e.src_id,
                    e.site_line, e.receiver, e.kind, e.site_byte
               FROM edges e JOIN symbols src ON src.id=e.src_id
               JOIN symbols dst ON dst.id=e.dst_id JOIN files f ON f.id=src.file_id
              WHERE f.lang='ruby'
                AND (e.kind='references'
                     OR (e.kind='calls' AND (e.receiver IS NULL OR TRIM(e.receiver)='self'
                         OR substr(TRIM(e.receiver), 1, 1) BETWEEN 'A' AND 'Z'
                         OR TRIM(e.receiver) LIKE '::%')))",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                ResolvedCall {
                    file_id: row.get(1)?,
                    name: row.get(2)?,
                    enclosing: row.get(3)?,
                    site_line: row.get(4)?,
                    site_byte: row.get(7)?,
                    receiver: row.get(5)?,
                    kind: row.get(6)?,
                },
            ))
        })?;
        let known: HashSet<i64> = replay.iter().copied().collect();
        for row in rows {
            let (id, call) = row?;
            if !known.contains(&id) {
                replay.push(id);
                calls.push(call);
            }
        }
    }
    for id in replay {
        store
            .conn()
            .exec_cached("DELETE FROM edges WHERE id = ?1", params![id])?;
    }
    for name in &affected.names {
        let found: Vec<ResolvedCall> = {
            let mut stmt = store.conn().prepare(
                "SELECT src.file_id, COALESCE(e.callee, dst.name), e.src_id, e.site_line, e.receiver, e.kind, e.site_byte
                   FROM edges e
                   JOIN symbols src ON src.id = e.src_id
                   JOIN symbols dst ON dst.id = e.dst_id
                  WHERE e.kind IN ('calls', 'references') AND dst.name = ?1",
            )?;
            let rows = stmt.query_map(params![name], |row| {
                Ok(ResolvedCall {
                    file_id: row.get(0)?,
                    name: row.get(1)?,
                    enclosing: row.get(2)?,
                    site_line: row.get(3)?,
                    site_byte: row.get(6)?,
                    receiver: row.get(4)?,
                    kind: row.get(5)?,
                })
            })?;
            rows.collect::<Result<_, _>>()?
        };
        calls.extend(found);
        store.conn().exec_cached(
            "DELETE FROM edges
              WHERE kind IN ('calls', 'references')
                AND dst_id IN (SELECT id FROM symbols WHERE name = ?1)",
            params![name],
        )?;
    }
    for call in calls {
        affected.replayed.insert(call.name.clone());
        affected.rows_moved.insert(call.file_id);
        store.insert_unresolved_at(
            call.file_id,
            &call.name,
            Some(call.enclosing),
            (call.site_line, call.site_byte),
            call.receiver.as_deref(),
            &call.kind,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::ImportBinding;
    use crate::store::GraphStore;

    #[test]
    fn ruby_callback_references_should_resolve_only_the_declaring_owners_instance_method() {
        for (owner, target, rival, expected) in [
            ("Record", "Record#check", "Other#check", true),
            ("Record", "Other#check", "Third#check", false),
            ("Record", "Record.check", "Other#check", false),
            ("Rules", "Rules#check", "Other#check", true),
            ("Record", "Record#check", "Record#check", false),
        ] {
            let mut store = GraphStore::open_in_memory().unwrap();
            let local = store.replace_file("record.rb", "local", "ruby").unwrap();
            let remote = store.replace_file("other.rb", "remote", "ruby").unwrap();
            let caller = store
                .insert_symbol(local, "owner", owner, owner, SymbolKind::Class, 1, 10, "")
                .unwrap();
            let target_id = store
                .insert_symbol(
                    local,
                    "target",
                    "check",
                    target,
                    SymbolKind::Method,
                    5,
                    6,
                    "",
                )
                .unwrap();
            let rival_id = store
                .insert_symbol(
                    remote,
                    "rival",
                    "check",
                    rival,
                    SymbolKind::Method,
                    1,
                    2,
                    "",
                )
                .unwrap();
            let pending = [FileReferences {
                file_id: local,
                references: vec![PendingReference {
                    name: "check".into(),
                    enclosing_symbol_id: Some(caller),
                    site_line: 2,
                    arg_of: Some("validate".into()),
                }],
            }];
            let stats = resolve_references(&store, &pending).unwrap();
            let idx = ResolveIndex::build(&store).unwrap();
            assert_eq!(
                idx.decide_reference(local, None, "check", Some("validate"), 2),
                Decision::Unresolved
            );
            assert_eq!(
                idx.decide_reference(local, Some(target_id), "check", Some("validate"), 2),
                Decision::Unresolved,
                "callbacks require a declaring class/module, not a method caller"
            );
            assert_eq!(
                stats.probable,
                u64::from(expected),
                "{owner} -> {target}, rival {rival}"
            );
            assert_eq!(stats.unresolved, u64::from(!expected));
            assert_eq!(store.edges_to(rival_id, None).unwrap().len(), 0);
            let edges = store.edges_to(target_id, None).unwrap();
            assert_eq!(edges.len(), usize::from(expected));
            if expected {
                assert_eq!(
                    (edges[0].src_id, edges[0].kind, edges[0].tier),
                    (caller, EdgeKind::References, Tier::Probable)
                );
            }
        }
    }

    #[test]
    fn kind_priority_prefers_functions_then_methods_classes_structs() {
        let order = [
            SymbolKind::Function,
            SymbolKind::Method,
            SymbolKind::Class,
            SymbolKind::Struct,
            SymbolKind::Enum,
        ]
        .map(kind_priority);
        assert_eq!(order, [0, 1, 2, 3, 9]);
    }

    #[test]
    fn resolve_calls_counts_every_decision() {
        let (store, local_file, local_f, _, _) = fixture();
        let call = |name: &str, src: Option<i64>, receiver: Option<&str>| PendingCall {
            site_byte: None,
            callee_name: name.into(),
            enclosing_symbol_id: src,
            site_line: 1,
            receiver: receiver.map(str::to_string),
        };
        let pending = [FileCalls {
            file_id: local_file,
            calls: vec![
                call("f", Some(local_f), None),
                call("f", Some(local_f), None),
                call("g", Some(local_f), None),
                call("nosuch", Some(local_f), None),
                call("f", None, None),
            ],
        }];
        let stats = resolve_calls(&store, &pending).unwrap();
        assert_eq!(
            (stats.exact, stats.probable, stats.unresolved),
            (2, 1, 2),
            "{stats:?}"
        );
    }

    #[test]
    fn resolve_references_counts_top_level_sites_as_unresolved() {
        let (store, local_file, _, _, _) = fixture();
        let r = |line| PendingReference {
            name: "g".into(),
            enclosing_symbol_id: None,
            site_line: line,
            arg_of: Some("register".into()),
        };
        let pending = [FileReferences {
            file_id: local_file,
            references: vec![r(1), r(2)],
        }];
        let stats = resolve_references(&store, &pending).unwrap();
        assert_eq!((stats.probable, stats.unresolved), (0, 2), "{stats:?}");
    }

    /// Two Rust files that both define `f`: the caller's own `src/local.rs`
    /// and the `src/remote.rs` a qualified `other_crate::f()` names. `g` is
    /// defined in `src/remote.rs` only.
    fn fixture() -> (GraphStore, i64, i64, i64, i64) {
        let mut store = GraphStore::open_in_memory().unwrap();
        let local_file = store
            .replace_file("src/local.rs", "oid-local", "rust")
            .unwrap();
        let remote_file = store
            .replace_file("src/remote.rs", "oid-remote", "rust")
            .unwrap();
        let local_f = insert(&store, local_file, "src/local.rs", "f");
        let remote_f = insert(&store, remote_file, "src/remote.rs", "f");
        let remote_g = insert(&store, remote_file, "src/remote.rs", "g");
        (store, local_file, local_f, remote_f, remote_g)
    }

    fn insert(store: &GraphStore, file_id: i64, path: &str, name: &str) -> i64 {
        store
            .insert_symbol(
                file_id,
                &format!("{path}#{name}#function"),
                name,
                name,
                SymbolKind::Function,
                1,
                3,
                "",
            )
            .unwrap()
    }

    #[test]
    fn rust_module_path_reads_the_crate_and_the_files_under_src() {
        let cases = [
            ("crates/pixel-rank/src/signals.rs", "pixel_rank::signals"),
            ("crates/pixel-rank/src/lib.rs", "pixel_rank"),
            ("crates/pixel/src/main.rs", "pixel"),
            ("crates/a/src/store/mod.rs", "a::store"),
            ("crates/a/src/store/rows.rs", "a::store::rows"),
            ("src/lib.rs", ""),
            ("src/gitsync.rs", "gitsync"),
            ("tools/gen.rs", "tools::gen"),
            ("crates/a/src/lib/util.rs", "a::lib::util"),
        ];
        for (path, want) in cases {
            assert_eq!(rust_module_path(path).join("::"), want, "{path}");
        }
    }

    #[test]
    fn ends_with_path_compares_the_trailing_segments() {
        let module: Vec<String> = ["pixel_index", "gitsync"].map(String::from).to_vec();
        assert!(ends_with_path(&module, &["gitsync"]));
        assert!(ends_with_path(&module, &["pixel_index", "gitsync"]));
        assert!(!ends_with_path(&module, &["pixel_rank", "gitsync"]));
        assert!(!ends_with_path(&module, &["pixel_index"]));
        assert!(!ends_with_path(&module, &["x", "pixel_index", "gitsync"]));
        assert!(
            !ends_with_path(&module, &[]),
            "an empty path names no module"
        );
    }

    /// `Run` across Go packages: a call through a package name picks the
    /// function of the directory an import of the caller ends with, the
    /// longest when two end it, and nothing when the package is not
    /// imported, holds two functions of the name, or the caller is not Go.
    /// A method and a `_test.go` function beside the pick never compete.
    #[test]
    fn go_package_match_picks_the_function_of_the_imported_directory() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let mut go = |path: &str| store.replace_file(path, path, "go").unwrap();
        let main = go("cmd/app/main.go");
        let elsewhere = go("cmd/tool/main.go");
        let exact = go("cmd/exact/main.go");
        let daemon = go("internal/daemon/cli.go");
        let daemon_type = go("internal/daemon/daemon.go");
        let daemon_test = go("internal/daemon/cli_test.go");
        let top = go("daemon/top.go");
        let start = go("internal/start/start.go");
        let worker = go("internal/worker/worker.go");
        let twin_a = go("internal/twin/a.go");
        let twin_b = go("internal/twin/b.go");
        let ts = store
            .replace_file("web/main.ts", "web/main.ts", "typescript")
            .unwrap();
        let daemon_run = insert(&store, daemon, "internal/daemon/cli.go", "Run");
        let top_run = insert(&store, top, "daemon/top.go", "Run");
        let start_run = insert(&store, start, "internal/start/start.go", "Run");
        insert(&store, daemon_test, "internal/daemon/cli_test.go", "Run");
        insert(&store, worker, "internal/worker/worker.go", "Run");
        insert(&store, twin_a, "internal/twin/a.go", "Run");
        insert(&store, twin_b, "internal/twin/b.go", "Run");
        insert(&store, exact, "cmd/exact/main.go", "Run");
        store
            .insert_symbol(
                daemon_type,
                "internal/daemon/daemon.go#Daemon.Run#method",
                "Run",
                "Daemon.Run",
                SymbolKind::Method,
                1,
                3,
                "",
            )
            .unwrap();
        for (file, spec) in [
            (main, "example.com/app/internal/daemon"),
            (main, "example.com/app/internal/start"),
            (main, "example.com/app/internal/twin"),
            (main, "fmt"),
            // `internal/daemon` ends this path as text, not as a directory.
            (elsewhere, "example.com/xinternal/daemon"),
            // The path is the directory itself.
            (exact, "internal/start"),
            (exact, "example.com/app/internal/daemon"),
            (ts, "example.com/app/internal/daemon"),
        ] {
            store.insert_import(file, spec, None, &[]).unwrap();
        }
        let idx = ResolveIndex::build(&store).unwrap();
        let cases = [
            (main, "daemon", Some(daemon_run)),
            (main, " daemon ", Some(daemon_run)),
            (main, "start", Some(start_run)),
            (main, "twin", None),
            (main, "worker", None),
            (main, "fmt", None),
            (main, "app.daemon", None),
            (elsewhere, "daemon", Some(top_run)),
            (elsewhere, "start", None),
            (exact, "start", Some(start_run)),
            (ts, "daemon", None),
        ];
        for (caller, receiver, want) in cases {
            assert_eq!(
                idx.go_package_match(caller, receiver, "Run"),
                want,
                "{receiver} from file {caller}"
            );
        }
        assert_eq!(
            idx.go_package_match(main, "daemon", "Stop"),
            None,
            "no function of that name"
        );
        // Two packages define `Run`, so the name tiers refuse: the receiver
        // decides, at Probable. A caller defining its own `Run` is not the
        // callee of `daemon.Run()`.
        assert_eq!(
            idx.decide_at(main, "Run", Some("daemon"), 9),
            Decision::Probable(daemon_run)
        );
        assert_eq!(
            idx.decide_at(exact, "Run", Some("daemon"), 9),
            Decision::Probable(daemon_run)
        );
        assert_eq!(
            idx.decide_at(main, "Run", Some("worker"), 9),
            Decision::Unresolved
        );
    }

    /// A function handed over through its package name (`run(start.Run)`)
    /// is the one of that package or nothing: the sole `Only` of another
    /// package is not what `start.Only` names, while a bare `Only` argument
    /// keeps the name tiers.
    #[test]
    fn a_go_package_reference_should_name_the_imported_package_or_nothing() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let main = store.replace_file("main.go", "o1", "go").unwrap();
        let start = store
            .replace_file("internal/start/start.go", "o2", "go")
            .unwrap();
        let daemon = store
            .replace_file("internal/daemon/cli.go", "o3", "go")
            .unwrap();
        let start_run = insert(&store, start, "internal/start/start.go", "Run");
        let daemon_run = insert(&store, daemon, "internal/daemon/cli.go", "Run");
        let only = insert(&store, daemon, "internal/daemon/cli.go", "Only");
        for spec in [
            "example.com/app/internal/start",
            "example.com/app/internal/daemon",
        ] {
            store.insert_import(main, spec, None, &[]).unwrap();
        }
        let idx = ResolveIndex::build(&store).unwrap();
        let cases = [
            ("Run", ":go-package start", Decision::Probable(start_run)),
            ("Run", ":go-package daemon", Decision::Probable(daemon_run)),
            ("Run", ":go-package worker", Decision::Unresolved),
            ("Only", ":go-package start", Decision::Unresolved),
            ("Only", ":go-package daemon", Decision::Probable(only)),
            ("Only", "run", Decision::Probable(only)),
            ("Run", "run", Decision::Unresolved),
        ];
        for (name, arg_of, want) in cases {
            assert_eq!(
                idx.decide_reference(main, None, name, Some(arg_of), 9),
                want,
                "{name} as an argument of {arg_of}"
            );
        }
    }

    #[test]
    fn go_explicit_imports_should_exclude_unexported_functions_and_blank_qualifiers() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let main = store.replace_file("main.go", "o1", "go").unwrap();
        let dep = store.replace_file("pkg/lib.go", "o2", "go").unwrap();
        insert(&store, dep, "pkg/lib.go", "hidden");
        store
            .insert_import_row(main, ("pkg", "pkg"), Some(dep), &[], &[], Some("."))
            .unwrap();
        let idx = ResolveIndex::build(&store).unwrap();
        assert_eq!(idx.decide(main, "hidden", None), Decision::Unresolved);
        assert!(!go_import_binds("pkg", Some("_"), "_"));
    }

    #[test]
    fn go_import_names_reads_the_last_element_and_whole_directories() {
        let cases = [
            (
                "example.com/app/internal/daemon",
                "daemon",
                "internal/daemon",
                true,
            ),
            ("example.com/app/internal/daemon", "daemon", "daemon", true),
            ("internal/daemon", "daemon", "internal/daemon", true),
            (
                "example.com/app/internal/daemon",
                "daemon",
                "nal/daemon",
                false,
            ),
            (
                "example.com/app/internal/daemon",
                "internal",
                "internal/daemon",
                false,
            ),
            (
                "example.com/app/internal/daemon",
                "daemon",
                "internal/start",
                false,
            ),
            ("example.com/app/internal/daemon", "daemon", "", false),
            ("daemon", "daemon", "", false),
            ("example.com/app/config/v2", "config", "config/v2", true),
            // A `v2` directory may declare `package v2`: both names stand.
            ("example.com/app/config/v2", "v2", "config/v2", true),
            ("example.com/app/config/v2", "app", "config/v2", false),
            // `v1` is never a major-version suffix: the Kubernetes layout
            // `api/v1` declares `package v1`, and `api` is a different
            // package the path does not import.
            ("example.com/app/api/v1", "v1", "api/v1", true),
            ("example.com/app/api/v1", "api", "api/v1", false),
            ("gopkg.in/yaml.v3", "yaml", "yaml.v3", true),
            ("gopkg.in/yaml.v3", "yaml.v3", "yaml.v3", false),
        ];
        for (import, package, directory, want) in cases {
            assert_eq!(
                go_import_binds(import, None, package) && go_directory_matches(import, directory),
                want,
                "{import} names {package} in {directory:?}"
            );
        }
        assert_eq!(go_directory("internal/daemon/cli.go"), "internal/daemon");
        assert_eq!(go_directory("main.go"), "");
    }

    /// The names each import path shape may bind: a plain path, a
    /// major-version suffix (its parent too), `v0`/`v1`/`v02` that are not
    /// one, a `gopkg.in` `.vN`, a `go-` prefix, and the look-alikes that keep
    /// their last element alone.
    #[test]
    fn go_package_names_should_add_the_parent_of_a_major_version_suffix_only() {
        let cases = [
            ("example.com/app/internal/daemon", ("daemon", None)),
            ("daemon", ("daemon", None)),
            ("github.com/x/foo/v2", ("v2", Some("foo"))),
            ("github.com/x/foo/v10", ("v10", Some("foo"))),
            ("github.com/x/go-foo/v2", ("v2", Some("foo"))),
            ("github.com/x/foo/v1", ("v1", None)),
            ("github.com/x/foo/v0", ("v0", None)),
            ("github.com/x/foo/v02", ("v02", None)),
            ("k8s.io/api/core/v1", ("v1", None)),
            ("gopkg.in/yaml.v3", ("yaml", None)),
            ("gopkg.in/check.v1", ("check", None)),
            ("github.com/mattn/go-sqlite3", ("sqlite3", None)),
            ("github.com/x/kebab-case", ("kebab", None)),
            ("github.com/x/foo_bar", ("foo_bar", None)),
            ("github.com/x/données", ("données", None)),
            ("v2", ("v2", None)),
            ("github.com/x/v", ("v", None)),
            ("github.com/x/v2beta", ("v2beta", None)),
            ("github.com/x/v+2", ("v", None)),
            ("github.com/x/version", ("version", None)),
            ("github.com/x/gopher", ("gopher", None)),
        ];
        for (import, want) in cases {
            assert_eq!(go_package_names(import), want, "{import}");
        }
    }

    /// `is_test_path` in three files, one of them a method: the module path
    /// picks the free function of the file it spells, an anchored one from
    /// the caller's module; a path two files end with, a method-only match, a
    /// chained receiver, an unknown module and an anchor no caller module
    /// places pick nothing.
    #[test]
    fn module_match_picks_the_free_function_of_the_named_module() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let rank = store
            .replace_file("crates/pixel-rank/src/signals.rs", "o1", "rust")
            .unwrap();
        let graph = store
            .replace_file("crates/pixel-graph/src/signals.rs", "o2", "rust")
            .unwrap();
        let concept = store
            .replace_file("crates/pixel-graph/src/concept.rs", "o3", "rust")
            .unwrap();
        let ts = store
            .replace_file("src/signals.ts", "o4", "typescript")
            .unwrap();
        let rank_fn = insert(
            &store,
            rank,
            "crates/pixel-rank/src/signals.rs",
            "is_test_path",
        );
        let graph_fn = insert(
            &store,
            graph,
            "crates/pixel-graph/src/signals.rs",
            "is_test_path",
        );
        insert(&store, ts, "src/signals.ts", "is_test_path");
        store
            .insert_symbol(
                concept,
                "crates/pixel-graph/src/concept.rs#Concept::is_test_path#method",
                "is_test_path",
                "Concept::is_test_path",
                SymbolKind::Method,
                1,
                3,
                "",
            )
            .unwrap();
        let rank_lib = store
            .replace_file("crates/pixel-rank/src/lib.rs", "o5", "rust")
            .unwrap();
        let rank_sub = store
            .replace_file("crates/pixel-rank/src/sub/deep.rs", "o6", "rust")
            .unwrap();
        let idx = ResolveIndex::build(&store).unwrap();
        let cases = [
            (concept, "pixel_rank::signals", Some(rank_fn)),
            (concept, "pixel_graph::signals", Some(graph_fn)),
            (concept, "signals", None),
            (concept, "concept", None),
            (concept, "pixel_graph::concept", None),
            (concept, "pixel_rank::signals()", None),
            (concept, "unknown", None),
            // Anchored paths resolve against the caller's module, exactly.
            (rank_lib, "crate::signals", Some(rank_fn)),
            (graph, "crate::signals", Some(graph_fn)),
            (rank_lib, "self::signals", Some(rank_fn)),
            (rank_sub, "super::super::signals", Some(rank_fn)),
            (rank_sub, "super::signals", None),
            (rank_lib, "crate::pixel_rank::signals", None),
            (rank_lib, "super::signals", None),
            (ts, "crate::signals", None),
            (ts, "pixel_rank::signals", None),
        ];
        for (caller, receiver, want) in cases {
            assert_eq!(
                idx.module_match(caller, receiver, "is_test_path"),
                want,
                "{receiver} from file {caller}"
            );
        }
        assert_eq!(
            idx.receiver_match(concept, "pixel_rank::signals", "is_test_path", false),
            Some(rank_fn),
            "receiver_match falls back to the module path"
        );
        assert_eq!(
            idx.receiver_match(concept, "pixel_rank::signals", "is_test_path", true),
            None,
            "but not for a method call"
        );
        assert_eq!(
            idx.module_match(concept, "pixel_rank::signals", "absent"),
            None
        );
    }

    #[test]
    fn anchored_module_paths_start_from_the_caller() {
        let caller: Vec<String> = ["a", "store", "rows"].map(String::from).to_vec();
        let cases: [(&[&str], Option<&str>); 5] = [
            (&["crate", "x"], Some("a::x")),
            (&["self", "x"], Some("a::store::rows::x")),
            (&["super", "x"], Some("a::store::x")),
            (&["super", "super", "x"], Some("a::x")),
            (&["super", "super", "super", "x"], None),
        ];
        for (segments, want) in cases {
            assert_eq!(
                anchor_module_path(&caller, 1, segments).map(|p| p.join("::")),
                want.map(String::from),
                "{segments:?}"
            );
        }
        assert_eq!(
            anchor_module_path(&["gitsync".to_string()], 0, &["super", "x"]).map(|p| p.join("::")),
            Some("x".to_string()),
            "a crate without a named directory climbs to its root"
        );
    }

    #[test]
    fn rust_crate_depth_counts_the_target_root() {
        let cases = [
            ("crates/pixel-rank/src/signals.rs", Some(1)),
            ("crates/pixel-rank/src/lib.rs", Some(1)),
            ("src/signals.rs", Some(0)),
            ("crates/a/src/bin/foo.rs", Some(3)),
            ("crates/a/src/bin/foo/main.rs", Some(3)),
            ("crates/a/src/bin/foo/util.rs", Some(3)),
            ("src/bin/foo.rs", Some(2)),
            ("crates/a/src/bin.rs", Some(1)),
            ("crates/a/src/store/rows.rs", Some(1)),
            ("crates/a/src/bin", Some(1)),
            ("src/bin", Some(0)),
            ("tools/gen.rs", None),
            ("crates/a/tests/all/main.rs", None),
        ];
        for (path, want) in cases {
            assert_eq!(rust_crate_depth(path), want, "{path}");
        }
    }

    #[test]
    fn split_method_receiver_reads_the_dot_mark() {
        assert_eq!(
            split_method_receiver(Some(".runner")),
            (Some("runner"), true)
        );
        assert_eq!(
            split_method_receiver(Some("gitsync")),
            (Some("gitsync"), false)
        );
        assert_eq!(split_method_receiver(None), (None, false));
    }

    /// A binary is its own crate: `crate::util` from `src/bin/foo.rs` is
    /// `src/bin/foo/util.rs`, never the library's `src/util.rs`; and a method
    /// call `util.run()` never reaches the free `util::run`, which the path
    /// call `util::run()` does. A caller in another language never uses the
    /// module rule.
    #[test]
    fn module_paths_follow_the_cargo_target_and_the_call_form() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let lib_util = store
            .replace_file("crates/a/src/util.rs", "o1", "rust")
            .unwrap();
        let bin_util = store
            .replace_file("crates/a/src/bin/foo/util.rs", "o2", "rust")
            .unwrap();
        let bin = store
            .replace_file("crates/a/src/bin/foo.rs", "o3", "rust")
            .unwrap();
        let lib = store
            .replace_file("crates/a/src/lib.rs", "o4", "rust")
            .unwrap();
        let script = store
            .replace_file("crates/a/tests/it.rs", "o5", "rust")
            .unwrap();
        let ts = store
            .replace_file("web/app.ts", "o6", "typescript")
            .unwrap();
        let other = store
            .replace_file("crates/b/src/other.rs", "o7", "rust")
            .unwrap();
        let lib_run = insert(&store, lib_util, "crates/a/src/util.rs", "run");
        let bin_run = insert(&store, bin_util, "crates/a/src/bin/foo/util.rs", "run");
        insert(&store, other, "crates/b/src/other.rs", "run");
        let idx = ResolveIndex::build(&store).unwrap();
        let cases = [
            (bin, "crate::util", Some(bin_run)),
            (lib, "crate::util", Some(lib_run)),
            (bin, "self::util", Some(bin_run)),
            (script, "crate::util", None),
            (ts, "a::util", None),
        ];
        for (caller, receiver, want) in cases {
            assert_eq!(
                idx.module_match(caller, receiver, "run"),
                want,
                "{receiver} from {caller}"
            );
        }
        assert_eq!(
            idx.decide(lib, "run", Some("crate::util")),
            Decision::Probable(lib_run)
        );
        assert_eq!(
            idx.decide(lib, "run", Some(".util")),
            Decision::Unresolved,
            "a method call on a value named `util` is not `util::run`"
        );
    }

    #[test]
    fn qualified_call_with_a_locally_defined_name_is_unresolved() {
        let (store, caller_file, _local_f, _remote_f, _remote_g) = fixture();
        let idx = ResolveIndex::build(&store).unwrap();
        // `other_crate::f()` inside `src/local.rs` names another module; T0
        // must not link it to the caller's own `f` (the shadow).
        assert_eq!(
            idx.decide(caller_file, "f", Some("other_crate")),
            Decision::Unresolved
        );
    }

    #[test]
    fn unqualified_and_self_receiver_calls_keep_the_t0_definition() {
        let (store, caller_file, local_f, _remote_f, _remote_g) = fixture();
        let idx = ResolveIndex::build(&store).unwrap();
        // No receiver: the plain `f()` is T0 Exact, unchanged.
        assert_eq!(idx.decide(caller_file, "f", None), Decision::Exact(local_f));
        // `self::f()` / `Self::f()` / `this.f()` keep their exemption.
        for receiver in ["self", "Self", "this"] {
            assert_eq!(
                idx.decide(caller_file, "f", Some(receiver)),
                Decision::Exact(local_f),
                "receiver {receiver:?} keeps the T0 definition"
            );
        }
    }

    #[test]
    fn ruby_unqualified_t0_is_unresolved_when_other_files_define_the_name() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let local = store
            .replace_file("lib/local.rb", "oid-local", "ruby")
            .unwrap();
        let remote = store
            .replace_file("lib/remote.rb", "oid-remote", "ruby")
            .unwrap();
        insert(&store, local, "lib/local.rb", "application");
        insert(&store, remote, "lib/remote.rb", "application");
        let idx = ResolveIndex::build(&store).unwrap();
        assert_eq!(idx.decide(local, "application", None), Decision::Unresolved);
    }

    #[test]
    fn ruby_self_call_resolves_only_with_matching_local_owner() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let local = store
            .replace_file("lib/local.rb", "oid-local", "ruby")
            .unwrap();
        let remote = store
            .replace_file("lib/remote.rb", "oid-remote", "ruby")
            .unwrap();
        let caller = store
            .insert_symbol(
                local,
                "local#App#run#method",
                "run",
                "App#run",
                SymbolKind::Method,
                1,
                3,
                "run",
            )
            .unwrap();
        let unrelated_caller = store
            .insert_symbol(
                local,
                "local#Admin#run#method",
                "run",
                "Admin#run",
                SymbolKind::Method,
                5,
                7,
                "run",
            )
            .unwrap();
        let local_target = store
            .insert_symbol(
                local,
                "local#App#application#method",
                "application",
                "App#application",
                SymbolKind::Method,
                9,
                11,
                "application",
            )
            .unwrap();
        store
            .insert_symbol(
                remote,
                "remote#Other#application#method",
                "application",
                "Other#application",
                SymbolKind::Method,
                1,
                3,
                "application",
            )
            .unwrap();
        let idx = ResolveIndex::build(&store).unwrap();
        assert_eq!(
            idx.decide_from(local, Some(caller), "application", Some("self"), None),
            Decision::Exact(local_target)
        );
        assert_eq!(
            idx.decide_from(
                local,
                Some(unrelated_caller),
                "application",
                Some("self"),
                None
            ),
            Decision::Unresolved
        );
    }

    /// Ruby sends a call without receiver to `self`: `access_logs(...)` in
    /// `App#run` reaches `App#access_logs` even when another class elsewhere
    /// defines the name, and only for a caller of that class and kind.
    #[test]
    fn ruby_bare_call_should_resolve_to_the_callers_own_method_like_a_self_call() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let local = store
            .replace_file("app/services/app.rb", "oid-local", "ruby")
            .unwrap();
        let remote = store
            .replace_file("app/controllers/other.rb", "oid-remote", "ruby")
            .unwrap();
        let caller = store
            .insert_symbol(
                local,
                "app#App#run#method",
                "run",
                "App#run",
                SymbolKind::Method,
                1,
                3,
                "run",
            )
            .unwrap();
        let class_method_caller = store
            .insert_symbol(
                local,
                "app#App.build#method",
                "build",
                "App.build",
                SymbolKind::Method,
                5,
                7,
                "build",
            )
            .unwrap();
        let unrelated_caller = store
            .insert_symbol(
                local,
                "app#Admin#run#method",
                "run",
                "Admin#run",
                SymbolKind::Method,
                9,
                11,
                "run",
            )
            .unwrap();
        let local_target = store
            .insert_symbol(
                local,
                "app#App#access_logs#method",
                "access_logs",
                "App#access_logs",
                SymbolKind::Method,
                13,
                15,
                "access_logs",
            )
            .unwrap();
        store
            .insert_symbol(
                remote,
                "other#Other#access_logs#method",
                "access_logs",
                "Other#access_logs",
                SymbolKind::Method,
                1,
                3,
                "access_logs",
            )
            .unwrap();
        let idx = ResolveIndex::build(&store).unwrap();

        assert_eq!(
            idx.decide_from(local, Some(caller), "access_logs", None, Some(2)),
            Decision::Exact(local_target),
            "a bare call names the caller's own instance method"
        );
        assert_eq!(
            idx.decide_from(
                local,
                Some(class_method_caller),
                "access_logs",
                None,
                Some(6)
            ),
            Decision::Unresolved,
            "self in a class method is the class, which has no `access_logs`"
        );
        assert_eq!(
            idx.decide_from(local, Some(unrelated_caller), "access_logs", None, Some(10)),
            Decision::Unresolved,
            "another class of the same file does not define it"
        );
        assert_eq!(
            idx.decide(local, "access_logs", None),
            Decision::Unresolved,
            "without the calling symbol the owner cannot be checked"
        );
    }

    /// A class reopened in another file that defines the same method again
    /// leaves the override to load order: neither a bare call nor
    /// `self.name` gets an Exact edge to the caller's file's definition.
    #[test]
    fn ruby_self_call_should_stay_unresolved_when_a_reopened_class_redefines_it() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let local = store
            .replace_file("app/models/app.rb", "oid-local", "ruby")
            .unwrap();
        let reopened = store
            .replace_file("config/initializers/app_patch.rb", "oid-patch", "ruby")
            .unwrap();
        let caller = store
            .insert_symbol(
                local,
                "app#App#run#method",
                "run",
                "App#run",
                SymbolKind::Method,
                1,
                3,
                "run",
            )
            .unwrap();
        store
            .insert_symbol(
                local,
                "app#App#access_logs#method",
                "access_logs",
                "App#access_logs",
                SymbolKind::Method,
                5,
                7,
                "access_logs",
            )
            .unwrap();
        store
            .insert_symbol(
                reopened,
                "patch#App#access_logs#method",
                "access_logs",
                "App#access_logs",
                SymbolKind::Method,
                1,
                3,
                "access_logs",
            )
            .unwrap();
        let idx = ResolveIndex::build(&store).unwrap();

        for receiver in [None, Some("self")] {
            assert_eq!(
                idx.decide_from(local, Some(caller), "access_logs", receiver, Some(2)),
                Decision::Unresolved,
                "receiver {receiver:?}: the reopened class may override the local definition"
            );
        }
    }

    #[test]
    fn ruby_same_file_duplicate_owners_are_ambiguous_without_remote_candidates() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let file = store.replace_file("lib/local.rb", "oid", "ruby").unwrap();
        let caller = store
            .insert_symbol(
                file,
                "local#App#run#method",
                "run",
                "App#run",
                SymbolKind::Method,
                1,
                3,
                "run",
            )
            .unwrap();
        let app_target = store
            .insert_symbol(
                file,
                "local#App#application#method",
                "application",
                "App#application",
                SymbolKind::Method,
                5,
                7,
                "application",
            )
            .unwrap();
        store
            .insert_symbol(
                file,
                "local#Admin#application#method",
                "application",
                "Admin#application",
                SymbolKind::Method,
                9,
                11,
                "application",
            )
            .unwrap();

        let idx = ResolveIndex::build(&store).unwrap();
        assert_eq!(
            idx.decide_from(file, Some(caller), "application", Some("self"), None),
            Decision::Exact(app_target)
        );
        assert_eq!(idx.decide(file, "application", None), Decision::Unresolved);
    }

    #[test]
    fn ruby_unique_unqualified_t0_stays_exact() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let file = store.replace_file("lib/local.rb", "oid", "ruby").unwrap();
        let local = insert(&store, file, "lib/local.rb", "helper");
        let idx = ResolveIndex::build(&store).unwrap();
        assert_eq!(idx.decide(file, "helper", None), Decision::Exact(local));
    }

    #[test]
    fn real_receiver_with_a_name_defined_elsewhere_stays_probable() {
        let (store, caller_file, _local_f, _remote_f, remote_g) = fixture();
        let idx = ResolveIndex::build(&store).unwrap();
        // `x.g()`: `g` has no local definition to shadow, so the unique
        // repo-wide definition stays the (receiver-capped) Probable answer.
        assert_eq!(
            idx.decide(caller_file, "g", Some("x")),
            Decision::Probable(remote_g)
        );
    }

    /// Single-file store for the sole-local-method relaxation: `src/local.rs`
    /// is the only file, so every name defined there has exactly one file.
    fn local_only() -> (GraphStore, i64) {
        let mut store = GraphStore::open_in_memory().unwrap();
        let file = store.replace_file("src/local.rs", "oid", "rust").unwrap();
        (store, file)
    }

    /// Insert a symbol with an explicit kind and trait-impl flag; `line`
    /// disambiguates duplicate names in one file (the uid is per line).
    fn insert_at(
        store: &GraphStore,
        file_id: i64,
        name: &str,
        kind: SymbolKind,
        line: u32,
        trait_impl: bool,
    ) -> i64 {
        let id = store
            .insert_symbol(
                file_id,
                &format!("f{file_id}#{name}#{line}"),
                name,
                name,
                kind,
                line,
                line + 1,
                "",
            )
            .unwrap();
        if trait_impl {
            store.mark_trait_impl(id).unwrap();
        }
        id
    }

    #[test]
    fn sole_inherent_method_resolves_a_value_receiver_at_probable_never_exact() {
        let (store, file) = local_only();
        let method = insert_at(&store, file, "push_call", SymbolKind::Method, 2, false);
        let idx = ResolveIndex::build(&store).unwrap();
        // `w.push_call()`: the only definition of the name is this file's
        // method, so the shadow veto relaxes to the sole candidate — capped
        // at Probable, since the receiver's type is still unknown.
        assert_eq!(
            idx.decide(file, "push_call", Some("w")),
            Decision::Probable(method)
        );
        assert_eq!(
            idx.decide(file, "push_call", Some("crate::extract")),
            Decision::Probable(method)
        );
    }

    #[test]
    fn two_same_named_methods_in_one_file_keep_the_shadow_veto() {
        let (store, file) = local_only();
        // `A::walk` and `B::walk` are two candidates for an unknown receiver:
        // either could be the callee, so neither is picked.
        let late = insert_at(&store, file, "walk", SymbolKind::Method, 9, false);
        let early = insert_at(&store, file, "walk", SymbolKind::Method, 4, false);
        assert_ne!(early, late);
        let idx = ResolveIndex::build(&store).unwrap();
        assert_eq!(idx.decide(file, "walk", Some("w")), Decision::Unresolved);
    }

    #[test]
    fn a_free_function_with_a_receiver_keeps_the_shadow_veto() {
        let (store, file) = local_only();
        insert_at(&store, file, "exists", SymbolKind::Function, 2, false);
        let idx = ResolveIndex::build(&store).unwrap();
        // `path.exists()` is `Path::exists`, not this file's free `fn
        // exists`: a function has no receiver, so the call cannot target it.
        assert_eq!(
            idx.decide(file, "exists", Some("path")),
            Decision::Unresolved
        );
    }

    #[test]
    fn a_trait_impl_method_keeps_the_shadow_veto() {
        let (store, file) = local_only();
        insert_at(&store, file, "clone", SymbolKind::Method, 2, true);
        let idx = ResolveIndex::build(&store).unwrap();
        // `path.clone()` is `Clone::clone` for a std type the graph never
        // sees; the file's `Box::clone` is not evidence the call targets it.
        assert_eq!(
            idx.decide(file, "clone", Some("path")),
            Decision::Unresolved
        );
    }

    #[test]
    fn a_trait_impl_among_several_local_candidates_keeps_the_shadow_veto() {
        let (store, file) = local_only();
        insert_at(&store, file, "dims", SymbolKind::Method, 2, false);
        insert_at(&store, file, "dims", SymbolKind::Method, 8, true);
        let idx = ResolveIndex::build(&store).unwrap();
        // The inherent `dims` cannot be told apart from the trait impl's
        // `dims` on an unknown receiver, so the call stays unresolved.
        assert_eq!(
            idx.decide(file, "dims", Some("embedder")),
            Decision::Unresolved
        );
    }

    #[test]
    fn a_chained_receiver_keeps_the_shadow_veto() {
        let (store, file) = local_only();
        insert_at(&store, file, "count", SymbolKind::Method, 2, false);
        let idx = ResolveIndex::build(&store).unwrap();
        // `words.iter().filter(..).count()` is `Iterator::count`, not the
        // file's own method: the receiver is an expression, not a value.
        assert_eq!(
            idx.decide(file, "count", Some("words.iter().filter(..)")),
            Decision::Unresolved
        );
    }

    #[test]
    fn a_second_file_definition_keeps_the_shadow_veto() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let local = store.replace_file("src/local.rs", "oid", "rust").unwrap();
        let remote = store.replace_file("src/remote.rs", "oid", "rust").unwrap();
        insert_at(&store, local, "run", SymbolKind::Method, 2, false);
        insert_at(&store, remote, "run", SymbolKind::Method, 2, false);
        let idx = ResolveIndex::build(&store).unwrap();
        // `x.run()` with a competing definition elsewhere is ambiguous, so
        // the shadow veto stays (the cited `graph::build::f()` regression).
        assert_eq!(idx.decide(local, "run", Some("x")), Decision::Unresolved);
    }

    #[test]
    fn value_receiver_shapes() {
        assert!(is_value_receiver("w"));
        assert!(is_value_receiver("a1"));
        assert!(is_value_receiver("_private"));
        assert!(is_value_receiver("Store"));
        assert!(is_value_receiver("crate::store"));
        assert!(is_value_receiver("  idx  "));
        assert!(!is_value_receiver("m.path"));
        assert!(!is_value_receiver("words.iter().filter(..)"));
        assert!(!is_value_receiver("response[\"text\"]"));
        assert!(!is_value_receiver(""));
        assert!(!is_value_receiver("1bad"));
    }

    /// Two files, each with its own `open`: `src/local.rs` has `Other::open`
    /// (the caller's file) and `src/remote.rs` has `Store::open`.
    fn two_opens() -> (GraphStore, i64, i64, i64, i64) {
        let mut store = GraphStore::open_in_memory().unwrap();
        let local = store.replace_file("src/local.rs", "oid", "rust").unwrap();
        let remote = store.replace_file("src/remote.rs", "oid", "rust").unwrap();
        let other_open = insert_named(&store, local, "Other", "open");
        let store_open = insert_named(&store, remote, "Store", "open");
        (store, local, remote, other_open, store_open)
    }

    /// Insert an inherent method `Type::name` whose qualified name carries the
    /// type, mirroring what the extractor writes for an `impl` block.
    fn insert_named(store: &GraphStore, file_id: i64, ty: &str, name: &str) -> i64 {
        store
            .insert_symbol(
                file_id,
                &format!("f{file_id}#{ty}::{name}#method"),
                name,
                &format!("{ty}::{name}"),
                SymbolKind::Method,
                1,
                3,
                "",
            )
            .unwrap()
    }

    /// `insert_named` for a method declared in a trait impl.
    fn insert_trait_named(store: &GraphStore, file_id: i64, ty: &str, name: &str) -> i64 {
        let id = insert_named(store, file_id, ty, name);
        store.mark_trait_impl(id).unwrap();
        id
    }

    #[test]
    fn receiver_path_type_matches_the_unique_qualified_candidate() {
        let (store, local, _remote, other_open, store_open) = two_opens();
        let idx = ResolveIndex::build(&store).unwrap();
        // `pixel_git::GitRunner::new`-shaped: the receiver names `Store`, so
        // the call links to `Store::open` even though the caller's own file
        // defines `Other::open` (which the shadow veto would otherwise
        // refuse to resolve at all).
        assert_eq!(
            idx.decide(local, "open", Some("pixel_remote::Store")),
            Decision::Probable(store_open)
        );
        // A single-segment receiver does the same.
        assert_eq!(
            idx.decide(local, "open", Some("Store")),
            Decision::Probable(store_open)
        );
        // Without the type path the call stays shadowed to the local
        // `Other::open`, never guessed at the other one.
        assert_eq!(idx.decide(local, "open", Some("o")), Decision::Unresolved);
        assert_ne!(other_open, store_open);
    }

    #[test]
    fn a_type_qualified_trait_method_links_to_the_implementor() {
        let (store, file) = local_only();
        let default = insert_trait_named(&store, file, "Options", "default");
        let idx = ResolveIndex::build(&store).unwrap();
        // `Options::default()` names the implementing type, so the trait impl
        // is the only possible callee — unlike `opts.default()`, where the
        // receiver's type (and therefore the implementor) is unknown.
        assert_eq!(
            idx.decide(file, "default", Some("Options")),
            Decision::Probable(default)
        );
        assert_eq!(
            idx.decide(file, "default", Some("opts")),
            Decision::Unresolved
        );
    }

    #[test]
    fn two_same_named_types_make_the_path_match_ambiguous() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let a = store.replace_file("src/a.rs", "oid", "rust").unwrap();
        let b = store.replace_file("src/b.rs", "oid", "rust").unwrap();
        insert_named(&store, a, "Store", "open");
        insert_named(&store, b, "Store", "open");
        let idx = ResolveIndex::build(&store).unwrap();
        // `x::Store::open` with two `Store::open` candidates is ambiguous:
        // no edge, no fan-out.
        assert_eq!(
            idx.decide(a, "open", Some("x::Store")),
            Decision::Unresolved
        );
    }

    #[test]
    fn path_prefix_must_be_the_whole_type_segment() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let a = store.replace_file("src/a.rs", "oid", "rust").unwrap();
        let b = store.replace_file("src/b.rs", "oid", "rust").unwrap();
        insert_named(&store, a, "WalkerHelper", "walk");
        insert_named(&store, b, "Other", "walk");
        let idx = ResolveIndex::build(&store).unwrap();
        // `Walker` is a prefix of `WalkerHelper` but not the type: no match,
        // and the two-file ambiguity keeps the call unresolved.
        assert_eq!(idx.decide(a, "walk", Some("Walker")), Decision::Unresolved);
    }

    #[test]
    fn a_chained_receiver_never_path_matches() {
        let (store, local, _remote, _other_open, _store_open) = two_opens();
        let idx = ResolveIndex::build(&store).unwrap();
        // `get_store().open()` is not a receiver path even though the text
        // ends in `::Store`: the expression is a call, not a name.
        assert_eq!(idx.qualified_match("get_store()::Store", "open"), None);
        // The same call therefore falls through to the shadow veto (the
        // caller's file defines `Other::open`).
        assert_eq!(
            idx.decide(local, "open", Some("get_store()::Store")),
            Decision::Unresolved
        );
    }

    #[test]
    fn an_import_resolved_exact_target_is_not_second_guessed_by_a_path() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let local = store.replace_file("src/local.rs", "oid", "rust").unwrap();
        let a = store.replace_file("src/a.rs", "oid", "rust").unwrap();
        let b = store.replace_file("src/b.rs", "oid", "rust").unwrap();
        let a_open = insert_named(&store, a, "A", "open");
        insert_named(&store, b, "B", "open");
        // `local.rs` imports the binding `open` from `a.rs`; T1 resolves
        // `open()` to `A::open` as Exact. A receiver naming `B` must not
        // swap that for a Probable guess at `B::open`.
        store
            .insert_import(
                local,
                "crate::a::open",
                Some(a),
                &[crate::extract::ImportBinding::named("open")],
            )
            .unwrap();
        let idx = ResolveIndex::build(&store).unwrap();
        assert_eq!(
            idx.decide(local, "open", Some("B")),
            Decision::Probable(a_open),
            "Exact(A::open) downgraded to Probable, never swapped for B::open"
        );
    }

    /// T1 under an alias: the call writes the local name, the candidate
    /// carries the source name. Two imports binding one name to definitions
    /// in two files never fan out; an import whose file holds no definition
    /// of the source leaves the decision to T2.
    #[test]
    fn import_tier_matches_the_local_name_against_the_source_definition() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let local = store.replace_file("src/local.rs", "oid", "rust").unwrap();
        let a = store.replace_file("src/a.rs", "oid", "rust").unwrap();
        let b = store.replace_file("src/b.rs", "oid", "rust").unwrap();
        let c = store.replace_file("src/c.rs", "oid", "rust").unwrap();
        let a_push = insert(&store, a, "src/a.rs", "push");
        insert(&store, b, "src/b.rs", "push");
        let c_open = insert(&store, c, "src/c.rs", "open");
        store
            .insert_import(
                local,
                "crate::a::push as leased",
                Some(a),
                &[ImportBinding::aliased("push", "leased")],
            )
            .unwrap();
        store
            .insert_import(
                local,
                "crate::a::push as both",
                Some(a),
                &[ImportBinding::aliased("push", "both")],
            )
            .unwrap();
        store
            .insert_import(
                local,
                "crate::b::push as both",
                Some(b),
                &[ImportBinding::aliased("push", "both")],
            )
            .unwrap();
        // `open` is bound to a.rs, which does not define it: the import
        // proves nothing, and c.rs's sole `open` is T2's Probable.
        store
            .insert_import(
                local,
                "crate::a::open",
                Some(a),
                &[ImportBinding::named("open")],
            )
            .unwrap();
        let idx = ResolveIndex::build(&store).unwrap();
        assert_eq!(idx.decide(local, "leased", None), Decision::Exact(a_push));
        assert_eq!(
            idx.decide(local, "push", None),
            Decision::Unresolved,
            "only aliases are bound; two files define push"
        );
        assert_eq!(idx.decide(local, "both", None), Decision::Unresolved);
        assert_eq!(idx.decide(local, "open", None), Decision::Probable(c_open));
    }

    /// A scoped import counts for a call on one of its lines, both ends
    /// included; a file-wide one counts everywhere, even where the call's
    /// line is unknown, and a scoped one never does then.
    #[test]
    fn in_scope_accepts_the_lines_of_the_scope_only() {
        let scope = [(3, 5), (9, 9)];
        let cases: Vec<(Option<u32>, bool)> = [2, 3, 4, 5, 6, 9, 10]
            .iter()
            .map(|&line| (Some(line), in_scope(&scope, Some(line))))
            .collect();
        assert_eq!(
            cases,
            [
                (Some(2), false),
                (Some(3), true),
                (Some(4), true),
                (Some(5), true),
                (Some(6), false),
                (Some(9), true),
                (Some(10), false),
            ]
        );
        assert!(!in_scope(&scope, None));
        assert!(in_scope(&[], None));
        assert!(in_scope(&[], Some(7)));
    }

    /// Two imports bind `run` for the same lines to two items of one file:
    /// nothing says which one the call means, so T1 must not pick one by
    /// symbol order.
    #[test]
    fn import_tier_leaves_two_items_bound_for_the_same_lines_unresolved() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let local = store.replace_file("src/local.rs", "oid", "rust").unwrap();
        let utils = store.replace_file("src/utils.rs", "oid", "rust").unwrap();
        insert(&store, utils, "src/utils.rs", "early");
        insert(&store, utils, "src/utils.rs", "later");
        for source in ["early", "later"] {
            store
                .insert_import(
                    local,
                    &format!("crate::utils::{source} as run"),
                    Some(utils),
                    &[ImportBinding::aliased(source, "run")],
                )
                .unwrap();
        }
        let idx = ResolveIndex::build(&store).unwrap();
        assert_eq!(idx.decide_at(local, "run", None, 3), Decision::Unresolved);
    }

    #[test]
    fn scope_width_is_the_span_of_the_range_holding_the_line() {
        let scope = [(1, 1), (4, 9)];
        assert_eq!(scope_width(&scope, Some(5)), 5);
        assert_eq!(scope_width(&scope, Some(1)), 0);
        assert_eq!(scope_width(&[], Some(5)), u32::MAX);
        assert_eq!(scope_width(&scope, None), u32::MAX);
    }

    /// `resolve_affected` retries the rows whose decision reads what the
    /// batch changed, and only those: that is what keeps an incremental
    /// update's cost with its batch instead of the whole table (Task 833).
    /// No row here can resolve, so `unresolved` counts the rows retried.
    #[test]
    fn resolve_affected_should_retry_only_the_rows_reading_a_changed_input() {
        let mut store = GraphStore::open_in_memory().unwrap();
        let file = store.replace_file("app/caller.rb", "oid", "ruby").unwrap();
        let other = store.replace_file("app/other.rb", "oid2", "ruby").unwrap();
        let caller = store
            .insert_symbol(file, "go", "go", "Caller#go", SymbolKind::Method, 1, 9, "")
            .unwrap();
        let elsewhere = store
            .insert_symbol(
                other,
                "run",
                "run",
                "Other#run",
                SymbolKind::Method,
                1,
                3,
                "",
            )
            .unwrap();
        for (name, receiver) in [
            ("alpha", None),
            ("beta", Some("Gamma::Delta")),
            ("new", Some("Widget")),
            ("step", Some("Widget.new")),
            ("perform_later", Some("Job")),
            ("perform_now", Some("Job.set")),
        ] {
            store
                .insert_unresolved_call(file, name, Some(caller), 2, receiver, "calls")
                .unwrap();
        }
        store
            .insert_unresolved_call(other, "zeta", Some(elsewhere), 2, None, "calls")
            .unwrap();
        let retried = |store: &mut GraphStore, affected: Affected| {
            resolve_affected(store, &affected).unwrap().unresolved
        };
        let names = |names: &[&str]| Affected {
            names: names.iter().map(|n| (*n).to_string()).collect(),
            ..Affected::default()
        };
        assert_eq!(retried(&mut store, Affected::default()), 0);
        assert_eq!(
            retried(&mut store, names(&["alpha"])),
            1,
            "the row's own name"
        );
        assert_eq!(
            retried(&mut store, names(&["perform"])),
            0,
            "`Job.perform_later` reads `Job#perform` through its class, not the name"
        );
        let def = |path: &str, name: &str, qualified: &str, kind: &str| Definition {
            path: path.into(),
            name: name.into(),
            qualified: qualified.into(),
            kind: kind.into(),
            trait_impl: false,
        };
        let mut job = Affected::default();
        job.record_changed_definitions(
            &[],
            &[def("app/job.rb", "perform", "Job#perform", "method")],
        );
        assert_eq!(
            retried(&mut store, job),
            2,
            "a new `Job#perform` retries both job dispatches through `Job`"
        );
        let mut nested = Affected::default();
        nested
            .record_changed_definitions(&[def("app/w.rb", "A::Widget", "A::Widget", "class")], &[]);
        assert_eq!(
            retried(&mut store, nested),
            2,
            "`class A::Widget` is reached through `Widget`: `Widget.new`, `Widget.new.step`"
        );
        for (constant, expected) in [("Delta", 1), ("Gamma", 1), ("Gam", 0), ("Widget", 2)] {
            let affected = Affected {
                constants: HashSet::from_iter([constant.to_string()]),
                ..Affected::default()
            };
            assert_eq!(
                retried(&mut store, affected),
                expected,
                "constant {constant}"
            );
        }
        let replayed = Affected {
            replayed: HashSet::from_iter(["zeta".to_string()]),
            ..Affected::default()
        };
        assert_eq!(
            retried(&mut store, replayed),
            1,
            "a row the update moved back"
        );
        let files = Affected {
            files: HashSet::from_iter([file]),
            ..Affected::default()
        };
        assert_eq!(
            retried(&mut store, files),
            6,
            "every row of an affected file"
        );
        assert_eq!(resolve_all(&mut store).unwrap().unresolved, 7);
    }

    /// Only a definition that changed can change a decision elsewhere: a
    /// file rewritten with the same definitions must leave every other row
    /// and edge alone, or each edit of a file defining `initialize` or
    /// `call` re-decides every call to those names in the repository.
    #[test]
    fn affected_should_record_only_the_definitions_a_batch_changed() {
        let def = |path: &str, name: &str, qualified: &str, kind: &str, trait_impl| Definition {
            path: path.into(),
            name: name.into(),
            qualified: qualified.into(),
            kind: kind.into(),
            trait_impl,
        };
        let same = [
            def("a.rb", "W", "W", "class", false),
            def("a.rb", "initialize", "W#initialize", "method", false),
        ];
        let recorded = |before: &[Definition], after: &[Definition]| {
            let mut affected = Affected::default();
            affected.record_changed_definitions(before, after);
            let mut names: Vec<String> = affected.names.into_iter().collect();
            let mut constants: Vec<String> = affected.constants.into_iter().collect();
            names.sort();
            constants.sort();
            (names, constants)
        };
        let none = (Vec::<String>::new(), Vec::<String>::new());
        assert_eq!(recorded(&same, &same), none, "same definitions, new body");
        let moved = [def("b.rb", "W", "W", "class", false), same[1].clone()];
        assert_eq!(
            recorded(&same, &moved),
            (vec!["W".into()], vec!["W".into()]),
            "a definition in another file is another candidate"
        );
        let twice = [same[0].clone(), same[1].clone(), same[1].clone()];
        assert_eq!(
            recorded(&same, &twice),
            (vec!["initialize".into()], vec!["W".into()]),
            "a second same-owner definition makes the name ambiguous; the method counts through its owner"
        );
        let rust = [def("x.rs", "fmt", "W::fmt", "method", false)];
        let as_trait = [def("x.rs", "fmt", "W::fmt", "method", true)];
        assert_eq!(
            recorded(&rust, &as_trait),
            (vec!["fmt".into()], Vec::new()),
            "a trait impl is no inherent method; a Rust path has no Ruby owner"
        );
        assert_eq!(
            recorded(&[def("m.rb", "B", "A::C::B", "class", false)], &[]),
            (vec!["B".into()], vec!["B".into()]),
        );
        assert_eq!(
            recorded(&[], &[def("m.rb", "A::C::B", "A::C::B", "module", false)]),
            (vec!["A::C::B".into()], vec!["B".into()]),
            "a constant counts by the segment a receiver spells"
        );
    }

    #[test]
    fn a_ruby_ancestor_declaration_moved_or_reordered_should_count_as_changed() {
        let store = GraphStore::open_in_memory().unwrap();
        let mixin = |target: &str| crate::extract::RawMixin {
            owner: "Admin::Order".into(),
            kind: "include".into(),
            target: Some(target.into()),
            site_line: 3,
        };
        let at = |path: &str| vec![(path.to_string(), 0, mixin("Trackable"))];
        // `include Trackable, Sortable` on one line, in either order.
        let pair = |first: &str, second: &str| {
            vec![
                ("a.rb".to_string(), 0, mixin(first)),
                ("a.rb".to_string(), 1, mixin(second)),
            ]
        };
        for (before, after, changed) in [
            (at("a.rb"), at("a.rb"), false),
            (at("a.rb"), at("b.rb"), true),
            (at("a.rb"), vec![], true),
            (vec![], at("b.rb"), true),
            (
                pair("Trackable", "Sortable"),
                pair("Trackable", "Sortable"),
                false,
            ),
            (
                pair("Trackable", "Sortable"),
                pair("Sortable", "Trackable"),
                true,
            ),
        ] {
            let mut affected = Affected::default();
            affected
                .record_changed_mixins(&store, &before, &after)
                .unwrap();
            assert_eq!(affected.ruby_ancestors, changed, "{before:?} -> {after:?}");
        }
    }
}
