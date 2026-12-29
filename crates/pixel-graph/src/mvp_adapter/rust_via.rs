// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Call expressions" and "Function parameters". A function
//! value supplied at argument i can be called through parameter i. Another
//! invocation may supply something else, so report only probable callers.
//! The evidence belongs to who-calls alone, never to the rename graph.

use crate::mvp_index::rust::{PARSE_BUDGET, callback_name_visible, parse_within};
use crate::store::{EdgeKind, EdgeRow, GraphStore, StoreError, SymbolKind, SymbolRow, Tier};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use tree_sitter::Node;

mod conditional;
mod destructor;
mod dispatch;
mod elements;

const MAX_CALLBACK_HOPS: usize = 2;

/// Only callers_with_via asks for inferred paths, including trait dispatch. No inferred path
/// contributes an editable occurrence.
pub fn indirect_callers(
    root: &Path,
    store: &GraphStore,
    target: &SymbolRow,
) -> Result<Vec<(EdgeRow, String)>, StoreError> {
    if !matches!(
        target.kind,
        SymbolKind::Function | SymbolKind::Method | SymbolKind::Struct
    ) || !super::rust_is_walled(store)?
    {
        return Ok(vec![]);
    }
    if target.kind == SymbolKind::Struct {
        let mut hits = Vec::new();
        add_index_hints(root, store, target, &mut hits)?;
        return Ok(hits);
    }
    if target.kind == SymbolKind::Method && target.name == "drop" {
        return destructor::callers(root, store, target);
    }
    let mut hits = conditional::callers(root, store, target)?;
    if target.kind == SymbolKind::Function {
        hits.extend(via_callback(root, store, target)?);
    } else {
        hits.extend(dispatch::callers(root, store, target)?);
    }
    add_index_hints(root, store, target, &mut hits)?;
    if target.kind == SymbolKind::Method {
        let extra = elements::callers(root, store, target)?;
        if !extra.is_empty() {
            let mut seen: HashSet<_> = hits.iter().map(|(e, _)| (e.src_id, e.site_line)).collect();
            hits.extend(
                extra
                    .into_iter()
                    .filter(|(e, _)| seen.insert((e.src_id, e.site_line))),
            );
        }
    }
    Ok(hits)
}

/// The companion index is optional. Only join a snapshot of the generation
/// used by this graph. A concurrent refresh may already have published another.
fn add_index_hints(
    root: &Path,
    store: &GraphStore,
    target: &SymbolRow,
    hits: &mut Vec<(EdgeRow, String)>,
) -> Result<(), StoreError> {
    use mvp_model::Graph;
    let Some(file) = store
        .file_by_id(target.file_id)?
        .filter(|file| file.lang == "rust")
    else {
        return Ok(());
    };
    let Some(generation) = store.meta_get(super::RUST_GENERATION_KEY)? else {
        return Ok(());
    };
    if pixel_git::sidecar::check(root).is_err() {
        return Ok(());
    }
    let Ok(index) = mvp_store::Store::open(&pixel_git::sidecar::dir(root)) else {
        return Ok(());
    };
    if !index.provenance().is_ok_and(|p| p.generation == generation) {
        return Ok(());
    }
    let pairs = |path: &str| -> Result<HashMap<String, i64>, StoreError> {
        let ours = super::rust_symbols(store, Some(path))?;
        let Ok(theirs) = super::mvp_symbols(&index, path) else {
            return Ok(HashMap::default());
        };
        Ok(super::pair(&ours, &theirs))
    };
    let targets = pairs(&file.path)?;
    let Some((uid, _)) = targets.iter().find(|&(_, &id)| id == target.id) else {
        return Ok(());
    };
    let Ok(callers) = index.possible_callers(uid) else {
        return Ok(());
    };
    if callers.is_empty() || super::indexed_source(root, &file).is_none() {
        return Ok(());
    }
    let mut mapped = HashMap::from_iter([(file.path, targets)]);
    let mut seen: HashSet<_> = hits
        .iter()
        .map(|(edge, _)| (edge.src_id, edge.site_line))
        .collect();
    let mut fresh = HashSet::default();
    let mut current = |path: &str| -> Result<bool, StoreError> {
        if fresh.contains(path) {
            return Ok(true);
        }
        let Some(file) = store.file_by_path(path)? else {
            return Ok(false);
        };
        if super::indexed_source(root, &file).is_none() {
            return Ok(false);
        }
        fresh.insert(path.to_owned());
        Ok(true)
    };
    'hint: for mvp_model::CallHint {
        src,
        line: site_line,
        evidence,
        ..
    } in callers
    {
        let via = match evidence {
            mvp_model::CallEvidence::Macro => "unexpanded macro".to_owned(),
            mvp_model::CallEvidence::SameLocal(peer) => {
                format!("same local as .{}()", peer.escape_debug())
            }
            mvp_model::CallEvidence::TraitDispatch(ref uid)
            | mvp_model::CallEvidence::RootedTrait {
                method: ref uid, ..
            } => {
                let Some(name) = uid.split('#').nth(1) else {
                    continue;
                };
                if !current(&super::uid_file(uid))? {
                    continue;
                }
                let mut via = format!("possible implementation of {}", name.escape_debug());
                if let mvp_model::CallEvidence::RootedTrait { root, .. } = evidence {
                    if !current(&root)? {
                        continue;
                    }
                    via.push_str(&format!(" via crate root {}", root.escape_debug()));
                }
                via
            }
            mvp_model::CallEvidence::UniqueMethod(witness) => {
                format!("unique method, {}", witness.escape_debug())
            }
            mvp_model::CallEvidence::ExternPrelude(name) => {
                format!("extern prelude {} (glob may shadow)", name.escape_debug())
            }
            mvp_model::CallEvidence::CrateRoot(entry) => {
                if !current(&entry)? {
                    continue;
                }
                format!("crate root {}", entry.escape_debug())
            }
            mvp_model::CallEvidence::SiblingRoots(roots) => {
                for path in &roots {
                    if !current(path)? {
                        continue 'hint;
                    }
                }
                format!(
                    "crate root {}",
                    roots
                        .iter()
                        .map(|p| p.escape_debug().to_string())
                        .collect::<Vec<_>>()
                        .join(" -> ")
                )
            }
        };
        let path = super::uid_file(&src);
        if !mapped.contains_key(&path) {
            let Some(file) = store.file_by_path(&path)? else {
                continue;
            };
            if super::indexed_source(root, &file).is_none() {
                continue;
            }
            mapped.insert(path.clone(), pairs(&path)?);
        }
        let Some(&src_id) = mapped[&path].get(&src) else {
            continue;
        };
        if !seen.insert((src_id, site_line)) {
            continue;
        }
        hits.push((
            EdgeRow {
                site_byte: None,
                src_id,
                dst_id: target.id,
                kind: EdgeKind::Calls,
                tier: Tier::Probable,
                site_line,
                receiver: None,
                callee: Some(target.name.clone()),
            },
            via,
        ));
    }
    Ok(())
}

