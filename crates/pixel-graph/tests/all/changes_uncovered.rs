// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Integration tests for `changes::detect`'s coverage report:
//! `uncovered_changes` (changed ranges no symbol maps) and `unanchored`
//! (symbols the change touched in the base that the graph no longer holds).
//!
//! These run against a real repository and a real graph build, not a
//! hand-inserted store: the whole question is whether the extractor's line
//! ranges cover the diff's line ranges, and a fixture that chooses both
//! would answer it by construction.

use std::path::Path;

use pixel_graph::build::build_graph;
use pixel_graph::changes::{ChangesReport, UncoveredMotif, detect};
use pixel_graph::store::GraphStore;

fn tmpdir(name: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("pixel-uncovered-{name}-"))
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

/// A repository with one committed TypeScript file, built line by line so
/// every assertion below can name a line number:
///
/// ```text
/// 1  // header comment
/// 2  // second header line
/// 3  export function keep(n: number): number {
/// 4    return n + 1
/// 5  }
/// 6  export function gone(n: number): number {
/// 7    return n + 2
/// 8  }
/// ```
fn source_v1() -> String {
    [
        "// header comment",
        "// second header line",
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

fn repo(name: &str) -> tempfile::TempDir {
    let root_dir = tmpdir(name);
    let root = root_dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/work.ts"), source_v1()).unwrap();
    std::fs::write(root.join(".gitignore"), "graph.db*\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "baseline"]);
    root_dir
}

/// Build the graph over the tree as it stands now and report against it.
/// The db lives outside the repository so it never enters the diff.
fn report(root: &Path, base: Option<&str>) -> ChangesReport {
    let db_dir = tmpdir("db");
    let db = db_dir.path().join("graph.db");
    build_graph(root, &db).unwrap();
    let store = GraphStore::open(&db).unwrap();
    detect(&store, root, base, false).unwrap()
}

fn motifs(report: &ChangesReport) -> Vec<(String, UncoveredMotif)> {
    report
        .uncovered_changes
        .iter()
        .map(|u| (u.path.clone(), u.motif))
        .collect()
}

#[test]
fn an_edit_inside_a_function_leaves_nothing_uncovered() {
    let root_dir = repo("covered");
    let root = root_dir.path();
    // Line 4 is inside `keep`, on both sides of the diff.
    let edited = source_v1().replace("  return n + 1", "  return n + 11");
    std::fs::write(root.join("src/work.ts"), edited).unwrap();

    let r = report(root, Some("HEAD"));
    assert!(
        r.uncovered_changes.is_empty(),
        "an edit inside a symbol is covered: {:?}",
        r.uncovered_changes
    );
    assert!(r.unanchored.is_empty(), "{:?}", r.unanchored);
    assert!(!r.uncovered_lower_bound);
    assert!(r.uncovered_note.is_empty(), "{}", r.uncovered_note);
    // The symbol itself is still reported as changed.
    let names: Vec<&str> = r.symbols.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["keep"]);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_edit_between_symbols_is_uncovered_at_its_own_lines() {
    let root_dir = repo("outside");
    let root = root_dir.path();
    // Line 2 is a header comment: inside the file, outside every symbol.
    let edited = source_v1().replace("// second header line", "// second header line, edited");
    std::fs::write(root.join("src/work.ts"), edited).unwrap();

    let r = report(root, Some("HEAD"));
    // One entry per side: the line exists in both, and each side is judged
    // against its own coordinates.
    assert_eq!(
        motifs(&r),
        vec![
            ("src/work.ts".to_string(), UncoveredMotif::OutsideSymbol),
            ("src/work.ts".to_string(), UncoveredMotif::OutsideSymbol),
        ],
        "{:?}",
        r.uncovered_changes
    );
    assert_eq!(
        r.risk, "UNKNOWN",
        "a comment-only diff is not a graph risk assessment"
    );
    assert_eq!(r.uncovered_changes[0].new_lines, Some([2, 2]));
    assert_eq!(r.uncovered_changes[0].old_lines, None);
    assert_eq!(r.uncovered_changes[1].old_lines, Some([2, 2]));
    assert_eq!(r.uncovered_changes[1].new_lines, None);
    // Nothing was deleted, so nothing lost its anchor.
    assert!(r.unanchored.is_empty(), "{:?}", r.unanchored);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn deleting_a_function_leaves_it_unanchored_under_its_old_uid() {
    let root_dir = repo("deleted-symbol");
    let root = root_dir.path();
    // Drop `gone` entirely: lines 6-8 disappear.
    let edited = source_v1().replace(
        "export function gone(n: number): number {\n  return n + 2\n}\n",
        "",
    );
    std::fs::write(root.join("src/work.ts"), edited).unwrap();

    let r = report(root, Some("HEAD"));
    let uids: Vec<&str> = r.unanchored.iter().map(|u| u.uid.as_str()).collect();
    assert_eq!(
        uids,
        vec!["src/work.ts#gone#function"],
        "the deleted symbol is named by the uid a reader can look up"
    );
    assert_eq!(r.unanchored[0].name, "gone");
    assert_eq!(r.unanchored[0].path, "src/work.ts");
    assert_eq!(r.unanchored[0].old_lines, [6, 8]);
    // `keep` survives the edit, so it is not reported as lost.
    assert_eq!(r.unanchored.len(), 1);
    // A deletion writes no line: it must not be reported as an uncovered
    // addition at the line the hunk anchors on.
    assert!(
        r.uncovered_changes.iter().all(|u| u.new_lines.is_none()),
        "{:?}",
        r.uncovered_changes
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Deleting the second of two same-named spec helpers (#1217) reports it
/// under the uid the build gave it (`~2`): looked up as the bare
/// `…#helper#function`, it would find the surviving first helper and the
/// deletion would go unreported.
#[test]
fn deleting_the_second_same_named_definition_leaves_it_unanchored() {
    let source = [
        "suite \"a\" do",
        "  section \"one\" do",
        "    def helper",
        "      1",
        "    end",
        "  end",
        "  section \"two\" do",
        "    def helper",
        "      2",
        "    end",
        "  end",
        "end",
        "",
    ]
    .join("\n");
    let root_dir = tmpdir("same-named");
    let root = root_dir.path();
    std::fs::create_dir_all(root.join("spec")).unwrap();
    std::fs::write(root.join("spec/a_spec.rb"), &source).unwrap();
    std::fs::write(root.join(".gitignore"), "graph.db*\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "baseline"]);
    let edited = source.replace("    def helper\n      2\n    end\n", "");
    std::fs::write(root.join("spec/a_spec.rb"), edited).unwrap();

    let r = report(root, Some("HEAD"));
    let lost: Vec<(&str, [u32; 2])> = r
        .unanchored
        .iter()
        .map(|u| (u.uid.as_str(), u.old_lines))
        .collect();
    assert_eq!(lost, vec![("spec/a_spec.rb#helper#function~2", [8, 10])]);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn deleting_a_file_unanchors_its_symbols_even_when_the_graph_still_holds_them() {
    let root_dir = repo("deleted-file");
    let root = root_dir.path();
    // The graph is built while the file is still there, then the file goes:
    // a stale graph still answers for it, which is exactly the case a
    // reachability answer must not be allowed to trust.
    let db_dir = tmpdir("db");
    let db = db_dir.path().join("graph.db");
    build_graph(root, &db).unwrap();
    let store = GraphStore::open(&db).unwrap();
    assert!(
        store
            .symbol_by_uid("src/work.ts#gone#function")
            .unwrap()
            .is_some(),
        "the graph must still hold the file for this test to mean anything"
    );
    std::fs::remove_file(root.join("src/work.ts")).unwrap();

    let r = detect(&store, root, Some("HEAD"), false).unwrap();
    let mut names: Vec<&str> = r.unanchored.iter().map(|u| u.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, vec!["gone", "keep"]);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_change_in_a_file_no_grammar_reads_is_unsupported_language() {
    let root_dir = repo("unsupported");
    let root = root_dir.path();
    std::fs::write(root.join("config.toml"), "[a]\nb = 1\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "config"]);
    std::fs::write(root.join("config.toml"), "[a]\nb = 2\n").unwrap();

    let r = report(root, Some("HEAD"));
    assert_eq!(
        motifs(&r),
        vec![
            (
                "config.toml".to_string(),
                UncoveredMotif::UnsupportedLanguage
            ),
            (
                "config.toml".to_string(),
                UncoveredMotif::UnsupportedLanguage
            ),
        ],
        "{:?}",
        r.uncovered_changes
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Two hunks far apart in a file no grammar reads are two ranges, on each
/// side. One `[first, last]` span over both would name every line between
/// them, which the diff never touched: a reader would take a two-line edit
/// for a rewrite of the whole stretch (#1534).
#[test]
fn distant_hunks_in_an_unsupported_file_are_reported_one_range_each() {
    let root_dir = repo("distant-hunks");
    let root = root_dir.path();
    // Even a user who groups distant edits for review should see only changed lines.
    git(root, &["config", "diff.interHunkContext", "50"]);
    let lines = |edited: &[usize]| {
        (1..=60)
            .map(|n| {
                let mark = if edited.contains(&n) { " edited" } else { "" };
                format!("key{n} = {n}{mark}\n")
            })
            .collect::<String>()
    };
    std::fs::write(root.join("config.toml"), lines(&[])).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "config"]);
    std::fs::write(root.join("config.toml"), lines(&[5, 50])).unwrap();

    let r = report(root, Some("HEAD"));
    let ranges: Vec<_> = r
        .uncovered_changes
        .iter()
        .map(|u| (u.path.as_str(), u.motif, u.new_lines, u.old_lines))
        .collect();
    let unsupported = UncoveredMotif::UnsupportedLanguage;
    assert_eq!(
        ranges,
        vec![
            ("config.toml", unsupported, Some([5, 5]), None),
            ("config.toml", unsupported, Some([50, 50]), None),
            ("config.toml", unsupported, None, Some([5, 5])),
            ("config.toml", unsupported, None, Some([50, 50])),
        ]
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn uncovered_cap_keeps_later_files_after_three_hundred_hunks() {
    let dir = repo("range-cap");
    let root = dir.path();
    let mut before = String::new();
    let mut after = String::new();
    for i in 0..300 {
        let line = format!("key{i} = {i}\n");
        before.push_str(&line);
        after.push_str(&line);
        after.push_str("# added\n");
    }
    std::fs::write(root.join("a.toml"), before).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "config"]);
    std::fs::write(root.join("a.toml"), after).unwrap();
    for path in ["b.toml", "c.toml", "d.toml"] {
        std::fs::write(root.join(path), "# added\n").unwrap();
    }
    git(root, &["add", "."]);

    let r = report(root, Some("HEAD"));
    assert!(r.uncovered_lower_bound);
    assert_eq!(
        r.uncovered_note,
        "lower bound: 303 uncovered ranges found, truncated to 200"
    );
    let ranges: Vec<_> = r
        .uncovered_changes
        .iter()
        .map(|u| (u.path.as_str(), u.new_lines))
        .collect();
    let mut expected: Vec<_> = (1..=197)
        .map(|i| ("a.toml", Some([i * 2, i * 2])))
        .collect();
    expected.extend(["b.toml", "c.toml", "d.toml"].map(|p| (p, Some([1, 1]))));
    assert_eq!(ranges, expected);
}

#[test]
fn a_binary_change_is_a_non_text_change() {
    let root_dir = repo("binary");
    let root = root_dir.path();
    std::fs::write(root.join("data.bin"), [0u8, 1, 2, 3, 0, 4]).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "blob"]);
    std::fs::write(root.join("data.bin"), [0u8, 9, 9, 9, 0, 4]).unwrap();

    let r = report(root, Some("HEAD"));
    assert_eq!(
        motifs(&r),
        vec![("data.bin".to_string(), UncoveredMotif::NonTextChange)],
        "{:?}",
        r.uncovered_changes
    );
    // git prints no hunk for it, so there is no line to report either way.
    assert_eq!(r.uncovered_changes[0].old_lines, None);
    assert_eq!(r.uncovered_changes[0].new_lines, None);
    // And it counts as a changed file: a change with no hunk is still a
    // change, and a report that dropped it would claim to cover the diff.
    assert_eq!(r.changed_files, 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_mode_only_change_is_a_non_text_change() {
    let root_dir = repo("mode");
    let root = root_dir.path();
    let script = root.join("src/work.ts");
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let r = report(root, Some("HEAD"));
    assert_eq!(
        motifs(&r),
        vec![("src/work.ts".to_string(), UncoveredMotif::NonTextChange)],
        "a mode change carries no hunk and must not pass for covered: {:?}",
        r.uncovered_changes
    );
    assert_eq!(r.changed_files, 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_file_the_graph_does_not_hold_yet_is_not_indexed() {
    let root_dir = repo("not-indexed");
    let root = root_dir.path();
    let db_dir = tmpdir("db");
    let db = db_dir.path().join("graph.db");
    build_graph(root, &db).unwrap();
    let store = GraphStore::open(&db).unwrap();
    // Added after the build: indexable, simply not in the graph.
    std::fs::write(
        root.join("src/fresh.ts"),
        "export function fresh(): number {\n  return 3\n}\n",
    )
    .unwrap();
    git(root, &["add", "src/fresh.ts"]);

    let r = detect(&store, root, Some("HEAD"), false).unwrap();
    assert_eq!(
        motifs(&r),
        vec![("src/fresh.ts".to_string(), UncoveredMotif::NotIndexed)],
        "{:?}",
        r.uncovered_changes
    );
    assert_eq!(r.uncovered_changes[0].new_lines, Some([1, 3]));
    let _ = std::fs::remove_dir_all(root);
}

/// Reading the base side costs a `git show` and a parse per file, so it is
/// capped. Past the cap the removed ranges are reported as unexamined
/// rather than assumed anchored, and the report says so: abstaining is the
/// conservative direction, silently covering less is not.
#[test]
fn past_the_base_read_cap_the_old_side_is_reported_unexamined() {
    let root_dir = tmpdir("base-cap");
    let root = root_dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    // One more file than `BASE_EXTRACTION_CAP` (200), each with a line the
    // edit below removes, so every one of them asks for a base read.
    let files: Vec<String> = (0..=200).map(|i| format!("src/f{i:03}.ts")).collect();
    for (i, f) in files.iter().enumerate() {
        std::fs::write(
            root.join(f),
            format!("export function f{i:03}(): number {{\n  return 1\n}}\n"),
        )
        .unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "baseline"]);
    for (i, f) in files.iter().enumerate() {
        std::fs::write(
            root.join(f),
            format!("export function f{i:03}(): number {{\n  return 2\n}}\n"),
        )
        .unwrap();
    }

    let r = report(root, Some("HEAD"));
    assert_eq!(r.changed_files, 201);
    // The symbol judgement shares the cap: the 201st file is judged by its
    // status alone, and says so.
    let basis = |name: &str| {
        r.symbols
            .iter()
            .find(|s| s.name == name)
            .map(|s| (s.change.clone(), s.change_basis.clone()))
    };
    assert_eq!(basis("f199"), Some(("modified".into(), "symbol".into())));
    assert_eq!(basis("f200"), Some(("modified".into(), "file".into())));
    assert!(
        r.uncovered_lower_bound,
        "a capped scan is a lower bound: {:?}",
        r.uncovered_changes
    );
    assert!(
        r.uncovered_note
            .contains("the base side of 1 file(s) was not examined"),
        "the note must count the files it skipped: {}",
        r.uncovered_note
    );
    assert!(
        !r.uncovered_note.contains("uncovered ranges found"),
        "nothing was truncated here: {}",
        r.uncovered_note
    );
    // Every edit sits inside its function, so the one and only entry is the
    // file whose base side the cap stopped us from reading.
    assert_eq!(
        motifs(&r),
        vec![("src/f200.ts".to_string(), UncoveredMotif::NotIndexed)],
        "{:?}",
        r.uncovered_changes
    );
    assert_eq!(r.uncovered_changes[0].old_lines, Some([2, 2]));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn with_no_base_ref_the_old_side_is_read_from_the_index() {
    let root_dir = repo("index-base");
    let root = root_dir.path();
    // Stage a version holding a symbol HEAD never had, then remove it from
    // the working tree. A plain `git diff` compares the working tree to the
    // index, so the removal's base side only exists in the index: reading
    // HEAD instead would find no `staged_only` and report nothing lost.
    let staged = format!(
        "{}{}",
        source_v1(),
        [
            "export function staged_only(): number {",
            "  return 7",
            "}",
            ""
        ]
        .join("\n")
    );
    std::fs::write(root.join("src/work.ts"), &staged).unwrap();
    git(root, &["add", "src/work.ts"]);
    std::fs::write(root.join("src/work.ts"), source_v1()).unwrap();

    let r = report(root, None);
    let names: Vec<&str> = r.unanchored.iter().map(|u| u.name.as_str()).collect();
    assert_eq!(names, vec!["staged_only"]);
    assert_eq!(r.unanchored[0].uid, "src/work.ts#staged_only#function");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn risk_should_be_unknown_only_when_a_nonempty_diff_has_no_changed_symbols() {
    let root_dir = repo("unassessed-risk");
    let root = root_dir.path();
    assert_eq!(
        report(root, Some("HEAD")).risk,
        "LOW",
        "a clean tree is still clean"
    );
    let paths = [
        ".github/workflows/merge.yml",
        "scripts/check.sh",
        "notes.md",
        "fixture.json",
    ];
    for path in paths {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "unindexed change\n").unwrap();
    }
    git(root, &["add", "."]);
    let r = report(root, Some("HEAD"));
    assert_eq!(r.changed_files, 4);
    assert!(r.symbols.is_empty());
    assert_eq!(r.risk, "UNKNOWN");
    assert_eq!(
        r.envelope_note,
        "no changed symbols mapped; inspect uncovered_changes and unanchored before assessing risk"
    );
    let uncovered: std::collections::BTreeSet<_> = r
        .uncovered_changes
        .iter()
        .map(|change| change.path.as_str())
        .collect();
    assert_eq!(uncovered, paths.into_iter().collect());
    std::fs::write(
        root.join("src/work.ts"),
        source_v1().replace("return n + 1", "return n + 11"),
    )
    .unwrap();
    let mixed = report(root, Some("HEAD"));
    assert_eq!(
        mixed
            .symbols
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>(),
        vec!["keep"]
    );
    assert_eq!(
        mixed.risk, "LOW",
        "a mapped change retains its computed graph risk"
    );
    assert_eq!(
        mixed
            .uncovered_changes
            .iter()
            .map(|change| change.path.as_str())
            .collect::<std::collections::BTreeSet<_>>(),
        paths.into_iter().collect()
    );
}
