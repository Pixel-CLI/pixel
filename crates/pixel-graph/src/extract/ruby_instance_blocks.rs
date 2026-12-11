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
    RubyDefs, RubyLocals, Walker, each_child, field_text, ruby_first_string_argument,
    ruby_identifier_role, smallest_containing, walk_ruby,
};

/// The receiverless calls whose block runs on an instance of the class whose
/// body declares them.
const INSTANCE_BLOCK_METHODS: &[&str] = &[
    "test", "setup", "teardown", "it", "specify", "example", "before", "after", "around", "let",
    "let!", "subject", "subject!",
];

/// A block [`open`] gave a symbol: where its symbol and the calls and
/// references of its DSL call start in the walker.
pub(super) struct InstanceBlock {
    symbol: usize,
    calls: usize,
    references: usize,
}

/// Push the symbol of the block `call` passes when `call` is one of
/// [`INSTANCE_BLOCK_METHODS`], without receiver, written where `self` is a
/// class or module whose `def`s are instance methods (its body, or a block
/// there such as RSpec's `describe`). `None`, and nothing pushed, otherwise:
/// in a `def` or in another instance block, `test` is not the DSL.
///
/// Call before the walker records the DSL call, so that [`walk`] can tell
/// it from the calls of the block.
pub(super) fn open(w: &mut Walker, locals: &RubyLocals, call: Node) -> Option<InstanceBlock> {
    if w.stack.is_empty()
        || locals.instance_self()
        || locals.current_defs() != RubyDefs::Instance
        || call.child_by_field_name("receiver").is_some()
        || call.child_by_field_name("block").is_none()
    {
        return None;
    }
    let method = field_text(w, call, "method")?;
    if !INSTANCE_BLOCK_METHODS.contains(&method.as_str()) {
        return None;
    }
    let block = InstanceBlock {
        symbol: w.symbols.len(),
        calls: w.calls.len(),
        references: w.references.len(),
    };
    let name = block_name(w, call, &method);
    let qualified = format!("{}#{name}", w.stack.join("::"));
    w.push_symbol(name, qualified, SymbolKind::Method, call);
    Some(block)
}

/// Walk the children of the DSL `call` that [`open`] accepted, its block as
/// an instance frame, then place what they recorded: the calls and
/// references of the block (outside a `def` nested in it) on the block's
/// symbol, the others on the symbol around the DSL call.
pub(super) fn walk(
    w: &mut Walker,
    locals: &mut RubyLocals,
    call: Node,
    block: &InstanceBlock,
    depth: usize,
) {
    let body = call.child_by_field_name("block");
    let mut calls = 0..0;
    let mut references = 0..0;
    for (index, child) in each_child(call).into_iter().enumerate() {
        let field = u32::try_from(index)
            .ok()
            .and_then(|index| call.field_name_for_child(index));
        let role = ruby_identifier_role(call.kind(), field);
        if Some(child) == body {
            let (call_start, reference_start) = (w.calls.len(), w.references.len());
            locals.enter_instance_block();
            walk_ruby(w, locals, child, role, depth + 1);
            calls = call_start..w.calls.len();
            references = reference_start..w.references.len();
        } else {
            walk_ruby(w, locals, child, role, depth + 1);
        }
    }
    let outer = |w: &Walker, line: u32| smallest_containing(&w.symbols[..block.symbol], line);
    let inner = |w: &Walker, line: u32| {
        let nested = w.symbols[block.symbol + 1..]
            .iter()
            .any(|s| s.start_line <= line && line <= s.end_line);
        (!nested).then_some(block.symbol)
    };
    for index in block.calls..w.calls.len() {
        if w.calls[index].enclosing_index.is_none() {
            let line = w.calls[index].site_line;
            w.calls[index].enclosing_index = if calls.contains(&index) {
                inner(w, line)
            } else {
                outer(w, line)
            };
        }
    }
    for index in block.references..w.references.len() {
        if w.references[index].enclosing_index.is_none() {
            let line = w.references[index].site_line;
            w.references[index].enclosing_index = if references.contains(&index) {
                inner(w, line)
            } else {
                outer(w, line)
            };
        }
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
