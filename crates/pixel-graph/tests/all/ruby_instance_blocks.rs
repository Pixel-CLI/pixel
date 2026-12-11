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

const CLASS_DSL: &str = "\
class LocalDsl
  def self.setup; yield; end
  def self.configure; end
  def configure; end
  setup { configure() }
end

class FrameworkTest < ActiveSupport::TestCase
  def self.register; end
  def register; end
  def prepare; end
  setup { prepare() }; register()
end

class OverrideTest < ActiveSupport::TestCase
  def self.setup; yield; end
  def self.configure; end
  def configure; end
  setup { configure() }
end

class InheritedDsl < LocalDsl
  def self.configure; end
  def configure; end
  setup { configure() }
end
";

#[test]
fn setup_should_keep_ordinary_dsls_and_same_line_siblings_on_the_class() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "class_dsl.rb", CLASS_DSL);
    let db = build(root.path());

    for (name, qualified, expected) in [
        ("configure", "LocalDsl.configure", edges(&[("LocalDsl", 5)])),
        ("configure", "LocalDsl#configure", BTreeSet::new()),
        (
            "register",
            "FrameworkTest.register",
            edges(&[("FrameworkTest", 12)]),
        ),
        ("register", "FrameworkTest#register", BTreeSet::new()),
        (
            "prepare",
            "FrameworkTest#prepare",
            edges(&[("FrameworkTest#setup block", 12)]),
        ),
        (
            "configure",
            "OverrideTest.configure",
            edges(&[("OverrideTest", 19)]),
        ),
        ("configure", "OverrideTest#configure", BTreeSet::new()),
        (
            "configure",
            "InheritedDsl.configure",
            edges(&[("InheritedDsl", 25)]),
        ),
        ("configure", "InheritedDsl#configure", BTreeSet::new()),
    ] {
        assert_eq!(
            callers(&db, name, qualified),
            (expected, BTreeSet::new()),
            "{qualified}"
        );
    }
}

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
        callers(
            &db,
            "build_invoice",
            "Billing::RSpec[invoice_spec%2Erb:2:3]#build_invoice"
        ),
        (
            edges(&[
                ("Billing::RSpec[invoice_spec%2Erb:2:3]#invoice", 3),
                ("Billing::RSpec[invoice_spec%2Erb:2:3]#subject block", 4),
                ("Billing::RSpec[invoice_spec%2Erb:2:3]#before block", 5),
            ])
            .into_iter()
            .chain([(
                "Billing::RSpec[invoice_spec%2Erb:2:3]::RSpec[7:5]#it \"sums the lines\"".into(),
                "probable",
                9
            )])
            .collect(),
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

#[test]
fn rename_should_edit_only_the_resolved_callee_when_class_and_instance_calls_share_a_line() {
    use pixel_graph::rename::SiteKind;

    let source = "\
class SeedTest < ActiveSupport::TestCase
  def self.seed; end
  def seed; end
  test(label(seed())) { seed() }
end
";
    let external = "def run; SeedTest.seed(); end\n";
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "seed_test.rb", source);
    write(root.path(), "runner.rb", external);
    let db = build(root.path());
    let check = || {
        let store = GraphStore::open(&db).unwrap();
        let rename = |qualified: &str| {
            let uid = format!("seed_test.rb#{qualified}#method");
            let target = store.symbol_by_uid(&uid).unwrap().unwrap();
            let plan = pixel_graph::rename::plan(&store, root.path(), &target, "prepare").unwrap();
            assert!(plan.skipped.is_empty());
            plan.files
                .into_iter()
                .map(|(path, edits)| {
                    let spans = edits
                        .into_iter()
                        .map(|e| (e.kind, e.line, e.start_byte..e.end_byte))
                        .collect();
                    (path, spans)
                })
                .collect::<std::collections::BTreeMap<_, Vec<_>>>()
        };

        let body = source.find("seed() }").unwrap();
        let instance_def = source.find("def seed").unwrap() + "def ".len();
        assert_eq!(
            rename("SeedTest#seed"),
            [(
                "seed_test.rb".into(),
                vec![
                    (SiteKind::Definition, 3, instance_def..instance_def + 4),
                    (SiteKind::Call, 4, body..body + 4),
                ]
            )]
            .into()
        );

        let argument = source.find("seed()))").unwrap();
        let class_def = source.find("seed;").unwrap();
        let outside = external.find("seed()").unwrap();
        assert_eq!(
            rename("SeedTest.seed"),
            [
                (
                    "seed_test.rb".into(),
                    vec![
                        (SiteKind::Definition, 2, class_def..class_def + 4),
                        (SiteKind::Call, 4, argument..argument + 4),
                    ]
                ),
                (
                    "runner.rb".into(),
                    vec![(SiteKind::Call, 1, outside..outside + 4)]
                ),
            ]
            .into()
        );
    };
    check();

    // Rewriting the target demotes and retries the incoming call in runner.rb.
    write(root.path(), "seed_test.rb", &format!("{source}# touched\n"));
    update_file(root.path(), &db, "seed_test.rb").unwrap();
    check();

    // A competing definition forces reconsideration, then unresolved retry.
    write(
        root.path(),
        "reopened.rb",
        "class SeedTest\n  def seed; end\nend\n",
    );
    update_file(root.path(), &db, "reopened.rb").unwrap();
    assert_eq!(
        callers(&db, "seed", "SeedTest#seed"),
        (
            BTreeSet::new(),
            BTreeSet::from([("seed_test.rb".to_string(), 4)])
        )
    );
    fs::remove_file(root.path().join("reopened.rb")).unwrap();
    update_file(root.path(), &db, "reopened.rb").unwrap();
    check();
}

