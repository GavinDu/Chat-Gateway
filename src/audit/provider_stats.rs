//! Per-provider performance from the audit spans, for the provider status
//! API. Content-free: counts, failure labels and timings only.
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};

/// Reported windows; `average` covers everything the audit still retains.
pub(crate) const WINDOWS: [(&str, i64); 3] = [
    ("last_10m", 10 * 60_000),
    ("last_1h", 60 * 60_000),
    ("last_1d", 24 * 60 * 60_000),
];

/// Failures at this stage mean the provider was skipped (busy, capped,
/// not eligible), not tried.
const SKIP_STAGE: &str = "candidate_admission";
/// Telemetry findings this recent are reported with the provider.
const FINDING_WINDOW_MS: i64 = 24 * 60 * 60_000;

#[derive(Default)]
struct Window {
    attempts: u64,
    succeeded: u64,
    failed: u64,
    skipped: u64,
    failures: BTreeMap<String, u64>,
    total_ms: Vec<i64>,
    first_output_ms: Vec<i64>,
    first_at_ms: Option<i64>,
}

#[derive(Default)]
struct Provider {
    windows: Vec<Window>,
    last_success_ms: Option<i64>,
    last_failure: Option<(i64, String, String, String)>,
}

fn percentile(sorted: &[i64], p: f64) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted.get(rank).copied()
}

fn timing(mut values: Vec<i64>) -> Value {
    values.sort_unstable();
    let mean = (!values.is_empty())
        .then(|| values.iter().map(|v| *v as f64).sum::<f64>() / values.len() as f64);
    json!({
        "samples": values.len(),
        "mean": mean.map(|m| m.round() as i64),
        "p50": percentile(&values, 0.5),
        "p95": percentile(&values, 0.95),
    })
}

impl Window {
    fn report(self, now_ms: i64, span_ms: Option<i64>) -> Value {
        let decided = self.succeeded + self.failed;
        let mut body = json!({
            "attempts": self.attempts,
            "succeeded": self.succeeded,
            "failed": self.failed,
            "skipped": self.skipped,
            "success_rate": (decided > 0).then(|| (self.succeeded as f64 / decided as f64 * 1000.0).round() / 1000.0),
            "failures_by_reason": self.failures,
            "total_ms": timing(self.total_ms),
            "first_output_ms": timing(self.first_output_ms),
        });
        if span_ms.is_none() {
            // The all-retained window: say how much history it covers.
            let days = self
                .first_at_ms
                .map(|first| ((now_ms - first).max(60_000)) as f64 / 86_400_000.0);
            body["since_ms"] = json!(self.first_at_ms);
            body["days"] = json!(days.map(|d| (d * 100.0).round() / 100.0));
            body["attempts_per_day"] =
                json!(days.map(|d| (self.attempts as f64 / d * 10.0).round() / 10.0));
        }
        body
    }
}

