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
