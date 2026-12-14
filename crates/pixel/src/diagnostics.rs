// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Opt-in progress records for a CLI process killed before it can log its result.
//! A writer holds the file lock throughout dispatch. The reader only counts
//! unlocked records, which cannot establish why the operation ended.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::ops::RangeInclusive;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pixel_git::{nofollow, sidecar};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const DIRECTORY: &str = "diagnostics-v1";
// Bound both crash residue and the work of inspecting a repository.
const SLOTS: usize = 64;
const RECORD_LIMIT: u64 = 1024;
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Ord, PartialOrd, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Dispatch,
    Probe,
    Start,
    Request,
    Open,
    Handle,
    IndexBuild,
    History,
}

struct Pending {
    file: File,
    started: Instant,
    ts: i64,
    command: String,
}

// The CLI dispatches these requests synchronously on the invoking thread.
// Detached daemons and hook workers must never edit the client's progress.
thread_local! {
    static PENDING: RefCell<Option<Pending>> = const { RefCell::new(None) };
}

fn slot(dir: &Path, index: usize) -> PathBuf {
    dir.join(format!("{index}.json"))
}

pub(crate) fn begin(root: &Path, command: &str) {
    if std::env::var_os("PIXEL_DIAGNOSTICS").as_deref() != Some(std::ffi::OsStr::new("1"))
        || !matches!(
            command,
            "prepare-repo"
                | "build-index"
                | "rebuild-graph"
                | "status"
                | "find-code"
                | "find-symbol"
                | "search-content"
                | "search-meaning"
                | "who-calls"
                | "impact"
                | "call-path"
                | "pack-context"
                | "scope-task"
                | "what-changed"
                | "list-signatures"
                | "repo-map"
        )
    {
        return;
    }
    let dir = sidecar::dir(root).join(DIRECTORY);
    if sidecar::check(root).is_err() || sidecar::private_dir(&dir).is_err() {
        return;
    }
    for i in 0..SLOTS {
        let path = slot(&dir, i);
        let Ok(file) = nofollow::open_lock(&path) else {
            continue;
        };
        if file.try_lock().is_err() {
            continue;
        }
        // Never overwrite an earlier observation, a hard link or a public file.
        let Ok(meta) = file.metadata() else { continue };
        if meta.len() != 0 || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
            continue;
        }
        PENDING.set(Some(Pending {
            file,
            started: Instant::now(),
            ts: pixel_actionlog::now_ms(),
            command: command.to_owned(),
        }));
        phase(Phase::Dispatch);
        return;
    }
}

pub(crate) fn phase(phase: Phase) {
    PENDING.with_borrow_mut(|pending| {
        let Some(p) = pending else { return };
        let read_timeout = match phase {
            Phase::Probe => Some(PROBE_TIMEOUT),
            Phase::Request => Some(REQUEST_TIMEOUT),
            _ => None,
        };
        let row = json!({"ts":p.ts,"command":p.command,"phase":phase,
            "elapsed_ms":crate::serve_trace::millis_since(p.started),
            "read_timeout_ms":read_timeout.map(|t|t.as_millis()),
            "provenance":{"pixel_version":env!("CARGO_PKG_VERSION")}});
        // Only the first line matters. An interruption between write and
        // truncate still leaves a complete record.
        let line = format!("{row}\n");
        if p.file
            .rewind()
            .and_then(|()| p.file.write_all(line.as_bytes()))
            .is_ok()
        {
            let _ = p.file.set_len(line.len() as u64);
        }
    })
}

pub(crate) fn finish() {
    if let Some(p) = PENDING.take() {
        // Reuse the empty slot. Never resolve a path again to clean up.
        let _ = p.file.set_len(0);
    }
}

pub(crate) fn report(dir: &Path, window: &RangeInclusive<u64>, cli: &clap::Command) -> Value {
    let dir = dir.join(DIRECTORY);
    let mut groups = BTreeMap::new();
    let (mut active, mut invalid, mut occupied) = (0, 0, 0);
    if std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
        for i in 0..SLOTS {
            let path = slot(&dir, i);
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_file() && meta.len() == 0 {
                continue;
            }
            occupied += 1;
            if !meta.is_file() || meta.len() > RECORD_LIMIT {
                invalid += 1;
                continue;
            }
            let Ok(file) = nofollow::open_read(&path) else {
                invalid += 1;
                continue;
            };
            match file.try_lock_shared() {
                Err(std::fs::TryLockError::WouldBlock) => {
                    active += 1;
                    continue;
                }
                Err(_) => {
                    invalid += 1;
                    continue;
                }
                Ok(()) => (),
            }
            let mut line = String::new();
            if file.take(RECORD_LIMIT).read_to_string(&mut line).is_err() {
                invalid += 1;
                continue;
            }
            if line.is_empty() {
                continue;
            }
            let Some(v) = line
                .lines()
                .next()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
            else {
                invalid += 1;
                continue;
            };
            let (Some(ts), Some(elapsed), Ok(phase)) = (
                v["ts"].as_u64(),
                v["elapsed_ms"].as_u64(),
                Phase::deserialize(&v["phase"]),
            ) else {
                invalid += 1;
                continue;
            };
            if !window.contains(&ts) {
                continue;
            }
            let name = cli
                .get_subcommands()
                .find(|c| v["command"] == c.get_name())
                .map_or("other", clap::Command::get_name);
            let key = (
                crate::report_cmd::version(&v).to_owned(),
                name,
                phase,
                v["read_timeout_ms"].as_u64(),
            );
            let (count, max) = groups.entry(key).or_insert((0, 0u64));
            *count += 1;
            *max = (*max).max(elapsed);
        }
    }
    let unfinished: Vec<_> = groups
        .into_iter()
        .map(|((version, command, phase, timeout), (count, max))| {
            json!({"command":command,"version":version,"phase":phase,"read_timeout_ms":timeout,
        "count":count,"max_ms_before_phase":max,"cause":"unknown"})
        })
        .collect();
    json!({"active":active,"invalid":invalid,"full":occupied==SLOTS,"unfinished":unfinished})
}
