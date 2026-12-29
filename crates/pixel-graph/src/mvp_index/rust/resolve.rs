// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Deciding every Rust site of a generation from stored rows alone, on
//! Rust's own name resolution (decision 1 of the port):
//!
//! - **Scopes.** A name is looked up from the site outward: the blocks
//!   around it (their items and `use`s, then their globs), then its module
//!   (items and `use`s, then globs), then the crate names its package's
//!   dependencies give it (a workspace library only through a path
//!   dependency). An inline module does not see its parent's names, and
//!   a block's items are visible in the whole block. A local, a parameter or
//!   a generic parameter of the site's name is never an item (`Form::Opaque`).
//! - **Paths.** `crate::`, `self::`, `super::`, `Self`, `::krate`, a
//!   workspace crate's name, a name bound by `use` or defined in scope; then
//!   each segment inside the module, enum, trait or type the previous one
//!   named. A path through anything outside the workspace is unresolved.
//! - **Globs.** A glob proves a name only when every glob of the scope is
//!   of a workspace module or enum and exactly one provides the name
//!   (visibility read as Rust does), and no item or `use` of the scope
//!   binds it: explicit beats glob. A glob the rules cannot read leaves a
//!   name it might provide unresolved, except a `use` path's first segment
//!   an outer scope provides (Rust rejects that ambiguity in an import).
//!   A path into another module sees only what that module shows it: a
//!   private `use` or glob there binds nothing here.
//! - **Duplicates.** Two definitions of one name in one scope and
//!   namespace prove neither, whatever `#[cfg]`s the site carries (below).
//! - **`#[cfg]`** (F2). Each item, `use`, associated item, variant and
//!   site carries the conjuncts of the `#[cfg]`s around it (its own, its
//!   impl's or trait's, its enclosing modules' and blocks', the statement's,
//!   and those of the `mod x;` declarations leading to its file). What a
//!   predicate Rust proves false (`any()`, `not(all())`, `false`) holds is
//!   absent; a site in it is unresolved. A binding is conditional for a
//!   site when it carries a conjunct the site does not. Among the
//!   candidates of one stage (a scope's items and `use`s, its globs, an
//!   enum's variants, a probe step) the unconditional ones decide, since a
//!   conditional one beside them would be a second definition wherever it
//!   exists (rustc's E0428, E0592, E0659, E0034); conditional ones alone
//!   decide only when they agree (`unix` and `windows` variants do not).
//!   Where they so decide among the bindings of a name, the stage answers
//!   what it answers where `#[cfg]`s are not read, or nothing; among the
//!   methods of a probe, nothing: a macro the rules do not read (a
//!   statement's, an attribute's, a derive's) may write a binding of the
//!   name between the site and them, or a method the probe takes first
//!   (an inherent one before a trait's, a by-value one a step earlier),
//!   which rustc takes; so `unix` and `windows` variants stay ambiguous
//!   for a site carrying one of them too. A path naming the trait
//!   (`<T as Tr>::f`, `Tr::f`) still picks among the impls of `Tr` for `T`
//!   or the items of `Tr`: no macro adds one beside them. A conditional
//!   answer stands only when nothing else could take its place where it is
//!   absent: no later stage of the lexical lookup, crate name or name of
//!   the std prelude, no glob of the module a path enters, no other
//!   candidate of the probe or of `T::f`, no default of the trait an impl
//!   overrides.
//! - **Associated items** (`T::f`, `Self::f`): `T`'s inherent impls first,
//!   those the caller can see (an inherent item is seen from its impl's
//!   module and that module's descendants unless its visibility says more,
//!   and rustc skips one the caller cannot see, D19); else exactly one
//!   trait impl of `T` whose trait is in scope (a trait of the std prelude
//!   always; another trait outside the workspace only where an impl
//!   around the site implements one or a binding outside the workspace or
//!   one the rules cannot read may bring it, and then only when nothing
//!   else provides `f`), or one trait default it inherits, provides `f`, and nothing
//!   hidden competes: no `#[derive]` of std, no blanket impl of the
//!   workspace, no blanket impl std gives every type (`From<T> for T`,
//!   `Into`, `ToString`, …), no macro among the impl's items, no impl
//!   whose self type the rules cannot resolve or that the crates compiling
//!   its file read as different types (any type may have its items, D18).
//! - **Macros where items go** (D23, `macros`): a macro invoked among a
//!   module's, an impl's or a trait's items may define any item there,
//!   seen from every module, and write impls, which no row shows. A method
//!   probe (`x.f()`, `T::f`, `<T>::f`, `<T as Tr>::f`) is unresolved in a
//!   crate compiling such a macro, its own or a workspace library's it
//!   depends on, or a derive or attribute macro of the workspace
//!   (`cfg(test)` ones only for callers in their crate), and on a type
//!   carrying a derive that is not std's. `thread_local!` and
//!   `lazy_static!` count for nothing when they are std's and the
//!   `lazy_static` crate's: no macro of the workspace has the name or is
//!   given it, the path names nothing of the workspace, and nothing else
//!   counts where the call is compiled. A `lazy_static!` call's scope is
//!   marked all the same: it writes a struct of each static's name.
//! - **Qualified paths** (`<T as Tr>::f`, D20): the item of the impl of
//!   `Tr` the rules see for exactly `T` (a type of the workspace, its
//!   generic arguments, behind one `&` or `&mut` at most) and for the
//!   arguments the path writes on `Tr` (`Tr<u8>` and `Tr<u16>` are two
//!   traits; none on either side is the trait's defaults), else the default
//!   of `Tr` that impl takes; with no such impl (a type outside the
//!   workspace, a primitive, a pointer, a blanket impl's, an alias the
//!   crates compiling its file read as two types, trait arguments left to
//!   inference) the path is unresolved. A generic parameter names the
//!   trait's own item. A path to a trait's method (`Tr::m(&mut x)`) takes
//!   `Self` from its first argument as the method's `self` takes it, when
//!   the code states the argument's type, and names the item `<Self as
//!   Tr>::m` would when `Tr` has no type or const parameter: the call
//!   infers the trait's arguments where `<Self as Tr>` takes its defaults,
//!   so a generic trait's path is unresolved. A generic parameter, `dyn
//!   Tr` or `impl Tr` names the trait's own item, and any other argument,
//!   or none, leaves it unresolved, as does the path passed as a value
//!   (`map(Tr::m)`).
//! - **Method calls** (`x.f()`): only when the code states `x`'s type
//!   (`Receiver`): a value `T::f(…)` makes is a `T` when `f` returns
//!   `Self` or `T` (an `async fn` returns a future); what `?`, `.unwrap()`
//!   or `.expect(…)` takes out of one, when `f` returns std's `Result` or
//!   `Option` of it, named as the prelude gives it, by its path in `std` or
//!   `core`, or through one alias of the workspace (pixel-mvp#108; a
//!   dependency's or std's own alias is not read). Then Rust's method
//!   probe over that type's methods (see
//!   `methods`), which must pick the same method whether `x` is a `T`, a
//!   `&T` or a `&mut T`. An `impl … for &T` providing the name, or a typed
//!   `self` (`self: Box<Self>`), leaves it unresolved. A type reached
//!   through `Box`, `Rc` or `Arc` excludes the methods those pointers have
//!   themselves, blanket impls, and trait methods of traits outside the
//!   workspace. `dyn Tr`, `impl Tr` and `self` in a trait's body call the
//!   trait's own method, unless a blanket impl provides the name too.
//! - **Generic arguments** (D43, `args`): an impl for `G<u8>` is a
//!   candidate for a value stated to be a `G<u8>` only, `impl<T> G<T>` for
//!   every `G`, and `impl<T: Tr> G<T>` for every `G` only when `G` itself
//!   declares `T: Tr`; a parameter held to more (a bound, a `where`
//!   predicate, a second use, `Sized` where `G` says `?Sized`) applies to
//!   some arguments, which the rules do not evaluate. Arguments are the
//!   same type when their names resolve alike, different when they
//!   resolve to two types of the workspace or two primitives. An impl that
//!   may apply gives candidates that stand only when nothing else provides
//!   the name (in `<T as Tr>::f`, when no impl of `Tr` is proven for `T`,
//!   coherence ruling out a second); impls for different arguments
//!   providing the name when the value's are unknown (`T::f`, a
//!   constructor's value) leave it unresolved. A type written through an
//!   alias, on an impl or a value, is the alias's definition with the
//!   arguments written on the alias in its parameters' places; an impl on
//!   an alias the rules cannot expand (an alias of an alias, a parameter
//!   left to its default, an alias several crates compile) may apply to
//!   any value.
//! - **Imports.** A `use` leaf resolves to the item, inline module or module
//!   file its path names.
//!
//! A file several crates compile (`mod util;` in `lib.rs` and `main.rs`)
//! has each site decided in each; the site resolves only when every crate
//! agrees.

mod generic;
mod imports;

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::cell::{Cell, RefCell};
use std::panic::AssertUnwindSafe;

use mvp_model::{Edge, EdgeKind, SymbolKind, uid_path};

