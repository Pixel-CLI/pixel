// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Read-only caller evidence. Ruby searches prepended modules before the
//! receiving class. `super` continues on that receiver's chain, which may
//! include another wrapper. A possible continuation is not a direct call
//! and must never become an occurrence that rename can rewrite.

use std::path::Path;

use crate::build::{content_oid, read_source_file};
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
        if Path::new(&file.path)
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            continue;
        }
        let path = root.join(&file.path);
        if !path.canonicalize().is_ok_and(|p| p.starts_with(root)) {
            continue;
        }
        let Some(bytes) = read_source_file(&path) else {
            continue;
        };
        if content_oid(&bytes) != file.blob_oid || !forwards(&file.path, &bytes, &wrapper) {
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
