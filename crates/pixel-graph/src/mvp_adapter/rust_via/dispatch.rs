// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Traits" and "Trait objects". One required method
//! can have several implementations. A default body can reach one only
//! if that implementation inherits the body. A boxed trait object can
//! reach different implementations through the same expression.

use super::{
    conditional::{function, shared},
    line, token,
};
use crate::mvp_index::rust::{PARSE_BUDGET, item_guards, parse_within};
use crate::store::{EdgeKind, EdgeRow, GraphStore, StoreError, SymbolRow, Tier};
use std::path::Path;
use tree_sitter::Node;

pub(super) fn callers(
    root: &Path,
    store: &GraphStore,
    target: &SymbolRow,
) -> Result<Vec<(EdgeRow, String)>, StoreError> {
    // Limit parsing to a requirement or one of its possible providers.
    let mut query = store.conn().prepare_cached(
        "SELECT sig.id FROM symbols t JOIN symbols sig ON sig.file_id=t.file_id
         AND sig.name=t.name AND sig.trait_signature=1 WHERE t.id=?1
         AND (t.trait_impl=1 OR t.id=sig.id) AND
         (EXISTS(SELECT 1 FROM unresolved_calls u WHERE u.file_id=t.file_id
              AND u.name=t.name AND u.kind='calls' AND u.receiver='.self')
          OR (t.trait_impl=1 AND EXISTS(SELECT 1 FROM edges e
              WHERE e.dst_id=sig.id AND e.kind='calls' AND e.receiver IN ('Self','.self'))))",
    )?;
    let ids = query
        .query_map([target.id], |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if ids.is_empty() {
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
    let mut result = vec![];
    for id in ids {
        let Some(sig) = store.symbol_by_id(id)? else {
            continue;
        };
        let Some(tr) = trait_of(&src, root, &sig) else {
            continue;
        };
        let provider = if id == target.id {
            None
        } else {
            let Some(method) = function(&src, root, target) else {
                continue;
            };
            let Some(imp) = implementation(&src, method) else {
                continue;
            };
            if !implements(&src, imp, tr) {
                continue;
            }
            result.extend(defaults(store, &src, root, &sig, target, imp)?);
            Some(imp)
        };
        let mut stmt = store.conn().prepare_cached(
            "SELECT DISTINCT enclosing_symbol_id,site_line FROM unresolved_calls
             WHERE file_id=?1 AND name=?2 AND receiver='.self' AND kind='calls'
               AND enclosing_symbol_id IS NOT NULL",
        )?;
        let rows = stmt.query_map(rusqlite::params![file.id, sig.name], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?))
        })?;
        for row in rows {
            let (caller, at) = row?;
            let Some(sym) = store.symbol_by_id(caller)? else {
                continue;
            };
            let Some(body) = function(&src, root, &sym) else {
                continue;
            };
            let Some(owner) = implementation(&src, body) else {
                continue;
            };
            let Some(ty) = owner.child_by_field_name("type") else {
                continue;
            };
            let label = if implements(&src, owner, tr)
                && provider.is_none_or(|p| p == owner)
                && defines(&src, owner, &sig.name)
            {
                let Some((name, _)) = sym.qualified.rsplit_once("::") else {
                    continue;
                };
                format!("{tr} for {name}")
            } else if token(&src, ty) == format!("Box<dyn {tr}>")
                && !defines(&src, owner, &sig.name)
                && visible_box(&src, root)
            {
                format!("dyn {tr}")
            } else {
                continue;
            };
            if shared(&src, owner, body, &sig.name, at, true) {
                result.push((
                    EdgeRow {
                        src_id: caller,
                        dst_id: target.id,
                        kind: EdgeKind::Calls,
                        tier: Tier::Probable,
                        site_line: at,
                        site_byte: None,
                        receiver: Some(".self".into()),
                        callee: Some(sig.name.clone()),
                    },
                    label,
                ));
            }
        }
    }
    Ok(result)
}

