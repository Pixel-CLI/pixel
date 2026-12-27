// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Explicit CI policy. Resolve the trusted base once, then apply its rules
//! to tracked files even when the working tree edits the rules themselves.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use pixel_git::{GitRunner, repo_path};
use pixel_graph::extract::{FileExtraction, extract_file, lang_of};
use pixel_graph::review::signal_id;
use pixel_graph::store::SymbolKind;
use pixel_index::index::{MAX_FILE_BYTES, read_regular_bounded};
use pixel_index::path_filter::PathFilter;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const CONFIG: &str = ".pixel-gates.json";
const MAX_RULES: usize = 32;
const MAX_CONFIG: usize = 64 * 1024;
const EXAMPLES: usize = 10;
type Error = Box<dyn std::error::Error + Send + Sync>;

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Scope {
    All,
    Changed,
    Introduced,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Check {
    ForbidCall(String),
    FunctionLines(u32),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    check: Check,
    scope: Scope,
    max: usize,
    #[serde(default)]
    globs: Vec<String>,
}

#[derive(Serialize)]
struct Hit<'a> {
    signal_id: String,
    file: &'a str,
    line: u32,
    symbol: &'a str,
    measured: u32,
}

impl Check {
    fn hits<'a>(&self, path: &'a str, file: &'a FileExtraction) -> Vec<Hit<'a>> {
        match self {
            Self::ForbidCall(name) => file
                .calls
                .iter()
                .filter(|c| c.callee_name == *name)
                .map(|site| {
                    let owner = site
                        .enclosing_index
                        .and_then(|i| file.symbols.get(i))
                        .map_or("", |s| s.qualified.as_str());
                    Hit {
                        signal_id: signal_id(&["forbid_call", path, owner, name]),
                        file: path,
                        line: site.site_line,
                        symbol: owner,
                        measured: 1,
                    }
                })
                .collect(),
            Self::FunctionLines(limit) => file
                .symbols
                .iter()
                .filter_map(|s| {
                    let lines = s.end_line.saturating_sub(s.start_line) + 1;
                    (matches!(s.kind, SymbolKind::Function | SymbolKind::Method) && lines > *limit)
                        .then(|| Hit {
                            signal_id: signal_id(&["function_lines", path, &s.qualified]),
                            file: path,
                            line: s.start_line,
                            symbol: &s.qualified,
                            measured: lines,
                        })
                })
                .collect(),
        }
    }
}

struct Gate {
    rule: Rule,
    filter: Option<PathFilter>,
    count: usize,
    examples: Vec<Value>,
}

impl Gate {
    fn new(rule: Rule) -> Result<Self, String> {
        if let Check::ForbidCall(name) = &rule.check
            && name.trim().is_empty()
        {
            return Err("forbid_call requires a name".into());
        }
        let filter = PathFilter::new(&rule.globs, &[])?;
        Ok(Self {
            rule,
            filter,
            count: 0,
            examples: Vec::new(),
        })
    }

    fn observe(&mut self, path: &str, current: &FileExtraction, base: Option<&FileExtraction>) {
        // Consume a multiset: one historical call cannot excuse a second
        // identical site in the same function.
        let mut debt = BTreeMap::<String, usize>::new();
        if self.rule.scope == Scope::Introduced
            && let Some(old) = base
        {
            for hit in self.rule.check.hits(path, old) {
                *debt.entry(hit.signal_id).or_default() += 1;
            }
        }
        for hit in self.rule.check.hits(path, current) {
            if let Some(left) = debt.get_mut(&hit.signal_id)
                && *left > 0
            {
                *left -= 1;
                continue;
            }
            self.count += 1;
            if self.examples.len() < EXAMPLES {
                self.examples.push(json!(hit));
            }
        }
    }
}

fn extract(path: &str, bytes: &[u8]) -> Result<FileExtraction, String> {
    extract_file(path, bytes)
        .ok_or_else(|| format!("policy cannot analyze {path:?}, check generated files and globs"))
}

fn scan(root: &Path, git: &GitRunner, oid: &str, gates: &mut [Gate]) -> Result<(), Error> {
    let changes = git
        .with_max_output_bytes(Some(pixel_git::ENUMERATION_MAX_OUTPUT_BYTES))
        .run(&[
            "diff",
            "--name-only",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "-z",
            oid,
            "--",
        ])?;
    let changed: BTreeSet<_> = std::str::from_utf8(&changes)?
        .split_terminator('\0')
        .collect();
    let old_paths: BTreeSet<_> = git.ls_tree_blobs(oid)?.into_iter().collect();
    let missing = git.run(&["ls-files", "--deleted", "-z"])?;
    let deleted: BTreeSet<_> = std::str::from_utf8(&missing)?
        .split_terminator('\0')
        .collect();
    let paths: BTreeSet<_> = git.ls_files_or_err()?.into_iter().collect();
    for path in paths {
        if path.contains('\u{fffd}') {
            return Err("policy needs UTF-8 paths".into());
        }
        if lang_of(&path).is_none() {
            continue;
        }
        let active: Vec<_> = gates
            .iter_mut()
            .filter(|g| {
                (g.rule.scope == Scope::All || changed.contains(path.as_str()))
                    && g.filter.as_ref().is_none_or(|f| f.keeps(&path))
            })
            .collect();
        if active.is_empty() {
            continue;
        }
        if deleted.contains(path.as_str()) {
            continue;
        }
        let abs = repo_path::confine(root, &path)?;
        pixel_git::nofollow::refuse_linked_ancestors(&abs)?;
        let current = extract(&path, &read_regular_bounded(&abs, MAX_FILE_BYTES)?)?;
        let old = if active.iter().any(|g| g.rule.scope == Scope::Introduced)
            && old_paths.contains(&path)
        {
            let bytes = git
                .show_blob(oid, &path)
                .ok_or("cannot read policy baseline blob")?;
            Some(extract(&path, &bytes)?)
        } else {
            None
        };
        for gate in active {
            gate.observe(&path, &current, old.as_ref());
        }
    }
    Ok(())
}

pub(super) fn evaluate(root: &Path, base: &str) -> Result<(String, Value, bool), Error> {
    pixel_git::validate_ref(base)?;
    let git = GitRunner::new(root);
    let rev = git.run(&[
        "rev-parse",
        "--verify",
        pixel_git::end_of_options(),
        &format!("{base}^{{commit}}"),
    ])?;
    let oid = std::str::from_utf8(&rev)?.trim().to_owned();
    let config = git
        .show_blob(&oid, CONFIG)
        .ok_or("missing or unreadable .pixel-gates.json in policy base")?;
    if config.len() > MAX_CONFIG {
        return Err("policy exceeds 64 KiB".into());
    }
    let rules: Vec<Rule> = serde_json::from_slice(&config)?;
    if rules.is_empty() || rules.len() > MAX_RULES {
        return Err(format!("policy needs 1 to {MAX_RULES} rules").into());
    }
    let mut gates = rules
        .into_iter()
        .map(Gate::new)
        .collect::<Result<Vec<_>, _>>()?;
    scan(root, &git, &oid, &mut gates)?;
    let blocked = gates.iter().any(|g| g.count > g.rule.max);
    let results: Vec<_> = gates
        .iter()
        .map(|g| {
            json!({
                "rule":g.rule,"count":g.count,"examples":g.examples,"blocked":g.count>g.rule.max
            })
        })
        .collect();
    Ok((oid, json!(results), blocked))
}
