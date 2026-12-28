// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Patterns" and "Scopes". Follow the binding back to a
//! parameter or recursive enum variant. Container names and method dispatch
//! can be shadowed, so these sites belong only in the probable caller view.

use super::{conditional, line, slots, token};
use crate::mvp_index::rust::{PARSE_BUDGET, binding_origin, generics_at, parse_within};
use crate::store::{EdgeKind, EdgeRow, GraphStore, StoreError, SymbolRow, Tier};
use tree_sitter::Node;

pub(super) fn callers(
    root: &std::path::Path,
    store: &GraphStore,
    target: &SymbolRow,
) -> Result<Vec<(EdgeRow, String)>, StoreError> {
    let Some((owner, _)) = target.qualified.rsplit_once("::") else {
        return Ok(vec![]);
    };
    let mut stmt = store.conn().prepare_cached(
        "SELECT DISTINCT enclosing_symbol_id, site_line, receiver FROM unresolved_calls
        WHERE file_id=?1 AND name=?2 AND kind='calls' AND enclosing_symbol_id IS NOT NULL
          AND receiver LIKE '.%' AND receiver<>'.self'",
    )?;
    let sites = stmt
        .query_map(rusqlite::params![target.file_id, target.name], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, u32>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if sites.is_empty() || !conditional::unique_method(store, target)? {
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
    // Avoid parsing every same-name method in a large file on each query.
    let text = std::str::from_utf8(&src).unwrap_or_default();
    if !text.contains(&format!("Vec<{owner}>")) && !text.contains(&format!("Box<{owner}>")) {
        return Ok(vec![]);
    }
    let Some(tree) = parse_within(&src, PARSE_BUDGET) else {
        return Ok(vec![]);
    };
    let root = tree.root_node();
    let Some(def) = conditional::function(&src, root, target) else {
        return Ok(vec![]);
    };
    let Some(provider) = def.parent().and_then(|n| n.parent()) else {
        return Ok(vec![]);
    };
    let Some(params) = slots(def, "parameters") else {
        return Ok(vec![]);
    };
    if provider.parent() != Some(root)
        || provider.kind() != "impl_item"
        || provider.child_by_field_name("trait").is_some()
        || field(&src, provider, "type") != Some(owner)
        || !params.first().is_some_and(|n| n.kind() == "self_parameter")
    {
        return Ok(vec![]);
    }
    let Some(decl) = unique(root.named_children(&mut root.walk()).filter(|n| {
        matches!(n.kind(), "enum_item" | "struct_item") && field(&src, *n, "name") == Some(owner)
    })) else {
        return Ok(vec![]);
    };
    let mut hits = vec![];
    let method = Method {
        name: &target.name,
        owner,
        decl,
        arity: params.len() - 1,
    };
    for (id, site, receiver) in sites {
        let Some(sym) = store.symbol_by_id(id)? else {
            continue;
        };
        let Some(func) = conditional::function(&src, root, &sym) else {
            continue;
        };
        let Some(container) = witness(&src, func, site, &receiver[1..], &method) else {
            continue;
        };
        hits.push((
            EdgeRow {
                site_byte: None,
                src_id: id,
                dst_id: target.id,
                kind: EdgeKind::Calls,
                tier: Tier::Probable,
                site_line: site,
                receiver: Some(receiver),
                callee: Some(target.name.clone()),
            },
            container,
        ));
    }
    Ok(hits)
}

fn field<'a>(src: &'a [u8], node: Node, key: &str) -> Option<&'a str> {
    Some(token(src, node.child_by_field_name(key)?))
}

fn unique<T>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

struct Method<'a> {
    name: &'a str,
    owner: &'a str,
    decl: Node<'a>,
    arity: usize,
}

