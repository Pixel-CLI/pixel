// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! The Ruby source switch (`PIXEL_GRAPH_SOURCE_RUBY=hybrid`) on the Ruby
//! fixture (`mvp_adapter_ruby.rs`): what the graph holds with it on and
//! off, through the full build and through an incremental update.

use std::fs;
use std::path::{Path, PathBuf};

use mvp_model::Graph;
use pixel_graph::GraphStore;
use pixel_graph::build::{build_graph_sources, update_file};
use pixel_graph::mvp_adapter::ruby_switch::{
    RUBY_GENERATION_KEY, RUBY_MVP_UNAVAILABLE, RUBY_SOURCE_KEY, RubySource, hybrid_source,
};
use pixel_graph::mvp_adapter::{RustSource, refresh};

/// The fixture, built with `ruby` as the Ruby source.
fn built(ruby: RubySource) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    crate::mvp_adapter_ruby::fixture(&root);
    let db = root.join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph_sources(&root, &db, RustSource::Mvp, ruby).unwrap();
    (dir, root, db)
}

fn rows(db: &Path, sql: &str) -> Vec<String> {
    let store = GraphStore::open(db).unwrap();
    let mut stmt = store.conn().prepare(sql).unwrap();
    let mut out: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    out.sort();
    out
}

/// `caller -> callee @line tier` of every edge, by qualified name.
fn edges(db: &Path) -> Vec<String> {
    rows(
        db,
        "SELECT a.qualified || ' -> ' || b.qualified || ' @' || e.site_line || ' ' || e.kind
                || ' ' || e.tier || ' ' || COALESCE(e.receiver, '-') || ' ' || COALESCE(e.callee, '-')
           FROM edges e JOIN symbols a ON a.id = e.src_id JOIN symbols b ON b.id = e.dst_id",
    )
}

/// Every row a resolution decision writes, the tables a graph holds and
/// its sources: what "the same graph" means here.
fn decisions(db: &Path) -> Vec<String> {
    let mut out = edges(db);
    out.extend(rows(
        db,
        "SELECT f.path || ' ' || u.name || ' ' || COALESCE(s.qualified, '-') || ' @' || u.site_line
                || ' ' || COALESCE(u.receiver, '-') || ' ' || u.kind
           FROM unresolved_calls u JOIN files f ON f.id = u.file_id
           LEFT JOIN symbols s ON s.id = u.enclosing_symbol_id",
    ));
    out.extend(rows(
        db,
        "SELECT 'table ' || name FROM sqlite_master WHERE type = 'table'",
    ));
    out.extend(rows(
        db,
        "SELECT key || '=' || value FROM meta WHERE key LIKE 'graph_source%'",
    ));
    out
}

#[test]
fn the_hybrid_drops_the_guess_pixel_mvp_disproves_and_keeps_every_other_edge() {
    let (_dir, _root, own) = built(RubySource::V1);
    let (_dir2, _root2, merged) = built(RubySource::Hybrid);
    let (_dir3, _root3, default) = built(RubySource::parse(None));
    assert_eq!(decisions(&default), decisions(&merged));
    let before = edges(&own);
    let after = edges(&merged);
    let gone: Vec<&String> = before.iter().filter(|e| !after.contains(e)).collect();
    let new: Vec<&String> = after.iter().filter(|e| !before.contains(e)).collect();
    // Only `title`, which pixel-mvp proves is Card's own `attr_accessor`
    // reader, loses this resolver's guess; nothing is added.
    assert_eq!(
        gone,
        vec!["Card#label -> Book#title @8 calls probable - title"],
        "{after:#?}"
    );
    assert!(new.is_empty(), "{new:?}");
    // The edges pixel-mvp abstains on stay, in the tier this resolver gave
    // them: a parameter's `save`, a Ruby `sort` into JavaScript; and the
    // mixed-language edge the other way, JavaScript into Ruby.
    for kept in [
        "Card#store -> Book#save @20 calls probable item save",
        "CardsController#index -> sort @3 calls probable - sort",
        "run -> Card#compute @5 calls probable - compute",
    ] {
        assert!(after.contains(&kept.to_string()), "{kept} in {after:#?}");
    }
    // The site stays unresolved, so `impact`'s lower bound counts it.
    let open = rows(
        &merged,
        "SELECT u.name || ' @' || u.site_line FROM unresolved_calls u
           JOIN files f ON f.id = u.file_id WHERE f.path = 'app/models/card.rb'",
    );
    assert!(open.contains(&"title @8".to_string()), "{open:?}");
    let store = GraphStore::open(&merged).unwrap();
    assert_eq!(
        store.meta_get(RUBY_SOURCE_KEY).unwrap(),
        Some(hybrid_source())
    );
}

