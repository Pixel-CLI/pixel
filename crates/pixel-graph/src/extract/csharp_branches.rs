// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! C# code the grammar leaves unparsed: every branch of a conditional
//! directive but the first.
//!
//! `tree-sitter-c-sharp` 0.25 parses the code after `#if` and returns
//! everything from the first `#elif` or `#else` up to the matching `#endif`
//! as one opaque `preproc_else` token. Which branch compiles depends on the
//! build, so the graph records all of them: the file is parsed again with the
//! next branch of each conditional in place of the current one, until none is
//! left. The branches already seen are blanked byte for byte, so an offset or
//! a line in any of these trees is the one in the file.

use std::ops::Range;
use std::time::Instant;

use tree_sitter::{Node, Parser, Tree};

use super::{language_for, parse_budget, parse_within};

/// Call `visit` with one tree per round of hidden branches of `content`,
/// whose first tree is `first`, and the byte ranges that round uncovered. A
/// node starting outside these ranges is in another tree: each byte of a
/// hidden branch is uncovered by exactly one round.
///
/// All the rounds share one parse budget: a file that exhausts it keeps the
/// branches visited so far.
pub(crate) fn visit(content: &[u8], first: &Tree, mut visit: impl FnMut(&Tree, &[Range<usize>])) {
    let mut source = content.to_vec();
    let mut uncovered = uncover_next(first, &mut source);
    if uncovered.is_empty() {
        return;
    }
    let mut parser = Parser::new();
    let Some(language) = language_for("csharp") else {
        return;
    };
    if parser.set_language(&language).is_err() {
        return;
    }
    let start = Instant::now();
    while !uncovered.is_empty() {
        let Some(left) = parse_budget().checked_sub(start.elapsed()) else {
            return;
        };
        let Some(tree) = parse_within(&mut parser, &source, left) else {
            return;
        };
        visit(&tree, &without_hidden(&uncovered, &tree));
        uncovered = uncover_next(&tree, &mut source);
    }
}

/// A conditional whose `#endif` is still ahead.
struct OpenIf {
    /// Byte offset of its `if` keyword.
    keyword: usize,
    /// A conditional nested in its current branch still hides one: moving on
    /// now would blank that branch before any tree shows it.
    nested_hides: bool,
}

/// Rewrite `source` so that each conditional of `tree` that hides a branch
/// shows the next one, innermost first. Returns the byte ranges uncovered,
/// empty once nothing is hidden.
fn uncover_next(tree: &Tree, source: &mut [u8]) -> Vec<Range<usize>> {
    let mut open: Vec<OpenIf> = Vec::new();
    let mut uncovered = Vec::new();
    for directive in conditional_directives(tree) {
        match directive.kind() {
            "preproc_if" => open.push(OpenIf {
                keyword: directive.start_byte(),
                nested_hides: false,
            }),
            "preproc_endif" => {
                open.pop();
            }
            _ => {
                let Some((current, outer)) = open.split_last_mut() else {
                    continue;
                };
                for conditional in outer {
                    conditional.nested_hides = true;
                }
                if !current.nested_hides
                    && show_branch(source, current.keyword, directive.byte_range())
                {
                    uncovered.push(directive.byte_range());
                }
            }
        }
    }
    uncovered
}

/// `ranges` less the parts `tree` still hides behind an `#elif` or `#else`.
fn without_hidden(ranges: &[Range<usize>], tree: &Tree) -> Vec<Range<usize>> {
    let hidden: Vec<Range<usize>> = conditional_directives(tree)
        .iter()
        .filter(|directive| directive.kind() == "preproc_else")
        .map(Node::byte_range)
        .collect();
    let mut shown = Vec::new();
    for range in ranges {
        let mut start = range.start;
        for gap in hidden.iter().filter(|gap| range.contains(&gap.start)) {
            shown.push(start..gap.start);
            start = gap.end;
        }
        shown.push(start..range.end);
    }
    shown
}

/// The `preproc_if`, `preproc_else` and `preproc_endif` nodes of `tree`, in
/// source order. Iterative: directives sit at any depth of the code.
fn conditional_directives(tree: &Tree) -> Vec<Node<'_>> {
    let mut found = Vec::new();
    let mut pending = vec![tree.root_node()];
    let mut cursor = tree.walk();
    while let Some(node) = pending.pop() {
        if matches!(node.kind(), "preproc_if" | "preproc_else" | "preproc_endif") {
            found.push(node);
            continue;
        }
        let children = pending.len();
        pending.extend(node.children(&mut cursor));
        pending[children..].reverse();
    }
    found
}

/// Blank `source` from the `#` of the `if` at `keyword` up to `hidden`, the
/// range of an `#elif` or `#else` with its text, and turn that directive into
/// the `#if` of the same length. False when `hidden` starts with neither.
fn show_branch(source: &mut [u8], keyword: usize, hidden: Range<usize>) -> bool {
    let Some(hash) = source[..keyword].iter().rposition(|byte| *byte == b'#') else {
        return false;
    };
    let Some(word) = source[hidden.clone()]
        .iter()
        .position(u8::is_ascii_alphabetic)
        .map(|offset| hidden.start + offset)
    else {
        return false;
    };
    let replacement: &[u8; 4] = match source.get(word..word + 4) {
        Some(b"elif") => b"if  ",
        Some(b"else") => b"if 1",
        _ => return false,
    };
    source[word..word + 4].copy_from_slice(replacement);
    for byte in &mut source[hash..hidden.start] {
        if !matches!(byte, b'\n' | b'\r') {
            *byte = b' ';
        }
    }
    true
}
