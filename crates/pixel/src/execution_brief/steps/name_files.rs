// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! `name-files`: two locators the brief lacks, and one more for a question
//! about a module.
//!
//! (a) Adjacent prompt words joined into a code name ("smart case" ->
//! `SmartCase`, `smart_case`, `smart-case`), located with one search over
//! every compound, the definition shown. (b) A source file whose stem is a
//! word of the prompt ("config" -> `flags/config.rs`), shown whole when short.
//! (c) For a "which part / module / file / depends" question, the tracked
//! source files whose name shares two words with the prompt and the places
//! that import them. Blocks of the brief that share no content word with the
//! prompt and lie away from what was located are dropped.
//!
//! Ported from `probes/name-files/probe`. The script ran `rg`; the step walks
//! the tree with the `ignore` crate `rg` is built on (hidden files, ignore
//! files and the `*.rs *.ts *.tsx *.js *.py *.go *.rb` globs, in `--sort
//! path` order), so it searches the same files, untracked ones included. Two
//! shortcuts: a file is searched up to its first NUL byte, as `rg` does, and
//! the byte and row caps of the script's bounded reads of `rg` and `git
//! ls-files --stage` are counted on the rows they would have carried, not on
//! the 64 KiB reads. The index mode of a path is not read (a regular file
//! under `lstat` is what the script finally required).

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use ignore::WalkBuilder;
use ignore::gitignore::GitignoreBuilder;
use ignore::overrides::OverrideBuilder;
use pixel_plugin::ProbeMode;
use pixel_proto::query::is_test_path;
use regex::Regex;

use super::super::answer::in_test_module;
use super::text::{escape, head, splitlines, stem_ing_es_s, subwords, universal_newlines};
use super::{Ctx, Step};

pub(super) const STEP: Step = Step {
    name: "name-files",
    when_kinds: &[
        "config",
        "lookup",
        "tests",
        "impact",
        "diagnosis",
        "error-origin",
        "feature",
        "bugfix",
        "rationale",
        "other",
    ],
    skip_kinds: &["overview", "review", "flow", "history"],
    when_prompt: Some(r"(?i)\b(parts?|functions?|modules?|files?|depend(?:s|ed|ing)?)\b"),
    when_gate_closed: true,
    budget_ms: 1500,
    mode: ProbeMode::Lead,
    run,
};

const STOP: &[&str] = &[
    "what", "where", "which", "that", "this", "with", "from", "does", "the", "and", "how", "is",
    "a", "of", "it", "defined", "define", "number", "returns", "return", "set", "get", "use",
    "used", "make", "could", "there",
];
const GENERIC: &[&str] = &[
    "for", "to", "in", "on", "my", "its", "keep", "file", "line", "code", "thing", "error",
    "change", "nothing", "make", "read", "ignored", "get", "files", "lines", "work", "works",
    "happens", "nothing", "time",
];
/// The globs of `-g`, and the extensions they stand for.
const SRC: [&str; 7] = ["*.rs", "*.ts", "*.tsx", "*.js", "*.py", "*.go", "*.rb"];
const SRC_EXTENSIONS: [&str; 7] = ["rs", "ts", "tsx", "js", "py", "go", "rb"];
const FILE_LINES: usize = 180;
const DEFINITION_LINES: usize = 60;
const MAX_FILE_LINES: usize = 220;
const MODULE_FILE_LINES: usize = 24;
const MAX_MODULES: usize = 2;
const MAX_MODULE_REFS: usize = 8;
const MODULE_SCAN_ROWS: usize = 400;
const MODULE_SCAN_BYTES: usize = 250_000;
const MODULE_OUT_CHARS: usize = 3_000;
const TRACKED_MAX_BYTES: usize = 2_000_000;
const TRACKED_MAX_FILES: usize = 20_000;
const MODULE_FILE_MAX_BYTES: u64 = 250_000;
/// Bytes of `git ls-files --stage -z` besides the path: mode, object name,
/// stage, tab and the NUL.
const STAGE_ROW_BYTES: usize = 51;
/// A line `rg -M 1200` prints, and a row the script keeps (`<= 1_300`).
const MAX_COLUMNS: usize = 1_200;
const MAX_ROW_BYTES: usize = 1_300;
/// Bytes of a source file that are searched or quoted.
const READ_LIMIT: u64 = 100_000_000;

static MODULE_INTENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:parts?|functions?|modules?|files?|depend(?:s|ed|ing)?)\b")
        .expect("the module-intent pattern is a literal")
});
static MODULE_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:mod|use|import|from|require|include)\b|::")
        .expect("the module-reference pattern is a literal")
});
/// A name the prompt spells as code: words joined by underscores.
static SPELLED_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z][A-Za-z0-9]*(?:_[A-Za-z0-9]+)+")
        .expect("the spelled-name pattern is a literal")
});
static BRIEF_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^### (\S+)").expect("the brief-header pattern is a literal")
});

