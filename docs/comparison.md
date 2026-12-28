# pixel and the other agent-retrieval tools

Four tools, three different jobs. This page says which one does what, where
pixel wins, and — with the same amount of space — where it loses. Every number
links to the measurement that produced it, and the harnesses are committed so
you can re-run them on your own repository.

Graph comparison refreshed 2026-12-28 on an M5 Pro with Pixel 0.12.9 and
GitNexus 1.6.12. Earlier work measured 2026-09-21 on an Apple M2 / 16 GiB: pixel 0.4.0, **GitNexus 1.6.12**
(`737634705`), **semble 0.6.0**, **stacklit** (`6aa0176`); local search repeated on December 28 with Pixel 0.12.9 and semble 0.6.0. Newer versions may differ. Method and raw data:
[`bench/vs-gitnexus.md`](bench/vs-gitnexus.md) (graph capabilities) and
[`bench/vs-landscape.md`](bench/vs-landscape.md) (search, map, context cost).

## They are not substitutes

| | [GitNexus](https://github.com/abhigyanpatwari/GitNexus) | [semble](https://github.com/MinishLab/semble) | [stacklit](https://github.com/glincker/stacklit) | pixel |
|---|---|---|---|---|
| Blast radius / call graph | yes | — | no, by design | yes |
| Semantic code search | flows, not files | **its whole purpose** | — | yes |
| Compact repo map | — | — | **its whole purpose** | yes, weaker |
| Git history archaeology | — | — | — | **yes** |
| Repo operations (commit, push, branch) | — | — | — | **yes** |
| Cypher / PDG / taint / API route maps | **yes** | — | — | — |
| Language | TypeScript | Python | Go | Rust |
| Licence | PolyForm **Noncommercial** | MIT | MIT | MIT |

If you only need one job done, the specialist usually wins it. pixel's case is
that an agent needs several of these jobs in one session, from one tool, with
one index and one uncertainty model.

## Start here: the licence

GitNexus ships under [PolyForm Noncommercial
1.0.0](https://polyformproject.org/licenses/noncommercial/1.0.0) — noncommercial
use only; commercial use needs a separate arrangement with its author. semble,
stacklit and pixel are all MIT. If you are evaluating for a company, check this
before any benchmark on this page.

## Where pixel wins

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="bench/charts/impact-recall-dark.svg">
  <img alt="Blast radius recall at depth 1 by corpus: pixel 1.00 on Rust and TypeScript, 1.00 and 0.68 on the two Ruby repos; GitNexus 0.87, 0.88, 1.00, 0.68." src="bench/charts/impact-recall-light.svg">
</picture>

**Blast radius on Rust and TypeScript.** Across 29 hand-verifiable cases, pixel
returned every true caller on both languages (recall 1.00 / 1.00) against
GitNexus' 0.87 / 0.88 — including on GitNexus' own TypeScript codebase.
Average case medians were 23 ms and 299 ms. Mean response sizes were
4.8 KB and 10.8 KB. [Method and cases](bench/vs-gitnexus.md)

**Git history as a first-class surface.** `search-history`, `dig-history`,
`file-history`, `plan-rollback` — "when did this break", "what was the last
good version", from an indexed history. None of the
other three implements this.

**Repo operations in the same tool.** `repo-state`, `review-changes`, `commit`,
`push`, `sync-branch`, `list-branches`, `fast-forward` — crash-safe and
idempotent, so an agent that dies mid-operation does not leave a half-committed
tree. None of the other three implements this.

**The first answer to a plain-English search.** Pixel 0.12.9 ranked the
expected file first for 38 of 45 doc-comment queries against 29 for
semble 0.6.0. Their case medians averaged 447 ms and 2,119 ms.
The queries favor Pixel's chunks, which include comments alongside
symbols. [Rows and method](bench/vs-landscape.md#local-retrieval-on-pixel-0129)

**Stated uncertainty.** Every graph answer carries `epistemics`: `closed_world`
is always `false`, `lower_bound` flags unresolved call sites. This is not
cosmetic — in the two cases where pixel loses worst below, its own output
announced the problem.

## Where pixel loses

These are measured, on the same corpora, with the same harnesses.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="bench/charts/retrieval-recall-dark.svg">
  <img alt="Top ten recall. Only semble found the expected file in all 45 cases." src="bench/charts/retrieval-recall-light.svg">
</picture>

**Top ten coverage.** On the same queries, semble found all 45 target files.
Pixel missed one TypeScript and one Ruby file that semble ranked first.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="bench/charts/map-cost-coverage-dark.svg">
  <img alt="Repo map cost versus directory coverage across four repos: stacklit sits cheaper and higher on three of them, pixel list-areas higher only on GitNexus." src="bench/charts/map-cost-coverage-light.svg">
</picture>

**Compact repo map: stacklit is better on most repos.** 372 tokens for 69 % of
pixel's own directories, against `pixel list-areas` at 2 392 tokens for 24 %. It
wins 3 of 4 repos. (Its "~250 tokens" headline holds on small repos only — 2.5–3.1k
on the larger two.) ([measurement](bench/vs-landscape.md#repo-map--stacklit-vs-pixel-4-repos))

**Ruby output size.** Both tools matched on caller recall (1.00 on alonetone,
0.68 on dd-trace-rb). GitNexus sent fewer bytes on each sample. Both missed
`application` and `development`. The matcher excludes calls without
parentheses, so these rows cannot establish precision on Ruby.

**Ignored files can leak into search results.** A file created after the last
full `build-index` is picked up by the live overlay refresh with no git ignore
rules applied — `.gitignore` and `.git/info/exclude` leak alike — and stays
queryable until the next rebuild. Found while building this benchmark; run
`pixel build-index` after generating files you do not want indexed.

**Program analysis pixel does not have at all.** Raw Cypher over the graph,
persisted PDG with taint findings, API route/shape/impact maps, multi-repo
contract groups, a web UI, generated wikis — all GitNexus, no pixel equivalent.

**Disk, with history (September only).** Pixel's comparable index was 8.6 MB against GitNexus'
184 MB on the same repo, but the history database added ~849 MB in that run
(225 MB db + 624 MB WAL). That was before the history index moved to FTS5
trigram indexes and gained a default ceiling of 256 MiB and 365 days of diffs.
On pixel's own repository (918 commits, `du` on `.pixel/history.db*`) the
change took the history database from 383 MB, WAL included, to 25 MB
([#301](https://github.com/Pixel-CLI/pixel/pull/301)); the GitNexus repo has
not been re-measured since. History is built only when a history command runs.

## Running them together

You can use semble for search and Pixel for graph queries, history and Git operations.
The total context depends on the guidance and results the host loads.

One installer caveat: **`pixel setup` deletes GitNexus' generated section**
from `CLAUDE.md` and `AGENTS.md` (the `# GitNexus — Code Intelligence` block and
its subsections — `crates/pixel-setup/src/config.rs`, `strip_stale_blocks`).
It is regenerable with `gitnexus analyze`. Removal is bounded to a real
generated section header, so hand-written prose that merely mentions GitNexus
survives verbatim; there is a regression test for that case. pixel's hook router
also recognises GitNexus' passive Claude context hook and coexists with it
(`crates/pixel-setup/src/routing.rs`). semble and stacklit are untouched.

`pixel setup --remove` removes everything `pixel setup` wrote and is idempotent. It
does not restore the GitNexus block.

## Command mapping

| GitNexus | semble | stacklit | pixel |
|---|---|---|---|
| `impact` | — | — | `pixel impact` |
| `trace` | — | — | `pixel call-path` |
| `context` | — | — | `pixel pack-context` / `find-symbol` |
| `detect_changes` | — | `stacklit diff` | `pixel what-changed` |
| `query` | `semble search` | — | `pixel search-meaning` / `find-code` |
| — | `semble find_related` | — | no equivalent |
| — | — | `stacklit derive` | `pixel list-areas` / `repo-map` |
| — | — | `get_dependencies`, `get_hot_files` | partial (`list-flows`) |
| `analyze` | implicit on first search | `stacklit generate` | `pixel build-index` |
| `cypher`, `pdg_query`, `explain` | — | — | no equivalent |
| `route_map`, `shape_check`, `api_impact` | — | — | no equivalent |
| `group_list`, `group_sync` | — | — | no equivalent |
| — | — | — | `search-history`, `dig-history`, `file-history`, `plan-rollback` |
| — | — | — | `repo-state`, `review-changes`, `commit`, `push`, `sync-branch` |
| — | — | — | `scope-task`, `plan`, `recall` |

## Verify this yourself

Nothing above asks to be taken on trust. The ground truth is derived from your
source — call sites by grep, queries from your own doc comments — so no tool can
be right by construction:

```sh
git clone https://github.com/Pixel-CLI/pixel && cd pixel
export GITNEXUS_CLI=/path/to/GitNexus/gitnexus/dist/cli/index.js   # or `gitnexus` on PATH

# blast radius, against grep-derived call sites
python3 scripts/bench/bench-vs/gen-truth.py /path/to/repo rust 8 target,tests > cases.json
python3 scripts/bench/bench-vs/bench-impact.py /path/to/repo cases.json

# retrieval, against the repo's own doc comments
python3 scripts/bench/bench-vs/gen-queries.py /path/to/repo rust 15 target,tests > q.json
python3 scripts/bench/bench-vs/bench-retrieval.py /path/to/repo q.json "$(command -v semble)"

# repo map: size vs coverage
python3 scripts/bench/bench-vs/bench-map.py /path/to/repo "$(command -v stacklit)"
```

The parameters behind the committed fixtures are recorded in
[`docs/bench/vs-gitnexus/cases/REGENERATE.md`](bench/vs-gitnexus/cases/REGENERATE.md);
the Ruby ones need a wider truth-set window than the defaults.

If pixel loses on your codebase, these harnesses will say so — they did on Ruby,
on search, and on the map.
