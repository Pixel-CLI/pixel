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
//! 2. A local package: a `package.json` with a `name` in the repository,
//!    the only one of that name, that the importer can reach the way the
//!    package manager links it: the importer is inside the package
//!    (self-reference), a `package.json` above the importer declares the
//!    name with a `workspace:` version or a `file:`/`link:` path to the
//!    package, or the package's directory matches the `workspaces` globs
//!    of a `package.json` above both. A same-named fixture or template
//!    reached by none of these leaves the import to the registry copy.
//!    Its `exports` decide the subpaths when present (an unexported subpath
//!    stays unresolved, as in Node); otherwise `types`, `module`, `main`,
//!    then `index` name its entry, and a subpath is a file of its directory.
//!    The importer's environment picks the condition (`node`, `browser`,
//!    `types`…), which the graph does not know: targets absent from the tree
//!    are skipped, and two that exist and differ leave the import unresolved.
//!    <https://nodejs.org/api/packages.html#package-entry-points>
//!
//! Anything else (a registry package under `node_modules`, a config extended
//! from a package, an `exports` condition the repository has no file for, a
//! workspace listed only in `pnpm-workspace.yaml` and declared without
//! `workspace:`) stays unresolved, and so does every specifier of an importer whose nearest
//! `tsconfig.json` exists but cannot be read (a symlink, invalid JSON): an
//! ancestor's config may map the same alias to another app. Not read
//! either: `jsconfig.json`, and TypeScript 5.5's `${configDir}` in an
//! inherited target, which is joined as a literal path segment; both leave
//! the import unresolved, never bound to another file.
//!
//! The manifests are read as data from the working tree. Like a
//! `Gemfile.lock`, every `tsconfig*.json` and `package.json`
//! ([`is_manifest`]) is hashed into the graph's freshness signature, and an
//! update that carries one re-resolves every TS/JS import (`write_rows_in`). A config named
//! otherwise and reached through `extends` is read, but its edit takes
//! effect at the next full build.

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

/// One local package.
#[derive(Debug, Clone)]
struct Package {
    dir: String,
    exports: Option<Value>,
    /// `types`, `module`, `main`, in that order, when they are strings.
    entries: Vec<String>,
}

/// What a readable `package.json` says about which packages its subtree
/// links to.
#[derive(Debug, Default)]
struct Links {
    /// Dependency name → the package directory a `file:`/`link:` version
    /// names, or `None` for a `workspace:` version. Registry versions are
    /// left out: they link nothing of the repository by themselves.
    local: HashMap<String, Option<String>>,
    /// `workspaces` globs (the array, or yarn's `{ "packages": [...] }`).
    workspaces: Vec<String>,
}

/// The TS/JS projects of a tree: its `tsconfig.json` files and local
/// packages.
#[derive(Debug, Default)]
pub struct Projects {
    /// Directory (`""` for the root) → the config of its `tsconfig.json`,
    /// `None` when the file exists but cannot be read.
    configs: HashMap<String, Option<Config>>,
    /// Package name → every local package of that name.
    packages: HashMap<String, Vec<Package>>,
    /// Directory → the links of its readable `package.json`.
    links: HashMap<String, Links>,
}

/// True iff a change to `path` can change how TS/JS bare specifiers
/// resolve: a `tsconfig*.json` (`tsconfig.json`, `tsconfig.base.json`, …)
/// or a `package.json`.
pub fn is_manifest(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name == "package.json" || (name.starts_with("tsconfig") && name.ends_with(".json"))
}

