// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Real CLI metrics boundaries: invocation-local accounting, never stream decoration.
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

const PIXEL: &str = env!("CARGO_BIN_EXE_pixel");

// Closing the reader before spawn avoids a race with a consumer such as head.
fn closed_pipe() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    writer.into()
}

#[test]
fn a_closed_stdout_should_not_turn_success_into_a_panic() {
    let fixture = Fixture::new();
    let args = ["scope-task", "--clear", "."];
    let control = fixture.run(&args);
    assert_success(&control);
    assert!(!control.stdout.is_empty());
    let out = fixture
        .command()
        .args(args)
        .stdout(closed_pipe())
        .output()
        .unwrap();
    assert_success(&out);
}

#[test]
fn a_closed_stderr_should_not_make_a_hook_block_the_prompt() {
    let fixture = Fixture::new();
    let args = [
        "run-hook",
        "task-event",
        "--provider",
        "claude",
        "--event",
        "prompt-submit",
        "--future-flag",
    ];
    let control = fixture.run(&args);
    assert_success(&control);
    assert!(String::from_utf8_lossy(&control.stderr).contains("--future-flag"));
    let out = fixture
        .command()
        .args(args)
        .stderr(closed_pipe())
        .output()
        .unwrap();
    assert_success(&out);
}

#[test]
fn execution_brief_is_visible_in_cli_help() {
    let fixture = Fixture::new();
    let help = fixture.run(&["--help"]);
    assert!(help.status.success(), "{help:?}");
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("execution-brief"), "{stdout}");
}

