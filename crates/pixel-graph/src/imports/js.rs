// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! TS/JS bare specifiers the repository answers itself.
//!
//! A relative specifier (`./x`) is resolved by `resolve_js`; a bare one
//! (`@/lib/x`) through `compilerOptions.paths`, then
//! `compilerOptions.baseUrl`, of the nearest `tsconfig.json` above the
//! importer, following its relative `extends`, in the order TypeScript tries
//! them. A path-like option is relative to the config declaring it; `paths`
//! targets are relative to `baseUrl` when one is set, else to the config
//! declaring `paths`. The longest matching pattern prefix wins and its
//! targets are tried in order.
//! <https://www.typescriptlang.org/tsconfig/#paths>
//!
//! Anything else (a package, a config extended from a package) stays
//! unresolved. The manifests are read as data from the working tree;
//! the graph stores no JSON, so an edit to one takes effect at the next full
//! build, as a `Gemfile.lock` edit does.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use serde_json::{Map, Value};
use std::path::Path;

use super::{PathLookup, normalize, probe_js};
use crate::extract::lang_of;

/// How deep an `extends` chain is followed: a guard against cycles.
const MAX_EXTENDS: usize = 8;

/// `paths` patterns, each with its targets.
type Patterns = Vec<(String, Vec<String>)>;

/// What a `tsconfig.json` resolves bare specifiers with.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Config {
    /// `baseUrl`, repo-relative.
    base_url: Option<String>,
    /// `paths`, their targets joined to the directory they are relative to.
    paths: Patterns,
}

/// The TS/JS projects of a tree: its `tsconfig.json` files.
#[derive(Debug, Default)]
pub struct Projects {
    /// Directory (`""` for the root) → the config of its `tsconfig.json`.
    configs: HashMap<String, Config>,
}

