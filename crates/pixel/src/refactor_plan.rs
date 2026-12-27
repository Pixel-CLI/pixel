// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Read-only refactoring priorities from LCOV measurements and local source.
//! A report path is a join key only. Git determines which files we open.

use std::collections::BTreeMap;
use std::path::Path;

use pixel_git::{GitRunner, repo_path};
use pixel_graph::extract::{extract_file, lang_of, parse_file};
use pixel_graph::store::SymbolKind;
use pixel_index::index::{MAX_FILE_BYTES, read_regular_bounded};
use serde::Serialize;
use serde_json::json;

const MAX_REPORT_BYTES: u64 = 16 * 1024 * 1024;
const HISTORY: usize = 100;
const MAX_ROWS: usize = 200;
type Lines = BTreeMap<u32, bool>;
type Coverage = BTreeMap<String, Lines>;
type Error = Box<dyn std::error::Error + Send + Sync>;

fn lcov(root: &Path, text: &str) -> Result<Coverage, Error> {
    let mut files = Coverage::new();
    let mut current: Option<&mut Lines> = None;
    for line in text.lines() {
        if let Some(raw) = line.strip_prefix("SF:") {
            if current.is_some() {
                return Err("missing end_of_record".into());
            }
            let source = Path::new(raw);
            let name = source
                .strip_prefix(root)
                .unwrap_or(source)
                .to_str()
                .ok_or("invalid path")?;
            let name = name.strip_prefix("./").unwrap_or(name);
            if !repo_path::is_normal_relative(name) {
                return Err("LCOV sources must be inside the repository".into());
            }
            current = Some(files.entry(name.to_owned()).or_default());
        } else if let Some(raw) = line.strip_prefix("DA:") {
            let lines = current.as_deref_mut().ok_or("DA without SF")?;
            let mut fields = raw.split(',');
            let number = fields.next().ok_or("missing line")?.parse::<u32>()?;
            let hits = fields
                .next()
                .ok_or("missing execution count")?
                .parse::<u64>()?;
            // LCOV allows one optional checksum.
            if number == 0 || fields.nth(1).is_some() {
                return Err("invalid DA record".into());
            }
            *lines.entry(number).or_default() |= hits > 0;
        } else if line == "end_of_record" {
            current.take().ok_or("end_of_record without SF")?;
        } else if !line.is_empty() && !line.contains(':') {
            return Err("invalid LCOV record".into());
        }
    }
    if current.is_some() || files.values().all(Lines::is_empty) {
        return Err("incomplete LCOV or no DA records".into());
    }
    Ok(files)
}

/// Branch points in source order. The tree cursor keeps the walk iterative
/// even for deeply nested expressions.
fn decisions(tree: &tree_sitter::Tree) -> Vec<u32> {
    let mut lines = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let n = cursor.node();
        if n.is_named()
            && matches!(
                n.kind(),
                "if_expression"
                    | "if_statement"
                    | "if"
                    | "if_modifier"
                    | "unless"
                    | "unless_modifier"
                    | "elsif"
                    | "elif_clause"
                    | "for_expression"
                    | "for_statement"
                    | "for_in_statement"
                    | "for"
                    | "while_expression"
                    | "while_statement"
                    | "while"
                    | "match_arm"
                    | "case_clause"
                    | "switch_case"
                    | "when"
                    | "catch_clause"
                    | "except_clause"
                    | "rescue"
                    | "ternary_expression"
                    | "conditional_expression"
            )
        {
            lines.push(n.start_position().row as u32 + 1);
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return lines;
            }
        }
    }
}

#[derive(Serialize)]
struct Candidate {
    file: String,
    symbol: String,
    line: u32,
    end_line: u32,
    complexity: usize,
    commits: usize,
    measured: usize,
    covered: Option<usize>,
    score: Option<f64>,
}

