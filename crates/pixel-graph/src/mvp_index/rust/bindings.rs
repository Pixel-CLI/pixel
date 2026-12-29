// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! What the code says about a name where a site reads it: whether a local
//! or a parameter binds it, the type a binding states, and the generic
//! parameters in scope. Carried from v1's receiver typing
//! (`extract.rs:1459-1636`, rules Y-1 to Y-7), with three corrections:
//! a type keeps its whole path (`crate::git::Runner`, so resolution can
//! prove it), a pattern's binding positions are told from the paths in it
//! (`Some` in `Some(x)` binds nothing; `Foo { a }` binds `a`), and a
//! binding applies only where Rust puts it in scope (an `if let` binds in
//! its consequence, not its `else`; a `for` pattern in its body, not its
//! iterator; a match arm's pattern in its guard too).

pub(super) mod generic;
pub(super) mod io;
pub(super) mod payload;
pub(super) mod slices;

use tree_sitter::Node;

use super::extract::Walker;
use super::types::{self, named_children, rooted_at, segments, text};
use super::{Projection, Receiver, SelfKind, TypeRef};

// Rust Reference, "Method-call expressions". Preserve the constructor
// path and each intermediate method, never their arguments. A single
// unannotated local may stand for the constructor. Bound both the work
// per call and the size of the stored context on generated chains.
fn chain_base<'a>(w: &Walker, mut v: Node<'a>, steps: &mut Vec<String>) -> Option<Node<'a>> {
    while steps.len() < 32 {
        let projected = v.kind() == "try_expression";
        if projected {
            v = v.named_child(0)?;
        }
        let Some(f) = v
            .child_by_field_name("function")
            .filter(|f| f.kind() == "field_expression" && v.kind() == "call_expression")
        else {
            if projected {
                return None;
            }
            break;
        };
        let mut step = text(w.src, f.child_by_field_name("field")?);
        if projected {
            step.push('?');
        }
        steps.push(step);
        v = f.child_by_field_name("value")?;
    }
    Some(v)
}

fn constructor(w: &Walker, v: Node) -> Option<(u32, Vec<String>, String)> {
    if v.kind() != "call_expression" {
        return None;
    }
    let Receiver::Ctor {
        scope,
        path,
        method,
        ..
    } = associated_call(w, v, Projection::Direct)?
    else {
        return None;
    };
    if !path.last()?.starts_with(char::is_uppercase) || path.last()? == "Self" {
        return None;
    }
    Some((scope, path, method))
}

pub(super) fn chain(w: &Walker, value: Node) -> Option<String> {
    let mut steps = Vec::new();
    let mut v = chain_base(w, value, &mut steps)?;
    if v.kind() == "identifier" {
        let name = text(w.src, v);
        let (_, decl) = local_until(w, v, &name, false)?;
        if decl.kind() != "let_declaration"
            || decl.child_by_field_name("type").is_some()
            || text(w.src, decl.child_by_field_name("pattern")?) != name
        {
            return None;
        }
        let init = decl.child_by_field_name("value")?;
        if steps.is_empty() && init.kind() == "match_expression" {
            return match_chain(w, init);
        }
        v = init;
    }
    if steps.is_empty() {
        return None;
    }
    let (scope, path, method) = constructor(w, v)?;
    steps.reverse();
    let key = format!(
        "chain {scope} {} {method} {}",
        path.join("::"),
        steps.join(" ")
    );
    (key.len() <= 1024).then_some(key)
}

// A match has one result type (Rust Reference, "Match expressions").
// Require every arm to start at the same written type in the same scope.
// The resolver must check every constructor and every intermediate step.
fn match_chain(w: &Walker, value: Node) -> Option<String> {
    let body = value.child_by_field_name("body")?;
    if body.has_error() || body.named_child_count() > 32 {
        return None;
    }
    let mut origin = None;
    let mut ctors = Vec::new();
    let mut steps = Vec::new();
    for arm in named_children(body) {
        if matches!(arm.kind(), "line_comment" | "block_comment") {
            continue;
        }
        let mut v = arm.child_by_field_name("value")?;
        if v.kind() == "block" && v.named_child_count() == 1 {
            v = v.named_child(0)?;
        }
        let base = chain_base(w, v, &mut steps)?;
        let (scope, path, method) = constructor(w, base)?;
        let here = (scope, path);
        if origin.as_ref().is_some_and(|first| first != &here) {
            return None;
        }
        origin = Some(here);
        ctors.push(method);
    }
    let (scope, path) = origin?;
    let key = format!(
        "chain {scope} {} {} {}",
        path.join("::"),
        ctors.join(","),
        steps.join(" ")
    );
    (ctors.len() >= 2 && key.len() <= 1024).then_some(key)
}

