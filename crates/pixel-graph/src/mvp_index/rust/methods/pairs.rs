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

    fn component(&self, src: &str, key: &str, name: &str) -> Option<(usize, String)> {
        let owner = (*self.unique.get(name)?)?;
        let index = (*self.methods.get(&(owner, name))?)?;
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
                key.replace("optional-items .", "optional sequence ."),
            )
        };
        if types.len() != 1 || !types.contains(owner) {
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
                if (key.starts_with("callback ") || key.starts_with("returned "))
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

    pub(in crate::mvp_index::rust) fn pair_hints(
        &self,
        proven: &[Option<usize>],
        prior: &[CallHint],
    ) -> Vec<CallHint> {
        let mut pairs = self.result_pairs();
        // A callback or return type belongs to a specific function. If
        // two calls on one line could supply it, neither is a witness.
        for (edge, answer) in self.world.edges.iter().zip(proven) {
            if edge.kind == EdgeKind::Call && !edge.target.contains(['.', ':']) {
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
                    ..
                } = ctx.form
                else {
                    return None;
                };
                if (producer.is_empty() && payload.is_empty()) || cfg::is_false(&ctx.cfg) {
                    return None;
                }
                let (index, label) = pairs
                    .destination(&producer, &name)
                    .and_then(|dest| {
                        if !producer.starts_with('.') && producer.contains('(') {
                            self.imported_result(
                                &edge.src,
                                local?.scope,
                                &producer,
                                (*pairs.unique.get(name.as_str())?)?,
                            )?;
                        }
                        Some(dest)
                    })
                    .or_else(|| pairs.component(&edge.src, &payload, &name))?;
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
