// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Ruby calls on `self` follow the caller's declared ancestors in Ruby's
//! lookup order: prepended modules, the owner, included modules and concerns,
//! the superclass; class methods through `extend` and a concern's
//! `class_methods`. Every chain the graph cannot prove abstains.

use std::fs;
use std::path::Path;

use pixel_graph::build::{build_graph, update_file};
use pixel_graph::impact::{Direction, impact};
use pixel_graph::{EdgeKind, GraphStore, Tier};

const TREE: &[(&str, &str)] = &[
    (
        "app/models/concerns/admin/trackable.rb",
        "module Admin
  module Trackable
    extend ActiveSupport::Concern

    included do
      include Admin::Auditable
      before_save :stamp
    end

    class_methods do
      def tracked_since
      end
    end

    def track
    end

    def stamp
    end
  end
end
",
    ),
    (
        "app/models/concerns/admin/auditable.rb",
        "module Admin
  module Auditable
    def audit
    end
  end
end
",
    ),
    (
        "app/models/concerns/billing/trackable.rb",
        "module Billing
  module Trackable
    def track
    end

    def audit
    end

    def tracked_since
    end
  end
end
",
    ),
    (
        "app/models/concerns/loud.rb",
        "module Loud
  def save
  end
end
",
    ),
    (
        "app/models/concerns/sortable.rb",
        "module Sortable
  def sort_key
  end
end
",
    ),
    (
        "app/models/application_record.rb",
        "class ApplicationRecord < ActiveRecord::Base
  def persisted_label
  end
end
",
    ),
    (
        "app/models/admin/order.rb",
        "module Admin
  class Order < ApplicationRecord
    include Trackable
    prepend Loud
    extend Sortable

    def save
    end

    def checkout
      track
      audit
      save
      persisted_label
      tracked_since
      self.track
    end

    def self.report
      tracked_since
      sort_key
      track
    end
  end
end
",
    ),
    (
        "app/models/admin/invoice.rb",
        "module Admin
  class Invoice < ApplicationRecord
    include Trackable
    alias_method :label, :persisted_label

    def track
    end

    def close
      track
    end
  end
end
",
    ),
    (
        "app/models/cycle.rb",
        "module Ping
  include Pong
  def ping
  end
end
module Pong
  include Ping
  def pong
  end
end
class Cycler
  include Ping
  def run
    pong
    ping
    never_defined
  end
end
",
    ),
    (
        "app/models/superclass_cycle.rb",
        "class Alpha < Beta
  def run
    never_defined
  end
end
class Beta < Alpha
end
",
    ),
    (
        "app/reports/sales.rb",
        "class SalesReport
  def build
    Admin::Order.sort_key
  end
end
",
    ),
    (
        "app/models/dynamic.rb",
        "class Dynamic
  include Sortable
  include(PLUGINS.first)

  def run
    sort_key
  end
end
",
    ),
];

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn qualified(store: &GraphStore, id: i64) -> String {
    store
        .conn()
        .query_row("SELECT qualified FROM symbols WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap()
}

/// `(callee name, target qualified name, tier)` of every call edge from the
/// method `caller` (a uid), sorted.
fn calls_from(store: &GraphStore, caller: &str) -> Vec<(String, String, Tier)> {
    let src = store.symbol_by_uid(caller).unwrap().unwrap();
    let mut edges: Vec<(String, String, Tier)> = store
        .edges_from(src.id, Some(EdgeKind::Calls))
        .unwrap()
        .into_iter()
        .map(|e| {
            (
                e.callee.clone().unwrap_or_default(),
                qualified(store, e.dst_id),
                e.tier,
            )
        })
        .collect();
    edges.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    edges
}

fn unresolved_from(store: &GraphStore, caller: &str) -> Vec<String> {
    let src = store.symbol_by_uid(caller).unwrap().unwrap();
    store
        .conn()
        .prepare("SELECT name FROM unresolved_calls WHERE enclosing_symbol_id = ?1 ORDER BY name, site_line")
        .unwrap()
        .query_map([src.id], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn edge(name: &str, target: &str, tier: Tier) -> (String, String, Tier) {
    (name.to_string(), target.to_string(), tier)
}

const ORDER: &str = "app/models/admin/order.rb";

fn uid(path: &str, qualified: &str) -> String {
    format!("{path}#{qualified}#method")
}

fn assert_chains(db: &Path) {
    let store = GraphStore::open(db).unwrap();
    // The lexical `Trackable` in `Admin::Order` is `Admin::Trackable`, never
    // the same-tail `Billing::Trackable`; `audit` comes from what the
    // concern's `included` block includes; the prepended `Loud#save` wins
    // over the owner's own `save`; `persisted_label` from the superclass.
    // The class method `tracked_since` is not an instance method: no edge.
    assert_eq!(
        calls_from(&store, &uid(ORDER, "Admin::Order#checkout")),
        [
            edge("audit", "Admin::Auditable#audit", Tier::Probable),
            edge(
                "persisted_label",
                "ApplicationRecord#persisted_label",
                Tier::Probable
            ),
            edge("save", "Loud#save", Tier::Probable),
            edge("track", "Admin::Trackable#track", Tier::Probable),
            edge("track", "Admin::Trackable#track", Tier::Probable),
        ]
    );
    assert_eq!(
        unresolved_from(&store, &uid(ORDER, "Admin::Order#checkout")),
        ["tracked_since"]
    );
    // Class side: the concern's `class_methods`, then what the class
    // extends; an instance method is not a class method.
    assert_eq!(
        calls_from(&store, &uid(ORDER, "Admin::Order.report")),
        [
            edge("sort_key", "Sortable#sort_key", Tier::Probable),
            edge(
                "tracked_since",
                "Admin::Trackable::ClassMethods#tracked_since",
                Tier::Probable
            ),
        ]
    );
    assert_eq!(
        unresolved_from(&store, &uid(ORDER, "Admin::Order.report")),
        ["track"]
    );
    // An owner's own definition overrides the included one, and stays exact.
    assert_eq!(
        calls_from(
            &store,
            &uid("app/models/admin/invoice.rb", "Admin::Invoice#close")
        ),
        [edge("track", "Admin::Invoice#track", Tier::Exact)]
    );
    // An alias of an inherited method references the ancestor's.
    let inherited = store
        .symbol_by_uid(&uid(
            "app/models/application_record.rb",
            "ApplicationRecord#persisted_label",
        ))
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .edges_to(inherited.id, Some(EdgeKind::References))
            .unwrap()
            .iter()
            .map(|e| qualified(&store, e.src_id))
            .collect::<Vec<_>>(),
        ["Admin::Invoice#label"]
    );
    // Mutual includes terminate; what neither defines stays unresolved.
    let cycler = uid("app/models/cycle.rb", "Cycler#run");
    assert_eq!(
        calls_from(&store, &cycler),
        [
            edge("ping", "Ping#ping", Tier::Probable),
            edge("pong", "Pong#pong", Tier::Probable),
        ]
    );
    assert_eq!(unresolved_from(&store, &cycler), ["never_defined"]);
    // A superclass cycle terminates and proves nothing.
    let cycle = uid("app/models/superclass_cycle.rb", "Alpha#run");
    assert_eq!(calls_from(&store, &cycle), []);
    assert_eq!(unresolved_from(&store, &cycle), ["never_defined"]);
    // A constant receiver reaches what its class extends.
    assert_eq!(
        calls_from(&store, &uid("app/reports/sales.rb", "SalesReport#build")),
        [edge("sort_key", "Sortable#sort_key", Tier::Probable)]
    );
    // A module included after `Sortable` that the graph cannot name may
    // define `sort_key` first: no target, although only one definition
    // exists.
    let dynamic = uid("app/models/dynamic.rb", "Dynamic#run");
    assert_eq!(calls_from(&store, &dynamic), []);
    assert_eq!(unresolved_from(&store, &dynamic), ["sort_key"]);
    // A concern's own `before_save` callback stays on the concern.
    let stamp = store
        .symbol_by_uid(&uid(
            "app/models/concerns/admin/trackable.rb",
            "Admin::Trackable#stamp",
        ))
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .edges_to(stamp.id, Some(EdgeKind::References))
            .unwrap()
            .iter()
            .map(|e| qualified(&store, e.src_id))
            .collect::<Vec<_>>(),
        ["Admin::Trackable"]
    );
    // Nothing reaches the same-tail Billing methods.
    for method in [
        "Billing::Trackable#track",
        "Billing::Trackable#audit",
        "Billing::Trackable#tracked_since",
    ] {
        let target = store
            .symbol_by_uid(&uid("app/models/concerns/billing/trackable.rb", method))
            .unwrap()
            .unwrap();
        assert_eq!(
            store.edges_to(target.id, None).unwrap().len(),
            0,
            "{method}"
        );
    }
}

#[test]
fn ruby_self_calls_should_follow_the_declared_ancestor_chain() {
    let root = tempfile::tempdir().unwrap();
    for (rel, body) in TREE {
        write(root.path(), rel, body);
    }
    let db = root.path().join("graph.db");
    build_graph(root.path(), &db).unwrap();
    assert_chains(&db);

    // Impact on the concern's method names its consumers' call sites.
    let store = GraphStore::open(&db).unwrap();
    let report = impact(
        &store,
        &uid(
            "app/models/concerns/admin/trackable.rb",
            "Admin::Trackable#track",
        ),
        Direction::Upstream,
        1,
        50,
    )
    .unwrap();
    assert_eq!(
        report
            .d1_will_break
            .iter()
            .map(|item| (item.uid.as_str(), item.tier.as_str()))
            .collect::<Vec<_>>(),
        [(uid(ORDER, "Admin::Order#checkout").as_str(), "probable")]
    );
}

#[test]
fn ruby_ancestor_edges_should_follow_incremental_changes() {
    let root = tempfile::tempdir().unwrap();
    for (rel, body) in TREE {
        write(root.path(), rel, body);
    }
    let db = root.path().join("graph.db");
    build_graph(root.path(), &db).unwrap();
    let checkout = uid(ORDER, "Admin::Order#checkout");
    let track = || {
        let store = GraphStore::open(&db).unwrap();
        calls_from(&store, &checkout)
            .into_iter()
            .filter(|(name, _, _)| name == "track")
            .map(|(_, target, _)| target)
            .collect::<Vec<_>>()
    };
    let concern = TREE[0].1;

    // Removing the concern's method never falls back to the same-tail one.
    write(
        root.path(),
        TREE[0].0,
        &concern.replace("    def track\n    end\n", ""),
    );
    update_file(root.path(), &db, TREE[0].0).unwrap();
    assert_eq!(track(), Vec::<String>::new());
    write(root.path(), TREE[0].0, concern);
    update_file(root.path(), &db, TREE[0].0).unwrap();
    assert_eq!(
        track(),
        ["Admin::Trackable#track", "Admin::Trackable#track"]
    );

    // A reopening in another file includes a second definition whose order
    // against the first the graph cannot prove: no target.
    let reopened = "app/models/admin/order_billing.rb";
    write(
        root.path(),
        reopened,
        "module Admin\n  class Order\n    include Billing::Trackable\n  end\nend\n",
    );
    update_file(root.path(), &db, reopened).unwrap();
    assert_eq!(track(), Vec::<String>::new());
    fs::remove_file(root.path().join(reopened)).unwrap();
    update_file(root.path(), &db, reopened).unwrap();
    assert_eq!(
        track(),
        ["Admin::Trackable#track", "Admin::Trackable#track"]
    );

    // Dropping the `include` from the consumer drops the edge; restoring it
    // in a later update brings it back. Every other chain is unchanged.
    let order = TREE.iter().find(|(rel, _)| *rel == ORDER).unwrap().1;
    write(
        root.path(),
        ORDER,
        &order.replace("    include Trackable\n", "\n"),
    );
    update_file(root.path(), &db, ORDER).unwrap();
    assert_eq!(track(), Vec::<String>::new());
    write(root.path(), ORDER, order);
    update_file(root.path(), &db, ORDER).unwrap();
    assert_chains(&db);

    // Dropping the `extend` from the class moves the call another file makes
    // on its constant, although no definition changed.
    let sales = uid("app/reports/sales.rb", "SalesReport#build");
    write(
        root.path(),
        ORDER,
        &order.replace("    extend Sortable\n", "\n"),
    );
    update_file(root.path(), &db, ORDER).unwrap();
    {
        let store = GraphStore::open(&db).unwrap();
        assert_eq!(calls_from(&store, &sales), []);
        assert_eq!(unresolved_from(&store, &sales), ["sort_key"]);
    }
    write(root.path(), ORDER, order);
    update_file(root.path(), &db, ORDER).unwrap();
    assert_chains(&db);

    // A new constant that shadows the lexical `Trackable` moves the chain.
    let shadow = "app/models/admin/order/trackable.rb";
    write(
        root.path(),
        shadow,
        "module Admin\n  class Order\n    module Trackable\n      def track\n      end\n    end\n  end\nend\n",
    );
    update_file(root.path(), &db, shadow).unwrap();
    assert_eq!(
        track(),
        [
            "Admin::Order::Trackable#track",
            "Admin::Order::Trackable#track"
        ]
    );
    fs::remove_file(root.path().join(shadow)).unwrap();
    update_file(root.path(), &db, shadow).unwrap();
    assert_chains(&db);
}

#[test]
fn rails_test_subclasses_should_inherit_project_helpers_through_the_gem() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = root.join("graph.db");
    write(
        root,
        "test/helpers.rb",
        "module Helpers\n  def visit_home = nil\nend\n",
    );
    let helper = "class ActiveSupport::TestCase\n  include Helpers\n  def sign_in_as = nil\nend\n";
    write(root, "test/test_helper.rb", helper);
    // Competing definitions rule out resolution by method name alone.
    write(
        root,
        "other.rb",
        "class Other\n  def visit_home = nil\n  def sign_in_as = nil\nend\n",
    );
    for (name, base) in [
        ("Direct", "ActiveSupport::TestCase"),
        ("Integration", "ActionDispatch::IntegrationTest"),
        ("System", "ActionDispatch::SystemTestCase"),
        ("Mailer", "ActionMailer::TestCase"),
    ] {
        write(
            root,
            &format!("test/{name}.rb"),
            &format!(
                "class {name} < {base}\n  test \"home\" do\n    sign_in_as\n    visit_home\n  end\nend\n"
            ),
        );
    }
    build_graph(root, &db).unwrap();
    let expected = vec![
        edge(
            "sign_in_as",
            "ActiveSupport::TestCase#sign_in_as",
            Tier::Probable,
        ),
        edge("visit_home", "Helpers#visit_home", Tier::Probable),
    ];
    let calls = |name| {
        calls_from(
            &GraphStore::open(&db).unwrap(),
            &uid(&format!("test/{name}.rb"), &format!("{name}#test_home")),
        )
    };
    assert_eq!(calls("Direct"), expected);
    assert_eq!(calls("Integration"), expected);
    assert_eq!(calls("System"), expected);
    assert_eq!(calls("Mailer"), expected);

    write(
        root,
        "test/test_helper.rb",
        "class ActiveSupport::TestCase\nend\n",
    );
    update_file(root, &db, "test/test_helper.rb").unwrap();
    assert!(!calls("Integration").iter().any(|e| expected.contains(e)));
    write(root, "test/test_helper.rb", helper);
    update_file(root, &db, "test/test_helper.rb").unwrap();
    assert_eq!(calls("Integration"), expected);
}