/// The dependency fields a package manager links from.
const DEPENDENCY_FIELDS: [&str; 4] = [
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "optionalDependencies",
];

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
    /// not a regular file, or over the source size cap cannot be read: a
    /// `package.json` is then absent, a `tsconfig.json` answers nothing.
    pub fn load(root: &Path, files: &[String]) -> Self {
        Self::build(
            files,
            |rel| crate::build::read_source_file(&root.join(rel)),
            |rel| root.join(rel).symlink_metadata().is_ok(),
        )
    }

    fn build(
        files: &[String],
        read: impl Fn(&str) -> Option<Vec<u8>>,
        exists: impl Fn(&str) -> bool,
    ) -> Self {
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
            let rel = join(dir, "tsconfig.json");
            if exists(&rel) {
                let config = read_config(&rel, &read, 0).map(Partial::finish);
                projects.configs.insert(dir.to_string(), config);
            }
            let Some(manifest) = read_json(&join(dir, "package.json"), &read) else {
                continue;
            };
            projects
                .links
                .insert(dir.to_string(), links(dir, &manifest));
            if let Some(name) = manifest.get("name").and_then(Value::as_str) {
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
    /// or `None`. Only the nearest `tsconfig.json` answers: when it cannot be
    /// read, no ancestor's does in its place.
    pub fn resolve_in(
        &self,
        spec: &str,
        importer: &str,
        files: &(impl PathLookup + ?Sized),
    ) -> Option<String> {
        match ancestors(dir_of(importer)).find_map(|d| self.configs.get(d)) {
            // An unreadable nearest config may map `spec` anywhere.
            Some(None) => return None,
            Some(Some(config)) => {
                if let Some(hit) = config.resolve(spec, files) {
                    return Some(hit);
                }
            }
            None => {}
        }
        self.resolve_package(spec, importer, files)
    }

    fn resolve_package(
        &self,
        spec: &str,
        importer: &str,
        files: &(impl PathLookup + ?Sized),
    ) -> Option<String> {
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
        if !self.reaches(importer, name, &package.dir) {
            return None;
        }
        package.resolve(sub.trim_start_matches('/'), files)
    }

    /// True iff `importer` can reach the package `name` in `dir`: from inside
    /// it, through a `workspace:`/`file:`/`link:` dependency declared above
    /// the importer, or as a `workspaces` member of a manifest above both.
    fn reaches(&self, importer: &str, name: &str, dir: &str) -> bool {
        let above = |d: &str| d.is_empty() || importer.starts_with(&format!("{d}/"));
        if above(dir) {
            return true;
        }
        let declared = ancestors(dir_of(importer))
            .filter_map(|d| self.links.get(d)?.local.get(name))
            .any(|path| path.as_deref().is_none_or(|p| p == dir));
        declared
            || ancestors(dir_of(dir)).filter(|d| above(d)).any(|root| {
                let Some(links) = self.links.get(root) else {
                    return false;
                };
                let member = dir
                    .strip_prefix(root)
                    .unwrap_or(dir)
                    .trim_start_matches('/');
                let (excluded, included): (Vec<&String>, Vec<&String>) =
                    links.workspaces.iter().partition(|g| g.starts_with('!'));
                included.iter().any(|g| glob_matches(g, member))
                    && !excluded.iter().any(|g| glob_matches(&g[1..], member))
            })
    }
}

/// The links a `package.json` in `dir` declares.
fn links(dir: &str, manifest: &Value) -> Links {
    let local = DEPENDENCY_FIELDS
        .iter()
        .filter_map(|field| manifest.get(*field)?.as_object())
        .flatten()
        .filter_map(|(name, version)| {
            let version = version.as_str()?;
            let target = if version.starts_with("workspace:") {
                None
            } else {
                let path = version
                    .strip_prefix("file:")
                    .or_else(|| version.strip_prefix("link:"))?;
                Some(join(dir, path))
            };
            Some((name.clone(), target))
        })
        .collect();
    let workspaces = match manifest.get("workspaces") {
        Some(Value::Object(yarn)) => yarn.get("packages"),
        other => other,
    };
    let workspaces = workspaces
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    Links { local, workspaces }
}

/// True iff the `workspaces` glob matches the directory `path`, both
/// relative to the manifest declaring the glob: `*` stands for part of one
/// segment, `**` for any number of segments.
fn glob_matches(glob: &str, path: &str) -> bool {
    fn segments(glob: &[&str], path: &[&str]) -> bool {
        match (glob.split_first(), path.split_first()) {
            (None, None) => true,
            (Some((&"**", rest)), _) => {
                segments(rest, path) || path.split_first().is_some_and(|(_, p)| segments(glob, p))
            }
            (Some((g, rest)), Some((p, tail))) => segment(g, p) && segments(rest, tail),
            _ => false,
        }
    }
    fn segment(glob: &str, name: &str) -> bool {
        match glob.split_once('*') {
            None => glob == name,
            Some((head, tail)) => name.strip_prefix(head).is_some_and(|rest| {
                (0..=rest.len()).any(|i| rest.is_char_boundary(i) && segment(tail, &rest[i..]))
            }),
        }
    }
    let glob = glob.trim_start_matches("./").trim_end_matches('/');
    let glob: Vec<&str> = glob.split('/').filter(|s| !s.is_empty()).collect();
    let path: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    segments(&glob, &path)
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
    /// The file `sub` (`""` for the package itself) names. Every target
    /// that exists in the tree is a candidate, since the importer's
    /// environment picks the condition; two distinct ones answer `None`.
    fn resolve(&self, sub: &str, files: &(impl PathLookup + ?Sized)) -> Option<String> {
        let probe = |target: &str| probe_js(&join(&self.dir, target), files);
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
                only(
                    targets(target)
                        .into_iter()
                        .filter_map(|t| probe(&substitute(t, pattern, &key))),
                )
            }
            None if sub.is_empty() => {
                let entries: Vec<String> = self.entries.iter().filter_map(|e| probe(e)).collect();
                if entries.is_empty() {
                    probe("index")
                } else {
                    only(entries.into_iter())
                }
            }
            None => probe(sub),
        }
    }
}