// A question mark belongs to the method that produces the Result.
// Ordinary owned returns are already in AssocKind.
pub(super) fn chain_result(src: &[u8], ty: Node) -> Option<String> {
    let (inner, suffix) = if ty.kind() == "reference_type" {
        (ty, "")
    } else if segments(src, ty)?.last()? == "Result" {
        (types::first_type_argument(ty)?, "?")
    } else {
        return None;
    };
    let layer = types::outer_layer(src, types::references(inner).1, &generics_at(src, ty))?;
    let [name] = layer.path.as_slice() else {
        return None;
    };
    (!layer.dynamic).then(|| format!("{name}{suffix}"))
}

/// A local or parameter binds the name at the site.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bound {
    /// Its binding states the type: an annotation, a constructor value;
    /// with the references an annotation writes around it, outermost first
    /// (`true` for `&mut`).
    Typed(Receiver, Vec<bool>),
    /// An annotation naming a generic parameter of the code around it, or
    /// a reference to one.
    Generic,
    /// An immutable local initialized with a qualified item path.
    Item {
        path: Vec<String>,
        scope: u32,
        declaration: usize,
        line: u32,
        byte: u32,
    },
    /// A pattern, an unannotated parameter, a value of unknown type.
    Untyped,
}

/// The binding of `ident` that the code at `site` reads, searched outward
/// through each enclosing block (its `let`s that end before the site, the
/// last one winning), pattern and closure up to the function's parameters;
/// `None` when no local binds it, and it is an item's name.
pub fn local(w: &Walker, site: Node, ident: &str) -> Option<Bound> {
    local_until(w, site, ident, false).map(|(bound, _)| bound)
}

/// A query following a parameter already knows its declaration. Only a
/// binding between the use and that parameter can intercept the value.
/// Return the scope-introducing node too so the caller view can trace
/// the exact declaration of an argument passed to drop.
pub(super) fn local_until<'a>(
    w: &Walker,
    site: Node<'a>,
    ident: &str,
    before_params: bool,
) -> Option<(Bound, Node<'a>)> {
    let at = site.start_byte();
    let mut node = site;
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "block" => {
                let mut bound = None;
                for child in named_children(parent) {
                    if child.kind() == "let_declaration"
                        && child.end_byte() <= at
                        && let Some(binding) = let_binding(w, child, ident)
                    {
                        bound = Some((binding, child));
                    }
                }
                if bound.is_some() {
                    return bound;
                }
            }
            "function_item" if before_params => return None,
            "function_item" | "closure_expression" => {
                let params = parent.child_by_field_name("parameters");
                if let Some(binding) = params.and_then(|p| params_binding(w, p, ident)) {
                    return Some((binding, parent));
                }
                if parent.kind() == "function_item" {
                    return None;
                }
            }
            "for_expression" => {
                if is_field(parent, "body", node) && field_binds(w, parent, "pattern", ident) {
                    return Some((Bound::Untyped, parent));
                }
            }
            "match_arm" => {
                if field_binds(w, parent, "pattern", ident) {
                    return Some((Bound::Untyped, parent));
                }
            }
            "if_expression" | "while_expression" => {
                if condition_binding(w, parent, node, site, ident).is_some() {
                    return Some((Bound::Untyped, parent));
                }
            }
            kind if is_item(kind) => return None,
            _ => {}
        }
        node = parent;
    }
    None
}

/// Items end the search: a local of the function around an item is not in
/// scope inside it.
fn is_item(kind: &str) -> bool {
    matches!(
        kind,
        "source_file"
            | "mod_item"
            | "impl_item"
            | "trait_item"
            | "struct_item"
            | "enum_item"
            | "union_item"
            | "const_item"
            | "static_item"
            | "type_item"
            | "function_signature_item"
    )
}

fn is_field(parent: Node, field: &str, child: Node) -> bool {
    parent
        .child_by_field_name(field)
        .is_some_and(|c| c.id() == child.id())
}

fn field_binds(w: &Walker, parent: Node, field: &str, ident: &str) -> bool {
    parent
        .child_by_field_name(field)
        .is_some_and(|pattern| pattern_binds(w.src, pattern, ident))
}

/// `if let` and `while let`: the condition's patterns bind in the body, and
/// a `let` of a chain binds in the conditions after it.
fn condition_binding<'a>(
    w: &Walker,
    parent: Node<'a>,
    from: Node,
    site: Node,
    ident: &str,
) -> Option<Node<'a>> {
    let condition = parent.child_by_field_name("condition")?;
    let body = if parent.kind() == "if_expression" {
        "consequence"
    } else {
        "body"
    };
    let from_body = is_field(parent, body, from);
    let from_condition = condition.id() == from.id();
    let lets = match condition.kind() {
        "let_condition" => vec![condition],
        "let_chain" => named_children(condition)
            .into_iter()
            .filter(|c| c.kind() == "let_condition")
            .collect(),
        _ => Vec::new(),
    };
    lets.into_iter().rev().find(|&binding| {
        let before = binding.end_byte() <= site.start_byte();
        (from_body || (from_condition && before)) && field_binds(w, binding, "pattern", ident)
    })
}

