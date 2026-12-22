// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Corroborate a compact caller roster with an independent
//! syntax scan. Never promote a partial list or infer runtime dispatch.

use super::{Ctx, Step, text::re};
use pixel_plugin::ProbeMode;
use regex::Regex;
use std::{collections::BTreeSet, fmt::Write, path::Path, sync::LazyLock};
use tree_sitter::Node;

pub(super) const STEP: Step = Step {
    name: "caller-coverage",
    when_kinds: &[],
    skip_kinds: &[],
    when_prompt: Some(r"(?i)\bcall\w*\b"),
    when_gate_closed: false,
    budget_ms: 250,
    mode: ProbeMode::Lead,
    run,
};

const FILE_BYTES: u64 = 500_000;
const BLOCK_BYTES: usize = 3000;
const MAX_LINES: usize = 40;
const LINE_BYTES: usize = 240;
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^\[PIXEL:BRIEF\]\nregion pack — source locations\n### direct call sites of (\w+(?:::\w+)*) \(graph candidates\)\n([\w./-]+\.(?:py|rs)):",
    )
});

fn run(ctx: &Ctx) -> String {
    coverage(ctx).unwrap_or_default()
}

fn coverage(ctx: &Ctx) -> Option<String> {
    let caps = HEADER.captures(ctx.brief)?;
    let (name, path) = (&caps[1], &caps[2]);
    let rust = path.ends_with(".rs");
    if !ctx.prompt.contains(path) {
        return (!ctx.prompt.contains(".rs")
            && !ctx.prompt.contains(".py")
            && ctx.prompt.contains(name))
        .then(|| across_files(ctx, name, rust))
        .flatten();
    }
    if !ctx.files()?.iter().any(|file| file == path) {
        return None;
    }
    let source = read_source(ctx, path, FILE_BYTES)?;
    let calls = scan(ctx, path, name, &source)?;
    let lines: Vec<_> = source.lines().collect();
    let mut show = BTreeSet::new();
    for (i, line) in lines.iter().enumerate() {
        if ctx.timed_out() || show.len() > MAX_LINES {
            return None;
        }
        if line.contains(name) {
            show.insert(i);
        }
    }
    let mut sites = ctx.brief.lines().skip(3);
    let mut pairs = Vec::new();
    for call in calls {
        let number = call.row + 1;
        let graph = sites
            .next()?
            .strip_prefix(&format!("{path}:{number} "))?
            .strip_suffix(" [exact]")?;
        if graph.rsplit(if rust { "::" } else { "." }).next()? != call.owner
            || sites.next()? != format!("{number}| {}", lines.get(call.row)?)
        {
            return None;
        }
        show.insert(call.declaration);
        show.insert(call.row);
        pairs.push(format!("{}:{number}", call.owner));
    }
    if pairs.is_empty()
        || show.len() > MAX_LINES
        || sites
            .next()
            .is_some_and(|s| !s.starts_with("Answer from this context."))
    {
        return None;
    }
    render(path, name, &lines, &show, &pairs)
}

fn read_source(ctx: &Ctx, path: &str, limit: u64) -> Option<String> {
    if ctx.timed_out() || pixel_index::index::credential_path(Path::new(path)) {
        return None;
    }
    let source = ctx.read(path, limit)?;
    (!source.contains('\u{fffd}') && !ctx.timed_out()).then_some(source)
}

struct Call<'a> {
    row: usize,
    declaration: usize,
    owner: &'a str,
}

fn scan<'a>(ctx: &Ctx, path: &str, name: &str, source: &'a str) -> Option<Vec<Call<'a>>> {
    let rust = path.ends_with(".rs");
    let tree = pixel_graph::extract::parse_file(path, source.as_bytes())?;
    if tree.root_node().has_error() {
        return None;
    }
    let mut calls = Vec::new();
    let mut cursor = tree.walk();
    // Visit calls in source order without recursing on arbitrary input.
    loop {
        if ctx.timed_out() {
            return None;
        }
        let node = cursor.node();
        if node.kind() == if rust { "call_expression" } else { "call" } {
            let mut callee = node.child_by_field_name("function")?;
            if rust && callee.kind() == "generic_function" {
                callee = callee.child_by_field_name("function")?;
            }
            if callee.utf8_text(source.as_bytes()).ok()? == name {
                let owner = enclosing(node)?;
                calls.push(Call {
                    row: node.start_position().row,
                    declaration: owner.start_position().row,
                    owner: owner
                        .child_by_field_name("name")?
                        .utf8_text(source.as_bytes())
                        .ok()?,
                });
                if calls.len() > MAX_LINES {
                    return None;
                }
            }
        }
        // The whole tree was parsed. Avoid visiting every expression in unrelated functions.
        let unrelated = matches!(node.kind(), "function_definition" | "function_item")
            && !node.utf8_text(source.as_bytes()).ok()?.contains(name);
        if !unrelated && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Some(calls);
            }
        }
    }
}

