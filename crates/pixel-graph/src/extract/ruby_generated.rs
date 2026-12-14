// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Methods Ruby and Rails define without a `def`: `attr_reader`,
//! `attr_writer`, `attr_accessor`, `alias_method` (and the `alias` keyword),
//! `delegate` and the Active Record `scope`.
//!
//! Each literal declaration becomes a method symbol of the class or module
//! whose body holds it, spanning the declaration itself, so navigation to the
//! generated method lands on the line that creates it. Only literal names are
//! read: a splat, a variable or an interpolated string names nothing the
//! extractor can know, and the declaration then generates no symbol.
//!
//! An alias and a delegator also reference the method they forward to on
//! their own owner (`alias_method :full, :name` → `#name`, `delegate :email,
//! to: :user` → `#user`), resolved by the owner-relative rule of
//! [`super::ruby_callbacks::ReferenceKind::Alias`]. A delegator never links
//! to the delegate's own method (`User#email`): the type `user` returns is
//! not known to the graph.
//! <https://docs.ruby-lang.org/en/master/Module.html#method-i-attr_accessor>
//! <https://api.rubyonrails.org/classes/Module.html#method-i-delegate>
//! <https://api.rubyonrails.org/classes/ActiveRecord/Scoping/Named/ClassMethods.html#method-i-scope>

use tree_sitter::Node;

use super::{RubyDefs, Walker, each_child, field_text};
use crate::store::SymbolKind;

/// `arg_of` of an alias's reference to the method it copies. It starts with
/// `:`, which no Ruby method name does, so an ordinary argument passed to a
/// method called `alias_method` never takes the alias rule.
pub(crate) const ALIAS_REFERENCE: &str = ":alias";
/// `arg_of` of a delegator's reference to its `to:` method.
pub(crate) const DELEGATE_REFERENCE: &str = ":delegate";

/// A Ruby method's visibility, as `public`, `private` and `protected` set it.
/// <https://docs.ruby-lang.org/en/master/Module.html#method-i-private>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Visibility {
    Public,
    Private,
    Protected,
}

impl Visibility {
    pub(super) fn from_word(word: &str) -> Option<Self> {
        match word {
            "public" => Some(Self::Public),
            "private" => Some(Self::Private),
            "protected" => Some(Self::Protected),
            _ => None,
        }
    }

    /// A method or accessor's signature with this visibility: `private attr_reader
    /// :a`, or the declaration alone when public.
    pub(super) fn sign(self, declaration: &str) -> String {
        match self {
            Self::Public => declaration.to_string(),
            Self::Private => format!("private {declaration}"),
            Self::Protected => format!("protected {declaration}"),
        }
    }
}

/// The generated method names a declaring `call` defines, with the method it
/// forwards to on the same owner, if any.
struct Generated {
    names: Vec<String>,
    /// Separator of the generated names: `#` for an instance method, `.` for
    /// a method of the class itself (`scope`, or an accessor in `class <<
    /// self`).
    separator: char,
    /// `(arg_of, method)` of the reference every generated name carries.
    forwards_to: Option<(&'static str, String)>,
    /// Each name's own signature, parallel to `names`, when one declaration
    /// defines several names alike (`attr_reader :a, :b` is `attr_reader :a`
    /// and `attr_reader :b`); empty when the declaration's text is every
    /// name's signature.
    sigs: Vec<String>,
}

/// RSpec defines a named memoized helper on the example group. Use that
/// generated method as the instance block's symbol too, so its body has
/// exactly one caller identity. Dynamic names keep the anonymous DSL block.
pub(super) fn memoized_helper(w: &mut Walker, call: Node, method: &str) -> bool {
    let Some(arg) = memoized_name_node(call, method) else {
        return false;
    };
    let Some(name) = literal_name(w, arg) else {
        return false;
    };
    // These names either raise in RSpec or would corrupt the graph's
    // qualified method separator.
    if matches!(name.as_str(), "initialize" | "to_s") || name.contains(['#', '.']) {
        return false;
    }
    push(
        w,
        call,
        Generated {
            names: vec![name],
            separator: '#',
            forwards_to: None,
            sigs: Vec::new(),
        },
        false,
    )
}

pub(crate) fn is_memoized_dsl(method: &str) -> bool {
    matches!(method, "let" | "let!" | "subject" | "subject!")
}

/// The sole literal symbol argument of an instance-side RSpec declaration.
pub(crate) fn memoized_name_node<'tree>(call: Node<'tree>, method: &str) -> Option<Node<'tree>> {
    if !is_memoized_dsl(method)
        || call.child_by_field_name("receiver").is_some()
        || call.child_by_field_name("block").is_none()
    {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let mut args = args
        .named_children(&mut cursor)
        .filter(|n| n.kind() != "comment");
    let arg = args.next()?;
    (args.next().is_none() && matches!(arg.kind(), "simple_symbol" | "delimited_symbol"))
        .then_some(arg)
}