/// `Some(binding)` when the `let` binds `ident`: typed when its pattern is
/// the name alone and its annotation or its value states a type.
fn let_binding(w: &Walker, declaration: Node, ident: &str) -> Option<Bound> {
    let pattern = declaration.child_by_field_name("pattern")?;
    if !pattern_binds(w.src, pattern, ident) {
        return None;
    }
    if let Some(item) = item_binding(w, declaration, pattern, ident) {
        return Some(item);
    }
    if pattern.kind() != "identifier" {
        return Some(Bound::Untyped);
    }
    if let Some(ty) = declaration.child_by_field_name("type") {
        return Some(typed(w, ty, declaration));
    }
    Some(
        declaration
            .child_by_field_name("value")
            .and_then(|value| constructed(w, value))
            .map_or(Bound::Untyped, |receiver| {
                Bound::Typed(receiver, Vec::new())
            }),
    )
}

/// A function item keeps its identity when assigned to an immutable local
/// (Rust Reference, types/function-item and patterns/tuple). Capture the
/// initializer's scope before a nested block can shadow its path. Require
/// plain bindings and a positional match, with no rest or conditional item.
fn item_binding(w: &Walker, decl: Node, pattern: Node, ident: &str) -> Option<Bound> {
    let value = decl.child_by_field_name("value")?;
    if !matches!(value.kind(), "scoped_identifier" | "tuple_expression")
        || decl.has_error()
        || decl.child_by_field_name("type").is_some()
        || named_children(decl)
            .iter()
            .any(|n| n.kind() == "mutable_specifier")
    {
        return None;
    }
    let mut previous = decl.prev_named_sibling();
    while let Some(node) = previous {
        match node.kind() {
            "attribute_item" => return None,
            "line_comment" | "block_comment" => previous = node.prev_named_sibling(),
            _ => break,
        }
    }
    let item = match (pattern.kind(), value.kind()) {
        ("identifier", "scoped_identifier") => value,
        ("tuple_pattern", "tuple_expression") => {
            let names = named_children(pattern);
            let values = named_children(value);
            if names.len() != values.len()
                || names.iter().any(|n| n.kind() != "identifier")
                || values.iter().any(|n| n.kind() != "scoped_identifier")
            {
                return None;
            }
            values[names.iter().position(|n| text(w.src, *n) == ident)?]
        }
        _ => return None,
    };
    let path = segments(w.src, item)?;
    if rooted_at(&path, &generics_at(w.src, decl)) {
        return None;
    }
    let token = item.child_by_field_name("name")?;
    Some(Bound::Item {
        path,
        scope: w.scope_at(decl),
        declaration: decl.id(),
        line: types::line(token),
        byte: u32::try_from(token.start_byte()).ok()?,
    })
}

/// The binding a function's or a closure's parameters give `ident`.
fn params_binding(w: &Walker, params: Node, ident: &str) -> Option<Bound> {
    for param in named_children(params) {
        let (pattern, ty) = match param.kind() {
            "parameter" => (
                param.child_by_field_name("pattern"),
                param.child_by_field_name("type"),
            ),
            "self_parameter" | "variadic_parameter" | "attribute_item" | "line_comment"
            | "block_comment" => continue,
            _ => (Some(param), None),
        };
        let Some(pattern) = pattern else { continue };
        if !pattern_binds(w.src, pattern, ident) {
            continue;
        }
        if pattern.kind() != "identifier" {
            return Some(Bound::Untyped);
        }
        return Some(ty.map_or(Bound::Untyped, |ty| typed(w, ty, params)));
    }
    None
}

/// A type annotation as a binding, read in the scope of `at`.
fn typed(w: &Walker, ty: Node, at: Node) -> Bound {
    let generics = generics_at(w.src, ty);
    let (refs, inner) = types::references(ty);
    if matches!(
        inner.kind(),
        "type_identifier" | "scoped_type_identifier" | "generic_type"
    ) && segments(w.src, inner).is_some_and(|path| rooted_at(&path, &generics))
    {
        return Bound::Generic;
    }
    let layers = types::layers(w.src, ty, &generics);
    if layers.is_empty() {
        Bound::Untyped
    } else {
        let receiver = Receiver::Type(TypeRef {
            scope: w.scope_at(at),
            layers,
        });
        Bound::Typed(receiver, refs)
    }
}

