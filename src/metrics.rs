use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

const BOUNDS: &[u64] = &[
    5, 10, 25, 50, 100, 250, 500, 1_000, 2_000, 2_500, 5_000, 10_000, 12_000, 15_000, 17_500,
    20_000, 25_000, 30_000, 40_000, 45_000, 50_000, 60_000, 90_000, 120_000, 180_000, 300_000,
];

/// Client-reported purpose: diagnostics, and the context window size for a
/// compaction (`chat_service::context_budget_for`). Never an authorization or
/// provider-routing input.
/// Unknown or untrusted values collapse into one bounded series.
pub(crate) fn chat_request_kind(value: Option<&str>) -> &'static str {
    match value {
        Some("primary") => "primary",
        Some("title") => "title",
        Some("compaction") => "compaction",
        Some("generate") => "generate",
        Some("canary") => "canary",
        // The gateway's own improvement loop (#2333): never an agent turn,
        // and left out of what the loop measures.
        Some("audit_triage") => "audit_triage",
        Some("self_improvement") => "self_improvement",
        Some("provider_diagnose") => "provider_diagnose",
        _ => "unspecified",
    }
}

#[derive(Default)]
struct Histogram {
    // Counts for the first matching finite bucket plus the +Inf bucket.
    buckets: [u64; BOUNDS.len() + 1],
    count: u64,
    sum: u128,
}

impl Histogram {
    fn observe(&mut self, value: u64) {
        let bucket = BOUNDS
            .iter()
            .position(|bound| value <= *bound)
            .unwrap_or(BOUNDS.len());
        self.buckets[bucket] += 1;
        self.count += 1;
        self.sum += value as u128;
    }

    fn render(&self, out: &mut String, metric: &str, label: &str, key: &str) {
        self.render_labels(out, metric, &format!("{label}=\"{}\"", escape_label(key)));
    }

    fn render_labels(&self, out: &mut String, metric: &str, labels: &str) {
        let mut cumulative = 0u64;
        for (index, bound) in BOUNDS.iter().enumerate() {
            cumulative += self.buckets[index];
            let _ = writeln!(
                out,
                "{metric}_bucket{{{labels},le=\"{bound}\"}} {cumulative}"
            );
        }
        cumulative += self.buckets[BOUNDS.len()];
        let _ = writeln!(out, "{metric}_bucket{{{labels},le=\"+Inf\"}} {cumulative}");
        let _ = writeln!(out, "{metric}_sum{{{labels}}} {}", self.sum);
        let _ = writeln!(out, "{metric}_count{{{labels}}} {}", self.count);
    }
}

// Microsecond storage preserves sub-millisecond stages; exposition uses seconds.
#[derive(Default)]
struct FineHistogram {
    buckets: [u64; BOUNDS.len() + 1],
    count: u64,
    sum_us: u128,
    max_us: u64,
}
impl FineHistogram {
    fn observe(&mut self, us: u64) {
        let index = BOUNDS
            .iter()
            .position(|bound| us <= bound * 1000)
            .unwrap_or(BOUNDS.len());
        self.buckets[index] += 1;
        self.count += 1;
        self.sum_us += us as u128;
        self.max_us = self.max_us.max(us);
    }
    fn render(&self, out: &mut String, stage: &str) {
        self.render_named(
            out,
            "gateway_metaai_step_duration_seconds",
            "gateway_metaai_step_max_seconds",
            &format!("stage=\"{stage}\""),
        );
    }
    fn render_named(&self, out: &mut String, metric: &str, max_metric: &str, labels: &str) {
        let (open, sep) = if labels.is_empty() {
            ("", "")
        } else {
            (labels, ",")
        };
        let wrap = |inner: &str| {
            if inner.is_empty() {
                String::new()
            } else {
                format!("{{{inner}}}")
            }
        };
        let _ = writeln!(
            out,
            "{max_metric}{} {:.6}",
            wrap(open),
            self.max_us as f64 / 1_000_000.0
        );
        let mut cumulative = 0;
        for (index, bound) in BOUNDS.iter().enumerate() {
            cumulative += self.buckets[index];
            let _ = writeln!(
                out,
                "{metric}_bucket{{{open}{sep}le=\"{}\"}} {cumulative}",
                *bound as f64 / 1000.0
            );
        }
        cumulative += self.buckets[BOUNDS.len()];
        let _ = writeln!(
            out,
            "{metric}_bucket{{{open}{sep}le=\"+Inf\"}} {cumulative}"
        );
        let _ = writeln!(
            out,
            "{metric}_sum{} {:.6}",
            wrap(open),
            self.sum_us as f64 / 1_000_000.0
        );
        let _ = writeln!(out, "{metric}_count{} {}", wrap(open), self.count);
    }
}

