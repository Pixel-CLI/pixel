// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Follow removed call sites to surviving functions, including outside the diff.
//! A witness is sufficient to establish prior use. A positive result only
//! describes the indexed graph, never the safety of removing a public API.

use super::{BaseBlobs, BoxError, FileDiff, overlaps};
use crate::concept::is_test_path;
use crate::extract::FileExtraction;
use crate::imports::{PathSet, resolve_import_in};
use crate::store::{GraphStore, SymbolKind};
use std::collections::{BTreeMap, BTreeSet};

/// Bound the extra lookups on a large removal and the unpaged advisory list.
const MAX_CANDIDATES: usize = 500;
const MAX_RESULTS: usize = 20;

struct Site {
    import: Option<String>,
    name: String,
    path: String,
    line: u32,
}

#[derive(Default)]
pub(super) struct Candidates {
    sites: Vec<Site>,
    old_uids: BTreeSet<String>,
    capped: bool,
}

impl Candidates {
    pub(super) fn record(&mut self, fd: &FileDiff, old: &FileExtraction, uids: &[String]) {
        self.old_uids.extend(uids.iter().cloned());
        for call in &old.calls {
            let line = call.site_line;
            if call.receiver.is_some() || !overlaps(&fd.old_ranges, line, line) {
                continue;
            }
            if self.sites.len() >= MAX_CANDIDATES {
                self.capped = true;
                break;
            }
            let name = &call.callee_name;
            let mut bindings = old
                .imports
                .iter()
                .filter(|i| i.scope.is_empty() || overlaps(&i.scope, line, line))
                .flat_map(|i| i.bindings.iter().map(move |b| (&i.path, b)))
                .filter(|(_, b)| b.local == *name);
            let mut locals = old.symbols.iter().filter(|s| s.name == *name);
            let (import, source) = match (locals.next(), bindings.next()) {
                (Some(local), None)
                    if locals.next().is_none() && local.kind == SymbolKind::Function =>
                {
                    (None, name)
                }
                (None, Some((spec, binding))) if bindings.next().is_none() => {
                    (Some(spec.to_owned()), &binding.source)
                }
                _ => continue,
            };
            self.sites.push(Site {
                import,
                name: source.to_owned(),
                path: fd.old_path.to_owned(),
                line,
            });
        }
    }

    pub(super) fn finish(
        self,
        store: &GraphStore,
        blobs: &BaseBlobs<'_>,
        files: &[FileDiff],
    ) -> Result<(Vec<super::LostUse>, bool), BoxError> {
        if self.sites.is_empty() {
            return Ok((vec![], false));
        }
        let paths = match blobs.base {
            Some(base) => blobs.runner.ls_tree(base),
            None => blobs.runner.ls_files_or_err()?,
        };
        let lookup = PathSet::new(&paths);
        let changed: BTreeSet<_> = files.iter().map(|f| f.path.as_str()).collect();
        let mut previous = BTreeMap::<_, BTreeSet<_>>::new();
        for Site {
            import,
            name,
            path,
            line,
        } in self.sites
        {
            let file = if let Some(target) = import {
                let Some(file) = resolve_import_in(
                    &target,
                    &path,
                    &lookup,
                    &Default::default(),
                    &Default::default(),
                ) else {
                    continue;
                };
                file
            } else {
                path.to_owned()
            };
            // Prefer a production witness when both production and tests disappeared.
            previous
                .entry((file, name))
                .or_default()
                .insert((is_test_path(&path), path, line));
        }
        let mut out = Vec::new();
        for ((file, name), witnesses) in previous {
            let rows = store.symbols_by_name(&name, None, 2)?;
            let [symbol] = rows.as_slice() else { continue };
            if symbol.kind != SymbolKind::Function
                || store
                    .file_by_path(&file)?
                    .is_none_or(|f| f.id != symbol.file_id)
                || (changed.contains(file.as_str()) && !self.old_uids.contains(&symbol.uid))
                || store.envelope_for_name(&name)?.lower_bound
            {
                continue;
            }
            let mut users = store.conn().prepare_cached(
                "SELECT DISTINCT f.path FROM edges e JOIN symbols s ON s.id=e.src_id
                 JOIN files f ON f.id=s.file_id WHERE e.dst_id=?1
                 AND e.kind IN ('calls','references') ORDER BY f.path",
            )?;
            let mut rows = users.query([symbol.id])?;
            let mut test = None;
            let mut retained = false;
            while let Some(row) = rows.next()? {
                let path: String = row.get(0)?;
                if !is_test_path(&path) {
                    retained = true;
                    break;
                }
                test.get_or_insert(path);
            }
            let (was_test, previous_file, previous_line) = witnesses
                .into_iter()
                .next()
                .expect("each candidate has a witness");
            if retained || (was_test && test.is_some()) {
                continue;
            }
            if out.len() == MAX_RESULTS {
                return Ok((out, true));
            }
            out.push(super::LostUse {
                uid: symbol.uid.to_owned(),
                file,
                line: symbol.start_line,
                previous_file,
                previous_line,
                remaining_test: test,
            });
        }
        Ok((out, self.capped))
    }
}
