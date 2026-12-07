// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! TS/JS bare specifiers the repository answers itself.
//!
//! A relative specifier (`./x`) is resolved by `resolve_js`; a bare one
//! (`@/lib/x`, `@acme/shared/server`) is either an alias of the importer's
//! project or a package. Two kinds are modelled, in the order TypeScript
//! tries them:
//!
//! 1. `compilerOptions.paths`, then `compilerOptions.baseUrl`, of the
//!    nearest `tsconfig.json` above the importer, following its relative
//!    `extends`. A path-like option is relative to the config declaring it;
//!    `paths` targets are relative to `baseUrl` when one is set, else to the
//!    config declaring `paths`. The longest matching pattern prefix wins and
//!    its targets are tried in order.
//!    <https://www.typescriptlang.org/tsconfig/#paths>
//! 2. A local package: a `package.json` with a `name` in the repository. Its
//!    `exports` decide the subpaths when present (an unexported subpath stays
//!    unresolved, as in Node); otherwise `types`, `module`, `main`, then
//!    `index` name its entry, and a subpath is a file of its directory.
//!    <https://nodejs.org/api/packages.html#package-entry-points>
//!
//! Anything else (a registry package under `node_modules`, a config extended
//! from a package, an `exports` condition the repository has no file for)
//! stays unresolved. The manifests are read as data from the working tree;
//! the graph stores no JSON, so an edit to one takes effect at the next full
//! build, as a `Gemfile.lock` edit does.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use serde_json::{Map, Value};
use std::path::Path;

use super::{PathLookup, normalize, probe_js};
use crate::extract::lang_of;

/// How deep an `extends` chain is followed: a guard against cycles.
const MAX_EXTENDS: usize = 8;

/// The `exports` conditions tried first, in this order; the others follow
/// in key order. `types` first: in a repository it usually names the source.
const CONDITIONS: [&str; 7] = [
    "types", "import", "module", "default", "require", "node", "browser",
];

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

/// One local package.
#[derive(Debug, Clone)]
struct Package {
    dir: String,
    exports: Option<Value>,
    /// `types`, `module`, `main`, in that order, when they are strings.
    entries: Vec<String>,
}

/// The TS/JS projects of a tree: its `tsconfig.json` files and local
/// packages.
#[derive(Debug, Default)]
pub struct Projects {
    /// Directory (`""` for the root) → the config of its `tsconfig.json`.
    configs: HashMap<String, Config>,
    /// Package name → every local package of that name.
    packages: HashMap<String, Vec<Package>>,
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
    /// `tsconfig.json` and `package.json` in their directories and the
    /// directories above them, under `root`. A manifest that is a symlink,
    /// not a regular file, or over the source size cap is read as absent.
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
            if let Some(manifest) = read_json(&join(dir, "package.json"), &read)
                && let Some(name) = manifest.get("name").and_then(Value::as_str)
            {
                let entries = ["types", "module", "main"]
                    .iter()
                    .filter_map(|k| manifest.get(*k).and_then(Value::as_str))
                    .map(str::to_string)
                    .collect();
                projects
                    .packages
                    .entry(name.to_string())
                    .or_default()
                    .push(Package {
                        dir: dir.to_string(),
                        exports: manifest.get("exports").cloned(),
                        entries,
                    });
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
        if let Some(config) = ancestors(dir_of(importer)).find_map(|d| self.configs.get(d))
            && let Some(hit) = config.resolve(spec, files)
        {
            return Some(hit);
        }
        self.resolve_package(spec, files)
    }

