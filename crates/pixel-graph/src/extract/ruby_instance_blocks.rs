// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Ruby blocks a class-body DSL runs on an instance of the class.
//!
//! In a class body `self` is the class, but a few DSLs keep their block to
//! run it later on an instance: ActiveSupport's `test "name" do`, which
//! defines the instance method `test_name`, and its `setup` and `teardown`
//! callbacks; RSpec's examples (`it`, `specify`, `example`), hooks (`before`,
//! `after`, `around`) and memoized helpers (`let`, `let!`, `subject`,
//! `subject!`), which run on an example, an instance of the example group.
//! A call without receiver in such a block therefore reaches the class's
//! instance methods, as one in a `def` does.
//!
//! The walker gives each such block an instance-method symbol of the class
//! (`AlertTest#test_shows_the_alert`) and makes it the enclosing symbol of
//! the calls and references written in the block, so every resolver path,
//! which rebuilds `self` from the stored enclosing symbol, decides them as
//! calls from an instance method. The DSL call itself and its arguments are
//! evaluated in the class body and keep the class as their enclosing symbol,
//! even on the block's line (`let(:user) { build_user }`). Every other block
//! (`included do`, `class_methods do`, `scope :x, -> { … }`) keeps `self` the
//! class.
//! <https://api.rubyonrails.org/classes/ActiveSupport/Testing/Declarative.html>
//! <https://api.rubyonrails.org/classes/ActiveSupport/Testing/SetupAndTeardown/ClassMethods.html>
//! <https://rspec.info/documentation/3.13/rspec-core/RSpec/Core/ExampleGroup.html>
//! <https://rspec.info/documentation/3.13/rspec-core/RSpec/Core/MemoizedHelpers/ClassMethods.html>

use tree_sitter::Node;

use crate::store::SymbolKind;

use super::{
    RubyDefs, RubyLocals, RubyScope, Walker, each_child, field_text, ruby_first_string_argument,
    ruby_identifier_role, ruby_scope_of, too_deep, walk_ruby,
};

/// An example group is an anonymous class, distinct even from another
/// describe of the same subject. A nested receiverless group subclasses
/// its enclosing group. Only the block runs there: the receiver and
/// arguments are walked before the group is opened.
pub(super) fn open_group(w: &mut Walker, locals: &mut RubyLocals, block: Node) -> bool {
    let Some(call) = block.parent().filter(|n| n.kind() == "call") else {
        return false;
    };
    if call.child_by_field_name("block") != Some(block)
        || !field_text(w, call, "method")
            .is_some_and(|name| super::ruby_rspec::is_group_method(&name))
    {
        return false;
    }
    let receiver = field_text(w, call, "receiver");
    let nested = receiver.is_none() && in_group_body(w);
    match receiver.as_deref() {
        Some("RSpec" | "::RSpec") => {}
        None if nested
            || (w.stack.is_empty()
                && locals
                    .frames
                    .iter()
                    .skip(1)
                    .all(|frame| frame.scope == RubyScope::Block)
                && (w.path.ends_with("_spec.rb") || w.path.split('/').any(|p| p == "spec"))) => {}
        _ => return false,
    }
    let location = call.start_position();
    let line = location.row + 1;
    let column = location.column + 1;
    let parent = nested.then(|| w.stack.join("::"));
    let name = if nested {
        format!("RSpec[{line}:{column}]")
    } else {
        let path = w
            .path
            .replace('%', "%25")
            .replace('.', "%2E")
            .replace('#', "%23")
            .replace(':', "%3A")
            .replace(']', "%5D");
        format!("RSpec[{path}:{line}:{column}]")
    };
    let qualified = w.qualify(&name, "::");
    if let Some(parent) = parent {
        w.mixins.push(super::RawMixin {
            owner: qualified.clone(),
            kind: "superclass".into(),
            target: Some(format!("::{parent}")),
            site_line: super::line_start(call),
        });
    }
    let index = w.symbols.len();
    w.push_symbol(name.clone(), qualified, SymbolKind::Class, block);
    w.ruby_blocks.push(index);
    w.ruby_block_owner = Some(index);
    w.stack.push(name);
    // RSpec evaluates the block on the new class. Locals stay captured,
    // while method declarations use the group's own mode and visibility.
    let frame = locals.frames.last_mut().expect("group block frame is open");
    frame.instance_self = false;
    frame.defs = RubyDefs::Instance;
    frame.visibility = super::ruby_generated::Visibility::Public;
    true
}

/// Synthetic class segment used for an anonymous RSpec group.
pub(crate) fn is_group(qualified: &str) -> bool {
    qualified
        .rsplit("::")
        .next()
        .is_some_and(|name| name.starts_with("RSpec["))
}

/// A Ruby scope gate clears the block owner, including inside singleton methods.
fn in_group_body(w: &Walker) -> bool {
    w.ruby_block_owner.is_some_and(|id| {
        let symbol = &w.symbols[id];
        symbol.kind == SymbolKind::Class && is_group(&symbol.qualified)
    })
}

