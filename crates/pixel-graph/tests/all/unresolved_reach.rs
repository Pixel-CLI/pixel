// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! An unresolved call site raises `what-changed` and `impact` one risk step
//! only when Ruby could dispatch it to the changed method (#1527). A name
//! alone is not enough: in a Rails repository thousands of sites write
//! `change` or `create`, and none of them runs a migration's `change` or a
//! controller's `create`. A site that may be a missed caller (a base class
//! calling an override, a subclass calling an inherited method, a variable
//! receiver) keeps the step.
//!
//! Every method below has a twin of the same name, so its sites stay
//! unresolved; each judgement asserts that the name has unresolved rows, so
//! a `false` is the rule's verdict and never an empty table.

use std::path::Path;

use pixel_graph::build::{build_graph, update_file};
use pixel_graph::changes::detect;
use pixel_graph::impact::{Direction, impact};
use pixel_graph::resolve::UnresolvedReach;
use pixel_graph::store::GraphStore;

const TREE: &[(&str, &str)] = &[
    // Two migrations, one under a database's own `db/<name>_migrate/`, and
    // an inline model whose method a migration calls on a value.
    (
        "db/migrate/20250101000000_add_flag_to_users.rb",
        "class AddFlagToUsers < ActiveRecord::Migration[7.1]
  class User < ActiveRecord::Base
    def backfill_flag
    end
  end

  def change
    add_column :users, :flag, :boolean
    User.find_each { |user| user.backfill_flag }
  end
end
",
    ),
    (
        "db/analytics_migrate/20250102000000_add_note_to_users.rb",
        "class AddNoteToUsers < ActiveRecord::Migration[7.1]
  def change
    add_column :users, :note, :string
  end
end
",
    ),
    (
        "app/models/account.rb",
        "class Account < ApplicationRecord
  def backfill_flag
  end
end
",
    ),
    // `change` sites whose receivers exclude migrations in this fixture:
    // calls on an unrelated class (bare, `self.`, its constant, a gem's
    // constant, a bare name passed as an argument), another language, an
    // RSpec matcher.
    (
        "app/models/stamp.rb",
        "class Stamp
  def tweak
    change
    (self).change
    Stamp.change
    Stripe::Plan.change
    log(change)
  end
end
",
    ),
    (
        "app/models/settings.rb",
        "class Settings
  def change
  end
end
",
    ),
    (
        "app/javascript/form.js",
        "export function onEdit() {
  change()
}
",
    ),
    (
        "app/javascript/util.js",
        "export function change() {
}
",
    ),
    (
        "spec/models/user_spec.rb",
        "RSpec.describe User do
  it \"counts\" do
    expect { User.make }.to change(User, :count)
    sign_in_as(user)
  end
end
",
    ),
    // A base class calling a hook its subclasses override.
    (
        "app/models/report.rb",
        "class Report
  def run
    extra_stats
  end
end
",
    ),
    (
        "app/models/sales_report.rb",
        "class SalesReport < Report
  def extra_stats
  end
end
",
    ),
    (
        "app/models/refund_report.rb",
        "class RefundReport < Report
  def extra_stats
  end
end
",
    ),
    (
        "app/models/pipeline.rb",
        "class Pipeline
  def go
    SalesReport.new.extra_stats
    Widget.new
  end
end
",
    ),
    // A subclass calling an inherited method past a gem's module, bare and
    // on a new instance; `Other#helper` is the unrelated twin.
    (
        "app/models/parent.rb",
        "class Parent
  def helper
  end
end
",
    ),
    (
        "app/models/other.rb",
        "class Other
  def helper
  end
end
",
    ),
    (
        "app/models/child.rb",
        "class Child < Parent
  include SomeGem::Helpers

  def go
    helper
  end

  def self.build
    Child.new.helper
  end
end
",
    ),
    // A variable receiver of unknown type.
    (
        "app/models/team_manager.rb",
        "class TeamManager
  def owners_for(id)
  end
end
",
    ),
    (
        "app/models/org_manager.rb",
        "class OrgManager
  def owners_for(id)
  end
end
",
    ),
    (
        "lib/tasks/sync.rb",
        "def sync(manager)
  manager.owners_for(1)
end
",
    ),
    // Spec helper modules, which RSpec can mix into any example group.
    (
        "spec/support/login_helpers.rb",
        "module LoginHelpers
  def sign_in_as(user)
  end
end
",
    ),
    (
        "spec/support/admin_helpers.rb",
        "module AdminHelpers
  def sign_in_as(user)
  end
end
",
    ),
    // A class method called through a subclass's constant.
    (
        "app/models/invoice.rb",
        "class Invoice
  def self.issue
  end
end
",
    ),
    (
        "app/models/receipt.rb",
        "class Receipt
  def self.issue
  end
end
",
    ),
    (
        "app/models/sub_invoice.rb",
        "class SubInvoice < Invoice
  extend SomeGem::Dsl

  def self.reissue
    SubInvoice.issue
  end
end
",
    ),
    // A constant the line cannot place: it follows `end` on the line that
    // closes a class.
    (
        "app/models/vault.rb",
        "class Vault
  def self.seal
  end
end
",
    ),
    (
        "app/models/crate.rb",
        "class Crate
  def self.seal
  end
end
",
    ),
    (
        "app/models/ledger.rb",
        "class Ledger
end; Vault.seal
",
    ),
    // A callback a base class declares for its subclasses' methods.
    (
        "app/models/exporter.rb",
        "class Exporter
  after_save :flush
end
",
    ),
    (
        "app/models/csv_exporter.rb",
        "class CsvExporter < Exporter
  def flush
  end
end
",
    ),
    (
        "app/models/json_exporter.rb",
        "class JsonExporter < Exporter
  def flush
  end
end
",
    ),
    // A module's method called from the body of a class that extends it.
    (
        "app/models/concerns/configurable.rb",
        "module Configurable
  def setting(name)
  end
end
",
    ),
    (
        "app/models/concerns/tunable.rb",
        "module Tunable
  def setting(name)
  end
end
",
    ),
    (
        "app/models/engine.rb",
        "class Engine
  extend Configurable
  extend SomeGem::Dsl

  setting :speed
end
",
    ),
    // The external constant's singleton call cannot run Widget#initialize.
    (
        "app/models/widget.rb",
        "class Widget
  def initialize
  end
end
",
    ),
    (
        "app/models/gadget.rb",
        "class Gadget
  def initialize
  end

  def reset
    ExternalGadget.initialize
  end
end
",
    ),
    // Controllers: a route to one whose `create` is inherited past a gem's
    // module, value and constant calls of the action names, and a
    // non-action method called on a value.
    (
        "config/routes.rb",
        "Rails.application.routes.draw do
  resources :sessions, only: [:create]
end
",
    ),
    (
        "app/controllers/base_controller.rb",
        "class BaseController < ActionController::Base
  def create
  end
end
",
    ),
    (
        "app/controllers/sessions_controller.rb",
        "class SessionsController < BaseController
  include Devise::Controllers::Helpers
end
",
    ),
    (
        "app/controllers/orders_controller.rb",
        "class OrdersController < ApplicationController
  def create
  end

  def total
  end
end
",
    ),
    (
        "app/controllers/refunds_controller.rb",
        "class RefundsController < ApplicationController
  def create
  end

  def total
  end
end
",
    ),
    (
        "app/models/order.rb",
        "class Order < ApplicationRecord
  def place(record, controller)
    record.create
    Order.create
    controller.total
  end
end
",
    ),
    (
        "spec/requests/orders_spec.rb",
        "RSpec.describe \"orders\" do
  it \"creates\" do
    create(:order)
  end
end
",
    ),
];

