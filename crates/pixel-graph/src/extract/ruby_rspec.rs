// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! RSpec's `described_class`: the class or module the innermost enclosing
//! example group names as its first description argument
//! (`RSpec.describe Billing::Invoice do`). A group whose first argument is a
//! string, or that has none, inherits its parent's; any other first
//! argument (a symbol left after the metadata, an expression) is not a
//! constant the graph can name. Trailing symbols and a trailing hash are
//! metadata, not description arguments (`describe Invoice, :slow, type:
//! :model`). A group that redefines the name (`let(:described_class) {
//! Other }`, `def described_class`) hides it from every example inside.
//! <https://rspec.info/features/3-13/rspec-core/metadata/described-class/>
//! <https://github.com/rspec/rspec-core/blob/v3.13.0/lib/rspec/core/metadata.rb>

use tree_sitter::Node;

use super::ruby_generated::literal_name;
use super::ruby_mixins::constant_text;
use super::{Walker, each_child, field_text};

/// The methods that open an example group: RSpec's own, focused (`f`) and
/// skipped (`x`) variants, and Capybara's `feature` alias.
const GROUP_METHODS: &[&str] = &[
    "describe",
    "context",
    "example_group",
    "fdescribe",
    "fcontext",
    "xdescribe",
    "xcontext",
    "feature",
    "ffeature",
    "xfeature",
];

pub(super) fn is_group_method(name: &str) -> bool {
    GROUP_METHODS.contains(&name)
}

/// The methods that declare shared examples: their body runs in whichever
/// group includes them, so `described_class` there is that group's.
const SHARED_METHODS: &[&str] = &["shared_examples", "shared_examples_for", "shared_context"];

/// The constant path, as written, that `described_class` names at `node`,
/// or `None` when no enclosing group names one, when it sits in shared
/// examples, when a block on the way redefines it, or when a `class`,
/// `module` or `class << self` opened between the group and `node`: the
/// constant would then resolve in another lexical scope than the one the
/// group's argument was evaluated in.
pub(super) fn described_class(w: &Walker, node: Node) -> Option<String> {
    let mut candidate = None;
    let mut current = node.parent();
    while let Some(n) = current {
        match n.kind() {
            "class" | "module" | "singleton_class" => break,
            "block" | "do_block" => {
                if redefines(w, n) {
                    return None;
                }
                if let Some(call) = n.parent().filter(|p| {
                    p.kind() == "call" && p.child_by_field_name("block").is_some_and(|b| b == n)
                }) && on_rspec(w, call)
                {
                    let method = field_text(w, call, "method").unwrap_or_default();
                    if SHARED_METHODS.contains(&method.as_str()) {
                        return None;
                    }
                    if candidate.is_none() && is_group_method(&method) {
                        match first_description(call) {
                            None => {}
                            Some(arg) if matches!(arg.kind(), "string" | "chained_string") => {}
                            // Outer groups can still supply an inherited helper override.
                            Some(arg) => candidate = Some(constant_text(w, arg)?),
                        }
                    }
                }
            }
            _ => {}
        }
        current = n.parent();
    }
    candidate
}

/// True iff a statement of `block`'s body redefines `described_class`: a
/// `let`, `let!`, `subject` or `subject!` of that name, or a `def`.
fn redefines(w: &Walker, block: Node) -> bool {
    each_child(block)
        .into_iter()
        .filter(|n| matches!(n.kind(), "body_statement" | "block_body"))
        .flat_map(each_child)
        .any(|statement| match statement.kind() {
            "method" => field_text(w, statement, "name").as_deref() == Some("described_class"),
            "call" => {
                statement.child_by_field_name("receiver").is_none()
                    && field_text(w, statement, "method").is_some_and(|m| {
                        matches!(m.as_str(), "let" | "let!" | "subject" | "subject!")
                    })
                    && statement
                        .child_by_field_name("arguments")
                        .and_then(|args| {
                            each_child(args)
                                .into_iter()
                                .find(|n| n.is_named() && n.kind() != "comment")
                        })
                        .and_then(|arg| literal_name(w, arg))
                        .as_deref()
                        == Some("described_class")
            }
            _ => false,
        })
}

/// A call written without receiver, or on `RSpec` / `::RSpec`.
fn on_rspec(w: &Walker, call: Node) -> bool {
    field_text(w, call, "receiver").is_none_or(|r| matches!(r.as_str(), "RSpec" | "::RSpec"))
}