#[test]
fn rails_test_constructor_should_follow_the_effective_superclass_after_updates() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = root.join("graph.db");
    write(
        root,
        "test_helper.rb",
        "class ActiveSupport::TestCase\n  def sign_in_as = nil\nend\n",
    );
    write(
        root,
        "alternate.rb",
        "class Alternate\n  def sign_in_as = nil\nend\n",
    );
    write(
        root,
        "caller.rb",
        "class Caller\n  def invoke\n    ::ActionDispatch::IntegrationTest.new.sign_in_as\n  end\nend\n",
    );
    let declaration = "integration.rb";
    write(root, declaration, "# Provided by Rails\n");
    let calls = || {
        calls_from(
            &GraphStore::open(&db).unwrap(),
            &uid("caller.rb", "Caller#invoke"),
        )
    };
    let inherited = vec![edge(
        "sign_in_as",
        "ActiveSupport::TestCase#sign_in_as",
        Tier::Probable,
    )];
    build_graph(root, &db).unwrap();
    assert_eq!(calls(), inherited);

    write(
        root,
        declaration,
        "class ActionDispatch::IntegrationTest < Alternate\nend\n",
    );
    update_file(root, &db, declaration).unwrap();
    assert_eq!(
        calls(),
        vec![edge("sign_in_as", "Alternate#sign_in_as", Tier::Probable)]
    );

    write(
        root,
        declaration,
        "module ActionDispatch::IntegrationTest\nend\n",
    );
    update_file(root, &db, declaration).unwrap();
    assert!(calls().is_empty());
    assert_eq!(
        unresolved_from(
            &GraphStore::open(&db).unwrap(),
            &uid("caller.rb", "Caller#invoke")
        )
        .into_iter()
        .filter(|name| name == "sign_in_as")
        .collect::<Vec<_>>(),
        ["sign_in_as"]
    );

    write(root, declaration, "# Provided by Rails\n");
    update_file(root, &db, declaration).unwrap();
    assert_eq!(calls(), inherited);
}