#[test]
fn with_the_switch_off_the_graph_is_the_one_this_resolver_writes_alone() {
    let (_dir, root, own) = built(RubySource::V1);
    let store = GraphStore::open(&own).unwrap();
    assert_eq!(store.meta_get(RUBY_SOURCE_KEY).unwrap(), None);
    drop(store);
    let tables = rows(&own, "SELECT name FROM sqlite_master WHERE type = 'table'");
    assert!(
        !tables.iter().any(|t| t.starts_with("ruby_hybrid")),
        "{tables:?}"
    );
    // A merged graph rebuilt with the switch off is that graph again, row
    // for row: no side table, no source key, no edge of the merge.
    let merged = root.join(".pixel/merged.db");
    build_graph_sources(&root, &merged, RustSource::Mvp, RubySource::Hybrid).unwrap();
    assert_ne!(decisions(&merged), decisions(&own));
    build_graph_sources(&root, &merged, RustSource::Mvp, RubySource::V1).unwrap();
    assert_eq!(decisions(&merged), decisions(&own));
}

#[test]
fn an_incremental_update_of_a_merged_graph_stores_what_a_full_build_stores() {
    let (_dir, root, db) = built(RubySource::Hybrid);
    // Card loses its `attr_accessor *FIELDS`: pixel-mvp no longer proves a
    // `title` of Card, so this resolver's own edge must come back (the
    // merge is undone before the update, not stacked on it). Book gains a
    // `pack`, a competing definition for the edge both agree on.
    let card = fs::read_to_string(root.join("app/models/card.rb")).unwrap();
    fs::write(
        root.join("app/models/card.rb"),
        card.replace("  attr_accessor *FIELDS\n", "  attr_writer :title\n"),
    )
    .unwrap();
    let book = fs::read_to_string(root.join("app/models/book.rb")).unwrap();
    fs::write(
        root.join("app/models/book.rb"),
        book.replace("  def save\n", "  def pack\n    1\n  end\n\n  def save\n"),
    )
    .unwrap();
    for rel in ["app/models/card.rb", "app/models/book.rb"] {
        update_file(&root, &db, rel).unwrap();
    }
    let reference = root.join(".pixel/reference.db");
    build_graph_sources(&root, &reference, RustSource::Mvp, RubySource::Hybrid).unwrap();
    assert_eq!(decisions(&db), decisions(&reference));
    // And the undo held nothing back: a second update with no change to
    // the merge leaves the graph as it was.
    update_file(&root, &db, "app/models/tag.rb").unwrap();
    assert_eq!(decisions(&db), decisions(&reference));
}

#[test]
fn outside_a_git_work_tree_the_switch_keeps_this_resolver_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("app")).unwrap();
    fs::write(
        root.join("app/a.rb"),
        "class A\n  def f\n    g\n  end\n\n  def g\n  end\nend\n",
    )
    .unwrap();
    let db = root.join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph_sources(&root, &db, RustSource::Mvp, RubySource::Hybrid).unwrap();
    let own = root.join(".pixel/own.db");
    build_graph_sources(&root, &own, RustSource::Mvp, RubySource::V1).unwrap();
    let store = GraphStore::open(&db).unwrap();
    assert_eq!(
        store.meta_get(RUBY_SOURCE_KEY).unwrap().as_deref(),
        Some(RUBY_MVP_UNAVAILABLE)
    );
    assert_eq!(edges(&db), edges(&own));
}