/// Record the methods a receiver-less declaration `call` of `method` defines
/// in the current class or module body. `defs` is how a `def` written at that
/// point is qualified, which an accessor follows, and `section` the
/// visibility the bare words before it set, which an inline `private
/// attr_reader :a` overrides. True iff it generated at least one method.
pub(super) fn walk_declaration(
    w: &mut Walker,
    call: Node,
    method: &str,
    defs: RubyDefs,
    section: Visibility,
) -> bool {
    if w.stack.is_empty() || !in_owner_body(call) {
        return false;
    }
    let inline = inline_visibility(w, call);
    let visibility = inline.map_or(section, |(_, visibility)| visibility);
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let instance = match defs {
        RubyDefs::Instance => '#',
        RubyDefs::Singleton => '.',
    };
    let generated = match method {
        "attr_reader" => accessors(w, args, method, visibility, instance, &[""]),
        "attr_writer" => accessors(w, args, method, visibility, instance, &["="]),
        "attr_accessor" => accessors(w, args, method, visibility, instance, &["", "="]),
        "alias_method" => alias_method(w, args, instance),
        "delegate" => delegate(w, args, instance),
        // A scope is a class method of the model, whatever the frame.
        "scope" => scope(w, args),
        _ => None,
    };
    generated.is_some_and(|generated| {
        let declaration = inline.map_or(call, |(wrapper, _)| wrapper);
        let complete =
            standalone_declaration(declaration) && call.child_by_field_name("block").is_none();
        push(w, call, generated, complete)
    })
}

/// `alias new old` (the keyword): `new` is a copy of `old` on the same owner.
/// Global-variable aliases (`alias $new $old`) define no method.
pub(super) fn walk_alias_keyword(w: &mut Walker, node: Node, defs: RubyDefs) {
    if w.stack.is_empty() || !in_owner_body(node) {
        return;
    }
    let (Some(new), Some(old)) = (
        node.child_by_field_name("name")
            .and_then(|n| method_name(w, n)),
        node.child_by_field_name("alias")
            .and_then(|n| method_name(w, n)),
    ) else {
        return;
    };
    let separator = match defs {
        RubyDefs::Instance => '#',
        RubyDefs::Singleton => '.',
    };
    push(
        w,
        node,
        Generated {
            names: vec![new],
            separator,
            forwards_to: Some((ALIAS_REFERENCE, old)),
            sigs: Vec::new(),
        },
        false,
    );
}

/// The visibility of a receiver-less `private`/`protected`/`public` call
/// whose argument `call` is: `private attr_reader :a` makes `a` private
/// whatever the section says.
pub(super) fn inline_visibility<'tree>(
    w: &Walker,
    call: Node<'tree>,
) -> Option<(Node<'tree>, Visibility)> {
    let wrapper = call
        .parent()
        .filter(|p| p.kind() == "argument_list")?
        .parent()?;
    if wrapper.kind() != "call" || wrapper.child_by_field_name("receiver").is_some() {
        return None;
    }
    let visibility = Visibility::from_word(&field_text(w, wrapper, "method")?)?;
    Some((wrapper, visibility))
}

/// A section boundary or named modifier can lie outside the declaration.
pub(crate) fn visibility_changed(old: &str, new: &str) -> bool {
    let visibility = |sig: &str| {
        sig.split_whitespace()
            .next()
            .and_then(Visibility::from_word)
    };
    visibility(old) != visibility(new)
}

/// A direct class or module body statement has no surrounding guard.
fn standalone_declaration(node: Node) -> bool {
    node.child_by_field_name("block").is_none()
        && node.parent().is_some_and(|body| {
            body.kind() == "body_statement"
                && body.parent().is_some_and(|owner| {
                    matches!(owner.kind(), "class" | "module" | "singleton_class")
                })
        })
}

