# Private request, response and conversation capture

This complements the sanitized reconstruction contract in the E2E evidence
framework (PR #1930) and source-audit baseline (PR #1931). It does not replace
the existing metadata-only `e2e/collect.sh` collector.

## Raw capture location

Run from the repository root with the intended local gateway already running:

```sh
python3 -B -m unittest scripts/test_collect_e2e_evidence.py
python3 -B scripts/collect_e2e_evidence.py \
  --label opencode-build \
  --commit <running-gateway-commit> \
  --config-label <non-secret-config-revision>
```

By default, raw evidence is written under `e2e/private/runs/<UTC timestamp>/`.
The entire `e2e/private/` tree is ignored by Git. The collector is read-only:
it does not submit prompts, restart services, mutate sessions, or delete data.
Set `CHAT_GATEWAY_API_KEY` in the environment when an admin-scoped key is
required; it is never written to a file or printed.

## Captured artifacts

| Artifact | Source | Reconstruction value |
|---|---|---|
| `health.json`, `readiness.json` | `/health`, `/ready` | Build and provider session/routability observations at capture time |
| `models.json` | `/v1/models` | Configured model aliases and provider ownership |
| `metrics.prom` | `/metrics` | Full Prometheus scrape, including provider outcomes, latency histograms, browser loop/render telemetry and audit drops |
| `audit/index.json` | `/v1/audit/requests` | Request inventory, outcome summary, provider/model, transport, bytes, attempts, status and duration |
| `audit/requests/<request-id>.json` | `/v1/audit/requests/<id>` | Original client request body, response bytes actually delivered (JSON or SSE), reconstructed text/errors, provider attempt spans, dispatched prompts, provider errors, partial output and related retries |
| `conversations/index.json` | `/v1/conversations` | Owner-scoped conversation inventory and message counts |
| `conversations/<id>.json` | `/v1/conversations/<id>` | Complete stored conversation history in message order |
| `summary.json` | Derived from audit records | Per-provider request/attempt counts, answered/unanswered and request-duration p50/p95 with sample counts |
| `manifest.json` | Collector | UTC capture time, target origin, non-secret commit/config labels, source availability, export counts, completeness and limitations |

Audit and conversation exports are paginated. The request audit endpoint now
supports a bounded `limit` (maximum 1,000) and zero-based `offset`; sorting
uses timestamp and request ID for deterministic page order. A multi-page export
can still race with concurrent requests or retention sweeps, so the manifest
must be checked before treating it as complete.

## Current provider source-audit baseline

The repository catalog contains nine adapters: ChatGPT, Meta AI, Claude,
Gemini, Grok, Mistral, Perplexity, Qwen and Manus. The current OpenCode work
scope is ChatGPT + Meta AI; the other seven remain deferred. Synthetic adapter
fixtures exist for all nine, but fixture results are not live provider evidence.

Do not infer installed enablement from `config.example.yaml`: it is not the
owner's runtime config. The actual enabled, session, authenticated-account and
successful-chat states must be read from the target instance and recorded in
the run manifest. A saved cookie, `ready` flag or routable state is not proof
of authenticated account access or successful completion.

Recent incident context to correlate with new captures:

- #1933: a large OpenCode build-agent prompt was refused by Meta AI; ChatGPT
  entered Thinking and rendered a response-load failure. A retry then hit
  provider cooldown and Meta AI refusal.
- #1938: after a final Meta AI refusal, the pool repeatedly polled a cooling
  ChatGPT provider rather than waiting for the actual cooldown.
- #1939 (merged): allows an arriving answer to finish beyond the absolute cap
  and waits for actual cooldown after a refusal. This fixes those observed
  lifecycle behaviors but is not itself a provider reliability certification.

The main source snapshot inspected for this collector was
`1e8007a5092ea47312b82697f1f16db6e307810c` (2026-12-15). No local runtime
snapshot or live provider requests were captured during this repository-only
change. The local gateway, Docker daemon, Chrome profile and provider session
store were not accessible from this environment.

## Important coverage limits

- The audit store captures the request body received by the gateway and the
  response bytes delivered to the API client. Attempt spans capture prompts
  dispatched to providers, provider errors and partial output.
- It does **not** capture the complete provider-side network response, every
  incremental upstream SSE/WebSocket frame, original DOM markup, attachment
  bytes or original provider-side multimodal parts. Those require a separate,
  narrowly scoped and explicitly authorized source capture.
- `/metrics` is a point-in-time scrape of process-lifetime counters/histograms,
  not a rate or a per-request trace. Compare timestamped snapshots for deltas.
  Current gateway metrics do not supply container CPU/RSS/network resource
  history or OpenCode client-render timing.
- Audit defaults are 14 days, 50,000 requests and 4 MiB per captured body.
  Expired, dropped or over-cap content cannot be reconstructed from the API.
  Check `gateway_audit_events_dropped_total`, `response_truncated` and the
  manifest completeness fields.
- If `audit.capture_content: false`, request/response bodies and prompt text
  are absent by design; metadata and spans remain available.
- Conversation exports are owner-key scoped. A key cannot export conversations
  owned by a different key.

## Handling and sharing

Run directories and files are created with owner-only permissions (0700/0600).
They may contain complete prompts, assistant responses, private project code,
provider error text and personal information. Keep them on an encrypted,
owner-controlled disk. Never commit, upload to a public issue/PR, or sync the
raw directory to shared storage.

For GitHub issues, PRs and committed E2E cases, retain only reviewed sanitized
metadata, opaque/truncated request references, bounded timings, synthetic
fixtures and a reconstruction report. Do not copy raw request bodies, response
text, conversation exports, cookies, tokens, private URLs or account identifiers.