struct Fixture(PathBuf, #[allow(dead_code)] tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let _root_tmp = tempfile::Builder::new()
            .prefix("pixel-metrics-cli-")
            .tempdir()
            .unwrap();
        let root = _root_tmp.path().to_path_buf();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/login.rs"),
            "pub fn login_user(name: &str) -> bool {\n    !name.is_empty()\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/caller.rs"),
            "use crate::login::login_user;\npub fn go() { login_user(\"someone\"); }\n",
        )
        .unwrap();
        fs::write(root.join(".gitignore"), ".pixel/\n").unwrap();
        // Native Git only prepares the isolated test repository; Pixel has no init operation.
        for args in [
            vec!["init", "-q"],
            vec!["add", "."],
            vec!["commit", "-qm", "fixture"],
        ] {
            let result = Command::new("git")
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        }
        Self(root.canonicalize().unwrap(), _root_tmp)
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(PIXEL);
        cmd.current_dir(&self.0)
            .env("HOME", crate::support::neutral_home())
            .env("PIXEL_DAEMON_AUTO_START", "0")
            // Tests capture stderr, which is not a terminal: `full` keeps the
            // estimate rows these contracts read.
            .env("PIXEL_METRICS", "full")
            .env_remove("PIXEL_METRICS_ROUND_TRIP_MS")
            .env_remove("PIXEL_TARGETS_MANIFEST");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    /// Stop the daemon and wait for its process to exit, so the leak scan on
    /// drop cannot see one that is still shutting down (#1710).
    fn stop_daemon(&self) {
        assert_success(&self.run(&["daemon", "stop"]));
        crate::support::wait_for_daemon_exit(&self.0);
    }

    /// The record of the invocation whose metrics block is `block`, found
    /// by the invocation id its header ends with. The last record of a
    /// command is not enough: a record the writer did not flush in time
    /// left the previous call's at the end of the log (#1674).
    fn event_of(&self, block: &str) -> Value {
        let header = block.lines().next().unwrap();
        let (_, id) = header
            .rsplit_once(" ❀ #")
            .unwrap_or_else(|| panic!("no invocation id in {header}"));
        fs::read_to_string(self.0.join(".pixel/actions.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("complete JSONL record"))
            .find(|event| event["invocation_id"] == id)
            .unwrap_or_else(|| panic!("the action log has no record of invocation {id}"))
    }

    fn events(&self, command: &str) -> Vec<Value> {
        fs::read_to_string(self.0.join(".pixel/actions.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("complete JSONL record"))
            .filter(|event| event["command"] == command)
            .collect()
    }
}

/// The versioned workflow summary of the fixture's action log, the one the
/// `token-savings` plugin prints under `workflow_metrics`.
fn workflow_metrics(fixture: &Fixture) -> Value {
    let log = pixel_actionlog::ActionLog::path_for_root(&fixture.0);
    let events = pixel_actionlog::tail(&log, 1_000_000).unwrap();
    serde_json::to_value(pixel_actionlog::summarize_metrics(&events)).unwrap()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            crate::support::assert_no_daemon(&self.0);
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn metric_lines(output: &Output) -> Vec<String> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<_> = stderr.lines().collect();
    let mut blocks = Vec::new();
    let mut index = 0;

    while index < lines.len() {
        if !lines[index].starts_with("🟩 pixel ") {
            index += 1;
            continue;
        }

        let start = index;
        index += 1;
        if lines.get(index) == Some(&"  │") {
            while index < lines.len() {
                let is_separator = lines[index].starts_with("  └");
                index += 1;
                if is_separator {
                    break;
                }
            }
        }
        blocks.push(lines[start..index].join("\n"));
    }

    blocks
}

fn assert_metric_identity(block: &str, event: &Value) {
    let header = block.lines().next().unwrap();
    assert!(
        header.starts_with(&format!(
            "🟩 pixel {} ❀ ",
            event["command"].as_str().unwrap()
        )),
        "unexpected metric header: {header}"
    );
    assert!(
        header.ends_with(&format!(" ❀ #{}", event["invocation_id"].as_str().unwrap())),
        "unexpected metric header: {header}"
    );
}

fn assert_success(output: &Output) {
    assert!(output.status.success(), "{output:?}");
}

/// An agent's shell tool hands stderr to the model. Without a terminal the
/// live block is the identity header alone, the record counts those bytes
/// and nothing else, and stdout is what the full block's run printed.
#[test]
fn a_stderr_that_is_not_a_terminal_gets_the_identity_header_alone() {
    let fixture = Fixture::new();
    let args = ["search-content", "login_user", ".", "--no-daemon"];
    let full = fixture.run(&args);
    assert_success(&full);
    let full_event = fixture.events("search-content").pop().unwrap();
    let full_block = metric_lines(&full).pop().unwrap();
    // Since #1416 a search is measured against its own answer: the full
    // block carries that row, which the header-alone runs below must drop.
    assert!(
        full_block.contains("§ a native search returns the same output"),
        "{full_block}"
    );

    // A third identical call would add the repeat-call note to stderr, so
    // the run without the variable searches for another word.
    for (setting, pattern) in [(Some("1"), "login_user"), (None, "is_empty")] {
        let mut command = fixture.command();
        match setting {
            Some(value) => command.env("PIXEL_METRICS", value),
            None => command.env_remove("PIXEL_METRICS"),
        };
        let output = command
            .args(["search-content", pattern, ".", "--no-daemon"])
            .output()
            .unwrap();
        assert_success(&output);
        if pattern == "login_user" {
            assert_eq!(output.stdout, full.stdout);
        }
        let event = fixture.event_of(&metric_lines(&output).pop().unwrap());
        let header = format!(
            "🟩 pixel search-content ❀ {:.1}ms ❀ #{}",
            event["metrics"]["duration_us"].as_f64().unwrap() / 1000.0,
            event["invocation_id"].as_str().unwrap()
        );
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!("\n{header}\n"),
            "PIXEL_METRICS={setting:?}"
        );
        assert_eq!(
            event["metrics"]["reporting_bytes"],
            header.len() as u64 + 2,
            "the record counts what was printed"
        );
        assert!(
            event["metrics"]["reporting_bytes"].as_u64()
                < full_event["metrics"]["reporting_bytes"].as_u64(),
            "{event} against {full_event}"
        );
    }
}

#[test]
fn dual_savings_use_recorded_round_trip_policy_without_changing_search_output() {
    let fixture = Fixture::new();
    let args = ["search-content", "login_user", ".", "--no-daemon"];
    let baseline = fixture.run(&args);
    assert_success(&baseline);
    let default_event = fixture.events("search-content").pop().unwrap();
    assert_eq!(
        default_event["metrics"]["time_estimate"]["round_trip_ms"],
        2000
    );

    for (input, expected_ms) in [
        ("3500", 3500),
        ("0", 0),
        ("-1", 2000),
        ("NaN", 2000),
        ("1.5", 2000),
        ("18446744073709551616", 2000),
    ] {
        let output = fixture
            .command()
            .args(args)
            .env("PIXEL_METRICS_ROUND_TRIP_MS", input)
            .output()
            .unwrap();
        assert_success(&output);
        assert_eq!(output.stdout, baseline.stdout);
        let lines = metric_lines(&output);
        assert_eq!(lines.len(), 1);
        // A search has one native step whatever the policy: the rows claim
        // neither a saved round trip nor saved context.
        assert!(
            lines[0].contains("├─ ⏱ no estimated time saving (baseline has no saved round trip)"),
            "{}",
            lines[0]
        );
        assert!(
            lines[0].contains("├─ § a native search returns the same output,"),
            "{}",
            lines[0]
        );
        let event = fixture.event_of(&lines[0]);
        let metrics = &event["metrics"];
        let time = &metrics["time_estimate"];
        assert_eq!(time["estimator_version"], "sequential-v1");
        assert_eq!(time["round_trip_ms"], expected_ms);
        assert_eq!(time["native_command_ms"], 0);
        let steps = metrics["evidence"]["native_commands"].as_u64().unwrap()
            + metrics["evidence"]["distinct_files"].as_u64().unwrap();
        assert_eq!(time["sequential_steps"], steps);
        let expected_saved_ms = steps.saturating_sub(1) as f64 * expected_ms as f64
            - metrics["duration_us"].as_u64().unwrap() as f64 / 1000.0;
        assert!((time["saved_ms"].as_f64().unwrap() - expected_saved_ms).abs() < 0.000_001);
        if expected_ms == 0 {
            assert!(time["saved_ms"].as_f64().unwrap() < 0.0);
        }
        assert_eq!(metrics["reporting_bytes"], lines[0].len() + 2);
        assert_metric_identity(&lines[0], &event);
    }
    let disabled = fixture
        .command()
        .args(args)
        .arg("--metrics=off")
        .env("PIXEL_METRICS_ROUND_TRIP_MS", "7000")
        .output()
        .unwrap();
    assert_success(&disabled);
    assert_eq!(disabled.stdout, baseline.stdout);
    assert!(metric_lines(&disabled).is_empty());
    let event = fixture.events("search-content").pop().unwrap();
    assert_eq!(event["metrics"]["time_estimate"]["round_trip_ms"], 7000);
    assert_eq!(event["metrics"]["reporting_bytes"], 0);
}

#[test]
fn concurrent_time_policies_stay_with_their_own_invocations() {
    let fixture = Fixture::new();
    let children: Vec<_> = [0_u64, 1000, 3500, 9000]
        .into_iter()
        .map(|policy| {
            let child = fixture
                .command()
                .args(["search-content", "login_user", ".", "--no-daemon"])
                .env("PIXEL_METRICS_ROUND_TRIP_MS", policy.to_string())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            (policy, child)
        })
        .collect();
    let outputs: Vec<_> = children
        .into_iter()
        .map(|(policy, child)| (policy, child.wait_with_output().unwrap()))
        .collect();
    let events = fixture.events("search-content");
    assert_eq!(events.len(), 4);
    let mut ids = HashSet::new();
    for (policy, output) in outputs {
        assert_success(&output);
        assert!(String::from_utf8_lossy(&output.stdout).contains("login_user"));
        let lines = metric_lines(&output);
        assert_eq!(lines.len(), 1);
        let header = lines[0].lines().next().unwrap();
        assert!(events.iter().any(|event| {
            header.ends_with(&format!("#{}", event["invocation_id"].as_str().unwrap()))
        }));
        let event = events
            .iter()
            .find(|event| event["metrics"]["time_estimate"]["round_trip_ms"] == policy)
            .unwrap();
        assert!(ids.insert(event["invocation_id"].as_str().unwrap()));
        assert_eq!(event["metrics"]["time_estimate"]["sequential_steps"], 1);
        assert!(
            events
                .iter()
                .any(|event| event["metrics"]["reporting_bytes"] == lines[0].len() + 2),
            "each complete emitted block must be fully accounted for"
        );
    }
}

#[test]
fn time_history_preserves_assumptions_legacy_unavailability_and_exact_lines() {
    use std::io::Write;
    let fixture = Fixture::new();
    for ms in [1000, 3500] {
        let output = fixture
            .command()
            .args(["search-content", "login_user", ".", "--no-daemon"])
            .env("PIXEL_METRICS_ROUND_TRIP_MS", ms.to_string())
            .output()
            .unwrap();
        assert_success(&output);
    }
    let originals = fixture.events("search-content");
    assert_eq!(originals.len(), 2);
    let mut old_metrics = originals[0].clone();
    old_metrics["invocation_id"] = json!("old-token-only-record");
    old_metrics["metrics"]
        .as_object_mut()
        .unwrap()
        .remove("time_estimate");
    let legacy = json!({"ts_ms":1,"pid":1,"command":"legacy","args":"fixture",
        "cwd":fixture.0,"outcome":"ok","duration_ms":3});
    let mut log = fs::OpenOptions::new()
        .append(true)
        .open(fixture.0.join(".pixel/actions.jsonl"))
        .unwrap();
    for event in [&originals[0], &old_metrics, &legacy] {
        writeln!(log, "{event}").unwrap();
    }
    drop(log);
    let summary = &workflow_metrics(&fixture);
    assert_eq!(summary["duplicate_records"], 1);
    assert_eq!(summary["legacy_records"], 1);
    assert_eq!(summary["time_unavailable_records"], 1);
    let groups = summary["time_estimates"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    for event in &originals {
        let time = &event["metrics"]["time_estimate"];
        let group = groups
            .iter()
            .find(|g| g["round_trip_ms"] == time["round_trip_ms"])
            .unwrap();
        assert_eq!(group["operations"], 1);
        assert_eq!(group["estimated"]["saved_ms"], time["saved_ms"]);
        assert_eq!(
            group["measured"]["duration_us"],
            event["metrics"]["duration_us"]
        );
    }
}

#[test]
fn search_json_is_identical_with_reporting_on_off_and_env_off() {
    let fixture = Fixture::new();
    let args = ["search-content", "login_user", ".", "--json", "--no-daemon"];
    let on = fixture.run(&args);
    assert_success(&on);
    assert!(on.stderr.is_empty(), "{on:?}");
    assert!(String::from_utf8_lossy(&on.stdout).contains("login_user"));
    for line in String::from_utf8_lossy(&on.stdout).lines() {
        serde_json::from_str::<Value>(line).unwrap();
    }
    let events = fixture.events("search-content");
    assert_eq!(events.len(), 1, "search must finalize only one record");
    let event = &events[0];
    assert_eq!(event["outcome"], "ok");
    assert_eq!(event["metrics"]["output_bytes"], on.stdout.len());
    assert_eq!(event["metrics"]["reporting_bytes"], 0);
    // The matches are the answer: no matched file counts as a read saved.
    assert_eq!(event["metrics"]["evidence"]["distinct_files"], 0);
    let json_baseline = event["metrics"]["evidence"]["native_output_bytes"].clone();

    let mut disabled_bytes = Vec::new();
    for before in [true, false] {
        let mut cmd = fixture.command();
        if before {
            cmd.arg("--metrics=off");
        }
        cmd.args(args);
        if !before {
            cmd.arg("--metrics=off");
        }
        let off = cmd.output().unwrap();
        assert_success(&off);
        assert_eq!(off.stdout, on.stdout);
        assert!(metric_lines(&off).is_empty());
        disabled_bytes.push(off.stdout.len() + off.stderr.len());
    }
    let env_off = fixture
        .command()
        .args(args)
        .env("PIXEL_METRICS", "0")
        .output()
        .unwrap();
    assert_success(&env_off);
    assert_eq!(env_off.stdout, on.stdout);
    assert!(metric_lines(&env_off).is_empty());
    disabled_bytes.push(env_off.stdout.len() + env_off.stderr.len());
    let events = fixture.events("search-content");
    assert_eq!(events.len(), 4, "disabled reporting retains accounting");
    for (event, bytes) in events[1..].iter().zip(disabled_bytes) {
        assert_eq!(event["metrics"]["reporting_bytes"], 0);
        assert_eq!(event["metrics"]["output_bytes"], bytes);
    }

    // A native search prints the plain lines, not this NDJSON: the JSON
    // record's baseline is the plain answer's size, smaller than its stdout.
    let plain = fixture.run(&["search-content", "login_user", ".", "--no-daemon"]);
    assert_success(&plain);
    assert!(plain.stdout.len() < on.stdout.len(), "{plain:?} {on:?}");
    assert_eq!(json_baseline, plain.stdout.len());
}

/// A search from a subdirectory that finds nothing prints nothing on stdout;
/// stderr says where it ran and where the repo starts, and the box no longer
/// claims a context saving for an empty answer.
#[test]
fn an_empty_search_from_a_subdirectory_names_the_root_and_claims_no_saving() {
    let fixture = Fixture::new();
    let sub = fixture.0.join("src");
    let output = fixture
        .command()
        .current_dir(&sub)
        .args(["search-content", "-F", "login_user", "--no-daemon"])
        .output()
        .unwrap();
    // `src/` holds the match, so search a name that is only in the root.
    assert!(
        !output.stdout.is_empty(),
        "control: the match exists in src"
    );
    let control_stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !control_stderr.contains("matches under"),
        "a search that matched prints no empty-answer note: {control_stderr}"
    );
    let output = fixture
        .command()
        .current_dir(&sub)
        .args([
            "search-content",
            "-F",
            "no_such_name_anywhere",
            "--no-daemon",
        ])
        .output()
        .unwrap();
    assert_success(&output);
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let sub = sub.canonicalize().unwrap();
    assert!(
        stderr.contains(&format!(
            "0 matches under {}; repo root {}",
            sub.display(),
            fixture.0.display()
        )),
        "{stderr}"
    );
    let block = &metric_lines(&output)[0];
    assert!(
        block.contains("no estimated context saving (empty output)"),
        "{block}"
    );
    assert!(!block.contains("estimated LLM context saved"), "{block}");
    // `--json` keeps its envelope on stdout and adds no note; a page past the
    // first (`--offset 1`) is not "nothing found" and adds none either.
    for extra in [&["--json"][..], &["--offset", "1"][..]] {
        let mut args = vec![
            "search-content",
            "-F",
            "no_such_name_anywhere",
            "--no-daemon",
        ];
        args.extend_from_slice(extra);
        let output = fixture
            .command()
            .current_dir(&sub)
            .args(&args)
            .output()
            .unwrap();
        assert_success(&output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("matches under"), "{extra:?}: {stderr}");
    }
}

#[test]
fn an_empty_exact_search_should_run_one_task_aware_find_code_fallback() {
    let fixture = Fixture::new();
    assert_success(&fixture.run(&["build-index"]));

    let output = fixture
        .command()
        .args([
            "search-content",
            "-F",
            "missing_exact_pixel_literal",
            "--fallback-query",
            "Trace callers of login_user",
            "--no-daemon",
        ])
        .output()
        .unwrap();
    assert_success(&output);

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("login_user"), "{stdout}");
    assert!(stdout.contains("Confidence:"), "{stdout}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr
            .matches("ran one task-aware find-code fallback")
            .count(),
        1,
        "{stderr}"
    );
    assert!(!stderr.contains("0 matches under"), "{stderr}");
    assert_eq!(metric_lines(&output).len(), 1, "{stderr}");
    let events = fixture.events("search-content");
    assert_eq!(events.len(), 1);
    // The resolver's answer is not what a grep prints: the record keeps the
    // policy estimate and measures no native output.
    assert!(events[0]["metrics"]["evidence"]["native_output_bytes"].is_null());
    assert!(
        !stderr.contains("a native search returns the same output"),
        "{stderr}"
    );
}

/// When the task-aware fallback also finds nothing, the empty-answer note
/// still lands on stderr — replacing the exact search with one fallback
/// query must not silence the report that no match was found.
#[test]
fn an_exhausted_fallback_still_reports_the_empty_answer_note() {
    let fixture = Fixture::new();
    assert_success(&fixture.run(&["build-index"]));

    let output = fixture
        .command()
        .args([
            "search-content",
            "-F",
            "missing_exact_pixel_literal",
            "--fallback-query",
            "mzzqxwv xorffle gazonk 4f9",
            "--no-daemon",
        ])
        .output()
        .unwrap();
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "No matches found.", "{stdout}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("ran one task-aware find-code fallback"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "0 matches under {}; repo root {}",
            fixture.0.display(),
            fixture.0.display()
        )),
        "{stderr}"
    );
}

