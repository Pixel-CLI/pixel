// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Patterns" and "Iterator loops". An Err pattern
//! alone does not distinguish From<E> from From<T> for T. Preserve
//! the producer for a later import and signature check.

use super::{Walker, local_until, named_children, text, types};
use tree_sitter::Node;

fn binding<'a>(w: &Walker, value: Node<'a>) -> Option<Node<'a>> {
    let name = text(w.src, value);
    let (_, decl) = local_until(w, value, &name, false)?;
    let pattern = decl.child_by_field_name("pattern")?;
    (text(w.src, pattern) == name
        && !named_children(decl)
            .iter()
            .any(|n| n.kind() == "mutable_specifier"))
    .then_some(decl)
}

fn source<'a>(w: &Walker, arg: Node<'a>) -> Option<(Node<'a>, bool)> {
    let name = text(w.src, arg);
    let (_, decl) = local_until(w, arg, &name, false)?;
    match decl.kind() {
        "closure_expression" => {
            if types::compact(w.src, decl.child_by_field_name("parameters")?) != format!("|{name}|")
            {
                return None;
            }
            let args = decl.parent()?;
            let method = args.parent()?.child_by_field_name("function")?;
            if args.named_child_count() == 1
                && text(w.src, method.child_by_field_name("field")?) == "map_err"
            {
                Some((method.child_by_field_name("value")?, false))
            } else {
                None
            }
        }
        "match_arm" => {
            if types::compact(w.src, decl.child_by_field_name("pattern")?) != format!("Err({name})")
            {
                return None;
            }
            let value = decl.parent()?.parent()?.child_by_field_name("value")?;
            if value.kind() != "identifier" {
                return Some((value, false));
            }
            let source = binding(w, value)?;
            let init = source.child_by_field_name("value")?;
            match source.kind() {
                "let_declaration" => Some((init, false)),
                "for_expression" if init.kind() == "identifier" => {
                    let outer = binding(w, init)?;
                    let result = outer.child_by_field_name("value")?;
                    let arms = named_children(result.child_by_field_name("body")?);
                    let [ok, err] = arms.as_slice() else {
                        return None;
                    };
                    let item = ok.child_by_field_name("value")?;
                    if outer.kind() != "let_declaration"
                        || result.kind() != "match_expression"
                        || item.kind() != "identifier"
                        || types::compact(w.src, ok.child_by_field_name("pattern")?)
                            != format!("Ok({})", text(w.src, item))
                        || !types::compact(w.src, err.child_by_field_name("pattern")?)
                            .starts_with("Err(")
                    {
                        return None;
                    }
                    Some((result.child_by_field_name("value")?, true))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

// Both branches must use Path's metadata API on the same local.
// Keep the method supplying Path so a changed return type cancels the hint.
fn metadata(w: &Walker, value: Node) -> Option<String> {
    let left = value.child_by_field_name("consequence")?;
    let right = value.child_by_field_name("alternative")?.named_child(0)?;
    let mut origin = None;
    for block in [left, right] {
        let [call]: [Node; 1] = named_children(block).try_into().ok()?;
        let method = call.child_by_field_name("function")?;
        let base = method.child_by_field_name("value")?;
        if base.kind() != "identifier"
            || call.child_by_field_name("arguments")?.named_child_count() != 0
            || !matches!(
                text(w.src, method.child_by_field_name("field")?).as_str(),
                "metadata" | "symlink_metadata"
            )
        {
            return None;
        }
        let decl = binding(w, base)?;
        if decl.kind() != "let_declaration" || origin.replace(decl).is_some_and(|prev| prev != decl)
        {
            return None;
        }
    }
    let join = origin?
        .child_by_field_name("value")?
        .child_by_field_name("function")?;
    let root = join
        .child_by_field_name("value")?
        .child_by_field_name("function")?;
    if text(w.src, join.child_by_field_name("field")?) != "join"
        || root.child_by_field_name("value")?.kind() != "self"
    {
        return None;
    }
    Some(format!(
        "path {}",
        text(w.src, root.child_by_field_name("field")?)
    ))
}

pub(in crate::mvp_index::rust) fn witness(w: &Walker, arg: Node) -> Option<String> {
    let (producer, iteration) = source(w, arg)?;
    let key = if !iteration && producer.kind() == "if_expression" {
        metadata(w, producer)?
    } else {
        let path = super::segments(w.src, producer.child_by_field_name("function")?)?;
        let [import, method] = path.as_slice() else {
            return None;
        };
        if iteration && method != "read_dir" {
            return None;
        }
        format!("call {import} {method}")
    };
    Some(format!("io {} {key}", w.scope_at(producer)))
}