/// True when `ident` is bound by `pattern`: an identifier in a binding
/// position, or a struct pattern's shorthand field. The path of a tuple
/// struct or struct pattern (`Some` in `Some(x)`) and a match guard bind
/// nothing. An explicit stack: a pattern nested deep cannot overflow it.
pub fn pattern_binds(src: &[u8], pattern: Node, ident: &str) -> bool {
    let mut pending = vec![pattern];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "identifier" | "shorthand_field_identifier" => {
                if text(src, node) == ident {
                    return true;
                }
            }
            "scoped_identifier" | "field_identifier" | "type_identifier" => {}
            "match_pattern" | "tuple_struct_pattern" | "struct_pattern" => {
                let skipped = ["condition", "type"]
                    .iter()
                    .filter_map(|field| node.child_by_field_name(field))
                    .map(|c| c.id())
                    .collect::<Vec<_>>();
                pending.extend(
                    named_children(node)
                        .into_iter()
                        .filter(|c| !skipped.contains(&c.id())),
                );
            }
            _ => pending.extend(named_children(node)),
        }
    }
    false
}

/// Only follow the spine of a call. A name in an argument, a string,
/// another arm or a closure says nothing about the binding.
fn initializer_path(w: &Walker, binding: Node) -> Option<Vec<String>> {
    let source = match binding.kind() {
        "match_arm" => binding.parent()?.parent()?,
        "if_expression" | "while_expression" => binding.child_by_field_name("condition")?,
        _ => binding,
    };
    let mut value = source.child_by_field_name("value")?;
    for _ in 0..super::resolve::DEPTH {
        value = match value.kind() {
            "match_expression" => value.child_by_field_name("value")?,
            "call_expression" => {
                let function = value.child_by_field_name("function")?;
                if function.kind() == "field_expression" {
                    function.child_by_field_name("value")?
                } else {
                    let mut path = segments(w.src, function)?;
                    if path.last()?.starts_with(char::is_lowercase) {
                        path.pop();
                    }
                    return path.last()?.starts_with(char::is_uppercase).then_some(path);
                }
            }
            _ => return None,
        };
    }
    None
}

/// The type a method call's receiver is when the code states it (v1's
/// `rust_receiver_type`): `self`, a local whose binding states a type, or a
/// constructor written as the receiver itself (`Runner::new(root).run()`).
pub fn receiver(
    w: &Walker,
    call: Node,
    value: Node,
) -> (Receiver, Option<super::LocalBinding>, String) {
    let mut local = None;
    let mut origin = Some(value);
    let mut iterated = None;
    let receiver = match value.kind() {
        "self" => self_receiver(w, call),
        "field_expression" => named_fields(w, call, value).unwrap_or(Receiver::Unknown),
        "identifier" => match local_until(w, call, &text(w.src, value), false) {
            Some((Bound::Typed(receiver, _), _)) => receiver,
            Some((Bound::Untyped, binding)) => {
                // A let chain may bind the same name twice. Never group
                // its calls by the shared if/while node.
                let eligible = match binding.kind() {
                    "let_declaration" => binding.child_by_field_name("type").is_none(),
                    "match_arm" | "for_expression" => true,
                    "if_expression" | "while_expression" => binding
                        .child_by_field_name("condition")
                        .is_some_and(|c| c.kind() == "let_condition"),
                    _ => false,
                };
                if eligible && !binding.has_error() {
                    if binding.kind() == "for_expression" {
                        iterated = slice_origin(w, binding, value);
                    }
                    // Destructuring, iteration and match arms bind a component,
                    // not the value returned by the expression.
                    origin = binding
                        .child_by_field_name("pattern")
                        .filter(|pattern| {
                            binding.kind() == "let_declaration" && pattern.kind() == "identifier"
                        })
                        .and_then(|_| binding.child_by_field_name("value"));
                    local =
                        u32::try_from(binding.start_byte())
                            .ok()
                            .map(|at| super::LocalBinding {
                                passed: origin
                                    .and_then(|_| payload::passed(w, binding, value))
                                    .map(String::into_boxed_str),
                                at,
                                scope: w.scope_at(binding),
                                path: initializer_path(w, binding).unwrap_or_default(),
                            });
                }
                Receiver::Unknown
            }
            None if text(w.src, value).starts_with(char::is_uppercase) => {
                return (
                    Receiver::Unknown,
                    None,
                    format!("unit {}", text(w.src, value)),
                );
            }
            _ => Receiver::Unknown,
        },
        "call_expression" | "struct_expression" | "try_expression" => {
            constructed(w, value).unwrap_or(Receiver::Unknown)
        }
        _ => Receiver::Unknown,
    };
    let producer = origin
        .filter(|_| receiver == Receiver::Unknown)
        .and_then(|v| producer(w.src, v))
        .or(iterated)
        .unwrap_or_default();
    (receiver, local, producer)
}

