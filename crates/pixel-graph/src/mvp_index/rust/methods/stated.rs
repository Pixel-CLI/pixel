// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Associated items" and "Method-call expressions".
//! When a macro, wildcard or alternate module root prevents proof, the
//! written type and a unique inherent method can still guide who-calls.
//! Never change the resolved graph or give rename an edit location.

use super::super::{
    AssocKind, Context, Form, Leaf, Projection, Receiver, ScopeKind, SelfKind, cfg,
};
use super::{Def, HashMap, HashSet, Index, Ns, Pos, Res};
use mvp_model::{CallEvidence, CallHint, EdgeKind};

#[derive(Clone, Copy)]
struct Method {
    file: usize,
    index: u32,
    associated: bool,
    step: Option<Step>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Direct,
    Try,
}

impl Index<'_> {
    pub(in crate::mvp_index::rust) fn stated_hints(
        &self,
        proven: &[Option<usize>],
        prior: &[CallHint],
    ) -> (Vec<CallHint>, Vec<CallHint>) {
        let known: HashSet<_> = prior.iter().map(|h| (&h.src, h.line, &h.dst)).collect();
        let mut methods = HashMap::default();
        let mut constructors = HashMap::default();
        for (file, source) in self.files.iter().enumerate() {
            let results: HashMap<_, _> = source
                .facts
                .outputs
                .iter()
                .filter_map(|(key, ty)| Some((key.strip_prefix("chain-result ")?, ty.as_str())))
                .collect();
            for (i, assoc) in source.facts.assocs.iter().enumerate() {
                let Some(scope) = source.facts.scopes.get(assoc.owner as usize) else {
                    continue;
                };
                let ScopeKind::Impl {
                    self_type: Some(layer),
                    by_ref: false,
                    trait_path,
                    ..
                } = &scope.kind
                else {
                    continue;
                };
                let Some(owner) = layer.path.last() else {
                    continue;
                };
                let AssocKind::Fn {
                    receiver, returns, ..
                } = &assoc.kind
                else {
                    continue;
                };
                if cfg::is_false(&assoc.cfg) {
                    continue;
                }
                // A qualified or nested impl can defeat uniqueness even
                // though its owner is outside the forms we suggest.
                if scope.parent != Some(0) || layer.path.len() != 1 {
                    if trait_path.is_empty() {
                        methods.insert((None, owner, assoc.name.as_str()), None);
                        methods.insert((Some(file), owner, assoc.name.as_str()), None);
                    }
                    continue;
                }
                let associated = *receiver == SelfKind::None;
                let direct = returns.as_ref().is_some_and(|r| {
                    !r.dynamic && (r.path == ["Self"] || r.path == [owner.as_str()])
                });
                let step = if direct {
                    Some(Step::Direct)
                } else {
                    results.get(assoc.uid.as_str()).and_then(|&ty| {
                        let (name, step) = ty
                            .strip_suffix('?')
                            .map_or((ty, Step::Direct), |name| (name, Step::Try));
                        (name == "Self" || name == owner).then_some(step)
                    })
                };
                if associated && (trait_path.is_empty() || trait_path.as_slice() == ["From"]) {
                    constructors
                        .entry((file, owner, assoc.name.as_str()))
                        .and_modify(|v| *v = false)
                        .or_insert(direct);
                }
                if trait_path.is_empty() {
                    let method = Method {
                        file,
                        index: i as u32,
                        associated,
                        step,
                    };
                    for key in [None, Some(file)] {
                        methods
                            .entry((key, owner, assoc.name.as_str()))
                            .and_modify(|m| *m = None)
                            .or_insert(Some(method));
                    }
                }
            }
        }
        let mut chains = Vec::new();
        let stated = self
            .world
            .edges
            .iter()
            .zip(proven)
            .filter_map(|(edge, answer)| {
                if answer.is_some()
                    || edge.kind != EdgeKind::Call
                    || !(edge.context.starts_with("method")
                        || edge.context.starts_with("pathcall")
                        || edge.context.starts_with("local") && edge.context.contains("chain "))
                {
                    return None;
                }
                let context = Context::decode(&edge.context)?;
                let chain = Chain::read(&context);
                let (path, name, scope, ctor) = match &chain {
                    Some(c) => (c.path.as_slice(), c.name, c.scope, Some(&c.ctor)),
                    None => stated_call(&context)?,
                };
                let owner = path.last()?;
                let src = *self.symbols.get(edge.src.as_str())?;
                let file = *self.by_path.get(self.world.symbols[src].file.as_str())?;
                if name == "from"
                    && let Form::PathCall { first, .. } = &context.form
                    && let Some((index, label)) = self.conversion(file, &context, path, first)
                {
                    let dst = &self.world.symbols[index].uid;
                    return (!known.contains(&(&edge.src, edge.line, dst))).then(|| CallHint {
                        src: edge.src.clone(),
                        line: edge.line,
                        dst: dst.clone(),
                        evidence: CallEvidence::UniqueMethod(label),
                    });
                }
                // Resolve the constructor's type before choosing between
                // homonyms. An import can rename a different type from
                // the very same file, so a file match alone is insufficient.
                let resolved_owner = || {
                    let pos = Pos {
                        file,
                        scope,
                        module: self.sole_instance(file, scope)?,
                    };
                    let Res::Found(Def::Item(f, i)) = self.path(pos, path, Ns::Type, 0) else {
                        return None;
                    };
                    let item = &self.files[f].facts.items[i as usize];
                    (self.is_type((f, i)) && item.scope == 0 && item.name == *owner).then_some(f)
                };
                let origin = if chain.is_some() {
                    Some(resolved_owner()?)
                } else {
                    None
                };
                let method = (*methods.get(&(origin, owner, name))?)?;
                let target = method.file;
                if method.associated != matches!(context.form, Form::PathCall { .. }) {
                    return None;
                }
                if let Some(c) = ctor {
                    let mapped = matches!(
                        context.form,
                        Form::Method {
                            receiver: Receiver::Ctor {
                                projection: Projection::MapErr,
                                ..
                            },
                            ..
                        }
                    );
                    let direct = c
                        .split(',')
                        .all(|ctor| constructors.get(&(target, owner, ctor)) == Some(&true));
                    if mapped || !direct {
                        // Only an owned constructor may start a method chain.
                        // A borrowed new() or the Ok value after map_err
                        // can independently support one incoming caller.
                        if chain.is_some() || (!mapped && c != "new") || resolved_owner()? != target
                        {
                            return None;
                        }
                        let init = (*methods.get(&(Some(target), owner, c.as_str()))?)?;
                        let expected = if mapped { Step::Try } else { Step::Direct };
                        if !init.associated || init.step != Some(expected) {
                            return None;
                        }
                    }
                }
                if let Some(chain) = &chain {
                    for step in chain.steps.split_whitespace() {
                        let (step, kind) = step
                            .strip_suffix('?')
                            .map_or((step, Step::Direct), |name| (name, Step::Try));
                        let setter = (*methods.get(&(origin, owner, step))?)?;
                        if setter.associated || setter.file != target || setter.step != Some(kind) {
                            return None;
                        }
                    }
                }
                let dst = &self.world.symbols[self.symbol(Def::Assoc(target, method.index))?].uid;
                if known.contains(&(&edge.src, edge.line, dst)) {
                    return None;
                }
                let parent = self.tree.literal_parent(file);
                let hint = self
                    .stated_owner(file, scope, &context.cfg, path, target, parent)
                    .then(|| CallHint {
                        src: edge.src.clone(),
                        dst: dst.clone(),
                        line: edge.line,
                        evidence: CallEvidence::UniqueMethod(match &chain {
                            Some(c) if c.ctor.contains(',') => {
                                format!("match arms -> {}::{name}", path.join("::"))
                            }
                            Some(c) => {
                                format!("{}::{}() -> {owner}::{name}", path.join("::"), c.ctor)
                            }
                            None => format!("stated {}::{name}", path.join("::")),
                        }),
                    })?;
                if chain.is_some() {
                    chains.push(hint);
                    None
                } else {
                    Some(hint)
                }
            })
            .collect();
        (stated, chains)
    }

    // Rust std::convert::From also supplies From<T> for T. A path
    // alone cannot choose the user-written impl over the identity.
    fn conversion(
        &self,
        file: usize,
        context: &Context,
        path: &[String],
        first: &super::Argument,
    ) -> Option<(usize, String)> {
        use super::{Argument, TraitOf};
        let scope = context.scope;
        let pos = Pos {
            file,
            scope,
            module: self.sole_instance(file, scope)?,
        };
        let caller = cfg::union(&context.cfg, &self.tree.modules[pos.module].cfg);
        if cfg::is_false(&caller) {
            return None;
        }
        let Res::Found(Def::Item(f, i)) =
            self.as_caller(caller.clone(), || self.path(pos, path, Ns::Type, 0))
        else {
            return None;
        };
        let ty = (f, i);
        let owner = &self.files[f].facts.items[i as usize].name;
        if !self.is_type(ty) || path.last()? != owner {
            return None;
        }
        let [(slot, ids)] = self.impl_assocs.get(&ty)?.get("from")?.as_slice() else {
            return None;
        };
        let [id] = ids.as_slice() else {
            return None;
        };
        let imp = self.impls.get(&ty)?.get(*slot)?;
        if imp.file != f || imp.trait_of != TraitOf::Prelude {
            return None;
        }
        let block = &self.files[f].facts.scopes[imp.scope as usize];
        let ScopeKind::Impl {
            trait_path,
            trait_args,
            by_ref: false,
            blanket: false,
            ..
        } = &block.kind
        else {
            return None;
        };
        let [arg] = trait_args.as_slice() else {
            return None;
        };
        if trait_path.last()? != "From"
            || block.parent != Some(0)
            || !cfg::carried_by(&block.cfg, &caller)
            || !cfg::carried_by(&self.files[f].facts.assocs[*id as usize].cfg, &caller)
        {
            return None;
        }
        let source = arg.strip_prefix('&').unwrap_or(arg);
        let leaf = source.rsplit("::").next()?;
        if !leaf.starts_with(char::is_uppercase)
            || !leaf.chars().all(|c| c.is_alphanumeric() || c == '_')
        {
            return None;
        }
        let borrowed = source != arg;
        let agrees = match first {
            Argument::Conversion(key) if key == "borrow" => borrowed,
            Argument::Conversion(key) if key.starts_with("io ") => {
                let at = Pos {
                    file: f,
                    scope: 0,
                    module: self.sole_instance(f, 0)?,
                };
                arg == "std::io::Error"
                    && self.scoped(at, "std") == Res::Absent
                    && matches!(
                        self.extern_crate(at.module, "std"),
                        Res::External | Res::Absent
                    )
                    && self.io_source(pos, key).is_some()
            }
            Argument::Conversion(key) if !borrowed => {
                let mut words = key.strip_prefix("project field ")?.split(' ');
                let scope = words.next()?.parse().ok()?;
                let prefix: Vec<_> = words.next()?.split("::").map(str::to_string).collect();
                let (decl, input) =
                    self.variant_field(Pos { scope, ..pos }, &prefix, words.next()?)?;
                decl == f && input == leaf && input != owner
            }
            Argument::Typed { refs, receiver } => {
                let input = match receiver {
                    Receiver::Type(t) => t.layers.first()?.path.last()?,
                    Receiver::Literal { path, .. } | Receiver::Ctor { path, .. } => path.last()?,
                    _ => return None,
                };
                if borrowed {
                    refs.as_slice() == [false]
                        && (input == leaf
                            || matches!(receiver, Receiver::Ctor { .. })
                                && input.starts_with(char::is_lowercase))
                } else {
                    refs.is_empty() && input == leaf && input != owner
                }
            }
            _ => false,
        };
        if !agrees {
            return None;
        }
        let id = self.symbol(Def::Assoc(f, *id))?;
        Some((id, format!("From<{arg}> for {owner}")))
    }

    fn stated_owner(
        &self,
        file: usize,
        scope: u32,
        guards: &[String],
        path: &[String],
        target: usize,
        parent: Option<usize>,
    ) -> bool {
        let mut supported = false;
        for &module in self.instances(file, scope) {
            let pos = Pos {
                file,
                scope,
                module,
            };
            let caller = cfg::union(guards, &self.tree.modules[module].cfg);
            if cfg::is_false(&caller) {
                continue;
            }
            match self.as_caller(caller, || self.path(pos, path, Ns::Type, 0)) {
                Res::Found(Def::Item(f, i)) if f == target && self.is_type((f, i)) => {
                    supported = true
                }
                Res::Unknown => {
                    let detached = self.tree.modules[module].krate.is_none();
                    let from = parent.filter(|_| detached);
                    supported |= match path {
                        [name] => {
                            let imports = &self.files[file].facts.uses;
                            !imports.iter().any(|u| u.local.as_ref() == Some(name))
                                && (file == target
                                    || (from == Some(target)
                                        && imports.iter().any(|u| {
                                            u.scope == 0
                                                && u.leaf == Leaf::Glob
                                                && u.path == ["super"]
                                        })))
                        }
                        [_, _] => from.is_some_and(|p| self.parent_type(p, path, target)),
                        _ => false,
                    };
                }
                _ => return false,
            }
        }
        supported
    }

    fn parent_type(&self, file: usize, path: &[String], target: usize) -> bool {
        let Some(module) = self.sole_instance(file, 0) else {
            return false;
        };
        let at = Pos {
            file,
            scope: 0,
            module,
        };
        matches!(self.use_path(at, path, Ns::Type, 0),
            Res::Found(Def::Item(f,i)) if f==target && self.is_type((f,i)))
    }
}

