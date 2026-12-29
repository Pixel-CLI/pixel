// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! The Rust source switch (`PIXEL_GRAPH_SOURCE_RUST`, pixel-mvp unless
//! `v1`): on the adapter's
//! fixture (`mvp_adapter.rs`), what the graph holds with it on and off,
//! through the full build and through each incremental route that writes
//! rows (`update_file`, `apply_tree_delta`).

use std::fs;
use std::path::{Path, PathBuf};

use pixel_graph::build::{
    apply_tree_delta, build_graph, build_graph_from, tree_delta, update_file,
};
use pixel_graph::mvp_adapter::{
    GRAPH_SOURCE_KEY, RUST_GENERATION_KEY, RUST_TEMPORARY_KEY, RustSource, mvp_source, refresh,
};
use pixel_graph::{EdgeKind, GraphStore, Tier};

/// The fixture, built with `rust` as the Rust source.
fn built(rust: RustSource) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    crate::mvp_adapter::fixture(&root);
    let db = root.join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph_from(&root, &db, rust).unwrap();
    (dir, root, db)
}

fn id(store: &GraphStore, path: &str, qualified: &str) -> i64 {
    store
        .conn()
        .query_row(
            "SELECT s.id FROM symbols s JOIN files f ON f.id = s.file_id
              WHERE f.path = ?1 AND s.qualified = ?2",
            [path, qualified],
            |r| r.get(0),
        )
        .unwrap()
}

/// `(caller, callee, kind, tier, line)` of every edge, by symbol uid.
fn edges(db: &Path) -> Vec<String> {
    let store = GraphStore::open(db).unwrap();
    let mut stmt = store
        .conn()
        .prepare(
            "SELECT a.uid, b.uid, e.kind, e.tier, e.site_line, e.receiver, e.callee FROM edges e
               JOIN symbols a ON a.id = e.src_id JOIN symbols b ON b.id = e.dst_id",
        )
        .unwrap();
    let mut out: Vec<String> = stmt
        .query_map([], |r| {
            Ok(format!(
                "{} -> {} {} {} {} {:?} {:?}",
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, u32>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    out.sort();
    out
}

/// Every row a resolution decision writes: edges, unresolved rows, import
/// targets, and the source the graph records.
fn decisions(db: &Path) -> Vec<String> {
    let store = GraphStore::open(db).unwrap();
    let mut out = edges(db);
    for sql in [
        "SELECT f.path || ' ' || u.name || ' ' || COALESCE(s.uid, '-') || ' ' || u.site_line
                || ' ' || COALESCE(u.receiver, '-') || ' ' || u.kind
           FROM unresolved_calls u JOIN files f ON f.id = u.file_id
           LEFT JOIN symbols s ON s.id = u.enclosing_symbol_id",
        "SELECT f.path || ' ' || i.path || ' -> '
                || COALESCE(t.path, 'file ' || i.resolved_file_id, '-') FROM imports i
           JOIN files f ON f.id = i.file_id LEFT JOIN files t ON t.id = i.resolved_file_id",
        "SELECT key || '=' || value FROM meta WHERE key = 'graph_source'",
        "SELECT uid || ' unnamed ' || unnamed_calls FROM symbols WHERE unnamed_calls > 0",
    ] {
        let mut stmt = store.conn().prepare(sql).unwrap();
        let rows: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        out.extend(rows);
    }
    out.sort();
    out
}

/// Counts, from now on, every edge and `unresolved_calls` row written or
/// deleted in `db`, by the path of the file holding its site: triggers the
/// graph's own writes fire, whatever route writes them.
fn count_writes(db: &Path) {
    GraphStore::open(db)
        .unwrap()
        .conn()
        .execute_batch(
            "CREATE TABLE writes (path TEXT);
             CREATE TRIGGER e_in AFTER INSERT ON edges BEGIN INSERT INTO writes
               SELECT f.path FROM symbols s JOIN files f ON f.id = s.file_id WHERE s.id = NEW.src_id;
             END;
             CREATE TRIGGER e_out BEFORE DELETE ON edges BEGIN INSERT INTO writes
               SELECT f.path FROM symbols s JOIN files f ON f.id = s.file_id WHERE s.id = OLD.src_id;
             END;
             CREATE TRIGGER u_in AFTER INSERT ON unresolved_calls BEGIN INSERT INTO writes
               SELECT path FROM files WHERE id = NEW.file_id;
             END;
             CREATE TRIGGER u_out BEFORE DELETE ON unresolved_calls BEGIN INSERT INTO writes
               SELECT path FROM files WHERE id = OLD.file_id;
             END;",
        )
        .unwrap();
}

/// The files [`count_writes`] saw a row of written or deleted, sorted.
fn written(db: &Path) -> Vec<String> {
    let store = GraphStore::open(db).unwrap();
    let mut stmt = store
        .conn()
        .prepare("SELECT DISTINCT path FROM writes ORDER BY path")
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn with_the_switch_on_path_join_is_no_longer_linked_to_a_repo_join() {
    let (_dir, _root, db) = built(RustSource::Mvp);
    let store = GraphStore::open(&db).unwrap();
    let run = id(&store, "src/lib.rs", "run");
    let join = id(&store, "src/paths.rs", "join");
    let open = id(&store, "src/store.rs", "open");
    let from_run = store.edges_from(run, None).unwrap();
    assert!(from_run.iter().all(|e| e.dst_id != join), "{from_run:?}");
    // A proven call is exact, with the name the site wrote.
    assert!(
        from_run.iter().any(|e| e.dst_id == open
            && e.kind == EdgeKind::Calls
            && e.tier == Tier::Exact
            && e.site_line == 10),
        "{from_run:?}"
    );
    // The site is counted unresolved, not lost.
    let unresolved: u32 = store
        .conn()
        .query_row(
            "SELECT count(*) FROM unresolved_calls WHERE name = 'join' AND site_line = 9
               AND enclosing_symbol_id = ?1 AND receiver = '.p'",
            [run],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unresolved, 1);
    assert_eq!(
        store.meta_get(GRAPH_SOURCE_KEY).unwrap(),
        Some(mvp_source())
    );
}

#[test]
fn with_the_switch_on_no_call_crosses_between_rust_and_another_language() {
    let (_dir, _root, db) = built(RustSource::Mvp);
    let store = GraphStore::open(&db).unwrap();
    let crossing: Vec<(String, String)> = {
        let mut stmt = store
            .conn()
            .prepare(
                "SELECT a.uid, b.uid FROM edges e
                   JOIN symbols a ON a.id = e.src_id JOIN files fa ON fa.id = a.file_id
                   JOIN symbols b ON b.id = e.dst_id JOIN files fb ON fb.id = b.file_id
                  WHERE (fa.lang = 'rust') != (fb.lang = 'rust')",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    // Rust `.unwrap()` and `.count()` reached env.py's functions, and
    // env.py's `count` reached Rust's `helper`, by name alone.
    assert_eq!(crossing, Vec::<(String, String)>::new());

    // The control: this graph's own resolver links all three.
    let (_dir, _root, own) = built(RustSource::V1);
    let own_edges = edges(&own);
    for expected in [
        "src/lib.rs#first#function -> scripts/env.py#unwrap#function",
        "src/lib.rs#run#function -> scripts/env.py#count#function",
        "scripts/env.py#count#function -> src/util.rs#helper#function",
    ] {
        assert!(
            own_edges.iter().any(|e| e.starts_with(expected)),
            "precondition {expected}: {own_edges:#?}"
        );
    }
}

#[test]
fn with_the_switch_off_the_graph_is_this_resolvers_alone() {
    // `PIXEL_GRAPH_SOURCE_RUST=v1`: no source recorded, no pixel-mvp
    // state, the name-only edges included.
    let (_dir, root, db) = built(RustSource::V1);
    let store = GraphStore::open(&db).unwrap();
    assert_eq!(store.meta_get(GRAPH_SOURCE_KEY).unwrap(), None);
    assert!(!root.join(".pixel/.pixel-mvp").exists());
    let run = id(&store, "src/lib.rs", "run");
    let join = id(&store, "src/paths.rs", "join");
    assert!(
        store
            .edges_from(run, Some(EdgeKind::Calls))
            .unwrap()
            .iter()
            .any(|e| e.dst_id == join && e.tier == Tier::Probable)
    );
}

#[test]
fn with_the_switch_unset_a_rust_crate_takes_pixel_mvps_edges() {
    if std::env::var_os("PIXEL_GRAPH_SOURCE_RUST").is_some() {
        return;
    }
    let (_dir, root, db) = built(RustSource::Mvp);
    let unset = root.join(".pixel/unset.db");
    build_graph(&root, &unset).unwrap();
    assert_eq!(decisions(&unset), decisions(&db));
    assert_eq!(
        GraphStore::open(&unset)
            .unwrap()
            .meta_get(GRAPH_SOURCE_KEY)
            .unwrap(),
        Some(mvp_source())
    );
}

#[test]
fn the_switch_reads_v1_as_off_and_anything_else_as_on() {
    assert_eq!(RustSource::parse(Some("v1")), RustSource::V1);
    assert_eq!(RustSource::parse(Some(" v1\n")), RustSource::V1);
    assert_eq!(RustSource::parse(None), RustSource::Mvp);
    assert_eq!(RustSource::parse(Some("mvp")), RustSource::Mvp);
    assert_eq!(RustSource::parse(Some("V1")), RustSource::Mvp);
}

#[test]
fn an_incremental_update_with_the_switch_on_stores_what_a_full_build_stores() {
    let (_dir, root, db) = built(RustSource::Mvp);
    // `first` gains a call to `helper`; env.py gains a second call to it;
    // `paths.rs` gains a second `join` (a changed definition reconsiders
    // the edges to that name).
    let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        lib.replace("    v.unwrap()", "    v.unwrap() + helper() as u8"),
    )
    .unwrap();
    fs::write(
        root.join("scripts/env.py"),
        "def unwrap(value):\n    return value\n\n\ndef count():\n    return helper() + helper()\n",
    )
    .unwrap();
    fs::write(
        root.join("src/paths.rs"),
        "pub fn join(a: &str) -> String {\n    a.to_string()\n}\npub fn join_all() -> String {\n    join(\"x\")\n}\n",
    )
    .unwrap();
    for rel in ["src/lib.rs", "scripts/env.py"] {
        update_file(&root, &db, rel).unwrap();
    }
    // The third through the daemon's route, a tree delta, where this
    // process's switch is the default; `update_file` otherwise.
    match tree_delta(&root, &db).unwrap() {
        Some(delta) if std::env::var_os("PIXEL_GRAPH_SOURCE_RUST").is_none() => {
            assert_eq!(
                delta
                    .changed
                    .iter()
                    .map(|(rel, _)| rel.as_str())
                    .collect::<Vec<_>>(),
                vec!["src/paths.rs"]
            );
            apply_tree_delta(&root, &db, &delta).unwrap();
        }
        _ => {
            update_file(&root, &db, "src/paths.rs").unwrap();
        }
    }

    let reference = root.join(".pixel/reference.db");
    build_graph_from(&root, &reference, RustSource::Mvp).unwrap();
    assert_eq!(decisions(&db), decisions(&reference));
    let store = GraphStore::open(&db).unwrap();
    let first = id(&store, "src/lib.rs", "first");
    let helper = id(&store, "src/util.rs", "helper");
    assert!(
        store
            .edges_from(first, Some(EdgeKind::Calls))
            .unwrap()
            .iter()
            .any(|e| e.dst_id == helper && e.tier == Tier::Exact && e.site_line == 15)
    );
    // Python still reaches no Rust symbol after the update retried it.
    let count = id(&store, "scripts/env.py", "count");
    let from_count = store.edges_from(count, None).unwrap();
    assert!(from_count.is_empty(), "{from_count:?}");
}

#[test]
fn an_incremental_update_with_the_switch_on_writes_only_the_rust_rows_it_may_have_moved() {
    // One save used to delete and write again every Rust edge and
    // unresolved row of the graph (#1114). `src/paths.rs` defines nothing
    // another file calls or refers to: its own rows move (its new call to
    // `helper`); the edges and unresolved rows of `src/lib.rs` and
    // `src/util.rs` stay as they are, without a statement.
    let (_dir, root, db) = built(RustSource::Mvp);
    count_writes(&db);
    fs::write(
        root.join("src/paths.rs"),
        "// moved\npub fn join(a: &str) -> String {\n    crate::util::helper();\n    a.to_string()\n}\n",
    )
    .unwrap();
    update_file(&root, &db, "src/paths.rs").unwrap();
    assert_eq!(written(&db), vec!["src/paths.rs"]);
    let reference = root.join(".pixel/reference.db");
    build_graph_from(&root, &reference, RustSource::Mvp).unwrap();
    assert_eq!(decisions(&db), decisions(&reference));
}

#[test]
fn successive_scoped_updates_with_the_switch_on_store_what_a_full_build_stores() {
    // Each save but the fourth moves rows outside its own file without
    // changing which names exist: a new call from `util.rs` into
    // `paths.rs`, then `store.rs` renumbered under both callers, then
    // `paths.rs` rewritten under its new caller; the fourth gives `paths.rs`
    // an `open` of its own, so the fifth can take `store.rs`'s away from
    // under `util.rs` and `lib.rs`. After each, the graph is the one a full
    // build writes.
    let (_dir, root, db) = built(RustSource::Mvp);
    let steps: [(&str, &str); 5] = [
        (
            "src/util.rs",
            "pub fn helper() -> usize {\n    crate::paths::join(\"x\");\n    crate::store::open().len()\n}\n",
        ),
        (
            "src/store.rs",
            "\n\npub struct Store {\n    n: usize,\n}\nimpl Store {\n    pub fn len(&self) -> usize {\n        self.n\n    }\n}\npub fn open() -> Store {\n    Store { n: 1 }\n}\n",
        ),
        (
            "src/paths.rs",
            "\npub fn join(a: &str) -> String {\n    a.to_string()\n}\n",
        ),
        (
            "src/paths.rs",
            "\npub fn join(a: &str) -> String {\n    a.to_string()\n}\npub fn open() {}\n",
        ),
        (
            "src/store.rs",
            "\n\npub struct Store {\n    n: usize,\n}\nimpl Store {\n    pub fn len(&self) -> usize {\n        self.n\n    }\n}\n",
        ),
    ];
    for (n, (rel, body)) in steps.into_iter().enumerate() {
        fs::write(root.join(rel), body).unwrap();
        update_file(&root, &db, rel).unwrap();
        let reference = root.join(format!(".pixel/reference-{n}.db"));
        build_graph_from(&root, &reference, RustSource::Mvp).unwrap();
        assert_eq!(decisions(&db), decisions(&reference), "after {rel}");
    }
    let store = GraphStore::open(&db).unwrap();
    let helper = id(&store, "src/util.rs", "helper");
    let join = id(&store, "src/paths.rs", "join");
    assert!(
        store
            .edges_from(helper, Some(EdgeKind::Calls))
            .unwrap()
            .iter()
            .any(|e| e.dst_id == join && e.tier == Tier::Exact && e.site_line == 2)
    );
}

/// Applies each `(path, body)` save in turn (`None` deletes the file),
/// updating the graph after each, and holds it equal to a full build's.
fn saves_store_what_a_full_build_stores(root: &Path, db: &Path, steps: &[(&str, Option<&str>)]) {
    for (n, (rel, body)) in steps.iter().enumerate() {
        match body {
            Some(body) => fs::write(root.join(rel), body).unwrap(),
            None => fs::remove_file(root.join(rel)).unwrap(),
        }
        update_file(root, db, rel).unwrap();
        let reference = root.join(format!(".pixel/reference-{n}.db"));
        build_graph_from(root, &reference, RustSource::Mvp).unwrap();
        assert_eq!(
            decisions(db),
            decisions(&reference),
            "after step {n}, {rel}"
        );
    }
}

#[test]
fn a_definition_that_resolves_a_site_of_an_unsaved_file_writes_that_file_again() {
    // `util.rs` calls `crate::paths::extra`, which nothing defines in Rust
    // (Python does, so the name is not new): an unresolved row. Defining it
    // in `paths.rs` resolves the site, in a file the save did not touch.
    let (_dir, root, db) = built(RustSource::Mvp);
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            (
                "scripts/env.py",
                Some("def unwrap(value):\n    return value\n\n\ndef extra():\n    return 1\n"),
            ),
            (
                "src/util.rs",
                Some(
                    "pub fn helper() -> usize {\n    crate::paths::extra();\n    crate::store::open().len()\n}\n",
                ),
            ),
            (
                "src/paths.rs",
                Some("pub fn join(a: &str) -> String {\n    a.to_string()\n}\npub fn extra() {}\n"),
            ),
        ],
    );
}

#[test]
fn a_deleted_file_writes_its_importers_again() {
    // `user.rs` imports `Gone` from `extra.rs` and never uses it: no edge
    // reaches `extra.rs`, only the import row. `paths.rs` defines a `Gone`
    // too, so deleting `extra.rs` makes no name disappear; the import then
    // resolves to no file, which only pixel-mvp's answer for `user.rs` says.
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    let lib = format!("pub mod extra;\npub mod user;\n{lib}");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            ("src/extra.rs", Some("pub struct Gone;\n")),
            ("src/user.rs", Some("use crate::extra::Gone;\n")),
            ("src/lib.rs", Some(&lib)),
            (
                "src/paths.rs",
                Some("pub fn join(a: &str) -> String {\n    a.to_string()\n}\npub struct Gone;\n"),
            ),
            ("src/extra.rs", None),
        ],
    );
}

/// The `unresolved_calls` rows named `name`, as `path name line receiver`.
fn unresolved_named(db: &Path, name: &str) -> Vec<String> {
    let store = GraphStore::open(db).unwrap();
    let mut stmt = store
        .conn()
        .prepare(
            "SELECT f.path || ' ' || u.name || ' ' || u.site_line || ' ' || COALESCE(u.receiver, '-')
               FROM unresolved_calls u JOIN files f ON f.id = u.file_id
              WHERE u.name = ?1 ORDER BY 1",
        )
        .unwrap();
    stmt.query_map([name], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn a_rust_call_to_a_name_no_symbol_carries_is_stored_only_once_one_does() {
    // `x.iter()` names `iter`, which no symbol of the fixture carries: no
    // `impact` or `uses` count can read its row (#1162); `.count()` names
    // env.py's `count` and keeps its row. Once `paths.rs` defines an `iter`,
    // the site is a call to a name the graph knows, and the update records
    // it as a full build does.
    let (_dir, root, db) = built(RustSource::Mvp);
    assert_eq!(unresolved_named(&db, "iter"), Vec::<String>::new());
    assert_eq!(
        unresolved_named(&db, "count"),
        vec!["src/lib.rs count 11 .x.iter()"]
    );
    // `uses run callees` still counts the three sites it may miss: `p.join`
    // and `.count()` as rows, `x.iter()` as a count on `run`.
    let outgoing = |db: &Path| {
        let store = GraphStore::open(db).unwrap();
        let run = id(&store, "src/lib.rs", "run");
        store.unresolved_outgoing(run).unwrap()
    };
    assert_eq!(outgoing(&db), 3);
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[(
            "src/paths.rs",
            Some("pub fn join(a: &str) -> String {\n    a.to_string()\n}\npub fn iter() {}\n"),
        )],
    );
    assert_eq!(unresolved_named(&db, "iter"), vec!["src/lib.rs iter 11 .x"]);
    assert_eq!(outgoing(&db), 3);
}

#[test]
fn an_update_that_names_a_new_symbol_writes_every_rust_file_again() {
    // `join` gains a sibling `scale` no symbol carried: an unresolved
    // reference to `scale` anywhere is recorded from now on, so no file's
    // rows can be kept as they were.
    let (_dir, root, db) = built(RustSource::Mvp);
    count_writes(&db);
    fs::write(
        root.join("src/paths.rs"),
        "pub fn join(a: &str) -> String {\n    crate::util::helper();\n    a.to_string()\n}\npub fn scale() {}\n",
    )
    .unwrap();
    update_file(&root, &db, "src/paths.rs").unwrap();
    assert_eq!(
        written(&db),
        vec!["src/lib.rs", "src/paths.rs", "src/util.rs"]
    );
}

#[test]
fn an_index_refreshed_without_the_graph_makes_the_next_update_write_every_rust_file() {
    // A run refreshed pixel-mvp's index, then its graph update did not
    // commit: the graph's Rust rows are from a generation no delta of the
    // next refresh starts from, so that update writes every file again.
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        lib.replace("    v.unwrap()", "    v.unwrap() + helper() as u8"),
    )
    .unwrap();
    refresh(&root, &root.join(".pixel")).unwrap();
    count_writes(&db);
    fs::write(
        root.join("src/paths.rs"),
        "// moved\npub fn join(a: &str) -> String {\n    crate::util::helper();\n    a.to_string()\n}\n",
    )
    .unwrap();
    update_file(&root, &db, "src/paths.rs").unwrap();
    assert_eq!(
        written(&db),
        vec!["src/lib.rs", "src/paths.rs", "src/util.rs"]
    );
    let reference = root.join(".pixel/reference.db");
    build_graph_from(&root, &reference, RustSource::Mvp).unwrap();
    assert_eq!(decisions(&db), decisions(&reference));
}

#[test]
fn the_rust_rows_name_the_generation_of_pixel_mvp_they_were_written_from() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let generation = || {
        use mvp_model::Graph;
        refresh(&root, &root.join(".pixel"))
            .unwrap()
            .provenance()
            .unwrap()
            .generation
    };
    let recorded = |db: &Path| {
        GraphStore::open(db)
            .unwrap()
            .meta_get(RUST_GENERATION_KEY)
            .unwrap()
    };
    assert_eq!(recorded(&db), Some(generation()));
    fs::write(root.join("src/paths.rs"), "pub fn join() {}\n").unwrap();
    update_file(&root, &db, "src/paths.rs").unwrap();
    assert_eq!(recorded(&db), Some(generation()));
    // A graph built with the switch off holds none.
    build_graph_from(&root, &db, RustSource::V1).unwrap();
    assert_eq!(recorded(&db), None);
}

#[test]
fn a_graph_built_from_the_other_source_is_rebuilt_whole() {
    if std::env::var_os("PIXEL_GRAPH_SOURCE_RUST").is_some() {
        return;
    }
    // The switch unset is pixel-mvp: a graph of this resolver's is not
    // current, and no delta is offered for it.
    let (_dir, root, db) = built(RustSource::V1);
    assert!(tree_delta(&root, &db).unwrap().is_none());
    let (_dir, root, db) = built(RustSource::Mvp);
    assert!(tree_delta(&root, &db).unwrap().is_some_and(|d| d.fresh));
}

#[test]
fn outside_git_rust_updates_keep_the_same_callers_as_a_full_build() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn a() -> u8 {\n    b()\n}\npub fn b() -> u8 {\n    1\n}\n",
    )
    .unwrap();
    let db = root.join(".pixel/graph.db");
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let store = GraphStore::open(&db).unwrap();
    assert_eq!(
        store.meta_get(GRAPH_SOURCE_KEY).unwrap(),
        Some(mvp_source())
    );
    let calls = store
        .edges_to(id(&store, "src/lib.rs", "b"), Some(EdgeKind::Calls))
        .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        (calls[0].src_id, calls[0].site_line, calls[0].tier),
        (id(&store, "src/lib.rs", "a"), 2, Tier::Exact)
    );
    drop(store);
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[("src/lib.rs", Some("fn a(){\n\n b();\n}\nfn b(){}"))],
    );
    assert!(!root.join(".pixel/.pixel-mvp").exists());
    if RustSource::from_env() == RustSource::Mvp {
        assert!(
            tree_delta(&root, &db).unwrap().unwrap().fresh,
            "a manifest with no usable Git index must not loop over full builds"
        );
    }
}

#[test]
fn scratch_must_stay_inside_the_requested_subtree_and_respect_ignores() {
    let dir = tempfile::tempdir().unwrap();
    let top = dir.path().canonicalize().unwrap();
    crate::mvp_adapter::git(&top, &["init", "-q"]);
    fs::write(top.join("outside.rs"), "pub fn run() {}").unwrap();
    let root = top.join("sub");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname=\"fx\"\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "fn start(){ run(); }\nfn run() {}").unwrap();
    fs::write(root.join(".gitignore"), "blocked.rs\n").unwrap();
    fs::write(root.join(".ignore"), "hidden.rs\n").unwrap();
    for f in ["blocked.rs", "hidden.rs"] {
        fs::write(root.join(f), "pub fn run() {}").unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(top.join("outside.rs"), root.join("link.rs")).unwrap();
    let db = root.join(".pixel/graph.db");
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let store = GraphStore::open(&db).unwrap();
    assert_eq!(
        store.meta_get(GRAPH_SOURCE_KEY).unwrap(),
        Some(mvp_source())
    );
    assert_eq!(edges(&db).len(), 1);
    assert!(edges(&db)[0].contains("src/lib.rs#run"));
    assert!(!top.join(".pixel").exists());
    for name in ["blocked.rs", "hidden.rs", "outside.rs", "link.rs"] {
        assert!(store.file_by_path(name).unwrap().is_none());
    }
    drop(store);
    // Graph collection skips binary and oversized inputs. A temporary
    // resolver must also leave unrelated valid files usable.
    fs::write(root.join("binary.rs"), b"abc\0def").unwrap();
    fs::write(root.join("huge.rs"), vec![b'a'; 4 * 1024 * 1024 + 1]).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    assert_eq!(edges(&db).len(), 1);
    let store = GraphStore::open(&db).unwrap();
    for name in ["binary.rs", "huge.rs"] {
        assert!(store.file_by_path(name).unwrap().is_none());
    }
}

#[test]
fn a_tracked_pixel_directory_is_refused_before_pixel_mvp_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    crate::mvp_adapter::fixture(&root);
    // A clone that ships `.pixel/.pixel-mvp/graph.db`.
    fs::create_dir_all(root.join(".pixel/.pixel-mvp")).unwrap();
    fs::write(root.join(".pixel/.pixel-mvp/graph.db"), "planted").unwrap();
    crate::mvp_adapter::git(&root, &["add", "-f", ".pixel"]);
    crate::mvp_adapter::git(&root, &["commit", "-qm", "ship state"]);
    let err = pixel_graph::mvp_adapter::refresh(&root, &root.join(".pixel"))
        .err()
        .expect("a tracked .pixel is refused");
    assert!(err.to_string().contains(".pixel"), "{err}");
    assert_eq!(
        fs::read_to_string(root.join(".pixel/.pixel-mvp/graph.db")).unwrap(),
        "planted",
        "nothing under it was touched"
    );
}

#[test]
fn without_a_root_manifest_keep_real_callers_but_reject_unrelated_names() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    crate::mvp_adapter::fixture(&root);
    fs::remove_file(root.join("Cargo.toml")).unwrap();
    crate::mvp_adapter::git(&root, &["commit", "-qam", "no manifest"]);
    let db = root.join(".pixel/graph.db");
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let store = GraphStore::open(&db).unwrap();
    assert_eq!(
        store.meta_get(GRAPH_SOURCE_KEY).unwrap(),
        Some(mvp_source())
    );
    assert!(!root.join(".pixel/.pixel-mvp").exists());
    let run = id(&store, "src/lib.rs", "run");
    let helper = id(&store, "src/util.rs", "helper");
    let callers = |path, name| {
        let target = store.symbol_by_id(id(&store, path, name)).unwrap().unwrap();
        let mut hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
            .unwrap()
            .into_iter()
            .map(|(e, _)| (e.src_id, e.site_line, e.tier))
            .collect::<Vec<_>>();
        hits.sort_by_key(|h| h.1);
        hits
    };
    assert_eq!(
        callers("src/store.rs", "Store::len"),
        [(helper, 2, Tier::Probable), (run, 11, Tier::Probable)]
    );
    assert_eq!(
        callers("src/store.rs", "open"),
        [(helper, 2, Tier::Probable), (run, 10, Tier::Probable)]
    );
    assert_eq!(
        callers("src/util.rs", "helper"),
        [(run, 11, Tier::Probable)]
    );
    assert!(
        edges(&db)
            .iter()
            .all(|e| !e.contains("src/paths.rs#join") && !e.contains("scripts/env.py#count"))
    );
    // An edit to a third file invalidates the proof even if both endpoints match.
    fs::write(root.join("src/paths.rs"), "pub struct Other;").unwrap();
    assert!(callers("src/store.rs", "open").is_empty());
    drop(store);
    update_file(&root, &db, "src/paths.rs").unwrap();
    let reference = root.join(".pixel/clean.db");
    build_graph_from(&root, &reference, RustSource::Mvp).unwrap();
    assert_eq!(decisions(&db), decisions(&reference));
}

#[test]
fn the_first_rust_save_activates_resolution_without_indexing_python_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let db = root.join(".pixel/graph.db");
    fs::write(root.join("test.py"), "def outside(): return target()\n").unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    assert!(
        GraphStore::open(&db)
            .unwrap()
            .meta_get(RUST_GENERATION_KEY)
            .unwrap()
            .is_none()
    );
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[("lib.rs", Some("fn entry(){target()}\nfn target(){}"))],
    );
    let store = GraphStore::open(&db).unwrap();
    assert!(store.meta_get(RUST_GENERATION_KEY).unwrap().is_some());
    let hits = store
        .edges_to(id(&store, "lib.rs", "target"), Some(EdgeKind::Calls))
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].src_id, id(&store, "lib.rs", "entry"));
}

