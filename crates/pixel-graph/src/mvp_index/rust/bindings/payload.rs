// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Rust Reference, "Patterns" and "Iterator loops". Trace one component
//! back to its producer for caller suggestions. Never change the receiver
//! used by method resolution. Unknown adapters can replace the component.

use super::{Walker, generics_at, local_until, named_children, segments, text, types};
use tree_sitter::Node;

pub(in crate::mvp_index::rust) fn declared(
    src: &[u8],
    ty: Node,
    generics: &[String],
    key: &str,
) -> Option<(String, String)> {
    let (_, ty) = types::references(ty);
    let path = segments(src, ty)?;
    let container = path.last()?;
    if !matches!(container.as_str(), "Vec" | "Option" | "Result" | "RefCell") {
        return None;
    }
    let inner = types::first_type_argument(ty)?;
    let layer = types::outer_layer(src, types::references(inner).1, generics)?;
    let owner = layer.path.last()?;
    (!layer.dynamic && owner != "Self").then(|| (format!("{container} {key}"), owner.clone()))
}

// Read both layers before offering a result. In particular neither
// Option<T> nor Result<T, E> alone can explain Ok(Some(value)).
pub(in crate::mvp_index::rust) fn nested(
    src: &[u8],
    ty: Node,
    outer: &str,
    inner: &str,
) -> Option<String> {
    let generics = generics_at(src, ty);
    let mut value = ty;
    for expected in [outer, inner] {
        let layer = types::outer_layer(src, value, &generics)?;
        if layer.dynamic || layer.path.last()? != expected {
            return None;
        }
        value = types::first_type_argument(value)?;
    }
    let layer = types::outer_layer(src, value, &generics)?;
    if layer.dynamic {
        return None;
    }
    layer.path.last().cloned()
}

// A slice reached through as_deref or unwrap_or_default still
// needs both the Option and the inner sequence in its declaration.
fn optional_items(src: &[u8], ty: Node, generics: &[String]) -> Option<String> {
    let (_, ty) = types::references(ty);
    if segments(src, ty)?.last()? != "Option" {
        return None;
    }
    let (_, seq) = types::references(types::first_type_argument(ty)?);
    let item = if seq.kind() == "array_type" {
        seq.child_by_field_name("element")?
    } else if segments(src, seq)?.last()? == "Vec" {
        types::first_type_argument(seq)?
    } else {
        return None;
    };
    let layer = types::outer_layer(src, types::references(item).1, generics)?;
    let owner = layer.path.last()?;
    (!layer.dynamic && owner != "Self").then(|| owner.clone())
}

pub(in crate::mvp_index::rust) fn field_items(
    src: &[u8],
    ty: Node,
    generics: &[String],
    name: &str,
) -> Option<(String, String)> {
    Some((
        format!("optional-items .{name}"),
        optional_items(src, ty, generics)?,
    ))
}

fn closure<'a>(src: &[u8], node: Node<'a>, name: &str) -> Option<(Node<'a>, &'static str)> {
    let params = node.child_by_field_name("parameters")?;
    if params.named_child_count() != 1 || text(src, params.named_child(0)?) != name {
        return None;
    }
    let args = node.parent()?;
    if args.kind() != "arguments" || args.named_child_count() != 1 {
        return None;
    }
    let f = args.parent()?.child_by_field_name("function")?;
    let container = match text(src, f.child_by_field_name("field")?).as_str() {
        "sort_by_key" | "any" | "filter_map" | "find" | "flat_map" | "for_each" => "Vec",
        "filter"
            if f.child_by_field_name("value")?
                .child_by_field_name("function")
                .and_then(|call| call.child_by_field_name("field"))
                .is_some_and(|field| {
                    matches!(text(src, field).as_str(), "iter" | "iter_mut" | "into_iter")
                }) =>
        {
            "Vec"
        }
        "take_while" => "Iterator",
        "and_then" | "is_some_and" | "filter" => "Option",
        "is_ok_and" => "Result",
        _ => return None,
    };
    Some((f.child_by_field_name("value")?, container))
}

