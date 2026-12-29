// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Call expressions" and "Function parameters". A function
//! value supplied at argument i can be called through parameter i. Another
//! invocation may supply something else, so report only probable callers.
//! The evidence belongs to who-calls alone, never to the rename graph.

use crate::mvp_index::rust::{PARSE_BUDGET, attribute_items, callback_name_visible, parse_within};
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

#[derive(serde::Serialize, serde::Deserialize)]
struct Hint {
    src_id: i64,
    line: u32,
    via: String,
    files: Vec<String>,
}

/// Pair both endpoints once, in the same transaction and with the same
/// symbol mapping as direct calls. Preserve the order of witnesses per
/// target. A later witness may still apply when an earlier one is stale.
pub(super) fn publish(
    store: &GraphStore,
    paired: &HashMap<String, i64>,
    hints: Vec<mvp_model::CallHint>,
) -> Result<(), super::BoxErr> {
    let mut groups = BTreeMap::<i64, Vec<Hint>>::new();
    for mvp_model::CallHint {
        src,
        dst,
        line,
        evidence,
    } in hints
    {
        let (Some(&src_id), Some(&dst_id)) = (paired.get(&src), paired.get(&dst)) else {
            continue;
        };
        let mut files = vec![super::uid_file(&src)];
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
                files.push(super::uid_file(uid));
                let mut via = format!("possible implementation of {}", name.escape_debug());
                if let mvp_model::CallEvidence::RootedTrait { root, .. } = evidence {
                    files.push(root.clone());
                    via.push_str(&format!(" via crate root {}", root.escape_debug()));
                }
                via
            }
            mvp_model::CallEvidence::UniqueMethod(witness) => {
                format!("unique method, {}", witness.escape_debug())
            }
            mvp_model::CallEvidence::ModulePath(name) => {
                format!("module path {} (missing library root)", name.escape_debug())
            }
            mvp_model::CallEvidence::ExternPrelude(name) => {
                format!("extern prelude {} (glob may shadow)", name.escape_debug())
            }
            mvp_model::CallEvidence::CrateRoot(entry) => {
                files.push(entry.clone());
                format!("crate root {}", entry.escape_debug())
            }
            mvp_model::CallEvidence::SiblingRoots(roots) => {
                files.extend(roots.iter().cloned());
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
        groups.entry(dst_id).or_default().push(Hint {
            src_id,
            line,
            via,
            files,
        });
    }
    store.conn().execute("DELETE FROM rust_caller_hints", [])?;
    let mut stmt = store
        .conn()
        .prepare_cached("INSERT INTO rust_caller_hints (dst_id, hints) VALUES (?1, ?2)")?;
    for (dst_id, hints) in groups {
        stmt.execute(rusqlite::params![dst_id, serde_json::to_string(&hints)?])?;
    }
    Ok(())
}

// The index normally supplies a cheap generation check. If it has
// disappeared or never backed these rows, prove the same generation
// from all inputs, including files other than the two endpoints. Never
// recreate state during a query.
fn matches_generation(root: &Path, generation: &str, temporary: bool) -> bool {
    use crate::mvp_index;
    use mvp_model::Graph;
    if pixel_git::sidecar::check(root).is_err() {
        return false;
    }
    if !temporary && let Ok(index) = mvp_store::Store::open(&pixel_git::sidecar::dir(root)) {
        return index.provenance().is_ok_and(|p| p.generation == generation);
    }
    let tree = if temporary {
        super::temporary_tree(root).ok()
    } else {
        mvp_index::discover(root)
            .ok()
            .filter(|repo| repo.root() == root)
            .and_then(|repo| repo.scan_without_state().ok())
    };
    let Some(tree) = tree else {
        return false;
    };
    let files: Vec<_> = tree
        .files
        .into_iter()
        .map(|f| mvp_model::FileRow {
            path: f.path,
            lang: f.lang,
            hash: f.hash,
        })
        .collect();
    mvp_index::link::generation_id(&files, &mvp_index::extractor(), &[]) == generation
}

