// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Corroborate an exact, single-file caller roster with an independent Python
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
    when_prompt: Some(r"(?i)\.py\b.*\bcall|\bcall\w*\b.*\.py\b"),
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
        r"^\[PIXEL:BRIEF\]\nregion pack — source locations\n### direct call sites of (\w+) \(graph candidates\)\n([\w./-]+\.py):",
    )
});

fn run(ctx: &Ctx) -> String {
    coverage(ctx).unwrap_or_default()
}

fn coverage(ctx: &Ctx) -> Option<String> {
    let caps = HEADER.captures(ctx.brief)?;
    let (name, path) = (&caps[1], &caps[2]);
    if !ctx.prompt.contains(path)
        || pixel_index::index::credential_path(Path::new(path))
        || !ctx.files()?.iter().any(|file| file == path)
        || ctx.timed_out()
    {
        return None;
    }
    let source = ctx.read(path, FILE_BYTES)?;
    if source.contains('\u{fffd}') || ctx.timed_out() {
        return None;
    }
    let tree = pixel_graph::extract::parse_file(path, source.as_bytes())?;
    if tree.root_node().has_error() {
        return None;
    }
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
    let mut cursor = tree.walk();
    // Visit calls in source order without recursing on arbitrary input.
    loop {
        if ctx.timed_out() {
            return None;
        }
        let node = cursor.node();
        if node.kind() == "call"
            && node
                .child_by_field_name("function")?
                .utf8_text(source.as_bytes())
                .ok()?
                == name
        {
            let owner = enclosing(node)?;
            let holder = owner
                .child_by_field_name("name")?
                .utf8_text(source.as_bytes())
                .ok()?;
            let at = node.start_position().row;
            let number = at + 1;
            let graph = sites
                .next()?
                .strip_prefix(&format!("{path}:{number} "))?
                .strip_suffix(" [exact]")?;
            if graph.rsplit('.').next()? != holder
                || sites.next()? != format!("{number}| {}", lines.get(at)?)
            {
                return None;
            }
            show.insert(owner.start_position().row);
            pairs.push(format!("{holder}:{number}"));
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                if pairs.is_empty()
                    || show.len() > MAX_LINES
                    || sites
                        .next()
                        .is_some_and(|s| !s.starts_with("Answer from this context."))
                {
                    return None;
                }
                return render(path, name, &lines, &show, &pairs);
            }
        }
    }
}

fn enclosing(mut node: Node<'_>) -> Option<Node<'_>> {
    loop {
        let parent = node.parent()?;
        match parent.kind() {
            "function_definition" => return (node.kind() == "block").then_some(parent),
            "lambda" | "class_definition" => return None,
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
        "### Local source search results — {path} (entire file, {} lines)\nAll occurrences of {name} with enclosing function declarations (line numbers from disk):\n",
        lines.len()
    );
    for &i in show {
        let line = lines.get(i)?;
        if line.len() > LINE_BYTES {
            return None;
        }
        writeln!(out, "{}:{line}", i + 1).ok()?;
    }
    write!(
        out,
        "Python AST verified {} direct calls, innermost function and call line in source order: {}",
        pairs.len(),
        pairs.join(",")
    )
    .ok()?;
    (out.len() <= BLOCK_BYTES).then(|| format!("drop: ^direct call sites of \n{out}"))
}
