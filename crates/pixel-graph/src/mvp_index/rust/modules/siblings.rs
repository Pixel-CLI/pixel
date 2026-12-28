// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! One possible extern prelude for an incomplete workspace. Only the
//! incoming-call projection constructs this layout. A directory name
//! alone never supplies a dependency.

use super::{DepKind, Extern, HashMap, HashSet, ItemKind, MAX_BARE_ENTRIES, SourceFile, number};
use crate::mvp_index::rust::{Vis, cfg, resolve::Index};

fn package(path: &str) -> Option<(&str, String)> {
    let dir = path
        .strip_suffix("/src/lib.rs")
        .or_else(|| path.strip_suffix("/src/main.rs"))
        .or_else(|| path.strip_suffix("/main.rs"))?;
    let (parent, name) = dir.rsplit_once('/')?;
    (parent.rsplit('/').next()? == "crates").then(|| (parent, name.replace('-', "_")))
}

pub(super) fn candidates(files: &[SourceFile<'_>], packages: &[Option<usize>]) -> Vec<usize> {
    let roots: Vec<_> = files
        .iter()
        .enumerate()
        .filter(|(i, f)| packages[*i].is_none() && package(f.path).is_some())
        .map(|(i, _)| i)
        .take(MAX_BARE_ENTRIES + 1)
        .collect();
    if (2..=MAX_BARE_ENTRIES).contains(&roots.len()) {
        roots
    } else {
        Vec::new()
    }
}

/// (caller root, library root) to optional facade root.
pub type Links = HashMap<(usize, usize), Option<usize>>;

pub fn wire(index: &mut Index<'_>, roots: &[usize]) -> Links {
    let mut names = HashMap::default();
    let mut exports = HashMap::default();
    for &file in roots {
        let source = &index.files[file];
        if !source.path.ends_with("/lib.rs") {
            continue;
        }
        let Some((parent, name)) = package(source.path) else {
            continue;
        };
        // A public re-export can name a prefixed crate, for example
        // engine::jobs re-exporting engine_jobs from crates/jobs.
        for item in &source.facts.items {
            if let ItemKind::ExternCrate { krate } = &item.kind
                && item.scope == 0
                && item.vis == Vis::Public
                && !cfg::is_false(&item.cfg)
                && *krate == format!("{name}_{}", item.name)
            {
                exports
                    .entry((parent, item.name.clone()))
                    .and_modify(|v| *v = None)
                    .or_insert(Some((file, krate.clone())));
            }
        }
        names
            .entry((parent, name))
            .and_modify(|v| *v = None)
            .or_insert(Some(file));
    }
    let mut imports: HashMap<usize, HashSet<&str>> = HashMap::default();
    let parents = index.literal_parents();
    let owner = |file| {
        let m = index.sole_instance(file, 0)?;
        let c = index.tree.modules[m].krate.or_else(|| {
            let parent = (*parents.get(&file)?)?;
            index.tree.modules[index.sole_instance(parent, 0)?].krate
        })?;
        let root = index.tree.modules[index.tree.crates[c].root].file;
        roots.binary_search(&root).ok().map(|_| root)
    };
    for (file, source) in index.files.iter().enumerate() {
        let Some(root) = owner(file) else { continue };
        let set = imports.entry(root).or_default();
        for u in &source.facts.uses {
            if !cfg::is_false(&u.cfg)
                && let Some(n) = u.path.iter().find(|n| !n.is_empty())
            {
                set.insert(n.as_str());
            }
        }
        for item in &source.facts.items {
            if let ItemKind::ExternCrate { krate } = &item.kind
                && !cfg::is_false(&item.cfg)
            {
                set.insert(krate);
            }
        }
    }
    for edge in index.world.edges {
        if let Some((name, _)) = edge.target.trim_start_matches("::").split_once("::")
            && let Some(&symbol) = index.symbols.get(edge.src.as_str())
            && let Some(&file) = index.by_path.get(index.world.symbols[symbol].file.as_str())
            && let Some(root) = owner(file)
        {
            imports.entry(root).or_default().insert(name);
        }
    }
    let mut links = Links::default();
    let mut facades = Vec::new();
    for (&src, used) in &imports {
        let Some((parent, _)) = package(index.files[src].path) else {
            continue;
        };
        let Some(module) = index.sole_instance(src, 0) else {
            continue;
        };
        let Some(caller) = index.tree.modules[module].krate else {
            continue;
        };
        let package = index.tree.crates[caller].package;
        for (key, &lib) in &names {
            let Some(lib) = lib else { continue };
            if parent != key.0 || src == lib {
                continue;
            }
            let name = match exports.get(key) {
                Some(Some((facade, name))) if !names.contains_key(&(parent, name.clone())) => {
                    if *facade == src {
                        facades.push((src, lib));
                    }
                    name
                }
                Some(_) => continue,
                None => &key.1,
            };
            if !used.contains(name.as_str())
                || matches!(name.as_str(), "core" | "std" | "alloc" | "proc_macro")
                || index.tree.libs.contains_key(name)
            {
                continue;
            }
            let Some(m) = index.sole_instance(lib, 0) else {
                continue;
            };
            let Some(id) = index.tree.modules[m].krate else {
                continue;
            };
            let Some(dep) = Extern::new(DepKind::Normal, false, id as u32) else {
                continue;
            };
            let n = number(&mut index.tree.extern_names, name);
            index
                .tree
                .externs
                .entry(package)
                .or_default()
                .renamed
                .push((n, dep));
            let via = exports
                .get(key)
                .and_then(|e| e.as_ref())
                .map(|e| e.0)
                .filter(|&f| f != src);
            links.insert((src, lib), via);
        }
        if let Some(wired) = index.tree.externs.get_mut(&package) {
            wired.renamed.sort_unstable_by_key(|(name, _)| *name);
        }
    }
    for (facade, lib) in facades {
        if links.contains_key(&(facade, lib)) {
            for &src in roots {
                if links.get(&(src, facade)) == Some(&None) {
                    links.entry((src, lib)).or_insert(Some(facade));
                }
            }
        }
    }
    links
}