fn witness(src: &[u8], func: Node, site: u32, local: &str, method: &Method<'_>) -> Option<String> {
    let Method {
        name,
        owner,
        decl,
        arity,
    } = *method;
    let scope = func.parent()?;
    if scope != decl.parent()?
        && !(scope.kind() == "declaration_list" && scope.parent()?.parent()? == decl.parent()?)
    {
        return None;
    }
    if generics_at(src, func)
        .iter()
        .any(|g| g == owner || g == "Vec" || g == "Box")
    {
        return None;
    }
    let mut todo = vec![func.child_by_field_name("body")?];
    let mut found = None;
    while let Some(n) = todo.pop() {
        if line(n) > site
            || n.end_position().row + 1 < site as usize
            || matches!(n.kind(), "function_item" | "impl_item" | "mod_item")
        {
            continue;
        }
        todo.extend(n.named_children(&mut n.walk()));
        if n.kind() != "field_expression"
            || n.parent()?.child_by_field_name("function") != Some(n)
            || line(n.child_by_field_name("field")?) != site
            || field(src, n, "field") != Some(name)
            || field(src, n, "value") != Some(local)
            || slots(n.parent()?, "arguments")?.len() != arity
        {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(n.child_by_field_name("value")?);
    }
    let var = found.filter(|n| n.kind() == "identifier")?;
    container(src, var, func, local, owner, decl)
}

fn container(
    src: &[u8],
    var: Node,
    func: Node,
    local: &str,
    owner: &str,
    decl: Node,
) -> Option<String> {
    let origin = binding_origin(src, var)?;
    let (container, subject) = match origin.kind() {
        "match_arm" => ("Box", var),
        "for_expression" if field(src, origin, "pattern") == Some(local) => {
            ("Vec", origin.child_by_field_name("value")?)
        }
        "closure_expression" if field(src, origin, "parameters")? == format!("|{local}|") => {
            let outer = origin.parent()?.parent()?;
            if slots(outer, "arguments")? != [origin] {
                return None;
            }
            let method = outer.child_by_field_name("function")?;
            let base = method.child_by_field_name("value")?;
            let value = match field(src, method, "field")? {
                "retain" => base,
                "map" if slots(base, "arguments")?.is_empty() => {
                    let iter = base.child_by_field_name("function")?;
                    if field(src, iter, "field")? != "iter" {
                        return None;
                    }
                    iter.child_by_field_name("value")?
                }
                _ => return None,
            };
            ("Vec", value)
        }
        _ => return None,
    };
    if subject.kind() != "identifier" {
        return None;
    }
    let id = token(src, subject);
    let source = binding_origin(src, subject)?;
    let ty = if source == func {
        let param = unique(
            slots(func, "parameters")?
                .into_iter()
                .filter(|n| field(src, *n, "pattern") == Some(id)),
        )?;
        field(src, param, "type")?
    } else if source.kind() == "match_arm" && decl.kind() == "enum_item" {
        variant_type(src, source, id, owner, decl)?
    } else {
        return None;
    };
    let expected = format!("{container}<{owner}>");
    (ty == expected).then_some(expected)
}

fn variant_type<'a>(
    src: &'a [u8],
    arm: Node,
    local: &str,
    owner: &str,
    decl: Node,
) -> Option<&'a str> {
    let pattern = arm.child_by_field_name("pattern")?;
    if pattern.child_by_field_name("condition").is_some() {
        return None;
    }
    let pat = pattern.named_child(0)?;
    let variant = field(src, pat, "type")?
        .strip_prefix(owner)?
        .strip_prefix("::")?;
    let item = unique(
        slots(decl, "body")?
            .into_iter()
            .filter(|n| field(src, *n, "name") == Some(variant)),
    )?;
    let fields = slots(item, "body")?;
    match pat.kind() {
        "struct_pattern" => {
            unique(pat.named_children(&mut pat.walk()).filter(|n| {
                n.kind() == "field_pattern"
                    && n.child_by_field_name("pattern").is_none()
                    && field(src, *n, "name") == Some(local)
            }))?;
            let f = unique(
                fields
                    .into_iter()
                    .filter(|n| field(src, *n, "name") == Some(local)),
            )?;
            field(src, f, "type")
        }
        "tuple_struct_pattern" if pat.named_child_count() == 2 && fields.len() == 1 => {
            let value = pat.named_child(1)?;
            let id = if value.kind() == "ref_pattern" {
                value.named_child(0)?
            } else {
                value
            };
            (token(src, id) == local).then(|| token(src, fields[0]))
        }
        _ => None,
    }
}
