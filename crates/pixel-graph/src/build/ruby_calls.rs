// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Dispatch each unambiguous Ruby call once. A proof names a line, not
//! a byte, so neither side may have another call of that name there.
//! The ordinary merge still handles mixed groups and multiline pairings.

use super::staging;
use crate::mvp_adapter::ruby::{self, MvpSite, Scope, Target};
use crate::resolve::PendingCall;
use crate::store::{EdgeKind, ExecCached, GraphStore, StoreError, Tier};
use rusqlite::params;
use rustc_hash::FxHashMap as HashMap;

/// (file, line, call name) to the sole indexed site and graph target.
type Proofs<'a> = HashMap<(i64, u32, &'a str), (usize, i64)>;

fn proofs(sites: &[MvpSite]) -> Proofs<'_> {
    // Keep only mapped calls in memory. An abstention or an external
    // target sharing the key also disqualifies a proof.
    let mut targets = HashMap::default();
    let calls = sites
        .iter()
        .enumerate()
        .filter(|(_, s)| s.kind == EdgeKind::Calls);
    for (at, site) in calls.clone() {
        if let Target::Resolved(Some(id)) = site.target {
            targets.insert((site.file_id, site.line, site.name.as_str()), (at, id));
        }
    }
    for (at, site) in calls {
        let key = (site.file_id, site.line, site.name.as_str());
        if targets.get(&key).is_some_and(|(other, _)| *other != at) {
            targets.remove(&key);
        }
    }
    targets
}

/// Take a staged call only when the index names one graph symbol for
/// exactly that site. Count across all batches, including top-level calls.
pub(super) fn claim(store: &GraphStore, sites: &[MvpSite]) -> Result<(), StoreError> {
    dispatch(store, &proofs(sites))
}

fn dispatch(store: &GraphStore, targets: &Proofs<'_>) -> Result<(), StoreError> {
    if targets.is_empty() {
        return Ok(());
    }
    let conn = store.conn();
    let mut selected = HashMap::default();
    {
        let mut stmt = conn.prepare(
            "SELECT id, file_id, site_line, name FROM pending_calls
             WHERE file_id IN (SELECT id FROM files WHERE lang = 'ruby')",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name = row.get_ref(3)?.as_str().map_err(rusqlite::Error::from)?;
            let key = (row.get(1)?, row.get(2)?, ruby::call_name(name));
            if let Some(&(at, dst)) = targets.get(&key) {
                let id: i64 = row.get(0)?;
                selected
                    .entry(at)
                    .and_modify(|s| *s = None)
                    .or_insert(Some((id, dst)));
            }
        }
    }
    let mut chosen: Vec<_> = selected.into_values().flatten().collect();
    chosen.sort_unstable();
    for (id, dst) in chosen {
        if conn.exec_cached(
            "INSERT INTO edges (src_id, dst_id, kind, tier, site_line, receiver, callee, site_byte)
             SELECT enclosing_symbol_id, ?2, 'calls', 'exact', site_line, receiver, name, site_byte
             FROM pending_calls WHERE id=?1 AND enclosing_symbol_id IS NOT NULL",
            params![id, dst],
        )? != 0
        {
            conn.exec_cached("DELETE FROM pending_calls WHERE id=?1", [id])?;
        }
    }
    Ok(())
}

/// A change elsewhere can revoke a proof without changing the caller or
/// its native inputs. Replay the original sites of the affected files
/// against this generation. A missing generation invalidates every file.
pub(crate) fn resume(
    store: &GraphStore,
    scope: Scope<'_>,
    sites: &[MvpSite],
) -> Result<(), super::BoxErr> {
    let conn = store.conn();
    let targets = proofs(sites);
    for row in ruby::v1_rows_in(store, scope)? {
        if row.kind != EdgeKind::Calls {
            continue;
        }
        // Only exact calls can hold a direct proof from a previous
        // generation. Include every position at a newly proved key so
        // that two same-name calls cannot masquerade as a single site.
        if !row.edge.as_ref().is_some_and(|e| e.tier == Tier::Exact)
            && !targets.contains_key(&(row.file_id, row.line, row.name.as_str()))
        {
            continue;
        }
        let delete = if row.edge.is_some() {
            "DELETE FROM edges WHERE id=?1"
        } else {
            "DELETE FROM unresolved_calls WHERE id=?1"
        };
        conn.exec_cached(delete, [row.id])?;
        staging::stage_call(
            store,
            row.file_id,
            &PendingCall {
                callee_name: row.callee,
                enclosing_symbol_id: row.enclosing,
                site_line: row.line,
                site_byte: row.site_byte,
                receiver: row.receiver,
            },
        )?;
    }
    dispatch(store, &targets)?;
    if conn.prepare("SELECT 1 FROM pending_calls")?.exists([])? {
        staging::resolve_staged(store, staging::RESOLVE_LIMITS, false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_only_proof_should_never_choose_between_two_call_positions() {
        let store = GraphStore::open_in_memory().unwrap();
        let db = store.conn();
        db.execute_batch(
            "INSERT INTO files(id,path,blob_oid,lang) VALUES (1,'a.rb','oid','ruby');
             INSERT INTO symbols(id,uid,file_id,name,qualified,kind,start_line,end_line) VALUES
               (1,'a.rb#a',1,'a','A#a','method',1,7),(2,'a.rb#b',1,'b','A#b','method',8,9);
             INSERT INTO pending_calls(file_id,name,enclosing_symbol_id,site_line,receiver,site_byte) VALUES
               (1,'b',1,2,'self',18),(1,'b',1,2,'other',27),
               (1,'b',1,3,'self',35),(1,'b',1,4,'self',43),
               (1,'b',NULL,10,NULL,90);",
        ).unwrap();
        let site = |line, target| MvpSite {
            file_id: 1,
            kind: EdgeKind::Calls,
            line,
            name: "b".into(),
            receiver: None,
            callee: "b".into(),
            target,
        };
        let proved = Target::Resolved(Some(2));
        claim(
            &store,
            &[
                site(2, proved),
                site(3, Target::Abstains),
                site(3, proved),
                site(4, proved),
                site(10, proved),
            ],
        )
        .unwrap();
        // Line 2 has two possible edit locations, line 3 has mixed
        // evidence, and line 10 has no caller to hang an edge on.
        let bytes = |sql: &str| {
            db.prepare(sql)
                .unwrap()
                .query_map([], |r| r.get::<_, i64>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            bytes("SELECT site_byte FROM pending_calls ORDER BY site_byte"),
            [18, 27, 35, 90]
        );
        assert_eq!(
            bytes(
                "SELECT site_byte FROM edges WHERE src_id=1 AND dst_id=2 AND tier='exact' AND receiver='self' AND callee='b'"
            ),
            [43]
        );
    }
}
