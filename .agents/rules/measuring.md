# Measurements That Can Be Trusted

Always loaded: what a number has to carry before it counts as evidence.

Every rule below was written after a claim that was wrong while looking
right. None of them is about being careful; each names a check that takes
seconds and would have caught the case beside it.

- **Verify fixture paths at the corpus commit.** A bulk rename in #926
  changed frozen benchmark paths to `pixel-setup`. The old corpus still
  uses `pixel-install`, so both tools lost credit for correct answers
  (verified 2026-12).
- **Read a run's identity before citing it.** `gh run view <id> --json
  headSha,displayTitle,event` — the job names are identical across pull
  requests, so a green run proves nothing until its head is yours. A run was
  quoted as "my branch merged with #207" while it belonged to an unrelated
  pull request — one adding a `classify` command, still in review — and the
  conclusion drawn from it ("the gate passes now, nothing to do") was false.
- **Check a rubric miss against the answer before tuning the brief.** Replay
  saved ON and OFF answers with both rubrics to isolate a grader change.
  Verified 2026-12: nextest's 5/12 answer gave the correct CI policy.
- **Report the number, never the colour.** "Mutants is green" is not a
  result; "107 tested, 79 caught, 28 unviable, 0 missed, verdict `tested`"
  is. A gate can pass having tested nothing at all — `scripts/ci/mutants-gate.py`
  exists because that happened, and calls the two cases `not-applicable` and
  `vacuous`. The count is the only part of a green check that carries
  information.
- **Quote the command beside the number.** A count nobody can re-derive is a
  rumour, and three forms that read alike answer three different questions.
  `git diff origin/main...HEAD` (three dots) diffs the merge base against
  HEAD: what this branch changed, which is what a pull request owes.
  `git diff origin/main..HEAD` (two dots) diffs the two commits, so it also
  carries everything `main` gained since you branched. `git diff origin/main`
  (one revision, no range) diffs `main` against the **working tree**,
  uncommitted edits included. The last two put other people's code under
  mutation — 113 mutants where the pull request owed 103, ten of them in a
  file another pull request had just rewritten — and a count that is too high
  reads as extra diligence, so nothing questions it.
- **An ablation changes one input, and you say which.** Renaming a function
  also moves the tokens of its name; folding a method into another moves its
  name instead of removing it. Both were reported as "the name is not the
  lever", both had moved a second input, and the two results looked like a
  contradiction for an hour. If you cannot name what was held constant, the
  result is about the pair, not about the variable.
- **Measure the baseline, not just the after.** "X moved the score" needs the
  score without X. A file was described as losing a near-tie by 0.0175 when
  the reference measurement showed it had never been in the ranking at all —
  a different phenomenon, with a different cause and a different fix.
- **A contradiction is not resolved by the newer measurement.** When two runs
  disagree, both are usually right and one description is wrong. Re-run the
  single control that separates them before correcting anything, and say
  which of the two you are retracting.
- **A published explanation is part of the deliverable.** A doc comment or a
  changelog entry that explains a trap wrongly is worse than one that says
  nothing: the next reader goes looking for the wrong cause. When a
  measurement corrects a merged claim, correct the merged text too.

- **Pin the probes as well as the binary for a brief baseline.** The brief runs
  installed programs from `~/.pixel/plugins/`; a binary at a known commit
  can still execute older probes. Freeze the bundled manifests and programs
  from that commit in a separate home, record their hashes, and use it for
  every arm. Verified 2026-10-17: two installed probes differed from main.

- **Docker brief delivery (verified 2026-12).** A direct hook preflight can pass
  with every installed Codex hook untrusted. For a live claim, use
  `--review-pixel-hooks` and check each scored thread’s prompt-specific
  delivery receipt, including the empty hook cache for a brief-off control.

- **Repeating a prompt makes the brief look free (verified 2026-12-23).** From
  the second repetition on, the provider reads the whole prompt from its cache
  (Claude Opus: $0.20/M read against $8/M written for one hour), so a longer
  brief costs almost nothing in the measurement and its full price to a user
  who asks once. The live A/B of #1719 said $0.030 per run where a first
  question costs $0.096, and #1720's gain did not show at all. Put a unique
  line at the head of each run's prompt, or price the first turn again from the
  transcript. A runner that lets the hook add the brief after the prompt needs
  the unique line in the prompt. `scripts/bench/ab-brief-live.py` records the
  cache reads but does neither yet.
