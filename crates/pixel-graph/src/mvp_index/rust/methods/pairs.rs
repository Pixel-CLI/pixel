// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Method-call expressions" and "Unit-like structs".
//! A declared result and the method called on it can jointly identify one
//! implementation. External methods and imports still make this probable.

use super::super::{AssocKind, Context, Form, ItemKind, ScopeKind, SelfKind, cfg};
use super::{Def, HashMap, HashSet, Index};
use mvp_model::{CallEvidence, CallHint, EdgeKind};

#[derive(Default)]
struct Pairs<'a> {
    outputs: HashMap<String, HashSet<&'a str>>,
    methods: HashMap<(&'a str, &'a str), Option<usize>>,
    unique: HashMap<&'a str, Option<&'a str>>,
    aliases: HashMap<&'a str, Option<&'a str>>,
    calls: HashMap<(&'a str, u32, &'a str), Option<&'a str>>,
    fields: HashMap<(&'a str, &'a str, &'a str), Option<&'a super::super::Layer>>,
    units: HashMap<&'a str, bool>,
}

impl<'a> Pairs<'a> {
    fn record(&mut self, key: String, owner: &'a str) {
        if let Some((kind, source)) = key.split_once(' ')
            && matches!(kind, "Option" | "Result")
        {
            self.outputs
                .entry(format!("unwrap {source}"))
                .or_default()
                .insert(owner);
        }
        self.outputs.entry(key).or_default().insert(owner);
    }

    fn single(&self, key: &str) -> Option<&'a str> {
        let types = self.outputs.get(key)?;
        (types.len() == 1).then(|| types.iter().next().copied())?
    }

    fn component(&self, src: &str, key: &str, name: &str) -> Option<(usize, String)> {
        if let Some(field) = key.strip_prefix("clone .") {
            let types = self.outputs.get(&format!(".{field}"))?;
            let owner = *types.iter().next()?;
            if types.len() != 1 || !field.replace('_', "").eq_ignore_ascii_case(owner) {
                return None;
            }
            return Some((
                (*self.methods.get(&(owner, name))?)?,
                format!("cloned .{field} -> {owner}"),
            ));
        }
        let owner = (*self.unique.get(name)?)?;
        let index = (*self.methods.get(&(owner, name))?)?;
        if let Some(call) = key.strip_prefix("accessor .") {
            let field = call.strip_suffix("()")?;
            if !field.replace('_', "").eq_ignore_ascii_case(owner) {
                return None;
            }
            return self.destination(&format!(".{call}"), name);
        }
        if let Some(typed) = key.strip_prefix("typed ") {
            let (kind, ty) = typed.split_once(' ')?;
            return (owner == ty).then(|| (index, format!("{kind} element -> {owner}")));
        }
        let (types, label) = if key.starts_with("callback ") || key.starts_with("returned ") {
            let mut fields = key.split_whitespace();
            let kind = fields.next()?;
            let line = fields.next()?.parse().ok()?;
            let function = fields.next()?;
            let shape = fields.next()?;
            let uid = (*self.calls.get(&(src, line, function))?)?;
            let types = self.outputs.get(&format!("{kind} {shape} {uid}"))?;
            let label = if kind == "callback" {
                format!("{function} callback")
            } else {
                format!("{function}() {shape}")
            };
            (types, label)
        } else {
            (
                self.outputs.get(key)?,
                key.replace("optional-items .", "optional sequence .")
                    .replace("ArcRwLock .", "read guard on .")
                    .replace("ArcMutex .", "lock guard on .")
                    .replace("pair.0 .", "first tuple item from .")
                    .replace("pair.1 .", "second tuple item from ."),
            )
        };
        if types.len() != 1
            || !(types.contains(owner)
                || key.starts_with("returned ")
                    && types
                        .iter()
                        .any(|ty| self.aliases.get(ty) == Some(&Some(owner))))
        {
            return None;
        }
        Some((index, format!("{label} -> {owner}")))
    }

    fn destination(&self, producer: &str, name: &str) -> Option<(usize, String)> {
        let (owner, label) = if let Some(unit) = producer.strip_prefix("unit ") {
            if self.units.get(unit) != Some(&true) {
                return None;
            }
            (unit, format!("{unit}::{name}"))
        } else {
            // Fields and fallible calls can have several declared types. Only
            // use them when a single method body supplies the second clue.
            let owner = (*self.unique.get(name)?)?;
            let types = self.outputs.get(producer)?;
            if producer.starts_with('.')
                && producer.ends_with(')')
                && types.len() == 1
                && let Some(alias) = types.iter().next()
                && self.aliases.get(alias) == Some(&Some(owner))
            {
                return Some((
                    (*self.methods.get(&(owner, name))?)?,
                    format!("{producer} -> {alias} -> {owner}"),
                ));
            }
            if !types.contains(owner)
                || (producer.ends_with(')') && types.len() != 1)
                || producer.trim_start_matches('.').split('(').next() == Some(name)
            {
                return None;
            }
            (owner, format!("{producer} -> {owner}"))
        };
        Some(((*self.methods.get(&(owner, name))?)?, label))
    }
}

