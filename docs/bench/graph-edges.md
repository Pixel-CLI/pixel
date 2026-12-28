# Judged Rust edges: this resolver against pixel-mvp's index

What the graph holds of 160 judged Rust edges of this repository at
`85bede7d` (`eval/graph-edges/`), with each Rust source.

```bash
git clone https://github.com/Pixel-CLI/pixel /tmp/pixel-85 && git -C /tmp/pixel-85 checkout 85bede7d
cargo build --profile dev-release -p pixel-cli
python3 scripts/bench/bench-graph-edges.py --pixel target/dev-release/pixel --repo /tmp/pixel-85
```

Run on 2026-10-14, the binary built from this stack's last pull request
(pixel-mvp `d5c7cf7`), `dev-release` profile, macOS on Apple Silicon:

| Source | Correct edges held | Wrong edges held |
| --- | ---: | ---: |
| `v1` (this resolver) | 29 of 38 | 72 of 72 |
| pixel-mvp (default) | 35 of 38 | 0 of 72 |

"Of 38" and "of 72": the judged edges whose caller and callee both exist in
the graph; the other 50 are pixel-mvp edges from Rust test code, which the
graph does not extract. The script exits 1 when pixel-mvp holds a judged-wrong
edge.

The comparison the set comes from (pixel-mvp project, 2026-10-14, same
commit) estimated, on the whole population and with 95 % Wilson intervals:
this resolver's Rust call precision 52.8 % (51.1–57.4), pixel-mvp's at least
93.9 % (0 wrong of 59 judged calls), and pixel-mvp holding 95.0 % (87.5–98.2)
of this resolver's correct call edges. `pixel graph-shadow` gives the
population counts on any tree.

## Recheck for #1349 on 2026-12-28

Use a disposable clone (the script replaces its .pixel directory). The
pinned source is `85bede7d9a3c4e385e0a2045241a6466efbd8cbd`. Build the
candidate from `1d383ffc` (#1785) on macOS arm64 with Rust 1.100.1.

```sh
cargo build --locked -p pixel-cli
python3 scripts/bench/bench-graph-edges.py --pixel target/debug/pixel --repo "$clone" --json
```

A later script move in #957 changed the destination of rs-v1only-56
to scripts/bench/problem-trace.py. The pinned checkout still has
[scripts/problem-trace.py](https://github.com/Pixel-CLI/pixel/blob/85bede7d/scripts/problem-trace.py#L31).
That excluded a wrong edge from both denominators. Restoring the original
TSV from 005bc6ad brings the count back from 71 to 72. The benchmark now
rejects paths missing at HEAD or on disk before rebuilding the graph.
Missing symbols in files that exist still count as unrepresentable.

The candidate reproduces the table above. The default retains zero of
the 72 wrong edges. Of the 38 representable correct edges, the fallback
holds 29 and the default 35. The three fallback-only scores require
different actions. Inspect the stored rows by joining edges to symbols
on src_id and dst_id, then matching both qualified names and paths in
[the set](../../eval/graph-edges/rust-85bede7d.tsv) without a line filter.

- **rs-v1only-06**. The call to Verifier::search_file at indexset.rs:1001
  is probable in v1 and unresolved in MVP.
- **rs-v1only-43**. The call to SparseGramExtractor::grams at
  gram_extraction.rs:38 is also probable in v1 and unresolved in MVP.
- **rs-ref-v1only-10**. Both hold a probable reference. The fallback
  records the start of [the outer call at line 50](https://github.com/Pixel-CLI/pixel/blob/85bede7d/crates/pixel/src/web_search_setup.rs#L50-L54).
  The default records the function argument at line 54, outside the
  fixed three-line tolerance. Keep the historical score. No resolver
  change is needed for this reference.