use super::args::{ArgTypes, Effective};
use super::cfg;
use super::modules::{self, ModId, Tree};
use super::{Argument, Context, Facts, Form, ItemKind, Manifest, ScopeKind, SelfKind};
use crate::mvp_index::extract::uid;
use crate::mvp_index::lang::World;

/// Every site of the generation, decided. A panic in the rules (a bug, as
/// facts are read defensively) leaves every site unresolved rather than
/// failing the run, as v1's extraction did for a file (G-4).
pub fn resolve(
    world: &World<'_>,
    hints: Option<&mut Vec<mvp_model::CallHint>>,
) -> Vec<Option<usize>> {
    std::panic::catch_unwind(AssertUnwindSafe(|| {
        let index = Index::build(world);
        let mut blocked = Vec::new();
        let proven: Vec<_> = world
            .edges
            .iter()
            .map(|edge| {
                let answer = index.decide(edge);
                let probe = index.method_probe.replace(MethodProbe::Strict);
                if matches!(probe, MethodProbe::Withheld)
                    && answer.is_none()
                    && edge.kind == EdgeKind::Call
                    && hints.is_some()
                {
                    blocked.push(edge);
                }
                answer
            })
            .collect();
        if let Some(out) = hints {
            // Optional probes must never change a proven answer, even on panic.
            if let Ok(found) =
                std::panic::catch_unwind(AssertUnwindSafe(|| entry_hints(&index, &proven)))
            {
                out.extend(found);
            }
            if let Ok(found) =
                std::panic::catch_unwind(AssertUnwindSafe(|| glob_hints(&index, &proven)))
            {
                out.extend(found);
            }
            if let Ok(found) =
                std::panic::catch_unwind(AssertUnwindSafe(|| bound_hints(&index, &proven)))
            {
                out.extend(found);
            }
            let chains = method_hints(&index, &proven, blocked, out);
            let dispatch =
                std::panic::catch_unwind(AssertUnwindSafe(|| dispatch_hints(&index, &proven, out)))
                    .unwrap_or_default();
            let (rooted, ordinary): (Vec<_>, Vec<_>) =
                std::panic::catch_unwind(AssertUnwindSafe(|| {
                    layout_hints(index, &proven, out, &chains)
                }))
                .unwrap_or_default()
                .into_iter()
                .partition(|hint| {
                    matches!(hint.evidence, mvp_model::CallEvidence::RootedTrait { .. })
                });
            out.extend(ordinary);
            // Keep the existing explanation when another probe already
            // supplied the same caller, even through a different witness.
            for mut group in [chains, dispatch, rooted] {
                if !group.is_empty() {
                    let known: HashSet<_> = out.iter().map(|h| (&h.src, h.line, &h.dst)).collect();
                    group.retain(|h| !known.contains(&(&h.src, h.line, &h.dst)));
                    out.extend(group);
                }
            }
        }
        proven
    }))
    .unwrap_or_else(|_| vec![None; world.edges.len()])
}

struct Provider {
    implementation: (usize, u32),
    id: usize,
    owner: Option<Def>,
}

// Key implementations by the resolved declaration, not a shared
// method spelling. Resolve the trait independently of the self type:
// a local trait may have a provider on a type outside the workspace.
fn trait_providers(index: &Index<'_>) -> HashMap<usize, Vec<Provider>> {
    use super::{AssocKind, ScopeKind, SelfKind};
    let mut providers: HashMap<_, Vec<_>> = HashMap::default();
    for (file, source) in index.files.iter().enumerate() {
        let Some(module) = index.sole_instance(file, 0) else {
            continue;
        };
        if !index.tree.modules[module].cfg.is_empty() {
            continue;
        }
        let pos = Pos {
            file,
            module,
            scope: 0,
        };
        for (i, assoc) in source.facts.assocs.iter().enumerate() {
            let Some(scope) = source.facts.scopes.get(assoc.owner as usize) else {
                continue;
            };
            let ScopeKind::Impl {
                plain_top_level: true,
                blanket: false,
                by_ref: false,
                self_type: Some(ty),
                trait_path,
                trait_args,
                ..
            } = &scope.kind
            else {
                continue;
            };
            if trait_path.is_empty()
                || !trait_args.is_empty()
                || !assoc.cfg.is_empty()
                || !scope.cfg.is_empty()
            {
                continue;
            }
            let AssocKind::Fn { receiver, .. } = assoc.kind else {
                continue;
            };
            let Res::Found(Def::Item(f, j)) = index.path(pos, trait_path, Ns::Type, 0) else {
                continue;
            };
            let Res::Found(Def::Assoc(g, a)) =
                index.trait_item((f, j), &assoc.name, receiver != SelfKind::None)
            else {
                continue;
            };
            let signature = &index.files[g].facts.assocs[a as usize];
            if !matches!(signature.kind, AssocKind::Fn { body: false, .. })
                || !signature.cfg.is_empty()
            {
                continue;
            }
            if let Some(sig) = index.symbol(Def::Assoc(g, a))
                && let Some(id) = index.symbol(Def::Assoc(file, i as u32))
            {
                let owner = match index.path(pos, &ty.path, Ns::Type, 0) {
                    Res::Found(def @ Def::Item(g, _))
                        if g == file && !ty.dynamic && ty.args.is_empty() =>
                    {
                        Some(def)
                    }
                    _ => None,
                };
                providers.entry(sig).or_default().push(Provider {
                    id,
                    owner,
                    implementation: (file, assoc.owner),
                });
            }
        }
    }
    providers
}

struct Slice {
    signature: usize,
    contract: (usize, u32),
    members: HashSet<Def>,
    filter: String,
}

impl Slice {
    fn accepts(&self, index: &Index<'_>, file: usize, scope: u32, owner: Option<Def>) -> bool {
        if !owner.is_some_and(|def| self.members.contains(&def)) {
            return false;
        }
        if self.filter.is_empty() {
            return true;
        }
        let literal = |method: &str| {
            let Res::Found(Def::Assoc(f, i)) = index.trait_item(self.contract, method, true) else {
                return None;
            };
            let local = &index.files[file].facts;
            let defaults = &index.files[f].facts;
            let mut matching = local
                .assocs
                .iter()
                .filter(|a| a.owner == scope && a.name == method);
            let (facts, assoc) = match matching.next() {
                Some(a) if matching.next().is_none() => (local, a),
                Some(_) => return None,
                None => (defaults, &defaults.assocs[i as usize]),
            };
            if !assoc.cfg.is_empty() {
                return None;
            }
            facts
                .outputs
                .iter()
                .find(|(k, _)| k.strip_prefix("literal ") == Some(&assoc.uid))
                .map(|(_, v)| v.as_str())
        };
        match self
            .filter
            .split_whitespace()
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["match", op, variant, choices] => {
                literal(op) == Some(*variant) && literal(choices) == Some("&[]")
            }
            ["key", method, excluded @ ..] => {
                literal(method).is_some_and(|key| key.starts_with('"') && !excluded.contains(&key))
            }
            _ => false,
        }
    }
}

// Resolve the iterable at the loop header, the trait and the values
// at the constant. Require the list, the unit struct and its impl to
// share a file so the existing provider freshness check covers all three.
fn slice_dispatch(
    index: &Index<'_>,
    edge: &Edge,
    scope: u32,
    constant: &str,
    name: &str,
) -> Option<Slice> {
    let (constant, filter) = constant.split_once(' ').unwrap_or((constant, ""));
    let caller = &index.world.symbols[*index.symbols.get(edge.src.as_str())?];
    let file = *index.by_path.get(caller.file.as_str())?;
    let at = Pos {
        file,
        scope,
        module: index.sole_instance(file, scope)?,
    };
    let Res::Found(Def::Item(file, i)) = index.path(at, &[constant.to_owned()], Ns::Value, 0)
    else {
        return None;
    };
    let items = &index.files[file].facts.items;
    let item = &items[i as usize];
    let ItemKind::TraitSlice { contract, members } = &item.kind else {
        return None;
    };
    if item.scope != 0 || !item.cfg.is_empty() {
        return None;
    }
    let pos = Pos {
        file,
        scope: 0,
        module: index.sole_instance(file, 0)?,
    };
    let Res::Found(Def::Item(f, j)) = index.path(pos, std::slice::from_ref(contract), Ns::Type, 0)
    else {
        return None;
    };
    let Res::Found(method) = index.trait_item((f, j), name, true) else {
        return None;
    };
    let mut allowed = HashSet::default();
    for member in members {
        if let Res::Found(def @ Def::Item(g, k)) =
            index.path(pos, std::slice::from_ref(member), Ns::Value, 0)
            && file == g
            && items[k as usize].cfg.is_empty()
            && matches!(items[k as usize].kind, ItemKind::Struct { value: true, .. })
        {
            allowed.insert(def);
        }
    }
    Some(Slice {
        signature: index.symbol(method)?,
        contract: (f, j),
        members: allowed,
        filter: filter.into(),
    })
}

