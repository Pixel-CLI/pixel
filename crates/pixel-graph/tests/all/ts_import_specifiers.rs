// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! A TS/JS import through a `tsconfig.json` `paths` alias (`@/lib/backend`)
//! or a local package's `exports` (`@acme/shared/server`) binds its names
//! like a relative import: the call reaches the imported file's function,
//! not a same-name function of another app.

use std::fs;
use std::path::{Path, PathBuf};

use pixel_graph::build::{apply_tree_delta, build_graph, tree_delta, update_file};
use pixel_graph::{EdgeKind, GraphStore, Tier};

const SHARED_MANIFEST: &str =
    r#"{ "name": "@acme/shared", "exports": { "./server": "./src/server/index.ts" } }"#;
/// The web app links the shared package the way pnpm and yarn write it.
const WEB_MANIFEST: &str = r#"{ "dependencies": { "@acme/shared": "workspace:*" } }"#;
/// JSONC, as `tsc --init` writes it: comments and a trailing comma.
const WEB_TSCONFIG: &str = r#"{
  // Next.js alias
  "compilerOptions": {
    "paths": { "@/*": ["./src/*"], },
  },
}"#;
const SHARED: &str = "\
export async function callBackend(query: string): Promise<string> {
  return query;
}
";
const WEB_BACKEND: &str = "\
import { callBackend } from '@acme/shared/server';

export function me(): Promise<string> {
  return callBackend('me');
}
";
const WEB_PAGE: &str = "\
import { me } from '@/lib/backend';

export function Page(): Promise<string> {
  return me();
}
";
/// Another app defining the same names: what makes them ambiguous by name.
const ADMIN_BACKEND: &str = "\
export async function callBackend(query: string): Promise<string> {
  return query;
}

export function me(): Promise<string> {
  return callBackend('admin-me');
}
";

fn write(root: &Path, path: &str, body: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// `(caller, callee, tier)` of every calls edge of the store.
fn call_edges(db: &Path) -> Vec<(String, String, Tier)> {
    let store = GraphStore::open(db).unwrap();
    let mut edges = Vec::new();
    for file in store.files().unwrap() {
        for symbol in store.symbols_in_file(file.id).unwrap() {
            for edge in store.edges_from(symbol.id, Some(EdgeKind::Calls)).unwrap() {
                let callee = store.symbol_by_id(edge.dst_id).unwrap().unwrap();
                edges.push((symbol.uid.clone(), callee.uid, edge.tier));
            }
        }
    }
    edges.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    edges
}

fn fixture(root: &Path) -> PathBuf {
    write(root, "packages/shared/package.json", SHARED_MANIFEST);
    write(root, "packages/shared/src/server/index.ts", SHARED);
    write(root, "apps/web/package.json", WEB_MANIFEST);
    write(root, "apps/web/tsconfig.json", WEB_TSCONFIG);
    write(root, "apps/web/src/lib/backend.ts", WEB_BACKEND);
    write(root, "apps/web/src/app/page.ts", WEB_PAGE);
    write(root, "apps/admin/src/lib/backend.ts", ADMIN_BACKEND);
    let db = root.join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph(root, &db).unwrap();
    db
}

fn edge(src: &str, dst: &str) -> (String, String, Tier) {
    (src.to_string(), dst.to_string(), Tier::Exact)
}

fn expected() -> Vec<(String, String, Tier)> {
    vec![
        edge(
            "apps/admin/src/lib/backend.ts#me#function",
            "apps/admin/src/lib/backend.ts#callBackend#function",
        ),
        edge(
            "apps/web/src/app/page.ts#Page#function",
            "apps/web/src/lib/backend.ts#me#function",
        ),
        edge(
            "apps/web/src/lib/backend.ts#me#function",
            "packages/shared/src/server/index.ts#callBackend#function",
        ),
    ]
}

#[test]
fn an_alias_and_a_package_export_should_bind_like_a_relative_import() {
    let root = tempfile::tempdir().unwrap();
    let db = fixture(root.path());

    // Before: only the admin app's same-file edge; both names are defined
    // in two files, so the web calls stayed unresolved.
    assert_eq!(call_edges(&db), expected());
}

#[test]
fn the_edges_should_hold_after_an_update_of_the_caller_the_target_and_a_competitor() {
    let root = tempfile::tempdir().unwrap();
    let db = fixture(root.path());

    for (path, body) in [
        ("apps/web/src/app/page.ts", WEB_PAGE),
        ("apps/web/src/lib/backend.ts", WEB_BACKEND),
        ("packages/shared/src/server/index.ts", SHARED),
        ("apps/admin/src/lib/backend.ts", ADMIN_BACKEND),
    ] {
        write(root.path(), path, &format!("// edited\n{body}"));
        update_file(root.path(), &db, path).unwrap();
        assert_eq!(call_edges(&db), expected(), "{path} rewritten");
    }
}

#[test]
fn an_alias_target_added_later_should_be_bound_by_the_update() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "apps/web/tsconfig.json", WEB_TSCONFIG);
    write(root.path(), "apps/web/src/app/page.ts", WEB_PAGE);
    write(root.path(), "apps/admin/src/lib/backend.ts", ADMIN_BACKEND);
    let db = root.path().join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph(root.path(), &db).unwrap();

    write(
        root.path(),
        "apps/web/src/lib/backend.ts",
        "export function me(): void {}\n",
    );
    update_file(root.path(), &db, "apps/web/src/lib/backend.ts").unwrap();

    assert!(
        call_edges(&db).contains(&edge(
            "apps/web/src/app/page.ts#Page#function",
            "apps/web/src/lib/backend.ts#me#function",
        )),
        "{:?}",
        call_edges(&db)
    );
}

