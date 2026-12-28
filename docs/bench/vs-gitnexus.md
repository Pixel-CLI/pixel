# Pixel vs GitNexus

Measured 2026-12-28 with Pixel 0.12.9 (`fc9992768c20407a26822aaf9cf305910b1e6422`)
and GitNexus 1.6.12 (npm CLI). [Rows](vs-gitnexus/raw/2026-12-28/) and
[fixtures](vs-gitnexus/cases/) cover the same four source revisions as
[September](https://github.com/Pixel-CLI/pixel/blob/5d40f57ae471d1c7ef20a33033fe690202659645/docs/bench/vs-gitnexus.md).

## Blast radius (`impact` / `impact`) — 29 cases, 4 repos, 3 languages

For each symbol, compare the files returned at depth one with files
containing a direct call according to [the source matcher](../../scripts/bench/bench-vs/gen-truth.py).
Each case has equal weight. Times average the per-case medians of five
timed CLI invocations after a warm-up. Sizes average final stdout bytes.
The clocks include process startup. Empty answers stay in all means.

| Corpus | n | Pixel recall | GN recall | Pixel precision | GN precision | Pixel ms | GN ms | Pixel bytes | GN bytes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Pixel (Rust) | 8 | 1.00 | 0.87 | 1.00 | 1.00 | 19 | 252 | 5,506 | 27,933 |
| GitNexus (TypeScript) | 8 | 1.00 | 0.88 | 0.97 | 0.88 | 27 | 392 | 6,271 | 7,893 |
| alonetone (Ruby) | 5 | 1.00 | 1.00 | — | — | 28 | 333 | 3,632 | 2,667 |
| dd-trace-rb (Ruby) | 8 | 0.68 | 0.68 | — | — | 20 | 230 | 3,360 | 1,687 |
| **All** | **29** | **0.91** | **0.84** | **0.98** | **0.94** | **23** | **299** | **4,802** | **10,808** |

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="charts/impact-recall-dark.svg">
  <img alt="Recall by corpus. The two Ruby pairs match." src="charts/impact-recall-light.svg">
</picture>

Pixel recovered more files on four cases and tied on the other 25.
Ruby calls without parentheses can escape the matcher, so only 16 Rust
and TypeScript cases contribute to precision. Neither tool returned
direct callers for `application` or `development`. Pixel printed an
ambiguity list for the former (the JSON parser records an error) and
reported no symbol for the latter. Both count as zero. The source matcher
can conflate names such as `development?` and `development`.

Against [the previous rows](vs-gitnexus/raw/summary.txt), Pixel recall
rose from 0.86 to 0.91. Both Ruby samples improved, from 0.90 and 0.56.
Pixel's average output grew from 4,518 to 4,802 bytes and exceeded
GitNexus on both Ruby samples. The small selected corpus limits inference.

## Paths and working-tree changes

On six verified Rust pairs, both tools found three paths and flagged
`branch`, `update` and `doctor` as ambiguous. Both identified all three
functions edited by the change harness, matching September. GitNexus
also listed the enclosing implementation. The change report took 62 ms
and 8,106 bytes for Pixel against 221 ms and 774 bytes for GitNexus.
Both harnesses discard a warm-up and time three runs.

## Reproduce

Apple M5 Pro, 24 GiB, Darwin 27.3.0 arm64, Python 3.15.3 and Node 26.15.1.
Use disposable shallow checkouts named as below and an isolated HOME.
The Pixel *corpus* predates the binary. Its install crate was still
`pixel-install`. The Rust cases restore the paths from `13d62ba`.
Discard the initial run with renamed paths, which gave both tools
two false misses and stopped the changes harness before editing.

| Checkout | GitHub repository | Revision |
|---|---|---|
| pixel | Pixel-CLI/pixel | `5c9b4ad6e4c56e3d3b5cc582baf9f7966e1bedd4` |
| GitNexus | abhigyanpatwari/GitNexus | `737634705821a10857118a9a1c46c7ff715807ff` |
| alonetone | sudara/alonetone | `7545c99d66853ca6e92354c064008890f4be0f6f` |
| dd-trace-rb | DataDog/dd-trace-rb | `48cf2027583ffcce93a7664f7829c0299571cd0b` |

From the harness checkout, set `repos` to the absolute parent of the
corpus clones. Redirect results to files to avoid truncating Node output.

```sh
set -eu
bench=scripts/bench/bench-vs
cases=docs/bench/vs-gitnexus/cases
out=$(mktemp -d)
for pair in pixel:rust GitNexus:typescript alonetone:ruby-alonetone dd-trace-rb:ruby-ddtrace; do
  repo="$repos/${pair%:*}"
  name=impact-${pair#*:}.json
  (cd "$repo" && pixel build-index --metrics off && gitnexus analyze --index-only --skip-agents-md --skip-skills)
  python3 "$bench/bench-impact.py" "$repo" "$cases/$name" > "$out/$name"
done
for op in path changes; do
  python3 "$bench/bench-$op.py" "$repos/pixel" "$cases/$op-rust.json" > "$out/$op-rust.json"
done
python3 "$bench/summarize.py" "$out"/impact-*.json
```

GitNexus reported its full-text extension unavailable. These operations
query the graph. The September build used a source checkout on an M2.
Hardware, packaging, extension availability and concurrent load differ,
so avoid cross-run speed comparisons. The old cold-index row is retired
because this run did not time equivalent index builds. No agent ran here.

## Context tax

On 2026-12-28, Pixel 0.12.9 (`fc999276`) installed a skill in an empty
Codex home. The old prompt used for the September comparison is absent.

```sh
home=$(mktemp -d)
HOME="$home" XDG_CACHE_HOME="$home/cache" pixel setup --agent codex --yes --json
test -s "$home/.codex/skills/pixel/SKILL.md"
test ! -e "$home/.local/share/pixel/agent-prompt.md"
```

The previous estimate divided the size of the Pixel 0.4.0 prompt and
GitNexus schema and instruction files by four. We retired that comparison.
A host may load skills and schemas on demand. A brief also varies with the
question. Measuring a session requires observing what reached the model.