/// Adjacent prompt words joined into the names of a code definition.
struct Pair {
    camel: String,
    snake: String,
    kebab: String,
}

/// Tracked-file count above which `name-files` filters `git ls-files` instead
/// of running a single-threaded filesystem `WalkBuilder` over the whole tree.
const LARGE_TREE_FILES: usize = 10_000;
/// Maximum daemon search hits fetched for compound definitions.
const DAEMON_DEF_HITS: usize = 200;

fn run(ctx: &Ctx) -> String {
    run_with_threshold(ctx, LARGE_TREE_FILES)
}

fn run_with_threshold(ctx: &Ctx, large_tree_files: usize) -> String {
    let prompt = ctx.prompt;
    let pairs = compounds(prompt);
    // Without git the script still searched the tree; it only lacked the index.
    let files = ctx.files().unwrap_or(&[]);
    let rows = stage_rows(files);
    let safe = Safe::new(ctx.root());
    let candidates = module_paths(&safe, &rows, prompt);
    let mut misses: HashSet<&str> = HashSet::new();
    let (listing, defs) = if pairs.is_empty() {
        let Some(listing) = near_source_files(ctx, files, prompt, large_tree_files) else {
            return String::new();
        };
        (listing, BTreeMap::new())
    } else if let Some(defs) = definitions_via_daemon(ctx, &pairs) {
        let Some(listing) = near_source_files(ctx, files, prompt, large_tree_files) else {
            return String::new();
        };
        (listing, defs)
    } else {
        if ctx.timed_out() {
            return String::new();
        }
        let Some(listing) = source_files(ctx) else {
            return String::new();
        };
        let defs = definitions(ctx, &listing, &pairs, &candidates, &mut misses);
        let misses_owned: HashSet<String> = misses.into_iter().map(str::to_owned).collect();
        let mut found = definition_blocks(ctx, &pairs, &defs);
        let miss_refs: HashSet<&str> = misses_owned.iter().map(String::as_str).collect();
        found.extend(module_evidence(ctx, &safe, &rows, &candidates, &miss_refs));
        return finish_run(ctx, prompt, &listing, found);
    };
    let mut found = definition_blocks(ctx, &pairs, &defs);
    found.extend(module_evidence(ctx, &safe, &rows, &candidates, &misses));
    finish_run(ctx, prompt, &listing, found)
}

/// The first two definitions of each pair, quoted. One inside an inline
/// `#[cfg(test)] mod` is a test's helper, not what the prompt names.
fn definition_blocks(
    ctx: &Ctx,
    pairs: &[Pair],
    defs: &BTreeMap<usize, Vec<(String, usize)>>,
) -> Vec<String> {
    let mut found = Vec::new();
    for (index, pair) in pairs.iter().enumerate() {
        let shipped = defs
            .get(&index)
            .into_iter()
            .flatten()
            .filter(|(path, line)| !in_inline_tests(ctx, path, *line))
            .take(2);
        for (path, line) in shipped {
            found.push(format!(
                "### {}:{line} — {} definition (named by the prompt: '{}')",
                path.trim_start_matches(['.', '/']),
                pair.camel,
                pair.kebab.replace('-', " ")
            ));
            found.extend(body(ctx, path, line.saturating_sub(3).max(1), DEFINITION_LINES));
        }
    }
    found
}

fn in_inline_tests(ctx: &Ctx, path: &str, line: usize) -> bool {
    path.ends_with(".rs")
        && ctx.read(path, READ_LIMIT).is_some_and(|text| {
            let lines: Vec<String> = text.lines().map(str::to_owned).collect();
            in_test_module(&lines, line as u64)
        })
}

/// The paths cited in `### <path>...` headers of `brief`.
fn near_paths(brief: &str) -> Vec<&str> {
    BRIEF_HEADER
        .captures_iter(brief)
        .map(|caps| {
            let head = caps.get(1).map_or("", |m| m.as_str());
            let head = head.split(':').next().unwrap_or("");
            head.split(' ').next().unwrap_or("")
        })
        .collect()
}