// Rust Reference, "Iterator loops". The binding is the element, or
// the second field of (index, element) for enumerate. A filtered loop
// or earlier exit may restrict which elements reach the call.
fn slice_origin(w: &Walker, binding: Node, value: Node) -> Option<String> {
    let source = binding.child_by_field_name("value")?;
    let pattern = binding.child_by_field_name("pattern")?;
    let iter = types::compact(w.src, source);
    let (constant, tail) = iter.split_once(".iter()")?;
    let name = text(w.src, value);
    let ok = match tail {
        "" | ".copied()" => {
            let pat = types::compact(w.src, pattern);
            pat == name || pat.strip_prefix('&') == Some(name.as_str())
        }
        ".enumerate()" if pattern.kind() == "tuple_pattern" => {
            // The wildcard in (_, value) is an anonymous token.
            let tuple = types::compact(w.src, pattern);
            tuple.split_once(',')?.1 == format!("{name})")
        }
        _ => false,
    };
    if !ok
        || !constant.chars().all(|c| c.is_alphanumeric() || c == '_')
        || local(w, source, constant).is_some()
        || generics_at(w.src, source).iter().any(|g| g == constant)
    {
        return None;
    }
    // Bound the scan even when a generated loop contains many calls.
    // A token in a comment may withhold a suggestion, which is safe.
    let body = binding.child_by_field_name("body")?;
    let prefix = w.src.get(body.start_byte()..value.start_byte())?;
    if prefix.len() > 4096 {
        return None;
    }
    if prefix.contains(&b'?')
        || prefix
            .split(|b| !b.is_ascii_alphanumeric() && *b != b'_')
            .any(|token| matches!(token, b"break" | b"continue" | b"return"))
    {
        return None;
    }
    // An earlier arm may have tested this item in its guard even
    // when the match expression itself was switched to another value.
    if w.receiver_guarded(value)
        || std::iter::successors(value.parent(), Node::parent)
            .take_while(|n| *n != binding)
            .any(|n| n.kind() == "match_pattern")
    {
        return Some(format!("slice {constant} {}", slices::guard(w, value)?));
    }
    Some(format!("slice {constant}"))
}

/// Match the expression's outer operation only. An argument or earlier
/// chain link may have a completely different type (Rust Reference,
/// "Method-call expressions", "Field access expressions", "Try propagation").
fn producer(src: &[u8], mut value: Node) -> Option<String> {
    let tried = value.kind() == "try_expression";
    if tried {
        value = named_children(value).into_iter().next()?;
    }
    match value.kind() {
        "field_expression" if !tried => Some(format!(
            ".{}",
            text(src, value.child_by_field_name("field")?)
        )),
        "call_expression" => {
            let f = value.child_by_field_name("function")?;
            let name = match f.kind() {
                "field_expression" => format!(".{}", text(src, f.child_by_field_name("field")?)),
                "identifier" => text(src, f),
                _ => return None,
            };
            let suffix = if tried { "?" } else { "" };
            Some(format!("{name}(){suffix}"))
        }
        _ => None,
    }
}

/// Rust Reference, "Field access expressions". Walk only named projections.
/// A call, index, tuple field or typed self needs its own receiver rules.
fn named_fields(w: &Walker, call: Node, mut value: Node) -> Option<Receiver> {
    let mut path = Vec::new();
    while value.kind() == "field_expression" {
        let field = value.child_by_field_name("field")?;
        if field.kind() != "field_identifier" || path.len() == super::resolve::DEPTH as usize {
            return None;
        }
        path.push(text(w.src, field));
        value = value.child_by_field_name("value")?;
    }
    path.reverse();
    match value.kind() {
        "self"
            if matches!(
                self_receiver(w, call),
                Receiver::SelfValue | Receiver::RefSelf | Receiver::MutSelf
            ) =>
        {
            Some(Receiver::SelfField(path))
        }
        "identifier" => Some(Receiver::ParameterField(
            parameter_type(w, call, value)?,
            path,
        )),
        _ => None,
    }
}