/// Rust Reference, "Trait objects". Preserve the original declaration
/// and offer implementation bodies only as additional incoming hints.
fn dispatch_hints(
    index: &Index<'_>,
    proven: &[Option<usize>],
    prior: &[mvp_model::CallHint],
) -> Vec<mvp_model::CallHint> {
    use mvp_model::{CallEvidence, CallHint};
    let providers = trait_providers(index);
    // Keep only declaration hints, never chain a guess about a concrete
    // implementation into another guess. Ambiguous lines stop here.
    let mut possible: HashMap<_, Vec<_>> = HashMap::default();
    for h in prior {
        let projection = match h.evidence {
            CallEvidence::Macro => false,
            CallEvidence::UniqueMethod(_) => true,
            _ => continue,
        };
        if let Some(&id) = index.symbols.get(h.dst.as_str())
            && providers.contains_key(&id)
        {
            possible
                .entry((h.src.as_str(), h.line, projection))
                .or_default()
                .push(id);
        }
    }
    let mut results = Vec::new();
    for (edge, answer) in index.world.edges.iter().zip(proven) {
        if edge.kind != EdgeKind::Call
            || !(edge.context.starts_with("bound")
                || edge.context.ends_with("dispatch")
                || edge.context.contains("slice "))
        {
            continue;
        }
        let Some(context) = Context::decode(&edge.context) else {
            continue;
        };
        let mut allowed = None;
        let mut guard = None;
        let mut signature = *answer;
        let (name, projected) = match context.form {
            Form::Method { payload, name, .. } if payload.ends_with(" dispatch") => {
                guard = payload
                    .strip_prefix("ok ")
                    .and_then(|p| p.strip_suffix(" dispatch"))
                    .map(str::to_owned);
                if guard.is_none() {
                    continue;
                }
                (name, false)
            }
            Form::Method { payload, name, .. } if payload == "dispatch" => (name, false),
            Form::Method {
                local,
                producer,
                payload,
                name,
                ..
            } if signature.is_none() && !cfg::is_false(&context.cfg) => {
                let (scope, origin) = match local {
                    Some(binding) => (binding.scope, producer),
                    None => (context.scope, payload),
                };
                let Some(constant) = origin.strip_prefix("slice ") else {
                    continue;
                };
                let Some(slice) = slice_dispatch(index, edge, scope, constant, &name) else {
                    continue;
                };
                signature = Some(slice.signature);
                allowed = Some(slice);
                (name, false)
            }
            Form::Bound {
                projection, name, ..
            } if !projection.is_empty() => (name, true),
            _ => continue,
        };
        let sig = match signature {
            Some(id) => id,
            None => {
                let Some(ids) = possible.get(&(edge.src.as_str(), edge.line, projected)) else {
                    continue;
                };
                let [id] = ids.as_slice() else { continue };
                *id
            }
        };
        let Some(targets) = providers.get(&sig) else {
            continue;
        };
        let decl = &index.world.symbols[sig];
        if mvp_model::leaf(&decl.name) != name {
            continue;
        }
        for &Provider {
            id,
            owner,
            implementation: (file, scope),
        } in targets
        {
            if let Some(method) = &guard {
                let facts = &index.files[file].facts;
                if !facts.assocs.iter().any(|a| {
                    a.owner == scope
                        && a.name == *method
                        && a.cfg.is_empty()
                        && facts.outputs.iter().any(|(key, n)| {
                            n == method && key.strip_prefix("success ") == Some(&a.uid)
                        })
                }) {
                    continue;
                }
            }
            if let Some(slice) = &allowed
                && !slice.accepts(index, file, scope, owner)
            {
                continue;
            }
            results.push(CallHint {
                src: edge.src.clone(),
                dst: index.world.symbols[id].uid.clone(),
                line: edge.line,
                evidence: CallEvidence::TraitDispatch(decl.uid.clone()),
            });
        }
    }
    results
}

/// The trait declaration explains the call. A concrete impl may override
/// a default, so it must never inherit these sites for rename.
fn bound_hints(index: &Index<'_>, proven: &[Option<usize>]) -> Vec<mvp_model::CallHint> {
    index
        .world
        .edges
        .iter()
        .zip(proven)
        .filter_map(|(edge, answer)| {
            if answer.is_some()
                || edge.kind != EdgeKind::Call
                || !(edge.context.starts_with("bound") || edge.context.contains("bound "))
            {
                return None;
            }
            let context = Context::decode(&edge.context)?;
            let (scope, bound, projection, name) = match context.form {
                Form::Bound {
                    scope,
                    bound,
                    projection,
                    name,
                } => (scope, bound, projection, name),
                Form::Method { payload, name, .. } => {
                    let (scope, ty) = payload.strip_prefix("bound ")?.split_once(' ')?;
                    (scope.parse().ok()?, ty.to_owned(), String::new(), name)
                }
                _ => return None,
            };
            let caller = &index.world.symbols[*index.symbols.get(edge.src.as_str())?];
            let file = *index.by_path.get(caller.file.as_str())?;
            let module = index.sole_instance(file, scope)?;
            let cfg = cfg::union(&context.cfg, &index.tree.modules[module].cfg);
            if cfg::is_false(&cfg) {
                return None;
            }
            index.as_caller(cfg, || {
                let at = Pos {
                    file,
                    scope,
                    module,
                };
                let Res::Found(Def::Item(f, i)) =
                    index.path(at, std::slice::from_ref(&bound), Ns::Type, 0)
                else {
                    return None;
                };
                if !index.is_trait((f, i)) {
                    return None;
                }
                let (tr, label) = if projection.is_empty() {
                    ((f, i), bound)
                } else {
                    let facts = &index.files[f].facts;
                    let item = &facts.items[i as usize];
                    let key = format!("bound {} {projection}", item.uid);
                    let mut declared = facts.outputs.iter().filter(|(k, _)| k == &key);
                    let (_, ty) = declared.next()?;
                    if declared.next().is_some() {
                        return None;
                    }
                    let pos = Pos {
                        file: f,
                        scope: item.scope,
                        module: index.sole_instance(f, item.scope)?,
                    };
                    let Res::Found(Def::Item(g, j)) =
                        index.path(pos, std::slice::from_ref(ty), Ns::Type, 0)
                    else {
                        return None;
                    };
                    if f != g || !index.is_trait((g, j)) {
                        return None;
                    }
                    ((g, j), format!("{bound}::{projection}: {ty}"))
                };
                let Res::Found(Def::Assoc(f, a)) =
                    index.trait_item(tr, &name, projection.is_empty())
                else {
                    return None;
                };
                let super::AssocKind::Fn { receiver, .. } =
                    index.files[f].facts.assocs[a as usize].kind
                else {
                    return None;
                };
                if projection.is_empty() == (receiver == SelfKind::None) {
                    return None;
                }
                let id = index.symbol(Def::Assoc(f, a))?;
                Some(mvp_model::CallHint {
                    src: edge.src.clone(),
                    dst: index.world.symbols[id].uid.clone(),
                    line: edge.line,
                    evidence: mvp_model::CallEvidence::UniqueMethod(format!("trait bound {label}")),
                })
            })
        })
        .collect()
}

fn glob_hints(index: &Index<'_>, proven: &[Option<usize>]) -> Vec<mvp_model::CallHint> {
    index
        .world
        .edges
        .iter()
        .zip(proven)
        .filter(|(edge, answer)| {
            answer.is_none() && edge.kind == EdgeKind::Call && edge.context.starts_with("pathcall")
        })
        .filter_map(|(edge, _)| index.glob_hint(edge))
        .collect()
}

/// Use the same receiver rules in a declared crate and in a possible
/// layout. Defer fluent chains so older witnesses keep precedence.
fn method_hints(
    index: &Index<'_>,
    proven: &[Option<usize>],
    blocked: Vec<&Edge>,
    out: &mut Vec<mvp_model::CallHint>,
) -> Vec<mvp_model::CallHint> {
    // Remaining passes consider only methods visible in the index.
    index.method_probe.set(MethodProbe::VisibleOnly);
    if let Ok(found) = std::panic::catch_unwind(AssertUnwindSafe(|| macro_hints(index, blocked))) {
        out.extend(found);
    }
    if let Ok(found) = std::panic::catch_unwind(AssertUnwindSafe(|| index.local_hints(proven))) {
        out.extend(found);
    }
    let (stated, chains) =
        std::panic::catch_unwind(AssertUnwindSafe(|| index.stated_hints(proven, out)))
            .unwrap_or_default();
    out.extend(stated);
    if let Ok(found) = std::panic::catch_unwind(AssertUnwindSafe(|| index.pair_hints(proven, out)))
    {
        out.extend(found);
    }
    chains
}

