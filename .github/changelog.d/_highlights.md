**TL;DR** — On a synthetic 100-file Rust diff, `pixel what-changed` took **154 ms instead of 1.91 s** with identical JSON output. The benefit grew with the diff size. On 17 Ruby questions, optional method excerpts saved Codex **12 shell commands** in each of two runs.

### Highlights

- **Fewer lookups with method excerpts.** Try `PIXEL_BRIEF_METHOD_EXCERPT=1` (off by default). Of 62 new code questions, 17 across six Ruby repositories received excerpts. At equal prompt token counts, Codex used **3 instead of 15** shell commands, then **4 instead of 16** with the order reversed. Both versions answered all 17 correctly in each run. The hook uses the existing brief limits and may add context.

- **Faster change analysis (#1693).** Compared with 0.12.7, median runtime improved by **12.4× for 100 files** and **2.1× for 10 files**, with little change for one file. We ran six alternating pairs per size after warm-up on Apple Silicon without a daemon. The 100-file case eliminated 200 individual `git show` calls and two text conversions.
- **Less work per prompt (#1687, #1688, #1689).** Pixel skips automatic indexing outside Git and avoids starting an unavailable classifier. In two synthetic briefs, daemon requests fell from 5 to 4 for test lookup and from 19 to 15 for error tracing. Both answers stayed identical.
- **Clearer diagnostics (#1690, #1691).** Brief feedback distinguishes reading a suggested file from searching it. Pixel retro now includes slow `what-changed` calls and compares them with typical timings by build, route and phase using `slow.py --profile`.
