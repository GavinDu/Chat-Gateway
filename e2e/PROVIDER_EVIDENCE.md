# Provider evidence collection

This complements [the verification standard](../docs/PROVIDER_VERIFICATION_STANDARD.md) and existing [collector](collect.sh). It does not authorize live requests, session changes, restarts, load tests or installation.

## Evidence tiers

### Shareable, versioned evidence
For real provider traffic, retain only UTC timestamps, opaque run/attempt IDs, provider/model, transport/request kind, runtime build identity, observed lifecycle events, typed outcome/error category, timings, byte/event/content-part counts, health, Prometheus series and bounded resource metrics. Never store real prompts, replies, attachment bytes, image URLs, DOM HTML, cookies, tokens, account identifiers, private conversation/thread IDs or raw WebSocket frames in Git, issues, CI artifacts or shared logs.

### Owner-private request audit
Every `/v1/*` request is recorded with its delivered response, provider attempt spans, dispatched prompts and provider errors in the owner-only audit store (`docs/REQUEST_AUDIT.md`). `scripts/collect_e2e_evidence.py` exports it, plus stored conversations, to the gitignored `e2e/private/` tree. Start investigations at `/v1/audit/requests`.

### Owner-private raw captures
The code has an opt-in capture facility controlled by CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_DIR. It writes owner-only files (directory 0700, file 0600) and is disabled when unset. It can retain buffered HTTP response bodies, request/response metadata and, where the ChatGPT bridge is wired, WebSocket frames. DOM snapshots are captured only at explicit call sites.

Raw capture is sensitive: header values for credential-bearing headers are redacted, but URLs, response bodies, DOM snapshots and WebSocket payloads can contain prompts, replies, account details, private identifiers and credentials embedded in application data. Header redaction is not body redaction. Never point this setting at a versioned e2e/cases directory. Use a dedicated local private directory, test account, bounded run and owner-controlled deletion. Review locally before sharing a minimized synthetic/redacted reproduction.

Obscura currently exposes buffered response bodies; this is not proof of incremental upstream SSE chunk timing or complete request-body capture. Do not describe raw capture as a full wire-level trace.

## Bundle layout

```
e2e/cases/<UTC-date>-<run-slug>/
  observations.md
  manifest.json
  health.json
  metrics.txt
  requests.log
  runtime.txt                 # optional image/resource snapshot
  providers/<provider>/
    attempts.jsonl            # content-free ordered event timeline
    summary.json
  artifacts-index.md          # opaque IDs only; private payloads stay outside Git
```

Private raw capture files live outside this tree. Complete bodies may be committed only when the entire request/response is synthetic, authored for the test and contains no user/account data.

## Per-attempt event contract

Record observed events in order with monotonic elapsed offsets: request_received, request_validated, provider_selected, queue_entered, provider_slot_acquired, page_ready, composer_filled, submission_acknowledged, first_content, content_delta_observed, generation_stalled, terminal_observed, persistence_started, persistence_completed, stream_terminal_sent, cancelled, failed and cleanup_completed. Omit unobserved events. Never infer a successful terminal from HTTP 200 or SSE [DONE] alone. Preserve failed attempts separately and link retries with opaque run-local IDs.

For real content-bearing events, retain counts/sizes only: content bytes, event count, code-node count, attachment/image count and typed part indices. Distinguish zero from unknown/null.

## Collection procedure

1. Complete docs/verification/run-inputs.template.json privately and pass provider-verification preflight. Resolve providers/models, runtime, session source, live-request permission, request budget, minimum interval, duration cap, stop conditions and retention.
2. Attest the actual running commit and image digest before any prompt. An expected/source SHA is not runtime attestation.
3. Run: bash e2e/collect.sh <case-dir> <minutes-back>.
4. Capture only approved bounded scenarios. Keep raw capture in a separate private directory.
5. Review every generated file for prompts, replies, credentials, URLs, identifiers and arbitrary error strings before commit.
6. Write the attempt table and explicit pass/fail/blocked/unsupported result. Preserve failures. Fixture success is not live acceptance.
7. Commit only the sanitized bundle on a docs/evidence branch and follow the normal PR/CI/merged-main workflow.

## Current coverage limits

- e2e/collect.sh snapshots health, selected Prometheus series and selected request-correlated log lines. It does not collect complete conversations, exact client-render timing, host/container resource telemetry or a complete per-delta upstream stream.
- docs/PERFORMANCE_TELEMETRY.md identifies client-turn, cancellation, in-flight, resource and tracing measurements as proposed or incomplete. Do not report them as measured.
- Raw provider capture is opt-in and private; it is not a substitute for a content-free evidence contract or verified incremental stream tap.