fn finish_run(ctx: &Ctx, prompt: &str, listing: &[String], mut found: Vec<String>) -> String {
    if ctx.timed_out() {
        return String::new();
    }

    // A whole word only: `model` inside `ask_model_to_relay` names no file.
    let stems = prompt_stems(prompt);
    let near = near_paths(ctx.brief);
    let mut candidates: Vec<(Reverse<usize>, String)> = Vec::new();
    let mut names: Vec<&str> = listing
        .iter()
        .map(|file| file.trim_start_matches(['.', '/']))
        .collect();
    names.sort_unstable();
    names.dedup();
    for name in names {
        let stem = file_stem(name);
        if !stems.contains(&stem.to_lowercase()) || name.to_lowercase().contains("test") {
            continue;
        }
        let shared = near
            .iter()
            .map(|other| common_dirs(name, other))
            .max()
            .unwrap_or(0);
        if shared > 0 {
            candidates.push((Reverse(shared), name.to_owned()));
        }
    }
    candidates.sort();
    // A lead goes before the answer. Preserve its choice of package when
    // the same filename occurs in several directories. Only promote an
    // existing candidate, never read an arbitrary path from the brief.
    let selected = candidates.first().map(|(_, best)| {
        near.first()
            .and_then(|first| candidates.iter().find(|(_, name)| {
                name == first && Path::new(name).file_name() == Path::new(best).file_name()
            }))
            .map_or(best, |(_, name)| name)
    });
    if let Some(name) = selected
        && let Some(text) = ctx.read(name, READ_LIMIT)
    {
        let count = line_count(&universal_newlines(&text));
        if count <= MAX_FILE_LINES {
            found.push(format!(
                "### {name}:1-{} — file named '{}' (a word of the prompt)",
                count.min(FILE_LINES),
                file_stem(name)
            ));
            found.extend(body(ctx, name, 1, FILE_LINES));
        }
    }
    if found.is_empty() {
        return String::new();
    }

    let want = words(prompt);
    let added: Vec<&str> = found
        .iter()
        .filter_map(|line| line.strip_prefix("### "))
        .map(|head| head.split(':').next().unwrap_or(""))
        .collect();
    let mut out = String::new();
    for block in ctx.brief.split("\n### ").skip(1) {
        let header = block.split('\n').next().unwrap_or("");
        let path = header
            .split(':')
            .next()
            .unwrap_or("")
            .split(' ')
            .next()
            .unwrap_or("");
        // Noise is a block that names none of the prompt's words and lies away
        // from what was just located.
        if words(header).is_disjoint(&want) && !added.iter().any(|other| common_dirs(path, other) > 0)
        {
            out.push_str(&format!("drop: ^{}$\n", escape(header)));
        }
    }
    out.push_str(&found.join("\n"));
    out.push('\n');
    out
}

/// The stemmed words of three letters or more that are not function words:
/// the runs of letters the script's `[A-Za-z][a-z]+|[A-Z]+(?![a-z])` finds.
fn words(text: &str) -> BTreeSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = BTreeSet::new();
    let mut at = 0;
    while at < chars.len() {
        let mut end = at;
        if chars[at].is_ascii_alphabetic() && chars.get(at + 1).is_some_and(char::is_ascii_lowercase)
        {
            end = at + 2;
            while chars.get(end).is_some_and(char::is_ascii_lowercase) {
                end += 1;
            }
        } else if chars[at].is_ascii_uppercase() {
            end = at + 1;
            while chars.get(end).is_some_and(char::is_ascii_uppercase) {
                end += 1;
            }
            // `[A-Z]+(?![a-z])`: the last capital starts the next word.
            if chars.get(end).is_some_and(char::is_ascii_lowercase) {
                end -= 1;
            }
        }
        if end == at {
            at += 1;
            continue;
        }
        let word: String = chars[at..end].iter().collect();
        let lower = word.to_lowercase();
        if end - at > 2 && !STOP.contains(&lower.as_str()) && !GENERIC.contains(&lower.as_str()) {
            out.insert(stem_ing_es_s(&word));
        }
        at = end;
    }
    out
}

/// The identifier or phrase as lowercase words, ordinary English plurals
/// normalised alike.
fn identifier_parts(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for mut word in subwords(text) {
        let length = word.len();
        if length > 4 && word.ends_with("ies") {
            word.truncate(length - 3);
            word.push('y');
        } else if length > 5 && ["ches", "shes", "sses", "xes", "zes"].iter().any(|s| word.ends_with(s)) {
            word.truncate(length - 2);
        } else if length > 3 && word.ends_with('s') && !word.ends_with("ss") {
            word.truncate(length - 1);
        }
        if word.len() > 2 {
            out.push(word);
        }
    }
    out
}

/// The whole-word lowercase tokens of four letters or more that name a file
/// stem: `(?<!\w)[a-z]{4,}(?!\w)` over the lowercased prompt.
fn prompt_stems(prompt: &str) -> BTreeSet<String> {
    let lower = prompt.to_lowercase();
    lower
        .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
        .filter(|run| run.len() >= 4 && run.chars().all(|ch| ch.is_ascii_lowercase()))
        .filter(|run| !STOP.contains(run) && !GENERIC.contains(run))
        .map(ToString::to_string)
        .collect()
}