#[test]
fn saving_a_mutable_self_call_preserves_its_target_across_blanket_impl_edits() {
    const CALLER: &str = "pub struct Reader;
impl Reader {
    pub fn check(&mut self) { self.mark(); }
}
pub mod paths;
pub mod util;
";
    const TARGET: &str = "use crate::Reader;\nimpl Reader {\n    pub fn mark(&mut self) {}\n}\n";
    const FORWARDER: &str = "pub trait Sink { fn mark(&mut self) {} }
impl<S: Sink> Sink for &mut S {}
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let shifted = format!("\n{TARGET}");
    let owned = CALLER.replace("&mut self", "mut self");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            ("src/lib.rs", Some(CALLER)),
            ("src/paths.rs", Some(TARGET)),
            ("src/util.rs", Some(FORWARDER)),
            ("src/lib.rs", Some(&owned)),
            ("src/lib.rs", Some(CALLER)),
            ("src/paths.rs", Some(&shifted)),
        ],
    );
    let store = GraphStore::open(&db).unwrap();
    let caller = id(&store, "src/lib.rs", "Reader::check");
    let target = id(&store, "src/paths.rs", "Reader::mark");
    let calls = store.edges_from(caller, Some(EdgeKind::Calls)).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].dst_id, target);
    assert_eq!(calls[0].tier, Tier::Exact);
    assert_eq!(calls[0].site_line, 3);
    assert!(unresolved_named(&db, "mark").is_empty());
}

#[test]
fn a_macro_in_another_module_preserves_only_the_first_inherent_self_match() {
    const CALLER: &str = "pub mod util;
pub struct Parser;
impl Parser {
    fn view(&self) {}
    pub fn inspect(&self) { self.view(); }
}
";
    const MACRO: &str = "macro_rules! add { () => { pub struct Other; } }
add!();
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let different = CALLER.replace("inspect(&self)", "inspect(&mut self)");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            ("src/lib.rs", Some(CALLER)),
            ("src/util.rs", Some(MACRO)),
            ("src/lib.rs", Some(&different)),
        ],
    );
    // A generated trait for &mut Parser could intercept the call.
    assert_eq!(unresolved_named(&db, "view"), ["src/lib.rs view 5 .self"]);
    let store = GraphStore::open(&db).unwrap();
    let caller = id(&store, "src/lib.rs", "Parser::inspect");
    assert!(
        store
            .edges_from(caller, Some(EdgeKind::Calls))
            .unwrap()
            .is_empty()
    );
    drop(store);
    saves_store_what_a_full_build_stores(&root, &db, &[("src/lib.rs", Some(CALLER))]);
    let store = GraphStore::open(&db).unwrap();
    let caller = id(&store, "src/lib.rs", "Parser::inspect");
    let target = id(&store, "src/lib.rs", "Parser::view");
    let calls = store.edges_from(caller, Some(EdgeKind::Calls)).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].dst_id, target);
    assert_eq!(calls[0].tier, Tier::Exact);
    assert_eq!(calls[0].site_line, 5);
    assert!(unresolved_named(&db, "view").is_empty());
}

#[test]
fn rust_local_function_calls_survive_saves_but_only_the_initializer_is_renamed() {
    const CALLER: &str = "pub mod paths;
pub mod util;
pub fn caller() {
    let (run, alt) = (paths::run, util::run);
    run(); paths::run(); alt();
    run(); util::run();
}
";
    const TARGET: &str = "pub fn run() {}\n";
    let (_dir, root, db) = built(RustSource::Mvp);
    let shifted = format!("\n{TARGET}");
    let swapped = CALLER.replace("paths::run, util::run", "util::run, paths::run");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            ("src/lib.rs", Some(CALLER)),
            ("src/paths.rs", Some(TARGET)),
            ("src/util.rs", Some(TARGET)),
            ("src/lib.rs", Some(&swapped)),
            ("src/paths.rs", Some(&shifted)),
            ("src/lib.rs", Some(CALLER)),
        ],
    );
    let store = GraphStore::open(&db).unwrap();
    let target = id(&store, "src/paths.rs", "run");
    let caller = id(&store, "src/lib.rs", "caller");
    let other = id(&store, "src/util.rs", "run");
    let mut calls: Vec<_> = store
        .edges_from(caller, Some(EdgeKind::Calls))
        .unwrap()
        .into_iter()
        .map(|edge| {
            assert_eq!(edge.tier, Tier::Exact);
            (edge.site_line, edge.dst_id)
        })
        .collect();
    calls.sort_unstable();
    let mut expected = [
        (5, target),
        (5, target),
        (5, other),
        (6, target),
        (6, other),
    ];
    expected.sort_unstable();
    assert_eq!(calls, expected);
    for (id, path) in [(target, "paths"), (other, "util")] {
        let sym = store.symbol_by_id(id).unwrap().unwrap();
        let plan = pixel_graph::rename::plan(&store, &root, &sym, "renamed").unwrap();
        let mut edited = CALLER.to_owned();
        for edit in plan.files["src/lib.rs"].iter().rev() {
            edited.replace_range(edit.start_byte..edit.end_byte, "renamed");
        }
        assert_eq!(
            edited,
            CALLER.replace(&format!("{path}::run"), &format!("{path}::renamed"))
        );
        assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
    }

    let stale = CALLER.replace("paths::run", "other::run");
    fs::write(root.join("src/lib.rs"), stale).unwrap();
    let sym = store.symbol_by_id(target).unwrap().unwrap();
    let error = pixel_graph::rename::plan(&store, &root, &sym, "renamed").unwrap_err();
    assert!(
        error.contains("src/lib.rs changed since indexing"),
        "{error}"
    );
}

#[test]
fn an_owned_self_call_follows_the_impl_guard_across_saves_and_rename() {
    const SOURCE: &str = "pub mod util;
use util::Extra;
pub struct Parser;
#[cfg(test)]
impl Parser {
    fn view(self) {}
    fn inspect(self) { self.view(); }
}
";
    const COMPETITOR: &str = "macro_rules! add { () => {
    pub trait Extra { fn view(self); }
    impl<T> Extra for T { fn view(self) {} }
} }
add!();
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let optional = SOURCE
        .replace("#[cfg(test)]\nimpl", "impl")
        .replace("fn view", "#[cfg(test)]\n    fn view");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            ("src/lib.rs", Some(SOURCE)),
            ("src/util.rs", Some(COMPETITOR)),
            ("src/lib.rs", Some(&optional)),
        ],
    );
    // Outside tests only the generated trait remains.
    assert_eq!(unresolved_named(&db, "view"), ["src/lib.rs view 7 .self"]);
    saves_store_what_a_full_build_stores(&root, &db, &[("src/lib.rs", Some(SOURCE))]);
    let store = GraphStore::open(&db).unwrap();
    let caller = id(&store, "src/lib.rs", "Parser::inspect");
    let target = id(&store, "src/lib.rs", "Parser::view");
    let calls = store.edges_from(caller, Some(EdgeKind::Calls)).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].dst_id, target);
    assert_eq!(calls[0].tier, Tier::Exact);
    assert_eq!(calls[0].site_line, 7);
    assert!(unresolved_named(&db, "view").is_empty());
    let sym = store.symbol_by_id(target).unwrap().unwrap();
    let plan = pixel_graph::rename::plan(&store, &root, &sym, "render").unwrap();
    assert_eq!(plan.files.len(), 1);
    let mut edited = SOURCE.to_owned();
    for edit in plan.files["src/lib.rs"].iter().rev() {
        edited.replace_range(edit.start_byte..edit.end_byte, "render");
    }
    assert_eq!(edited, SOURCE.replace("view", "render"));
}

#[test]
fn moving_an_attribute_onto_an_impl_invalidates_only_its_proven_self_call() {
    const SOURCE: &str = "pub mod util;
pub struct Parser;
#[rewrite]
fn sibling() {}
impl Parser {
    fn view(&self) {}
    fn inspect(&self) { self.view(); }
}
";
    const COMPETITOR: &str = "macro_rules! add { () => { pub struct Extra; } }
add!();
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let attached = SOURCE.replace("#[rewrite]\nfn sibling() {}", "fn sibling() {}\n#[rewrite]");
    // Only the attribute's owner changes. A file-wide set of attributes
    // has the same value after either save.
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            ("src/lib.rs", Some(SOURCE)),
            ("src/util.rs", Some(COMPETITOR)),
            ("src/lib.rs", Some(&attached)),
        ],
    );
    assert_eq!(unresolved_named(&db, "view"), ["src/lib.rs view 7 .self"]);
    saves_store_what_a_full_build_stores(&root, &db, &[("src/lib.rs", Some(SOURCE))]);
    let store = GraphStore::open(&db).unwrap();
    let caller = id(&store, "src/lib.rs", "Parser::inspect");
    let target = id(&store, "src/lib.rs", "Parser::view");
    let calls = store.edges_from(caller, Some(EdgeKind::Calls)).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].dst_id, target);
    assert_eq!(calls[0].tier, Tier::Exact);
    assert_eq!(calls[0].site_line, 7);
    assert!(unresolved_named(&db, "view").is_empty());
    let sym = store.symbol_by_id(target).unwrap().unwrap();
    let plan = pixel_graph::rename::plan(&store, &root, &sym, "render").unwrap();
    let mut edited = SOURCE.to_owned();
    for edit in plan.files["src/lib.rs"].iter().rev() {
        edited.replace_range(edit.start_byte..edit.end_byte, "render");
    }
    assert_eq!(edited, SOURCE.replace("view", "render"));
}

#[test]
fn self_function_paths_recover_after_a_guard_edit_without_renaming_the_alias() {
    const SOURCE: &str = "pub mod util;
use util::Extra;
pub struct Parser;
impl Parser {
    fn target() {}
    fn run() {
        Self::target();
        let local = Self::target;
        local();
    }
}
";
    const COMPETITOR: &str = "macro_rules! add { () => {
    pub trait Extra { fn target(); }
    impl<T> Extra for T { fn target() {} }
} }
add!();
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let guarded = SOURCE.replace("fn target", "#[cfg(test)] fn target");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            ("src/lib.rs", Some(SOURCE)),
            ("src/util.rs", Some(COMPETITOR)),
            ("src/lib.rs", Some(&guarded)),
        ],
    );
    // Outside tests both sites can call the trait. No call should be
    // retained from the previous, unconditional version of the impl.
    let store = GraphStore::open(&db).unwrap();
    let caller = id(&store, "src/lib.rs", "Parser::run");
    assert!(
        store
            .edges_from(caller, Some(EdgeKind::Calls))
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .edges_from(caller, Some(EdgeKind::References))
            .unwrap()
            .is_empty()
    );
    drop(store);
    saves_store_what_a_full_build_stores(&root, &db, &[("src/lib.rs", Some(SOURCE))]);
    let store = GraphStore::open(&db).unwrap();
    let caller = id(&store, "src/lib.rs", "Parser::run");
    let target = id(&store, "src/lib.rs", "Parser::target");
    let mut calls = store.edges_from(caller, Some(EdgeKind::Calls)).unwrap();
    calls.sort_by_key(|edge| edge.site_line);
    assert_eq!(calls.len(), 2);
    for (call, line) in calls.iter().zip([7, 9]) {
        assert_eq!(call.dst_id, target);
        assert_eq!(call.site_line, line);
        assert_eq!(call.tier, Tier::Exact);
    }
    let refs = store
        .edges_from(caller, Some(EdgeKind::References))
        .unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].dst_id, target);
    assert_eq!(refs[0].site_line, 8);
    assert_eq!(refs[0].tier, Tier::Probable);
    let sym = store.symbol_by_id(target).unwrap().unwrap();
    let plan = pixel_graph::rename::plan(&store, &root, &sym, "renamed").unwrap();
    assert_eq!(plan.files.len(), 1);
    let mut edited = SOURCE.to_owned();
    for edit in plan.files["src/lib.rs"].iter().rev() {
        edited.replace_range(edit.start_byte..edit.end_byte, "renamed");
    }
    assert_eq!(edited, SOURCE.replace("target", "renamed"));
}

#[test]
fn forwarding_impls_preserve_default_calls_but_a_different_borrow_needs_a_probe() {
    const SOURCE: &str = "pub mod util;
pub trait Read {
    fn read(&self) {}
    fn run(&self) { self.read(); }
}
";
    const FORWARDER: &str = "use crate::Read;
impl<T: Read> Read for &T {
    fn read(&self) {}
}
";
    const MACRO: &str = "macro_rules! add { () => { struct Other; } }
add!();
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let different = SOURCE.replace("run(&self)", "run(&mut self)");
    let both = format!("{FORWARDER}{MACRO}");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            ("src/lib.rs", Some(SOURCE)),
            ("src/util.rs", Some(FORWARDER)),
            ("src/util.rs", Some(&both)),
            ("src/lib.rs", Some(&different)),
        ],
    );
    // A competing method taking &mut T could dispatch before &T.
    assert_eq!(unresolved_named(&db, "read"), ["src/lib.rs read 4 .self"]);
    saves_store_what_a_full_build_stores(&root, &db, &[("src/lib.rs", Some(SOURCE))]);
    let store = GraphStore::open(&db).unwrap();
    let caller = id(&store, "src/lib.rs", "Read::run");
    let target = id(&store, "src/lib.rs", "Read::read");
    let calls = store.edges_from(caller, Some(EdgeKind::Calls)).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].dst_id, target);
    assert_eq!(calls[0].site_line, 4);
    assert_eq!(calls[0].tier, Tier::Exact);
    assert!(unresolved_named(&db, "read").is_empty());
    let sym = store.symbol_by_id(target).unwrap().unwrap();
    let plan = pixel_graph::rename::plan(&store, &root, &sym, "fetch").unwrap();
    let mut edited = SOURCE.to_owned();
    for edit in plan.files["src/lib.rs"].iter().rev() {
        edited.replace_range(edit.start_byte..edit.end_byte, "fetch");
    }
    assert_eq!(edited, SOURCE.replace("read", "fetch"));
}

#[test]
fn a_root_manifest_transition_must_rebuild_for_the_new_crate_layout() {
    use pixel_graph::build::{is_fresh, update_files};

    if RustSource::from_env() != RustSource::Mvp {
        return;
    }
    let (_dir, root, db) = built(RustSource::Mvp);
    let path = root.join("Cargo.toml");
    let manifest = fs::read(&path).unwrap();
    let original = decisions(&db);
    for removed in [true, false] {
        if removed {
            fs::remove_file(&path).unwrap();
        } else {
            fs::write(&path, &manifest).unwrap();
        }
        let reference = root.join(".pixel/clean.db");
        build_graph(&root, &reference).unwrap();
        assert_eq!(
            GraphStore::open(&reference)
                .unwrap()
                .meta_get(RUST_TEMPORARY_KEY)
                .unwrap(),
            Some(removed.to_string())
        );
        assert!(!is_fresh(&root, &db));
        assert!(tree_delta(&root, &db).unwrap().is_none());
        assert_eq!(
            update_files(&root, &db, &[("Cargo.toml", removed)])
                .unwrap_err()
                .downcast::<std::io::Error>()
                .unwrap()
                .kind(),
            std::io::ErrorKind::Interrupted
        );
        assert!(tree_delta(&root, &db).unwrap().is_none());
        build_graph(&root, &db).unwrap();
        assert_eq!(decisions(&db), decisions(&reference));
        assert!(is_fresh(&root, &db));
    }
    assert_eq!(decisions(&db), original);
}

#[test]
fn a_manifest_edit_can_move_a_crate_root_without_a_source_edit() {
    use pixel_graph::build::{TreeHashCache, tree_delta_cached};

    if RustSource::from_env() != RustSource::Mvp {
        return;
    }
    let (_dir, root, db) = built(RustSource::Mvp);
    let original = edges(&db);
    let path = root.join("Cargo.toml");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        format!("{manifest}\n[lib]\npath = \"src/paths.rs\"\n"),
    )
    .unwrap();
    let delta = tree_delta_cached(&root, &db, &mut TreeHashCache::default())
        .unwrap()
        .unwrap();
    assert_eq!(delta.changed.len(), 1);
    assert_eq!(delta.changed[0].0, "Cargo.toml");
    apply_tree_delta(&root, &db, &delta).unwrap();
    let reference = root.join(".pixel/clean.db");
    build_graph(&root, &reference).unwrap();
    assert_ne!(edges(&reference), original);
    assert_eq!(decisions(&db), decisions(&reference));
    assert!(tree_delta(&root, &db).unwrap().unwrap().fresh);
}

#[test]
fn an_explicit_v1_graph_keeps_its_callers_when_the_manifest_disappears() {
    use pixel_graph::build::{Publication, update_files};

    let (_dir, root, db) = built(RustSource::V1);
    let original = edges(&db);
    fs::remove_file(root.join("Cargo.toml")).unwrap();
    assert_eq!(
        update_files(&root, &db, &[("Cargo.toml", true)]).unwrap(),
        Publication::Signed
    );
    assert_eq!(edges(&db), original);
    assert_eq!(
        GraphStore::open(&db)
            .unwrap()
            .meta_get(GRAPH_SOURCE_KEY)
            .unwrap(),
        None
    );
}

#[test]
fn a_member_manifest_save_updates_callers_in_an_unchanged_workspace() {
    use pixel_graph::build::Publication;

    let (_dir, root, db) = built(RustSource::Mvp);
    fs::create_dir(root.join("member")).unwrap();
    fs::rename(root.join("src"), root.join("member/src")).unwrap();
    let manifest = root.join("member/Cargo.toml");
    fs::rename(root.join("Cargo.toml"), &manifest).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"member\"]\n",
    )
    .unwrap();
    crate::mvp_adapter::git(&root, &["add", "-A", "Cargo.toml", "src", "member"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let old = edges(&db);
    let package = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        format!("{package}\n[lib]\npath = \"src/paths.rs\"\n"),
    )
    .unwrap();
    assert_eq!(
        update_file(&root, &db, "member/Cargo.toml").unwrap(),
        Publication::Signed
    );
    let reference = root.join(".pixel/member.db");
    build_graph_from(&root, &reference, RustSource::Mvp).unwrap();
    assert_ne!(edges(&reference), old);
    assert_eq!(decisions(&db), decisions(&reference));
    if RustSource::from_env() == RustSource::Mvp {
        assert!(tree_delta(&root, &db).unwrap().unwrap().fresh);
    }
}

#[test]
fn required_methods_are_typed_targets_without_choosing_an_implementation() {
    const SOURCE: &str = "pub mod util;
pub trait Read {
    fn read(&self);
    fn run(&self) { self.read(); }
}
unsafe extern \"C\" { fn foreign(); }
#[cfg(test)] mod tests { trait Hidden { fn hidden(&self); } }
";
    const USER: &str = "use crate::Read;
pub fn use_reader(reader: &dyn Read) { reader.read(); }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let blanket = format!("{USER}impl<T: Read> Read for &T {{ fn read(&self) {{}} }}\n");
    let concrete = format!("{USER}struct File; impl Read for File {{ fn read(&self) {{}} }}\n");
    let with_body = SOURCE.replace("read(&self);", "read(&self) {}");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            ("src/lib.rs", Some(SOURCE)),
            ("src/util.rs", Some(USER)),
            ("src/lib.rs", Some(&with_body)),
            ("src/util.rs", Some(&blanket)),
            ("src/lib.rs", Some(SOURCE)),
        ],
    );
    // A competing blanket impl blocks general receiver lookup. The
    // enclosing trait bound still wins at the first self receiver step.
    assert_eq!(
        unresolved_named(&db, "read"),
        ["src/util.rs read 2 .reader"]
    );
    saves_store_what_a_full_build_stores(&root, &db, &[("src/util.rs", Some(&concrete))]);
    let store = GraphStore::open(&db).unwrap();
    let target = id(&store, "src/lib.rs", "Read::read");
    let mut calls: Vec<_> = store
        .edges_to(target, Some(EdgeKind::Calls))
        .unwrap()
        .into_iter()
        .map(|e| (e.site_line, e.src_id, e.tier))
        .collect();
    calls.sort_by_key(|e| e.0);
    assert_eq!(
        calls,
        [
            (2, id(&store, "src/util.rs", "use_reader"), Tier::Exact),
            (4, id(&store, "src/lib.rs", "Read::run"), Tier::Exact),
        ]
    );
    for name in ["hidden", "foreign"] {
        assert!(
            store.symbols_by_name(name, None, 1).unwrap().is_empty(),
            "{name}"
        );
    }
    let sym = store.symbol_by_id(target).unwrap().unwrap();
    let error = pixel_graph::rename::plan(&store, &root, &sym, "fetch").unwrap_err();
    assert!(error.contains("implementations"), "{error}");
}

#[test]
fn required_methods_do_not_compete_with_v1_callers() {
    let (_dir, root, db) = built(RustSource::V1);
    let source = "struct Tty;
impl Tty {
    fn write(&self) {}
    fn flush(&self) { self.write(); }
}
";
    fs::write(root.join("src/lib.rs"), source).unwrap();
    build_graph_from(&root, &db, RustSource::V1).unwrap();
    let before = edges(&db);
    assert!(
        before
            .iter()
            .any(|e| e.contains("Tty::flush#method -> src/lib.rs#Tty::write#method calls exact"))
    );
    let added = format!("{source}trait Screen {{ fn write(&self); }}\n");
    fs::write(root.join("src/lib.rs"), added).unwrap();
    update_file(&root, &db, "src/lib.rs").unwrap();
    assert_eq!(edges(&db), before);
    build_graph_from(&root, &db, RustSource::V1).unwrap();
    assert_eq!(edges(&db), before);
}

#[test]
fn changing_an_inherent_bound_invalidates_a_trait_impl_call_and_its_rename() {
    const SOURCE: &str = "pub mod util;
pub trait Bound {}
pub struct Reader<W: Bound>(W);
pub trait Run { fn run(&self); }
impl<W: Bound> Run for Reader<W> {
    fn run(&self) { self.read(); }
}
impl<W: Bound> Reader<W> {
    fn read(&self) {}
}
use util::Extra;
";
    const EXTRA: &str = "macro_rules! add { () => {
    pub trait Extra { fn read(&self); }
    impl<T> Extra for T { fn read(&self) {} }
} }
add!();
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let narrow = SOURCE.replace("impl<W: Bound> Reader", "impl<W: Bound + Clone> Reader");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            ("src/lib.rs", Some(SOURCE)),
            ("src/util.rs", Some(EXTRA)),
            ("src/lib.rs", Some(&narrow)),
        ],
    );
    let check = |body: &str, linked: bool| {
        let store = GraphStore::open(&db).unwrap();
        let target = id(&store, "src/lib.rs", "Reader::read");
        let callers = store.edges_to(target, Some(EdgeKind::Calls)).unwrap();
        let sym = store.symbol_by_id(target).unwrap().unwrap();
        let plan = pixel_graph::rename::plan(&store, &root, &sym, "fetch").unwrap();
        let mut edited = body.to_owned();
        for edit in plan.files["src/lib.rs"].iter().rev() {
            edited.replace_range(edit.start_byte..edit.end_byte, "fetch");
        }
        if linked {
            assert_eq!(callers.len(), 1);
            assert_eq!(callers[0].src_id, id(&store, "src/lib.rs", "Reader::run"));
            assert_eq!(callers[0].tier, Tier::Exact);
            assert_eq!(callers[0].site_line, 6);
            assert_eq!(edited, body.replace("read", "fetch"));
        } else {
            assert!(callers.is_empty());
            assert_eq!(edited, body.replace("fn read", "fn fetch"));
        }
    };
    check(&narrow, false);
    saves_store_what_a_full_build_stores(&root, &db, &[("src/lib.rs", Some(SOURCE))]);
    check(SOURCE, true);
}

#[test]
fn a_borrowed_callback_rename_edits_only_the_supplied_function() {
    const SOURCE: &str = "pub mod util;
pub mod paths;
use paths::fetch;
fn invoke(fetch: &dyn Fn()) { fetch(); }
pub fn run() {
    invoke(&fetch); util::fetch();
    let fetch = || {};
    invoke(&fetch);
}
";
    const TARGET: &str = "pub fn fetch() {}\n";
    let (_dir, root, db) = built(RustSource::Mvp);
    let switched = SOURCE.replace("use paths::fetch", "use util::fetch");
    let shifted = format!("\n{TARGET}");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            ("src/lib.rs", Some(SOURCE)),
            ("src/paths.rs", Some(TARGET)),
            ("src/util.rs", Some(TARGET)),
            ("src/lib.rs", Some(&switched)),
            ("src/paths.rs", Some(&shifted)),
            ("src/lib.rs", Some(SOURCE)),
        ],
    );
    let store = GraphStore::open(&db).unwrap();
    let target = id(&store, "src/paths.rs", "fetch");
    let refs = store.edges_to(target, Some(EdgeKind::References)).unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].src_id, id(&store, "src/lib.rs", "run"));
    assert_eq!(refs[0].tier, Tier::Probable);
    assert_eq!(refs[0].site_line, 6);
    assert_eq!(
        refs[0].site_byte,
        Some(SOURCE.find("fetch);").unwrap() as u32)
    );
    assert!(
        store
            .edges_to(target, Some(EdgeKind::Calls))
            .unwrap()
            .is_empty()
    );
    let sym = store.symbol_by_id(target).unwrap().unwrap();
    let plan = pixel_graph::rename::plan(&store, &root, &sym, "download").unwrap();
    let mut edited = SOURCE.to_owned();
    for edit in plan.files["src/lib.rs"].iter().rev() {
        edited.replace_range(edit.start_byte..edit.end_byte, "download");
    }
    assert_eq!(
        edited,
        SOURCE
            .replace("paths::fetch", "paths::download")
            .replace("invoke(&fetch); util", "invoke(&download); util")
    );
    fs::write(root.join("src/lib.rs"), switched).unwrap();
    let error = pixel_graph::rename::plan(&store, &root, &sym, "download").unwrap_err();
    assert!(
        error.contains("src/lib.rs changed since indexing"),
        "{error}"
    );
}

#[test]
fn explicit_drop_follows_the_owned_value_without_becoming_a_rename_site() {
    const SOURCE: &str = "struct Guard;
impl Drop for Guard {
    fn drop(&mut self) {}
}
impl Guard {
    fn open() -> Result<Self, ()> { Ok(Self) }
    fn maybe() -> Option<Self> { Some(Self) }
}
fn release(slot: Guard) { drop(slot); }
fn run() -> Result<(), ()> {
    let lock = Guard::open()?;
    drop(lock);
    let guard = Guard::maybe();
    drop(guard);
    let Some(mut tty) = Guard::maybe() else { return Ok(()) };
    drop(tty);
    Ok(())
}
fn borrowed(slot: &Guard) { drop(slot); }
fn shadow(slot: Guard) { let slot = 1; drop(slot); }
fn blocker(slot: Guard) { let drop = |_| {}; drop(slot); }
fn alias(slot: Guard) { use std::mem::forget as drop; drop(slot); }
fn pattern(slot: Guard) { if let Some(slot) = Some(0) { drop(slot); } }
fn wrong() { let guard = Guard::open(); drop(&guard); }
fn generic<Guard>(slot: Guard) { drop(slot); }
mod nested {
    struct Guard;
    fn unrelated(slot: Guard) { drop(slot); }
}
impl Guard {
    async fn future() -> Option<Self> { None }
    fn unrelated(_: fn() -> Option<Self>) -> u32 { 0 }
}
fn unrelated() {
    let a = Guard::future();
    let b = Guard::unrelated(Guard::maybe);
    drop(a);
    drop(b);
}
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let file = root.join("src/lib.rs");
    let shifted = SOURCE.replace("drop(lock);", "drop(&lock);");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            ("src/lib.rs", Some(SOURCE)),
            ("src/lib.rs", Some(&shifted)),
            ("src/lib.rs", Some(SOURCE)),
        ],
    );
    let hits = || {
        let store = GraphStore::open(&db).unwrap();
        let target = id(&store, "src/lib.rs", "Guard::drop");
        let sym = store.symbol_by_id(target).unwrap().unwrap();
        let via =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &sym).unwrap();
        assert!(
            store
                .edges_to(target, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        let mut found: Vec<_> = via
            .into_iter()
            .map(|(edge, label)| {
                assert_eq!(edge.tier, Tier::Probable);
                assert_eq!(edge.dst_id, target);
                assert_eq!(
                    edge.src_id,
                    id(
                        &store,
                        "src/lib.rs",
                        if edge.site_line == 9 {
                            "release"
                        } else {
                            "run"
                        }
                    )
                );
                (edge.site_line, label)
            })
            .collect();
        found.sort_unstable();
        found
    };
    let mut expected = vec![
        (9, "drop(slot)".into()),
        (12, "drop(lock)".into()),
        (14, "drop(guard) -> Option<Guard>".into()),
        (16, "drop(tty)".into()),
    ];
    assert_eq!(hits(), expected);
    fs::write(&file, shifted).unwrap();
    assert!(hits().is_empty(), "a stale graph cannot prove a binding");
    update_file(&root, &db, "src/lib.rs").unwrap();
    expected.remove(1);
    assert_eq!(hits(), expected);
    fs::write(file, format!("use std::mem::forget as drop;\n{SOURCE}")).unwrap();
    update_file(&root, &db, "src/lib.rs").unwrap();
    assert!(
        hits().is_empty(),
        "an imported function shadows the prelude"
    );
}

