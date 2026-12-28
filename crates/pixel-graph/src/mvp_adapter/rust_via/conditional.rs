// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Conditional compilation" and "Scopes". A call
//! shared by conditional definitions can reach each of them in a
//! different build. Renaming one definition must not rewrite that call.

use super::{line, token};
use crate::mvp_index::rust::{
    Leaf, PARSE_BUDGET, binding_origin, borrow_path, item_guards, opposite_options, parse_within,
    same_receiver, use_leaves,
};
use crate::store::{EdgeKind, EdgeRow, GraphStore, StoreError, SymbolRow, Tier};
use std::path::Path;
use tree_sitter::Node;

pub(super) fn callers(
    root: &Path,
    store: &GraphStore,
    target: &SymbolRow,
) -> Result<Vec<(EdgeRow, String)>, StoreError> {
    let mut stmt = store.conn().prepare_cached(
        "SELECT DISTINCT enclosing_symbol_id,site_line,receiver FROM unresolved_calls
          WHERE name=?1 AND file_id=?2 AND kind='calls' AND enclosing_symbol_id IS NOT NULL
            AND (receiver IS NULL OR receiver='.self')
            AND (EXISTS (SELECT 1 FROM symbols WHERE name=?1 AND file_id=?2
                         AND qualified=?3 AND id<>?4)
                 OR (receiver='.self' AND EXISTS (
                     SELECT 1 FROM symbols AS caller WHERE caller.id=enclosing_symbol_id
                     AND substr(caller.qualified,1,length(caller.qualified)-length(caller.name))
                         =substr(?3,1,length(?3)-length(?1)))))",
    )?;
    let sites = stmt
        .query_map(
            rusqlite::params![target.name, target.file_id, target.qualified, target.id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, u32>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    if sites.is_empty() {
        return Ok(vec![]);
    }
    let Some(file) = store
        .file_by_id(target.file_id)?
        .filter(|f| f.lang == "rust")
    else {
        return Ok(vec![]);
    };
    let Some(src) = super::super::indexed_source(root, &file) else {
        return Ok(vec![]);
    };
    let Some(tree) = parse_within(&src, PARSE_BUDGET) else {
        return Ok(vec![]);
    };
    let root = tree.root_node();
    let Some(def) = function(&src, root, target) else {
        return Ok(vec![]);
    };
    let Some(scope) = def.parent() else {
        return Ok(vec![]);
    };
    let guard = branch(&src, scope, def, &target.name);
    if guard.is_none() && (scope.kind() != "declaration_list" || !unique_method(store, target)?) {
        return Ok(vec![]);
    };
    let mut hits = vec![];
    for (id, site, receiver) in sites {
        let Some(sym) = store.symbol_by_id(id)? else {
            continue;
        };
        let Some(caller) = function(&src, root, &sym) else {
            continue;
        };
        let via = if let Some(label) = &guard {
            if (receiver.is_some() && !same_receiver(&src, caller, def))
                || !in_scope(scope, caller, receiver.is_some())
            {
                continue;
            }
            label.clone()
        } else {
            if receiver.is_none() {
                continue;
            }
            let Some(path) = borrow_path(&src, caller, def) else {
                continue;
            };
            path.to_owned()
        };
        if shared(&src, scope, caller, &target.name, site, receiver.is_some()) {
            hits.push((
                EdgeRow {
                    site_byte: None,
                    src_id: id,
                    dst_id: target.id,
                    kind: EdgeKind::Calls,
                    tier: Tier::Probable,
                    site_line: site,
                    receiver,
                    callee: Some(target.name.clone()),
                },
                via,
            ));
        }
    }
    Ok(hits)
}

pub(super) fn function<'a>(src: &[u8], root: Node<'a>, sym: &SymbolRow) -> Option<Node<'a>> {
    let mut pending = vec![root];
    let mut found = None;
    while let Some(node) = pending.pop() {
        if line(node) > sym.start_line || node.end_position().row + 1 < sym.end_line as usize {
            continue;
        }
        if node.kind() == "function_item"
            && line(node) == sym.start_line
            && node.end_position().row + 1 == sym.end_line as usize
            && node
                .child_by_field_name("name")
                .is_some_and(|n| token(src, n) == sym.name)
        {
            if found.is_some() || node.has_error() {
                return None;
            }
            found = Some(node);
        }
        pending.extend(node.named_children(&mut node.walk()));
    }
    found
}

