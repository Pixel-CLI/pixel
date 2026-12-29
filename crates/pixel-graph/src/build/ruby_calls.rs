// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Dispatch each unambiguous Ruby call once. A proof names a line, not
//! a byte, so neither side may have another call of that name there.
//! Mixed groups stay with the ordinary merge.

use super::staging;
use crate::mvp_adapter::ruby::{self, MvpSite, Scope, Target};
use crate::resolve::PendingCall;
use crate::store::{EdgeKind, ExecCached, GraphStore, StoreError, Tier};
use rusqlite::params;
use rustc_hash::FxHashMap as HashMap;

/// A bucket is local to one file and name. Include the abstentions as
/// well as the proved occurrences in a bucket, or a call on an earlier
/// line could take a later call's proof.
type Names<'a> = HashMap<(i64, &'a str), &'a str>;

fn names(sites: &[MvpSite]) -> Names<'_> {
    sites
        .iter()
        .filter(|s| s.kind == EdgeKind::Calls && matches!(s.target, Target::Resolved(_)))
        .map(|s| ((s.file_id, s.name.as_str()), s.name.as_str()))
        .collect()
}

#[derive(Clone, Copy)]
struct Staged {
    id: Option<i64>,
    owner: Option<i64>,
}

/// Count across all batches. A duplicate key participates in pairing
/// but cannot choose an edit position.
pub(super) fn claim(
    store: &GraphStore,
    sites: &[MvpSite],
    enclosing: impl Fn(i64, u32) -> Option<i64>,
) -> Result<(), StoreError> {
    dispatch(store, sites, &names(sites), enclosing)
}

fn dispatch(
    store: &GraphStore,
    sites: &[MvpSite],
    wanted: &Names<'_>,
    enclosing: impl Fn(i64, u32) -> Option<i64>,
) -> Result<(), StoreError> {
    if wanted.is_empty() {
        return Ok(());
    }
    let mut indexed = HashMap::default();
    for site in sites {
        if site.kind == EdgeKind::Calls && wanted.contains_key(&(site.file_id, site.name.as_str()))
        {
            let key = ruby::key_of(site.kind, site.file_id, site.line, &site.name);
            indexed
                .entry(key)
                .and_modify(|t| *t = Target::Abstains)
                .or_insert(site.target);
        }
    }
    let conn = store.conn();
    let mut staged = HashMap::default();
    {
        let mut stmt = conn.prepare(
            "SELECT id, file_id, site_line, name, enclosing_symbol_id FROM pending_calls
             WHERE file_id IN (SELECT id FROM files WHERE lang = 'ruby')",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let file = row.get(1)?;
            let name = row.get_ref(3)?.as_str().map_err(rusqlite::Error::from)?;
            if let Some(&name) = wanted.get(&(file, ruby::call_name(name))) {
                let key = ruby::key_of(EdgeKind::Calls, file, row.get(2)?, name);
                let owner = row.get(4)?;
                staged
                    .entry(key)
                    .and_modify(|call: &mut Staged| {
                        call.id = None;
                        if call.owner != owner {
                            call.owner = None;
                        }
                    })
                    .or_insert(Staged {
                        id: Some(row.get(0)?),
                        owner,
                    });
            }
        }
    }
    let pairs = ruby::pair_sites(&staged, &indexed, |call| call.owner, enclosing);
    let mut chosen = Vec::new();
    for (ours, theirs) in pairs {
        if let (
            Staged {
                id: Some(id),
                owner: Some(_),
            },
            Target::Resolved(target),
        ) = (staged[&ours], indexed[&theirs])
        {
            chosen.push((id, target));
        }
    }
    chosen.sort_unstable();
    for (id, dst) in chosen {
        if let Some(dst) = dst {
            conn.exec_cached(
                "INSERT INTO edges (src_id, dst_id, kind, tier, site_line, receiver, callee, site_byte)
                 SELECT enclosing_symbol_id, ?2, 'calls', 'exact', site_line, receiver, name, site_byte
                 FROM pending_calls WHERE id=?1", params![id,dst],
            )?;
        } else {
            // The index proves a target absent from this graph. Keep the
            // original site in the impact lower bound without guessing.
            conn.exec_cached(
                "INSERT INTO unresolved_calls (file_id, name, enclosing_symbol_id, site_line, receiver, kind, site_byte)
                 SELECT file_id, name, enclosing_symbol_id, site_line, receiver, 'calls', site_byte
                 FROM pending_calls WHERE id=?1", [id],
            )?;
        }
        conn.exec_cached("DELETE FROM pending_calls WHERE id=?1", [id])?;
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
    enclosing: impl Fn(i64, u32) -> Option<i64>,
) -> Result<(), super::BoxErr> {
    let conn = store.conn();
    let wanted = names(sites);
    for row in ruby::v1_rows_in(store, scope)? {
        if row.kind != EdgeKind::Calls {
            continue;
        }
        // A direct proof may have left an exact edge or an unresolved
        // site. Replay both on withdrawal. Include every candidate in a
        // newly proved bucket to preserve the same line pairing.
        if row.edge.as_ref().is_some_and(|e| e.tier == Tier::Probable)
            && !wanted.contains_key(&(row.file_id, row.name.as_str()))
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
    dispatch(store, sites, &wanted, enclosing)?;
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
               (1,'b',1,5,'self',51),(1,'b',1,6,'self',59),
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
                site(7, proved),
                site(10, proved),
            ],
            |_, _| Some(1),
        )
        .unwrap();
        // Line 2 has two possible edit locations, line 3 has mixed
        // evidence, and line 10 has no caller to hang an edge on.
        // After exact matches, neither line 5 nor 6 can claim the
        // single proof on line 7. Guessing would change the wrong byte.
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
            [18, 27, 35, 51, 59, 90]
        );
        assert_eq!(
            bytes(
                "SELECT site_byte FROM edges WHERE src_id=1 AND dst_id=2 AND tier='exact' AND receiver='self' AND callee='b'"
            ),
            [43]
        );
    }
}