const ACTIVE_SUPPORT_DSL: &[&str] = &["test", "setup", "teardown"];
const RSPEC_DSL: &[&str] = &[
    "it", "specify", "example", "before", "after", "around", "let", "let!", "subject", "subject!",
];

/// Recognize a literal framework context within the current lexical scope.
fn framework_call(w: &Walker, call: Node, method: &str) -> bool {
    let active_support = ACTIVE_SUPPORT_DSL.contains(&method);
    if !active_support && !RSPEC_DSL.contains(&method) {
        return false;
    }
    if !active_support {
        return in_group_body(w);
    }
    let mut ancestor = call.parent();
    while let Some(node) = ancestor {
        if ruby_scope_of(node.kind()) == Some(RubyScope::Gate) {
            return node.kind() == "class"
                && node
                    .child_by_field_name("superclass")
                    .and_then(|superclass| superclass.named_child(0))
                    .is_some_and(|base| {
                        matches!(
                            w.text(base).trim_start_matches("::"),
                            "ActiveSupport::TestCase"
                                | "ActionController::TestCase"
                                | "ActionDispatch::IntegrationTest"
                                | "ActionDispatch::SystemTestCase"
                                | "ActionMailer::TestCase"
                                | "ActiveJob::TestCase"
                                | "ActionCable::Channel::TestCase"
                                | "ActionMailbox::TestCase"
                        )
                    });
        }
        ancestor = node.parent();
    }
    false
}

/// Give a receiverless framework block its own instance-method symbol.
pub(super) fn open(w: &mut Walker, locals: &RubyLocals, call: Node) -> Option<usize> {
    if w.stack.is_empty()
        || locals.instance_self()
        || locals.current_defs() != RubyDefs::Instance
        || call.child_by_field_name("receiver").is_some()
        || call.child_by_field_name("block").is_none()
    {
        return None;
    }
    let method = field_text(w, call, "method")?;
    if !framework_call(w, call, &method) {
        return None;
    }
    let owner = w.stack.join("::");
    let singleton = format!("{owner}.{method}");
    if w.symbols.iter().any(|symbol| symbol.qualified == singleton) {
        return None;
    }
    let index = w.symbols.len();
    if !super::ruby_generated::memoized_helper(w, call, &method) {
        let name = block_name(w, call, &method);
        let qualified = format!("{owner}#{name}");
        w.push_symbol(name, qualified, SymbolKind::Method, call);
    }
    w.ruby_blocks.push(index);
    Some(index)
}

/// Traverse the block with instance ownership and its DSL arguments with
/// the surrounding ownership.
pub(super) fn walk(
    w: &mut Walker,
    locals: &mut RubyLocals,
    call: Node,
    block: usize,
    depth: usize,
) {
    if too_deep(depth + 1) {
        return;
    }
    let body = call.child_by_field_name("block");
    for (index, child) in each_child(call).into_iter().enumerate() {
        let field = u32::try_from(index)
            .ok()
            .and_then(|index| call.field_name_for_child(index));
        let role = ruby_identifier_role(call.kind(), field);
        let outer = w.ruby_block_owner;
        if Some(child) == body {
            locals.enter_instance_block();
            w.ruby_block_owner = Some(block);
        }
        walk_ruby(w, locals, child, role, depth + 1);
        w.ruby_block_owner = outer;
    }
}

/// The method name ActiveSupport gives a `test` block, `test_` followed by
/// its name with each run of whitespace made `_` (`test_shows_the_alert`);
/// for any other block, the DSL word and its literal first argument
/// (`it "totals the lines"`, `let :user`), or `block` without one
/// (`setup block`), a name no call can spell. `#` and `.` separate a Ruby
/// method from its owner in a qualified name, so both become `_`.
fn block_name(w: &Walker, call: Node, method: &str) -> String {
    let text = ruby_first_string_argument(w, call);
    let symbol = || {
        call.child_by_field_name("arguments")
            .and_then(|args| each_child(args).into_iter().find(Node::is_named))
            .filter(|arg| arg.kind() == "simple_symbol")
            .map(|arg| w.text(arg))
    };
    let name = match (method, text) {
        ("test", Some(text)) => format!("test_{}", collapse_whitespace(&text, "_")),
        (_, Some(text)) => format!("{method} \"{}\"", collapse_whitespace(&text, " ")),
        (_, None) => match symbol() {
            Some(symbol) => format!("{method} {symbol}"),
            None => format!("{method} block"),
        },
    };
    name.replace(['#', '.'], "_")
}

/// `text` with each run of whitespace replaced by `with`, as Ruby's
/// `gsub(/\s+/, with)` does.
fn collapse_whitespace(text: &str, with: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            if !in_space {
                out.push_str(with);
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}