#[test]
fn the_default_uses_ruby_proofs_and_keeps_the_explicit_v1_comparison() {
    assert_eq!(RubySource::parse(Some("hybrid")), RubySource::Hybrid);
    assert_eq!(RubySource::parse(Some(" hybrid\n")), RubySource::Hybrid);
    assert_eq!(RubySource::parse(None), RubySource::Hybrid);
    assert_eq!(RubySource::parse(Some("v1")), RubySource::V1);
    assert_eq!(RubySource::parse(Some("Hybrid")), RubySource::V1);
}

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// Two controllers, committed and built with the switch on: `params_for`
/// is inherited from another file, this resolver links it `probable`,
/// pixel-mvp proves it, and the merge raises it to `exact`.
fn controllers() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write(
        &root,
        "app/controllers/base_controller.rb",
        "class BaseController\n  def params_for\n    1\n  end\nend\n",
    );
    write(
        &root,
        "app/controllers/decks_controller.rb",
        "class DecksController < BaseController\n  def index\n    params_for\n  end\nend\n",
    );
    write(&root, ".gitignore", ".pixel/\n");
    crate::mvp_adapter::git(&root, &["init", "-q"]);
    crate::mvp_adapter::git(&root, &["add", "-A"]);
    crate::mvp_adapter::git(&root, &["commit", "-qm", "fixture"]);
    let db = root.join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph_sources(&root, &db, RustSource::Mvp, RubySource::Hybrid).unwrap();
    (dir, root, db)
}

fn calls(db: &Path) -> Vec<String> {
    edges(db)
        .into_iter()
        .filter(|e| e.contains(" calls "))
        .collect()
}

/// What a full build of the tree as it stands writes, beside `db`.
fn reference(root: &Path) -> PathBuf {
    let reference = root.join(".pixel/reference.db");
    let _ = fs::remove_file(&reference);
    build_graph_sources(root, &reference, RustSource::Mvp, RubySource::Hybrid).unwrap();
    reference
}

#[test]
fn an_update_that_redefines_a_target_moves_the_edges_of_the_files_calling_it() {
    // BaseController gains a method above `params_for`: its symbols are
    // numbered anew, and DecksController's proven edge must follow, though
    // nothing in decks_controller.rb changed.
    let (_dir, root, db) = controllers();
    write(
        &root,
        "app/controllers/base_controller.rb",
        "class BaseController\n  def first\n  end\n\n  def params_for\n    1\n  end\nend\n",
    );
    update_file(&root, &db, "app/controllers/base_controller.rb").unwrap();
    assert_eq!(
        calls(&db),
        vec!["DecksController#index -> BaseController#params_for @3 calls exact - params_for"]
    );
    assert_eq!(decisions(&db), decisions(&reference(&root)));
}

#[test]
fn an_update_that_moves_this_resolvers_rows_in_another_file_merges_that_file_again() {
    // This resolver guessed Book#title for Card#label's `title`, which
    // pixel-mvp disproves: the merge took the guess out and left the site
    // unresolved. Book's `title` becomes `name`, so this resolver's own
    // rows at Card's site move (its guess is demoted), while pixel-mvp's
    // answer there does not: only the rows this resolver moved say Card's
    // merge must be planned again.
    let (_dir, root, db) = built(RubySource::Hybrid);
    let book = fs::read_to_string(root.join("app/models/book.rb")).unwrap();
    fs::write(
        root.join("app/models/book.rb"),
        book.replace("def title", "def name"),
    )
    .unwrap();
    update_file(&root, &db, "app/models/book.rb").unwrap();
    assert_eq!(decisions(&db), decisions(&reference(&root)));
}

#[test]
fn an_update_that_renumbers_a_target_moves_an_edge_only_pixel_mvp_proves() {
    // `x.bar` names two methods; this resolver leaves the site
    // unresolved, pixel-mvp proves Foo#bar from `x = Foo.new`. Foo gains
    // a method above `bar`: this graph numbers Foo's symbols anew while
    // nothing it reads at Svc's site moves, so only pixel-mvp's answer
    // says Svc's merge must be planned again.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write(
        &root,
        "app/models/foo.rb",
        "class Foo\n  def bar\n    1\n  end\nend\n",
    );
    write(
        &root,
        "app/models/baz.rb",
        "class Baz\n  def bar\n    2\n  end\nend\n",
    );
    write(
        &root,
        "app/services/svc.rb",
        "class Svc\n  def run\n    x = Foo.new\n    x.bar\n  end\nend\n",
    );
    write(&root, ".gitignore", ".pixel/\n");
    crate::mvp_adapter::git(&root, &["init", "-q"]);
    crate::mvp_adapter::git(&root, &["add", "-A"]);
    crate::mvp_adapter::git(&root, &["commit", "-qm", "fixture"]);
    let db = root.join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph_sources(&root, &db, RustSource::Mvp, RubySource::Hybrid).unwrap();
    assert_eq!(calls(&db), vec!["Svc#run -> Foo#bar @4 calls exact x bar"]);
    write(
        &root,
        "app/models/foo.rb",
        "class Foo\n  def first\n  end\n\n  def bar\n    1\n  end\nend\n",
    );
    update_file(&root, &db, "app/models/foo.rb").unwrap();
    assert_eq!(calls(&db), vec!["Svc#run -> Foo#bar @4 calls exact x bar"]);
    assert_eq!(decisions(&db), decisions(&reference(&root)));
}

