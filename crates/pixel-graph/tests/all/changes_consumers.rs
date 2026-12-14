// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Integration tests for what `changes::detect` says about each changed
//! symbol (`change`, `change_basis`, `signature_changed`) and about the call
//! sites the change may affect (`consumers`), against a real repository and
//! a real graph build.

use std::path::Path;

use pixel_graph::build::build_graph;
use pixel_graph::changes::{ChangesReport, Consumer, detect};
use pixel_graph::store::GraphStore;

fn tmpdir(name: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("pixel-consumers-{name}-"))
        .tempdir()
        .unwrap()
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

fn lib_v1() -> String {
    [
        "export function keep(n: number): number {",
        "  return n + 1",
        "}",
        "export function gone(n: number): number {",
        "  return n + 2",
        "}",
        "",
    ]
    .join("\n")
}

/// `useKeep` calls `keep` on line 3, `useGone` calls `gone` on line 6.
fn use_v1() -> String {
    [
        "import { keep, gone } from './lib'",
        "export function useKeep(n: number): number {",
        "  return keep(n)",
        "}",
        "export function useGone(n: number): number {",
        "  return gone(n)",
        "}",
        "",
    ]
    .join("\n")
}

fn repo(name: &str) -> tempfile::TempDir {
    let root_dir = tmpdir(name);
    let root = root_dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.ts"), lib_v1()).unwrap();
    std::fs::write(root.join("src/use.ts"), use_v1()).unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "baseline"]);
    root_dir
}

fn report(root: &Path, base: Option<&str>) -> ChangesReport {
    let db_dir = tmpdir("db");
    let db = db_dir.path().join("graph.db");
    build_graph(root, &db).unwrap();
    let store = GraphStore::open(&db).unwrap();
    detect(&store, root, base, false).unwrap()
}

/// `useKeep`'s resolved call to `keep`, imported by name.
fn keep_consumer() -> Consumer {
    Consumer {
        of: "src/lib.ts#keep#function".into(),
        path: "src/use.ts".into(),
        line: 3,
        caller: Some("src/use.ts#useKeep#function".into()),
        basis: "calls".into(),
        tier: Some("exact".into()),
        same_file: false,
    }
}

fn judged(r: &ChangesReport, name: &str) -> (String, String, Option<bool>) {
    let s = r
        .symbols
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("{name} not reported: {:?}", r.symbols));
    (
        s.change.clone(),
        s.change_basis.clone(),
        s.signature_changed,
    )
}

