// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Methods Ruby and Rails generate from a declaration (`attr_*`,
//! `alias_method`, `alias`, `delegate`, `scope`) are symbols of their owner,
//! spanning the declaration, and calls reach them like any `def`.

use std::fs;
use std::path::Path;

use pixel_graph::build::{build_graph, update_file};
use pixel_graph::extract::extract_file;
use pixel_graph::store::SymbolKind;
use pixel_graph::{EdgeKind, GraphStore, Tier};

const ACCOUNT: &str = "\
module Admin
  class Account
    attr_reader :token
    attr_writer :secret
    attr_accessor :name, \"email\"
    attr_reader(*FIELDS)
    attr_reader :\"dyn_#{x}\"
    attr_reader :status
    alias_method :label, :name
    alias title name
    alias $old_global $new_global
    delegate :street, :city, to: :address
    delegate :email, to: :owner, prefix: true
    delegate :zip, to: :address, prefix: :home
    delegate :currency, to: :@config
    delegate :size, to: :class
    delegate :x, to: :address, prefix: some_prefix
    scope :active, -> { where(active: true) }

    class << self
      attr_accessor :registry
    end

    def status
      @status || :new
    end

    def address; end
    def owner; end

    def rename(value)
      self.name = value
      self.secret = value
      self.token = value
      name
      label
      self.class.registry
    end

    def bump
      self.name += \"!\"
    end
  end
end
";

/// `(qualified, start_line, end_line)` of every method the file defines.
fn methods(source: &str) -> Vec<(String, u32, u32)> {
    let fx = extract_file("app/models/admin/account.rb", source.as_bytes()).unwrap();
    fx.symbols
        .iter()
        .filter(|s| s.kind == pixel_graph::SymbolKind::Method)
        .map(|s| (s.qualified.clone(), s.start_line, s.end_line))
        .collect()
}

#[test]
fn ruby_declarations_should_generate_methods_of_their_owner_at_the_declaring_line() {
    let got = methods(ACCOUNT);
    let at = |q: &str| -> Vec<(u32, u32)> {
        got.iter()
            .filter(|(name, _, _)| name == q)
            .map(|(_, start, end)| (*start, *end))
            .collect()
    };
    for (qualified, line) in [
        ("Admin::Account#token", 3),
        ("Admin::Account#secret=", 4),
        ("Admin::Account#name", 5),
        ("Admin::Account#name=", 5),
        ("Admin::Account#email", 5),
        ("Admin::Account#email=", 5),
        ("Admin::Account#label", 9),
        ("Admin::Account#title", 10),
        ("Admin::Account#street", 12),
        ("Admin::Account#city", 12),
        ("Admin::Account#owner_email", 13),
        ("Admin::Account#home_zip", 14),
        ("Admin::Account#currency", 15),
        ("Admin::Account#size", 16),
        ("Admin::Account.active", 18),
        ("Admin::Account.registry", 21),
        ("Admin::Account.registry=", 21),
    ] {
        assert_eq!(at(qualified), [(line, line)], "{qualified}");
    }
    // Reader-only and writer-only accessors define one side.
    assert_eq!(at("Admin::Account#token="), []);
    assert_eq!(at("Admin::Account#secret"), []);
    // The explicit `def status` overrides the generated reader; one symbol.
    assert_eq!(at("Admin::Account#status"), [(24, 26)]);
    // Dynamic names, a global alias and a dynamic prefix define nothing the
    // extractor can name; nothing is guessed in their place.
    for absent in [
        "Admin::Account#FIELDS",
        "Admin::Account#dyn_",
        "Admin::Account#$old_global",
        "Admin::Account#x",
        "Admin::Account#some_prefix_x",
        "Admin::Account#registry",
        "Admin::Account#street=",
        "Admin::Account#active",
    ] {
        assert!(
            !got.iter().any(|(q, _, _)| q.starts_with(absent)),
            "{absent} in {got:#?}"
        );
    }
}

#[test]
fn ruby_declarations_outside_an_owner_body_should_generate_nothing() {
    let source = "attr_reader :top\ndef helper\n  attr_reader :inside_def\nend\nclass Box\n  def build\n    delegate :a, to: :b\n  end\nend\n";
    let got = methods(source);
    assert_eq!(
        got.iter().map(|(q, _, _)| q.as_str()).collect::<Vec<_>>(),
        ["Box#build"],
        "a declaration evaluated in a method or at the top level has no known owner"
    );
}

