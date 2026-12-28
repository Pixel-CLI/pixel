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
        "and_then" | "is_some_and" | "filter" => "Option",
        "is_ok_and" => "Result",
        _ => return None,
    };
    Some((f.child_by_field_name("value")?, container))
}

fn binding<'a>(w: &Walker, value: Node<'a>, container: &mut &'static str) -> Option<Node<'a>> {
    let name = text(w.src, value);
    let (_, mut b) = local_until(w, value, &name, false)?;
    match b.kind() {
        "closure_expression" if container.is_empty() => {
            let (base, kind) = closure(w.src, b, &name)?;
            *container = kind;
            return Some(base);
        }
        "if_expression" | "while_expression" => b = b.child_by_field_name("condition")?,
        "let_declaration" if b.child_by_field_name("type").is_none() => {}
        "for_expression" if container.is_empty() => {}
        _ => return None,
    }
    let pat = b.child_by_field_name("pattern")?;
    if b.has_error() {
        return None;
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
        if arg.kind() != "identifier" || text(w.src, arg) != name {
            return None;
        }
        *container = match text(w.src, variant).as_str() {
            "Some" => "Option",
            "Ok" => "Result",
            _ => return None,
        };
    } else {
        return None;
    }
    b.child_by_field_name("value")
}

pub(in crate::mvp_index::rust) fn witness(w: &Walker, mut v: Node) -> Option<String> {
    let mut container = "";
    // Keep repeated local lookups bounded even across long let chains.
    for depth in 0..7 {
        v = match v.kind() {
            "identifier" => binding(w, v, &mut container)?,
            "reference_expression" => v.child_by_field_name("value")?,
            "parenthesized_expression" => v.named_child(0)?,
            "index_expression" if container.is_empty() => {
                container = "Vec";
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
            "call_expression" => {
                let f = v.child_by_field_name("function")?;
                if f.kind() != "field_expression" {
                    let path = segments(w.src, f)?;
                    let (name, prefix) = path.split_last()?;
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
                    return (container == "Vec").then(|| format!("Vec {name}()"));
                }
                let name = text(w.src, f.child_by_field_name("field")?);
                let base = f.child_by_field_name("value")?;
                match (name.as_str(), container) {
                    ("as_ref" | "as_mut", "Option" | "Result" | "unwrap")
                    | ("iter" | "iter_mut" | "into_iter", "Vec")
                    | ("clone", "") => {}
                    ("borrow" | "borrow_mut", "") => container = "RefCell",
                    ("unwrap" | "expect", "") => container = "unwrap",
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