#[test]
fn an_index_refreshed_without_the_graph_makes_the_next_update_merge_every_file() {
    // A run refreshed pixel-mvp's index, then its graph update did not
    // commit: the index holds a generation the graph was not merged
    // against, and what changed between the two is in no delta the next
    // refresh reports. That update must merge every file again, or
    // DecksController would keep a proof pixel-mvp no longer makes.
    let (_dir, root, db) = controllers();
    write(
        &root,
        "config/initializers/patch.rb",
        "code = ENV[\"X\"]\nBaseController.class_eval(code)\n",
    );
    refresh(&root, &root.join(".pixel")).unwrap();
    update_file(&root, &db, "config/initializers/patch.rb").unwrap();
    assert_eq!(
        calls(&db),
        vec!["DecksController#index -> BaseController#params_for @3 calls probable - params_for"]
    );
    assert_eq!(decisions(&db), decisions(&reference(&root)));
}

#[test]
fn a_merged_graph_names_the_generation_of_pixel_mvp_it_was_merged_against() {
    let (_dir, root, db) = controllers();
    let generation = || {
        refresh(&root, &root.join(".pixel"))
            .unwrap()
            .provenance()
            .unwrap()
            .generation
    };
    let recorded = |db: &Path| {
        GraphStore::open(db)
            .unwrap()
            .meta_get(RUBY_GENERATION_KEY)
            .unwrap()
    };
    assert_eq!(recorded(&db), Some(generation()));
    write(&root, "app/models/tag.rb", "class Tag\nend\n");
    update_file(&root, &db, "app/models/tag.rb").unwrap();
    assert_eq!(recorded(&db), Some(generation()));
    // A graph built with the switch off holds none.
    build_graph_sources(&root, &db, RustSource::Mvp, RubySource::V1).unwrap();
    assert_eq!(recorded(&db), None);
}

#[test]
fn an_update_elsewhere_that_makes_pixel_mvp_abstain_gives_the_site_back_to_this_resolver() {
    let (_dir, root, db) = controllers();
    assert_eq!(
        calls(&db),
        vec!["DecksController#index -> BaseController#params_for @3 calls exact - params_for"]
    );
    // A third file evaluates code it cannot read into BaseController:
    // pixel-mvp abstains on `params_for` now, while nothing this resolver
    // reads at that site changed. The update must hand the site back to
    // this resolver's own `probable` edge, not keep the proof it lost.
    write(
        &root,
        "config/initializers/patch.rb",
        "code = ENV[\"X\"]\nBaseController.class_eval(code)\n",
    );
    update_file(&root, &db, "config/initializers/patch.rb").unwrap();
    assert_eq!(
        calls(&db),
        vec!["DecksController#index -> BaseController#params_for @3 calls probable - params_for"]
    );
    assert_eq!(decisions(&db), decisions(&reference(&root)));
}

#[test]
fn a_temporary_rust_index_cannot_back_a_ruby_hybrid_merge() {
    let (_dir, root, db) = built(RubySource::Hybrid);
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fx'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    let lib = "src/lib.rs";
    let source = "pub fn first() { second() }\npub fn second() {}\n";
    fs::write(root.join(lib), source).unwrap();
    build_graph_sources(&root, &db, RustSource::Mvp, RubySource::Hybrid).unwrap();
    let before = decisions(&db);
    let companion = root.join(".pixel/.pixel-mvp");
    fs::rename(&companion, root.join(".pixel/held")).unwrap();
    fs::write(&companion, "blocked").unwrap();
    fs::write(root.join(lib), format!("\n{source}")).unwrap();
    // The failed update must roll back both halves of a shared graph.
    assert!(update_file(&root, &db, lib).is_err());
    assert_eq!(decisions(&db), before);
    build_graph_sources(&root, &db, RustSource::Mvp, RubySource::Hybrid).unwrap();
    let store = GraphStore::open(&db).unwrap();
    assert!(pixel_graph::mvp_adapter::rust_is_walled(&store).unwrap());
    assert_eq!(
        store.meta_get(RUBY_SOURCE_KEY).unwrap().as_deref(),
        Some(RUBY_MVP_UNAVAILABLE)
    );
    assert_eq!(store.meta_get(RUBY_GENERATION_KEY).unwrap(), None);
    let reference = root.join(".pixel/reference.db");
    build_graph_sources(&root, &reference, RustSource::Mvp, RubySource::V1).unwrap();
    assert_eq!(edges(&db), edges(&reference));
    assert!(edges(&db).contains(&"Card#label -> Book#title @8 calls probable - title".to_owned()));
    assert_eq!(fs::read_to_string(&companion).unwrap(), "blocked");
}