/// Follow a supplied callback through a direct call and at most one
/// forwarding call between free functions in the same file.
pub fn via_callback(
    root: &Path,
    store: &GraphStore,
    target: &SymbolRow,
) -> Result<Vec<(EdgeRow, String)>, StoreError> {
    if target.kind != SymbolKind::Function || !super::rust_is_walled(store)? {
        return Ok(vec![]);
    }
    let refs = store.edges_to(target.id, Some(EdgeKind::References))?;
    if refs.is_empty() {
        return Ok(vec![]);
    }
    let Some(file) = store
        .file_by_id(target.file_id)?
        .filter(|f| f.lang == "rust")
    else {
        return Ok(vec![]);
    };
    let Some(src) = super::indexed_source(root, &file) else {
        return Ok(vec![]);
    };
    let Some(tree) = parse_within(&src, PARSE_BUDGET) else {
        return Ok(vec![]);
    };
    let symbols = store.symbols_in_file(file.id)?;
    let functions = free_functions(&src, tree.root_node(), &symbols);
    if functions
        .get(target.name.as_str())
        .is_none_or(|(s, _)| s.id != target.id)
    {
        return Ok(vec![]);
    }
    // Breadth first so a converging route keeps the shortest explanation.
    let mut pending = VecDeque::new();
    for (sym, node) in functions.values() {
        if refs.iter().any(|e| e.src_id == sym.id) {
            pending.push_back((*sym, *node, target.name.as_str(), String::new(), 0));
        }
    }
    let mut seen = HashSet::default();
    let mut hits = BTreeMap::new();
    let mut unknown = store.conn().prepare(
        "SELECT EXISTS(SELECT 1 FROM unresolved_calls WHERE file_id=?1 AND enclosing_symbol_id=?2
           AND name=?3 AND site_line=?4 AND kind='calls' AND receiver IS NULL)",
    )?;
    while let Some((sym, node, value, via, depth)) = pending.pop_front() {
        if !seen.insert((sym.id, value, depth == 0)) {
            continue;
        }
        let calls = store.edges_from(sym.id, Some(EdgeKind::Calls))?;
        for (expr, name) in direct_calls(node) {
            let callee = token(&src, name);
            let site = line(name);
            if depth > 0
                && callee == value
                && callback_name_visible(&src, name, value, true)
                && unknown.query_row(rusqlite::params![file.id, sym.id, value, site], |r| {
                    r.get::<_, bool>(0)
                })?
            {
                let edge = EdgeRow {
                    site_byte: None,
                    src_id: sym.id,
                    dst_id: target.id,
                    kind: EdgeKind::Calls,
                    tier: Tier::Probable,
                    site_line: site,
                    receiver: None,
                    callee: Some(value.into()),
                };
                hits.entry((sym.id, site, value))
                    .or_insert((edge, via.clone()));
            }
            if depth >= MAX_CALLBACK_HOPS {
                continue;
            }
            let Some(&(next, def)) = functions.get(callee) else {
                continue;
            };
            if !calls.iter().any(|e| {
                e.tier == Tier::Exact
                    && e.site_line == site
                    && e.dst_id == next.id
                    && e.receiver.is_none()
            }) || !callback_name_visible(&src, name, callee, false)
            {
                continue;
            }
            for (arg, binding) in argument_pairs(expr, def) {
                if token(&src, arg) != value || !callback_name_visible(&src, arg, value, depth > 0)
                {
                    continue;
                }
                if depth == 0
                    && !refs.iter().any(|e| {
                        e.src_id == sym.id
                            && e.site_line == line(arg)
                            && e.site_byte.is_none_or(|b| b as usize == arg.start_byte())
                    })
                {
                    continue;
                }
                let formal = token(&src, binding);
                let mut path = format!("{callee}({formal})");
                if depth > 0 {
                    path = format!("{via} -> {path}");
                }
                pending.push_back((next, def, formal, path, depth + 1));
            }
        }
    }
    Ok(hits.into_values().collect())
}