/// The pairs of adjacent words of the prompt that can name code. A prompt that
/// spells a name (`failure_response`) has said what it is about: only the words
/// of its names pair then, so that "every call site of `failure_response`" does
/// not quote an unrelated `CallSite`.
fn compounds(prompt: &str) -> Vec<Pair> {
    let spelled: Vec<&str> = SPELLED_NAME.find_iter(prompt).map(|name| name.as_str()).collect();
    if spelled.is_empty() {
        return adjacent_pairs(prompt);
    }
    let mut seen = HashSet::new();
    spelled
        .into_iter()
        .flat_map(adjacent_pairs)
        .filter(|pair| seen.insert(pair.snake.clone()))
        .collect()
}

/// The pairs of adjacent content words of `text`.
fn adjacent_pairs(text: &str) -> Vec<Pair> {
    let lower = text.to_lowercase();
    let tokens: Vec<&str> = lower
        .split(|ch: char| !ch.is_ascii_lowercase())
        .filter(|token| !token.is_empty())
        .collect();
    let skipped = |word: &str| STOP.contains(&word) || GENERIC.contains(&word) || word.len() < 3;
    tokens
        .windows(2)
        .filter(|pair| !skipped(pair[0]) && !skipped(pair[1]))
        .map(|pair| {
            let (a, b) = (pair[0], pair[1]);
            let capital = |word: &str| {
                let (first, rest) = word.split_at(1);
                first.to_uppercase() + rest
            };
            Pair {
                camel: capital(a) + &capital(b),
                snake: format!("{a}_{b}"),
                kebab: format!("{a}-{b}"),
            }
        })
        .collect()
}

