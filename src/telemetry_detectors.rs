//! Telemetry detectors (#1971, phase 2): rules over the gateway's own
//! `/metrics` text that raise content-free `telemetry` findings.
//!
//! Each evaluation compares the current snapshot with the one taken one
//! window earlier, so a condition that persists counts once per window. The
//! rules read only metric names, fixed label values and numbers.
use serde_json::{json, Value};
use std::collections::HashMap;

/// Evaluation window: the detector compares snapshots this far apart.
pub(crate) const WINDOW_SECS: u64 = 300;

/// Minimum closed requests in a window before the unanswered rate is judged.
const MIN_CLOSED_FOR_RATE: f64 = 3.0;
/// Unanswered share of closed requests that raises a finding.
const UNANSWERED_RATE: f64 = 0.5;
/// Provider timeouts per window that raise a finding.
const TIMEOUTS_PER_WINDOW: f64 = 2.0;
/// Browser event-loop stalls per shard per window that raise a finding.
const STALLS_PER_WINDOW: f64 = 3.0;

/// One metric series: name, labels and value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Series {
    pub(crate) name: String,
    pub(crate) labels: Vec<(String, String)>,
    pub(crate) value: f64,
}

impl Series {
    fn label(&self, key: &str) -> Option<&str> {
        self.labels
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn key(&self) -> String {
        let labels: Vec<String> = self
            .labels
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        format!("{}{{{}}}", self.name, labels.join(","))
    }
}

/// Parsed `/metrics` text, keyed by series.
#[derive(Debug, Default, Clone)]
pub(crate) struct Snapshot {
    series: HashMap<String, Series>,
}

impl Snapshot {
    /// Parse Prometheus text exposition. Comment and malformed lines are
    /// skipped; label values are the gateway's own fixed tokens.
    pub(crate) fn parse(text: &str) -> Self {
        let mut series = HashMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((head, value)) = line.rsplit_once(' ') else {
                continue;
            };
            let Ok(value) = value.parse::<f64>() else {
                continue;
            };
            let (name, labels) = match head.split_once('{') {
                Some((name, rest)) => {
                    let Some(body) = rest.strip_suffix('}') else {
                        continue;
                    };
                    let labels = body
                        .split(',')
                        .filter(|pair| !pair.is_empty())
                        .filter_map(|pair| {
                            let (key, value) = pair.split_once('=')?;
                            Some((key.to_owned(), value.trim_matches('"').to_owned()))
                        })
                        .collect();
                    (name.to_owned(), labels)
                }
                None => (head.to_owned(), Vec::new()),
            };
            let entry = Series {
                name,
                labels,
                value,
            };
            series.insert(entry.key(), entry);
        }
        Self { series }
    }

    fn named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Series> + 'a {
        self.series
            .values()
            .filter(move |series| series.name == name)
    }

    /// Increase of a counter series since `earlier` (never negative).
    fn delta(&self, earlier: &Snapshot, series: &Series) -> f64 {
        let before = earlier
            .series
            .get(&series.key())
            .map_or(0.0, |series| series.value);
        (series.value - before).max(0.0)
    }

    fn total_delta(&self, earlier: &Snapshot, name: &str) -> f64 {
        self.named(name)
            .map(|series| self.delta(earlier, series))
            .sum()
    }
}

/// A raised telemetry finding: content-free signature and numeric detail.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Alert {
    pub(crate) signature: Value,
    pub(crate) detail: Value,
}

fn alert(signature: Value, value: f64, threshold: f64) -> Alert {
    Alert {
        signature,
        detail: json!({ "window_s": WINDOW_SECS, "value": value, "threshold": threshold }),
    }
}

