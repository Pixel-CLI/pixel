# Does an impact brief reach the agent and save work?

On one Requests question, removing documentation from the brief cut
reported cost per correct answer by 14% but increased tool calls from 12 to
17 across three runs. **Reject this variant.** Every live answer named
the caller shown in the trace. The same call was visible in the excerpt
and discoverable by the agent's first search, so attribution is ambiguous.

Use Pixel 0.12.9 (`fc9992768c20407a26822aaf9cf305910b1e6422`) on macOS
27.3 arm64, an isolated HOME and XDG_CACHE_HOME for hooks, bundled probes
from `pixel setup --agent codex --yes --json`, and `PIXEL_DAEMON_AUTO_START=0`.
Use the prompts, repositories and SHAs in [questions.jsonl](../../../eval/brief-bench/questions.jsonl)
at 5d40f57a. Run `pixel prepare-repo --no-daemon --metrics off --json`
in the clean pinned trees before replay.

## Offline hook responses

For each of the six impact questions, send its prompt once to each adapter
with `PIXEL_METRICS=1`. Run the following in the repository.

```sh
pixel run-hook task-event --provider "$provider" --event prompt-submit < payload.json
```

Use a JSON object with session_id, prompt, cwd and hook_event_name
(UserPromptSubmit). Use a unique session per row. Set brief_only for pi.
For antigravity, write one JSONL user message (role=user, content=prompt)
and supply its transcriptPath, conversationId, workspacePaths containing
the repository root, invocationNum=0, artifactDirectoryPath under .pixel
and modelName=test.

The [40 responses](hook-responses.csv) record one unsplit hook invocation
per case, including ten controls. Extract context, hookSpecificOutput.additionalContext
or the first injectSteps ephemeralMessage. Count a graph result only for
an explicit caller list (`callers (impact d1):`) or a call trace with at
least one indented `calls NAME — location` line. Source excerpts alone
remain unclassified. This measures what the hook emits. Only a live host
can establish what survives multipart transport and what an agent uses.

| Adapter | Impact prompts | Brief marker | Explicit graph | Excerpts only | Agent use |
| --- | ---: | ---: | ---: | ---: | --- |
| Claude | 6 | 6 | 3 | 3 | unknown |
| Codex | 6 | 6 | 3 | 3 | unknown |
| pi | 6 | 6 | 3 | 3 | unknown |
| Devin | 6 | 6 | 3 | 3 | unknown |
| Antigravity | 6 | 6 | 3 | 3 | unknown |

Requests and Flask got one trace edge each, Excalidraw got thirteen.
The latter includes unrelated calls. Delivery counts do not measure relevance.
Pixel, fd and Express lacked a trace edge under this rule.

### Does the model need timing text?

