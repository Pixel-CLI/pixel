---
title: "Pixel for Claude Code"
description: "What pixel setup writes into Claude Code's settings and skills: the prompt-submit evidence brief and the pixel skill, how to check the wiring and how to remove it."
agent: "claude-code"
---

<!-- Setup sections: data/agents.toml through layouts/shortcodes/agent-setup.html. The figure below restates content/benchmarks.md#on-whole-agent-tasks: change it there first. -->

{{% agent-setup %}}

## Evidence and limits

On one read-only scoping task with Opus 5.5 at medium effort, median wall time was 36.47 s without hooks and 31.33 s with Pixel 0.12.9 hooks over 11 runs per arm. Answer quality was ungraded. Results may vary with the task and cache. [Method and limits](../../benchmarks/#on-whole-agent-tasks)
