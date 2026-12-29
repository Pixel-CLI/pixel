// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Generic parameters", "Trait bounds" and "Iterator
//! loops". A bound says what a receiver can do. Record a separate input
//! witness so the caller view can also check which type was supplied.

use super::super::{
    attribute_items,
    types::{compact, named_children, segments, text},
};
use super::{Walker, generic_bound, local_until, own_parameters};
use tree_sitter::Node;

fn bare(src: &[u8], node: Node) -> Option<String> {
    matches!(
        node.kind(),
        "identifier" | "type_identifier" | "field_identifier"
    )
    .then(|| text(src, node))
}

fn owner(node: Node) -> Option<Node> {
    let imp = node.parent()?.parent()?;
    (imp.kind() == "impl_item"
        && imp.parent()?.kind() == "source_file"
        && attribute_items(imp).is_empty())
    .then_some(imp)
}

// A returned specialization with the same unit value in its constructor.
// Resolve the unit in the factory's own scope, even inside a test module.
pub(in crate::mvp_index::rust) fn factory(w: &Walker, node: Node) -> Option<(String, String)> {
    let container = node.parent()?;
    if !(container.kind() == "source_file"
        || (container.kind() == "declaration_list" && container.parent()?.kind() == "mod_item"))
        || node.child_by_field_name("parameters")?.named_child_count() != 0
    {
        return None;
    }
    let ty = node.child_by_field_name("return_type")?;
    if ty.kind() != "generic_type" || node.child_by_field_name("type_parameters").is_some() {
        return None;
    }
    let host = bare(w.src, ty.child_by_field_name("type")?)?;
    let args = named_children(ty.child_by_field_name("type_arguments")?);
    let [arg] = args.as_slice() else { return None };
    let concrete = bare(w.src, *arg)?;
    let body = node.child_by_field_name("body")?;
    let children = named_children(body);
    let [call] = children.as_slice() else {
        return None;
    };
    if call.kind() != "call_expression"
        || compact(w.src, *call) != format!("{host}::new({concrete})")
    {
        return None;
    }
    Some((
        format!("instance {host}"),
        format!("{} {concrete}", w.scope_at(node)),
    ))
}

// A named vector field passed by shared iteration to an associated function.
pub(in crate::mvp_index::rust) fn argument(src: &[u8], node: Node) -> Option<(String, String)> {
    let body = node.child_by_field_name("body")?;
    let call = body.named_child(body.named_child_count().checked_sub(1)? as u32)?;
    let call = if call.kind() == "expression_statement" {
        call.named_child(0)?
    } else {
        call
    };
    if call.kind() != "call_expression" {
        return None;
    }
    let path = segments(src, call.child_by_field_name("function")?)?;
    let [host, method] = path.as_slice() else {
        return None;
    };
    let args = call.child_by_field_name("arguments")?;
    if args.named_child_count() != 1 {
        return None;
    }
    let iter = args.named_child(0)?;
    let field = iter
        .child_by_field_name("function")?
        .child_by_field_name("value")?;
    let key = bare(src, field.child_by_field_name("field")?)?;
    if compact(src, iter) != format!("self.{key}.iter()") {
        return None;
    }
    let builder = bare(src, owner(node)?.child_by_field_name("type")?)?;
    Some((
        format!("iterated {host}::{method}"),
        format!("{builder} {key}"),
    ))
}

pub(in crate::mvp_index::rust) fn receiver(
    w: &Walker,
    value: Node,
    method: &str,
) -> Option<String> {
    let field =
        value.kind() == "field_expression" && value.child_by_field_name("value")?.kind() == "self";
    if !(field || method == "as_ref" && value.kind() == "identifier") {
        return None;
    }
    let fun = std::iter::successors(value.parent(), Node::parent)
        .find(|p| p.kind() == "function_item")?;
    let imp = owner(fun)?;
    let ty = imp.child_by_field_name("type")?;
    if field {
        if ty.kind() != "generic_type" {
            return None;
        }
        let host = bare(w.src, ty.child_by_field_name("type")?)?;
        let (params, _) = own_parameters(imp);
        let [(id, _)] = params.as_slice() else {
            return None;
        };
        let param = text(w.src, *id);
        if compact(w.src, ty) != format!("{host}<{param}>") {
            return None;
        }
        let (_, bound) = generic_bound(w, fun, &param)?;
        let key = bare(w.src, value.child_by_field_name("field")?)?;
        return Some(format!("generic field {host} {key} {bound}"));
    }
    let host = bare(w.src, ty)?;
    let method = bare(w.src, fun.child_by_field_name("name")?)?;
    let (_, binding) = local_until(w, value, &text(w.src, value), false)?;
    if binding.kind() != "for_expression" {
        return None;
    }
    let tuple = compact(w.src, binding.child_by_field_name("pattern")?);
    if tuple.split_once(',')?.1 != format!("{})", text(w.src, value)) {
        return None;
    }
    let seq = binding.child_by_field_name("value")?;
    let it = seq
        .child_by_field_name("function")?
        .child_by_field_name("value")?;
    let ident = bare(w.src, it)?;
    if compact(w.src, seq) != format!("{ident}.enumerate()") {
        return None;
    }
    let (_, init) = local_until(w, it, &ident, false)?;
    // A mutable peekable iterator can be replaced. Only allow peeking
    // between its declaration and the loop that consumes it.
    if init.parent()? != binding.parent()? && init.parent()? != binding.parent()?.parent()? {
        return None;
    }
    let mut pending = named_children(init.parent()?);
    while let Some(node) = pending.pop() {
        if node.start_byte() >= binding.start_byte() || node.end_byte() <= init.end_byte() {
            continue;
        }
        if node.kind() == "identifier"
            && text(w.src, node) == ident
            && compact(w.src, node.parent()?.parent()?) != format!("{ident}.peek()")
        {
            return None;
        }
        pending.extend(named_children(node));
    }
    let expr = init.child_by_field_name("value")?;
    let params = named_children(fun.child_by_field_name("parameters")?);
    let [p] = params.as_slice() else { return None };
    let arg = bare(w.src, p.child_by_field_name("pattern")?)?;
    let input = bare(w.src, p.child_by_field_name("type")?)?;
    if compact(w.src, expr) != format!("{arg}.into_iter().peekable()")
        || local_until(w, expr, &arg, false)?.1 != fun
    {
        return None;
    }
    let (params, predicates) = own_parameters(fun);
    let [(i, None), (g, None)] = params.as_slice() else {
        return None;
    };
    let [items, convert] = predicates.as_slice() else {
        return None;
    };
    let element = text(w.src, *g);
    if input != text(w.src, *i)
        || compact(w.src, *items) != format!("{input}:IntoIterator<Item={element}>")
    {
        return None;
    }
    let bound = compact(w.src, *convert);
    let concrete = bound
        .strip_prefix(&format!("{element}:AsRef<"))?
        .strip_suffix('>')?;
    if !concrete.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some(format!("generic items {host}::{method} {concrete}"))
}