fn dir_of(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

/// `dir` and every directory above it, the root (`""`) last.
fn ancestors(dir: &str) -> impl Iterator<Item = &str> {
    let mut next = Some(dir);
    std::iter::from_fn(move || {
        let current = next?;
        next = (!current.is_empty()).then(|| dir_of(current));
        Some(current)
    })
}

fn join(dir: &str, file: &str) -> String {
    normalize(dir, file)
}

impl Projects {
    /// The projects of the TS/JS files among `files`, reading every
    /// `tsconfig.json` in their directories and the directories above them,
    /// under `root`. A config that is a symlink, not a regular file, or over
    /// the source size cap is read as absent.
    pub fn load(root: &Path, files: &[String]) -> Self {
        Self::build(files, |rel| crate::build::read_source_file(&root.join(rel)))
    }

    fn build(files: &[String], read: impl Fn(&str) -> Option<Vec<u8>>) -> Self {
        let mut dirs: HashSet<&str> = HashSet::default();
        for file in files {
            if matches!(lang_of(file), Some("ts" | "tsx" | "js")) {
                for dir in ancestors(dir_of(file)) {
                    if !dirs.insert(dir) {
                        break;
                    }
                }
            }
        }
        let mut dirs: Vec<&str> = dirs.into_iter().collect();
        dirs.sort_unstable();
        let mut projects = Self::default();
        for dir in dirs {
            if let Some(config) = read_config(&join(dir, "tsconfig.json"), &read, 0) {
                projects.configs.insert(dir.to_string(), config.finish());
            }
        }
        projects
    }

    /// The repository file the bare `spec`, written in `importer`, names,
    /// or `None`.
    pub fn resolve_in(
        &self,
        spec: &str,
        importer: &str,
        files: &(impl PathLookup + ?Sized),
    ) -> Option<String> {
        ancestors(dir_of(importer))
            .find_map(|d| self.configs.get(d))?
            .resolve(spec, files)
    }
}

/// A `tsconfig.json`'s options, `extends` merged in, before `paths` are
/// joined to their base.
#[derive(Debug, Default)]
struct Partial {
    base_url: Option<String>,
    /// The directory `paths` was declared in, and the patterns.
    paths: Option<(String, Patterns)>,
}

impl Partial {
    fn finish(self) -> Config {
        let paths = self.paths.map_or_else(Vec::new, |(declared_in, patterns)| {
            let base = self.base_url.clone().unwrap_or(declared_in);
            patterns
                .into_iter()
                .map(|(pattern, targets)| {
                    let targets = targets.iter().map(|t| join(&base, t)).collect();
                    (pattern, targets)
                })
                .collect()
        });
        Config {
            base_url: self.base_url,
            paths,
        }
    }
}

fn read_config(
    rel: &str,
    read: &impl Fn(&str) -> Option<Vec<u8>>,
    depth: usize,
) -> Option<Partial> {
    let json = read_json(rel, read)?;
    let dir = dir_of(rel);
    let options = json.get("compilerOptions").and_then(Value::as_object);
    let mut partial = Partial {
        base_url: options
            .and_then(|o| o.get("baseUrl"))
            .and_then(Value::as_str)
            .map(|b| join(dir, b)),
        paths: options
            .and_then(|o| o.get("paths"))
            .and_then(Value::as_object)
            .map(|paths| (dir.to_string(), patterns(paths))),
    };
    if depth >= MAX_EXTENDS {
        return Some(partial);
    }
    // TypeScript 5 `extends` arrays: a later config overrides an earlier.
    let parents: Vec<&str> = match json.get("extends") {
        Some(Value::String(one)) => vec![one.as_str()],
        Some(Value::Array(many)) => many.iter().rev().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    for parent in parents.into_iter().filter(|p| p.starts_with('.')) {
        let mut path = join(dir, parent);
        if !path.ends_with(".json") {
            path.push_str(".json");
        }
        let Some(inherited) = read_config(&path, read, depth + 1) else {
            continue;
        };
        if partial.base_url.is_none() {
            partial.base_url = inherited.base_url;
        }
        if partial.paths.is_none() {
            partial.paths = inherited.paths;
        }
    }
    Some(partial)
}

fn patterns(paths: &Map<String, Value>) -> Patterns {
    paths
        .iter()
        .filter(|(pattern, _)| pattern.matches('*').count() <= 1)
        .map(|(pattern, targets)| {
            let targets = targets
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            (pattern.clone(), targets)
        })
        .collect()
}

impl Config {
    fn resolve(&self, spec: &str, files: &(impl PathLookup + ?Sized)) -> Option<String> {
        if let Some((pattern, targets)) = best_pattern(self.paths.iter().map(|(p, t)| (p, t)), spec)
            && let Some(hit) = targets
                .iter()
                .find_map(|t| probe_js(&substitute(t, pattern, spec), files))
        {
            return Some(hit);
        }
        let base = self.base_url.as_deref()?;
        probe_js(&join(base, spec), files)
    }
}

/// The pattern `spec` matches, exact patterns first, then the wildcard one
/// with the longest prefix (TypeScript's and Node's rule).
fn best_pattern<'a, T>(
    patterns: impl Iterator<Item = (&'a String, T)>,
    spec: &str,
) -> Option<(&'a str, T)> {
    let mut best: Option<(&'a str, T, usize)> = None;
    for (pattern, value) in patterns {
        match pattern.split_once('*') {
            None if pattern == spec => return Some((pattern, value)),
            None => {}
            Some((prefix, suffix)) => {
                let fits = spec.len() >= prefix.len() + suffix.len()
                    && spec.starts_with(prefix)
                    && spec.ends_with(suffix);
                if fits && best.as_ref().is_none_or(|(_, _, len)| prefix.len() > *len) {
                    best = Some((pattern, value, prefix.len()));
                }
            }
        }
    }
    best.map(|(pattern, value, _)| (pattern, value))
}

/// `target` with its `*` replaced by what `spec` matched of `pattern`'s.
fn substitute(target: &str, pattern: &str, spec: &str) -> String {
    match pattern.split_once('*') {
        Some((prefix, suffix)) => {
            let matched = &spec[prefix.len()..spec.len() - suffix.len()];
            target.replacen('*', matched, 1)
        }
        None => target.to_string(),
    }
}

fn read_json(rel: &str, read: &impl Fn(&str) -> Option<Vec<u8>>) -> Option<Value> {
    let bytes = read(rel)?;
    let text = String::from_utf8_lossy(&bytes);
    serde_json::from_str(&strip_jsonc(&text)).ok()
}

/// `text` without the comments and trailing commas `tsconfig.json` allows
/// (JSONC), strings left intact.
fn strip_jsonc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                out.push(c);
                while let Some(s) = chars.next() {
                    out.push(s);
                    match s {
                        '\\' => out.extend(chars.next()),
                        '"' => break,
                        _ => {}
                    }
                }
            }
            '/' if chars.peek() == Some(&'/') => while chars.next_if(|&s| s != '\n').is_some() {},
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                for s in chars.by_ref() {
                    if last == '*' && s == '/' {
                        break;
                    }
                    last = s;
                }
            }
            '}' | ']' => {
                let kept = out.trim_end().len();
                if out[..kept].ends_with(',') {
                    out.truncate(kept - 1);
                }
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imports::PathSet;

    fn tree(manifests: &[(&str, &str)], sources: &[&str]) -> (Projects, Vec<String>) {
        let files: Vec<String> = sources.iter().map(ToString::to_string).collect();
        let manifests: HashMap<String, String> = manifests
            .iter()
            .map(|(p, c)| (p.to_string(), c.to_string()))
            .collect();
        let projects = Projects::build(&files, |rel| {
            manifests.get(rel).map(|c| c.clone().into_bytes())
        });
        (projects, files)
    }

    fn resolve(
        projects: &Projects,
        files: &[String],
        spec: &str,
        importer: &str,
    ) -> Option<String> {
        projects.resolve_in(spec, importer, &PathSet::new(files))
    }

    #[test]
    fn jsonc_should_lose_comments_and_trailing_commas_but_not_strings() {
        let text = "{\n // c\n \"a\": \"//x,}\", /* b */ \"p\": [\"./*\",],\n}";
        let value: Value = serde_json::from_str(&strip_jsonc(text)).unwrap();
        assert_eq!(value["a"], "//x,}");
        assert_eq!(value["p"][0], "./*");
    }

    #[test]
    fn paths_should_resolve_against_the_config_declaring_them_or_base_url() {
        let (projects, files) = tree(
            &[
                (
                    "apps/web/tsconfig.json",
                    r#"{"extends": "../../tsconfig.base", "compilerOptions": {"paths": {"@/*": ["./src/*"]}}}"#,
                ),
                (
                    "tsconfig.base.json",
                    r#"{"compilerOptions": {"baseUrl": "libs"}}"#,
                ),
                (
                    "apps/api/tsconfig.json",
                    r#"{"compilerOptions": {"paths": {"@/*": ["./src/*"]}}}"#,
                ),
            ],
            &[
                "apps/web/src/a.ts",
                "libs/src/lib/x.ts",
                "apps/api/src/lib/x.ts",
                "apps/api/src/m.ts",
                "libs/util.ts",
            ],
        );
        // web inherits `baseUrl: libs`, so its `paths` are relative to `libs`.
        assert_eq!(
            resolve(&projects, &files, "@/lib/x", "apps/web/src/a.ts").as_deref(),
            Some("libs/src/lib/x.ts")
        );
        assert_eq!(
            resolve(&projects, &files, "util", "apps/web/src/a.ts").as_deref(),
            Some("libs/util.ts")
        );
        assert_eq!(
            resolve(&projects, &files, "@/lib/x", "apps/api/src/m.ts").as_deref(),
            Some("apps/api/src/lib/x.ts")
        );
        assert_eq!(
            resolve(&projects, &files, "react", "apps/api/src/m.ts"),
            None
        );
    }

    #[test]
    fn the_longest_pattern_prefix_should_win() {
        let (projects, files) = tree(
            &[(
                "tsconfig.json",
                r#"{"compilerOptions": {"paths": {"@/*": ["a/*"], "@/ui/*": ["b/*"], "@/x": ["c/x"]}}}"#,
            )],
            &["a/ui/k.ts", "b/k.ts", "c/x.ts", "a/x.ts", "m.ts"],
        );
        assert_eq!(
            resolve(&projects, &files, "@/ui/k", "m.ts").as_deref(),
            Some("b/k.ts")
        );
        assert_eq!(
            resolve(&projects, &files, "@/x", "m.ts").as_deref(),
            Some("c/x.ts")
        );
    }

    #[test]
    fn an_extends_cycle_should_end() {
        let (projects, files) = tree(
            &[(
                "tsconfig.json",
                r#"{"extends": "./tsconfig.json", "compilerOptions": {"baseUrl": "src"}}"#,
            )],
            &["src/a.ts", "m.ts"],
        );
        assert_eq!(
            resolve(&projects, &files, "a", "m.ts").as_deref(),
            Some("src/a.ts")
        );
    }
}