/// The source files `rg --files` lists for the script's globs, in `--sort
/// path` order; `None` when the walk runs out of time.
fn source_files(ctx: &Ctx) -> Option<Vec<String>> {
    let root = ctx.root();
    let mut globs = OverrideBuilder::new(root);
    globs.add("!.pixel").ok()?;
    for glob in SRC {
        globs.add(glob).ok()?;
    }
    let mut walk = WalkBuilder::new(root);
    walk.overrides(globs.build().ok()?)
        .sort_by_file_path(Path::cmp)
        .add_custom_ignore_filename(".rgignore");
    let mut out = Vec::new();
    for entry in walk.build() {
        if ctx.timed_out() {
            return None;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        if let Some(rel) = entry.path().strip_prefix(root).ok().and_then(Path::to_str) {
            out.push(rel.to_owned());
        }
    }
    Some(out)
}

/// `text` up to its first NUL byte: `rg` stops searching a binary file there.
fn text_part(text: &str) -> &str {
    text.split('\0').next().unwrap_or("")
}

/// Directory segments of a relative path (excluding its filename); empty for
/// root-level or absolute paths, which can never share directories with a
/// repo-relative candidate under [`common_dirs`].
fn relative_dir_parts(path: &str) -> Vec<&str> {
    if path.starts_with('/') {
        return Vec::new();
    }
    let mut parts: Vec<&str> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    parts.pop();
    parts
}

/// Whether any path component starts with `.` (hidden directory or file,
/// including `.pixel` and `.git`).
fn has_hidden_component(rel: &str) -> bool {
    rel.split('/').any(|part| part.starts_with('.'))
}

/// Whether `rel` is ignored by any `.rgignore` or `.gitignore` along its
/// ancestor chain from `root` (deepest directory first, `.rgignore` before
/// `.gitignore`).
fn is_ignored_path(root: &Path, rel: &str) -> bool {
    let mut dirs = vec![root.to_path_buf()];
    let mut current = root.to_path_buf();
    for part in relative_dir_parts(rel) {
        current.push(part);
        dirs.push(current.clone());
    }
    let abs = root.join(rel);
    for dir in dirs.into_iter().rev() {
        for ignore_name in [".rgignore", ".gitignore"] {
            let ignore_file = dir.join(ignore_name);
            if !ignore_file.is_file() {
                continue;
            }
            let mut builder = GitignoreBuilder::new(&dir);
            let _ = builder.add(&ignore_file);
            if let Ok(matcher) = builder.build() {
                let verdict = matcher.matched_path_or_any_parents(&abs, false);
                if verdict.is_whitelist() {
                    return false;
                }
                if verdict.is_ignore() {
                    return true;
                }
            }
        }
    }
    false
}

/// Eligible working-tree source files in directories shared with `ctx.brief`'s
/// headers, avoiding a full-tree walk while still finding untracked files and
/// enforcing hidden / `.gitignore` / `.rgignore` / `!.pixel` / `SRC` rules.
fn near_source_files(
    ctx: &Ctx,
    files: &[String],
    prompt: &str,
    large_tree_files: usize,
) -> Option<Vec<String>> {
    let stems = prompt_stems(prompt);
    if stems.is_empty() {
        return Some(Vec::new());
    }
    let near = near_paths(ctx.brief);
    let mut top_dirs: HashSet<String> = HashSet::new();
    for path in near {
        let parts = relative_dir_parts(path);
        if let Some(&first) = parts.first()
            && !first.starts_with('.')
            && !parts.contains(&"..")
        {
            top_dirs.insert(first.to_owned());
        }
    }
    if top_dirs.is_empty() {
        return Some(Vec::new());
    }
    let root = ctx.root();
    // A sibling directory shares the first component too. Ask Git only
    // for the untracked additions under those literal roots, and reuse
    // the brief's tracked listing. If Git fails, keep the scoped walk.
    if files.len() > large_tree_files {
        let mut args = vec![
            "--literal-pathspecs",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ];
        args.extend(top_dirs.iter().map(String::as_str));
        if let Some(others) = ctx.list_files(&args) {
            let mut out = Vec::new();
            for rel in files.iter().chain(&others) {
                if ctx.timed_out() {
                    return None;
                }
                if !rel
                    .split_once('/')
                    .is_some_and(|(first, _)| top_dirs.contains(first))
                    || !is_source(rel)
                    || !stems.contains(&file_stem(rel).to_lowercase())
                    || rel.to_lowercase().contains("test")
                    || has_hidden_component(rel)
                    || !std::fs::symlink_metadata(root.join(rel)).is_ok_and(|meta| meta.is_file())
                    || is_ignored_path(root, rel)
                {
                    continue;
                }
                out.push(rel.clone());
            }
            return Some(out);
        }
    }
    let mut globs = OverrideBuilder::new(root);
    globs.add("!.pixel").ok()?;
    for glob in SRC {
        globs.add(glob).ok()?;
    }
    let mut walk = WalkBuilder::new(root);
    walk.overrides(globs.build().ok()?)
        .sort_by_file_path(Path::cmp)
        .add_custom_ignore_filename(".rgignore")
        .filter_entry(move |entry| {
            entry.depth() != 1
                || (entry.file_type().is_some_and(|kind| kind.is_dir())
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| top_dirs.contains(name)))
        });
    let mut out: BTreeSet<String> = BTreeSet::new();
    for entry in walk.build() {
        if ctx.timed_out() {
            return None;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        if let Some(rel) = entry.path().strip_prefix(root).ok().and_then(Path::to_str) {
            out.insert(rel.to_owned());
        }
    }
    Some(out.into_iter().collect())
}

/// Attribute a page of definition matches to compound pair indices, preferring
/// the longest matching spelling on a line and deduplicating `(path, line)`.
fn collect_definition_rows(
    rows: Vec<(String, usize, String)>,
    spellings: &[(usize, &str)],
    ordered: &[&str],
    word_rxs: &[Option<Regex>],
    found: &mut BTreeMap<usize, Vec<(String, usize)>>,
) {
    for (path, line_number, line) in rows {
        if is_test_path(&path) {
            continue;
        }
        let carried = ordered
            .iter()
            .zip(word_rxs)
            .find(|(_, rx)| rx.as_ref().is_some_and(|rx| rx.is_match(&line)));
        if let Some((word, _)) = carried {
            for (index, _) in spellings.iter().filter(|(_, spelling)| spelling == word) {
                let hits = found.entry(*index).or_default();
                let entry = (path.clone(), line_number);
                if !hits.contains(&entry) {
                    hits.push(entry);
                }
            }
        }
    }
}

/// Search compound definitions through the warm daemon's trigram index,
/// paginating truncated pages so later eligible definitions are never dropped.
/// Returns `None` when no daemon listens, time runs out, or pagination stalls,
/// so the caller falls back to the local filesystem walk (unless timed out).
fn definitions_via_daemon(
    ctx: &Ctx,
    pairs: &[Pair],
) -> Option<BTreeMap<usize, Vec<(String, usize)>>> {
    const DEF_PREFIX: &str = r"(struct|class|fn|def|const|enum|interface|type)\s+";
    let spellings: Vec<(usize, &str)> = pairs
        .iter()
        .enumerate()
        .flat_map(|(index, pair)| [(index, pair.camel.as_str()), (index, pair.snake.as_str())])
        .collect();
    if spellings.is_empty() {
        return None;
    }
    let mut ordered: Vec<&str> = spellings
        .iter()
        .map(|(_, word)| *word)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    ordered.sort_by_key(|word| Reverse(word.len()));
    let alternatives: Vec<String> = ordered.iter().map(|word| regex::escape(word)).collect();
    let pattern = format!("{DEF_PREFIX}({})\\b", alternatives.join("|"));
    let globs: Vec<String> = SRC.iter().map(|glob| (*glob).to_owned()).collect();
    let word_rxs: Vec<Option<Regex>> = alternatives
        .iter()
        .map(|word| Regex::new(&format!(r"\b{word}\b")).ok())
        .collect();
    let mut found: BTreeMap<usize, Vec<(String, usize)>> = BTreeMap::new();
    let unsatisfied = |found: &BTreeMap<usize, Vec<(String, usize)>>| -> Vec<usize> {
        (0..pairs.len())
            .filter(|index| found.get(index).map_or(0, Vec::len) < 2)
            .collect()
    };

    let mut offset = 0;
    let remaining: Vec<usize> = loop {
        if ctx.timed_out() {
            return None;
        }
        let page = ctx.search_page(&pattern, &globs, DAEMON_DEF_HITS, offset)?;
        collect_definition_rows(page.matches, &spellings, &ordered, &word_rxs, &mut found);
        let missing = unsatisfied(&found);
        if !page.truncated || missing.is_empty() {
            return Some(found);
        }
        // Once at least one pair already has 2 hits, narrow subsequent queries
        // to only the unsatisfied pairs so a common compound cannot crowd out
        // a rarer one across hundreds of pages.
        if missing.len() < pairs.len() {
            break missing;
        }
        if ctx.timed_out() {
            return None;
        }
        offset = page.next_offset.filter(|&next| next > offset)?;
    };

    for index in remaining {
        let pair = &pairs[index];
        let mut pair_alts: Vec<String> = [pair.camel.as_str(), pair.snake.as_str()]
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(regex::escape)
            .collect();
        pair_alts.sort_by_key(|word| Reverse(word.len()));
        let pair_pattern = format!("{DEF_PREFIX}({})\\b", pair_alts.join("|"));
        let mut pair_offset = 0;
        loop {
            if ctx.timed_out() {
                return None;
            }
            let page = ctx.search_page(&pair_pattern, &globs, DAEMON_DEF_HITS, pair_offset)?;
            collect_definition_rows(page.matches, &spellings, &ordered, &word_rxs, &mut found);
            if !page.truncated || found.get(&index).map_or(0, Vec::len) >= 2 {
                break;
            }
            if ctx.timed_out() {
                return None;
            }
            pair_offset = page.next_offset.filter(|&next| next > pair_offset)?;
        }
    }
    Some(found)
}

/// One search for the definition of every compound, grouped by pair index.
/// Every camel and snake spelling joins one alternation, and a hit is
/// attributed to the pair whose spelling it carries (longest spelling first,
/// so `BookingAvailability` wins over a prefix).
fn definitions<'a>(
    ctx: &Ctx,
    listing: &'a [String],
    pairs: &[Pair],
    modules: &[(String, String)],
    misses: &mut HashSet<&'a str>,
) -> BTreeMap<usize, Vec<(String, usize)>> {
    let spellings: Vec<(usize, &str)> = pairs
        .iter()
        .enumerate()
        .flat_map(|(index, pair)| [(index, pair.camel.as_str()), (index, pair.snake.as_str())])
        .collect();
    let mut found: BTreeMap<usize, Vec<(String, usize)>> = BTreeMap::new();
    if spellings.is_empty() {
        return found;
    }
    let mut ordered: Vec<&str> = spellings
        .iter()
        .map(|(_, word)| *word)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    ordered.sort_by_key(|word| Reverse(word.len()));
    let alternatives: Vec<String> = ordered.iter().map(|word| regex::escape(word)).collect();
    let Ok(line_rx) = Regex::new(&format!(
        r"(struct|class|fn|def|const|enum|interface|type)\s+({})\b",
        alternatives.join("|")
    )) else {
        return found;
    };
    let word_rxs: Vec<Option<Regex>> = alternatives
        .iter()
        .map(|word| Regex::new(&format!(r"\b{word}\b")).ok())
        .collect();
    for path in listing {
        if ctx.timed_out() {
            return BTreeMap::new();
        }
        let test_path = is_test_path(path.trim_start_matches(['.', '/']));
        let Some(text) = ctx.read(path, READ_LIMIT) else {
            continue;
        };
        let text = text_part(&text);
        // Both searches use the same read limit and stop at the first NUL.
        // Retain only proven misses. The tracked scan also covers paths the
        // working-tree walk omitted and must keep its own order and row caps.
        if !modules.is_empty() && !modules.iter().any(|(_, name)| text.contains(name)) {
            misses.insert(path.as_str());
        }
        // Cheap and a superset: `\s` here also crosses lines.
        if test_path || !line_rx.is_match(text) {
            continue;
        }
        for (number, line) in text.split('\n').enumerate() {
            if !line_rx.is_match(line) {
                continue;
            }
            let carried = ordered
                .iter()
                .zip(&word_rxs)
                .find(|(_, rx)| rx.as_ref().is_some_and(|rx| rx.is_match(line)));
            if let Some((word, _)) = carried {
                for (index, _) in spellings.iter().filter(|(_, spelling)| spelling == word) {
                    found.entry(*index).or_default().push((path.clone(), number + 1));
                }
            }
        }
    }
    found
}

