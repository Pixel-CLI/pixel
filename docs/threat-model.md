# Pixel threat model

This document is Pixel's threat model and attack surface analysis (OpenSSF
Baseline OSPS-SA-03.02). It names what an attacker could want from Pixel,
who can reach which entry point, what the code does about each threat today,
and what is left. It was written from the source on `main` after v0.6.1
(2026-10); every mitigation below names the function, constant, path or
workflow that implements it, as the code spells it, so a reader can check it.

[SECURITY.md](../.github/SECURITY.md) is the short policy: supported versions, how to
report a vulnerability, how to verify a release. [ARCHITECTURE.md](../ARCHITECTURE.md)
is the map of crates, on-disk state and the daemon wire contract this document
builds on. [assurance-case.md](assurance-case.md) builds on this document in
turn: the security claims, the design principles and the common weaknesses
it counters. A suspected vulnerability goes to the private advisory link in
SECURITY.md, never to an issue or a pull request against this file.

Statuses used below:

- **Mitigated**: a control in the code addresses the scenario as described.
- **Partial**: a control exists but leaves a named gap.
- **Accepted**: no control, by design or because the trust boundary is
  elsewhere; the residual risk is stated.
- **Withdrawn**: the mechanism the scenario needs no longer exists.

## 1. Scope and assets

Pixel is a local CLI (`crates/pixel`, binary `pixel`), a per-repository
daemon (`pixel-daemon`) reached over a Unix socket, hooks it installs into
coding agents (`pixel-setup`), and the release chain that ships the binary.
Out of scope: the agent hosts themselves (Claude Code, Codex, Pi, …), the
model providers, and the website under `website/`.

| Asset | Where | Why it matters |
| --- | --- | --- |
| Source and history of indexed repositories | the working tree, read through `pixel-git::GitRunner` and the walkers in `pixel-index`/`pixel-graph` | confidentiality of code the user did not mean to share; integrity of what the agent is told about it |
| Per-repository index and sidecars | `.pixel/` (ARCHITECTURE.md, "On-disk state"): `base.shard`, `delta.shard`, `graph.v2.db` (`pixel_daemon::api::GRAPH_DB_FILE`), `history.db`, `code-vectors/`, `targets.json`, `regions.json`, `actions.jsonl`, `diagnostics-v1/`, `brief-decisions.jsonl`, `brief-feedback.jsonl`, `brief-sessions/`, `edit-hooks/`, `config.yaml`, `tasks/` | what the agent reads as ground truth; `actions.jsonl` and `brief-decisions.jsonl` (the typed prompt, or a bounded excerpt from a paste-only prompt) can hold secrets; `brief-feedback.jsonl` holds repository paths and counts only; `brief-sessions/` holds hashes of paths and line numbers; `edit-hooks/` holds declaration names and headers, caller paths, lines and content hashes; `regions.json` is evidence for harness orchestration (agent count, scheduling, merging), never an action recommendation |
| Machine-wide state | `$XDG_STATE_HOME/pixel/brief-turns/` (hashed session routing), `~/.pixel/config.yaml` (remote keys), `~/.pixel/setup-receipt.json` (original setup-edited configuration, potentially including keys), `~/.pixel/plugins/`, `~/.pixel/trusted.toml` and `~/.pixel/plugins.toml` (the plugin host's installs, trust records and network opt-ins), `~/.local/share/pixel/flows/` (fill values: passwords, OTPs), `~/.local/share/pixel/recall/` (agent transcripts), `~/.local/share/pixel/prompts/<project-id>.jsonl` (`pixel prompts`: every repository's typed prompts and brief decisions, key-shaped words masked), `~/.local/share/pixel/models/`, `~/.local/state/pixel/` (`pixel-ops` journals, snapshots, locks; the `pixel-session` error sink) | secrets at rest, and transcripts that quote them |
| Daemon socket | `pixel_daemon::daemon::socket_path`: `$XDG_RUNTIME_DIR` or `~/.cache/pixel/sockets/` (0700) on every platform, `/tmp/pixel-<hash of HOME>/` (0700, owner-checked) when that path would not fit `sockaddr_un` | any client of the socket can ask for git mutations on the repository |
| Agent configurations | what `pixel setup` writes: `~/.claude/settings.json`, `$CODEX_HOME/hooks.json`, the Pi package under `~/.local/share/pixel/pi-package/` and its entry in Pi's `settings.json`, the `pixel` skill (`skills/pixel/SKILL.md`) under the agent config dirs and the cross-harness `~/.agents` (read by every agent that loads personal skills from `~/.agents/skills`, Copilot CLI and Amp among them), the optional classify helpers once accepted (`skills/pixel-classify/` under the agent config dirs, the Pi package `~/.local/share/pixel/pi-classify/`); `--repo` writes only `.pixel/config.yaml`. `pixel install` adds a plugin's delivered `skill` file (`skills/<plugin>/SKILL.md`) into the same agent config dirs, user tier only. The Antigravity IDE and CLI Pixel plugin dirs carry the `pixel` skill and the metrics hook; where OpenCode is configured, `plugins/pixel-brief.js` under its config dir (`~/.config/opencode`, or `$XDG_CONFIG_HOME/opencode`) runs the prompt-submit brief and shows Pixel's metrics in chat | a hook command runs with the user's privileges on every agent tool call |
| User secrets | provider keys (`OPENROUTER_API_KEY`, `OLLAMA_API_KEY`, `DEEPSEEK_API_KEY`, `OPENCODE_API_KEY`, `TYPESAFE_API_KEY`, `CLOUDFLARE_API_TOKEN` (or `CLOUDFLARE_AUTH_TOKEN`), `PERPLEXITY_API_KEY`, `remote_keys` in the global config, or secrets read from a configured Infisical project) | credential theft, billing abuse |
| Benchmark credentials | OAuth storage or an explicitly selected Claude gateway settings file read by `eval/claude_skill_pair.py` | credentials must reach only the selected model connection and stay out of benchmark receipts |
| Release chain | tags `v*`, `.github/workflows/release.yml` and `release-build.yml`, the `HOMEBREW_TAP_TOKEN` and `VT_API_KEY` secrets, the build-provenance attestation, `scripts/release/install.sh`, the Homebrew tap | a tampered release runs on every user's machine |
| CI | `.github/workflows/*.yml`, the `PROJECTS_TOKEN` secret, the self-hosted runner named by the `PIXEL_RUNNER_LABELS` repository variable | a foothold in CI is a step towards the release chain |

## 2. Actors and trust boundaries

| Actor | Trust | Reaches Pixel through |
| --- | --- | --- |
| The user | trusted: Pixel acts with the user's privileges | the CLI, `pixel setup`, the global config |
| The coding agent and the model driving it | semi-trusted: acts with the user's privileges, and can be steered by prompt injection from anything it reads, including Pixel's own output | CLI arguments, hook payloads, the daemon socket |
| Repository content | untrusted when the repository is not the user's own: files, commit messages, branch names, a committed `.pixel/` or `.codex/`, git configuration that came with an archive | the walkers, tree-sitter, git, every sidecar reader |
| Other processes of the same user | trusted by the operating system; not distinguished by Pixel | the daemon socket, every file Pixel writes |
| Other local users | untrusted | file and socket permissions only |
| Network services | untrusted for integrity, trusted with what is sent to them | Hugging Face, the classify endpoints (including `api.typesafe.ai`, `api.cloudflare.com` for Clef-flash on Workers AI, and a user-configured Ollama host for Clef-flash through Ollama), a configured Infisical host (default `app.infisical.com`, sent the bearer token), the web-search endpoints, `github.com` release checks, `ollaya.dev` |
| Contributors | untrusted until review | pull requests, which CI builds and tests |
| Maintainers | trusted ([GOVERNANCE.md](../.github/GOVERNANCE.md)) | merges, tags, repository secrets and settings |

The boundaries a change can cross, referred to below as B1 to B7:

```text
 hostile repo ──B1──▶ pixel (parse, index, git) ──B3──▶ agent context (prompt)
 agent/model  ──B2──▶ pixel CLI / hooks
 same-user process ──B4──▶ daemon socket ──▶ git mutations on the repository
 pixel setup ──B5──▶ agent configs (hooks run on every tool call)
 pixel ◀──B6──▶ network (models, classify, web search, release check)
 contributor ──B7──▶ CI ──▶ release ──▶ every user's machine
```

## 3. Attack surface by entry point

### 3.1 CLI arguments (B2)

clap parses argv in `crates/pixel/src/main.rs`; the agent chooses most
arguments. Paths and patterns are passed to library code, never to a shell.
Outside the hooks (3.3), two paths run a shell on purpose: `pixel self-update
--build "<cmd>"` (`sh -c`, default `cargo build --release -p pixel-cli`) and
the update prompt's `update_notice::run_upgrade` (`sh -c` on the command
`update_notice::upgrade_hint` builds). Each invocation is recorded in `.pixel/actions.jsonl`
through `logged_args` (`crates/pixel/src/main.rs`). Stdout is capped at
256 KB (`PIXEL_OUTPUT_CAP_BYTES`).

`pixel report` bypasses logging and release checks. It checks the sidecar,
reads bounded tails of regular local journals and projects numbers, numeric
version triples, built-in commands, bundled probe names, known providers
and typed routes and reasons. It uses session keys only to total printed
bytes locally and reads index file lengths from regular file metadata. Raw
records, plugin names, paths, prompts, errors and IDs stay out of the report.
Opt-in progress slots use an owner-only directory and private files. Writers
take a nonblocking lock and refuse occupied, linked or group-readable slots.
Readers accept only known phase labels and the same aggregate vocabulary.
Anyone sharing stdout should first review the aggregates for sensitive patterns.

### 3.2 Daemon socket and protocol (B4)