/// The first description argument of a group call: its arguments without
/// the trailing hash (keyword pairs or a literal) and the symbols before it.
fn first_description(call: Node) -> Option<Node> {
    let args = call.child_by_field_name("arguments")?;
    let mut named: Vec<Node> = each_child(args)
        .into_iter()
        .filter(|n| n.is_named() && n.kind() != "comment")
        .collect();
    if named.last().is_some_and(|n| n.kind() == "hash") {
        named.pop();
    } else {
        while named.last().is_some_and(|n| n.kind() == "pair") {
            named.pop();
        }
    }
    while named
        .last()
        .is_some_and(|n| matches!(n.kind(), "simple_symbol" | "delimited_symbol"))
    {
        named.pop();
    }
    named.first().copied()
}

#[cfg(test)]
mod tests {
    use crate::extract::extract_file;

    /// `(site line, callee, receiver)` of every call to `callee`.
    fn receivers(source: &str, callee: &str) -> Vec<(u32, Option<String>)> {
        extract_file("spec/a_spec.rb", source.as_bytes())
            .unwrap()
            .calls
            .into_iter()
            .filter(|c| c.callee_name == callee)
            .map(|c| (c.site_line, c.receiver))
            .collect()
    }

    fn want(rows: &[(u32, &str)]) -> Vec<(u32, Option<String>)> {
        rows.iter()
            .map(|&(line, receiver)| (line, Some(receiver.to_string())))
            .collect()
    }

    #[test]
    fn described_class_should_record_the_innermost_group_constant_as_the_receiver() {
        let source = [
            "RSpec.describe Billing::Invoice, :slow, type: :model do",
            "  it { described_class.total }",
            "  describe '#lines' do",
            "    subject { described_class.new(1).total }",
            "    context 'nested', focus: true do",
            "      it { described_class.total }",
            "    end",
            "  end",
            "  describe Billing::Line do",
            "    it { described_class.total }",
            "  end",
            "  def build",
            "    described_class.set(wait: 1).total",
            "  end",
            "end",
            "::RSpec.context Ledger do",
            "  it { described_class.total }",
            "end",
            "describe :focus do",
            "  it { described_class.total }",
            "end",
        ]
        .join("\n");
        assert_eq!(
            receivers(&source, "total"),
            want(&[
                (2, "Billing::Invoice"),
                (4, "Billing::Invoice.new"),
                (6, "Billing::Invoice"),
                (10, "Billing::Line"),
                (13, "Billing::Invoice.set"),
                (17, "Ledger"),
                (20, "described_class"),
            ])
        );
    }

    #[test]
    fn inherited_and_string_named_helpers_should_prevent_false_class_edges() {
        let source = [
            "module Billing",
            "  RSpec.describe Invoice do",
            "    let(:described_class) { Fake }",
            "    describe Ledger do",
            "      it { described_class.total }",
            "    end",
            "  end",
            "  RSpec.describe Invoice do",
            "    subject('described_class') { Fake }",
            "    it { described_class.total }",
            "  end",
            "  RSpec.describe Invoice do",
            "    let(\"described_class\") { Fake }",
            "    it { described_class.total }",
            "  end",
            "  RSpec.describe Ledger do",
            "    it { described_class.total }",
            "  end",
            "end",
        ]
        .join("\n");
        assert_eq!(
            receivers(&source, "total"),
            want(&[
                (5, "described_class"),
                (10, "described_class"),
                (14, "described_class"),
                (17, "Ledger"),
            ])
        );
    }

    #[test]
    fn described_class_should_stay_as_written_where_no_group_names_a_constant() {
        let source = [
            "RSpec.describe 'billing' do",
            "  it { described_class.total }",
            "end",
            "RSpec.describe build_class do",
            "  it { described_class.total }",
            "end",
            "RSpec.describe Invoice do",
            "  shared_examples 'totals' do",
            "    it { described_class.total }",
            "  end",
            "  class Helper",
            "    def run; described_class.total; end",
            "  end",
            "  helper.describe Other do",
            "    it { described_class.total }",
            "  end",
            "  it do",
            "    described_class = Other",
            "    described_class.total",
            "  end",
            "  context 'overridden' do",
            "    let(:described_class) { Other }",
            "    it { described_class.total }",
            "  end",
            "  describe Other do",
            "    def described_class; Third; end",
            "    it { described_class.total }",
            "  end",
            "end",
            "described_class.total",
        ]
        .join("\n");
        assert_eq!(
            receivers(&source, "total"),
            want(&[
                (2, "described_class"),
                (5, "described_class"),
                (9, "described_class"),
                (12, "described_class"),
                (15, "Invoice"),
                (19, "described_class"),
                (23, "described_class"),
                (27, "described_class"),
                (30, "described_class"),
            ])
        );
    }
}
