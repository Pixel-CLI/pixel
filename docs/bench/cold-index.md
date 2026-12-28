# Cold index of a large repository

On 2026-12-28, Pixel 0.12.9 (`fc999276`) prepared a private Rails
application with 18,782 tracked files on an Apple M5 Pro running macOS
27.3. The [aggregate receipt](receipts/benchmarks-cold-start-rails-0.12.9.json)
identifies the tree by the SHA-256 digest of its Git tree ID (hexadecimal
text without the trailing newline). It omits application names, source
paths and repository access details.

The September 2026 run used an Apple M2 and recorded neither a source
revision nor a Pixel version. The file count matches, but the earlier
tree cannot be verified. Treat this as a new baseline.

## What is measured

Start each run in a separate clean local clone of the same revision,
with an empty home and shard cache. Exclude cloning and checkout time.
The operating system may cache file reads between runs.

```bash
test ! -e .pixel || exit 1
XDG_CACHE_HOME="$(mktemp -d)" pixel prepare-repo --no-daemon --metrics off --json \
  | jq -c '{total: .timings.total_ms, index: .timings.index.base_ms, graph: .timings.graph.elapsed_ms, symbols: .graph.symbols}'
```

`index` is the text index (`timings.index.base_ms`, with `base` reading
`built_from_git`), `graph` the full graph build, `total` the whole command.

## Results

| Cold, from nothing | Run 1 | Run 2 | Run 3 | Median |
| --- | --- | --- | --- | --- |
| Text index | 1,341 ms | 1,340 ms | 1,396 ms | 1,341 ms |
| Code graph | 4,903 ms | 4,515 ms | 4,135 ms | 4,515 ms |
| Whole command | 7,121 ms | 6,752 ms | 6,747 ms | 6,752 ms |

The graph held 93,697 symbols on every run. Total time includes work
outside the two phases. Each row has its own median.

## Weekly CI tripwire

`.github/workflows/perf.yml` runs the same command every Monday on the
public `excalidraw/excalidraw` corpus pinned in `.github/perf-baseline.json`
(708 files, 3,937 symbols), from nothing and then after one appended line.
On a GitHub `ubuntu-26.04` runner, the highest of three runs on 2026-10-19:

| Phase | Cold | Incremental |
| --- | --- | --- |
| Text index | 387 ms | — |
| Code graph | 2,145 ms | 39 ms |
| Whole command | 3,029 ms | 71 ms |

The lane fails a run at three times these numbers. Refreshing them is a pull
request that edits `.github/perf-baseline.json` and this table together.

## Caveats

- One repository, one machine; re-run the command above on yours.
- A warm start is a different number: with `.pixel/` restored, later commands
  reuse the text index and re-read only the files that changed, and the graph
  updates incrementally.