/// Performance per provider: each of [`WINDOWS`] plus `average`, the last
/// failure and the last success.
pub(crate) fn provider_stats(
    connection: &Connection,
    now_ms: i64,
) -> rusqlite::Result<BTreeMap<String, Value>> {
    let mut statement = connection.prepare(
        // Dispatch and response spans hold the prompt and the reply; only
        // their time is used here, so their attributes are never parsed
        // (parsing them made the status call take about 0.5 s).
        "SELECT provider, name, at_ms, json_extract(a, '$.stage'), \
         json_extract(a, '$.reason'), json_extract(a, '$.outcome'), \
         json_extract(a, '$.observed_terminal'), json_extract(a, '$.elapsed_ms'), \
         json_extract(a, '$.first_observed_ms'), request_id \
         FROM (SELECT provider, name, at_ms, request_id, seq, \
          CASE WHEN name IN ('attempt_dispatched', 'attempt_response') THEN '{}' \
          ELSE attrs END AS a \
          FROM spans WHERE provider IS NOT NULL AND name IN \
          ('attempt_dispatched', 'attempt_response', 'attempt_failed', 'reducer_finished'))",
    )?;
    let mut rows = statement.query(params![])?;
    let mut providers: BTreeMap<String, Provider> = BTreeMap::new();
    // The latest dispatch time per (request, provider). Spans are stored in
    // the order they happen, so a dispatch is read before its outcomes; no
    // ORDER BY (an index-order scan made the status call about 0.5 s).
    let mut dispatches: HashMap<(String, String), i64> = HashMap::new();
    while let Some(row) = rows.next()? {
        let provider: String = row.get(0)?;
        let name: String = row.get(1)?;
        let at_ms: i64 = row.get(2)?;
        let stage: Option<String> = row.get(3)?;
        let reason: Option<String> = row.get(4)?;
        let outcome: Option<String> = row.get(5)?;
        let terminal: Option<String> = row.get(6)?;
        let elapsed: Option<i64> = row.get(7)?;
        let first: Option<i64> = row.get(8)?;
        // Windows count an outcome and its timings at its attempt's dispatch
        // time, so an attempt that crosses a window edge is either wholly in
        // the window or wholly out of it (#2174). Admission skips have no
        // dispatch and keep their own time.
        let key = (row.get::<_, String>(9)?, provider.clone());
        let dispatched_ms = if name == "attempt_dispatched" {
            dispatches.insert(key, at_ms);
            at_ms
        } else {
            dispatches.get(&key).copied().unwrap_or(at_ms)
        };
        let entry = providers.entry(provider).or_insert_with(|| Provider {
            windows: (0..=WINDOWS.len()).map(|_| Window::default()).collect(),
            ..Provider::default()
        });
        match name.as_str() {
            "attempt_response" => {
                entry.last_success_ms = entry.last_success_ms.max(Some(at_ms));
            }
            "attempt_failed"
                if stage.as_deref() != Some(SKIP_STAGE)
                    && entry.last_failure.as_ref().is_none_or(|f| f.0 < at_ms) =>
            {
                entry.last_failure = Some((
                    at_ms,
                    stage.clone().unwrap_or_default(),
                    reason.clone().unwrap_or_default(),
                    outcome.clone().unwrap_or_default(),
                ));
            }
            _ => {}
        }
        let skipped = name == "attempt_failed" && stage.as_deref() == Some(SKIP_STAGE);
        let age = now_ms - if skipped { at_ms } else { dispatched_ms };
        for (index, window) in entry.windows.iter_mut().enumerate() {
            if WINDOWS.get(index).is_some_and(|(_, span)| age > *span) {
                continue;
            }
            match name.as_str() {
                "attempt_dispatched" => {
                    window.attempts += 1;
                    window.first_at_ms = Some(window.first_at_ms.map_or(at_ms, |f| f.min(at_ms)));
                }
                "attempt_response" => window.succeeded += 1,
                "attempt_failed" if stage.as_deref() == Some(SKIP_STAGE) => window.skipped += 1,
                "attempt_failed" => {
                    window.failed += 1;
                    *window
                        .failures
                        .entry(reason.clone().unwrap_or_else(|| "unclassified".into()))
                        .or_default() += 1;
                }
                "reducer_finished" if terminal.as_deref() == Some("Done") => {
                    window.total_ms.extend(elapsed);
                    window.first_output_ms.extend(first);
                }
                _ => {}
            }
        }
    }
    Ok(providers
        .into_iter()
        .map(|(name, provider)| {
            let mut windows = Map::new();
            for (index, window) in provider.windows.into_iter().enumerate() {
                let key = WINDOWS.get(index).map_or("average", |(key, _)| key);
                let span = WINDOWS.get(index).map(|(_, span)| *span);
                windows.insert(key.to_owned(), window.report(now_ms, span));
            }
            let body = json!({
                "windows": windows,
                "last_success_at_ms": provider.last_success_ms,
                "last_failure": provider.last_failure.map(|(at, stage, reason, outcome)| json!({
                    "at_ms": at,
                    "stage": stage,
                    "reason": reason,
                    "outcome": outcome,
                })),
            });
            (name, body)
        })
        .collect())
}

/// Telemetry findings about each provider seen in the last day, newest
/// first: their sanitized signature, count and last time.
pub(crate) fn recent_findings(
    connection: &Connection,
    now_ms: i64,
) -> rusqlite::Result<BTreeMap<String, Vec<Value>>> {
    let mut statement = connection.prepare(
        "SELECT json_extract(signature, '$.provider'), signature, occurrences, last_seen_ms \
         FROM findings WHERE last_seen_ms >= ?1 \
         AND json_extract(signature, '$.provider') IS NOT NULL ORDER BY last_seen_ms DESC",
    )?;
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let rows = statement.query_map(params![now_ms - FINDING_WINDOW_MS], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    for row in rows {
        let (provider, signature, occurrences, last_seen) = row?;
        let list = out.entry(provider).or_default();
        if list.len() < 3 {
            list.push(json!({
                "signature": serde_json::from_str::<Value>(&signature).unwrap_or(Value::Null),
                "occurrences": occurrences,
                "last_seen_ms": last_seen,
            }));
        }
    }
    Ok(out)
}

/// Conversation scorecard windows (product review 2026-12-27).
pub(crate) const SCORECARD_WINDOWS: [(&str, i64); 3] = [
    ("last_1h", 60 * 60_000),
    ("last_1d", 24 * 60 * 60_000),
    ("last_7d", 7 * 24 * 60 * 60_000),
];

/// How one conversation request ended, for the scorecard. Client-side
/// endings, refusals and invalid requests are reported but left out of the
/// denominator: they are not gateway or provider failures.
pub(crate) fn conversation_class(status: &str, outcome: Option<&str>) -> &'static str {
    match (status, outcome) {
        ("client_disconnected", _) => "client_disconnected",
        ("abandoned", _) => "gateway_abandoned",
        ("stream_error", _) => "failed",
        (_, Some("success")) => "answered",
        (_, Some("refused")) => "refused",
        (_, Some("validation_error")) => "invalid_request",
        (_, Some("delivery_unknown")) => "delivery_unknown",
        _ => "failed",
    }
}

/// Classes that count against the gateway in `answered_per_100`.
const SCORED_CLASSES: [&str; 4] = [
    "answered",
    "delivery_unknown",
    "failed",
    "gateway_abandoned",
];

