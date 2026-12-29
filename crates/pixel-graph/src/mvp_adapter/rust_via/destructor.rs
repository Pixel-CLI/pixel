// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Destructors". Passing an owned guard to the prelude
//! drop function may invoke its Drop implementation. A reference does
//! not own the guard. An Option only owns one in the Some case.

use super::{direct_calls, line, slots, token};
use crate::mvp_index::rust::{
    Leaf, PARSE_BUDGET, binding_origin, callback_name_visible, generics_at, parse_within,
    use_leaves,
};
use crate::store::{EdgeKind, EdgeRow, GraphStore, StoreError, SymbolRow, Tier};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::path::Path;
use tree_sitter::Node;

pub(super) fn callers(
    root: &Path,
    store: &GraphStore,
    target: &SymbolRow,
) -> Result<Vec<(EdgeRow, String)>, StoreError> {
    let Some(owner) = target.qualified.strip_suffix("::drop") else {
        return Ok(vec![]);
    };
    let Some(file) = store
        .file_by_id(target.file_id)?
        .filter(|f| f.lang == "rust")
    else {
        return Ok(vec![]);
    };
    let Some(bytes) = super::super::indexed_source(root, &file) else {
        return Ok(vec![]);
    };
    let src = bytes.as_slice();
    let Some(tree) = parse_within(src, PARSE_BUDGET) else {
        return Ok(vec![]);
    };
    let module = tree.root_node();
    if !prelude_drop(src, module, target, owner) {
        return Ok(vec![]);
    }
    let mut query = store.conn().prepare(
        "SELECT DISTINCT enclosing_symbol_id, site_line FROM unresolved_calls
        WHERE file_id=?1 AND name='drop' AND kind='calls' AND receiver IS NULL
          AND enclosing_symbol_id IS NOT NULL",
    )?;
    let sites = query
        .query_map([file.id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?))
        })?
        .collect::<Result<HashSet<_>, _>>()?;
    let functions = functions(src, module);
    let mut hits = Vec::new();
    let symbols = store.symbols_in_file(file.id)?;
    for sym in &symbols {
        let id = sym.id;
        if !sites.iter().any(|&(caller, _)| caller == id) {
            continue;
        }
        let Some(&func) = functions.get(&(sym.start_line, sym.name.as_str())) else {
            continue;
        };
        if func.end_position().row + 1 != sym.end_line as usize
            || generics_at(src, func).iter().any(|param| param == owner)
        {
            continue;
        }
        for (expr, name) in direct_calls(func) {
            let at = line(name);
            if !sites.contains(&(id, at))
                || token(src, name) != "drop"
                || !callback_name_visible(src, name, "drop", false)
            {
                continue;
            }
            let Some(args) = slots(expr, "arguments") else {
                continue;
            };
            let [arg] = args.as_slice() else { continue };
            if arg.kind() != "identifier" {
                continue;
            }
            let Some(origin) = binding_origin(src, *arg) else {
                continue;
            };
            let var = token(src, *arg);
            let via = if origin == func && owned_parameter(src, func, var, owner) {
                format!("drop({var})")
            } else if let Some((init, shape)) = initializer(src, origin, var) {
                let Some(constructor) = init.child_by_field_name("function") else {
                    continue;
                };
                let path = token(src, constructor);
                if !path.starts_with(&format!("{owner}::")) {
                    continue;
                }
                let mut exact = store.conn().prepare_cached(
                    "SELECT d.start_line,d.name FROM edges e JOIN symbols d ON d.id=e.dst_id
                     WHERE e.src_id=?1 AND e.kind='calls' AND e.tier='exact'
                       AND e.site_line=?2 AND d.file_id=?3 AND d.qualified=?4",
                )?;
                let rows = exact
                    .query_map(
                        rusqlite::params![id, line(constructor), file.id, path],
                        |row| Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?)),
                    )?
                    .collect::<Result<Vec<_>, _>>()?;
                // A missing package manifest can leave the constructor
                // itself probable. Follow the same generation-checked
                // suggestion who-calls would show for that constructor.
                let mut projection = Vec::new();
                let (start, method, via) = match rows.as_slice() {
                    [(start, method)] => (*start, method, None),
                    [] => {
                        let mut defs = symbols.iter().filter(|s| s.qualified == path);
                        let (Some(def), None) = (defs.next(), defs.next()) else {
                            continue;
                        };
                        super::add_index_hints(root, store, def, &mut projection)?;
                        let Some((_, via)) = projection
                            .iter()
                            .find(|(e, _)| e.src_id == id && e.site_line == line(constructor))
                        else {
                            continue;
                        };
                        (def.start_line, &def.name, Some(via))
                    }
                    _ => continue,
                };
                let Some(&def) = functions.get(&(start, method.as_str())) else {
                    continue;
                };
                let Some(label) = constructor_path(src, def, owner, var, shape) else {
                    continue;
                };
                match via {
                    Some(via) => format!("{label} via {path} ({via})"),
                    None => label,
                }
            } else {
                continue;
            };
            hits.push((
                EdgeRow {
                    site_byte: None,
                    src_id: id,
                    dst_id: target.id,
                    kind: EdgeKind::Calls,
                    tier: Tier::Probable,
                    site_line: at,
                    receiver: None,
                    callee: Some("drop".into()),
                },
                via,
            ));
        }
    }
    Ok(hits)
}