fn add_index_hints(
    root: &Path,
    store: &GraphStore,
    target: &SymbolRow,
    hits: &mut Vec<(EdgeRow, String)>,
) -> Result<(), StoreError> {
    use rusqlite::OptionalExtension;
    let Some(file) = store
        .file_by_id(target.file_id)?
        .filter(|file| file.lang == "rust")
    else {
        return Ok(());
    };
    let Some(generation) = store.meta_get(super::RUST_GENERATION_KEY)? else {
        return Ok(());
    };
    let Some(json) = store
        .conn()
        .query_row(
            "SELECT hints FROM rust_caller_hints WHERE dst_id=?1",
            [target.id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(());
    };
    let temporary = store.meta_get(super::RUST_TEMPORARY_KEY)?.as_deref() == Some("true");
    if super::indexed_source(root, &file).is_none()
        || !matches_generation(root, &generation, temporary)
    {
        return Ok(());
    }
    let Ok(callers) = serde_json::from_str::<Vec<Hint>>(&json) else {
        return Ok(());
    };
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
    'hint: for Hint {
        src_id,
        line: site_line,
        via,
        files,
    } in callers
    {
        for path in files {
            if !current(&path)? {
                continue 'hint;
            }
        }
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
/// forwarding call between free functions in the same file. The supplied
/// function may live in a sibling module named by a super path.
pub fn via_callback(
    root: &Path,
    store: &GraphStore,
    target: &SymbolRow,
) -> Result<Vec<(EdgeRow, String)>, StoreError> {
    if target.kind != SymbolKind::Function || !super::rust_is_walled(store)? {
        return Ok(vec![]);
    }
    let Some(file) = store
        .file_by_id(target.file_id)?
        .filter(|f| f.lang == "rust")
    else {
        return Ok(vec![]);
    };
    // A stripped workspace may retain the qualified reference but have
    // no crate root. Keep the written path and validate both mod items.
    let path = Path::new(&file.path);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let mut origins = HashSet::default();
    let refs = store.edges_to(target.id, Some(EdgeKind::References))?;
    if !refs.is_empty() {
        let mut files = store.conn().prepare_cached(
            "SELECT DISTINCT s.file_id FROM edges e JOIN symbols s ON s.id=e.src_id
             WHERE e.dst_id=?1 AND e.kind='references'",
        )?;
        for id in files.query_map([target.id], |r| r.get::<_, i64>(0))? {
            origins.insert(id?);
        }
    }
    let mut stmt = store.conn().prepare_cached(
        "SELECT file_id,enclosing_symbol_id,site_line FROM unresolved_calls
         WHERE name=?1 AND receiver=?2 AND kind='references' AND enclosing_symbol_id IS NOT NULL",
    )?;
    let rows = stmt.query_map(
        rusqlite::params![target.name, format!("super::{stem}")],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, u32>(2)?,
            ))
        },
    )?;
    let mut supplied = HashSet::default();
    for row in rows {
        let (origin, sym, line) = row?;
        if origin != file.id {
            origins.insert(origin);
            supplied.insert((sym, line));
        }
    }
    if origins.is_empty() {
        return Ok(vec![]);
    }
    let Some(src) = super::indexed_source(root, &file) else {
        return Ok(vec![]);
    };
    let Some(tree) = parse_within(&src, PARSE_BUDGET) else {
        return Ok(vec![]);
    };
    let symbols = store.symbols_in_file(file.id)?;
    let functions = free_functions(&src, tree.root_node(), &symbols);
    let Some(&(_, def)) = functions
        .get(target.name.as_str())
        .filter(|(s, _)| s.id == target.id)
    else {
        return Ok(vec![]);
    };
    let mut hits = vec![];
    if origins.remove(&file.id) {
        hits.extend(callback_sites(
            store,
            target,
            &src,
            &functions,
            &refs,
            &HashSet::default(),
            &target.name,
        )?);
    }
    if origins.is_empty()
        || !def.named_children(&mut def.walk()).any(|n| {
            n.kind() == "visibility_modifier"
                && matches!(token(&src, n), "pub" | "pub(super)" | "pub(crate)")
        })
        || !crate::mvp_index::rust::item_guards(&src, def).is_empty()
    {
        return Ok(hits);
    }
    let qualified = format!("super::{stem}::{}", target.name);
    for origin in origins {
        let Some(caller) = store.file_by_id(origin)? else {
            continue;
        };
        if caller.lang != "rust" || !siblings(root, store, path, Path::new(&caller.path))? {
            continue;
        }
        let Some(text) = super::indexed_source(root, &caller) else {
            continue;
        };
        let Some(ast) = parse_within(&text, PARSE_BUDGET) else {
            continue;
        };
        let items = store.symbols_in_file(origin)?;
        let defs = free_functions(&text, ast.root_node(), &items);
        hits.extend(callback_sites(
            store, target, &text, &defs, &refs, &supplied, &qualified,
        )?);
    }
    hits.sort_by_key(|(e, _)| (e.src_id, e.site_line));
    Ok(hits)
}