// A declared element type is evidence only for the matching projection.
// An inner reference or a slice changes how we borrow, not the item name.
fn annotated(w: &Walker, ty: Node, kind: &str) -> Option<String> {
    let (_, ty) = types::references(ty);
    if kind == "optional-items" {
        let owner = optional_items(w.src, ty, &generics_at(w.src, ty))?;
        return Some(format!("typed sequence {owner}"));
    }
    let inner = match (kind, ty.kind()) {
        ("Vec", "array_type") => ty.child_by_field_name("element")?,
        (_, "generic_type") => {
            let outer = segments(w.src, ty)?;
            let outer = outer.last()?.as_str();
            if outer != kind && !(kind == "unwrap" && matches!(outer, "Option" | "Result")) {
                return None;
            }
            types::first_type_argument(ty)?
        }
        _ => return None,
    };
    let layer = types::outer_layer(w.src, types::references(inner).1, &generics_at(w.src, ty))?;
    let owner = layer.path.last()?;
    let kind = if ty.kind() == "array_type" {
        if ty.child_by_field_name("length").is_some() {
            "array"
        } else {
            "slice"
        }
    } else {
        kind
    };
    (!layer.dynamic && owner != "Self").then(|| format!("typed {kind} {owner}"))
}

// Result<Option<T>, E>::map followed by Option::map. Each closure
// must pass its own parameter directly to the next projection.
fn mapped(w: &Walker, inner: Node, name: &str) -> Option<String> {
    fn source<'a>(w: &Walker, c: Node<'a>) -> Option<(Node<'a>, Node<'a>)> {
        let [param]: [Node; 1] = slots(c.child_by_field_name("parameters")?)?
            .try_into()
            .ok()?;
        let args = c.parent()?;
        let f = args.parent()?.child_by_field_name("function")?;
        (param.kind() == "identifier"
            && args.named_child_count() == 1
            && text(w.src, f.child_by_field_name("field")?) == "map")
            .then_some((param, f.child_by_field_name("value")?))
    }
    let (param, receiver) = source(w, inner)?;
    if text(w.src, param) != name || receiver.kind() != "identifier" {
        return None;
    }
    let outer = inner.parent()?.parent()?.parent()?;
    if outer.kind() != "closure_expression" {
        return None;
    }
    let (first, call) = source(w, outer)?;
    if text(w.src, first) != text(w.src, receiver) {
        return None;
    }
    let method = call.child_by_field_name("function")?;
    let field = method.child_by_field_name("value")?;
    if field.child_by_field_name("value")?.kind() != "self" {
        return None;
    }
    Some(format!(
        "mapped {} {}",
        text(w.src, field.child_by_field_name("field")?),
        text(w.src, method.child_by_field_name("field")?)
    ))
}

// A projection only transports a declaration through operations that
// preserve the selected component. Never look for a type in arbitrary
// arguments, in a different tuple slot, or inside a mapping closure.
fn method<'a>(src: &[u8], call: Node<'a>, name: &str, arity: usize) -> Option<Node<'a>> {
    let f = call.child_by_field_name("function")?;
    (text(src, f.child_by_field_name("field")?) == name
        && slots(call.child_by_field_name("arguments")?)?.len() == arity)
        .then(|| f.child_by_field_name("value"))?
}

fn sole_arg(call: Node) -> Option<Node> {
    let [arg] = *slots(call.child_by_field_name("arguments")?)?.as_slice() else {
        return None;
    };
    Some(arg)
}

fn local_value<'a>(w: &Walker, value: Node<'a>) -> Option<Node<'a>> {
    if value.kind() != "identifier" {
        return None;
    }
    let (_, b) = local_until(w, value, &text(w.src, value), false)?;
    (b.kind() == "let_declaration"
        && !b.has_error()
        && b.child_by_field_name("pattern")?.kind() == "identifier"
        && b.child_by_field_name("type").is_none())
    .then(|| b.child_by_field_name("value"))?
}