#[test]
fn an_exact_hit_should_not_run_fallback_when_call_count_warning_is_present() {
    let fixture = Fixture::new();
    assert_success(&fixture.run(&["build-index"]));
    let session = format!("metrics-cli-fallback-{}", std::process::id());

    let mut final_output = None;
    for pattern in ["l", "lo", "log", "login", "login_", "login_user"] {
        let output = fixture
            .command()
            .env("PIXEL_SESSION_ID", &session)
            .args([
                "search-content",
                "-F",
                pattern,
                "--fallback-query",
                "Trace callers of login_user",
                "--no-daemon",
            ])
            .output()
            .unwrap();
        assert_success(&output);
        final_output = Some(output);
    }

    let output = final_output.unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("login_user"), "{stdout}");
    assert!(!stdout.contains("Confidence:"), "{stdout}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("prior calls in 10 minutes"), "{stderr}");
    assert!(
        !stderr.contains("ran one task-aware find-code fallback"),
        "{stderr}"
    );
}

/// The task-aware fallback is a first-page recovery: on a later page
/// (`--offset > 0`) the skip guard must hold even when that page holds zero
/// matches, so paging an empty exact search cannot silently re-run the
/// fallback query.
#[test]
fn the_task_aware_fallback_skips_nonzero_pages() {
    let fixture = Fixture::new();
    assert_success(&fixture.run(&["build-index"]));

    let output = fixture
        .command()
        .args([
            "search-content",
            "-F",
            "missing_exact_pixel_literal",
            "--offset",
            "1",
            "--fallback-query",
            "mzzqxwv xorffle gazonk 4f9",
            "--no-daemon",
        ])
        .output()
        .unwrap();
    assert_success(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("ran one task-aware find-code fallback"),
        "paging an empty exact search must not run the task-aware fallback: {stderr}"
    );
}