const MAX_FILES: usize = 512;
const SCAN_BYTES: u64 = 8_000_000;

// Compare multisets rather than assuming that graph confidence order is path order.
// Keep the original roster: syntax confirms spelling, never a probable binding.
fn across_files(ctx: &Ctx, name: &str, rust: bool) -> Option<String> {
    let mut expected = Vec::new();
    let mut rows = ctx.brief.lines().skip(3);
    while let Some(row) = rows.next() {
        if row.starts_with("Answer from this context.") {
            break;
        }
        let (location, owner) = row
            .strip_suffix(" [exact]")
            .or_else(|| row.strip_suffix(" [probable]"))?
            .split_once(' ')?;
        let (path, num) = location.rsplit_once(':')?;
        let line = rows.next()?.strip_prefix(&format!("{num}| "))?;
        expected.push((
            path.to_owned(),
            num.parse::<usize>().ok()?,
            owner
                .rsplit(if rust { "::" } else { "." })
                .next()?
                .to_owned(),
            line.to_owned(),
        ));
    }
    expected.sort();
    let mut found = Vec::new();
    let mut prod = Vec::new();
    let mut declarations = BTreeSet::new();
    let mut remaining = SCAN_BYTES;
    let mut files = 0;
    for path in ctx
        .files()?
        .iter()
        .filter(|p| p.ends_with(if rust { ".rs" } else { ".py" }))
    {
        files += 1;
        if files > MAX_FILES {
            return None;
        }
        let source = read_source(ctx, path, remaining.min(FILE_BYTES))?;
        remaining = remaining.checked_sub(u64::try_from(source.len()).ok()?)?;
        if !source.contains(name) {
            continue;
        }
        let lines: Vec<_> = source.lines().collect();
        let test = path.split('/').any(|p| matches!(p, "tests" | "test"))
            || path.rsplit('/').next()?.starts_with("test_")
            || path.ends_with("_test.py");
        for call in scan(ctx, path, name, &source)? {
            let number = call.row + 1;
            if !test {
                // A function can own several calls. Its opening line is evidence
                // once, unless the roster already quotes it as a call site.
                if call.declaration != call.row {
                    let line = *lines.get(call.declaration)?;
                    if line.len() <= LINE_BYTES && !path.contains(['\n', '\r']) {
                        declarations.insert((path, call.declaration + 1, line.to_owned()));
                    }
                }
                prod.push(format!("{}:{number}", call.owner));
            }
            found.push((
                path.clone(),
                number,
                call.owner.to_owned(),
                lines.get(call.row)?.to_string(),
            ));
            if found.len() > expected.len() {
                return None;
            }
        }
    }
    found.sort();
    if found != expected || found.is_empty() || ctx.timed_out() {
        return None;
    }
    let tests = found.len() - prod.len();
    let mut out = if rust {
        format!(
            "### Local source search results — {files} tracked Rust files\nRust AST verified {} direct calls spelled {name}. Graph binding confidence below is unchanged.",
            found.len()
        )
    } else {
        format!(
            "### Local source search results — {files} tracked Python files\nPython AST verified {} direct bare-name calls to {name}: {} production, {tests} test calls (test/tests directories, test_*.py or *_test.py). Graph binding confidence below is unchanged.",
            found.len(),
            prod.len()
        )
    };
    for (path, number, line) in declarations {
        let quote = format!("\n{path}:{number}: {line}");
        if out.len() + quote.len() <= BLOCK_BYTES {
            out.push_str(&quote);
        }
    }
    if !rust && let [site] = prod.as_slice() {
        write!(
            out,
            "\nProduction function:line:test call count = {site}:{tests}"
        )
        .ok()?;
    }
    Some(out)
}

fn enclosing(mut node: Node<'_>) -> Option<Node<'_>> {
    loop {
        let parent = node.parent()?;
        match parent.kind() {
            "function_definition" | "function_item" => {
                return (node.kind() == "block").then_some(parent);
            }
            "closure_expression" | "lambda" | "class_definition" => return None,
            _ => node = parent,
        }
    }
}

fn render(
    path: &str,
    name: &str,
    lines: &[&str],
    show: &BTreeSet<usize>,
    pairs: &[String],
) -> Option<String> {
    let mut out = format!(
        "### Completed local caller search — {path} (entire file, {} lines)\nAll occurrences of {name} with enclosing function declarations (line numbers from disk):\n",
        lines.len()
    );
    for &i in show {
        let line = lines.get(i)?;
        if line.len() > LINE_BYTES {
            return None;
        }
        writeln!(out, "{}:{line}", i + 1).ok()?;
    }
    let language = if path.ends_with(".rs") {
        "Rust"
    } else {
        "Python"
    };
    write!(
        out,
        "{language} AST verified {} direct calls, innermost function and call line in source order: {}",
        pairs.len(),
        pairs.join(",")
    )
    .ok()?;
    (out.len() <= BLOCK_BYTES).then(|| format!("drop: ^direct call sites of \n{out}"))
}