// Iterator::enumerate yields (position, item), zip yields (left, right).
// Stop at the actual sequence, before looking up its declared producer.
fn sequence<'a>(src: &[u8], mut pat: Node<'a>, mut expr: Node<'a>, name: &str) -> Option<Node<'a>> {
    if let Some(base) = method(src, expr, "enumerate", 0) {
        let [_, item] = *slots(pat)?.as_slice() else {
            return None;
        };
        pat = item;
        expr = base;
    }
    if pat.kind() == "tuple_pattern" {
        let [left, right] = *slots(pat)?.as_slice() else {
            return None;
        };
        let base = method(src, expr, "zip", 1)?;
        if text(src, right) == name {
            pat = right;
            expr = sole_arg(expr)?;
        } else {
            pat = left;
            expr = base;
        }
    }
    (pat.kind() == "identifier" && text(src, pat) == name).then_some(expr)
}

// A guarded Ok(x) => Some(x) keeps the success value only if the
// remaining arm supplies no alternative. A conversion in either arm
// would require its own result type.
fn success<'a>(src: &[u8], expr: Node<'a>) -> Option<Node<'a>> {
    let [arm, fallback] = *slots(expr.child_by_field_name("body")?)?.as_slice() else {
        return None;
    };
    let pat = arm.child_by_field_name("pattern")?.named_child(0)?;
    let [ok, binding] = *slots(pat)?.as_slice() else {
        return None;
    };
    let some = arm.child_by_field_name("value")?;
    (pat.kind() == "tuple_struct_pattern"
        && text(src, ok) == "Ok"
        && binding.kind() == "identifier"
        && text(src, some.child_by_field_name("function")?) == "Some"
        && text(src, sole_arg(some)?) == text(src, binding)
        && text(src, fallback.child_by_field_name("value")?) == "None")
        .then(|| expr.child_by_field_name("value"))?
}

fn joined_error(w: &Walker, expr: Node) -> Option<String> {
    let join = method(w.src, expr.named_child(0)?, "map_err", 1)?;
    let handle = method(w.src, join, "join", 0)?;
    let spawn = local_value(w, handle)?;
    let worker = sole_arg(spawn)?;
    if segments(w.src, spawn.child_by_field_name("function")?)? != ["std", "thread", "spawn"]
        || worker.kind() != "closure_expression"
        || !slots(worker.child_by_field_name("parameters")?)?.is_empty()
    {
        return None;
    }
    let f = worker
        .child_by_field_name("body")?
        .child_by_field_name("function")?;
    (f.kind() == "identifier")
        .then(|| format!("returned {} {} Err", types::line(f), text(w.src, f)))
}

fn locked_field(w: &Walker, expr: Node) -> Option<String> {
    let lock = method(w.src, expr, "map_err", 1)?;
    let guard = method(w.src, lock, "lock", 0)?;
    let mut clone = local_value(w, guard)?;
    if clone.kind() == "block" {
        clone = slots(clone)?.last().copied()?;
    }
    let arg = sole_arg(clone)?;
    if segments(w.src, clone.child_by_field_name("function")?)? != ["Arc", "clone"]
        || arg.kind() != "reference_expression"
    {
        return None;
    }
    let field = arg
        .child_by_field_name("value")?
        .child_by_field_name("field")?;
    Some(format!("ArcMutex .{}", text(w.src, field)))
}

enum Source<'a> {
    Expr(Node<'a>),
    Witness(String),
}

