# E2E evidence index

Evidence inventory reviewed against `main` at `6a5a2961b669cfd1ab5915eaac63c5ed87a525ec` (2026-12-13).

This index is a navigation aid, not a new test result. The case directories are historical captures; their build SHAs and timestamps govern what they prove. They do not establish current provider health.

## Active investigation scope

The repository's operational focus helper targets **ChatGPT** and **Meta AI**. The other supported adapters remain in the codebase but are not part of this focused investigation. Do not infer a local enabled/routable state from `config.example.yaml`; record it from the actual run's redacted `health.json`.

## Existing case inventory

| Case | Main evidence | Current interpretation |
| --- | --- | --- |
| [2026-12-08 Meta AI long-task stall](cases/2026-12-08-metaai-stall-long-task/) | health, metrics, request log, attempt timeline | Repeated partial output followed by provider silence; gateway idle cutoff ended attempts. |
| [2026-12-09 lifecycle/idempotency](cases/2026-12-09-lifecycle-idempotency-live/) | health, metrics, request log, JSON/SSE headers and bodies | Request ID and idempotency-key correlation, invalid-key handling, and provider failover. Synthetic request/response bodies are retained. |
| [2026-12-09 OpenCode header timeout](cases/2026-12-09-opencode-header-timeout-hold/) | health, metrics, request log, observations | Long pool holds and provider stalls explain client header timeout. User workload content is not retained. |
| [2026-12-09 partial timeout/no failover](cases/2026-12-09-opencode-partial-timeout-no-failover/) | before/after health and metrics, request log, pinned/auto JSON responses | Synthetic probes show both focused providers can serve; long-prompt failures are workload-dependent. |
| [2026-12-09 auto serving identity](cases/2026-12-09-pool-auto-serving-identity/) | observations | Confirms auto selection and serving-provider identity in the recorded run. |
| [2026-12-09 pool escalation](cases/2026-12-09-pool-escalation-live/) | health, metrics, request log, synthetic JSON response | Captures round-robin admission, cooldown escalation, failover, and prompt-shape failures. |
| [2026-12-09 timeout headroom](cases/2026-12-09-timeout-headroom/) | health, metrics, raw SSE and timing, new observations | HTTP 200/72.18s ends in a Meta AI timeout event; prompt provenance and request correlation are missing. |
| [2026-12-09 verification round](cases/2026-12-09-verification-round/) | before/after health and metrics, request log, JSON/headers/timing | Meta AI and auto succeeded; ChatGPT pinned request returned a provider-unavailable 429 in that run. |
| [2026-12-10 code-block truncation](cases/2026-12-10-code-block-truncation-verdict/) | health, metrics, request log, raw SSE and assembled synthetic output | Distinguishes missing rendered code content from a gateway completion timeout. |
| [2026-12-10 Meta AI markdown holdback](cases/2026-12-10-metaai-markdown-holdback-live/) | health, metrics, request log, synthetic request/JSON/SSE/text | Long-form Meta AI generation completed in the recorded 116-second run. |

## Inventory snapshot

At the reviewed tree:

- 10 case directories.
- 10 `observations.md` files, including a reconstruction-gap analysis for timeout-headroom.
- 9 metrics snapshots (plus before/after snapshots in selected cases).
- 33 files under case `responses/` directories, including JSON, headers, timing, raw SSE, and assembled synthetic output.
- Request-correlated logs are present in selected cases; not every case has a complete request log.
- No full real-user conversation transcript is retained. Real-user traffic is intentionally represented by metadata only.

## Evidence classes and reconstruction

1. **Metrics:** preserve the complete `gateway_*` Prometheus snapshot. Compare bounded counters/gauges and histogram buckets; never invent a per-conversation trace by joining aggregate histograms.
2. **Requests:** preserve sanitized request lifecycle/provider-attempt log lines with truncated request IDs, provider/model, outcome, stage, queue/TTFT/work/total durations, and byte/event counts.
3. **Responses:** preserve raw response headers and JSON/SSE bytes only for authored synthetic probes. Keep the request fixture next to its response and timing record.
4. **Conversations:** for synthetic multi-turn probes, store ordered turn fixtures and responses under `conversations/`, with opaque conversation IDs and explicit turn indexes. For real user traffic, store only turn counts, event counts, byte counts, timestamps, provider/model, and outcomes—never prompt or answer text.
5. **Analysis:** write conclusions and cross-references in `observations.md`; do not edit raw capture files to make them agree with an interpretation.

Each new case should record UTC timestamps with millisecond precision, source commit, image digest when available, provider/model, scenario, capture window, correlation-ID prefixes, and the result class (`fixture`, `live`, or `code_review`). A missing artifact is recorded as missing/not captured, not silently inferred.

## Current collection boundary

The repository contains historical evidence through 2026-12-10. This inventory review did not access the owner's Mac Docker daemon, local gateway, browser sessions, or MCP sandbox, so it did not create a fresh live provider capture for 2026-12-13. Do not label historical artifacts as today's metrics or current provider status.

## Related contracts

- [Evidence and sanitization policy](README.md)
- [Gateway metrics catalog](../docs/METRICS.md)
- [Performance telemetry boundaries and gaps](../docs/PERFORMANCE_TELEMETRY.md)
- [Provider verification standard](../docs/PROVIDER_VERIFICATION_STANDARD.md)
- [Live provider canary](../docs/LIVE_PROVIDER_CANARY.md)
- [Provider acceptance matrix](../docs/EPIC_807_PROVIDER_ACCEPTANCE.md)
