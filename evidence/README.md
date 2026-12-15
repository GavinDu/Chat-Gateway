# Private E2E evidence

This directory is the local evidence workspace for Chat-Gateway provider and
OpenCode E2E investigations.

## Capture a reconstructable snapshot

From the repository root, first run the offline collector tests:

```sh
python3 -B -m unittest scripts/test_collect_e2e_evidence.py
```

Then, with the intended gateway already running:

```sh
python3 -B scripts/collect_e2e_evidence.py \
  --label opencode-build \
  --commit <gateway-commit-sha> \
  --config-label <non-secret-config-revision>
```

The collector is read-only. It does not restart the gateway, send prompts,
change provider sessions, or delete conversations. It captures:

- `/health`, `/ready`, `/v1/models` and the raw Prometheus `/metrics` snapshot;
- all retained request-audit records (paged in batches of 1,000), with each full detail record:
  original client request body, delivered JSON/SSE response, reconstructed text,
  provider-attempt spans, dispatched prompts, provider errors, partial output,
  retries/related trace requests and timings;
- paginated conversation index and full conversation exports;
- a manifest with timestamp, target origin, non-secret commit/config labels,
  source availability, completeness and collector runtime;
- provider request/attempt counts and nearest-rank p50/p95 request durations.

Set `CHAT_GATEWAY_API_KEY` in the environment when the gateway requires an
admin-scoped key. Never put the key in a command argument. For a remote target,
the operator must explicitly pass `--allow-remote`; prefer loopback.

Use `--since-ms <epoch-ms>` to narrow audit records to an incident window.
Use `--skip-conversations` only when a conversation export is not authorized
or needed. The collector reports unavailable endpoints and partial exports
instead of silently claiming completeness.

## Privacy and retention

Generated run directories are mode 0700; files are mode 0600. The generated
content is intentionally ignored by Git. It may contain complete user prompts,
assistant responses, provider error text, conversation histories, private
project code, or personal data. Keep it on an owner-controlled encrypted disk,
do not attach it to public issues/PRs, and do not sync it to shared storage.
Share only a separately reviewed, sanitized summary.

The gateway audit database is itself owner-private and is the source of truth.
Its default retention is 14 days / 50,000 requests. The collector paginates the
API to export all records still retained and visible to the selected owner key.
Concurrent writes or retention sweeps can still make a multi-page export
non-transactional; preserve the manifest's completeness warning. Check
`gateway_audit_events_dropped_total` in `metrics.prom`.

The collector captures a point-in-time Prometheus scrape. Counters are
process-lifetime totals; use deltas between timestamped snapshots for rates.
Server metrics do not substitute for client-render timing or resource telemetry
that the gateway does not currently expose.

## Current provider inventory (repository state)

The adapter catalog contains nine providers: ChatGPT, Meta AI, Claude, Gemini,
Grok, Mistral, Perplexity, Qwen and Manus. All nine have synthetic adapter
fixtures; this is not live acceptance. The current OpenCode operating scope is
ChatGPT + Meta AI. The other seven remain deferred for that workflow.

The checked-in example config is not the user's runtime config. It disables
eight providers and enables Manus as a documented example default. Do not infer
which providers are enabled, linked, authenticated or healthy in the installed
gateway from this file.

For every provider, keep these states separate:

1. catalogued / adapter compiled;
2. enabled in the actual runtime config;
3. session captured and persisted;
4. provider page activated / session state observed;
5. authenticated account proven (unsupported/unknown where no reviewed
   first-party contract exists);
6. request submitted and acknowledged;
7. fresh response extracted and terminal completion observed;
8. response delivered and conversation persisted;
9. recovery verified after restart.

A successful HTTP status, cookies, a ready page, or synthetic fixture is not
proof of authenticated account access or a complete live answer. Pin providers
for acceptance so failover cannot hide an individual provider failure.

## Known investigation context at setup

- Request-chain audit #1935 is merged in #1936. It stores request/response
  content privately and pairs provider-attempt spans with each client request.
- The 2026-12-15 OpenCode incident #1933 records Meta AI refusing the large
  tool-harness prompt and ChatGPT rendering a “response couldn't load” state
  after entering Thinking. A later retry was blocked by provider cooldown and
  ended in Meta AI refusal.
- The 2026-12-15 fix #1939 allows an arriving answer to finish beyond the
  absolute cap and waits for actual provider cooldown instead of polling every
  second after a final refusal. It does not itself certify provider reliability.

No live runtime snapshot was collected while preparing this repository change:
the runtime's local address, API key, selected account, exact config and
permission to export its conversations are not available in this GitHub-only
repository inspection. Run the collector against the intended local instance
to populate `evidence/runs/`.
