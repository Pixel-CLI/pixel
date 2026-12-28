# Which Ruby calls change when the hybrid is enabled?

On the pinned Campfire tree, the hybrid removes a false link to `User#title`
and adds the constructor and render calls of an attachment presenter.
An RSpec control retains all three exact calls with either setting.
These results support keeping the receiver rules in a future unified
resolver. On Gumroad, however, 52 exact links disappear. Keep the
default until a candidate preserves the underlying callers.

## Inputs and commands

Use Pixel 0.12.10 candidate `4e88f8ea` (same tree as `c53b04bc`) and
`pixel graph-shadow --lang ruby --examples 10 --metrics off --json`.
The two inputs are

- [Campfire](https://github.com/basecamp/once-campfire/tree/edbc779f4dfc9b26c36310881711ddc976a9dfc8),
  the pinned Rails reference. [Raw output](campfire-shadow.json).
  The 0.12.9 release (`fc999276`) produced identical JSON here.
- The [described_class fixture](../../../crates/pixel-graph/tests/all/ruby_rspec_described_class.rs).
  In a fresh Git repository, commit the contents of `MODEL_V1` and `LEDGER`
  to `app/models/invoice.rb` and `app/models/ledger.rb`, and the strings
  returned by `spec()` and `string_spec()` to `SPEC` and `STRING_SPEC`.
  Check `git rev-parse 'HEAD^{tree}'` against
  `ab314e940446d7635b1fce73e43ec7dfda94d6b4`.
  [Raw output](rspec-shadow.json).

For each input use two independent clean checkouts. Run
`pixel prepare-repo --no-daemon --metrics off --json` with
`PIXEL_GRAPH_SOURCE_RUBY=v1` (the default behavior) in one and
`PIXEL_GRAPH_SOURCE_RUBY=hybrid` in the other. The stored tier checks
used 0.12.9 for Campfire and the 0.12.10 candidate for RSpec.
Compare the following rows as multisets in each `.pixel/graph.v2.db`.

```sql
SELECT s.uid, e.site_line, d.uid, e.tier
FROM edges e JOIN symbols s ON s.id = e.src_id
JOIN symbols d ON d.id = e.dst_id JOIN files f ON f.id = s.file_id
WHERE f.lang = 'ruby' AND e.kind = 'calls';
```

| Input | Exact v1 → hybrid | Probable v1 → hybrid | Unresolved v1 → hybrid |
| --- | ---: | ---: | ---: |
| Campfire | 1,047 → 1,175 | 1,873 → 1,744 | 10,617 → 10,618 |
| RSpec | 3 → 3 | 0 → 0 | 14 → 14 |

On Campfire, 128 exact rows appear and none disappear. 129 probable rows
disappear and none appear. This includes the 109 calls promoted to exact.
The shadow report separately counts 21 additional routes and 151 additional
references. It records 2,113 calls retained from v1. A hybrid that preserves
those calls gives no evidence that the standalone MVP index can replace v1.

## Check the targets

- [Metadata line 18](https://github.com/basecamp/once-campfire/blob/edbc779f4dfc9b26c36310881711ddc976a9dfc8/app/models/opengraph/metadata.rb#L8-L19)
  reads its own `title` accessor. v1 suggests `User#title`. The hybrid
  removes that probable edge and records an unresolved `title` read.
  An increase in unresolved reads can remove a misleading caller.
- [Messages helper line 136](https://github.com/basecamp/once-campfire/blob/edbc779f4dfc9b26c36310881711ddc976a9dfc8/app/helpers/messages_helper.rb#L135-L137)
  constructs `Messages::AttachmentPresentation` and calls `render`.
  The hybrid adds exact calls to the [two methods](https://github.com/basecamp/once-campfire/blob/edbc779f4dfc9b26c36310881711ddc976a9dfc8/app/helpers/messages/attachment_presentation.rb#L1-L15).
- Both graphs link the constant-backed examples to `Billing::Invoice.total`
  once and `Billing::Invoice#lines` twice, despite `Ledger` defining the
  same names. Neither links the string-described group to a model.

## Gumroad and the missing exact links

Repeat both commands and the SQL above on [antiwork/gumroad](https://github.com/antiwork/gumroad/tree/b996417e6fe55b984a8a36b1a2780ef0ca742724)
at the [October pin](../ruby-hybrid-correctness-2026-10-18.md), with
`4e88f8ea` for both passes on macOS arm64, `RAYON_NUM_THREADS=5`.
The [shadow report](gumroad-shadow.json) counts 244,021 calls in v1
and 245,919 in the hybrid. Retain repeated rows on the same line.
Count stored unresolved sites with
`SELECT count(*) FROM unresolved_calls u JOIN files f ON f.id=u.file_id WHERE f.lang='ruby'`.

| Rows | v1 | Hybrid | Added | Removed |
| --- | ---: | ---: | ---: | ---: |
| Exact | 91,918 | 103,902 | 12,036 | 52 |
| Probable | 152,103 | 142,017 | 0 | 10,086 |
| Unresolved | 749,480 | 747,582 | | |

10,084 of the probable losses are promotions at the same caller, line
and target. The remaining 54 changes break down as follows. Paths refer
to the pinned tree above.

- **51 exact RSpec links** from `described_class.new.perform` now target
  `LongRunningJobTracking::PerformWrapper#perform`. The four specs under
  `spec/sidekiq/` cover CreateGlobalSalesTaxSummaryReportJob (22),
  CreateUsStatesSalesSummaryReportJob (8), UploadUsStatesSalesTaxToTaxjarJob
  (20) and PerformDailyInstantPayoutsWorker (1). All four include the
  concern. [Lines 68–77](https://github.com/antiwork/gumroad/blob/b996417e6fe55b984a8a36b1a2780ef0ca742724/app/sidekiq/concerns/long_running_job_tracking.rb#L68-L77)
  prepend the wrapper and call `super`. The wrapper is the first dispatch,
  but the job body still runs. Neither graph has a stored calls edge
  from that wrapper to a job's perform method. A caller query on the job
  can therefore lose relevant tests. Preserve reachability through super
  without claiming that every invocation reaches every job.
- **One exact link** from `app/services/checkout/buyer_currency_eligibility.rb:65`
  to the outer `eligible(currency:, …)` at line 617 is spurious. The
  zero-argument read is inside Decision, a Struct with its own eligible
  member. A correct replacement should model the reader.
- **Two probable links** disappear. The Struct at
  `app/services/checkout/buyer_currency_quote.rb:36` reads its own
  stripe_fx_quote_id, unrelated to StripeDeferredPaymentIntent. In
  `app/mailers/contacting_creator_mailer.rb:116` the hybrid replaces
  a class method with the instance method on DisputeEvidence (lines
  138 and 170 of `app/models/dispute_evidence.rb`), matching the receiver.

These are target checks on losses. We did not audit every addition or
re-estimate the October precision figure.

## Incremental and reference checks

Use two copies per setting with the candidate binary above. Add 64
tracked files pad0.rb through pad63.rb containing `# Pad N` followed by
a newline to the small RSpec fixture to avoid the full-rebuild threshold.
Prepare copy A. Edit both copies identically and prepare both. Require
`timings.graph.build.mode` to be incremental for A with one changed file
and full for B.

- Campfire, insert a newline and six spaces immediately before
  `Messages::AttachmentPresentation.new` in the helper at line 136.
- RSpec, change the Invoice method returns from 0 to 1 and [] to [1].

Compare multisets of all edges (endpoint UIDs, kind, tier, site line and
byte, receiver, callee) and unresolved rows (file, name, enclosing UID,
site line and byte, receiver, kind). All four pairs matched. Counts below
include all file types and edge kinds.

| Input | v1 edges / unresolved | Hybrid edges / unresolved |
| --- | ---: | ---: |
| Campfire | 3,822 / 10,790 | 3,993 / 10,791 |
| RSpec | 3 / 14 | 3 / 14 |

On `5d40f57a` with Rust 1.100.1, the [reference job](../../../.github/workflows/mvp-reference.yml)
passed locally for both Pixel at 85bede7d and Campfire at edbc779f.
With each checkout as `$tree`, use

```sh
PIXEL_MVP_REFERENCE_REPO="$tree" cargo test --locked -p pixel-graph --lib mvp_index::truth::c10_reference_every_row_is_true_of_the_tree -- --ignored --exact
```

The workspace `cargo bench -p pixel-bench --bench ndcg_relevance --locked --no-run`
executable with `--test` gave ranked NDCG@10 of 0.948 on both Rust
settings. Its corpus contains only Rust. It gives no evidence about Ruby
ranking. The focused check below measures that separately.

## Does a user still find the affected spec?

On the Gumroad clones above, take the four jobs whose RSpec links moved.
For each one, the definition target is its file under app/sidekiq and
the caller target is its corresponding file under spec/sidekiq. Each spec
contains a direct described_class.new.perform call. Hold the graph source
setting fixed at preparation and lookup. With the class name and method
UID in [the 16 observations](gumroad-ranking.csv), run

```sh
pixel search-content --scope code --limit 10000 -F "$class" --no-daemon --metrics off --json .
pixel who-calls "$uid" --no-daemon --metrics off --json .
```

Keep the first occurrence of each file in response order. Score a single
target at rank r with 1/log2(r+1) for ranks 1–10 and zero for absence
(rank 0 in the CSV) or a later hit. Average over four jobs per command.
Use the first response only. Both paginated responses already put the
target first. No additional page could improve that rank.

| Query | v1 NDCG@10 | Hybrid NDCG@10 |
| --- | ---: | ---: |
| Class → definition file | 1.000 | 1.000 |
| perform → spec file | 1.000 | 0.565 |

Two specs move from first to second. UploadUsStatesSalesTaxToTaxjarJob
stays first. PerformDailyInstantPayoutsWorker has no returned caller
in the hybrid. This is a targeted regression check on known losses,
so its mean cannot estimate general retrieval quality. It rules out a
straight switch. Conserve the job-specific callers before unification.
No stored rows change in this PR.
