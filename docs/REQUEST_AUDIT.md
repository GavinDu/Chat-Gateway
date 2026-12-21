# Request-chain audit

Every request to the OpenAI-compatible API (`/v1/*`) gets a durable audit
record that pairs it with the response the client actually received, plus
one span for each step in between: each provider attempt, the prompt that
attempt sent, the provider's error text, partial output from a failed
attempt, and availability waits. Failover (priority or round-robin) still
runs as before. The audit record shows what each provider did, including
attempts the client never saw because another provider answered (#1935).

## What is recorded

| Field | Meaning |
|---|---|
| `request_id` | Gateway `x-request-id` (also in every log line for the request) |
| `trace_id` | From the client's W3C `traceparent` if it sent one, otherwise generated. Returned as `traceparent` and `x-trace-id` |
| `request_body`, `request_headers` | Body as received; an allowlist of headers (never `Authorization` or cookies) |
| `status` | `completed`, `stream_error`, `client_disconnected` (client left; partial response kept), `abandoned` (gateway stopped mid-request), or `in_flight` |
| `answered` | The client received a complete 2xx response, and the chat handler, where it reports an outcome, recorded success |
| `outcome`, `provider`, `attempts`, `trail` | Chat handler result, serving provider, and failover trail |
| `response_body`, `response_text`, `response_errors` | Bytes as delivered (SSE or JSON), the answer text reassembled from them, and the error objects the client saw |
| spans | `attempt_dispatched` (provider prompt), `attempt_response` (the provider's own output of a completed attempt, before the gateway renders it for the client; `followed_up` when joined across follow-up turns), `backend_admitted`, `first_stream_event_failed`, `reducer_finished`, `attempt_failed` (stage, reason and normalized `outcome`), `attempt_partial_output`, `availability_wait`, `refusal_routing` (providers tried last because they refused this session recently), `prompt_size_routing` (providers tried last because they are slow to take a prompt this large, with its size), `follow_up` (attempt, reason, partial length), `tool_reply` (tool requests: tools offered, `outcome` calls/text/invalid/declined (the model said it will not use the tool format; never followed up), call count, reason), `tool_nudge` (one corrective follow-up; provider tool calls seen before it), `context_budget_rejected` (required and available tokens), `tool_selection` (counts of offered tools left out by the key's allowlist or the catalog limit): each with provider, attempt id (`span_id`), timings, worker receipt and `provider_error` |

A record is opened when the request arrives and is always closed. If the
gateway is killed mid-request, the next start marks the record `abandoned`.

## Querying

Both endpoints need the admin scope when API keys are configured.

```sh
# Newest requests plus a status summary; filter to what did not get an answer
curl -s 'http://127.0.0.1:8080/v1/audit/requests?unanswered=1&limit=20' | jq
# Evidence export pagination: limit is capped at 1000; offset is zero-based
curl -s 'http://127.0.0.1:8080/v1/audit/requests?limit=1000&offset=1000' | jq
# Other filters: status=client_disconnected, provider=chatgpt, path=/v1/chat/completions, since_ms=<epoch ms>.
# offset supports paging; order is deterministic by started_at_ms and request_id.
# Multi-page exports can still race with new writes or retention sweeps.

# One request (by request id or trace id), with spans and related retries
curl -s http://127.0.0.1:8080/v1/audit/requests/<request_id> | jq
# ...or by the response reference shown at the end of an answer or error
curl -s http://127.0.0.1:8080/v1/audit/requests/chatgpt-s6761c3a2-r53889bc0 | jq
```

Every delivered answer ends with a response reference
`<provider>-s<session>-r<request>` (`server.response_reference`, default on):
the provider that answered, the first 8 characters of the provider's
conversation id (from its thread URL, otherwise the gateway conversation id),
and the first 8 characters of the gateway request id. Failed requests carry
`[ref …]` in the error message, naming the last provider tried. The reference
is stripped from assistant history the client sends back, so providers never
see it and stored memory holds the plain answer.

`related` lists the other requests of the same logical call: those that
share the client trace or the idempotency key (OpenCode retries).

Health in `/metrics`: `gateway_audit_requests_closed_total{status}` (including
`status="unanswered"`) and `gateway_audit_events_dropped_total`.

## Findings (automatic issue detection)

The audit log and telemetry exist mainly so the gateway can detect its own
problems (#1971). As each record closes, the writer classifies it:

- **`request` findings:** every request that did not get an answer, keyed by
  route, status, outcome, HTTP status and the error code the client received.
- **`attempt` findings:** every failed provider attempt, keyed by provider,
  stage and reason. This includes attempts that failover hid from the client.
  A failure repeated within one request counts once.

- **`telemetry` findings:** raised by detectors over the gateway's own
  `/metrics`, comparing snapshots five minutes apart. A condition that
  persists counts once per window. `detail` holds numbers only (window,
  value, threshold).

| Detector | Fires when (per 5-minute window) |
|---|---|
| `audit_events_dropped` | any audit event was lost to a full writer queue |
| `unanswered_rate` | at least 3 requests closed and half or more got no answer |
| `provider_timeouts` (per provider) | 2 or more provider timeouts |
| `browser_loop_stalls` (per shard) | 3 or more browser event-loop stalls |
| `browser_worker_restarts` | a browser worker was replaced |
| `provider_tool_use` | a provider ran its own tools (code execution, connectors) during a turn, per provider and tool |
| `provider_session_unusable` (per provider, state) | an enabled provider is `needs_login` or `degraded` |

A finding aggregates all occurrences of one fingerprint: count, first and
last seen, and the five most recent request ids as evidence pointers.

Signatures are **content-free**:
- They hold only fixed-vocabulary tokens (`[a-z0-9_.-]`, at most 64 bytes).
- Any other value is stored as `other`.
- Route segments that are not plain words become `:id`.

So findings can be shown or filed publicly without exposing prompts,
responses or provider text.

Retention:
- Findings outlive the ring-evicted records they point to.
- The newest 10,000 fingerprints are kept.
- Records written before findings existed are classified once when the
  store opens.

```sh
# Most recently seen problems first; filter by kind or time
curl -s 'http://127.0.0.1:8080/v1/audit/findings?kind=attempt&limit=20' | jq
curl -s 'http://127.0.0.1:8080/v1/audit/findings?since_ms=<epoch ms>' | jq
```

`gateway_audit_findings_total{kind}` counts occurrences classified by this
process.

### Evidence bundles

`GET /v1/audit/findings/<fingerprint>` returns the finding plus an
**owner-private** evidence bundle for diagnosis (#1971, phase 3):

- `samples`: each sample request the ring still holds, with its record and
  spans. That includes prompts sent, `attempt_response`, partial output and
  provider error text. Strings are shortened to 16 KiB.
- `samples[].raw_capture`: for each provider in the sample, up to 40 raw
  capture records written from 2 s before its first span to 2 s after its
  last. Strings are shortened to 4 KiB. It is empty when raw capture is off.
- `evicted_sample_ids`: sample ids the ring has already evicted.
- `metrics`: current `gateway_audit_*` series, plus every series labelled
  with the finding's provider or shard.

Unlike the finding itself, the bundle contains content. It stays behind the
same admin auth as the rest of `/v1/audit/*` and must never be filed
publicly.

### Automatic triage and issue filing

`scripts/audit_triage.py` (#1971, phases 4–5) turns recurring findings into
GitHub issues. It runs on the host. It uses the local `gh` login, so the
gateway holds no GitHub token.

```sh
python3 scripts/audit_triage.py            # dry run: print what would be filed
python3 scripts/audit_triage.py --file     # file or comment on GitHub
```

For each finding seen in the last 24 hours with 3 or more occurrences (at
most 3 per run), the script:

1. Skips symptom findings, such as a provider skipped while cooling down.
2. Fetches the finding's evidence bundle.
3. Asks the gateway's own model (`--model auto`, routed by availability) for
   a diagnosis.
   - The prompt is read-only: no actions, tools, connectors or browsing
     (#1872).
   - It is tagged with a fresh UUID, sent as request kind `audit_triage`,
     and paced 75 s apart (#1956).
   - The model never sees free text (#1975). Every string that is not a
     fixed-vocabulary token or id is replaced by its length, and URLs are
     dropped. The model judges from structure, timings, stages, reasons and
     metrics, so it can neither repeat nor infer the topic of a private
     prompt.
4. Leak-checks the diagnosis. The repository is public, so a diagnosis that
   shares a run of 6 words with any prompt, answer or capture in the evidence
   is withheld. Links, `@` mentions and code spans are stripped from what is
   kept.
5. Files one issue per fingerprint, labelled `auto-detected`.
   - The issue is built only from content-free fields: signature tokens,
     counts, times, sample request ids and numeric detail.
   - Later growth becomes a comment on the open issue. A recurrence after the
     issue was closed files a new issue naming the old one.
   - Reported fingerprints are remembered in
     `~/.chat-gateway-audit-triage.json` (0600). A finding is re-reported
     only after it grows and 24 hours have passed.

Options: `--min-occurrences`, `--since-hours`, `--max-issues`,
`--renotify-hours`, `--no-model`, and `--api-key-env` (default
`CHAT_GATEWAY_API_KEY`, sent as a bearer token).

## Storage and privacy

- The database is `audit.sqlite3`, next to the conversation database
  (`data/` locally, `/app/data` in Docker). `CHAT_GATEWAY_AUDIT_PATH`
  overrides the location. The file is created owner-only (0600).
- Content (prompts, answers, provider error text) is stored only in this
  owner-private file, like conversation memory. Logs and metrics stay
  content-free. Set `audit.capture_content: false` to keep only metadata,
  timings and spans.
- Retention: the store is a ring. `audit.max_bytes` (default 1 GiB) bounds
  the stored content (bodies, headers, trail and spans, plus a small per-row
  overhead): when it is exceeded the oldest finished records are evicted down
  to 90% of the bound. Open records are never evicted. `audit.retention_days`
  (default 14) and `audit.max_requests` (default 50,000 newest) still apply.
  The writer thread sweeps every 10 minutes, and early once 1/32 of the byte
  bound has been written since the last sweep. SQLite reuses the freed pages,
  so the file stops growing at about the bound. Evictions per bound are in
  `gateway_audit_records_evicted_total{reason}`; the current size is
  `gateway_audit_stored_bytes`.
- Writes go through a bounded queue to one writer thread, so requests never
  wait on disk. If the queue fills, events are dropped and
  `gateway_audit_events_dropped_total` counts them.
- `/v1/audit/*` is not audited itself. Login, relay and health routes are
  never audited, because they carry credentials or are noise.
