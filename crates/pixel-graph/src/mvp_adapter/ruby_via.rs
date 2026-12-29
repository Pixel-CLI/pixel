// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Read-only caller evidence. Ruby searches prepended modules before the
//! receiving class. `super` continues on that receiver's chain, which may
//! include another wrapper. A possible continuation is not a direct call
//! and must never become an occurrence that rename can rewrite.

use std::path::Path;

use crate::extract::parse_file;
use crate::store::{EdgeKind, EdgeRow, GraphStore, StoreError, SymbolKind, SymbolRow, Tier};

/// Exact calls to a wrapper that may forward to `target`, with the name
/// of the wrapper. Keep the actual direct destination on each edge. Only
/// the caller query adds the indirect interpretation.
pub fn via_super(
    root: &Path,
    store: &GraphStore,
    target: &SymbolRow,
) -> Result<Vec<(EdgeRow, String)>, StoreError> {
    let Some((owner, name)) = target.qualified.rsplit_once('#') else {
        return Ok(Vec::new());
    };
    if target.kind != SymbolKind::Method
        || !super::ruby_switch::is_hybrid(store)?
        || !store
            .file_by_id(target.file_id)?
            .is_some_and(|f| f.lang == "ruby")
    {
        return Ok(Vec::new());
    }
    // Require one definition of X#m. The receiver on an RSpec call
    // through described_class is already normalized to X.new. Do not
    // connect a shared wrapper to all of the jobs that include it.
    let receiver = format!("{owner}.new");
    let mut query = store.conn().prepare(
        "SELECT DISTINCT w.id FROM symbols w JOIN edges e ON e.dst_id=w.id
         JOIN files f ON f.id=w.file_id
         WHERE w.name=?1 AND w.kind='method' AND w.id<>?2 AND f.lang='ruby'
           AND e.kind='calls' AND e.tier='exact' AND e.receiver=?3 AND e.callee=?1
           AND NOT EXISTS (SELECT 1 FROM symbols d
             WHERE d.name=?1 AND d.qualified=?4 AND d.id<>?2)",
    )?;
    let ids = query.query_map(
        rusqlite::params![name, target.id, receiver, target.qualified],
        |r| r.get::<_, i64>(0),
    )?;
    let mut out = Vec::new();
    for id in ids {
        let Some(wrapper) = store.symbol_by_id(id?)? else {
            continue;
        };
        let Some(file) = store.file_by_id(wrapper.file_id)? else {
            continue;
        };
        if !wrapper.qualified.ends_with(&format!("#{name}")) {
            continue;
        }
        let Some(bytes) = super::indexed_source(root, &file) else {
            continue;
        };
        if !forwards(&file.path, &bytes, &wrapper) {
            continue;
        }
        for edge in store.edges_to(wrapper.id, Some(EdgeKind::Calls))? {
            if edge.receiver.as_deref() == Some(&receiver)
                && edge.callee.as_deref() == Some(name)
                && edge.tier == Tier::Exact
            {
                out.push((edge, wrapper.qualified.clone()));
            }
        }
    }
    Ok(out)
}