/// A virtual workspace can contain files outside every package. A path
/// override or macro leaves those without a proven parent. Reuse the
/// ordinary resolver with one proposed layout after all direct decisions
/// are fixed. Require a single entry witness and preserve prior hints.
fn layout_hints(
    index: Index<'_>,
    proven: &[Option<usize>],
    prior: &[mvp_model::CallHint],
    deferred: &[mvp_model::CallHint],
) -> Vec<mvp_model::CallHint> {
    let mut hints = Vec::new();
    let complete = |mut layout: Index<'_>, out: &mut Vec<mvp_model::CallHint>| {
        // Preserve explanations from all earlier probes, including deferred chains.
        let mut functions = std::panic::catch_unwind(AssertUnwindSafe(|| {
            modules::siblings::function_hints(&layout, proven)
        }))
        .unwrap_or_default();
        if let Ok(imports) =
            std::panic::catch_unwind(AssertUnwindSafe(|| layout.imported_hints(proven)))
        {
            functions.extend(imports);
        }
        if !functions.is_empty() {
            // A fully qualified call in a test can already name its
            // library without relying on a particular test driver.
            use mvp_model::CallEvidence::{CrateRoot, SiblingRoots};
            let direct: HashSet<_> = functions
                .iter()
                .filter_map(|h| {
                    let CrateRoot(lib) = &h.evidence else {
                        return None;
                    };
                    Some((&h.src, h.line, &h.dst, lib))
                })
                .collect();
            for hint in out.iter_mut() {
                if let SiblingRoots(paths) = &hint.evidence
                    && let [root, lib] = paths.as_slice()
                    && direct.contains(&(&hint.src, hint.line, &hint.dst, lib))
                    && modules::siblings::auxiliary(root).is_some()
                {
                    hint.evidence = CrateRoot(lib.clone());
                }
            }
            let known: HashSet<_> = prior
                .iter()
                .chain(deferred)
                .chain(out.iter())
                .map(|h| (&h.src, h.line))
                .collect();
            functions.retain(|h| !known.contains(&(&h.src, h.line)));
            out.extend(functions);
        }
        let mut children =
            std::panic::catch_unwind(AssertUnwindSafe(|| literal_hints(&mut layout, proven)))
                .unwrap_or_default();
        if !children.is_empty() {
            let known: HashSet<_> = prior
                .iter()
                .chain(deferred)
                .chain(out.iter())
                .map(|h| (&h.src, h.line, &h.dst))
                .collect();
            children.retain(|h| !known.contains(&(&h.src, h.line, &h.dst)));
            out.extend(children);
        }
    };
    if index.tree.sibling_entries.is_empty() && index.tree.possible_entries.is_empty() {
        complete(index, &mut hints);
        return hints;
    }
    let Index {
        world, files, tree, ..
    } = index;
    let roots = tree.possible_entries;
    let others = tree.sibling_entries;
    if !roots.is_empty() {
        let layout = Index::from_files(world, files, &roots, false);
        hints = project_layout(&layout, &roots, proven, prior, deferred);
        if others.is_empty() {
            complete(layout, &mut hints);
        }
    }
    if !others.is_empty() {
        let layout = Index::from_files(world, Index::sources(world), &others, true);
        if !layout.siblings.is_empty() {
            let known: HashSet<_> = hints.iter().map(|h| (&h.src, h.line, &h.dst)).collect();
            let mut extra = project_layout(&layout, &others, proven, prior, deferred);
            extra.retain(|h| !known.contains(&(&h.src, h.line, &h.dst)));
            hints.extend(extra);
        }
        complete(layout, &mut hints);
    }
    hints
}

/// Rust Reference, "The path attribute". A file-level module declaration
/// can explain `super` and `crate` paths in an otherwise detached child.
/// Keep the ordinary lookup rules. Only the starting module changes.
fn literal_hints(index: &mut Index<'_>, proven: &[Option<usize>]) -> Vec<mvp_model::CallHint> {
    use mvp_model::{CallEvidence, CallHint};
    let positions = index.literal_positions();
    if positions.is_empty() {
        return vec![];
    }
    index.method_probe.set(MethodProbe::VisibleOnly);
    index
        .world
        .edges
        .iter()
        .zip(proven)
        .filter_map(|(edge, answer)| {
            if answer.is_some() || edge.kind != EdgeKind::Call {
                return None;
            }
            let src = *index.symbols.get(edge.src.as_str())?;
            let file = *index.by_path.get(index.world.symbols[src].file.as_str())?;
            let module = *positions.get(&file)?;
            let context = Context::decode(&edge.context)?;
            if *index.files[file].module_scope.get(context.scope as usize)? != 0 {
                return None;
            }
            let dst = index.decide_at(file, module, &context, edge.kind)?;
            let target = &index.world.symbols[dst];
            if !matches!(target.kind, SymbolKind::Function | SymbolKind::Method) {
                return None;
            }
            // Every file on the path back to the root must remain fresh.
            // SiblingRoots stores at most four distinct witnesses.
            let mut at = index.tree.modules[module].parent;
            let mut roots = Vec::new();
            while let Some(id) = at {
                let m = &index.tree.modules[id];
                let path = index.files[m.file].path;
                if roots.last().map(String::as_str) != Some(path) {
                    if roots.len() == 4 {
                        return None;
                    }
                    roots.push(path.to_owned());
                }
                at = m.parent;
            }
            roots.reverse();
            let evidence = if roots.len() == 1 {
                CallEvidence::CrateRoot(roots.pop()?)
            } else {
                CallEvidence::SiblingRoots(roots)
            };
            Some(CallHint {
                src: edge.src.clone(),
                dst: target.uid.clone(),
                line: edge.line,
                evidence,
            })
        })
        .collect()
}

fn tuple_constructors(index: &Index<'_>) -> HashSet<usize> {
    // Rust Reference, "Structs". A unit struct also binds a value,
    // but that value is not a tuple constructor. Use the item already
    // selected in the value namespace, including its disambiguator.
    let mut tuples = HashSet::default();
    for (file, source) in index.files.iter().enumerate() {
        for (i, item) in source.facts.items.iter().enumerate() {
            if matches!(item.kind, ItemKind::Struct { tuple: true, .. })
                && let Some(id) = index.symbol(Def::Item(file, i as u32))
            {
                tuples.insert(id);
            }
        }
    }
    tuples
}

fn project_layout(
    layout: &Index<'_>,
    roots: &[usize],
    proven: &[Option<usize>],
    prior: &[mvp_model::CallHint],
    deferred: &[mvp_model::CallHint],
) -> Vec<mvp_model::CallHint> {
    let world = layout.world;
    let sibling = !layout.siblings.is_empty();
    let root_of = |uid: &str| {
        let symbol = *layout.symbols.get(uid)?;
        let file = *layout.by_path.get(world.symbols[symbol].file.as_str())?;
        let module = layout.sole_instance(file, 0)?;
        let (krate, parent) = match layout.tree.modules[module].krate {
            Some(krate) => (krate, None),
            None if !sibling => return None,
            None => {
                let parent = layout.tree.literal_parent(file)?;
                let at = layout.sole_instance(parent, 0)?;
                (layout.tree.modules[at].krate?, Some(parent))
            }
        };
        let root = layout.tree.modules[layout.tree.crates[krate].root].file;
        Some((root, parent))
    };
    let entry = |uid: &str| root_of(uid).filter(|(root, _)| roots.binary_search(root).is_ok());
    let evidence = |(root, parent): (usize, Option<usize>), uid: &str, strict: bool| {
        let path = |i: usize| layout.files[i].path.to_owned();
        if !sibling {
            return (strict || entry(uid) == Some((root, None)))
                .then(|| mvp_model::CallEvidence::CrateRoot(path(root)));
        }
        let (lib, None) = root_of(uid)? else {
            return None;
        };
        let via = layout.siblings.get(&(root, lib))?;
        let mut paths = vec![path(root)];
        if let Some(p) = parent.filter(|p| *p != root) {
            paths.push(path(p));
        }
        if let Some(mid) = via {
            paths.push(path(*mid));
        }
        paths.push(path(lib));
        Some(mvp_model::CallEvidence::SiblingRoots(paths))
    };
    let tuples = tuple_constructors(layout);
    let mut known: HashSet<_> = prior.iter().map(|h| (&h.src, h.line, &h.dst)).collect();
    if sibling {
        known.extend(deferred.iter().map(|h| (&h.src, h.line, &h.dst)));
    }
    let mut answers = proven.to_vec();
    let mut blocked = Vec::new();
    let mut hints = Vec::new();
    for (edge, answer) in world.edges.iter().zip(&mut answers) {
        if answer.is_some() || edge.kind != EdgeKind::Call {
            continue;
        }
        let Some(root) = entry(&edge.src) else {
            continue;
        };
        *answer = layout.decide(edge);
        let probe = layout.method_probe.replace(MethodProbe::Strict);
        if let Some(dst) = *answer {
            let target = &world.symbols[dst];
            // The sibling layout can be the only one that instantiates
            // this crate. A resolved self call within it needs just the
            // local entry, even if other calls import a sibling library.
            let local = sibling
                && root.1.is_none()
                && target.kind == SymbolKind::Method
                && edge.target.strip_prefix("self.") == Some(mvp_model::leaf(&target.name))
                && entry(&target.uid) == Some(root);
            let route = || {
                if local {
                    Some(mvp_model::CallEvidence::CrateRoot(
                        layout.files[root.0].path.to_owned(),
                    ))
                } else {
                    evidence(root, &target.uid, true)
                }
            };
            if (matches!(target.kind, SymbolKind::Function | SymbolKind::Method)
                || tuples.contains(&dst))
                && let Some(evidence) = route()
                && known.insert((&edge.src, edge.line, &target.uid))
            {
                hints.push(mvp_model::CallHint {
                    src: edge.src.clone(),
                    dst: target.uid.clone(),
                    line: edge.line,
                    evidence,
                });
            }
        } else if matches!(probe, MethodProbe::Withheld) {
            blocked.push(edge);
        }
    }

    // Only the proposed root can explain a new link. Require it to
    // reach both endpoints before forwarding a method suggestion.
    let mut methods = if sibling {
        glob_hints(layout, &answers)
    } else {
        Vec::new()
    };
    methods.extend(bound_hints(layout, &answers));
    let chains = method_hints(layout, &answers, blocked, &mut methods);
    // Keep an existing chain explanation even when the inferred root
    // provides another way to reach the same method.
    known.extend(deferred.iter().map(|h| (&h.src, h.line, &h.dst)));
    for hint in methods.iter().chain(&chains) {
        let Some(root) = entry(&hint.src) else {
            continue;
        };
        if let Some(evidence) = evidence(root, &hint.dst, false)
            && known.insert((&hint.src, hint.line, &hint.dst))
        {
            hints.push(mvp_model::CallHint {
                src: hint.src.clone(),
                dst: hint.dst.clone(),
                line: hint.line,
                evidence,
            });
        }
    }
    // Rust Reference, "Crates and source files". One inferred root must
    // explain the call, the declaration and its provider together. Never
    // infer dispatch across an additional guess about sibling dependencies.
    if !sibling {
        let dispatch = dispatch_hints(layout, &answers, &methods);
        for hint in &dispatch {
            let mvp_model::CallEvidence::TraitDispatch(method) = &hint.evidence else {
                continue;
            };
            let Some((root, None)) = entry(&hint.src) else {
                continue;
            };
            if entry(method) == Some((root, None))
                && entry(&hint.dst) == Some((root, None))
                && known.insert((&hint.src, hint.line, &hint.dst))
            {
                hints.push(mvp_model::CallHint {
                    evidence: mvp_model::CallEvidence::RootedTrait {
                        method: method.clone(),
                        root: layout.files[root].path.to_owned(),
                    },
                    ..hint.clone()
                });
            }
        }
    }
    hints
}

