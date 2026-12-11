// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! RSpec's `described_class` is the constant its example group names, so a
//! spec that only reaches its subject through it links to that class, keeps
//! the link through incremental updates, and is suggested when the class
//! changes. A group described by a string names no class.

use std::fs;
use std::path::Path;

use pixel_graph::GraphStore;
use pixel_graph::build::{build_graph, update_file};
use pixel_graph::changes::detect;

const MODEL: &str = "app/models/invoice.rb";
const SPEC: &str = "spec/models/invoice_spec.rb";
const STRING_SPEC: &str = "spec/models/totals_spec.rb";

const MODEL_V1: &str = "module Billing\n  class Invoice\n    def self.total\n      0\n    end\n\n    def lines\n      []\n    end\n  end\nend\n";
const MODEL_V2: &str = "module Billing\n  class Invoice\n    def self.total\n      1\n    end\n\n    def lines\n      [1]\n    end\n  end\nend\n";
/// Same-name methods on another class: a name-only match is ambiguous, so
/// an edge to `Billing::Invoice` can only come from the receiver.
const LEDGER: &str = "class Ledger\n  def self.total; end\n  def lines; end\nend\n";

fn spec() -> String {
    [
        "RSpec.describe Billing::Invoice do",
        "  it { described_class.total }",
        "  it { described_class.new.lines }",
        "  describe '#lines' do",
        "    it { described_class.new(1).lines }",
        "  end",
        "end",
        "",
    ]
    .join("\n")
}

fn string_spec() -> String {
    [
        "RSpec.describe 'billing totals' do",
        "  it { described_class.total }",
        "end",
        "",
    ]
    .join("\n")
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

/// `(site line, callee, target, tier)` of every `total`/`lines` edge whose
/// caller is in `file`.
fn edges(db: &Path, file: &str) -> Vec<(u32, String, String, String)> {
    let store = GraphStore::open(db).unwrap();
    let mut query = store
        .conn()
        .prepare(
            "SELECT e.site_line, e.callee, dst.qualified, e.tier FROM edges e
              JOIN symbols src ON src.id=e.src_id JOIN files f ON f.id=src.file_id
              JOIN symbols dst ON dst.id=e.dst_id
             WHERE f.path=?1 AND COALESCE(e.callee, dst.name) IN ('total', 'lines')
             ORDER BY e.site_line, e.callee, dst.qualified",
        )
        .unwrap();
    query
        .query_map([file], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// `(site line, name, receiver)` of every unresolved `total`/`lines` row of `file`.
fn unresolved(db: &Path, file: &str) -> Vec<(u32, String, Option<String>)> {
    let store = GraphStore::open(db).unwrap();
    let mut query = store
        .conn()
        .prepare(
            "SELECT u.site_line, u.name, u.receiver FROM unresolved_calls u
              JOIN files f ON f.id=u.file_id
             WHERE f.path=?1 AND u.name IN ('total', 'lines')
             ORDER BY u.site_line, u.name",
        )
        .unwrap();
    query
        .query_map([file], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn expected(rows: &[(u32, &str, &str, &str)]) -> Vec<(u32, String, String, String)> {
    rows.iter()
        .map(|&(line, name, target, tier)| (line, name.into(), target.into(), tier.into()))
        .collect()
}

#[test]
fn described_class_should_link_the_spec_to_its_group_class_through_every_update() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let spec = spec();
    let string_spec = string_spec();
    write(
        root,
        &[
            (MODEL, MODEL_V1),
            ("app/models/ledger.rb", LEDGER),
            (SPEC, &spec),
            (STRING_SPEC, &string_spec),
        ],
    );
    let db = root.join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph(root, &db).unwrap();
    let want = expected(&[
        (2, "total", "Billing::Invoice.total", "exact"),
        (3, "lines", "Billing::Invoice#lines", "exact"),
        (5, "lines", "Billing::Invoice#lines", "exact"),
    ]);
    let string_row = vec![(2, "total".to_string(), Some("described_class".to_string()))];
    assert_eq!(edges(&db, SPEC), want);
    assert_eq!(unresolved(&db, SPEC), Vec::new());
    assert_eq!(
        edges(&db, STRING_SPEC),
        Vec::new(),
        "a string names no class"
    );
    assert_eq!(unresolved(&db, STRING_SPEC), string_row);
    // A competing definition the spec cannot reach: `Billing` inside
    // `Archive` is another constant.
    let rival = "module Archive\n  module Billing\n    class Invoice\n      def self.total; end\n      def lines; end\n    end\n  end\nend\n";
    for (file, text) in [
        (SPEC, spec.as_str()),
        (MODEL, MODEL_V1),
        ("app/models/rival.rb", rival),
        (STRING_SPEC, string_spec.as_str()),
    ] {
        write(root, &[(file, &format!("{text}\n"))]);
        update_file(root, &db, file).unwrap();
        assert_eq!(edges(&db, SPEC), want, "after updating {file}");
        assert_eq!(unresolved(&db, SPEC), Vec::new(), "after updating {file}");
        assert_eq!(edges(&db, STRING_SPEC), Vec::new(), "after updating {file}");
        assert_eq!(
            unresolved(&db, STRING_SPEC),
            string_row,
            "after updating {file}"
        );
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
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

#[test]
fn what_changed_should_suggest_the_spec_that_reaches_the_class_through_described_class() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        &[
            (MODEL, MODEL_V1),
            ("app/models/ledger.rb", LEDGER),
            (SPEC, &spec()),
            (STRING_SPEC, &string_spec()),
            (".gitignore", ".pixel/\n"),
        ],
    );
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "baseline"]);
    write(root, &[(MODEL, MODEL_V2)]);
    let db = root.join(".pixel/graph.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    build_graph(root, &db).unwrap();
    let store = GraphStore::open(&db).unwrap();
    let report = detect(&store, root, None, true).unwrap();
    let suggested: Vec<(String, Vec<String>, String)> = report
        .suggested_tests
        .iter()
        .map(|t| (t.file.clone(), t.matched_symbols.clone(), t.via.clone()))
        .collect();
    assert_eq!(
        suggested,
        vec![(
            SPEC.to_string(),
            vec!["lines".to_string(), "total".to_string()],
            "direct-caller".to_string(),
        )],
        "the string-described spec reaches no class and is not suggested"
    );
}