struct Chain<'a> {
    scope: u32,
    path: Vec<String>,
    ctor: String,
    steps: &'a str,
    name: &'a String,
}

impl<'a> Chain<'a> {
    fn read(context: &'a Context) -> Option<Self> {
        let Form::Method {
            chain: Some(key),
            name,
            ..
        } = &context.form
        else {
            return None;
        };
        let mut words = key.strip_prefix("chain ")?.splitn(4, ' ');
        let scope = words.next()?.parse().ok()?;
        let path = words.next()?.split("::").map(str::to_owned).collect();
        let ctor = words.next()?.to_owned();
        let steps = words.next()?;
        (!steps.is_empty() || ctor.contains(',')).then_some(Self {
            scope,
            path,
            ctor,
            steps,
            name,
        })
    }
}

// The type path, method, binding scope and optional constructor.
type StatedCall<'a> = (&'a [String], &'a String, u32, Option<&'a String>);

fn stated_call(c: &Context) -> Option<StatedCall<'_>> {
    match &c.form {
        Form::PathCall { path, .. } => {
            let (name, owner) = path.split_last()?;
            Some((owner, name, c.scope, None))
        }
        Form::Method {
            receiver: Receiver::Type(ty),
            name,
            ..
        } if ty.layers.len() == 1 && !ty.layers[0].dynamic => {
            Some((&ty.layers[0].path, name, ty.scope, None))
        }
        Form::Method {
            receiver:
                Receiver::Ctor {
                    scope,
                    path,
                    method,
                    projection: Projection::Direct | Projection::MapErr,
                },
            name,
            ..
        } => Some((path, name, *scope, Some(method))),
        _ => None,
    }
}

