# Provider inventory and acceptance baseline

As of the repository main snapshot inspected for this evidence setup:

| Provider | Adapter | Synthetic fixture | OpenCode scope | Live acceptance |
|---|---:|---:|---|---|
| ChatGPT | yes | yes | active | not established by this source review |
| Meta AI | yes | yes | active | not established by this source review |
| Claude | yes | yes | deferred | not established by this source review |
| Gemini | yes | yes | deferred | not established by this source review |
| Grok | yes | yes | deferred | not established by this source review |
| Mistral | yes | yes | deferred | not established by this source review |
| Perplexity | yes | yes | deferred | not established by this source review |
| Qwen | yes | yes | deferred | not established by this source review |
| Manus | yes | yes | deferred | not established by this source review |

"Active" describes the current OpenCode integration focus, not a live
authentication or health result. The checked-in example configuration is not
the installed runtime configuration. Use the private evidence collector to
observe actual enabled/session states and request outcomes.

## Per-provider facts to preserve

- Config enabled flag and priority (from a non-secret config review).
- Session-state gauge and successful-chat observation (from health/metrics).
- Model aliases returned by `/v1/models`.
- Request count, answered/unanswered, HTTP/outcome, attempts and failover trail.
- Attempt-level dispatch/failure/provider-error spans and partial outputs.
- JSON vs SSE, request kind, request/response byte counts, duration and TTFT
  where available.
- Conversation ID only in the private raw evidence; use opaque aliases in any
  shared report.
- Capture/persist/activate, authenticated-account proof, terminal completion,
  delivery and restart recovery as separate acceptance stages.

## Interpretation rules

Fixture CI is synthetic. Adapter diagnostics are narrower than a full
production completion and do not establish successful client delivery. Health
and readiness are point-in-time status, not a completed chat. Prometheus
histograms are aggregate and cannot reconstruct one request; request audit
records provide that correlation. Request durations are gateway request
durations, not client-render E2E latency.