fn binding<'a>(w: &Walker, value: Node<'a>, container: &mut &'static str) -> Option<Source<'a>> {
    let name = text(w.src, value);
    let (_, mut b) = local_until(w, value, &name, false)?;
    match b.kind() {
        "closure_expression" if container.is_empty() => {
            if let Some(key) = callback(w, b, &name) {
                return Some(Source::Witness(key));
            }
            if let Some(key) = mapped(w, b, &name) {
                return Some(Source::Witness(key));
            }
            let (base, kind) = closure(w.src, b, &name)?;
            if kind == "Iterator" {
                let function = base.child_by_field_name("function")?;
                let obj = function.child_by_field_name("value")?;
                let method = text(w.src, function.child_by_field_name("field")?);
                if obj.kind() != "identifier" {
                    return None;
                }
                let param = super::parameter_type(w, base, obj)?;
                let [ty] = param.layers.as_slice() else {
                    return None;
                };
                let [owner] = ty.path.as_slice() else {
                    return None;
                };
                return (!ty.dynamic)
                    .then(|| Source::Witness(format!("iterator {owner} {method}")));
            }
            if kind == "Option"
                && let Some(function) = base.child_by_field_name("function")
                && function
                    .child_by_field_name("field")
                    .is_some_and(|f| text(w.src, f) == "and_then")
                && let [closure] = slots(base.child_by_field_name("arguments")?)?.as_slice()
                && closure.kind() == "closure_expression"
                && let Some(callee) = closure
                    .child_by_field_name("body")?
                    .child_by_field_name("function")
                && callee.kind() == "scoped_identifier"
            {
                return Some(Source::Witness(format!(
                    "returned {} {} Option",
                    types::line(callee.child_by_field_name("name")?),
                    types::squash(w.src, callee)
                )));
            }
            *container = kind;
            return Some(Source::Expr(base));
        }
        "if_expression" | "while_expression" => {
            let from =
                std::iter::successors(Some(value), Node::parent).find(|n| n.parent() == Some(b))?;
            b = super::condition_binding(w, b, from, value, &name)?;
        }
        "function_item" if !container.is_empty() => {
            let params = named_children(b.child_by_field_name("parameters")?);
            if params.iter().any(|p| p.kind() == "attribute_item") {
                return None;
            }
            b = params.into_iter().find(|p| {
                p.child_by_field_name("pattern")
                    .is_some_and(|pat| pat.kind() == "identifier" && text(w.src, pat) == name)
            })?;
        }
        "let_declaration" => {}
        "match_arm" | "for_expression" if container.is_empty() => {}
        _ => return None,
    }
    let mut pat = b.child_by_field_name("pattern")?;
    if b.has_error() {
        return None;
    }
    if b.kind() == "match_arm" {
        pat = pat.named_child(0)?;
        if pat.kind() == "struct_pattern" {
            // Only a direct binding of a named field. A nested pattern
            // would bind a component of the field instead.
            let path = segments(w.src, pat.child_by_field_name("type")?)?;
            let (variant, owner) = path.split_last()?;
            if owner.is_empty() || types::rooted_at(&path, &generics_at(w.src, pat)) {
                return None;
            }
            let field = named_children(pat).into_iter().find_map(|f| {
                let key = f.child_by_field_name("name")?;
                let local = f.child_by_field_name("pattern").unwrap_or(key);
                (f.kind() == "field_pattern"
                    && matches!(local.kind(), "identifier" | "shorthand_field_identifier")
                    && text(w.src, local) == name)
                    .then(|| text(w.src, key))
            })?;
            return Some(Source::Witness(format!(
                "project field {} {} {variant}.{field}",
                w.scope_at(pat),
                owner.join("::")
            )));
        }
        b = b.parent()?.parent()?;
    }
    if let Some(ty) = b.child_by_field_name("type") {
        if pat.kind() != "identifier" {
            return None;
        }
        // The adapter already checks Vec<T> parameters against the
        // declaration in this file, including the method's arity.
        if b.kind() == "parameter" && *container == "Vec" && ty.kind() == "generic_type" {
            return None;
        }
        return annotated(w, ty, container).map(Source::Witness);
    }
    if pat.kind() == "tuple_pattern" && container.is_empty() {
        let expr = b.child_by_field_name("value")?;
        if b.kind() == "for_expression" {
            *container = "Vec";
            return sequence(w.src, pat, expr, &name).map(Source::Expr);
        }
        if b.kind() != "let_declaration" {
            return None;
        }
        let [a, b] = *slots(pat)?.as_slice() else {
            return None;
        };
        *container = if a.kind() == "identifier" && text(w.src, a) == name {
            "pair.0"
        } else if b.kind() == "identifier" && text(w.src, b) == name {
            "pair.1"
        } else {
            return None;
        };
        return Some(Source::Expr(expr));
    }
    if pat.kind() == "identifier" {
        match b.kind() {
            "for_expression" => *container = "Vec",
            "let_declaration" => {}
            _ => return None,
        }
    } else if pat.kind() == "tuple_struct_pattern" && container.is_empty() {
        let [variant, arg]: [Node; 2] = named_children(pat).try_into().ok()?;
        let arg = if arg.kind() == "ref_pattern" {
            arg.named_child(0)?
        } else {
            arg
        };
        if arg.kind() == "tuple_struct_pattern" && text(w.src, variant) == "Ok" {
            let [some, value]: [Node; 2] = named_children(arg).try_into().ok()?;
            if text(w.src, some) != "Some"
                || value.kind() != "identifier"
                || text(w.src, value) != name
            {
                return None;
            }
            *container = "ResultOption";
            return b.child_by_field_name("value").map(Source::Expr);
        }
        if arg.kind() != "identifier" || text(w.src, arg) != name {
            return None;
        }
        *container = match text(w.src, variant).as_str() {
            "Some" => "Option",
            "Ok" => "Result",
            "Err" => "Err",
            _ => return None,
        };
    } else {
        return None;
    }
    b.child_by_field_name("value").map(Source::Expr)
}