One NDJSON `Op` per line in, one `Envelope` out (ARCHITECTURE.md, "Daemon and
wire contract"). In `crates/pixel-daemon/src/daemon.rs`: `MAX_REQUEST_LINE`
(64 KiB), `CONNECTION_DEADLINE` (5 s for reading requests on a connection),
a 1 s read timeout, `REPLY_WRITE_TIMEOUT` (5 s per encoded reply),
`MAX_REQUESTS_PER_CONN` (64), `IDLE_TIMEOUT` (30 min). The socket file is
set to 0600 after `bind`; on Linux the fallback directory is set to 0700.
`PROTOCOL_VERSION` (`pixel_daemon::api`, 18) is compared by the CLI's
`classify_ping`: an older daemon is shut down and replaced, a newer one is
left alone and the command runs in process. One writer serves requests in
arrival order; while it is busy, read replicas answer the read-plane ops,
and an opt-in brief graph read (`search`, `resolve`, `meaning`, `symbol`, `skeleton`, `context`, `uses`,
`impact`, `trace`, `evaluate`) or `targets_facts` that sets `stale_ok` even during a watcher
batch. The CLI caller view can also parse a Ruby wrapper from the indexed tree
for a possible continuation through `super`. It checks a relative path
under the root, the bounded file read and the indexed content hash.
The result is query evidence only and cannot add a rename edit.
A replica opens the graph read-only, runs no git and writes nothing,
so the flag changes only how old an answer may be, which the envelope
states (`staleness_ms`, a `STALE_GENERATION` warning). The op set includes git mutations (`publish`, `push`, `ship`,
`branch_op`, `update`, `sync`, `reconcile`), file writes (`rename`), index
rebuilds and `shutdown`. The CLI starts a daemon on demand
(`auto_start_daemon`; `PIXEL_DAEMON_AUTO_START=0` turns that off).

`meaning` takes a free-text question (cut to `MEANING_QUERY_MAX_BYTES`, 1 KiB)
and returns at most `MEANING_MAX_LIMIT` (50) one-line snippets from the
resident code index (ARCHITECTURE.md, "Daemon and wire contract"). A request
reads no file, embeds one question and starts no download; the index is built
on one background thread from the files `search-meaning` would read, under its
caps (`RESIDENT_MAX_FILES`, 512 KiB per file, and `RESIDENT_MAX_BYTES`
accounted construction bytes including projected vectors). Files are admitted
one at a time, exclusions are disclosed in response caps, and vector-cache
segments are streamed with integrity verification. This bounds accumulated
index data, not total process RSS (models, allocator/parser scratch and the
previous publication during refresh are additional). It never reads a path
`credential_path` names. Repeated edits do not grow it for the daemon's
lifetime: a rebuild renumbers the token vocabulary from the live chunks once
the tokens of edited-away text outnumber them (`VOCAB_SLACK`). A same-user client can make the daemon read and
embed the repository by sending it, which it could do with `search`.

### 3.3 Installed hooks (B2, B3, B5)

`pixel run-hook task-event` reads one JSON payload from the agent host on
stdin (ARCHITECTURE.md, hook table). The payload's `cwd`, `tool_input` and
session fields are agent-controlled. `task-event` gates edits and completion for a task contract and, on
`prompt-submit`, returns the bounded `[PIXEL:BRIEF]` evidence block. On
`post-tool-use` it reads the words of a finished search command
(`execution_brief/graph_hint.rs`) to name symbols, and returns their graph
definitions and callers as a `[PIXEL:GRAPH]` block. It never
executes `tool_input.command` and never rewrites or approves a command.

The verbs earlier releases registered (`guard`, `composed-guard`,
`session-start`, `prompt-submit`, `post-compaction`, `post-tool-use`)
no longer parse: `pixel run-hook` prints an error on stderr and exits 0, so a
registration an old install left behind can neither block a host nor add text
to its context.

On a code prompt in a repository with no index, `prompt-submit` also starts
one detached `pixel prepare-repo <root>` (`execution_brief::chain::lazy_index`
through `spawn_detached`): the running binary with fixed arguments, stdin,
stdout and stderr null, in its own process group. The hook neither waits for
the build nor checks that it succeeded, so a later prompt may still find no
index (the build failed or is running) and decline again. The root is the repository the payload's agent-controlled `cwd`
resolves to, the same one the brief reads; a continuation, a prompt with no
code signal, any other decline and `daemon_auto_start` off
(`PIXEL_DAEMON_AUTO_START=0`) start nothing, and the index build lock
serializes overlapping starts. The build is the ordinary indexing of 3.4 and
3.5, writing only under that repository's `.pixel/`.

The active `metrics` hook relays only a finalized Pixel invocation's metric,
correlated to its tool call, rather than a global latest record. Claude Code
and Codex receive a `systemMessage`. Codex requires an exact identity header
from the current tool result matching one finalized command/cwd record; absent
or ambiguous headers are silent, so a failed call cannot claim an earlier
record merely because its arguments match. The tool result remains untrusted
advisory evidence, not authorization or task-completion proof.
Antigravity returns `{}` at `PostToolUse`
and queues the line under its canonical artifact directory, accepted only
beneath the user's `.gemini` directory. `PostInvocation` requires a matching
`conversationId`, verifies the record's `stepIdx` matches its file name, and
accepts only steps at or after `initialNumSteps`. It removes consumed
records before returning an `ephemeralMessage`. Host-provided paths and
conversation identifiers remain untrusted input; this relay executes no
tool command.

The edit hooks (`pixel run-hook edit-event`, `crates/pixel/src/edit_hook.rs`)
exist only while `edit_hooks` is on (`pixel config edit_hooks on` in the
repository's or the global `config.yaml`, or `PIXEL_EDIT_HOOKS=1` for the hook
alone) and a `pixel setup` registered them, as `PreToolUse` and `PostToolUse`
entries for Claude Code, Codex and Devin; with the switch off, setup writes
none and the hook answers nothing. They read the payload through the same
bounded reader as `task-event` (`hook_input::read_hook_payload`, T10) and
execute nothing: `pixel_setup::edit_input::targets` reduces the edit tool's
`tool_input` to file paths and, before the edit, their proposed content. A
path outside the repository, under `.git`, that is itself a symbolic link or
a directory, or a file over 1 MiB (`SOURCE_MAX_BYTES`) is dropped. The
proposed content is parsed in memory by the graph extractor and compared with
the published graph, opened read-only (`impact_read::open_fresh`: a stale or
missing graph answers nothing and is neither built nor repaired). The answer is
one `[PIXEL:EDIT]` or `[PIXEL:STALE-CALLERS]` text of at most 1 200 bytes
(`TEXT_MAX_BYTES`) as `additionalContext`, or nothing once the 1 s `DEADLINE`
has passed; what a session remembers is the `edit-hooks/` sidecar of 3.5.

### 3.4 Repository content: walking, parsing, indexing (B1)

`pixel-index` walks the tree with `ignore::WalkBuilder` (links not followed)
and opens files through `pixel_index::index::open_regular_bounded`, which
refuses a final-component symlink and anything over `MAX_FILE_BYTES`
(4 MiB). `pixel-graph` parses each file with tree-sitter
(`pixel_graph::extract::extract_file`) under the same 4 MiB cap, cancels any
parse still running after `PARSE_BUDGET` (3 s; the file then contributes no
rows), skips files with a NUL in their first `BINARY_SNIFF_BYTES`, and streams full graph builds in bounded batches without a total file-count
cap. Git-anchored shards read committed blobs through `git cat-file` rather
than the filesystem.

The text-index shard builder hashes files in chunks and spills sorted gram
hash/file-ID pairs to `$XDG_CACHE_HOME/pixel/spill` or
`$HOME/.cache/pixel/spill` (`pixel_index::cache::spill_dir`), falling back to
the system temporary directory when the cache directory is unavailable.
`ShardBuilder::spill_run` uses `sidecar::private_dir` and exclusive
`create_new` opens; `SpillFile` removes its file on drop. These temporary
files sit outside the shard cache so cache eviction cannot delete an active
build's runs. Bounded buffers limit retained build memory, but total disk
usage and build duration still grow with repository size; a killed process
can leave spill files behind.

### 3.5 Sidecar files under `.pixel/` (B1)

Pixel reads back what it wrote: shards (`pixel_index::shard::Shard::open`,
bounds-checked against `MAX_FILE_COUNT`, `MAX_GRAM_COUNT`, `MAX_PATH_LEN`
before use), SQLite databases, JSON manifests. `.pixel/` is listed in the
clone's `info/exclude` (`pixel_index::lock::ensure_pixel_gitignored`), which
keeps Pixel's own files out of commits but does not stop a repository from
shipping a tracked `.pixel/`. Since 0.7.0 (GHSA-c9f5-vxc4-wjph), the stores
refuse such a directory before reading it (`pixel_git::sidecar::check`), files
under it are written without following links (`pixel_git::nofollow`,
`SQLITE_OPEN_NOFOLLOW`; the `build.lock` and `graph.lock` lock files through
`nofollow::open_lock`), and a path read from a shard or the graph is used only
inside the repository (`pixel_git::repo_path::confine`); see T6.
Task session lookup uses a bounded, checksummed first journal transaction as
an identity locator, then validates the matching task's complete journal.
The rebuildable task view is not binding authority. Parsed task journals are
cached only within a store instance and invalidated when device, inode, size,
modification time or change time differs. A cached parse cannot establish
validity for a changed or replaced journal.
The daemon keeps the history store it opened (`Service::cached_facts`) and
checks the device and inode of `history.db` before every facts or status
request: the store, and the trust verdict that came with it, are reused only
on that same file. A db written by a checkout, another process or a relinked
`.pixel/` is another file, so it is opened again, `sidecar::check` included.
At the root of a Git worktree, Rust sources with a root `Cargo.toml`
or Ruby sources enable a persistent index by default. Setting the corresponding
`PIXEL_GRAPH_SOURCE_RUST` or `PIXEL_GRAPH_SOURCE_RUBY` to `v1` disables it
for that language. The vendored store keeps this index in `.pixel/.pixel-mvp/`.

`pixel_graph::mvp_adapter::refresh` runs `sidecar::check` before reading
it, the store refuses a `.pixel-mvp` that is a link or not a directory,
treats a link, directory or special file at `graph.db` or its journals as
damage and rebuilds the file, and opens its lock and state files without
following links. Its `tree.rs` runs `git` itself, outside `GitRunner`:
without its timeout or output cap.

The reference manifest (`.pixel/reference.json`, `reference_cmd`) is read back
the same way, but its entries carry revisions that become git argv in
`reference setup`: every revision passes through `pixel_git::validate_ref`
both when an entry is added and when the manifest is loaded, so a
hand-edited manifest cannot smuggle a flag-shaped revision into `git fetch`
(see T8).
The verified-history store (`.pixel/classify-history.jsonl`,
`classify_history::HistoryStore`) follows the same rules: both openers run
`sidecar::check` first, so a tracked or linked `.pixel/` is refused rather
than read; the write path creates `.pixel/` with `sidecar::private_dir`; and
`save` replaces the file through `nofollow::write_replace`, so a pre-planted
`.tmp` symlink cannot redirect the write.
A brief split over several prompt-submit hooks is stored for the parts that
print it under `.pixel/brief-parts/` (`brief_parts`): the file name is the
first 16 hex digits of the SHA-256 of the host's session id (of the empty
string when the host sends none) and the SHA-256 of the prompt, so no host
text reaches a path; the store refuses a `.pixel` or
`brief-parts` directory that is a symbolic link, writes with mode 0600
through `nofollow::write_replace`, and every part-1 write deletes entries
older than one hour. The other parts only read their slice, bounded by
`PART_CHARS`.
The edit hooks keep one file per host session under `.pixel/edit-hooks/`
(`edit_hook.rs`, `SESSION_DIR`), named by the first 16 hex digits of the
SHA-256 of the session id, so no host text reaches a path. A `.pixel` or
`edit-hooks` that is a symbolic link is refused, the file is opened without
following links (`nofollow::open_read`) and read back up to 256 KiB
(`SESSION_MAX_BYTES`; anything larger is ignored), writes go through
`nofollow::write_replace` with mode 0600, and every write deletes the files
older than 24 hours (`SESSION_MAX_AGE`). It holds the declarations a card named,
their old headers and their callers' paths, lines and content hashes: no
prompt and no source beyond a declaration header.