// Only interpret Box as the prelude type if the file does not shadow it.
fn visible_box(src: &[u8], root: Node) -> bool {
    use crate::mvp_index::rust::{Leaf, use_leaves};
    !root.named_children(&mut root.walk()).any(|n| {
        if n.kind() == "use_declaration" {
            return n
                .child_by_field_name("argument")
                .and_then(|arg| use_leaves(src, arg))
                .is_none_or(|imports| {
                    imports.iter().any(|i| {
                        i.leaf == Leaf::Glob
                            || i.local
                                .as_deref()
                                .is_some_and(|s| s.trim_start_matches("r#") == "Box")
                    })
                });
        }
        n.child_by_field_name("name")
            .is_some_and(|id| token(src, id).trim_start_matches("r#") == "Box")
    })
}

fn trait_of<'a>(src: &'a [u8], root: Node, sig: &SymbolRow) -> Option<&'a str> {
    for item in root
        .named_children(&mut root.walk())
        .filter(|n| n.kind() == "trait_item")
    {
        let name = token(src, item.child_by_field_name("name")?);
        if sig.qualified != format!("{name}::{}", sig.name)
            || item.has_error()
            || !item_guards(src, item).is_empty()
        {
            continue;
        }
        let body = item.child_by_field_name("body")?;
        if body.named_children(&mut body.walk()).any(|n| {
            n.kind() == "function_signature_item"
                && line(n) == sig.start_line
                && item_guards(src, n).is_empty()
                && n.child_by_field_name("name")
                    .is_some_and(|id| token(src, id) == sig.name)
        }) {
            return Some(name);
        }
    }
    None
}

fn implementation<'a>(src: &[u8], method: Node<'a>) -> Option<Node<'a>> {
    let imp = method.parent()?.parent()?;
    (imp.kind() == "impl_item"
        && imp.parent()?.kind() == "source_file"
        && !imp.has_error()
        && item_guards(src, imp).is_empty()
        && item_guards(src, method).is_empty())
    .then_some(imp)
}

fn implements(src: &[u8], imp: Node, tr: &str) -> bool {
    imp.child_by_field_name("trait")
        .is_some_and(|id| id.kind() == "type_identifier" && token(src, id) == tr)
}

fn defines(src: &[u8], imp: Node, name: &str) -> bool {
    imp.child_by_field_name("body").is_some_and(|body| {
        body.named_children(&mut body.walk()).any(|n| {
            n.kind() == "function_item"
                && n.child_by_field_name("name")
                    .is_some_and(|id| token(src, id).trim_start_matches("r#") == name)
        })
    })
}

fn defaults(
    store: &GraphStore,
    src: &[u8],
    root: Node,
    sig: &SymbolRow,
    target: &SymbolRow,
    imp: Node,
) -> Result<Vec<(EdgeRow, String)>, StoreError> {
    let mut hits = vec![];
    for mut edge in store.edges_to(sig.id, Some(EdgeKind::Calls))? {
        if edge.tier != Tier::Exact || !matches!(edge.receiver.as_deref(), Some(".self" | "Self")) {
            continue;
        }
        let Some(caller) = store.symbol_by_id(edge.src_id)? else {
            continue;
        };
        if caller.file_id != sig.file_id || defines(src, imp, &caller.name) {
            continue;
        }
        let Some(node) = function(src, root, &caller) else {
            continue;
        };
        if !node.parent().and_then(|b| b.parent()).is_some_and(|tr| {
            tr.kind() == "trait_item"
                && line(tr) <= sig.start_line
                && tr.end_position().row + 1 >= sig.end_line as usize
        }) {
            continue;
        }
        edge.dst_id = target.id;
        edge.tier = Tier::Probable;
        edge.site_byte = None;
        hits.push((edge, sig.qualified.clone()));
    }
    Ok(hits)
}
