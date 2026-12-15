# Provider evidence baseline — 2026-12-15

## Result

**Source audit completed; live collection blocked.** This is a repository baseline, not a claim that the installed gateway or any provider was probed.

- Audited source: main at 8caba57e21b2d543ee9c388e9224dc047fbf46db.
- The GitHub-connected environment cannot read the owner's loopback gateway, Docker daemon, Chrome profile or local session state.
- No provider prompts were sent, no runtime was restarted and no raw capture was enabled.
- Current live enabled/authenticated/routable state is unknown until a local runtime snapshot is collected.

## Provider inventory

| Provider | Catalog | Work scope | Live status in this run | Known evidence / open concern |
| --- | --- | --- | --- | --- |
| ChatGPT | Registered | Active browser-backed scope | Blocked / not observed | #1732 acceptance remains separate; #1918 tracks browser layout cost, with #1925 merged performance work; current live metrics not captured |
| Meta AI | Registered | Active browser-backed scope | Blocked / not observed | #1814 established code-block extraction blindness; #1817 source-stream code-block fidelity was closed as completed on 2026-12-13; historical long-task stall case exists |
| Claude | Registered | Deferred / not selected | Not run | No current live acceptance in this run |
| Gemini | Registered | Deferred / not selected | Not run | No current live acceptance in this run |
| Grok | Registered | Deferred / not selected | Not run | No current live acceptance in this run |
| Mistral | Registered | Deferred / not selected | Not run | No current live acceptance in this run |
| Perplexity | Registered | Deferred / not selected | Not run | No current live acceptance in this run |
| Qwen | Registered | Deferred / not selected | Not run | No current live acceptance in this run |
| Manus | Registered | Deferred / not selected | Not run | Catalog/example configuration is not proof of active scope or authenticated operation |

The active browser-backed scope is ChatGPT and Meta AI per Epic #1815. Nine catalog entries do not mean nine live-enabled providers. Example YAML is not the owner's runtime configuration. Never infer enabled/authenticated state from catalog membership, example defaults, a routable flag alone or historical runs.

## Metrics and request/response evidence

No current-run values are available for runtime health/provider state and build/image digest; Prometheus counters/histograms; queue, provider TTFT, first-content, inter-event, completion-tail and total timings; request/attempt outcomes, retry/failover, persistence and terminal delivery; container CPU, memory, network, block I/O and process count; or actual response text, code, attachments, images, SSE frames and WebSocket frames.

The existing collector can capture a bounded health/metrics/log snapshot beside the local Docker service. Its output requires review and is not a complete event trace or content archive.

## Next evidence gate

Use e2e/PROVIDER_EVIDENCE.md and the private run-input template. First collect a read-only runtime attestation and metadata snapshot for ChatGPT and Meta AI. Before live canaries, resolve provider/model, target runtime, session source, live-request permission, request cap, minimum interval, timeout, stop policy and private retention destination.

For content reconstruction, use bounded owner-private raw capture on a dedicated test account and keep it outside Git. Current capture records buffered HTTP response bodies and selected WebSocket/DOM observations; it does not establish complete request-body or incremental SSE coverage. Share only a minimized synthetic/redacted artifact needed to build a regression fixture.

## Cross-references

- Epic #1815 — multimodal content fidelity and capability-aware routing.
- docs/PERFORMANCE_TELEMETRY.md — existing versus proposed performance signals.
- docs/PROVIDER_VERIFICATION_STANDARD.md and docs/PROVIDER_VERIFICATION_INPUTS.md — authorization, budgets and outcome requirements.
- e2e/cases/2026-12-10-code-block-truncation-verdict/ — Meta AI code-block extraction-blindness proof.
- e2e/cases/2026-12-08-metaai-stall-long-task/ — historical Meta AI stall.