/// `find-code --json` on an overview prompt answers with an empty match list
/// and the README pointer as the note.
#[test]
fn overview_find_code_json_carries_an_empty_match_list_and_the_readme_note() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("README.md"), "# demo\n").unwrap();
    let output = fixture.run(&["find-code", "what does this repo do", "--json"]);
    assert_success(&output);
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"matches": [], "note": "no concept match; read README.md"}),
        "{output:?}"
    );
}

/// "What does this repo do" names no code: `find-code` and `scope-task` point
/// at the project description instead of matching the word "repo", and
/// `scope-task` writes no manifest that would scope later edits to noise.
#[test]
fn overview_queries_point_at_the_readme_instead_of_matching_the_word_repo() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("README.md"), "# demo\n").unwrap();
    for args in [
        ["find-code", "what does this repo do"],
        ["scope-task", "tell me what this repo does"],
    ] {
        let output = fixture.run(&args);
        assert_success(&output);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            stdout.trim_end(),
            "no concept match; read README.md",
            "{args:?}"
        );
    }
    assert!(!fixture.0.join(".pixel/targets.json").exists());
}

#[test]
fn capped_search_marks_only_returned_evidence_partial() {
    let fixture = Fixture::new();
    let output = fixture.run(&[
        "search-content",
        "login_user",
        ".",
        "--limit",
        "1",
        "--no-daemon",
    ]);
    assert_success(&output);
    let lines = metric_lines(&output);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("partial"), "{}", lines[0]);
    let events = fixture.events("search-content");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["metrics"]["evidence"]["partial"], true);
    assert_eq!(events[0]["metrics"]["evidence"]["distinct_files"], 0);
    assert_eq!(
        events[0]["metrics"]["output_bytes"],
        output.stdout.len() + output.stderr.len() - lines[0].len() - 2
    );
}

#[test]
fn json_failure_should_keep_its_diagnostic_without_a_metrics_footer() {
    let fixture = Fixture::new();
    let output = fixture.run(&["search-content", "(", ".", "--json", "--no-daemon"]);
    assert!(!output.status.success());
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["error"]["code"], "INVALID_INPUT");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!("pixel: {}\n", doc["error"]["message"].as_str().unwrap())
    );
    let events = fixture.events("search-content");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["outcome"], "error");
    assert_eq!(
        events[0]["metrics"]["output_bytes"],
        output.stdout.len() + output.stderr.len()
    );
    assert_eq!(events[0]["metrics"]["reporting_bytes"], 0);
    assert!(events[0]["metrics"]["native_workflow_bytes"].is_null());
}