#[test]
fn opposite_cfg_methods_keep_distinct_callers_and_rename_sites_across_saves() {
    const SOURCE: &str = "pub struct Dir;
impl Dir {
    #[cfg(not(alternate))]
    fn link_dir(&self) {}
    #[cfg(alternate)]
    fn link_dir(&self) {}
    #[cfg(not(alternate))]
    fn primary(&self) { self.link_dir(); } fn shared(&self) { self.link_dir(); }
    #[cfg(alternate)]
    fn secondary(&self) { self.link_dir(); }
}
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let ungated = SOURCE.replace("#[cfg(alternate)]\n    fn secondary", "\n    fn secondary");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[("src/lib.rs", Some(SOURCE)), ("src/lib.rs", Some(&ungated))],
    );
    assert_eq!(
        unresolved_named(&db, "link_dir"),
        [
            "src/lib.rs link_dir 10 .self",
            "src/lib.rs link_dir 8 .self"
        ]
    );
    saves_store_what_a_full_build_stores(&root, &db, &[("src/lib.rs", Some(SOURCE))]);
    let store = GraphStore::open(&db).unwrap();
    for (name, decl, site) in [("primary", 4, 8), ("secondary", 6, 10)] {
        let caller = id(&store, "src/lib.rs", &format!("Dir::{name}"));
        let calls = store.edges_from(caller, Some(EdgeKind::Calls)).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!((calls[0].site_line, calls[0].tier), (site, Tier::Exact));
        let target = store.symbol_by_id(calls[0].dst_id).unwrap().unwrap();
        assert_eq!(target.start_line, decl);
        let plan = pixel_graph::rename::plan(&store, &root, &target, "create_dir").unwrap();
        let mut edited = SOURCE.to_owned();
        for edit in plan.files["src/lib.rs"].iter().rev() {
            edited.replace_range(edit.start_byte..edit.end_byte, "create_dir");
        }
        let mut expected = SOURCE.lines().map(str::to_owned).collect::<Vec<_>>();
        for row in [decl, site] {
            let value = &mut expected[row as usize - 1];
            *value = value.replacen("link_dir", "create_dir", 1);
        }
        assert_eq!(edited, format!("{}\n", expected.join("\n")));
    }
    // The token still matches at the same byte, but the guard has changed.
    fs::write(
        root.join("src/lib.rs"),
        SOURCE.replace("not(alternate)", "not(something)"),
    )
    .unwrap();
    let target = store
        .symbol_by_uid("src/lib.rs#Dir::link_dir#method")
        .unwrap()
        .unwrap();
    let error = pixel_graph::rename::plan(&store, &root, &target, "create_dir").unwrap_err();
    assert!(error.contains("src/lib.rs changed since indexing"));
}

#[test]
fn shared_cfg_callers_explain_the_branch_in_scope_without_editing_shared_calls() {
    const SOURCE: &str = "pub struct Dir;
impl Dir {
    #[cfg(x)] fn run(&self) {}
    #[cfg(not(x))] fn run(&self) {}
    fn shared(&self) { self.run(); }
    #[cfg(x)] fn first(&self) { self.run(); } fn other_borrow(&mut self) { self.run(); }
}
fn a() {
    #[cfg(x)] fn imp() {}
    #[cfg(not(x))] fn imp() {}
    imp();
}
fn b() {
    #[cfg(x)] fn imp() {}
    #[cfg(not(x))] fn imp() {}
    imp();
    let imp = || {};
    imp();
}
#[cfg(unix)] fn pick() {}
#[cfg(windows)] fn pick() {}
#[cfg(not(any(unix, windows)))] fn pick() {}
fn select() { use std::io::IsTerminal; pick(); }
fn shadow(pick: fn()) { pick(); }
fn local() { use other::pick; pick(); }
mod other { pub fn pick() {} fn call() { pick(); } }
fn guarded() { #[cfg(unix)] pick(); }
impl Dir { fn ambiguous(&mut self) { self.run(); } }
fn unconnected() { fn imp() {} imp(); }
fn alias() { use other::pick as pick; pick(); }
fn glob() { use other::*; pick(); }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let path = "src/lib.rs";
    let changed = SOURCE
        .replace("cfg(not(x))", "cfg(y)")
        .replace("cfg(windows)", "cfg(other)");
    saves_store_what_a_full_build_stores(&root, &db, &[(path, Some(SOURCE))]);
    let hits = || {
        let store = GraphStore::open(&db).unwrap();
        let file = store.file_by_path(path).unwrap().unwrap();
        let mut found = vec![];
        for sym in store.symbols_in_file(file.id).unwrap() {
            for (edge, label) in
                pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &sym).unwrap()
            {
                assert_eq!(edge.tier, Tier::Probable);
                assert_eq!(edge.dst_id, sym.id);
                assert_eq!(edge.site_byte, None);
                let caller = store.symbol_by_id(edge.src_id).unwrap().unwrap();
                found.push((sym.start_line, caller.name, edge.site_line, label));
            }
        }
        found.sort();
        found
    };
    let expected = vec![
        (3, "shared".into(), 5, "cfg(x)".into()),
        (4, "shared".into(), 5, "cfg(not(x))".into()),
        (9, "a".into(), 11, "cfg(x)".into()),
        (10, "a".into(), 11, "cfg(not(x))".into()),
        (14, "b".into(), 16, "cfg(x)".into()),
        (15, "b".into(), 16, "cfg(not(x))".into()),
        (20, "select".into(), 23, "cfg(unix)".into()),
        (21, "select".into(), 23, "cfg(windows)".into()),
        (
            22,
            "select".into(),
            23,
            "cfg(not(any(unix,windows)))".into(),
        ),
    ];
    assert_eq!(hits(), expected);
    let store = GraphStore::open(&db).unwrap();
    let target = store
        .symbol_by_uid("src/lib.rs#Dir::run#method")
        .unwrap()
        .unwrap();
    let plan = pixel_graph::rename::plan(&store, &root, &target, "launch").unwrap();
    let mut edited = SOURCE.to_owned();
    for edit in plan.files[path].iter().rev() {
        edited.replace_range(edit.start_byte..edit.end_byte, "launch");
    }
    assert_eq!(
        edited,
        SOURCE
            .replacen("fn run", "fn launch", 1)
            .replace("first(&self) { self.run", "first(&self) { self.launch")
    );
    fs::write(root.join(path), &changed).unwrap();
    assert!(hits().is_empty(), "the indexed source has changed");
    update_file(&root, &db, path).unwrap();
    assert!(
        hits().is_empty(),
        "these alternatives need not be exhaustive"
    );
    fs::write(root.join(path), SOURCE).unwrap();
    update_file(&root, &db, path).unwrap();
    assert_eq!(hits(), expected);
}

#[test]
fn a_possible_borrow_explains_the_receiver_without_claiming_an_earlier_trait_step() {
    const SOURCE: &str = "struct Worker;
impl Worker {
    fn recv(&self) -> u8 { 11 }
    fn send(&mut self) -> u8 { 33 }
    fn run(&mut self) -> u8 { self.recv() }
    fn owned(mut self) -> u8 { self.recv() + self.send() }
}
trait Run { fn alternative(&mut self) -> u8; }
impl Run for Worker {
    fn alternative(&mut self) -> u8 { self.recv() }
}
#[cfg(extra)]
macro_rules! add {
    () => {
        trait Extra { fn recv(&mut self) -> u8; }
        impl Extra for Worker { fn recv(&mut self) -> u8 { 22 } }
    }
}
#[cfg(extra)]
add!();
struct Other;
impl Other { fn run(&mut self) -> u8 { self.recv() } }
mod hidden {
    struct Worker;
    impl Worker { fn run(&mut self) -> u8 { self.recv() } }
}
impl Worker {
    #[cfg(extra)] fn conditional(&self) {}
    fn invoke(&mut self) { self.conditional(); }
}
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let path = "src/lib.rs";
    let changed = SOURCE.replace("fn run(&mut self)", "fn run(&self)");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            (path, Some(SOURCE)),
            (path, Some(&changed)),
            (path, Some(SOURCE)),
        ],
    );
    let hits = |name: &str| {
        let store = GraphStore::open(&db).unwrap();
        let target = id(&store, path, &format!("Worker::{name}"));
        let sym = store.symbol_by_id(target).unwrap().unwrap();
        let mut found: Vec<_> =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &sym)
                .unwrap()
                .into_iter()
                .map(|(edge, label)| {
                    assert_eq!(edge.tier, Tier::Probable);
                    assert_eq!(edge.dst_id, target);
                    assert_eq!(edge.receiver.as_deref(), Some(".self"));
                    assert_eq!(edge.site_byte, None);
                    let src = store.symbol_by_id(edge.src_id).unwrap().unwrap();
                    (edge.site_line, src.name, label)
                })
                .collect();
        found.sort();
        found
    };
    let mut expected = vec![
        (5, "run".into(), "&mut self -> &self".into()),
        (6, "owned".into(), "self -> &self".into()),
        (10, "alternative".into(), "&mut self -> &self".into()),
    ];
    assert_eq!(hits("recv"), expected);
    assert_eq!(
        hits("send"),
        [(6, "owned".into(), "self -> &mut self".into())]
    );
    assert!(hits("conditional").is_empty());
    let store = GraphStore::open(&db).unwrap();
    let target = id(&store, path, "Worker::recv");
    let sym = store.symbol_by_id(target).unwrap().unwrap();
    assert!(
        store
            .edges_to(target, Some(EdgeKind::Calls))
            .unwrap()
            .is_empty()
    );
    let plan = pixel_graph::rename::plan(&store, &root, &sym, "renamed").unwrap();
    assert_eq!(
        plan.files[path].iter().map(|e| e.line).collect::<Vec<_>>(),
        [3]
    );
    fs::write(root.join(path), changed).unwrap();
    assert!(hits("recv").is_empty());
    update_file(&root, &db, path).unwrap();
    expected.remove(0);
    assert_eq!(hits("recv"), expected);
    let store = GraphStore::open(&db).unwrap();
    let target = id(&store, path, "Worker::recv");
    let calls = store.edges_to(target, Some(EdgeKind::Calls)).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!((calls[0].tier, calls[0].site_line), (Tier::Exact, 5));
    let conflict = format!(
        "{SOURCE}\ntrait Earlier {{ fn recv(&mut self) -> u8; }}\nimpl Earlier for Worker {{ fn recv(&mut self) -> u8 {{ 22 }} }}"
    );
    fs::write(root.join(path), conflict).unwrap();
    update_file(&root, &db, path).unwrap();
    assert!(
        hits("recv").is_empty(),
        "a second visible method can win at the first receiver step"
    );
}

#[test]
fn trait_dispatch_explains_possible_implementations_but_skips_overridden_defaults() {
    const SOURCE: &str = "trait Report {
    fn value(&self) -> u8;
    fn required(&self) -> u8;
    fn via_default(&self) -> u8 { self.value() }
}
struct A;
struct B;
impl Report for A {
    fn value(&self) -> u8 { 11 }
    fn required(&self) -> u8 { self.value() }
}
impl Report for B {
    fn value(&self) -> u8 { 22 }
    fn required(&self) -> u8 { 33 }
    fn via_default(&self) -> u8 { 44 }
}
trait Reader { fn read(&self) -> u8; }
impl Reader for Box<dyn Report> {
    fn read(&self) -> u8 { self.value() }
}
#[cfg(test)]
macro_rules! add { () => {} }
#[cfg(test)]
add!();
trait Other { fn value(&self) -> u8; }
struct C;
impl Other for C { fn value(&self) -> u8 { 55 } }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let path = "src/lib.rs";
    let changed = SOURCE.replace("fn via_default(&self) -> u8 { 44 }", "");
    saves_store_what_a_full_build_stores(
        &root,
        &db,
        &[
            (path, Some(SOURCE)),
            (path, Some(&changed)),
            (path, Some(SOURCE)),
        ],
    );
    let hits = |name: &str| {
        let store = GraphStore::open(&db).unwrap();
        let target = id(&store, path, &format!("{name}::value"));
        let sym = store.symbol_by_id(target).unwrap().unwrap();
        let direct = store.edges_to(target, Some(EdgeKind::Calls)).unwrap();
        if name == "Report" {
            assert_eq!(direct.len(), 1);
            assert_eq!((direct[0].site_line, direct[0].tier), (4, Tier::Exact));
        } else {
            assert!(direct.is_empty());
            let plan = pixel_graph::rename::plan(&store, &root, &sym, "renamed").unwrap();
            assert_eq!(
                plan.files[path].iter().map(|e| e.line).collect::<Vec<_>>(),
                [sym.start_line]
            );
        }
        let mut found: Vec<_> =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &sym)
                .unwrap()
                .into_iter()
                .map(|(edge, label)| {
                    assert_eq!(edge.tier, Tier::Probable);
                    assert_eq!(edge.dst_id, target);
                    assert_eq!(edge.site_byte, None);
                    let src = store.symbol_by_id(edge.src_id).unwrap().unwrap();
                    (edge.site_line, src.qualified, label)
                })
                .collect();
        found.sort();
        found
    };
    let default = (
        4,
        "Report::via_default".to_owned(),
        "Report::value".to_owned(),
    );
    let own = (10, "A::required".to_owned(), "Report for A".to_owned());
    let dynamic = (19, "Box::read".to_owned(), "dyn Report".to_owned());
    assert_eq!(hits("Report"), [own.clone(), dynamic.clone()]);
    assert_eq!(hits("A"), [default.clone(), own, dynamic.clone()]);
    assert_eq!(hits("B"), std::slice::from_ref(&dynamic));
    assert!(hits("C").is_empty());
    fs::write(root.join(path), &changed).unwrap();
    // Query the old target directly. A rename on stale input is separate.
    let store = GraphStore::open(&db).unwrap();
    let target = id(&store, path, "B::value");
    let sym = store.symbol_by_id(target).unwrap().unwrap();
    assert!(
        pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &sym)
            .unwrap()
            .is_empty()
    );
    update_file(&root, &db, path).unwrap();
    assert_eq!(hits("B"), [default.clone(), dynamic]);
    fs::write(
        root.join(path),
        format!("{changed}\nuse custom::Wrapper as Box;"),
    )
    .unwrap();
    update_file(&root, &db, path).unwrap();
    assert_eq!(hits("B"), [default]);
}

#[test]
fn an_item_macro_can_change_dispatch_so_the_visible_method_is_only_a_hint() {
    const LIB: &str = "pub mod paths;
use paths::Jar; pub mod store;
macro_rules! add { () => {} }
add!();
pub fn pour(j: Jar) -> u8 { j.size() }
";
    const TARGET: &str = "pub struct Jar;
impl Jar { pub fn size(&self) -> u8 { 11 } }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let path = "src/paths.rs";
    let lib = "src/lib.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(path), TARGET).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let hits = || {
        let store = GraphStore::open(&db).unwrap();
        let jar = id(&store, path, "Jar::size");
        let target = store.symbol_by_id(jar).unwrap().unwrap();
        let pour = id(&store, lib, "pour");
        let found =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap();
        for (edge, label) in &found {
            assert_eq!((edge.src_id, edge.dst_id, edge.site_line), (pour, jar, 5));
            assert_eq!(
                (edge.tier, edge.kind, edge.site_byte),
                (Tier::Probable, EdgeKind::Calls, None)
            );
            assert_eq!(label, "unexpanded macro");
            assert!(
                store
                    .edges_to(jar, Some(EdgeKind::Calls))
                    .unwrap()
                    .is_empty()
            );
            let plan = pixel_graph::rename::plan(&store, &root, &target, "capacity").unwrap();
            assert!(!plan.files.contains_key(lib));
        }
        found.len()
    };
    let index = root.join(".pixel/.pixel-mvp");
    let held = root.join(".pixel/held");
    let offline = |expected| {
        fs::rename(&index, &held).unwrap();
        assert_eq!(hits(), expected);
        assert!(!index.exists(), "a read must not recreate the index");
        fs::rename(&held, &index).unwrap();
    };
    assert_eq!(hits(), 1);
    offline(1);
    // The source and target are unchanged, but a third file can
    // change dispatch. Without the index, verify the entire generation.
    let third = "src/store.rs";
    fs::write(root.join(third), "pub struct Other;").unwrap();
    offline(0);
    // With a newer index, never mix decisions across generations.
    refresh(&root, &root.join(".pixel")).unwrap();
    assert_eq!(hits(), 0);
    update_file(&root, &db, third).unwrap();
    assert_eq!(hits(), 1);
    offline(1);
    // A competing inherent impl in a third file affects a kept site.
    fs::write(
        root.join(third),
        "impl crate::Jar { pub fn size(&self) -> u8 { 22 } }",
    )
    .unwrap();
    update_file(&root, &db, third).unwrap();
    assert_eq!(hits(), 0);
    offline(0);
    fs::write(root.join(third), "").unwrap();
    update_file(&root, &db, third).unwrap();
    assert_eq!(hits(), 1);
    offline(1);
    fs::write(root.join(lib), LIB.replace("j.size()", "0")).unwrap();
    assert_eq!(hits(), 0);
    update_file(&root, &db, lib).unwrap();
    assert_eq!(hits(), 0);
    fs::write(root.join(lib), LIB).unwrap();
    update_file(&root, &db, lib).unwrap();
    assert_eq!(hits(), 1);
    fs::write(
        root.join(path),
        TARGET.replace("impl Jar", "pub struct Other; impl Other"),
    )
    .unwrap();
    assert_eq!(hits(), 0);
    update_file(&root, &db, path).unwrap();
    let store = GraphStore::open(&db).unwrap();
    let other = store
        .symbol_by_id(id(&store, path, "Other::size"))
        .unwrap()
        .unwrap();
    assert!(
        pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &other)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_dependency_derive_can_supply_an_earlier_method_but_only_on_its_own_type() {
    const SOURCE: &str = "#[derive(extra::Earlier)]
struct Jar;
impl Jar { fn size(&self) -> u8 { 11 } }
fn pour(j: Jar) -> u8 { j.size() }
#[derive(Debug)]
struct Glass;
impl Glass { fn size(&self) -> u8 { 33 } }
fn sip(g: Glass) -> u8 { g.size() }
trait Measure { fn size(&self); }
fn unknown<T: Measure>(item: T) { item.size(); }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let path = "src/lib.rs";
    let plain = SOURCE.replace("extra::Earlier", "Debug");
    fs::write(root.join(path), SOURCE).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |derived: bool| {
        let store = GraphStore::open(&db).unwrap();
        for (name, caller, line) in [("Jar::size", "pour", 4), ("Glass::size", "sip", 8)] {
            let target = store.symbol_by_id(id(&store, path, name)).unwrap().unwrap();
            let direct = store.edges_to(target.id, Some(EdgeKind::Calls)).unwrap();
            let hints =
                pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
                    .unwrap();
            let src = id(&store, path, caller);
            if derived && name == "Jar::size" {
                assert!(direct.is_empty());
                assert_eq!(hints.len(), 1);
                let (edge, label) = &hints[0];
                assert_eq!(
                    (edge.src_id, edge.site_line, edge.tier),
                    (src, line, Tier::Probable)
                );
                assert_eq!(label, "unexpanded macro");
                let plan = pixel_graph::rename::plan(&store, &root, &target, "capacity").unwrap();
                assert_eq!(
                    plan.files[path].iter().map(|e| e.line).collect::<Vec<_>>(),
                    [3]
                );
            } else {
                assert!(hints.is_empty());
                assert_eq!(direct.len(), 1);
                assert_eq!(
                    (direct[0].src_id, direct[0].site_line, direct[0].tier),
                    (src, line, Tier::Exact)
                );
            }
        }
    };
    check(true);
    for (text, derived) in [(plain.as_str(), false), (SOURCE, true)] {
        fs::write(root.join(path), text).unwrap();
        update_file(&root, &db, path).unwrap();
        check(derived);
    }
}

#[test]
fn map_err_preserves_only_a_proven_result_success_type() {
    const SOURCE: &str = "type Alias<T> = core::result::Result<T, ()>;
struct Door;
impl Door {
    fn open() -> Result<Self, ()> { Ok(Door) }
    fn alias() -> Alias<Self> { Ok(Door) }
    fn maybe() -> Option<Self> { Some(Door) }
    fn finish(&self) -> u8 { 11 }
}
struct Other;
impl Other { fn finish(&self) -> u8 { 22 } }
trait Trap { fn map_err(self, f: fn(()) -> ()) -> Result<Other, ()>; }
impl Trap for Option<Door> { fn map_err(self, _: fn(()) -> ()) -> Result<Other, ()> { Ok(Other) } }
fn run() -> Result<u8, ()> {
    let door = Door::open().map_err(|_| ())?;
    let first = door.finish();
    let second = Door::alias().map_err(|_| ())?.finish();
    let third = Door::maybe().map_err(|_| ())?.finish();
    let fourth = Door::open().map(|_| Other)?.finish();
    Inspect::inspect(&door);
    Ok(first + second + third + fourth)
}
trait Inspect { fn inspect(&self); }
impl Inspect for Door { fn inspect(&self) {} }
impl Inspect for Other { fn inspect(&self) {} }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let path = "src/lib.rs";
    let check = |expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let door = store
            .symbol_by_id(id(&store, path, "Door::finish"))
            .unwrap()
            .unwrap();
        let run = id(&store, path, "run");
        let mut lines: Vec<_> = store
            .edges_to(door.id, Some(EdgeKind::Calls))
            .unwrap()
            .into_iter()
            .map(|edge| {
                assert_eq!((edge.src_id, edge.tier), (run, Tier::Exact));
                edge.site_line
            })
            .collect();
        lines.sort_unstable();
        assert_eq!(lines, expected);
        // Qualified trait calls consume the constructor independently of
        // method lookup. The Option edit must invalidate both decisions.
        let inspections = store
            .edges_to(id(&store, path, "Door::inspect"), Some(EdgeKind::Calls))
            .unwrap();
        assert_eq!(
            inspections
                .iter()
                .map(|e| (e.src_id, e.tier, e.site_line))
                .collect::<Vec<_>>(),
            if expected.is_empty() {
                vec![]
            } else {
                vec![(run, Tier::Exact, 19)]
            }
        );
        let plan = pixel_graph::rename::plan(&store, &root, &door, "close").unwrap();
        let mut edits: Vec<_> = plan.files[path].iter().map(|e| e.line).collect();
        edits.sort_unstable();
        assert_eq!(edits, [&[7_u32][..], expected].concat());
    };
    fs::write(root.join(path), SOURCE).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(&[15, 16]);
    let changed = SOURCE
        .replace("Door::open().map_err", "Door::maybe().map_err")
        .replace(
            "Alias<T> = core::result::Result<T, ()>",
            "Alias<T> = Option<T>",
        )
        .replace("Alias<Self> { Ok(Door)", "Alias<Self> { Some(Door)");
    fs::write(root.join(path), changed).unwrap();
    update_file(&root, &db, path).unwrap();
    check(&[]);
    fs::write(root.join(path), SOURCE).unwrap();
    update_file(&root, &db, path).unwrap();
    check(&[15, 16]);
}

#[test]
fn map_err_rechecks_a_kept_caller_after_a_constructor_or_impl_edit() {
    const LIB: &str = "pub mod paths; pub mod store;
use paths::Jar;
pub fn pour() -> Result<u8, ()> {
    let jar = Jar::open().map_err(|_| ())?;
    Ok(jar.size())
}";
    const TARGET: &str = "pub struct Jar;
impl Jar {
    pub fn open() -> Result<Self, ()> { Ok(Jar) }
    pub fn size(&self) -> u8 { 11 }
}";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let target = "src/paths.rs";
    let third = "src/store.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(target), TARGET).unwrap();
    fs::write(root.join(third), "").unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |linked| {
        let store = GraphStore::open(&db).unwrap();
        let jar = id(&store, target, "Jar::size");
        let callers = store.edges_to(jar, Some(EdgeKind::Calls)).unwrap();
        if linked {
            assert_eq!(callers.len(), 1);
            let edge = &callers[0];
            assert_eq!(
                (edge.src_id, edge.site_line, edge.tier),
                (id(&store, lib, "pour"), 5, Tier::Exact)
            );
        } else {
            assert!(callers.is_empty());
        }
    };
    check(true);
    let edit = |file, content: &str, linked| {
        fs::write(root.join(file), content).unwrap();
        update_file(&root, &db, file).unwrap();
        check(linked);
    };
    edit(
        target,
        &TARGET
            .replace("Result<Self, ()>", "Result<u8, ()>")
            .replace("Ok(Jar)", "Ok(0)"),
        false,
    );
    edit(target, TARGET, true);
    edit(
        third,
        "impl crate::Jar { pub fn open() -> Result<Self, ()> { Ok(Self) } }",
        false,
    );
    edit(third, "", true);
    edit(lib, &LIB.replace(".map_err(|_| ())", ".map(|_| 0)"), false);
    edit(lib, LIB, true);
}

#[test]
fn nested_fields_follow_each_declarations_imports_across_incremental_updates() {
    const LIB: &str = "pub mod storage; pub mod settings;
pub struct Jar;
impl Jar { pub fn size(&self) -> u8 { 11 } }
pub struct Shelf<'a> { pub config: &'a settings::Config }
impl Shelf<'_> {
    pub fn read(&self) -> u8 { self.config.jar.size() }
}
";
    const SETTINGS: &str = "use crate::storage::Jar;
pub struct Config { pub jar: Jar }";
    const STORAGE: &str = "pub struct Jar;
impl Jar { pub fn size(&self) -> u8 { 22 } }";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let settings = "src/settings.rs";
    let storage = "src/storage.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(settings), SETTINGS).unwrap();
    fs::write(root.join(storage), STORAGE).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected| {
        let store = GraphStore::open(&db).unwrap();
        let caller = id(&store, lib, "Shelf::read");
        for file in [storage, lib] {
            let jar = store
                .symbol_by_id(id(&store, file, "Jar::size"))
                .unwrap()
                .unwrap();
            let hits = store.edges_to(jar.id, Some(EdgeKind::Calls)).unwrap();
            let plan = pixel_graph::rename::plan(&store, &root, &jar, "capacity").unwrap();
            let edits = plan
                .files
                .get(lib)
                .into_iter()
                .flatten()
                .filter(|e| e.line == 6)
                .count();
            if expected == Some(file) {
                assert_eq!(hits.len(), 1, "{file}");
                assert_eq!(
                    (hits[0].src_id, hits[0].site_line, hits[0].tier),
                    (caller, 6, Tier::Exact)
                );
                assert_eq!(edits, 1);
            } else {
                assert!(hits.is_empty(), "{file}");
                assert_eq!(edits, 0);
            }
        }
    };
    check(Some(storage));
    let change = |file, content: &str, expected| {
        fs::write(root.join(file), content).unwrap();
        update_file(&root, &db, file).unwrap();
        check(expected);
    };
    change(
        settings,
        &SETTINGS.replace("storage::Jar", "Jar"),
        Some(lib),
    );
    change(
        settings,
        &SETTINGS.replace("pub jar:", "#[cfg(one)] pub jar:"),
        None,
    );
    change(settings, SETTINGS, Some(storage));
    change(storage, &STORAGE.replace("pub fn size", "fn size"), None);
    change(storage, STORAGE, Some(storage));
    change(
        lib,
        &LIB.replace("&'a settings::Config", "&'a Box<settings::Config>"),
        None,
    );
    change(lib, &LIB.replace("self.config.jar.size()", "0"), None);
    change(lib, LIB, Some(storage));
}

#[test]
fn rust_field_lookup_uses_the_declaration_scope_and_rechecks_edits_to_other_files() {
    const LIB: &str = "pub mod paths; pub mod store;
use paths::Jar;
pub struct Shelf { pub jar: Jar }
pub struct Generic<Jar> { pub jar: Jar }
pub trait Size { fn size(&self); }
impl<Jar: Size> Generic<Jar> { fn unknown(&self) { self.jar.size(); } }
pub struct Guarded {
    #[cfg(one)] pub jar: Jar,
    #[cfg(not(one))] pub jar: store::Jar,
}
impl Guarded { fn either(&self) { self.jar.size(); } }
";
    const TARGET: &str = "pub struct Jar;
impl Jar { pub fn size(&self) -> u8 { 11 } }
";
    const CALLER: &str = "pub struct Jar;
impl Jar { pub fn size(&self) -> u8 { 22 } }
use crate::Shelf; impl Shelf {
    pub fn read(&self) -> u8 { self.jar.size() }
}
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let target = "src/paths.rs";
    let caller = "src/store.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(target), TARGET).unwrap();
    fs::write(root.join(caller), CALLER).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected| {
        let store = GraphStore::open(&db).unwrap();
        let read = id(&store, caller, "Shelf::read");
        for file in [target, caller] {
            let jar = store
                .symbol_by_id(id(&store, file, "Jar::size"))
                .unwrap()
                .unwrap();
            let hits = store.edges_to(jar.id, Some(EdgeKind::Calls)).unwrap();
            let plan = pixel_graph::rename::plan(&store, &root, &jar, "capacity").unwrap();
            let edits: Vec<_> = plan
                .files
                .get(caller)
                .into_iter()
                .flatten()
                .map(|e| e.line)
                .filter(|l| *l == 4)
                .collect();
            if expected == Some(file) {
                assert_eq!(hits.len(), 1);
                let edge = &hits[0];
                assert_eq!(
                    (edge.src_id, edge.site_line, edge.tier),
                    (read, 4, Tier::Exact)
                );
                assert_eq!(edits, [4]);
            } else {
                assert!(hits.is_empty());
                assert!(edits.is_empty());
            }
            assert!(!plan.files.contains_key(lib));
        }
    };
    check(Some(target));
    let change = |file, content: &str, expected| {
        fs::write(root.join(file), content).unwrap();
        update_file(&root, &db, file).unwrap();
        check(expected);
    };
    change(
        lib,
        &LIB.replace("use paths::Jar", "use store::Jar"),
        Some(caller),
    );
    change(lib, LIB, Some(target));
    change(
        target,
        &format!("{TARGET}impl Jar {{ pub fn size(&self) -> u8 {{ 33 }} }}"),
        None,
    );
    change(target, TARGET, Some(target));
    change(caller, &CALLER.replace("self.jar.size()", "0"), None);
    change(caller, CALLER, Some(target));
}

