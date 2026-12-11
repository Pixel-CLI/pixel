// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Integration test for Ruby blocks a class-body DSL runs on an instance:
//! ActiveSupport's `test`, `setup` and `teardown`, RSpec's `it`, `before`,
//! `let` and `subject`. A call without receiver there reaches the class's
//! instance methods, so `who-calls` on a test helper must list the tests
//! that use it, at the tier a call from a `def` of the class gets; a call in
//! the class body, an `included do` block or a `scope` lambda, where `self`
//! is the class, must still reach no instance method.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use pixel_graph::build::{build_graph, update_file};
use pixel_graph::{EdgeKind, GraphStore, Tier};

/// The issue's Minitest class: the helpers are private instance methods of
/// the test class, called from a test, its hooks and one plain `def`.
const MINITEST: &str = "\
class AlertTest < ActionDispatch::SystemTestCase
  setup do
    setup_scenario(state: :new)
  end

  test \"shows the alert\" do
    setup_scenario(state: :open)
    assert_alert(%w[vat_number])
  end

  teardown { assert_alert([]) }

  def check_alert
    assert_alert([])
  end

  private

  def setup_scenario(state:)
    state
  end

  def assert_alert(fields)
    fields
  end
end
";

/// Same-named methods of another class, as other test files define their
/// own helpers: the name alone no longer picks one definition.
const COMPETING: &str = "\
class OtherTest < ActiveSupport::TestCase
  def setup_scenario(state:)
    state
  end

  def assert_alert(fields)
    fields
  end
end
";

/// The RSpec equivalent, nested in a module so that the `def` is an instance
/// method the graph can name.
const RSPEC: &str = "\
module Billing
  RSpec.describe Invoice do
    let(:invoice) { build_invoice(total: 3) }
    subject { build_invoice(total: 0) }
    before { build_invoice(total: 1) }

    describe \"#total\" do
      it \"sums the lines\" do
        expect(build_invoice(total: 2).total).to eq(2)
      end
    end

    def build_invoice(total:)
      total
    end
  end
end
";

/// Every caller of an instance method from a block where `self` is the
/// class or module itself: the class body, a concern's `included do` and a
/// `scope` lambda.
const CLASS_SIDE: &str = "\
module Trackable
  extend ActiveSupport::Concern

  included do
    track_event
  end

  def track_event
    true
  end
end

class Order < ApplicationRecord
  track_order
  scope :recent, -> { track_order }

  def track_order
    true
  end
end
";

/// `Calls` edges as (caller's qualified name, tier, line).
type Edges = BTreeSet<(String, &'static str, u32)>;

/// Unresolved call sites as (file path, line).
type Sites = BTreeSet<(String, u32)>;

fn write(root: &Path, path: &str, content: &str) {
    fs::write(root.join(path), content).unwrap();
}

fn build(root: &Path) -> std::path::PathBuf {
    let db = root.join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph(root, &db).unwrap();
    db
}

/// The `Calls` edges into the method qualified `qualified`, as (caller's
/// qualified name, tier, line), and the unresolved call sites of its name
/// as (file path, line).
fn callers(db: &Path, name: &str, qualified: &str) -> (Edges, Sites) {
    let store = GraphStore::open(db).unwrap();
    let targets: Vec<_> = store
        .symbols_by_name(name, None, 10)
        .unwrap()
        .into_iter()
        .filter(|symbol| symbol.qualified == qualified)
        .collect();
    let mut edges = BTreeSet::new();
    for target in &targets {
        for edge in store.edges_to(target.id, Some(EdgeKind::Calls)).unwrap() {
            let caller = store.symbol_by_id(edge.src_id).unwrap().unwrap();
            edges.insert((caller.qualified, edge.tier.as_str(), edge.site_line));
        }
    }
    let unresolved = store
        .unresolved_named(name)
        .unwrap()
        .into_iter()
        .map(|row| {
            let path: String = store
                .conn()
                .query_row("SELECT path FROM files WHERE id = ?1", [row.file_id], |r| {
                    r.get(0)
                })
                .unwrap();
            (path, row.site_line)
        })
        .collect();
    (edges, unresolved)
}

fn edges(rows: &[(&str, u32)]) -> Edges {
    rows.iter()
        .map(|(qualified, line)| (qualified.to_string(), Tier::Exact.as_str(), *line))
        .collect()
}

fn alert_callers() -> Edges {
    edges(&[
        ("AlertTest#setup block", 3),
        ("AlertTest#test_shows_the_alert", 7),
    ])
}

fn assert_callers() -> Edges {
    edges(&[
        ("AlertTest#test_shows_the_alert", 8),
        ("AlertTest#teardown block", 11),
        ("AlertTest#check_alert", 14),
    ])
}

#[test]
fn minitest_blocks_should_call_the_test_class_helpers_like_its_methods_do() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "alert_test.rb", MINITEST);
    write(root.path(), "other_test.rb", COMPETING);
    let db = build(root.path());

    assert_eq!(
        callers(&db, "setup_scenario", "AlertTest#setup_scenario"),
        (alert_callers(), BTreeSet::new()),
        "the test and its `setup` call the helper; no site is left unresolved"
    );
    assert_eq!(
        callers(&db, "assert_alert", "AlertTest#assert_alert"),
        (assert_callers(), BTreeSet::new()),
        "the test, `teardown` and a `def` reach the helper at the same tier"
    );
    for qualified in ["OtherTest#setup_scenario", "OtherTest#assert_alert"] {
        let name = qualified.split('#').nth(1).unwrap();
        assert_eq!(
            callers(&db, name, qualified).0,
            BTreeSet::new(),
            "no block of `AlertTest` reaches `{qualified}`"
        );
    }
}