impl Index<'_> {
    // Match the explicit import at the producer, including aliases.
    // These are incoming suggestions only. External APIs and blanket
    // impls are outside the indexed workspace.
    fn io_source(&self, pos: Pos, key: &str) -> Option<()> {
        let facts = &self.files[pos.file].facts;
        let mut parts = key.strip_prefix("io ")?.split(' ');
        let mut scope: u32 = parts.next()?.parse().ok()?;
        let kind = parts.next()?;
        let name = parts.next()?;
        let local = if kind == "path" { "Path" } else { name };
        let mut owner = None;
        let import = loop {
            let frame = facts.scopes.get(scope as usize)?;
            if facts
                .items
                .iter()
                .any(|i| i.scope == scope && i.name == local)
            {
                return None;
            }
            let mut imports = facts
                .uses
                .iter()
                .filter(|u| u.scope == scope && u.local.as_deref() == Some(local));
            if let Some(first) = imports.next() {
                if imports.next().is_some() || !first.cfg.is_empty() {
                    return None;
                }
                break first;
            }
            match frame.kind {
                ScopeKind::Impl { .. } => owner = Some(scope),
                ScopeKind::Block => (),
                _ => return None,
            }
            scope = frame.parent?;
        };
        let root = import.path.first()?;
        let at = Pos { scope, ..pos };
        if self.scoped(at, root) != Res::Absent
            || matches!(
                self.extern_crate(pos.module, root),
                Res::Found(_) | Res::Unknown
            )
        {
            return None;
        }
        match kind {
            "call" => match (import.path.join("::").as_str(), parts.next()?) {
                (
                    "std::fs",
                    "read_dir" | "read" | "read_to_string" | "metadata" | "symlink_metadata"
                    | "write" | "canonicalize",
                )
                | ("std::fs::File", "open" | "create")
                | ("same_file::Handle", "from_path") => Some(()),
                _ => None,
            },
            "path" if import.path == ["std", "path", "Path"] => {
                let owner = owner?;
                let mut methods = facts
                    .assocs
                    .iter()
                    .filter(|a| a.owner == owner && a.name == name);
                let method = methods.next()?;
                if methods.next().is_some() || !method.cfg.is_empty() {
                    return None;
                }
                let target = format!("chain-result {}", method.uid);
                facts
                    .outputs
                    .iter()
                    .any(|(key, ty)| *key == target && ty == "Path")
                    .then_some(())
            }
            _ => None,
        }
    }
}