#[test]
fn a_body_edit_is_modified_with_its_resolved_callers_as_consumers() {
    let root_dir = repo("body");
    let root = root_dir.path();
    std::fs::write(
        root.join("src/lib.ts"),
        lib_v1().replace("return n + 1", "return n + 11"),
    )
    .unwrap();
    let r = report(root, Some("HEAD"));
    assert_eq!(
        judged(&r, "keep"),
        ("modified".into(), "symbol".into(), Some(false))
    );
    assert_eq!(r.consumers, vec![keep_consumer()]);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_signature_edit_is_flagged_as_one() {
    let root_dir = repo("signature");
    let root = root_dir.path();
    std::fs::write(
        root.join("src/lib.ts"),
        lib_v1().replace(
            "export function keep(n: number): number {",
            "export function keep(n: number, m: number): number {",
        ),
    )
    .unwrap();
    let r = report(root, Some("HEAD"));
    assert_eq!(
        judged(&r, "keep"),
        ("modified".into(), "symbol".into(), Some(true))
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_function_added_to_a_modified_file_is_added_not_modified() {
    let root_dir = repo("added-symbol");
    let root = root_dir.path();
    let grown = format!(
        "{}{}",
        lib_v1(),
        ["export function fresh(): number {", "  return 3", "}", ""].join("\n")
    );
    std::fs::write(root.join("src/lib.ts"), grown).unwrap();
    let r = report(root, Some("HEAD"));
    assert_eq!(judged(&r, "fresh"), ("added".into(), "symbol".into(), None));
    assert!(
        r.consumers.iter().all(|c| !c.of.contains("fresh")),
        "{:?}",
        r.consumers
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_new_file_is_added_on_the_file_status_alone() {
    let root_dir = repo("added-file");
    let root = root_dir.path();
    std::fs::write(
        root.join("src/new.ts"),
        "export function brandNew(): number {\n  return 4\n}\n",
    )
    .unwrap();
    git(root, &["add", "src/new.ts"]);
    let r = report(root, Some("HEAD"));
    assert_eq!(
        judged(&r, "brandNew"),
        ("added".into(), "file".into(), None)
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_deleted_function_lists_the_unresolved_sites_still_naming_it() {
    let root_dir = repo("deleted");
    let root = root_dir.path();
    let without_gone = [
        "export function keep(n: number): number {",
        "  return n + 1",
        "}",
        "",
    ]
    .join("\n");
    std::fs::write(root.join("src/lib.ts"), without_gone).unwrap();
    let r = report(root, Some("HEAD"));
    let names: Vec<&str> = r.unanchored.iter().map(|u| u.name.as_str()).collect();
    assert_eq!(names, vec!["gone"]);
    // The deletion's anchor line touches `keep`, which ends right above
    // it, so `keep`'s caller is listed too, after `gone`'s by `of`.
    assert_eq!(
        r.consumers,
        vec![
            Consumer {
                of: "src/lib.ts#gone#function".into(),
                path: "src/use.ts".into(),
                line: 6,
                caller: Some("src/use.ts#useGone#function".into()),
                basis: "unresolved_name".into(),
                tier: None,
                same_file: false,
            },
            keep_consumer(),
        ]
    );
    assert_eq!(r.envelope.unresolved_same_name, 1);
    assert!(r.envelope.lower_bound);
    assert_eq!(
        r.envelope_note,
        "lower bound: unresolved same-name call sites exist for gone"
    );
    assert_eq!(r.risk, "MEDIUM");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn surviving_caller_should_be_same_file_when_rename_deletes_its_callee() {
    let root_dir = tmpdir("renamed-with-deletion");
    let root = root_dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    let surviving = [
        "export function useHelper(n: number): number {",
        "  const input = Math.max(0, n)",
        "  return helper(input)",
        "}",
        "",
    ]
    .join("\n");
    std::fs::write(
        root.join("src/old.ts"),
        format!("function helper(n: number) {{ return n }}\n{surviving}"),
    )
    .unwrap();
    // Competing definitions keep the unresolved call's line in the graph
    // after deletion without giving it a unique repo-wide target.
    for path in ["src/other.ts", "src/another.ts"] {
        std::fs::write(root.join(path), "export function helper() {}\n").unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "baseline"]);
    git(root, &["mv", "src/old.ts", "src/new.ts"]);
    std::fs::write(root.join("src/new.ts"), surviving).unwrap();
    git(root, &["add", "src/new.ts"]);

    let r = report(root, Some("HEAD"));
    // One diff entry proves Git paired the paths as a rename.
    assert_eq!(r.changed_files, 1);
    let [gone] = r.unanchored.as_slice() else {
        panic!("expected only the removed helper: {:?}", r.unanchored);
    };
    assert_eq!(gone.path, "src/old.ts");
    assert_eq!(gone.uid, "src/old.ts#helper#function");
    assert_eq!(
        r.consumers,
        vec![Consumer {
            of: "src/old.ts#helper#function".into(),
            path: "src/new.ts".into(),
            line: 3,
            caller: Some("src/new.ts#useHelper#function".into()),
            basis: "unresolved_name".into(),
            tier: None,
            same_file: true,
        }]
    );
}

#[test]
fn the_base_names_the_side_the_diff_compared_against() {
    let root_dir = repo("base-label");
    let root = root_dir.path();
    std::fs::write(
        root.join("src/lib.ts"),
        lib_v1().replace("return n + 1", "return n + 11"),
    )
    .unwrap();
    assert_eq!(report(root, None).base, "index");
    assert_eq!(report(root, Some("HEAD")).base, "HEAD");
    let _ = std::fs::remove_dir_all(root);
}

/// Callers of a body edit to `Svc.helper`: `m0`..`m{internal - 1}` inside
/// the class, then one function per file `src/use{i}.ts` for `external`.
fn fan_in_repo(name: &str, internal: usize, external: usize) -> tempfile::TempDir {
    let root_dir = tmpdir(name);
    let root = root_dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/svc.ts"), svc(internal, "n + 1")).unwrap();
    for i in 0..external {
        let user = [
            "import { Svc } from './svc'".to_string(),
            format!("export function use{i}(): number {{"),
            format!("  return new Svc().helper({i})"),
            "}".to_string(),
            String::new(),
        ]
        .join("\n");
        std::fs::write(root.join(format!("src/use{i}.ts")), user).unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "baseline"]);
    root_dir
}

/// `helper` on lines 2-4 with `body`, then `internal` methods calling it.
fn svc(internal: usize, body: &str) -> String {
    let mut lines = vec![
        "export class Svc {".to_string(),
        "  helper(n: number): number {".to_string(),
        format!("    return {body}"),
        "  }".to_string(),
    ];
    for i in 0..internal {
        lines.push(format!("  m{i}(): number {{"));
        lines.push(format!("    return this.helper({i})"));
        lines.push("  }".to_string());
    }
    lines.push("}".to_string());
    lines.push(String::new());
    lines.join("\n")
}

/// `(of, path, same_file)` of every consumer, sorted.
fn sites(r: &ChangesReport) -> Vec<(String, String, bool)> {
    let mut sites: Vec<(String, String, bool)> = r
        .consumers
        .iter()
        .map(|c| (c.of.clone(), c.path.clone(), c.same_file))
        .collect();
    sites.sort();
    sites
}

const SVC: &str = "src/svc.ts#Svc#class";
const HELPER: &str = "src/svc.ts#Svc.helper#method";

fn site(of: &str, path: &str, same_file: bool) -> (String, String, bool) {
    (of.to_string(), path.to_string(), same_file)
}

#[test]
fn callers_in_the_changed_symbols_own_file_are_listed_but_do_not_raise_the_risk() {
    let root_dir = fan_in_repo("same-file", 20, 1);
    let root = root_dir.path();
    std::fs::write(root.join("src/svc.ts"), svc(20, "n + 2")).unwrap();
    let r = report(root, Some("HEAD"));
    let changed: Vec<&str> = r.symbols.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(changed, vec!["Svc", "helper"]);
    // The class's 20 readers of `helper` are read with the change; only
    // `use0`, in another file, is blast radius: one caller, LOW.
    assert_eq!(r.risk, "LOW", "{}", r.envelope_note);
    let mut want = vec![site(HELPER, "src/svc.ts", true); 20];
    want.push(site(HELPER, "src/use0.ts", false));
    want.push(site(SVC, "src/use0.ts", false));
    want.sort();
    assert_eq!(sites(&r), want);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn callers_in_other_files_still_raise_the_risk() {
    let root_dir = fan_in_repo("other-files", 0, 20);
    let root = root_dir.path();
    std::fs::write(root.join("src/svc.ts"), svc(0, "n + 2")).unwrap();
    let r = report(root, Some("HEAD"));
    assert_eq!(r.risk, "HIGH", "{}", r.envelope_note);
    let mut want: Vec<(String, String, bool)> = (0..20)
        .flat_map(|i| {
            let path = format!("src/use{i}.ts");
            [site(HELPER, &path, false), site(SVC, &path, false)]
        })
        .collect();
    want.sort();
    assert_eq!(sites(&r), want);
    let _ = std::fs::remove_dir_all(root);
}

/// The risk step, the note and the envelope are one fact: unresolved
/// same-name sites of a changed symbol's name. `produce` has two definitions
/// and one importless call site, which stays unresolved; `helper` has one
/// definition and no site. The envelope is what the daemon's
/// `epistemics.lower_bound` reads, so it must say exactly what the risk
/// step and the note say (#1528).
#[test]
fn unresolved_same_name_sites_raise_risk_note_and_envelope_together() {
    let root_dir = tmpdir("same-name");
    let root = root_dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    for (name, body) in [
        ("a", "pub fn produce() -> i32 { 1 }\n"),
        ("b", "pub fn produce() -> i32 { 2 }\n"),
        ("c", "pub fn consumer() -> i32 { produce() }\n"),
        ("d", "pub fn helper() -> i32 { 4 }\n"),
    ] {
        std::fs::write(root.join(format!("src/{name}.rs")), body).unwrap();
    }
    std::fs::write(
        root.join("src/lib.rs"),
        "pub mod a;\npub mod b;\npub mod c;\npub mod d;\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "baseline"]);

    std::fs::write(root.join("src/d.rs"), "pub fn helper() -> i32 { 5 }\n").unwrap();
    let complete = report(root, None);
    assert_eq!(complete.risk, "LOW");
    assert_eq!(
        complete.envelope_note,
        "all call sites for changed symbols resolved"
    );
    assert!(!complete.envelope.lower_bound);
    assert_eq!(complete.envelope.unresolved_same_name, 0);

    git(root, &["checkout", "--", "src/d.rs"]);
    std::fs::write(root.join("src/a.rs"), "pub fn produce() -> i32 { 3 }\n").unwrap();
    let bounded = report(root, None);
    assert_eq!(bounded.risk, "MEDIUM", "LOW raised one step");
    assert_eq!(
        bounded.envelope_note,
        "lower bound: unresolved same-name call sites exist for produce"
    );
    assert!(bounded.envelope.lower_bound);
    assert_eq!(bounded.envelope.unresolved_same_name, 1);
    let _ = std::fs::remove_dir_all(root);
}

/// `total` calls `pick`, a reader of the multi-name declaration on line 2.
fn order_v1() -> String {
    [
        "class Order",
        "  attr_reader :pick, :params, :headers",
        "",
        "  def total",
        "    pick",
        "  end",
        "end",
        "",
    ]
    .join("\n")
}

fn ruby_repo(name: &str) -> tempfile::TempDir {
    ruby_repo_with_source(name, &order_v1())
}

fn ruby_repo_with_source(name: &str, source: &str) -> tempfile::TempDir {
    let root_dir = tmpdir(name);
    let root = root_dir.path();
    std::fs::create_dir_all(root.join("app")).unwrap();
    std::fs::write(root.join("app/order.rb"), source).unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "baseline"]);
    root_dir
}

fn method_changes(r: &ChangesReport) -> Vec<(String, String, Option<bool>)> {
    let mut got: Vec<_> = r
        .symbols
        .iter()
        .filter(|s| s.uid.ends_with("#method"))
        .map(|s| (s.name.clone(), s.change.clone(), s.signature_changed))
        .collect();
    got.sort();
    got
}

fn delegate_report(before: &str, after: &str) -> ChangesReport {
    let source = |declaration: &str| {
        format!("class Order\n  {declaration}\n  def total\n    email\n  end\nend\n")
    };
    let dir = ruby_repo_with_source("delegates", &source(before));
    std::fs::write(dir.path().join("app/order.rb"), source(after)).unwrap();
    report(dir.path(), Some("HEAD"))
}

#[test]
fn delegate_edits_affect_only_added_or_removed_methods() {
    for sep in [" ", "\n    "] {
        let before = format!("delegate :email,{sep}:phone,{sep}to: :user");
        let extra = before.replace(":phone,", ":phone, :locale,");
        let added = delegate_report(&before, &extra);
        assert_eq!(
            method_changes(&added),
            [("locale".into(), "added".into(), None)]
        );
        assert!(added.consumers.is_empty(), "{:?}", added.consumers);
        assert_eq!(added.risk, "LOW");

        let removed = delegate_report(&extra, &before);
        assert!(method_changes(&removed).is_empty());
        assert_eq!(
            removed
                .unanchored
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["locale"]
        );
        let reordered = delegate_report(
            &before,
            &format!("delegate :phone,{sep}:email,{sep}to: :user"),
        );
        assert!(method_changes(&reordered).is_empty());
        assert!(reordered.consumers.is_empty());
    }
}

#[test]
fn delegate_options_apply_to_all_names_even_on_a_later_line() {
    let before = "delegate :email, :phone,\n    to: :user";
    for (options, prefix) in [
        ("to: :buyer", ""),
        ("to: :user, private: true", ""),
        ("to: :user, allow_nil: true", ""),
        ("to: :user, prefix: false", ""),
        ("to: :user, prefix: true", "user_"),
        ("to: :user, prefix: :buyer", "buyer_"),
    ] {
        let r = delegate_report(before, &before.replace("to: :user", options));
        assert_eq!(
            method_changes(&r),
            ["email", "phone"].map(|name| (
                format!("{prefix}{name}"),
                "modified".into(),
                Some(true)
            )),
            "{options}"
        );
        assert!(
            r.consumers
                .iter()
                .any(|c| c.of.ends_with("#Order#email#method")),
            "{options}: {:?}",
            r.consumers
        );
        if !prefix.is_empty() {
            assert_eq!(r.unanchored.len(), 2);
        }
    }
}

#[test]
fn delegate_option_order_is_irrelevant_but_ambiguous_renames_are_additions() {
    let same = delegate_report(
        "delegate :email, to: :user, allow_nil: true",
        "delegate :email, allow_nil: true,\n    to: :user",
    );
    assert!(method_changes(&same).is_empty());
    let ambiguous = delegate_report(
        "delegate :email, to: :user, prefix: :a\n  delegate :email, to: :user, prefix: :b",
        "delegate :email, to: :user, prefix: :c",
    );
    assert_eq!(
        method_changes(&ambiguous),
        [("c_email".into(), "added".into(), None)]
    );
    assert_eq!(ambiguous.unanchored.len(), 2);
}

#[test]
fn delegate_new_prefix_alongside_original_is_an_addition() {
    let before = "delegate :email, to: :user";
    let r = delegate_report(
        before,
        &format!("{before}\n  delegate :email, to: :user, prefix: true"),
    );
    assert_eq!(
        method_changes(&r),
        [("user_email".into(), "added".into(), None)]
    );
}

/// Appending a name to an `attr_reader` line adds that reader and changes
/// no other: `pick` keeps its definition, so `total`, which calls it, is no
/// consumer of the change and the risk stays where the new reader puts it.
#[test]
fn a_name_appended_to_an_attr_reader_line_is_the_only_change() {
    let root_dir = ruby_repo("attr-append");
    let root = root_dir.path();
    std::fs::write(
        root.join("app/order.rb"),
        order_v1().replace(":params, :headers", ":params, :headers, :token"),
    )
    .unwrap();
    let r = report(root, Some("HEAD"));
    assert_eq!(method_changes(&r), [("token".into(), "added".into(), None)]);
    assert_eq!(r.consumers, Vec::<Consumer>::new());
    assert_eq!(r.risk, "LOW");
    assert!(r.unanchored.is_empty(), "{:?}", r.unanchored);
    let _ = std::fs::remove_dir_all(root);
}

/// Turning a reader into an accessor changes what every name on the line
/// defines: each reader is modified with its signature, and keeps its
/// callers as consumers.
#[test]
fn an_attr_reader_turned_accessor_modifies_every_name() {
    let root_dir = ruby_repo("attr-kind");
    let root = root_dir.path();
    std::fs::write(
        root.join("app/order.rb"),
        order_v1().replace("attr_reader :pick", "attr_accessor :pick"),
    )
    .unwrap();
    let r = report(root, Some("HEAD"));
    assert_eq!(
        method_changes(&r),
        [
            ("headers".into(), "modified".into(), Some(true)),
            ("headers=".into(), "added".into(), None),
            ("params".into(), "modified".into(), Some(true)),
            ("params=".into(), "added".into(), None),
            ("pick".into(), "modified".into(), Some(true)),
            ("pick=".into(), "added".into(), None),
        ]
    );
    assert_eq!(
        r.consumers
            .iter()
            .map(|c| c.of.as_str())
            .collect::<Vec<_>>(),
        ["app/order.rb#Order#pick#method"]
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Reordering the names changes no definition: no reader is reported, so
/// none brings its callers in.
#[test]
fn reordered_attr_reader_names_change_nothing() {
    let root_dir = ruby_repo("attr-reorder");
    let root = root_dir.path();
    std::fs::write(
        root.join("app/order.rb"),
        order_v1().replace(":pick, :params, :headers", ":headers, :pick, :params"),
    )
    .unwrap();
    let r = report(root, Some("HEAD"));
    assert_eq!(method_changes(&r), []);
    assert_eq!(r.consumers, Vec::<Consumer>::new());
    assert_eq!(r.risk, "LOW");
    let _ = std::fs::remove_dir_all(root);
}

/// An external caller can break without a single byte changing in the
/// declaration. Compare both directions, including removal of a section.
#[test]
fn ruby_visibility_changes_should_name_only_the_affected_signatures() {
    let source = "class User\n  attr_reader :token\n  def name\n    1\n  end\n  def self.build; end\n  public\n  def untouched; end\nend\n";
    for (from, to, affected) in [
        ("def name", "private def name", vec!["name"]),
        ("def name", "private\n  def name", vec!["name"]),
        ("attr_reader", "private attr_reader", vec!["token"]),
        (
            "attr_reader",
            "private\n  attr_reader",
            vec!["name", "token"],
        ),
        ("public\n", "private :name\n  public\n", vec!["name"]),
        ("public\n", "private :token\n  public\n", vec!["token"]),
        (
            "public\n",
            "protected :name, :token\n  public\n",
            vec!["name", "token"],
        ),
        (
            "public\n",
            "private :name\n  public :name\n  public\n",
            vec![],
        ),
        ("def name", "protected\n  public def name", vec![]),
    ] {
        let changed = source.replace(from, to);
        let expected: Vec<_> = affected
            .iter()
            .map(|name| (name.to_string(), "modified".to_string(), Some(true)))
            .collect();
        for (old, new) in [(source, changed.as_str()), (changed.as_str(), source)] {
            let dir = ruby_repo_with_source("visibility", old);
            std::fs::write(dir.path().join("app/order.rb"), new).unwrap();
            let mut signatures = method_changes(&report(dir.path(), Some("HEAD")));
            signatures.retain(|(_, _, changed)| *changed != Some(false));
            assert_eq!(signatures, expected, "{old} -> {new}");
        }
    }
}

/// Making the readers private breaks their outside callers: each is
/// modified with its signature, not skipped as an unchanged declaration.
#[test]
fn an_attr_reader_made_private_inline_modifies_every_name() {
    let root_dir = ruby_repo("attr-private-inline");
    let root = root_dir.path();
    std::fs::write(
        root.join("app/order.rb"),
        order_v1().replace("  attr_reader :pick", "  private attr_reader :pick"),
    )
    .unwrap();
    let r = report(root, Some("HEAD"));
    assert_eq!(
        method_changes(&r),
        [
            ("headers".into(), "modified".into(), Some(true)),
            ("params".into(), "modified".into(), Some(true)),
            ("pick".into(), "modified".into(), Some(true)),
        ]
    );
    let _ = std::fs::remove_dir_all(root);
}

/// A `private` section inserted above a line the diff also edits makes the
/// readers on it private: each is modified with its signature, beside the
/// name the edit added. The following method enters the same section.
#[test]
fn a_private_section_above_an_edited_attr_reader_line_modifies_every_name() {
    let root_dir = ruby_repo("attr-private-section");
    let root = root_dir.path();
    std::fs::write(
        root.join("app/order.rb"),
        order_v1().replace(
            "  attr_reader :pick, :params, :headers",
            "  private\n  attr_reader :pick, :params, :headers, :token",
        ),
    )
    .unwrap();
    let r = report(root, Some("HEAD"));
    assert_eq!(
        method_changes(&r),
        [
            ("headers".into(), "modified".into(), Some(true)),
            ("params".into(), "modified".into(), Some(true)),
            ("pick".into(), "modified".into(), Some(true)),
            ("token".into(), "added".into(), None),
            ("total".into(), "modified".into(), Some(true)),
        ]
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Static extraction sees the reader on both sides, but changing its guard
/// can remove it at runtime. Its caller still needs to appear in the report.
#[test]
fn an_attr_reader_guard_change_should_report_its_caller() {
    for (before, after) in [
        (" if true", " if false"),
        ("", " if false"),
        (" if false", ""),
    ] {
        let source = |guard| {
            order_v1().replace(
                "attr_reader :pick, :params, :headers",
                &format!("attr_reader :pick{guard}"),
            )
        };
        let root_dir = ruby_repo_with_source("attr-guard", &source(before));
        let root = root_dir.path();
        std::fs::write(root.join("app/order.rb"), source(after)).unwrap();

        let r = report(root, Some("HEAD"));
        assert_eq!(
            method_changes(&r),
            [("pick".into(), "modified".into(), Some(false))],
            "{before:?} -> {after:?}"
        );
        assert_eq!(
            r.consumers
                .iter()
                .map(|c| (c.of.as_str(), c.caller.as_deref()))
                .collect::<Vec<_>>(),
            [(
                "app/order.rb#Order#pick#method",
                Some("app/order.rb#Order#total#method")
            )]
        );
    }
}

#[test]
fn deleted_single_definition_should_keep_both_callers_on_fresh_and_updated_graphs() {
    for (ext, name, local, def, other, line) in [
        (
            "ts",
            "goneTs",
            "export function localUse() { return goneTs() }\n",
            "export function goneTs(){ return 1 }\n",
            "import {goneTs} from './lib'\nexport function otherUse(){return goneTs()}\n",
            1,
        ),
        (
            "rb",
            "gone_rb",
            "def local_use\n  gone_rb()\nend\n",
            "def gone_rb\n  1\nend\n",
            "def other_use\n  gone_rb()\nend\n",
            2,
        ),
    ] {
        let project = tmpdir(ext);
        let root = project.path();
        let db_dir = tmpdir("db");
        let lib = format!("lib.{ext}");
        let client = format!("use.{ext}");
        std::fs::write(root.join(&lib), format!("{local}{def}")).unwrap();
        std::fs::write(root.join(&client), other).unwrap();
        git(root, &["init", "-q"]);
        git(root, &["add", "."]);
        git(
            root,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "base"],
        );
        let db = db_dir.path().join("graph.db");
        build_graph(root, &db).unwrap();
        std::fs::write(root.join(&lib), local).unwrap();
        let stale = GraphStore::open(&db).unwrap();
        assert!(
            detect(&stale, root, Some("HEAD"), false)
                .unwrap()
                .unanchored
                .is_empty()
        );
        drop(stale);
        pixel_graph::build::update_file(root, &db, &lib).unwrap();
        let updated = GraphStore::open(&db).unwrap();
        let incremental = detect(&updated, root, Some("HEAD"), false).unwrap();
        drop(updated);
        build_graph(root, &db).unwrap();
        let rebuilt = GraphStore::open(&db).unwrap();
        for r in [
            report(root, Some("HEAD")),
            incremental,
            detect(&rebuilt, root, Some("HEAD"), false).unwrap(),
        ] {
            let [gone] = r.unanchored.as_slice() else {
                panic!("{:?}", r.unanchored)
            };
            assert_eq!(gone.name, name);
            assert_eq!(r.consumers.len(), 2, "{ext}: {:?}", r.consumers);
            for (path, site, same, caller) in [
                (
                    &lib,
                    line,
                    true,
                    if ext == "ts" { "localUse" } else { "local_use" },
                ),
                (
                    &client,
                    2,
                    false,
                    if ext == "ts" { "otherUse" } else { "other_use" },
                ),
            ] {
                let found = r.consumers.iter().find(|c| &c.path == path).unwrap();
                assert_eq!(found.of, gone.uid);
                assert_eq!(found.line, site);
                assert_eq!(found.same_file, same);
                assert_eq!(found.basis, "unresolved_name");
                assert_eq!(found.tier, None);
                assert!(found.caller.as_deref().unwrap().contains(caller));
            }
            assert!(r.envelope.lower_bound);
            assert_eq!(r.envelope.unresolved_same_name, 2);
        }
    }
}

#[test]
fn compacted_callers_should_require_matching_bytes_and_a_bare_call() {
    let project = tmpdir("compacted");
    let root = project.path();
    let lib = root.join("lib.ts");
    let surviving = "function use() {\n  obj.gone()\n  gone()\n  gone()\n}\n";
    std::fs::write(&lib, format!("function gone() {{}}\n{surviving}")).unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(
        root,
        &["-c", "commit.gpgsign=false", "commit", "-qm", "base"],
    );
    std::fs::write(&lib, surviving).unwrap();
    let dir = tmpdir("db");
    let db = dir.path().join("graph.db");
    build_graph(root, &db).unwrap();
    let store = GraphStore::open(&db).unwrap();
    assert!(store.unresolved_named("gone").unwrap().is_empty());
    assert_eq!(store.files_calling_unnamed("gone").unwrap(), ["lib.ts"]);
    let r = detect(&store, root, Some("HEAD"), false).unwrap();
    assert_eq!(
        r.consumers.iter().map(|c| c.line).collect::<Vec<_>>(),
        [3, 4]
    );
    assert!(r.envelope.lower_bound);
    assert_eq!(r.envelope.unresolved_same_name, 2);
    // A newer working tree cannot supply coordinates for the old graph.
    std::fs::write(&lib, format!("// moved\n{surviving}")).unwrap();
    let stale = detect(&store, root, Some("HEAD"), false).unwrap();
    assert!(stale.consumers.is_empty());
}
