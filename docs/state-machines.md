# Runtime state machines

The [December audit](https://github.com/Pixel-CLI/pixel/issues/1573) compares
`c6bd63e1` with `80ec811f` on 2026-12-14. The
[November audit](https://github.com/Pixel-CLI/pixel/issues/1388) started at
`7c9f8063` on 2026-11-08. The numbered tables describe the contract after
the December repairs. A state may span an enum, an on-disk record and a
live process. Source inspection alone cannot prove all interleavings.

## December findings and disposition

P1 covers history, commit intent and remote publication. P2 covers a lost
update, a stranded task or skipped evidence. The first five counterexamples
are reachable at the December baseline even with the November fixes in place.

| Impact and issue | Baseline execution | Required invariant and evidence on main |
| --- | --- | --- |
| P1 [#1574](https://github.com/Pixel-CLI/pixel/issues/1574) | A new tip arrives during squash. A failed commit rewinds it or reports a failed rollback as success. | §6 compares the named ref against its expected value. [#1581](https://github.com/Pixel-CLI/pixel/pull/1581) `7170e1ca`, `live_squash` |
| P1 [#1575](https://github.com/Pixel-CLI/pixel/issues/1575) | Amend changes after Started or a comma in one filename aliases two paths on replay. | §3 requires the same structured intent on both paths. [#1580](https://github.com/Pixel-CLI/pixel/pull/1580) `20bc9881`, `publish_identity` |
| P1 [#1576](https://github.com/Pixel-CLI/pixel/issues/1576) | Moving a branch after recording push intent changes the object sent. A same-named tag can mislead confirmation. | §4 binds dispatch and confirmation to one plan. [#1582](https://github.com/Pixel-CLI/pixel/pull/1582) `9ce42ad8` and [#1583](https://github.com/Pixel-CLI/pixel/pull/1583) `f2e355d0`, `pinned_push` |
| P2 [#1577](https://github.com/Pixel-CLI/pixel/issues/1577) | A second command consumes the pending verification ID or cancellation replaces a terminal outcome. | §7 reserves the ID through finalization and preserves terminal outcomes. [#1584](https://github.com/Pixel-CLI/pixel/pull/1584) `3aa4125b`, `pending_verification` and `completion_requires_actual` |
| P2 [#1578](https://github.com/Pixel-CLI/pixel/issues/1578) | A page of 200 certifies ID 201, or a concurrent insertion advances the watermark after the read. | §11 binds the cursor to delivery or one snapshot. [#1585](https://github.com/Pixel-CLI/pixel/pull/1585) `a3fb2064`, `error_pages_should_never_skip` and `snapshot_should_leave` |
| P2 [#1595](https://github.com/Pixel-CLI/pixel/issues/1595) | Two workspace writers load the same membership. The last rename can discard an acknowledged add. | §14 serializes registry mutation from read through replacement. See `waiting_writers_observe`. |

### Coverage against the [crate map](../ARCHITECTURE.md#crates)

| Workspace owners | State and authority |
| --- | --- |
| `pixel-cli`, `pixel-git`, `pixel-ops` | §§1–6 cover shared Git and machine-local recovery. §§12–14 cover CLI installation, delivery and registration. |
| `pixel-task`, `pixel-session` | §§7 and 11 distinguish task revisions, run ownership and error IDs. |
| `pixel-daemon`, `pixel-index`, `pixel-graph`, `mvp-store` | §§8–10 distinguish writer queues, published snapshots and the independent adapter generation. |
| `pixel-recall`, `pixel-facts`, `pixel-actionlog` | §§10–11 and 13 cover vector caches, durable ingest progress and best-effort usage logs. |
| `pixel-setup`, `pixel-plugin` | §12 covers installation, restoration and digest-bound trust. |
| `pixel-proto`, `pixel-rank`, `pixel-context`, `mvp-model` | Request, result, score, rendering and model values pass through these libraries. The caller owns persistence and retry. |
| `pixel-bench`, `pixel-release` | Evaluation and release validation are outside the installed request lifecycle. External plugins, CI, pr-swarm and host internals have independent lifecycles. |

## November findings, repaired before the December baseline

| ID / impact | Reachable baseline execution and violated invariant | Fix group / status |
| --- | --- | --- |
| M1 / P1: live index/history rollback | Publish A pauses at `journal:index_staged`; duplicate A reads Resume outside the lock and `restore_snapshot` overwrites A's staged index. Rewrite's `RefUpdateStarted` resume likewise resets HEAD without a lock. | [#1389](https://github.com/Pixel-CLI/pixel/issues/1389), implemented; validation below |
| M2 / P1: two lock owners | Two contenders read one dead `owner.json`; A removes/recreates the directory, then B's stale decision removes A's live directory. `try_recover_stale` has no atomic claim. | #1389, implemented; validation below |
| M3 / P1: recovery targets wrong index/history | Linked worktree `.git` is a file; `index_path` nevertheless appends `index`. Capture treats its read error as absence. Separately, a retry after another commit/stage/checkout blindly restores the old index and current HEAD. | [#1390](https://github.com/Pixel-CLI/pixel/issues/1390), snapshot fix implemented; validation below |
| M8 / P1: rewrite recovery erases later history | After a crash at `reset:done`, a later commit or checkout is followed by retry; unconditional `reset --soft old_head` rewinds the new current branch. | #1390, implemented; validation below |
| M4 / P2: retry changes completed operation | At `CommitObserved`, retry reads today's HEAD and reports it as the original commit; `push=true` becomes `pushed=false`. At Started with a snapshot, first recovery deletes it; second retry sees no snapshot and executes again. | #1390, implemented; validation below |
| M5 / P2: wrong ownership domain on retry | `push_with_state` Started resume uses global `state_root()` for its lock, while the journal remains under the supplied root. All journaled operations read admission before locking, permitting a stale phase decision. | #1389, implemented; validation below |
| M6 / P2: half-created branch | `git branch new target` succeeds, checkout rejects overlapping dirty changes, retry encounters `REF_EXISTS`; a crash after successful checkout also leaves an unrecognized applied effect. | [#1391](https://github.com/Pixel-CLI/pixel/issues/1391), implemented; validation below |
| M7 / P2: applied fast-forward cannot resume | Process exits after successful merge but before terminal journal write; HEAD is target, yet retry requires the old expected HEAD and returns `STALE_STATE`. | #1391, implemented; validation below |

The M identifiers below refer only to these November findings. Their original
regression runs and limits appear at the end of this inventory.

## 1. Repository ownership (implicit)

A persistent `locks/<hash>.guard` kernel lock now owns the directory protocol;
release removes only the owned directory, never the guard inode.

Owner: [lock.rs](../crates/pixel-ops/src/lock.rs),
[repo.rs](../crates/pixel-ops/src/repo.rs).
States: free, acquiring, held, abandoned, unreadable owner.
Identity is the canonical Git common directory, shared across linked worktrees.

| From | Event / guard | To / effect |
| --- | --- | --- |
| Free | Exclusive acquisition | Held with owner PID and token |
| Held | Another caller | Busy; no Git or recovery mutation |
| Held | Owner releases/drops | Free, only if token matches |
| Held | Owner process dies | Abandoned |
| Abandoned | Exclusive recovery confirms dead owner | Held by one replacement |
| Unreadable owner | Ownership cannot be proven | Busy, fail closed |

Invariant: admission, journal reads, effects, recovery and completion share one
ownership interval. Never delete a replacement owner's lock using an earlier
observation. Native Git and older processes are separate concurrency actors;
Pixel's lock does not make arbitrary external Git commands transactional. M1/M2/M5.

A background status read can compete with native checkout for Git's own
index lock. [#1579](https://github.com/Pixel-CLI/pixel/pull/1579) disables
optional locks in `GitRunner` ([#1558](https://github.com/Pixel-CLI/pixel/issues/1558)).
Required writes retain Git's locking. This is separate from the ownership
guard above.

## 2. Durable request journal (explicit)

Owner: [journal.rs](../crates/pixel-ops/src/journal.rs).
Key: common-directory identity + request ID; operation/input hash must match.
States: absent, Started, IndexStaged, CommitObserved, PushStarted,
RefUpdateStarted, Terminal; unreadable records/unknown enum values are errors.
The journal schema_version field is stored but not validated by read_existing.

| From | Event / guard | To / result |
| --- | --- | --- |
| Absent | Valid ID, create-new succeeds | Started / Start |
| Any existing | Different operation or input | Idempotency conflict |
| Intermediate | Matching request, exclusive ownership | Resume at durable phase |
| Started | Commit stages / push begins / rewrite, branch or update intent | IndexStaged / PushStarted / RefUpdateStarted |
| IndexStaged or rewrite RefUpdateStarted | Commit observed durably | CommitObserved |
| Branch/update RefUpdateStarted | Target applied and acknowledged | Terminal |
| CommitObserved | Requested push begins | PushStarted |
| Nonterminal | Persist result after effects | Terminal |
| Terminal | Matching retry | Replay stored result, no repeated effects |
| Terminal | Retention exceeds 30 days or 1,000 records | Removed |

Writes use temp + fsync + rename + directory fsync. Nonterminal records are never
pruned. Retention bounds idempotency: reuse of a pruned ID is a new operation.
`transition` is a storage primitive, not a validated transition API; callers own
the graph. Missing/corrupt records must not be interpreted as proof of no effect.

## 3. Commit and recovery snapshot (two coupled machines)

Owners: [publish.rs](../crates/pixel-ops/src/publish.rs),
[recovery.rs](../crates/pixel-ops/src/recovery.rs).
Journal states above couple with absent / Snapshotted / CommitStarted recovery.
`RecoveryPhase::IndexStaged` is representable but the current producer does not
write it. Inputs include expected HEAD, file fingerprints, amend and push.

| Journal / recovery | Event | Resulting state / required behavior |
| --- | --- | --- |
| Any retained publish record | Different intent or legacy digest | Idempotency conflict before recovery or replay. Leave HEAD, index and journal intact. |
| Started / absent | HEAD/fingerprint guards pass | Capture exact index and HEAD before staging |
| Started / Snapshotted | Stage requested paths | IndexStaged / Snapshotted |
| IndexStaged / Snapshotted | Persist commit intent | IndexStaged / CommitStarted |
| IndexStaged / CommitStarted | Git commit succeeds; persist OID | CommitObserved; remove obsolete recovery |
| CommitObserved | No push requested | Terminal, recorded commit OID |
| CommitObserved | Push requested | PushStarted before network I/O |
| PushStarted | Push returns success | Terminal, pushed=true |
| Started / absent | Retry under ownership | May execute fresh |
| Started or IndexStaged / snapshot | Retry | Restore only owned state; otherwise retain evidence and refuse |
| CommitObserved | Retry | Return recorded OID; if push was requested, explicitly refuse as incomplete and name that OID for a new push request |
| PushStarted | Retry cannot prove remote outcome | NETWORK_AMBIGUITY; never blindly push |

[#1575](https://github.com/Pixel-CLI/pixel/issues/1575) covers both admission
paths. On `c6bd63e1`, a retry could amend after a crash at `journal:started`
or replay a receipt for `["a,b"]` when asked for `["a","b"]`. The
`publish-v2:` digest covers the structured inputs. An old digest cannot
prove intent. Inspect Git state and recovery evidence before deciding
whether any work remains. The `publish_identity` tests in
[fail_closed.rs](../crates/pixel-ops/tests/all/fail_closed.rs) check
conflicts, unchanged state and matching retries.

Invariants: unrelated staged/unstaged/untracked data survives; restore uses the
actual worktree Git index; HEAD/branch/worktree drift never authorizes rollback;
a repeated recovery failure must not turn into fresh execution. M1/M3/M4.
The snapshot is not a distributed transaction with Git: an interrupted effect
can remain ambiguous and must be reported as such.

## 4. Push and commit-and-push (implicit)

Owners: [push.rs](../crates/pixel-ops/src/push.rs),
[ship.rs](../crates/pixel-ops/src/ship.rs).

| From | Event / guard | To / result |
| --- | --- | --- |
| Started | Validate source and destination, read explicit lease if requested | PushStarted with source OID, destination ref, endpoint hash and lease before dispatch |
| PushStarted | Push succeeds | Terminal |
| PushStarted | Error/crash | Ambiguous; keep evidence |
| Ambiguous | Retry observes recorded OID on the exact ref at the same endpoint | Terminal, confirmed success |
| Ambiguous | Remote differs or cannot be read | NETWORK_AMBIGUITY |
| Ship uncommitted | Publish using `<id>-pub` | Committed |
| Ship committed | Push using `<id>-push` | Shipped |

[#1576](https://github.com/Pixel-CLI/pixel/issues/1576) covers the gap between
resolving a name and sending it. On `c6bd63e1`, moving the branch after
`push_started` changed the object sent. Fresh and resumed Started requests
now dispatch the recorded OID to the full ref. An empty lease requires an
absent destination. A legacy PushStarted record cannot prove the destination.
The `pinned_push` tests in [crash_matrix.rs](../crates/pixel-ops/tests/all/crash_matrix.rs)
exercise branch drift, tag names, missing sources, endpoint changes and lease races.

Ship is two independently journaled operations,
not one atomic commit-and-network transaction; local success can precede push
failure. External ref movement is possible between them. M5 covers retry locking.

Started has no recorded dispatch yet. A retry there resolves a plan.
PushStarted already has one, even if the process died before the network
call. A retry there only observes. The endpoint digest is checked again
before dispatch, but the check and Git reading its config are separate
operations. A matching remote proves current state, not who wrote it.

## 5. Branch creation and fast-forward (implicit)

Owners: [branch.rs](../crates/pixel-ops/src/branch.rs),
[update.rs](../crates/pixel-ops/src/update.rs).

| From | Event / guard | To / result |
| --- | --- | --- |
| Branch absent | Valid name/base | Persist resolved target, original HEAD/branch and worktree intent |
| Branch intent | Checkout succeeds | Created and checked out together; then Terminal |
| Branch intent on retry | Same worktree, named branch checked out at recorded target | Terminal, original receipt without another checkout |
| Branch intent on retry, ref absent | Original HEAD/branch still match | Retry checkout using pinned target |
| Branch already exists | New request | REF_EXISTS; never claim it was checked out |
| Create/switch refused | Checkout safety check rejects dirty target overlap | Prior refs, index and working files retained |
| Checkout effect then interruption/error | Before Terminal write (including a failing post-checkout hook) | Intent remains; retry validates applied target |
| Update Started | HEAD=expected, target descendant, dirty paths safe | Record intent, fast-forward, Terminal |
| Update retry after effect | Original worktree/branch, HEAD=recorded target | Terminal, original from/to receipt |
| Update | HEAD unrelated to intent | STALE_STATE |
| Update | Diverged ancestry or overlapping dirty paths | NON_FAST_FORWARD / UNSUPPORTED_STATE |

Repeated terminal requests replay; they do not switch back after the user later
changes branch. M6/M7 cover partial effects before a terminal journal write.

## 6. Reconcile and rewrite (implicit + explicit journal)

Owners: [reconcile.rs](../crates/pixel-ops/src/reconcile.rs),
[rewrite.rs](../crates/pixel-ops/src/rewrite.rs).

| From | Event / guard | To / result |
| --- | --- | --- |
| Unknown relation | Fetch and compare ahead/behind | Up-to-date, ahead, behind, diverged |
| Behind | Safe fast-forward | Integrated |
| Diverged | Selected strategy, clean enough tree | Rebased/integrated, or conflict |
| Conflict | Git rebase/merge remains active | Refuse competing integration; preserve user resolution |
| Integrated/ahead | Push requested, lease still valid | Pushed |
| Lease rejected | Re-read remote once | Reclassified result; no blind second push |
| Rewrite Started | Guards pass; backup ref saved | RefUpdateStarted before reset/commit |
| RefUpdateStarted | Recorded branch still at old tip | Compare-and-swap that branch to the base and save ORIG_HEAD |
| RefUpdateStarted | Same branch at base | Run normal Git commit, verify branch, tip and sole parent before CommitObserved |
| RefUpdateStarted | Commit failed | Restore the named branch only from the expected base. Report RECOVERY_CONFLICT if restoration fails |
| RefUpdateStarted | Branch or tip drift | Refuse further live changes and retain the journal and backup |
| RefUpdateStarted | Retry | Require recorded branch and pre/reset HEAD; compare-and-swap that named ref, otherwise retain evidence and refuse |
| CommitObserved | Optional leased push | PushStarted then Terminal using recorded squash OID and full destination ref |
| PushStarted | Retry | Ambiguity rather than force-push |

[#1574](https://github.com/Pixel-CLI/pixel/issues/1574) covers the live
window. At `c6bd63e1`, commit failure could unconditionally rewind a later
commit and report success even if rollback failed. The `live_squash` cases
in [rewrite_matrix.rs](../crates/pixel-ops/tests/all/rewrite_matrix.rs)
exercise drift, retries, failed rollback and leased dispatch. Git commit
still runs with normal hooks. Checks around it cannot serialize an
independent Git client for the whole operation.

Default-branch/published-history protection, expected HEAD and
backup refs constrain rewrite. Reconcile's conflict marker is diagnostic, not the
source of truth for Git's merge/rebase state. Empty request IDs get fresh UUIDs,
so only explicit stable IDs support replay. M1 applies to rewrite recovery.

## 7. Task contract, verification and completion (explicit)

Owners: [model.rs](../crates/pixel-task/src/model.rs),
[store.rs](../crates/pixel-task/src/store.rs), [policy.rs](../crates/pixel-task/src/policy.rs),
[runner.rs](../crates/pixel-task/src/runner.rs), [sandbox.rs](../crates/pixel-task/src/sandbox.rs).
Phases: Contracted, Prepared, Editing, Verifying, Reviewing, Complete, Blocked,
Cancelled, Incomplete. Blocked is representable; denial normally returns an error
rather than persisting that phase. Running lease is an independent dimension.

| From | Event / guard | To / effect |
| --- | --- | --- |
| Absent | Valid contract and binding | Contracted |
| Nonterminal | Contract update; no running verification; no unauthorized weakening | Contracted; invalidate preparation/review |
| Nonterminal | Capture current source + matching observations | Prepared |
| Nonterminal | Edited event | Editing; invalidate source/observations/review |
| Nonterminal, prepared | Verify selected known checks; no active run | Verifying + durable run ownership |
| Active run | Child finishes/fails/times out/source changes | Receipts; Reviewing unless Cancelled |
| Nonterminal | Review of current prepared source | Reviewing + source/contract-bound receipt |
| Eligible | Finish gate passes | Complete |
| Nonterminal | Cancel with a distinct ID | Cancelled; active lease remains until completion/recovery |
| Interrupted run | Owner dead; child recovery safe | Incomplete (or retain Cancelled), clear lease |
| Nonterminal | Bounded correction | Same phase; increment continuation/repeat budget |

Updates serialize under task lock, compare revision and deduplicate request/input.
Verification runs outside the transaction. The start event uses `run:<uuid>`.
Its durable running marker reserves the client ID for finalization, even after
cancellation. Finalization rechecks run identity. Recovery releases the
reservation if the run was interrupted. Matching retries replay the original
result before revision and terminal checks. See [#1577](https://github.com/Pixel-CLI/pixel/issues/1577)
and the `pending_verification` and `completion_requires_actual` regressions
in [core.rs](../crates/pixel-task/tests/all/core.rs).
Finish requires fresh source, required passing receipts, acceptance criteria and
review according to contract. Claims are not evidence. Editing/Prepare during a
run can change phase, but the independent running marker still denies admission;
source/contract IDs prevent old receipts from satisfying changed work.

### Task storage and host binding

The [store](../crates/pixel-task/src/store.rs) persists the source manifest,
appends and syncs a checksummed revision to `tasks/<id>/journal.jsonl`, then
writes the rebuildable `task.json` view. An interruption after append can
leave an old view. Session lookup uses journal identity and rejects tied
authorities. A subsequent append discards an unterminated tail. Journal
limits fail the update. A missing view does not authorize replaying effects.

The [host bridge](../crates/pixel/src/task_bridge.rs) uses session and route
locks for binding and routing. A cached prompt, source digest cache,
`task-runtime.json` packet or hook observation can help select work.
Only current receipts and the contract decide completion.

## 8. Daemon lifecycle, transport and request scheduling (implicit)

Owners: [daemon.rs](../crates/pixel-daemon/src/daemon.rs),
[wire.rs](../crates/pixel-daemon/src/wire.rs),
[readers.rs](../crates/pixel-daemon/src/daemon/readers.rs).

| From | Event / guard | To / effect |
| --- | --- | --- |
| Stopped/stale socket | Exclusive daemon start | Starting, then listening |
| Listening | Connection accepted within cap | Read bounded NDJSON frame |
| Frame partial | Deadline/EOF/oversize | Reject/close; never dispatch partial request |
| Valid request | Deadline live | Queue writer or eligible read replica |
| Queued | Deadline expires before dispatch | Expired response; no late mutation |
| Replica | Cannot answer/coherent generation unavailable | Requeue on writer |
| Serving | Stop, missing root, idle expiry | Shutdown and owned transport cleanup |
| Watch pending | Quiet debounce or max wait | Queue bounded batch; overflow asks full reconciliation |

Only eligible reads bypass writer work. Refresh jobs block ordinary bypass;
`stale_ok` can read the prior generation with an explicit lag stamp. Connection,
request-count and queue deadlines bound resource ownership. A client timeout is
not evidence that a dispatched mutation did not execute; mutation IDs govern retry.

## 9. Text index / graph publication and freshness (implicit)

Owners: [api.rs](../crates/pixel-daemon/src/api.rs),
[indexset.rs](../crates/pixel-index/src/indexset.rs),
[build.rs](../crates/pixel-graph/src/build.rs).

| From | Event / guard | To / effect |
| --- | --- | --- |
| Absent/incompatible | Open/build | Indexed base + delta, graph at extractor version |
| Healthy generation g | Watch/HEAD change | Batch pending; old generation may serve stale reads |
| Pending | Stage changed files and begin publication | Publication guarded/unhealthy during risky work |
| Publishing | Index/graph commit + snapshot | Healthy generation g+1 |
| Publishing | Failure | Unhealthy or graph-lagging; refuse coherent graph claim |
| Replica g | Published generation changed | Reopen/invalidate cached graph; retry through writer if needed |

Invariant: a response's index, graph and envelope snapshot refer to one published
generation; lag is disclosed, never silently called fresh. Failed publication is
not repaired merely by clearing a flag. Existing consecutive-batch contracts in
`api/contract_tests.rs` and `daemon/contract_tests.rs` exercise this boundary.

### The auxiliary graph has its own generation

The [adapter](../crates/pixel-graph/src/mvp_adapter.rs) waits up to 60 seconds
for the [writer](../crates/mvp-store/src/write.rs) of `.pixel-mvp/graph.db`.
A timeout fails refresh. The stat cache helps plan the scan. The
[checked stamp](../crates/mvp-store/src/checked.rs) can save an integrity
check when file identities and versions still match. Neither certifies
the outer graph as fresh.

| From | Guard or event | Result |
| --- | --- | --- |
| Writer acquired | Missing or unusable index | Build from empty |
| Planned generation | Publish transaction commits | New readers can observe it. Existing readers keep their generation. |
| Publishing | Transaction fails | Roll back. If damage forced an empty rebuild, `Writer::retried` permits one retry. |
| Refresh failed | Retry unavailable or also fails | Forget the check stamp. Recheck on next open. |
| Adapter published | Outer graph write fails | No joint commit across the two databases. Reconcile generations on refresh. |

The [store regressions](../crates/mvp-store/src/tests.rs) exercise a waiting
writer, a failed publish and a reader held across a publish.

## 10. Resident semantic index (implicit)

Owner: [meaning.rs](../crates/pixel-daemon/src/meaning.rs).
State tuple: optional ready generation, building flag, optional failure, latest
requested generation; embedder ownership is separate.

| From | Event / guard | To / result |
| --- | --- | --- |
| Cold/stale | ensure, no build and no failure backoff | Warming/refreshing, one builder |
| Building | New generation | Raise latest; builder loops up to bounded run cap |
| Building | Success | Ready at built generation; clear failure |
| Building | Error/panic in unwind build | Failed/model-missing; clear building |
| Failed | Backoff expires | Retry |
| Model missing | Next request | Retry immediately |
| Ready | New watcher generation | Refresh only if previously requested |
| Ready | Answer races embedder taken by builder | Unavailable/refreshing, no mismatched search |

Release uses panic=abort: a panic terminates the process rather than executing
catch_unwind recovery. Auto-start is process recovery, not evidence a request ran.

The [persistent vector cache](../crates/pixel-recall/src/code_vectors.rs)
has a different lifetime. A reader pins the live segment list under a shared
lock. A writer takes the exclusive lock, publishes segments, replaces
`manifest.json` and can remove unlisted segments. A crash before publishing
the manifest can leave an orphan. A bad live segment is an error. A later
write can rebuild from available vectors. Model, embedder revision and
chunker version scope reuse.

## 11. History facts and transcript recall (checkpoint machines)

Owners: [ingest.rs](../crates/pixel-facts/src/ingest.rs),
[store.rs](../crates/pixel-recall/src/store.rs),
[sources/mod.rs](../crates/pixel-recall/src/sources/mod.rs),
[recall_service.rs](../crates/pixel-daemon/src/recall_service.rs).

| From | Event / guard | To / effect |
| --- | --- | --- |
| History absent/stale | Writer tick | A: enumerate/insert commit metadata |
| A complete | Budget remains | B: blob sizes and policy exclusions |
| B progress | Eligible diffs, budget remains | C: diff/hunk ingestion |
| Partial | Budget/deadline reached | Persist cursor; next tick resumes |
| Complete | Refs/window change | Stale; new bounded ingest |
| Stored facts | Retention/budget eviction | Keep coverage limits explicit; reclaim space |
| Transcript unknown/rewritten | Source change | Replace session and ingest cursor transactionally |
| Transcript appended | Matching offset/tail identity | Append turns + cursor transactionally |
| Pending embedding | Model available, chunk batch | Persist vectors and mark embedded |
| Ingest error | Background retry | Backoff; queries disclose available coverage |

A cursor must not certify rows that were never committed. Missing model, partial
history, policy skips and embedding backlog differ from an empty complete corpus.
Read-only status does not initiate ingestion. Index data is rebuildable; user
transcripts are not owned or deleted by these caches.

### Session errors and continuation ([#1578](https://github.com/Pixel-CLI/pixel/issues/1578))

[query.rs](../crates/pixel-session/src/query.rs) and
[store.rs](../crates/pixel-session/src/store.rs) expose an error ID cursor.

| Read | Cursor returned | Next poll |
| --- | --- | --- |
| `since(id)` ascending | Last delivered ID, or input ID on an empty page | Resume strictly after it |
| `since_ts` ascending | Last delivered ID if a further match exists, otherwise the snapshot maximum | Continue by ID without the time filter |
| `last` or `search` | Global maximum in the same read transaction, including for no matches | Fetch newer IDs |

On `c6bd63e1` the independent maximum could skip row 201 or an insert between
reads. [Page tests](../crates/pixel-session/tests/all/query.rs) cover the
boundary and empty polls. The snapshot test in `query.rs` interleaves a second
writer. Failed reads return no cursor. IDs track new rows, so a deduplicated
occurrence on an existing row does not advance this stream.

[Command capture](../crates/pixel-session/src/run.rs) streams output while
the child runs. A failure yields parsed records or a fallback summary.
[Recording](../crates/pixel-session/src/store.rs) inserts a new identity
or updates the count and last timestamp of an existing one. Runs and
events have their own rows. Retention can remove old rows, so a saved
cursor cannot recover history that expired before the next poll.

## 12. Setup/uninstall and plugins (ownership machines)

Owners: [receipt.rs](../crates/pixel-setup/src/receipt.rs),
[install.rs](../crates/pixel-setup/src/install.rs),
[plugin/install.rs](../crates/pixel-plugin/src/install.rs),
[plugin/state.rs](../crates/pixel-plugin/src/state.rs).

| From | Event / guard | To / effect |
| --- | --- | --- |
| Foreign/absent config | Capture before setup | Original ownership snapshot |
| Captured | Setup writes, finish receipt | Installed fingerprint + original retained |
| Installed | Reinstall after user edit | New original baseline preserves that edit |
| Installed | Uninstall and fingerprint/location still match | Restore original or remove owned output |
| User-modified installed output | Uninstall | Preserve changed content according to receipt rules |
| Plugin absent | Validate manifest/skill/source, stage copy | Staged |
| Staged | Rename to destination + record source | Installed; binary may still be unavailable |
| Installed | Enable/disable/trust | Configuration changes; trust tied to digest |
| Installed | Remove | Files/config removed through plugin owner |

Receipt and plugin workflows contain several filesystem writes, not one atomic
transaction. A failed command is not a proof that nothing was installed. Source
inspection here establishes the states and guards; crash/fault injection across
all installer writes was not part of the regression campaign below.

The CLI's [update notice](../crates/pixel/src/update_notice.rs) claims a
refresh in `release-check.json` before the request. An interrupted attempt
can defer the next check for a day. An accepted upgrade and a successful
relaunch are separate outcomes. For a local binary replacement,
[`install_staged`](../crates/pixel/src/main.rs) refuses a symlink destination,
copies and checks a temporary file, then renames it. A failed check leaves
the previous binary in place. A later failure stopping a daemon cannot
roll back that rename.

## 13. Brief delivery, session evidence and advisory bookkeeping

Owners: [brief_parts.rs](../crates/pixel/src/brief_parts.rs),
[sent.rs](../crates/pixel/src/execution_brief/sent.rs),
[feedback.rs](../crates/pixel/src/execution_brief/feedback.rs),
[call_guard.rs](../crates/pixel/src/call_guard.rs),
[plan_state.rs](../crates/pixel/src/plan_state.rs).

| From | Event / guard | To / effect |
| --- | --- | --- |
| Brief unjudged | Intent/relevance/budget evaluation | Open, closed, denied, declined or unjudged gate |
| Part cache absent | Part 1 computes and atomically stores | Payload available (possibly empty) |
| Payload available | Part 1 writes delivery marker | Done or missing-head |
| Follower waiting | Payload/marker or deadline | Bounded slice, head compensation, or empty |
| Sent range absent | Delivered region | Session remembers bounded hashed range |
| Sent range known | Repeat region | Omit while dedupe enabled; expiry/reset permits resend |
| Feedback prompt open | Tool events then stop/new boundary | Bounded turn summary |
| Call history below threshold | Repeated scoped read | Warning threshold crossed; retrieval still executes |
| Plan item open/done | Mark, re-plan, prune | Persist checklist; not task-completion evidence |

Brief cache keys use session+prompt, not a globally unique invocation. Concurrent
identical prompts and best-effort read/modify/write logs are not exactly-once
ledgers. Do not use their counts to authorize edits or certify completion. Session
clear/compact invalidates sent ranges; resume retains them. Advisory I/O fails open.

The optional [edit hook](../crates/pixel/src/edit_hook.rs) reads a fresh
graph before an edit and records cards and outstanding callers under
`edit-hooks/`. After the edit it can report callers still using the old
declaration. Missing evidence, a stale graph or timeout can suppress a card.
The [action log](../crates/pixel-actionlog/src/lib.rs) queues events for
`actions.jsonl`. `finish` closes the sender without waiting. `finish_flush`
bounds the wait. Late events can be lost in either case.

## 14. Workspace membership ([#1595](https://github.com/Pixel-CLI/pixel/issues/1595))

[workspace_cmd.rs](../crates/pixel/src/workspace_cmd.rs) loads a missing
`workspace.json` as empty and rejects malformed JSON. Add canonicalizes and
deduplicates a path. Remove canonicalizes and requires membership. Each
successful change replaces the registry atomically. Fan-out reads one list
and keeps each member's error alongside the other results.

At `80ec811f` two writers could read S, compute S+A and S+B and report
success with only S+B on disk. Add, remove and clear now open the same
persistent `workspace.lock` without following a link. The writer holds it
exclusively before reading until after replacement. A waiter reads the
published list after acquiring the lock. A lock error refuses the write.
The lock is released on close or process death. The sibling stays in place
across registry renames. Older clients that ignore the lock can still race.

The `waiting_writers_observe` regression pauses a writer until the next
command meets its lock, then publishes and releases it. Add must retain
the prior change, remove must not restore a removed member, and clear
must serialize with both. The linked-lock test checks refusal on write
and continued read-only listing.

On macOS arm64 with Pixel 0.12.3 (`ed7f8af6`, same registry source at
`c6bd63e1` and `80ec811f`), seed a disposable repository with 1,000 prior
member names. Release eight distinct `pixel workspace add "$member" "$root"
--metrics off` processes together and compare the saved set with the
successful additions. Three fresh trials retained 8, 7 and 8 additions.
All commands exited successfully. Three empty-registry controls retained
all eight each. This demonstrates reachability, not a frequency estimate.

## Regression evidence and maintenance

Baseline and fixed runs below record exact commands, revisions and results. Do not mark a finding fixed solely because a unit helper passes: exercise
the production entry point, and retain negative controls for drift and busy owners.
When adding a lifecycle or phase, update its table and its producer/readers in this
file in the same PR. Existing state-machine tests remain part of normal CI; no
local or manually triggered mutation campaign is required or run by this audit.

### December verification

At `80ec811f` on macOS arm64 with Rust 1.100.1, the first selection below
passed 28 tests and the second passed three. These exercise the five repairs,
related cursor contracts and the auxiliary writer and reader boundaries.
They do not cover every interruption in the inventory.

```sh
cargo test -p pixel-ops -p pixel-task -p pixel-session -p mvp-store -- \
  live_squash publish_identity pinned_push pending_verification completion_requires_actual \
  cursor snapshot_should_leave since_ts since_should a_failed_publish_leaves \
  a_second_writer_gives a_reader_keeps_the_generation
cargo test -p pixel-session -p pixel-task -- error_pages_should_never_skip \
  session_binding_chooses recovering_interrupted_verification
```

### Ownership regression evidence (#1389)

`cargo test -p pixel-ops --test all fail_closed:: --no-fail-fast` on baseline
`7d113211` plus regressions: 3 passed, 2 failed. The duplicate publish changed the
staged index; the busy push created `refs/heads/result` remotely. Fixed regressions
call the real entry points from the live publish/rewrite probe; they assert exact
index/journal/HEAD preservation and a busy result. The stale-lock test holds the
persistent guard over a dead-owner directory and verifies a contender preserves
it, then verifies successful exclusive recovery after release. No sleeps.

Fixed ownership candidate `895599bc`: `cargo test -p pixel-ops --no-fail-fast` passed
149 unit + 62 integration tests; `cargo clippy -p pixel-ops --all-targets -- -D warnings`
and `cargo fmt --all -- --check` passed. Full current-head workspace gates run in CI.

### Snapshot recovery evidence (#1390, first layer)

At `895599bc` plus new tests, `cargo test -p pixel-ops --test all fail_closed::recovery_ --no-fail-fast`
failed all five cases: wrong linked-worktree index, lost later work, second retry
re-execution, wrong commit receipt and silently skipped push. This layer fixes the
first three; the next fixes the two receipt cases. Schema 2 binds the snapshot to
its actual index path and branch and persists its post-staging checksum. Recovery
holds native `index.lock`, refuses HEAD/branch/worktree/index drift, and retains the
snapshot after refusal. A v1 snapshot fails closed for manual recovery. Successful
commits still remove their snapshots. Raw external ref updates do not honor the
index lock; this is not a transaction across arbitrary concurrent native Git.

Snapshot layer validation (`e17cdf8a`): `cargo test -p pixel-ops --no-fail-fast` passed
149 unit + 66 integration tests. `cargo clippy -p pixel-ops --all-targets -- -D warnings`
and `cargo fmt --all -- --check` passed. This includes native index-lock contention,
unreadable index rejection and repeated crash recovery. Workspace CI is required.

### Recovery identity evidence (#1390, second layer)

`cargo test -p pixel-ops recovery --no-fail-fast` at `e17cdf8a` plus regressions:
7 integration cases passed, 3 failed (wrong OID, omitted requested push, rewrite
rewinding a later commit). Publish now reads its durable observed OID. A requested
push not yet started stays an explicit incomplete error, naming that OID and a
new push request as recovery; it is never a successful no-push receipt. Rewrite
checks the recorded branch and pre/reset OID, then compare-and-swaps that named
ref. A newer commit/other branch is a recovery conflict. Existing reset-window
recovery still restores the pre-rewrite head and leaves index/worktree untouched.

Identity layer validation (`4398a687`): `cargo test -p pixel-ops --no-fail-fast` passed
149 unit + 69 integration tests; `cargo clippy -p pixel-ops --all-targets -- -D warnings`
and `cargo fmt --all -- --check` passed. Full current-head CI remains required.

### Local transition evidence (#1391)

`cargo test -p pixel-ops should_ --lib --no-fail-fast` at `4398a687` with
post-effect interruption seams and regressions: 70 passed, 3 failed. Branch
checkout failure left a ref; applied branch and fast-forward retries returned
REF_EXISTS and STALE_STATE. Branch now uses Git's atomic create-and-checkout,
pinning the resolved base in RefUpdateStarted before the effect. Branch/update
retries validate worktree and branch and acknowledge only the exact applied
target. Both resolve the base/target before the effect; update retries also support
abbreviated OIDs and a named target ref that later moves. Legacy Started records without intent still fail closed when HEAD/ref
already moved; the new code does not guess ownership of older partial effects.
Negative controls cover later commits, another checkout at the same OID and a
source ref moving between failed checkout and retry. The abbreviated-OID case
failed on `7b9d0746` with `cargo test -p pixel-ops update_should_replay_applied_target --lib`;
the expanded regression also verifies a moving target ref against its pinned OID.


Final local-transition validation (the pinned-target follow-up to `7b9d0746` in
[#1396](https://github.com/Pixel-CLI/pixel/pull/1396)):
`cargo test -p pixel-ops --no-fail-fast` passed 153 unit + 69 integration tests;
`cargo clippy -p pixel-ops --all-targets -- -D warnings`,
`cargo fmt --all -- --check` and `git diff --check` passed.
Current-head workspace CI validates the PR.

### November delivery and remaining limits

The review stack is inventory ([#1392](https://github.com/Pixel-CLI/pixel/pull/1392)),
exclusive ownership ([#1393](https://github.com/Pixel-CLI/pixel/pull/1393)),
snapshot identity ([#1394](https://github.com/Pixel-CLI/pixel/pull/1394)),
recovery receipts ([#1395](https://github.com/Pixel-CLI/pixel/pull/1395)), then
branch/update transitions ([#1396](https://github.com/Pixel-CLI/pixel/pull/1396),
[#1391](https://github.com/Pixel-CLI/pixel/issues/1391)).
The three linked fix issues cover all eight confirmed baseline violations.

The mutation regressions use deterministic phase probes and real Git effects;
they do not establish safety against every native Git interleaving, filesystem
failure or machine power loss. Other lifecycle tables are a source inventory,
not a claim of exhaustive crash testing. Version-1 recovery snapshots and legacy
branch/update records with already-applied effects require manual reconciliation.
No managed installation or mutation-testing campaign is part of this audit.
