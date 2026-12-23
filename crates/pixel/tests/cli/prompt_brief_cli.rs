// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! The evidence brief rides the registered `task-event` prompt hook: a code
//! prompt in an indexed repository gets `[PIXEL:BRIEF]` as additional context,
//! every other case gets nothing extra, and no case builds or refreshes an index.

use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use pixel_setup::config::{BRIEF_WINDOW_COMMAND_MAX_MS, BRIEF_WINDOW_ENV, BRIEF_WINDOW_MAX_MS};
use serde_json::{Value, json};

use crate::support::{Scratch, daemons_serving, git, pixel_command};

const RENAME: &str = "handleError in packages/ui/handleError.ts is being renamed to reportError. Which files change?";

fn fixture(tag: &str) -> Scratch {
    let root = Scratch::for_test("prompt-brief-cli", tag);
    std::fs::create_dir_all(root.join("packages/ui")).unwrap();
    std::fs::create_dir_all(root.join("apps/web")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    std::fs::write(
        root.join("packages/ui/handleError.ts"),
        "export function handleError(e: Error): string {\n  return \"boom \" + e.message;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("apps/web/page.tsx"),
        [
            "import { handleError } from \"../../packages/ui/handleError\";",
            "export function Page() {",
            "  try { return 1; } catch (e) { return handleError(e as Error); }",
            "}",
            "export function Other() { return handleError(new Error(\"x\")); }",
            "",
        ]
        .join("\n"),
    )
    .unwrap();
    std::fs::write(root.join("data/out.json"), "{\"handleError\": 1}\n").unwrap();
    // A tree of its own: two fixtures with the same tree committed in the same
    // second share a commit, so the shared base-shard cache answers both and a
    // test that asserts its shard did not move reads another test's write.
    std::fs::write(root.join("data/fixture.txt"), format!("{tag}\n")).unwrap();
    std::fs::write(root.join(".gitignore"), ".pixel/\n").unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "fixture"]);
    root
}

/// A fixture with the text index and the graph built, as a repository that
/// has been used with Pixel before.
fn indexed(tag: &str) -> Scratch {
    let root = fixture(tag);
    let search = pixel_command()
        .args(["search-content", "-F", "handleError", "-l", "--no-daemon"])
        .args(["--metrics", "off"])
        .arg(&*root)
        .output()
        .unwrap();
    assert!(search.status.success(), "{search:?}");
    let graph = pixel_command()
        .args(["rebuild-graph", "--metrics", "off"])
        .arg(&*root)
        .output()
        .unwrap();
    assert!(graph.status.success(), "{graph:?}");
    root
}

/// Hold the lock that serializes this module's timed calls, across threads
/// (`cargo test`) and processes (nextest). Each brief races a wall-clock
/// window; thirty of them at once on a loaded laptop ran every one out and
/// left the hooks with nothing to assert on. A caller never takes it twice.
fn timed() -> std::fs::File {
    let lock =
        std::fs::File::create(std::env::temp_dir().join("pixel-prompt-brief-cli.lock")).unwrap();
    lock.lock().unwrap();
    lock
}

fn hook(root: &Path, provider: &str, prompt: &str, env: &[(&str, &str)]) -> Value {
    let payload = json!({
        "session_id": "brief-session",
        "prompt": prompt,
        "cwd": root,
        "hook_event_name": "UserPromptSubmit",
    });
    run_hook(root, provider, "prompt-submit", &payload, |command| {
        command.env_remove("PIXEL_BRIEF");
        // These tests are about the packet; the region pack has its own.
        command.env("PIXEL_BRIEF_PACK", "0");
        // The longest window a hook allows: these tests are about the packet,
        // `the_brief_command_json_should_carry_the_window_*` about the window.
        command.env(BRIEF_WINDOW_ENV, BRIEF_WINDOW_MAX_MS.to_string());
        for (key, value) in env {
            command.env(key, value);
        }
    })
}

