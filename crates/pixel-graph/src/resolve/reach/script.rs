// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Conservative reach for the unresolved part of a TS/JS caller list.
//! This reads the resolver's receiver marks and the graph's import bindings.
//! It never promotes a possible caller to an edge.

use rustc_hash::FxHashSet;

use crate::extract::{MEMBER_REFERENCE, SCRIPT_LANGS_SQL, parse_file};
use crate::resolve::split_method_receiver;
use crate::store::{GraphStore, StoreError, SymbolKind, SymbolRow};

pub(super) fn may_reach(store: &GraphStore, target: &SymbolRow) -> Result<bool, StoreError> {
    let mut stmt = store.conn().prepare_cached(&format!(
        "SELECT u.file_id, u.receiver, u.kind, e.sig
         FROM unresolved_calls u JOIN files f ON f.id = u.file_id
         LEFT JOIN symbols e ON e.id = u.enclosing_symbol_id
         WHERE u.name = ?1 AND f.lang IN {SCRIPT_LANGS_SQL}"
    ))?;
    let mut rows = stmt.query([&target.name])?;
    while let Some(row) = rows.next()? {
        let file = row.get(0)?;
        let raw: Option<String> = row.get(1)?;
        let receiver = if row.get::<_, String>(2)? == "references" {
            // A bare callback stores the receiving call in this column.
            raw.as_deref()
                .and_then(|s| s.strip_prefix(MEMBER_REFERENCE))
                .and_then(|member| member.split_once(' '))
                .map(|(obj, _)| obj)
        } else {
            raw.as_deref()
        };
        let (receiver, typed) = split_method_receiver(receiver);
        let Some(obj) = receiver else {
            // A bare name is a lexical binding, never a class method (#1511).
            if target.kind == SymbolKind::Function
                && (file == target.file_id
                    || imports_target(store, file, target.file_id, &target.name)?.unwrap_or(false))
            {
                return Ok(true);
            }
            continue;
        };
        let sig: Option<String> = row.get(3)?;
        let param = if typed {
            None
        } else {
            sig.as_deref().and_then(|s| parameter_type(s, obj))
        };
        if typed || param.is_some() {
            if target.kind == SymbolKind::Method {
                let ty = param.as_deref().unwrap_or(obj);
                let owner = target.qualified.rsplit_once('.').map(|(class, _)| class);
                if owner.is_none_or(|class| class.rsplit('.').next() == Some(ty))
                    || imports_target(store, file, target.file_id, ty)?.unwrap_or(false)
                {
                    return Ok(true);
                }
            }
            continue;
        }
        // Unbound value receivers, including chained expressions, may
        // carry a function or an instance of a class we cannot identify.
        if imports_target(store, file, target.file_id, obj)?.unwrap_or(true) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// None means no named binding. Follow resolved imports through barrels.
/// An unresolved binding cannot rule out a caller. Cycles terminate on file ID.
fn imports_target(
    store: &GraphStore,
    file: i64,
    target: i64,
    binding: &str,
) -> Result<Option<bool>, StoreError> {
    let mut todo = Vec::new();
    for import in store.imports_from(file)? {
        if import.bindings.iter().any(|b| b.local == binding) {
            let Some(id) = import.resolved_file_id else {
                return Ok(Some(true));
            };
            todo.push(id);
        }
    }
    if todo.is_empty() {
        return Ok(None);
    }
    let mut seen = FxHashSet::default();
    while let Some(id) = todo.pop() {
        if id == target {
            return Ok(Some(true));
        }
        if seen.insert(id) {
            todo.extend(
                store
                    .imports_from(id)?
                    .into_iter()
                    .filter_map(|row| row.resolved_file_id),
            );
        }
    }
    Ok(Some(false))
}

/// Only accept a direct, nominal parameter annotation in the stored
/// declaration. Missing, truncated and dynamic types remain unknown.
fn parameter_type(signature: &str, receiver: &str) -> Option<String> {
    if !signature.contains(':') || !signature.contains(receiver) {
        return None;
    }
    let bytes = signature.as_bytes();
    let tree = parse_file("signature.ts", bytes)?;
    let root = tree.root_node();
    let mut cursor = root.walk();
    // The declaration may end just after the opening brace. Only the
    // parameter list needs to be complete.
    let params = loop {
        if cursor.node().kind() == "formal_parameters" {
            break cursor.node();
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return None;
            }
        }
    };
    if params.has_error()
        || params
            .prev_named_sibling()
            .is_some_and(|node| node.kind() == "type_parameters")
    {
        return None;
    }
    let mut walk = params.walk();
    for arg in params.named_children(&mut walk) {
        let Some(pattern) = arg.child_by_field_name("pattern") else {
            continue;
        };
        if pattern.utf8_text(bytes).ok()? == receiver {
            let ty = arg.child_by_field_name("type")?.named_child(0)?;
            return (ty.kind() == "type_identifier").then(|| signature[ty.byte_range()].to_owned());
        }
    }
    None
}