const HOOKS: &str = "ActiveSupport.on_load(:action_controller) { include Auth }
::ActiveSupport.on_load :active_record do
  extend Searchable
end
ActiveSupport.on_load(:action_controller_base) { prepend Header }
";
const HELPERS: &str = "module Auth
  def current_user; end
end
module Searchable
  def search; end
end
module Header
  def scope; end
end
";
const CLIENTS: &str = "class ApplicationController < ActionController::Base; end
class UsersController < ApplicationController
  def show
    current_user
    scope
  end
  alias viewer current_user
end
class ApiController < ActionController::API
  def show
    current_user
    scope
  end
end
class ApplicationRecord < ::ActiveRecord::Base; end
class User < ApplicationRecord
  def self.query
    search
  end
  def instance_query
    search
  end
end
";

fn assert_load_hooks(db: &Path) {
    let store = GraphStore::open(db).unwrap();
    let calls = |q| calls_from(&store, &uid("clients.rb", q));
    let user = edge("current_user", "Auth#current_user", Tier::Probable);
    assert_eq!(
        calls("UsersController#show"),
        [user.clone(), edge("scope", "Header#scope", Tier::Probable)]
    );
    assert_eq!(calls("ApiController#show"), [user]);
    assert_eq!(
        calls("User.query"),
        [edge("search", "Searchable#search", Tier::Probable)]
    );
    assert!(calls("User#instance_query").is_empty());
    let auth = store
        .symbol_by_uid(&uid("helpers.rb", "Auth#current_user"))
        .unwrap()
        .unwrap();
    let refs = store.edges_to(auth.id, Some(EdgeKind::References)).unwrap();
    assert_eq!(
        refs.iter()
            .map(|e| qualified(&store, e.src_id))
            .collect::<Vec<_>>(),
        ["UsersController#viewer"]
    );
}