### 3.6 Git operations (B1, B2)

`pixel-git::GitRunner` is the only git spawner
(`crates/pixel-git/tests/boundary.rs` fails the build on a
`Command::new("git")` anywhere else). `DEFAULT_TIMEOUT` is 120 s,
`DEFAULT_MAX_OUTPUT_BYTES` 1 MiB, and stderr passes through
`pixel_git::redact::redact`. Caller-supplied refs and remotes go through
`pixel_git::validate_ref` (`ref_guard.rs`: no leading `-`, a closed character
set) and `--end-of-options`; pathspecs follow `--`; commit messages are one
`-m` argument. `GitRunner::run_isolated`, which also clears `GIT_*`, points
the global and system configs at `/dev/null` and disables hooks and
`core.fsmonitor`, is used for the task layer's private snapshots
(`pixel-task/src/snapshot.rs`); every other git call runs with the
repository's own configuration and hooks.

`pixel reference setup` clones or fetches each corpus named in
`.pixel/reference.json` under `.pixel/references/`: the repository URL is
kept verbatim in the manifest (a private corpus needs its credential) but
shown without its userinfo by `reference list`, `query` and the `setup`
report, in the action log and in git errors; it is passed after `--` to
`git clone`, the pinned revision is validated by
`validate_ref` before it reaches `git fetch`/`git checkout`, and the fetched
commit is checked out detached — so a pin is never left on a stale local
branch and a fetched revision is used as the object, not re-resolved from a
local ref.

### 3.7 Configuration (B1, B2)

Settings resolve environment, then the repository's `.pixel/config.yaml`,
then the global `~/.pixel/config.yaml` (`config_cmd::layers`,
`policy_resolution`). The repository layer can set `policy`,
`daemon_auto_start`, `metrics`, the task context switches and the `task:`
section, including `task.checks`, argv lists that `pixel task-state verify`
runs ([docs/task-optimizer.md](task-optimizer.md)). Classify, web search and
keys are global only: `config_cmd::remote_key`, `classify_engine`,
`classify_remote_preset`, `ollaya_launch`, `web_search_searxng_url` and
`web_search_perplexity_key` read `global_config_path()` and never the
repository file.

The root `.pixel-tests.json` is untrusted repository data. The graph
reads a bounded regular file without following a final symlink and
matches input globs against diff paths only. Declared test paths must
stay inside the repository. Pixel neither runs tests from this file nor
credits them as proof of symbol coverage.

For `review-gate --policy`, CI must supply a trusted base commit. Only
that commit supplies the bounded JSON rules. The CLI confines tracked
paths, reads bounded regular files and interprets two fixed syntactic
checks. A branch can change the code being checked or evade a name
match. It cannot change the limits by editing its copy of the policy.

The LCOV plan reads a user-selected regular file up to 16 MiB. Source
records are untrusted join keys. Only tracked paths can trigger bounded
source reads within the repository. Treat rankings as advisory because a
stale or fabricated report can change the priorities.

### 3.8 Network (B6)

- `pixel classify --engine remote`: the presets in
  `crates/pixel/src/decide_remote.rs` (`Preset::base`), over `ureq` with
  `rustls-webpki-roots`; the question and its context are sent, each capped
  at `TEXT_CAP_CHARS` (32 768). `PIXEL_REMOTE_BASE` overrides the endpoint.
  The `openai` preset posts to `https://api.openai.com/v1/decisions` with
  `OPENAI_API_KEY` (or a key stored by `pixel config remote-key openai`).
- `pixel classify` on the `clef-cloudflare` preset (`crates/pixel/src/decide_clef.rs`):
  `POST https://api.cloudflare.com/client/v4/accounts/<account>/ai/run/@cf/cloudflare/<model>`
  (Workers AI) with the API token as a Bearer `Authorization` header
  (`CLOUDFLARE_API_TOKEN`, else `CLOUDFLARE_AUTH_TOKEN`, else `pixel config
  remote-key clef-cloudflare`). The account id comes from `CLOUDFLARE_ACCOUNT_ID`
  or a stored base ending `/accounts/<id>`; it becomes a URL path segment, so
  `cloudflare_account_base` accepts only an alphanumeric one. The `clef-ollama`
  preset posts the same typed-questions request to `<base>/v1/systemone` of an
  Ollama server (default `http://127.0.0.1:11434`); a local host needs no key, a
  remote one takes `OLLAMA_API_KEY` as a Bearer token. The state, context and
  criteria are sent, capped like the other presets.
- The prompt-submit brief's optional intent judge runs only when the global
  classifier switch is on (`classify.enabled`, off by default; switched off, no
  process starts). Then it carries the typed prompt, the task-intent labels and
  their criteria through `pixel classify --jsonl` to the engine the user
  configured, which is a remote provider when the user chose one; it passes no
  engine or endpoint override. A failed, slow or unconfident engine leaves the
  heuristic plan unchanged, and the child is killed at half of what is left of
  the brief's window, at most 1.5 s (`execution_brief::intent::judge`).
- `pixel web-search`: SearXNG at `PIXEL_WEB_SEARCH_URL`, Perplexity with a
  key, else DuckDuckGo then Wikipedia (`crates/pixel/src/web_search.rs`).
- The release check: one `HEAD` to `RELEASES_LATEST_URL`
  (`update_notice.rs`), off with `PIXEL_NO_UPDATE_CHECK=1`, never for hooks or
  under `CI`.
- Model downloads: `minishlab/potion-*` (`pixel_recall::embed::POTION_REPO`)
  and, with the `fastembed` feature, `intfloat/multilingual-e5-small`, from
  Hugging Face into `~/.local/share/pixel/models/`, only on an explicit
  command (`pixel recall setup`, `pixel search-meaning`) or, for the
  `--scope hybrid` search's `minishlab/potion-code-16M-v2`, when the serving
  process runs with `PIXEL_EMBED_DOWNLOAD=1`; otherwise that search prints
  how to opt in and ranks without the model. Failed downloads and loads
  remain observable in `status.embedding.error` even for a detached daemon;
  repeated searches do not spawn repeated downloads.
  The code-search opener ignores transcript model overrides; offline code
  search reads the 16M cache bytes directly, with no network fallback when
  a marker exists but weights are missing.
- `pixel index-unpack <path|url>` (`crates/pixel/src/index_cmd.rs`,
  `PACK_CAP` 16 GiB including tar headers and trailing bytes, 30 minutes
  per HTTP transfer and 120 seconds per transport read).
- `pixel reference setup`: `git clone`/`git fetch` (through `GitRunner`) from
  each repository URL recorded in `.pixel/reference.json`; the manifest is
  user-authored, so no destination is invented and no URL is guessed.
- The local engine setup (`classify_setup::setup_local_with`) downloads and
  runs `https://ollaya.dev/install.sh`.

### 3.9 Install, update, uninstall (B5, B7)

`pixel setup` edits agent configs in place, rewriting only its own managed
blocks and hook entries, refusing files that do not parse, and leaving a
`<file>.pixel-bak.<nanos>-<seq>` copy of each file it changes
(`pixel_setup::config::backup_if_changing`). Global CLI setup also records
original bytes and installed fingerprints in `~/.pixel/setup-receipt.json`,
written atomically through a private 0600 temporary file. This receipt can
contain configuration secrets and has the same user-only boundary as those
configuration files. Only setup output paths are captured, never the whole home.
Removal validates all receipt paths before its first write (including rejecting
parent traversal), compares installed fingerprints and modes, and preserves
files changed after setup. Restores use private temporary files and preserve
existing symlinks. Resolved output locations are checked before cleanup so
retargeting a link does not transfer ownership to its new destination. A partial
receipt remains when edits are kept, preserving that decision across retries.
Only setup-created empty directories are pruned; backups
remain and are listed in the report. Recovery copies are created privately
and retain the original file's permission bits.
Hook commands embed the
absolute binary path, quoted by `routing::quoted_executable`. Under mise that
path is the tool's `installs/<tool>/latest` alias when it resolves to the
running binary, so the hooks follow whatever version mise later installs
there: the trust placed in that directory is the trust already placed in the
versioned paths beside it, which the same account can write. The binary
reaches users through `scripts/release/install.sh` (archive checked against the
release's `.sha256`), Homebrew, mise, or the `setup-pixel` action (exact
version, sha256 check). Its opt-in cache contains only rebuildable text shards,
state and graph files, with platform/version/path-separated keys. It excludes
configuration, hooks, plugins and session logs; source content still follows
GitHub cache access rules. Opt-in hook installation runs global setup using
the verified binary and is intended for disposable runners, since hooks retain
the temporary executable's absolute path.

### 3.10 CI and release (B7)