// A second method for the same owner may be an earlier trait candidate.
// Even when both definitions are visible, their order is not evidence.
pub(super) fn unique_method(store: &GraphStore, target: &SymbolRow) -> Result<bool, StoreError> {
    Ok(store.conn().query_row(
        "SELECT count(*)=1 FROM symbols WHERE file_id=?1 AND name=?2 AND qualified=?3",
        rusqlite::params![target.file_id, target.name, target.qualified],
        |r| r.get(0),
    )?)
}

fn branch(src: &[u8], scope: Node, def: Node, name: &str) -> Option<String> {
    let alternatives: Vec<_> = scope
        .named_children(&mut scope.walk())
        .filter(|n| {
            n.kind() == "function_item"
                && n.child_by_field_name("name")
                    .is_some_and(|id| token(src, id) == name)
        })
        .map(|n| item_guards(src, n))
        .collect();
    match alternatives.as_slice() {
        [a, b] if opposite_options(a, b) => {}
        [a, b, c] => {
            let ([x], [y], [z]) = (a.as_slice(), b.as_slice(), c.as_slice()) else {
                return None;
            };
            let mut guards = [x.as_str(), y.as_str(), z.as_str()];
            guards.sort_unstable();
            if guards != ["not(any(unix,windows))", "unix", "windows"] {
                return None;
            }
        }
        _ => return None,
    }
    Some(format!("cfg({})", item_guards(src, def).first()?))
}

fn in_scope(scope: Node, caller: Node, method: bool) -> bool {
    match scope.kind() {
        "declaration_list"
            if method
                && caller.parent() == Some(scope)
                && scope.parent().is_some_and(|p| {
                    p.kind() == "impl_item" && p.child_by_field_name("trait").is_none()
                }) =>
        {
            true
        }
        "block" if !method && caller.child_by_field_name("body") == Some(scope) => true,
        "source_file"
            if !method
                && caller.parent().is_some_and(|p| {
                    p == scope
                        || (p.kind() == "declaration_list"
                            && p.parent().is_some_and(|i| {
                                i.kind() == "impl_item" && i.parent() == Some(scope)
                            }))
                }) =>
        {
            true
        }
        _ => false,
    }
}

pub(super) fn shared(
    src: &[u8],
    scope: Node,
    caller: Node,
    name: &str,
    site: u32,
    method: bool,
) -> bool {
    let Some(body) = caller.child_by_field_name("body") else {
        return false;
    };
    if !item_guards(src, caller).is_empty() {
        return false;
    }
    let mut pending = vec![body];
    while let Some(node) = pending.pop() {
        if line(node) > site
            || node.end_position().row + 1 < site as usize
            || matches!(
                node.kind(),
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
        if !item_guards(src, node).is_empty() {
            continue;
        }
        if node.kind() == "block" && !method && hides(src, node, scope, name) {
            continue;
        }
        if node.kind() == "call_expression"
            && let Some(f) = node.child_by_field_name("function")
        {
            if method
                && f.kind() == "field_expression"
                && f.child_by_field_name("value")
                    .is_some_and(|n| n.kind() == "self")
                && f.child_by_field_name("field")
                    .is_some_and(|n| line(n) == site && token(src, n) == name)
            {
                return true;
            }
            if !method
                && f.kind() == "identifier"
                && line(f) == site
                && token(src, f) == name
                && binding_origin(src, f).is_none()
            {
                return true;
            }
        }
        pending.extend(node.named_children(&mut node.walk()));
    }
    false
}

/// Rust Reference, "Use declarations". A block import can bind the
/// queried name, including through an alias, without hiding every helper.
fn hides(src: &[u8], block: Node, scope: Node, name: &str) -> bool {
    block.named_children(&mut block.walk()).any(|n| {
        if n.kind() == "use_declaration" {
            return n
                .child_by_field_name("argument")
                .and_then(|arg| use_leaves(src, arg))
                .is_none_or(|imports| {
                    imports.iter().any(|i| {
                        i.leaf == Leaf::Glob
                            || i.local
                                .as_deref()
                                .is_some_and(|id| id.trim_start_matches("r#") == name)
                    })
                });
        }
        block != scope
            && matches!(
                n.kind(),
                "function_item" | "const_item" | "static_item" | "struct_item"
            )
            && n.child_by_field_name("name")
                .is_some_and(|id| token(src, id).trim_start_matches("r#") == name)
    })
}