#[test]
fn a_first_rust_save_without_cargo_shares_the_hybrid_generation() {
    use pixel_graph::mvp_adapter::RUST_GENERATION_KEY;

    let (_dir, root, db) = built(RubySource::Hybrid);
    let path = "lib.rs";
    fs::write(root.join(path), "fn start(){go()}\nfn go(){}").unwrap();
    update_file(&root, &db, path).unwrap();
    let reference = root.join(".pixel/mixed.db");
    build_graph_sources(&root, &reference, RustSource::Mvp, RubySource::Hybrid).unwrap();
    for graph in [&db, &reference] {
        let store = GraphStore::open(graph).unwrap();
        let ruby = store.meta_get(RUBY_GENERATION_KEY).unwrap();
        assert!(
            ruby.is_some(),
            "Ruby callers still need the persistent index"
        );
        assert_eq!(store.meta_get(RUST_GENERATION_KEY).unwrap(), ruby);
    }
    assert_eq!(decisions(&db), decisions(&reference));
}

#[test]
fn the_first_ruby_save_activates_the_default_without_indexing_unrelated_projects() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    crate::mvp_adapter::git(&root, &["init", "-q"]);
    write(&root, "entry.py", "def initial(): return 1\n");
    let db = root.join(".pixel/graph.db");
    build_graph_sources(&root, &db, RustSource::Mvp, RubySource::parse(None)).unwrap();
    assert!(!root.join(".pixel/.pixel-mvp").exists());
    write(&root, "entry.py", "def initial(): return 2\n");
    update_file(&root, &db, "entry.py").unwrap();
    assert!(!root.join(".pixel/.pixel-mvp").exists());

    let caller = "app/models/post.rb";
    write(
        &root,
        caller,
        "class Post\n  def show\n    title\n  end\nend\n",
    );
    update_file(&root, &db, caller).unwrap();
    let store = GraphStore::open(&db).unwrap();
    assert_eq!(
        store.meta_get(RUBY_SOURCE_KEY).unwrap(),
        Some(hybrid_source())
    );
    assert!(store.meta_get(RUBY_GENERATION_KEY).unwrap().is_some());
    drop(store);
    assert_eq!(decisions(&db), decisions(&reference(&root)));
}

#[test]
fn the_first_ruby_save_outside_git_keeps_the_native_rows() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let db = root.join(".pixel/graph.db");
    write(&root, "entry.py", "def initial(): return 1\n");
    build_graph_sources(&root, &db, RustSource::Mvp, RubySource::Hybrid).unwrap();
    write(
        &root,
        "post.rb",
        "class Post\n def run\n read\n end\n def read\n end\nend\n",
    );
    update_file(&root, &db, "post.rb").unwrap();
    assert_eq!(
        GraphStore::open(&db)
            .unwrap()
            .meta_get(RUBY_SOURCE_KEY)
            .unwrap()
            .as_deref(),
        Some(RUBY_MVP_UNAVAILABLE)
    );
    assert!(!calls(&db).is_empty());
    assert_eq!(decisions(&db), decisions(&reference(&root)));
}

#[test]
fn changing_a_binstub_to_ruby_also_activates_the_first_merge() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    crate::mvp_adapter::git(&root, &["init", "-q"]);
    let db = root.join(".pixel/graph.db");
    let script = "bin/launch";
    write(&root, script, "#!/bin/sh\necho ok\n");
    build_graph_sources(&root, &db, RustSource::Mvp, RubySource::parse(None)).unwrap();
    assert!(!root.join(".pixel/.pixel-mvp").exists());
    write(
        &root,
        script,
        "#!/usr/bin/env ruby\ndef launch\n  puts 'ok'\nend\nlaunch\n",
    );
    update_file(&root, &db, script).unwrap();
    assert_eq!(
        GraphStore::open(&db)
            .unwrap()
            .meta_get(RUBY_SOURCE_KEY)
            .unwrap(),
        Some(hybrid_source())
    );
    assert_eq!(decisions(&db), decisions(&reference(&root)));
}