/// Each accessor of a multi-name declaration has its own signature, the
/// whole of its definition: outline, find-symbol and the change report show
/// `attr_accessor :email` for `email`, not the line that also declares
/// `name`. A literal delegate keeps shared options alongside its own name.
#[test]
fn ruby_accessors_should_each_carry_their_own_declaration_as_signature() {
    let fx = extract_file("app/models/admin/account.rb", ACCOUNT.as_bytes()).unwrap();
    let sig = |q: &str| {
        let s = fx
            .symbols
            .iter()
            .find(|s| s.qualified == q)
            .unwrap_or_else(|| panic!("{q} not extracted"));
        (s.sig.as_str(), s.sig_is_definition)
    };
    for (qualified, expected) in [
        ("Admin::Account#token", "attr_reader :token"),
        ("Admin::Account#secret=", "attr_writer :secret"),
        ("Admin::Account#name", "attr_accessor :name"),
        ("Admin::Account#name=", "attr_accessor :name"),
        ("Admin::Account#email", "attr_accessor :email"),
        ("Admin::Account#email=", "attr_accessor :email"),
        ("Admin::Account.registry=", "attr_accessor :registry"),
    ] {
        assert_eq!(sig(qualified), (expected, true), "{qualified}");
    }
    assert_eq!(
        sig("Admin::Account#city"),
        ("delegate :city, to: :address", true)
    );
    assert_eq!(sig("Admin::Account#status"), ("def status", false));
}

/// An accessor's signature carries its visibility, from a section word, an
/// inline `private attr_reader` or a later `private :name`: a private reader
/// breaks its outside callers, so the change report must see it change.
#[test]
fn ruby_accessor_signatures_should_carry_their_visibility() {
    let source = "\
class Box
  attr_reader :open
  private attr_reader :inline
  protected attr_writer :guarded
  attr_reader :later
  private :later
  included do
    private
    attr_reader :in_block
  end
  attr_reader :after_block
  private
  attr_accessor :hidden
  public
  attr_reader :shown
end
";
    let fx = extract_file("app/box.rb", source.as_bytes()).unwrap();
    let sigs: Vec<_> = fx
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Method)
        .map(|s| (s.qualified.as_str(), s.sig.as_str(), s.sig_is_definition))
        .collect();
    assert_eq!(
        sigs,
        [
            ("Box#open", "attr_reader :open", true),
            ("Box#inline", "private attr_reader :inline", true),
            ("Box#guarded=", "protected attr_writer :guarded", true),
            ("Box#later", "private attr_reader :later", true),
            ("Box#in_block", "private attr_reader :in_block", false),
            ("Box#after_block", "attr_reader :after_block", true),
            ("Box#hidden", "private attr_accessor :hidden", true),
            ("Box#hidden=", "private attr_accessor :hidden", true),
            ("Box#shown", "attr_reader :shown", true),
        ]
    );
}

fn edges_into(store: &GraphStore, uid: &str, kind: EdgeKind) -> Vec<(String, Tier)> {
    let target = store
        .symbol_by_uid(uid)
        .unwrap()
        .unwrap_or_else(|| panic!("{uid} missing"));
    let mut sources: Vec<(String, Tier)> = store
        .edges_to(target.id, Some(kind))
        .unwrap()
        .into_iter()
        .map(|edge| {
            let src: String = store
                .conn()
                .query_row(
                    "SELECT qualified FROM symbols WHERE id = ?1",
                    [edge.src_id],
                    |r| r.get(0),
                )
                .unwrap();
            (src, edge.tier)
        })
        .collect();
    sources.sort_by(|a, b| a.0.cmp(&b.0));
    sources
}