fn candidates(
    root: &Path,
    path: &str,
    lines: Option<&Lines>,
    commits: usize,
) -> Option<Vec<Candidate>> {
    let abs = repo_path::confine(root, path).ok()?;
    let bytes = read_regular_bounded(&abs, MAX_FILE_BYTES).ok()?;
    let symbols = extract_file(path, &bytes)?.symbols;
    let tree = parse_file(path, &bytes)?;
    let branches = decisions(&tree);
    let mut out = Vec::new();
    for symbol in symbols {
        if !matches!(symbol.kind, SymbolKind::Function | SymbolKind::Method) {
            continue;
        }
        let (line, end_line) = (symbol.start_line, symbol.end_line);
        let complexity = 1 + branches.partition_point(|&n| n <= end_line)
            - branches.partition_point(|&n| n < line);
        let (mut measured, mut hits) = (0, 0);
        if let Some(lines) = lines {
            for (_, hit) in lines.range(line..=end_line) {
                measured += 1;
                hits += usize::from(*hit);
            }
        }
        let covered = (measured > 0).then_some(hits);
        let score = covered.map(|n| {
            complexity as f64 * (1 + commits) as f64 * (measured - n) as f64 / measured as f64
        });
        out.push(Candidate {
            file: path.into(),
            symbol: symbol.qualified,
            line,
            end_line,
            complexity,
            commits,
            measured,
            covered,
            score,
        });
    }
    Some(out)
}

pub(super) fn run(
    root: &Path,
    report: &Path,
    limit: Option<usize>,
    json: bool,
) -> Result<(), Error> {
    let bytes = read_regular_bounded(report, MAX_REPORT_BYTES)?;
    let mut coverage = lcov(root, std::str::from_utf8(&bytes)?)?;
    let git = GitRunner::new(root);
    let log = git
        .with_max_output_bytes(Some(pixel_git::ENUMERATION_MAX_OUTPUT_BYTES))
        .run(&[
            "log",
            "--format=",
            "--no-ext-diff",
            "--no-renames",
            "--no-merges",
            "--name-only",
            "-z",
            &format!("-{HISTORY}"),
        ])?;
    let mut churn = BTreeMap::new();
    for path in std::str::from_utf8(&log)?.split_terminator('\0') {
        *churn.entry(path).or_default() += 1usize;
    }
    let mut rows = Vec::new();
    let mut skipped = 0usize;
    for path in git.ls_files_or_err()? {
        if lang_of(&path).is_none() || pixel_proto::query::is_test_path(&path) {
            continue;
        }
        let commits = churn.get(path.as_str()).copied().unwrap_or_default();
        if let Some(found) = candidates(root, &path, coverage.get(&path), commits) {
            coverage.remove(&path);
            rows.extend(found);
        } else {
            skipped += 1;
        }
    }
    rows.sort_by(|a, b| {
        b.score
            .unwrap_or(-1.0)
            .total_cmp(&a.score.unwrap_or(-1.0))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.symbol.cmp(&b.symbol))
    });
    let total = rows.len();
    let unknown = rows.iter().filter(|r| r.covered.is_none()).count();
    let unmatched = coverage.len();
    rows.truncate(limit.unwrap_or(20).min(MAX_ROWS));
    if json {
        crate::print_data(
            &json!({"refactors":rows,"total":total,"unknown":unknown,"unmatched_sources":unmatched,"skipped_files":skipped,"history_limit":HISTORY}),
            true,
        )?;
    } else {
        let mut text = format!(
            "{total} functions, {unknown} without measurements, {unmatched} unmatched sources, {skipped} skipped files\n"
        );
        for r in rows {
            let ratio = r
                .covered
                .map_or_else(|| "unknown".into(), |n| format!("{n}/{}", r.measured));
            let score = r.score.map_or_else(|| "-".into(), |v| format!("{v:.2}"));
            text.push_str(&format!(
                "{score}  {}:{} {}  lines covered {ratio}  complexity {}  commits {}\n",
                r.file, r.line, r.symbol, r.complexity, r.commits
            ));
        }
        crate::write_stdout(&text)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_records_and_paths_outside_the_root_cannot_be_joined() {
        let root = Path::new("/work");
        for bad in [
            "",
            "DA:2,0\n",
            "SF:a.py\nDA:1,1",
            "SF:../a.py\nDA:1,1\nend_of_record",
            "SF:/outside/a.py\nDA:1,1\nend_of_record",
            "SF:a.py\nDA:0,1\nend_of_record",
            "SF:a.py\nDA:1,1\nSF:b.py\nend_of_record",
        ] {
            assert!(lcov(root, bad).is_err(), "{bad}");
        }
        let ok = lcov(
            root,
            "TN:unit\nSF:/work/a.py\nDA:1,1,checksum\nend_of_record\n",
        )
        .unwrap();
        assert_eq!(ok["a.py"].get(&1), Some(&true));
    }
}