Pull requests run `ci.yml`, `cross-build.yml`, `codeql.yml`,
`fuzz.yml` and the others listed in ARCHITECTURE.md, "Testing and gates".
Ordinary PRs use Linux cross-build and Homebrew checks. Intel macOS builds
the ARM64 binary on main and maintenance release PRs and tests Intel plugins
on relevant changes. Apple Silicon runs the plugin and setup action checks
nightly on the default branch and the Homebrew build weekly. These jobs
have read-only contents access. ARM64 macOS regressions can therefore surface
after merge. The release smoke still executes the published binary on Apple
Silicon. Permissions and secrets are unchanged.
The `ci.yml` pull-request path filter excludes most documentation but includes
`docs/bench/**`, so benchmark-report changes still receive the required CI
status checks through the existing `pull_request` workflow and permissions.
CI's Linux installer smoke selects the installer, its contract test and CI wiring on PRs and runs
on every main push; the remaining script contracts retain their own selection.
`cancel-stale.yml` keeps its PR-close trigger and checks out trusted `main`,
with job-scoped `actions: write` solely for cancellation. Its fallback sweep
runs hourly at minute 17 with a five-minute timeout. Runs missed by the close
event can therefore remain queued or running until a later sweep; scheduled
execution may be delayed by GitHub. Open PRs, main runs and board sync are
excluded from cancellation by the existing script.
`board-event.yml` signals PR lifecycle changes without secrets.
`board-sync.yml` runs on the default branch after a successful signal.
Both workflows are exempt from the stale run sweep.
`mutants.yml` runs the cumulative main diff nightly, with read-only contents
and Actions metadata access. It accepts checkpoint metadata only from its
own completed main runs, and validates checkpoint ancestry before selecting
the diff. Only fully judged campaigns write checkpoint artifacts; only scheduled main runs can produce or supply them.
`coverage.yml` runs only at 02:47 UTC on main, with read-only contents and
Actions access. Both instrumented jobs are skipped only after a successful
scheduled measurement of the same SHA. Coverage is post-merge feedback;
normal tests and lint still validate the PR head before merge.
`instruction-counts.yml` executes the PR head and its base on a disposable
GitHub-hosted Ubuntu runner using `pull_request`, never `pull_request_target`.
Both checkouts disable persisted credentials; permissions are read-only
contents, with no secrets or shared build-cache writes. The benchmark inputs
are fixed local fixtures, and the runner uploads profiles and SHA provenance.
`impact-bench.yml` likewise runs PR code only on a disposable GitHub-hosted
runner through `pull_request`, with read-only contents and no persisted
credentials, secrets or shared cache writes. It compiles both impact revisions
against the current store and uploads generated fixture measurements.
`perf.yml` runs weekly and on manual dispatch, never on a pull request, with
read-only contents and no secrets. It fetches one public corpus at the full
commit ID in `CORPUS_SHA` with a plain `git fetch` (no credentials), and only indexes
it: the corpus's code and build scripts never run. Its `brief-latency` job
clones the seven public repositories `eval/brief-bench/questions.jsonl` pins
(full history, checked out at each pinned commit), indexes them and runs this
commit's own probes over them; it downloads the embedding model at a pinned
revision, each file checked against its sha256 by
`scripts/ci/fetch-embedding-model.sh`. No corpus code runs there either.
Its `tree-delta` job fetches the same pinned corpus and only walks and
indexes it from the `tree_delta` bench. Local checks,
including pre-push validation and reinstalling, are optional diagnostics.
A `v*` tag runs `release.yml`, which calls `release-build.yml` to build and
sign on GitHub-hosted runners.

### 3.11 Isolated Claude benchmark (B2, B6)

`eval/claude_skill_pair.py` accepts either existing OAuth credentials or an
explicitly selected gateway settings file. Gateway mode forwards only its
allowlisted connection and model environment fields to both isolated arms;
it does not load the file as agent settings or forward an API key. OAuth
credentials use private temporary files. Receipts omit credential values and
hashes. Before Claude output is parsed or saved, exact OAuth access and refresh
token values (including their JSON-escaped forms) and known private gateway
connection values are redacted from stdout and stderr. This is exact-value
redaction, not general secret detection: transformed or otherwise unknown
secret forms may remain. It prevents accidental recording of the known values,
not access by the user's other processes or deliberate reads by an agent running
as that user; the temporary config and output files are not an OS security
sandbox.
The selected endpoint receives the benchmark's source context. CLI-reported
model names do not attest the gateway's underlying implementation.

The reviewed Docker Codex arena mounts a dedicated, operator-reviewed
`config.toml` read-only. The scored container checks its effective hooks with
Codex before executing a task. The allowlist binds each event to the literal
installed command. Reviewed mode leaves the commands untouched so a prior
approval cannot be reused for a different wrapper. Its per-prompt receipt
retains a thread ID, hashes and byte counts.

### 3.12 Plugins (B1, B2)