/// `count` numbered lines of `path` from line `lo`, each cut to 160 characters.
fn body(ctx: &Ctx, path: &str, lo: usize, count: usize) -> Vec<String> {
    let Some(text) = ctx.read(path, READ_LIMIT) else {
        return Vec::new();
    };
    let text = universal_newlines(&text);
    let source = splitlines(&text);
    let hi = source.len().min(lo + count - 1);
    (lo..=hi)
        .map(|number| format!("{number}| {}", head(source[number - 1], 160)))
        .collect()
}


/// The file name without its last extension.
fn file_stem(path: &str) -> &str {
    Path::new(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("")
}

/// The lines Python's `for _ in open(...)` yields on text with `\n` line ends.
fn line_count(text: &str) -> usize {
    text.matches('\n').count() + usize::from(!text.is_empty() && !text.ends_with('\n'))
}

/// The leading directories two paths share: a file named by a prompt word is
/// a lead only beside what the brief shows.
fn common_dirs(a: &str, b: &str) -> usize {
    let dirs = |path: &str| -> Vec<String> {
        let mut parts: Vec<&str> = path
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect();
        parts.pop();
        let mut out = Vec::new();
        if path.starts_with('/') {
            out.push("/".to_owned());
        }
        out.extend(parts.into_iter().map(ToString::to_string));
        out
    };
    dirs(a)
        .iter()
        .zip(dirs(b).iter())
        .take_while(|(x, y)| x == y)
        .count()
}

/// The index records the script reads from `git ls-files --stage -z`: the
/// first [`TRACKED_MAX_FILES`], and no more than fit [`TRACKED_MAX_BYTES`].
fn stage_rows(files: &[String]) -> Vec<&str> {
    let mut used = 0;
    let mut rows = Vec::new();
    for file in files.iter().take(TRACKED_MAX_FILES) {
        used += STAGE_ROW_BYTES + file.len();
        if used > TRACKED_MAX_BYTES {
            break;
        }
        rows.push(file.as_str());
    }
    rows
}

/// Whether a tracked path is a regular file under the repository, no link on
/// the way: a directory known to be real is not looked at twice.
struct Safe<'a> {
    root: &'a Path,
    real_dirs: RefCell<HashMap<String, bool>>,
}

