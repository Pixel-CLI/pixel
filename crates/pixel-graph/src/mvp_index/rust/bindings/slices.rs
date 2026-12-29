// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Match expressions" and "Trait objects". Attach
//! constraints to a literal slice only where we can account for the
//! branches bypassing the call. Strict method resolution ignores them.

use super::super::{
    attribute_items,
    types::{compact, named_children, text},
};
use super::{Walker, local_until};
use tree_sitter::Node;

fn children(n: Node) -> Vec<Node> {
    named_children(n)
        .into_iter()
        .filter(|x| !x.is_extra())
        .collect()
}

fn word(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn variant(s: &str) -> bool {
    s.split_once("::").is_some_and(|(a, b)| word(a) && word(b))
}

fn key(s: &str) -> bool {
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .is_some_and(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        })
}

// Keep the value with its own method UID. A nonliteral override must
// block inheritance even when we cannot tell what the method returns.
pub(in crate::mvp_index::rust) fn literal(src: &[u8], fun: Node) -> Option<String> {
    if fun.child_by_field_name("parameters")?.named_child_count() != 1 {
        return None;
    }
    let body = fun.child_by_field_name("body")?;
    if body.end_byte() - body.start_byte() > 160 {
        return None;
    }
    let nodes = children(body);
    let [expr] = nodes.as_slice() else {
        return None;
    };
    let value = match expr.kind() {
        "string_literal" => text(src, *expr),
        "reference_expression" | "scoped_identifier" => compact(src, *expr),
        _ => return None,
    };
    (key(&value) || variant(&value) || value == "&[]").then_some(value)
}

// A preceding arm for this variant consumes all nonempty choices.
// Unknown conditions, wildcard arms and enclosing tests stop the trace.
pub(super) fn guard(w: &Walker, value: Node) -> Option<String> {
    let src = w.src;
    let (block, test) = w.receiver_test(value, value)?;
    let parent = block.parent()?;
    if parent.kind() != "match_expression"
        || w.receiver_test(value, parent).is_some()
        || parent.has_error()
    {
        return None;
    }
    let name = text(src, value);
    let op = compact(src, test);
    let op = op.strip_prefix(&format!("{name}."))?.strip_suffix("()")?;
    if !word(op) {
        return None;
    }
    let call = value.parent()?.parent()?;
    let pat = call.parent()?.parent()?;
    if pat.kind() != "match_pattern"
        || pat.child_by_field_name("condition")? != call.parent()?
        || compact(src, call.parent()?) != format!("!{}", compact(src, call))
    {
        return None;
    }
    let wanted = compact(src, pat.named_child(0)?);
    if !variant(&wanted) {
        return None;
    }
    let mut previous = None;
    for arm in children(block) {
        if !attribute_items(arm).is_empty() {
            return None;
        }
        let p = arm.child_by_field_name("pattern")?;
        if p == pat {
            let other: String = previous?;
            return Some(format!("match {op} {wanted} {other}"));
        }
        let label = compact(src, p.named_child(0)?);
        if !variant(&label) {
            return None;
        }
        if label == wanted {
            let predicate = compact(src, p.child_by_field_name("condition")?);
            let method = predicate
                .strip_prefix(&format!("!{name}."))?
                .strip_suffix("().is_empty()")?;
            if !word(method) || previous.is_some() {
                return None;
            }
            previous = Some(method.to_owned());
        }
    }
    None
}

fn field<'a>(n: Node<'a>, key: &str) -> Option<Node<'a>> {
    n.child_by_field_name(key)
}

fn method<'a>(src: &[u8], imp: Node<'a>, name: &str) -> Option<Node<'a>> {
    let functions = children(field(imp, "body")?);
    let mut found = functions.into_iter().filter(|n| {
        n.kind() == "function_item" && field(*n, "name").is_some_and(|id| text(src, id) == name)
    });
    let f = found.next()?;
    (found.next().is_none() && attribute_items(f).is_empty()).then_some(f)
}