#[test]
fn concurrent_invocations_keep_unique_complete_records_and_lines() {
    let fixture = Fixture::new();
    let children: Vec<_> = (0..4)
        .map(|_| {
            fixture
                .command()
                .args(["search-content", "login_user", ".", "--no-daemon"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let outputs: Vec<_> = children
        .into_iter()
        .map(|child| child.wait_with_output().unwrap())
        .collect();
    let events = fixture.events("search-content");
    assert_eq!(events.len(), 4);
    let ids: HashSet<_> = events
        .iter()
        .map(|event| event["invocation_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 4);
    for output in outputs {
        assert_success(&output);
        assert!(String::from_utf8_lossy(&output.stdout).contains("login_user"));
        let lines = metric_lines(&output);
        assert_eq!(lines.len(), 1);
        let matching: Vec<_> = events
            .iter()
            .filter(|event| {
                lines[0].lines().next().is_some_and(|header| {
                    header.ends_with(&format!("#{}", event["invocation_id"].as_str().unwrap()))
                })
            })
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "each metrics block must identify exactly one action record"
        );
        let event = matching[0];
        assert_metric_identity(&lines[0], event);
        // `output_bytes` prices every rendered stream, so it counts a stderr
        // line a concurrent index rebuild may add (a note), not only stdout;
        // the reporting block itself is excluded.
        assert_eq!(
            event["metrics"]["output_bytes"],
            output.stdout.len() + output.stderr.len() - lines[0].len() - 2
        );
        assert_eq!(event["metrics"]["reporting_bytes"], lines[0].len() + 2);
    }
}

#[test]
fn action_log_write_failure_does_not_change_success_or_reporting() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.0.join(".pixel/actions.jsonl")).unwrap();
    let output = fixture.run(&["search-content", "login_user", ".", "--no-daemon"]);
    assert_success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("login_user"));
    assert_eq!(metric_lines(&output).len(), 1);
    assert!(fixture.0.join(".pixel/actions.jsonl").is_dir());
}

/// A scratch HOME so the machine's real `~/.pixel/config.yaml` can never
/// leak a global layer into these tests.
fn fake_home(fixture: &Fixture) -> PathBuf {
    let home = fixture.0.join("fake-home");
    fs::create_dir_all(&home).unwrap();
    home
}

#[test]
fn config_metrics_off_hides_the_footer_until_turned_back_on() {
    let fixture = Fixture::new();
    let home = fake_home(&fixture);
    let run = |args: &[&str]| {
        fixture
            .command()
            .args(args)
            .env("HOME", &home)
            .output()
            .unwrap()
    };
    let search = ["search-content", "login_user", ".", "--no-daemon"];
    let on = run(&search);
    assert_success(&on);
    assert_eq!(metric_lines(&on).len(), 1);

    // The persistent repo-level opt-out.
    let set = run(&["config", "metrics", "off"]);
    assert_success(&set);
    let config: Value =
        serde_saphyr::from_str(&fs::read_to_string(fixture.0.join(".pixel/config.yaml")).unwrap())
            .unwrap();
    assert_eq!(config["metrics"], "off");

    let off = run(&search);
    assert_success(&off);
    assert_eq!(off.stdout, on.stdout, "stdout is untouched by the opt-out");
    assert!(metric_lines(&off).is_empty(), "config off emits no block");
    // Accounting still lands in the journal — the opt-out is presentation.
    let events = fixture.events("search-content");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["metrics"]["reporting_bytes"], 0);
    assert!(events[1]["metrics"]["duration_us"].as_u64().unwrap() > 0);

    // Bare `config metrics` reports the effective setting and its layer.
    let status = run(&["config", "metrics"]);
    assert_success(&status);
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(text.contains("metrics: off"), "{text}");
    assert!(text.contains("repo"), "{text}");

    // Per-invocation vetoes still veto when the config says on.
    let reenable = run(&["config", "metrics", "on"]);
    assert_success(&reenable);
    let mut vetoed_args = search.to_vec();
    vetoed_args.push("--metrics=off");
    let vetoed = run(&vetoed_args);
    assert!(metric_lines(&vetoed).is_empty());
    let on_again = run(&search);
    assert_eq!(metric_lines(&on_again).len(), 1);
}

#[test]
fn protected_native_search_and_statusline_streams_have_no_metrics_line() {
    let fixture = Fixture::new();
    let native = Command::new("grep")
        .args(["-n", "login_user", "src/login.rs"])
        .current_dir(&fixture.0)
        .env_remove("GREP_OPTIONS")
        .output()
        .unwrap();
    let routed = fixture
        .command()
        .args([
            "search-like-rg",
            "grep",
            "--",
            "-n",
            "login_user",
            "src/login.rs",
        ])
        .env_remove("GREP_OPTIONS")
        .output()
        .unwrap();
    assert_eq!(routed.status.code(), native.status.code());
    assert_eq!(routed.stdout, native.stdout);
    assert_eq!(routed.stderr, native.stderr);
    assert!(String::from_utf8_lossy(&routed.stdout).contains("pub fn login_user"));

    let args = ["status", ".", "--statusline"];
    let output = fixture.run(&args);
    assert_success(&output);
    assert!(
        !output.stdout.is_empty(),
        "protected operation must exercise real output"
    );
    assert!(metric_lines(&output).is_empty());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("🟩 pixel "));
    let events = fixture.events(args[0]);
    assert!(!events.is_empty());
    assert!(
        events.last().unwrap()["metrics"].is_null(),
        "unsupported volume capture is unavailable"
    );
}

#[test]
fn explicit_repository_impact_logs_at_target_and_preserves_json() {
    let fixture = Fixture::new();
    // First graph construction intentionally adds timing/freshness metadata;
    // compare equivalent warm results rather than cold-vs-warm output.
    assert_success(&fixture.run(&["repo-map", ".", "--json", "--metrics=off"]));
    let output = fixture
        .command()
        .current_dir(std::env::temp_dir())
        .args(["impact", "login_user"])
        .arg(&fixture.0)
        .arg("--json")
        .output()
        .unwrap();
    assert_success(&output);
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(data["affected_files"].as_u64().unwrap() >= 1, "{data}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let events = fixture.events("impact");
    assert_eq!(events.len(), 1);
    assert!(
        events[0]["metrics"]["evidence"]["relationships"]
            .as_u64()
            .unwrap()
            >= 1
    );
    let off = fixture.run(&["impact", "login_user", ".", "--json", "--metrics=off"]);
    assert_success(&off);
    assert_eq!(output.stdout, off.stdout);
}

#[test]
fn legacy_savings_and_error_details_survive_with_workflow_summary() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.0.join(".pixel")).unwrap();
    let legacy = json!({
        "ts_ms": 1, "pid": 1, "command": "search", "args": "legacy needle",
        "cwd": fixture.0, "outcome": "ok", "duration_ms": 3,
        "snippet_cap_chars": 20, "pool_chars": 80
    });
    fs::write(
        fixture.0.join(".pixel/actions.jsonl"),
        format!("{legacy}\n"),
    )
    .unwrap();
    assert_success(&fixture.run(&["search-content", "login_user", ".", "--json", "--no-daemon"]));
    let failed = fixture.run(&["search-content", "(", ".", "--json", "--no-daemon"]);
    assert!(!failed.status.success());
    // The snippet-vs-pool report over the same log is the `token-savings`
    // plugin's (its own tests pin 80/20/0.75 for this record); what the core
    // owns is the workflow summary it reads.
    let summary = workflow_metrics(&fixture);
    assert_eq!(summary["legacy_records"], 1);
    assert!(
        summary["versions"]["workflow-v3"]["complete"]["operations"]
            .as_u64()
            .unwrap()
            >= 1
    );
    assert!(
        summary["versions"]["workflow-v3"]["unavailable"]["operations"]
            .as_u64()
            .unwrap()
            >= 1
    );
}

