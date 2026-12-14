// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Local performance diagnostics. Treat all journals as untrusted input.
//! Only known vocabulary and numeric measurements cross the export boundary.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use clap::CommandFactory;
use pixel_actionlog::{LOG_FILE_NAME, Outcome, ServeStep};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::execution_brief::{decision_log, feedback};

mod brief;

// Read the newest 16 MiB per log, even if a writer has not rotated it yet.
const MAX_BYTES: u64 = 16_777_216;

#[derive(Default)]
struct Group {
    durations: Vec<u64>,
    errors: usize,
    cuts: usize,
    brief: Option<Box<brief::Decisions>>,
    without_steps: usize,
    routes: BTreeMap<String, usize>,
    reasons: BTreeMap<String, usize>,
    phases: BTreeMap<&'static str, Phase>,
}

#[derive(Default, serde::Serialize)]
struct Phase {
    samples: usize,
    total_ms: u64,
}

impl Group {
    fn phase(&mut self, name: &'static str, value: Option<u64>) {
        if let Some(ms) = value {
            let phase = self.phases.entry(name).or_default();
            phase.samples += 1;
            phase.total_ms = phase.total_ms.saturating_add(ms);
        }
    }

    fn step(&mut self, step: ServeStep) {
        // Serialize the closed enums, never the original route or reason.
        let route = json!(step.route);
        *self
            .routes
            .entry(route.as_str().unwrap_or("unknown").to_owned())
            .or_default() += 1;
        if let Some(reason) = step.reason {
            let reason = json!(reason);
            *self
                .reasons
                .entry(reason.as_str().unwrap_or("unknown").to_owned())
                .or_default() += 1;
        }
        self.phase("probe_ms", step.probe_ms);
        self.phase("start_ms", step.start_ms);
        self.phase("request_ms", step.request_ms);
        self.phase("open_ms", step.open_ms);
        self.phase("handle_ms", step.handle_ms);
    }

    fn finish(mut self, version: &str, command: &str) -> Value {
        self.durations.sort_unstable();
        let n = self.durations.len();
        // Nearest rank, with a non-empty group created for each observed call.
        let rank = |percent: usize| self.durations[(n * percent).div_ceil(100) - 1];
        let mut row = json!({"command":command,"version":version,"calls":n,
            "p50_ms":rank(50),"p95_ms":rank(95),"max_ms":self.durations.last(),
            "total_ms":self.durations.into_iter().fold(0u64,u64::saturating_add),
            "phases":self.phases});
        if let Some(details) = self.brief {
            row["brief"] = details.finish();
            row["cuts"] = json!(self.cuts);
        } else {
            row["errors"] = json!(self.errors);
            row["without_steps"] = json!(self.without_steps);
            row["routes"] = json!(self.routes);
            row["reasons"] = json!(self.reasons);
        }
        row
    }
}

#[derive(Deserialize)]
struct Action {
    duration_ms: u64,
    outcome: Outcome,
    command: String,
    #[serde(default)]
    serve: Vec<ServeStep>,
}

// Accept numeric release triples only, excluding free-form build metadata.
pub(crate) fn version(line: &Value) -> &str {
    line.pointer("/provenance/pixel_version")
        .and_then(Value::as_str)
        .filter(|s| {
            s.split('.').count() == 3
                && s.split('.')
                    .all(|n| n.len() <= 5 && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .unwrap_or("unknown")
}

fn read_log(
    path: &Path,
    time_key: &str,
    window: std::ops::RangeInclusive<u64>,
    mut visit: impl FnMut(Value) -> Option<()>,
) -> Result<Value, String> {
    let bad = || "report: cannot read local journal".to_owned();
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"present":false}));
        }
        Ok(meta) if meta.is_file() => (),
        _ => return Err(bad()),
    }
    let mut file = pixel_git::nofollow::open_read(path).map_err(|_| bad())?;
    let offset = file
        .metadata()
        .map_err(|_| bad())?
        .len()
        .saturating_sub(MAX_BYTES);
    file.seek(SeekFrom::Start(offset)).map_err(|_| bad())?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|_| bad())?;
    let mut seen = HashSet::new();
    let (mut invalid, mut duplicates) = (0, 0);
    for line in bytes
        .split(|b| *b == b'\n')
        .skip(usize::from(offset > 0))
        .filter(|line| !line.is_empty())
    {
        if line.len() > crate::STDOUT_BYTE_CAP {
            invalid += 1;
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            invalid += 1;
            continue;
        };
        let Some(ts) = value[time_key].as_u64() else {
            invalid += 1;
            continue;
        };
        if !window.contains(&ts) {
            continue;
        }
        let id = value["invocation_id"]
            .as_str()
            .or_else(|| {
                value
                    .pointer("/provenance/invocation_id")
                    .and_then(Value::as_str)
            })
            .filter(|s| !s.is_empty())
            .map(|id| {
                // A hook invocation can produce both prompt and part, or stop and turn.
                let event = if path.ends_with(feedback::LOG_FILE) {
                    value["t"].as_str().unwrap_or("")
                } else {
                    ""
                };
                (id.to_owned(), event.to_owned())
            });
        if id.as_ref().is_some_and(|key| seen.contains(key)) {
            duplicates += 1;
            continue;
        }
        if visit(value).is_some() {
            seen.extend(id)
        } else {
            invalid += 1
        }
    }
    Ok(json!({"present":true,"invalid":invalid,"duplicates":duplicates,"truncated":offset>0}))
}