// A lookup returning Hit(&self.rows[i]) where the index comes from
// looking up the bytes of this argument in another field of self.
fn lookup(src: &[u8], fun: Node, hit: &str) -> Option<(String, String)> {
    let params = children(field(fun, "parameters")?);
    let [_, p] = params.as_slice() else {
        return None;
    };
    let arg = text(src, field(*p, "pattern")?);
    let body = children(field(fun, "body")?);
    let [binding, result] = body.as_slice() else {
        return None;
    };
    let pat = compact(src, field(*binding, "pattern")?);
    let i = pat.strip_prefix("Some(")?.strip_suffix(')')?;
    let find = compact(src, field(*binding, "value")?);
    let (map, op) = find
        .strip_prefix("self.")?
        .strip_suffix(&format!("({arg}.as_bytes())"))?
        .split_once('.')?;
    let tail = compact(src, *result);
    let rows = tail
        .strip_prefix(&format!("{hit}(&self."))?
        .strip_suffix(&format!("[{i}])"))?;
    (word(rows) && word(map) && word(op) && word(i)).then(|| (map.to_owned(), rows.to_owned()))
}

// Which variant feeds this lookup? Earlier equality arms for that
// variant can take keys out of the table's input domain.
fn routes(src: &[u8], arms: &[Node], selected: Node) -> Option<String> {
    let pattern = field(selected, "pattern")?.named_child(0)?;
    let tag = compact(src, field(pattern, "type")?);
    let mut excluded = String::new();
    for &arm in arms {
        if arm == selected {
            return Some(excluded);
        }
        let p = field(arm, "pattern")?;
        let tuple = p.named_child(0)?;
        if compact(src, field(tuple, "type")?) != tag {
            continue;
        }
        let bound = compact(src, tuple.named_child(1)?);
        let cond = field(p, "condition")?;
        let value = text(src, field(cond, "right")?);
        if !key(&value) || compact(src, cond) != format!("{bound}=={value}") {
            return None;
        }
        excluded.push(' ');
        excluded.push_str(&value);
    }
    None
}

// Only appending preserves the relation between the inserted rows and
// their indices. A clear, sort, assignment or escaping borrow breaks it.
fn append_only(src: &[u8], body: Node, data: &str) -> bool {
    let mut pending = vec![body];
    while let Some(node) = pending.pop() {
        if node.kind() == "identifier" && text(src, node) == data {
            let Some(access) = node.parent() else {
                return false;
            };
            if access.kind() != "field_expression"
                || field(access, "value") != Some(node)
                || !field(access, "field").is_some_and(|id| text(src, id) == "push")
            {
                return false;
            }
        }
        pending.extend(named_children(node));
    }
    true
}

// Require the same vector both in the map constructor and the returned
// struct. Only follow the unguarded insertion at the start of the loop.
fn registry(
    w: &Walker,
    imp: Node,
    map: &str,
    rows: &str,
    item: &str,
    tag: &str,
    skip: &str,
) -> Option<String> {
    let src = w.src;
    let host = compact(src, field(imp, "type")?);
    let constructor = method(src, imp, "new")?;
    if field(constructor, "parameters")?.named_child_count() != 0
        || constructor.end_byte() - constructor.start_byte() > 16384
    {
        return None;
    }
    let mut body = field(constructor, "body")?;
    let last = *children(body).last()?;
    if last.kind() == "call_expression" {
        let closure = field(last, "arguments")?.named_child(0)?;
        if closure.kind() != "closure_expression"
            || !field(last, "function")?
                .child_by_field_name("field")
                .is_some_and(|id| text(src, id) == "get_or_init")
        {
            return None;
        }
        body = field(closure, "body")?;
    }
    let parts = children(body);
    let [init, stmt, index, result] = parts.as_slice() else {
        return None;
    };
    let data = compact(src, field(*init, "pattern")?);
    let stored = children(field(*result, "body")?);
    let [index_field, rows_field] = stored.as_slice() else {
        return None;
    };
    if !word(&data)
        || compact(src, *init) != format!("letmut{data}=vec![];")
        || compact(src, field(*result, "name")?) != host
        || compact(src, *index_field) != map
        || compact(src, *rows_field) != format!("{rows}:{data}")
        || compact(src, field(*index, "pattern")?) != map
    {
        return None;
    }
    let ctor = field(*index, "value")?;
    if compact(src, field(ctor, "arguments")?) != format!("(&{data})")
        || !compact(src, field(ctor, "function")?).ends_with("::new")
    {
        return None;
    }
    let iter = stmt.named_child(0)?;
    if iter.kind() != "for_expression"
        || compact(src, field(iter, "pattern")?) != format!("&{item}")
    {
        return None;
    }
    let values = field(iter, "value")?;
    let name = compact(src, values);
    let constant = name.strip_suffix(".iter()")?;
    if !word(constant) || local_until(w, values, constant, false).is_some() {
        return None;
    }
    let block = field(iter, "body")?;
    if !append_only(src, block, &data) {
        return None;
    }
    let insert = children(block).first()?.named_child(0)?;
    if compact(src, field(insert, "function")?) != format!("{data}.push") {
        return None;
    }
    let row = field(insert, "arguments")?.named_child(0)?;
    let fields = children(field(row, "body")?);
    let [first, second, third] = fields.as_slice() else {
        return None;
    };
    let kind = compact(src, field(*third, "value")?);
    if compact(src, *first) != item
        || compact(src, field(*third, "field")?) != tag
        || !variant(&kind)
        || kind == skip
        || kind.split_once("::")?.0 != skip.split_once("::")?.0
    {
        return None;
    }
    let name = compact(src, field(*second, "value")?);
    let op = name
        .strip_prefix(&format!("Ok({item}."))?
        .strip_suffix("())")?;
    word(op).then(|| format!("slice {constant} key {op}"))
}