// Rust Reference, "Module source filenames". A path attribute or a
// conditional declaration can redirect either child to a different file.
fn siblings(root: &Path, store: &GraphStore, a: &Path, b: &Path) -> Result<bool, StoreError> {
    let Some(dir) = a.parent().filter(|d| Some(*d) == b.parent()) else {
        return Ok(false);
    };
    let mut parent = None;
    for p in [dir.with_extension("rs"), dir.join("mod.rs")] {
        if let Some(f) = store.file_by_path(&p.to_string_lossy())?
            && parent.replace(f).is_some()
        {
            return Ok(false);
        }
    }
    let Some(src) = parent.and_then(|f| super::indexed_source(root, &f)) else {
        return Ok(false);
    };
    let Some(tree) = parse_within(&src, PARSE_BUDGET) else {
        return Ok(false);
    };
    let node = tree.root_node();
    Ok([a, b].iter().all(|p| {
        let mut cursor = node.walk();
        let mut mods = node.named_children(&mut cursor).filter(|m| {
            m.kind() == "mod_item"
                && m.child_by_field_name("name")
                    .is_some_and(|n| Some(token(&src, n)) == p.file_stem().and_then(|s| s.to_str()))
        });
        mods.next().is_some_and(|m| {
            m.child_by_field_name("body").is_none() && attribute_items(m).is_empty()
        }) && mods.next().is_none()
    }))
}

fn callback_sites<'a>(
    store: &GraphStore,
    target: &SymbolRow,
    src: &'a [u8],
    functions: &HashMap<&'a str, (&'a SymbolRow, Node<'a>)>,
    refs: &[EdgeRow],
    supplied: &HashSet<(i64, u32)>,
    initial: &str,
) -> Result<Vec<(EdgeRow, String)>, StoreError> {
    // Breadth first so a converging route keeps the shortest explanation.
    let mut pending = VecDeque::new();
    for (sym, node) in functions.values() {
        if refs.iter().any(|e| e.src_id == sym.id) || supplied.iter().any(|(s, _)| *s == sym.id) {
            pending.push_back((*sym, *node, initial, String::new(), 0));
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
            let callee = token(src, name);
            let site = line(name);
            if depth > 0
                && callee == value
                && callback_name_visible(src, name, value, true)
                && unknown.query_row(rusqlite::params![sym.file_id, sym.id, value, site], |r| {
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
            }) || !callback_name_visible(src, name, callee, false)
            {
                continue;
            }
            for (arg, binding) in argument_pairs(expr, def) {
                if token(src, arg) != value || !callback_name_visible(src, arg, value, depth > 0) {
                    continue;
                }
                if depth == 0
                    && !supplied.contains(&(sym.id, line(arg)))
                    && !refs.iter().any(|e| {
                        e.src_id == sym.id
                            && e.site_line == line(arg)
                            && e.site_byte.is_none_or(|b| b as usize == arg.start_byte())
                    })
                {
                    continue;
                }
                let formal = token(src, binding);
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
    matches!(inner.kind(), "identifier" | "scoped_identifier").then_some(inner)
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