// Keep only file-level free functions and impl methods. Nested modules can
// have their own guard, Drop trait and prelude imports.
fn functions<'a>(src: &'a [u8], root: Node<'a>) -> HashMap<(u32, &'a str), Node<'a>> {
    let mut found = HashMap::default();
    let mut pending: Vec<_> = root.named_children(&mut root.walk()).collect();
    while let Some(node) = pending.pop() {
        if node.kind() == "impl_item"
            && let Some(body) = node.child_by_field_name("body")
        {
            pending.extend(body.named_children(&mut body.walk()));
        } else if node.kind() == "function_item"
            && !node.has_error()
            && let Some(n) = node.child_by_field_name("name")
        {
            found.insert((line(node), token(src, n)), node);
        }
    }
    found
}

// Match the declared return type itself. A function-pointer parameter
// can have a different -> Result<Self, _> in the very same signature.
fn constructor_path(src: &[u8], def: Node, owner: &str, var: &str, shape: Shape) -> Option<String> {
    let implementation = def.parent()?.parent()?;
    if implementation.kind() != "impl_item"
        || token(src, implementation.child_by_field_name("type")?) != owner
        || def.named_children(&mut def.walk()).any(|n| {
            n.kind() == "function_modifiers"
                && token(src, n).split_whitespace().any(|word| word == "async")
        })
    {
        return None;
    }
    let ret = def.child_by_field_name("return_type")?;
    let ty = token(src, ret.child_by_field_name("type")?);
    let args = slots(ret, "type_arguments")?;
    if token(src, *args.first()?) != "Self" {
        return None;
    }
    match (shape, ty, args.len()) {
        (Shape::Try, "Result", 2) | (Shape::Some, "Option", 1) => Some(format!("drop({var})")),
        (Shape::Plain, "Option", 1) => Some(format!("drop({var}) -> Option<{owner}>")),
        _ => None,
    }
}

fn prelude_drop(src: &[u8], root: Node, target: &SymbolRow, owner: &str) -> bool {
    let mut found = false;
    for item in root.named_children(&mut root.walk()) {
        if item.kind() == "use_declaration" {
            let Some(imports) = item
                .child_by_field_name("argument")
                .and_then(|arg| use_leaves(src, arg))
            else {
                return false;
            };
            if imports
                .iter()
                .any(|i| i.leaf == Leaf::Glob || i.local.as_deref().is_some_and(shadows))
            {
                return false;
            }
        }
        if item
            .child_by_field_name("name")
            .is_some_and(|n| shadows(token(src, n)))
        {
            return false;
        }
        if item.kind() == "impl_item"
            && item
                .child_by_field_name("trait")
                .is_some_and(|n| token(src, n) == "Drop")
            && item
                .child_by_field_name("type")
                .is_some_and(|n| token(src, n) == owner)
            && let Some(body) = item.child_by_field_name("body")
        {
            found |= body.named_children(&mut body.walk()).any(|n| {
                n.kind() == "function_item"
                    && line(n) == target.start_line
                    && n.child_by_field_name("name")
                        .is_some_and(|name| token(src, name) == "drop")
            });
        }
    }
    found
}

fn shadows(name: &str) -> bool {
    matches!(
        name.trim_start_matches("r#"),
        "drop" | "Drop" | "Option" | "Result" | "Some"
    )
}

fn owned_parameter(src: &[u8], func: Node, var: &str, owner: &str) -> bool {
    slots(func, "parameters").is_some_and(|params| {
        params.into_iter().any(|p| {
            p.child_by_field_name("pattern")
                .is_some_and(|n| token(src, n) == var)
                && p.child_by_field_name("type")
                    .is_some_and(|n| token(src, n) == owner)
        })
    })
}

enum Shape {
    Plain,
    Some,
    Try,
}

fn initializer<'a>(src: &[u8], origin: Node<'a>, var: &str) -> Option<(Node<'a>, Shape)> {
    if origin.kind() != "let_declaration" || origin.child_by_field_name("type").is_some() {
        return None;
    }
    let pattern = origin.child_by_field_name("pattern")?;
    let value = origin.child_by_field_name("value")?;
    if token(src, pattern) == var {
        if value.kind() == "try_expression" {
            return Some((value.named_child(0)?, Shape::Try));
        }
        return Some((value, Shape::Plain));
    }
    let pat = token(src, pattern).split_whitespace().collect::<String>();
    if pat == format!("Some({var})") || pat == format!("Some(mut{var})") {
        return Some((value, Shape::Some));
    }
    None
}
