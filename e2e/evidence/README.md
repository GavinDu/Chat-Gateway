# Provider evidence and conversation reconstruction

This directory defines the durable, content-safe evidence format. It is not a store for raw customer conversations.

## Current investigation scope

The adapter catalog currently contains nine implementations: `chatgpt`, `metaai`, `claude`, `gemini`, `grok`, `manus`, `mistral`, `perplexity`, and `qwen`. The currently approved operational investigation scope is **ChatGPT and Meta AI**. The other seven are catalogued but deferred; do not enable or probe them merely because an adapter exists.

The exact runtime enabled/routable state is instance-specific. Capture it from `/health` at the start and end of each run. Do not infer enabled status from the adapter catalog or from a stale config example.

## Evidence layers

Each run should distinguish these independently:

1. **Gateway input** — request ID, method/route, transport, model, message/part counts, byte lengths, modality and content-type metadata.
2. **Provider attempt** — provider/model, attempt ordinal, queue wait, TTFT, provider work, completion signal, retry/failover and typed error.
3. **Provider source output** — what the original provider page/network source actually contained, when a user supplies or explicitly captures it.
4. **Gateway extracted output** — exact response delivered to the API client, terminal event, bytes and content-part counts.
5. **Conversation reconstruction** — ordered role/message/part structure, tool/attachment/image references, and whether each part is source-observed, gateway-extracted, or inferred. Never label inferred content as source truth.
6. **Comparison** — missing, duplicated, reordered, transformed or truncated parts; per-part byte counts and hashes where safe.

A successful HTTP status or SSE `[DONE]` is not proof of content correctness. Compare source output and delivered output part by part.

## Directory layout

```
e2e/
  evidence/
    README.md
    provider-matrix.md
    templates/
      run-record.md
  cases/<date>-<provider>-<scenario>/
    observations.md
    health-before.json
    health-after.json
    metrics.txt
    requests.log
    manifest.json
    comparisons/
      reconstruction.md
```

## Raw capture boundary

Raw prompts, responses, provider page markup, conversation transcripts, attachments and images can contain personal, confidential, or account data. They MUST NOT be committed to Git, attached to public issues/PRs, or copied into synthetic fixtures.

For user-authorized raw captures, keep originals only in the operator's private, access-controlled evidence store (encrypted at rest). `scripts/collect_e2e_evidence.py` writes to the gitignored `e2e/private/` tree with owner-only permissions; see [private-capture.md](private-capture.md). In the repository, commit only:
- sanitized metadata and bounded metrics;
- synthetic request/response fixtures authored specifically for tests;
- content-part types, counts, byte lengths, safe hashes, and redacted comparison findings;
- sanitized DOM structure with cookies, tokens, account identifiers, conversation/thread IDs, URLs and personal content removed.

Do not capture authorization/cookie headers, browser storage, full URLs with query strings, API keys, pairing codes, or raw attachment/image bytes. A hash is not a substitute for permission to retain source content.

## Capture procedure

1. Record build SHA, timestamp, runtime provider state and configured provider names without dumping configuration secrets.
2. Run one controlled request at a time for each in-scope provider; use a synthetic prompt unless the user explicitly supplies a source conversation for diagnosis.
3. Record request ID (truncate to eight hex characters in committed evidence), provider attempt timeline, response status, SSE event counts, first/last content timing, output bytes and terminal state.
4. Save gateway-visible output only as synthetic content in the repository. For real user traffic, record metadata only in Git and retain any user-authorized original separately in the private store.
5. If comparing with the original provider answer, record each source part and corresponding gateway part by type/order/size/hash; preserve text/code/attachment/image distinctions. Do not flatten multimodal output into one text string.
6. Collect `/health`, `/metrics`, and correlated sanitized logs immediately after the run.
7. Write the reconstruction and discrepancy report. Mark missing source evidence explicitly; do not infer provider output from gateway output.
8. Repeat for a second sample before claiming provider-wide behavior.

## Existing telemetry

Use `bash e2e/collect.sh <case-dir> [minutes-back]` for health, Prometheus metrics and request-correlated completion logs. That collector intentionally does not capture request/response bodies.

The gateway's request audit (`docs/REQUEST_AUDIT.md`, `/v1/audit/requests`) records every `/v1/*` request with its delivered response, provider attempt spans, dispatched prompts and provider errors in an owner-only SQLite store. Start any investigation there. `scripts/collect_e2e_evidence.py` exports those records plus stored conversations into `e2e/private/runs/`; that export is private and must never be committed. See `docs/METRICS.md` and `docs/PERFORMANCE_TELEMETRY.md` for metric meanings and measurement boundaries.

The current telemetry cannot independently reconstruct original provider-side text, markdown syntax, attachment bytes, or image payloads. That requires an explicit source capture supplied by the operator or a separately reviewed provider-network capture implementation. Do not write bodies to shared logs or diagnostics; content belongs only in the owner-only audit store or private exports.

## Acceptance checklist

- [ ] Runtime state captured before and after.
- [ ] Request ID correlates client request, provider attempt and gateway completion.
- [ ] Every retry/failover is represented as a separate attempt.
- [ ] Timings and Prometheus snapshot are attached.
- [ ] SSE event sequence and terminal state are recorded.
- [ ] Source and gateway output are compared by ordered content part.
- [ ] Text, code, attachment, and image parts remain distinguishable.
- [ ] Missing/partial/duplicated content is quantified.
- [ ] Raw user/account content is absent from Git.
- [ ] Capture method, build SHA and limitations are documented.
