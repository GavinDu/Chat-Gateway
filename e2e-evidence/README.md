# E2E evidence archive

This directory defines the repository's evidence layout. **Actual run captures are private local data and must not be committed.** The `runs/` contents are ignored by Git (except this documentation); they may contain user prompts, provider replies, and complete conversation exports.

## What belongs in a run

Create one directory per execution, named with a UTC timestamp and opaque run ID:

```text
e2e-evidence/
  README.md
  manifest.template.json
  runs/                         # ignored; private local captures only
    2026-12-13T140000Z_<run-id>/
      manifest.json
      health.json
      models.json
      metrics.prom
      request-events.jsonl
      client-responses/          # exact JSON/SSE bodies, private
      conversations/            # selected conversation exports, private
      logs/                      # reviewed local log slices
      checksums.sha256
      notes.md
```

Keep raw payloads and exported conversations in a locally protected directory with owner-only permissions and encrypted disk/backup. Never upload them to GitHub, attach them to issues/PRs, or paste them into shared reports. Do not put credentials, cookies, authorization headers, API keys, vault keys, account identifiers, or private provider-thread URLs in evidence. If a capture contains any of these, quarantine it and redact or securely delete it before sharing. A checksum does not make sensitive content safe to share.

## Capture protocol

1. Read `docs/PROVIDER_VERIFICATION_STANDARD.md`, `docs/PROVIDER_VERIFICATION_INPUTS.md`, and `docs/METRICS.md`. Resolve run inputs first. Record provider/model selection, runtime commit and image digest, extension revision, scenario, permissions, request budget, and stop conditions. Do not infer enabled providers from `config.example.yaml`.
2. Use only the already-authorized local gateway and test resources. Do not restart, reconfigure, relink, inject faults, or send live provider prompts unless the run inputs explicitly authorize that action. Pin a provider/model when testing an adapter so fallback cannot mask a failure.
3. Before and after each scenario, capture `GET /health` and `GET /metrics`; capture `GET /v1/models` once per run. Store response headers and UTC capture timestamps in the manifest or request-events file. Keep API keys out of command history and logs.
4. For every API attempt, preserve a private exact client request/response pair when permitted. For SSE, preserve the raw event stream including terminal/error events and record whether `[DONE]` was observed. Also record HTTP status, content type, gateway request ID, provider/model headers, transport, elapsed time, outcome, and opaque scenario ID in `request-events.jsonl`. Do not use prompts, replies, conversation IDs, or URLs as metric labels.
5. Export conversations only when explicitly included in the approved evidence scope. Use `GET /v1/conversations?limit=100&offset=N` to enumerate pages, then `GET /v1/conversations/:conversation_id` for each selected conversation. Store exports only under the private `conversations/` directory. Preserve message order and provider/tab metadata; do not treat an export as proof that a provider-side thread still exists.
6. Preserve failed, timed-out, partial, cancelled, and uncertain-dispatch attempts. Never overwrite an earlier attempt with a retry. Record submission state as `not_sent`, `acknowledged`, or `outcome_unknown`; reconcile uncertain outcomes before retrying.
7. At the end, capture final health/metrics, record cleanup status, hash each artifact, and summarize what is missing. Distinguish `fixture`, `live`, and `code_review` evidence. A missing capture is `blocked`, not a pass.

Example local-only shell setup (run from the repository root after authorization):

```sh
umask 077
RUN_ID="$(date -u +%Y%m%dT%H%M%SZ)_<opaque-run-id>"
OUT="e2e-evidence/runs/$RUN_ID"
mkdir -p "$OUT"/{client-responses,conversations,logs}
cp e2e-evidence/manifest.template.json "$OUT/manifest.json"
curl --fail --silent --show-error http://127.0.0.1:8080/health > "$OUT/health.json"
curl --fail --silent --show-error http://127.0.0.1:8080/v1/models > "$OUT/models.json"
curl --fail --silent --show-error http://127.0.0.1:8080/metrics > "$OUT/metrics.prom"
```

If API-key authentication is enabled, use a locally supplied admin credential through a protected mechanism; never place the secret in the manifest or captured headers. These sample commands intentionally do not export conversations or send prompts: do those only when the run's explicit permissions allow it.

## Metrics and reconstruction

Use the metric definitions and boundaries in `docs/METRICS.md` and `docs/PERFORMANCE_TELEMETRY.md`. Keep raw Prometheus snapshots intact. The request event ledger should correlate with the gateway-generated `x-request-id`; record queue wait, provider TTFT, provider work, total duration, gateway overhead estimate, timeout phase, status, and completion outcome when available. HTTP handler duration is not full SSE completion time, and estimated token usage is not provider-billed usage.

For each conversation reconstruction, correlate the opaque run/scenario ID, gateway request ID, client response artifact, conversation export, provider/model, and observed timestamps. Do not use wall-clock timestamps from different processes to calculate durations; use measured monotonic elapsed time from the producing process.

## Current inventory baseline

The repository catalog and verification schema define nine provider IDs: `chatgpt`, `claude`, `gemini`, `grok`, `metaai`, `mistral`, `perplexity`, `qwen`, and `manus`. This is catalog coverage, **not** the set enabled or authenticated in a particular runtime. The checked-in example config disables eight and enables Manus; the actual private `config.yaml` and `/health` output must establish runtime state.

As of this scaffold, no live metrics, request bodies/responses, conversation exports, or local provider-session state have been collected. Populate those only from the target runtime under an approved run. Never manufacture historical measurements from documentation or fixture results.