    fn resolve_package(&self, spec: &str, files: &(impl PathLookup + ?Sized)) -> Option<String> {
        let mut segments = spec.splitn(if spec.starts_with('@') { 3 } else { 2 }, '/');
        let name_len = if spec.starts_with('@') {
            segments.next()?.len() + 1 + segments.next()?.len()
        } else {
            segments.next()?.len()
        };
        let (name, sub) = spec.split_at(name_len);
        // Two local packages of one name: which one the importer links to
        // depends on the package manager, not on the manifests.
        let [package] = self.packages.get(name)?.as_slice() else {
            return None;
        };
        package.resolve(sub.trim_start_matches('/'), files)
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

impl Package {
    fn resolve(&self, sub: &str, files: &(impl PathLookup + ?Sized)) -> Option<String> {
        match &self.exports {
            Some(exports) => {
                let key = if sub.is_empty() {
                    ".".to_string()
                } else {
                    format!("./{sub}")
                };
                let subpaths = match exports {
                    Value::Object(map) if map.keys().any(|k| k.starts_with('.')) => map.clone(),
                    // A string, an array or a conditions object: the `.`
                    // entry alone.
                    other => Map::from_iter([(".".to_string(), other.clone())]),
                };
                let (pattern, target) = best_pattern(subpaths.iter(), &key)?;
                targets(target)
                    .into_iter()
                    .find_map(|t| probe_js(&join(&self.dir, &substitute(t, pattern, &key)), files))
            }
            None if sub.is_empty() => self
                .entries
                .iter()
                .map(String::as_str)
                .chain(["index"])
                .find_map(|entry| probe_js(&join(&self.dir, entry), files)),
            None => probe_js(&join(&self.dir, sub), files),
        }
    }
}

/// The target strings of an `exports` value, preferred first.
fn targets(value: &Value) -> Vec<&str> {
    match value {
        Value::String(one) => vec![one.as_str()],
        Value::Array(many) => many.iter().flat_map(targets).collect(),
        Value::Object(conditions) => {
            let known = CONDITIONS.iter().filter_map(|c| conditions.get(*c));
            let other = conditions
                .iter()
                .filter(|(k, _)| !CONDITIONS.contains(&k.as_str()))
                .map(|(_, v)| v);
            known.chain(other).flat_map(targets).collect()
        }
        _ => Vec::new(),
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
    fn a_local_package_should_resolve_through_its_exports_only() {
        let (projects, files) = tree(
            &[
                (
                    "packages/shared/package.json",
                    r#"{"name": "@acme/shared", "exports": {".": "./src/index.ts", "./server": {"types": "./src/server/index.ts", "default": "./dist/server.js"}, "./*": "./src/*"}}"#,
                ),
                (
                    "packages/old/package.json",
                    r#"{"name": "old", "main": "lib/main.js"}"#,
                ),
            ],
            &[
                "packages/shared/src/index.ts",
                "packages/shared/src/server/index.ts",
                "packages/shared/src/ui/b.tsx",
                "packages/old/lib/main.js",
                "packages/old/lib/z.js",
                "app/m.ts",
            ],
        );
        let r = |spec| resolve(&projects, &files, spec, "app/m.ts");
        assert_eq!(
            r("@acme/shared").as_deref(),
            Some("packages/shared/src/index.ts")
        );
        assert_eq!(
            r("@acme/shared/server").as_deref(),
            Some("packages/shared/src/server/index.ts")
        );
        assert_eq!(
            r("@acme/shared/ui/b").as_deref(),
            Some("packages/shared/src/ui/b.tsx")
        );
        assert_eq!(r("old").as_deref(), Some("packages/old/lib/main.js"));
        assert_eq!(r("old/lib/z").as_deref(), Some("packages/old/lib/z.js"));
        assert_eq!(r("@acme/other"), None);
    }

    #[test]
    fn exports_without_the_subpath_should_hide_the_file() {
        let (projects, files) = tree(
            &[(
                "p/package.json",
                r#"{"name": "p", "exports": "./index.ts"}"#,
            )],
            &["p/index.ts", "p/hidden.ts", "m.ts"],
        );
        assert_eq!(
            resolve(&projects, &files, "p", "m.ts").as_deref(),
            Some("p/index.ts")
        );
        assert_eq!(resolve(&projects, &files, "p/hidden", "m.ts"), None);
    }

    #[test]
    fn two_local_packages_of_one_name_should_stay_unresolved() {
        let (projects, files) = tree(
            &[
                ("a/package.json", r#"{"name": "dup"}"#),
                ("b/package.json", r#"{"name": "dup"}"#),
            ],
            &["a/index.ts", "b/index.ts", "m.ts"],
        );
        assert_eq!(resolve(&projects, &files, "dup", "m.ts"), None);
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