#[test]
fn each_describe_should_own_its_helpers_and_pass_them_to_nested_groups() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = "RSpec.describe Item do\n  def build_item = nil\n  def only_here = nil\n  it { build_item }\n  xcontext 'child' do\n    it { build_item }\n  end\nend\n";
    for path in ["a_spec.rb", "b_spec.rb"] {
        let content = if path == "b_spec.rb" {
            fixture.replace("only_here", "other_helper")
        } else {
            fixture.into()
        };
        write(dir.path(), path, &content);
    }
    write(
        dir.path(),
        "other_spec.rb",
        "RSpec.describe Other do\n  it { only_here }\nend\n",
    );
    let db = build(dir.path());
    let assert_owners = || {
        assert_eq!(
            callers(&db, "only_here", "RSpec[a_spec%2Erb:1:1]#only_here"),
            (
                BTreeSet::new(),
                BTreeSet::from([("other_spec.rb".into(), 2)])
            )
        );
        for stem in ["a", "b"] {
            let group = format!("RSpec[{stem}_spec%2Erb:1:1]");
            assert_eq!(
                callers(&db, "build_item", &format!("{group}#build_item")),
                (
                    BTreeSet::from([
                        (format!("{group}#it block"), "exact", 4),
                        (format!("{group}::RSpec[5:3]#it block"), "probable", 6),
                    ]),
                    BTreeSet::new()
                ),
            );
        }
    };
    assert_owners();
    write(dir.path(), "a_spec.rb", &format!("{fixture}# edited\n"));
    update_file(dir.path(), &db, "a_spec.rb").unwrap();
    assert_owners();
}

#[test]
fn classes_declared_inside_a_group_should_keep_their_lexical_namespace() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "nested_spec.rb",
        "module Domain\n  RSpec.describe Item do\n    context 'nested' do\n      class Fixture\n        def initialize = nil\n      end\n      it { Fixture.new }\n    end\n  end\nend\n",
    );
    let db = build(dir.path());
    assert_eq!(
        callers(&db, "initialize", "Domain::Fixture#initialize").0,
        edges(&[(
            "Domain::RSpec[nested_spec%2Erb:2:3]::RSpec[3:5]#it block",
            7
        )])
    );
}