#[test]
fn graph_text_and_json_account_for_same_returned_files() {
    let fixture = Fixture::new();
    for args in [vec!["find-code", "login_user", "."], vec!["repo-map", "."]] {
        let mut text_args = args.clone();
        if args[0] == "repo-map" {
            text_args.push("--markdown");
        }
        let text_output = fixture.run(&text_args);
        assert_success(&text_output);
        assert!(String::from_utf8_lossy(&text_output.stdout).contains("login_user"));
        let mut json_args = args.clone();
        json_args.push("--json");
        let json_output = fixture.run(&json_args);
        assert_success(&json_output);
        serde_json::from_slice::<Value>(&json_output.stdout).unwrap();
        let events = fixture.events(args[0]);
        assert_eq!(events.len(), 2);
        let text_files = events[0]["metrics"]["evidence"]["distinct_files"]
            .as_u64()
            .unwrap();
        assert!(text_files > 0);
        assert_eq!(
            text_files,
            events[1]["metrics"]["evidence"]["distinct_files"]
                .as_u64()
                .unwrap()
        );
        assert_ne!(
            events[0]["metrics"]["output_bytes"],
            events[1]["metrics"]["output_bytes"]
        );
        assert_eq!(metric_lines(&text_output).len(), 1);
        assert!(json_output.stderr.is_empty(), "{json_output:?}");
    }
}

#[test]
fn search_should_log_a_bad_relative_path_from_the_actual_repository_cwd() {
    let fixture = Fixture::new();
    let output = fixture.run(&[
        "search-content",
        "-F",
        "start_brief",
        "missing/src",
        "--no-daemon",
    ]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let cwd_note = format!("process cwd: {}", fixture.0.display());
    assert!(stderr.contains(&cwd_note), "{stderr}");
    let events = fixture.events("search-content");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["cwd"], fixture.0.to_str().unwrap());
    assert_eq!(events[0]["outcome"], "error");
    let error = events[0]["error"].as_str().unwrap();
    assert!(error.starts_with("bad path missing/src:"), "{error}");
    assert!(error.contains(&cwd_note), "{error}");
    assert!(stderr.contains(error), "{stderr}");
}

#[test]
fn search_should_log_in_the_effective_cwd_when_pwd_names_another_repository() {
    let requested = Fixture::new();
    fs::create_dir_all(requested.0.join("crates/pixel/src")).unwrap();
    let actual = Fixture::new();
    fs::remove_dir_all(actual.0.join(".git")).unwrap();
    let output = actual
        .command()
        .env("PWD", &requested.0)
        .args([
            "search-content",
            "-F",
            "start_brief",
            "crates/pixel/src",
            "--no-daemon",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let cwd_note = format!("process cwd: {}", actual.0.display());
    assert!(stderr.contains(&cwd_note), "{stderr}");
    let events = actual.events("search-content");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["cwd"], actual.0.to_str().unwrap());
    assert_eq!(events[0]["outcome"], "error");
    let error = events[0]["error"].as_str().unwrap();
    assert!(error.starts_with("bad path crates/pixel/src:"), "{error}");
    assert!(error.contains(&cwd_note), "{error}");
    assert!(!requested.0.join(".pixel/actions.jsonl").exists());
    assert!(
        !requested.0.join(".pixel").exists(),
        "must not log to the requested PWD"
    );
}

/// An agent reads a failed call through `2>&1 | tail -N`: when the metrics
/// block is the last thing on stderr, the error scrolls out of that window and
/// a failed operation (a commit, a push) reads as one that finished. The error
/// must be the last non-empty stderr line; with metrics off nothing is
/// repeated, so it appears exactly once.
#[test]
fn failure_ends_stderr_on_its_error_and_metrics_off_prints_it_once() {
    fn last_non_empty(stderr: &str) -> &str {
        stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
    }
    let fixture = Fixture::new();
    let args = ["search-content", "fn main", "src/nope", "--no-daemon"];

    let live = fixture.run(&args);
    assert!(!live.status.success(), "{live:?}");
    let stderr = String::from_utf8(live.stderr.clone()).unwrap();
    let error = stderr
        .lines()
        .find(|line| line.starts_with("pixel: ") && line.contains("src/nope"))
        .unwrap_or_else(|| panic!("no diagnostic naming the bad path: {stderr}"));
    assert_eq!(metric_lines(&live).len(), 1, "{stderr}");
    assert_eq!(last_non_empty(&stderr), error, "{stderr}");
    assert_eq!(stderr.matches(error).count(), 2, "{stderr}");

    let flag_off = fixture
        .command()
        .arg("--metrics=off")
        .args(args)
        .output()
        .unwrap();
    let env_off = fixture
        .command()
        .env("PIXEL_METRICS", "0")
        .args(args)
        .output()
        .unwrap();
    let runs = [live, flag_off, env_off];
    for off in &runs[1..] {
        assert_eq!(off.status.code(), runs[0].status.code(), "{off:?}");
        let stderr = String::from_utf8_lossy(&off.stderr);
        assert!(!stderr.contains("🟩 pixel "), "{stderr}");
        assert_eq!(stderr.matches(error).count(), 1, "{stderr}");
        assert_eq!(last_non_empty(&stderr), error, "{stderr}");
    }

    // Every rendered byte is accounted once: the repeat is output on the live
    // run, and a run that prints no block records no repeat it never wrote.
    let events = fixture.events("search-content");
    assert_eq!(events.len(), runs.len());
    for (run, event) in runs.iter().zip(&events) {
        let metrics = &event["metrics"];
        assert_eq!(
            metrics["output_bytes"].as_u64().unwrap()
                + metrics["reporting_bytes"].as_u64().unwrap(),
            (run.stdout.len() + run.stderr.len()) as u64,
            "{event}"
        );
    }
}

#[test]
fn daemon_reindex_reports_actual_nested_index_counts() {
    let fixture = Fixture::new();
    assert_success(&fixture.run(&["build-index"]));
    assert_success(&fixture.run(&["daemon", "start"]));
    let reindexed = fixture.run(&["build-index"]);
    let status = fixture.run(&["status", "--json"]);
    // Stop before assertions so a failed count assertion never leaves a daemon.
    fixture.stop_daemon();
    assert_success(&reindexed);
    assert_success(&status);
    let value: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert!(value["index"]["base_files"].as_u64().unwrap() > 0);
    let expected = format!(
        "indexed via daemon: base_files={} delta_files={} overlay_files={}",
        value["index"]["base_files"],
        value["index"]["delta_files"],
        value["index"]["overlay_files"]
    );
    let stderr = String::from_utf8_lossy(&reindexed.stderr);
    assert!(
        stderr.contains(&expected),
        "build-index must report the counts status --json reports: expected {expected:?} in {stderr:?}"
    );
    assert_eq!(metric_lines(&reindexed).len(), 1);
}

/// Readiness reports the daemon state in JSON without adding a prose line.
#[test]
fn json_daemon_report_should_only_account_for_the_json_answer() {
    let fixture = Fixture::new();
    assert_success(&fixture.run(&["daemon", "start"]));
    let out = fixture.run(&["prepare-repo", "--json", "."]);
    fixture.stop_daemon();
    assert_success(&out);
    assert!(out.stderr.is_empty(), "{out:?}");
    let data: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(data["daemon"], "running");
    let events = fixture.events("prepare-repo");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["metrics"]["output_bytes"], out.stdout.len());
    assert_eq!(events[0]["metrics"]["reporting_bytes"], 0);
}