#[test]
fn crate_roots_can_disagree_about_one_call_without_giving_rename_either_target() {
    const LIB: &str = "mod api;
use self::api::work;
pub fn start() -> u8 { work() }";
    const MAIN: &str = "mod lib; fn main() { println!(\"{}\", lib::start()); }";
    const TARGET: &str = "pub fn work() -> u8 { 22 }";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let main = "src/main.rs";
    let first = "src/api.rs";
    let second = "src/lib/api.rs";
    fs::create_dir_all(root.join("src/lib")).unwrap();
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(main), MAIN).unwrap();
    fs::write(root.join(first), "pub fn work() -> u8 { 11 }").unwrap();
    fs::write(root.join(second), TARGET).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |file: &str, via: Option<&str>, exact: bool| {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, file, "work"))
            .unwrap()
            .unwrap();
        let start = id(&store, lib, "start");
        let callers =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol).unwrap();
        let actual: Vec<_> = callers
            .iter()
            .map(|(edge, label)| {
                assert_eq!(
                    (edge.src_id, edge.dst_id, edge.site_line),
                    (start, symbol.id, 3)
                );
                assert_eq!(
                    (edge.kind, edge.tier, edge.site_byte),
                    (EdgeKind::Calls, Tier::Probable, None)
                );
                label.as_str()
            })
            .collect();
        assert_eq!(actual, via.into_iter().collect::<Vec<_>>(), "{file}");
        let direct = store.edges_to(symbol.id, Some(EdgeKind::Calls)).unwrap();
        assert_eq!(direct.len(), usize::from(exact));
        if exact {
            assert_eq!((direct[0].src_id, direct[0].tier), (start, Tier::Exact));
        } else {
            let plan = pixel_graph::rename::plan(&store, &root, &symbol, "perform").unwrap();
            assert!(!plan.files.contains_key(lib));
        }
    };
    check(first, Some("crate root src/lib.rs"), false);
    check(second, Some("crate root src/main.rs"), false);
    fs::write(root.join(main), "fn main() {}").unwrap();
    // Caller and target hashes still match. The separate root is stale.
    check(second, None, false);
    update_file(&root, &db, main).unwrap();
    check(first, None, true);
    check(second, None, false);
    fs::write(root.join(main), MAIN).unwrap();
    update_file(&root, &db, main).unwrap();
    check(second, Some("crate root src/main.rs"), false);
    // Missing a decision in one root is not a pair of proven alternatives.
    fs::write(root.join(second), "pub fn other() -> u8 { 22 }").unwrap();
    update_file(&root, &db, second).unwrap();
    check(first, None, false);
    fs::write(root.join(second), TARGET).unwrap();
    update_file(&root, &db, second).unwrap();
    check(first, Some("crate root src/lib.rs"), false);
    fs::write(root.join(lib), LIB.replace("work()", "11")).unwrap();
    update_file(&root, &db, lib).unwrap();
    check(first, None, false);
    check(second, None, false);
}

#[test]
fn tuple_variant_calls_refresh_on_constructor_shape_and_import_changes() {
    const LIB: &str = "pub mod left; pub mod right;
use left::Choice;
pub fn run() -> u8 {
    let pick = Choice::Pick(2);
    pick.score() + Choice::Pick(3).score()
}";
    const TARGET: &str = "pub enum Choice { Pick(u8) }
impl Choice { pub fn score(&self) -> u8 { 11 } }";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let left = "src/left.rs";
    let right = "src/right.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(left), TARGET).unwrap();
    fs::write(root.join(right), TARGET.replace("11", "22")).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected| {
        let store = GraphStore::open(&db).unwrap();
        let caller = id(&store, lib, "run");
        for file in [left, right] {
            let score = store
                .symbol_by_id(id(&store, file, "Choice::score"))
                .unwrap()
                .unwrap();
            let hits = store.edges_to(score.id, Some(EdgeKind::Calls)).unwrap();
            let plan = pixel_graph::rename::plan(&store, &root, &score, "points").unwrap();
            let edits = plan
                .files
                .get(lib)
                .into_iter()
                .flatten()
                .map(|edit| edit.line)
                .collect::<Vec<_>>();
            if expected == Some(file) {
                assert_eq!(hits.len(), 2, "{file}");
                for hit in hits {
                    assert_eq!(
                        (hit.src_id, hit.site_line, hit.tier),
                        (caller, 5, Tier::Exact)
                    );
                }
                assert_eq!(edits, [5, 5]);
            } else {
                assert!(hits.is_empty(), "{file}");
                assert!(edits.is_empty());
            }
        }
    };
    check(Some(left));
    let change = |file, content: &str, expected| {
        fs::write(root.join(file), content).unwrap();
        update_file(&root, &db, file).unwrap();
        check(expected);
    };
    change(left, &TARGET.replace("Pick(u8)", "Pick"), None);
    change(left, TARGET, Some(left));
    change(
        lib,
        &LIB.replace("left::Choice", "right::Choice"),
        Some(right),
    );
    change(
        lib,
        &LIB.replace("use left::Choice;", "use left::Choice; use right::Choice;"),
        None,
    );
    change(lib, LIB, Some(left));

    // An unexpanded macro could add an earlier method. The same two
    // calls now give a single probable caller line and no rename edits.
    change(lib, &format!("{LIB}\ngenerate!();"), None);
    {
        let store = GraphStore::open(&db).unwrap();
        let caller = id(&store, lib, "run");
        for file in [left, right] {
            let score = store
                .symbol_by_id(id(&store, file, "Choice::score"))
                .unwrap()
                .unwrap();
            let via = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &score)
                .unwrap();
            if file == left {
                assert_eq!(via.len(), 1);
                let (edge, label) = &via[0];
                assert_eq!(
                    (edge.src_id, edge.dst_id, edge.site_line, edge.tier),
                    (caller, score.id, 5, Tier::Probable)
                );
                assert_eq!(label, "unexpanded macro");
            } else {
                assert!(via.is_empty());
            }
        }
    }
    change(lib, LIB, Some(left));
}

#[test]
fn same_local_hints_require_distinct_methods_on_one_binding_and_one_visible_type() {
    const LIB: &str = "pub mod pool; pub mod other;
use pool::Client; use pool::connect;
fn run() {
    let c = connect();
    c.fetch_batch();
    c.flush_batch();
}";
    const POOL: &str = "pub struct Client;
impl Client {
    pub fn fetch_batch(&self) {}
    pub fn flush_batch(&self) {}
}
pub fn connect() -> Client { Client }";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let pool = "src/pool.rs";
    let other = "src/other.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(pool), POOL).unwrap();
    fs::write(root.join(other), "").unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |visible: bool| {
        let store = GraphStore::open(&db).unwrap();
        let caller = id(&store, lib, "run");
        for (name, line, peer) in [
            ("fetch_batch", 5, "flush_batch"),
            ("flush_batch", 6, "fetch_batch"),
        ] {
            let uid = id(&store, pool, &format!("Client::{name}"));
            let target = store.symbol_by_id(uid).unwrap().unwrap();
            let via = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
                .unwrap();
            assert!(
                store
                    .edges_to(uid, Some(EdgeKind::Calls))
                    .unwrap()
                    .is_empty()
            );
            let plan = pixel_graph::rename::plan(&store, &root, &target, "replacement").unwrap();
            assert!(!plan.files.contains_key(lib));
            assert_eq!(via.len(), usize::from(visible), "{name}");
            if visible {
                let (edge, label) = &via[0];
                assert_eq!(
                    (
                        edge.src_id,
                        edge.dst_id,
                        edge.site_line,
                        edge.tier,
                        edge.site_byte
                    ),
                    (caller, uid, line, Tier::Probable, None)
                );
                assert_eq!(label, &format!("same local as .{peer}()"));
            }
        }
    };
    check(true);
    let change = |file, content: &str, visible| {
        fs::write(root.join(file), content).unwrap();
        update_file(&root, &db, file).unwrap();
        check(visible);
    };
    fs::write(root.join(lib), LIB.replace("c.flush_batch();", "")).unwrap();
    check(false);
    for code in [
        LIB.replace("c.flush_batch();", "c.fetch_batch();"),
        LIB.replace("c.flush_batch();", "let c = other(); c.flush_batch();"),
        LIB.replace(
            "c.flush_batch();",
            "if let Some(c) = maybe() { c.flush_batch(); }",
        ),
        LIB.replace("let c = connect();", "let c = external::Client::new();"),
        LIB.replace("let c = connect();", "let c: &[f64] = &[];"),
        LIB.replace("use pool::Client;", ""),
        LIB.replace("c.flush_batch();", "#[cfg(test)] c.flush_batch();"),
    ] {
        change(lib, &code, false);
    }
    change(lib, LIB, true);
    change(
        other,
        "pub struct Another; impl Another { pub fn flush_batch(&self) {} }",
        false,
    );
    change(other, "", true);
    change(
        pool,
        &POOL.replace("pub fn flush_batch", "fn flush_batch"),
        false,
    );
    change(pool, POOL, true);
}

#[test]
fn virtual_workspace_keeps_the_loose_call_and_the_member_call_separate() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let db = root.join(".pixel/graph.db");
    let lib = "helper/src/lib.rs";
    let api = "helper/src/api.rs";
    let competitor = "helper/src/api/mod.rs";
    let member = "member/src/lib.rs";
    let target = "pub fn work() {}";
    let loose = "mod api; use api::work;\npub fn start() { work(); }";
    crate::mvp_adapter::git(&root, &["init", "-q"]);
    fs::create_dir(root.join(".pixel")).unwrap();
    for (file, src) in [
        ("Cargo.toml", "[workspace]\nmembers = [\"member\"]"),
        ("member/Cargo.toml", "[package]\nname = \"app\""),
        (member, "mod api; pub fn run() { api::work(); }"),
        ("member/src/api.rs", target),
        (lib, loose),
        (api, target),
    ] {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, src).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "Cargo.toml", "member", "helper"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: bool| {
        let store = GraphStore::open(&db).unwrap();
        let calls = |file, name| {
            store
                .edges_from(id(&store, file, name), Some(EdgeKind::Calls))
                .unwrap()
                .into_iter()
                .map(|e| (e.dst_id, e.tier))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            calls(member, "run"),
            [(id(&store, "member/src/api.rs", "work"), Tier::Exact)]
        );
        if expected {
            assert_eq!(
                calls(lib, "start"),
                [(id(&store, api, "work"), Tier::Exact)]
            );
        } else {
            assert!(calls(lib, "start").is_empty());
        }
    };
    check(true);
    let change = |file: &str, src: &str, expected| {
        fs::write(root.join(file), src).unwrap();
        update_file(&root, &db, file).unwrap();
        check(expected);
    };
    change(lib, "pub fn start() { work(); }", false);
    change(lib, loose, true);
    change(api, "pub fn gone() {}", false);
    change(api, target, true);
    fs::create_dir(root.join("helper/src/api")).unwrap();
    fs::write(root.join(competitor), target).unwrap();
    crate::mvp_adapter::git(&root, &["add", competitor]);
    update_file(&root, &db, competitor).unwrap();
    check(false);
}

#[test]
fn parameter_fields_follow_the_binding_and_the_field_declaration_through_updates() {
    const LIB: &str = "pub mod settings; pub mod storage;
pub struct Jar;
impl Jar { pub fn size(&self) -> u8 { 11 } }
use settings::Config;
pub fn read(arg: &mut Config) -> u8 {
    struct Config;
    arg.inner.jar.size()
}";
    const SETTINGS: &str = "use crate::storage::Jar;
pub struct Config { pub inner: Inner }
pub struct Inner { pub jar: Jar }";
    const STORAGE: &str = "pub struct Jar;
impl Jar { pub fn size(&self) -> u8 { 22 } }";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let settings = "src/settings.rs";
    let storage = "src/storage.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(settings), SETTINGS).unwrap();
    fs::write(root.join(storage), STORAGE).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected| {
        let store = GraphStore::open(&db).unwrap();
        let caller = id(&store, lib, "read");
        for file in [storage, lib] {
            let uid = id(&store, file, "Jar::size");
            let jar = store.symbol_by_id(uid).unwrap().unwrap();
            let hits = store.edges_to(uid, Some(EdgeKind::Calls)).unwrap();
            let plan = pixel_graph::rename::plan(&store, &root, &jar, "capacity").unwrap();
            let edits = plan
                .files
                .get(lib)
                .into_iter()
                .flatten()
                .filter(|e| e.line == 7)
                .count();
            let want = usize::from(expected == Some(file));
            assert_eq!(hits.len(), want, "{file}");
            assert_eq!(edits, want, "{file}");
            if want == 1 {
                assert_eq!(
                    (hits[0].src_id, hits[0].site_line, hits[0].tier),
                    (caller, 7, Tier::Exact)
                );
            }
        }
    };
    check(Some(storage));
    let change = |file, content: &str, expected| {
        fs::write(root.join(file), content).unwrap();
        update_file(&root, &db, file).unwrap();
        check(expected);
    };
    change(
        settings,
        &SETTINGS.replace("storage::Jar", "Jar"),
        Some(lib),
    );
    change(
        settings,
        &SETTINGS.replace("pub jar:", "#[cfg(one)] pub jar:"),
        None,
    );
    change(settings, SETTINGS, Some(storage));
    change(storage, &STORAGE.replace("pub fn size", "fn size"), None);
    change(storage, STORAGE, Some(storage));
    for case in [
        LIB.replace("struct Config;", "let r#arg = another();"),
        LIB.replace("struct Config;", "hide!(arg);"),
        LIB.replace("struct Config;", "hide!{arg}"),
        LIB.replace("struct Config;", "let arg = another();"),
        LIB.replace("struct Config;", "let arg: Other = another();"),
        LIB.replace("&mut Config", "Box<Config>"),
        LIB.replace("read(arg: &mut Config)", "read<Config>(arg: &mut Config)"),
        LIB.replace(
            "arg: &mut Config",
            "#[cfg(one)] arg: &mut Config, #[cfg(not(one))] arg: Other",
        ),
    ] {
        change(lib, &case, None);
    }
    change(lib, LIB, Some(storage));
}

#[test]
fn glob_import_can_shadow_a_dependency_so_only_suggest_its_qualified_calls() {
    const LIB: &str = "use foreign::prelude::*;\npub fn start() { support::api::run(); }\n";
    const DEP: &str = "pub mod api { pub fn run() {} }";
    const MANIFEST: &str = "[package]\nname='app'\nversion='1.0.0'\nedition='2024'\n[dependencies]\nforeign='1'\nsupport={path='support'}\n";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let dep = "support/src/lib.rs";
    fs::create_dir_all(root.join("support/src")).unwrap();
    fs::write(
        root.join("support/Cargo.toml"),
        "[package]\nname='support'\nversion='1.0.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(root.join("Cargo.toml"), MANIFEST).unwrap();
    fs::write(root.join(dep), DEP).unwrap();
    fs::write(root.join(lib), LIB).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |hint: bool, direct: bool| {
        let store = GraphStore::open(&db).unwrap();
        let caller = id(&store, lib, "start");
        let uid = id(&store, dep, "run");
        let target = store.symbol_by_id(uid).unwrap().unwrap();
        let via =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap();
        let hits = store.edges_to(uid, Some(EdgeKind::Calls)).unwrap();
        assert_eq!(hits.len(), usize::from(direct));
        assert_eq!(via.len(), usize::from(hint));
        if hint {
            let (edge, label) = &via[0];
            assert_eq!(
                (
                    edge.src_id,
                    edge.dst_id,
                    edge.site_line,
                    edge.tier,
                    edge.site_byte
                ),
                (caller, uid, 2, Tier::Probable, None)
            );
            assert_eq!(label, "extern prelude support (glob may shadow)");
            let plan = pixel_graph::rename::plan(&store, &root, &target, "replacement").unwrap();
            assert!(!plan.files.contains_key(lib));
        }
    };
    check(true, false);
    let change = |text: &str, hint, direct| {
        fs::write(root.join(lib), text).unwrap();
        update_file(&root, &db, lib).unwrap();
        check(hint, direct);
    };
    fs::write(root.join(lib), LIB.replace("run();", "")).unwrap();
    check(false, false);
    change(&LIB.replace("support::", "::support::"), false, true);
    change(&LIB.replace("use foreign::prelude::*;", ""), false, true);
    change(
        &LIB.replace("support::api::run();", "let _ = support::api::run;"),
        false,
        false,
    );
    change(&LIB.replace("support::api::run();", "run();"), false, false);
    change(&format!("mod support {{ {DEP} }}\n{LIB}"), false, false);
    change(&format!("use foreign::*;\n{LIB}"), false, false);
    change(
        &LIB.replace("foreign::prelude", "crate::missing"),
        false,
        false,
    );
    change(
        &LIB.replace("pub fn start", "#[cfg(any())] pub fn start"),
        false,
        false,
    );
    change(
        &format!("mod local {{ pub mod support {{ {DEP} }} }}\nuse local::*;\n{LIB}"),
        false,
        false,
    );
    change(LIB, true, false);
    fs::write(root.join(dep), "pub mod api { pub fn other() {} }").unwrap();
    update_file(&root, &db, dep).unwrap();
    let store = GraphStore::open(&db).unwrap();
    let other = store
        .symbol_by_id(id(&store, dep, "other"))
        .unwrap()
        .unwrap();
    assert!(
        pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &other)
            .unwrap()
            .is_empty()
    );
    drop(store);
    fs::write(root.join(dep), DEP).unwrap();
    update_file(&root, &db, dep).unwrap();
    check(true, false);
}