Use the [RENAME control](../../../crates/pixel/tests/cli/prompt_brief_cli.rs#L21-L53)
without data/fixture.txt, tree `9091b1365ca0d66c6dc5011ec84a208187a2893b`.
Disable PIXEL_BRIEF_PACK and PIXEL_BRIEF_PROBES with 0 for this control
only. Repeat with PIXEL_METRICS=1 and 0.

With metrics on, Claude, Codex, pi and Devin returned a systemMessage.
Devin and Antigravity added an 80-byte instruction to repeat the timing
line. With metrics off, all five omitted both signals. SHA-256 of the UTF-8
context before the relay instruction matched across all ten controls.
Every control included an explicit caller list.

**Recommendation** Keep the relay restricted to those two hosts while
metrics are enabled. The [metrics contract](../../../specs/metrics.md#L103)
documents why those users would otherwise lose the visible timing.
Dropping the model instruction trades away that display until a human-only
channel is verified. This replay cannot establish current UI behavior.

## Live Requests trial

Use requests-08 verbatim on stdin at
[611c6162](https://github.com/psf/requests/tree/611c6162cbc4ac2020a2f91c7cfa4f3abf9bbb60).
Before running, require at least 10% lower reported USD per correct answer
than the current brief with no additional calls or errors. Rotate the
order as recorded in [requests.csv](requests.csv). Each session uses
Claude Code 2.1.358, Sonnet 5.6 medium and a fresh settings file with
one UserPromptSubmit command hook (timeout 10 seconds). Use the same
command above with provider claude and the host payload. Set PIXEL_BRIEF
to 0 for off and 1 otherwise. For short, pipe the response through Python
to remove documentation sections from hookSpecificOutput.additionalContext.

```python
context = re.sub(r'(?m)^### [^\n]+ \(documentation section\)\n(?:^\d+\|[^\n]*\n)*', '', context)
```

```sh
claude -p --output-format stream-json --verbose --include-hook-events \
  --setting-sources project,local --settings "$settings" --strict-mcp-config \
  --disable-slash-commands --no-session-persistence --permission-mode dontAsk \
  --tools Read,Grep,Glob --allowedTools Read,Grep,Glob --max-budget-usd 0.5 \
  --model sonnet --effort medium < "$prompt"
```

| Arm | Correct | Context bytes/run | Calls | Reads | Turns | Wall seconds | USD/correct |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Off | 3/3 | 0 | 16 | 10 | 19 | 47.21 | 0.06727 |
| Current | 3/3 | 9,589 | 12 | 4 | 15 | 53.03 | 0.07358 |
| Short | 3/3 | 3,072 | 17 | 13 | 20 | 51.83 | 0.06311 |

Review against `git grep -nE 'prepare_cookies\(|merge_cookies\(' -- src/requests`.
Require both session merges (sessions.py lines 268 and 531–532), all
three direct prepare_cookies callers (models.py 443, sessions.py 269 and
auth.py 305) and no invented callers. Each answer identified initial
preparation, redirect and Digest retry. A precise call site counted even
when the method name was omitted. This scores the requested caller set,
without grading incidental advice. All nine succeeded with one hook
response and zero permission denials. None answered without tools.

Count use only when an answer or action identifies a delivered edge before
another source reveals it. Six of six enabled responses contained the
prepare → prepare_cookies trace. All six also showed the same call on
line 443 and all nine sessions began by searching for prepare_cookies.
Thus six enabled runs were ambiguous and zero uniquely attributable.
The three controls received no trace.

Counts and times are totals. Divide all result.total_cost_usd values,
including unsuccessful attempts, by the number correct in each arm.
Cache reads totaled 121,665, 236,037 and 159,867 tokens respectively.
Repetition can reuse the provider cache. These are CLI-reported costs,
without invoice reconciliation or simulated first-use adjustments.
This pilot covers one host and one question. The complete 56-question
paired benchmark and live attribution on other hosts remain open.

## Can the cited lines replace later reads?

Test a second idea offline before spending more on trials. Require at least
one fully replaceable Read per enabled session, preserving every requested
line. For each Read, use the requested offset and limit capped at EOF.
Intersect path, line number and trimmed text with numbered context excerpts.
The [17 reads](read-coverage.csv) in the current and short arms requested
122 and 669 lines respectively, counting repetitions. Neither arm had
even a partial intersection. For instance, short-1 requested models.py
lines 360–379 while the brief showed 424–451 and 699–720. Other reads included sessions.py and auth.py. The with_helpers column is identical here
because the helper variant applies only to the separate ripgrep trial.

Reject a read substitution on this evidence. That leaves open whether
an agent would voluntarily narrow a read when prompted. The offline
calculation makes no assumption about the cost of a new live run.

## Can three successful hooks still truncate a brief?

Yes. On `ripgrep-08` both Claude and Codex adapters printed 29,276 of
29,420 UTF-8 bytes. The missing 144 bytes were the final search instruction
beginning “Any search beyond these lines”. All three parts were on time.
Checking just the number of hooks and positive output would accept this
delivery. Require equality with the prompt record and one of each part.

For [this offline replay](multipart.csv), use the same binary, probe home,
source pins and environment as above, with history indexed on each pin
(`pixel build-index --history .`). For every question in file order, run
Claude then Codex with a fresh session per adapter. Use the same payload
for all three concurrent processes, with K from 1 through 3.

```sh
pixel run-hook task-event --provider "$provider" --event prompt-submit --part "$K/3" < payload.json
```

Join `hookSpecificOutput.additionalContext` in part order, treating absent
context as empty. Compare those bytes with the corresponding stored text
in `.pixel/brief-parts/` before moving to the next question. Require exact
equality on every nonempty brief. The CSV lists emitted bytes per part
and the SHA-256 of their concatenation, identical across adapters for each
question. Both adapters passed 55/56. Comparing the prompt and part byte
counts in `.pixel/brief-feedback.jsonl` reproduced every classification.

Under the explicit graph rule above, five questions per adapter had graph
evidence in the combined output (`graph`). Only four had it in part one
(`graph_first`). The trace for `ripgrep-04` began in part two. This tests
hook output only. No agent ran and use remains unknown.