// Cargo Book, "Integration Tests". A flat test file can also be
// declared by a suite next to it. Only the explicit module tree can
// explain a constructor imported from another child of that suite.
fn test_constructor<'a>(
    index: &'a Index<'_>,
    choices: &[(ModId, Option<usize>)],
    tuples: &HashSet<usize>,
) -> Option<(&'a str, &'a str)> {
    let (&[(child, Some(dst)), (standalone, None)] | &[(standalone, None), (child, Some(dst))]) =
        choices
    else {
        return None;
    };
    if !tuples.contains(&dst) {
        return None;
    }
    let tree = &index.tree;
    let suite = &tree.crates[tree.modules[child].krate?];
    let single = &tree.crates[tree.modules[standalone].krate?];
    let target = &index.world.symbols[dst];
    let file = *index.by_path.get(target.file.as_str())?;
    if single.target != modules::Target::Test
        || suite.target != modules::Target::Test
        || single.root != standalone
        || tree.modules[child].parent != Some(suite.root)
        || !index
            .instances(file, 0)
            .iter()
            .any(|&m| tree.modules[m].parent == Some(suite.root))
    {
        return None;
    }
    Some((&target.uid, index.files[tree.modules[suite.root].file].path))
}

/// Rust Reference, "Modules". A source file may be the root of one crate
/// and a child of another. For ordinary methods and free functions,
/// require every instance to resolve with at least two distinct answers.
fn entry_hints(index: &Index<'_>, proven: &[Option<usize>]) -> Vec<mvp_model::CallHint> {
    let shared: HashSet<_> = index
        .tree
        .at
        .iter()
        .filter(|(_, instances)| instances.len() > 1)
        .map(|(&(file, _), _)| index.files[file].path)
        .collect();
    let mut hints = Vec::new();
    if shared.is_empty() {
        return hints;
    }
    let tuples = tuple_constructors(index);
    for (edge, answer) in index.world.edges.iter().zip(proven) {
        if edge.kind != EdgeKind::Call || answer.is_some() {
            continue;
        }
        let Some(&src) = index.symbols.get(edge.src.as_str()) else {
            continue;
        };
        if !shared.contains(index.world.symbols[src].file.as_str()) {
            continue;
        }
        let Some(choices) = index.decisions(edge) else {
            continue;
        };
        let choices = choices.collect::<Vec<_>>();
        if let Some((dst, root)) = test_constructor(index, &choices, &tuples) {
            hints.push(mvp_model::CallHint {
                src: edge.src.clone(),
                dst: dst.to_owned(),
                line: edge.line,
                evidence: mvp_model::CallEvidence::CrateRoot(root.to_owned()),
            });
            continue;
        }
        let witnesses = choices
            .into_iter()
            .map(|(module, dst)| {
                let target = &index.world.symbols[dst?];
                if !matches!(target.kind, SymbolKind::Function | SymbolKind::Method) {
                    return None;
                }
                let krate = index.tree.modules[module].krate?;
                let root = index.tree.crates[krate].root;
                let path = index.files[index.tree.modules[root].file].path;
                Some((&target.uid, path))
            })
            .collect::<Option<Vec<_>>>();
        let Some(rows) = witnesses else { continue };
        if rows.windows(2).any(|w| w[0].0 != w[1].0) {
            hints.extend(rows.into_iter().map(|(dst, entry)| mvp_model::CallHint {
                src: edge.src.clone(),
                dst: dst.clone(),
                line: edge.line,
                evidence: mvp_model::CallEvidence::CrateRoot(entry.to_owned()),
            }));
        }
    }
    hints
}

/// Rust Reference, "Method-call expressions" and "Derive macros". Item
/// macros and derives can introduce an earlier method. Retry only withheld
/// calls after all strict decisions are fixed. Keep local macro marks,
/// visibility, receiver and ambiguity checks.
fn macro_hints(index: &Index<'_>, blocked: Vec<&Edge>) -> Vec<mvp_model::CallHint> {
    let mut hints = Vec::new();
    for edge in blocked {
        // The self-specific projection handles borrow order, conditional
        // definitions and trait overrides. Never bypass its exclusions.
        if edge
            .target
            .rsplit_once('.')
            .is_some_and(|(r, _)| r == "self")
        {
            continue;
        }
        if let Some(dst) = index.decide(edge)
            && index.world.symbols[dst].kind == SymbolKind::Method
        {
            hints.push(mvp_model::CallHint {
                src: edge.src.clone(),
                dst: index.world.symbols[dst].uid.clone(),
                line: edge.line,
                evidence: mvp_model::CallEvidence::Macro,
            });
        }
    }
    hints
}

/// During strict lookup, remember whether a macro blocked the current site.
/// Only the separate hints pass may probe visible methods in that case.
#[derive(Clone, Copy)]
pub(super) enum MethodProbe {
    Strict,
    Withheld,
    VisibleOnly,
}

/// Past this many nested steps (a `use` resolved through another, a glob
/// through a glob, an alias through an alias) a name is unresolved.
pub const DEPTH: u32 = 32;

/// A name's namespace in Rust.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ns {
    Type,
    Value,
    Macro,
}

/// What a name or a path resolves to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Def {
    /// An item: (file, item).
    Item(usize, u32),
    /// An enum variant: (file, variant).
    Variant(usize, u32),
    /// An associated function or constant: (file, assoc).
    Assoc(usize, u32),
    Module(ModId),
}

/// The outcome of a lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Res {
    Found(Def),
    /// Bound to something outside the workspace, or to nothing the scope
    /// holds (the prelude, a dependency).
    External,
    /// Not bound here: the search goes on outward.
    Absent,
    /// Bound, but the rules cannot prove to what.
    Unknown,
}

impl Res {
    /// One answer from the candidates of one scope: a single target, or
    /// unknown when they disagree.
    pub fn combine(results: impl IntoIterator<Item = Res>) -> Res {
        let mut found = None;
        let mut external = false;
        for result in results {
            match result {
                Res::Unknown => return Res::Unknown,
                Res::Absent => {}
                Res::External => external = true,
                Res::Found(def) => {
                    if found.is_some_and(|f| f != def) {
                        return Res::Unknown;
                    }
                    found = Some(def);
                }
            }
        }
        match (found, external) {
            (Some(_), true) => Res::Unknown,
            (Some(def), false) => Res::Found(def),
            (None, true) => Res::External,
            (None, false) => Res::Absent,
        }
    }
}

/// Where a lookup starts: a scope of a file, as a module of one crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pos {
    pub file: usize,
    pub scope: u32,
    pub module: ModId,
}

/// A name a scope binds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    Item(u32),
    Use(u32),
}

/// One source file's facts with the tables lookups read.
pub struct SourceFile<'w> {
    pub path: &'w str,
    pub facts: Facts,
    /// The module scope of each scope (itself for a module or the file).
    pub module_scope: Vec<u32>,
    /// Scope → name → the items and `use`s binding it.
    pub names: HashMap<u32, HashMap<String, Vec<Entry>>>,
    /// Scope → its glob `use`s.
    pub globs: HashMap<u32, Vec<u32>>,
    /// Scope → every `use` leaf naming an item, `as _` included: what
    /// brings a trait into scope.
    pub named_uses: HashMap<u32, Vec<u32>>,
    /// Impl or trait scope → name → its associated items.
    pub assocs: HashMap<u32, HashMap<String, Vec<u32>>>,
    /// Enum item → name → its variants (two under different `#[cfg]`s).
    pub variants: HashMap<u32, HashMap<String, Vec<u32>>>,
    /// Trait item → its scope.
    pub trait_scope: HashMap<u32, u32>,
    /// Inline module scope → its `mod` item.
    pub module_item: HashMap<u32, u32>,
    /// Module scope → the `mod` and `macro_rules!` items declared in it or
    /// in its blocks: what the module tree reads.
    pub declarations: HashMap<u32, Vec<u32>>,
}

