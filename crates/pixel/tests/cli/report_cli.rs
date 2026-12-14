// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

use crate::support::{Scratch, git, pixel_command};
use serde_json::{Value, json};
use std::fs;

#[test]
fn report_should_only_export_aggregates_even_for_hostile_journals() {
    let dir = Scratch::for_test("pixel-report", "privacy");
    git(&dir, &["init", "-q"]);
    let log = dir.join(".pixel/actions.jsonl");
    fs::create_dir(dir.join(".pixel")).unwrap();
    let now = pixel_actionlog::now_ms();
    let mut rows: Vec<_> = (1..=20).map(|i| json!({
        "ts_ms":now, "command":"impact", "duration_ms":i*10, "outcome":if i==20 {"error"} else {"ok"},
        "invocation_id":format!("private-{i}"), "args":"private", "cwd":"private", "error":"private timeout",
        "provenance":{"pixel_version":"0.12.3","build_commit":"private","session":"private"}
    })).collect();
    rows[0]["serve"] = json!([{"route":"in_process","reason":"start_timed_out","start_ms":5,"open_ms":0},
        {"route":"daemon","request_ms":4}]);
    rows.push(rows[0].clone());
    rows.push(
        json!({"ts_ms":now,"command":"private","provenance":{"pixel_version":"1.0.0-private"},
        "serve":[{"route":"private","reason":"private"}],"duration_ms":9,"outcome":"ok"}),
    );
    rows.push(json!({"ts_ms":1,"command":"impact","duration_ms":999,"outcome":"ok"}));
    let input = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\nbroken";
    fs::write(&log, &input).unwrap();
    fs::write(
        dir.join(".pixel/brief-decisions.jsonl"),
        json!({"ts":now,"elapsed_ms":42,"cut":true,
        "task":"private","stages":{"search_ms":3,"private":42}})
        .to_string(),
    )
    .unwrap();
    let out = pixel_command()
        .current_dir(&dir)
        .args(["report", "--share", "--since", "7d"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private"));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["window_ms"], 604_800_000);
    assert_eq!(v["actions"]["invalid"], 1);
    assert_eq!(v["actions"]["duplicates"], 1);
    assert_eq!(v["groups"].as_array().unwrap().len(), 3);
    let impact = &v["groups"][0];
    assert_eq!(
        *impact,
        json!({"version":"0.12.3","command":"impact","calls":20,"errors":1,
        "p50_ms":100,"p95_ms":190,"max_ms":200,"total_ms":2100,"without_steps":19,
        "routes":{"daemon":1,"in_process":1},"reasons":{"start_timed_out":1},
        "phases":{"open_ms":{"samples":1,"total_ms":0},"start_ms":{"samples":1,"total_ms":5},
                  "request_ms":{"samples":1,"total_ms":4}}})
    );
    let brief = &v["groups"][1];
    assert_eq!(brief["command"], "brief-decision");
    assert_eq!(brief["cuts"], 1);
    assert_eq!(
        brief["phases"],
        json!({"search_ms":{"samples":1,"total_ms":3}})
    );
    assert_eq!(v["groups"][2]["command"], "other");
    assert_eq!(v["groups"][2]["routes"], json!({"unknown":1}));
    assert_eq!(fs::read_to_string(log).unwrap(), input);
}

#[test]
fn report_should_leave_an_unindexed_tree_alone_and_refuse_linked_logs() {
    let dir = Scratch::for_test("pixel-report", "empty");
    let run = |since: &str| {
        pixel_command()
            .current_dir(&dir)
            .args(["report", "--since", since])
            .output()
            .unwrap()
    };
    let v: Value = serde_json::from_slice(&run("all").stdout).unwrap();
    assert_eq!(v["groups"], json!([]));
    assert_eq!(v["actions"]["present"], false);
    assert!(!run("private").status.success());
    assert!(!dir.join(".pixel").exists());
    fs::create_dir(dir.join(".pixel")).unwrap();
    std::os::unix::fs::symlink("private", dir.join(".pixel/actions.jsonl")).unwrap();
    let out = run("24h");
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("private"));
}

#[test]
fn report_should_distinguish_a_live_probe_from_a_killed_process() {
    use std::os::unix::net::UnixListener;
    use std::time::{Duration, Instant};

    let dir = Scratch::for_test("pixel-report", "kill");
    git(&dir, &["init", "-q"]);
    let runtime = tempfile::tempdir_in("/tmp").unwrap();
    let socket = runtime
        .path()
        .join(pixel_daemon::socket_path(&dir).file_name().unwrap());
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut child = pixel_command()
        .current_dir(&dir)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PIXEL_DIAGNOSTICS", "1")
        .args(["status", "--json"])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    let stream = loop {
        if let Ok((stream, _)) = listener.accept() {
            break stream;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("status never reached the probe")
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let report = || {
        pixel_command()
            .current_dir(&dir)
            .args(["report", "--share"])
            .output()
            .unwrap()
    };
    let live = report();
    child.kill().unwrap();
    child.wait().unwrap();
    drop(stream);
    drop(listener);
    let read = |output: std::process::Output| {
        assert!(output.status.success(), "{output:?}");
        let v: Value = serde_json::from_slice(&output.stdout).unwrap();
        v["diagnostics"].clone()
    };
    let active = read(live);
    assert_eq!(active["active"], 1);
    assert_eq!(active["unfinished"], json!([]));
    let after = read(report());
    assert_eq!(after["active"], 0);
    assert_eq!(after["unfinished"].as_array().unwrap().len(), 1);
    let row = &after["unfinished"][0];
    assert_eq!(row["command"], "status");
    assert_eq!(row["phase"], "probe");
    assert_eq!(row["read_timeout_ms"], 5000);
    assert_eq!(row["count"], 1);
    assert_eq!(row["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(row["cause"], "unknown");
    let done = pixel_command()
        .current_dir(&dir)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("PIXEL_DIAGNOSTICS", "1")
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
    assert_eq!(read(report()), after);
}

#[test]
fn report_should_validate_progress_slots_and_respect_the_start_window() {
    let dir = Scratch::for_test("pixel-report", "slots");
    let slots = dir.join(".pixel/diagnostics-v1");
    fs::create_dir_all(&slots).unwrap();
    let now = pixel_actionlog::now_ms();
    for (i, (ts, elapsed)) in [(now, 20), (now, 4), (1, 100)].into_iter().enumerate() {
        let row = json!({"ts":ts,"command":"private","phase":"open","elapsed_ms":elapsed,
            "provenance":{"pixel_version":"private"},"read_timeout_ms":"private"});
        fs::write(slots.join(format!("{i}.json")), row.to_string()).unwrap();
    }
    fs::write(
        slots.join("3.json"),
        r#"{"ts":1,"phase":"private","elapsed_ms":42}"#,
    )
    .unwrap();
    std::os::unix::fs::symlink("0.json", slots.join("4.json")).unwrap();
    let out = pixel_command()
        .current_dir(&dir)
        .args(["report", "--share"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        v["diagnostics"],
        json!({"active":0,"full":false,"invalid":2,
        "unfinished":[{"command":"other","version":"unknown","phase":"open","cause":"unknown",
            "read_timeout_ms":null,"count":2,"max_ms_before_phase":20}]})
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private"));
}

#[test]
fn report_should_separate_probe_wall_time_payload_and_printed_parts() {
    let dir = Scratch::for_test("pixel-report", "probe");
    let side = dir.join(".pixel");
    fs::create_dir(&side).unwrap();
    // Metadata alone is enough. An unreadable database must not trigger a rebuild.
    fs::write(side.join("graph.v2.db"), b"invalid").unwrap();
    std::os::unix::fs::symlink("graph.v2.db", side.join("base.shard")).unwrap();
    let now = pixel_actionlog::now_ms();
    let rows = [
        json!({"ts":now,"bytes":0,"elapsed_ms":4200,"deadline_ms":3000,"stages":{"probe_ms":1200,"meaning_ms":93,"probe_remaining_ms":0,"private":99},
            "reason":"relevance: the daemon did not answer within the window",
            "probes":[{"name":"name-files","ms":1200,"outcome":"timeout","bytes":0},
                      {"name":"error-origin","ms":1199,"outcome":"timeout","bytes":0}]}),
        json!({"ts":now,"bytes":2048,"elapsed_ms":3000,"deadline_ms":3000,
            "stages":{"meaning_ms":0,"relevance_ms":"private"},
            "reason":"private","probes":[{"name":"private","ms":20,"outcome":"ok","bytes":100},
                {"name":"error-origin","outcome":"timeout"},{"name":"private","outcome":"failed"},
                {"name":"private","outcome":"empty"},{"name":"private","outcome":"skipped"}]}),
        json!({"ts":now,"bytes":13800,"elapsed_ms":20}),
        json!({"ts":now,"elapsed_ms":10}),
    ];
    let lines = |rows: &[Value]| {
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    fs::write(side.join("brief-decisions.jsonl"), lines(&rows)).unwrap();
    let events = ["prompt", "part", "part", "turn", "part"].map(|kind| {
        json!({
            "ts":now,"t":kind,"provider":"pi","bytes":2048,"session":"private",
            "calls":0,"late":false,"briefed":true,"provenance":{"invocation_id":"private"}
        })
    });
    let mut events = events.to_vec();
    events[4] = json!({"t":"part","ts":now,"provider":"pi","bytes":0,"late":true});
    for (session, bytes) in [("private", 500), ("another-private", 2300)] {
        events.push(json!({"t":"part","ts":now,"provider":"pi","bytes":bytes,"session":session}));
    }
    events.push(json!({"t":"turn","ts":now,"provider":"pi","calls":4,"briefed":true}));
    events.push(json!({"t":"turn","ts":now,"provider":"pi","calls":0,"briefed":false}));
    events.push(json!({"t":"part","ts":now,"provider":"private","bytes":139,"late":false}));
    fs::write(side.join("brief-feedback.jsonl"), lines(&events)).unwrap();
    let out = pixel_command()
        .current_dir(&dir)
        .args(["report", "--share"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private"));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["index_bytes"], json!({"graph":7,"base":null}));
    let group = &v["groups"][0];
    assert_eq!(
        group["phases"]["probe_ms"],
        json!({"samples":1,"total_ms":1200})
    );
    let details = &group["brief"];
    assert_eq!(details["empty"], 1);
    assert_eq!(details["missing_bytes"], 1);
    assert_eq!(
        details["payload_bytes"],
        json!({"count":2,"total":15848,"max":13800,"p50":2048,"p95":13800,"over_2_kib":1})
    );
    assert_eq!(
        details["windows_ms"],
        json!({"3000":{"samples":2,"over":1,"empty_over":1}})
    );
    assert_eq!(details["relevance_no_answer"], 1);
    assert_eq!(
        details["probes"]["name-files"],
        json!({"runs":1,"timeouts":1,"max_ms":1200,"bytes":0,"failed":0,"empty":0,"ok":0,
            "skipped":0,"timeout_budget_samples":1,"min_timeout_budget_ms":0})
    );
    let errors = &details["probes"]["error-origin"];
    assert_eq!(errors["timeouts"], 2);
    assert_eq!(errors["timeout_budget_samples"], 1);
    for outcome in ["ok", "empty", "failed", "skipped"] {
        assert_eq!(details["probes"]["other"][outcome], 1);
    }
    assert_eq!(
        details["timings"]["meaning_ms"],
        json!({"samples":2,"p50":0,"p95":93,"max":93})
    );
    assert!(details["timings"].get("relevance_ms").is_none());
    assert_eq!(details["probes"]["other"]["bytes"], 100);
    assert_eq!(v["feedback"]["duplicates"], 1);
    let hosts = &v["hooks"];
    assert_eq!(
        hosts["pi"],
        json!({"prompts":1,"nonempty_prompts":1,"parts":4,"late_parts":1,
        "printed_bytes":4848,"max_session_bytes":2548,"closed_turns":3,"zero_call_briefed":1,
        "briefed_turns":2,"calls":4})
    );
    assert_eq!(hosts["other"]["printed_bytes"], 139);
    assert_eq!(fs::read(side.join("graph.v2.db")).unwrap(), b"invalid");
}