#[test]
fn one_unique_method_needs_a_full_local_or_initializer_name_and_a_visible_owner() {
    const LIB: &str = "mod pool;
use pool::JobQueue;
fn run() {
    let job_queue = connect();
    job_queue.enqueue();
}";
    const POOL: &str = "pub struct JobQueue;
impl JobQueue {
    pub fn enqueue(&self) {}
    pub fn open() -> Option<Self> { None }
}";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let pool = "src/pool.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(pool), POOL).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |label: Option<&str>| {
        let store = GraphStore::open(&db).unwrap();
        let uid = id(&store, pool, "JobQueue::enqueue");
        let target = store.symbol_by_id(uid).unwrap().unwrap();
        let via =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap();
        assert!(
            store
                .edges_to(uid, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        let plan = pixel_graph::rename::plan(&store, &root, &target, "replacement").unwrap();
        assert!(!plan.files.contains_key(lib));
        assert_eq!(via.len(), usize::from(label.is_some()));
        if let Some(expected) = label {
            let (edge, why) = &via[0];
            assert_eq!(why, expected);
            assert_eq!(
                (
                    edge.src_id,
                    edge.dst_id,
                    edge.site_line,
                    edge.tier,
                    edge.site_byte
                ),
                (id(&store, lib, "run"), uid, 5, Tier::Probable, None)
            );
        }
    };
    let named = Some("unique method, local job_queue");
    check(named);
    let change = |file, content: &str, label| {
        fs::write(root.join(file), content).unwrap();
        update_file(&root, &db, file).unwrap();
        check(label);
    };
    change(
        pool,
        &format!("{POOL}\nstruct Other; impl Other {{ fn enqueue(&self) {{}} }}"),
        None,
    );
    change(pool, POOL, named);
    let init = LIB
        .replace("use pool::JobQueue;", "")
        .replace(
            "let job_queue = connect();",
            "let Some(q) = pool::JobQueue::open() else { return };",
        )
        .replace("job_queue.enqueue", "q.enqueue");
    change(
        lib,
        &init,
        Some("unique method, initializer pool::JobQueue"),
    );
    for code in [
        init.replace("pool::JobQueue", "other::JobQueue"),
        init.replace("q.enqueue", "let q = connect(); q.enqueue"),
        LIB.replace("use pool::JobQueue;", ""),
        LIB.replace("job_queue", "queue")
            .replace("connect()", "self.queue.clone()"),
        LIB.replace("job_queue =", "job_queue: External ="),
        LIB.replace("connect()", "external::JobQueue::new()"),
        LIB.replace("job_queue", "other")
            .replace("connect()", "parse(\"JobQueue\")"),
    ] {
        change(lib, &code, None);
    }
}

#[test]
fn rust_projection_needs_a_declared_result_and_never_licenses_a_rename() {
    const LIB: &str = "mod pool;
use pool::*;
fn acquire() -> Result<Job, ()> { Ok(Job) }
fn run() -> Result<(), ()> {
    let worker = connect(); worker.next_job().commit_job();
    worker.job.commit_job();
    let pending = acquire()?;
    pending.commit_job();
    Ok(())
}";
    const POOL: &str = "pub struct Job;
impl Job { pub fn commit_job(&self) {} }
pub struct Worker { pub job: Job }
impl Worker { pub fn next_job(&self) -> Job { Job } }";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let pool = "src/pool.rs";
    // Bind through a local so that field lookup has no typed parameter.
    let code = LIB;
    fs::write(root.join(lib), code).unwrap();
    fs::write(root.join(pool), POOL).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: &[(u32, &str)]| {
        let store = GraphStore::open(&db).unwrap();
        let uid = id(&store, pool, "Job::commit_job");
        let target = store.symbol_by_id(uid).unwrap().unwrap();
        let via =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap();
        assert!(
            store
                .edges_to(uid, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        assert!(
            !pixel_graph::rename::plan(&store, &root, &target, "replacement")
                .unwrap()
                .files
                .contains_key(lib)
        );
        let caller = id(&store, lib, "run");
        let mut lines = Vec::new();
        for (edge, label) in &via {
            assert_eq!(
                (edge.src_id, edge.dst_id, edge.tier, edge.site_byte),
                (caller, uid, Tier::Probable, None)
            );
            lines.push((edge.site_line, label.as_str()));
        }
        lines.sort_unstable();
        assert_eq!(lines, expected);
    };
    let all = [
        (5, "unique method, .next_job() -> Job"),
        (6, "unique method, .job -> Job"),
        (8, "unique method, acquire()? -> Job"),
    ];
    check(&all);
    let change = |file, content: &str, expected: &[(u32, &str)]| {
        fs::write(root.join(file), content).unwrap();
        update_file(&root, &db, file).unwrap();
        check(expected);
    };
    let wrong = POOL.replace("-> Job { Job }", "-> String { String::new() }");
    fs::write(root.join(pool), &wrong).unwrap();
    check(&[]);
    change(pool, &wrong, &all[1..]);
    change(
        pool,
        &format!(
            "{POOL}\nstruct Other; impl Other {{ fn next_job(&self) -> String {{ String::new() }} }}"
        ),
        &all[1..],
    );
    change(
        pool,
        &POOL.replace("job: Job", "job: String"),
        &[all[0], all[2]],
    );
    change(
        pool,
        &format!("{POOL}\nstruct Other; impl Other {{ fn commit_job(&self) {{}} }}"),
        &[],
    );
    change(pool, POOL, &all);
    change(lib, &code.replace("acquire()?", "acquire()"), &all[..2]);
    change(
        lib,
        &code.replace(
            "pending.commit_job()",
            "let pending: External = other(); pending.commit_job()",
        ),
        &all[..2],
    );
    change(
        lib,
        &code.replace(
            "let pending = acquire()?;",
            "let Some(pending) = worker.next_job() else { return Ok(()) };",
        ),
        &all[..2],
    );
    change(
        lib,
        &code.replace("worker.next_job()", "external(worker.next_job())"),
        &all[1..],
    );
}

#[test]
fn a_stated_owner_needs_a_supported_path_and_a_matching_constructor() {
    const LIB: &str = r#"#[path = "alt.rs"]
mod app;
struct Task;
impl Task {
    fn new() -> Self { Task }
    fn run(&self) {}
}
struct Other;
impl Other { fn run(&self) {} }
"#;
    const ALT: &str = "use super::*;
fn launch(task: Task, away: external::Task) {
    task.run();
    Task::new().run();
    away.run();
    external::Task::new().run();
}
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let alt = "src/alt.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(alt), ALT).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |method: &str, expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let uid = id(&store, lib, method);
        let target = store.symbol_by_id(uid).unwrap().unwrap();
        let caller = id(&store, alt, "launch");
        let hits =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap();
        let mut lines = Vec::new();
        for (edge, label) in hits {
            assert_eq!(label, format!("unique method, stated {method}"));
            assert_eq!(
                (edge.src_id, edge.dst_id, edge.tier, edge.site_byte),
                (caller, uid, Tier::Probable, None)
            );
            lines.push(edge.site_line);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected, "{method}");
        assert!(
            store
                .edges_to(uid, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        assert!(
            !pixel_graph::rename::plan(&store, &root, &target, "replacement")
                .unwrap()
                .files
                .contains_key(alt)
        );
    };
    check("Task::run", &[3, 4]);
    check("Task::new", &[4]);
    check("Other::run", &[]);
    let change = |path, code: &str| {
        fs::write(root.join(path), code).unwrap();
        update_file(&root, &db, path).unwrap();
    };
    change(lib, &LIB.replace("-> Self { Task }", "-> Other { Other }"));
    check("Task::run", &[3]);
    change(lib, &LIB.replace("alt.rs", "different.rs"));
    check("Task::run", &[]);
    change(lib, LIB);
    change(alt, &ALT.replace("use super::*;", "use external::Task;"));
    check("Task::run", &[]);
    change(alt, ALT);
    check("Task::run", &[3, 4]);
    change(lib, &format!("{LIB}impl Task {{ fn run(&self) {{}} }}"));
    check("Task::run", &[]);
}

#[test]
fn element_calls_follow_the_declared_container_and_the_innermost_binding() {
    const SOURCE: &str =
        "pub enum Node { Nested { child: Box<Node> }, Many(Vec<Node>), Text(Box<Other>) }
impl Node {
    fn active(&self) -> bool {
        match *self {
            Node::Nested { ref child } => child.active(),
            Node::Many(ref nodes) => nodes.iter().map(|n| n.active()).all(|v| v),
            Node::Text(ref other) => other.active(),
        }
    }
}
fn prune(mut nodes: Vec<Node>, mut others: Vec<Other>) {
    nodes.retain(|n| n.active());
    for n in nodes { n.active(); }
    for n in &others { n.active(); }
    others.retain(|n| n.active());
}
fn shadow(nodes: Vec<Node>, other: Other) {
    for n in nodes { let n = &other; n.active(); }
}
fn generic<Node: Probe>(nodes: Vec<Node>) {
    for n in nodes { n.active(); }
}
pub struct Other;
trait Probe { fn active(&self) -> bool; }
impl Probe for Other { fn active(&self) -> bool { false } }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let path = "src/lib.rs";
    let callers = || {
        let store = GraphStore::open(&db).unwrap();
        let file = store.file_by_path(path).unwrap().unwrap();
        let target = store
            .symbols_in_file(file.id)
            .unwrap()
            .into_iter()
            .find(|sym| sym.qualified == "Node::active")
            .unwrap();
        let mut rows = vec![];
        for (edge, via) in
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap()
        {
            assert_eq!(edge.dst_id, target.id);
            assert_eq!(edge.tier, Tier::Probable);
            assert_eq!(edge.site_byte, None);
            let caller = store.symbol_by_id(edge.src_id).unwrap().unwrap();
            rows.push((edge.site_line, caller.name, via));
        }
        rows.sort();
        rows
    };
    saves_store_what_a_full_build_stores(&root, &db, &[(path, Some(SOURCE))]);
    assert_eq!(
        callers(),
        vec![
            (5, "active".into(), "Box<Node>".into()),
            (6, "active".into(), "Vec<Node>".into()),
            (12, "prune".into(), "Vec<Node>".into()),
            (13, "prune".into(), "Vec<Node>".into()),
        ]
    );
    let changed = SOURCE
        .replace("Box<Node>", "Box<Other>")
        .replace("Vec<Node>", "Vec<Other>");
    fs::write(root.join(path), &changed).unwrap();
    assert!(
        callers().is_empty(),
        "a stale graph cannot identify the new element"
    );
    fs::write(root.join(path), SOURCE).unwrap();
    saves_store_what_a_full_build_stores(&root, &db, &[(path, Some(&changed))]);
    assert!(
        callers().is_empty(),
        "changing only the field or parameter type retires the caller"
    );
}

#[test]
fn rust_method_pairs_need_an_independent_receiver_witness_on_every_relink() {
    const LIB: &str = "mod work;
use work::*;
fn run() {
    use crate::work::produce; let source = unknown();
    source.endpoint().transmit();
    source.payload.commit();
    let result = produce();
    result.commit();
    Online.flush();
}
fn unknown() -> Source { Source { payload: Batch } }
";
    const WORK: &str = "pub struct Channel;
pub trait SendData { fn transmit(&self); }
impl SendData for Channel { fn transmit(&self) {} }
pub struct Source { pub payload: Batch }
impl Source { pub fn endpoint(&self) -> &Channel { &Channel } }
pub struct Batch;
impl Batch { pub fn commit(&self) {} }
pub fn produce() -> Batch { Batch }
pub struct Online;
pub struct Offline;
pub trait Flush { fn flush(&self); }
impl Flush for Online { fn flush(&self) {} }
impl Flush for Offline { fn flush(&self) {} }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let work = "src/work.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(work), WORK).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |method: &str, expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let target = store
            .symbol_by_id(id(&store, work, method))
            .unwrap()
            .unwrap();
        let caller = id(&store, lib, "run");
        let mut lines = Vec::new();
        for (edge, label) in
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap()
        {
            assert_eq!(
                (edge.src_id, edge.dst_id, edge.tier, edge.site_byte),
                (caller, target.id, Tier::Probable, None)
            );
            assert!(
                label.contains(method.split_once("::").unwrap().0),
                "{label}"
            );
            lines.push(edge.site_line);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected, "{method}");
        assert!(
            store
                .edges_to(target.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
    };
    check("Channel::transmit", &[5]);
    check("Batch::commit", &[6, 8]);
    check("Online::flush", &[9]);
    check("Offline::flush", &[]);
    let save = |file: &str, text: &str| {
        fs::write(root.join(file), text).unwrap();
        update_file(&root, &db, file).unwrap();
    };
    // A tuple constructor is a value too, but calling a method on
    // that function cannot dispatch to an instance of Online.
    save(work, &WORK.replace("struct Online;", "struct Online(u8);"));
    check("Online::flush", &[]);
    save(
        work,
        &WORK
            .replace("&Channel", "&mut Channel")
            .replace("payload: Batch", "payload: Other")
            .replace("-> Batch", "-> Other"),
    );
    check("Channel::transmit", &[]);
    check("Batch::commit", &[]);
    save(
        lib,
        &LIB.replace("Online.flush()", "let Online = other(); Online.flush()"),
    );
    check("Online::flush", &[]);
    save(
        work,
        &format!("{WORK}impl Source {{ fn commit(&self) {{}} }}"),
    );
    check("Batch::commit", &[]);
}

#[test]
fn loose_workspace_calls_keep_their_entry_witness_out_of_rename() {
    // An unrelated path override prevents proving which file is the root.
    // The explicit module tree still explains why this caller may reach launch.
    const LIB: &str = "mod worker; mod service;\n#[path = \"other.rs\"] mod extra;";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let main = "src/main.rs";
    let caller = "src/worker.rs";
    let dest = "src/service.rs";
    fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(main), "fn main() {}").unwrap();
    fs::write(root.join("src/other.rs"), "").unwrap();
    fs::write(
        root.join(caller),
        "use crate::service::launch;\npub fn start() { launch(); }",
    )
    .unwrap();
    fs::write(root.join(dest), "pub fn launch() {}").unwrap();
    crate::mvp_adapter::git(&root, &["add", "src", "Cargo.toml"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: bool| {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, dest, "launch"))
            .unwrap()
            .unwrap();
        let start = id(&store, caller, "start");
        let callers =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol).unwrap();
        assert_eq!(callers.len(), usize::from(expected));
        if expected {
            let (edge, label) = &callers[0];
            assert_eq!(label, "crate root src/lib.rs");
            assert_eq!(
                (edge.src_id, edge.dst_id, edge.site_line),
                (start, symbol.id, 2)
            );
            assert_eq!(
                (edge.kind, edge.tier, edge.site_byte),
                (EdgeKind::Calls, Tier::Probable, None)
            );
        }
        assert!(
            store
                .edges_to(symbol.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        let plan = pixel_graph::rename::plan(&store, &root, &symbol, "perform").unwrap();
        assert!(!plan.files.contains_key(caller));
    };
    check(true);
    // The witness changed, even though neither endpoint did.
    fs::write(root.join(lib), "mod service;").unwrap();
    check(false);
    update_file(&root, &db, lib).unwrap();
    check(false);
    fs::write(root.join(lib), LIB).unwrap();
    update_file(&root, &db, lib).unwrap();
    check(true);
    fs::write(root.join(main), "mod worker; fn main() {}").unwrap();
    update_file(&root, &db, main).unwrap();
    check(false);
    fs::write(root.join(main), "fn main() {}").unwrap();
    update_file(&root, &db, main).unwrap();
    check(true);
}

#[test]
fn rust_payload_callers_need_the_declared_container_and_the_right_binding() {
    const LIB: &str = "mod work;
use work::*;
fn run(source: &Source) {
    if let Some(entry) = source.pending.as_ref() { entry.resume(); }
    for entry in source.queue() { entry.resume(); }
    source.current.borrow_mut().resume();
    source.queue().iter().any(|entry| entry.resume());
    source.response().resume();
    if let Some(entry) = source.pending { let entry = unknown(); entry.resume(); }
    source.queue().iter().map(convert).any(|entry| entry.resume());
    source.queue().iter().enumerate().any(|(entry, _)| entry.resume());
    source.pending.map(convert).unwrap().resume();
}
";
    const WORK: &str = "pub struct Task;
impl Task { pub fn resume(&self) -> bool { true } }
pub struct Other;
pub type Response = Task;
pub struct Source { pub pending: Option<Task>, pub current: RefCell<Task> }
impl Source {
    pub fn queue(&self) -> Vec<Task> { todo!() }
    pub fn response(&self) -> Response { todo!() }
}
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let work = "src/work.rs";
    fs::write(root.join("src/lib.rs"), LIB).unwrap();
    fs::write(root.join(work), WORK).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let target = store
            .symbol_by_id(id(&store, work, "Task::resume"))
            .unwrap()
            .unwrap();
        let mut lines = Vec::new();
        for (edge, label) in
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap()
        {
            assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
            assert!(label.contains("Task"), "{label}");
            lines.push(edge.site_line);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected);
        assert!(
            store
                .edges_to(target.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
    };
    check(&[4, 5, 6, 7, 8]);
    // The calling file is unchanged. An incompatible declaration alone
    // must retire the suggestion even if the method name is still unique.
    let changed = WORK
        .replace("<Task>", "<Other>")
        .replace("= Task;", "= Other;");
    fs::write(root.join(work), changed).unwrap();
    update_file(&root, &db, work).unwrap();
    check(&[]);
}

#[test]
fn rust_typed_patterns_keep_each_caller_with_the_binding_that_reaches_it() {
    const SOURCE: &str = "struct Job;
struct Other;
impl Job {
    fn retry(&self) -> bool { true }
    fn next() -> Result<Self, ()> { todo!() }
}
fn apply(cb: impl FnOnce(&Job)) { todo!() }
fn run(opt: Option<&Job>, items: &[Job], other: Option<Other>) {
    if let Some(x) = opt && x.retry() { x.retry(); }
    if let Ok(x) = Job::next() && x.retry() {}
    match opt { Some(x) if x.retry() => (), _ => () }
    items.iter().any(|x| x.retry());
    apply(|x| x.retry());
    if let Some(x) = opt && let Some(x) = other && x.retry() {}
    if let Some(x) = opt {} else { x.retry(); }
    match opt { Some(x) => { let x = unknown(); x.retry(); }, _ => () }
    items.iter().map(convert).any(|x| x.retry());
    other_apply(|x| x.retry());
    let apply = unknown(); apply(|x| x.retry());
    both(|x| x.retry(), |y| y.skip());
    both(|x| x.skip(), |y| y.retry());
    if let Some(x) = obtain() { x.retry(); }
}
struct Queue { pending: Option<Vec<Job>> }
fn drain(queue: Queue, selected: Option<&[Job]>) {
    let pending = queue.pending.as_deref()?;
    pending.iter().find(|x| x.retry());
    selected.unwrap_or_default().iter().any(|x| x.retry());
}
fn both(a: impl FnOnce(&Job), b: impl FnOnce(&Other)) { todo!() }
fn obtain() -> Option<&'static Job> { todo!() }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let path = "src/lib.rs";
    let check = |expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let target = store
            .symbol_by_id(id(&store, path, "Job::retry"))
            .unwrap()
            .unwrap();
        let mut lines = Vec::new();
        for (edge, label) in
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap()
        {
            assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
            assert!(label.contains("Job"), "{label}");
            lines.push(edge.site_line);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected);
        assert!(
            store
                .edges_to(target.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
    };
    fs::write(root.join(path), SOURCE).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(&[9, 10, 11, 12, 13, 20, 22, 27, 28]);
    let changed = SOURCE
        .replace("&Job", "&Other")
        .replace("[Job]", "[Other]")
        .replace("Result<Self", "Result<Other")
        .replace("&'static Job", "&'static Other")
        .replace("Vec<Job>", "Vec<Other>");
    fs::write(root.join(path), changed).unwrap();
    update_file(&root, &db, path).unwrap();
    check(&[]);
}

#[test]
fn rust_fluent_calls_need_a_constructor_and_every_intermediate_return() {
    const API: &str = "pub struct Plan;
pub struct Other;
impl Plan {
    pub fn new() -> Self { todo!() }
    pub fn change(&mut self) -> &mut Plan { todo!() }
    pub fn reset(self) -> Self { todo!() }
    pub fn try_change(&mut self) -> Result<&mut Plan, ()> { todo!() }
    pub fn replace(self) -> Other { todo!() }
    pub async fn later(self) -> Self { todo!() }
    pub fn send(&self) {}
}
impl Other { pub fn send(&self) {} }
";
    const USER: &str = "mod api;
use api::Plan;
fn run() {
    Plan::new().change().send();
    let mut p = Plan::new();
    p.reset().change()
        .send();
    Plan::new().replace().send();
    Plan::new().later().send();
    unknown::Plan::new().change().send();
    let p = unknown();
    p.change().send();
    Plan::new().try_change()?.send();
    Plan::new().try_change().send();
    Plan::new().change()?.send();
    api::Plan::new().change().send();
}
fn generic<Plan>() { Plan::new().change().send(); }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let path = "src/api.rs";
    fs::write(root.join(path), API).unwrap();
    fs::write(root.join("src/lib.rs"), USER).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let target = store
            .symbol_by_id(id(&store, path, "Plan::send"))
            .unwrap()
            .unwrap();
        let mut lines = Vec::new();
        for (edge, label) in
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap()
        {
            assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
            assert!(label.contains("Plan::new"), "{label}");
            lines.push(edge.site_line);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected);
        assert!(
            store
                .edges_to(target.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
    };
    check(&[4, 7, 13, 16]);
    // A changed return type invalidates all callers in the untouched file.
    fs::write(root.join(path), API.replace("&mut Plan", "&mut Other")).unwrap();
    update_file(&root, &db, path).unwrap();
    check(&[]);
}

#[test]
fn rust_fluent_paths_must_distinguish_same_named_builders_and_renamed_imports() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let plan = "pub struct Plan;
impl Plan {
    pub fn new() -> Self { todo!() }
    pub fn change(self) -> Self { todo!() }
    pub fn send(&self) {}
}
";
    for path in ["src/one.rs", "src/two.rs"] {
        fs::write(
            root.join(path),
            format!("{plan}{}", plan.replace("Plan", "Other")),
        )
        .unwrap();
    }
    fs::write(
        root.join("src/lib.rs"),
        "mod one;
mod two;
use one::Other as Plan;
fn run() {
    one::Plan::new().change().send();
    two::Plan::new().change().send();
    Plan::new().change().send();
}
",
    )
    .unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let store = GraphStore::open(&db).unwrap();
    for (path, line) in [("src/one.rs", 5), ("src/two.rs", 6)] {
        let target = store
            .symbol_by_id(id(&store, path, "Plan::send"))
            .unwrap()
            .unwrap();
        let hints =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap();
        assert_eq!(
            hints
                .iter()
                .map(|(edge, _)| edge.site_line)
                .collect::<Vec<_>>(),
            [line],
            "{path}"
        );
    }
}

#[test]
fn rust_projected_receivers_keep_the_type_only_across_compatible_operations() {
    const API: &str = "pub struct Task;
pub struct Other;
pub struct Queue {
    pub active: Arc<RwLock<Task>>,
    pub task: Task,
    #[serde(default)]
    pub next: Option<Task>,
    pub inactive: Arc<RwLock<Other>>,
}
impl Task {
    pub fn new() -> &'static Task { todo!() }
    pub fn load() -> Result<Self, ()> { todo!() }
    pub fn lookup() -> Result<Option<Self>, ()> { todo!() }
    pub fn retry(&self) {}
}
pub fn pending() -> Result<Option<Task>, ()> { todo!() }
";
    const USER: &str = "mod api;
use api::{Task, Queue};
fn run(queue: Queue, t: &Task) {
    queue.active.read().expect(\"locked\").retry();
    queue.task.clone().retry();
    let x = t.clone(); x.retry();
    if let Some(y) = queue.next.as_ref() { y.retry(); }
    Task::new().retry();
    let z = Task::load().map_err(log)?;
    z.retry();
    if let Some(a) = api::Task::lookup().map_err(log)? { a.retry(); }
    if let Ok(Some(b)) = api::pending() { b.retry(); }
    queue.inactive.read().expect(\"locked\").retry();
    queue.active.write().expect(\"locked\").retry();
    queue.active.read().map(convert).expect(\"locked\").retry();
    if let Some(c) = api::Task::lookup().map(convert)? { c.retry(); }
    other::Task::load().map_err(log)?.retry();
    let t = unknown(); t.clone().retry();
    {
        use api::Other as Task;
        fn aliased(task: &Task) { task.clone().retry(); }
        Task::new().retry();
        Task::load().map_err(log)?.retry();
    }
}
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let path = "src/api.rs";
    fs::write(root.join(path), API).unwrap();
    fs::write(root.join("src/lib.rs"), USER).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: &[u32], exact: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let target = store
            .symbol_by_id(id(&store, path, "Task::retry"))
            .unwrap()
            .unwrap();
        let mut lines = Vec::new();
        for (edge, label) in
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap()
        {
            assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
            assert!(label.contains("Task"), "{label}");
            lines.push(edge.site_line);
        }
        let direct = store.edges_to(target.id, Some(EdgeKind::Calls)).unwrap();
        // Keep a constructor the resolver already proves in the direct tier.
        assert_eq!(
            direct
                .iter()
                .map(|e| (e.site_line, e.tier))
                .collect::<Vec<_>>(),
            exact.iter().map(|&l| (l, Tier::Exact)).collect::<Vec<_>>()
        );
        lines.sort_unstable();
        assert_eq!(lines, expected);
    };
    check(&[4, 5, 6, 7, 8, 11, 12], &[10]);
    // The calling file did not change. Only the cloned parameter
    // still has its original type after this declaration-only edit.
    let changed = API
        .replace("<Task>", "<Other>")
        .replace("task: Task", "task: Other")
        .replace("static Task", "static Other")
        .replace("Result<Self", "Result<Other")
        .replace("Option<Self>", "Option<Other>");
    fs::write(root.join(path), changed).unwrap();
    update_file(&root, &db, path).unwrap();
    check(&[6], &[]);
}

#[test]
fn loose_workspace_method_probes_need_a_single_live_root_and_no_rename() {
    // An item macro can add another method. The inferred crate root lets
    // us explain the visible candidate, but cannot prove dispatch.
    const LIB: &str = "pub mod jars; mod worker;\nmacro_rules! add { () => {} }\nadd!();";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let main = "src/main.rs";
    let caller = "src/worker.rs";
    let dest = "src/jars.rs";
    fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(main), "fn main() {}").unwrap();
    fs::write(
        root.join(caller),
        "use crate::jars::Jar;\npub fn pour(j: Jar) -> u8 { j.size() }\n",
    )
    .unwrap();
    fs::write(
        root.join(dest),
        "pub struct Jar;\nimpl Jar { pub fn size(&self) -> u8 { 11 } }\n",
    )
    .unwrap();
    crate::mvp_adapter::git(&root, &["add", "src", "Cargo.toml"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: bool| {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, dest, "Jar::size"))
            .unwrap()
            .unwrap();
        let hits =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol).unwrap();
        assert_eq!(hits.len(), usize::from(expected));
        if expected {
            let (edge, via) = &hits[0];
            assert_eq!(via, "crate root src/lib.rs");
            assert_eq!(
                (edge.src_id, edge.site_line, edge.dst_id),
                (id(&store, caller, "pour"), 2, symbol.id)
            );
            assert_eq!(
                (edge.kind, edge.tier, edge.site_byte),
                (EdgeKind::Calls, Tier::Probable, None)
            );
        }
        assert!(
            store
                .edges_to(symbol.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        let plan = pixel_graph::rename::plan(&store, &root, &symbol, "capacity").unwrap();
        assert!(!plan.files.contains_key(caller));
    };
    check(true);
    // A competing entry cannot borrow the first one's import path.
    fs::write(root.join(main), "mod worker; fn main() {}").unwrap();
    update_file(&root, &db, main).unwrap();
    check(false);
    fs::write(root.join(main), "fn main() {}").unwrap();
    update_file(&root, &db, main).unwrap();
    check(true);
    fs::write(root.join(lib), "mod jars;").unwrap();
    check(false);
    update_file(&root, &db, lib).unwrap();
    check(false);
}

#[test]
fn loose_workspace_preserves_a_more_specific_method_chain_witness() {
    // The local chain explains dispatch even if the package root is unknown.
    // The root hypothesis should neither duplicate it nor replace that evidence.
    let (_dir, root, db) = built(RustSource::Mvp);
    fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "mod plan;\nmacro_rules! add { () => {} }\nadd!();",
    )
    .unwrap();
    let path = "src/plan.rs";
    fs::write(
        root.join(path),
        "pub struct Plan;
impl Plan {
    pub fn new() -> Self { Plan }
    pub fn change(self) -> Self { self }
    pub fn send(self) {}
}
pub fn run() { Plan::new().change().send(); }
pub struct Other;
impl Other { pub fn change(self) -> Self { self } }
",
    )
    .unwrap();
    crate::mvp_adapter::git(&root, &["add", "src", "Cargo.toml"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let store = GraphStore::open(&db).unwrap();
    let target = store
        .symbol_by_id(id(&store, path, "Plan::send"))
        .unwrap()
        .unwrap();
    let hits =
        pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap();
    assert_eq!(hits.len(), 1);
    let (edge, label) = &hits[0];
    assert_eq!((edge.src_id, edge.site_line), (id(&store, path, "run"), 7));
    assert!(label.contains("Plan::new() -> Plan::send"), "{label}");
}

#[test]
fn loose_sibling_imports_need_distinct_live_roots_and_never_license_rename() {
    const EXPORT: &str = "pub extern crate work_jobs as jobs;";
    const LIB: &str = "mod task; pub use task::Job;";
    // The dependency manifest is missing. Both imports have a plausible
    // destination under crates/, including one through a public re-export.
    let (_dir, root, db) = built(RustSource::Mvp);
    let entry = "crates/app/src/main.rs";
    let caller = "crates/app/src/run.rs";
    let facade = "crates/work/src/lib.rs";
    let dest = "crates/job-api/src/lib.rs";
    let worker = "crates/job-api/src/task.rs";
    let remote = "crates/jobs/src/lib.rs";
    let competing = "crates/job_api/src/lib.rs";
    for (path, code) in [
        ("Cargo.toml", "[workspace]\n"),
        (
            entry,
            "mod run; fn main() {}\nmacro_rules! add { () => {} }\nadd!();",
        ),
        (
            caller,
            "use job_api::Job;\npub fn start(j: Job) { j.execute(); }\npub fn run() { work::jobs::launch(); }\n",
        ),
        (facade, EXPORT),
        (dest, LIB),
        (
            worker,
            "pub struct Job;\nimpl Job { pub fn execute(&self) {} }",
        ),
        (remote, "pub fn launch() {}"),
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), code).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "crates", "Cargo.toml"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |direct: bool, indirect: bool| {
        let store = GraphStore::open(&db).unwrap();
        for (file, name, from, line, expected) in [
            (worker, "Job::execute", "start", 2, direct),
            (remote, "launch", "run", 3, indirect),
        ] {
            let symbol = store.symbol_by_id(id(&store, file, name)).unwrap().unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol)
                .unwrap();
            assert_eq!(hits.len(), usize::from(expected), "{name}");
            if expected {
                let (edge, label) = &hits[0];
                assert_eq!(
                    (edge.src_id, edge.site_line, edge.dst_id),
                    (id(&store, caller, from), line, symbol.id)
                );
                assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
                assert!(
                    label.contains(entry) && label.contains(if line == 2 { dest } else { facade }),
                    "{label}"
                );
            }
            assert!(
                store
                    .edges_to(symbol.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .is_empty()
            );
            let plan = pixel_graph::rename::plan(&store, &root, &symbol, "begin").unwrap();
            assert!(!plan.files.contains_key(caller));
        }
    };
    check(true, true);
    // Each root can change without either endpoint changing.
    fs::write(root.join(facade), "").unwrap();
    check(true, false);
    update_file(&root, &db, facade).unwrap();
    check(true, false);
    fs::write(root.join(facade), EXPORT).unwrap();
    update_file(&root, &db, facade).unwrap();
    fs::write(root.join(dest), "mod task;").unwrap();
    check(false, true);
    fs::write(root.join(dest), LIB).unwrap();
    fs::create_dir_all(root.join(competing).parent().unwrap()).unwrap();
    fs::write(root.join(competing), "pub struct Job;").unwrap();
    crate::mvp_adapter::git(&root, &["add", competing]);
    update_file(&root, &db, competing).unwrap();
    check(false, true);
    fs::write(root.join(entry), "fn main() {}").unwrap();
    check(false, false);
}

#[test]
fn loose_sibling_leaf_crates_do_not_need_a_macro_or_a_module_declaration() {
    // Removing a manifest should not hide a qualified call between two
    // single-file libraries. A declared package owns its dependency list.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    crate::mvp_adapter::git(&root, &["init", "-q"]);
    let db = root.join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let src = "crates/client/src/lib.rs";
    let dst = "crates/jobs/src/lib.rs";
    for (path, code) in [
        ("Cargo.toml", "[workspace]"),
        (src, "pub fn start() { jobs::launch(); }"),
        (dst, "pub fn launch() {}"),
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), code).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "crates", "Cargo.toml"]);
    let count = || {
        build_graph_from(&root, &db, RustSource::Mvp).unwrap();
        let store = GraphStore::open(&db).unwrap();
        let target = store
            .symbol_by_id(id(&store, dst, "launch"))
            .unwrap()
            .unwrap();
        pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
            .unwrap()
            .len()
    };
    assert_eq!(count(), 1);
    fs::write(
        root.join("crates/client/Cargo.toml"),
        "[package]\nname='client'\nversion='0.1.0'",
    )
    .unwrap();
    crate::mvp_adapter::git(&root, &["add", "crates/client/Cargo.toml"]);
    assert_eq!(count(), 0);
}

#[test]
fn generic_bounds_explain_a_trait_contract_without_guessing_an_implementation() {
    const API: &str = "pub trait Report { fn send(&self) {} }
pub trait Failure { fn fail() {} }
pub trait Channel { type Error: Failure; }
pub struct Local;
impl Report for Local { fn send(&self) {} }
pub trait Alternate { fn fail() {} }
";
    const CODE: &str = "mod api; mod rival;
use api::{Report as Output, Channel, Failure};
pub fn report<T>(v: &T) where T: Output { v.send(); }
pub fn relay<T: Channel>() { T::Error::fail(); }
pub fn shadow<T: Output>(v: T) { let v = unknown(); v.send(); }
pub fn loose<T>(v: T) { v.send(); }
pub fn competing<T: Output + Clone>(v: T) { v.send(); }
pub fn unrelated<T: Output>(v: T, other: api::Local) { other.send(); }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let path = "src/lib.rs";
    let api = "src/api.rs";
    fs::write(root.join(api), API).unwrap();
    fs::write(root.join(path), CODE).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |report: bool, failure: bool| {
        let store = GraphStore::open(&db).unwrap();
        for (target, caller, line, expected) in [
            ("Report::send", "report", 3, report),
            ("Failure::fail", "relay", 4, failure),
        ] {
            let symbol = store
                .symbol_by_id(id(&store, api, target))
                .unwrap()
                .unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol)
                .unwrap();
            assert_eq!(hits.len(), usize::from(expected), "{target}");
            if expected {
                let (edge, label) = &hits[0];
                assert_eq!(
                    (edge.src_id, edge.site_line, edge.dst_id),
                    (id(&store, path, caller), line, symbol.id)
                );
                assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
                assert!(label.contains("bound"), "{label}");
            }
            assert!(
                store
                    .edges_to(symbol.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .is_empty()
            );
            let plan = pixel_graph::rename::plan(&store, &root, &symbol, "changed").unwrap();
            assert!(!plan.files.contains_key(path));
        }
    };
    check(true, true);
    // A competing trait in a different module must not change the
    // declaration selected by the signature's explicit use.
    let rival = "src/rival.rs";
    fs::write(root.join(rival), "pub trait Report { fn send(&self) {} }").unwrap();
    crate::mvp_adapter::git(&root, &["add", rival]);
    update_file(&root, &db, rival).unwrap();
    check(true, true);
    // The projected bound itself can be conditionally replaced.
    let hidden = API.replace(
        "type Error: Failure;",
        "#[cfg(any())] type Error: Failure; #[cfg(not(any()))] type Error;",
    );
    fs::write(root.join(api), hidden).unwrap();
    update_file(&root, &db, api).unwrap();
    check(true, false);
    fs::write(
        root.join(api),
        API.replace("Error: Failure", "Error: Alternate"),
    )
    .unwrap();
    update_file(&root, &db, api).unwrap();
    check(true, false);
    fs::write(
        root.join(path),
        CODE.replace("where T: Output", "where T: Clone"),
    )
    .unwrap();
    update_file(&root, &db, path).unwrap();
    check(false, false);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(false, false);
}

#[test]
fn rust_module_paths_need_an_unambiguous_library_and_live_imports() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "crates/work-jobs/src/lib.rs";
    let jobs = "crates/work-jobs/src/jobs.rs";
    let bench = "crates/app/benches/check.rs";
    let main = "crates/app/src/main.rs";
    let child = "crates/app/src/checks/run.rs";
    let import = "use work_jobs::jobs;\n#[path = \"checks/run.rs\"] mod checks;";
    let put = |path: &str, body: &str| {
        let p = root.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    };
    put("Cargo.toml", "[workspace]\n");
    put(lib, "pub mod jobs;");
    put(jobs, "pub fn launch() {}");
    put(
        bench,
        "fn run() { work_jobs::jobs::launch(); } make_bench!();",
    );
    put(main, import);
    put(child, "use super::*;\nfn check() { jobs::launch(); }");
    put(
        "crates/app/benches/alias.rs",
        "use unrelated as work_jobs; fn wrong() { work_jobs::jobs::launch(); }",
    );
    put(
        "crates/app/benches/shadow.rs",
        "mod work_jobs {} fn wrong() { work_jobs::jobs::launch(); }",
    );
    // A published crate with the same name wins over a nearby directory.
    put(
        "crates/client/Cargo.toml",
        "[package]\nname='client'\nversion='1.0.0'\n[dependencies]\nwork-jobs='1'\n",
    );
    put(
        "crates/client/src/lib.rs",
        "fn wrong() { work_jobs::jobs::launch(); } make_items!();",
    );
    crate::mvp_adapter::git(&root, &["add", "crates", "Cargo.toml"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |direct: bool, inherited: bool| {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, jobs, "launch"))
            .unwrap()
            .unwrap();
        let hits =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol).unwrap();
        assert_eq!(
            hits.len(),
            usize::from(direct) + usize::from(inherited),
            "{hits:?}"
        );
        for (path, name, line, expected) in
            [(bench, "run", 1, direct), (child, "check", 2, inherited)]
        {
            let src = id(&store, path, name);
            assert_eq!(
                hits.iter().any(|(e, reason)| e.src_id == src
                    && e.site_line == line
                    && e.site_byte.is_none()
                    && e.tier == Tier::Probable
                    && reason.contains(lib)),
                expected,
                "{hits:?}"
            );
        }
        assert!(
            store
                .edges_to(symbol.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        let plan = pixel_graph::rename::plan(&store, &root, &symbol, "start").unwrap();
        assert!(!plan.files.contains_key(bench) && !plan.files.contains_key(child));
    };
    check(true, true);
    put(main, &import.replace("work_jobs", "other"));
    check(true, false);
    update_file(&root, &db, main).unwrap();
    check(true, false);
    put(main, import);
    update_file(&root, &db, main).unwrap();
    check(true, true);
    put(lib, "mod jobs;");
    check(false, false);
    update_file(&root, &db, lib).unwrap();
    check(false, false);
    put(lib, "pub mod jobs;");
    update_file(&root, &db, lib).unwrap();
    check(true, true);
    // Cargo normalizes both directory names to the same crate name.
    let rival = "crates/work_jobs/src/lib.rs";
    put(rival, "pub mod jobs;");
    crate::mvp_adapter::git(&root, &["add", rival]);
    update_file(&root, &db, rival).unwrap();
    check(false, false);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(false, false);
}

#[test]
fn literal_module_callers_need_one_live_parent_and_keep_rename_strict() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let parent = "src/dispatch/choice.rs";
    let entry = "src/dispatch/mod.rs";
    let child = "src/dispatch/selected.rs";
    let declaration = "#[cfg(feature=\"fast\")]\n#[path=\"selected.rs\"] mod imp;";
    let body = "use crate::args::Options as Args;\nuse super::submit;\npub fn run(opt: &Args) {\n opt.check();\n submit();\n crate::finish();\n}";
    fs::create_dir_all(root.join("src/dispatch")).unwrap();
    fs::write(root.join(entry), "mod choice;").unwrap();
    fs::write(root.join(lib), "mod args; mod dispatch; fn finish() {}").unwrap();
    fs::write(
        root.join("src/args.rs"),
        "pub struct Options; impl Options { pub fn check(&self) {} }",
    )
    .unwrap();
    let write =
        |decl: &str| fs::write(root.join(parent), format!("fn submit() {{}}\n{decl}")).unwrap();
    write(declaration);
    fs::write(root.join(child), body).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: bool| {
        let store = GraphStore::open(&db).unwrap();
        let caller = id(&store, child, "run");
        for (path, name, line) in [
            ("src/args.rs", "Options::check", 4),
            (parent, "submit", 5),
            (lib, "finish", 6),
        ] {
            let target = store.symbol_by_id(id(&store, path, name)).unwrap().unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
                .unwrap();
            assert_eq!(hits.len(), usize::from(expected), "{name} {hits:?}");
            if expected {
                let (edge, label) = &hits[0];
                assert_eq!(
                    (edge.src_id, edge.site_line, edge.tier, edge.site_byte),
                    (caller, line, Tier::Probable, None)
                );
                assert!(
                    label.contains(parent) && label.contains(entry) && label.contains(lib),
                    "{label}"
                );
            }
            assert!(
                store
                    .edges_to(target.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .is_empty()
            );
            let plan = pixel_graph::rename::plan(&store, &root, &target, "changed").unwrap();
            assert!(!plan.files.contains_key(child));
        }
    };
    check(true);
    // Two declarations of one file could compile it with different bindings.
    write(&format!(
        "{declaration}\n#[path=\"./selected.rs\"] mod other;"
    ));
    check(false);
    update_file(&root, &db, parent).unwrap();
    check(false);
    write("#[cfg(any())] #[path=\"selected.rs\"] mod imp;");
    update_file(&root, &db, parent).unwrap();
    check(false);
    write(declaration);
    update_file(&root, &db, parent).unwrap();
    check(true);
    // The parent itself has to be reachable from the crate root.
    fs::write(root.join(entry), "// detached").unwrap();
    check(false);
    update_file(&root, &db, entry).unwrap();
    check(false);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(false);
}

#[test]
fn match_callers_need_the_selected_field_or_agreement_across_all_arms() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let jobs = "src/jobs.rs";
    let types = r#"pub struct Queue;
pub struct Other;
pub enum Event { Ready { work: Queue }, Later { work: Other } }
impl Queue {
    pub fn first() -> Self { Queue }
    pub fn second() -> Queue { Queue }
    pub fn tune(self) -> Self { self }
    pub fn flush(&self) {}
}
impl Other { pub fn flush(&self) {} }
"#;
    let callers = r#"mod jobs;
use jobs::Event;
fn handle(e: Event) {
    match e {
        Event::Ready { work } => work.flush(),
        Event::Later { work } => work.flush(),
    }
}
fn start(ok: bool) {
    let next = match ok {
        true => { jobs::Queue::first().tune() }
        false => jobs::Queue::second().tune(),
    };
    next.flush();
}
fn renamed(e: Event) {
    match e {
        Event::Ready { work: job } => job.flush(),
        _ => ()
    }
}
fn mixed(ok: bool) {
    let choice = match ok {
        true => jobs::Queue::first().tune(),
        false => { let q = jobs::Queue::second(); q.tune() }
    };
    choice.flush();
}
"#;
    fs::write(root.join(jobs), types).unwrap();
    fs::write(root.join(lib), callers).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let target = store
            .symbol_by_id(id(&store, jobs, "Queue::flush"))
            .unwrap()
            .unwrap();
        let hits =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap();
        let mut lines = Vec::new();
        for (edge, _) in &hits {
            assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
            lines.push(edge.site_line);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected, "{hits:?}");
        assert!(
            store
                .edges_to(target.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        let plan = pixel_graph::rename::plan(&store, &root, &target, "send").unwrap();
        assert!(!plan.files.contains_key(lib));
    };
    check(&[5, 14, 18]);
    // The local still spells Queue in both arms, but a setter may switch types.
    let changed = types.replace(
        "tune(self) -> Self { self }",
        "tune(self) -> Other { Other }",
    );
    fs::write(root.join(jobs), &changed).unwrap();
    update_file(&root, &db, jobs).unwrap();
    check(&[5, 18]);
    fs::write(
        root.join(jobs),
        changed.replace("work: Queue", "work: Other"),
    )
    .unwrap();
    update_file(&root, &db, jobs).unwrap();
    check(&[]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(&[]);
}

#[test]
fn conversion_callers_keep_identity_and_competing_impls_out_of_rename() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let types = "src/model.rs";
    let declarations = r#"pub struct Input;
pub struct Owned;
pub struct Borrowed;
pub enum Request { Add { #[arg(long)] value: Input } }
impl From<Input> for Owned { fn from(_: Input) -> Self { Owned } }
impl From<&Input> for Borrowed { fn from(_: &Input) -> Self { Borrowed } }
"#;
    let callers = r#"mod model;
use model::{Input, Owned, Borrowed, Request};
fn convert(input: Input, same: Owned) {
    Borrowed::from(&input);
    Owned::from(input);
    Owned::from(same);
}
fn add(req: Request) {
    match req {
        Request::Add { value } => { Owned::from(value); }
    }
}
fn load() -> Input { Input }
fn opaque() { Borrowed::from(&load()); }
fn keep(same: Owned) -> Owned { same }
fn identity(same: Owned) { Owned::from(keep(same)); }
#[cfg(any())]
fn disabled(value: Input) { Owned::from(value); }
"#;
    fs::write(root.join(types), declarations).unwrap();
    fs::write(root.join(lib), callers).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |owned: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        for (name, expected) in [("Owned::from", owned), ("Borrowed::from", &[4, 14][..])] {
            let target = store
                .symbol_by_id(id(&store, types, name))
                .unwrap()
                .unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
                .unwrap();
            let mut lines = Vec::new();
            for (edge, label) in &hits {
                assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
                assert!(label.contains("From<"), "{label}");
                lines.push(edge.site_line);
            }
            lines.sort_unstable();
            assert_eq!(lines, expected, "{name} {hits:?}");
            assert!(
                store
                    .edges_to(target.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .is_empty()
            );
            let plan = pixel_graph::rename::plan(&store, &root, &target, "convert_from").unwrap();
            assert!(!plan.files.contains_key(lib));
        }
    };
    check(&[5, 10]);
    // The local path still names Owned. A second conversion invalidates
    // the unique implementation witness, including for unchanged callers.
    let rival = "impl From<u16> for Owned { fn from(_: u16) -> Self { Owned } }";
    fs::write(root.join(types), format!("{declarations}{rival}")).unwrap();
    update_file(&root, &db, types).unwrap();
    check(&[]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(&[]);
    fs::write(root.join(types), declarations).unwrap();
    update_file(&root, &db, types).unwrap();
    check(&[5, 10]);
}

#[test]
fn trait_dispatch_preserves_the_signature_and_skips_guarded_implementations() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let types = "src/model.rs";
    let definitions = r#"pub trait Draw {
    fn draw(&self);
    fn enabled(&self) -> bool { false }
}
pub struct Pen;
impl Draw for Pen { fn draw(&self) {} }
pub struct Ink;
impl Draw for Ink { fn draw(&self) {} }
"#;
    let input = r#"mod model;
use model::Draw;
fn run(item: &dyn Draw) {
    item.draw();
    if item.enabled() { item.draw(); }
}
fn specific(pen: &model::Pen) { pen.draw(); }
trait Other { fn draw(&self); }
fn other(item: &dyn Other) { item.draw(); }
"#;
    fs::write(root.join(types), definitions).unwrap();
    fs::write(root.join(lib), input).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |visible: bool| {
        let store = GraphStore::open(&db).unwrap();
        for name in ["Pen::draw", "Ink::draw"] {
            let target = store
                .symbol_by_id(id(&store, types, name))
                .unwrap()
                .unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
                .unwrap();
            let calls: Vec<_> = hits
                .iter()
                .filter(|(_, via)| via.starts_with("possible implementation"))
                .collect();
            assert!(calls.iter().all(|(_, via)| via.ends_with("Draw::draw")));
            assert_eq!(calls.len(), usize::from(visible), "{name} {hits:?}");
            if let Some((edge, _)) = calls.first() {
                assert_eq!(
                    (edge.site_line, edge.tier, edge.site_byte),
                    (4, Tier::Probable, None)
                );
            }
            assert!(
                store
                    .edges_to(target.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .iter()
                    .all(|edge| edge.site_line == 7 && name == "Pen::draw")
            );
        }
        let direct = store
            .edges_to(id(&store, types, "Draw::draw"), Some(EdgeKind::Calls))
            .unwrap();
        assert_eq!(direct.len(), 2);
        assert!(direct.iter().all(|e| e.tier == Tier::Exact));
    };
    check(true);
    // The dynamic call still goes to Draw, but a default body changes
    // which implementations can inherit it. Require a bodyless signature.
    let default = definitions.replacen("draw(&self);", "draw(&self) {}", 1);
    fs::write(root.join(types), default).unwrap();
    update_file(&root, &db, types).unwrap();
    check(false);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(false);
    fs::write(root.join(types), definitions).unwrap();
    update_file(&root, &db, types).unwrap();
    check(true);
}

#[test]
fn projected_error_preserves_the_trait_and_checks_the_declaring_file() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let traits = "src/contract.rs";
    let types = "src/model.rs";
    let declarations = "pub trait Report { fn fail(); }\npub trait Sink { type Error: Report; }\n";
    fs::write(root.join(traits), declarations).unwrap();
    fs::write(root.join(types),"use crate::contract::Report;\npub struct Failure;\nimpl Report for Failure { fn fail() {} }\n").unwrap();
    fs::write(root.join(lib),"mod contract;\nmod model;\nuse contract::{Report,Sink};\nfn run<S: Sink>() { S::Error::fail(); }\n").unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |visible: bool| {
        let store = GraphStore::open(&db).unwrap();
        let target = store
            .symbol_by_id(id(&store, types, "Failure::fail"))
            .unwrap()
            .unwrap();
        let hits =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap();
        assert_eq!(hits.len(), usize::from(visible), "{hits:?}");
        if let Some((edge, via)) = hits.first() {
            assert_eq!(edge.site_line, 4);
            assert!(via.contains("Report::fail"));
            let plan = pixel_graph::rename::plan(&store, &root, &target, "report_failure").unwrap();
            assert!(!plan.files.contains_key(lib));
        }
    };
    check(true);
    // The target and caller are unchanged. Stale trait evidence alone
    // must hide this suggestion, even before a refresh.
    fs::write(
        root.join(traits),
        declarations.replace("type Error: Report", "type Error"),
    )
    .unwrap();
    check(false);
    update_file(&root, &db, traits).unwrap();
    check(false);
    fs::write(root.join(traits), declarations).unwrap();
    update_file(&root, &db, traits).unwrap();
    check(true);
}

#[test]
fn trait_slice_callers_follow_membership_not_every_provider() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let items = "src/items.rs";
    let source = "pub trait Report { fn value(&self); }
pub struct A;
pub struct B;
impl Report for A { fn value(&self) {} }
impl Report for B { fn value(&self) {} }
pub const REPORTS: &[&dyn Report] = &[
    &A, // B is a valid provider but cannot receive these calls.
];
";
    let caller = "mod items;
use items::{REPORTS as LIST, Report, B};
fn run() {
    for item in LIST.iter() { item.value(); }
    for &item in LIST.iter() { item.value(); }
    for item in LIST.iter().copied() { item.value(); }
    for (_, item) in LIST.iter().enumerate() { item.value(); }
}
fn other() {
    for item in LIST.iter() { let item = &B; item.value(); }
    for item in LIST.iter() { if skip(*item) { continue; } item.value(); }
    for item in LIST.iter() { if !skip(*item) { item.value(); } }
    for item in LIST.iter().filter(|x| !skip(**x)) { item.value(); }
    for item in LIST.iter() { if skip(*item) { break; } item.value(); }
    for item in LIST.iter() { if skip(*item) { return; } item.value(); }
}
fn skip(_: &dyn Report) -> bool { true }
fn shadow(values: &[&dyn Report]) {
    for item in values.iter() { item.value(); }
}
";
    fs::write(root.join(items), source).unwrap();
    fs::write(root.join(lib), caller).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    let check = |a: &[u32], b: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        for (name, expected) in [("A::value", a), ("B::value", b)] {
            let target = store
                .symbol_by_id(id(&store, items, name))
                .unwrap()
                .unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
                .unwrap();
            let mut lines = Vec::new();
            for (edge, via) in hits {
                if via == "possible implementation of Report::value" {
                    assert_eq!(edge.tier, Tier::Probable);
                    assert_eq!(edge.site_byte, None);
                    lines.push(edge.site_line);
                }
            }
            lines.sort_unstable();
            assert_eq!(lines, expected, "{name}");
            let plan = pixel_graph::rename::plan(&store, &root, &target, "renamed").unwrap();
            assert!(
                !plan
                    .files
                    .get(lib)
                    .is_some_and(|edits| edits.iter().any(|e| (4..=7).contains(&e.line)))
            );
        }
    };
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(&[4, 5, 6, 7], &[]);
    fs::write(root.join(items), source.replace("&A,", "&B,")).unwrap();
    check(&[], &[]);
    update_file(&root, &db, items).unwrap();
    check(&[], &[4, 5, 6, 7]);
    fs::write(
        root.join(lib),
        caller.replace("item.value(); }", "let _ = item; }"),
    )
    .unwrap();
    update_file(&root, &db, lib).unwrap();
    check(&[], &[]);
    fs::write(root.join(lib), caller).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(&[], &[4, 5, 6, 7]);
}

#[test]
fn loose_trait_calls_need_the_same_entry_and_a_current_declaration() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let main = "src/main.rs";
    let caller = "src/run.rs";
    let providers = "src/model.rs";
    let contract = "src/api.rs";
    let entry = "mod api; mod run; mod model;\n#[path = \"other.rs\"] mod extra;";
    let signature = "pub trait Report { fn render(&self); }";
    let calls = "use crate::{api::Report, model::LIST};
pub fn run(report: &dyn Report) {
    report.render();
    for item in LIST.iter() { item.render(); }
}
trait Local { fn show(&self); }
struct X;
impl Local for X { fn show(&self) {} }
fn same(x: &dyn Local) { x.show(); }";
    let model = "use crate::api::Report;
pub struct A;
impl Report for A { fn render(&self) {} }
pub const LIST: &[&dyn Report] = &[&A];";
    fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
    for (file, body) in [
        (lib, entry),
        (main, "fn main() {}"),
        (contract, signature),
        (caller, calls),
        (providers, model),
        ("src/other.rs", ""),
    ] {
        fs::write(root.join(file), body).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "src", "Cargo.toml"]);
    let build = || build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, providers, "A::render"))
            .unwrap()
            .unwrap();
        let hints =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol).unwrap();
        let mut lines = Vec::new();
        for (edge, via) in hints {
            assert_eq!(edge.src_id, id(&store, caller, "run"));
            assert_eq!(edge.tier, Tier::Probable);
            assert_eq!(edge.site_byte, None);
            assert_eq!(
                via,
                "possible implementation of Report::render via crate root src/lib.rs"
            );
            lines.push(edge.site_line);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected);
        assert!(
            store
                .edges_to(symbol.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        let plan = pixel_graph::rename::plan(&store, &root, &symbol, "draw").unwrap();
        assert!(!plan.files.contains_key(caller));
    };
    let save = |path, source: &str| {
        fs::write(root.join(path), source).unwrap();
        update_file(&root, &db, path).unwrap();
    };
    build();
    check(&[3, 4]);
    for (path, body) in [(lib, entry), (contract, signature)] {
        fs::write(root.join(path), format!("{body}\n// changed")).unwrap();
        check(&[]);
        // A self-contained call needs neither of these external witnesses.
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, caller, "X::show"))
            .unwrap()
            .unwrap();
        let local =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol).unwrap();
        assert_eq!(local.len(), 1);
        assert_eq!(local[0].1, "possible implementation of Local::show");
        fs::write(root.join(path), body).unwrap();
    }
    save(contract, "pub trait Report { fn render(&self) {} }");
    check(&[]);
    save(contract, signature);
    check(&[3, 4]);
    save(providers, &model.replace("&[&A]", "&[]"));
    check(&[3]);
    save(providers, model);
    save(caller, &calls.replace("report.render();", ""));
    check(&[4]);
    save(caller, calls);
    save(main, "mod api; mod model; fn main() {}");
    check(&[]);
    build();
    check(&[]);
    save(main, "fn main() {}");
    check(&[3, 4]);
}