impl<'a> Safe<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            real_dirs: RefCell::new(HashMap::new()),
        }
    }

    fn regular(&self, rel: &str) -> bool {
        if rel.starts_with('/') || rel.split('/').any(|part| part == "..") {
            return false;
        }
        let Some((dirs, _)) = rel.rsplit_once('/') else {
            return self.is_regular(rel);
        };
        let mut prefix = String::new();
        for part in dirs.split('/') {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            let known = self.real_dirs.borrow().get(&prefix).copied();
            let real = known.unwrap_or_else(|| {
                let real = std::fs::symlink_metadata(self.root.join(&prefix))
                    .is_ok_and(|meta| !meta.file_type().is_symlink());
                self.real_dirs.borrow_mut().insert(prefix.clone(), real);
                real
            });
            if !real {
                return false;
            }
        }
        self.is_regular(rel)
    }

    fn is_regular(&self, rel: &str) -> bool {
        std::fs::symlink_metadata(self.root.join(rel)).is_ok_and(|meta| meta.file_type().is_file())
    }
}

fn is_source(rel: &str) -> bool {
    Path::new(rel)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| SRC_EXTENSIONS.contains(&ext.to_lowercase().as_str()))
}

/// The tracked source files sharing at least two words with the prompt, best
/// first, for an explicit module, use or dependency question: `(path, stem)`.
fn module_paths(safe: &Safe, rows: &[&str], prompt: &str) -> Vec<(String, String)> {
    if !MODULE_INTENT.is_match(prompt) {
        return Vec::new();
    }
    let prompt_words: BTreeSet<String> = identifier_parts(prompt)
        .into_iter()
        .filter(|word| !STOP.contains(&word.as_str()))
        .collect();
    if prompt_words.len() < 2 {
        return Vec::new();
    }
    let mut candidates: Vec<(Reverse<usize>, usize, &str, &str)> = Vec::new();
    for rel in rows {
        if !is_source(rel) || pixel_proto::query::is_test_or_support_path(rel) {
            continue;
        }
        let stem = file_stem(rel);
        let parts: BTreeSet<String> = identifier_parts(stem).into_iter().collect();
        let shared = parts.intersection(&prompt_words).count();
        if parts.len() >= 2 && shared >= 2 && safe.regular(rel) {
            candidates.push((Reverse(shared), parts.len() - shared, rel, stem));
        }
    }
    candidates.sort();
    candidates
        .into_iter()
        .take(MAX_MODULES)
        .map(|(_, _, rel, stem)| ((*rel).to_owned(), stem.to_owned()))
        .collect()
}