impl Index<'_> {
    fn result_pairs(&self) -> Pairs<'_> {
        let mut pairs = Pairs::default();
        for (file, source) in self.files.iter().enumerate() {
            for (key, output) in &source.facts.outputs {
                // Extraction writes a file-local UID. Qualify it exactly
                // as Index::symbol does before joining resolved calls.
                if key.starts_with("guard ") || key.starts_with("iterator ") {
                    pairs.record(format!("{} {key}", source.path), output);
                } else if (key.starts_with("callback ")
                    || key.starts_with("returned ")
                    || key.starts_with("passed ")
                    || key.starts_with("chain-result ")
                    || key.starts_with("nested "))
                    && let Some((shape, uid)) = key.rsplit_once(' ')
                {
                    pairs.record(
                        format!("{shape} {}{uid}", mvp_model::uid_path(source.path)),
                        output,
                    );
                } else {
                    pairs.record(key.trim_start_matches('&').to_owned(), output);
                }
            }
            for (idx, item) in source.facts.items.iter().enumerate() {
                // Only one concrete, non-generic alias can explain a
                // result. A second declaration invalidates that clue.
                if matches!(
                    item.kind,
                    ItemKind::Struct { .. }
                        | ItemKind::Enum { .. }
                        | ItemKind::Union { .. }
                        | ItemKind::Alias { .. }
                ) {
                    let target = match &item.kind {
                        ItemKind::Alias {
                            target: Some(layer),
                            params: 0,
                        } if !layer.dynamic && !cfg::is_false(&item.cfg) => {
                            layer.path.last().map(String::as_str)
                        }
                        _ => None,
                    };
                    pairs
                        .aliases
                        .entry(&item.name)
                        .and_modify(|v| *v = None)
                        .or_insert(target);
                }
                if let ItemKind::Struct { fields, value, .. } = &item.kind {
                    // The value namespace also holds tuple constructors.
                    // Accept only an unambiguous unit declaration.
                    let unit = *value
                        && self.symbol(Def::Item(file, idx as u32)).is_some_and(|id| {
                            self.world.symbols[id]
                                .signature
                                .ends_with(&format!(" {};", item.name))
                        });
                    pairs
                        .units
                        .entry(&item.name)
                        .and_modify(|v| *v = false)
                        .or_insert(unit);

                    for (field, ty) in fields {
                        pairs
                            .fields
                            .entry((source.path, &item.name, field))
                            .and_modify(|v| *v = None)
                            .or_insert_with(|| ty.layers.first().filter(|ty| !ty.dynamic));
                        if let Some(layer) = ty.layers.first()
                            && !layer.dynamic
                            && let Some(t) = layer.path.last()
                        {
                            pairs.record(format!(".{field}"), t);
                        }
                    }
                }
            }
            for (i, a) in source.facts.assocs.iter().enumerate() {
                let Some(scope) = source.facts.scopes.get(a.owner as usize) else {
                    continue;
                };
                let ScopeKind::Impl {
                    self_type: Some(layer),
                    by_ref: false,
                    ..
                } = &scope.kind
                else {
                    continue;
                };
                let Some(owner) = layer.path.last() else {
                    continue;
                };
                let AssocKind::Fn {
                    receiver,
                    returns,
                    body: true,
                } = &a.kind
                else {
                    continue;
                };
                if layer.dynamic || cfg::is_false(&a.cfg) {
                    continue;
                }
                if *receiver == SelfKind::None {
                    if let Some(ty) = returns.as_ref().filter(|ty| !ty.dynamic)
                        && let Some(result) = ty.path.last()
                    {
                        let key = format!("{owner}::{}()", a.name);
                        if result == "Self" || result == owner {
                            pairs.record(format!("value {key}"), owner);
                        } else if matches!(result.as_str(), "Result" | "Option")
                            && ty
                                .args
                                .first()
                                .is_some_and(|inner| inner == "Self" || inner == owner)
                        {
                            pairs.record(format!("{result} {key}"), owner);
                        }
                    }
                    continue;
                }
                if returns
                    .as_ref()
                    .is_some_and(|ty| ty.path == ["Self"] && !ty.dynamic)
                {
                    pairs.record(format!(".{}()", a.name), owner);
                }
                let Some(idx) = self.symbol(Def::Assoc(file, i as u32)) else {
                    continue;
                };
                if let Some(layer) = returns.as_ref().filter(|ty| !ty.dynamic)
                    && let [seq] = layer.path.as_slice()
                    && let Some(item) = pairs.single(&format!("{} iterator {seq}", source.path))
                {
                    pairs.record(format!("predicate {owner} {}", a.name), item);
                }
                pairs
                    .methods
                    .entry((owner, &a.name))
                    .and_modify(|v| *v = None)
                    .or_insert(Some(idx));
                pairs
                    .unique
                    .entry(&a.name)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(owner));
            }
        }
        pairs
    }

    // A module import alone tells us nothing about the particular
    // initializer. Cross file boundaries only for a function explicitly
    // imported into the block that binds this local.
    fn imported_result(&self, src: &str, scope: u32, key: &str, owner: &str) -> Option<()> {
        use super::{Ns, Pos, Res};
        let name = key.trim_end_matches('?').strip_suffix("()")?;
        let caller = self.world.symbols.get(*self.symbols.get(src)?)?;
        let file = *self.by_path.get(caller.file.as_str())?;
        let facts = &self.files[file].facts;
        if !matches!(facts.scopes.get(scope as usize)?.kind, ScopeKind::Block)
            || !facts.uses.iter().any(|u| {
                u.scope == scope
                    && u.local.as_deref() == Some(name)
                    && u.path.last().is_some_and(|n| n == name)
            })
        {
            return None;
        }
        let pos = Pos {
            file,
            scope,
            module: self.sole_instance(file, scope)?,
        };
        let Res::Found(Def::Item(f, i)) = self.path(pos, &[name.to_owned()], Ns::Value, 0) else {
            return None;
        };
        let target = &self.files[f].facts;
        if !matches!(target.items[i as usize].kind, ItemKind::Fn) {
            return None;
        }
        target
            .outputs
            .iter()
            .any(|(op, ty)| op == key && ty == owner)
            .then_some(())
    }

    // A re-export or an alias may name another type entirely. Require
    // a concrete declaration beside the enum and exactly one field type.
    pub(super) fn variant_field(
        &self,
        pos: super::Pos,
        path: &[String],
        field: &str,
    ) -> Option<(usize, &str)> {
        use super::{Ns, Res};
        let Res::Found(Def::Item(f, i)) = self.path(pos, path, Ns::Type, 0) else {
            return None;
        };
        let source = &self.files[f];
        let item = &source.facts.items[i as usize];
        if item.scope != 0 || !matches!(item.kind, ItemKind::Enum { .. }) {
            return None;
        }
        let key = format!("variant {} {field}", item.uid);
        let mut types = source.facts.outputs.iter().filter(|(k, _)| k == &key);
        let (_, owner) = types.next()?;
        (types.next().is_none()
            && source.facts.items.iter().any(|t| {
                t.scope == 0
                    && t.name == *owner
                    && matches!(t.kind, ItemKind::Struct { .. } | ItemKind::Enum { .. })
            }))
        .then_some((f, owner.as_str()))
    }

    // Resolve a qualified producer at its binding, including the module
    // path. An unrelated local constructor can have the same leaf name.
    fn projected(
        &self,
        pairs: &Pairs<'_>,
        src: &str,
        key: &str,
        name: &str,
    ) -> Option<(usize, String)> {
        use super::{Ns, Pos, Res};
        if let Some(call) = key.strip_prefix("qualified ") {
            let (line, fun) = call.split_once(' ')?;
            let uid = (*pairs.calls.get(&(src, line.parse().ok()?, fun))?)?;
            let types = pairs.outputs.get(&format!("returned path {uid}"))?;
            if types.len() != 1 {
                return None;
            }
            let written = *types.iter().next()?;
            let (module, owner) = written.rsplit_once("::")?;
            let target = (*pairs.methods.get(&(owner, name))?)?;
            let actual = crate::resolve::RustModule::new(&self.world.symbols[target].file);
            return actual
                .path()
                .iter()
                .map(String::as_str)
                .eq(module.split("::"))
                .then(|| (target, format!("{fun}() -> {written}")));
        }
        let mut words = key.strip_prefix("project ")?.split(' ');
        let shape = words.next()?;
        let scope = words.next()?.parse().ok()?;
        let written = words.next()?;
        let path: Vec<_> = written.split("::").map(str::to_owned).collect();
        let file = *self
            .by_path
            .get(self.world.symbols[*self.symbols.get(src)?].file.as_str())?;
        let pos = Pos {
            file,
            scope,
            module: self.sole_instance(file, scope)?,
        };
        if shape == "field" {
            let field = words.next()?;
            let (f, owner) = self.variant_field(pos, &path, field)?;
            let target = (*pairs.methods.get(&(owner, name))?)?;
            return (self.files[f].path == self.world.symbols[target].file)
                .then(|| (target, format!("{written}::{field} -> {owner}")));
        }
        let owner = (*pairs.unique.get(name)?)?;
        let target = (*pairs.methods.get(&(owner, name))?)?;
        if shape == "boxed" {
            let Res::Found(Def::Item(f, i)) = self.path(pos, &path, Ns::Type, 0) else {
                return None;
            };
            let source = &self.files[f];
            let item = &source.facts.items[i as usize];
            if !matches!(item.kind, ItemKind::Enum { .. }) {
                return None;
            }
            let variant = words.next()?;
            let key = format!("boxed {} {variant}", item.uid);
            let mut types = source.facts.outputs.iter().filter(|(k, _)| k == &key);
            let inner = types.next()?.1.as_str();
            let ty = pairs.aliases.get(inner).copied().flatten().unwrap_or(inner);
            return (types.next().is_none() && ty == owner).then(|| {
                (
                    target,
                    format!("{written}::{variant}(Box<{inner}>) -> {owner}"),
                )
            });
        }
        if shape == "clone" {
            let Res::Found(Def::Item(f, i)) = self.path(pos, &path, Ns::Type, 0) else {
                return None;
            };
            let item = &self.files[f].facts.items[i as usize];
            return (self.is_type((f, i))
                && item.scope == 0
                && item.name == owner
                && self.files[f].path == self.world.symbols[target].file)
                .then(|| (target, format!("cloned {owner}")));
        }
        let (file, uid, associated) = match self.path(pos, &path, Ns::Value, 0) {
            Res::Found(Def::Item(f, i)) => {
                let item = &self.files[f].facts.items[i as usize];
                if !matches!(item.kind, ItemKind::Fn) {
                    return None;
                }
                (f, &item.uid, false)
            }
            Res::Found(Def::Assoc(f, i)) => {
                let facts = &self.files[f].facts;
                let a = &facts.assocs[i as usize];
                let ScopeKind::Impl {
                    self_type: Some(layer),
                    trait_path,
                    ..
                } = &facts.scopes[a.owner as usize].kind
                else {
                    return None;
                };
                if layer.path != [owner]
                    || !trait_path.is_empty()
                    || self.files[f].path != self.world.symbols[target].file
                {
                    return None;
                }
                let AssocKind::Fn {
                    receiver: SelfKind::None,
                    returns,
                    body: true,
                } = &a.kind
                else {
                    return None;
                };
                if shape == "Option" {
                    let ty = returns.as_ref()?;
                    if ty.path.last()? != "Option"
                        || !ty.args.first().is_some_and(|t| t == "Self" || t == owner)
                    {
                        return None;
                    }
                    return Some((target, format!("{written}() -> Option<{owner}>")));
                }
                (f, &a.uid, true)
            }
            _ => return None,
        };
        let key = format!("nested {uid}");
        (shape == "ResultOption"
            && self.files[file]
                .facts
                .outputs
                .iter()
                .any(|(k, t)| k == &key && (t == owner || associated && t == "Self")))
        .then(|| (target, format!("{written}() -> Result<Option<{owner}>>")))
    }

    fn passed(
        &self,
        pairs: &Pairs<'_>,
        src: &str,
        key: &str,
        name: &str,
    ) -> Option<(usize, String)> {
        use super::{Ns, Pos, Res};
        let mut words = key.split_whitespace();
        let line = words.next()?.parse().ok()?;
        let fun = words.next()?;
        let slot = words.next()?;
        let uid = (*pairs.calls.get(&(src, line, fun))?)?;
        let types = pairs.outputs.get(&format!("passed {slot} {uid}"))?;
        if types.len() != 1 {
            return None;
        }
        let path: Vec<_> = types
            .iter()
            .next()?
            .split("::")
            .map(str::to_owned)
            .collect();
        let owner = path.last()?.as_str();
        let target = (*pairs.methods.get(&(owner, name))?)?;
        // Check a qualified parameter in the callee's module. A
        // different library may export a type with the same leaf.
        let file = *self
            .by_path
            .get(self.world.symbols[*self.symbols.get(uid)?].file.as_str())?;
        let pos = Pos {
            file,
            scope: 0,
            module: self.sole_instance(file, 0)?,
        };
        let Res::Found(Def::Item(f, i)) = self.path(pos, &path, Ns::Type, 0) else {
            return None;
        };
        (self.is_type((f, i))
            && self.files[f].facts.items[i as usize].name == owner
            && self.files[f].path == self.world.symbols[target].file)
            .then(|| (target, format!("argument to {fun} -> {owner}")))
    }

    // A field name alone is ambiguous. Read its declaration in the
    // caller's struct and follow at most one concrete type alias.
    fn member_hint(
        &self,
        pairs: &Pairs<'_>,
        src: &str,
        name: &str,
        key: &str,
    ) -> Option<(usize, String)> {
        let symbol = &self.world.symbols[*self.symbols.get(src)?];
        // A trait implementation spells its owner as <Type as Trait>.
        let (qualified, _) = symbol.name.rsplit_once("::")?;
        let owner = qualified
            .strip_prefix('<')
            .and_then(|q| q.split_once(" as "))
            .map_or(qualified, |(ty, _)| ty);
        let field = |key: &str| *pairs.fields.get(&(symbol.file.as_str(), owner, key))?;
        let (ty, label) = if let Some(key) = key.strip_prefix("member ") {
            let layer = field(key)?;
            if layer.path.last()? != "Option" {
                return None;
            }
            let [arg] = layer.args.as_slice() else {
                return None;
            };
            let ty = arg.split('<').next()?.rsplit("::").next()?;
            if let Some(old) = pairs.component(src, &format!("Option .{key}"), name)
                && pairs.methods.get(&(ty, name)) == Some(&Some(old.0))
            {
                return Some(old);
            }
            if arg.contains("::") {
                return None;
            }
            (ty, format!("{owner}.{key}"))
        } else {
            let key = key.strip_prefix("mapped ")?;
            let (key, fun) = key.split_once(' ')?;
            let [inner] = field(key)?.path.as_slice() else {
                return None;
            };
            let method = (*pairs.methods.get(&(inner, fun))?)?;
            let uid = &self.world.symbols[method].uid;
            let types = pairs.outputs.get(&format!("nested {uid}"))?;
            if types.len() != 1 {
                return None;
            }
            (*types.iter().next()?, format!("{owner}.{key}.{fun}()"))
        };
        let ty = pairs.aliases.get(ty).copied().flatten().unwrap_or(ty);
        let target = (*pairs.methods.get(&(ty, name))?)?;
        // The field's declared type alone cannot prove which trait is in scope.
        (!self.world.symbols[target].name.starts_with('<'))
            .then(|| (target, format!("{label} -> {ty}")))
    }

    // Rust Reference, "Call expressions" and "Method-call expressions".
    // A qualified call can name a free function rather than an associated
    // constructor. Resolve the function at the call, its declared result
    // at the definition, then probe the method from the calling module.
    fn function_result(
        &self,
        pairs: &Pairs<'_>,
        src: &str,
        name: &str,
        receiver: &super::Receiver,
    ) -> Option<(usize, String)> {
        use super::{Args, Ns, Pos, Projection, Receiver, Res};
        let Receiver::Ctor {
            scope,
            path,
            method,
            projection: Projection::Direct,
        } = receiver
        else {
            return None;
        };
        let caller = &self.world.symbols[*self.symbols.get(src)?];
        let file = *self.by_path.get(caller.file.as_str())?;
        let pos = Pos {
            file,
            scope: *scope,
            module: self.sole_instance(file, *scope)?,
        };
        let mut function = path.clone();
        function.push(method.clone());
        let Res::Found(def @ Def::Item(f, i)) = self.path(pos, &function, Ns::Value, 0) else {
            return None;
        };
        let item = &self.files[f].facts.items[i as usize];
        if !matches!(item.kind, ItemKind::Fn) || self.macro_probe(pos, None) {
            return None;
        }
        let uid = &self.world.symbols[self.symbol(def)?].uid;
        let owner = pairs.single(&format!("returned value {uid}"))?;
        let at = Pos {
            file: f,
            scope: item.scope,
            module: self.sole_instance(f, item.scope)?,
        };
        let result = self.path(at, &[owner.to_owned()], Ns::Type, 0);
        let Res::Found(Def::Item(file, item)) = self.type_def(result, 0) else {
            return None;
        };
        let ty = (file, item);
        if !self.is_type(ty) {
            return None;
        }
        let Res::Found(found @ Def::Assoc(..)) =
            self.method_on(pos, ty, name, false, receiver, &Args::Unknown)
        else {
            return None;
        };
        Some((
            self.symbol(found)?,
            format!("{}() -> {owner}", function.join("::")),
        ))
    }

    // An ambiguous accessor spelling is useful only once the type
    // of each intermediate value is known. A global method name on
    // its own never supplies a receiver.
    fn declared_projection(
        &self,
        pairs: &Pairs<'_>,
        src: &str,
        name: &str,
        key: &str,
        receiver: &super::super::Receiver,
        cfg: &[String],
    ) -> Option<(usize, String)> {
        let result = (*pairs.unique.get(name)?)?;
        let target = (*pairs.methods.get(&(result, name))?)?;
        let caller = &self.world.symbols[*self.symbols.get(src)?];
        let path = &caller.file;
        let method = |ty: &str, fun: &str| {
            let id = (*pairs.methods.get(&(ty, fun))?)?;
            let symbol = &self.world.symbols[id];
            if symbol.name.starts_with('<') {
                return None;
            }
            let ret = pairs.single(&format!("chain-result {}", symbol.uid))?;
            Some((symbol, ret))
        };
        let (ty, label) = if let Some(key) = key.strip_prefix("iterator ") {
            let (owner, producer) = key.split_once(' ')?;
            let id = (*pairs.methods.get(&(owner, producer))?)?;
            if self.world.symbols[id].name.starts_with('<') {
                return None;
            }
            (
                pairs.single(&format!("predicate {key}"))?,
                format!("{owner}::{producer}() item"),
            )
        } else {
            let (owner, _) = caller.name.rsplit_once("::")?;
            if let Some(key) = key.strip_prefix("through ") {
                let mut words = key.split_whitespace();
                let accessor = words.next()?;
                let member = words.next()?;
                let fun = words.next()?;
                let (getter, view) = method(owner, accessor)?;
                if getter.file != *path {
                    return None;
                }
                let field = (*pairs.fields.get(&(path, view, member))?)?;
                let [inner] = field.path.as_slice() else {
                    return None;
                };
                let (_, ret) = method(inner, fun)?;
                (ret, format!("{view}.{member}.{fun}()"))
            } else {
                let super::super::Receiver::SelfField(fields) = receiver else {
                    return None;
                };
                let ([field], [guard]) = (fields.as_slice(), cfg) else {
                    return None;
                };
                let key = format!("{path} guard {owner}.{field} {guard}");
                (
                    pairs.single(&key)?,
                    format!("{owner}.{field} under cfg({guard})"),
                )
            }
        };
        (ty == result).then(|| (target, format!("{label} -> {result}")))
    }

    pub(in crate::mvp_index::rust) fn pair_hints(
        &self,
        proven: &[Option<usize>],
        prior: &[CallHint],
    ) -> Vec<CallHint> {
        let mut pairs = self.result_pairs();
        // A callback or return type belongs to a specific function. If
        // two calls on one line could supply it, neither is a witness.
        for (edge, answer) in self.world.edges.iter().zip(proven) {
            if edge.kind == EdgeKind::Call {
                pairs
                    .calls
                    .entry((&edge.src, edge.line, &edge.target))
                    .and_modify(|slot| *slot = None)
                    .or_insert_with(|| answer.map(|id| self.world.symbols[id].uid.as_str()));
            }
        }
        let known: HashSet<_> = prior.iter().map(|h| (&h.src, h.line, &h.dst)).collect();
        self.world
            .edges
            .iter()
            .zip(proven)
            .filter_map(|(edge, answer)| {
                if answer.is_some()
                    || edge.kind != EdgeKind::Call
                    || !(edge.context.starts_with("local") || edge.context.starts_with("method"))
                {
                    return None;
                }
                let ctx = Context::decode(&edge.context)?;
                let Form::Method {
                    name,
                    producer,
                    payload,
                    local,
                    receiver,
                    chain,
                    ..
                } = ctx.form
                else {
                    return None;
                };
                if (producer.is_empty()
                    && payload.is_empty()
                    && ctx.cfg.is_empty()
                    && !matches!(receiver, super::Receiver::Ctor { .. })
                    && !local.as_ref().is_some_and(|l| l.passed.is_some()))
                    || cfg::is_false(&ctx.cfg)
                {
                    return None;
                }
                let (index, label) = pairs
                    .destination(&producer, &name)
                    .and_then(|dest| {
                        if !producer.starts_with('.') && producer.contains('(') {
                            self.imported_result(
                                &edge.src,
                                local.as_ref()?.scope,
                                &producer,
                                (*pairs.unique.get(name.as_str())?)?,
                            )?;
                        }
                        Some(dest)
                    })
                    .or_else(|| pairs.component(&edge.src, &payload, &name))
                    .or_else(|| self.projected(&pairs, &edge.src, &payload, &name))
                    .or_else(|| {
                        if chain.is_some() {
                            return None;
                        }
                        self.passed(&pairs, &edge.src, local.as_ref()?.passed.as_deref()?, &name)
                    })
                    .or_else(|| self.member_hint(&pairs, &edge.src, &name, &payload))
                    .or_else(|| {
                        self.declared_projection(
                            &pairs, &edge.src, &name, &payload, &receiver, &ctx.cfg,
                        )
                    })
                    .or_else(|| self.function_result(&pairs, &edge.src, &name, &receiver))?;
                let dst = &self.world.symbols[index].uid;
                if known.contains(&(&edge.src, edge.line, dst)) {
                    return None;
                }
                Some(CallHint {
                    src: edge.src.clone(),
                    dst: dst.clone(),
                    line: edge.line,
                    evidence: CallEvidence::UniqueMethod(label),
                })
            })
            .collect()
    }
}