#[test]
fn loose_binary_can_import_a_manifest_library_through_its_public_export() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let entry = "crates/app/main.rs";
    let caller = "crates/app/start.rs";
    let facade = "crates/work/src/lib.rs";
    let provider = "crates/jobs/src/lib.rs";
    let manifest = "crates/work/Cargo.toml";
    let dependency = "[package]\nname='work'\nversion='1.0.0'\n[dependencies]\nworker-backend={path='../jobs'}\n";
    let export = "pub extern crate worker_backend as jobs;";
    for (path, code) in [
        ("Cargo.toml", "[workspace]\n"),
        (entry, "mod start; fn main() {}"),
        (
            caller,
            "use work::jobs::Job;\npub fn run(j: Job) { j.execute(); }",
        ),
        (manifest, dependency),
        (facade, export),
        (
            "crates/jobs/Cargo.toml",
            "[package]\nname='worker-backend'\nversion='1.0.0'\n",
        ),
        (
            provider,
            "pub struct Job; impl Job { pub fn execute(&self) {} }",
        ),
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), code).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "crates", "Cargo.toml"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |visible: bool| {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, provider, "Job::execute"))
            .unwrap()
            .unwrap();
        let hits =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol).unwrap();
        assert_eq!(hits.len(), usize::from(visible), "{hits:?}");
        if let Some((edge, why)) = hits.first() {
            assert_eq!(
                (edge.src_id, edge.site_line, edge.tier, edge.site_byte),
                (id(&store, caller, "run"), 2, Tier::Probable, None)
            );
            assert!(
                why.contains(entry) && why.contains(facade) && why.contains(provider),
                "{why}"
            );
        }
        let plan = pixel_graph::rename::plan(&store, &root, &symbol, "begin").unwrap();
        assert!(!plan.files.contains_key(caller));
    };
    check(true);
    fs::write(root.join(facade), "").unwrap();
    check(false);
    update_file(&root, &db, facade).unwrap();
    check(false);
    fs::write(root.join(facade), export).unwrap();
    update_file(&root, &db, facade).unwrap();
    check(true);
    fs::write(
        root.join(manifest),
        dependency.replace("{path='../jobs'}", "'1'"),
    )
    .unwrap();
    update_file(&root, &db, manifest).unwrap();
    check(false);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(false);
}

#[test]
fn loose_cargo_targets_share_library_lookup_but_not_rename_edges() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "crates/work/src/lib.rs";
    let bench = "crates/time/benches/profile.rs";
    let example = "crates/work/examples/simple.rs";
    let harness = "crates/work/tests/all/main.rs";
    let child = "crates/work/tests/all/start.rs";
    let other = "crates/time/src/lib.rs";
    let jobs = "crates/work/src/jobs.rs";
    let code = "use work::Job;\npub fn run(j: Job) { j.execute(); }";
    let call = "use parallel::prelude::*;\npub fn trigger() { work::jobs::launch(); }";
    for (path, body) in [
        ("Cargo.toml", "[workspace]"),
        (lib, "pub mod jobs; pub use jobs::Job;"),
        (
            jobs,
            "pub struct Job; impl Job { pub fn execute(&self) {} }\npub fn launch() {} pub fn ready() {}",
        ),
        (bench, code),
        (example, code),
        (harness, "mod start;"),
        (
            child,
            &format!("{code}\npub fn known() {{ work::jobs::ready(); }}"),
        ),
        ("crates/time/src/main.rs", "fn main() {}"),
        ("crates/time/misc/profile.rs", code),
        (other, call),
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), body).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "crates", "Cargo.toml"]);
    let build = || build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |method: &str, expected: &[(&str, &str, &str)]| {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, jobs, method))
            .unwrap()
            .unwrap();
        let hits =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol).unwrap();
        assert_eq!(hits.len(), expected.len(), "{method} {hits:?}");
        let plan = pixel_graph::rename::plan(&store, &root, &symbol, "begin").unwrap();
        for &(src, entry, name) in expected {
            let (edge, via) = hits
                .iter()
                .find(|(e, _)| e.src_id == id(&store, src, name))
                .unwrap();
            assert_eq!(
                (edge.site_line, edge.tier, edge.site_byte),
                (2, Tier::Probable, None)
            );
            assert!(via.contains(entry) && via.contains(lib), "{via}");
            assert!(!plan.files.contains_key(src));
        }
        assert!(
            store
                .edges_to(symbol.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
    };
    let save = |path, body: &str| {
        fs::write(root.join(path), body).unwrap();
        update_file(&root, &db, path).unwrap();
    };
    build();
    let all = [
        (bench, bench, "run"),
        (example, example, "run"),
        (child, harness, "run"),
    ];
    let direct = [(other, other, "trigger")];
    check("Job::execute", &all);
    check("launch", &direct);
    fs::write(root.join(harness), "").unwrap();
    check("Job::execute", &all[..2]);
    {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, jobs, "ready"))
            .unwrap()
            .unwrap();
        let hits =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].1, format!("crate root {lib}"));
    }
    save(harness, "");
    check("Job::execute", &all[..2]);
    save(harness, "mod start;");
    check("Job::execute", &all);
    for shadow in [
        "use extra::prelude::*;",
        "mod parallel { pub mod prelude { pub mod work {} } }",
        "mod work {}",
    ] {
        save(other, &format!("{shadow}\n{call}"));
        check("launch", &[]);
    }
    save(other, call);
    check("launch", &direct);
    save(lib, "pub mod jobs;");
    check("Job::execute", &[]);
    build();
    check("Job::execute", &[]);
}

#[test]
fn loose_test_driver_can_connect_two_children_without_a_library_root() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let entry = "tests/suite.rs";
    let src = "tests/cases.rs";
    let dest = "tests/support.rs";
    fs::create_dir_all(root.join("tests")).unwrap();
    for (path, body) in [
        ("Cargo.toml", "[workspace]"),
        (entry, "mod support; mod cases;"),
        (
            src,
            "use crate::support::Dir;\nfn setup(dir:&Dir){dir.create();}",
        ),
        (dest, "pub struct Dir; impl Dir { pub fn create(&self) {} }"),
        ("src/other.rs", ""),
        (
            "src/main.rs",
            "#[path=\"other.rs\"] mod extra; fn main() {}",
        ),
    ] {
        fs::write(root.join(path), body).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "tests", "src", "Cargo.toml"]);
    let check = |n| {
        let store = GraphStore::open(&db).unwrap();
        let method = store
            .symbol_by_id(id(&store, dest, "Dir::create"))
            .unwrap()
            .unwrap();
        let hits =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &method).unwrap();
        assert_eq!(hits.len(), n);
        if let Some((edge, via)) = hits.first() {
            assert_eq!(
                (edge.src_id, edge.tier, edge.site_byte),
                (id(&store, src, "setup"), Tier::Probable, None)
            );
            assert!(via.contains(entry));
        }
    };
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(1);
    fs::write(root.join(entry), "mod support;").unwrap();
    check(0);
    update_file(&root, &db, entry).unwrap();
    check(0);
}

#[test]
fn signature_witnesses_follow_the_resolved_callback_and_result_on_relink() {
    const API: &str = "pub enum Job { One, Two }
impl Job { pub fn ready(&self) -> bool { true } }
pub struct Other;
pub fn send<F>(n: usize, f: F) where F: Fn(Job, usize) -> bool { todo!() }
pub fn make() -> Job { todo!() }
pub struct Host;
impl Host {
    pub fn read(&self, f: impl FnOnce(&Job) -> bool) { todo!() }
    pub fn load(&self) -> Result<(), Job> { todo!() }
}
";
    const LIB: &str = "mod api;
use api::{Host, send, Job};
impl Host {
    fn run(&self) {
        self.read(|j| j.ready());
        send(0, |j, n| j.ready());
        if let Err(j) = self.load() { j.ready(); }
        let mut j = api::make();
        j.ready();
        self.read(|j| { let j = other(); j.ready() });
        send(0, |_, j| j.ready());
        self.read(|j| j.ready()); self.read(|j| j.ready());
        self.read(|j, other| j.ready());
    }
}
fn scan(all: &[Job]) {
    all.iter().filter(|j| j.ready());
    [Job::One, Job::Two].into_iter().find(|j| j.ready());
    [Job::One, Other::Two].into_iter().find(|j| j.ready());
    all.iter().map(change).filter(|j| j.ready());
}
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let src = "src/lib.rs";
    let dest = "src/api.rs";
    fs::write(root.join(src), LIB).unwrap();
    fs::write(root.join(dest), API).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    let build = || build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, dest, "Job::ready"))
            .unwrap()
            .unwrap();
        let mut lines = Vec::new();
        for (edge, label) in
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol).unwrap()
        {
            assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
            assert!(label.contains("Job"), "{label}");
            lines.push(edge.site_line);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected);
        assert!(
            store
                .edges_to(symbol.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        let plan = pixel_graph::rename::plan(&store, &root, &symbol, "start").unwrap();
        assert!(!plan.files.contains_key(src));
    };
    let save = |source: &str| {
        fs::write(root.join(dest), source).unwrap();
        update_file(&root, &db, dest).unwrap();
    };
    build();
    let all = [5, 6, 7, 9, 17, 18];
    check(&all);
    let changed = API
        .replace("Fn(Job", "Fn(Other")
        .replace("&Job", "&Other")
        .replace("-> Job", "-> Other")
        .replace("(), Job", "(), Other");
    save(&changed);
    check(&[17, 18]);
    build();
    check(&[17, 18]);
    save(API);
    check(&all);
}

#[test]
fn signature_path_disambiguates_methods_only_in_the_declared_module() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "crates/work/src/lib.rs";
    let dest = "crates/work/src/jobs.rs";
    let caller = "src/lib.rs";
    let src = "struct Input;
impl Input { fn jobs(&self) -> &work::jobs::List { todo!() } }
fn run(input:&Input){ input.jobs().entries(); }
fn two(input:&Input){ input.jobs(); input.jobs().entries(); }";
    for (path, body) in [
        (
            "Cargo.toml",
            "[package]\nname='app'\nversion='1.0.0'\n[dependencies]\nwork={path='crates/work'}",
        ),
        (
            "crates/work/Cargo.toml",
            "[package]\nname='work'\nversion='1.0.0'",
        ),
        (
            lib,
            "pub mod jobs; pub struct Builder; impl Builder { pub fn entries(&self) {} }",
        ),
        (
            dest,
            "pub struct List; impl List { pub fn entries(&self) {} }",
        ),
        (caller, src),
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), body).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "src", "crates", "Cargo.toml"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |count| {
        let store = GraphStore::open(&db).unwrap();
        for (path, method, n) in [(lib, "Builder::entries", 0), (dest, "List::entries", count)] {
            let target = store
                .symbol_by_id(id(&store, path, method))
                .unwrap()
                .unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
                .unwrap();
            assert_eq!(hits.len(), n, "{method} {hits:?}");
            if let Some((edge, via)) = hits.first() {
                assert_eq!(
                    (edge.site_line, edge.tier, edge.site_byte),
                    (3, Tier::Probable, None)
                );
                assert!(via.contains("work::jobs::List"));
            }
        }
    };
    check(1);
    fs::write(root.join(caller), src.replace("work::jobs", "other::jobs")).unwrap();
    update_file(&root, &db, caller).unwrap();
    check(0);
}

#[test]
fn binding_type_preserves_only_the_value_seen_by_the_resolved_function() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let dest = "src/api.rs";
    let api = "pub struct Job;
impl Job { pub fn ready(&self) -> bool { true } }
pub struct Other;
impl Other { pub fn ready(&self) -> bool { false } }
pub fn inspect(n: u32, job:&Job) {}
";
    let body = "mod api;
fn run() {
    let job = unknown();
    job.ready();
    api::inspect(0, &job);
    job.ready();
    { let job = unknown(); job.ready(); }
    let job = unknown();
    job.ready();
}
fn ambiguous() {
    let job = unknown();
    api::inspect(1, &job); api::inspect(2, &job);
    job.ready();
}
fn wrong_slot() {
    let job = unknown();
    api::inspect(job, &unknown());
    job.ready();
}
fn conditional() {
    let job = unknown();
    if test() { api::inspect(0, &job); }
    job.ready();
}";
    fs::write(root.join(lib), body).unwrap();
    fs::write(root.join(dest), api).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    let build = || build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |owner: &str| {
        let store = GraphStore::open(&db).unwrap();
        for ty in ["Job", "Other"] {
            let target = store
                .symbol_by_id(id(&store, dest, &format!("{ty}::ready")))
                .unwrap()
                .unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
                .unwrap();
            assert_eq!(hits.len(), usize::from(owner == ty), "{ty} {hits:?}");
            if let Some((edge, via)) = hits.first() {
                assert_eq!(
                    (edge.site_line, edge.tier, edge.site_byte),
                    (6, Tier::Probable, None)
                );
                assert!(via.contains("inspect") && via.contains(ty), "{via}");
            }
            assert!(
                store
                    .edges_to(target.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .is_empty()
            );
            assert!(
                !pixel_graph::rename::plan(&store, &root, &target, "start")
                    .unwrap()
                    .files
                    .contains_key(lib)
            );
        }
    };
    build();
    check("Job");
    fs::write(root.join(dest), api.replace("&Job", "&Other")).unwrap();
    update_file(&root, &db, dest).unwrap();
    check("Other");
    build();
    check("Other");
    fs::write(root.join(dest), api.replace("job:&Job", "job:&impl Any")).unwrap();
    update_file(&root, &db, dest).unwrap();
    check("");
}

