# Showing the last use of a parsed option did not save a tool call

On this ripgrep question, adding three source ranges to Pixel's brief
took the agent from 16 calls to 16 across three repetitions. It still
read the surrounding functions. Drop this variant. A replay below tests adding the two conversion excerpts as well.

## Where the chain breaks

Use [ripgrep at 3fce3b5b](https://github.com/BurntSushi/ripgrep/tree/3fce3b5bb0236da2df6d99672afb8a719642eca7)
and Pixel 0.12.9 (`fc999276`, Apple Silicon). Install bundled probes in
an isolated home with `pixel setup --agent codex --yes --json`.
[Binary, question set and probe hashes](pins.json) identify this run.

```sh
pixel prepare-repo --no-daemon --metrics off --json
pixel brief --json --metrics off 'Which flag sets the DFA size limit, and what does the code do with the value it parses?'
```

The diagnostic reported prose, overview, high relevance, open gate and
no judge verdict. In [fold_with](../../../crates/pixel/src/execution_brief/chain.rs#L4166-L4176)
a non-off tier opens before the coverage fallback. The fallback would
also pass here (six shared terms out of seven, 46 structural files).
The [CLI setting step](../../../crates/pixel/src/execution_brief/steps/config_registry/cli_setting.rs#L179-L227)
returns after the first qualifying function that uses the low-level
field. Copying that field qualifies. The later use is in another function.

| Link | Paths under `crates/` | Current brief | Prototype |
| --- | --- | --- | --- |
| Flag name, parser call and storage | `core/flags/defs.rs:1584–1619` | yes | yes |
| Copy into high-level arguments | `core/flags/hiargs.rs:273–281` | yes | yes |
| Conditional builder call | `core/flags/hiargs.rs:512–514` | missing | yes |
| Setter writes the configuration | `regex/src/matcher.rs:223–228` | missing | yes |
| Hybrid cache and separate full DFA limit | `regex/src/config.rs:253–256` | missing | yes |

The live brief also included a repository map and `Cargo.toml:1–45`.
Neither variant included the helper bodies in `defs.rs:7984–7994`
and `cli/src/human.rs:79–100`.

## Test and decision

The scratch script took the unique field assigned by the parser and
copied from `low`. It followed a guarded same-name builder call, a setter
assignment and a use of the stored field as a method argument. It
prepended the three excerpts to the delivered hook response. No change
to the classifier, admission or installed probes. This tests the value
of extra evidence independently of a production implementation.

The synthetic `ember_quota` example copied a value into
`self.opts.ember_quota` and passed it to `heater.attach`. A constant
default, commented call and test module did not supply the final use.
The three ranges were distinct. Commenting out the live call gave an
explicit gap. Renaming the field to `api_key` suppressed the extra output.
These spot checks do not establish production masking or deadline safety.

Before trying the extra excerpts, the threshold was at least two fewer
calls per answer with preserved correctness and no increase in cost.
[Trial rows](trials.csv) include requested read offsets and lengths,
search patterns, provider costs and cache usage in run order.

| Arm | Correct | Calls | Read calls | Turns | Seconds | USD per correct answer |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Brief off | 3/3 | 20 | 13 | 23 | 46.41 | 0.08569 |
| Current | 3/3 | 16 | 11 | 19 | 43.20 | 0.08637 |
| Extra excerpts | 3/3 | 16 | 12 | 19 | 50.03 | 0.09113 |

All nine answers identified `--dfa-size-limit`, parsing into bytes,
the optional value and its use for the hybrid cache. They distinguished
the independent 1 MiB full DFA limit. The current brief therefore left
a gap that the agent recovered through tools. The extra excerpts added
677 bytes and did not clear the threshold.

### Trial protocol

Claude Code 2.1.358, `claude-sonnet-5-6`, medium effort, read-only
`Read,Grep,Glob`, no MCP servers, fresh nonpersistent sessions.
Use `claude -p --output-format stream-json --verbose --include-hook-events`
with a single UserPromptSubmit hook running
`pixel run-hook task-event --provider claude --event prompt-submit`.
Set `PIXEL_BRIEF=0` for off and `1` otherwise. For the prototype insert
the three numbered excerpts in table order before the first source heading.
Prefix the question with `Run <nonce>` on its own line and append
`Answer from source. Cite file paths and lines.` The nonce is the first
16 hex digits of SHA-256 of `<arm>-<rep>` from the CSV.

Each trial produced one hook response with the expected evidence or
empty control, and no permission denials. Use `total_cost_usd` from
the result divided in aggregate by correct answers for each arm.
These are reported costs, without a cache correction. The order was
rotated. Repetitions share one question and provider caches. No inference
about the average prompt or the effect of graph evidence alone follows.

## Separate offline replay

```sh
python3 -I scripts/bench/brief-check.py --all --jobs 1 --bin "$(command -v pixel)" --root "$state" --save-baseline "$state/results.json"
```

Use a fresh state directory. A first parallel attempt stopped at the
ripgrep clone check. The sequential run produced [56 rows](offline.csv)
on the [seven pinned repositories](../../../eval/brief-bench/questions.jsonl).
All briefs contained text. Of the 54 questions with replayable traces,
none covered all recorded calls. `flask-04` and `express-04` lack a trace.
Offline coverage cannot determine whether a live agent would need tools
or answer correctly. The full paired evaluation remains open under #1410.

## Would adding the conversion helpers avoid the follow-up reads?

Require two fewer calls per trial to justify more live sessions. For
each Read in the six enabled trials, intersect its requested lines
(offset through offset + limit − 1, capped at EOF) with numbered source
lines in the delivered excerpts, matching path, line and trimmed text.
Score a replaceable read only if every requested line is present. Repeat
with defs.rs lines 7984–7994 and human.rs lines 79–100 added as an oracle.
Count repeated lines once per read. [Per-read results](read-coverage.csv)
use the same arm and repetition IDs as the live trials.

| Brief | Reads | Requested lines | Covered | With helpers | Whole reads with helpers |
| --- | ---: | ---: | ---: | ---: | ---: |
| Current | 11 | 512 | 0 | 88 | 0 |
| Extra excerpts | 12 | 593 | 21 | 104 | 0 |

Neither clears the gate. This conservative replay cannot predict whether
a person or agent might accept a narrower answer. It does rule out
replacing full reads with those excerpts while returning identical lines.

### Synthetic guard checks

Use a tracked main.rs with a guarded `self.ember_quota` passed to
`heater.ember_quota(size)`, a setter assigning `self.opts.ember_quota`
and a consumer `heater.attach(self.opts.ember_quota)`. Seed the brief with
`ember_quota: low.ember_quota,`. In the scratch prototype the following
checks supplemented the default, comment and test decoys above.

- Duplicate the handoff before the test module. The prototype reports
  “No unique source for handoff.” An initial copy after cfg(test) was
  ignored because this sketch skips the entire suffix, including any
  non-test functions after the module. That shortcut is unsafe to ship.
- Put a password assignment in a comment beside the handoff. The added
  line is masked. Pad each line with 146 spaces and the 1,400-byte
  excerpt cap suppresses the addition.
- Advance the test clock one second before file scanning (320 ms cutoff)
  or run outside a Git tree. Neither case adds context. These checks cover
  the sketch only. No production deadline, masking or classifier changes.
