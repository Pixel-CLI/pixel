// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Use declarations", "Conditional compilation" and
//! "Associated functions". A caller may still have an explicit path when
//! a platform, a missing package or an external type prevents a decision.
//! Only use this after the module tree and ordinary decisions are fixed.

use super::super::{AssocKind, Context, Form, ItemKind, Leaf, ScopeKind, SelfKind, Use, Vis, cfg};
use super::{Def, Entry, HashMap, Index, Ns, Pos, Res, modules};
use mvp_model::{CallEvidence, CallHint, EdgeKind};

impl Index<'_> {
    // A block item or a local import can hide the file's binding. Ignore
    // opaque macro markers but never read through an actual wildcard.
    fn file_import(&self, pos: Pos, name: &str) -> Option<&Use> {
        let file = &self.files[pos.file];
        let mut scope = pos.scope;
        for _ in 0..=super::DEPTH {
            let entries = file.names.get(&scope).and_then(|names| names.get(name));
            if scope == 0 {
                let [Entry::Use(i)] = entries?.as_slice() else {
                    return None;
                };
                let leaf = &file.facts.uses[*i as usize];
                return (leaf.cfg.is_empty() && leaf.path.last()?.as_str() == name).then_some(leaf);
            }
            if entries.is_some()
                || file.globs.get(&scope).is_some_and(|ids| {
                    ids.iter()
                        .any(|&i| !file.facts.uses[i as usize].path.is_empty())
                })
            {
                return None;
            }
            scope = file.facts.scopes[scope as usize].parent?;
        }
        None
    }

    fn imported_functions(
        &self,
        pos: Pos,
        name: &str,
        libs: &HashMap<String, Option<usize>>,
    ) -> Option<(Vec<Def>, usize)> {
        let import = self.file_import(pos, name)?;
        let [head, child, _] = import.path.as_slice() else {
            return None;
        };
        let source = &self.files[pos.file];
        let module = &self.tree.modules[pos.module];
        let local = head == "crate";
        let root = if local {
            self.tree.crates[module.krate?].root
        } else {
            // A standalone example outside every crate may still spell a
            // complete public path into a unique crates/<name>/src/lib.rs.
            if module.krate.is_some()
                || matches!(
                    head.as_str(),
                    "self" | "super" | "core" | "std" | "alloc" | "proc_macro"
                )
                || source.path.split('/').any(|p| p == "crates")
                || self.scoped(pos, head) != Res::Absent
            {
                return None;
            }
            let lib = (*libs.get(head)?)?;
            let root = self.sole_instance(lib, 0)?;
            let id = self.tree.modules[root].krate?;
            if self.tree.crates[id].root != root {
                return None;
            }
            match self.tree.libs.get(head).map(Vec::as_slice) {
                Some([entry]) if *entry == id => {}
                None if self
                    .tree
                    .lib_name
                    .get(id)
                    .is_none_or(|&name| name == u32::MAX) => {}
                _ => return None,
            }
            root
        };
        let base = &self.tree.modules[root];
        let [Entry::Item(decl)] = self.files[base.file].names.get(&0)?.get(child)?.as_slice()
        else {
            return None;
        };
        let item = &self.files[base.file].facts.items[*decl as usize];
        let sub = *base.children.get(decl)?;
        let target = &self.tree.modules[sub];
        if target.scope != 0
            || !target.cfg.is_empty()
            || !item.cfg.is_empty()
            || !self.visible(&item.vis, root, pos.module)?
        {
            return None;
        }
        let file = &self.files[target.file];
        let defs = file.names.get(&0)?.get(name)?;
        let mut functions = Vec::new();
        let mut guards = Vec::new();
        for entry in defs {
            let Entry::Item(i) = *entry else { return None };
            let def = &file.facts.items[i as usize];
            if def.kind != ItemKind::Fn || !self.visible(&def.vis, sub, pos.module)? {
                return None;
            }
            functions.push(Def::Item(target.file, i));
            guards.push(def.cfg.as_slice());
        }
        let eligible = match guards.as_slice() {
            [a, b] => local && cfg::opposite_options(a, b),
            [guard] => !local && guard.is_empty() && item.vis == Vis::Public,
            _ => false,
        };
        eligible.then_some((functions, base.file))
    }

    fn std_module(&self, pos: Pos, name: &str) -> bool {
        self.is_std(pos.module, "std")
            && self.scoped(pos, "std") == Res::Absent
            && self
                .file_import(pos, name)
                .is_some_and(|u| u.path == ["std", name])
    }

    // Require the same standard library type on the associated call and
    // on one concrete implementation of an explicitly imported trait.
    fn external_function(&self, pos: Pos, path: &[String]) -> Option<(Def, CallEvidence)> {
        let [module, ty, name] = path else {
            return None;
        };
        if !self.std_module(pos, module) {
            return None;
        }
        let mut candidate = None;
        for import in &self.files[pos.file].facts.uses {
            let [library, local] = import.path.as_slice() else {
                continue;
            };
            if import.scope != 0
                || import.leaf != Leaf::Name
                || self.scoped(pos, library) != Res::Absent
                || self.file_import(pos, local) != Some(import)
            {
                continue;
            }
            let Res::Found(Def::Module(root)) = self.extern_crate(pos.module, library) else {
                continue;
            };
            let Res::Found(Def::Item(f, t)) = self.lookup(pos, local, Ns::Type, 0, false) else {
                continue;
            };
            if !self.is_trait((f, t)) {
                continue;
            }
            let Res::Found(sig) = self.trait_item((f, t), name, false) else {
                continue;
            };
            let at = Pos {
                file: f,
                module: self.sole_instance(f, 0)?,
                scope: 0,
            };
            if !self.std_module(at, module)
                || self.tree.modules[at.module].krate != self.tree.modules[root].krate
                || !self.tree.modules[at.module].cfg.is_empty()
            {
                continue;
            }
            let facts = &self.files[f].facts;
            for (i, a) in facts.assocs.iter().enumerate() {
                if a.name != *name
                    || !a.cfg.is_empty()
                    || !matches!(
                        a.kind,
                        AssocKind::Fn {
                            receiver: SelfKind::None,
                            body: true,
                            ..
                        }
                    )
                {
                    continue;
                }
                let scope = &facts.scopes[a.owner as usize];
                let ScopeKind::Impl {
                    plain_top_level: true,
                    by_ref: false,
                    blanket: false,
                    self_type: Some(owner),
                    trait_path,
                    trait_args,
                    ..
                } = &scope.kind
                else {
                    continue;
                };
                if owner.dynamic
                    || owner.path != [module.as_str(), ty.as_str()]
                    || !owner.args.is_empty()
                    || !scope.cfg.is_empty()
                    || !trait_args.is_empty()
                    || self.path(at, trait_path, Ns::Type, 0) != Res::Found(Def::Item(f, t))
                {
                    continue;
                }
                if candidate
                    .replace((Def::Assoc(f, i as u32), sig, root))
                    .is_some()
                {
                    return None;
                }
            }
        }
        let (target, sig, root) = candidate?;
        let method = self.world.symbols[self.symbol(sig)?].uid.clone();
        let root = self.files[self.tree.modules[root].file].path.to_owned();
        Some((target, CallEvidence::RootedTrait { method, root }))
    }

    pub(super) fn imported_hints(&self, proven: &[Option<usize>]) -> Vec<CallHint> {
        let mut libs = HashMap::default();
        for (i, file) in self.files.iter().enumerate() {
            if file.path.ends_with("/src/lib.rs")
                && let Some((_, name)) = modules::siblings::package(file.path)
            {
                libs.entry(name)
                    .and_modify(|f| *f = None)
                    .or_insert(Some(i));
            }
        }
        let mut out = Vec::new();
        for (edge, answer) in self.world.edges.iter().zip(proven) {
            if answer.is_some()
                || edge.kind != EdgeKind::Call
                || !(edge.context.starts_with("path") || edge.context.contains("generic "))
            {
                continue;
            }
            let Some(ctx) = Context::decode(&edge.context) else {
                continue;
            };
            let Some(src) = self.symbols.get(edge.src.as_str()) else {
                continue;
            };
            let Some(&file) = self.by_path.get(self.world.symbols[*src].file.as_str()) else {
                continue;
            };
            let Some(module) = self.sole_instance(file, ctx.scope) else {
                continue;
            };
            if !ctx.cfg.is_empty()
                || self.sole_instance(file, 0) != Some(module)
                || !self.tree.modules[module].cfg.is_empty()
            {
                continue;
            }
            let pos = Pos {
                file,
                module,
                scope: ctx.scope,
            };
            let mut suggest = |def, evidence| {
                if let Some(id) = self.symbol(def) {
                    out.push(CallHint {
                        src: edge.src.clone(),
                        dst: self.world.symbols[id].uid.clone(),
                        line: edge.line,
                        evidence,
                    });
                }
            };
            match ctx.form {
                Form::Method { name, payload, .. } if payload.starts_with("generic ") => {
                    if let Some((target, evidence)) = self.generic_input(pos, &name, &payload) {
                        suggest(target, evidence);
                    }
                }
                Form::Path(path) if path.len() == 1 => {
                    if let Some((targets, root)) = self.imported_functions(pos, &path[0], &libs) {
                        for target in targets {
                            suggest(
                                target,
                                CallEvidence::CrateRoot(self.files[root].path.to_owned()),
                            );
                        }
                    }
                }
                Form::PathCall { path, .. } => {
                    if let Some((target, evidence)) = self.external_function(pos, &path) {
                        suggest(target, evidence);
                    }
                }
                _ => {}
            }
        }
        out
    }
}
