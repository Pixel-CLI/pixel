// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Resolve generic inputs in the scope that supplies the type. The trait,
//! the input and the implementing type must agree. Neither a bound nor a
//! unique method name by itself identifies a caller.

use super::super::{AssocKind, ItemKind, ScopeKind, SelfKind};
use super::{Def, Index, Ns, Pos, Res};
use mvp_model::CallEvidence;

impl Index<'_> {
    pub(super) fn generic_input(
        &self,
        pos: Pos,
        name: &str,
        payload: &str,
    ) -> Option<(Def, CallEvidence)> {
        let facts = &self.files[pos.file].facts;
        let output = |key: String| {
            let mut found = facts.outputs.iter().filter(|(k, _)| *k == key);
            let (_, value) = found.next()?;
            found.next().is_none().then_some(value)
        };
        let local = |host: &str| {
            let Res::Found(Def::Item(f, i)) = self.lookup(pos, host, Ns::Type, 0, false) else {
                return None;
            };
            if f != pos.file {
                return None;
            }
            let item = &facts.items[i as usize];
            if item.name != host || !item.cfg.is_empty() || item.scope != 0 {
                return None;
            }
            let ItemKind::Struct { fields, .. } = &item.kind else {
                return None;
            };
            Some(fields)
        };
        let fields = payload.split_whitespace().collect::<Vec<_>>();
        let (concrete, provider, contract) = match fields.as_slice() {
            ["generic", "field", host, key, bound] => {
                local(host)?;
                if !facts
                    .outputs
                    .iter()
                    .any(|(k, v)| k.strip_prefix("generic ") == Some(host) && v == key)
                {
                    return None;
                }
                let (scope, concrete) = output(format!("instance {host}"))?.split_once(' ')?;
                let scope = scope.parse().ok()?;
                let factory = Pos {
                    file: pos.file,
                    module: self.sole_instance(pos.file, scope)?,
                    scope,
                };
                let Res::Found(Def::Item(f, t)) = self.lookup(pos, bound, Ns::Type, 0, false)
                else {
                    return None;
                };
                if !self.is_trait((f, t)) {
                    return None;
                }
                let ty = self.as_caller(facts.scopes[scope as usize].cfg.clone(), || {
                    let Res::Found(ty) = self.lookup(factory, concrete, Ns::Type, 0, false) else {
                        return None;
                    };
                    if self.lookup(factory, concrete, Ns::Value, 0, false) != Res::Found(ty) {
                        return None;
                    }
                    let imported = self.lookup(factory, host, Ns::Type, 0, false);
                    if imported == self.lookup(pos, host, Ns::Type, 0, false) {
                        return Some(ty);
                    }
                    // A second wildcard such as a test prelude can hide
                    // the result of super::*. Only suggest the parent when
                    // it supplies the struct and no explicit name competes.
                    let file = &self.files[pos.file];
                    if imported != Res::Unknown
                        || facts.scopes[scope as usize].parent != Some(0)
                        || file
                            .names
                            .get(&scope)
                            .is_some_and(|m| m.contains_key(*host))
                    {
                        return None;
                    }
                    let mut parent = false;
                    for i in file.globs.get(&scope)? {
                        let decl = &facts.uses[*i as usize];
                        match decl.path.as_slice() {
                            // Test macros can introduce items. Their opaque
                            // marker cannot establish a name. Keep a parent
                            // supplied by super::* as a possibility only.
                            [] if facts.scopes[scope as usize].cfg == ["test"] => {}
                            [s] if s == "super" && decl.cfg == facts.scopes[scope as usize].cfg => {
                                parent = true
                            }
                            [s, n]
                                if n == "prelude"
                                    && matches!(
                                        self.lookup(pos, s, Ns::Type, 0, false),
                                        Res::External | Res::Absent
                                    ) => {}
                            _ => return None,
                        }
                    }
                    parent.then_some(ty)
                })?;
                (concrete, ty, Some((f, t)))
            }
            ["generic", "items", method, element] if name == "as_ref" => {
                let (host, _) = method.split_once("::")?;
                local(host)?;
                let (builder, key) = output(format!("iterated {method}"))?.split_once(' ')?;
                let (_, ty) = local(builder)?.iter().find(|(k, _)| k == key)?;
                let [layer] = ty.layers.as_slice() else {
                    return None;
                };
                if layer.path != ["Vec"]
                    || layer.args != [*element]
                    || ["Vec", "AsRef", "IntoIterator"]
                        .iter()
                        .any(|s| self.scoped(pos, s) != Res::Absent)
                {
                    return None;
                }
                let Res::Found(ty) = self.lookup(pos, element, Ns::Type, 0, false) else {
                    return None;
                };
                (*element, ty, None)
            }
            _ => return None,
        };
        let Def::Item(file, ty) = provider else {
            return None;
        };
        let source = &self.files[file].facts;
        let item = &source.items[ty as usize];
        if item.scope != 0
            || item.name != concrete
            || !item.cfg.is_empty()
            || !matches!(item.kind, ItemKind::Struct { .. })
        {
            return None;
        }
        let at = Pos {
            file,
            module: self.sole_instance(file, 0)?,
            scope: 0,
        };
        if !self.tree.modules[at.module].cfg.is_empty() {
            return None;
        }
        let mut selected = None;
        for (i, assoc) in source.assocs.iter().enumerate() {
            if assoc.name != name {
                continue;
            }
            let scope = &source.scopes[assoc.owner as usize];
            let ScopeKind::Impl {
                self_type: Some(owner),
                plain_top_level: true,
                by_ref: false,
                blanket: false,
                trait_path,
                trait_args,
                ..
            } = &scope.kind
            else {
                continue;
            };
            if owner.path != [concrete] || !owner.args.is_empty() {
                continue;
            }
            if !assoc.cfg.is_empty()
                || !scope.cfg.is_empty()
                || !matches!(
                    assoc.kind,
                    AssocKind::Fn {
                        body: true,
                        receiver: SelfKind::Ref,
                        ..
                    }
                )
            {
                return None;
            }
            if let Some((f, t)) = contract {
                if f != file
                    || !trait_args.is_empty()
                    || self.path(at, trait_path, Ns::Type, 0) != Res::Found(Def::Item(f, t))
                {
                    return None;
                }
            } else if trait_path != &["AsRef"]
                || trait_args != &[concrete]
                || self.scoped(at, "AsRef") != Res::Absent
            {
                return None;
            }
            if selected.replace(Def::Assoc(file, i as u32)).is_some() {
                return None;
            }
        }
        let root = self.tree.crates[self.tree.modules[pos.module].krate?].root;
        let path = self.files[self.tree.modules[root].file].path.to_owned();
        let evidence = if let Some(contract) = contract {
            let Res::Found(sig) = self.trait_item(contract, name, true) else {
                return None;
            };
            let method = self.world.symbols[self.symbol(sig)?].uid.clone();
            CallEvidence::RootedTrait { method, root: path }
        } else {
            CallEvidence::CrateRoot(path)
        };
        Some((selected?, evidence))
    }
}
