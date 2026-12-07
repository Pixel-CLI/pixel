// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! A TypeScript or JavaScript call without receiver never names a method
//! (#1511): a bare identifier resolves through the lexical environment, and
//! a class method is bound in none. Inside `markYearly(id) { return
//! markYearly(this.model, id); }` the call is the imported function; only
//! `this.markYearly(id)` reaches the method.

use std::fs;
use std::path::Path;

use pixel_graph::build::{build_graph, update_file};
use pixel_graph::{EdgeKind, GraphStore, Tier};

const PLAN: &str = "\
export async function markYearly(model: unknown, id: string): Promise<void> {
  return;
}
";
const SERVICE: &str = "\
import { markYearly } from './user-plan';

export class UserService {
  constructor(private readonly model: unknown) {}

  async activate(id: string): Promise<void> {
    await this.markYearly(id);
  }

  markYearly(id: string): Promise<void> {
    return markYearly(this.model, id);
  }

  run(): void {
    reset();
  }

  reset(): void {}
}
";
/// The same class without type annotations or parameter properties.
const SERVICE_JS: &str = "\
import { markYearly } from './user-plan';

export class UserService {
  constructor(model) {
    this.model = model;
  }

  async activate(id) {
    await this.markYearly(id);
  }

  markYearly(id) {
    return markYearly(this.model, id);
  }

  run() {
    reset();
  }

  reset() {}
}
";

fn write(root: &Path, path: &str, body: &str) {
    fs::write(root.join(path), body).unwrap();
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

fn fixture(root: &Path, service: &str, body: &str) -> std::path::PathBuf {
    write(root, "user-plan.ts", PLAN);
    write(root, service, body);
    let db = root.join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph(root, &db).unwrap();
    db
}

/// `activate` reaches the method through `this`; the method's bare call
/// reaches the imported function; `run`'s bare `reset()` reaches nothing,
/// since no function `reset` is in scope.
fn expected(service: &str) -> Vec<(String, String, Tier)> {
    vec![
        (
            format!("{service}#UserService.activate#method"),
            format!("{service}#UserService.markYearly#method"),
            Tier::Exact,
        ),
        (
            format!("{service}#UserService.markYearly#method"),
            "user-plan.ts#markYearly#function".to_string(),
            Tier::Exact,
        ),
    ]
}

#[test]
fn a_bare_call_inside_a_method_should_reach_the_imported_function_not_the_method() {
    for (service, body) in [
        ("user.service.ts", SERVICE),
        ("user.service.js", SERVICE_JS),
    ] {
        let root = tempfile::tempdir().unwrap();
        let db = fixture(root.path(), service, body);

        // Before the fix the method's own body linked to itself (Exact) and
        // `run` to the method `reset`: both wrong edges asserted as certain.
        assert_eq!(call_edges(&db), expected(service), "{service}");
    }
}

#[test]
fn the_edges_should_hold_after_an_update_of_the_caller_the_target_and_a_competitor() {
    let root = tempfile::tempdir().unwrap();
    let service = "user.service.ts";
    let db = fixture(root.path(), service, SERVICE);

    write(root.path(), service, &format!("// users\n{SERVICE}"));
    update_file(root.path(), &db, service).unwrap();
    assert_eq!(call_edges(&db), expected(service), "caller rewritten");

    write(root.path(), "user-plan.ts", &format!("// plan\n{PLAN}"));
    update_file(root.path(), &db, "user-plan.ts").unwrap();
    assert_eq!(call_edges(&db), expected(service), "target rewritten");

    // A second class defining `markYearly` and `reset` as methods offers no
    // candidate to a bare call either.
    write(
        root.path(),
        "order.service.ts",
        "export class OrderService {\n  markYearly(): void {}\n  reset(): void {}\n}\n",
    );
    update_file(root.path(), &db, "order.service.ts").unwrap();
    assert_eq!(call_edges(&db), expected(service), "a competitor added");
}

#[test]
fn a_bare_call_should_still_reach_a_function_of_its_own_file() {
    let root = tempfile::tempdir().unwrap();
    write(
        root.path(),
        "local.ts",
        "function reset(): void {}\n\nexport class Job {\n  run(): void {\n    reset();\n  }\n  reset(): void {}\n}\n",
    );
    let db = root.path().join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph(root.path(), &db).unwrap();

    assert_eq!(
        call_edges(&db),
        vec![(
            "local.ts#Job.run#method".to_string(),
            "local.ts#reset#function".to_string(),
            Tier::Exact,
        )]
    );
}

#[test]
fn a_method_of_the_name_should_keep_a_bare_call_ambiguous() {
    let root = tempfile::tempdir().unwrap();
    // `set` is a method in `store.ts` and a function in `flow.ts`; the bare
    // `set()` in `chat.ts` imports neither and may be a destructured local.
    // Leaving the method out of the candidates must not make `flow.ts`'s
    // function the name's sole definition.
    write(
        root.path(),
        "store.ts",
        "export class Store {\n  set(): void {}\n}\n",
    );
    write(root.path(), "flow.ts", "export function set(): void {}\n");
    write(
        root.path(),
        "chat.ts",
        "export function send(): void {\n  set();\n}\n",
    );
    let db = root.path().join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph(root.path(), &db).unwrap();

    assert_eq!(call_edges(&db), vec![]);
}