// Follow row.item.op() back through two adjacent matches. A guard on
// the row's tag can eliminate one class of insertion before this call.
pub(in crate::mvp_index::rust) fn table(w: &Walker, value: Node) -> Option<String> {
    if value.kind() != "field_expression" {
        return None;
    }
    let call = value.parent()?.parent()?;
    let branch = call.parent()?;
    if branch.kind() != "if_expression"
        || field(branch, "condition")? != call
        || branch.parent()?.kind() != "else_clause"
    {
        return None;
    }
    let src = w.src;
    let guard = branch.parent()?.parent()?;
    let binding = field(value, "value")?;
    let row = compact(src, binding);
    let item = compact(src, field(value, "field")?);
    let check = compact(src, field(guard, "condition")?);
    let (tag, skip) = check
        .strip_prefix(&format!("matches!({row}."))?
        .strip_suffix(')')?
        .split_once(',')?;
    if !word(&row) || !word(tag) || !variant(skip) || guard.has_error() {
        return None;
    }
    let (_, decl) = local_until(w, value, &row, false)?;
    let pick = field(decl, "value")?;
    let matched = field(pick, "value")?;
    let first = *children(field(pick, "body")?).first()?;
    let pat = compact(src, field(first, "pattern")?);
    let hit = pat.strip_suffix(&format!("({row})"))?;
    if pick.kind() != "match_expression"
        || !variant(hit)
        || compact(src, field(first, "value")?) != row
        || compact(src, field(decl, "pattern")?) != row
    {
        return None;
    }
    let (_, assignment) = local_until(w, matched, &text(src, matched), false)?;
    let choose = field(assignment, "value")?;
    if choose.kind() != "match_expression"
        || assignment.next_named_sibling()? != decl
        || !decl
            .next_named_sibling()?
            .byte_range()
            .contains(&call.start_byte())
    {
        return None;
    }
    let fun = std::iter::successors(value.parent(), Node::parent)
        .find(|n| n.kind() == "function_item")?;
    let imp = fun.parent()?.parent()?;
    if imp.kind() != "impl_item"
        || imp.child_by_field_name("trait").is_some()
        || !attribute_items(imp).is_empty()
    {
        return None;
    }
    if choose.end_byte() - choose.start_byte() > 8192 || choose.has_error() {
        return None;
    }
    let arms = children(field(choose, "body")?);
    for &arm in &arms {
        let expr = field(arm, "value")?;
        if expr.kind() != "call_expression" {
            continue;
        }
        let f = field(expr, "function")?;
        let Some(id) = field(f, "field") else {
            continue;
        };
        let name = text(src, id);
        let Some((map, rows)) = method(src, imp, &name).and_then(|f| lookup(src, f, hit)) else {
            continue;
        };
        let arg = compact(src, field(expr, "arguments")?);
        let pattern = field(arm, "pattern")?;
        if compact(src, f) != format!("self.{name}")
            || field(pattern, "condition").is_some()
            || compact(src, pattern.named_child(0)?.named_child(1)?)
                != arg.strip_prefix('(')?.strip_suffix(')')?
        {
            return None;
        }
        let excluded = routes(src, &arms, arm)?;
        let base = registry(w, imp, &map, &rows, &item, tag, skip)?;
        return Some(format!("{base}{excluded}"));
    }
    None
}
