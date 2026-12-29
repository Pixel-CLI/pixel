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
            let (base, kind) = closure(w.src, b, &name)?;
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

pub(in crate::mvp_index::rust) fn witness(w: &Walker, mut v: Node) -> Option<String> {
    let mut container = "";
    // Keep repeated local lookups bounded even across long let chains.
    for depth in 0..7 {
        v = match v.kind() {
            "identifier" => match binding(w, v, &mut container)? {
                Source::Expr(expr) => expr,
                Source::Witness(key) => return Some(key),
            },
            "reference_expression" => v.child_by_field_name("value")?,
            "parenthesized_expression" => v.named_child(0)?,
            "index_expression" if container.is_empty() => {
                container = "Vec";
                v.named_child(0)?
            }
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