/// A slow `actions.jsonl` line is only diagnosable when it says how the
/// request was served: in process and why (with the open and the handling
/// timed apart), through a daemon it had to start, or through one already
/// running (with the probe and the request timed apart).
#[test]
fn action_log_records_how_each_request_was_served() {
    let fixture = Fixture::new();
    assert_success(&fixture.run(&["search-content", "login_user", "."]));
    assert_success(&fixture.run(&["search-content", "login_user", ".", "--no-daemon"]));
    let started = fixture
        .command()
        .env_remove("PIXEL_DAEMON_AUTO_START")
        .args(["search-content", "login_user", "."])
        .output()
        .unwrap();
    // A start that outlasted its 5 s window still brings the daemon up
    // later: wait for it (bounded), so the next call is served by it and the
    // stop below also reaches a late one.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while std::time::Instant::now() < deadline
        && !String::from_utf8_lossy(&fixture.run(&["daemon", "status"]).stdout)
            .starts_with("daemon running")
    {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let served = fixture.run(&["search-content", "login_user", "."]);
    // Stop before assertions so a failed one never leaves a daemon behind.
    fixture.stop_daemon();
    assert_success(&started);
    assert_success(&served);

    let events = fixture.events("search-content");
    assert_eq!(events.len(), 4, "{events:?}");
    let steps: Vec<&Value> = events
        .iter()
        .map(|event| {
            let serve = event["serve"].as_array().expect("serve steps");
            assert_eq!(serve.len(), 1, "{event}");
            &serve[0]
        })
        .collect();

    let disabled = steps[0];
    assert_eq!(disabled["route"], "in_process");
    assert_eq!(disabled["reason"], "auto_start_disabled");
    for phase in ["probe_ms", "open_ms", "handle_ms"] {
        assert!(disabled[phase].is_u64(), "{phase}: {disabled}");
    }
    assert!(disabled.get("start_ms").is_none(), "{disabled}");

    let no_daemon = steps[1];
    assert_eq!(no_daemon["reason"], "no_daemon");
    assert!(no_daemon.get("probe_ms").is_none(), "{no_daemon}");
    assert!(no_daemon["open_ms"].is_u64(), "{no_daemon}");

    // A loaded runner may outlast the start window: either way the start
    // was attempted and its wait is on the line.
    let start = steps[2];
    assert!(
        start["route"] == "daemon_started" || start["reason"] == "start_timed_out",
        "{start}"
    );
    assert!(start["start_ms"].is_u64(), "{start}");

    let daemon = steps[3];
    assert_eq!(daemon["route"], "daemon");
    assert!(
        daemon["probe_ms"].is_u64() && daemon["request_ms"].is_u64(),
        "{daemon}"
    );
    assert!(daemon.get("open_ms").is_none(), "{daemon}");
}

/// No-policy commands keep a compact identity line and a recorded gap.
/// Applicable comparisons still explain a one-step baseline or capped evidence.
#[test]
fn live_blocks_state_every_absent_comparison_in_human_mode() {
    let fixture = Fixture::new();

    let status = fixture.run(&["status", "."]);
    assert_success(&status);
    assert!(String::from_utf8_lossy(&status.stdout).contains("index"));
    assert!(!String::from_utf8_lossy(&status.stdout).contains("🟩 pixel "));
    let block = &metric_lines(&status)[0];
    assert_eq!(block.lines().count(), 1, "{block}");
    assert!(block.starts_with("🟩 pixel status ❀ "), "{block}");
    assert!(!block.contains("unavailable"), "{block}");
    let event = fixture.events("status").pop().unwrap();
    assert_eq!(event["metrics"]["comparison_gap"], "no_policy");
    assert!(event["metrics"]["native_workflow_bytes"].is_null());
    assert!(event["metrics"]["time_estimate"].is_null());

    // A one-step baseline (no saved round trip) states the gap instead of
    // omitting the time row.
    let one_step = fixture.run(&["what-changed"]);
    assert_success(&one_step);
    serde_json::from_slice::<Value>(&one_step.stdout).unwrap();
    let block = &metric_lines(&one_step)[0];
    assert!(
        block.contains("├─ ⏱ no estimated time saving (baseline has no saved round trip)"),
        "{block}"
    );
    let event = fixture.events("what-changed").pop().unwrap();
    assert_eq!(event["metrics"]["time_estimate"]["sequential_steps"], 1);
    assert!(event["metrics"]["comparison_gap"].is_null());

    let capped = fixture
        .command()
        .args(["what-changed"])
        .env("PIXEL_OUTPUT_CAP_BYTES", "1")
        .output()
        .unwrap();
    assert_success(&capped);
    let block = &metric_lines(&capped)[0];
    assert!(
        block.contains("├─ ⏱ unavailable: the rendered output cap hid the evidence"),
        "{block}"
    );
    assert!(
        block.contains("├─ § unavailable: the rendered output cap hid the evidence"),
        "{block}"
    );
    let event = fixture.events("what-changed").pop().unwrap();
    assert_eq!(event["metrics"]["comparison_gap"], "output_truncated");
    assert!(event["metrics"]["native_workflow_bytes"].is_null());
}

/// A search prints the lines a grep prints, so its record compares the answer
/// with itself: the baseline is the stdout byte count, no matched file is
/// assumed read, and the row claims no saving. Under `workflow-v2` this
/// fixture's 2-file answer read as a saving against two assumed 4 KiB reads.
#[test]
fn a_search_is_measured_against_its_own_stdout_and_claims_no_saving() {
    let fixture = Fixture::new();
    let output = fixture.run(&["search-content", "login_user", ".", "--no-daemon"]);
    assert_success(&output);
    let answer_bytes = output.stdout.len() as u64;
    assert!(answer_bytes > 0, "{output:?}");
    let block = &metric_lines(&output)[0];
    assert!(
        block.contains(&format!(
            "  ├─ § a native search returns the same output, {} tok (no saving)\n",
            answer_bytes / 4
        )),
        "{block}"
    );
    assert!(!block.contains("context saved"), "{block}");
    assert!(!block.contains('%'), "{block}");
    let event = fixture.events("search-content").pop().unwrap();
    let metrics = &event["metrics"];
    assert_eq!(metrics["estimator_version"], "workflow-v3");
    assert_eq!(metrics["answer_bytes"], answer_bytes);
    assert_eq!(metrics["native_workflow_bytes"], answer_bytes);
    assert_eq!(metrics["evidence"]["native_output_bytes"], answer_bytes);
    assert_eq!(metrics["evidence"]["native_commands"], 1);
    assert_eq!(metrics["evidence"]["distinct_files"], 0);
    assert_eq!(metrics["evidence"]["relationships"], 0);
    assert!(metrics["evidence"]["known_file_bytes"].is_null());
}

/// The first result a new user sees: `pixel list-signatures` on a large file
/// states the whole-file read and its own answer, both as UTF-8 bytes / 4
/// floored (the rule of `scripts/bench/bench-read-savings.sh`), so `wc -c` on the
/// file and on stdout re-derives the line. Under `workflow-v1` the baseline
/// was a 4 KiB guess plus 1 KiB for an assumed command, whatever the file's
/// size: a 20 KB file read as "47% saved" when the answer was 94% smaller.
#[test]
fn list_signatures_compares_the_measured_file_with_its_stdout_answer() {
    let fixture = Fixture::new();
    let body = (0..120)
        .map(|n| {
            format!(
                "pub fn step_{n}(input: &str) -> usize {{\n{}    input.trim().len() + {n}\n}}\n\n",
                "    let _ = input.split_whitespace().count();\n".repeat(8)
            )
        })
        .collect::<String>();
    fs::write(fixture.0.join("src/big.rs"), &body).unwrap();
    let output = fixture.run(&["list-signatures", "src/big.rs"]);
    assert_success(&output);
    let file_bytes = body.len() as u64;
    let answer_bytes = output.stdout.len() as u64;
    assert!(
        answer_bytes * 4 < file_bytes,
        "the fixture must be large enough to show a saving: {answer_bytes} of {file_bytes}"
    );
    let (full_tok, answer_tok) = (file_bytes / 4, answer_bytes / 4);
    let pct = (100.0 * (1.0 - answer_tok as f64 / full_tok as f64)).round() as i64;
    let block = &metric_lines(&output)[0];
    assert!(
        block.contains(&format!(
            "  ├─ § full read {full_tok} tok, pixel answer {answer_tok} tok (-{pct}%)\n"
        )),
        "{block}"
    );
    assert!(!block.contains("estimated LLM context saved"), "{block}");
    // One read against one call: no round trip is saved, and the line says so.
    assert!(
        block.contains("├─ ⏱ no estimated time saving (baseline has no saved round trip)"),
        "{block}"
    );
    let event = fixture.events("list-signatures").pop().unwrap();
    let metrics = &event["metrics"];
    assert_eq!(metrics["estimator_version"], "workflow-v3");
    assert_eq!(metrics["evidence"]["known_file_bytes"], file_bytes);
    assert_eq!(metrics["evidence"]["native_commands"], 0);
    assert_eq!(metrics["evidence"]["relationships"], 0);
    assert_eq!(metrics["native_workflow_bytes"], file_bytes);
    assert_eq!(metrics["answer_bytes"], answer_bytes);
}

/// Retrospectives need the producing binary and a stable join key immediately
/// after exit, including short commands and runs outside a known agent session.
#[test]
fn actions_should_record_build_and_pseudonymous_session_at_process_exit() {
    let fixture = Fixture::new();
    for session in [Some("journal-session"), None, Some("journal-session")] {
        let mut command = fixture.command();
        command.env_remove("CODEX_THREAD_ID");
        if let Some(session) = session {
            command.env("CODEX_THREAD_ID", session);
        }
        let output = command.args(["status", "--json"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let records = fixture.events("status");
    assert_eq!(records.len(), 3);
    let ids: HashSet<_> = records
        .iter()
        .map(|r| r["invocation_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 3);
    for record in &records {
        let p = &record["provenance"];
        assert_eq!(p["schema_version"], 1);
        assert_eq!(p["pixel_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(p["build_commit"], env!("PIXEL_BUILD_COMMIT"));
        assert_eq!(
            p["build_dirty"],
            serde_json::to_value(env!("PIXEL_GIT_DIRTY").parse::<bool>().ok()).unwrap()
        );
        assert_eq!(p["source"], "cli");
        assert_eq!(p["invocation_id"], record["invocation_id"]);
    }
    let hashed = "02ff21efad4899bf";
    assert_eq!(records[0]["provenance"]["session"], hashed);
    assert_eq!(records[2]["provenance"]["session"], hashed);
    assert_eq!(records[0]["provenance"]["provider"], "codex");
    assert!(records[1]["provenance"].get("session").is_none());
    assert!(records[1]["provenance"].get("provider").is_none());
    assert!(
        !fs::read_to_string(fixture.0.join(".pixel/actions.jsonl"))
            .unwrap()
            .contains("journal-session")
    );
}