/// `private :a, :b` (or `protected`, `public`) in an owner body: Ruby sets
/// the visibility of methods already defined under those names.
pub(super) fn walk_visibility_call(w: &mut Walker, call: Node, method: &str, defs: RubyDefs) {
    let Some(visibility) = Visibility::from_word(method) else {
        return;
    };
    if w.stack.is_empty() || !in_owner_body(call) {
        return;
    }
    let Some(args) = call.child_by_field_name("arguments") else {
        return;
    };
    let separator = match defs {
        RubyDefs::Instance => '#',
        RubyDefs::Singleton => '.',
    };
    let owner = w.stack.join("::");
    for arg in positional(args) {
        let Some(name) = literal_name(w, arg) else {
            continue;
        };
        let qualified = format!("{owner}{separator}{name}");
        let Some(symbol) = w
            .symbols
            .iter_mut()
            .rev()
            .find(|s| s.qualified == qualified && s.kind == SymbolKind::Method)
        else {
            continue;
        };
        let declaration = symbol
            .sig
            .strip_prefix("private ")
            .or_else(|| symbol.sig.strip_prefix("protected "))
            .unwrap_or(&symbol.sig);
        if declaration.split_whitespace().next() == Some("def")
            || declaration.starts_with("attr_reader ")
            || declaration.starts_with("attr_writer ")
            || declaration.starts_with("attr_accessor ")
        {
            symbol.sig = visibility.sign(declaration);
        }
    }
}

/// True iff `node` sits in a class, module or `class << self` body, directly
/// or through blocks (`included do`), not in a method body.
fn in_owner_body(node: Node) -> bool {
    std::iter::successors(node.parent(), Node::parent)
        .find(|n| {
            matches!(
                n.kind(),
                "class" | "module" | "singleton_class" | "method" | "singleton_method"
            )
        })
        .is_some_and(|n| matches!(n.kind(), "class" | "module" | "singleton_class"))
}

/// The accessors `method` (`attr_reader`, ...) defines. Each one's signature
/// is its visibility, `method` and its own name. For a standalone call,
/// these describe the whole definition.
fn accessors(
    w: &Walker,
    args: Node,
    method: &str,
    visibility: Visibility,
    separator: char,
    suffixes: &[&str],
) -> Option<Generated> {
    let mut names = Vec::new();
    let mut sigs = Vec::new();
    for arg in positional(args) {
        if let Some(name) = literal_name(w, arg) {
            for suffix in suffixes {
                names.push(format!("{name}{suffix}"));
                sigs.push(visibility.sign(&format!("{method} :{name}")));
            }
        }
    }
    Some(Generated {
        names,
        separator,
        forwards_to: None,
        sigs,
    })
}

fn alias_method(w: &Walker, args: Node, separator: char) -> Option<Generated> {
    let [new, old] = positional(args)[..] else {
        return None;
    };
    Some(Generated {
        names: vec![literal_name(w, new)?],
        separator,
        forwards_to: Some((ALIAS_REFERENCE, literal_name(w, old)?)),
        sigs: Vec::new(),
    })
}

/// `delegate :a, :b, to: :target, prefix: true | :custom`. A dynamic `to:`
/// still names the delegators unless a `prefix: true` needs it; a dynamic
/// prefix names nothing. `to:` an instance variable, a constant or `:class`
/// forwards to no method of the owner, so no reference is recorded. A
/// Ruby 3.1 shorthand option (`to:`, `prefix:`, `allow_nil:` with no value)
/// passes the local variable of that name: dynamic, like any other variable.
/// <https://docs.ruby-lang.org/en/3.1/NEWS_md.html#label-Language+changes>
fn delegate(w: &Walker, args: Node, separator: char) -> Option<Generated> {
    let mut target: Option<Option<String>> = None;
    let mut prefix: Option<Prefix> = None;
    for arg in each_child(args).into_iter().filter(|a| a.kind() == "pair") {
        let Some(key) = field_text(w, arg, "key") else {
            continue;
        };
        let value = arg.child_by_field_name("value");
        match key.trim_start_matches(':').trim_end_matches(':') {
            "to" => target = Some(value.and_then(|value| literal_name(w, value))),
            "prefix" => {
                let value = value?;
                prefix = Some(match value.kind() {
                    "true" => Prefix::Target,
                    "false" | "nil" => Prefix::None,
                    _ => Prefix::Custom(literal_name(w, value)?),
                });
            }
            _ => {}
        }
    }
    // Rails raises without `to:`; such a call defines nothing.
    let target = target?;
    let prefix = match prefix.unwrap_or(Prefix::None) {
        Prefix::None => String::new(),
        Prefix::Target => format!("{}_", target.clone()?),
        Prefix::Custom(custom) => format!("{custom}_"),
    };
    let methods = positional(args);
    let literals: Vec<_> = methods
        .iter()
        .filter_map(|&arg| literal_name(w, arg))
        .collect();
    let names = literals
        .iter()
        .map(|name| format!("{prefix}{name}"))
        .collect();
    // Never use a partial or truncated signature as proof of equality.
    let sigs = if literals.len() == methods.len() {
        delegate_signatures(w, args, &literals).unwrap_or_default()
    } else {
        Vec::new()
    };
    let forwards_to = target
        .filter(|t| is_method_name(t) && t != "class")
        .map(|t| (DELEGATE_REFERENCE, t));
    Some(Generated {
        names,
        separator,
        forwards_to,
        sigs,
    })
}