pub(crate) fn run(path: &Path, since: &str, share: bool) -> Result<(), String> {
    let span = crate::metrics_cmd::window_ms(since)
        .map_err(|_| "report: use --since 30m, 24h, 7d or all")?;
    let now = pixel_actionlog::now_ms().unsigned_abs();
    let window = now.saturating_sub(span.unwrap_or(u64::MAX))..=now;
    let root = crate::discover_root(path).map_err(|_| "report: invalid repository path")?;
    pixel_git::sidecar::check(&root).map_err(|_| "report: cannot trust local sidecar")?;
    let dir = pixel_git::sidecar::dir(&root);
    let cli = crate::Cli::command();
    let mut groups = BTreeMap::<(String, String), Group>::new();
    let actions = read_log(&dir.join(LOG_FILE_NAME), "ts_ms", window.clone(), |line| {
        let release = version(&line).to_owned();
        let action: Action = serde_json::from_value(line).ok()?;
        let command = cli
            .get_subcommands()
            .find(|c| c.get_name() == action.command)
            .map_or("other", clap::Command::get_name);
        let group = groups.entry((release, command.to_owned())).or_default();
        group.durations.push(action.duration_ms);
        group.errors += usize::from(matches!(action.outcome, Outcome::Error));
        group.without_steps += usize::from(action.serve.is_empty());
        for step in action.serve {
            group.step(step)
        }
        Some(())
    })?;
    let diagnostics = crate::diagnostics::report(&dir, &window, &cli);
    let mut hooks = BTreeMap::new();
    let feedback = read_log(
        &dir.join(feedback::LOG_FILE),
        "ts",
        window.clone(),
        |line| brief::hook(&mut hooks, &line),
    )?;
    let size = |name: &str| {
        dir.join(name)
            .symlink_metadata()
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map(|m| m.len())
    };
    let index_bytes = json!({"graph":size(pixel_daemon::api::GRAPH_DB_FILE),"base":size(pixel_index::index::SHARD_FILE)});
    let names = pixel_setup::bundled_probes::names();
    let briefs = read_log(&dir.join(decision_log::LOG_FILE), "ts", window, |line| {
        let elapsed = line["elapsed_ms"].as_u64()?;
        let group = groups
            .entry((version(&line).to_owned(), "brief-decision".into()))
            .or_default();
        group
            .brief
            .get_or_insert_default()
            .observe(&line, elapsed, &names);
        group.durations.push(elapsed);
        group.cuts += usize::from(line["cut"] == true);
        for key in ["search_ms", "rank_ms", "render_ms", "probe_ms"] {
            group.phase(key, line["stages"][key].as_u64());
        }
        Some(())
    })?;
    // Reject pathological cardinality before constructing the output tree.
    if groups.len() > 2_048 {
        return Err("report: too many groups, narrow --since".into());
    }
    let rows: Vec<_> = groups
        .into_iter()
        .map(|((v, c), g)| g.finish(&v, &c))
        .collect();
    let report = json!({"schema":1,"window_ms":span,"coverage":"retained records only",
        "reporter":{"version":env!("CARGO_PKG_VERSION"),"os":std::env::consts::OS,"arch":std::env::consts::ARCH},
        "feedback":feedback,"hooks":hooks,"index_bytes":index_bytes,
        "actions":actions,"briefs":briefs,"groups":rows,"diagnostics":diagnostics});
    let text = if share {
        report.to_string()
    } else {
        format!("{report:#}")
    };
    if text.len() >= crate::stdout_byte_cap() {
        return Err("report: exceeds output cap, narrow --since".into());
    }
    crate::write_stdout(&format!("{text}\n"))
}
