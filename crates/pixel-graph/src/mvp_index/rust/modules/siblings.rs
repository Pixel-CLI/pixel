// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! One possible extern prelude for an incomplete workspace. Only the
//! incoming-call projection constructs this layout. A directory name
//! alone never supplies a dependency.

use super::{DepKind, Extern, HashMap, HashSet, ItemKind, MAX_BARE_ENTRIES, SourceFile, number};
use crate::mvp_index::rust::{Vis, cfg, resolve::Index};

pub(in crate::mvp_index::rust) fn package(path: &str) -> Option<(&str, String)> {
    let dir = path
        .strip_suffix("/src/lib.rs")
        .or_else(|| path.strip_suffix("/src/main.rs"))
        .or_else(|| path.strip_suffix("/main.rs"))?;
    let (parent, name) = dir.rsplit_once('/')?;
    (parent.rsplit('/').next()? == "crates").then(|| (parent, name.replace('-', "_")))
}

fn group(path: &str) -> Option<&str> {
    match path.rfind("/crates/") {
        Some(i) => Some(&path[..i + "/crates".len()]),
        None => path.starts_with("crates/").then_some("crates"),
    }
}

pub(in crate::mvp_index::rust) fn auxiliary(path: &str) -> Option<&str> {
    let parent = group(path)?;
    let (_, rel) = path[parent.len() + 1..].split_once('/')?;
    matches!(
        super::automatic_target(rel),
        Some(super::Target::Test | super::Target::Bench | super::Target::Example)
    )
    .then_some(parent)
}