/// Keep literal options from every line in a stable order. Shorthand,
/// splats and computed values retain the conservative first-line fallback.
fn delegate_signatures(w: &Walker, args: Node, methods: &[String]) -> Option<Vec<String>> {
    if args.has_error() {
        return None;
    }
    let mut options = std::collections::BTreeMap::new();
    for pair in each_child(args).into_iter().filter(Node::is_named) {
        match pair.kind() {
            "comment" | "simple_symbol" | "string" | "delimited_symbol" => continue,
            "pair" => {}
            _ => return None,
        }
        let key = field_text(w, pair, "key")?;
        let key = key.trim_matches(':');
        let value = pair.child_by_field_name("value")?;
        if !matches!(key, "to" | "prefix" | "allow_nil" | "private")
            || !(matches!(value.kind(), "true" | "false" | "nil")
                || literal_name(w, value).is_some())
        {
            return None;
        }
        let raw = w.text(value);
        if raw.contains(char::is_whitespace) || options.insert(key.to_owned(), raw).is_some() {
            return None;
        }
    }
    let suffix = options
        .into_iter()
        .map(|(key, value)| format!(", {key}: {value}"))
        .collect::<String>();
    if suffix.len() > super::SIG_CAP {
        return None;
    }
    methods
        .iter()
        .map(|method| {
            if method.contains([',', '#', '.']) || method.contains(char::is_whitespace) {
                return None;
            }
            let sig = format!("delegate :{method}{suffix}");
            (sig.len() <= super::SIG_CAP).then_some(sig)
        })
        .collect()
}

/// The original method name survives a change of prefix. Only complete
/// signatures produced above have this format.
pub(crate) fn delegated_name(sig: &str) -> Option<&str> {
    sig.strip_prefix("delegate :")?
        .split_once(", ")
        .map(|(name, _)| name)
}

enum Prefix {
    None,
    Target,
    Custom(String),
}

fn scope(w: &Walker, args: Node) -> Option<Generated> {
    let first = *positional(args).first()?;
    Some(Generated {
        names: vec![literal_name(w, first)?],
        separator: '.',
        forwards_to: None,
        sigs: Vec::new(),
    })
}

/// The arguments that are not `key: value` pairs, block arguments or splats'
/// expansions; a splat itself is kept and later read as no name.
fn positional(args: Node) -> Vec<Node> {
    each_child(args)
        .into_iter()
        .filter(|a| a.is_named() && !matches!(a.kind(), "pair" | "block_argument" | "comment"))
        .collect()
}

/// The text of a literal method name: `:name`, `:"name"`, `"name"` or
/// `'name'`, without interpolation. `None` for anything else (a variable, a
/// splat, `:"a#{b}"`).
pub(super) fn literal_name(w: &Walker, node: Node) -> Option<String> {
    let name = match node.kind() {
        "simple_symbol" => w.text(node).get(1..)?.to_string(),
        "string" | "delimited_symbol" => {
            let mut text = String::new();
            for part in each_child(node) {
                match part.kind() {
                    "string_content" => text.push_str(&w.text(part)),
                    "interpolation" | "escape_sequence" => return None,
                    _ => {}
                }
            }
            text
        }
        _ => return None,
    };
    (!name.is_empty()).then_some(name)
}