#[derive(Default)]
struct MetricData {
    chatgpt_attempt_sequence: u64,
    metaai_steps: BTreeMap<&'static str, FineHistogram>,
    browser_loop_lag: BTreeMap<String, FineHistogram>,
    browser_loop_stalls: BTreeMap<String, u64>,
    render_rebuilds: BTreeMap<(String, &'static str), FineHistogram>,
    render_reuses: BTreeMap<String, u64>,
    render_styles: BTreeMap<(String, &'static str), u64>,
    render_style_fallbacks: BTreeMap<(String, &'static str), u64>,
    render_resets: BTreeMap<(String, &'static str), u64>,
    render_stylesheet_reparses: BTreeMap<String, u64>,
    requests: BTreeMap<(String, u16), u64>,
    chat_kinds: BTreeMap<(&'static str, &'static str), u64>,
    phase_ms: BTreeMap<(String, &'static str), Histogram>,
    request_ttft_ms: BTreeMap<(String, &'static str, &'static str), Histogram>,
    completion_reasons: BTreeMap<(String, &'static str), u64>,
    /// Provider-side tool calls by provider and sanitized tool name.
    provider_tool_use: BTreeMap<(String, String), u64>,
    handler_ms: BTreeMap<String, Histogram>,
    queue_ms: BTreeMap<String, Histogram>,
    page_lock_ms: BTreeMap<String, Histogram>,
    relay_import_phase_ms: BTreeMap<String, Histogram>,
    ttft_ms: BTreeMap<String, Histogram>,
    provider_work_ms: BTreeMap<String, Histogram>,
    provider_tail_ms: BTreeMap<String, Histogram>,
    chat_total_ms: BTreeMap<String, Histogram>,
    gateway_overhead_ms: BTreeMap<String, Histogram>,
    poll_tick_ms: BTreeMap<String, Histogram>,
    poll_evaluations: BTreeMap<String, u64>,
    provider_outcomes: BTreeMap<(String, String), u64>,
    provider_timeout_phases: BTreeMap<(String, String), u64>,
    browser_worker_restarts: u64,
    chat_lifecycles: BTreeMap<String, u64>,
}

/// Per-gateway metrics. Clones share counters; independent gateways remain isolated.
#[derive(Clone, Default)]
pub struct MetricsRegistry {
    data: Arc<Mutex<MetricData>>,
    pub(crate) chatgpt_receipts: crate::providers::chatgpt::attempt_diagnostics::ReceiptRegistry,
}

impl MetricsRegistry {
    pub(crate) fn record_metaai_step(&self, step: crate::metaai_timing::Step, elapsed_us: u64) {
        if let Ok(mut data) = self.data.lock() {
            data.metaai_steps
                .entry(step.label())
                .or_default()
                .observe(elapsed_us);
        }
    }

    /// Historical successful completions in this gateway process, independent
    /// of whether a page probe currently sees an input.
    pub fn has_successful_chat(&self, provider: &str) -> bool {
        self.data
            .lock()
            .ok()
            .and_then(|data| {
                data.provider_outcomes
                    .get(&(provider.to_owned(), "success".to_owned()))
                    .copied()
            })
            .unwrap_or(0)
            > 0
    }
    pub(crate) fn record_chat_request(&self, kind: Option<&str>, stream: bool) {
        if let Ok(mut data) = self.data.lock() {
            *data
                .chat_kinds
                .entry((chat_request_kind(kind), if stream { "sse" } else { "json" }))
                .or_default() += 1;
        }
    }

    pub(crate) fn record_request_first_content(
        &self,
        provider: &str,
        kind: &str,
        stream: bool,
        elapsed_ms: u64,
    ) {
        if let Ok(mut data) = self.data.lock() {
            data.request_ttft_ms
                .entry((
                    provider.to_owned(),
                    chat_request_kind(Some(kind)),
                    if stream { "sse" } else { "json" },
                ))
                .or_default()
                .observe(elapsed_ms);
        }
    }

    pub(crate) fn record_chat_phase(&self, provider: &str, phase: &'static str, elapsed_ms: u64) {
        if !matches!(
            phase,
            "pacing" | "slot" | "provider_context" | "backend_admission" | "persistence"
        ) {
            return;
        }
        if let Ok(mut data) = self.data.lock() {
            data.phase_ms
                .entry((provider.to_owned(), phase))
                .or_default()
                .observe(elapsed_ms);
        }
    }

    /// Calls a provider made to its own tools during a turn (#1984, #1872).
    /// `tool` must already be a bounded, content-free label.
    pub(crate) fn record_provider_tool_use(&self, provider: &str, tool: &str, calls: u64) {
        if let Ok(mut data) = self.data.lock() {
            *data
                .provider_tool_use
                .entry((provider.to_owned(), tool.to_owned()))
                .or_default() += calls;
        }
    }

    pub(crate) fn record_completion_reason(&self, provider: &str, explicit: bool) {
        if let Ok(mut data) = self.data.lock() {
            *data
                .completion_reasons
                .entry((
                    provider.to_owned(),
                    if explicit {
                        "explicit_signal"
                    } else {
                        "idle_grace"
                    },
                ))
                .or_default() += 1;
        }
    }

    /// Terminal outcome of one gateway chat request lifecycle, independent of
    /// per-provider attempts. Bounded vocabulary only; the request ID and
    /// idempotency key live in logs, never in labels.
    pub(crate) fn record_chat_lifecycle(&self, outcome: &str) {
        let outcome = match outcome {
            // `refused` and `delivery_unknown` end a request without an
            // answer for distinct reasons; folding them into `unclassified`
            // hid both during the 2026-12-15 OpenCode e2e.
            "success" | "error" | "busy" | "validation_error" | "dispatched_stream" | "refused"
            | "delivery_unknown" => outcome,
            _ => "unclassified",
        };
        if let Ok(mut data) = self.data.lock() {
            *data.chat_lifecycles.entry(outcome.to_owned()).or_default() += 1;
        }
    }

    pub fn record_http_request(&self, route: &str, status: u16, duration_ms: u64) {
        if let Ok(mut data) = self.data.lock() {
            *data.requests.entry((route.to_owned(), status)).or_default() += 1;
            data.handler_ms
                .entry(route.to_owned())
                .or_default()
                .observe(duration_ms);
        }
    }

    /// Record how late one browser-thread timer tick ran (microseconds).
    /// The browser thread is a single LocalSet; lag is synchronous work that
    /// blocked every provider at once. `stalled` marks ticks over the warn bound.
    pub(crate) fn record_browser_loop_lag(&self, shard: &str, lag_us: u64, stalled: bool) {
        if let Ok(mut data) = self.data.lock() {
            data.browser_loop_lag
                .entry(shard.to_owned())
                .or_default()
                .observe(lag_us);
            *data
                .browser_loop_stalls
                .entry(shard.to_owned())
                .or_default() += u64::from(stalled);
        }
    }

    /// Merge one drained render-path telemetry snapshot of a browser shard
    /// (#1918). Paths and reasons are fixed engine labels; no page content.
    pub(crate) fn record_render_telemetry(
        &self,
        shard: &str,
        telemetry: &obscura_js::render_telemetry::RenderTelemetry,
    ) {
        let Ok(mut data) = self.data.lock() else {
            return;
        };
        for (path, elapsed) in &telemetry.rebuilds {
            data.render_rebuilds
                .entry((shard.to_owned(), path))
                .or_default()
                .observe(u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX));
        }
        *data.render_reuses.entry(shard.to_owned()).or_default() += telemetry.reuses;
        *data
            .render_styles
            .entry((shard.to_owned(), "reused"))
            .or_default() += telemetry.styles_reused;
        *data
            .render_styles
            .entry((shard.to_owned(), "fresh"))
            .or_default() += telemetry.styles_fresh;
        for (reason, count) in &telemetry.style_fallbacks {
            *data
                .render_style_fallbacks
                .entry((shard.to_owned(), reason))
                .or_default() += count;
        }
        *data
            .render_stylesheet_reparses
            .entry(shard.to_owned())
            .or_default() += telemetry.stylesheet_cache_misses;
        for (reason, count) in &telemetry.render_resets {
            *data
                .render_resets
                .entry((shard.to_owned(), reason))
                .or_default() += count;
        }
    }

    /// Record one browser polling tick and the number of DOM evaluations used.
    pub fn record_browser_poll(&self, provider: &str, evaluations: u64, duration_ms: u64) {
        if let Ok(mut data) = self.data.lock() {
            data.poll_tick_ms
                .entry(provider.to_owned())
                .or_default()
                .observe(duration_ms);
            *data
                .poll_evaluations
                .entry(provider.to_owned())
                .or_default() += evaluations;
        }
    }

    /// Record the completion tail: elapsed time from the most recent emitted delta to done.
    pub fn record_browser_worker_restart(&self) {
        if let Ok(mut data) = self.data.lock() {
            data.browser_worker_restarts += 1;
        }
    }

    /// Measure the second queue after gateway admission (provider page lock).
    /// The metric contains only a registered provider name and elapsed time;
    /// record both successful lock acquisition and typed busy timeouts.
    pub fn record_provider_page_lock_wait(&self, provider: &str, wait_ms: u64) {
        if let Ok(mut data) = self.data.lock() {
            data.page_lock_ms
                .entry(provider.to_owned())
                .or_default()
                .observe(wait_ms);
        }
    }

    /// Bounded relay import phases only; no provider, cookie, URL or session labels.
    /// "queue" tracks serialization wait; "total" includes queue, persistence
    /// and activation, including rejected and busy attempts. "activation_tail"
    /// measures the extra time a timed-out browser refresh retains its gate
    /// *after* the HTTP response; it is not part of response total.
    pub fn record_relay_import_phase(&self, phase: &str, elapsed_ms: u64) {
        if !matches!(
            phase,
            "queue" | "persist" | "activate" | "total" | "activation_tail"
        ) {
            return;
        }
        if let Ok(mut data) = self.data.lock() {
            data.relay_import_phase_ms
                .entry(phase.to_owned())
                .or_default()
                .observe(elapsed_ms);
        }
    }

    /// Track only known timeout phases for registered provider attempts.
    /// No prompts, URLs, thread IDs or session data enter these labels.
    pub fn record_provider_timeout(&self, provider: &str, phase: &str) {
        if !matches!(phase, "submission" | "first_content" | "generation") {
            return;
        }
        if let Ok(mut data) = self.data.lock() {
            *data
                .provider_timeout_phases
                .entry((provider.to_owned(), phase.to_owned()))
                .or_default() += 1;
        }
    }

    pub fn record_provider_tail(&self, provider: &str, duration_ms: u64) {
        if let Ok(mut data) = self.data.lock() {
            data.provider_tail_ms
                .entry(provider.to_owned())
                .or_default()
                .observe(duration_ms);
        }
    }

    pub fn record_provider_timings(
        &self,
        provider: &str,
        outcome: &str,
        queue_ms: u64,
        ttft_ms: Option<u64>,
        provider_work_ms: u64,
        total_ms: u64,
    ) {
        if let Ok(mut data) = self.data.lock() {
            data.queue_ms
                .entry(provider.to_owned())
                .or_default()
                .observe(queue_ms);
            if let Some(ttft) = ttft_ms {
                data.ttft_ms
                    .entry(provider.to_owned())
                    .or_default()
                    .observe(ttft);
            }
            data.provider_work_ms
                .entry(provider.to_owned())
                .or_default()
                .observe(provider_work_ms);
            data.chat_total_ms
                .entry(provider.to_owned())
                .or_default()
                .observe(total_ms);
            data.gateway_overhead_ms
                .entry(provider.to_owned())
                .or_default()
                .observe(total_ms.saturating_sub(queue_ms.saturating_add(provider_work_ms)));
            *data
                .provider_outcomes
                .entry((provider.to_owned(), outcome.to_owned()))
                .or_default() += 1;
        }
    }
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Restrict metric labels to a bounded route vocabulary to avoid cardinality attacks.
pub fn normalize_route(path: &str) -> String {
    if path.starts_with("/v1/admin/providers/") && path.ends_with("/reset") {
        "/v1/admin/providers/:id/reset".to_owned()
    } else if path.starts_with("/v1/conversations/") {
        "/v1/conversations/:id".to_owned()
    } else if path.starts_with("/login/api/") {
        "/login/api/*".to_owned()
    } else if path.starts_with("/relay/v1/session/") {
        "/relay/v1/session/:provider".to_owned()
    } else if path.starts_with("/relay/approve/") {
        "/relay/approve/:id".to_owned()
    } else if matches!(
        path,
        "/relay/v1/status"
            | "/relay/v1/connect/request"
            | "/relay/v1/connect/poll"
            | "/relay/v1/pair"
            | "/relay/v1/unpair"
            | "/relay/v1/pairing-code/rotate"
    ) {
        path.to_owned()
    } else if path.starts_with("/relay/") {
        "/relay/*".to_owned()
    } else if matches!(
        path,
        "/health" | "/ready" | "/metrics" | "/v1/models" | "/v1/chat/completions" | "/login"
    ) {
        path.to_owned()
    } else {
        "/other".to_owned()
    }
}

/// Render metrics plus the current session state for each configured provider.
/// State values are emitted as a bounded one-hot gauge for dashboards.
impl MetricsRegistry {
    pub fn render_with_provider_states(&self, provider_states: &[(String, String)]) -> String {
        let Ok(data) = self.data.lock() else {
            return String::new();
        };
        let mut out = String::new();
        let _ = writeln!(out, "# TYPE gateway_metaai_step_max_seconds gauge\n# TYPE gateway_metaai_step_duration_seconds histogram");
        for (stage, histogram) in &data.metaai_steps {
            histogram.render(&mut out, stage);
        }
        let _ = writeln!(out, "# TYPE gateway_browser_loop_lag_max_seconds gauge\n# TYPE gateway_browser_loop_lag_seconds histogram");
        // One series per browser worker shard (#1912); absent until its first tick.
        for (shard, histogram) in &data.browser_loop_lag {
            histogram.render_named(
                &mut out,
                "gateway_browser_loop_lag_seconds",
                "gateway_browser_loop_lag_max_seconds",
                &format!("shard=\"{}\"", escape_label(shard)),
            );
        }
        let _ = writeln!(out, "# TYPE gateway_render_rebuild_max_seconds gauge\n# TYPE gateway_render_rebuild_seconds histogram");
        for ((shard, path), histogram) in &data.render_rebuilds {
            histogram.render_named(
                &mut out,
                "gateway_render_rebuild_seconds",
                "gateway_render_rebuild_max_seconds",
                &format!("shard=\"{}\",path=\"{path}\"", escape_label(shard)),
            );
        }
        let _ = writeln!(
            out,
            "# TYPE gateway_render_layout_reads_reused_total counter"
        );
        for (shard, count) in &data.render_reuses {
            let _ = writeln!(
                out,
                "gateway_render_layout_reads_reused_total{{shard=\"{}\"}} {count}",
                escape_label(shard)
            );
        }
        let _ = writeln!(out, "# TYPE gateway_render_styles_total counter");
        for ((shard, kind), count) in &data.render_styles {
            let _ = writeln!(
                out,
                "gateway_render_styles_total{{shard=\"{}\",kind=\"{kind}\"}} {count}",
                escape_label(shard)
            );
        }
        let _ = writeln!(out, "# TYPE gateway_render_style_fallbacks_total counter");
        for ((shard, reason), count) in &data.render_style_fallbacks {
            let _ = writeln!(
                out,
                "gateway_render_style_fallbacks_total{{shard=\"{}\",reason=\"{reason}\"}} {count}",
                escape_label(shard)
            );
        }
        let _ = writeln!(out, "# TYPE gateway_render_resets_total counter");
        for ((shard, reason), count) in &data.render_resets {
            let _ = writeln!(
                out,
                "gateway_render_resets_total{{shard=\"{}\",reason=\"{reason}\"}} {count}",
                escape_label(shard)
            );
        }
        let _ = writeln!(
            out,
            "# TYPE gateway_render_stylesheet_reparses_total counter"
        );
        for (shard, count) in &data.render_stylesheet_reparses {
            let _ = writeln!(
                out,
                "gateway_render_stylesheet_reparses_total{{shard=\"{}\"}} {count}",
                escape_label(shard)
            );
        }
        let _ = writeln!(out, "# TYPE gateway_browser_loop_stalls_total counter");
        for (shard, stalls) in &data.browser_loop_stalls {
            let _ = writeln!(
                out,
                "gateway_browser_loop_stalls_total{{shard=\"{}\"}} {stalls}",
                escape_label(shard)
            );
        }

        let _ = writeln!(out, "# TYPE gateway_http_requests_total counter");
        for ((route, status), count) in &data.requests {
            let _ = writeln!(
                out,
                "gateway_http_requests_total{{route=\"{}\",status=\"{}\"}} {count}",
                escape_label(route),
                status
            );
        }
        for (metric, values) in [
            ("gateway_http_handler_duration_ms", &data.handler_ms),
            ("gateway_provider_queue_duration_ms", &data.queue_ms),
            ("gateway_provider_page_lock_duration_ms", &data.page_lock_ms),
            ("gateway_provider_ttft_ms", &data.ttft_ms),
            ("gateway_provider_work_duration_ms", &data.provider_work_ms),
            ("gateway_provider_tail_ms", &data.provider_tail_ms),
            ("gateway_chat_total_duration_ms", &data.chat_total_ms),
            ("gateway_overhead_ms", &data.gateway_overhead_ms),
        ] {
            let _ = writeln!(out, "# TYPE {metric} histogram");
            let label = if metric == "gateway_http_handler_duration_ms" {
                "route"
            } else {
                "provider"
            };
            for (key, histogram) in values {
                histogram.render(&mut out, metric, label, key);
            }
        }
        let _ = writeln!(out, "# TYPE gateway_request_ttft_ms histogram");
        for ((provider, kind, transport), histogram) in &data.request_ttft_ms {
            histogram.render_labels(
                &mut out,
                "gateway_request_ttft_ms",
                &format!(
                    "provider=\"{}\",kind=\"{kind}\",transport=\"{transport}\"",
                    escape_label(provider)
                ),
            );
        }
        let _ = writeln!(
            out,
            "# TYPE gateway_relay_session_import_phase_ms histogram"
        );
        for (phase, histogram) in &data.relay_import_phase_ms {
            histogram.render(
                &mut out,
                "gateway_relay_session_import_phase_ms",
                "phase",
                phase,
            );
        }
        let _ = writeln!(out, "# TYPE gateway_chat_phase_duration_ms histogram");
        for ((provider, phase), histogram) in &data.phase_ms {
            histogram.render_labels(
                &mut out,
                "gateway_chat_phase_duration_ms",
                &format!("provider=\"{}\",phase=\"{phase}\"", escape_label(provider)),
            );
        }
        let _ = writeln!(out, "# TYPE gateway_chat_input_requests_total counter");
        for ((kind, transport), count) in &data.chat_kinds {
            let _ = writeln!(out, "gateway_chat_input_requests_total{{kind=\"{kind}\",transport=\"{transport}\"}} {count}");
        }
        let _ = writeln!(out, "# TYPE gateway_chat_lifecycle_total counter");
        for (outcome, count) in &data.chat_lifecycles {
            let _ = writeln!(
                out,
                "gateway_chat_lifecycle_total{{outcome=\"{outcome}\"}} {count}"
            );
        }
        let _ = writeln!(
            out,
            "# TYPE gateway_provider_completion_decisions_total counter"
        );
        for ((provider, reason), count) in &data.completion_reasons {
            let _ = writeln!(
                out,
                "gateway_provider_completion_decisions_total{{provider=\"{}\",reason=\"{reason}\"}} {count}",
                escape_label(provider)
            );
        }
        let _ = writeln!(out, "# TYPE gateway_provider_tool_use_total counter");
        for ((provider, tool), count) in &data.provider_tool_use {
            let _ = writeln!(
                out,
                "gateway_provider_tool_use_total{{provider=\"{}\",tool=\"{}\"}} {count}",
                escape_label(provider),
                escape_label(tool)
            );
        }
        let _ = writeln!(out, "# TYPE gateway_poll_tick_ms histogram");
        for (provider, histogram) in &data.poll_tick_ms {
            histogram.render(&mut out, "gateway_poll_tick_ms", "provider", provider);
        }
        let _ = writeln!(out, "# TYPE gateway_poll_evaluations_total counter");
        for (provider, count) in &data.poll_evaluations {
            let _ = writeln!(
                out,
                "gateway_poll_evaluations_total{{provider=\"{}\"}} {count}",
                escape_label(provider)
            );
        }
        let _ = writeln!(out, "# TYPE gateway_provider_requests_total counter");
        for ((provider, outcome), count) in &data.provider_outcomes {
            let _ = writeln!(
                out,
                "gateway_provider_requests_total{{provider=\"{}\",outcome=\"{}\"}} {count}",
                escape_label(provider),
                escape_label(outcome)
            );
        }
        let _ = writeln!(out, "# TYPE gateway_provider_timeout_total counter");
        for ((provider, phase), count) in &data.provider_timeout_phases {
            let _ = writeln!(
                out,
                "gateway_provider_timeout_total{{provider=\"{}\",phase=\"{}\"}} {count}",
                escape_label(provider),
                phase
            );
        }
        let _ = writeln!(out, "# TYPE gateway_browser_worker_restarts_total counter");
        let _ = writeln!(
            out,
            "gateway_browser_worker_restarts_total {}",
            data.browser_worker_restarts
        );
        let _ = writeln!(out, "# TYPE gateway_provider_session_state gauge");
        for (provider, state) in provider_states {
            for known_state in ["unknown", "ready", "needs_login", "degraded"] {
                let value = u8::from(state == known_state);
                let _ = writeln!(
                    out,
                    "gateway_provider_session_state{{provider=\"{}\",state=\"{}\"}} {value}",
                    escape_label(provider),
                    known_state
                );
            }
        }
        out
    }
}

impl MetricsRegistry {
    pub(crate) fn next_chatgpt_attempt_sequence(&self) -> Option<u64> {
        let mut d = self.data.lock().ok()?;
        let n = d.chatgpt_attempt_sequence.checked_add(1)?;
        d.chatgpt_attempt_sequence = n;
        Some(n)
    }
}

#[cfg(test)]
mod tests {
    use super::{escape_label, normalize_route, Histogram, MetricsRegistry};

    #[test]
    fn latency_buckets_resolve_metaai_long_tail_and_keep_inf_cumulative() {
        let mut histogram = Histogram::default();
        for value in [15_800, 43_100, 52_200, 350_000] {
            histogram.observe(value);
        }
        let mut text = String::new();
        histogram.render(&mut text, "latency_ms", "provider", "metaai");
        for (bound, count) in [
            ("20000", 1),
            ("45000", 2),
            ("60000", 3),
            ("300000", 3),
            ("+Inf", 4),
        ] {
            assert!(text.contains(&format!(
                "latency_ms_bucket{{provider=\"metaai\",le=\"{bound}\"}} {count}"
            )));
        }
        assert!(text.contains("latency_ms_count{provider=\"metaai\"} 4"));
        assert!(text.contains("latency_ms_sum{provider=\"metaai\"} 461100"));
    }

    #[test]
    fn chat_telemetry_has_bounded_purposes_phases_and_completion_reasons() {
        let registry = MetricsRegistry::default();
        registry.record_chat_request(Some("title"), true);
        registry.record_chat_request(Some("secret-user-id"), false);
        registry.record_chat_phase("metaai", "pacing", 5000);
        registry.record_chat_phase("metaai", "secret-session-id", 123);
        registry.record_request_first_content("metaai", "primary", true, 32000);
        registry.record_completion_reason("metaai", false);
        let text = registry.render_with_provider_states(&[]);
        assert!(
            text.contains("gateway_chat_input_requests_total{kind=\"title\",transport=\"sse\"} 1")
        );
        assert!(text.contains(
            "gateway_chat_input_requests_total{kind=\"unspecified\",transport=\"json\"} 1"
        ));
        assert!(text.contains(
            "gateway_chat_phase_duration_ms_sum{provider=\"metaai\",phase=\"pacing\"} 5000"
        ));
        assert!(text.contains("gateway_request_ttft_ms_sum{provider=\"metaai\",kind=\"primary\",transport=\"sse\"} 32000"));
        assert!(text.contains(
            "gateway_provider_completion_decisions_total{provider=\"metaai\",reason=\"idle_grace\"} 1"
        ));
        assert!(!text.contains("secret-"));
    }

    #[test]
    fn chat_lifecycle_uses_bounded_outcome_vocabulary() {
        let registry = MetricsRegistry::default();
        registry.record_chat_lifecycle("success");
        registry.record_chat_lifecycle("dispatched_stream");
        registry.record_chat_lifecycle("injected-outcome");
        registry.record_chat_lifecycle("refused");
        registry.record_chat_lifecycle("delivery_unknown");
        let text = registry.render_with_provider_states(&[]);
        assert!(text.contains("gateway_chat_lifecycle_total{outcome=\"success\"} 1"));
        assert!(text.contains("gateway_chat_lifecycle_total{outcome=\"dispatched_stream\"} 1"));
        assert!(text.contains("gateway_chat_lifecycle_total{outcome=\"unclassified\"} 1"));
        assert!(text.contains("gateway_chat_lifecycle_total{outcome=\"refused\"} 1"));
        assert!(text.contains("gateway_chat_lifecycle_total{outcome=\"delivery_unknown\"} 1"));
        assert!(!text.contains("injected-outcome"));
    }

    #[test]
    fn browser_worker_restart_metric_counts_successful_restarts() {
        let registry = MetricsRegistry::default();
        registry.record_browser_worker_restart();
        assert!(registry
            .render_with_provider_states(&[])
            .contains("gateway_browser_worker_restarts_total 1"));
    }

    #[test]
    fn browser_poll_metrics_track_evaluations_and_tick_duration() {
        let registry = MetricsRegistry::default();
        registry.record_browser_poll("poll-test", 1, 7);
        let metrics = registry.render_with_provider_states(&[]);
        assert!(metrics.contains("gateway_poll_evaluations_total{provider=\"poll-test\"} 1"));
        assert!(metrics.contains("gateway_poll_tick_ms_count{provider=\"poll-test\"} 1"));
    }

    #[test]
    fn page_lock_wait_metric_records_phase_without_prompt_or_session_labels() {
        let registry = MetricsRegistry::default();
        registry.record_provider_page_lock_wait("grok", 42);
        let metrics = registry.render_with_provider_states(&[]);
        assert!(
            metrics.contains("gateway_provider_page_lock_duration_ms_count{provider=\"grok\"} 1")
        );
        assert!(
            metrics.contains("gateway_provider_page_lock_duration_ms_sum{provider=\"grok\"} 42")
        );
    }

    #[test]
    fn relay_import_metrics_use_only_bounded_phase_labels() {
        let registry = MetricsRegistry::default();
        registry.record_relay_import_phase("queue", 8);
        registry.record_relay_import_phase("persist", 15);
        registry.record_relay_import_phase("activate", 42);
        registry.record_relay_import_phase("total", 57);
        registry.record_relay_import_phase("activation_tail", 17);
        registry.record_relay_import_phase("secret-session-id", 999);
        let metrics = registry.render_with_provider_states(&[]);
        assert!(metrics.contains("gateway_relay_session_import_phase_ms_sum{phase=\"queue\"} 8"));
        assert!(
            metrics.contains("gateway_relay_session_import_phase_ms_count{phase=\"persist\"} 1")
        );
        assert!(
            metrics.contains("gateway_relay_session_import_phase_ms_sum{phase=\"activate\"} 42")
        );
        assert!(metrics.contains("gateway_relay_session_import_phase_ms_sum{phase=\"total\"} 57"));
        assert!(metrics
            .contains("gateway_relay_session_import_phase_ms_sum{phase=\"activation_tail\"} 17"));
        assert!(!metrics.contains("secret-session-id"));
    }

    #[test]
    fn provider_timeout_metrics_distinguish_submission_first_content_and_generation() {
        let registry = MetricsRegistry::default();
        registry.record_provider_timeout("qwen", "submission");
        registry.record_provider_timeout("qwen", "first_content");
        registry.record_provider_timeout("qwen", "generation");
        registry.record_provider_timeout("qwen", "session-identifier");
        let metrics = registry.render_with_provider_states(&[]);
        assert!(metrics
            .contains("gateway_provider_timeout_total{provider=\"qwen\",phase=\"submission\"} 1"));
        assert!(metrics.contains(
            "gateway_provider_timeout_total{provider=\"qwen\",phase=\"first_content\"} 1"
        ));
        assert!(metrics
            .contains("gateway_provider_timeout_total{provider=\"qwen\",phase=\"generation\"} 1"));
        assert!(!metrics.contains("session-identifier"));
    }

    #[test]
    fn provider_completion_tail_metric_records_observations() {
        let registry = MetricsRegistry::default();
        registry.record_provider_tail("tail-test", 1_234);
        let metrics = registry.render_with_provider_states(&[]);
        assert!(metrics.contains("gateway_provider_tail_ms_count{provider=\"tail-test\"} 1"));
        assert!(metrics.contains("gateway_provider_tail_ms_sum{provider=\"tail-test\"} 1234"));
    }

    #[test]
    fn metrics_text_envelope_remains_stable_after_runtime_injection() {
        let registry = MetricsRegistry::default();
        let actual =
            registry.render_with_provider_states(&[("chatgpt".to_owned(), "ready".to_owned())]);
        let expected = concat!(
            "# TYPE gateway_metaai_step_max_seconds gauge\n",
            "# TYPE gateway_metaai_step_duration_seconds histogram\n",
            "# TYPE gateway_browser_loop_lag_max_seconds gauge\n",
            "# TYPE gateway_browser_loop_lag_seconds histogram\n",
            "# TYPE gateway_render_rebuild_max_seconds gauge\n",
            "# TYPE gateway_render_rebuild_seconds histogram\n",
            "# TYPE gateway_render_layout_reads_reused_total counter\n",
            "# TYPE gateway_render_styles_total counter\n",
            "# TYPE gateway_render_style_fallbacks_total counter\n",
            "# TYPE gateway_render_resets_total counter\n",
            "# TYPE gateway_render_stylesheet_reparses_total counter\n",
            "# TYPE gateway_browser_loop_stalls_total counter\n",
            "# TYPE gateway_http_requests_total counter\n",
            "# TYPE gateway_http_handler_duration_ms histogram\n",
            "# TYPE gateway_provider_queue_duration_ms histogram\n",
            "# TYPE gateway_provider_page_lock_duration_ms histogram\n",
            "# TYPE gateway_provider_ttft_ms histogram\n",
            "# TYPE gateway_provider_work_duration_ms histogram\n",
            "# TYPE gateway_provider_tail_ms histogram\n",
            "# TYPE gateway_chat_total_duration_ms histogram\n",
            "# TYPE gateway_overhead_ms histogram\n",
            "# TYPE gateway_request_ttft_ms histogram\n",
            "# TYPE gateway_relay_session_import_phase_ms histogram\n",
            "# TYPE gateway_chat_phase_duration_ms histogram\n",
            "# TYPE gateway_chat_input_requests_total counter\n",
            "# TYPE gateway_chat_lifecycle_total counter\n",
            "# TYPE gateway_provider_completion_decisions_total counter\n",
            "# TYPE gateway_provider_tool_use_total counter\n",
            "# TYPE gateway_poll_tick_ms histogram\n",
            "# TYPE gateway_poll_evaluations_total counter\n",
            "# TYPE gateway_provider_requests_total counter\n",
            "# TYPE gateway_provider_timeout_total counter\n",
            "# TYPE gateway_browser_worker_restarts_total counter\n",
            "gateway_browser_worker_restarts_total 0\n",
            "# TYPE gateway_provider_session_state gauge\n",
            "gateway_provider_session_state{provider=\"chatgpt\",state=\"unknown\"} 0\n",
            "gateway_provider_session_state{provider=\"chatgpt\",state=\"ready\"} 1\n",
            "gateway_provider_session_state{provider=\"chatgpt\",state=\"needs_login\"} 0\n",
            "gateway_provider_session_state{provider=\"chatgpt\",state=\"degraded\"} 0\n",
        );
        assert_eq!(actual, expected);
    }

    #[test]
    fn route_labels_have_bounded_cardinality() {
        assert_eq!(
            normalize_route("/v1/admin/providers/chatgpt/reset"),
            "/v1/admin/providers/:id/reset"
        );
        assert_eq!(
            normalize_route("/v1/conversations/secret-id"),
            "/v1/conversations/:id"
        );
        assert_eq!(
            normalize_route("/random/attacker-controlled-path"),
            "/other"
        );
    }

    #[test]
    fn relay_diagnostics_distinguish_operations_without_capabilities_or_identifiers() {
        for (path, label) in [
            ("/relay/v1/status", "/relay/v1/status"),
            ("/relay/v1/connect/poll", "/relay/v1/connect/poll"),
            (
                "/relay/v1/session/private-provider",
                "/relay/v1/session/:provider",
            ),
            ("/relay/approve/secret-capability", "/relay/approve/:id"),
            ("/relay/v1/unrecognized-secret", "/relay/*"),
            ("/relay/v1/status/secret", "/relay/*"),
        ] {
            assert_eq!(normalize_route(path), label);
        }
    }

    #[test]
    fn provider_timings_are_scoped_to_registry_instance() {
        let first = MetricsRegistry::default();
        let second = MetricsRegistry::default();
        first.record_provider_timings("chatgpt", "success", 2, Some(4), 8, 12);
        assert!(first.render_with_provider_states(&[]).contains(
            "gateway_provider_requests_total{provider=\"chatgpt\",outcome=\"success\"} 1"
        ));
        assert!(!second
            .render_with_provider_states(&[])
            .contains("gateway_provider_requests_total{provider=\"chatgpt\""));
    }

    #[test]
    fn clones_share_registry_data() {
        let first = MetricsRegistry::default();
        first.clone().record_http_request("/health", 200, 3);
        assert!(first
            .render_with_provider_states(&[])
            .contains("gateway_http_requests_total{route=\"/health\",status=\"200\"} 1"));
    }

    #[test]
    fn histogram_observes_finite_and_infinite_buckets() {
        let mut histogram = Histogram::default();
        histogram.observe(5);
        histogram.observe(20_000);
        let mut out = String::new();
        histogram.render(&mut out, "test_metric", "provider", "test");
        assert!(out.contains("le=\"5\"} 1"));
        assert!(out.contains("le=\"+Inf\"} 2"));
        assert!(out.contains("test_metric_count{provider=\"test\"} 2"));
    }

    #[test]
    fn labels_are_escaped() {
        assert_eq!(escape_label("a\\b\"c\nd"), "a\\\\b\\\"c\\nd");
    }
}

#[cfg(test)]
mod verified_chat_tests {
    use super::*;
    #[test]
    fn configured_models_or_failed_requests_do_not_establish_successful_chat() {
        let metrics = MetricsRegistry::default();
        assert!(!metrics.has_successful_chat("grok"));
        metrics.record_provider_timings("grok", "error", 0, None, 10, 10);
        assert!(!metrics.has_successful_chat("grok"));
        metrics.record_provider_timings("grok", "success", 0, Some(1), 10, 10);
        assert!(metrics.has_successful_chat("grok"));
        assert!(!metrics.has_successful_chat("mistral"));
    }
}

#[cfg(test)]
mod fine_histogram_tests {
    use super::*;
    #[test]
    fn preserves_microseconds_and_seconds_bucket_boundaries() {
        let mut histogram = FineHistogram::default();
        for value in [123, 5000, 5001, 1_200_000, 301_000_000] {
            histogram.observe(value);
        }
        let mut text = String::new();
        histogram.render(&mut text, "baseline_probe");
        assert!(text.contains("le=\"0.005\"} 2"));
        assert!(text.contains("le=\"0.01\"} 3"));
        assert!(text.contains("le=\"+Inf\"} 5"));
        assert!(text.contains("_sum{stage=\"baseline_probe\"} 302.210124"));
        assert!(text.contains("_count{stage=\"baseline_probe\"} 5"));
    }

    #[test]
    fn render_telemetry_renders_bounded_shard_path_and_reason_labels() {
        let metrics = MetricsRegistry::default();
        let mut telemetry = obscura_js::render_telemetry::RenderTelemetry {
            rebuilds: vec![("query_fast_path", std::time::Duration::from_millis(60))],
            reuses: 4,
            styles_reused: 1723,
            styles_fresh: 17,
            stylesheet_cache_misses: 1,
            ..Default::default()
        };
        telemetry.style_fallbacks.insert("stylesheet_changed", 2);
        telemetry.render_resets.insert("cssom", 3);
        metrics.record_render_telemetry("chatgpt", &telemetry);
        metrics.record_render_telemetry("chatgpt", &telemetry);
        let text = metrics.render_with_provider_states(&[]);
        assert!(text.contains(
            "gateway_render_rebuild_seconds_count{shard=\"chatgpt\",path=\"query_fast_path\"} 2\n"
        ));
        assert!(text.contains("gateway_render_rebuild_max_seconds{shard=\"chatgpt\",path=\"query_fast_path\"} 0.060000\n"));
        assert!(text.contains("gateway_render_layout_reads_reused_total{shard=\"chatgpt\"} 8\n"));
        assert!(text.contains("gateway_render_styles_total{shard=\"chatgpt\",kind=\"fresh\"} 34\n"));
        assert!(text.contains("gateway_render_style_fallbacks_total{shard=\"chatgpt\",reason=\"stylesheet_changed\"} 4\n"));
        assert!(text.contains("gateway_render_stylesheet_reparses_total{shard=\"chatgpt\"} 2\n"));
        assert!(
            text.contains("gateway_render_resets_total{shard=\"chatgpt\",reason=\"cssom\"} 6\n")
        );
    }

    #[test]
    fn browser_loop_lag_renders_unlabelled_histogram_max_and_stalls() {
        let metrics = MetricsRegistry::default();
        metrics.record_browser_loop_lag("chatgpt", 400, false);
        metrics.record_browser_loop_lag("chatgpt", 1_500_000, true);
        let text = metrics.render_with_provider_states(&[]);
        assert!(text.contains("gateway_browser_loop_lag_max_seconds{shard=\"chatgpt\"} 1.500000\n"));
        assert!(text.contains(
            "gateway_browser_loop_lag_seconds_bucket{shard=\"chatgpt\",le=\"0.005\"} 1\n"
        ));
        assert!(text
            .contains("gateway_browser_loop_lag_seconds_bucket{shard=\"chatgpt\",le=\"2\"} 2\n"));
        assert!(text.contains("gateway_browser_loop_lag_seconds_sum{shard=\"chatgpt\"} 1.500400\n"));
        assert!(text.contains("gateway_browser_loop_lag_seconds_count{shard=\"chatgpt\"} 2\n"));
        assert!(text.contains("gateway_browser_loop_stalls_total{shard=\"chatgpt\"} 1\n"));
    }
}

#[cfg(test)]
mod attempt_sequence_tests {
    use super::*;
    #[test]
    fn chatgpt_attempt_sequence_is_runtime_owned() {
        let a = MetricsRegistry::default();
        let b = a.clone();
        let c = MetricsRegistry::default();
        assert_eq!(a.next_chatgpt_attempt_sequence(), Some(1));
        assert_eq!(b.next_chatgpt_attempt_sequence(), Some(2));
        assert_eq!(c.next_chatgpt_attempt_sequence(), Some(1));
        a.data.lock().unwrap().chatgpt_attempt_sequence = u64::MAX;
        assert_eq!(a.next_chatgpt_attempt_sequence(), None);
        assert_eq!(a.next_chatgpt_attempt_sequence(), None);
        assert_eq!(a.data.lock().unwrap().chatgpt_attempt_sequence, u64::MAX);
    }
}