#[test]
fn explicit_groups_should_reset_self_and_definition_mode() {
    let dir = tempfile::tempdir().unwrap();
    let source = [
        "module Domain",
        "  module_function",
        "  RSpec.fdescribe Item do",
        "    def helper = nil",
        "    it { helper }",
        "  end",
        "  def register",
        "    RSpec.describe Item do",
        "      def helper = nil",
        "      it { helper }",
        "    end",
        "  end",
        "end",
    ]
    .join("\n");
    write(dir.path(), "domain_spec.rb", &source);
    let db = build(dir.path());
    for (line, column, example) in [(3, 3, 5), (8, 5, 10)] {
        let group = format!("Domain::RSpec[domain_spec%2Erb:{line}:{column}]");
        assert_eq!(
            callers(&db, "helper", &format!("{group}#helper")),
            (
                edges(&[(&format!("{group}#it block"), example)]),
                BTreeSet::new()
            )
        );
    }
}

#[test]
fn receiverless_group_calls_should_stay_within_the_group_class_body() {
    let source = [
        "RSpec.describe Item do",
        "  def self.configure",
        "    context 'opaque' do",
        "      it { helper }",
        "    end",
        "    it { helper }",
        "  end",
        "end",
    ]
    .join("\n");
    let rows = pixel_graph::extract::extract_file("domain_spec.rb", source.as_bytes()).unwrap();
    assert_eq!(
        rows.symbols
            .iter()
            .filter(|s| s.qualified.contains("RSpec["))
            .map(|s| s.qualified.as_str())
            .collect::<Vec<_>>(),
        [
            "RSpec[domain_spec%2Erb:1:1]",
            "RSpec[domain_spec%2Erb:1:1].configure",
        ]
    );
}

#[test]
fn named_memoized_helpers_should_belong_only_to_their_group_and_its_children() {
    let dir = tempfile::tempdir().unwrap();
    let spec = "describe 'first' do
  let(:user) { build(:user) }
  let!(:account) { user }
  subject(:record) { account }
  it { expect(user).to be_valid }
  context 'child' do
    it { record }
  end
end
describe 'sibling' do
  it { user }
end
";
    let path = "memo_spec.rb";
    write(dir.path(), path, spec);
    let db = build(dir.path());
    let owner = "RSpec[memo_spec%2Erb:1:1]";
    let check = || {
        assert_eq!(
            callers(&db, "user", &format!("{owner}#user")),
            (
                BTreeSet::from([
                    (format!("{owner}#account"), "exact", 3),
                    (format!("{owner}#it block"), "exact", 5),
                ]),
                BTreeSet::from([(path.into(), 11)])
            ),
        );
        assert_eq!(
            callers(&db, "account", &format!("{owner}#account")),
            (
                BTreeSet::from([(format!("{owner}#record"), "exact", 4)]),
                BTreeSet::new()
            )
        );
        assert_eq!(
            callers(&db, "record", &format!("{owner}#record")),
            (
                BTreeSet::from([(format!("{owner}::RSpec[6:3]#it block"), "probable", 7)]),
                BTreeSet::new()
            )
        );
    };
    check();
    write(
        dir.path(),
        "other_spec.rb",
        "RSpec.describe Other do\n  let(:user) { nil }\nend\n",
    );
    update_file(dir.path(), &db, "other_spec.rb").unwrap();
    check();
}

#[test]
fn invalid_memoized_declarations_should_leave_calls_unresolved() {
    let dir = tempfile::tempdir().unwrap();
    let path = "invalid_spec.rb";
    write(
        dir.path(),
        path,
        "RSpec.describe do
  let(:account, extra: true) { nil }
  subject!(:to_s) { nil }
  it { account; to_s }
end
",
    );
    let db = build(dir.path());
    let store = GraphStore::open(&db).unwrap();
    for name in ["account", "to_s"] {
        assert_eq!(store.symbols_by_name(name, None, 10).unwrap().len(), 0);
        assert_eq!(
            callers(&db, name, &format!("RSpec[invalid_spec%2Erb:1:1]#{name}")),
            (BTreeSet::new(), BTreeSet::from([(path.into(), 4)])),
        );
    }
}