#[test]
fn minitest_blocks_should_follow_their_helper_across_incremental_updates() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "alert_test.rb", MINITEST);
    let db = build(root.path());
    let linked = (alert_callers(), BTreeSet::new());
    assert_eq!(
        callers(&db, "setup_scenario", "AlertTest#setup_scenario"),
        linked
    );

    // A competing definition appears: the edges built while the name was
    // unique are decided again (`reconsider_resolved_calls`).
    write(root.path(), "other_test.rb", COMPETING);
    update_file(root.path(), &db, "other_test.rb").unwrap();
    assert_eq!(
        callers(&db, "setup_scenario", "AlertTest#setup_scenario"),
        linked
    );

    // The test file is rewritten: its blocks are extracted and resolved
    // again next to the competing definition.
    write(
        root.path(),
        "alert_test.rb",
        &format!("{MINITEST}# touched\n"),
    );
    update_file(root.path(), &db, "alert_test.rb").unwrap();
    assert_eq!(
        callers(&db, "setup_scenario", "AlertTest#setup_scenario"),
        linked
    );

    // A file reopening the class redefines the helper: which definition
    // Ruby keeps depends on load order, so the blocks' calls go back to
    // unresolved, as a `def`'s do.
    write(
        root.path(),
        "reopen.rb",
        "class AlertTest\n  def setup_scenario(state:)\n    nil\n  end\nend\n",
    );
    update_file(root.path(), &db, "reopen.rb").unwrap();
    assert_eq!(
        callers(&db, "setup_scenario", "AlertTest#setup_scenario"),
        (
            BTreeSet::new(),
            BTreeSet::from([
                ("alert_test.rb".to_string(), 3),
                ("alert_test.rb".to_string(), 7)
            ])
        )
    );

    // The reopening file goes away: the stored rows are retried
    // (`resolve_affected`) and link the blocks again.
    fs::remove_file(root.path().join("reopen.rb")).unwrap();
    update_file(root.path(), &db, "reopen.rb").unwrap();
    assert_eq!(
        callers(&db, "setup_scenario", "AlertTest#setup_scenario"),
        linked
    );
}

#[test]
fn rspec_blocks_should_call_the_example_group_helpers() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "invoice_spec.rb", RSPEC);
    write(
        root.path(),
        "other_spec.rb",
        "module Shipping\n  def build_invoice(total:)\n    total\n  end\nend\n",
    );
    let db = build(root.path());

    assert_eq!(
        callers(&db, "build_invoice", "Billing#build_invoice"),
        (
            edges(&[
                ("Billing#let :invoice", 3),
                ("Billing#subject block", 4),
                ("Billing#before block", 5),
                ("Billing#it \"sums the lines\"", 9),
            ]),
            BTreeSet::new()
        )
    );
}

#[test]
fn class_side_blocks_should_still_reach_no_instance_method() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "class_side.rb", CLASS_SIDE);
    let db = build(root.path());

    assert_eq!(
        callers(&db, "track_event", "Trackable#track_event"),
        (
            BTreeSet::new(),
            BTreeSet::from([("class_side.rb".to_string(), 5)])
        ),
        "`included do` runs on the including class, not on an instance"
    );
    assert_eq!(
        callers(&db, "track_order", "Order#track_order"),
        (
            BTreeSet::new(),
            BTreeSet::from([
                ("class_side.rb".to_string(), 14),
                ("class_side.rb".to_string(), 15)
            ])
        ),
        "the class body and a `scope` lambda call on the class"
    );
}

#[test]
fn rename_should_rewrite_the_helper_calls_of_test_blocks() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "alert_test.rb", MINITEST);
    write(root.path(), "other_test.rb", COMPETING);
    let db = build(root.path());
    let store = GraphStore::open(&db).unwrap();
    let target = store
        .symbol_by_uid("alert_test.rb#AlertTest#setup_scenario#method")
        .unwrap()
        .unwrap();

    let plan = pixel_graph::rename::plan(&store, root.path(), &target, "prepare").unwrap();
    assert_eq!(
        plan.files
            .iter()
            .map(|(path, edits)| (
                path.as_str(),
                edits.iter().map(|edit| edit.line).collect::<Vec<_>>()
            ))
            .collect::<Vec<_>>(),
        [("alert_test.rb", vec![3, 7, 19])]
    );
    assert_eq!(plan.skipped.len(), 0);
}