// A callback's position, the number of enclosing arguments and its
// own arity must all match the resolved declaration. A conditional
// argument could shift the slots, so do not project through one.
fn slots(node: Node) -> Option<Vec<Node>> {
    let list: Vec<_> = named_children(node)
        .into_iter()
        .filter(|n| !matches!(n.kind(), "line_comment" | "block_comment"))
        .collect();
    (!list.iter().any(|n| n.kind() == "attribute_item")).then_some(list)
}

// Do not take evidence from another branch. Scan a bounded prefix
// of the direct statements following the receiver's declaration.
pub(super) fn passed(w: &Walker, binding: Node, value: Node) -> Option<String> {
    const MAX_STATEMENTS: usize = 24;
    let name = text(w.src, value);
    let mut statement = binding;
    for _ in 0..MAX_STATEMENTS {
        statement = statement.next_named_sibling()?;
        if statement.end_byte() > value.start_byte() {
            break;
        }
        let mut call = match statement.kind() {
            "let_declaration" => statement.child_by_field_name("value")?,
            "expression_statement" => statement.named_child(0)?,
            _ => continue,
        };
        if !super::super::extract::attribute_items(statement).is_empty() {
            continue;
        }
        if call.kind() == "try_expression" {
            call = call.named_child(0)?;
        }
        if let Some(f) = call
            .child_by_field_name("function")
            .filter(|n| n.kind() == "field_expression")
        {
            call = f.child_by_field_name("value")?;
        }
        let Some(f) = call
            .child_by_field_name("function")
            .filter(|n| matches!(n.kind(), "identifier" | "scoped_identifier"))
        else {
            continue;
        };
        let args = slots(call.child_by_field_name("arguments")?)?;
        let mut positions = args.iter().enumerate().filter(|(_, a)| {
            let inner = if a.kind() == "reference_expression" {
                a.child_by_field_name("value")
            } else {
                Some(**a)
            };
            inner.is_some_and(|v| v.kind() == "identifier" && text(w.src, v) == name)
        });
        if let Some((i, _)) = positions.next()
            && positions.next().is_none()
        {
            let line = types::line(f.child_by_field_name("name").unwrap_or(f));
            return Some(format!(
                "{line} {} {i}/{}",
                types::squash(w.src, f),
                args.len()
            ));
        }
    }
    None
}