/// Rust Reference, "Scopes" and "Raw identifiers". Read the type where
/// the parameter is written. Both spellings of its name can be shadowed.
fn parameter_type(w: &Walker, call: Node, value: Node) -> Option<TypeRef> {
    let name = text(w.src, value);
    let (Bound::Typed(Receiver::Type(ty), _), owner) = local_until(w, call, &name, false)? else {
        return None;
    };
    if owner.kind() != "function_item" {
        return None;
    }
    let alternate = name
        .strip_prefix("r#")
        .map_or_else(|| format!("r#{name}"), str::to_owned);
    if local_until(w, call, &alternate, true).is_some() {
        return None;
    }
    // Conditional parameters may bind one name to different types.
    let params = owner.child_by_field_name("parameters")?;
    if params.has_error()
        || named_children(params)
            .iter()
            .any(|n| n.kind() == "attribute_item")
    {
        return None;
    }
    // A statement macro can expand to a let binding using a name supplied
    // by the caller. Check enclosing blocks up to the parameter only.
    for block in std::iter::successors(call.parent(), Node::parent)
        .take_while(|node| *node != owner)
        .filter(|node| node.kind() == "block")
    {
        for stmt in named_children(block) {
            if stmt.end_byte() > call.start_byte() {
                break;
            }
            if stmt.kind() == "macro_invocation"
                || (stmt.kind() == "expression_statement"
                    && named_children(stmt)
                        .iter()
                        .any(|n| n.kind() == "macro_invocation"))
            {
                return None;
            }
        }
    }
    Some(ty)
}

/// `self` in the function around `call`: the impl's type, or the type a
/// typed `self` states (`self: Box<Self>` is a `Box`, whose own methods
/// come first).
fn self_receiver(w: &Walker, call: Node) -> Receiver {
    let function =
        std::iter::successors(call.parent(), |n| n.parent()).find(|n| n.kind() == "function_item");
    let params = function.and_then(|f| f.child_by_field_name("parameters"));
    let typed_self = params.and_then(|params| {
        let first = named_children(params).into_iter().find(|p| {
            !matches!(
                p.kind(),
                "attribute_item" | "line_comment" | "block_comment"
            )
        })?;
        let is_self = first.kind() == "parameter"
            && first
                .child_by_field_name("pattern")
                .is_some_and(|p| p.kind() == "self");
        let ty = first.child_by_field_name("type").filter(|_| is_self)?;
        Some(typed(w, ty, params))
    });
    match typed_self {
        Some(Bound::Typed(receiver, _)) => receiver,
        Some(Bound::Untyped | Bound::Generic | Bound::Item { .. }) => Receiver::Unknown,
        None => match function.map(|f| w.self_kind(f)) {
            Some(SelfKind::RefMut) => Receiver::MutSelf,
            Some(SelfKind::Ref) => Receiver::RefSelf,
            Some(SelfKind::Value) => Receiver::SelfValue,
            _ => Receiver::Unknown,
        },
    }
}

/// A value whose type resolution can prove from what makes it: a call to
/// a type's associated function `T::f(…)` (v1 took `new` and `default`
/// only, by convention; resolution checks that the function returns `Self`
/// or `T`, whatever its name), what `?`, `.unwrap()` or `.expect(…)` takes
/// out of one (resolution checks that it returns std's `Result` or
/// `Option` of `T`), or a struct literal `T { … }`.
pub fn constructed(w: &Walker, value: Node) -> Option<Receiver> {
    match value.kind() {
        "struct_expression" => {
            let path = segments(w.src, value.child_by_field_name("name")?)?;
            (!rooted_at(&path, &generics_at(w.src, value))).then(|| Receiver::Literal {
                scope: w.scope_at(value),
                path,
            })
        }
        "call_expression" => match unwrapped(w, value) {
            Some(call) => associated_call(w, call, Projection::Unwrapped),
            None => associated_call(w, value, Projection::Direct),
        },
        "try_expression" => {
            let operand = named_children(value).into_iter().next()?;
            if operand.kind() != "call_expression" {
                return None;
            }
            // std::result::Result::map_err consumes self and preserves Ok(T).
            // A same-named trait method on Option need not. Keep that
            // distinction until lookup proves the constructor's return type.
            let function = operand.child_by_field_name("function")?;
            if function.kind() == "field_expression"
                && text(w.src, function.child_by_field_name("field")?) == "map_err"
            {
                let inner = function.child_by_field_name("value")?;
                return (inner.kind() == "call_expression")
                    .then(|| associated_call(w, inner, Projection::MapErr))
                    .flatten();
            }
            associated_call(w, operand, Projection::Unwrapped)
        }
        _ => None,
    }
}

/// `T::f(…)` as a [`Receiver::Ctor`], with any success projection. A path
/// rooted at a generic parameter names whatever the parameter is.
fn associated_call(w: &Walker, call: Node, projection: Projection) -> Option<Receiver> {
    let function = call.child_by_field_name("function")?;
    if function.kind() != "scoped_identifier" {
        return None;
    }
    let method = text(w.src, function.child_by_field_name("name")?);
    let path = segments(w.src, function.child_by_field_name("path")?)?;
    (!rooted_at(&path, &generics_at(w.src, call))).then(|| Receiver::Ctor {
        scope: w.scope_at(call),
        path,
        method,
        projection,
    })
}