impl<'w> SourceFile<'w> {
    // Rust Reference, "Path qualifiers". A standalone file cannot
    // supply crate::sibling::item without a binding for sibling.
    // A glob or another import could supply it. The import being
    // checked cannot bootstrap itself (use crate::push::push).
    pub(super) fn missing_root_name(&self, path: &[String], importing: Option<usize>) -> bool {
        let [root, name, _, ..] = path else {
            return false;
        };
        root == "crate"
            && !matches!(name.as_str(), "core" | "std")
            && !self.globs.contains_key(&0)
            && self
                .names
                .get(&0)
                .and_then(|names| names.get(name))
                .is_none_or(|entries| {
                    entries
                        .iter()
                        .all(|e| matches!(e, Entry::Use(i) if Some(*i as usize) == importing))
                })
    }

    fn new(path: &'w str, facts: Facts) -> SourceFile<'w> {
        let mut module_scope = Vec::with_capacity(facts.scopes.len());
        let mut trait_scope = HashMap::default();
        let mut module_item = HashMap::default();
        for (index, scope) in facts.scopes.iter().enumerate() {
            let own = index as u32;
            let module = match (&scope.kind, scope.parent) {
                (ScopeKind::File | ScopeKind::Module { .. }, _) | (_, None) => own,
                (_, Some(parent)) => module_scope.get(parent as usize).copied().unwrap_or(0),
            };
            module_scope.push(module);
            match scope.kind {
                ScopeKind::Trait { item } => {
                    trait_scope.insert(item, own);
                }
                ScopeKind::Module { item } => {
                    module_item.insert(own, item);
                }
                _ => {}
            }
        }
        let mut names: HashMap<u32, HashMap<String, Vec<Entry>>> = HashMap::default();
        let mut declarations: HashMap<u32, Vec<u32>> = HashMap::default();
        // What a provably false `#[cfg]` removes is absent for resolution
        // (F2): it binds no name, provides no associated item or variant.
        for (index, item) in facts.items.iter().enumerate() {
            if cfg::is_false(&item.cfg) {
                continue;
            }
            if matches!(item.kind, ItemKind::Module { .. } | ItemKind::Macro { .. })
                && let Some(module) = module_scope.get(item.scope as usize)
            {
                declarations.entry(*module).or_default().push(index as u32);
            }
            names
                .entry(item.scope)
                .or_default()
                .entry(item.name.clone())
                .or_default()
                .push(Entry::Item(index as u32));
        }
        let mut globs: HashMap<u32, Vec<u32>> = HashMap::default();
        let mut named_uses: HashMap<u32, Vec<u32>> = HashMap::default();
        for (index, leaf) in facts.uses.iter().enumerate() {
            if cfg::is_false(&leaf.cfg) {
                continue;
            }
            if leaf.leaf == super::Leaf::Name {
                named_uses.entry(leaf.scope).or_default().push(index as u32);
            }
            match (&leaf.local, leaf.leaf) {
                (_, super::Leaf::Glob) => globs.entry(leaf.scope).or_default().push(index as u32),
                (Some(local), _) => names
                    .entry(leaf.scope)
                    .or_default()
                    .entry(local.clone())
                    .or_default()
                    .push(Entry::Use(index as u32)),
                (None, _) => {}
            }
        }
        let mut assocs: HashMap<u32, HashMap<String, Vec<u32>>> = HashMap::default();
        for (index, assoc) in facts.assocs.iter().enumerate() {
            if cfg::is_false(&assoc.cfg) {
                continue;
            }
            assocs
                .entry(assoc.owner)
                .or_default()
                .entry(assoc.name.clone())
                .or_default()
                .push(index as u32);
        }
        let mut variants: HashMap<u32, HashMap<String, Vec<u32>>> = HashMap::default();
        for (index, variant) in facts.variants.iter().enumerate() {
            if cfg::is_false(&variant.cfg) {
                continue;
            }
            variants
                .entry(variant.item)
                .or_default()
                .entry(variant.name.clone())
                .or_default()
                .push(index as u32);
        }
        SourceFile {
            path,
            facts,
            module_scope,
            names,
            globs,
            named_uses,
            assocs,
            variants,
            trait_scope,
            module_item,
            declarations,
        }
    }

    /// The `mod` and `macro_rules!` items of a module scope.
    pub fn declared_in(&self, module: u32) -> &[u32] {
        self.declarations.get(&module).map_or(&[], Vec::as_slice)
    }

    /// The associated items of `owner` named `name`.
    pub fn assocs_named(&self, owner: u32, name: &str) -> &[u32] {
        self.assocs
            .get(&owner)
            .and_then(|by_name| by_name.get(name))
            .map_or(&[], Vec::as_slice)
    }

    pub fn item_kind(&self, item: u32) -> Option<&ItemKind> {
        self.facts.items.get(item as usize).map(|i| &i.kind)
    }
}

/// A workspace trait asked about at a position: (module, file, scope,
/// trait file, trait item).
pub type TraitAt = (ModId, usize, u32, usize, u32);

/// An impl block attached to the type it implements.
#[derive(Clone, Copy, Debug)]
pub struct Impl {
    pub file: usize,
    pub scope: u32,
    pub trait_of: TraitOf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraitOf {
    Inherent,
    /// A trait of the workspace: (file, item).
    Workspace(usize, u32),
    /// A trait of the std prelude of every edition (`Clone`, `Iterator`,
    /// `From`), named so or by its std path: in scope everywhere.
    Prelude,
    /// A trait outside the workspace, or one the rules cannot name.
    Other,
}

/// Everything resolution reads for one module layout.
pub struct Index<'w> {
    pub world: &'w World<'w>,
    pub files: Vec<SourceFile<'w>>,
    pub by_path: HashMap<&'w str, usize>,
    pub symbols: HashMap<&'w str, usize>,
    pub tree: Tree,
    siblings: modules::siblings::Links,
    /// Type item → the impls of that type (by value, not `impl … for &T`).
    pub impls: HashMap<(usize, u32), Vec<Impl>>,
    /// Type item → its impls by the names of their associated items: a
    /// probe looks a name up once, not once per impl.
    pub impl_assocs: HashMap<(usize, u32), NamedImpls>,
    /// Type item → the names of the associated items its `impl … for &T`
    /// blocks provide, whose receivers the probe does not place.
    pub by_ref: HashMap<(usize, u32), HashSet<String>>,
    /// (type item, `&mut`) → its `impl … for &T` or `&mut T` blocks, which
    /// `<&T as Tr>::f` names (D20).
    pub ref_impls: HashMap<((usize, u32), bool), Vec<Impl>>,
    /// Method names some blanket impl (`impl<T> Tr for T`) provides, with
    /// how each takes `self`.
    pub blanket: HashMap<String, Vec<SelfKind>>,
    /// Method names some impl on `Box`, `Rc` or `Arc` provides.
    pub pointer_methods: HashSet<String>,
    /// The names of the associated items of impls the rules cannot attach
    /// to one type (D18): any type may have them.
    pub unplaced: HashSet<String>,
    /// The arguments an attached impl, by (file, scope), is for, where they
    /// differ from those written on its self type: each parameter read
    /// against the bounds its type declares (`args::Index::effective_args`),
    /// and an alias's definition in place of the alias (D43).
    pub effective: HashMap<(usize, u32), Effective>,
    /// The types an impl on an alias the rules cannot expand exactly is
    /// for, not attached: every probe on them is unresolved (D43, D20).
    pub aliased: HashSet<(usize, u32)>,
    /// The crates whose method probes are unresolved: a macro invoked
    /// where items go, or a derive or attribute macro of the workspace,
    /// counts in a crate compiled into them (D23).
    pub macro_crates: HashSet<Option<usize>>,
    pub(super) method_probe: Cell<MethodProbe>,
    /// Whether a workspace trait is in scope where it was asked about, for
    /// a caller.
    pub in_scope: RefCell<HashMap<(TraitAt, u32), InScope>>,
    /// `use` bindings already resolved, by (module, file, use, namespace)
    /// and caller.
    pub memo: RefCell<HashMap<(UseAt, u32), Res>>,
    /// `use` bindings being resolved, with their caller: met again, they
    /// bind nothing.
    pub resolving: RefCell<HashSet<(UseAt, u32)>>,
    /// Each file's `#[cfg]` conjuncts from the `mod` declarations leading
    /// to it, every crate compiling it together.
    pub file_cfg: Vec<Vec<String>>,
    /// The `#[cfg]` conjuncts the code being resolved carries (sorted):
    /// the site's and its module's, or an impl's while it is attached
    /// (F2); and their number among the callers met, for the memos.
    pub caller: RefCell<(Vec<String>, u32)>,
    pub callers: RefCell<HashMap<Vec<String>, u32>>,
    /// Set when what is being resolved read a binding or a module with
    /// `#[cfg]` conjuncts: only then does its answer depend on the caller,
    /// and only then is it memoized for that caller alone.
    pub sensitive: Cell<bool>,
    /// Set when a glob stage the caller's `#[cfg]`s told apart is met in a
    /// glob walk, for the walk's first stage to ask again (`globs`).
    pub told_globs: Cell<bool>,
    /// The first stage of a glob walk as every caller answers it, by
    /// (file, scope, module, namespace, importer, depth) and name, with
    /// whether it read a `#[cfg]` (`globs`).
    pub every_globs: RefCell<HashMap<GlobsAt, ByName>>,
    /// What an argument's text proves it is where it is read, by (file,
    /// scope, module) and caller, then text (`Index::arg_type`).
    pub arg_types: RefCell<HashMap<(ArgAt, u32), ArgTypes>>,
}

/// The memo key's caller for an answer no caller changes.
pub const ANY_CALLER: u32 = u32::MAX;

/// The caller that carries every `#[cfg]` conjunct ([`Index::as_every_caller`]).
const EVERY_CALLER: u32 = u32::MAX - 1;

/// Name → the impls of a type with associated items of that name, by
/// their index in [`Index::impls`], in order, with those items.
pub type NamedImpls = HashMap<String, Vec<(usize, Vec<u32>)>>;

/// A `use` binding asked about: (module, file, use, namespace).
pub type UseAt = (ModId, usize, u32, Ns);

/// A glob stage asked about: (file, scope, module, namespace, importer,
/// depth).
pub type GlobsAt = (usize, u32, ModId, Ns, ModId, u32);

/// Where an argument is read: (file, scope, module).
pub type ArgAt = (usize, u32, ModId);

/// Name → an answer, with whether it read a `#[cfg]`.
pub type ByName = HashMap<String, (Pick, bool)>;

/// Whether a trait is in scope at a position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InScope {
    No,
    Yes,
    /// Only where a `#[cfg]` the caller does not carry holds.
    Conditional,
}