/// The first line-matching places that import a module in the tracked
/// sources, one per file, at most [`MAX_MODULE_REFS`]: `(path, line, module)`.
fn module_references(
    ctx: &Ctx,
    safe: &Safe,
    rows: &[&str],
    modules: &[&str],
    misses: &HashSet<&str>,
) -> Vec<(String, usize, String)> {
    let mut sources = rows
        .iter()
        .copied()
        .filter(|rel| is_source(rel) && safe.regular(rel))
        .peekable();
    // `rg` names no file when it is given exactly one.
    let Some(first) = sources.next() else {
        return Vec::new();
    };
    if modules.is_empty() || sources.peek().is_none() {
        return Vec::new();
    }
    // Git normally lists paths in order. Only then is a full prefix final.
    let ordered = rows.is_sorted();
    // `rg -F -m 2 -M 1200 --no-max-columns-preview` over the sources, one
    // thread: two matching lines per file, a long one printed as a marker.
    // The script reads the first `MODULE_SCAN_BYTES` bytes of its output and
    // keeps the rows that end inside them, at most `MODULE_SCAN_ROWS`.
    let mut hits = 0;
    let mut refs = Vec::new();
    let mut seen = BTreeSet::new();
    let mut bytes = 0;
    'files: for rel in std::iter::once(first).chain(sources) {
        if ctx.timed_out() {
            return Vec::new();
        }
        if misses.contains(rel) {
            continue;
        }
        let Some(text) = ctx.read(rel, READ_LIMIT) else {
            continue;
        };
        let matching = text_part(&text)
            .split('\n')
            .enumerate()
            .filter(|(_, line)| modules.iter().any(|module| line.contains(module)))
            .take(2);
        for (number, line) in matching {
            let shown = if line.len() + 1 > MAX_COLUMNS {
                "[Omitted long matching line]"
            } else {
                line
            };
            let row = rel.len() + 1 + (number + 1).to_string().len() + 1 + shown.len();
            bytes += row + 1;
            if bytes > MODULE_SCAN_BYTES || hits >= MODULE_SCAN_ROWS {
                break 'files;
            }
            // A path with a colon splits wrong in the script and is no hit.
            if row <= MAX_ROW_BYTES && !rel.contains(':') {
                // The input caps count even rows that supply no reference.
                hits += 1;
                if let Some(module) = modules.iter().find(|module| shown.contains(**module))
                    && !pixel_proto::query::is_test_or_support_path(rel)
                    && MODULE_REFERENCE.is_match(shown)
                    && safe.regular(rel)
                    && seen.insert(rel)
                {
                    refs.push((rel.to_owned(), number + 1, (*module).to_owned()));
                    if ordered && refs.len() == MAX_MODULE_REFS {
                        return refs;
                    }
                }
            }
        }
    }
    refs.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
    refs.truncate(MAX_MODULE_REFS);
    refs
}

/// A short source excerpt and the exact imports of a module the prompt names.
fn module_evidence(
    ctx: &Ctx,
    safe: &Safe,
    rows: &[&str],
    candidates: &[(String, String)],
    misses: &HashSet<&str>,
) -> Vec<String> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let modules: Vec<&str> = candidates.iter().map(|(_, name)| name.as_str()).collect();
    let refs = module_references(ctx, safe, rows, &modules, misses);
    let mut out: Vec<String> = Vec::new();
    let mut used = 0;
    let mut add = |block: Vec<String>| {
        let cost = block.join("\n").chars().count() + 1;
        if used + cost <= MODULE_OUT_CHARS {
            out.extend(block);
            used += cost;
        }
    };
    for (rel, _) in candidates {
        if !safe.regular(rel) {
            continue;
        }
        let Some(source) = bounded_lines(ctx, rel) else {
            continue;
        };
        let hi = source.len().min(MODULE_FILE_LINES);
        let mut block = vec![format!("### {rel}:1-{hi} — module named by the prompt")];
        block.extend(
            source[..hi]
                .iter()
                .enumerate()
                .map(|(index, line)| format!("{}| {}", index + 1, head(line, 160))),
        );
        add(block);
    }
    for (rel, number, name) in &refs {
        let Some(source) = bounded_lines(ctx, rel) else {
            continue;
        };
        if *number > source.len() {
            continue;
        }
        add(vec![
            format!("### {rel}:{number}-{number} — source reference to {name}"),
            format!("{number}| {}", head(&source[number - 1], 160)),
        ]);
    }
    out
}

/// The lines of a small regular tracked file, `None` past
/// [`MODULE_FILE_MAX_BYTES`].
fn bounded_lines(ctx: &Ctx, rel: &str) -> Option<Vec<String>> {
    let text = ctx.read(rel, MODULE_FILE_MAX_BYTES)?;
    Some(splitlines(&text).into_iter().map(ToString::to_string).collect())
}

#[cfg(test)]
mod tests;