#[test]
fn an_indexed_call_should_need_no_shadow_edge_and_recover_after_a_proof_is_withdrawn() {
    let (_dir, root, db) = controllers();
    let proven = || {
        assert_eq!(
            calls(&db),
            ["DecksController#index -> BaseController#params_for @3 calls exact - params_for"]
        );
        // A second, probable answer to this call used to be restored and
        // overwritten on every save, even in an unrelated file.
        assert_eq!(
            rows(
                &db,
                "SELECT op FROM ruby_hybrid_edges WHERE kind='calls' AND callee='params_for'"
            ),
            Vec::<String>::new(),
            "a unique indexed call must have just one stored decision"
        );
    };
    proven();
    let patch = "config/initializers/patch.rb";
    write(&root, patch, "BaseController.class_eval(ENV[\"X\"])\n");
    update_file(&root, &db, patch).unwrap();
    assert_eq!(
        calls(&db),
        ["DecksController#index -> BaseController#params_for @3 calls probable - params_for"]
    );
    assert_eq!(decisions(&db), decisions(&reference(&root)));
    write(&root, patch, "# patch removed\n");
    update_file(&root, &db, patch).unwrap();
    proven();
    assert_eq!(decisions(&db), decisions(&reference(&root)));
}

#[test]
fn a_paired_multiline_call_should_keep_its_offset_when_a_proof_returns() {
    let (_dir, root, db) = controllers();
    let path = "app/controllers/decks_controller.rb";
    let caller = "class DecksController < BaseController\n  def index\n    self\n      .params_for\n  end\nend\n";
    write(&root, path, caller);
    update_file(&root, &db, path).unwrap();
    // The statement starts on line 3, the method token on line 4.
    let offset = caller.find("params_for").unwrap();
    let check = |tier: &str| {
        assert_eq!(
            rows(
                &db,
                "SELECT d.qualified || ' ' || e.tier || ' ' || e.site_line || ' ' || e.site_byte FROM edges e JOIN symbols d ON d.id=e.dst_id WHERE e.callee='params_for'"
            ),
            [format!("BaseController#params_for {tier} 3 {offset}")]
        );
        assert!(
            rows(
                &db,
                "SELECT op FROM ruby_hybrid_edges WHERE callee='params_for'"
            )
            .is_empty(),
            "a unique split call should not need a second decision"
        );
        assert_eq!(decisions(&db), decisions(&reference(&root)));
    };
    check("exact");
    let patch = "config/initializers/patch.rb";
    write(&root, patch, "BaseController.class_eval(ENV[\"X\"])\n");
    update_file(&root, &db, patch).unwrap();
    check("probable");
    write(&root, patch, "# patch removed\n");
    update_file(&root, &db, patch).unwrap();
    check("exact");
}

#[test]
fn a_paired_external_target_should_keep_the_site_without_storing_a_disproven_guess() {
    let (_dir, root, db) = built(RubySource::Hybrid);
    // The index sees Card's generated accessor. There is no matching
    // graph symbol and guessing Book#title would mislead who-calls.
    let check = || {
        assert_eq!(
            rows(
                &db,
                "SELECT name FROM unresolved_calls WHERE name='title' AND site_line=8"
            ),
            ["title"]
        );
        assert!(rows(&db, "SELECT op FROM ruby_hybrid_edges WHERE callee='title'").is_empty());
    };
    check();
    let path = "app/models/card.rb";
    let body = fs::read_to_string(root.join(path)).unwrap();
    write(
        &root,
        path,
        &body.replace("attr_accessor *FIELDS", "# removed"),
    );
    update_file(&root, &db, path).unwrap();
    assert_eq!(decisions(&db), decisions(&reference(&root)));
    assert!(
        calls(&db)
            .iter()
            .any(|e| e.contains("Card#label -> Book#title @8 calls probable"))
    );
    write(&root, path, &body);
    update_file(&root, &db, path).unwrap();
    check();
    assert_eq!(decisions(&db), decisions(&reference(&root)));
}