/// The call `.unwrap()` or `.expect(msg)` is made on, when it is one: on
/// std's `Result` or `Option` (which resolution proves of the call's
/// return type), Rust's method probe takes their inherent method, by value,
/// before any trait's, and it gives the `Ok` or `Some` value.
fn unwrapped<'t>(w: &Walker, call: Node<'t>) -> Option<Node<'t>> {
    let function = call.child_by_field_name("function")?;
    if function.kind() != "field_expression" {
        return None;
    }
    let field = text(w.src, function.child_by_field_name("field")?);
    let value = function.child_by_field_name("value")?;
    (matches!(field.as_str(), "unwrap" | "expect") && value.kind() == "call_expression")
        .then_some(value)
}

/// The names of the generic type and const parameters of every item
/// around `node`.
pub fn generics_at(src: &[u8], node: Node) -> Vec<String> {
    let mut names = Vec::new();
    let mut current = Some(node);
    while let Some(n) = current {
        if matches!(
            n.kind(),
            "function_item"
                | "function_signature_item"
                | "impl_item"
                | "trait_item"
                | "struct_item"
                | "enum_item"
                | "union_item"
                | "type_item"
        ) && let Some(params) = n.child_by_field_name("type_parameters")
        {
            for param in named_children(params) {
                let name = match param.kind() {
                    "type_parameter" | "const_parameter" => param.child_by_field_name("name"),
                    _ => None,
                };
                names.extend(name.map(|name| text(src, name)));
            }
        }
        current = n.parent();
    }
    names
}

/// The names of the type and const parameters an item declares itself, in
/// order: what the arguments written on it stand for.
pub fn own_parameter_names(src: &[u8], item: Node) -> Vec<String> {
    own_parameters(item)
        .0
        .into_iter()
        .map(|(name, _)| text(src, name))
        .collect()
}

/// The type parameters an item declares itself, each with its bounds as
/// written in its list (`T: Copy`), and its `where` predicates.
fn own_parameters(item: Node) -> (Vec<(Node, Option<Node>)>, Vec<Node>) {
    let mut params = Vec::new();
    if let Some(list) = item.child_by_field_name("type_parameters") {
        for param in named_children(list) {
            let name = match param.kind() {
                "type_parameter" | "const_parameter" => param.child_by_field_name("name"),
                _ => None,
            };
            if let Some(name) = name {
                params.push((name, param.child_by_field_name("bounds")));
            }
        }
    }
    let predicates = named_children(item)
        .into_iter()
        .filter(|child| child.kind() == "where_clause")
        .flat_map(named_children)
        .filter(|predicate| predicate.kind() == "where_predicate")
        .collect();
    (params, predicates)
}

/// What a type parameter is held to: the bounds its list and the `where`
/// predicates on it alone give it, each on one line, sorted; `?Sized`
/// among them when `keep_unsized`, and those every parameter meets (a
/// lifetime, `Sized`) left out.
///
/// A bound naming a parameter of the item or `Self` (`T: PartialEq<U>`)
/// means something else in another item: it is left out, and the second
/// value is then true.
fn bound_texts(
    src: &[u8],
    name: &str,
    own: Option<Node>,
    predicates: &[Node],
    keep_unsized: bool,
    params: &[String],
) -> (Vec<String>, bool) {
    let mut lists: Vec<Node> = own.into_iter().collect();
    lists.extend(predicates.iter().filter_map(|predicate| {
        let left = predicate.child_by_field_name("left")?;
        (text(src, left) == name)
            .then(|| predicate.child_by_field_name("bounds"))
            .flatten()
    }));
    let mut named = false;
    let mut out: Vec<String> = Vec::new();
    for bound in lists.into_iter().flat_map(named_children) {
        match bound.kind() {
            "removed_trait_bound" if keep_unsized => out.push("?Sized".to_owned()),
            "removed_trait_bound" | "lifetime" | "line_comment" | "block_comment" => {}
            _ => {
                let mut names = params.to_vec();
                names.push("Self".to_owned());
                if types::count_names(src, bound, &names)
                    .iter()
                    .any(|n| *n > 0)
                {
                    named = true;
                    continue;
                }
                let written = types::squash(src, bound);
                if written != "Sized" {
                    out.push(written);
                }
            }
        }
    }
    out.sort();
    out.dedup();
    (out, named)
}