/// What one stage of a lookup binds: its answer, and whether that binding
/// may be absent where the caller exists, under a `#[cfg]` the caller
/// does not carry (F2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pick {
    pub res: Res,
    pub conditional: bool,
}

impl Pick {
    pub const ABSENT: Pick = Pick {
        res: Res::Absent,
        conditional: false,
    };

    /// One answer from the candidates of one stage, each with whether it
    /// is conditional: the unconditional ones when there are any (a
    /// conditional one beside them would be a second definition wherever it
    /// exists, which rustc rejects: E0428, E0592, E0659, E0034), else the
    /// conditional ones, which unknown variants (`unix`, `windows`) leave
    /// ambiguous.
    pub fn of(candidates: impl IntoIterator<Item = (Res, bool)>) -> Pick {
        Pick::told(candidates).0
    }

    /// [`Pick::of`]'s answer, and whether the caller's `#[cfg]`s told the
    /// candidates apart: an unconditional one beside a conditional one.
    pub fn told(candidates: impl IntoIterator<Item = (Res, bool)>) -> (Pick, bool) {
        let mut sure = Res::Absent;
        let mut maybe = Res::Absent;
        for (res, conditional) in candidates {
            let side = if conditional { &mut maybe } else { &mut sure };
            *side = Res::combine([*side, res]);
        }
        if sure != Res::Absent {
            let pick = Pick {
                res: sure,
                conditional: false,
            };
            return (pick, maybe != Res::Absent);
        }
        let pick = Pick {
            res: maybe,
            conditional: maybe != Res::Absent,
        };
        (pick, false)
    }

    /// The answer when nothing else can take a conditional binding's place
    /// (`others` false), else unknown.
    pub fn alone(self, others: bool) -> Res {
        match self.res {
            Res::Found(_) if self.conditional && others => Res::Unknown,
            res => res,
        }
    }
}