pub(super) fn candidates(
    files: &[SourceFile<'_>],
    packages: &[Option<usize>],
    has_libraries: bool,
) -> Vec<usize> {
    let mut roots: Vec<_> = files
        .iter()
        .enumerate()
        .filter(|(i, f)| packages[*i].is_none() && package(f.path).is_some())
        .map(|(i, _)| i)
        .take(MAX_BARE_ENTRIES + 1)
        .collect();
    if roots.is_empty() && !has_libraries || roots.len() > MAX_BARE_ENTRIES {
        return Vec::new();
    }
    // A flat benchmark often has no child modules. Keep a separate cap
    // on extra targets without allowing more walks over shared subtrees.
    let extra: Vec<_> = files
        .iter()
        .enumerate()
        .filter(|(i, f)| packages[*i].is_none() && auxiliary(f.path).is_some())
        .map(|(i, _)| i)
        .take(MAX_BARE_ENTRIES + 1)
        .collect();
    let declares_module = |i: usize| {
        files[i]
            .facts
            .items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::Module { body: None, .. }))
    };
    let branches = extra.iter().filter(|&&i| declares_module(i)).count();
    if extra.len() <= MAX_BARE_ENTRIES && roots.len() + branches <= MAX_BARE_ENTRIES {
        // Rust Reference, "Module source filenames". A flat test
        // driver can declare another file in tests/ as a child. In
        // this proposed layout keep its explicit parents, so the file
        // does not also acquire a synthetic standalone crate. Two
        // drivers still give two instances and cannot pick a route.
        let mut children = HashSet::default();
        for &i in &extra {
            let Some((dir, _)) = files[i].path.rsplit_once('/') else {
                continue;
            };
            if !dir.ends_with("/tests") {
                continue;
            }
            for item in &files[i].facts.items {
                if item.scope == 0
                    && item.cfg.is_empty()
                    && matches!(
                        item.kind,
                        ItemKind::Module {
                            body: None,
                            path: super::ModPath::Layout
                        }
                    )
                {
                    children.insert(format!("{dir}/{}.rs", item.name));
                }
            }
        }
        roots.extend(
            extra
                .into_iter()
                .filter(|&i| !children.contains(files[i].path) || declares_module(i)),
        );
        roots.sort_unstable();
    }
    if roots.len() >= 2 || has_libraries {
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
        if !source.path.ends_with("/src/lib.rs") {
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
    // Cargo's package name can have a prefix missing from the
    // directory. Require two different public exports of real siblings
    // to show that convention. A single rename says nothing about peers.
    let mut families = HashMap::default();
    for (key, export) in &exports {
        if let Some((facade, full)) = export
            && matches!(names.get(key), Some(Some(_)))
            && !names.contains_key(&(key.0, full.clone()))
        {
            *families.entry(*facade).or_insert(0usize) += 1;
        }
    }
    let mut imports: HashMap<usize, HashSet<&str>> = HashMap::default();
    let mut aliases = Vec::new();
    let owner = |file| {
        let m = index.sole_instance(file, 0)?;
        let c = index.tree.modules[m].krate.or_else(|| {
            let parent = index.tree.literal_parent(file)?;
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
                // An unresolved alias can otherwise fall through to a
                // same-named sibling in the speculative extern prelude.
                if let Some(local) = u.local.as_deref()
                    && local != n
                    && auxiliary(index.files[root].path).is_some()
                {
                    aliases.push((root, local));
                }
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
    // A parameter may be the only mention of a dependency. Feed the
    // stated crate name to the same tentative layout as a qualified call.
    let mut typed = HashSet::default();
    for edge in index.world.edges {
        if let Some(name) = receiver_crate(edge)
            && let Some(src) = index.symbols.get(edge.src.as_str())
            && let Some(&file) = index.by_path.get(index.world.symbols[*src].file.as_str())
            && !index.files[file]
                .names
                .values()
                .any(|items| items.contains_key(&name))
            && index.files[file].globs.is_empty()
            && let Some(root) = owner(file)
        {
            typed.insert((root, name));
        }
        if let Some((name, _)) = edge.target.trim_start_matches("::").split_once("::")
            && let Some(&symbol) = index.symbols.get(edge.src.as_str())
            && let Some(&file) = index.by_path.get(index.world.symbols[symbol].file.as_str())
            && let Some(root) = owner(file)
        {
            imports.entry(root).or_default().insert(name);
        }
    }
    for (root, name) in &typed {
        imports.entry(*root).or_default().insert(name);
    }
    for (root, alias) in aliases {
        if let Some(names) = imports.get_mut(&root) {
            names.remove(alias);
        }
    }
    let mut links = Links::default();
    let mut facades = Vec::new();
    for (&src, used) in &imports {
        let Some(parent) = group(index.files[src].path) else {
            continue;
        };
        let Some(module) = index.sole_instance(src, 0) else {
            continue;
        };
        let Some(caller) = index.tree.modules[module].krate else {
            continue;
        };
        let package = index.tree.crates[caller].package;
        // A caller using both kit and kit_jobs may mean crates/jobs.
        // Only try one unambiguous prefix split. A competing name or an
        // actual kit-jobs library takes priority over this convention.
        let mut inferred = HashMap::default();
        for &candidate in used {
            let Some((prefix, suffix)) = candidate.split_once('_') else {
                continue;
            };
            if suffix.contains('_')
                || !used.contains(prefix)
                || matches!(prefix, "std" | "core" | "alloc" | "proc_macro")
                || names.contains_key(&(parent, candidate.to_owned()))
                || index.tree.libs.contains_key(prefix)
            {
                continue;
            }
            if let Some(&Some(facade)) = names.get(&(parent, prefix.to_owned()))
                && facade != src
                && families.get(&facade).is_some_and(|&n| n >= 2)
            {
                inferred
                    .entry(suffix)
                    .and_modify(|v| *v = None)
                    .or_insert(Some((facade, candidate)));
            }
        }
        for (key, &lib) in &names {
            let Some(lib) = lib else { continue };
            if parent != key.0 || src == lib {
                continue;
            }
            let mut via = None;
            let name = match exports.get(key) {
                Some(Some((facade, name))) if !names.contains_key(&(parent, name.clone())) => {
                    if *facade == src {
                        facades.push((src, lib));
                    } else {
                        via = Some(*facade);
                    }
                    name.as_str()
                }
                Some(_) => continue,
                // A local mod jobs accounts for jobs::list() even
                // when the same crate also calls kit_jobs::Job::new().
                None if let Some(&Some((facade, name))) = inferred.get(key.1.as_str())
                    && facade != lib
                    && (!used.contains(key.1.as_str())
                        || index.files[src].facts.items.iter().any(|item| {
                            item.scope == 0
                                && item.name == key.1
                                && item.cfg.is_empty()
                                && matches!(item.kind, ItemKind::Module { .. })
                        })) =>
                {
                    via = Some(facade);
                    name
                }
                None => key.1.as_str(),
            };
            if !used.contains(name)
                || matches!(name, "core" | "std" | "alloc" | "proc_macro")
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
            links.insert((src, lib), via);
        }
        // A missing root manifest can leave the libraries and their real
        // dependencies intact. Only give the loose caller the imported names.
        let mut reexports = HashMap::default();
        for &name in used {
            let Some(&[id]) = index.tree.libs.get(name).map(Vec::as_slice) else {
                continue;
            };
            let krate = &index.tree.crates[id];
            let lib = index.tree.modules[krate.root].file;
            if self::package(index.files[lib].path).is_none_or(|(dir, _)| dir != parent)
                || names.contains_key(&(parent, name.to_owned()))
                || matches!(name, "core" | "std" | "alloc" | "proc_macro")
            {
                continue;
            }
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
            links.insert((src, lib), None);
            for item in &index.files[lib].facts.items {
                if let ItemKind::ExternCrate { krate: exported } = &item.kind
                    && item.scope == 0
                    && item.vis == Vis::Public
                    && !cfg::is_false(&item.cfg)
                {
                    let mut deps = index.tree.externs_named(krate.package, exported);
                    if let Some(dep) = deps.next()
                        && dep.kind() == DepKind::Normal
                        && deps.next().is_none()
                        && let Some(target) = dep.lib()
                    {
                        let root = index.tree.crates[target as usize].root;
                        let file = index.tree.modules[root].file;
                        if self::package(index.files[file].path)
                            .is_some_and(|(dir, _)| dir == parent)
                        {
                            reexports
                                .entry(file)
                                .and_modify(|v| *v = None)
                                .or_insert(Some(lib));
                        }
                    }
                }
            }
        }
        for (target, via) in reexports {
            if via.is_some() {
                links.entry((src, target)).or_insert(via);
            }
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

// A plain receiver type such as &git::Runner can import a sibling
// without writing git:: in a call or use. Leave all actual method
// selection to the existing receiver probe in the proposed layout.
fn receiver_crate(edge: &mvp_model::Edge) -> Option<String> {
    use crate::mvp_index::rust::{Context, Form, Receiver};

    if !edge.context.starts_with("method") {
        return None;
    }
    let Context {
        form: Form::Method {
            receiver: Receiver::Type(ty),
            ..
        },
        cfg,
        ..
    } = Context::decode(&edge.context)?
    else {
        return None;
    };
    let [layer] = ty.layers.as_slice() else {
        return None;
    };
    let [name, _] = layer.path.as_slice() else {
        return None;
    };
    (!layer.dynamic && !reserved(name) && !cfg::is_false(&cfg)).then(|| name.clone())
}

fn standalone_root(index: &Index<'_>, file: usize) -> bool {
    index.sole_instance(file, 0).is_some_and(|id| {
        let module = &index.tree.modules[id];
        module.krate.is_none() && module.parent.is_none()
    })
}

fn reserved(name: &str) -> bool {
    matches!(
        name,
        "core" | "alloc" | "std" | "proc_macro" | "crate" | "self" | "super"
    )
}

// A standalone main can receive a sibling library through rustc --extern
// (Rust Reference, "Extern prelude"). Require a qualified call and one
// public function at that library root. No Cargo target, declared child,
// competing import or differently named extern can supply this hint.
fn standalone(
    index: &Index<'_>,
    file: usize,
    krate: &str,
    choices: &[(usize, usize)],
) -> Option<(usize, usize)> {
    use crate::mvp_index::rust::Leaf;
    let source = &index.files[file];
    let dir = source.path.strip_suffix("/main.rs")?;
    if !standalone_root(index, file) || reserved(krate) {
        return None;
    }
    let parent = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
    let sibling = if parent.is_empty() {
        format!("{krate}/lib.rs")
    } else {
        format!("{parent}/{krate}/lib.rs")
    };
    let lib = *index.by_path.get(sibling.as_str())?;
    if dir.rsplit('/').next()? == krate
        || index.tree.libs.contains_key(krate)
        || source.facts.uses.iter().any(|u| {
            (u.local.as_deref() == Some(krate) || u.leaf == Leaf::Glob) && !cfg::is_false(&u.cfg)
        })
        || source.facts.items.iter().any(|i| {
            i.name == krate && !cfg::is_false(&i.cfg)
                && !matches!(&i.kind, ItemKind::ExternCrate { krate: k } if k == krate && i.scope == 0 && i.cfg.is_empty())
        })
    {
        return None;
    }
    if !standalone_root(index, lib) {
        return None;
    }
    let mut found = choices.iter().filter(|(f, _)| *f == lib);
    let &(_, i) = found.next()?;
    let item = &index.files[lib].facts.items[i];
    (found.next().is_none() && item.vis == Vis::Public && item.cfg.is_empty()).then_some((lib, i))
}

/// Where the strict lookup abstained, use the fallback's file-module rule
/// only for a complete library path. A literal child can inherit the path
/// through its parent's explicit import. Neither case supplies rename edges.
pub fn function_hints(index: &Index<'_>, proven: &[Option<usize>]) -> Vec<mvp_model::CallHint> {
    use crate::mvp_index::rust::{
        Context, Form,
        resolve::{Def, Res},
    };
    use crate::resolve::RustModule;
    use mvp_model::{CallEvidence, CallHint, EdgeKind};

    let mut libraries = HashMap::default();
    for (file, source) in index.files.iter().enumerate() {
        if source.path.ends_with("/src/lib.rs")
            && let Some(key) = package(source.path)
        {
            libraries
                .entry(key)
                .and_modify(|f| *f = None)
                .or_insert(Some(file));
        }
    }
    if libraries.is_empty()
        && !index
            .files
            .iter()
            .enumerate()
            .any(|(i, f)| f.path.ends_with("/main.rs") && standalone_root(index, i))
    {
        return vec![];
    }
    let manifests: HashSet<_> = index
        .world
        .files
        .iter()
        .filter_map(|(path, _)| path.strip_suffix("/Cargo.toml"))
        .collect();
    let mut functions: HashMap<_, Vec<_>> = HashMap::default();
    let mut modules = Vec::with_capacity(index.files.len());
    for (file, source) in index.files.iter().enumerate() {
        modules.push(RustModule::new(source.path));
        for (i, item) in source.facts.items.iter().enumerate() {
            if item.kind == ItemKind::Fn && item.scope == 0 && !cfg::is_false(&item.cfg) {
                functions.entry(&item.name).or_default().push((file, i));
            }
        }
    }

    let shadowed = |file: usize, name: &str| {
        let facts = &index.files[file].facts;
        facts
            .items
            .iter()
            .any(|i| i.name == name && !cfg::is_false(&i.cfg))
            || facts
                .uses
                .iter()
                .any(|u| u.local.as_deref() == Some(name) && !cfg::is_false(&u.cfg))
    };
    index
        .world
        .edges
        .iter()
        .zip(proven)
        .filter_map(|(edge, answer)| {
            if answer.is_some()
                || edge.kind != EdgeKind::Call
                || !edge.context.starts_with("pathcall")
            {
                return None;
            }
            let Context {
                scope,
                cfg,
                form: Form::PathCall { mut path, .. },
            } = Context::decode(&edge.context)?
            else {
                return None;
            };
            let name = path.pop()?;
            let head = path.first()?;
            let choices = functions.get(&name)?;
            let src = *index.symbols.get(edge.src.as_str())?;
            let file = *index.by_path.get(index.world.symbols[src].file.as_str())?;
            if cfg::is_false(&cfg)
                || index.sole_instance(file, scope)? != index.sole_instance(file, 0)?
            {
                return None;
            }
            if path.len() == 1
                && let Some((lib, i)) = standalone(index, file, head, choices)
            {
                let dst = index.symbol(Def::Item(lib, i as u32))?;
                return Some(CallHint {
                    src: edge.src.clone(),
                    line: edge.line,
                    dst: index.world.symbols[dst].uid.clone(),
                    evidence: CallEvidence::CrateRoot(index.files[lib].path.to_owned()),
                });
            }
            if shadowed(file, head) {
                return None;
            }
            let origin = expand_parent_import(index, file, &mut path)?;
            let krate = path.first()?;
            if reserved(krate) || shadowed(origin, krate) {
                return None;
            }
            let source = index.files[origin].path;
            let group = group(source)?;
            let select = || {
                let (target, i) = modules[file].select(
                    &path.join("::"),
                    choices.iter().map(|&pair| (pair, &modules[pair.0])),
                )?;
                if modules[target].path() != path
                    || index.files[target].facts.items[i].vis != Vis::Public
                {
                    return None;
                }
                Some((target, i))
            };
            // Rust Reference, "Module source filenames". A missing
            // library driver could declare this file via pub mod.
            // Report the module path only when neither package has a
            // manifest and no library root can settle the question.
            let Some(lib) = libraries.get(&(group, krate.clone())) else {
                let [_, part] = path.as_slice() else {
                    return None;
                };
                let (_, caller) = package(source)?;
                let dir = format!("{group}/{krate}");
                let caller_dir = source.rsplit_once("/src/")?.0;
                if origin != file
                    || caller == *krate
                    || !cfg.is_empty()
                    || index.tree.libs.contains_key(krate)
                    || manifests.contains(caller_dir)
                    || manifests.contains(dir.as_str())
                    || index
                        .by_path
                        .contains_key(format!("{dir}/src/main.rs").as_str())
                    || index
                        .by_path
                        .contains_key(format!("{dir}/src/{part}/mod.rs").as_str())
                {
                    return None;
                }
                let (target, i) = select()?;
                if index.files[target].path != format!("{dir}/src/{part}.rs")
                    || !standalone_root(index, target)
                    || !index.files[target].facts.items[i].cfg.is_empty()
                {
                    return None;
                }
                let dst = index.symbol(Def::Item(target, i as u32))?;
                return Some(CallHint {
                    src: edge.src.clone(),
                    line: edge.line,
                    dst: index.world.symbols[dst].uid.clone(),
                    evidence: CallEvidence::ModulePath(path.join("::")),
                });
            };
            let lib = (*lib)?;
            let module = index.sole_instance(origin, 0)?;
            match index.extern_crate(module, krate) {
                Res::Found(Def::Module(m)) if index.tree.modules[m].file == lib => {}
                Res::Absent
                    if !index.tree.libs.contains_key(krate)
                        && index.tree.modules[module].krate.is_none() => {}
                _ => return None,
            }
            let (target, i) = select()?;
            let mut roots = vec![];
            if origin != file {
                roots.push(index.files[origin].path.to_owned());
            }
            // The same module tree that resolved strict calls must connect
            // this library to the actual definition, including each pub mod.
            let mut at = index.sole_instance(lib, 0)?;
            roots.push(index.files[lib].path.to_owned());
            for part in &path[1..] {
                let m = &index.tree.modules[at];
                let mut children = m.children.iter().filter(|(i, _)| {
                    let item = &index.files[m.file].facts.items[**i as usize];
                    &item.name == part && !cfg::is_false(&item.cfg)
                });
                let (&i, &next) = children.next()?;
                if children.next().is_some()
                    || index.files[m.file].facts.items[i as usize].vis != Vis::Public
                {
                    return None;
                }
                at = next;
                let child = &index.tree.modules[at];
                if child.scope != 0 {
                    return None;
                }
                if child.file != target {
                    roots.push(index.files[child.file].path.to_owned());
                }
            }
            if index.tree.modules[at].file != target {
                return None;
            }
            let dst = index.symbol(Def::Item(target, i as u32))?;
            Some(CallHint {
                src: edge.src.clone(),
                line: edge.line,
                dst: index.world.symbols[dst].uid.clone(),
                evidence: match roots.len() {
                    1 => CallEvidence::CrateRoot(roots.pop()?),
                    2..=4 => CallEvidence::SiblingRoots(roots),
                    _ => return None,
                },
            })
        })
        .collect()
}

/// An empty glob marks an opaque item macro. Only probable answers may look
/// past that mark. A real glob must be the one literal parent's import.
fn expand_parent_import(index: &Index<'_>, file: usize, path: &mut Vec<String>) -> Option<usize> {
    use crate::mvp_index::rust::Leaf;
    let mut origin = file;
    for u in &index.files[file].facts.uses {
        if u.leaf != Leaf::Glob || u.path.is_empty() || cfg::is_false(&u.cfg) {
            continue;
        }
        if u.scope != 0 || u.path != ["super"] || origin != file {
            return None;
        }
        origin = index.tree.literal_parent(file)?;
        let mut imports = index.files[origin]
            .facts
            .uses
            .iter()
            .filter(|imp| imp.local.as_ref() == path.first() && !cfg::is_false(&imp.cfg));
        let imp = imports.next()?;
        if imp.scope != 0
            || imp.leaf != Leaf::Name
            || imp.path.last() != path.first()
            || imports.next().is_some()
        {
            return None;
        }
        path.splice(0..1, imp.path.iter().cloned());
    }
    Some(origin)
}
