// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! The ancestors a Ruby class or module declares literally: its superclass
//! (`class C < B`), and the modules it `include`s, `prepend`s and `extend`s,
//! each stored as written with its line so the resolver can look the
//! constant up in the lexical scope of the declaration.
//!
//! `ActiveSupport::Concern` adds two forms the resolver models: an
//! `included do ... end` block, whose `include`/`extend`/`prepend` run on
//! the class that includes the concern (stored with the `included:` kind
//! prefix), and `class_methods do ... end`, whose `def`s become methods of
//! the concern's `ClassMethods` module, which the includer extends.
//! A non-constant argument (`include mod`, `include Module.new`) is stored
//! without a target: the resolver cannot name it and abstains past it.
//! <https://docs.ruby-lang.org/en/master/Module.html#method-i-include>
//! <https://api.rubyonrails.org/classes/ActiveSupport/Concern.html>

use tree_sitter::Node;

use super::{Walker, each_child, field_text, line_start};

/// One declared ancestor of a Ruby class or module.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RawMixin {
    /// The qualified name of the declaring class or module (`Admin::Order`).
    pub owner: String,
    /// `superclass`, `include`, `prepend` or `extend`, prefixed with
    /// `included:` when declared in a concern's `included` block.
    pub kind: String,
    /// The constant path as written (`Trackable`, `::Billing::Base`), or
    /// `None` when the argument is not a literal constant.
    pub target: Option<String>,
    pub site_line: u32,
}

/// The kinds of ancestor a call can declare.
const MIXIN_METHODS: &[&str] = &["include", "prepend", "extend"];

/// Record the superclass of a `class` node, whose owner is already on the
/// walker's stack. `class C < Struct.new(:a)` is stored without a target.
pub(super) fn walk_superclass(w: &mut Walker, class: Node) {
    let Some(superclass) = class.child_by_field_name("superclass") else {
        return;
    };
    let Some(expr) = each_child(superclass).into_iter().find(Node::is_named) else {
        return;
    };
    let target = constant_text(w, expr);
    w.mixins.push(RawMixin {
        owner: w.stack.join("::"),
        kind: "superclass".to_string(),
        target,
        site_line: line_start(class),
    });
}

/// Rails 8.1 runs :action_controller for both Base and API. Other
/// framework hooks can yield configuration objects, so only model known
/// class receivers. See actionpack/lib/action_controller/{base,api}.rb and
/// <https://api.rubyonrails.org/classes/ActiveSupport/LazyLoadHooks.html>.
const LOAD_HOOKS: &[(&str, &[&str])] = &[
    (
        ":action_controller",
        &["ActionController::Base", "ActionController::API"],
    ),
    (":action_controller_base", &["ActionController::Base"]),
    (":action_controller_api", &["ActionController::API"]),
    (":active_record", &["ActiveRecord::Base"]),
    (":active_job", &["ActiveJob::Base"]),
    (":action_mailer", &["ActionMailer::Base"]),
    (":action_view", &["ActionView::Base"]),
    (":action_cable_channel", &["ActionCable::Channel::Base"]),
    (
        ":action_cable_connection",
        &["ActionCable::Connection::Base"],
    ),
];

pub(crate) fn is_load_hook_base(owner: &str) -> bool {
    LOAD_HOOKS.iter().any(|(_, bases)| bases.contains(&owner))
}

/// Only the default hook executes in the base's class context. Options
/// such as yield: true and run_once: true can change the receiver set.
fn load_hook_bases(w: &Walker, call: Node) -> Option<&'static [&'static str]> {
    let args = call.child_by_field_name("arguments")?;
    let children = each_child(args);
    let mut args = children
        .iter()
        .filter(|n| n.is_named() && n.kind() != "comment");
    let arg = *args.next()?;
    if arg.kind() != "simple_symbol" || args.next().is_some() {
        return None;
    }
    let tag = w.text(arg);
    LOAD_HOOKS
        .iter()
        .find_map(|&(key, bases)| (key == tag).then_some(bases))
}

/// Record the modules a receiver-less (or `self.`) `include`, `prepend` or
/// `extend` call declares in a class or module body.
pub(super) fn walk_mixin_call(w: &mut Walker, call: Node, method: &str) {
    if !MIXIN_METHODS.contains(&method) {
        return;
    }
    if field_text(w, call, "receiver").is_some_and(|r| r != "self") {
        return;
    }
    let Some((owners, deferred)) = owner_body(w, call) else {
        return;
    };
    let Some(args) = call.child_by_field_name("arguments") else {
        return;
    };
    let kind = if deferred {
        format!("included:{method}")
    } else {
        method.to_string()
    };
    for arg in each_child(args).into_iter().filter(Node::is_named) {
        if arg.kind() == "comment" {
            continue;
        }
        for owner in &owners {
            w.mixins.push(RawMixin {
                owner: owner.clone(),
                kind: kind.clone(),
                target: constant_text(w, arg),
                site_line: line_start(call),
            });
        }
    }
}

/// True iff `call` is a `class_methods do ... end` (or `{ }`) written in a
/// module body: its block defines the concern's `ClassMethods` module.
pub(super) fn is_class_methods_block(w: &Walker, call: Node) -> bool {
    call.child_by_field_name("receiver").is_none()
        && call.child_by_field_name("block").is_some()
        && field_text(w, call, "method").as_deref() == Some("class_methods")
        && nearest_owner(call).is_some_and(|n| n.kind() == "module")
}

