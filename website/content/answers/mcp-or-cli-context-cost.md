---
title: "MCP server or CLI: what does an agent tool cost per turn?"
description: "Check what an agent loads from MCP schemas, CLI skills and prompt hooks, then compare usage on the same task."
answer: "mcp-or-cli-context-cost"
---

## What reaches the model

An MCP server can describe each tool with a name, purpose and argument schema. The host can load those definitions up front or defer them. A CLI integration can load guidance from a skill. Pixel can also send a brief with source excerpts when you submit a question.

## Compare the same task

Use fresh sessions on the same revision with the same model, effort and question. Change only the integration. Inspect the initial context and hook output where the host exposes them. Then compare tool results, follow-up reads and the accuracy of the answers.

For Pixel, run `pixel brief` with the question to preview possible evidence. Check the actual session to see what arrived. Use the provider's usage record for billing and keep cached input separate. If the host hides an input, report it as unknown.