/// A method name as the `alias` keyword spells it: an identifier, a constant,
/// an operator, a setter or a symbol; `None` for a missing name or global variable.
fn method_name(w: &Walker, node: Node) -> Option<String> {
    // Error recovery inserts zero-width names in an unfinished alias.
    // Such a declaration cannot generate a method or a forwarding reference.
    if node.is_missing() {
        return None;
    }
    match node.kind() {
        "simple_symbol" | "string" | "delimited_symbol" => literal_name(w, node),
        "global_variable" => None,
        _ => Some(w.text(node)),
    }
}

/// True iff `name` reads as a method of the owner: a plain identifier, maybe
/// ending in `?` or `!` (not `@ivar`, `@@cvar`, `$global` or `Constant`).
fn is_method_name(name: &str) -> bool {
    let body = name.trim_end_matches(['?', '!']);
    body.chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && body.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Push the generated methods, each with its own reference to the method it
/// forwards to. True iff there was at least one.
fn push(w: &mut Walker, node: Node, generated: Generated, complete: bool) -> bool {
    let owner = w.stack.join("::");
    let any = !generated.names.is_empty();
    let mut sigs = generated.sigs.into_iter();
    for name in generated.names {
        let qualified = format!("{owner}{}{name}", generated.separator);
        let index = w.symbols.len();
        w.generated.push(index);
        w.push_symbol(name, qualified, SymbolKind::Method, node);
        if let (Some(sig), Some(symbol)) = (sigs.next(), w.symbols.last_mut()) {
            symbol.sig = sig;
            symbol.sig_is_definition = complete;
        }
        if let Some((arg_of, target)) = &generated.forwards_to {
            w.push_reference(target.clone(), node, Some((*arg_of).to_string()));
            if let Some(reference) = w.references.last_mut() {
                reference.enclosing_index = Some(index);
            }
        }
    }
    any
}

/// Drop the definitions a later one of the same method overrides, wherever
/// a generated method is involved: Ruby keeps the last definition in source
/// order, whether it is a `def` or a declaration (`def name` then
/// `attr_reader :name` leaves the reader; the reverse leaves the `def`).
/// The store keys a symbol by its file, qualified name and kind, so two such
/// rows would replace each other there and leave the references of the first
/// pointing at nothing. The calls of an overridden `def` body then belong to
/// its owner. Methods no declaration generated keep the store's behaviour.
/// <https://docs.ruby-lang.org/en/master/Module.html#method-i-attr_reader>
pub(super) fn drop_overridden(w: &mut Walker) {
    if w.generated.is_empty() {
        return;
    }
    let generated: rustc_hash::FxHashSet<usize> = w.generated.iter().copied().collect();
    // One pass over the symbols (walk order is source order): per
    // qualified name and kind, whether a generated method is among them, and
    // the last definition.
    let mut owners: rustc_hash::FxHashMap<(&str, &str), (bool, usize)> =
        rustc_hash::FxHashMap::default();
    for (i, symbol) in w.symbols.iter().enumerate() {
        let entry = owners
            .entry((symbol.qualified.as_str(), symbol.kind.as_str()))
            .or_insert((false, i));
        entry.0 |= generated.contains(&i);
        entry.1 = i;
    }
    let drop: Vec<bool> = w
        .symbols
        .iter()
        .enumerate()
        .map(|(i, symbol)| {
            owners
                .get(&(symbol.qualified.as_str(), symbol.kind.as_str()))
                .is_some_and(|&(involves_generated, last)| involves_generated && last != i)
        })
        .collect();
    // An overridden declaration forwards nothing: its references go with it.
    // The others are reindexed onto the symbols that remain.
    let mut new_index = Vec::with_capacity(drop.len());
    let mut next = 0;
    for dropped in &drop {
        new_index.push((!dropped).then_some(next));
        next += usize::from(!dropped);
    }
    w.references
        .retain(|reference| reference.enclosing_index.is_none_or(|i| !drop[i]));
    for reference in &mut w.references {
        reference.enclosing_index = reference.enclosing_index.and_then(|i| new_index[i]);
    }
    for call in &mut w.calls {
        call.enclosing_index = call.enclosing_index.and_then(|i| new_index[i]);
    }
    w.ruby_blocks = w.ruby_blocks.iter().filter_map(|&i| new_index[i]).collect();
    let mut index = 0;
    w.symbols.retain(|_| {
        let keep = !drop[index];
        index += 1;
        keep
    });
    w.generated.clear();
}
