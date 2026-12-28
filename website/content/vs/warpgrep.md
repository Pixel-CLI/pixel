---
title: "Pixel vs WarpGrep"
description: "Compare local search in Pixel with WarpGrep’s API-backed selection of relevant code spans."
tool: "warpgrep"
---

## How they differ

WarpGrep is Morph's search subagent: a model trained with reinforcement learning (`morph-warp-grep-v2.1`) drives ripgrep, directory listings and file reads on your tree for up to six turns, then hands the agent the code spans it judged relevant. It keeps no index, so there is nothing to build, and each search is a paid call to Morph's API. `pixel search-meaning` answers from an index in `.pixel/`: a ranked list of files with the matching chunk of each, computed on the machine.

## What leaves the machine

WarpGrep's SDK runs its tools locally, but their results, grep lines and reads of up to 800 lines, are the model's next input and are sent to Morph's API. Pixel's search sends nothing: the embedding model is downloaded once, from Hugging Face, on first use, and the index stays on your machine.

## Measurement limits

The [local search comparison](../../benchmarks/#where-a-specialist-wins) covers Pixel and semble. WarpGrep needed separate API access, so the earlier results are archived and no current speed or quality comparison is available.
