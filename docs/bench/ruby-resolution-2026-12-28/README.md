# Which Ruby calls change when the hybrid is enabled?

On the pinned Campfire tree, the hybrid removes a false link to `User#title`
and adds the constructor and render calls of an attachment presenter.
An RSpec control retains all three exact calls with either setting.
These results support keeping the receiver rules in a future unified
resolver. They cover full builds only.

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

Keep the default while testing a single implementation. A candidate still
needs the larger [Gumroad comparison](../ruby-hybrid-correctness-2026-10-18.md),
incremental parity, reference checks and NDCG@10 evidence under #1349.