fn token<'a>(src: &'a [u8], node: Node) -> &'a str {
    std::str::from_utf8(&src[node.byte_range()]).unwrap_or_default()
}

fn line(node: Node) -> u32 {
    node.start_position().row as u32 + 1
}

fn slots<'a>(node: Node<'a>, field: &str) -> Option<Vec<Node<'a>>> {
    let list = node.child_by_field_name(field)?;
    let items: Vec<_> = list
        .named_children(&mut list.walk())
        .filter(|n| !n.is_extra())
        .collect();
    (!items.iter().any(|n| n.kind() == "attribute_item")).then_some(items)
}

fn identifier(node: Node) -> Option<Node> {
    let inner = if node.kind() == "reference_expression" {
        node.child_by_field_name("value")?
    } else {
        node
    };
    (inner.kind() == "identifier").then_some(inner)
}

fn free_functions<'a>(
    src: &'a [u8],
    root: Node<'a>,
    symbols: &'a [SymbolRow],
) -> HashMap<&'a str, (&'a SymbolRow, Node<'a>)> {
    let indexed: HashMap<_, _> = symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Function)
        .map(|s| ((s.name.as_str(), s.start_line), s))
        .collect();
    let mut defs = HashSet::default();
    let mut functions = HashMap::default();
    for node in root
        .named_children(&mut root.walk())
        .filter(|n| n.kind() == "function_item")
    {
        let Some(name) = node.child_by_field_name("name") else {
            continue;
        };
        let name = token(src, name);
        // Reject multiple definitions, including conditional alternatives.
        if !defs.insert(name) {
            functions.remove(name);
            continue;
        }
        if !node.has_error()
            && let Some(&sym) = indexed.get(&(name, line(node)))
        {
            functions.insert(name, (sym, node));
        }
    }
    functions
}

fn direct_calls(node: Node) -> Vec<(Node, Node)> {
    let mut todo = vec![node];
    let mut expressions = Vec::new();
    while let Some(expr) = todo.pop() {
        if expr != node
            && matches!(
                expr.kind(),
                "function_item"
                    | "const_item"
                    | "static_item"
                    | "mod_item"
                    | "impl_item"
                    | "trait_item"
                    | "macro_invocation"
            )
        {
            continue;
        }
        todo.extend(expr.named_children(&mut expr.walk()));
        if expr.kind() != "call_expression" {
            continue;
        }
        let Some(name) = expr
            .child_by_field_name("function")
            .filter(|n| n.kind() == "identifier")
        else {
            continue;
        };
        expressions.push((expr, name));
    }
    expressions
}

/// A conditional argument or parameter can shift every subsequent slot.
/// A mutable parameter may be reassigned before the observed call.
fn argument_pairs<'a>(expr: Node<'a>, def: Node<'a>) -> Vec<(Node<'a>, Node<'a>)> {
    let (Some(args), Some(params)) = (slots(expr, "arguments"), slots(def, "parameters")) else {
        return vec![];
    };
    if args.len() != params.len() {
        return vec![];
    }
    args.into_iter()
        .zip(params)
        .filter_map(|(arg, param)| {
            if param
                .named_children(&mut param.walk())
                .any(|n| n.kind() == "mutable_specifier")
            {
                return None;
            }
            let binding = param.child_by_field_name("pattern")?;
            (binding.kind() == "identifier").then_some((identifier(arg)?, binding))
        })
        .collect()
}
