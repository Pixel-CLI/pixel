// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Decision sizes and hook delivery are different measurements. Probes can
//! overlap, so their wall time comes from stages.probe_ms in the parent.

use std::collections::BTreeMap;

use clap::ValueEnum;
use serde::Serialize;
use serde_json::{Value, json};

use crate::task_hook::TaskProvider;

#[derive(Default, Serialize)]
struct Window {
    samples: usize,
    over: usize,
    empty_over: usize,
}

#[derive(Default, Serialize)]
struct Probe {
    runs: usize,
    timeouts: usize,
    ok: usize,
    empty: usize,
    skipped: usize,
    failed: usize,
    timeout_budget_samples: usize,
    min_timeout_budget_ms: Option<u64>,
    max_ms: Option<u64>,
    bytes: u64,
}

#[derive(Default)]
pub(super) struct Decisions {
    sizes: Vec<u64>,
    timings: BTreeMap<&'static str, Vec<u64>>,
    missing: usize,
    empty: usize,
    no_answer: usize,
    windows: BTreeMap<u64, Window>,
    probes: BTreeMap<&'static str, Probe>,
}

impl Decisions {
    pub(super) fn observe(&mut self, line: &Value, elapsed: u64, names: &[&'static str]) {
        let bytes = line["bytes"].as_u64();
        match bytes {
            None => self.missing += 1,
            Some(0) => self.empty += 1,
            Some(n) => self.sizes.push(n),
        }
        if let Some(deadline) = line["deadline_ms"].as_u64() {
            let w = self.windows.entry(deadline).or_default();
            w.samples += 1;
            if elapsed > deadline {
                w.over += 1;
                w.empty_over += usize::from(bytes == Some(0));
            }
        }
        // A missing reply also covers transport failures. Never infer a timeout from text.
        if matches!(
            line["reason"].as_str(),
            Some(
                "relevance: the daemon did not answer within the window"
                    | "relevance: no daemon answered within the window"
                    | "relevance: no answer before the deadline"
            )
        ) {
            self.no_answer += 1;
        }
        let stages = &line["stages"];
        for key in [
            "search_ms",
            "rank_ms",
            "render_ms",
            "probe_ms",
            "relevance_ms",
            "meaning_ms",
            "judge_ms",
            "word_leads_ms",
            "pre_probe_ms",
            "probe_remaining_ms",
        ] {
            if let Some(ms) = stages[key].as_u64() {
                self.timings.entry(key).or_default().push(ms);
            }
        }
        for run in line["probes"].as_array().into_iter().flatten() {
            let name = names
                .iter()
                .copied()
                .find(|&n| run["name"] == n)
                .unwrap_or("other");
            let probe = self.probes.entry(name).or_default();
            probe.runs += 1;
            match run["outcome"].as_str() {
                Some("timeout") => {
                    probe.timeouts += 1;
                    if let Some(ms) = stages["probe_remaining_ms"].as_u64() {
                        probe.timeout_budget_samples += 1;
                        probe.min_timeout_budget_ms =
                            Some(probe.min_timeout_budget_ms.map_or(ms, |min| min.min(ms)));
                    }
                }
                Some("empty") => probe.empty += 1,
                Some("ok") => probe.ok += 1,
                Some("skipped") => probe.skipped += 1,
                Some("failed") => probe.failed += 1,
                _ => {}
            }
            probe.max_ms = probe.max_ms.max(run["ms"].as_u64());
            probe.bytes = probe
                .bytes
                .saturating_add(run["bytes"].as_u64().unwrap_or_default());
        }
    }

    pub(super) fn finish(mut self) -> Value {
        let timings: BTreeMap<_, _> = self
            .timings
            .into_iter()
            .map(|(key, mut values)| {
                values.sort_unstable();
                let n = values.len();
                let at = |percent: usize| values[(n * percent).div_ceil(100) - 1];
                (
                    key,
                    json!({"samples":n,"p50":at(50),"p95":at(95),"max":values.last()}),
                )
            })
            .collect();
        self.sizes.sort_unstable();
        let n = self.sizes.len();
        let rank = |percent: usize| {
            (n * percent)
                .div_ceil(100)
                .checked_sub(1)
                .map(|i| self.sizes[i])
        };
        json!({
            "empty":self.empty,"missing_bytes":self.missing,"relevance_no_answer":self.no_answer,
            "windows_ms":self.windows,"probes":self.probes,"timings":timings,
            "payload_bytes":{"count":n,"p50":rank(50),"p95":rank(95),"max":self.sizes.last(),
                "total":self.sizes.iter().copied().fold(0u64,u64::saturating_add),
                "over_2_kib":self.sizes.iter().filter(|&&b|b>2048).count()}
        })
    }
}

#[derive(Default, Serialize)]
pub(super) struct Hooks {
    prompts: usize,
    nonempty_prompts: usize,
    parts: usize,
    late_parts: usize,
    printed_bytes: u64,
    max_session_bytes: Option<u64>,
    // Used only for aggregation. Never serialize a host or session identifier.
    #[serde(skip)]
    sessions: BTreeMap<String, u64>,
    closed_turns: usize,
    briefed_turns: usize,
    zero_call_briefed: usize,
    calls: u64,
}

pub(super) fn hook(hosts: &mut BTreeMap<&'static str, Hooks>, line: &Value) -> Option<()> {
    let kind = line["t"].as_str()?;
    if !matches!(kind, "prompt" | "part" | "turn") {
        return Some(());
    }
    let provider = TaskProvider::value_variants()
        .iter()
        .map(|p| p.as_str())
        .find(|&p| line["provider"] == p)
        .unwrap_or("other");
    let h = hosts.entry(provider).or_default();
    match kind {
        "prompt" => {
            let bytes = line["bytes"].as_u64()?;
            h.prompts += 1;
            h.nonempty_prompts += usize::from(bytes > 0);
        }
        "part" => {
            let bytes = line["bytes"].as_u64()?;
            h.parts += 1;
            h.late_parts += usize::from(line["late"] == true);
            h.printed_bytes = h.printed_bytes.saturating_add(bytes);
            if let Some(id) = line["session"].as_str().filter(|s| !s.is_empty()) {
                let total = h.sessions.entry(id.to_owned()).or_default();
                *total = total.saturating_add(bytes);
                h.max_session_bytes = h.max_session_bytes.max(Some(*total));
            }
        }
        _ => {
            let calls = line["calls"].as_u64()?;
            h.closed_turns += 1;
            h.calls = h.calls.saturating_add(calls);
            if line["briefed"] == true {
                h.briefed_turns += 1;
                h.zero_call_briefed += usize::from(calls == 0);
            }
        }
    }
    Some(())
}