/// Evaluate every rule on the change from `earlier` to `now`.
pub(crate) fn evaluate(earlier: &Snapshot, now: &Snapshot) -> Vec<Alert> {
    let mut alerts = Vec::new();

    // Audit evidence lost to a full writer queue.
    let dropped = now.total_delta(earlier, "gateway_audit_events_dropped_total");
    if dropped > 0.0 {
        alerts.push(alert(
            json!({ "detector": "audit_events_dropped" }),
            dropped,
            0.0,
        ));
    }

    // Most closed requests in the window got no answer.
    let mut closed = 0.0;
    let mut unanswered = 0.0;
    for series in now.named("gateway_audit_requests_closed_total") {
        let delta = now.delta(earlier, series);
        if series.label("status") == Some("unanswered") {
            unanswered += delta;
        } else {
            closed += delta;
        }
    }
    if closed >= MIN_CLOSED_FOR_RATE && unanswered / closed >= UNANSWERED_RATE {
        alerts.push(alert(
            json!({ "detector": "unanswered_rate" }),
            unanswered / closed,
            UNANSWERED_RATE,
        ));
    }

    // Repeated provider timeouts.
    let mut timeouts: HashMap<String, f64> = HashMap::new();
    for series in now.named("gateway_provider_timeout_total") {
        let provider = series.label("provider").unwrap_or("unknown").to_owned();
        *timeouts.entry(provider).or_default() += now.delta(earlier, series);
    }
    for (provider, count) in timeouts {
        if count >= TIMEOUTS_PER_WINDOW {
            alerts.push(alert(
                json!({ "detector": "provider_timeouts", "provider": provider }),
                count,
                TIMEOUTS_PER_WINDOW,
            ));
        }
    }

    // Browser event loop stalls (page work blocking a shard).
    for series in now.named("gateway_browser_loop_stalls_total") {
        let stalls = now.delta(earlier, series);
        if stalls >= STALLS_PER_WINDOW {
            alerts.push(alert(
                json!({
                    "detector": "browser_loop_stalls",
                    "shard": series.label("shard").unwrap_or("unknown"),
                }),
                stalls,
                STALLS_PER_WINDOW,
            ));
        }
    }

    // A provider ran its own tools (code execution, connectors) during a
    // turn: actions outside the gateway's view (#1984, #1872).
    for series in now.named("gateway_provider_tool_use_total") {
        let calls = now.delta(earlier, series);
        if calls > 0.0 {
            alerts.push(alert(
                json!({
                    "detector": "provider_tool_use",
                    "provider": series.label("provider").unwrap_or("unknown"),
                    "tool": series.label("tool").unwrap_or("other"),
                }),
                calls,
                0.0,
            ));
        }
    }

    // A browser worker crashed and was replaced.
    let restarts = now.total_delta(earlier, "gateway_browser_worker_restarts_total");
    if restarts > 0.0 {
        alerts.push(alert(
            json!({ "detector": "browser_worker_restarts" }),
            restarts,
            0.0,
        ));
    }

    // An enabled provider's session is not usable. `unknown` is a provider
    // that was never probed (disabled), so it is not a problem.
    for series in now.named("gateway_provider_session_state") {
        let state = series.label("state").unwrap_or_default();
        if series.value >= 1.0 && matches!(state, "needs_login" | "degraded") {
            alerts.push(alert(
                json!({
                    "detector": "provider_session_unusable",
                    "provider": series.label("provider").unwrap_or("unknown"),
                    "state": state,
                }),
                series.value,
                1.0,
            ));
        }
    }

    alerts.sort_by_key(|alert| alert.signature.to_string());
    alerts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(text: &str) -> Snapshot {
        Snapshot::parse(text)
    }

    #[test]
    fn parsing_reads_names_labels_and_values() {
        let parsed =
            snapshot("# TYPE x counter\nx{a=\"1\",b=\"two\"} 3\ny 4.5\nbroken line\nz{a=\"1\" 2\n");
        let x = parsed.named("x").next().unwrap();
        assert_eq!(x.label("b"), Some("two"));
        assert_eq!(x.value, 3.0);
        assert_eq!(parsed.named("y").next().unwrap().value, 4.5);
        assert_eq!(parsed.named("z").count(), 0);
    }

    #[test]
    fn quiet_windows_raise_nothing() {
        let text = "gateway_audit_events_dropped_total 4\n\
            gateway_audit_requests_closed_total{status=\"completed\"} 10\n\
            gateway_audit_requests_closed_total{status=\"unanswered\"} 9\n\
            gateway_provider_session_state{provider=\"qwen\",state=\"unknown\"} 1\n\
            gateway_provider_session_state{provider=\"chatgpt\",state=\"ready\"} 1\n";
        // Counters that did not move since the previous window are history.
        assert!(evaluate(&snapshot(text), &snapshot(text)).is_empty());
    }

    #[test]
    fn each_rule_fires_on_its_own_condition() {
        let earlier = snapshot(
            "gateway_audit_events_dropped_total 0\n\
             gateway_audit_requests_closed_total{status=\"completed\"} 10\n\
             gateway_audit_requests_closed_total{status=\"unanswered\"} 1\n\
             gateway_provider_timeout_total{provider=\"chatgpt\",phase=\"first_event\"} 1\n\
             gateway_browser_loop_stalls_total{shard=\"chatgpt\"} 6\n\
             gateway_browser_loop_stalls_total{shard=\"shared\"} 0\n\
             gateway_browser_worker_restarts_total 0\n",
        );
        let now = snapshot(
            "gateway_audit_events_dropped_total 2\n\
             gateway_audit_requests_closed_total{status=\"completed\"} 14\n\
             gateway_audit_requests_closed_total{status=\"unanswered\"} 3\n\
             gateway_provider_timeout_total{provider=\"chatgpt\",phase=\"first_event\"} 2\n\
             gateway_provider_timeout_total{provider=\"chatgpt\",phase=\"completion\"} 1\n\
             gateway_browser_loop_stalls_total{shard=\"chatgpt\"} 9\n\
             gateway_browser_loop_stalls_total{shard=\"shared\"} 2\n\
             gateway_browser_worker_restarts_total 1\n\
             gateway_provider_tool_use_total{provider=\"chatgpt\",tool=\"functions.exec\"} 4\n\
             gateway_provider_session_state{provider=\"metaai\",state=\"needs_login\"} 1\n\
             gateway_provider_session_state{provider=\"metaai\",state=\"ready\"} 0\n",
        );
        let detectors: Vec<String> = evaluate(&earlier, &now)
            .iter()
            .map(|alert| alert.signature.to_string())
            .collect();
        assert_eq!(
            detectors,
            vec![
                r#"{"detector":"audit_events_dropped"}"#,
                r#"{"detector":"browser_loop_stalls","shard":"chatgpt"}"#,
                r#"{"detector":"browser_worker_restarts"}"#,
                r#"{"detector":"provider_session_unusable","provider":"metaai","state":"needs_login"}"#,
                r#"{"detector":"provider_timeouts","provider":"chatgpt"}"#,
                r#"{"detector":"provider_tool_use","provider":"chatgpt","tool":"functions.exec"}"#,
                r#"{"detector":"unanswered_rate"}"#,
            ]
        );
        let rate = evaluate(&earlier, &now)
            .into_iter()
            .find(|alert| alert.signature["detector"] == "unanswered_rate")
            .unwrap();
        assert_eq!(rate.detail["value"], json!(0.5));
        assert_eq!(rate.detail["window_s"], json!(WINDOW_SECS));
    }

    #[test]
    fn unanswered_rate_needs_enough_traffic() {
        let earlier = snapshot("gateway_audit_requests_closed_total{status=\"completed\"} 0\n");
        let now = snapshot(
            "gateway_audit_requests_closed_total{status=\"completed\"} 2\n\
             gateway_audit_requests_closed_total{status=\"unanswered\"} 2\n",
        );
        assert!(evaluate(&earlier, &now).is_empty());
    }
}