fn callback(w: &Walker, node: Node, name: &str) -> Option<String> {
    let args = node.parent()?;
    if args.kind() != "arguments" {
        return None;
    }
    let f = args.parent()?.child_by_field_name("function")?;
    let (line, callee) = match f.kind() {
        "identifier" => (types::line(f), text(w.src, f)),
        "field_expression" if f.child_by_field_name("value")?.kind() == "self" => {
            let field = f.child_by_field_name("field")?;
            (types::line(field), format!("self.{}", text(w.src, field)))
        }
        _ => return None,
    };
    let params = slots(node.child_by_field_name("parameters")?)?;
    let first = *params.first()?;
    if first.kind() != "identifier" || text(w.src, first) != name {
        return None;
    }
    let args = slots(args)?;
    let position = args.iter().position(|&n| n == node)?;
    Some(format!(
        "callback {line} {callee} {position}/{}/{}",
        args.len(),
        params.len()
    ))
}

pub(in crate::mvp_index::rust) fn callbacks(
    src: &[u8],
    node: Node,
    uid: &str,
    outputs: &mut Vec<(String, String)>,
) {
    let Some(params) = node.child_by_field_name("parameters").and_then(slots) else {
        return;
    };
    let params = match params.as_slice() {
        [first, rest @ ..] if first.kind() == "self_parameter" => rest,
        all => all,
    };
    for (position, param) in params.iter().enumerate() {
        if node.parent().is_some_and(|p| p.kind() == "source_file")
            && let Some(ty) = param.child_by_field_name("type")
            && ty.kind() == "reference_type"
            && let Some(inner) = ty.child_by_field_name("type")
            && let Some(layer) = types::outer_layer(src, inner, &generics_at(src, inner))
            && !layer.dynamic
            && layer.args.is_empty()
            && layer
                .path
                .last()
                .is_some_and(|o| o.starts_with(char::is_uppercase) && o != "Self")
        {
            outputs.push((
                format!("passed {position}/{} {uid}", params.len()),
                layer.path.join("::"),
            ));
        }
        if let Some((arity, owner)) = callback_type(src, *param) {
            outputs.push((
                format!("callback {position}/{}/{arity} {uid}", params.len()),
                owner,
            ));
        }
    }
}

fn callback_type(src: &[u8], node: Node) -> Option<(usize, String)> {
    let ty = node.child_by_field_name("type")?;
    let function = match ty.kind() {
        "abstract_type" => ty.child_by_field_name("trait")?,
        "type_identifier" if generics_at(src, node).contains(&text(src, ty)) => {
            let decl = node.parent()?.parent()?;
            let clause = named_children(decl)
                .into_iter()
                .find(|c| c.kind() == "where_clause")?;
            let mut predicates = named_children(clause).into_iter().filter(|p| {
                p.child_by_field_name("left")
                    .is_some_and(|left| text(src, left) == text(src, ty))
            });
            let bounds = slots(predicates.next()?.child_by_field_name("bounds")?)?;
            let [bound] = bounds.as_slice() else {
                return None;
            };
            if predicates.next().is_some() || bound.kind() != "function_type" {
                return None;
            }
            *bound
        }
        _ => return None,
    };
    let name = function.child_by_field_name("trait")?;
    if !matches!(text(src, name).as_str(), "FnOnce" | "FnMut" | "Fn") {
        return None;
    }
    let args = slots(function.child_by_field_name("parameters")?)?;
    let (_, inner) = types::references(*args.first()?);
    let layer = types::outer_layer(src, inner, &generics_at(src, node))?;
    let owner = layer.path.last()?;
    (!layer.dynamic && owner != "Self" && (ty.kind() == "abstract_type" || layer.path.len() == 1))
        .then(|| (args.len(), owner.clone()))
}

// A dereference can unwrap a box only when the local still names
// the tuple variant's component. Never project through a new binding.
fn boxed(w: &Walker, value: Node) -> Option<String> {
    if value.kind() != "identifier" {
        return None;
    }
    let (_, binding) = local_until(w, value, &text(w.src, value), false)?;
    let pat = binding.child_by_field_name("pattern")?;
    if binding.kind() != "let_declaration"
        || pat.kind() != "tuple_struct_pattern"
        || binding.has_error()
    {
        return None;
    }
    let [variant, arg] = *named_children(pat).as_slice() else {
        return None;
    };
    if arg.kind() != "identifier" || text(w.src, arg) != text(w.src, value) {
        return None;
    }
    let path = segments(w.src, variant)?;
    let (case, owner) = path.split_last()?;
    if owner.is_empty() || types::rooted_at(&path, &generics_at(w.src, pat)) {
        return None;
    }
    Some(format!(
        "project boxed {} {} {case}",
        w.scope_at(pat),
        owner.join("::")
    ))
}