/// The web app's alias retargeted to the admin app.
const RETARGETED_TSCONFIG: &str =
    r#"{ "compilerOptions": { "paths": { "@/*": ["../admin/src/*"] } } }"#;

/// After the retarget the page's `me` is the admin app's.
fn retargeted() -> Vec<(String, String, Tier)> {
    vec![
        edge(
            "apps/admin/src/lib/backend.ts#me#function",
            "apps/admin/src/lib/backend.ts#callBackend#function",
        ),
        edge(
            "apps/web/src/app/page.ts#Page#function",
            "apps/admin/src/lib/backend.ts#me#function",
        ),
        edge(
            "apps/web/src/lib/backend.ts#me#function",
            "packages/shared/src/server/index.ts#callBackend#function",
        ),
    ]
}

#[test]
fn a_tsconfig_edit_should_make_the_graph_stale_and_its_delta_re_resolve() {
    let root = tempfile::tempdir().unwrap();
    let db = fixture(root.path());
    assert!(tree_delta(root.path(), &db).unwrap().unwrap().fresh);

    // No watcher saw this edit: only the freshness walk can.
    write(root.path(), "apps/web/tsconfig.json", RETARGETED_TSCONFIG);
    let delta = tree_delta(root.path(), &db).unwrap().unwrap();
    assert!(!delta.fresh, "a tsconfig.json is a freshness input");
    let changed: Vec<&str> = delta.changed.iter().map(|(rel, _)| rel.as_str()).collect();
    assert_eq!(changed, ["apps/web/tsconfig.json"]);
    apply_tree_delta(root.path(), &db, &delta).unwrap();
    assert_eq!(call_edges(&db), retargeted());
    assert!(tree_delta(root.path(), &db).unwrap().unwrap().fresh);
    // The config is hashed, never stored as a source file.
    let store = GraphStore::open(&db).unwrap();
    assert!(
        store
            .file_by_path("apps/web/tsconfig.json")
            .unwrap()
            .is_none()
    );
}

#[test]
fn an_update_of_a_tsconfig_should_rebind_the_imports_it_maps() {
    let root = tempfile::tempdir().unwrap();
    let db = fixture(root.path());

    write(root.path(), "apps/web/tsconfig.json", RETARGETED_TSCONFIG);
    update_file(root.path(), &db, "apps/web/tsconfig.json").unwrap();
    assert_eq!(call_edges(&db), retargeted(), "retargeted");

    write(root.path(), "apps/web/tsconfig.json", WEB_TSCONFIG);
    update_file(root.path(), &db, "apps/web/tsconfig.json").unwrap();
    assert_eq!(call_edges(&db), expected(), "restored");
}

/// Without the dependency the web app no longer links the shared package:
/// its `callBackend` is defined in two files and stays unresolved.
fn unlinked() -> Vec<(String, String, Tier)> {
    let mut edges = expected();
    edges.retain(|(src, _, _)| src != "apps/web/src/lib/backend.ts#me#function");
    edges
}

#[test]
fn a_package_json_edit_should_make_the_graph_stale_and_rebind_its_imports() {
    let root = tempfile::tempdir().unwrap();
    let db = fixture(root.path());

    write(root.path(), "apps/web/package.json", "{}");
    let delta = tree_delta(root.path(), &db).unwrap().unwrap();
    assert!(!delta.fresh, "a package.json is a freshness input");
    let changed: Vec<&str> = delta.changed.iter().map(|(rel, _)| rel.as_str()).collect();
    assert_eq!(changed, ["apps/web/package.json"]);
    apply_tree_delta(root.path(), &db, &delta).unwrap();
    assert_eq!(call_edges(&db), unlinked(), "unlinked");
    assert!(tree_delta(root.path(), &db).unwrap().unwrap().fresh);

    write(root.path(), "apps/web/package.json", WEB_MANIFEST);
    update_file(root.path(), &db, "apps/web/package.json").unwrap();
    assert_eq!(call_edges(&db), expected(), "relinked");
}

#[test]
fn a_package_added_after_its_importer_should_be_bound_by_the_update() {
    let root = tempfile::tempdir().unwrap();
    let db = fixture(root.path());
    fs::remove_dir_all(root.path().join("packages")).unwrap();
    build_graph(root.path(), &db).unwrap();
    let linked = edge(
        "apps/web/src/lib/backend.ts#me#function",
        "packages/shared/src/server/index.ts#callBackend#function",
    );
    assert!(!call_edges(&db).contains(&linked), "no package yet");

    write(root.path(), "packages/shared/package.json", SHARED_MANIFEST);
    update_file(root.path(), &db, "packages/shared/package.json").unwrap();
    write(root.path(), "packages/shared/src/server/index.ts", SHARED);
    update_file(root.path(), &db, "packages/shared/src/server/index.ts").unwrap();
    assert_eq!(call_edges(&db), expected());
}