/// Answered conversations per 100 scored conversation requests (agent and
/// unlabelled chat requests; compaction, triage and summaries excluded).
/// Content-free: classes and counts only. "Answered" is the gateway's view
/// (a provider answer was delivered), not proof that the client's task
/// succeeded.
pub(crate) fn scorecard(connection: &Connection, now_ms: i64) -> rusqlite::Result<Value> {
    let oldest = now_ms - SCORECARD_WINDOWS[SCORECARD_WINDOWS.len() - 1].1;
    let mut statement = connection.prepare(
        "SELECT started_at_ms, status, outcome, \
         (SELECT COUNT(*) FROM spans WHERE spans.request_id = requests.request_id \
          AND spans.name = 'attempt_dispatched') FROM requests \
         WHERE path = '/v1/chat/completions' AND started_at_ms >= ?1 \
         AND status != 'in_flight' \
         AND COALESCE(request_kind, 'unspecified') IN ('primary', 'unspecified')",
    )?;
    let mut windows: Vec<(BTreeMap<&'static str, u64>, u64)> =
        vec![(BTreeMap::new(), 0); SCORECARD_WINDOWS.len()];
    let mut rows = statement.query(params![oldest])?;
    while let Some(row) = rows.next()? {
        let started: i64 = row.get(0)?;
        let status: String = row.get(1)?;
        let outcome: Option<String> = row.get(2)?;
        // Attempts actually sent to a provider; the `attempts` column also
        // counts candidates skipped at admission (cooling down, capped).
        let dispatched: i64 = row.get(3)?;
        let class = conversation_class(&status, outcome.as_deref());
        for ((_, span), (counts, first_attempt)) in SCORECARD_WINDOWS.iter().zip(windows.iter_mut())
        {
            if started >= now_ms - span {
                *counts.entry(class).or_default() += 1;
                if class == "answered" && dispatched <= 1 {
                    *first_attempt += 1;
                }
            }
        }
    }
    let mut out = Map::new();
    for ((name, _), (counts, first_attempt)) in SCORECARD_WINDOWS.iter().zip(windows) {
        let scored: u64 = SCORED_CLASSES
            .iter()
            .map(|class| counts.get(class).copied().unwrap_or(0))
            .sum();
        let answered = counts.get("answered").copied().unwrap_or(0);
        let per_100 = |value: u64| {
            (scored > 0).then(|| (value as f64 * 1000.0 / scored as f64).round() / 10.0)
        };
        out.insert(
            (*name).to_owned(),
            json!({
                "scored": scored,
                "answered_per_100": per_100(answered),
                "answered_first_attempt_per_100": per_100(first_attempt),
                "delivery_unknown_per_100": per_100(counts.get("delivery_unknown").copied().unwrap_or(0)),
                "classes": counts,
            }),
        );
    }
    Ok(json!({
        "windows": out,
        "scored_classes": SCORED_CLASSES,
        "definition": "answered_per_100 = answered / (answered + delivery_unknown + failed + gateway_abandoned) * 100 over primary and unlabelled chat requests; client_disconnected, refused and invalid_request are reported but not scored. Answered means a provider answer was delivered, not that the client's task succeeded.",
    }))
}

/// Window for capability evidence (product review 2026-12-27).
pub(crate) const CAPABILITY_WINDOW_MS: i64 = 24 * 60 * 60_000;
/// Fewer observations than this leave a capability `unknown`.
pub(crate) const CAPABILITY_MIN_SAMPLES: u64 = 5;
/// Share of good observations at or above which a capability is `verified`.
pub(crate) const CAPABILITY_VERIFIED_RATE: f64 = 0.8;

/// Evidence-derived status of one capability: `unknown` without enough
/// observations, `verified` when most of them were good, else `degraded`.
pub(crate) fn capability_status(samples: u64, good: u64) -> &'static str {
    if samples < CAPABILITY_MIN_SAMPLES {
        "unknown"
    } else if good as f64 / samples as f64 >= CAPABILITY_VERIFIED_RATE {
        "verified"
    } else {
        "degraded"
    }
}

/// Client-tool answers per provider in the capability window: (answers that
/// called the client's tools, all tool-enabled answers). Content-free.
pub(crate) fn tool_reply_counts(
    connection: &Connection,
    now_ms: i64,
) -> rusqlite::Result<BTreeMap<String, (u64, u64)>> {
    let mut statement = connection.prepare(
        "SELECT provider, json_extract(attrs, '$.outcome') FROM spans \
         WHERE name = 'tool_reply' AND provider IS NOT NULL AND at_ms >= ?1",
    )?;
    let mut out: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut rows = statement.query(params![now_ms - CAPABILITY_WINDOW_MS])?;
    while let Some(row) = rows.next()? {
        let provider: String = row.get(0)?;
        let outcome: Option<String> = row.get(1)?;
        let entry = out.entry(provider).or_default();
        entry.1 += 1;
        if outcome.as_deref() == Some("calls") {
            entry.0 += 1;
        }
    }
    Ok(out)
}