fn write_tree(root: &Path) {
    for (rel, body) in TREE {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// `(uid, may an unresolved site reach it)` for each uid, from a full build
/// of `TREE`; every name judged has unresolved rows.
fn judge(uids: &[&str]) -> Vec<(String, bool)> {
    let root = tempfile::tempdir().unwrap();
    write_tree(root.path());
    let db = root.path().join("graph.db");
    build_graph(root.path(), &db).unwrap();
    let store = GraphStore::open(&db).unwrap();
    let mut reach = UnresolvedReach::default();
    uids.iter()
        .map(|uid| {
            let sym = store
                .symbol_by_uid(uid)
                .unwrap()
                .expect("fixture symbol must be in the graph");
            assert!(
                store.envelope_for_name(&sym.name).unwrap().lower_bound,
                "the fixture name must have unresolved sites for the verdict to mean anything"
            );
            (
                uid.to_string(),
                reach.may_reach(&store, &sym, true).unwrap(),
            )
        })
        .collect()
}

fn verdicts(cases: &[(&str, bool)]) {
    let uids: Vec<&str> = cases.iter().map(|(uid, _)| *uid).collect();
    let want: Vec<(String, bool)> = cases
        .iter()
        .map(|(uid, reach)| (uid.to_string(), *reach))
        .collect();
    assert_eq!(judge(&uids), want);
}

#[test]
fn unrelated_sites_do_not_raise_dispatch_risk() {
    verdicts(&[
        // form.js has no import of util.js. Its lexical change() and
        // the Ruby calls cannot dispatch to this exported function.
        ("app/javascript/util.js#change#function", false),
        // A class's own or a gem's `change`, a bare `change` in
        // another class or an RSpec block, a JavaScript call: none runs a
        // migration, wherever its directory.
        (
            "db/migrate/20250101000000_add_flag_to_users.rb#AddFlagToUsers#change#method",
            false,
        ),
        (
            "db/analytics_migrate/20250102000000_add_note_to_users.rb#AddNoteToUsers#change#method",
            false,
        ),
        // Child's bare and `Child.new.` calls look `helper` up in Child's
        // chain, which holds Parent, not Other.
        ("app/models/other.rb#Other#helper#method", false),
        // The call on an external constant cannot run Widget#initialize.
        ("app/models/widget.rb#Widget#initialize#method", false),
    ]);
}

#[test]
fn sites_that_may_be_missed_callers_keep_counting() {
    verdicts(&[
        // A base class's bare call runs a subclass's override.
        (
            "app/models/sales_report.rb#SalesReport#extra_stats#method",
            true,
        ),
        // A subclass's bare call runs the inherited method.
        ("app/models/parent.rb#Parent#helper#method", true),
        // A variable may hold either manager.
        (
            "app/models/team_manager.rb#TeamManager#owners_for#method",
            true,
        ),
        // Outside any class, RSpec may have mixed the module in.
        (
            "spec/support/login_helpers.rb#LoginHelpers#sign_in_as#method",
            true,
        ),
        // A subclass's constant reaches the inherited class method.
        ("app/models/invoice.rb#Invoice.issue#method", true),
        // A constant the line cannot place may be this one.
        ("app/models/vault.rb#Vault.seal#method", true),
        // The base class's callback runs the subclass's method.
        ("app/models/csv_exporter.rb#CsvExporter#flush#method", true),
        // An extended module's method is the class body's own.
        (
            "app/models/concerns/configurable.rb#Configurable#setting#method",
            true,
        ),
        // The sessions route runs the action SessionsController inherits.
        (
            "app/controllers/base_controller.rb#BaseController#create#method",
            true,
        ),
        // A value receiver can run a resource action or another controller method.
        (
            "app/controllers/orders_controller.rb#OrdersController#total#method",
            true,
        ),
        (
            "app/controllers/orders_controller.rb#OrdersController#create#method",
            true,
        ),
        // The block's value may be an Account.
        ("app/models/account.rb#Account#backfill_flag#method", true),
    ]);
}

#[test]
fn a_symbol_without_unresolved_sites_is_not_reached() {
    let root = tempfile::tempdir().unwrap();
    write_tree(root.path());
    let db = root.path().join("graph.db");
    build_graph(root.path(), &db).unwrap();
    let store = GraphStore::open(&db).unwrap();
    let sym = store
        .symbol_by_uid("app/models/order.rb#Order#place#method")
        .unwrap()
        .unwrap();
    let envelope = store.envelope_for_name(&sym.name).unwrap();
    assert!(
        !UnresolvedReach::default()
            .may_reach(&store, &sym, envelope.lower_bound)
            .unwrap()
    );
}

/// A committed `TREE`, then `edit` applied to one file of the working tree.
fn edited_repo(path: &str, from: &str, to: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    write_tree(root.path());
    git(root.path(), &["init", "-q"]);
    git(root.path(), &["add", "."]);
    git(root.path(), &["commit", "-qm", "fixture"]);
    let file = root.path().join(path);
    let body = std::fs::read_to_string(&file).unwrap();
    assert!(body.contains(from), "{path} must contain {from:?}");
    std::fs::write(&file, body.replace(from, to)).unwrap();
    root
}

fn what_changed(root: &Path) -> (String, String) {
    let db_dir = tempfile::tempdir().unwrap();
    let db = db_dir.path().join("graph.db");
    build_graph(root, &db).unwrap();
    let store = GraphStore::open(&db).unwrap();
    let report = detect(&store, root, Some("HEAD"), false).unwrap();
    (report.risk, report.envelope_note)
}

#[test]
fn what_changed_keeps_a_migration_low_when_no_change_site_can_run_it() {
    let root = edited_repo(
        "db/migrate/20250101000000_add_flag_to_users.rb",
        "add_column :users, :flag, :boolean",
        "add_column :users, :flag, :boolean, default: false",
    );
    assert_eq!(
        what_changed(root.path()),
        (
            "LOW".to_string(),
            "lower bound: unresolved same-name call sites exist for change; none can raise the risk".to_string()
        )
    );
}

#[test]
fn what_changed_raises_an_override_a_base_class_may_call() {
    let root = edited_repo(
        "app/models/sales_report.rb",
        "  def extra_stats\n  end",
        "  def extra_stats\n    nil\n  end",
    );
    assert_eq!(
        what_changed(root.path()),
        (
            "MEDIUM".to_string(),
            "lower bound: unresolved same-name call sites exist for extra_stats".to_string()
        )
    );
}

#[test]
fn what_changed_names_only_the_plausible_caller_in_a_mixed_risk_diff() {
    let root = edited_repo(
        "db/migrate/20250101000000_add_flag_to_users.rb",
        "add_column :users, :flag, :boolean",
        "add_column :users, :flag, :boolean, default: false",
    );
    let path = root.path().join("app/models/sales_report.rb");
    let source = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        path,
        source.replace(
            "  def extra_stats\n  end",
            "  def extra_stats\n    nil\n  end",
        ),
    )
    .unwrap();
    assert_eq!(what_changed(root.path()), ("MEDIUM".to_string(),
        "lower bound: unresolved same-name call sites exist for change, extra_stats; plausible callers raise the risk for extra_stats".to_string()));
}

#[test]
fn impact_raises_its_risk_only_for_sites_that_may_reach_the_target() {
    let root = tempfile::tempdir().unwrap();
    write_tree(root.path());
    let db = root.path().join("graph.db");
    build_graph(root.path(), &db).unwrap();
    let store = GraphStore::open(&db).unwrap();
    let risk = |uid: &str| {
        let report = impact(&store, uid, Direction::Upstream, 1, 50).unwrap();
        // One resolved caller each (`Pipeline#go`), and same-name unresolved
        // sites the envelope still counts.
        assert_eq!(report.counts_by_depth[0], 1);
        assert!(report.envelope.lower_bound);
        report.risk
    };
    assert_eq!(risk("app/models/widget.rb#Widget#initialize#method"), "LOW");
    assert_eq!(
        risk("app/models/sales_report.rb#SalesReport#extra_stats#method"),
        "MEDIUM"
    );
}

#[test]
fn what_changed_should_raise_migration_risk_when_a_value_can_call_it() {
    let path = "db/migrate/20250101000000_add_flag_to_users.rb";
    let root = edited_repo(
        path,
        "add_column :users, :flag, :boolean",
        "add_column :users, :flag, :boolean, default: false",
    );
    let caller = root.path().join("app/models/stamp.rb");
    std::fs::write(
        caller,
        "def run_migration(migration)\n  migration.change\nend\n",
    )
    .unwrap();
    assert_eq!(
        what_changed(root.path()),
        (
            "MEDIUM".to_string(),
            "lower bound: unresolved same-name call sites exist for change".to_string(),
        )
    );
}

#[test]
fn grouped_self_should_exclude_unrelated_methods_after_full_and_incremental_builds() {
    let root = tempfile::tempdir().unwrap();
    write_tree(root.path());
    let path = "app/models/stamp.rb";
    let source = root.path().join(path);
    let db = root.path().join("graph.db");
    std::fs::write(
        &source,
        "class Stamp\n  def tweak(value)\n    value.change\n  end\nend\n",
    )
    .unwrap();
    build_graph(root.path(), &db).unwrap();
    let verdict = || {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_uid("app/models/settings.rb#Settings#change#method")
            .unwrap()
            .unwrap();
        let env = store.envelope_for_name("change").unwrap();
        assert!(env.lower_bound);
        UnresolvedReach::default()
            .may_reach(&store, &symbol, env.lower_bound)
            .unwrap()
    };
    assert!(verdict());
    std::fs::write(
        &source,
        "class Stamp\n  def tweak\n    ((self)).change\n  end\nend\n",
    )
    .unwrap();
    update_file(root.path(), &db, path).unwrap();
    assert!(!verdict());
    build_graph(root.path(), &db).unwrap();
    assert!(!verdict());
}

#[test]
fn unknown_receiver_should_count_for_a_public_initialize() {
    let root = tempfile::tempdir().unwrap();
    write_tree(root.path());
    std::fs::write(
        root.path().join("app/models/widget.rb"),
        "class Widget\n  def initialize; end\n  public :initialize\nend\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("lib/reset.rb"),
        "def reset(widget)\n  widget.initialize\nend\n",
    )
    .unwrap();
    let db = root.path().join("graph.db");
    build_graph(root.path(), &db).unwrap();
    let store = GraphStore::open(&db).unwrap();
    let symbol = store
        .symbol_by_uid("app/models/widget.rb#Widget#initialize#method")
        .unwrap()
        .unwrap();
    let env = store.envelope_for_name("initialize").unwrap();
    assert!(env.lower_bound);
    assert!(
        UnresolvedReach::default()
            .may_reach(&store, &symbol, env.lower_bound)
            .unwrap()
    );
}

#[test]
fn overridden_new_should_keep_calls_through_its_unknown_return_value() {
    let root = tempfile::tempdir().unwrap();
    write_tree(root.path());
    std::fs::write(
        root.path().join("app/models/stamp_factory.rb"),
        "class StampFactory\n  def self.new; Settings.new; end\nend\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("lib/shift.rb"),
        "def shift\n  StampFactory.new.change\nend\n",
    )
    .unwrap();
    let db = root.path().join("graph.db");
    build_graph(root.path(), &db).unwrap();
    let store = GraphStore::open(&db).unwrap();
    let symbol = store
        .symbol_by_uid("app/models/settings.rb#Settings#change#method")
        .unwrap()
        .unwrap();
    let env = store.envelope_for_name("change").unwrap();
    assert!(env.lower_bound);
    assert!(
        UnresolvedReach::default()
            .may_reach(&store, &symbol, env.lower_bound)
            .unwrap()
    );
}

#[test]
fn script_risk_should_follow_imports_and_receivers_without_hiding_uncertainty() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db_dir = tempfile::tempdir().unwrap();
    let db = db_dir.path().join("graph.db");
    std::fs::write(
        root.join("known.ts"),
        "import { format } from './lib'; export function known() { return format() }\n",
    )
    .unwrap();
    let lib = root.join("lib.ts");
    std::fs::write(&lib, "export function format() { return 1 }\n").unwrap();
    std::fs::write(
        root.join("other.ts"),
        "export function format() { return 3 }\nexport const obj = {};\n",
    )
    .unwrap();
    std::fs::write(root.join("barrel.ts"), "export { format } from './lib';\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(
        root,
        &["-c", "commit.gpgsign=false", "commit", "-qm", "base"],
    );
    std::fs::write(&lib, "export function format() { return 2 }\n").unwrap();
    let client = root.join("client.tsx");
    // Top-level sites have no source symbol. They remain unresolved even
    // when the binding itself is unambiguous.
    for (source, want) in [
        ("import { obj } from './other'; obj.format();", "LOW"),
        (
            "class B { other: Other; show() { this.other.format() } }",
            "LOW",
        ),
        (
            "export function use(obj: Other) { return obj.format() }",
            "LOW",
        ),
        (
            "import { obj } from './other'; <Button onClick={obj.format} />;",
            "LOW",
        ),
        ("format();", "LOW"),
        ("consume(format);", "LOW"),
        ("import { format } from './lib'; consume(format);", "MEDIUM"),
        ("consume(this.format);", "MEDIUM"),
        ("import { format } from './lib'; format();", "MEDIUM"),
        ("import { format } from './barrel'; format();", "MEDIUM"),
        (
            "export function use(obj: any) { return obj.format() }",
            "MEDIUM",
        ),
        ("dynamic.format();", "MEDIUM"),
    ] {
        std::fs::write(&client, source).unwrap();
        build_graph(root, &db).unwrap();
        let store = GraphStore::open(&db).unwrap();
        let uid = "lib.ts#format#function";
        let result = impact(&store, uid, Direction::Upstream, 1, 50).unwrap();
        assert_eq!(result.counts_by_depth[0], 1, "{source}");
        assert!(result.envelope.lower_bound, "{source}");
        assert_eq!(result.risk, want, "{source}");
        let report = detect(&store, root, Some("HEAD"), false).unwrap();
        assert_eq!(report.risk, want, "{source}");
        assert!(report.envelope.lower_bound);
        assert_eq!(
            report.envelope_note.contains("none can raise"),
            want == "LOW"
        );
    }
}