/// What an impl requires of each of its type parameters (D43, D20), by
/// name: the bounds it gives it alone ([`bound_texts`]), or `None` when
/// the rules do not read the parameter as ranging over every type its
/// bounds allow: a bound naming a parameter, a `where` predicate on a type
/// built on it or on `Self` with a bound only some types meet, a second
/// use in `args` (the self type's or the trait's), or a use in `elsewhere`
/// (the self type, for the trait's arguments).
pub fn param_bounds(
    src: &[u8],
    imp: Node,
    args: Option<Node>,
    elsewhere: Option<Node>,
) -> Vec<(String, Option<Vec<String>>)> {
    let (params, predicates) = own_parameters(imp);
    let names: Vec<String> = params.iter().map(|(name, _)| text(src, *name)).collect();
    let mut out: Vec<(String, Option<Vec<String>>)> = params
        .iter()
        .zip(&names)
        .map(|((_, own), name)| {
            let (bounds, named) = bound_texts(src, name, *own, &predicates, false, &names);
            (name.clone(), (!named).then_some(bounds))
        })
        .collect();
    let mut tangled = vec![false; names.len()];
    for predicate in &predicates {
        let (Some(left), Some(bounds)) = (
            predicate.child_by_field_name("left"),
            predicate.child_by_field_name("bounds"),
        ) else {
            continue;
        };
        if !types::restricts(src, bounds) || names.contains(&text(src, left)) {
            continue;
        }
        let on_self = types::count_names(src, left, &["Self".to_owned()])[0] > 0;
        for (at, count) in types::count_names(src, left, &names)
            .into_iter()
            .enumerate()
        {
            tangled[at] |= on_self || count > 0;
        }
    }
    if let Some(args) = args.and_then(|ty| ty.child_by_field_name("type_arguments")) {
        for (at, count) in types::count_names(src, args, &names)
            .into_iter()
            .enumerate()
        {
            tangled[at] |= count > 1;
        }
    }
    if let Some(elsewhere) = elsewhere {
        for (at, count) in types::count_names(src, elsewhere, &names)
            .into_iter()
            .enumerate()
        {
            tangled[at] |= count > 0;
        }
    }
    for (entry, tangled) in out.iter_mut().zip(tangled) {
        if tangled {
            entry.1 = None;
        }
    }
    out
}

/// The bounds a struct, enum or union declares on each of its type and
/// const parameters, in order ([`bound_texts`], `?Sized` kept, one naming
/// a parameter left out): every value of the type meets them (D43). Empty
/// when none has one.
pub fn declared_bounds(src: &[u8], item: Node) -> Vec<Vec<String>> {
    let (params, predicates) = own_parameters(item);
    let names: Vec<String> = params.iter().map(|(name, _)| text(src, *name)).collect();
    let out: Vec<Vec<String>> = params
        .iter()
        .zip(&names)
        .map(|((_, own), name)| bound_texts(src, name, *own, &predicates, true, &names).0)
        .collect();
    if out.iter().all(Vec::is_empty) {
        Vec::new()
    } else {
        out
    }
}

// Rust Reference, "Trait bounds". The signature can identify a trait
// for caller discovery even when the concrete dispatch is unknowable.
pub(super) fn parameter_bound(w: &Walker, value: Node) -> Option<String> {
    if value.kind() != "identifier" {
        return None;
    }
    let var = text(w.src, value);
    let (_, owner) = local_until(w, value, &var, false)?;
    if owner.kind() != "function_item" {
        return None;
    }
    let params = named_children(owner.child_by_field_name("parameters")?);
    let param = params.into_iter().find(|p| {
        p.child_by_field_name("pattern")
            .is_some_and(|pat| pat.kind() == "identifier" && text(w.src, pat) == var)
    })?;
    let (_, ty) = types::references(param.child_by_field_name("type")?);
    if ty.kind() != "type_identifier" {
        return None;
    }
    let (scope, bound) = generic_bound(w, owner, &text(w.src, ty))?;
    Some(format!("bound {scope} {bound}"))
}

pub(super) fn projected_bound(w: &Walker, func: Node) -> Option<super::Form> {
    let path = segments(w.src, func)?;
    let [param, projection, name] = path.as_slice() else {
        return None;
    };
    let owner =
        std::iter::successors(func.parent(), Node::parent).find(|n| n.kind() == "function_item")?;
    let (scope, bound) = generic_bound(w, owner, param)?;
    Some(super::Form::Bound {
        scope,
        bound,
        projection: projection.clone(),
        name: name.clone(),
    })
}

fn generic_bound(w: &Walker, owner: Node, param: &str) -> Option<(u32, String)> {
    let implementation = owner.parent()?.parent().filter(|n| n.kind() == "impl_item");
    for item in std::iter::once(owner).chain(implementation) {
        let (params, predicates) = own_parameters(item);
        let Some((_, own)) = params.iter().find(|(id, _)| text(w.src, *id) == param) else {
            continue;
        };
        let (bounds, other) = bound_texts(
            w.src,
            param,
            *own,
            &predicates,
            false,
            &generics_at(w.src, item),
        );
        let [bound] = bounds.as_slice() else {
            return None;
        };
        if other || !bound.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return None;
        }
        return Some((w.scope_at(item), bound.clone()));
    }
    None
}
