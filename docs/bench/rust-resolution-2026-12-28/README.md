# Which Rust callers would a single resolver lose?

Keep the current switch while porting the missing rules. Selecting either
existing resolver everywhere loses real callers. This is the first
comparison for [#1349](https://github.com/Pixel-CLI/pixel/issues/1349).

## Reproduce the comparison

Pixel 0.12.10 candidate `4e88f8ea` (same tree as `c53b04bc`), Apple Silicon,
vendored index `e91e8da`. Pixel 0.12.9 (`fc999276`) produced identical JSON
on these two inputs. From each clean Git checkout run

```sh
pixel graph-shadow --lang rust --examples 10 --metrics off --json
```

| Checkout | Revision | Output |
| --- | --- | --- |
| Pixel-CLI/pixel | `85bede7d9a3c4e385e0a2045241a6466efbd8cbd` | [Pixel](rust-ref-shadow.json) |
| BurntSushi/ripgrep | `3fce3b5bb0236da2df6d99672afb8a719642eca7` | [ripgrep](ripgrep-shadow.json) |

The [comparison](../../../crates/pixel-graph/src/shadow.rs) matches each
caller and target pair within three lines, once per site. The
[adapter](../../../crates/pixel-graph/src/mvp_adapter.rs) assigns exact
to resolved MVP calls. The table counts calls exclusive to each side
and all unresolved sites reported on each side.

| Input | Shared calls | v1 only, exact | v1 only, probable | MVP only, exact | MVP only, probable | Unresolved v1 | Unresolved MVP |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Pixel | 7,436 | 60 | 7,668 | 675 | 0 | 16,994 | 20,735 |
| ripgrep | 1,409 | 241 | 1,198 | 387 | 0 | 3,939 | 4,726 |

A tier describes the resolver's confidence. The counts alone cannot
establish correctness. For example, 1,117 of the v1-only Pixel calls
point outside Rust. A union would preserve those guesses too.

## Two witnesses on ripgrep

- **Keep receiver resolution.** In
  [Core::detect_binary](https://github.com/BurntSushi/ripgrep/blob/3fce3b5bb0236da2df6d99672afb8a719642eca7/crates/searcher/src/searcher/core.rs#L231),
  `self.binary_data(...)` calls the method on the same type at line 107.
  Only v1 records that exact edge.
- **Keep imported constructors.** The
  [stdin example](https://github.com/BurntSushi/ripgrep/blob/3fce3b5bb0236da2df6d99672afb8a719642eca7/crates/searcher/examples/search-stdin.rs#L7-L24)
  imports `grep_regex::RegexMatcher` and calls `RegexMatcher::new`.
  Only MVP links this to the
  [constructor](https://github.com/BurntSushi/ripgrep/blob/3fce3b5bb0236da2df6d99672afb8a719642eca7/crates/regex/src/matcher.rs#L385).

To inspect the stored tiers, run `pixel prepare-repo --no-daemon --metrics off --json`
in separate clean clones with `PIXEL_GRAPH_SOURCE_RUST=v1` and with the
variable unset. Query each clone's `.pixel/graph.v2.db` after the build.

```sql
SELECT caller.uid, e.site_line, target.uid, e.tier
FROM edges e JOIN symbols caller ON caller.id = e.src_id
JOIN symbols target ON target.id = e.dst_id
WHERE e.kind = 'calls' AND
  ((caller.name = 'detect_binary' AND target.name = 'binary_data')
   OR (caller.name = 'example' AND target.qualified = 'RegexMatcher::new'));
```

## Keep the fallback

With Pixel 0.12.9 and no override, prepare a Git repository containing only
a committed `src/lib.rs` with `pub fn start() { finish(); }` and
`fn finish() {}`. In a second copy, add a minimal Cargo package manifest
at the root. Run the same preparation command and inspect
`SELECT value FROM meta WHERE key = 'graph_source'`. The first stores
`rust=v1, pixel-mvp unavailable`, the second `rust=mvp e91e8da ruby.14,rust.4`.
Both resolve `start → finish` as exact.

A replacement must handle both layouts and the two witnesses. Before
changing the default, repeat the comparison on the candidate, review every
lost exact edge, check incremental edits against clean builds and run the
reference and NDCG@10 gates. These baseline runs do not evaluate a new
implementation.

## Incremental and reference checks on the existing implementations

The one-file fixture above crosses the rebuild threshold on every edit.
To exercise incremental refresh, add 64 tracked files at the root named
`pad0.rs` through `pad63.rs`, each containing only `// Pad N` and a newline
for its number N. Use the same binary (`4e88f8ea`) in two clean copies
of each fixture, with and without the Cargo manifest. Repeat with
`PIXEL_GRAPH_SOURCE_RUST=v1` and `PIXEL_GRAPH_SOURCE_RUST=mvp`.

1. Prepare copy A with the command above. In both copies, replace the
   call `finish();` with `other();` and append `fn other() {}` to the file.
2. Prepare both copies. Require `timings.graph.build.mode` to equal
   `incremental` with one changed file for A and `full` for B.
3. Compare multisets of edge endpoint UIDs, kind, tier, site line and
   byte, receiver and callee, plus unresolved sites by relative file,
   name, enclosing UID, line, byte, receiver and kind.

All four comparisons matched. Each had one exact edge to `other`,
none to `finish` and no unresolved sites. The MVP setting recorded
the unavailable fallback without Cargo and the MVP source with Cargo.

On `5d40f57a` (same Rust sources), Apple Silicon, Rust 1.100.1, the
[reference job](../../../.github/workflows/mvp-reference.yml) passed
locally for both pinned trees, one test each. With `tree` set to the
checkout of Pixel at `85bede7d` or Campfire at `edbc779f`, run

```sh
PIXEL_MVP_REFERENCE_REPO="$tree" cargo test --locked -p pixel-graph --lib mvp_index::truth::c10_reference_every_row_is_true_of_the_tree -- --ignored --exact
```

With the model pinned by `scripts/ci/fetch-embedding-model.sh`, run
`cargo bench -p pixel-bench --bench ndcg_relevance --locked --no-run`.
Run the emitted executable with `--test` for each Rust setting above.
Both reported NDCG@10 of 0.320 unranked, 0.948 ranked, 0.948 hybrid and
0.677 semantic. Both resolved 8 of 10 questions at rank one.
The [ranking fixture](../../../crates/pixel-bench/benches/ndcg_relevance.rs#L332-L381)
copies Rust files without a Cargo manifest. This checks the workspace
floor but cannot distinguish the two implementations in a Cargo project.
The missing receiver and constructor still block a direct replacement.