fn assert_navigation(root: &Path) {
    let store = GraphStore::open(&root.join("graph.db")).unwrap();
    let uid = |q: &str| format!("app/models/admin/account.rb#{q}#method");
    // Writer and reader are distinct targets: `self.name = v` reaches the
    // writer, the bare `name` the reader, `self.name += v` both.
    assert_eq!(
        edges_into(&store, &uid("Admin::Account#name="), EdgeKind::Calls),
        [
            ("Admin::Account#bump".to_string(), Tier::Exact),
            ("Admin::Account#rename".to_string(), Tier::Exact)
        ]
    );
    assert_eq!(
        edges_into(&store, &uid("Admin::Account#name"), EdgeKind::Calls),
        [
            ("Admin::Account#bump".to_string(), Tier::Exact),
            ("Admin::Account#rename".to_string(), Tier::Exact)
        ]
    );
    assert_eq!(
        edges_into(&store, &uid("Admin::Account#secret="), EdgeKind::Calls),
        [("Admin::Account#rename".to_string(), Tier::Exact)]
    );
    // `self.token = v` has no writer to reach: the reader is not its target.
    assert_eq!(
        edges_into(&store, &uid("Admin::Account#token"), EdgeKind::Calls),
        []
    );
    // The alias is called, and references the method it copies.
    assert_eq!(
        edges_into(&store, &uid("Admin::Account#label"), EdgeKind::Calls),
        [("Admin::Account#rename".to_string(), Tier::Exact)]
    );
    assert_eq!(
        edges_into(&store, &uid("Admin::Account#name"), EdgeKind::References),
        [
            ("Admin::Account#label".to_string(), Tier::Probable),
            ("Admin::Account#title".to_string(), Tier::Probable)
        ]
    );
    // Delegators reference their own owner's `to:` method, never a method of
    // the same name elsewhere (`Billing::Account#owner`), and never the
    // delegate's own method, whose type is unknown.
    assert_eq!(
        edges_into(&store, &uid("Admin::Account#owner"), EdgeKind::References),
        [("Admin::Account#owner_email".to_string(), Tier::Probable)]
    );
    assert_eq!(
        edges_into(&store, &uid("Admin::Account#address"), EdgeKind::References),
        [
            ("Admin::Account#city".to_string(), Tier::Probable),
            ("Admin::Account#home_zip".to_string(), Tier::Probable),
            ("Admin::Account#street".to_string(), Tier::Probable)
        ]
    );
    assert_eq!(
        edges_into(
            &store,
            "app/models/billing/account.rb#Billing::Account#owner#method",
            EdgeKind::References
        ),
        []
    );
    assert_eq!(
        edges_into(
            &store,
            "app/models/billing/account.rb#Billing::Account#name#method",
            EdgeKind::Calls
        ),
        [],
        "a same-tail owner in another namespace is never the target"
    );
    // The scope's lambda body belongs to the generated class method.
    let scope = store
        .symbol_by_uid(&uid("Admin::Account.active"))
        .unwrap()
        .unwrap();
    let unresolved: Vec<String> = store
        .conn()
        .prepare("SELECT name FROM unresolved_calls WHERE enclosing_symbol_id = ?1 ORDER BY name")
        .unwrap()
        .query_map([scope.id], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(unresolved, ["where"]);
}

#[test]
fn ruby_incomplete_alias_should_preserve_the_previous_edge_in_full_and_incremental_builds() {
    let root = tempfile::tempdir().unwrap();
    let path = "model.rb";
    let source = [
        "class Model",
        "  def target; end",
        "  alias first :target",
        "  alias second; nil",
        "end",
        "",
    ]
    .join("\n");
    fs::write(root.path().join(path), &source).unwrap();
    let db = root.path().join("graph.db");
    let assert_alias = || {
        let store = GraphStore::open_read_only(&db).unwrap();
        assert_eq!(
            edges_into(&store, "model.rb#Model#target#method", EdgeKind::References),
            [("Model#first".to_string(), Tier::Probable)]
        );
        assert_eq!(store.symbols_by_name("second", None, 10).unwrap().len(), 0);
        let unresolved: i64 = store
            .conn()
            .query_row(
                "SELECT count(*) FROM unresolved_calls WHERE name = 'second'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unresolved, 0, "the incomplete alias is not a call either");
    };
    build_graph(root.path(), &db).unwrap();
    assert_alias();
    fs::write(root.path().join(path), format!("# editing\n{source}")).unwrap();
    update_file(root.path(), &db, path).unwrap();
    assert_alias();
}

#[test]
fn ruby_generated_methods_should_be_navigable_after_full_and_incremental_builds() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("app/models/admin")).unwrap();
    fs::create_dir_all(root.path().join("app/models/billing")).unwrap();
    fs::write(root.path().join("app/models/admin/account.rb"), ACCOUNT).unwrap();
    fs::write(
        root.path().join("app/models/billing/account.rb"),
        "module Billing\n  class Account\n    attr_accessor :name\n    def owner; end\n  end\nend\n",
    )
    .unwrap();
    let db = root.path().join("graph.db");
    build_graph(root.path(), &db).unwrap();
    assert_navigation(root.path());

    // Re-extracting the declaring file through the incremental path stores
    // the same generated methods and edges.
    fs::write(
        root.path().join("app/models/admin/account.rb"),
        format!("{ACCOUNT}\n"),
    )
    .unwrap();
    update_file(root.path(), &db, "app/models/admin/account.rb").unwrap();
    assert_navigation(root.path());

    // A competing same-name definition elsewhere leaves the owner-relative
    // targets in place.
    fs::write(
        root.path().join("app/models/other.rb"),
        "class Other\n  attr_accessor :name\n  def owner; end\n  def address; end\nend\n",
    )
    .unwrap();
    update_file(root.path(), &db, "app/models/other.rb").unwrap();
    assert_navigation(root.path());
}