#[test]
fn binding_type_keeps_the_declaring_struct_and_each_container_layer() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let dest = "src/api.rs";
    let api = "pub struct Job;
impl Job { pub fn ready(&self) -> bool { true } }
pub struct Other;
pub type Ticket = Job;
pub fn lookup() -> Option<Ticket> { None }";
    let body = "mod api;
use api::{Job,Other,Ticket};
struct Queue { slot:Option<Ticket>, core:Core }
struct OtherQueue { slot:Option<Other>, core:Other }
struct Core;
impl Core { fn find(&self) -> Result<Option<Ticket>,()> { todo!() } }
impl Queue {
    fn run(&mut self) {
        self.slot.as_ref().and_then(|j| j.ready().then_some(()));
        match self.slot.take() { Some(j) => j.ready(), None=>false };
        self.core.find().map(|m| m.map(|j| j.ready()));
        self.slot.as_ref().map(convert).and_then(|j| j.ready().then_some(()));
        input().and_then(|_| api::lookup()).is_some_and(|j| j.ready());
    }
}
impl OtherQueue {
    fn run(&mut self) {
        self.slot.as_ref().and_then(|j| j.ready().then_some(()));
        match self.slot.take() { Some(j) => j.ready(), None=>false };
        self.core.find().map(|m| m.map(|j| j.ready()));
    }
}
trait Check { fn verify(&self); }
impl Check for Queue {
    fn verify(&self) { self.slot.as_ref().is_some_and(|j| j.ready()); }
}";
    fs::write(root.join(lib), body).unwrap();
    fs::write(root.join(dest), api).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    let build = || build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let target = store
            .symbol_by_id(id(&store, dest, "Job::ready"))
            .unwrap()
            .unwrap();
        let mut lines = Vec::new();
        for (edge, via) in
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap()
        {
            assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
            assert!(via.contains("Job"), "{via}");
            lines.push(edge.site_line);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected);
    };
    build();
    check(&[9, 10, 11, 13, 25]);
    fs::write(
        root.join(dest),
        api.replace("Ticket = Job", "Ticket = Other"),
    )
    .unwrap();
    update_file(&root, &db, dest).unwrap();
    check(&[]);
    build();
    check(&[]);
}

#[test]
fn io_error_conversion_requires_the_producer_and_a_unique_non_identity_impl() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let model = "src/model.rs";
    let definitions = r#"pub struct Failure;
impl From<std::io::Error> for Failure {
    fn from(_: std::io::Error) -> Self { Failure }
}
"#;
    let callers = r#"mod model;
use model::Failure;
use std::{fs::{self, File}, path::Path};
use same_file::Handle as Id;
fn scan(p: &Path) -> Result<(), Failure> {
    let files = match fs::read_dir(p) {
        Ok(files) => files,
        Err(e) => return Err(Failure::from(e)),
    };
    for file in files {
        match file {
            Ok(_) => (),
            Err(e) => return Err(Failure::from(e)),
        }
    }
    Id::from_path(p).map_err(|e| Failure::from(e))?;
    File::open(p).map_err(|e| { let e = Failure; Failure::from(e) })?;
    Ok(())
}
fn identity(r: Result<(), Failure>, other: Result<(), Failure>) {
    let _ = other.map_err(|e| Failure::from(e));
    match r { Ok(_) => (), Err(e) => { Failure::from(e); } }
}
struct Folder;
impl Folder {
    fn base(&self) -> &Path { Path::new(".") }
    fn check(&self, follow: bool) {
        let path = self.base().join("child");
        let value = if follow { path.metadata() } else { path.symlink_metadata() };
        match value { Ok(_) => (), Err(e) => { Failure::from(e); } }
    }
}
fn local() {
    use crate::custom as fs;
    match fs::read_dir(".") { Ok(_) => (), Err(e) => { Failure::from(e); } }
}
mod custom {
    pub fn read_dir(_: &str) -> Result<(), super::Failure> { Err(super::Failure) }
}
"#;
    fs::write(root.join(model), definitions).unwrap();
    fs::write(root.join(lib), callers).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let target = store
            .symbol_by_id(id(&store, model, "Failure::from"))
            .unwrap()
            .unwrap();
        let hits =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap();
        let mut lines = Vec::new();
        for (edge, label) in &hits {
            assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
            assert!(label.contains("From<std::io::Error>"), "{label}");
            lines.push(edge.site_line);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected, "{hits:?}");
        assert!(
            store
                .edges_to(target.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        let plan = pixel_graph::rename::plan(&store, &root, &target, "convert").unwrap();
        assert!(!plan.files.contains_key(lib));
    };
    check(&[8, 13, 16, 30]);
    // A module in the impl file can give the same written input a
    // different identity, without changing anything in the caller.
    let shadow = "mod std { pub mod io { pub struct Error; } }";
    fs::write(root.join(model), format!("{definitions}{shadow}")).unwrap();
    update_file(&root, &db, model).unwrap();
    check(&[]);
    fs::write(root.join(model), definitions).unwrap();
    update_file(&root, &db, model).unwrap();
    check(&[8, 13, 16, 30]);
    let changed = callers
        .replace("same_file::Handle", "other::Handle")
        .replace("path.symlink_metadata()", "other(path)");
    fs::write(root.join(lib), changed).unwrap();
    update_file(&root, &db, lib).unwrap();
    check(&[8, 13]);
    let rival = "impl From<u8> for Failure { fn from(_: u8) -> Self { Failure } }";
    fs::write(root.join(model), format!("{definitions}{rival}")).unwrap();
    update_file(&root, &db, model).unwrap();
    check(&[]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(&[]);
    fs::write(root.join(model), definitions).unwrap();
    update_file(&root, &db, model).unwrap();
    check(&[8, 13]);
}

// A projected call is useful to who-calls alone. Even if rename
// edits an import in the same file it must leave the call site alone.
fn check_layout_call(
    root: &Path,
    db: &Path,
    (path, target): (&str, &str),
    (file, caller, line): (&str, &str, u32),
    route: &[&str],
    expected: usize,
) {
    let store = GraphStore::open(db).unwrap();
    let symbol = store
        .symbol_by_id(id(&store, path, target))
        .unwrap()
        .unwrap();
    let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(root, &store, &symbol).unwrap();
    assert_eq!(hits.len(), expected, "{hits:?}");
    if let Some((edge, via)) = hits.first() {
        assert_eq!(
            (edge.src_id, edge.site_line, edge.tier, edge.site_byte),
            (id(&store, file, caller), line, Tier::Probable, None)
        );
        assert_eq!(via, &format!("crate root {}", route.join(" -> ")));
    }
    assert!(
        store
            .edges_to(symbol.id, Some(EdgeKind::Calls))
            .unwrap()
            .is_empty()
    );
    let plan = pixel_graph::rename::plan(&store, root, &symbol, "Replaced").unwrap();
    assert!(
        plan.files
            .get(file)
            .is_none_or(|edits| edits.iter().all(|edit| edit.line != line))
    );
}

#[test]
fn loose_layout_constructors_need_a_tuple_and_a_live_module_route() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let entry = "crates/app/src/main.rs";
    let caller = "crates/app/src/send.rs";
    let dest = "crates/app/src/packet.rs";
    let code = "use crate::packet::data::Packet;\npub fn send() { let _ = Packet(7); }";
    let module = "mod send; mod packet; fn main() {}\nmacro_rules! init { () => {} } init!();";
    let tuple = "pub mod data { pub struct Packet(pub u8); }";
    fs::create_dir_all(root.join("crates/app/src")).unwrap();
    for (file, body) in [
        ("Cargo.toml", "[workspace]"),
        (entry, module),
        (caller, code),
        (dest, tuple),
    ] {
        fs::write(root.join(file), body).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "crates", "Cargo.toml"]);
    let build = || build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let save = |path, text: &str| {
        fs::write(root.join(path), text).unwrap();
        update_file(&root, &db, path).unwrap();
    };
    let check = |count| {
        check_layout_call(
            &root,
            &db,
            (dest, "Packet"),
            (caller, "send", 2),
            &[entry],
            count,
        );
    };
    build();
    check(1);
    fs::write(root.join(entry), "mod send; fn main() {}").unwrap();
    check(0);
    save(entry, "mod send; fn main() {}");
    check(0);
    save(entry, module);
    check(1);
    save(dest, "pub mod data { pub struct Packet; }");
    check(0);
    build();
    check(0);
    save(dest, tuple);
    check(1);
    save(
        caller,
        &code.replace("let _", "let Packet = |x: u8| x; let _"),
    );
    check(0);
    save(caller, code);
    check(1);
    // Restoring Cargo's package must replace the suggestion with a
    // direct edge even though no Rust file has changed.
    let manifest = "crates/app/Cargo.toml";
    fs::write(
        root.join(manifest),
        "[package]\nname='app'\nversion='0.1.0'\n",
    )
    .unwrap();
    crate::mvp_adapter::git(&root, &["add", manifest]);
    update_file(&root, &db, manifest).unwrap();
    let direct = || {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, dest, "Packet"))
            .unwrap()
            .unwrap();
        let calls = store.edges_to(symbol.id, Some(EdgeKind::Calls)).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            (calls[0].src_id, calls[0].tier),
            (id(&store, caller, "send"), Tier::Exact)
        );
        assert!(
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol)
                .unwrap()
                .is_empty()
        );
    };
    direct();
    build();
    direct();
}

#[test]
fn loose_layout_children_in_a_test_driver_inherit_the_library_imports() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "crates/jobs/src/lib.rs";
    let facade = "crates/work/src/lib.rs";
    let driver = "crates/jobs/tests/suite.rs";
    let child = "crates/jobs/tests/run.rs";
    let export = "pub extern crate work_jobs as jobs;";
    for (file, body) in [
        ("Cargo.toml", "[workspace]"),
        (
            lib,
            "pub struct Job; impl Job { pub fn new() -> Self { Job } }",
        ),
        (facade, export),
        (driver, "mod run;"),
        (child, "use work_jobs::Job;\nfn start() { Job::new(); }"),
    ] {
        fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        fs::write(root.join(file), body).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "crates", "Cargo.toml"]);
    let check = |count| {
        check_layout_call(
            &root,
            &db,
            (lib, "Job::new"),
            (child, "start", 2),
            &[driver, facade, lib],
            count,
        );
    };
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(1);
    fs::write(root.join(facade), "").unwrap();
    check(0);
    update_file(&root, &db, facade).unwrap();
    check(0);
    fs::write(root.join(facade), export).unwrap();
    update_file(&root, &db, facade).unwrap();
    check(1);
    let other = "crates/jobs/tests/other.rs";
    fs::write(root.join(other), "mod run;").unwrap();
    crate::mvp_adapter::git(&root, &["add", other]);
    update_file(&root, &db, other).unwrap();
    check(0);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(0);
}

#[test]
fn loose_layout_self_calls_can_stay_inside_the_inferred_example_crate() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "crates/jobs/src/lib.rs";
    let driver = "crates/jobs/examples/demo.rs";
    let worker = "crates/jobs/examples/worker/mod.rs";
    let harness = "mod worker; struct Task; impl Task { fn flush(&self) {} }";
    for (file, body) in [
        ("Cargo.toml", "[workspace]"),
        (lib, "pub fn launch() {}"),
        (driver, harness),
        (
            worker,
            "use super::Task;\nimpl Task { fn run(&mut self) { jobs::launch(); self.flush(); } }",
        ),
        (
            "src/main.rs",
            "macro_rules! init { () => {} } init!(); fn main() {}",
        ),
    ] {
        fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        fs::write(root.join(file), body).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "crates", "src", "Cargo.toml"]);
    let check = |count| {
        check_layout_call(
            &root,
            &db,
            (driver, "Task::flush"),
            (worker, "Task::run", 2),
            &[driver],
            count,
        );
    };
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(1);
    fs::write(root.join(driver), harness.replace("mod worker;", "")).unwrap();
    check(0);
    update_file(&root, &db, driver).unwrap();
    check(0);
    fs::write(root.join(driver), harness).unwrap();
    update_file(&root, &db, driver).unwrap();
    check(1);
}

#[test]
fn loose_layout_test_constructor_requires_one_explicit_driver_beside_the_flat_target() {
    let (_dir, root, db) = built(RustSource::Mvp);
    fs::create_dir_all(root.join("tests")).unwrap();
    let driver = "tests/suite.rs";
    let dest = "tests/support.rs";
    let src = "tests/check.rs";
    let body = "mod check; mod support;";
    for (path, code) in [
        (driver, body),
        (dest, "pub struct Row(pub u8);"),
        (src, "use crate::support::Row;\nfn make() { Row(3); }"),
    ] {
        fs::write(root.join(path), code).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "tests"]);
    let check = |count| {
        check_layout_call(
            &root,
            &db,
            (dest, "Row"),
            (src, "make", 2),
            &[driver],
            count,
        );
    };
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(1);
    fs::write(root.join(driver), "mod support;").unwrap();
    check(0);
    update_file(&root, &db, driver).unwrap();
    check(0);
    fs::write(root.join(driver), body).unwrap();
    update_file(&root, &db, driver).unwrap();
    check(1);
    let other = "tests/other.rs";
    fs::write(root.join(other), body).unwrap();
    crate::mvp_adapter::git(&root, &["add", other]);
    update_file(&root, &db, other).unwrap();
    check(0);
}

#[test]
fn inferred_layout_checks_a_sibling_family_before_suggesting_a_prefixed_crate() {
    const PREFIX: &str = "pub extern crate kit_a as a; pub extern crate kit_b as b;";
    const CALL: &str = "use kit::a; mod jobs { pub fn list() {} }\nfn main() { jobs::list(); kit_jobs::Job::new().run(); }";
    let (_dir, root, db) = built(RustSource::Mvp);
    let entry = "crates/app/src/main.rs";
    let facade = "crates/kit/src/lib.rs";
    let lib = "crates/jobs/src/lib.rs";
    for (path, code) in [
        ("Cargo.toml", "[workspace]\n"),
        (entry, CALL),
        (facade, PREFIX),
        ("crates/a/src/lib.rs", "pub fn task() {}"),
        ("crates/b/src/lib.rs", "pub fn start() {}"),
        (
            lib,
            "pub struct Job;\nimpl Job { pub fn new() -> Self { Self } pub fn run(self) {} }",
        ),
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), code).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "crates", "Cargo.toml"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected| {
        for method in ["Job::new", "Job::run"] {
            check_layout_call(
                &root,
                &db,
                (lib, method),
                (entry, "main", 2),
                &[entry, facade, lib],
                expected,
            );
        }
    };
    check(1);
    // A single re-export could just be a one-off rename.
    fs::write(root.join(facade), "pub extern crate kit_a as a;").unwrap();
    check(0);
    update_file(&root, &db, facade).unwrap();
    check(0);
    fs::write(root.join(facade), PREFIX).unwrap();
    update_file(&root, &db, facade).unwrap();
    check(1);
    fs::write(root.join(entry), CALL.replace("use kit::a;", "")).unwrap();
    update_file(&root, &db, entry).unwrap();
    check(0);
    fs::write(root.join(entry), CALL).unwrap();
    update_file(&root, &db, entry).unwrap();
    check(1);
    let other = "crates/kit-jobs/src/lib.rs";
    fs::create_dir_all(root.join(other).parent().unwrap()).unwrap();
    fs::write(root.join(other), "pub struct Job;").unwrap();
    crate::mvp_adapter::git(&root, &["add", other]);
    update_file(&root, &db, other).unwrap();
    check(0);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(0);
}

