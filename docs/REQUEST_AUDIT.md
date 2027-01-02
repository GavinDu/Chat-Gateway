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
| `terminal` | Derived ending for diagnosis: `completed`, `timed_out` (trail contains `timeout@`), `failed`, `stream_error`, `client_disconnected`, `abandoned`, or `in_flight`. Stored `status` is unchanged |
| `answered` | The client received a complete 2xx response, and the chat handler, where it reports an outcome, recorded success |
| `outcome`, `provider`, `attempts`, `trail` | Chat handler result, serving provider, and failover trail |
| `response_body`, `response_text`, `response_errors` | Bytes as delivered (SSE or JSON), the answer text reassembled from them, and the error objects the client saw |
| spans | `routing_decision` (model, pool strategy, candidate order after demotion, prompt size, shadow routing weights; content-free), `chat_phase` (`pacing`, `slot`, `provider_context`, `backend_admission`, `persistence` with `elapsed_ms`), `browser_setup` (content-free page timings for every browser provider: `pool_hit`, `recycle_reason`, `health_probe`, `page_id`, `page_age_ms`, `page_reuse_count`, `operation_gate_ms`, `page_lock_ms`, `page_ensure_ms`, `health_probe_ms`, `navigation_ms`, `settle_ms`, `composer_ready_ms`, `account_check_ms`, `navigated`, `reset_method` (`in_page_new_chat`, `navigation`, `fallback`, or `none`), `reset_ms`, `reset_fallback_reason`, `leak_suspected`, `fresh_chat`, `pre_reset_conversation_id`, `post_reset_path`, `post_submit_conversation_id`, `pre_submit_leftover_turns`, `pre_submit_leftover_by_selector`, `post_response_user_turns`, `post_response_assistant_turns`, `page_leak`, `leak_blocked`, `request_new_conversation`, `reset_action`, `dom_cleared`, `request_rewritten`, `request_endpoint`, `request_previous_id_present`), `first_content_timing` (`request_ttft_ms`, `provider_ttft_ms`, `gateway_before_provider_ms`, `transport`), `attempt_dispatched` (provider prompt; `translation_variant` and `variant_propensity`: the harness wording chosen for this attempt and the probability it was drawn, #2164), `translation_outcome` (a result credited to that variant in the online comparison: `variant` and `success`; reloaded at startup, weighted by age, #2164), `attempt_response` (the provider's own output of a completed attempt, before the gateway renders it for the client; `followed_up` when joined across follow-up turns), `backend_admitted`, `first_stream_event_failed`, `reducer_finished`, `attempt_failed` (stage, reason and normalized `outcome`), `attempt_partial_output`, `availability_wait`, `refusal_routing` (providers tried last because they refused this session recently), `refusal_routing_wait` (a refused provider held back while a preferred one was only busy, #2044), `prompt_size_routing` (providers tried last because they are slow to take a prompt this large, with its size), `follow_up` (attempt, reason, partial length), `tool_results_compacted` (before fitting a prompt to a provider's input limit, earlier tool results were shortened, #2179: file reads superseded by a later read or edit, shell results shortened to failures and summary, and the characters each saved; counts only), `tool_catalog_fitted` (a provider with an input limit got a smaller tool catalog, #2129: tools offered, kept, dropped, catalog size; the least-called tools go first), `tool_reply` (tool requests: tools offered, `outcome` calls/text/invalid/declined (the model said it will not use the tool format; never followed up), call count, the called tool names (never arguments; reloaded at startup to rank tools), reason, and `repaired: trailing_brackets` when extra closing brackets after a call were dropped, #2048), `tool_nudge` (one corrective follow-up; provider tool calls seen before it), `context_budget_rejected` (required and available tokens), `tool_selection` (counts of offered tools left out by the key's allowlist or the catalog limit), `provider_error_notice` (the provider's own error text that was not delivered as the answer), `provider_diagnose` (isolated explain follow-up: error text and the provider's explanation): each with provider, attempt id (`span_id`), timings, worker receipt and `provider_error` |
| join ids | `x-chat-gateway-episode-id`, `x-chat-gateway-task-id`, `x-opencode-session`, `x-chat-gateway-client` and `x-chat-gateway-session` request headers, kept only when id-shaped. The last two say which client sent the request and in which of its sessions (`client` and `session` in the answers, #2333); they come from the client's configuration, never from the request body. A request with an episode id may get a challenger translation variant (one per provider per episode, Thompson sampling); every other request gets the champion. `scripts/translation_rewards.py` scores variants from these records (#2164) |

A record is opened when the request arrives and is always closed. If the
gateway is killed mid-request, the next start marks the record `abandoned`.
The new routing and timing spans use the same bounded writer queue as every
other span: a full queue drops the event and counts it; the chat request
does not wait on disk. See
[OBSERVABILITY_ROUTE_INTELLIGENCE.md](OBSERVABILITY_ROUTE_INTELLIGENCE.md)
for why this slice extends the existing audit instead of adding a second
telemetry pipeline.

## Querying

When API keys are configured, reading needs the `admin` or the `audit` scope.
`audit` is for a client that reads its records, such as Hermes Agent (#2332):
`GET` on all of `/v1/audit/`, `/metrics` and `/v1/admin/scorecard`, and nothing
else. No endpoint changes or deletes a record.

### Masked secrets

Answers say `"secrets_masked": true` and show `[masked]` in place of a secret,
because a reader that is an agent passes what it reads on to a provider. Only
a key with the `admin` scope gets the stored text. Without configured keys
every answer is masked; the stored records never change.

Masked are:
- values after a name such as `password`, `secret`, `api_key`, `access_token`,
  `cookie` or `authorization`, in JSON, `NAME=value`, command flags, header
  lines and "my password is …";
- known key formats (OpenAI, GitHub, GitLab, Slack, AWS, Google, Hugging Face,
  npm, Stripe, Telegram bots, this gateway, JSON web tokens), bearer and basic
  credentials, private key blocks, and passwords in URLs;
- a streamed `response_body`, which is replaced by a pointer to
  `response_text`, since a secret split over its pieces could not be found.

Masking can miss a secret that has neither a telling name nor a known format,
a secret split over several raw capture frames, one that is encoded, and one
described in words. It is a safety net, not a reason to paste secrets.

```sh
# Newest requests plus a status summary; filter to what did not get an answer
curl -s 'http://127.0.0.1:8080/v1/audit/requests?unanswered=1&limit=20' | jq
# Evidence export pagination: limit is capped at 1000; offset is zero-based
curl -s 'http://127.0.0.1:8080/v1/audit/requests?limit=1000&offset=1000' | jq
# Requests of one client
curl -s 'http://127.0.0.1:8080/v1/audit/requests?client=hermes' | jq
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
same auth as the rest of `/v1/audit/*` and must never be filed publicly.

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

### Improvement loop from real traffic

Triage covers failures. `scripts/evolve.py` covers how well and how fast
real work is served, and whether filed problems are still happening.

```sh
python3 scripts/evolve.py                          # collect, then print the report
python3 scripts/evolve.py --since-ms A --until-ms B  # report on one task run
python3 scripts/evolve.py --file                   # also file, comment and close issues
```

1. **Collect.** Each finished chat request becomes one row in
   `~/.chat-gateway-evolve/rows.jsonl` (0600). A row holds only numbers and
   fixed-vocabulary tokens: sizes, durations, providers tried, failure
   reasons, tool outcome, nudges, routing and waits. Prompt and reply text
   are never copied. Each row names the build that served it. The current
   build comes from `/health`; earlier builds are dated by their merge
   commit on `main`. A merge is not always deployed at once, so traffic
   between a merge and its deploy can be credited to the wrong build
   (#2055).
2. **Detect.** Signals for the build that is running now, or for the whole
   window when it has too little traffic. Issues are filed only from the
   running build's own rows, once it has served at least four times the
   minimum sample (20 requests by default); below that the report says that
   nothing is filed:
   - `refusal_rate`: share of attempts a provider refused, per prompt size
     (under 32 KB, 32–64 KB, 64 KB and over); fires at 20 %.
   - `slow_turns`: median seconds of answered single-attempt turns per
     provider and prompt size; limits 45, 75 and 120 s.
   - `nudge_rate`: share of tool turns that needed the tool nudge; 10 %.
   - `failover_rate`: share of requests that needed another provider; 15 %.
   - `availability_wait`: requests that waited for a provider; 10 % of
     requests with a median wait of 10 s or more.
   - `client_invalid_calls`, `client_tools_left_out`, `client_history_left_out`:
     tool turns of one client whose call could not be used (10 %), that did
     not show the model every tool (20 %), or that left out part of the
     conversation (30 %), per client and provider (#2336). The issue names the
     client only if it is `hermes` or `opencode`.
   - `latency_regression`: time per prompt KB on the latest build against
     the build before it; 1.3 times or more.

   A detector judges a key only with at least 5 requests (10 for rates over
   all requests), and a signal needs at least 2 affected requests.
3. **Evaluate.** Signals are ranked by impact: affected requests weighted by
   the time they cost. The report also has one line per build (requests,
   answered share, turns per provider, median seconds, failovers, nudges),
   so a deploy can be compared with the one before.
4. **Verify.** With `--file`, at most 3 signals a run become issues labelled
   `auto-improvement` (a comment at most once a day on an open one). A
   signal issue is closed when its detector judges the current build and
   does not fire. An `auto-detected` failure issue is closed when its
   finding has not recurred for 7 days across at least 100 real requests;
   triage files a new issue naming it if it comes back.

The loop's own requests (`audit_triage`, `self_improvement`) and isolated
provider diagnose chats (`provider_diagnose`) are labelled and left out of
everything it measures (#2333).

Fixes still go through the normal pull-request workflow; the loop only
finds, ranks and verifies. A problem of how Hermes Agent works, rather than of
the gateway, goes to [Hermes' half of the loop](HERMES_EVOLUTION.md).

Options: `--window-hours` (72), `--min-n` (5), `--quiet-days` (7),
`--min-traffic` (100), `--max-issues` (3), `--store`, and `--api-key-env`.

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