#[test]
fn rails_load_hooks_should_reach_subclasses_across_updates() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let db = dir.join("graph.db");
    write(dir, "hooks.rb", HOOKS);
    write(dir, "helpers.rb", HELPERS);
    write(dir, "clients.rb", CLIENTS);
    // Defeat the global unique-name fallback, including on the wrong side.
    write(
        dir,
        "unrelated.rb",
        "module Unrelated\n def scope; end\n def search; end\n def current_user; end\nend\n",
    );
    build_graph(dir, &db).unwrap();
    assert_load_hooks(&db);
    for (file, source) in [
        ("clients.rb", CLIENTS),
        ("helpers.rb", HELPERS),
        (
            "rival.rb",
            "module Other\n def current_user; end\n def search; end\nend\n",
        ),
    ] {
        write(dir, file, &format!("{source}\n"));
        update_file(dir, &db, file).unwrap();
        assert_load_hooks(&db);
    }
    write(dir, "hooks.rb", "");
    update_file(dir, &db, "hooks.rb").unwrap();
    {
        let store = GraphStore::open(&db).unwrap();
        for caller in ["UsersController#show", "ApiController#show", "User.query"] {
            assert!(calls_from(&store, &uid("clients.rb", caller)).is_empty());
        }
    }
    write(dir, "hooks.rb", HOOKS);
    update_file(dir, &db, "hooks.rb").unwrap();
    assert_load_hooks(&db);
}

#[test]
fn rails_load_hook_should_make_an_unresolved_call_plausible_only_while_installed() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let db = dir.join("graph.db");
    write(dir, "helpers.rb", HELPERS);
    write(
        dir,
        "rival.rb",
        "module Other\n def current_user; end\nend\n",
    );
    // An external ancestor hides the exact target, but Auth is still reachable.
    write(
        dir,
        "clients.rb",
        "class UsersController < ActionController::Base\n include External\n def show\n current_user\n end\nend\n",
    );
    build_graph(dir, &db).unwrap();
    for (hooks, want) in [(HOOKS, true), ("", false)] {
        write(dir, "hooks.rb", hooks);
        update_file(dir, &db, "hooks.rb").unwrap();
        let store = GraphStore::open(&db).unwrap();
        assert_eq!(
            unresolved_from(&store, &uid("clients.rb", "UsersController#show")),
            ["current_user"]
        );
        let auth = store
            .symbol_by_uid(&uid("helpers.rb", "Auth#current_user"))
            .unwrap()
            .unwrap();
        assert_eq!(
            pixel_graph::resolve::UnresolvedReach::default()
                .may_reach(&store, &auth, true)
                .unwrap(),
            want
        );
    }
}
