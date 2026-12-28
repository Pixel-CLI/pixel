// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

// node scripts/bench/pi-brief-history.mjs (Node 22.13+). Offline adapter
// replay with a fake hook. Count only Pixel content bytes, never token cost.
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

const root = mkdtempSync(join(tmpdir(), "pixel-pi-"));
const source = readFileSync("crates/pixel-setup/assets/pi-brief.ts", "utf8");
const asModule = (js) => "data:text/javascript;base64," + Buffer.from(js).toString("base64");
const mockUi = asModule("export let getMarkdownTheme, keyText, Box, Container, Markdown, MouseRegion, TruncatedText");
const hook = join(root, "fake pixel");
const bytes = (messages) => messages.reduce((total, m) =>
  m.role === "custom" && m.customType === "pixel-brief" ? total + Buffer.byteLength(m.content) : total, 0);

async function replay(mode) {
  if (mode === undefined) delete process.env.PIXEL_PI_BRIEF_HISTORY;
  else process.env.PIXEL_PI_BRIEF_HISTORY = mode;
  process.env.PIXEL_BRIEF_DEDUPE = "1";
  const code = stripTypeScriptTypes(source.replace("__PIXEL_BIN__", JSON.stringify(hook)))
    .replace("@earendil-works/pi-coding-agent", mockUi).replace("@earendil-works/pi-tui", mockUi);
  const register = (await import(asModule(code) + "#" + mode)).default;
  const events = {};
  register({ registerMessageRenderer() {}, on(name, fn) { events[name] = fn; } });
  const consume = async (messages) => (await events.context?.({ messages }))?.messages ?? messages;
  const current = mode === "current";
  const ctx = { cwd: root, sessionManager: { getSessionId: () => "fixture" } };
  const payload = join(root, "payload.json");
  const skill = '<skill name="style" location="/test/style">\nSkill instructions\n</skill>';
  const question = "Where is the cache?";
  // Pi can prepend a skill to user text. Capture what actually reaches the
  // hook, including unwanted calls for a missing prompt or a bare skill.
  const skipped = Symbol("no hook call");
  const received = [];
  for (const event of [{}, { prompt: skill }, { prompt: question }, { prompt: skill + "\n\n" + question }]) {
    const result = await events.before_agent_start(event, ctx);
    if (!existsSync(payload)) {
      received.push(skipped);
      continue;
    }
    received.push(JSON.parse(readFileSync(payload, "utf8")).prompt);
    rmSync(payload);
    assert.equal(result.message.customType, "pixel-brief");
    assert.ok(result.message.content.startsWith(current ? "dedupe=0" : "dedupe=1"));
    assert.equal(process.env.PIXEL_BRIEF_DEDUPE, "1");
  }
  assert.deepEqual(received, [skipped, skipped, question, question]);

  const history = [];
  const totals = [];
  for (const n of [7000, 8000, 8000, 8200, 13800]) {
    const turn = [
      { role: "user", content: "[PIXEL:BRIEF] user text" },
      { role: "custom", customType: "pixel-brief", content: "x".repeat(n) },
      { role: "custom", customType: "other", content: "[PIXEL:BRIEF]" },
      { role: "assistant", content: "tool call" },
      { role: "toolResult", content: "result" },
    ];
    history.push(...turn);
    const original = structuredClone(history);
    const request = await consume(history);
    totals.push(bytes(request));
    assert.deepEqual(request.slice(-turn.length), turn);
    assert.deepEqual(await consume(history), request);
    assert.deepEqual(history, original);
  }
  history.push({ role: "user", content: "No new brief" });
  assert.deepEqual(await consume(history), current ? history.filter(m => m.customType !== "pixel-brief") : history);
  const orphan = history.slice(1, 5);
  assert.deepEqual(await consume(orphan), orphan);
  return totals;
}

try {
  writeFileSync(hook, '#!/bin/sh\ncat >payload.json\nprintf \'{"context":"dedupe=%s"}\\n\' "$PIXEL_BRIEF_DEDUPE"\n', { mode: 0o700 });
  const normal = await replay(undefined);
  assert.deepEqual(normal, [7000, 15000, 23000, 31200, 45000]);
  assert.deepEqual(await replay("unknown"), normal);
  const current = await replay("current");
  assert.deepEqual(current, [7000, 8000, 8000, 8200, 13800]);
  console.log(JSON.stringify({ normal, current }));
} finally {
  rmSync(root, { force: true, recursive: true });
}