#[test]
fn ruby_quoted_symbols_should_name_methods_and_overridden_declarations_forward_nothing() {
    let source = "class Card
  attr_reader :\"display_name\"
  alias :\"label\" :\"display_name\"
  alias_method :title, :display_name
  alias_method :title, :label
  alias_method :heading, :display_name
  def heading
  end
  def footer
  end
  attr_reader :footer
  alias_method :\"quoted_alias\", :\"display_name\"
  delegate :\"quoted_delegate\", to: :\"quoted_target\", prefix: :\"quoted_prefix\"
  scope :\"quoted_scope\", -> { where(active: true) }
end
";
    let fx = extract_file("app/models/card.rb", source.as_bytes()).unwrap();
    let mut qualified: Vec<&str> = fx
        .symbols
        .iter()
        .filter(|s| s.kind == pixel_graph::SymbolKind::Method)
        .map(|s| s.qualified.as_str())
        .collect();
    qualified.sort_unstable();
    assert_eq!(
        qualified,
        [
            "Card#display_name",
            "Card#footer",
            "Card#heading",
            "Card#label",
            "Card#quoted_alias",
            "Card#quoted_prefix_quoted_delegate",
            "Card#title",
            "Card.quoted_scope",
        ]
    );
    // Ruby keeps the last definition in source order: the `def heading`
    // after its alias, the `attr_reader :footer` after its `def`.
    let span = |q: &str| -> Vec<(u32, u32)> {
        fx.symbols
            .iter()
            .filter(|s| s.qualified == q)
            .map(|s| (s.start_line, s.end_line))
            .collect()
    };
    assert_eq!(span("Card#heading"), [(7, 8)]);
    assert_eq!(span("Card#footer"), [(11, 11)]);
    // The later `alias_method :title` and the `def heading` win: the first
    // `title` alias and the `heading` alias leave no reference behind.
    let mut forwards: Vec<(String, Option<String>)> = fx
        .references
        .iter()
        .map(|r| {
            (
                r.name.clone(),
                r.enclosing_index.map(|i| fx.symbols[i].qualified.clone()),
            )
        })
        .collect();
    forwards.sort();
    assert_eq!(
        forwards,
        [
            ("display_name".to_string(), Some("Card#label".to_string())),
            (
                "display_name".to_string(),
                Some("Card#quoted_alias".to_string())
            ),
            ("label".to_string(), Some("Card#title".to_string())),
            (
                "quoted_target".to_string(),
                Some("Card#quoted_prefix_quoted_delegate".to_string())
            ),
        ]
    );
}

#[test]
fn delegate_signatures_require_complete_literal_options() {
    for declaration in [
        "delegate :email, to: :user, allow_nil:".to_string(),
        "delegate :email, to: :user, **options".into(),
        "delegate :email, *others, to: :user".into(),
        "delegate :email, to: target".into(),
        "delegate :email, to: :user if enabled?".into(),
        "delegate :email, to: :user, other: true".into(),
        format!("delegate :email, to: :{}", "x".repeat(200)),
    ] {
        let source = format!("class Account\n  {declaration}\nend\n");
        let fx = extract_file("account.rb", source.as_bytes()).unwrap();
        let method = fx
            .symbols
            .iter()
            .find(|s| s.qualified == "Account#email")
            .unwrap();
        assert!(!method.sig_is_definition, "{declaration}");
    }
}

#[test]
fn delegate_options_written_as_shorthand_should_not_stop_generation() {
    // Ruby 3.1 `key:` shorthand passes the local variable `key`: a valueless
    // `allow_nil:` is still an option, a valueless `to:` a dynamic target and
    // a valueless `prefix:` a dynamic prefix.
    let source = "class Box
  delegate(:width, to: :frame, allow_nil:)
  delegate(:height, to:)
  delegate(:depth, to: :frame, prefix:)
end
";
    let fx = extract_file("app/models/box.rb", source.as_bytes()).unwrap();
    let methods: Vec<&str> = fx
        .symbols
        .iter()
        .filter(|s| s.kind == pixel_graph::SymbolKind::Method)
        .map(|s| s.qualified.as_str())
        .collect();
    assert_eq!(methods, ["Box#width", "Box#height"]);
    let forwards: Vec<(String, Option<String>)> = fx
        .references
        .iter()
        .map(|r| {
            (
                r.name.clone(),
                r.enclosing_index.map(|i| fx.symbols[i].qualified.clone()),
            )
        })
        .collect();
    assert_eq!(
        forwards,
        [("frame".to_string(), Some("Box#width".to_string()))]
    );
}