/// Owners and whether the declaration runs on a concern's includer.
/// A Rails hook changes self but leaves the argument's lexical scope intact.
fn owner_body(w: &Walker, node: Node) -> Option<(Vec<String>, bool)> {
    let mut deferred = false;
    let mut current = node.parent();
    while let Some(n) = current {
        match n.kind() {
            "class" | "module" => {
                return (!w.stack.is_empty()).then(|| (vec![w.stack.join("::")], deferred));
            }
            "method" | "singleton_method" | "singleton_class" => return None,
            "block" | "do_block" => {
                if let Some(call) = n.parent().filter(|p| p.kind() == "call") {
                    let receiver = field_text(w, call, "receiver");
                    let method = field_text(w, call, "method");
                    match (receiver.as_deref(), method.as_deref()) {
                        (Some("ActiveSupport" | "::ActiveSupport"), Some("on_load")) => {
                            let bases = load_hook_bases(w, call)?;
                            return Some((bases.iter().map(|s| (*s).to_string()).collect(), false));
                        }
                        (None, Some("included")) => deferred = true,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        current = n.parent();
    }
    None
}

fn nearest_owner(node: Node) -> Option<Node> {
    std::iter::successors(node.parent(), Node::parent).find(|n| {
        matches!(
            n.kind(),
            "class" | "module" | "method" | "singleton_method" | "singleton_class"
        )
    })
}

/// The text of a literal constant path (`A`, `A::B`, `::A::B`), or `None`
/// for any other expression.
pub(super) fn constant_text(w: &Walker, node: Node) -> Option<String> {
    match node.kind() {
        "constant" => Some(w.text(node)),
        "scope_resolution" => {
            let scope_ok = node
                .child_by_field_name("scope")
                .is_none_or(|scope| constant_text(w, scope).is_some());
            let name_ok = node
                .child_by_field_name("name")
                .is_some_and(|name| name.kind() == "constant");
            (scope_ok && name_ok).then(|| w.text(node))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::RawMixin;
    use crate::extract::extract_file;

    fn mixins(source: &str) -> Vec<(String, String, Option<String>, u32)> {
        extract_file("app/models/a.rb", source.as_bytes())
            .unwrap()
            .mixins
            .into_iter()
            .map(
                |RawMixin {
                     owner,
                     kind,
                     target,
                     site_line,
                 }| (owner, kind, target, site_line),
            )
            .collect()
    }

    fn row(
        owner: &str,
        kind: &str,
        target: Option<&str>,
        line: u32,
    ) -> (String, String, Option<String>, u32) {
        (owner.into(), kind.into(), target.map(Into::into), line)
    }

    #[test]
    fn rails_load_hooks_should_require_a_known_class_context() {
        let source = "module Config
  ActiveSupport.on_load(:active_job) { include Jobs }
  ActiveSupport.on_load(:action_mailer) { self.prepend Mail }
  ActiveSupport.on_load(:active_job, yield: true) { include Yielded }
  ActiveSupport.on_load(tag) { include Dynamic }
  ActiveSupport.on_load(:unknown) { include Unknown }
end
Other.on_load(:active_record) { extend Wrong }
ActiveSupport.on_load(:active_record) { other.extend Wrong }
";
        assert_eq!(
            mixins(source),
            [
                row("ActiveJob::Base", "include", Some("Jobs"), 2),
                row("ActionMailer::Base", "prepend", Some("Mail"), 3),
            ]
        );
    }

    #[test]
    fn ruby_mixins_should_record_each_literal_ancestor_with_its_owner_and_line() {
        let source = "\
module Admin
  class Order < ::Base
    include Trackable, Admin::Auditable
    prepend Loud
    extend Sortable
    self.include Kernelish
    include(plugin)
    include Module.new
    other.include Ignored
    def run
      include NotAnAncestor
    end
  end
  class Point < Struct.new(:x)
  end
  module Tracked
    extend ActiveSupport::Concern
    included do
      include Audited
      extend Finders
    end
    class_methods do
      def since; end
    end
  end
end
include TopLevel
";
        assert_eq!(
            mixins(source),
            [
                row("Admin::Order", "superclass", Some("::Base"), 2),
                row("Admin::Order", "include", Some("Trackable"), 3),
                row("Admin::Order", "include", Some("Admin::Auditable"), 3),
                row("Admin::Order", "prepend", Some("Loud"), 4),
                row("Admin::Order", "extend", Some("Sortable"), 5),
                row("Admin::Order", "include", Some("Kernelish"), 6),
                row("Admin::Order", "include", None, 7),
                row("Admin::Order", "include", None, 8),
                row("Admin::Point", "superclass", None, 14),
                row(
                    "Admin::Tracked",
                    "extend",
                    Some("ActiveSupport::Concern"),
                    17
                ),
                row("Admin::Tracked", "included:include", Some("Audited"), 19),
                row("Admin::Tracked", "included:extend", Some("Finders"), 20),
            ]
        );
        let fx = extract_file("app/models/a.rb", source.as_bytes()).unwrap();
        let qualified: Vec<&str> = fx.symbols.iter().map(|s| s.qualified.as_str()).collect();
        assert!(
            qualified.contains(&"Admin::Tracked::ClassMethods")
                && qualified.contains(&"Admin::Tracked::ClassMethods#since"),
            "`class_methods do` defines the concern's ClassMethods module: {qualified:?}"
        );
        assert!(!qualified.contains(&"Admin::Tracked#since"));
    }
}
