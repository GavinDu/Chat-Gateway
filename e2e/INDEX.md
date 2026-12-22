# E2E case index

Cases are historical captures. Each one proves only what its recorded build,
account and time window show; none of them says anything about current provider
health. Take that from `/health` and a new capture.

| Case | Holds | Finding |
| --- | --- | --- |
| [2026-12-08 Meta AI long-task stall](cases/2026-12-08-metaai-stall-long-task/) | health, metrics, request log | On long review prompts Meta AI sends a short stub and then goes silent; the gateway stall cutoff ends the attempts, not the client link. See #1648, #1649, PRs #1790/#1791. |
| [2026-12-09 lifecycle and idempotency](cases/2026-12-09-lifecycle-idempotency-live/) | health, metrics, request log, synthetic JSON/SSE responses | Request ID and idempotency-key correlation, invalid-key handling and failover. |
| [2026-12-09 OpenCode header timeout](cases/2026-12-09-opencode-header-timeout-hold/) | health, metrics, request log | Long pool holds and provider stalls explain the client header timeout. |
| [2026-12-09 partial timeout without failover](cases/2026-12-09-opencode-partial-timeout-no-failover/) | before/after health and metrics, request log, synthetic responses | Both providers serve short probes; the long-prompt failures depend on the workload. |
| [2026-12-09 auto serving identity](cases/2026-12-09-pool-auto-serving-identity/) | observations | Automatic selection reports which provider served. |
| [2026-12-09 pool escalation](cases/2026-12-09-pool-escalation-live/) | health, metrics, request log, synthetic response | Round-robin admission, cooldown escalation, failover and prompt-shape failures. |
| [2026-12-09 timeout headroom](cases/2026-12-09-timeout-headroom/) | health, metrics, SSE and timing | HTTP 200 for 72.18 s that ends in a Meta AI timeout event. Prompt provenance and request correlation were not recorded. |
| [2026-12-09 verification round](cases/2026-12-09-verification-round/) | before/after health and metrics, request log, synthetic responses | Meta AI and auto succeeded; the pinned ChatGPT request returned 429 (provider unavailable). |
| [2026-12-10 code-block truncation](cases/2026-12-10-code-block-truncation-verdict/) | health, metrics, request log, synthetic SSE and output | Code-block text was in the DOM but missing from the extracted text; fixed at the source stream in #1817. |
| [2026-12-10 Meta AI markdown holdback](cases/2026-12-10-metaai-markdown-holdback-live/) | health, metrics, request log, synthetic request and responses | A long-form Meta AI answer completed in 116 s. |
| [2026-12-15 OpenCode Build agent on auto](cases/2026-12-15-opencode-build-cg-auto/) | observations (audit request ids, sizes, timings, trails) | A real OpenCode Build turn before and after the #1951 fixes: refusals, a 150 s ChatGPT cap, and a clean two-provider rerun. |
| [2026-12-15 provider baseline](cases/2026-12-15-provider-baseline/) | observations, manifest | Source audit only; live collection was blocked and no prompts were sent. |