/// Run `pixel run-hook task-event` for `event` with `payload` on stdin;
/// `configure` adjusts the environment of the hook after the defaults.
fn run_hook(
    root: &Path,
    provider: &str,
    event: &str,
    payload: &Value,
    configure: impl FnOnce(&mut Command),
) -> Value {
    let mut command = pixel_command();
    command
        .current_dir(root)
        .env("PIXEL_METRICS", "0")
        .args(["run-hook", "task-event", "--provider", provider])
        .args(["--event", event])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure(&mut command);
    let _timed = timed();
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn a_hook_should_prefer_the_payload_directory_even_when_launched_at_the_repo_root() {
    let root = fixture("directory");
    let local = "packages/ui/handleError.ts";
    let other = "apps/web/handleError.ts";
    std::fs::copy(root.join(local), root.join(other)).unwrap();
    git(&root, &["add", other]);
    git(&root, &["commit", "-qm", "add homonym"]);
    for (stage, args) in [
        (
            "text",
            &["search-content", "-F", "handleError", "-l", "--no-daemon"][..],
        ),
        ("graph", &["rebuild-graph"][..]),
    ] {
        let index = pixel_command().args(args).arg(&*root).output().unwrap();
        assert!(index.status.success(), "{index:?}");
        let payload = json!({
            "session_id": stage,
            "prompt": "Where is handleError defined?",
            "cwd": root.join("packages/ui"),
            "brief_only": true,
        });
        let reply = run_hook(&root, "pi", "prompt-submit", &payload, |cmd| {
            cmd.env("PIXEL_DAEMON_AUTO_START", "0")
                .env(BRIEF_WINDOW_ENV, BRIEF_WINDOW_MAX_MS.to_string());
        });
        let text = reply["context"].as_str().unwrap_or_default();
        assert_eq!(text.contains("text fallback"), stage == "text", "{text}");
        let first = text.find(local).unwrap_or_else(|| panic!("{text}"));
        let second = text.find(other).unwrap_or_else(|| panic!("{text}"));
        assert!(first < second, "{stage}: {text}");
        assert!(!root.join("packages/ui/.pixel").exists());
    }
}

fn context(output: &Value) -> &str {
    output["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_else(|| panic!("no additional context in {output}"))
}

#[test]
fn a_delivered_brief_carries_the_metrics_line_as_a_system_message() {
    let root = indexed("metrics-line");
    for provider in ["claude", "codex"] {
        let output = hook(&root, provider, RENAME, &[("PIXEL_METRICS", "")]);
        // env_remove cannot be passed through `env`, so clear the veto by
        // pointing it at a non-"0" value.
        let message = output["systemMessage"]
            .as_str()
            .unwrap_or_else(|| panic!("no systemMessage in {output}"));
        assert!(
            message.starts_with("🟩 pixel prompt-submit ❀ "),
            "{provider}: {message}"
        );
    }

    let silenced = hook(&root, "codex", RENAME, &[("PIXEL_METRICS", "0")]);
    assert!(
        silenced.get("systemMessage").is_none(),
        "the veto silences the line: {silenced}"
    );
}

#[test]
fn a_devin_brief_should_ask_the_model_to_relay_the_metrics_line_it_cannot_draw() {
    let root = indexed("devin-metrics-line");
    let output = hook(&root, "devin", RENAME, &[("PIXEL_METRICS", "")]);
    let line = output["systemMessage"]
        .as_str()
        .unwrap_or_else(|| panic!("no systemMessage in {output}"));
    assert!(line.starts_with("🟩 pixel prompt-submit ❀ "), "{line}");
    assert!(
        context(&output).ends_with(&format!(
            "\n\nEnd your answer with this line, verbatim: {line}"
        )),
        "{output}"
    );
    // Claude and Codex draw the line themselves: their brief stays as it was.
    let claude = hook(&root, "claude", RENAME, &[("PIXEL_METRICS", "")]);
    assert!(!context(&claude).contains("End your answer"), "{claude}");
    let silenced = hook(&root, "devin", RENAME, &[("PIXEL_METRICS", "0")]);
    assert!(
        !context(&silenced).contains("End your answer"),
        "{silenced}"
    );
}

fn stamp(path: &Path) -> (u64, SystemTime) {
    let meta = std::fs::metadata(path).unwrap();
    (meta.len(), meta.modified().unwrap())
}

#[test]
fn rename_prompt_should_carry_files_definition_and_callers_in_the_hook_context() {
    let root = indexed("rename");
    for provider in ["claude", "codex"] {
        // The built-in probe steps (`name-files`) would add their blocks here.
        let output = hook(&root, provider, RENAME, &[("PIXEL_BRIEF_PROBES", "0")]);
        assert_eq!(
            output["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit",
            "{provider}"
        );
        assert_eq!(
            context(&output),
            [
                "[PIXEL:BRIEF]",
                "kind: lookup",
                "anchors: handleError, reportError, packages/ui/handleError.ts",
                "defined: function handleError packages/ui/handleError.ts:1-3 — export function handleError(e: Error): string {   return \"boom \" + e.message; }",
                "files: apps/web/page.tsx:1 — import { handleError } from \"../../packages/ui/handleError\";; apps/web/page.tsx:3 —   try { return 1; } catch (e) { return handleError(e as Error); }; apps/web/page.tsx:5 — export function Other() { return handleError(new Error(\"x\")); }; packages/ui/handleError.ts:1 — export function handleError(e: Error): string {",
                "callers (impact d1): apps/web/page.tsx -> Page:2; apps/web/page.tsx -> Other:5",
                "excluded (generated): data/out.json",
                "coverage: 4/4 ops answered",
                "read: packages/ui/handleError.ts:1-3 — handleError",
                "also: apps/web/page.tsx:2-4 — Page",
                "Read these ranges (in parallel, one turn) before any search. If they don't answer, search as usual.",
                "Any search beyond these lines: use the `pixel` skill (`pixel find-code`, `pixel who-calls`, `pixel search-content`) before grep, rg, find or ls.",
            ]
            .join("\n"),
            "{provider}"
        );
    }
}

#[test]
fn literal_lookup_should_skip_impact_and_answer_every_op() {
    let root = indexed("lookup");
    let output = hook(&root, "claude", "where is `handleError` defined?", &[]);
    let text = context(&output);
    assert!(text.contains("\ndefined: function handleError packages/ui/handleError.ts:1-3 — export function handleError"));
    assert!(!text.contains("callers (impact"), "{text}");
    assert!(text.contains("\ncoverage: 3/3 ops answered\n"), "{text}");
}

#[test]
fn an_unindexed_repository_should_get_no_brief_and_no_index() {
    let root = fixture("unindexed");
    let output = hook(&root, "claude", RENAME, &[]);
    assert_eq!(output, json!({}));
    assert!(!root.join(".pixel/base.shard").exists());
    assert!(!root.join(".pixel/graph.v2.db").exists());
}

#[test]
fn a_prompt_that_asks_nothing_about_code_should_get_no_brief() {
    let root = indexed("trivial");
    for prompt in ["thanks, that looks good", "commit this and push it"] {
        assert_eq!(hook(&root, "claude", prompt, &[]), json!({}), "{prompt}");
    }
}

/// The desktop app writes its reminders in front of what the user typed.
#[test]
fn a_reminder_in_front_of_a_prompt_should_not_steer_its_brief() {
    let root = indexed("app-reminder");
    let reminder = format!("<system-reminder>\n{RENAME}\n</system-reminder>");
    assert_eq!(
        hook(&root, "claude", &format!("{reminder}\nmerge the PR"), &[]),
        json!({}),
        "a git request stays one under a reminder that names code"
    );
    let event = format!("<side-sessions-event>{RENAME}</side-sessions-event>");
    assert_eq!(hook(&root, "claude", &event, &[]), json!({}));
    let asked = hook(&root, "claude", &format!("{reminder}\n{RENAME}"), &[]);
    assert!(context(&asked).starts_with("[PIXEL:BRIEF]"), "{asked}");
}

/// A subagent's report names the code it worked on, and is not a question.
#[test]
fn a_message_from_another_agent_should_get_no_brief_unless_a_prompt_quotes_it() {
    let root = indexed("agent-message");
    let message = format!(
        "Another Claude session sent a message while you were working:\n<agent-message from=\"a1\">\n{RENAME}\n</agent-message>"
    );
    for envelope in [
        message.clone(),
        format!("<system-reminder>ctx</system-reminder>\n{message}"),
        format!("<system-reminder id=\"r1\">\n{message}\n</system-reminder>"),
        format!("<agent-message from=\"a1\">\n{RENAME}\n</agent-message>"),
    ] {
        assert_eq!(
            hook(&root, "claude", &envelope, &[]),
            json!({}),
            "{envelope}"
        );
    }
    let quoted = format!("{RENAME} The report I got was:\n{message}");
    let output = hook(&root, "claude", &quoted, &[]);
    assert!(context(&output).starts_with("[PIXEL:BRIEF]"), "{output}");
}

#[test]
fn the_environment_and_the_repository_setting_should_each_switch_the_brief_off() {
    let root = indexed("opt-out");
    for value in ["0", "off", "false"] {
        assert_eq!(
            hook(&root, "claude", RENAME, &[("PIXEL_BRIEF", value)]),
            json!({}),
            "PIXEL_BRIEF={value}"
        );
    }
    assert!(
        context(&hook(&root, "claude", RENAME, &[("PIXEL_BRIEF", "1")]))
            .starts_with("[PIXEL:BRIEF]")
    );
    std::fs::write(root.join(".pixel/config.yaml"), "brief: false\n").unwrap();
    assert_eq!(hook(&root, "claude", RENAME, &[]), json!({}));
}

#[test]
fn pi_should_keep_its_own_decision_without_a_brief() {
    let root = indexed("pi");
    let output = hook(&root, "pi", RENAME, &[]);
    assert!(output.get("context").is_none(), "{output}");
    assert!(output.get("hookSpecificOutput").is_none(), "{output}");
}

#[test]
fn a_stale_graph_should_be_named_and_never_rebuilt_by_the_hook() {
    let root = indexed("stale");
    std::fs::write(
        root.join("apps/web/page.tsx"),
        "export function Page() { return 2; }\n",
    )
    .unwrap();
    let graph = root.join(".pixel/graph.v2.db");
    let shard = root.join(".pixel/base.shard");
    let before = (stamp(&graph), stamp(&shard));
    let output = hook(&root, "claude", RENAME, &[]);
    let text = context(&output);
    assert!(
        text.contains("\nunresolved: find-symbol handleError: the graph is stale\n"),
        "{text}"
    );
    assert!(!text.contains("callers (impact"), "{text}");
    assert!(text.contains("\ncoverage: 1/2 ops answered\n"), "{text}");
    assert!(text.contains("\npacket partial —"), "{text}");
    assert_eq!(before, (stamp(&graph), stamp(&shard)));
}

#[test]
fn no_file_anchor_in_a_hook_brief_should_carry_a_zero_line() {
    let root = indexed("no-zero-line");
    for provider in ["claude", "codex"] {
        let text = context(&hook(&root, provider, RENAME, &[])).to_string();
        // Every `path:line` and `via:line` the block renders, in either list
        // it can appear in. A row the search answered without a line number
        // has to render as a bare path.
        for anchor in anchors(&text) {
            let line = anchor
                .rsplit_once(':')
                .unwrap_or_else(|| panic!("no line on {anchor:?} in\n{text}"));
            assert_ne!(line.1, "0", "a zero line anchor {anchor:?} in\n{text}");
            assert!(
                line.1.chars().all(|ch| ch.is_ascii_digit()),
                "a non-numeric line {anchor:?} in\n{text}"
            );
        }
    }
}

/// The `path:line` and `via:line` tokens of a rendered brief.
fn anchors(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.split_once(": "))
        .find(|(label, _)| matches!(*label, "files" | "callers (impact d1)"))
        .map_or_default(|(_, body)| body)
        .split([' ', ';'])
        .map(str::trim)
        .filter(|token| token.contains('.') && token.contains(':'))
        .map(ToString::to_string)
        .collect()
}

#[test]
fn a_missing_graph_should_leave_the_text_evidence_and_build_nothing() {
    let root = fixture("no-graph");
    let search = pixel_command()
        .args(["search-content", "-F", "handleError", "-l", "--no-daemon"])
        .args(["--metrics", "off"])
        .arg(&*root)
        .output()
        .unwrap();
    assert!(search.status.success(), "{search:?}");
    let output = hook(&root, "claude", RENAME, &[]);
    let text = context(&output);
    assert!(
        text.contains("apps/web/page.tsx:1 — import { handleError }"),
        "{text}"
    );
    assert!(
        text.contains("packages/ui/handleError.ts:1 — export function handleError"),
        "{text}"
    );
    assert!(
        text.contains("\nunresolved: find-symbol handleError: the graph is not built\n"),
        "{text}"
    );
    assert!(!root.join(".pixel/graph.v2.db").exists());
}

/// `pixel brief "<prompt>"` is the same chain, on stdout, for harnesses
/// without a prompt-submit context channel (OpenCode's plugin calls it).
#[test]
fn the_brief_command_should_print_the_brief_or_stay_silent() {
    let root = indexed("brief-cmd");
    let _timed = timed();
    let output = pixel_command()
        .current_dir(&*root)
        .env("PIXEL_BRIEF_PACK", "0")
        .env(BRIEF_WINDOW_ENV, BRIEF_WINDOW_COMMAND_MAX_MS.to_string())
        .args(["brief", RENAME, "--metrics", "off"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("[PIXEL:BRIEF]"), "{text}");
    assert!(text.contains("coverage:"), "{text}");

    let silent = pixel_command()
        .current_dir(&*root)
        .args(["brief", "thanks, that looks good", "--metrics", "off"])
        .output()
        .unwrap();
    assert!(silent.status.success());
    assert!(silent.stdout.is_empty());
}

#[test]
fn the_brief_command_should_leave_an_unindexed_repository_untouched() {
    let root = fixture("brief-cmd-unindexed");
    let output = pixel_command()
        .current_dir(&*root)
        .args(["brief", RENAME, "--metrics", "off"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(!root.join(".pixel").exists());
}

fn brief_json(root: &Path, prompt: &str, env: &[(&str, &str)]) -> Value {
    let mut command = pixel_command();
    command
        .current_dir(root)
        .env("PIXEL_BRIEF_PACK", "0")
        // The built-in probe steps would run here (`probe_ms`); a test that
        // wants them says so in `env`.
        .env("PIXEL_BRIEF_PROBES", "0")
        .env(BRIEF_WINDOW_ENV, BRIEF_WINDOW_COMMAND_MAX_MS.to_string())
        .args(["brief", prompt, "--json", "--metrics", "off"]);
    for (key, value) in env {
        command.env(key, value);
    }
    let output = {
        let _timed = timed();
        command.output().unwrap()
    };
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&output.stdout)))
}

fn logged(root: &Path) -> Vec<Value> {
    std::fs::read_to_string(root.join(".pixel/brief-decisions.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn the_brief_command_should_print_its_decision_as_json_beside_the_brief() {
    let root = indexed("brief-json");
    let decision = brief_json(&root, RENAME, &[]);
    assert_eq!(decision["signal"], "strong");
    assert_eq!(decision["gate"], "unjudged");
    assert_eq!(decision["enforced"], false);
    assert_eq!(decision["typed"], RENAME);
    let text = decision["brief"].as_str().unwrap();
    assert!(text.starts_with("[PIXEL:BRIEF]"), "{text}");
    assert_eq!(decision["bytes"].as_u64().unwrap(), text.len() as u64);
    assert_eq!(decision["answered"], 4);
    assert_eq!(decision["sha256"].as_str().unwrap().len(), 64);
    // The decision fields match exactly; only the log adds provenance.
    let mut kept = decision.clone();
    kept.as_object_mut().unwrap().remove("brief");
    let mut records = logged(&root);
    assert_eq!(records.len(), 1);
    let provenance = records[0]
        .as_object_mut()
        .unwrap()
        .remove("provenance")
        .unwrap();
    assert_eq!(provenance["schema_version"], 1);
    assert_eq!(provenance["source"], "brief");
    assert_eq!(provenance["build_commit"], env!("PIXEL_BUILD_COMMIT"));
    assert_eq!(records, [kept]);
}

#[test]
fn the_brief_command_json_should_carry_the_window_the_cut_and_the_stage_timings() {
    let root = indexed("brief-json-stages");
    let decision = brief_json(&root, RENAME, &[("PIXEL_BRIEF_WINDOW_MS", "900")]);
    // The fields that tell a brief its window cut from a complete one.
    assert_eq!(decision["deadline_ms"], 900);
    assert_eq!(decision["cut"], false);
    let stages = &decision["stages"];
    let elapsed = decision["elapsed_ms"].as_u64().unwrap();
    for stage in ["search_ms", "rank_ms", "render_ms"] {
        let ms = stages[stage]
            .as_u64()
            .unwrap_or_else(|| panic!("{stage}: {stages}"));
        assert!(ms <= elapsed, "{stage} {ms} > elapsed {elapsed}");
    }
    assert_eq!(stages["probe_ms"], Value::Null, "{stages}");
    let declined = brief_json(&root, "thanks, that looks good", &[]);
    assert_eq!(declined["deadline_ms"], Value::Null);
    assert_eq!(declined["stages"]["search_ms"], Value::Null);
}

#[test]
fn the_brief_command_should_say_why_a_prompt_got_no_brief() {
    let root = indexed("brief-json-declined");
    let quiet = brief_json(&root, "thanks, that looks good", &[]);
    assert_eq!(quiet["gate"], "declined");
    assert_eq!(quiet["reason"], "not_about_code");
    assert_eq!(quiet["brief"], Value::Null);
    assert_eq!(quiet["signal"], Value::Null);
    let continuation = brief_json(&root, "ok", &[]);
    assert_eq!(continuation["reason"], "continuation");
    // A prompt about nothing is a decision worth keeping; an "ok" is not.
    let kept = logged(&root);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0]["typed"], "thanks, that looks good");

    let off = brief_json(&root, RENAME, &[("PIXEL_BRIEF", "0")]);
    assert_eq!(off["reason"], "disabled");
    let bare = fixture("brief-json-unindexed");
    let unindexed = brief_json(&bare, RENAME, &[]);
    assert_eq!(unindexed["reason"], "unindexed");
    assert!(!bare.join(".pixel").exists());
}

#[test]
fn the_decision_log_should_stay_off_when_pixel_brief_log_says_so() {
    let root = indexed("brief-json-log-off");
    let decision = brief_json(&root, RENAME, &[("PIXEL_BRIEF_LOG", "0")]);
    assert_eq!(decision["gate"], "unjudged");
    assert!(decision["brief"].is_string());
    assert!(!root.join(".pixel/brief-decisions.jsonl").exists());
}

// A hook that may start a daemon: the three switches (brief, auto-start, an
// index) and the two moments (a session starting, a prompt).

fn session_start(root: &Path, configure: impl FnOnce(&mut Command)) -> Value {
    let payload = json!({
        "session_id": "brief-session",
        "cwd": root,
        "hook_event_name": "SessionStart",
        "source": "startup",
    });
    run_hook(root, "claude", "session-start", &payload, configure)
}

/// The environment of a hook allowed to start a daemon, in a shard cache of
/// its own so nothing is written under the developer's cache.
fn auto_start(command: &mut Command, cache: &Path) {
    command
        .env("PIXEL_DAEMON_AUTO_START", "1")
        .env_remove("PIXEL_BRIEF")
        .env("XDG_CACHE_HOME", cache);
}

fn daemon_running(root: &Path) -> bool {
    let output = pixel_command()
        .args(["daemon", "status"])
        .arg(root)
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).starts_with("daemon running")
}

fn wait_for_daemon(root: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if daemon_running(root) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Stop the daemon and wait for the start process that launched it to be
/// gone too, so the fixture can drop without a leak.
fn stop_daemon(root: &Path) {
    let _ = pixel_command()
        .args(["daemon", "stop"])
        .arg(root)
        .output()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline && !daemons_serving(root).is_empty() {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_session_start_should_start_the_daemon_of_an_indexed_repository() {
    let root = indexed("warm");
    let cache = Scratch::for_test("prompt-brief-cache", "warm");
    assert!(!daemon_running(&root), "no daemon before the session");
    session_start(&root, |command| auto_start(command, &cache));
    let up = wait_for_daemon(&root);
    // Stop before asserting: a failed assertion never leaves a daemon.
    stop_daemon(&root);
    assert!(up, "the session start started no daemon");
}

/// A session start with `configure` applied, which must start no daemon.
fn assert_session_start_starts_no_daemon(
    name: &str,
    root: &Path,
    configure: impl FnOnce(&mut Command),
) {
    session_start(root, configure);
    std::thread::sleep(Duration::from_millis(500));
    let started = daemon_running(root) || !daemons_serving(root).is_empty();
    if started {
        stop_daemon(root);
    }
    assert!(!started, "{name}: a daemon was started");
}

#[test]
fn a_session_start_should_start_no_daemon_when_any_switch_is_off_or_there_is_no_index() {
    let indexed_root = indexed("warm-off");
    let bare = fixture("warm-unindexed");
    let cache = Scratch::for_test("prompt-brief-cache", "warm-off");
    assert_session_start_starts_no_daemon(
        "auto-start off by the environment",
        &indexed_root,
        |command| {
            auto_start(command, &cache);
            command.env("PIXEL_DAEMON_AUTO_START", "0");
        },
    );
    assert_session_start_starts_no_daemon("brief off by the environment", &indexed_root, |c| {
        auto_start(c, &cache);
        c.env("PIXEL_BRIEF", "0");
    });
    assert_session_start_starts_no_daemon("no index", &bare, |c| auto_start(c, &cache));
    // Last: the setting stays in the repository.
    std::fs::write(
        indexed_root.join(".pixel/config.yaml"),
        "daemon_auto_start: false\n",
    )
    .unwrap();
    assert_session_start_starts_no_daemon(
        "auto-start off by the repository",
        &indexed_root,
        |command| {
            auto_start(command, &cache);
            command.env_remove("PIXEL_DAEMON_AUTO_START");
        },
    );
}

#[test]
fn a_prompt_should_brief_and_start_a_daemon_without_assuming_startup_order() {
    let root = indexed("prompt-start");
    let cache = Scratch::for_test("prompt-brief-cache", "prompt-start");
    let payload = |prompt: &str| {
        json!({
            "session_id": "brief-session",
            "prompt": prompt,
            "cwd": &*root,
            "hook_event_name": "UserPromptSubmit",
        })
    };
    let first = run_hook(
        &root,
        "claude",
        "prompt-submit",
        &payload(RENAME),
        |command| {
            auto_start(command, &cache);
        },
    );
    let up = wait_for_daemon(&root);
    let second = up.then(|| {
        run_hook(
            &root,
            "claude",
            "prompt-submit",
            &payload(RENAME),
            |command| {
                auto_start(command, &cache);
            },
        )
    });
    stop_daemon(&root);
    assert!(
        context(&first).starts_with("[PIXEL:BRIEF]"),
        "the first prompt is briefed while the daemon starts: {first}"
    );
    assert!(up, "the prompt started no daemon");
    assert!(
        context(&second.unwrap()).starts_with("[PIXEL:BRIEF]"),
        "the second prompt is briefed by the daemon"
    );
    let records = logged(&root);
    assert_eq!(records.len(), 2, "{records:?}");
    // Autostart and the evidence worker run concurrently. A fast daemon may
    // answer the first worker's probe; neither route may be assumed from the
    // launch outcome. The unit test with a blocked starter separately pins
    // the contract that starting a daemon cannot hold up the brief.
    assert_eq!(records[0]["daemon"], "launched", "{}", records[0]);
    assert!(
        matches!(records[0]["route"].as_str(), Some("local" | "daemon")),
        "{}",
        records[0]
    );
    assert_eq!(
        (records[1]["route"].as_str(), records[1]["daemon"].as_str()),
        (Some("daemon"), Some("running")),
        "{}",
        records[1]
    );
}

#[test]
fn a_prompt_should_start_no_daemon_when_auto_start_is_off() {
    let root = indexed("prompt-no-start");
    let output = hook(&root, "claude", RENAME, &[("PIXEL_DAEMON_AUTO_START", "0")]);
    assert!(context(&output).starts_with("[PIXEL:BRIEF]"), "{output}");
    std::thread::sleep(Duration::from_millis(500));
    let started = daemon_running(&root) || !daemons_serving(&root).is_empty();
    if started {
        stop_daemon(&root);
    }
    assert!(!started, "a daemon was started");
    let records = logged(&root);
    assert_eq!(records[0]["route"], "local");
    assert_eq!(records[0]["daemon"], "skipped: auto-start off");
}

// A host caps what one hook injects (10,000 characters for Claude Code, 2,500
// estimated tokens for Codex), so a larger brief is delivered by several hooks:
// `--part K/N`. `PIXEL_BRIEF_TEST_PAD_PARTS` (debug builds) forces the brief
// oversized, each part ending in a marker line.

#[cfg(debug_assertions)]
const PADDED: (&str, &str) = ("PIXEL_BRIEF_TEST_PAD_PARTS", "3");

fn part_payload(root: &Path) -> Value {
    json!({
        "session_id": "brief-session",
        "prompt": RENAME,
        "cwd": root,
        "hook_event_name": "UserPromptSubmit",
    })
}

/// Spawn `run-hook task-event --event prompt-submit --part <part>` and return
/// the handle of its output, started now.
fn spawn_part(
    root: &Path,
    provider: &str,
    part: &str,
    payload: &Value,
    env: &[(&str, &str)],
) -> std::thread::JoinHandle<std::process::Output> {
    let mut command = pixel_command();
    command
        .current_dir(root)
        .env("PIXEL_METRICS", "0")
        .env_remove("PIXEL_BRIEF")
        .args(["run-hook", "task-event", "--provider", provider])
        .args(["--event", "prompt-submit", "--part", part])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    std::thread::spawn(move || child.wait_with_output().unwrap())
}

fn printed(output: std::process::Output) -> Option<Value> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    (!text.trim().is_empty()).then(|| serde_json::from_str(&text).unwrap())
}

#[test]
#[cfg(debug_assertions)]
fn the_three_parts_of_an_oversized_brief_concatenate_to_the_whole_one() {
    // The packet, not the pack: the pack's size follows the part count, and
    // this test is about cutting one brief.
    const PADDED_PACKET: [(&str, &str); 2] = [PADDED, ("PIXEL_BRIEF_PACK", "0")];
    let root = indexed("parts");
    let payload = part_payload(&root);
    // The whole brief, from the hook with no `--part`: oversized.
    let whole = hook(&root, "claude", RENAME, &PADDED_PACKET);
    let whole = context(&whole).to_owned();
    assert!(whole.starts_with("[PIXEL:BRIEF]"), "{}", &whole[..200]);
    assert!(
        whole.chars().count() > 3 * 9_000,
        "{}",
        whole.chars().count()
    );

    // Parts 3 and 2 start first and wait for part 1.
    let _timed = timed();
    let three = spawn_part(&root, "claude", "3/3", &payload, &PADDED_PACKET);
    let two = spawn_part(&root, "claude", "2/3", &payload, &PADDED_PACKET);
    std::thread::sleep(Duration::from_millis(200));
    let one = spawn_part(&root, "claude", "1/3", &payload, &PADDED_PACKET);
    let parts: Vec<Value> = [one, two, three]
        .into_iter()
        .map(|handle| printed(handle.join().unwrap()).expect("every part prints"))
        .collect();

    let slices: Vec<&str> = parts.iter().map(context).collect();
    for (k, slice) in (1..=3).zip(&slices) {
        assert!(
            slice.chars().count() <= 9_800,
            "part {k}: {}",
            slice.chars().count()
        );
        assert!(
            slice.ends_with(&format!("PIXEL-PART-MARKER-{k}-OF-3\n")),
            "part {k} ends with its marker: {:?}",
            &slice[slice.len().saturating_sub(60)..]
        );
        assert_eq!(
            parts[usize::try_from(k - 1).unwrap()]["hookSpecificOutput"]["hookEventName"],
            "UserPromptSubmit"
        );
    }
    assert_eq!(slices.concat(), whole, "the parts together are the brief");
    assert!(
        slices[0].starts_with("[PIXEL:BRIEF]") && !slices[0].contains("--part"),
        "part 1 is today's brief and says nothing about parts"
    );
    assert!(!slices[1].contains("[PIXEL:BRIEF]") && !slices[2].contains("[PIXEL:BRIEF]"));

    // The stored brief: owner-only, under .pixel, and the whole brief; part 1
    // left its marker beside it for the others.
    let dir = root.join(".pixel/brief-parts");
    let mut stored: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
    stored.sort_by_key(std::fs::DirEntry::file_name);
    let names: Vec<String> = stored
        .iter()
        .map(|entry| {
            entry
                .path()
                .extension()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(names, vec!["done", "txt"], "{stored:?}");
    {
        use std::os::unix::fs::PermissionsExt;
        for entry in &stored {
            assert_eq!(
                entry.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    assert_eq!(std::fs::read_to_string(stored[1].path()).unwrap(), whole);
}

#[test]
#[cfg(debug_assertions)]
fn codex_gets_its_brief_in_parts_of_at_most_9800_bytes() {
    let root = indexed("parts-codex");
    let payload = part_payload(&root);
    let env = [PADDED];
    let _timed = timed();
    let handles: Vec<_> = ["3/3", "2/3", "1/3"]
        .into_iter()
        .map(|part| spawn_part(&root, "codex", part, &payload, &env))
        .collect();
    let mut slices: Vec<String> = handles
        .into_iter()
        .map(|handle| {
            let output = printed(handle.join().unwrap()).expect("every part prints");
            context(&output).to_owned()
        })
        .collect();
    slices.reverse();
    for (k, slice) in (1..=3).zip(&slices) {
        assert!(slice.len() <= 9_800, "part {k}: {} bytes", slice.len());
        assert!(slice.ends_with(&format!("PIXEL-PART-MARKER-{k}-OF-3\n")));
    }
    assert!(slices[0].starts_with("[PIXEL:BRIEF]"));
}

#[test]
fn a_part_that_never_gets_the_first_one_prints_nothing_and_exits_cleanly() {
    let root = indexed("parts-timeout");
    let _timed = timed();
    let started = Instant::now();
    let output = spawn_part(&root, "claude", "2/3", &part_payload(&root), &[])
        .join()
        .unwrap();
    let waited = started.elapsed();
    assert!(output.status.success());
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        waited >= Duration::from_millis(1_500),
        "it waited for part 1: {waited:?}"
    );
    // The later-part bound plus stdin wait stays below the host's 10s hook deadline.
    assert!(waited < Duration::from_secs(10), "and gave up: {waited:?}");
    // It ran no ledger and stored nothing.
    assert!(!root.join(".pixel/brief-parts").exists());
    assert!(!root.join(".pixel/tasks").exists());
}

#[test]
fn parts_of_a_prompt_with_no_brief_print_nothing_much_and_do_not_wait() {
    let root = indexed("parts-none");
    let payload = part_payload(&root);
    // PIXEL_BRIEF=0: part 1 has no brief; it prints `{}` and stores an empty
    // one, so part 2 answers at once instead of waiting out its bound.
    let off = [("PIXEL_BRIEF", "0")];
    let _timed = timed();
    let started = Instant::now();
    let one = spawn_part(&root, "claude", "1/3", &payload, &off)
        .join()
        .unwrap();
    let one = printed(one).expect("part 1 prints the ledger's answer");
    assert_eq!(one, json!({}));
    let two = spawn_part(&root, "claude", "2/3", &payload, &off)
        .join()
        .unwrap();
    assert_eq!(printed(two), Some(json!({})));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

#[test]
#[cfg(debug_assertions)]
fn only_the_first_part_runs_the_task_ledger() {
    let root = indexed("parts-ledger");
    let payload = part_payload(&root);
    let env = [PADDED];
    let timed_parts = timed();
    let handles: Vec<_> = ["2/3", "3/3", "1/3"]
        .into_iter()
        .map(|part| spawn_part(&root, "claude", part, &payload, &env))
        .collect();
    for handle in handles {
        assert!(handle.join().unwrap().status.success());
    }
    drop(timed_parts);
    // The ledger saw one prompt: the whole-brief hook on the same payload
    // leaves exactly as many task events behind as one part-1 run did.
    let after_parts = task_event_files(&root);
    assert!(after_parts > 0, "the first part reached the ledger");
    let other = indexed("parts-ledger-whole");
    let _ = hook(&other, "claude", RENAME, &[PADDED]);
    assert_eq!(
        after_parts,
        task_event_files(&other),
        "one prompt, one ledger entry"
    );
}

/// How many files the task ledger keeps under `.pixel/tasks`, by relative
/// shape: a prompt that reaches the ledger twice leaves more.
fn task_event_files(root: &Path) -> usize {
    fn count(dir: &Path) -> usize {
        std::fs::read_dir(dir).map_or(0, |entries| {
            entries
                .flatten()
                .map(|entry| {
                    let path = entry.path();
                    if path.is_dir() { count(&path) } else { 1 }
                })
                .sum()
        })
    }
    count(&root.join(".pixel/tasks"))
}

#[test]
fn a_hook_with_arguments_it_cannot_parse_says_so_and_exits_zero() {
    // Claude Code blocks the prompt when a UserPromptSubmit hook exits 2, the
    // code clap exits with: a hook fails open whatever it was given.
    let root = fixture("parts-bad");
    for bad in ["0/3", "4/3", "1/9", "2", "x/y"] {
        let output = spawn_part(&root, "claude", bad, &part_payload(&root), &[])
            .join()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{bad}");
        assert!(output.stdout.is_empty(), "{bad}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("K/N"),
            "{bad}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    for args in [
        &[
            "run-hook",
            "task-event",
            "--provider",
            "claude",
            "--event",
            "prompt-submit",
            "--future-flag",
        ][..],
        &[
            "run-hook",
            "task-event",
            "--provider",
            "claude",
            "--event",
            "prompt-submit",
            "--part",
        ][..],
        &[
            "run-hook",
            "task-event",
            "--provider",
            "nobody",
            "--event",
            "prompt-submit",
        ][..],
        &["run-hook", "task-event"][..],
    ] {
        let output = pixel_command()
            .current_dir(&*root)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            !output.stderr.is_empty(),
            "{args:?}: the reason goes to stderr"
        );
    }
    // Only hooks fail open: another command still exits with clap's code.
    let output = pixel_command()
        .args(["status", "--no-such-flag"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    // And asking a hook for help is not an error.
    let help = pixel_command()
        .args(["run-hook", "--help"])
        .output()
        .unwrap();
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("task-event"));
}

#[test]
fn a_part_on_another_event_is_ignored() {
    let root = indexed("parts-other-event");
    let payload = json!({"session_id": "brief-session", "cwd": &*root, "hook_event_name": "Stop"});
    let plain = run_hook(&root, "claude", "stop", &payload, |_| {});
    let with_part = run_hook(&root, "claude", "stop", &payload, |command| {
        command.args(["--part", "2/3"]);
    });
    assert_eq!(plain, with_part);
}

// ---- the brief and the opt-in classifier -----------------------------------

/// A prompt in plain words that the fixture's code answers.
const WEAK: &str = "how does the page report an error to the user";

/// The labels `pixel classify` is asked for: the seven task intents and `none`.
const LABELS: [&str; 8] = [
    "bugfix",
    "feature",
    "refactor",
    "investigate",
    "question",
    "review",
    "ops",
    "none",
];

/// A stand-in for the local Ollaya engine on loopback: it answers every
/// decision with `label` at 0.93 and counts the requests it drained. The
/// accept loop is nonblocking with a deadline, so a mutant that never
/// connects fails an assertion instead of hanging the test.
fn engine_saying(label: &'static str, asked: Arc<AtomicUsize>) -> String {
    let rest = 0.07 / 7.0;
    let probabilities: serde_json::Map<String, Value> = LABELS
        .iter()
        .map(|name| {
            let share = if *name == label { 0.93 } else { rest };
            ((*name).to_string(), json!(share))
        })
        .collect();
    let body = json!({"answers": {"q1": {
        "type": "choice", "choice": label, "probabilities": probabilities, "confidence": 0.93
    }}})
    .to_string();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            // macOS hands out the accepted socket as nonblocking too.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            if !drained(&mut stream) {
                continue; // the reachability probe connects, then closes
            }
            asked.fetch_add(1, Ordering::SeqCst);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    base
}

/// Read one HTTP request to its last body byte; `false` when the peer sent
/// nothing (a reachability probe).
fn drained(stream: &mut std::net::TcpStream) -> bool {
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk).unwrap_or(0);
        if read == 0 {
            return !request.is_empty();
        }
        request.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&request);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let wanted = head
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|n| n.trim().parse::<usize>().unwrap_or(0))
            })
            .unwrap_or(0);
        // A request without a body (a GET liveness probe) is not a classification ask.
        if body.len() >= wanted && wanted > 0 {
            return true;
        }
    }
}

/// A port nothing listens on: bound, then released.
fn closed_engine() -> String {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://127.0.0.1:{}", probe.local_addr().unwrap().port())
}

/// The prompt-submit hook on [`WEAK`] under a home whose classify setting is
/// `enabled` and whose local engine listens at `base`: whether a brief came
/// back, and the decision the brief logged.
fn classified(root: &Path, tag: &str, enabled: bool, base: &str) -> (bool, Value) {
    let home = Scratch::for_test("prompt-brief-cli-home", tag);
    std::fs::create_dir_all(home.join(".pixel")).unwrap();
    std::fs::write(
        home.join(".pixel/config.yaml"),
        format!(
            "classify: {{enabled: {enabled}, engine: local, ollaya: {{base: \"{base}\", argv: [\"/usr/bin/false\"]}}}}\n"
        ),
    )
    .unwrap();
    let home_path = home.to_str().unwrap();
    // The probes race a wall-clock window; under CPU load the default three
    // seconds can run out first, the signal turns weak and the classifier is
    // skipped. This test is about the classifier, so it gives the probes room.
    let output = hook(
        root,
        "claude",
        WEAK,
        &[("HOME", home_path), ("PIXEL_BRIEF_WINDOW_MS", "30000")],
    );
    let delivered = output["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .is_some_and(|text| text.starts_with("[PIXEL:BRIEF]"));
    let decision = logged(root).pop().expect("the brief logged its decision");
    (delivered, decision)
}

#[test]
fn a_switched_on_classifier_should_decline_a_prompt_it_calls_none_and_only_then() {
    let root = indexed("classifier");
    let asked = Arc::new(AtomicUsize::new(0));
    let none = engine_saying("none", Arc::clone(&asked));
    let task = engine_saying("investigate", Arc::clone(&asked));

    // Off by default: the engine is never asked and the brief is made.
    let (delivered, decision) = classified(&root, "off", false, &none);
    assert!(delivered, "{decision}");
    assert_eq!(decision["signal"], "weak", "{decision}");
    assert_eq!(decision["judge"], Value::Null, "{decision}");
    assert_eq!(
        asked.load(Ordering::SeqCst),
        0,
        "a switched-off classifier is never asked"
    );

    // On, and sure the prompt is not a coding task: no brief.
    let (delivered, decision) = classified(&root, "none", true, &none);
    assert!(!delivered, "{decision}");
    assert_eq!(decision["gate"], "denied", "{decision}");
    assert_eq!(decision["judge"]["label"], "none", "{decision}");
    assert!(asked.load(Ordering::SeqCst) >= 1);

    // On, and a task label: the brief is made, and the label is logged.
    let (delivered, decision) = classified(&root, "task", true, &task);
    assert!(delivered, "{decision}");
    assert_ne!(decision["gate"], "denied", "{decision}");
    assert_eq!(decision["judge"]["label"], "investigate", "{decision}");

    // On, and the engine cannot be reached: the brief is made.
    let (delivered, decision) = classified(&root, "down", true, &closed_engine());
    assert!(delivered, "{decision}");
    assert_eq!(decision["judge"], Value::Null, "{decision}");
}

/// Load the daemon's graph with one lookup, as a session's earlier calls
/// would: the hook's 800 ms window is for a warm daemon, not its first load.
fn prime_graph(root: &Path) {
    let lookup = pixel_command()
        .current_dir(root)
        .args(["find-symbol", "handleError", "--metrics", "off"])
        .output()
        .unwrap();
    assert!(lookup.status.success(), "{lookup:?}");
}

/// Run `pixel daemon <verb>` for the fixture.
fn daemon(root: &Path, verb: &str) -> std::process::Output {
    pixel_command()
        .current_dir(root)
        .args(["daemon", verb, "--metrics", "off"])
        .output()
        .unwrap()
}

fn post_search(root: &Path, command: &str, env: &[(&str, &str)]) -> Value {
    let payload = json!({
        "session_id": "hint-session",
        "cwd": root,
        "hook_event_name": "PostToolUse",
        "tool_name": "Bash",
        "tool_input": { "command": command },
        "tool_response": { "stdout": "", "stderr": "" },
    });
    run_hook(root, "claude", "post-tool-use", &payload, |command| {
        command.env_remove("PIXEL_BRIEF");
        for (key, value) in env {
            command.env(key, value);
        }
    })
}

#[test]
fn a_search_naming_a_symbol_should_get_its_definition_and_callers_after_the_call() {
    let root = indexed("graph-hint");
    let started = daemon(&root, "start");
    let up = wait_for_daemon(&root);
    prime_graph(&root);
    let hinted = post_search(
        &root,
        r#"cd apps && rtk grep -rn "handleError(\|Nope(" . | head"#,
        &[],
    );
    let switched_off = post_search(&root, "rg -n handleError", &[("PIXEL_BRIEF", "0")]);
    let filter = post_search(&root, "git log --oneline | grep handleError", &[]);
    // Stop before any assertion so a red test never leaves a daemon behind.
    // `daemon stop` returns once the daemon was asked to exit, not once it
    // has: wait for the process, as `stop_daemon` does, before the scan below.
    let stopped = daemon(&root, "stop");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !daemons_serving(&root).is_empty() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(started.status.success(), "{started:?}");
    assert!(up, "the daemon never answered");
    assert!(stopped.status.success(), "{stopped:?}");
    assert_eq!(hinted["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    assert_eq!(
        context(&hinted),
        [
            "[PIXEL:GRAPH] Pixel's code graph already resolved the symbol(s) this search names. Use these definitions and call sites instead of searching for them again; read only the lines you need:",
            "`handleError` defined: packages/ui/handleError.ts:1-3",
            "  callers (2):",
            "  Page apps/web/page.tsx:2-4 (call at line 3)",
            "  Other apps/web/page.tsx:5-5 (call at line 5)",
        ]
        .join("\n")
    );
    for (case, output) in [("PIXEL_BRIEF=0", &switched_off), ("a filter grep", &filter)] {
        assert!(
            output
                .pointer("/hookSpecificOutput/additionalContext")
                .is_none(),
            "{case}: {output}"
        );
    }
    assert!(daemons_serving(&root).is_empty());
}

#[test]
fn a_symbol_search_without_a_daemon_should_start_one_for_the_next_search() {
    let root = indexed("graph-hint-warm");
    let cache = Scratch::for_test("prompt-brief-cache", "graph-hint-warm");
    let env = [
        ("PIXEL_DAEMON_AUTO_START", "1"),
        ("XDG_CACHE_HOME", cache.to_str().unwrap()),
    ];
    assert!(!daemon_running(&root), "no daemon before the search");
    let first = post_search(&root, "rg -n handleError .", &env);
    let up = wait_for_daemon(&root);
    let second = up.then(|| {
        prime_graph(&root);
        post_search(&root, "rg -n handleError .", &env)
    });
    // Stop before asserting: a failed assertion never leaves a daemon.
    stop_daemon(&root);
    assert!(
        first
            .pointer("/hookSpecificOutput/additionalContext")
            .is_none(),
        "no daemon answered the first search: {first}"
    );
    assert!(up, "the search started no daemon");
    let second = second.unwrap();
    assert!(
        context(&second).starts_with("[PIXEL:GRAPH] Pixel's code graph already resolved"),
        "{second}"
    );
    assert!(context(&second).contains("`handleError` defined: packages/ui/handleError.ts:1-3"));
}
