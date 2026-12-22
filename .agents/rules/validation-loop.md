# Candidate validation loop

CI on the current PR head is what validates a change, so publish a reviewable
candidate without waiting for a local gate.

- Work one reviewable concern per PR, from the fetched actual base (the
  immediate parent for a stack). Rebase only on conflict or when the work
  needs a newer base change.
- Local builds, tests, lint, `pixel review-gate . --base <merge-base>` and
  installation are diagnostic tools: use one when it answers a question. For a
  run that stops at the first failure:
  `cargo nextest run -P fast -p <crate>`.
- A local result covers the commit it ran on, not later edits. Keep one Cargo
  writer per `target/`, and report the SHA, command and result.
- Claim installed behaviour (a hook, a deployed prompt, the binary) only from
  a real payload through the installed path; unit tests and CI do not update
  the user's install. AGENTS.md has the safe install procedure.
- Mutation and coverage campaigns run only in scheduled CI on `main`. Before
  changing code for a nightly failure, tell a surviving mutant from a failed
  baseline, a timeout, missing results or infrastructure.
- A PR is ready to merge once CI is green on its current head and the review
  findings are answered.