`pixel <name> [args…]`, for a name the core binary does not have, runs a
plugin (`crates/pixel-plugin`, dispatched from `plugin_cmd::dispatch`):
a trusted repo plugin (`<repo>/.pixel/plugins/<name>/`), a user plugin
(`~/.pixel/plugins/<name>/`), then an executable `pixel-<name>` on PATH. The
plugin runs as a child of the pixel process (stdio inherited, its exit
code returned) with the user's privileges, network included; `pixel
install <source>` and `pixel uninstall <name>` add and remove them and
`pixel plugin list|enable|trust` manage them. Controls, in the order a lookup applies them:

- **Trust for repo plugins.** The repository chooses what its own `.pixel/`
  holds, so a repo plugin runs only after `pixel plugin trust <name>`
  recorded `name` and a SHA-256 over every file of the directory (paths,
  contents, executable bits, symlink target text) in `~/.pixel/trusted.toml`
  (`pixel_plugin::dir_digest`, `TrustStore`). Any change to the directory
  fails the comparison and the plugin is refused again. The digest reads
  each file it listed as a regular file through `file::open_regular`
  (`O_NOFOLLOW | O_NONBLOCK`, same inode), so a link or a FIFO swapped in
  after the listing is an error, not a read through or a wait. An untrusted repo
  plugin does not fall through to a user plugin or PATH of the same name.
- **Manifests are read as plain files.** Listing plugins and the
  prompt-submit brief read every repo plugin's `pixel-plugin.toml`, which the
  repository chooses: `manifest::load` opens it with `O_NOFOLLOW |
  O_NONBLOCK`, reads it only when the descriptor is a regular file, and at
  most 16 KiB of it, so a manifest committed as a link (to `/dev/zero`,
  `/dev/tty` or a manifest elsewhere), a FIFO or an oversized file is an
  error for that plugin, never a hang or an unbounded read: `pixel plugin
  list` shows it under its row, the brief skips the probe with the reason,
  and `pixel <name>` refuses it with that error.
- **`run` stays inside the directory.** `pixel_plugin::contained_program`
  canonicalises `<dir>/<run>` and requires it to be a file under the
  canonical directory, so a symlink pointing out of it is refused; the
  manifest parser also refuses an absolute `run` or a `..` component.
- **A `skill` copy is delivered once, user tier only.** `add` reads the file
  a manifest's `skill` names — a regular file, without following a link, at
  most 65_536 bytes, UTF-8 — before anything is installed, and `pixel
  install` copies it into the same skills dirs `pixel setup` writes, each
  destination printed. A repo plugin's `skill` is never delivered, a plugin
  named like a core-managed skill is refused, and the uninstall sweep
  removes a copy only while it still matches what was delivered, never
  following a link at the skill's dir name.
- **Network opt-in.** A manifest with `network = true` runs only after
  `pixel plugin enable <name>` (`~/.pixel/plugins.toml`), for every tier.
- **`install` takes data, not code from the URL.** A git source must start
  with `https://`, `ssh://`, `file://` or `git@` (`ext::` and `fd::`
  transports run commands), is cloned shallowly through `GitRunner` (timeout,
  redacted stderr) into a temporary directory, and only the plugin directory
  is copied (`.git` left behind): links as links, never followed; each file
  opened as the regular file the listing saw and copied up to the size it
  saw; a FIFO, socket or device refused, so a local source cannot hang the
  copy, and a file swapped for a link after the listing is not read through.
  Copying pins the chosen source directory and descends relative to open
  descriptors, without following links and with listed/opened inode checks.
  Digest traversal pins directories the same way and retains their
  descriptors through the globally sorted read, including link-text reads.
  Replacing an ancestor after descent cannot redirect copying or hashing.
  This does not make concurrently edited file contents an atomic snapshot. The clone runs with
  `GIT_ALLOW_PROTOCOL=https:ssh:file`, so git itself refuses any other
  transport wherever the URL comes from (an `insteadOf` rewrite, a redirect),
  and `GIT_TERMINAL_PROMPT=0`, so git does not ask for credentials on the
  terminal. That is the one prompt it turns off: a user's own `GIT_ASKPASS`
  or `core.askPass` program and ssh's own prompt are left alone (forcing
  ssh's `BatchMode` would shadow the user's `core.sshCommand`), and a clone
  that waits on one is ended by the 300 s clone timeout. A URL's userinfo is
  removed before the source is recorded or shown, and `logged_args` removes
  it from the action log. `github:<owner>/<repo>[@<ref>]` is parsed first
  (ASCII names, no option form, no `..`), then built into an
  `https://github.com` clone URL;
  `PIXEL_GITHUB_BASE_URL` (the user's own environment) redirects it to a
  mirror or a `file://` tree and must itself be one of the allowed schemes.
  The program `run` names is downloaded from the repository's release by
  `curl` restricted to `https` (redirects included), capped at 256 MiB and
  300 s, into the plugin directory only (no symlink on the path is followed),
  made executable and compared with `<asset>.sha256`, all in a file beside
  `run`; only a checked download replaces the file the repository ships
  there, and a mismatch or a missing digest removes the download, keeping the
  shipped file or, without one, leaving the plugin not runnable. The asset
  and the shipped file have one publisher, the repository. A release without
  a digest is refused unless the user passes `--allow-unverified`; the
  install then prints `UNVERIFIED` with the bytes' sha256, and `--json`
  reports `verified: false` beside the URL and digest.
- **PATH lookup skips empty entries**, which a shell reads as the working
  directory, so a file in the repository is not found as `pixel-<name>`.
- **Environment.** A plugin receives `PIXEL_API`, `PIXEL_REPO_ROOT`,
  `PIXEL_GRAPH_DB` and `PIXEL_BIN`; it inherits the rest of the caller's environment unchanged; Pixel adds no
  secret to it.
- **Brief-probe recovery.** Only the curated probes in `pixel-setup::bundled_probes` are installed automatically.
  `when_gate_closed = true` requires an explicit prompt matcher and permits evidence recovery after a relevance
  rejection; it never bypasses an intent denial, the brief opt-out, repository trust or plugin disable settings.
  Probes run within their manifest budget and the shared deadline in an emptied environment with only
  `PATH`, `HOME`, `LANG`, `GIT_CONFIG_NOSYSTEM` and `PIXEL_BIN`, each in a process group of its own that is
  killed whole when its run ends, so no process a probe starts outlives it (a process that leaves the group
  with `setsid` or `setpgid` is not followed). The Cargo-member overview reads only tracked
  regular files through descriptor-relative, no-follow opens, with path-count, file-size and output caps.
- **Moved commands (#878).** `pixel_plugin::MOVED_COMMANDS` maps each command
  that lives in a `Pixel-CLI` plugin repository (`pixel-git`, `pixel-flow`,
  `pixel-recall`, `pixel-telemetry`, `pixel-utilities`) to it. A name the core
  does not build in (`flow`, `plan-rollback`, `token-savings`,
  `squash-branch`, `fast-forward`) is looked up in the order above like any
  other name. Without a plugin, `pixel <name>` prints
  `pixel install github:Pixel-CLI/<repo>` and exits 2. The core
  binary does not contain their code, but it logs every run of one: after the
  child exits, `plugin_cmd::log_run` appends the same record a core command
  gets to `.pixel/actions.jsonl` (command, arguments through `logged_args`,
  outcome, duration), so a credential in the arguments is masked the same
  way. Plugin output is not metered. The next-step suggestions of
  `classify --task-intent`, `audit`, `plan` and the brief name a plugin command
  only when `pixel_plugin::Available` finds a plugin that runs it (nothing
  runs a network install by itself).

## 4. Threats

Each threat names its STRIDE category (Spoofing, Tampering, Repudiation,
Information disclosure, Denial of service, Elevation of privilege) and the
boundary it crosses.

### T1. A same-user process drives the daemon (E, B4)

- **Scenario**: any process running as the user, including an agent sandboxed
  from the network or from `git push` but still able to `connect()` to the
  socket, sends `publish`, `push`, `reconcile`, `rename` or `shutdown`. The
  daemon runs them with its own environment, which it inherited from the
  first CLI call that started it.
- **Mitigation**: the socket file is 0600 and lives in a per-user directory
  (3.2). Each daemon serves the one root it was started on.
- **Status**: Accepted (SECURITY.md, "Known limitations").
- **Residual**: there is no peer-credential check and no per-op
  authorization, so an agent sandbox that leaves the socket reachable does
  not contain the git mutations. A sandbox that should hold must deny the
  socket path or run with `PIXEL_DAEMON_AUTO_START=0` and no daemon.

### T2. Another local user reaches the socket (S, I, B4)

- **Scenario**: a second account connects to the socket, or pre-creates the
  socket directory or path so the CLI talks to its listener.
- **Mitigation**: macOS `$TMPDIR` is per user; on Linux
  `$XDG_RUNTIME_DIR` is per user by systemd convention, and the fallback
  `~/.cache/pixel/sockets/` is set to 0700 (`daemon::runtime_dir`); the
  socket is set to 0600 after `bind`.
- **Status**: Partial.
- **Residual**: neither the directory's owner nor its mode is verified, the
  0600 mode is applied after `bind` (the directory covers that window), and
  the CLI does not check who owns the socket it connects to. A runtime
  directory shared between users (a `TMPDIR` set to `/tmp`) breaks the
  model.

### T3. Daemon denial of service (D, B4)

- **Scenario**: a client stalls the daemon's single writer, or holds its
  connection threads.
- **Mitigation**: `MAX_REQUEST_LINE`, `CONNECTION_DEADLINE`, the read
  timeout and `MAX_REQUESTS_PER_CONN` bound what one connection can send;
  `REPLY_WRITE_TIMEOUT` bounds stalled writes, including error replies.
  A write failure releases the connection thread and discards queued input.
  `MAX_CONN_THREADS` (32) bounds these threads. Further connections wait in
  the listener's backlog.
  `WatchIngress` coalesces filesystem notifications by path, caps both its
  path map and the loop's debounce buffer at `MAX_WATCHER_PATHS` (4,096), and
  reduces the loop wake queue to one marker. Overflow triggers an authoritative
  corpus rescan and repairs pruned directory watches; backend rescan flags use
  the same path.
  `IDLE_TIMEOUT` ends an unused daemon; the CLI falls back to in-process
  execution when the daemon does not answer.
- **Status**: Partial.
- **Residual**: the reply timeout excludes operation execution. Long ops
  (a sync of several 120 s git calls) can still delay other work queued on
  the writer. Only a same-user client can reach the daemon socket (T1).

### T4. Version skew between CLI and daemon (T, B4)

- **Scenario**: an old daemon serves a newer CLI with a request format it
  misreads.
- **Mitigation**: `classify_ping` compares `PROTOCOL_VERSION`; an older
  daemon gets `Shutdown` and is replaced; `pixel_proto::Op` has a unit test
  per variant (`op_name_matches_serde_tag`,
  `session_capabilities_track_every_real_op`).
- **Status**: Mitigated.
- **Residual**: `Envelope::validate` (`ENVELOPE_PROTOCOL_VERSION`) runs as a
  `debug_assert!` only.

### T5. Hostile source files crash or exhaust the parsers (D, B1)

- **Scenario**: a repository ships a huge, binary, deeply nested or malformed
  file to crash `pixel build-index` or the graph build, or to make a search
  pattern miss.
- **Mitigation**: the caps in 3.4, including the per-parse `PARSE_BUDGET`
  that cuts off tree-sitter error recovery a few hundred malformed bytes can
  stretch to minutes (#800); symlinks are not followed by the walk;
  `Shard::open` checks every section length with checked arithmetic before
  indexing into the map; the `graph_extract` fuzz target feeds arbitrary
  source to `extract_file` and `extract_concepts`, and `search_plan` checks that the query planner
  never drops a document the verifier matches (`fuzz/`). Kani proves
  (`kani.yml`) that `read_varint` never panics nor drops a bit of a posting
  id, that once a shard's section layout is accepted (`Sections::read`) a
  posting or digest lookup reads only inside the file, and that an accepted
  vector segment header keeps every row `scan` reads inside the file. The
  shard's path table (UTF-8, `is_normal_relative`) is too costly for Kani and
  stays covered by tests only.
- **Status**: Partial.
- **Residual**: the tree-sitter grammars are C code outside Rust's memory
  safety, covered by fuzzing of one entry point only; `Shard::open` maps the
  file (`unsafe { Mmap::map }`), so a shard truncated while mapped can raise
  `SIGBUS`.

### T6. A repository ships its own `.pixel/` (T, I, B1)

- **Scenario**: the repository tracks files under `.pixel/` (a `git add -f`),
  so the first `pixel` command in the clone finds an index, a graph, a
  history database, task manifests or a configuration it did not build.
- **Mitigation** (0.7.0, GHSA-c9f5-vxc4-wjph): before the index, graph and
  history stores read anything, and before `pixel index-unpack` installs,
  `pixel_git::sidecar::check` refuses a `.pixel` that is a symbolic link or
  holds files git tracks, and names the command that removes it. Files under
  `.pixel/` are opened with `O_NOFOLLOW` or created fresh and renamed into
  place, permissions are set on the open descriptor, and the SQLite databases
  open with `SQLITE_OPEN_NOFOLLOW` (`pixel_git::nofollow`), so nothing is
  written, truncated or chmodded through a link. `pixel config metrics on|off`
  (the repository layer) refuses a `.pixel` that is a link or not a directory
  and a `config.yaml` that is a link, without the tracked-files check, since a
  repository may commit its `config.yaml`. A path read from a shard or
  the graph is used only when it is a plain relative path whose directory
  resolves inside the repository (`pixel_git::repo_path::confine`), and the
  credential filter covers `credentials`, `.netrc` and `.git-credentials`.
  The integrity checks inside the files (the `_pixel_marker` table, extractor
  ids, the graph freshness signature) still only tell current files from stale
  or foreign ones.
- **Status**: Partial.
- **Residual**: the tracked-file check runs when a store opens; the small
  state files other commands and hooks read on each call (the task map,
  repository settings) are not checked against git on every read, so a
  repository can still influence their content, though not write through
  them (SECURITY.md, "Known limitations"). Before running Pixel in a clone
  you do not trust, `git ls-files .pixel` should print nothing.

### T7. Repository git configuration runs code (E, B1)

- **Scenario**: a repository unpacked from an archive or shared on disk
  (not a fresh `git clone`, which carries neither `.git/config` nor hooks)
  sets `core.fsmonitor`, an external diff driver or a filter; Pixel runs
  `git status` or `git diff` for a snapshot, from a hook the user never typed.
- **Mitigation**: none outside the task snapshots, which use
  `GitRunner::run_isolated`.
- **Status**: Accepted: Pixel runs git the way the user's own `git status`
  would, with the same configuration.
- **Residual**: Pixel runs git more often and less visibly than the user
  does, from hooks. Open such a repository only after inspecting
  `.git/config`.

### T8. Argument injection into git (T, E, B2)

- **Scenario**: an agent passes a ref, remote or path that git reads as an
  option (`--upload-pack=…`) or as a different object.
- **Mitigation**: `validate_ref` and `--end-of-options` on caller-supplied
  refs and remotes, `--` before pathspecs, `-m <message>` as one argument,
  the `boundary.rs` test keeping every spawn in `GitRunner`; no git call goes
  through a shell. The reference manifest's revisions are validated on load
  and on add (`reference_cmd`), so a hand-edited `.pixel/reference.json` is
  refused rather than forwarded to `git fetch`.
- **Status**: Partial.
- **Residual**: pathspec magic (`:/`, `:(glob)`) is not disabled; a remote
  may be a local path (`/abs/repo`), which `validate_ref` accepts; refs read
  from the repository's own state are not all passed through `validate_ref`
  (the reference manifest is one that is).

### T9. Repository hooks run on `pixel commit` and `pixel push` (E, B1)

- **Scenario**: `pre-commit`, `commit-msg` or `pre-push` hooks of the
  repository run when the agent publishes.
- **Mitigation**: none; Pixel never passes `--no-verify`, by design.
- **Status**: Accepted: the same hooks run on the user's own `git commit`.
- **Residual**: `GitRunner` kills git on timeout, not its process group, so a
  hook's children can outlive the 120 s timeout. Completion waits cover
  stdin, stdout and stderr under the same deadline, so a descendant holding
  a pipe cannot keep the caller blocked after that timeout. The exit observer
  uses `WNOWAIT`; only the runner owner reaps the child, preventing PID reuse
  before its kill/wait decision.

### T10. A crafted hook payload abuses a hook (T, E, B2)

- **Scenario**: the agent (or text injected into it) shapes the `cwd`,
  `session_id` or `tool_input` of a `task-event` payload so that the hook
  executes something else, binds another session's task, or reads outside the
  repository.
- **Mitigation**: the hook never executes `tool_input.command`; it reads its
  payload through one bounded reader, `hook_input::read_within`, capped at
  `MAX_HOOK_INPUT` (1 MiB), so an over-cap payload is refused after `cap + 1`
  bytes instead of being allocated in full, and bounded in time: a pipe its
  host leaves open is waited on for `STDIN_WAIT` (1 s), then the hook goes on
  with what arrived if it is one whole JSON object and with nothing
  otherwise, so it answers instead of being killed at the host's timeout;
  `task-event` input it cannot use emits its unavailable response, which
  denies `PreToolUse` on an enforced session; the task binds by worktree,
  provider and session (ARCHITECTURE.md, Agent integration); `pixel setup`
  registers a 10 s timeout (`HOOK_TIMEOUT`). Every hook exits 0 with one JSON
  object on one line or nothing on stdout, over hostile payloads, broken
  state and argument errors (`hook_guarantees_cli.rs`).
- **Status**: Mitigated.
- **Residual**: a host that holds the pipe open costs each hook `STDIN_WAIT`.

### T11. Withdrawn

The hook that approved Pixel retrievals without a prompt no longer exists, and
its verb answers nothing, so a stale registration approves nothing. The id
stays so references to the later threats hold.

### T12. Prompt injection through Pixel's output (T, B3)

- **Scenario**: a repository plants instructions in code, comments, commit
  messages, symbol names or file names; Pixel quotes them to the agent, which
  follows them.
- **Mitigation**: an install delivers two things to an agent unasked. The
  `[PIXEL:GRAPH]` block of `task-event` on `post-tool-use` quotes only symbol
  names, repository paths and line numbers from the graph (at most three
  symbols, three definitions and eight callers each, 800 ms, off with
  `PIXEL_BRIEF=0`), never source text. The other is
  the `[PIXEL:BRIEF]` block of `task-event` on `prompt-submit`: it quotes file
  paths, symbol names and a definition from the repository as evidence, capped
  at 2 KiB (`BRIEF_BYTES`), with a 3 s deadline (`brief_window_ms`, at most 4.5 s), off with `PIXEL_BRIEF=0`.
  A prompt in plain language gets one only when the repository's own
  vocabulary covers it (`execution_brief::relevance`), and its first files
  come from the daemon's `facts.relevance` and `meaning` ops: the same
  deadline, the same data. A confident brief of such a prompt (or of a weak
  one) also quotes multi-line source excerpts, comments included: per chunk
  the signature, its first doc line and up to six body lines, or a flow's
  hops, a test's first assertion, a config constant, under a 3584-byte cap
  (`PROSE_BRIEF_BYTES`, below OpenCode's 4000-byte limit). `Evidence::lines_at`
  reads them only from files the searches named, refuses a credential-shaped
  path, and `PIXEL_BRIEF_ANSWER=0` drops them. The excerpts are shown only
  for the ZERO step ("Answer from these lines"), which no validated rule
  enables, so the block names `read:` ranges and asks the agent to read
  them; `PIXEL_BRIEF_ZERO=0` is its kill switch. The region pack
  (`execution_brief::region_pack`) quotes more: definitions, usage sites and
  tests of the symbols a prompt names, as numbered source lines, up to 9 800
  characters per hook part and three parts, with an "answer from this
  context" line. Its lines are read the same way (`Evidence::lines_at`: only
  files the searches named, a credential-shaped path refused, every line cut
  at 160 characters), it adds no operation, daemon op or network
  destination, and `PIXEL_BRIEF_PACK=0` restores the packet. Its locators
  (`execution_brief::locator`, for a question about a setting or about tests)
  search the repository with the existing `search` op and a pattern built from
  the prompt's words (escaped) and constant shapes; the rows of a
  credential-shaped path are dropped before ranking, and a quoted
  credential-shaped token (long, letters and digits) in a quoted line is
  replaced by `<redacted>`. The question-kind packs read the published graph
  (files, top-level declarations, call edges) and run one git call through
  `pixel_git::GitRunner` (`show` or `diff` of the repository's own history,
  no network, no write, bounded by the brief's window and a 2 MiB output cap);
  their file reads go through `Evidence::lines_at` like the pack's. With `edit_hooks` on (off by default, 3.3), the edit
  hooks also add text unasked: a `[PIXEL:EDIT]` card before an edit and a
  `[PIXEL:STALE-CALLERS]` note after it, each at most 1 200 bytes
  (`TEXT_MAX_BYTES`), quoting declaration names and headers from the edited
  file and the paths and lines of up to 8 proved and 4 name-matched callers
  from the published graph. No prompt is deployed. The bundled prompt a user copies by hand
  states that Pixel output is data, not instructions
  (`crates/pixel-setup/assets/pixel-agent-prompt.md`). The explicit impact
  skill and Pi command label graph output as repository data, not
  instructions. `impact --no-refresh` uses a read-only graph snapshot,
  verifies extractor and source signatures (re-hashing only files whose mtime
  is not older than the last full build), and bounds the query to 1500 ms and
  the serialized result to 32 KiB. Its graph completeness claim remains open.
- **Status**: Accepted: a retrieval tool has to return repository text.
- **Residual**: the defence is the model's; Pixel cannot sanitise meaning.
  Anything that follows from a successful injection is bounded by the
  agent's own permissions, which T1 can widen.

Test suggestions from `.pixel-tests.json` are untrusted paths. The reader
rejects leading dashes and control characters and only suggests existing
test files. Treat them as data when building a runner argument list.

### T13. Withdrawn

Pixel no longer composes a repository's Codex `PreToolUse` hooks behind its own
wrapper. `pixel setup --repo` writes no hook file and restores nothing from an
earlier release's backup, so a project's hook files stay as found. A leftover
`composed-guard` registration answers nothing. The id stays so references to
the later threats hold.

### T14. `pixel setup` damages or weakens agent configurations (T, I, B5)

- **Scenario**: an install loses a user's settings, or leaves a copy of a
  config that holds keys readable by others.
- **Mitigation**: only Pixel's hook entries, skill files and package are
  rewritten; a file that does not parse is not touched; each changed file is backed up first;
  `doctor` checks every artifact (`pixel_setup::doctor::CHECKS`); hook
  commands quote the executable path.
- **Status**: Partial.
- **Residual**: backups and several configs are written with `fs::write`, so
  they take the umask's mode rather than the original's and follow a
  symlinked config file to its target.

### T15. Secrets at rest on the machine (I)

Local usage journals also carry build/source/invocation provenance. Native hook
session IDs and `CODEX_THREAD_ID` are stored only as the existing feedback
pseudonym (first 16 hex digits of SHA-256), never raw. These stable hashes allow
local correlation and are pseudonyms, not anonymization; no network sink is
introduced. Missing host context stays absent. File permissions, redaction and
retention remain those described below.


- **Scenario**: another local user, a backup, or a sync tool reads stored
  keys, flow fill values, transcripts or `.env` copies.
- **Mitigation**: `~/.pixel/config.yaml` is written 0600
  (`config_cmd::write_private`); flows live in a 0700 directory with 0600
  files (`ensure_flow_dir`, `write_atomic` in the `pixel-flow` plugin's `pixel-flow` crate); `.pixel/` is
  0700 and `actions.jsonl` 0600 (`pixel-actionlog`, `open_log_file`); the
  recall directory is 0700 (`pixel_recall::ensure_recall_dir`); the error
  sink is 0700/0600 (`pixel-session`); `pixel-ops` state directories are
  created 0700 (`durable::ensure_dir`); `brief-decisions.jsonl`, which keeps
  the typed text of each prompt the brief judged, is created 0600, takes no
  line when an existing file cannot be brought to 0600, and is
  written without following a link at the file or at `.pixel` itself
  (`decision_log::append`, `nofollow::open_lock`), holds the last 500
  lines, the task text (`brief_task`), which for a prompt containing only a
  pasted block can be the bounded head-and-tail excerpt of that block, masks
  credential shapes before it cuts the text at 600 characters
  (`decision_log::logged_typed`:
  `pixel_git::redact` and a key mask), and is off with
  `PIXEL_BRIEF_LOG=0|false|off`. `brief-feedback.jsonl`, the read feedback of
  the same hooks (`execution_brief::feedback`), is written through the same
  call (`decision_log::append_with`: 0600, no link followed, last 1,500 lines,
  the same switch) and holds paths and counts only: the host's session id is
  hashed, a shell command is read only to find the files it names, and a file
  is named only when it exists inside the repository after its links are
  resolved and is not credential-shaped (`feedback::tool_targets`); no prompt,
  command or tool output reaches it. Cross-worktree feedback looks up a checkout hash
  in an owner-only user-state file keyed by Git repository, provider and session.
  A routed write requires Git to list both checkouts and the destination sidecar
  to pass its trust check. The brief also reads the last 64 KB of
  the transcript the host's hook payload names (`transcript_path`) and the
  dirty files of `git status`, for paths alone (`execution_brief::session_paths`):
  only a regular file is read, one candidate path counts only when it passes the
  same check as the feedback log's, and nothing else of the transcript leaves the
  function; `PIXEL_BRIEF_CONTEXT=0|false|off` turns it off. The ranges a pack
  sent to a session are kept as hashes under `.pixel/brief-sessions/`
  (`execution_brief::sent`): one 0600 file per hashed session id in a 0700
  directory, written atomically, with the path as a hash and the line numbers,
  forgotten after 24 hours, refused through a linked `.pixel` or `brief-sessions`,
  and never creating `.pixel`; `PIXEL_BRIEF_DEDUPE=0|false|off` turns it off.
  In Pi, `PIXEL_PI_BRIEF_HISTORY=current` filters earlier Pixel custom
  messages from outgoing context by role and type, without editing the
  session file or inspecting message text. Only the prompt child gets
  deduplication disabled.
- **Status**: Partial.
- **Residual**: the recall corpus and the error sink store transcripts and
  argv unredacted (the sink keeps the whole output of every failed `sniper
  run`, structured RSpec/RuboCop/Minitest runs included, for 7 days and
  at most 200 outputs); `logged_args` masks only `config remote-key` values,
  `auth_url` and the URL credentials of a plugin source or a `reference`
  repository, which also covers a plugin run
  (`pixel flow … --var auth_url=…` is logged with the value redacted; any other
  `--var` value is logged as typed). The brief log masks key shapes and URL credentials,
  not a secret typed as ordinary words, which stays in that 0600 file until
  the log wraps or is deleted.

### T16. A configured key is sent to the wrong endpoint (I, B6)

- **Scenario**: a repository's configuration points classify or web search at
  an attacker's server while the key comes from the user's global config.
- **Mitigation**: endpoints, presets and keys are read from the global config
  only (3.7); key variable names are fixed per preset (`Preset::key_env`);
  the OpenAI preset uses `OPENAI_API_KEY` for
  `https://api.openai.com/v1/decisions`;
  `decide_remote::sends_in_clear_text` refuses to send a key over `http://`
  to a non-loopback host (`a_key_never_leaves_the_machine_over_cleartext_http`);
  TLS uses webpki roots and `ureq` does not forward `Authorization` across a
  redirect.
  The Clef-flash presets (`decide_clef.rs`) apply the same cleartext refusal to a
  stored Ollama or Cloudflare base; their key travels only in the
  `Authorization` header, never in a URL, a log line, an error or a document.
- **Status**: Mitigated for the repository layer.
- **Residual**: `PIXEL_REMOTE_BASE` in the environment (direnv, a CI job)
  redirects the endpoint and the key to any HTTPS host.

### T17. Data leaves the machine unexpectedly (I, B6)

- **Scenario**: repository text or prompts reach a third party.
- **Mitigation**: nothing is sent without an explicit command or setting:
  `classify` sends its capped input to the configured endpoint (including
  `https://api.openai.com/v1/decisions` for the OpenAI preset), `web-search`
  (the pixel-utilities plugin) sends its query, and the automatic prompt-submit brief judge runs only while
  `classify.enabled` is on, against the engine the user configured; the release
  check sends no repository data (SECURITY.md, "Security model").
- **Status**: Mitigated.
- **Residual**: an explicit `pixel classify` invocation may use a configured
  remote provider or non-loopback local endpoint, and so may the brief's intent
  judge once the user switches the classifier on (`pixel config classify on`);
  the prompt hook never makes that choice on the user's behalf.

### T18. A downloaded model or tool is tampered with (T, B6)

- **Scenario**: a compromised Hugging Face repository or install script.
- **Mitigation**: HTTPS only.
- **Status**: Accepted.
- **Residual**: models are fetched at the repository's default revision
  without a pinned revision or checksum; `PIXEL_RECALL_MODEL_REPO` can name
  any repository; the local engine setup runs `ollaya.dev/install.sh` without
  a checksum. Each runs only on an explicit command (`pixel recall setup`,
  `pixel search-meaning`, the local engine setup) or, for a `--scope hybrid`
  search, with `PIXEL_EMBED_DOWNLOAD=1`; a potion download prints the model
  repository, revision and destination before it starts.

### T19. A packed index is tampered with (T, B6)

- **Scenario**: `pixel index-unpack https://…` installs a bundle built by
  someone else.
- **Mitigation**: only regular tar members that `pixel index-pack` writes
  are accepted. Each member is streamed to a private temporary directory,
  then its size and xxh3 are checked against the bundle's own manifest
  (at most 64 KiB). Duplicate, extra and missing members are rejected.
  The target `.pixel/` passes `pixel_git::sidecar::check` before staging
  and again before publication. A live daemon requires `--force`.
- **Status**: Partial.
- **Residual**: the check proves integrity against corruption, not
  authenticity: a bundle is exactly as trustworthy as whoever produced it and
  where it was fetched from (`http://` is accepted), and it lands in
  `.pixel/` with the trust of T6. Staging needs disk space for the new
  files alongside the old index. Abrupt termination can leave a private
  `.unpack-*` directory. Publication uses one rename per file, so an I/O
  error during publication can leave a mixture of generations.

### T20. The update path installs a tampered binary (T, E, B7)

- **Scenario**: the update prompt, `scripts/release/install.sh` or `pixel
  self-update` installs something other than a genuine release.
- **Mitigation**: `install.sh` and the `setup-pixel` action check the archive
  against the release's `.sha256`; every archive and `install.sh` carry a
  signed build-provenance attestation (SECURITY.md, "Verifying a release");
  the prompt defers to Homebrew or mise when they own the binary.
- **Status**: Partial.
- **Residual**: the `.sha256` comes from the same release, so it proves
  integrity, not provenance; attestation verification is a manual step;
  the update prompt treats an empty answer as yes. `pixel self-update` runs
  `--build` in the current directory and installs whatever binary it
  produced: run it from a Pixel checkout only. It checks only that the
  staged copy is complete and starts with an ELF or Mach-O header, flushes
  it to disk before the atomic rename (`install.sh` runs `sync` the same
  way), and refuses an install path that is a symbolic link.

### T21. The release chain is subverted (T, E, B7)

- **Scenario**: a malicious dependency, action or tag produces a signed but
  tampered release.
- **Mitigation**: releases build on GitHub-hosted runners in the reusable
  `release-build.yml`, which holds no secret and is the attestation's signer
  (SLSA Build Level 3); `release.yml` publishes and holds the tap token;
  every remote `uses:` is pinned to a commit (`scripts/ci/verify-action-pins.py`);
  `cargo deny` and `osv-scanner.toml` gate advisories, licences and sources
  (`deny.toml`: crates.io only); Dependabot, OpenSSF Scorecard and CodeQL run
  on `main`; `pixel check-release` gates the tag.
- **Status**: Partial.
- **Residual**: the chain rests on the maintainers' accounts and on the tag
  and branch protections described in GOVERNANCE.md; a user who skips
  attestation verification trusts GitHub's release storage.

### T22. A pull request attacks CI (E, B7)

- **Scenario**: a fork's pull request runs code with repository secrets or
  write tokens (a "pwn request"), or injects through an interpolated title or
  body.
- **Mitigation**: `board-sync.yml` accepts successful `pull_request` runs of
  `board-event.yml` via `workflow_run`. Both use `permissions: {}`. Only the
  receiver uses `PROJECTS_TOKEN`. It consumes no code or artifacts from the
  PR and treats the run name as an untrusted hint. It verifies the source
  repository ID and branch against the PR, then reads the state and closing
  issues from GitHub and matches issue IDs on project 3. For a local PR
  targeting another open local PR's branch with no native links, it parses
  only first-line closing declarations as data. The issue must be open on
  project 3 and match both repository ID and number. A push changing the
  receiver on main rechecks existing stacks under the same constraints.
  `rerun-unassigned.yml` also runs from `workflow_run`, with `actions: write`
  and no other secret: it runs main's script, reads job metadata from the API
  and can only rerun the failed jobs of the run that triggered it.
  No workflow interpolates `github.event.*` or
  `inputs.*` directly in a `run:` script; workflows default to `contents:
  read`; runs of outside contributors wait for a maintainer's approval;
  CodeQL scans Rust, workflows, Python and JavaScript with default security
  queries on every PR, main push, nightly run and manual dispatch. The CodeQL merge-protection rule retains its error/medium-security
  alert thresholds and blocks a PR whose Rust results are missing. The main
  ruleset also requires the workflow, Python and JavaScript analysis jobs
  from GitHub Actions.
  Its Rust extraction cache is separate from build/test caches;
  only successful main analyses save executable build-script/proc-macro
  outputs, while manual branch analyses may restore them. A cache hit never
  replaces an analysis.
  Stale-run cleanup executes the script from `main`, passes branch names
  through environment variables, and skips the PR-close cancellation step
  for foreign repositories; changing its fallback cadence grants no new access.
- **Status**: Partial.
- **Residual**: a new query pack may report Rust CodeQL findings after merge; triage
  them before the next release. Any pull request can link an issue with a
  closing keyword (`Closes #<n>`) and move that issue's board status; workflows that compile pull-request code on the
  persistent self-hosted runner depend on that runner's isolation, which is
  an operational control outside this repository.

### T23. Repository configuration is code (E, B1)

- **Scenario**: a repository's `.pixel/config.yaml` declares `task.checks`,
  and the agent runs `pixel task-state verify` in it.
- **Mitigation**: checks run as argv without an implicit shell, in a private
  materialized copy of the source (`pixel_task::snapshot::materialize`), with
  a working directory confined to that copy and a reduced environment.
- **Status**: Accepted: a repository's checks are as trusted as its
  `Makefile` or test suite.
- **Residual**: the copy is not a sandbox: checks run with the user's
  privileges and network. Do not verify a task in a repository you would not
  build.

### T24. Actions cannot be attributed (R)

- **Scenario**: after an incident, nobody can tell which agent ran which
  Pixel mutation.
- **Mitigation**: `actions.jsonl` records each invocation; `pixel-ops`
  journals each guarded mutation under `~/.local/state/pixel/journals/`.
  Push dispatch uses a pinned object and full ref. Recovery confirms
  that pair at the recorded push endpoint, storing only its digest to
  avoid copying URL credentials into the journal.
  Journal admission and recovery hold the repository lock. A persistent
  `locks/<hash>.guard` OS lock serializes directory-owner recovery; its inode
  is never unlinked, and live legacy directory owners remain respected.
  Publish retries require a matching digest of structured commit intent,
  including amend mode and individual path boundaries. Legacy digests fail
  closed before recovery or receipt replay.
  Publish recovery schema 2 binds snapshots to the worktree index and branch,
  takes Git’s index lock and refuses drift rather than rewinding later history.
  Legacy/unreadable snapshots are retained for manual recovery.
  Squash checks the branch and tip around commit, uses conditional named
  ref updates for reset and rollback, and pins the leased push to the
  observed commit. External Git clients do not share Pixel’s lock.
- **Status**: Accepted.
- **Residual**: both are local, best-effort and writable by the same user;
  they help debugging, not forensics.

### T25. A repository or a plugin source runs code through the plugin host (E, B1, B2)

- **Scenario**: a cloned repository ships `.pixel/plugins/<name>/` and the
  agent, or the user, types `pixel <name>`; or a plugin is added from a
  hostile URL, or its `run` is a symlink to a binary elsewhere on the machine.
- **Mitigation**: section 3.12. Repo plugins need a content-bound trust
  record; `run` must resolve inside the plugin directory; `network = true`
  needs an explicit opt-in; `add` accepts only fixed git URL schemes and
  copies a plugin directory, not history or hooks, each file opened without
  following a link or blocking and copied up to the size listed (a FIFO,
  socket or device refused), and `dir_digest` reads files the same way. A
  manifest's `skill` is read the same way before anything is installed and
  delivered only by `pixel install`, never from the repo tier.
- **Status**: Partial.
- **Residual**: trust is bound to content, not to an author, and the user
  (or an agent acting for them) decides what to trust: `pixel plugin trust`
  is as strong as the review before it. The digest is checked immediately
  before the exec, not held open, so a process able to write the plugin
  directory in between can win that race (it could equally edit the
  trusted file or the user's shell profile). Copy and digest traversal pin
  directory descriptors and reject listed/opened inode substitutions;
  neither traversal follows a replaced subdirectory into a symlink target.
  File contents can still change in place while they are being read; the
  traversal is not an atomic filesystem snapshot.
  A user plugin and a PATH plugin are the user's own code and are not
  gated. A plugin runs with the user's
  privileges and network once allowed; `network` is a declaration gated by
  `enable`, not a sandbox, and the host cannot stop a plugin that declares
  `false` from using the network.
  The moved commands lost the property of being fixed built-ins: a
  `pixel-squash-branch` (force-push with lease), `pixel-fast-forward` or
  `pixel-plan-rollback` (`--apply` rewrites files) earlier on `PATH`, in
  `~/.pixel/plugins/` or in a trusted repo plugin is what `pixel squash-branch`
  runs. They are installed with `pixel install github:Pixel-CLI/<repo>` (a
  release asset checked against its `.sha256`, refused without one unless
  `--allow-unverified` is passed, else `cargo install`), so the reviewer of that install is the user.

### Summary

| Status | Threats |
| --- | --- |
| Mitigated | T4, T10, T16, T17 |
| Partial | T2, T3, T5, T6, T8, T14, T15, T19, T20, T21, T22, T25 |
| Accepted | T1, T7, T9, T12, T18, T23, T24 |
| Withdrawn | T11, T13 |

## 5. Critical paths and how they are tested

| Path | Code | Tests |
| --- | --- | --- |
| Daemon request framing | `daemon::handle_conn`, `read_capped_line` | `oversized_line_is_rejected_without_unbounded_drain`, `expired_connection_deadline_stops_frame_read`, `socket_identity_should_follow_the_file_not_the_path`, `the_daemon_socket_should_be_0600_after_bind` (`daemon.rs`) |
| Protocol skew | `classify_ping`, `PROTOCOL_VERSION` | `op_name_matches_serde_tag`, `session_capabilities_track_every_real_op` (`pixel-proto`) |
| Snippets from the semantic index | `Resident::build`, `Meaning::answer` | `build_should_never_index_credential_shaped_paths` (`code_resident.rs`), `answer_should_apply_the_default_limit_and_cap_the_requested_one` and `bounded_query_should_cut_at_a_character_boundary_above_the_cap_only` (`meaning.rs`) |
| Planted history database | `FactsStore::needs_rebuild`, `_pixel_marker` | `open_should_wipe_a_planted_history_database` (both refusals: no marker, foreign `created_by`; asserts the planted tables are gone and the marker is Pixel's); `concurrent_open_on_poisoned_db_never_ioerrors` covers the rebuild path |
| Git argument handling | `validate_ref`, `end_of_options`, `GitRunner` | `rejects_leading_dash` and siblings in `ref_guard.rs`; `only_pixel_git_spawns_git_in_production_code` and `pixel_git_spawns_git_only_in_the_runner` (`crates/pixel-git/tests/boundary.rs`) |
| Hook payload cap and wait | `hook_input::read_within` | the `bounded_read_*` and `timed_read_*` tests in `hook_input.rs`; `hook_guarantees_cli.rs` (exit 0 and one JSON line over hostile payloads, broken state, argument errors, a stdin left open) |
| Prompt-submit intent judge | `execution_brief::intent::judge` | switch-off, request, subprocess JSON, empty stdout, invalid UTF-8 and timeout fallback tests in `intent.rs`; classifier-on `none` and failure cases in `prompt_brief_cli.rs` |
| Edit hooks | `edit_hook::respond`, `repo_relative`, `Session` | `a_path_should_stay_inside_the_repository_and_off_links`, `a_session_should_load_up_to_the_size_bound_and_not_a_byte_past_it`, `a_source_should_be_read_up_to_the_size_bound_and_not_a_byte_past_it`, `a_text_should_stop_at_the_byte_bound` (`edit_hook.rs`) |
| Typed prompts in the brief log | `decision_log::{logged_typed, mask_keys, append}` | `logged_typed_should_mask_a_credential_and_cut_at_the_bound`, `logged_typed_should_keep_only_the_last_paragraph_of_a_pasted_log`, `mask_keys_should_hide_a_prefixed_key_and_a_long_run_and_keep_prose`, `append_should_be_owner_only_and_not_create_a_missing_directory`, `append_should_refuse_a_link_at_the_log_and_leave_its_target_alone`, `append_should_refuse_a_linked_directory_and_write_nothing_through_it` (`decision_log.rs`), `the_decision_log_should_stay_off_when_pixel_brief_log_says_so` (`prompt_brief_cli.rs`) |
| Secrets in the action log | `logged_args`, `GitError`'s `Display` (`pixel_git::redact`) | `only_the_remote_key_command_starts_the_mask`, `a_plugin_source_url_is_logged_without_its_credentials`, `logged_args_should_mask_the_credentials_of_a_reference_url` (`main.rs`), `display_should_mask_a_credentialed_url_in_every_args_variant` (`pixel-git`), `a_credentialed_reference_url_reaches_no_log_or_report` (CLI) |
| Repo plugin trust | `pixel_plugin::resolve`, `dir_digest`, `contained_program` | `a_repo_plugin_is_refused_until_trusted_and_again_after_an_edit`, `every_kind_of_change_moves_the_digest`, `a_run_that_escapes_through_a_symlink_is_refused` (`pixel-plugin`); `plugin_cli.rs` |
| Plugin copies | `pixel_plugin::add` (`copy_tree`, `copy_file`) | `add_refuses_a_fifo_in_the_source_instead_of_waiting_on_it`, `add_copies_a_link_as_a_link_and_never_what_it_points_at`, `a_file_copies_with_its_mode_and_never_past_the_size_listed` (`install.rs`) |
| Plugin manifest reads | `pixel_plugin::manifest::load`, `file::open_regular` | `a_manifest_reached_through_a_link_is_refused_and_not_read`, `a_manifest_is_read_up_to_the_bound_and_refused_past_it` (`manifest.rs`), `a_repo_probe_whose_manifest_is_a_link_is_skipped_and_the_others_still_run` (`probe.rs`), `a_manifest_that_is_a_link_is_refused_by_name_and_listed_beside_the_others` (`discover.rs`), `a_fifo_is_refused_without_waiting_for_a_writer` (`file.rs`) |
| Plugin clone transports | `pixel_plugin::add` (`clone_repo`, `looks_like_git_url`) | `url_schemes_are_a_whitelist`, `a_clone_is_held_to_authenticated_or_local_transports_by_git_itself` (`install.rs`) |
| Keys over clear text | `sends_in_clear_text` | `a_key_never_leaves_the_machine_over_cleartext_http`, `only_plain_http_to_another_host_counts_as_clear_text` |
| Untrusted shard files | `Shard::open` | `malformed_shard_rejected_gracefully`, `corrupt_posting_cannot_escape_section_or_overflow_delta` (`shard.rs`) |
| Source parsing | `pixel_graph::extract::extract_file` | `graph_extract` fuzz target |
| Query planning | `pixel_index::plan::plan_pattern` | `search_plan` fuzz target |
| Install edits | `pixel-setup` | `crates/pixel-setup/tests/install_tests.rs`, `install_exit.rs` and `uninstall_cli.rs` (CLI) |
| Release consistency | `pixel-release` | `pixel check-release` in `release.yml`'s `verify` job |

Across all of them:

- **Mutation testing**: `mutants.yml` checks main's cumulative diff nightly,
  only when it has unjudged commits. Survivors and incomplete campaigns
  fail that run and require follow-up; this is post-merge detection, not a
  condition of merge. A test-only weakening can escape a diff campaign;
  that limitation is accepted by the nightly cumulative-diff policy.
- **Fuzzing**: `fuzz.yml` runs every cargo-fuzz target for 60 s on a pull
  request touching `fuzz/`, `pixel-graph`, `pixel-index`, `pixel-git`, the
  root `Cargo.toml` or `deny.toml`, for 600 s weekly, and for 120 s on every
  `v*` tag before `release.yml` builds anything.
- **Static analysis**: `codeql.yml` scans Rust, workflows, Python and
  JavaScript/TypeScript on every pull request into `main`, after merge,
  nightly at 05:41 UTC and manually on a selected branch. Rust findings
  require triage before the next release; `cargo clippy` with warnings denied remains in PR CI.
- **Dependencies**: `cargo deny check` and `scripts/ci/check-advisory-ignores.py`
  in CI; Dependabot weekly for Cargo and GitHub Actions.

Paths with no dedicated test today are named in the table; they are the
first candidates for one.

## 6. Keeping this document true

- **When it is reviewed.** A pull request that changes one of the trust
  boundaries B1 to B7 updates the matching section here in the same pull
  request: a new entry point, a new file under `.pixel/` or the machine-wide
  state, a new network destination, a new secret, a new hook or install
  target, a new op on the socket, a change to a listed mitigation, or a
  change to a workflow's triggers, permissions or secrets. CONTRIBUTING.md's
  "Definition of done" carries this line, beside its `ARCHITECTURE.md` line.
- **At each release.** Step 3 of the `release` skill reads the new
  `## [x.y.z]` changelog section against section 4; a change that crossed a
  boundary without updating this file gets a `docs` pull request before the
  tag (the prepare pull request itself may only carry version lines and the
  changelog).
- **When a vulnerability is fixed.** The advisory's fix updates the matching
  threat (status and residual) once the advisory is published, not before.
- **Name the code.** Like ARCHITECTURE.md
  ([`.agents/rules/architecture-doc.md`](../.agents/rules/architecture-doc.md)),
  a mitigation is quoted as the code spells it and checked against the tree
  before the push; a mitigation that no longer exists is deleted, not kept
  "for history".

### Index reference validation

`mvp-reference.yml` checks out two public repositories at full commit IDs and
parses them as source data. It does not execute their code or build scripts.
Both checkouts disable persisted credentials; the workflow has read-only
contents permission and uses no deployment secrets. The reference job restores
and saves no shared build cache.

### Setup configuration replacement

The shared text and JSON settings writers synchronize staged bytes before
atomic rename. Gemini brief and Antigravity configuration updates use the
JSON writer, retaining backups, symlink targets and existing permissions.
A failed write or sync is returned before replacement. Parent directories
are not synchronized; full power-loss durability has not been established.