pub(in crate::mvp_index::rust) fn witness(w: &Walker, mut v: Node) -> Option<String> {
    let mut container = "";
    // Keep repeated local lookups bounded even across long let chains.
    for depth in 0..7 {
        v = match v.kind() {
            "identifier" => match binding(w, v, &mut container)? {
                Source::Expr(expr) => expr,
                Source::Witness(key) => return Some(key),
            },
            "unary_expression" if container.is_empty() && v.child(0)?.kind() == "*" => {
                return boxed(w, v.named_child(0)?);
            }
            "reference_expression" => v.child_by_field_name("value")?,
            "parenthesized_expression" => v.named_child(0)?,
            "index_expression" if container.is_empty() => {
                container = "Vec";
                v.named_child(0)?
            }
            "match_expression" if container == "Option" => {
                container = "Result";
                success(w.src, v)?
            }
            "try_expression" if container == "Err" => return joined_error(w, v),
            "try_expression" if container == "Option" => {
                container = "ResultOption";
                v.named_child(0)?
            }
            "try_expression" if container == "Vec" => {
                container = "optional-items";
                v.named_child(0)?
            }
            "try_expression" if container.is_empty() => {
                container = "Result";
                v.named_child(0)?
            }
            "field_expression" if !container.is_empty() => {
                if container == "Option" && v.child_by_field_name("value")?.kind() == "self" {
                    return Some(format!(
                        "member {}",
                        text(w.src, v.child_by_field_name("field")?)
                    ));
                }
                return Some(format!(
                    "{container} .{}",
                    text(w.src, v.child_by_field_name("field")?)
                ));
            }
            // Bare for loops already carry the crate root that proves
            // the binding. Keep that evidence for navigation.
            "array_expression"
                if container == "Vec" && v.parent()?.kind() == "field_expression" =>
            {
                let items = slots(v)?;
                let first = segments(w.src, *items.first()?)?;
                let [owner, _] = first.as_slice() else {
                    return None;
                };
                if !owner.starts_with(char::is_uppercase)
                    || owner == "Self"
                    || types::rooted_at(&first, &generics_at(w.src, v))
                    || !items.iter().all(|&item| {
                        item.kind() == "scoped_identifier"
                            && segments(w.src, item).is_some_and(|s| s.len() == 2 && s[0] == *owner)
                    })
                {
                    return None;
                }
                return Some(format!("typed array {owner}"));
            }
            "call_expression" => {
                let f = v.child_by_field_name("function")?;
                if depth == 0
                    && let Some(field) = f.child_by_field_name("value")
                    && field.kind() == "field_expression"
                    && let Some(get) = field
                        .child_by_field_name("value")?
                        .child_by_field_name("function")
                    && get
                        .child_by_field_name("value")
                        .is_some_and(|v| v.kind() == "self")
                {
                    let accessor = text(w.src, get.child_by_field_name("field")?);
                    let member = text(w.src, field.child_by_field_name("field")?);
                    let method = text(w.src, f.child_by_field_name("field")?);
                    return Some(format!("through {accessor} {member} {method}"));
                }
                if container == "Result"
                    && let Some(key) = locked_field(w, v)
                {
                    return Some(key);
                }
                if container == "RefCell"
                    && f.kind() == "scoped_identifier"
                    && segments(w.src, f)? == ["std", "cell", "RefCell", "new"]
                {
                    let arg = sole_arg(v)?;
                    if arg.kind() != "try_expression" {
                        return None;
                    }
                    v = method(w.src, arg.named_child(0)?, "ok", 0)?;
                    container = "Result";
                    continue;
                }
                if f.kind() != "field_expression" {
                    let path = segments(w.src, f)?;
                    let (name, prefix) = path.split_last()?;
                    if depth > 0
                        && container.is_empty()
                        && prefix.len() == 1
                        && prefix[0].starts_with(char::is_lowercase)
                    {
                        return Some(format!(
                            "returned {} {} value",
                            types::line(f.child_by_field_name("name")?),
                            path.join("::")
                        ));
                    }
                    if container == "ResultOption" || (container == "Option" && prefix.len() > 1) {
                        if types::rooted_at(&path, &generics_at(w.src, v)) {
                            return None;
                        }
                        return Some(format!(
                            "project {container} {} {}",
                            w.scope_at(v),
                            path.join("::")
                        ));
                    }
                    if let Some(owner) = prefix.last().filter(|s| s.starts_with(char::is_uppercase))
                    {
                        // Do not drop a module qualifier and connect
                        // other::T::new() to an unrelated local T.
                        if prefix.len() != 1
                            || depth == 0
                            || types::rooted_at(&path, &generics_at(w.src, v))
                        {
                            return None;
                        }
                        return Some(format!(
                            "{} {owner}::{name}()",
                            if container.is_empty() {
                                "value"
                            } else {
                                container
                            }
                        ));
                    }
                    if prefix.is_empty() && matches!(container, "Option" | "Result") {
                        return Some(format!("returned {} {name} {container}", types::line(f)));
                    }
                    return (container == "Vec").then(|| format!("Vec {name}()"));
                }
                let name = text(w.src, f.child_by_field_name("field")?);
                let base = f.child_by_field_name("value")?;
                let line = types::line(f.child_by_field_name("field")?);
                match (name.as_str(), container) {
                    (_, "Err") if base.kind() == "self" => {
                        return Some(format!("returned {line} self.{name} Err"));
                    }
                    ("map_err", "ResultOption") => {}
                    ("take", "Option")
                        if base.kind() == "field_expression"
                            && base.child_by_field_name("value")?.kind() == "self" => {}
                    ("read", "unwrap") if base.kind() == "field_expression" => {
                        container = "ArcRwLock"
                    }
                    ("clone", "") if base.kind() == "field_expression" => container = "clone",
                    ("clone", "") if base.kind() == "identifier" => {
                        if let Some(ty) = super::parameter_type(w, v, base) {
                            let [layer] = ty.layers.as_slice() else {
                                return None;
                            };
                            if !layer.dynamic && layer.path.len() == 1 {
                                return Some(format!(
                                    "project clone {} {}",
                                    ty.scope,
                                    layer.path.last()?
                                ));
                            }
                        }
                    }
                    ("clone", "")
                        if base.kind() == "self"
                            && matches!(
                                super::self_receiver(w, v),
                                super::Receiver::RefSelf
                                    | super::Receiver::MutSelf
                                    | super::Receiver::SelfValue
                            ) =>
                    {
                        let imp = std::iter::successors(base.parent(), Node::parent)
                            .find(|n| n.kind() == "impl_item")?;
                        let ty = imp.child_by_field_name("type")?;
                        let layer = types::outer_layer(w.src, ty, &generics_at(w.src, ty))?;
                        if !layer.dynamic && layer.path.len() == 1 {
                            return Some(format!(
                                "project clone {} {}",
                                w.scope_at(ty),
                                layer.path.last()?
                            ));
                        }
                    }
                    ("unwrap_or_default", "Vec") => container = "optional-items",
                    ("as_deref", "optional-items")
                    | ("as_ref" | "as_mut", "Option" | "Result" | "unwrap")
                    | ("iter" | "iter_mut" | "into_iter" | "filter", "Vec")
                    | ("clone", "") => {}
                    ("borrow" | "borrow_mut", "") => container = "RefCell",
                    ("unwrap" | "expect", "") => container = "unwrap",
                    (_, "") if depth > 0 => return Some(format!("accessor .{name}()")),
                    (_, "") if base.kind() == "identifier" => {
                        return Some(format!("qualified {line} {}.{name}", text(w.src, base)));
                    }
                    (_, "") => return None,
                    _ => return Some(format!("{container} .{name}()")),
                }
                base
            }
            _ => return None,
        };
    }
    None
}