#[test]
fn inferred_layout_can_follow_a_projected_guard_constructor_only_in_the_current_index() {
    const SOURCE: &str = "struct Guard;
impl Drop for Guard {
    fn drop(&mut self) {}
}
impl Guard {
    fn lock() -> Result<Self, ()> { Ok(Self) }
    fn maybe() -> Option<Self> { Some(Self) }
}
fn run() -> Result<(), ()> {
    let a = Guard::lock()?;
    drop(a);
    let b = Guard::maybe();
    drop(b);
    Ok(())
}
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let entry = "crates/app/src/lib.rs";
    let file = "crates/app/src/guard.rs";
    fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
    fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(
        root.join(entry),
        "mod guard; macro_rules! extra { () => {} } extra!();",
    )
    .unwrap();
    fs::write(root.join(file), SOURCE).unwrap();
    crate::mvp_adapter::git(&root, &["add", "crates", "Cargo.toml"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |lines: &[u32], projected| {
        let store = GraphStore::open(&db).unwrap();
        let target = id(&store, file, "Guard::drop");
        let sym = store.symbol_by_id(target).unwrap().unwrap();
        let hits =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &sym).unwrap();
        let mut found = Vec::new();
        for (edge, label) in hits {
            assert_eq!(edge.src_id, id(&store, file, "run"));
            assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
            assert_eq!(label.contains("unexpanded macro"), projected, "{label}");
            found.push(edge.site_line);
        }
        found.sort_unstable();
        assert_eq!(found, lines);
        assert!(
            store
                .edges_to(target, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
    };
    check(&[11, 13], true);
    fs::write(root.join(file), SOURCE.replace("drop(a)", "drop(&a)")).unwrap();
    check(&[], true);
    update_file(&root, &db, file).unwrap();
    check(&[13], true);
    // The graph still has the same file. A newer companion alone must
    // never justify a caller from a different snapshot.
    fs::write(root.join(entry), "mod guard;").unwrap();
    refresh(&root, &root.join(".pixel")).unwrap();
    check(&[], true);
    update_file(&root, &db, entry).unwrap();
    check(&[13], false);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(&[13], false);
}

#[test]
fn rust_component_paths_check_the_producer_and_keep_projected_calls_out_of_rename() {
    const API: &str = "pub struct Task;
pub struct Other;
pub struct Queue { pub current: Arc<Mutex<Task>> }
impl Queue {
    pub fn pair(&self) -> (Task, Other) { todo!() }
}
impl Task {
    pub fn run_pending(&self) {}
    pub fn acquire() -> Result<Self, ()> { todo!() }
}
pub fn jobs() -> Vec<Task> { todo!() }
pub fn load() -> Result<(), Task> { todo!() }
";
    const LIB: &str = "mod api;
use api::{Task, Queue, jobs, load};
use std::sync::Arc;
fn run(queue: &Queue) -> Option<()> {
    let (a, b) = queue.pair();
    a.run_pending();
    b.run_pending();
    let work = jobs();
    for (n, (job, share)) in work.iter().zip(shares).enumerate() {
        job.run_pending();
        share.run_pending();
        n.run_pending();
    }
    let pending = match Task::acquire() { Ok(q) if enabled() => Some(q), _ => None };
    pending.as_ref().is_some_and(|job| { job.run_pending(); true });
    let worker = std::cell::RefCell::new(Task::acquire().ok()?);
    worker.borrow_mut().run_pending();
    let current = { Arc::clone(&queue.current) };
    current.lock().map_err(|_| ())?.run_pending();
    let reader = std::thread::spawn(move || load());
    let result = reader.join().map_err(|_| ())?;
    match result { Err(job) => job.run_pending(), _ => () }
    Some(())
}
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let api = "src/api.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(api), API).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let target = store
            .symbol_by_id(id(&store, api, "Task::run_pending"))
            .unwrap()
            .unwrap();
        let mut lines = vec![];
        for (edge, label) in
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap()
        {
            assert_eq!(edge.src_id, id(&store, lib, "run"));
            assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
            assert!(label.contains("Task"), "{label}");
            lines.push(edge.site_line);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected);
        assert!(
            store
                .edges_to(target.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        let plan = pixel_graph::rename::plan(&store, &root, &target, "resume").unwrap();
        assert!(!plan.files.contains_key(lib));
    };
    let expected = &[6, 10, 15, 17, 19, 22];
    check(expected);
    // Swapping the result types must move the hint to the other binding.
    fs::write(
        root.join(api),
        API.replace("(Task, Other)", "(Other, Task)"),
    )
    .unwrap();
    update_file(&root, &db, api).unwrap();
    check(&[7, 10, 15, 17, 19, 22]);
    // Keep the method unique but change every source of the value.
    let changed = API
        .replace("(Task, Other)", "(Other, Other)")
        .replace("Vec<Task>", "Vec<Other>")
        .replace("Mutex<Task>", "Mutex<Other>")
        .replace("Result<Self, ()>", "Result<Other, ()>")
        .replace("Result<(), Task>", "Result<(), Other>");
    fs::write(root.join(api), changed).unwrap();
    update_file(&root, &db, api).unwrap();
    check(&[]);
    fs::write(root.join(api), API).unwrap();
    update_file(&root, &db, api).unwrap();
    check(expected);
    let replaced = LIB
        .replace("a.run_pending()", "let a = other(); a.run_pending()")
        .replace(".zip(shares)", ".map(convert).zip(shares)")
        .replace("Some(q)", "Some(other())")
        .replace(".ok()?", ".map(convert).ok()?")
        .replace("Arc::clone", "Other::clone")
        .replace("move || load()", "move || load().map_err(convert)");
    fs::write(root.join(lib), replaced).unwrap();
    check(&[]);
    update_file(&root, &db, lib).unwrap();
    check(&[]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(&[]);
}

#[test]
fn rust_projected_callers_need_the_declared_intermediate_types() {
    const LIB: &str = "mod api;
use api::{Task, Queue, Route, route, Other};
struct View { queue: Queue, #[cfg(test)] pending: Task, #[cfg(not(test))] pending: Other }
struct Panel;
impl Panel {
    fn view(&self) -> &View { todo!() }
    fn show(&self) { self.view().queue.current().run_pending(); }
}
impl View {
    #[cfg(test)]
    fn check(&self) { self.pending.run_pending(); }
    #[cfg(not(test))]
    fn skip(&self) { self.pending.run_pending(); }
}
fn run(queue: &Queue) {
    queue.jobs().take_while(|job| job.run_pending());
    queue.jobs().map(convert).take_while(|job| job.run_pending());
    let Route::Ready(msg) = route() else { return };
    let msg = *msg;
    msg.run_pending();
    let msg = other();
    msg.run_pending();
    let Route::Later(mail) = route() else { return };
    let mail = *mail;
    mail.run_pending();
}
";
    const API: &str = "pub struct Task;
pub struct Other;
pub struct Queue;
pub struct Jobs;
impl Queue {
    pub fn current(&self) -> &Task { todo!() }
    pub fn jobs(&self) -> Jobs { todo!() }
}
impl Iterator for Jobs {
    type Item = Task;
    fn next(&mut self) -> Option<Self::Item> { todo!() }
}
impl Task { pub fn run_pending(&self) -> bool { true } }
impl Other { pub fn current(&self) -> &Other { self } }
pub type Message = Task;
pub enum Route { Ready(Box<Message>), Later(Box<Other>) }
pub fn route() -> Route { todo!() }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let api = "src/api.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(api), API).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |expected: &[u32]| {
        let store = GraphStore::open(&db).unwrap();
        let target = store
            .symbol_by_id(id(&store, api, "Task::run_pending"))
            .unwrap()
            .unwrap();
        let mut lines = vec![];
        for (edge, label) in
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap()
        {
            assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
            let (caller, evidence) = match edge.site_line {
                7 => ("Panel::show", "View.queue.current() -> Task"),
                11 => ("View::check", "View.pending under cfg(test) -> Task"),
                16 => ("run", "Queue::jobs() item -> Task"),
                20 => ("run", "Route::Ready(Box<Message>) -> Task"),
                other => panic!("unexpected caller at {other}"),
            };
            assert_eq!(edge.src_id, id(&store, lib, caller));
            assert!(label.ends_with(evidence), "{label}");
            lines.push(edge.site_line);
        }
        lines.sort_unstable();
        assert_eq!(lines, expected);
        assert!(
            store
                .edges_to(target.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        assert!(
            !pixel_graph::rename::plan(&store, &root, &target, "resume")
                .unwrap()
                .files
                .contains_key(lib)
        );
    };
    check(&[7, 11, 16, 20]);
    // The method is still unique after these three result types change.
    let other = API
        .replace("-> &Task", "-> &Other")
        .replace("Item = Task", "Item = Other")
        .replace("Message = Task", "Message = Other");
    fs::write(root.join(api), other).unwrap();
    update_file(&root, &db, api).unwrap();
    check(&[11]);
    fs::write(root.join(api), API).unwrap();
    update_file(&root, &db, api).unwrap();
    check(&[7, 11, 16, 20]);
    let changed = LIB
        .replace("queue: Queue", "queue: Other")
        .replace("pending: Task", "pending: Other")
        .replace("let msg = *msg;", "let msg = other();")
        .replace("queue.jobs()", "queue.unrelated()");
    fs::write(root.join(lib), changed).unwrap();
    update_file(&root, &db, lib).unwrap();
    check(&[]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(&[]);
}

#[test]
fn rust_imported_callers_need_the_visible_module_and_an_unshadowed_binding() {
    const LIB: &str = "pub mod task;
use crate::task::adapt;
pub use crate::task::Build;
pub fn local() { adapt(); }
";
    const TASK: &str = "use std::io;
#[cfg(unix)] pub(crate) fn adapt() {}
#[cfg(not(unix))] pub(crate) fn adapt() {}
pub fn launch() {}
pub trait Build { fn fail() -> Self; }
impl Build for io::Error { fn fail() -> Self { todo!() } }
";
    const APP: &str = "use std::io::{self, Write};
use job_kit::Build;
fn execute() { io::Error::fail(); }
fn shadow() { use other::io; io::Error::fail(); }
";
    const SAMPLE: &str = "use job_kit::task::launch;
fn start() { launch(); }
fn wrong() { use other::launch; launch(); }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "crates/job-kit/src/lib.rs";
    let task = "crates/job-kit/src/task.rs";
    let app = "crates/client/src/lib.rs";
    let sample = "samples/start.rs";
    let put = |path: &str, body: &str| {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };
    put("Cargo.toml", "[workspace]\n");
    put(lib, LIB);
    put(task, TASK);
    put(app, APP);
    put(sample, SAMPLE);
    crate::mvp_adapter::git(&root, &["add", "crates", "samples", "Cargo.toml"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |branches: bool, detached: bool, external: bool| {
        let store = GraphStore::open(&db).unwrap();
        for (uid, path, caller, line, expected) in [
            ("adapt#function", lib, "local", 4, branches),
            ("adapt#function~2", lib, "local", 4, branches),
            ("launch#function", sample, "start", 2, detached),
            ("io::Error::fail#method", app, "execute", 3, external),
        ] {
            let symbol = store
                .symbol_by_uid(&format!("{task}#{uid}"))
                .unwrap()
                .unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol)
                .unwrap();
            assert_eq!(hits.len(), usize::from(expected), "caller at {path}:{line}");
            for (edge, label) in hits {
                assert_eq!(
                    (edge.src_id, edge.site_line),
                    (id(&store, path, caller), line)
                );
                assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
                assert!(
                    label.contains(if path == app { "Build::fail" } else { lib }),
                    "{label}"
                );
            }
            assert!(
                store
                    .edges_to(symbol.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .is_empty()
            );
            let plan = pixel_graph::rename::plan(&store, &root, &symbol, "renamed").unwrap();
            assert!(!plan.files.contains_key(path));
        }
    };
    check(true, true, true);
    put(
        lib,
        &LIB.replace("pub mod task", "mod task")
            .replace("pub use crate::task::Build;", ""),
    );
    check(false, false, false);
    update_file(&root, &db, lib).unwrap();
    check(true, false, false);
    put(lib, LIB);
    check(false, false, false);
    update_file(&root, &db, lib).unwrap();
    check(true, true, true);
    put(
        task,
        &TASK
            .replace("not(unix)", "windows")
            .replace("use std::io;", "use other::io;"),
    );
    update_file(&root, &db, task).unwrap();
    check(false, true, false);
    put(
        sample,
        &SAMPLE.replace("use job_kit", "mod job_kit {} use job_kit"),
    );
    update_file(&root, &db, sample).unwrap();
    check(false, false, false);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(false, false, false);
}

#[test]
fn rust_supplied_callbacks_need_the_right_slot_and_live_sibling_modules() {
    const PARENT: &str = "pub mod task; pub mod hook;";
    const TASK: &str = "fn start() { run(|| (), super::hook::check); }
fn run<F: Fn()>(n: fn(), action: F) { (move || { action(); })(); }
fn shadow<F: Fn()>(action: F) { let action = || (); action(); }
fn other() { shadow(super::hook::check); }
fn changed<F: Fn()>(mut action: F) { action(); }
fn more() { changed(super::hook::check); }
";
    // Only names carried by a graph symbol have individual unresolved rows.
    // The local parameter must win even when a sibling also defines action.
    const HOOK: &str = "pub(super) fn check() {} fn action() {}";
    let (_dir, root, db) = built(RustSource::Mvp);
    let parent = "src/jobs.rs";
    let caller = "src/jobs/task.rs";
    let target = "src/jobs/hook.rs";
    fs::create_dir_all(root.join("src/jobs")).unwrap();
    for (path, body) in [
        ("src/lib.rs", "mod jobs;"),
        (parent, PARENT),
        (caller, TASK),
        (target, HOOK),
    ] {
        fs::write(root.join(path), body).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |present: bool| {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, target, "check"))
            .unwrap()
            .unwrap();
        let hits =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &symbol).unwrap();
        assert_eq!(hits.len(), usize::from(present));
        for (edge, label) in hits {
            assert_eq!(
                (edge.src_id, edge.site_line),
                (id(&store, caller, "run"), 2)
            );
            assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
            assert!(label.contains("run(action)"));
        }
        let plan = pixel_graph::rename::plan(&store, &root, &symbol, "review").unwrap();
        if let Some(edits) = plan.files.get(caller) {
            let input = fs::read_to_string(root.join(caller)).unwrap();
            assert!(
                edits
                    .iter()
                    .all(|edit| &input[edit.start_byte..edit.end_byte] == "check")
            );
        }
        assert!(
            store
                .edges_to(symbol.id, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
    };
    check(true);
    for (path, body, expected) in [
        (
            caller,
            TASK.replace("|| (), super::hook::check", "super::hook::check, || ()"),
            false,
        ),
        (caller, TASK.to_owned(), true),
        (
            parent,
            "mod task; #[path = \"other.rs\"] /* selected */ mod hook;".to_owned(),
            false,
        ),
        (parent, PARENT.to_owned(), true),
        (target, "fn check() {}".to_owned(), false),
    ] {
        fs::write(root.join(path), body).unwrap();
        check(false);
        update_file(&root, &db, path).unwrap();
        check(expected);
    }
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(false);
}

#[test]
fn rust_supplied_trait_result_requires_a_success_path_in_the_same_implementation() {
    const LIB: &str = "mod sources;
pub trait Read { fn find(&self)->Result<u8, ()>; fn load(&self); }
fn run(r:&dyn Read) {
    match r.find() {
        Ok(v) => { r.load(); }
        Err(_) => r.load(),
    }
}";
    const SOURCES: &str = "use super::Read;
struct Data;
impl Read for Data {
    fn find(&self)->Result<u8, ()> { match true { true => Ok(1), false => Err(()) } }
    fn load(&self) {}
}
struct Empty;
impl Read for Empty {
    fn find(&self)->Result<u8, ()> { let ignored = || Ok::<u8,()>(1); Err(()) }
    fn load(&self) {}
}";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let types = "src/sources.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(types), SOURCES).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |ok: bool| {
        let store = GraphStore::open(&db).unwrap();
        for name in ["Data::load", "Empty::load"] {
            let target = store
                .symbol_by_id(id(&store, types, name))
                .unwrap()
                .unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
                .unwrap();
            assert_eq!(hits.len(), usize::from(ok && name == "Data::load"));
            for (edge, label) in hits {
                assert_eq!((edge.src_id, edge.site_line), (id(&store, lib, "run"), 5));
                assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
                assert!(label.contains("Read::load"));
            }
            let plan = pixel_graph::rename::plan(&store, &root, &target, "fetch").unwrap();
            assert!(!plan.files.contains_key(lib));
        }
    };
    check(true);
    fs::write(root.join(types), SOURCES.replace("Ok(1)", "Err(())")).unwrap();
    update_file(&root, &db, types).unwrap();
    check(false);
    fs::write(root.join(types), SOURCES).unwrap();
    update_file(&root, &db, types).unwrap();
    check(true);
    fs::write(
        root.join(lib),
        LIB.replace("Ok(v) =>", "Ok(v) if v > 1 =>")
            .replace("Err(_) =>", "_ =>"),
    )
    .unwrap();
    update_file(&root, &db, lib).unwrap();
    check(false);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(false);
}

#[test]
fn rust_generic_inputs_need_the_concrete_argument_and_its_matching_impl() {
    const LIB: &str = "mod engine;
use engine::{Score, Key};
struct Reader<T: Score> { scorer: T }
impl<T: Score> Reader<T> {
    fn new(scorer:T) -> Self { Self { scorer } }
    fn read(&self) { self.scorer.score(); }
}
#[cfg(test)]
mod tests {
    use super::*; use external::prelude::*;
    use crate::engine::Fast;
    fn example() -> Reader<Fast> { Reader::new(Fast) } cases! {}
}
struct Batch { keys: Vec<Key> }
impl Batch {
    fn submit(&self) { ReaderSet::load(self.keys.iter()); }
}
struct ReaderSet;
impl ReaderSet {
    fn load<I, G>(values:I) where I: IntoIterator<Item=G>, G: AsRef<Key> {
        let mut it = values.into_iter().peekable(); if it.peek().is_none() { return; }
        for (i,key) in it.enumerate() {
            let item = key.as_ref();
            let key = String::new();
            let _: &str = key.as_ref();
        }
    }
}
";
    const ENGINE: &str = "pub trait Score { fn score(&self); }
pub struct Fast;
pub struct Slow;
impl Score for Fast { fn score(&self) {} }
impl Score for Slow { fn score(&self) {} }
pub struct Key;
impl AsRef<Key> for Key { fn as_ref(&self)->&Key { self } }
pub struct Alternative(pub Key);
impl AsRef<Key> for Alternative { fn as_ref(&self)->&Key { &self.0 } }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let engine = "src/engine.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(engine), ENGINE).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |scorer: &str, keys: bool| {
        let store = GraphStore::open(&db).unwrap();
        for (name, caller, line, expect) in [
            ("Fast::score", "Reader::read", 6, scorer == "Fast"),
            ("Slow::score", "Reader::read", 6, scorer == "Slow"),
            ("Key::as_ref", "ReaderSet::load", 23, keys),
        ] {
            let target = store
                .symbol_by_id(id(&store, engine, name))
                .unwrap()
                .unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
                .unwrap();
            assert_eq!(hits.len(), usize::from(expect), "call on line {line}");
            for (edge, label) in hits {
                assert_eq!(
                    (edge.src_id, edge.site_line),
                    (id(&store, lib, caller), line)
                );
                assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
                assert!(!label.is_empty());
            }
            assert!(
                store
                    .edges_to(target.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .is_empty()
            );
            let plan = pixel_graph::rename::plan(&store, &root, &target, "replaced").unwrap();
            assert!(!plan.files.contains_key(lib));
        }
    };
    check("Fast", true);
    for (path, text, scorer, keys) in [
        (
            lib,
            LIB.replace("Fast", "Slow")
                .replace("Vec<Key>", "Vec<engine::Alternative>"),
            "Slow",
            false,
        ),
        (
            lib,
            LIB.replace("scorer: T", "scorer: Alternative")
                .replace("key.as_ref()", "another.as_ref()"),
            "",
            false,
        ),
        (
            lib,
            LIB.replace("cfg(test)", "cfg(any())")
                .replace("for (i,key)", "it = alt; for (i,key)"),
            "",
            false,
        ),
        (
            lib,
            LIB.replace("use super::*;", "struct Reader<T>(T);"),
            "",
            true,
        ),
        (lib, LIB.to_owned(), "Fast", true),
        (
            engine,
            ENGINE
                .replace("impl Score for Fast", "impl Alternative for Fast")
                .replace("AsRef<Key>", "AsRef<Alternative>"),
            "",
            false,
        ),
    ] {
        fs::write(root.join(path), text).unwrap();
        update_file(&root, &db, path).unwrap();
        check(scorer, keys);
    }
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check("", false);
}

#[test]
fn guarded_slice_dispatch_checks_defaults_keys_and_the_table_that_supplied_the_receiver() {
    const ITEMS: &str = r#"pub enum Kind { Plain, Other }
pub trait Render {
    fn draw(&self) -> bool;
    fn key(&self) -> &'static str;
    fn kind(&self) -> Kind { Kind::Plain }
    fn choices(&self) -> &'static [&'static str] { &[] }
}
pub struct A;
pub struct B;
pub struct C;
pub struct D;
impl Render for A {
    fn draw(&self) -> bool { true }
    fn key(&self) -> &'static str { "first" }
}
impl Render for B {
    fn draw(&self) -> bool { false }
    fn key(&self) -> &'static str { "second" }
    fn choices(&self) -> &'static [&'static str] { &["skip"] }
}
impl Render for C {
    fn draw(&self) -> bool { false }
    fn key(&self) -> &'static str { "third" }
    fn kind(&self) -> Kind { Kind::Other }
}
impl Render for D {
    fn draw(&self) -> bool { true }
    fn key(&self) -> &'static str { "last" }
}
pub const ALL: &[&dyn Render] = &[&A, &B, &C];
"#;
    const SOURCE: &str = r#"mod items;
use items::{ALL, Render, Kind};
fn show() {
    for entry in ALL.iter() {
        match entry.kind() {
            Kind::Other => (),
            Kind::Plain if !entry.choices().is_empty() => (),
            Kind::Plain if !entry.draw() => (),
            Kind::Plain => (),
        }
    }
}
enum Tag { Normal, Disabled }
struct Row { item: &'static dyn Render, name: Result<&'static str, u8>, tag: Tag }
struct Table { map: Map, rows: Vec<Row> }
enum Lookup<'a> { Hit(&'a Row), Miss }
enum Arg<'a> { Text(&'a str) }
impl Table {
    fn new() -> Table {
        let mut data = vec![];
        for &item in ALL.iter() {
            data.push(Row { item, name: Ok(item.key()), tag: Tag::Normal });
        }
        let map = Map::new(&data);
        Table { map, rows: data }
    }
    fn lookup(&self, name: &str) -> Lookup<'_> {
        let Some(i) = self.map.find(name.as_bytes()) else { return Lookup::Miss; };
        Lookup::Hit(&self.rows[i])
    }
    fn run(&self, args: Vec<Arg>) {
        for arg in args {
            let result = match arg {
                Arg::Text(name) if name == "second" => { continue; }
                Arg::Text(name) => self.lookup(name),
            };
            let row = match result {
                Lookup::Hit(row) => row,
                Lookup::Miss => continue,
            };
            if matches!(row.tag, Tag::Disabled) {} else if row.item.draw() {}
        }
    }
}
struct Map(Vec<&'static str>);
impl Map {
    fn new(data: &[Row]) -> Self { Self(data.iter().map(|r| r.name.unwrap()).collect()) }
    fn find(&self, key: &[u8]) -> Option<usize> { self.0.iter().position(|v| v.as_bytes() == key) }
}
"#;
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let items = "src/items.rs";
    fs::write(root.join(items), ITEMS).unwrap();
    fs::write(root.join(lib), SOURCE).unwrap();
    crate::mvp_adapter::git(&root, &["add", "src"]);
    let check = |expected: &[(&str, &[u32])]| {
        let store = GraphStore::open(&db).unwrap();
        for name in ["A::draw", "B::draw", "C::draw", "D::draw"] {
            let target = store
                .symbol_by_id(id(&store, items, name))
                .unwrap()
                .unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
                .unwrap();
            let mut lines = Vec::new();
            for (edge, via) in hits {
                assert_eq!(via, "possible implementation of Render::draw");
                assert_eq!((edge.tier, edge.site_byte), (Tier::Probable, None));
                lines.push(edge.site_line);
            }
            lines.sort_unstable();
            let want = expected
                .iter()
                .find(|(k, _)| *k == name)
                .map_or(&[][..], |(_, lines)| *lines);
            assert_eq!(lines, want, "{name}");
            assert!(
                store
                    .edges_to(target.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .is_empty()
            );
            let plan = pixel_graph::rename::plan(&store, &root, &target, "repaint").unwrap();
            assert!(!plan.files.contains_key(lib));
        }
    };
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(&[("A::draw", &[8, 41]), ("C::draw", &[41])]);
    fs::write(root.join(items), ITEMS.replace("&A, &B", "&D, &B")).unwrap();
    check(&[]);
    update_file(&root, &db, items).unwrap();
    check(&[("D::draw", &[8, 41]), ("C::draw", &[41])]);
    // A changed bypass key should remove exactly its former provider
    // and make the previously bypassed provider reachable.
    fs::write(
        root.join(lib),
        SOURCE.replace("== \"second\"", "== \"last\""),
    )
    .unwrap();
    update_file(&root, &db, lib).unwrap();
    check(&[("B::draw", &[41]), ("C::draw", &[41]), ("D::draw", &[8])]);
    for source in [
        SOURCE
            .replace("entry.choices()", "entry.unknown()")
            .replace("tag: Tag::Normal });", "tag: Tag::Normal }); data.clear();"),
        SOURCE
            .replace("!entry.choices()", "entry.choices()")
            .replace("Tag::Normal", "Tag::Disabled"),
        SOURCE
            .replace(
                "Kind::Plain if !entry.draw()",
                "Kind::Other if !entry.draw()",
            )
            .replace("self.rows[i]", "self.rows[0]"),
        SOURCE
            .replace("entry.kind()", "other.kind()")
            .replace("self.lookup(name)", "self.lookup(other)"),
    ] {
        fs::write(root.join(lib), source).unwrap();
        update_file(&root, &db, lib).unwrap();
        check(&[]);
    }
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(&[]);
}

#[test]
fn a_blocked_companion_preserves_rust_callers_when_an_old_index_returns() {
    const LIB: &str = "pub mod paths;
use paths::Jar; pub mod store;
macro_rules! add { () => {} }
add!();
pub fn pour(j: Jar) -> u8 { j.size() }
";
    const TARGET: &str = "pub struct Jar;
impl Jar { pub fn size(&self) -> u8 { 11 } }
";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let path = "src/paths.rs";
    let third = "src/store.rs";
    fs::write(root.join(lib), LIB).unwrap();
    fs::write(root.join(path), TARGET).unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let hits = || {
        let store = GraphStore::open(&db).unwrap();
        assert_eq!(
            store.meta_get(GRAPH_SOURCE_KEY).unwrap(),
            Some(mvp_source())
        );
        let jar = id(&store, path, "Jar::size");
        let target = store.symbol_by_id(jar).unwrap().unwrap();
        let pour = id(&store, lib, "pour");
        let found =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap();
        assert!(
            store
                .edges_to(jar, Some(EdgeKind::Calls))
                .unwrap()
                .is_empty()
        );
        found
            .into_iter()
            .map(|(edge, label)| {
                assert_eq!(
                    (edge.src_id, edge.dst_id, edge.tier, edge.site_byte),
                    (pour, jar, Tier::Probable, None)
                );
                assert_eq!(label, "unexpanded macro");
                edge.site_line
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(hits(), [5]);
    let index = root.join(".pixel/.pixel-mvp");
    let held = root.join(".pixel/held");
    fs::rename(&index, &held).unwrap();
    fs::write(&index, "blocked").unwrap();
    fs::write(root.join(lib), format!("\n{LIB}")).unwrap();
    update_file(&root, &db, lib).unwrap();
    assert_eq!(hits(), [6]);
    assert_eq!(fs::read_to_string(&index).unwrap(), "blocked");
    fs::remove_file(&index).unwrap();
    fs::rename(&held, &index).unwrap();
    assert_eq!(hits(), [6], "the returning index still has line 5");
    // A temporary graph must check the whole tree even if a companion
    // has returned. This edit changes neither endpoint.
    fs::write(root.join(third), "pub struct Other;").unwrap();
    assert!(hits().is_empty());
    update_file(&root, &db, third).unwrap();
    assert_eq!(hits(), [6]);
    // With durable writes back, the graph must again respect a newer
    // companion even if the source tree returns to the previous bytes.
    fs::write(root.join(third), "pub struct Extra;").unwrap();
    refresh(&root, &root.join(".pixel")).unwrap();
    fs::write(root.join(third), "pub struct Other;").unwrap();
    assert!(hits().is_empty());
    fs::rename(&index, &held).unwrap();
    fs::write(&index, "blocked").unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    assert_eq!(hits(), [6]);
    assert_eq!(fs::read_to_string(&index).unwrap(), "blocked");
    fs::remove_file(&index).unwrap();
    fs::rename(&held, &index).unwrap();
    assert_eq!(hits(), [6], "full builds also remember their source");
}

#[test]
fn the_result_of_a_module_function_keeps_its_caller_when_storage_fails() {
    // The V1 fallback surfaced helper -> Store::len. The same link
    // must survive both index locations without becoming a rename site.
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/util.rs";
    let path = "src/store.rs";
    let hits = |owner: &str| {
        let store = GraphStore::open(&db).unwrap();
        let method = id(&store, path, &format!("{owner}::len"));
        let target = store.symbol_by_id(method).unwrap().unwrap();
        let helper = id(&store, lib, "helper");
        let callers =
            pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target).unwrap();
        assert!(
            !store
                .edges_to(method, Some(EdgeKind::Calls))
                .unwrap()
                .iter()
                .any(|e| e.src_id == helper)
        );
        let plan = pixel_graph::rename::plan(&store, &root, &target, "count_items").unwrap();
        assert!(!plan.files.contains_key(lib));
        callers
            .into_iter()
            .filter(|(e, _)| e.src_id == helper)
            .map(|(e, label)| {
                assert_eq!(
                    (e.dst_id, e.site_line, e.tier, e.site_byte),
                    (method, 2, Tier::Probable, None)
                );
                label
            })
            .collect::<Vec<_>>()
    };
    let expected = ["unique method, crate::store::open() -> Store"];
    assert_eq!(hits("Store"), expected);
    let index = root.join(".pixel/.pixel-mvp");
    fs::rename(&index, root.join(".pixel/held")).unwrap();
    fs::write(&index, "blocked").unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    assert_eq!(hits("Store"), expected);
    fs::write(root.join("src/lib.rs"), "pub mod store; pub mod util;").unwrap();
    update_file(&root, &db, "src/lib.rs").unwrap();
    assert_eq!(hits("Store"), expected);
    let source = fs::read_to_string(root.join(path)).unwrap();
    let changed = format!(
        "{}\npub struct Other; impl Other {{ pub fn len(&self) -> usize {{ 2 }} }}",
        source
            .replace("open() -> Store", "open() -> Other")
            .replace("Store { n: 1 }", "Other")
    );
    fs::write(root.join(path), changed).unwrap();
    assert!(hits("Store").is_empty());
    update_file(&root, &db, path).unwrap();
    assert!(hits("Store").is_empty());
    assert_eq!(
        hits("Other"),
        ["unique method, crate::store::open() -> Other"]
    );
    fs::write(
        root.join(lib),
        "pub fn helper() -> usize {\n    other::store::open().len()\n}",
    )
    .unwrap();
    update_file(&root, &db, lib).unwrap();
    assert!(hits("Other").is_empty());
}

#[test]
fn standalone_rustc_inputs_keep_qualified_calls_out_of_rename() {
    // rustc --crate-type=rlib --crate-name=pkg pkg/lib.rs
    // rustc --edition=2021 --extern pkg=libpkg.rlib bin/main.rs
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    crate::mvp_adapter::git(&root, &["init", "-q"]);
    let db = root.join(".pixel/graph.db");
    let src = "bin/main.rs";
    let dst = "pkg/lib.rs";
    let caller = "fn main() { pkg::serve() }";
    for (path, body) in [
        ("Cargo.toml", "[workspace]"),
        (".pixel/.pixel-mvp", "blocked"),
        (src, caller),
        (dst, "pub fn serve() {}"),
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), body).unwrap();
    }
    crate::mvp_adapter::git(&root, &["add", "Cargo.toml", "bin", "pkg"]);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check =
        |line, n| check_layout_call(&root, &db, (dst, "serve"), (src, "main", line), &[dst], n);
    check(1, 1);
    for (prefix, n) in [
        ("extern crate pkg;", 1),
        ("extern crate another as pkg;", 0),
        ("mod pkg { pub fn serve() {} }", 0),
        ("use other::pkg;", 0),
        ("use other::*;", 0),
        ("", 1),
    ] {
        fs::write(root.join(src), format!("{prefix}\n{caller}")).unwrap();
        update_file(&root, &db, src).unwrap();
        check(2, n);
    }
    fs::write(root.join(dst), "fn serve() {}").unwrap();
    update_file(&root, &db, dst).unwrap();
    check(2, 0);
    fs::write(root.join(dst), "pub fn serve() {}").unwrap();
    update_file(&root, &db, dst).unwrap();
    check(2, 1);
    // A package target has its own dependency list.
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\n[[bin]]\nname='app'\npath='bin/main.rs'\n",
    )
    .unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    check(2, 0);
}

#[test]
fn bare_imports_and_qualified_calls_survive_saves_without_renaming_a_shadow() {
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "src/lib.rs";
    let caller = "src/util.rs";
    let target = "src/store.rs";
    let other = "src/paths.rs";
    let entry = "pub mod store; pub mod util; pub mod paths;";
    let source =
        "use crate::{store::open as start, paths::open};\npub fn run(){start(); open();}\n";
    fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(root.join(lib), entry).unwrap();
    fs::write(root.join(caller), source).unwrap();
    fs::write(root.join(target), "pub fn open(){}").unwrap();
    fs::write(root.join(other), "pub fn open(){}").unwrap();
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |line, expected: &str| {
        let store = GraphStore::open(&db).unwrap();
        let symbol = store
            .symbol_by_id(id(&store, target, "open"))
            .unwrap()
            .unwrap();
        let calls = store.edges_to(symbol.id, Some(EdgeKind::Calls)).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            (calls[0].src_id, calls[0].site_line, calls[0].tier),
            (id(&store, caller, "run"), line, Tier::Exact)
        );
        let plan = pixel_graph::rename::plan(&store, &root, &symbol, "begin").unwrap();
        let mut edited = fs::read_to_string(root.join(caller)).unwrap();
        for edit in plan.files[caller].iter().rev() {
            edited.replace_range(edit.start_byte..edit.end_byte, "begin");
        }
        assert_eq!(edited, expected);
    };
    let renamed = source.replace("store::open", "store::begin");
    check(2, &renamed);
    for file in [target, other, "src/extra.rs"] {
        fs::write(root.join(file), "\npub fn open() {}").unwrap();
        update_file(&root, &db, file).unwrap();
        check(2, &renamed);
    }
    let direct = "pub fn run(){crate::store::open();}\n";
    fs::write(root.join(caller), direct).unwrap();
    update_file(&root, &db, caller).unwrap();
    check(1, &direct.replace("open", "begin"));
    fs::write(root.join(lib), "pub mod util; pub mod paths;").unwrap();
    update_file(&root, &db, lib).unwrap();
    let store = GraphStore::open(&db).unwrap();
    let open = id(&store, target, "open");
    assert!(
        store
            .edges_to(open, Some(EdgeKind::Calls))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn incomplete_sibling_sources_keep_qualified_and_typed_callers_out_of_rename() {
    // The dependency may be supplied by rustc --extern. The method is
    // named only by the parameter type. The other library lacks its driver.
    const OPS: &str = "pub fn run(r: &git::Runner) {\n r.current();\n}\npub fn wrap(){\n idx::sync::current();\n}\n";
    const GIT: &str = "pub struct Runner;\nimpl Runner {\n pub fn current(&self){}\n}";
    const SYNC: &str = "pub fn current() {}";
    let (_dir, root, db) = built(RustSource::Mvp);
    let lib = "crates/git/src/lib.rs";
    let src = "crates/ops/src/lib.rs";
    let module = "crates/idx/src/sync.rs";
    let save = |path: &str, body: &str| {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };
    for (path, body) in [
        ("Cargo.toml", "[workspace]\n"),
        (src, OPS),
        (lib, GIT),
        (module, SYNC),
    ] {
        save(path, body);
    }
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let check = |shift: u32, method: bool, function: bool| {
        let store = GraphStore::open(&db).unwrap();
        for (path, name, caller, line, expected, label) in [
            (
                lib,
                "Runner::current",
                "run",
                2,
                method,
                "crate root crates/ops/src/lib.rs -> crates/git/src/lib.rs",
            ),
            (
                module,
                "current",
                "wrap",
                5,
                function,
                "module path idx::sync (missing library root)",
            ),
        ] {
            let target = store.symbol_by_id(id(&store, path, name)).unwrap().unwrap();
            let hits = pixel_graph::mvp_adapter::rust_via::indirect_callers(&root, &store, &target)
                .unwrap();
            assert_eq!(hits.len(), usize::from(expected), "{name}: {hits:?}");
            if let [(edge, via)] = hits.as_slice() {
                assert_eq!(
                    (
                        edge.src_id,
                        edge.dst_id,
                        edge.site_line,
                        edge.tier,
                        edge.site_byte
                    ),
                    (
                        id(&store, src, caller),
                        target.id,
                        line + shift,
                        Tier::Probable,
                        None
                    )
                );
                assert_eq!(via, label);
            }
            assert!(
                store
                    .edges_to(target.id, Some(EdgeKind::Calls))
                    .unwrap()
                    .is_empty()
            );
            let plan = pixel_graph::rename::plan(&store, &root, &target, "next").unwrap();
            assert!(!plan.files.contains_key(src));
        }
    };
    check(0, true, true);
    let edit = |path, body: &str| {
        save(path, body);
        update_file(&root, &db, path).unwrap();
    };
    edit(src, &format!("\n{OPS}"));
    check(1, true, true);
    edit(module, "fn current() {}");
    check(1, true, false);
    edit(module, SYNC);
    check(1, true, true);
    edit(lib, &format!("\n{GIT}"));
    check(1, true, true);
    edit(src, &format!("use unrelated as idx;\n{OPS}"));
    check(1, true, false);
    edit(src, &format!("use unrelated as git;\n{OPS}"));
    check(1, false, true);
    edit(src, OPS);
    let competing = "crates/other/src/idx/sync.rs";
    edit(competing, SYNC);
    check(0, true, false);
    edit(competing, "pub fn unrelated() {}");
    check(0, true, true);
    for path in [
        "crates/idx/src/sync/mod.rs",
        "crates/idx/src/main.rs",
        "crates/idx/Cargo.toml",
    ] {
        edit(path, "");
        check(0, true, false);
        fs::remove_file(root.join(path)).unwrap();
        update_file(&root, &db, path).unwrap();
        check(0, true, true);
    }
    edit("crates/idx/src/lib.rs", "mod other;");
    check(0, true, false);
}

#[test]
fn rust_imports_follow_the_declared_module_without_staging_a_filename_guess() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    crate::mvp_adapter::git(&root, &["init", "-q"]);
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join(".pixel")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='paths'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    let caller = "mod real;\nmod api { pub use crate::real::serve; }\nuse crate::api::serve;\npub fn run() { serve(); }\n";
    fs::write(root.join("src/lib.rs"), caller).unwrap();
    fs::write(root.join("src/real.rs"), "pub fn serve() {}\n").unwrap();
    let db = root.join(".pixel/graph.db");
    let reference = root.join(".pixel/reference.db");
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let store = GraphStore::open(&db).unwrap();
    // A speculative target is visible to later resolution passes even if
    // the final projection overwrites it before commit.
    store
        .conn()
        .execute_batch(
            "CREATE TABLE changes (what TEXT);
         CREATE TRIGGER guess AFTER UPDATE OF resolved_file_id ON imports
           WHEN (SELECT path FROM files WHERE id = NEW.resolved_file_id) = 'src/api.rs'
           BEGIN INSERT INTO changes VALUES ('guess'); END;
         CREATE TRIGGER restage BEFORE DELETE ON symbols
           WHEN OLD.qualified = 'run'
           BEGIN INSERT INTO changes VALUES ('restage'); END;",
        )
        .unwrap();
    drop(store);
    let events = || {
        let store = GraphStore::open(&db).unwrap();
        let mut stmt = store.conn().prepare("SELECT what FROM changes").unwrap();
        let got = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        store.conn().execute_batch("DELETE FROM changes").unwrap();
        got
    };
    fs::write(root.join("src/api.rs"), "pub fn serve() {}\n").unwrap();
    update_file(&root, &db, "src/api.rs").unwrap();
    let unrelated = events();
    fs::write(root.join("src/lib.rs"), format!("\n{caller}")).unwrap();
    update_file(&root, &db, "src/lib.rs").unwrap();
    let edit = events();
    let incremental = decisions(&db);
    build_graph_from(&root, &db, RustSource::Mvp).unwrap();
    let full = events();
    assert_eq!(incremental, decisions(&db));
    assert!(
        incremental
            .iter()
            .any(|row| row == "src/lib.rs crate::api::serve -> src/real.rs"),
        "{incremental:?}"
    );
    assert!(
        unrelated.is_empty() && !edit.iter().chain(&full).any(|s| s == "guess"),
        "added a decoy: {unrelated:?}, edited importer: {edit:?}, rebuilt: {full:?}"
    );
    fs::write(root.join("src/real.rs"), "pub fn serve() -> u8 { 1 }\n").unwrap();
    update_file(&root, &db, "src/real.rs").unwrap();
    build_graph_from(&root, &reference, RustSource::Mvp).unwrap();
    assert_eq!(decisions(&db), decisions(&reference));
    build_graph_from(&root, &reference, RustSource::V1).unwrap();
    assert!(
        decisions(&reference)
            .iter()
            .any(|s| s == "src/lib.rs crate::api::serve -> src/api.rs")
    );
    // Now change the declaration itself. The same import must follow it.
    fs::write(
        root.join("src/lib.rs"),
        "mod api;\nuse crate::api::serve;\npub fn run() { serve(); }\n",
    )
    .unwrap();
    update_file(&root, &db, "src/lib.rs").unwrap();
    build_graph_from(&root, &reference, RustSource::Mvp).unwrap();
    let redirected = decisions(&db);
    assert_eq!(redirected, decisions(&reference));
    assert!(
        redirected
            .iter()
            .any(|s| s == "src/lib.rs crate::api::serve -> src/api.rs")
    );
}
