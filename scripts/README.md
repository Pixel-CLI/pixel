# scripts/

Every script runs from the repo root. Shell scripts find `pixel` the same
way: `$PIXEL_BIN`, else the installed binary (`command -v pixel`, a
mise/asdf shim, Homebrew or `~/.cargo/bin`), else `target/dev-release/pixel`
then `target/release/pixel`. Install a build that matches the tree with

```bash
pixel self-update --repo . --build "cargo build --profile dev-fast -p pixel-cli"
```

or with `--profile dev-release` before running a benchmark
(never `cp` into `~/.local/bin` by hand; see CONTRIBUTING.md "Optional local install verification").

## Gates and contracts (CI runs these)

| Script | Run | What |
| --- | --- | --- |
| `gates.sh` | `scripts/ci/gates.sh [--force]` | fmt, clippy, nextest/test with laptop-safe defaults; exits 0 without compiling when nothing Rust-affecting changed |
| `test-codeql-policy.py` | `python3 scripts/test-codeql-policy.py` | three real PR scans; Rust only after merge, nightly or manually; trusted cache writes |
| `coverage-nightly.py` | called by Coverage CI | skip instrumentation only after a successful scheduled measurement of the same main SHA |
| `test-coverage-nightly.py` | `python3 scripts/test-coverage-nightly.py` | unchanged main, failures and scheduled-only coverage |
| `test-pre-push.sh` | `sh scripts/test-pre-push.sh` | publication starts no local validation or fetch |
| `test-gates.py` | `python3 scripts/test-gates.py` | contract of `gates.sh` (stub cargo in a throwaway repo) |
| `mutants-gate.py` | `python3 scripts/ci/mutants-gate.py --diff pr.diff --list mutants-list.txt` | the `Mutants` plan/report script; sizes the shard matrix and deals each shard a runner from the `PIXEL_MUTANTS_SHARD_RUNNERS` pool (JSON array of `runs-on` values, round-robin; GitHub-hosted when unset) |
| `test-prepare.py` | `python3 scripts/test-prepare.py` | contract of `.agents/skills/release/prepare.sh`: its pull request listing and its refusal of a cut that leaves a public claim stale (stub gh/cargo, disposable repo, needs `jq`) |
| `test-install.py` | `python3 scripts/test-install.py` | contract of `install.sh` (fake curl/uname, local tarball) |
| `test-clean.py` | `python3 scripts/test-clean.py` | contract of `clean.sh`, mostly what it must *not* remove (disposable repo with a second worktree) |
| `test-pr-swarm.py` | `python3 scripts/test-pr-swarm.py` | contract of `pr-swarm.sh` (stub `gh`/`rmux`/`claude`, real git in a throwaway repo): idempotency, a `gh` outage never tearing down, merge/teardown rails, branch-rename retitling and agent-name derivation |
| `verdict-gate.py` | `NEEDS_JSON=... python3 scripts/ci/verdict-gate.py` | judges ci.yml's `Record the green verdict` job: a `failure` or `cancelled` lane fails, a `skipped` lane passes only when the change filter says it does not apply, an unmapped lane fails closed |
| `test-verdict-gate.py` | `python3 scripts/test-verdict-gate.py` | contract of `verdict-gate.py`: green, failed, cancelled, applicable-but-skipped and unknown lanes, and the job's `needs` list matches the lane table |
| `verify-action-pins.py` | `python3 scripts/ci/verify-action-pins.py` | every `uses:` in `.github/` pinned to a full commit SHA with a `# <ref>` comment (or local, or a docker digest); unparsed forms fail closed |
| `test-verify-action-pins.py` | `python3 scripts/test-verify-action-pins.py` | contract of `verify-action-pins.py`: tags, short SHAs, missing comments and quoted or flow forms refused, this repository's workflows accepted |
| `cancel-stale-runs.sh` | `scripts/ci/cancel-stale-runs.sh [--branch NAME \| --closed \| --all] [--older-than MINUTES] [--apply]` | prints, or with `--apply` cancels, queued and in-progress runs: `--branch NAME` those of one head branch (`cancel-stale.yml` passes the closed pull request's head), `--closed` pull-request runs whose branch has no open pull request (`cancel-stale.yml`, every ten minutes), and `--all` every run, `main` pushes included, as a manual backlog purge (`--older-than` limits it). In every mode it spares both board workflows and its own run. `test-cancel-stale-runs.py` covers the sweep and `test-board-sync.py` checks the board updates |
| `check-advisory-ignores.py` | `python3 scripts/ci/check-advisory-ignores.py` | `deny.toml`'s `[advisories] ignore` and `osv-scanner.toml`'s `[[IgnoredVulns]]` (read by OpenSSF Scorecard) name the same advisories, every entry in either file once and with a reason; run by the `deny` CI job |
| `test-check-advisory-ignores.py` | `python3 scripts/test-check-advisory-ignores.py` | contract of `check-advisory-ignores.py`: an acceptance missing from either file, an entry without a reason (deny.toml's bare-string form included) or a duplicate id fails, this repository's two files pass |
| `install.sh` | `curl -fsSL https://github.com/Pixel-CLI/pixel/releases/latest/download/install.sh \| sh` | end-user installer, published as an asset of every release: latest GitHub release, checksum, runs the binary, atomic rename into `$PIXEL_INSTALL_DIR` (default `~/.local/bin`), appends that directory to `$GITHUB_PATH` when set |
| `homebrew-formula.py` | `python3 scripts/release/homebrew-formula.py <tag> <artifacts> <out>` | run by `release-build.yml`: writes the tap's `pixel.rb` and the two Linux bottles (the musl binary as a keg, reproducible) from the release archives |
| `test-homebrew-formula.py` | `python3 scripts/test-homebrew-formula.py` | contract of `homebrew-formula.py` (synthetic archives, `fixtures/homebrew/pixel.rb.template`) |
| `release-sbom.py` | `python3 scripts/release/release-sbom.py <raw.cdx.json> <cargo-tree.txt> <tag> <target> <out>` | run by `release-build.yml`: narrows cargo-cyclonedx's SBOM of the `pixel` binary to the crates `cargo tree -p pixel-cli` compiles for that target and feature set, refusing a compiled crate the SBOM misses or an SBOM of another version or target |
| `test-release-sbom.py` | `python3 scripts/test-release-sbom.py` | contract of `release-sbom.py` (synthetic cargo-cyclonedx output and `cargo tree` listing) |
| `homebrew-core-formula.py` | `python3 scripts/release/homebrew-core-formula.py <tag> <source-tarball> <out>` | run by `release-build.yml`: writes `pixel-core.rb`, the homebrew-core formula that builds pixel from the tag's source archive (see `docs/homebrew-core.md`) |
| `test-homebrew-core-formula.py` | `python3 scripts/test-homebrew-core-formula.py` | contract of `homebrew-core-formula.py` (`fixtures/homebrew/pixel-core.rb.template`); `.github/workflows/homebrew-core.yml` builds and audits the formula |
| `refresh-guidelines.sh` | `scripts/dev/refresh-guidelines.sh` | re-download the vendored Rust guidelines; exit 1 when rule headings moved |

## Disk

| Script | Run | What |
| --- | --- | --- |
| `clean.sh` | `scripts/dev/clean.sh [build\|index\|cache\|bench\|all] [--dry-run]` | reclaim what this checkout can rebuild, across every worktree `git worktree list` reports. `--help` documents each scope and what getting it back costs |

The `justfile` is a front end for it: `just disk` is `clean.sh all --dry-run`,
`just clean` is the build scope, `just clean-index` / `clean-cache` /
`clean-bench` / `clean-all` are the others. Start with `just disk`: it prints
the exact list the other recipes would remove and removes nothing. The recall
corpus and `~/.local/state/pixel` are never touched by any of them.

## Worktrees and panes

| Script | Run | What |
| --- | --- | --- |
| `pr-swarm.sh` | `scripts/dev/pr-swarm.sh reconcile [--wait N\|--no-wait] [--dry-run] \| status \| up <PR> [--worktree] \| down <PR> [--force] \| watch \| hook-session-start` | one rmux pane per open-PR worktree, each a `claude -n pr-<N>-<slug>` session sitting in that PR's tree; `reconcile` diffs the open PRs against panes titled `PR#<N>` and creates, retitles or tears down (`status` is read-only). Wired to SessionStart by `.claude/settings.json`; rails in `.agents/rules/pr-swarm.md` |
| `ultima-arena.sh` | `scripts/dev/ultima-arena.sh [--skip-install] [--seed 42]` (or `just ultima-arena`) | starts Claude, Codex, pi, agy and Devin beside the current Herdr operator pane, dispatches the same prompt to all five, and stops each turn once brief delivery and matching Pixel metrics are evidenced. Saves dated JSON/Markdown receipts, transcripts and `run.log` in gitignored `eval/arena-results/`; `README.md` there indexes run numbers, dates and commits. `--self-test` runs offline without models; `abort` closes only this workflow's panes. |

## Vendored code

| Script | Run | What |
| --- | --- | --- |

## Optional local smoke and audits

| Script | Run | What |
| --- | --- | --- |
| `pixel-smoke-test.sh` | `scripts/dev/pixel-smoke-test.sh` | the installed binary end to end: `--version`, that each hook verb an earlier release registered (`guard`, `session-start`, `prompt-submit` and the rest) exits 0 with nothing on stdout, `doctor --json`, the install surface, help of the mandatory workflows. Read-only. `PIXEL_SHELL=fish` when `doctor` must ask another shell for `pixel` |
| `system_audit.py` | `python3 scripts/bench/system_audit.py --pixel target/dev-release/pixel --output /tmp/audit.json` | every CLI leaf against a disposable repo and `$HOME` (retrieval, mutations, sniper, hooks, tasks); JSON report, exit 1 on any FAIL. About one minute |
| `system_audit_recall.py` | `python3 scripts/bench/system_audit_recall.py target/dev-release/pixel --output /tmp/recall-audit.json` | recall index/search/ask/export, both daemons, install/uninstall/doctor/migrate/upgrade in a disposable `$HOME`; no network, no model download |

Both audits set `PIXEL_DAEMON_AUTO_START=0` and clean up after themselves;
`pgrep -fl "pixel daemon"` afterwards must print nothing.

## Demos and benches (need a terminal; the benches need `claude` logged in)

| Script | Run | What |
| --- | --- | --- |
| `bench-read-savings.sh` | `scripts/bench/bench-read-savings.sh` | the whole file vs `pixel list-signatures` on well-known large files pinned to a commit (bytes ÷ 4); needs `curl` and network, no agent, under a minute. Rows in `website/data/read_savings.toml`, method in `docs/bench/read-savings.md` |
| `problem-trace.py` | `python3 scripts/bench/problem-trace.py > website/data/problem_trace.toml` | the home Problem chapter trace: the median-call run of the `vanilla` arm archived in `docs/bench/problem-trace/` (recorded with `docs/motion/scripts/record-demo.sh`), commands shortened, each call classed as search, read or other. Method and both arms in `docs/bench/problem-trace.md` |
| `scope-packet.sh` | `scripts/dev/scope-packet.sh > docs/bench/problem-trace/packet.txt` | reproduces the task packet the `pixel` arm of that recording received: rebuilds the recorded repository like `record-demo.sh` and feeds the recorded prompt to the prompt-submit hook; refuses any binary but the recorded one (`meta.txt`) |
| `scope-board.py` | `python3 scripts/dev/scope-board.py > website/data/scope.toml` | the home Scoping board: the packet's P0/P1 files with their positions in the recorded tree, the index size, and the files every `pixel` run named that the packet left out. Method in `docs/bench/problem-trace.md`, "The Scoping board" |
| `bench-brief-gate.py` | `python3 scripts/bench/bench-brief-gate.py --pixel target/dev-release/pixel --repo <fixture> --split dev` | the prompt-submit brief on the labelled set `eval/brief-gate/prompts.jsonl`: gate precision, recall and F1 (by language, source and kind), false positives on ops and chat prompts, file recall@8 and p50/p95 latency, from `pixel brief` per prompt; no agent. `--check-set` validates the set, `--self-test` the parser and metrics (CI runs both). Fixture, definitions and baseline in `docs/bench/brief-gate.md` |
| `brief-gate-sweep.py` | `python3 scripts/bench/brief-gate-sweep.py --bin target/dev-release/pixel` | every question of `eval/brief-bench` (clones prepared by `brief-bench.py prepare`) through `pixel brief --json`, one at a time: ✅ when a brief rendered, ❌ with the gate, reason and answer count when nothing did, then the count and the load average. A ✅ says nothing rendered empty, not that the brief is right, and `pixel brief` runs in the 750 ms command window where the hook has 3000 ms; no agent |
| `bench-brief-excerpt.py` | `python3 scripts/bench/bench-brief-excerpt.py --pixel target/dev-release/pixel --repo <indexed checkout> --split dev` | the answer excerpts of confident briefs on the English rows of `eval/brief-gate/prompts.jsonl` with `expected_files`: files@1, excerpt@1 and @2, and how often and how precisely a brief keeps the "Answer from this evidence" directive, from `pixel brief --json` against a warm daemon; no agent. `--self-test` runs in CI |
| `bench-brief-spans.py` | `python3 scripts/bench/bench-brief-spans.py --pixel target/dev-release/pixel --repo <fixture checkout> --split dev` | annotated-reference file/line precision, recall and F0.5 for source actually shown, overall and by question shape; bytes and CLI wall time, failures included. Preserves legacy span/pointer hit counts. Requires the clean pinned fixture and validates all gold paths and line bounds before retrieval; records input hashes. Suggested reads earn no source credit. Labels are not exhaustive relevance judgments or proof of answer correctness. `--self-test` runs in CI; no agent |
| `excavation-count.py` | `python3 scripts/bench/excavation-count.py --arm off='runs/off/*.jsonl' --arm on='runs/on/*.jsonl'` | native exploration calls (Grep, Glob, Read, exploring Bash) an agent made before its first edit or its answer, from Claude Code and pi transcripts; the metric of the brief-off versus brief-on A/B in `docs/bench/brief-gate.md`. `--self-test` runs in CI |
| `ab-brief-live.py` | `python3 scripts/bench/ab-brief-live.py run --run-id <id> --arms off,old,new` | the live brief A/B on the real `claude -p`: brief off, baseline brief and candidate brief on the same prompts, a frozen binary, fixture and daemon per side, user-level hooks kept out, randomised order, up to 4 concurrent; per run the native exploration, tool calls, tokens, wall time, brief tier and whether the answer cites an expected file. `setup`, `select`, `probe`, `run` and `report` subcommands; protocol, flags and limits in `docs/bench/brief-ab.md`. `--self-test` runs in CI |
| `brief-parts-live.py` | `python3 scripts/bench/brief-parts-live.py --binary target/debug/pixel` | live proof that a brief split over `brief_parts` hooks reaches a real `claude -p` whole (three sessions: split, one oversized hook, split again): a debug build forces a three-part brief ending in `PIXEL-PART-MARKER-K-OF-3` lines and the model echoes the markers it can see; the one-hook control shows Claude Code's 10,000-character cap. Issue #906 |
| `pixel-vs-manual.sh` | `scripts/bench/pixel-vs-manual.sh [repo]` | five retrieval tasks, grep/git vs pixel, timings side by side; no agent. Indexes the repo on first run |
| `pixel-excavate-demo.sh` | `scripts/dev/pixel-excavate-demo.sh /path/to/repo` (`PHRASE=…`) | history archaeology, `git log -S` vs `pixel dig-history`; the repo needs `pixel build-index --history` once |
| `pixel-demo.sh` | `SCENARIO=scope scripts/dev/pixel-demo.sh [repo]` | one `claude -p` scenario, baseline (`--safe-mode`, pixel hooks stripped) vs pixel; a few minutes |
| `pixel-bench.sh` | `N=3 scripts/bench/pixel-bench.sh [repo]` | the 4-scenario A/B matrix; 10 to 40 minutes, results in `docs/bench/pixel-bench-results.txt` |
| `pixel-bench-isolated.sh` | `scripts/bench/pixel-bench-isolated.sh [N]` | pixel's doctrine alone vs a blank agent, both under `--safe-mode`; run `pixel-bench.sh` once first (it writes the prompt files) |
| `harness-recorder.sh` | `HARNESS_OUTDIR=target/recordings scripts/dev/harness-recorder.sh --provider claude --scenario scope --gif [--post PR]` | record a harness run (Claude Code or Codex, pixel arm wired like `pixel-demo.sh`) under `asciinema rec`: `harness-<provider>-<scenario>.cast` + `.txt` transcript + `.gif` (agg) + `meta.json`, then `--post` a PR comment with the stats table and transcript and a gist of the `.cast` for replay. Scenarios are the four demo prompts plus `rns` (the harness retrieval smoke checklist). `--upload` posts the `.cast` to an asciinema server you have authenticated against (`asciinema auth`). Needs `asciinema` and `python3` (`--gif` needs `agg`: `brew install asciinema agg`); `gh` only with `--post` |
| `test-harness-recorder.py` | `python3 scripts/test-harness-recorder.py` | contract of `harness-recorder.sh` (stub asciinema/agg/gh/claude/codex: cast header, transcript replay, pixel-call counting, PR-comment body, gh-less `--post` refuses) |
| `codex-pixel-ab.sh` | `scripts/bench/codex-pixel-ab.sh --prompt 'Does Pixel help with this repository question?' [--pixel-policy advisory\|enforce\|classify]` | opens an unattended tmux A/B run in two isolated worktrees at one committed SHA: raw Codex (`--ignore-user-config`, rules and hooks off) beside Codex with a project-local candidate Pixel install. `enforce` recreates the historical PreToolUse guard experiment only in the Pixel arm; `classify` saves a three-way routing decision and enables enforcement only when Pixel wins its `--classify-min-confidence` threshold (default 0.60), otherwise runs a clean control-equivalent arm. The panes end on `report.md`, which records policy, classifier evidence, exits, wall time, transcript Pixel retrieval commands, prompt/base hashes and answer files. Requires `codex` already authenticated, tmux and a candidate `pixel`; local source changes are excluded with a visible warning and live model use may edit only disposable worktrees. |
| `test-codex-pixel-ab.ts` | `bun scripts/test-codex-pixel-ab.ts` | wiring contract of `codex-pixel-ab.sh` with stub tmux/Codex/Pixel and a temporary committed git repository; asserts a paired report is produced without a live model. |

## Zero-call loop: the brief bench and the probes

Every tool below reads its questions through `scripts/bench/tool-census/question_source.py`. The default source is the
public bench, `eval/brief-bench/` (56 answer-only questions on 7 pinned public repositories, with the oracle lines
of each and the plain-Codex baselines of `baselines.jsonl`): `--questions <file.jsonl>` names another file, and
`--census-db <census.db>` swaps in the private census (local only, its 20 prompts are never committed). State
(`cache/`, `ws/`, `score/`, `zero-calls/`) lives under `--root`, default `$PIXEL_CENSUS_ROOT`, else
`$TMPDIR/pixel-tool-census`. No tool needs the census, a particular home directory or a scratch path of one account.

| Script | Run | What |
| --- | --- | --- |
| `brief-bench.py` | `python3 -I scripts/bench/brief-bench.py check` | lints the bench (CI): count, ids, pins, fields, baselines, no census prompt. `prepare` clones the pinned repositories, `baseline` records plain-Codex aggregates |
| `brief-check.py` | `python3 -I scripts/bench/brief-check.py <id> --bin <pixel>` / `--all` | no LLM, seconds per question: `pixel brief` in a reused indexed clone, then the recorded calls replayed against it (covered or residual); bench baselines when no stream was recorded, `no recorded trace` otherwise |
| `brief-zero-calls.py` | `python3 -I scripts/bench/brief-zero-calls.py --brief-bin <pixel> --arm both --only <id>` | the live test: Codex or Claude on each question with and without the hooks, tool calls counted from the event stream, compared with the baseline column |
| `brief-zero-calls.py --acceptance-run` | `python3 -I scripts/bench/brief-zero-calls.py --acceptance-run <run> --quality-reviews <reviews.jsonl>` (repeat the run flag) | verifies frozen paired aggregates and hash-bound source reviews; full-set acceptance needs three quality-passing, completely delivered zero-call pairs per question |
| `probe-test.py` | `python3 -I scripts/bench/probe-test.py <probe> [--live]` | judges a probe (`probes/<name>/`): contract, determinism, coverage before and after, neighbours; `--check-all` runs in CI |
| `step-parity.py` | `python3 -I scripts/bench/step-parity.py <name> --bin <pixel built before the port>` | a probe ported to a Rust step: `probe-test` on the script and on the step, then whether each merged the same bytes into every question's brief |
| `probe-translate.py` | `python3 -I scripts/bench/probe-translate.py <id> --bin <pixel>` | what each call of a no-brief session needed, whether the brief or a probe covers it |
| `probe-loop.py` | `python3 -I scripts/bench/probe-loop.py --prompt "<question>" --repo <path>` | the whole probe loop on a plain prompt (adhoc question, git-ignored) |
| `probe-equivalence.py` | `python3 -I scripts/bench/probe-equivalence.py --bin <pixel> --home <fake home>` | the native brief with probes equals the Python reference chain (`probe-chain.py`) |
| `tool-census/score_brief.py` | `python3 -I scripts/bench/tool-census/score_brief.py --bin <pixel>` | offline scorer: how much of each question's oracle lines a brief quotes; `compare A.json B.json` |
| `bench/brief-recall.py` | `python3 -I scripts/bench/brief-recall.py extract --since <ISO> --out rows.jsonl`, then `score --labels <labelled.jsonl> --bin <pixel> --out <dir>` | labelled replay of real prompts through the prompt-submit brief (issue #1032): project and follow-up recall, precision, hit@8; stops each repository's daemon first and exits 1 when another binary served a repository; results in `docs/bench/brief-recall-2026-10-18/` and `-unit3/` |
| `tool-census/run.py`, `oracle.py`, `extract.py`, `classify.py` | `python3 -I scripts/bench/tool-census/run.py --self-test` | the private census (#905): vanilla Claude Code runs, the oracle experiment, the transcript extractor and its classifier. `run.py` also carries the agent launch (env whitelist, `pixel` shim, quota guard) the live tools reuse; `manifest.json` stays local |

`--self-test` of each runs in CI; `brief-check.py` and `probe-test.py` carry an end-to-end test on a throwaway pinned
repository and a fake binary, so the bench path is exercised with no network and no agent.

The pixel arm of the `claude -p` benches is given the deployed agent prompt
(`~/.local/share/pixel/agent-prompt.md`, the bundled
`crates/pixel-setup/assets/pixel-agent-prompt.md` when nothing is
installed) through `--append-system-prompt-file`, exactly as the `claude`
shell wrapper written by `pixel setup` does. The scripts call `claude` by
path, so a fish/zsh wrapper function never applies to them; without the
flag the "with pixel" arm would run without pixel's instructions.

`mutants-nightly-range.py` selects the cumulative main diff from completed campaign checkpoint metadata and writes a checkpoint only for fully judged outcomes. `test-mutants-nightly-range.py` tests replay, no-change skips, and checkpoint integrity.