/// The one distinct file among `hits`, `None` when there are none or two
/// that differ.
fn only(hits: impl Iterator<Item = String>) -> Option<String> {
    let mut hits: Vec<String> = hits.collect();
    hits.sort_unstable();
    hits.dedup();
    match <[String; 1]>::try_from(hits) {
        Ok([one]) => Some(one),
        Err(_) => None,
    }
}

/// Every target string of an `exports` value: conditions, nested
/// conditions and fallback arrays alike (`null` excludes, so yields none).
fn targets(value: &Value) -> Vec<&str> {
    match value {
        Value::String(one) => vec![one.as_str()],
        Value::Array(many) => many.iter().flat_map(targets).collect(),
        Value::Object(conditions) => conditions.values().flat_map(targets).collect(),
        _ => Vec::new(),
    }
}

fn read_json(rel: &str, read: &impl Fn(&str) -> Option<Vec<u8>>) -> Option<Value> {
    let bytes = read(rel)?;
    let text = String::from_utf8_lossy(&bytes);
    // `tsc` accepts the UTF-8 BOM Windows editors write; `serde_json` does not.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(&strip_jsonc(text)).ok()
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

    /// A manifest that exists but cannot be read (a symlink, a file over
    /// the cap).
    const UNREADABLE: &str = "<unreadable>";

    fn tree(manifests: &[(&str, &str)], sources: &[&str]) -> (Projects, Vec<String>) {
        let files: Vec<String> = sources.iter().map(ToString::to_string).collect();
        let manifests: HashMap<String, String> = manifests
            .iter()
            .map(|(p, c)| (p.to_string(), c.to_string()))
            .collect();
        let projects = Projects::build(
            &files,
            |rel| {
                manifests
                    .get(rel)
                    .filter(|c| c.as_str() != UNREADABLE)
                    .map(|c| c.clone().into_bytes())
            },
            |rel| manifests.contains_key(rel),
        );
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
                ("package.json", r#"{"workspaces": ["packages/*"]}"#),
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
            &[
                ("package.json", r#"{"workspaces": ["p"]}"#),
                (
                    "p/package.json",
                    r#"{"name": "p", "exports": "./index.ts"}"#,
                ),
            ],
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
                ("package.json", r#"{"workspaces": ["a", "b"]}"#),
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

    #[test]
    fn an_unreadable_nearest_config_should_stop_the_walk() {
        let root = (
            "tsconfig.json",
            r#"{"compilerOptions": {"paths": {"@/*": ["./admin/src/*"]}}}"#,
        );
        let sources = [
            "admin/src/lib/x.ts",
            "apps/web/src/page.ts",
            "apps/api/m.ts",
        ];
        for web in [UNREADABLE, "{ not json"] {
            let (projects, files) = tree(&[root, ("apps/web/tsconfig.json", web)], &sources);
            // The root config would bind web's alias to the admin app.
            assert_eq!(
                resolve(&projects, &files, "@/lib/x", "apps/web/src/page.ts"),
                None,
                "{web}"
            );
            // An importer without a config of its own still reaches the root's.
            assert_eq!(
                resolve(&projects, &files, "@/lib/x", "apps/api/m.ts").as_deref(),
                Some("admin/src/lib/x.ts"),
                "{web}"
            );
        }
    }

    #[test]
    fn a_config_with_a_byte_order_mark_should_be_read() {
        let (projects, files) = tree(
            &[(
                "tsconfig.json",
                "\u{feff}{\"compilerOptions\": {\"baseUrl\": \"src\"}}",
            )],
            &["src/a.ts", "m.ts"],
        );
        assert_eq!(
            resolve(&projects, &files, "a", "m.ts").as_deref(),
            Some("src/a.ts")
        );
    }

    #[test]
    fn inherited_paths_without_base_url_should_be_relative_to_the_config_declaring_them() {
        let (projects, files) = tree(
            &[
                (
                    "apps/web/tsconfig.json",
                    r#"{"extends": "../../tsconfig.base.json"}"#,
                ),
                (
                    "tsconfig.base.json",
                    r#"{"compilerOptions": {"paths": {"@shared/*": ["./packages/shared/src/*"]}}}"#,
                ),
            ],
            &[
                "packages/shared/src/util.ts",
                "apps/web/packages/shared/src/util.ts",
                "apps/web/src/a.ts",
            ],
        );
        assert_eq!(
            resolve(&projects, &files, "@shared/util", "apps/web/src/a.ts").as_deref(),
            Some("packages/shared/src/util.ts")
        );
    }

    #[test]
    fn a_later_config_of_an_extends_array_should_win() {
        let (projects, files) = tree(
            &[
                (
                    "tsconfig.json",
                    r#"{"extends": ["./first.json", "./second.json"]}"#,
                ),
                ("first.json", r#"{"compilerOptions": {"baseUrl": "x"}}"#),
                ("second.json", r#"{"compilerOptions": {"baseUrl": "y"}}"#),
            ],
            &["x/k.ts", "y/k.ts", "m.ts"],
        );
        assert_eq!(
            resolve(&projects, &files, "k", "m.ts").as_deref(),
            Some("y/k.ts")
        );
    }

    #[test]
    fn a_pattern_should_need_its_whole_prefix_and_suffix() {
        let (projects, files) = tree(
            &[(
                "tsconfig.json",
                r##"{"compilerOptions": {"paths": {"@a*b": ["./lib/x*.ts"], "ab*ba": ["./z/*"], "#lib/*.js": ["./src/*.ts"]}}}"##,
            )],
            &["lib/x.ts", "z/a.ts", "src/k.ts", "m.ts"],
        );
        // `*` may match the empty string: `@ab` is `@a` + `` + `b`.
        assert_eq!(
            resolve(&projects, &files, "@ab", "m.ts").as_deref(),
            Some("lib/x.ts")
        );
        // A suffix is part of the match and of the substitution.
        assert_eq!(
            resolve(&projects, &files, "#lib/k.js", "m.ts").as_deref(),
            Some("src/k.ts")
        );
        // Prefix and suffix may not overlap: `aba` is shorter than `ab` + `ba`.
        assert_eq!(resolve(&projects, &files, "aba", "m.ts"), None);
    }

    #[test]
    fn an_extends_chain_should_stop_after_max_extends_configs() {
        // `tsconfig.json` extends `c1.json`, which extends `c2.json`, ... The
        // config at depth `depth` alone sets `baseUrl`.
        let chain = |depth: usize| {
            let mut manifests: Vec<(String, String)> = (0..=depth)
                .map(|i| {
                    let name = if i == 0 {
                        "tsconfig.json".to_string()
                    } else {
                        format!("c{i}.json")
                    };
                    let base = if i == depth {
                        r#""baseUrl": "deep""#
                    } else {
                        ""
                    };
                    let body = format!(
                        r#"{{"extends": "./c{}.json", "compilerOptions": {{{base}}}}}"#,
                        i + 1
                    );
                    (name, body)
                })
                .collect();
            manifests.sort();
            manifests
        };
        for (depth, want) in [(MAX_EXTENDS, Some("deep/k.ts")), (MAX_EXTENDS + 1, None)] {
            let manifests = chain(depth);
            let manifests: Vec<(&str, &str)> = manifests
                .iter()
                .map(|(p, c)| (p.as_str(), c.as_str()))
                .collect();
            let (projects, files) = tree(&manifests, &["deep/k.ts", "m.ts"]);
            assert_eq!(
                resolve(&projects, &files, "k", "m.ts").as_deref(),
                want,
                "depth {depth}"
            );
        }
    }

    #[test]
    fn only_tsconfig_json_and_package_json_files_should_be_manifests() {
        for path in [
            "tsconfig.json",
            "apps/web/tsconfig.base.json",
            "tsconfig.app.json",
            "package.json",
            "packages/shared/package.json",
        ] {
            assert!(is_manifest(path), "{path}");
        }
        for path in [
            "package-lock.json",
            "packages/my-package.json",
            "apps/tsconfig.yaml",
            "mytsconfig.json",
            "tsconfig.json/x.ts",
        ] {
            assert!(!is_manifest(path), "{path}");
        }
    }

    /// `lodash` in a fixture, an app that declares the registry `lodash`, and
    /// the three ways a workspace package is linked.
    fn reachability_tree() -> (Projects, Vec<String>) {
        tree(
            &[
                (
                    "package.json",
                    r#"{"workspaces": ["packages/*", "!packages/private", "tools/**"]}"#,
                ),
                (
                    "apps/web/package.json",
                    r#"{"dependencies": {"lodash": "^4.17.0", "pnpm-lib": "workspace:*"}, "devDependencies": {"linked": "file:../../vendor/linked"}}"#,
                ),
                ("test/fixtures/lodash/package.json", r#"{"name": "lodash"}"#),
                ("packages/ui/package.json", r#"{"name": "@acme/ui"}"#),
                ("packages/private/package.json", r#"{"name": "private"}"#),
                ("tools/deep/gen/package.json", r#"{"name": "gen"}"#),
                ("libs/pnpm/package.json", r#"{"name": "pnpm-lib"}"#),
                ("vendor/linked/package.json", r#"{"name": "linked"}"#),
                ("vendor/other/package.json", r#"{"name": "other"}"#),
            ],
            &[
                "apps/web/src/m.ts",
                "test/fixtures/lodash/index.js",
                "test/fixtures/lodash/test.ts",
                "packages/ui/index.ts",
                "packages/private/index.ts",
                "tools/deep/gen/index.ts",
                "libs/pnpm/index.ts",
                "vendor/linked/index.ts",
                "vendor/other/index.ts",
                "elsewhere/n.ts",
            ],
        )
    }

    #[test]
    fn a_same_named_fixture_outside_the_workspace_should_stay_unresolved() {
        let (projects, files) = reachability_tree();
        assert_eq!(
            resolve(&projects, &files, "lodash", "apps/web/src/m.ts"),
            None
        );
        // From inside the package, its name is a self-reference.
        assert_eq!(
            resolve(&projects, &files, "lodash", "test/fixtures/lodash/test.ts").as_deref(),
            Some("test/fixtures/lodash/index.js")
        );
    }

    #[test]
    fn a_sibling_directory_sharing_the_prefix_should_not_be_inside_the_package() {
        // Only the `/` after the package directory separates `libs/ui-kit`
        // from `libs/ui`: without it, `libs/ui-kit` would read as a
        // self-reference and bind `@acme/ui` at exact with nothing linking it.
        let (projects, files) = tree(
            &[("libs/ui/package.json", r#"{"name": "@acme/ui"}"#)],
            &[
                "libs/ui/index.ts",
                "libs/ui/src/y.ts",
                "libs/ui-kit/src/x.ts",
            ],
        );
        let r = |importer| resolve(&projects, &files, "@acme/ui", importer);
        assert_eq!(r("libs/ui-kit/src/x.ts"), None);
        assert_eq!(r("libs/ui/src/y.ts").as_deref(), Some("libs/ui/index.ts"));
    }

    #[test]
    fn a_workspace_package_should_be_reached_the_way_the_package_manager_links_it() {
        let (projects, files) = reachability_tree();
        let r = |spec, importer| resolve(&projects, &files, spec, importer);
        // A `workspaces` member, declared or not.
        assert_eq!(
            r("@acme/ui", "apps/web/src/m.ts").as_deref(),
            Some("packages/ui/index.ts")
        );
        assert_eq!(
            r("@acme/ui", "elsewhere/n.ts").as_deref(),
            Some("packages/ui/index.ts")
        );
        assert_eq!(
            r("gen", "elsewhere/n.ts").as_deref(),
            Some("tools/deep/gen/index.ts")
        );
        // A negated glob takes the directory out.
        assert_eq!(r("private", "apps/web/src/m.ts"), None);
        // `workspace:` and `file:` reach only the importers below the
        // manifest declaring them.
        assert_eq!(
            r("pnpm-lib", "apps/web/src/m.ts").as_deref(),
            Some("libs/pnpm/index.ts")
        );
        assert_eq!(r("pnpm-lib", "elsewhere/n.ts"), None);
        assert_eq!(
            r("linked", "apps/web/src/m.ts").as_deref(),
            Some("vendor/linked/index.ts")
        );
        assert_eq!(r("linked", "elsewhere/n.ts"), None);
        assert_eq!(r("other", "apps/web/src/m.ts"), None);
    }

    #[test]
    fn a_file_dependency_should_reach_only_the_directory_it_names() {
        let (projects, files) = tree(
            &[
                ("package.json", r#"{"dependencies": {"x": "file:./b"}}"#),
                ("a/package.json", r#"{"name": "x"}"#),
            ],
            &["a/index.ts", "m.ts"],
        );
        assert_eq!(resolve(&projects, &files, "x", "m.ts"), None);
    }

    #[test]
    fn workspace_globs_should_match_whole_segments() {
        for (glob, path) in [
            ("packages/*", "packages/ui"),
            ("./packages/*/", "packages/ui"),
            ("packages/app-*", "packages/app-web"),
            ("tools/**", "tools/a/b"),
            ("**/pkg", "a/b/pkg"),
            ("ui", "ui"),
        ] {
            assert!(glob_matches(glob, path), "{glob} {path}");
        }
        for (glob, path) in [
            ("packages/*", "packages/ui/nested"),
            ("packages/*", "packages"),
            ("packages/app-*", "packages/lib-web"),
            ("packages/*-web", "packages/web-app"),
            ("ui", "uix"),
        ] {
            assert!(!glob_matches(glob, path), "{glob} {path}");
        }
    }

    /// A root that links every package under `p/`, plus `m.ts`.
    fn package(manifest: &str, sources: &[&str]) -> (Projects, Vec<String>) {
        let mut all = vec!["m.ts"];
        all.extend_from_slice(sources);
        tree(
            &[
                ("package.json", r#"{"workspaces": ["p"]}"#),
                ("p/package.json", manifest),
            ],
            &all,
        )
    }

    #[test]
    fn two_existing_targets_of_different_conditions_should_stay_unresolved() {
        let manifest =
            r#"{"name": "p", "exports": {"node": "./src/node.ts", "browser": "./src/browser.ts"}}"#;
        let (projects, files) = package(manifest, &["p/src/node.ts", "p/src/browser.ts"]);
        assert_eq!(resolve(&projects, &files, "p", "m.ts"), None);
        // With one of them absent from the tree, the other is the answer,
        // whatever its condition is called.
        let (projects, files) = package(manifest, &["p/src/browser.ts"]);
        assert_eq!(
            resolve(&projects, &files, "p", "m.ts").as_deref(),
            Some("p/src/browser.ts")
        );
        let (projects, files) = package(
            r#"{"name": "p", "exports": {"worker": "./w.ts"}}"#,
            &["p/w.ts"],
        );
        assert_eq!(
            resolve(&projects, &files, "p", "m.ts").as_deref(),
            Some("p/w.ts")
        );
    }

    #[test]
    fn a_fallback_array_should_skip_absent_targets() {
        let (projects, files) = package(
            r#"{"name": "p", "exports": {".": ["./dist/index.js", {"types": "./src/index.ts"}]}}"#,
            &["p/src/index.ts"],
        );
        assert_eq!(
            resolve(&projects, &files, "p", "m.ts").as_deref(),
            Some("p/src/index.ts")
        );
    }

    #[test]
    fn root_conditions_should_name_the_package_entry_only() {
        let (projects, files) = package(
            r#"{"name": "p", "exports": {"types": "./src/index.ts", "default": "./dist/index.js"}}"#,
            &["p/src/index.ts", "p/src/x.ts"],
        );
        assert_eq!(
            resolve(&projects, &files, "p", "m.ts").as_deref(),
            Some("p/src/index.ts")
        );
        assert_eq!(resolve(&projects, &files, "p/src/x", "m.ts"), None);
    }

    #[test]
    fn a_null_target_should_exclude_its_subpaths() {
        let (projects, files) = package(
            r#"{"name": "p", "exports": {"./*": "./src/*.ts", "./internal/*": null}}"#,
            &["p/src/a.ts", "p/src/internal/b.ts"],
        );
        assert_eq!(
            resolve(&projects, &files, "p/a", "m.ts").as_deref(),
            Some("p/src/a.ts")
        );
        assert_eq!(resolve(&projects, &files, "p/internal/b", "m.ts"), None);
    }

    #[test]
    fn entry_fields_naming_two_existing_files_should_stay_unresolved() {
        let (projects, files) = package(
            r#"{"name": "p", "types": "index.d.ts", "main": "index.js"}"#,
            &["p/index.d.ts", "p/index.js"],
        );
        assert_eq!(resolve(&projects, &files, "p", "m.ts"), None);
        // Two fields naming the same file are one candidate.
        let (projects, files) = package(
            r#"{"name": "p", "types": "src/index.ts", "module": "./src/index.ts", "main": "dist/index.js"}"#,
            &["p/src/index.ts", "p/index.ts"],
        );
        assert_eq!(
            resolve(&projects, &files, "p", "m.ts").as_deref(),
            Some("p/src/index.ts")
        );
    }

    #[test]
    fn index_should_answer_only_when_no_entry_field_exists() {
        let (projects, files) =
            package(r#"{"name": "p", "main": "dist/index.js"}"#, &["p/index.ts"]);
        assert_eq!(
            resolve(&projects, &files, "p", "m.ts").as_deref(),
            Some("p/index.ts")
        );
    }

    #[test]
    fn a_paths_alias_should_win_over_a_local_package_of_the_same_name() {
        let (projects, files) = tree(
            &[
                ("package.json", r#"{"workspaces": ["packages/*"]}"#),
                (
                    "packages/shared/package.json",
                    r#"{"name": "@acme/shared"}"#,
                ),
                (
                    "tsconfig.json",
                    r#"{"compilerOptions": {"paths": {"@acme/shared": ["./vendor/shared.ts"]}}}"#,
                ),
            ],
            &["packages/shared/index.ts", "vendor/shared.ts", "m.ts"],
        );
        assert_eq!(
            resolve(&projects, &files, "@acme/shared", "m.ts").as_deref(),
            Some("vendor/shared.ts")
        );
    }
}