/// A generated method the main graph could not pair may be a Rails
/// delegate to a view context. Only an exact call to that delegate can
/// explain an unresolved helper call. The context's actual class and
/// mixins are dynamic, so the helper itself remains probable.
pub fn via_view_context(
    root: &Path,
    store: &GraphStore,
    target: &SymbolRow,
) -> Result<Vec<(EdgeRow, String)>, StoreError> {
    use mvp_model::Graph;
    let Some((owner, name)) = target.qualified.rsplit_once('#') else {
        return Ok(vec![]);
    };
    if target.kind != SymbolKind::Method
        || !owner.ends_with("Helper")
        || !store
            .file_by_id(target.file_id)?
            .is_some_and(|f| f.lang == "ruby" && f.path.starts_with("app/helpers/"))
        || !super::ruby_switch::is_hybrid(store)?
    {
        return Ok(vec![]);
    }
    // A proven delegate may bypass native resolution entirely. Read
    // the original unresolved token even when no guess needed undoing.
    // Require one helper definition and one position per source line.
    let mut query = store.conn().prepare(
        "SELECT u.enclosing_symbol_id,u.site_line,u.site_byte,f.path
         FROM unresolved_calls u JOIN files f ON f.id=u.file_id
         WHERE u.kind='calls' AND u.name=?2 AND u.receiver IS NULL
           AND u.enclosing_symbol_id IS NOT NULL AND u.site_byte IS NOT NULL
           AND f.lang='ruby' AND f.path GLOB 'app/helpers/*'
           AND NOT EXISTS (SELECT 1 FROM symbols x JOIN files z ON z.id=x.file_id
             WHERE x.id<>?1 AND x.kind='method' AND x.name=?2 AND z.lang='ruby')
           AND NOT EXISTS (SELECT 1 FROM unresolved_calls other
             WHERE other.file_id=u.file_id AND other.kind=u.kind AND other.name=u.name
               AND other.site_line=u.site_line AND other.id<>u.id)",
    )?;
    let rows = query
        .query_map(rusqlite::params![target.id, name], |row| {
            Ok((
                EdgeRow {
                    src_id: row.get(0)?,
                    dst_id: target.id,
                    site_line: row.get(1)?,
                    site_byte: row.get(2)?,
                    kind: EdgeKind::Calls,
                    tier: Tier::Probable,
                    receiver: None,
                    callee: Some(name.to_owned()),
                },
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if rows.is_empty() || pixel_git::sidecar::check(root).is_err() {
        return Ok(vec![]);
    }
    let Some(generation) = store.meta_get(super::ruby_switch::RUBY_GENERATION_KEY)? else {
        return Ok(vec![]);
    };
    let Ok(index) = mvp_store::Store::open(&pixel_git::sidecar::dir(root)) else {
        return Ok(vec![]);
    };
    if !index.provenance().is_ok_and(|p| p.generation == generation) {
        return Ok(vec![]);
    }
    let mut files = std::collections::BTreeMap::new();
    let mut out = Vec::new();
    for (row, path) in rows {
        let Some((edges, defs)) = files
            .entry(path.clone())
            .or_insert_with(|| Some((index.edges_of(&path).ok()?, index.symbols(&path).ok()?)))
        else {
            continue;
        };
        if let Some(via) = view_delegate(edges, defs, name, row.site_line) {
            out.push((row, via));
        }
    }
    Ok(out)
}

fn view_delegate(
    edges: &[mvp_model::Edge],
    defs: &[mvp_model::Symbol],
    name: &str,
    line: u32,
) -> Option<String> {
    use crate::mvp_index::ruby::{Context, DELEGATE};
    // The companion index identifies calls by line. Do not mix two
    // receivers that use the same spelling on that line.
    let mut calls = edges
        .iter()
        .filter(|e| e.kind == mvp_model::EdgeKind::Call && e.line == line && e.target == name);
    let call = calls.next()?;
    if calls.next().is_some() || !Context::decode(&call.context).qualifier.is_empty() {
        return None;
    }
    let uid = call.dst.as_ref()?;
    let wrapper = defs.iter().find(|d| d.uid == *uid)?;
    let (owner, method) = wrapper.name.rsplit_once('#')?;
    let caller = defs.iter().find(|d| d.uid == call.src)?;
    if method != name || caller.name.rsplit_once('#')?.0 != owner {
        return None;
    }
    let receiver = edges.iter().find(|e| {
        e.src == *uid
            && e.kind == mvp_model::EdgeKind::Reference
            && Context::decode(&e.context).qualifier == DELEGATE
    })?;
    // A prefix can change which method is actually sent to the context.
    let field = receiver.target.as_str();
    if !matches!(field, "context" | "view_context" | "helpers")
        || !wrapper
            .signature
            .strip_prefix("delegate ")?
            .strip_suffix(&format!(", to: :{field}"))?
            .split(',')
            .any(|arg| arg.trim().strip_prefix(':') == Some(name))
    {
        return None;
    }
    Some(format!("{} → {field}", wrapper.name))
}

fn forwards(path: &str, bytes: &[u8], wrapper: &SymbolRow) -> bool {
    let Some(tree) = parse_file(path, bytes) else {
        return false;
    };
    let mut pending = vec![tree.root_node()];
    let mut found = None;
    while let Some(node) = pending.pop() {
        let line = node.start_position().row + 1;
        if line > wrapper.start_line as usize
            || node.end_position().row + 1 < wrapper.start_line as usize
        {
            continue;
        }
        if node.kind() == "method"
            && line == wrapper.start_line as usize
            && node.end_position().row + 1 == wrapper.end_line as usize
            && node
                .child_by_field_name("name")
                .is_some_and(|n| &bytes[n.byte_range()] == wrapper.name.as_bytes())
        {
            if found.is_some()
                || node.has_error()
                || !std::iter::successors(node.parent(), tree_sitter::Node::parent)
                    .find(|n| {
                        matches!(
                            n.kind(),
                            "module" | "class" | "singleton_class" | "method" | "singleton_method"
                        )
                    })
                    .is_some_and(|n| n.kind() == "module")
            {
                return false;
            }
            found = node.child_by_field_name("body");
        }
        pending.extend(node.named_children(&mut node.walk()));
    }
    // Do not mistake a comment, a string, self.super or a nested
    // definition for a continuation of this method.
    pending.extend(found);
    while let Some(node) = pending.pop() {
        match node.kind() {
            "super" => return true,
            "method" | "singleton_method" | "class" | "singleton_class" | "module" => {}
            _ => pending.extend(node.named_children(&mut node.walk())),
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_super_expression_in_the_wrapping_method_can_continue_dispatch() {
        let wrapper = SymbolRow {
            id: 1,
            uid: "w.rb#W#run#method".into(),
            file_id: 2,
            name: "run".into(),
            qualified: "W#run".into(),
            kind: SymbolKind::Method,
            start_line: 2,
            end_line: 4,
            sig: "def run".into(),
        };
        for (body, expected) in [
            ("super", true),
            ("yield_if_ready { super() }", true),
            ("# super", false),
            ("'super'", false),
            ("self.super()", false),
            ("def nested; super; end", false),
            ("def self.nested; super; end", false),
        ] {
            let code = format!("module W\n  def run\n    {body}\n  end\nend\n");
            assert_eq!(
                forwards("w.rb", code.as_bytes(), &wrapper),
                expected,
                "{body}"
            );
        }
        // An ordinary class can delegate to a parent, never back down
        // to an override on the receiver.
        assert!(!forwards(
            "w.rb",
            b"class W\n  def run\n    super\n  end\nend\n",
            &wrapper
        ));
    }
}