impl<'w> Index<'w> {
    pub fn build(world: &'w World<'w>) -> Index<'w> {
        Self::from_files(world, Self::sources(world), &[], false)
    }

    fn sources(world: &'w World<'w>) -> Vec<SourceFile<'w>> {
        world
            .files
            .iter()
            .filter(|(path, _)| path.ends_with(".rs"))
            .map(|(path, facts)| SourceFile::new(path, Facts::decode(facts)))
            .collect()
    }

    fn from_files(
        world: &'w World<'w>,
        files: Vec<SourceFile<'w>>,
        possible: &[usize],
        siblings: bool,
    ) -> Index<'w> {
        let mut manifests = Vec::new();
        let mut declared = Vec::new();
        for (path, facts) in world.files {
            if super::manifest::is_manifest(path) {
                manifests.push((path.as_str(), Manifest::decode_package(facts)));
                declared.push(facts.as_str());
            }
        }
        // A package's dependencies are read as they are wired, one
        // package at a time: a workspace may declare many.
        let tree = modules::build(&files, &manifests, possible, |m, each| {
            Manifest::each_dependency(declared[m], each)
        });
        let mut index = Index {
            siblings: HashMap::default(),
            world,
            by_path: files.iter().enumerate().map(|(i, f)| (f.path, i)).collect(),
            files,
            symbols: world
                .symbols
                .iter()
                .enumerate()
                .map(|(i, s)| (s.uid.as_str(), i))
                .collect(),
            tree,
            impls: HashMap::default(),
            impl_assocs: HashMap::default(),
            by_ref: HashMap::default(),
            ref_impls: HashMap::default(),
            blanket: HashMap::default(),
            pointer_methods: HashSet::default(),
            unplaced: HashSet::default(),
            effective: HashMap::default(),
            aliased: HashSet::default(),
            macro_crates: HashSet::default(),
            method_probe: Cell::new(MethodProbe::Strict),
            in_scope: RefCell::new(HashMap::default()),
            memo: RefCell::new(HashMap::default()),
            resolving: RefCell::new(HashSet::default()),
            file_cfg: Vec::new(),
            caller: RefCell::new((Vec::new(), 0)),
            callers: RefCell::new(HashMap::from_iter([(Vec::new(), 0)])),
            sensitive: Cell::new(false),
            told_globs: Cell::new(false),
            every_globs: RefCell::new(HashMap::default()),
            arg_types: RefCell::new(HashMap::default()),
        };
        index.file_cfg = (0..index.files.len())
            .map(|file| {
                index.instances(file, 0).iter().fold(Vec::new(), |all, m| {
                    cfg::union(&all, &index.tree.modules[*m].cfg)
                })
            })
            .collect();
        if siblings {
            index.siblings = modules::siblings::wire(&mut index, possible);
        }
        index.read_macros();
        index.attach_impls();
        index
    }

    /// Runs `f` with `caller` as the conjuncts of the code being resolved.
    pub fn as_caller<R>(&self, caller: Vec<String>, f: impl FnOnce() -> R) -> R {
        let known = if caller.is_empty() {
            Some(0)
        } else {
            self.callers.borrow().get(&caller).copied()
        };
        let id = known.unwrap_or_else(|| {
            let mut callers = self.callers.borrow_mut();
            let next = callers.len() as u32;
            callers.insert(caller.clone(), next);
            next
        });
        let saved = self.caller.replace((caller, id));
        let out = f();
        self.caller.replace(saved);
        out
    }

    /// Runs `f` as code that carries every `#[cfg]` conjunct: no binding
    /// is conditional, so two bindings of one name are ambiguous, as they
    /// are where `#[cfg]`s are not read.
    pub fn as_every_caller<R>(&self, f: impl FnOnce() -> R) -> R {
        let saved = self.caller.replace((Vec::new(), EVERY_CALLER));
        let out = f();
        self.caller.replace(saved);
        out
    }

    /// `answer`, where the caller's `#[cfg]`s told its candidates apart
    /// (`told`: an unconditional one beside a conditional one), only when
    /// `again`, asked as every caller, gives it too; else unknown (F2): a
    /// macro the rules do not read, a statement's, an attribute's or a
    /// derive's, may write a candidate between the site and them, which
    /// rustc takes, and the one the site's `#[cfg]`s pick is then no
    /// answer.
    pub fn untold(&self, answer: Res, told: bool, again: impl FnOnce() -> Res) -> Res {
        if !told
            || answer == Res::Unknown
            || self.caller_id() == EVERY_CALLER
            || self.as_every_caller(again) == answer
        {
            return answer;
        }
        Res::Unknown
    }

    /// `answer`, unless the caller's `#[cfg]`s told its candidates apart
    /// (`told`); then unknown (F2), for the reason [`Index::untold`] gives.
    /// A method probe is not asked again as every caller, which would
    /// compute its candidates twice (probe-reask-doubles-candidates): its
    /// told candidates are two at one step, where main abstains too.
    pub fn told_apart(&self, answer: Res, told: bool) -> Res {
        if told && self.caller_id() != EVERY_CALLER {
            return Res::Unknown;
        }
        answer
    }

    /// The number of the current caller, for the memos.
    pub fn caller_id(&self) -> u32 {
        self.caller.borrow().1
    }

    /// Runs `f`, telling whether what it read depends on the caller.
    pub fn tracking<R>(&self, f: impl FnOnce() -> R) -> (R, bool) {
        let outer = self.sensitive.replace(false);
        let out = f();
        let touched = self.sensitive.get();
        self.sensitive.set(outer || touched);
        (out, touched)
    }

    /// A memoized answer for any caller, else for the current one (which
    /// makes what reads it depend on the caller too).
    pub fn recall<K: Copy + Eq + std::hash::Hash, V: Copy>(
        &self,
        memo: &RefCell<HashMap<(K, u32), V>>,
        key: K,
    ) -> Option<V> {
        let memo = memo.borrow();
        if let Some(found) = memo.get(&(key, ANY_CALLER)) {
            return Some(*found);
        }
        let found = memo.get(&(key, self.caller_id())).copied();
        if found.is_some() {
            self.sensitive.set(true);
        }
        found
    }

    /// Memoizes an answer for any caller when computing it read nothing
    /// that depends on the caller.
    pub fn remember<K: Eq + std::hash::Hash, V>(
        &self,
        memo: &RefCell<HashMap<(K, u32), V>>,
        key: K,
        touched: bool,
        value: V,
    ) {
        let caller = if touched {
            self.caller_id()
        } else {
            ANY_CALLER
        };
        memo.borrow_mut().insert((key, caller), value);
    }

    /// Whether a binding carrying `cfg`, in a file or module whose `mod`
    /// declarations carry `chain`, may be absent where the current caller
    /// exists: it carries a conjunct the caller does not (F2).
    pub fn conditional(&self, cfg: &[String], chain: &[String]) -> bool {
        if cfg.is_empty() && chain.is_empty() {
            return false;
        }
        self.sensitive.set(true);
        let caller = self.caller.borrow();
        caller.1 != EVERY_CALLER
            && !(cfg::carried_by(cfg, &caller.0) && cfg::carried_by(chain, &caller.0))
    }

    /// The module instances of a scope of `file`.
    pub fn instances(&self, file: usize, scope: u32) -> &[ModId] {
        let module_scope = self.files[file]
            .module_scope
            .get(scope as usize)
            .copied()
            .unwrap_or(0);
        self.tree
            .at
            .get(&(file, module_scope))
            .map_or(&[], Vec::as_slice)
    }

    /// The one module instance of a scope, when only one crate compiles it.
    pub fn sole_instance(&self, file: usize, scope: u32) -> Option<ModId> {
        match self.instances(file, scope) {
            [module] => Some(*module),
            _ => None,
        }
    }

    /// Rust Reference, "Extern prelude" and "Glob imports". A wildcard can
    /// bring a module into scope ahead of a dependency. When the wildcard is
    /// external, we cannot read it. Show the crate path only as a possibility.
    fn glob_hint(&self, edge: &Edge) -> Option<mvp_model::CallHint> {
        let Context {
            scope,
            cfg,
            form: Form::PathCall { path, .. },
        } = Context::decode(&edge.context)?
        else {
            return None;
        };
        let [name, _, ..] = path.as_slice() else {
            return None;
        };
        let src = *self.symbols.get(edge.src.as_str())?;
        let file = *self.by_path.get(self.world.symbols[src].file.as_str())?;
        let module = self.sole_instance(file, scope)?;
        let pos = Pos {
            file,
            scope,
            module,
        };
        let caller = cfg::union(&cfg, &self.tree.modules[module].cfg);
        if cfg::is_false(&caller) {
            return None;
        }
        let dst = self.as_caller(caller, || {
            // Import lookup may pass an unknown glob only at the first
            // segment. Require it to reach the crate in the extern prelude.
            let krate = self.extern_crate(module, name);
            if !matches!(krate, Res::Found(Def::Module(_)))
                || !self.single_external_glob(pos, !self.siblings.is_empty())
                || self.lookup(pos, name, Ns::Type, 1, false) != Res::Unknown
                || self.lookup(pos, name, Ns::Type, 1, true) != krate
            {
                return None;
            }
            let Res::Found(target) = self.use_path(pos, &path, Ns::Value, 0) else {
                return None;
            };
            self.symbol(target)
        })?;
        let target = &self.world.symbols[dst];
        (target.kind == SymbolKind::Function).then(|| mvp_model::CallHint {
            src: edge.src.clone(),
            dst: target.uid.clone(),
            line: edge.line,
            evidence: mvp_model::CallEvidence::ExternPrelude(name.clone()),
        })
    }

    /// The target of one site, or `None` when the rules cannot prove one.
    pub fn decide(&self, edge: &Edge) -> Option<usize> {
        let mut choices = self.decisions(edge)?;
        let first = choices.next()?.1?;
        choices.all(|(_, dst)| dst == Some(first)).then_some(first)
    }

    fn decisions(&self, edge: &Edge) -> Option<impl Iterator<Item = (ModId, Option<usize>)>> {
        let src = *self.symbols.get(edge.src.as_str())?;
        let file = *self.by_path.get(self.world.symbols[src].file.as_str())?;
        let context = Context::decode(&edge.context)?;
        if context.scope as usize >= self.files[file].facts.scopes.len() {
            return None;
        }
        let instances = self.instances(file, context.scope);
        let needs_parent = instances.len() > 1
            && matches!(&context.form, Form::Path(path) | Form::PathCall{path,..}
                if self.files[file].missing_root_name(path, None));
        Some(
            instances
                .iter()
                .copied()
                .filter(move |&m| !needs_parent || self.tree.modules[m].krate.is_some())
                .map(move |module| (module, self.decide_at(file, module, &context, edge.kind))),
        )
    }

    /// The site's own conjuncts and its module's apply equally to projected
    /// callers and to strict answers.
    fn decide_at(
        &self,
        file: usize,
        module: ModId,
        context: &Context,
        kind: EdgeKind,
    ) -> Option<usize> {
        let pos = Pos {
            file,
            scope: context.scope,
            module,
        };
        let chain = &self.tree.modules[module].cfg;
        let caller = if chain.is_empty() {
            context.cfg.clone()
        } else {
            cfg::union(&context.cfg, chain)
        };
        if cfg::is_false(&caller) {
            return None;
        }
        self.as_caller(caller, || self.decide_in(pos, &context.form, kind))
    }

    fn decide_in(&self, pos: Pos, form: &Form, kind: EdgeKind) -> Option<usize> {
        let res = match (kind, form) {
            // A trait's method passed as a value takes `Self` from where it
            // is called, which the rules do not read.
            (
                EdgeKind::Call | EdgeKind::Reference,
                Form::Path(path) | Form::Binding { path, .. },
            ) => self
                .trait_call(pos, path, &Argument::Unknown)
                .unwrap_or_else(|| self.path(pos, path, Ns::Value, 0)),
            (EdgeKind::Call, Form::PathCall { path, first }) => self
                .trait_call(pos, path, first)
                .unwrap_or_else(|| self.path(pos, path, Ns::Value, 0)),
            (
                EdgeKind::Call | EdgeKind::Reference,
                Form::Qualified {
                    ty,
                    by_ref,
                    trait_path,
                    trait_args,
                    rest,
                },
            ) => self.qualified(pos, ty.as_ref(), *by_ref, (trait_path, trait_args), rest),
            (EdgeKind::Call, Form::Method { name, receiver, .. }) => {
                self.method_call(pos, receiver, name)
            }
            (EdgeKind::Import, Form::Use { path, leaf }) => self.import(pos, path, *leaf),
            _ => return None,
        };
        let Res::Found(def) = res else { return None };
        let symbol = self.symbol(def)?;
        let target = self.world.symbols[symbol].kind;
        let callable = matches!(
            target,
            SymbolKind::Function | SymbolKind::Method | SymbolKind::Struct | SymbolKind::Variant
        );
        let accepted = match kind {
            EdgeKind::Call => callable,
            EdgeKind::Reference => {
                callable || matches!(target, SymbolKind::Const | SymbolKind::Static)
            }
            EdgeKind::Import => true,
            EdgeKind::Route | EdgeKind::Association => false,
        };
        accepted.then_some(symbol)
    }

    /// The symbol a definition is, when it is one.
    pub fn symbol(&self, def: Def) -> Option<usize> {
        let (file, key) = match def {
            Def::Item(file, item) => (file, &self.files[file].facts.items.get(item as usize)?.uid),
            Def::Variant(file, variant) => (
                file,
                &self.files[file].facts.variants.get(variant as usize)?.uid,
            ),
            Def::Assoc(file, assoc) => (
                file,
                &self.files[file].facts.assocs.get(assoc as usize)?.uid,
            ),
            Def::Module(module) => {
                let module = &self.tree.modules[module];
                let file = &self.files[module.file];
                if module.scope == 0 {
                    let uid = uid(file.path, file.path, SymbolKind::File, 1);
                    return self.symbols.get(uid.as_str()).copied();
                }
                let item = *file.module_item.get(&module.scope)?;
                (module.file, &file.facts.items.get(item as usize)?.uid)
            }
        };
        if key.is_empty() {
            return None;
        }
        let uid = format!("{}{key}", uid_path(self.files[file].path));
        self.symbols.get(uid.as_str()).copied()
    }
}