#[test]
fn bare_script_sites_should_never_raise_method_risk_but_possible_instances_should() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db_dir = tempfile::tempdir().unwrap();
    let db = db_dir.path().join("graph.db");
    std::fs::write(root.join("owner.js"), "export class Owner { format() {} }").unwrap();
    std::fs::write(root.join("other.ts"), "export class Other { format() {} }").unwrap();
    std::fs::write(root.join("example.rb"), "def other\n  obj.format()\nend\n").unwrap();
    let client = root.join("client.ts");
    build_graph(root, &db).unwrap();
    for (source, possible) in [
        ("format()", false),
        ("consume(format)", false),
        (
            "export function use(obj: Other) { return obj.format() }",
            false,
        ),
        (
            "export function use(obj: Owner) { return obj.format() }",
            true,
        ),
        (
            "export function use<T>(obj: T) { return obj.format() }",
            true,
        ),
        ("obj.format()", true),
    ] {
        std::fs::write(&client, source).unwrap();
        update_file(root, &db, "client.ts").unwrap();
        let store = GraphStore::open(&db).unwrap();
        let sym = store
            .symbol_by_uid("owner.js#Owner.format#method")
            .unwrap()
            .unwrap();
        assert!(!store.unresolved_named("format").unwrap().is_empty());
        assert_eq!(
            UnresolvedReach::default()
                .may_reach(&store, &sym, true)
                .unwrap(),
            possible,
            "{source}"
        );
    }
}
