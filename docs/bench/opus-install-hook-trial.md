# Opus install-hook trial

## Read-only trial on 2026-12-28

Claude Code 2.1.358, claude-opus-5-5, medium effort, macOS 27.3 arm64,
Apple M5 Pro. Pixel 0.12.9 at `fc9992768c20407a26822aaf9cf305910b1e6422`.
The [22 receipts](opus-hooks-2026-12-28.csv) cover eleven pairs in execution
order. Take the median of each column by arm, rounding cost only at display.

| Median | Without hooks | With hooks |
| --- | ---: | ---: |
| Wall time | 36.47 s | 31.33 s |
| Tool calls | 11 | 8 |
| Reported API cost | $0.280 | $0.268 |
| Input tokens | 16 | 10 |
| Cache creation tokens | 23,048 | 21,265 |
| Cache read tokens | 136,485 | 77,832 |
| Output tokens | 3,639 | 3,057 |

`elapsed` measures wall seconds around the CLI, including hooks. `duration`
is CLI-reported milliseconds. `calls` counts assistant tool_use blocks and
`read` counts Read invocations. Cost in USD and token fields come from
the final result. Cache reads can count the same prefix on many turns.
Each run succeeded with a nonempty answer and no permission denials.
All 11 hooked runs had three UserPromptSubmit responses including a
`[PIXEL:BRIEF]` marker. All controls had zero. Tracked files stayed clean.

Wall times overlapped (25.75–48.64 s without hooks, 25.45–37.29 s with).
Shared provider caches, other machine load and model variability can shift
the result. This checks delivery and resource use on one task. We did not
grade answers, infer use from delivery or reconcile invoices. The historical
recording below allowed manual Pixel calls. Here the tool allowlist isolates
the hooks. Its old “tokens read” metric cannot be reconstructed from usage.

### Replay

Use the task from `docs/motion/scripts/record-demo.sh` verbatim on stdin.

> Task: retry a leased push when the remote branch moved. Before anyone edits anything, find the files that would need to change and list them, most important first, with one line each on why. Do not edit any file.

Generate settings once with `HOME="$scratch" pixel setup --agent claude --yes --json`
in an empty home. Copy only the `hooks` key of its .claude/settings.json to
hooks.cfg, prefixing each hook command with
`env HOME=$scratch XDG_CACHE_HOME=$scratch/cache` (absolute spaceless paths).
Use a fresh directory per run. Fetch the v0.5.0 commit from the local Pixel
clone, remove the demo and commit the removal. Check that the resulting
tree is `9b1a365d9c7c2de5cc7989f74164e5da888b449d` for both arms.

```bash
git init -q -b main
git fetch -q "$pixel_clone" aaa1a3b3ab35491dfe39a81661c6f50d6ca97bd2
git checkout -q FETCH_HEAD
git rm -qr docs/motion
git -c user.name=demo -c user.email=demo@localhost commit -qm "demo: drop the demo's own sources"
export PIXEL_SESSION_ID="demo-$arm-$pair"
HOME="$scratch" XDG_CACHE_HOME="$scratch/cache" pixel prepare-repo .
args=()
if [[ $arm == pixel ]]; then args=(--settings "$scratch/hooks.cfg"); fi
DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 \
  claude -p --model claude-opus-5-5 --effort medium --setting-sources '' \
  --disable-slash-commands --strict-mcp-config \
  --append-system-prompt 'Always write your final answer in English.' \
  --tools Read,Grep,Glob --permission-mode dontAsk --allowedTools Read,Grep,Glob \
  --max-budget-usd 1 --output-format stream-json --verbose --include-hook-events \
  --no-session-persistence "${args[@]}" < "$task_file"
HOME="$scratch" XDG_CACHE_HOME="$scratch/cache" pixel daemon stop .
```

Run serially with pixel first in odd pairs, vanilla first in even pairs.
Keep only the usual home, PATH, user, temporary directory, language, login,
shell and terminal variables before adding the trial settings. Preserve CLI
authentication outside the hook home. The receipt excludes raw transcripts.

## Historical recording before the prompt brief

Eleven runs per arm on the same low-research scoping task, with Claude Opus
5.5 at medium effort. The comparison was without Pixel versus Pixel's
`pixel install` hooks. Medians are:

| Metric | Without Pixel | With Pixel hooks | Change |
| --- | ---: | ---: | ---: |
| Duration | 42.9 s | 47.6 s | +11% |
| Tokens read | 11,945 | 13,350 | +12% |
| Provider-reported API cost | $0.283 | $0.372 | +31% |
| Pixel calls per run | 0 | 0–4 observed | — |

The trial therefore found higher duration, read volume and provider-reported
cost with hooks on this task. Pixel was called at most four times in a run;
the range is not a median. This is evidence about one task and setup, not a
general claim that Pixel slows agents or increases their costs. It does not
show that every task benefits from repository context.

### Reproducing the run

The 22 runs were recorded with the repository's own demo recorder, at the
`v0.5.0` tag, in a clean worktree, with the same isolation `record-demo.sh`
gives every run (its own copy of a fresh repository holding only that ref's
history, its own daemon and `PIXEL_SESSION_ID`):

```bash
cd docs/motion
REF=v0.5.0 EFFORT=medium scripts/record-demo.sh <out-dir> 11 claude-opus-5-5
```

The command is the provenance of the medians above: model `claude-opus-5-5`,
effort `medium`, 11 reps per arm, arms `vanilla` (no Pixel) and `pixel` (the
hooks `pixel install` writes). Re-running it reproduces the run identity; the
medians are a property of the model's responses on that task, not of the
script.

### What is established

- The 22 runs were completed at the `v0.5.0` tag in a clean worktree.
- All 22 responses were in English, and none read the demo files.
- The model, effort, task, arms, sample counts and medians above were reported
  for this trial.
- Costs are provider-reported, not independently reconciled against invoices.

### Provenance limits

The raw run bundle is not archived in this repository. The exact trial date,
per-run records and distributions, exact CLI/harness versions beyond the
`v0.5.0` worktree tag, and the token-counting method are unavailable here.
Consequently, these medians cannot be independently recomputed from the
repository, and the reported token counts should not be treated as billed
provider tokens. No confidence interval or significance test is available.
