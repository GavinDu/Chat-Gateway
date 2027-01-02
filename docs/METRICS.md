# Gateway metrics and request logs

The gateway exposes Prometheus text metrics at `/metrics`. When API-key
authentication is enabled, this endpoint requires a key with the `admin` or
`audit` scope. Keep the listener loopback-only; metrics are operational diagnostics,
not a public endpoint.

The `gateway_provider_session_state` gauge emits four one-hot samples per configured provider, with the bounded `state` values `unknown`, `ready`, `needs_login`, and `degraded`. A value of `1` marks the current state and the other three values are `0`. Provider names are configured labels; never add conversation IDs, URLs, or session error details to these labels. `unknown` means no recognized state is currently recorded, not that a live health probe succeeded.

## Interpreting latency

Use the bounded provider and outcome labels to compare request volume and
handler latency. Queue wait measures time waiting for the provider slot;
time to first token (TTFT) measures the delay until the first response content;
provider work measures the browser/provider portion; total chat duration
includes the request lifecycle. Gateway overhead is an estimate derived from
the measured intervals, not a separate upstream measurement.

Histogram buckets are intended for aggregate latency analysis. Do not infer
per-conversation traces from these metrics: conversation identifiers,
prompts, response bodies, API keys, and authorization headers must never be
metric labels or structured-log fields.

## Request completion logs

Each completed HTTP request emits a structured log entry containing the
request ID, HTTP method, normalized route, status code, and elapsed duration.
Provider attempts also emit a structured completion entry with the same request
ID, provider name, queue wait, TTFT (when available), provider-work duration,
total chat duration, and success/error outcome. These entries deliberately omit
prompt text, response bodies, conversation IDs, API keys, and session details.
Use the request ID to correlate a client report with its provider timing. Avoid
enabling debug logging in production without reviewing the provider/session
privacy implications.

## Operational checks

- Scrape `/metrics` only from a trusted local monitoring process.
- Confirm admin-scope enforcement when authentication is enabled.
- Alert on elevated provider failures and queue/handler latency rather than
  individual prompt content.
- Treat gateway-overhead values as estimates and compare them with the
  queue, TTFT, provider-work, and total-duration measurements together.

Relay session imports expose `gateway_relay_session_import_phase_ms` with fixed
`phase` values `queue`, `persist`, `activate`, `total`, and `activation_tail`.
The activation tail measures work still holding the browser gate after a timed-out
HTTP import response; do not add it to HTTP response latency. These metrics carry
no provider names, cookie values, session identifiers or URLs.

`gateway_provider_timeout_total` separates `submission`, `first_content`, and
`generation` timeouts. The first-content phase follows acknowledged submission but
has no fresh assistant content; generation means partial content arrived before
the shared deadline expired. None is evidence of a successful answer.

## Browser-thread loop lag

Provider pages run on browser threads (each a single Tokio `LocalSet`, because
Obscura pages are not `Send`). By default ChatGPT, Meta AI, Gemini and Lumo
each have their own thread and remaining providers share one
(`obscura.dedicated_provider_threads`, #1912).
Synchronous work on a thread, such as a long `page.evaluate`, a page script
forcing layout or V8 garbage collection, delays every provider on that thread.
A monitor ticks on each thread every 100 ms and records how late each tick ran
(#1833), labelled `shard` (`chatgpt` or `shared`):

- `gateway_browser_loop_lag_seconds`: histogram of tick lag. An idle or healthy
  thread stays in the lowest bucket. It is absent until the browser worker has
  started.
- `gateway_browser_loop_lag_max_seconds`: the worst lag since process start.
- `gateway_browser_loop_stalls_total`: ticks that were at least 1 s late. Each
  one also logs `browser thread event loop stalled; all provider pages were
  blocked` with `lag_ms`.

While a stall is still in progress (no tick for 1 s), a sampler thread logs
`browser thread stall in progress; sampling` and then what the thread is
doing, without stopping it (#1912):

- `browser stall inside a native op` with `op`: a synchronous engine op.
- `browser stall stack` with `frames`: the executing script frames, as
  `function@script-file:line:column` (the file name's last path segment only).
- `browser stall: no JavaScript executing (native or host code)`: gateway or
  engine Rust code, such as layout.

No arguments, source text or page content are logged.

The only label is the bounded `shard` name: lag belongs to a thread, not to one
request. To find which provider's work caused a stall, read them together
with the per-provider `gateway_poll_tick_ms`, the Meta AI step durations and
the `V8 watchdog overrun` log lines. Material lag (stalls during normal use)
on the shared shard means a provider there needs its own thread; add it to
`obscura.dedicated_provider_threads`.

## Render-path telemetry

The embedded engine records, per browser thread, how each layout read was
served (#1918). The gateway drains it about once a second, labelled `shard`:

- `gateway_render_rebuild_seconds{shard,path}` (histogram) and
  `gateway_render_rebuild_max_seconds{shard,path}`: synchronous prepared-render
  rebuilds, the unit a script pays when it reads layout after a DOM change.
  `path` is one of:
  - `no_queries`: the stylesheet has no container queries;
  - `inactive_queries`: container queries exist but none is active;
  - `query_fast_path`: one pass from the previous stable container geometry,
    reusing undirtied styles;
  - `query_fast_path_full`: the same one pass with a full cascade, when the
    previous styles could not be reused (see the fallback reasons below);
  - `query_fast_path_miss`: the fast path was tried but geometry changed;
  - `query_converged`: ordinary multi-pass container-query convergence;
  - `unknown`: a rebuild with no recorded layout.
- `gateway_render_layout_reads_reused_total{shard}`: layout reads served
  without a rebuild.
- `gateway_render_styles_total{shard,kind}`: computed styles `reused` from the
  previous cascade or recomputed (`fresh`).
- `gateway_render_style_fallbacks_total{shard,reason}`: why the previous styles
  could not be reused (`stylesheet_changed`, `animation_coverage`,
  `animation_with_broad_damage`, `style_element_changed`, `attribute_full`,
  `conservative_selector`, `relational_unrepresentable`, `restyle_all`).
  `restyle_all` is a change the page runtime could not describe node by node
  (a replaced stylesheet, a CSSOM edit, an unrepresentable DOM mutation): every
  style is recomputed, but the previous container geometry is kept. Builds before #1918's
  shadow-scope change also reported `shadow_scope` for any document with a
  shadow root; now only shadow trees, their hosts and host subtrees are
  recomputed.
  Both animation reasons mean animation damage was present and the dirty set
  reached half the retained styles: `animation_coverage` when the animated
  subtrees alone reach it, `animation_with_broad_damage` when other mutations
  made it broad.
- `gateway_render_stylesheet_reparses_total{shard}`: layouts that re-parsed the
  author stylesheet because it changed.
- `gateway_render_resets_total{shard,reason}`: times the page runtime dropped
  its whole retained scene, so the next layout had no styles or container
  geometry to start from (a `query_converged` rebuild). Reasons:
  `mutation_queue`, `resource_queue`, `waapi_queue`, `animation_sample`,
  `animation_reset`, `viewport`, `media`, `hover`, `url_changed`,
  `navigation`, `dom_taken`. Replaced or removed stylesheets, CSSOM edits and
  DOM changes the planner cannot represent keep the scene and are counted as
  the `restyle_all` style fallback instead; builds before that change reported
  them here as `stylesheet_replaced`, `stylesheet_removed`, `cssom` and
  `mutation_<command>`.

`CHAT_GATEWAY_RENDER_ANIMATIONS=settled` (the Docker image default) draws every
CSS animation at its resting state: a finite animation at its end (fill-mode
value or base style), an infinite one at its base style. Animations then never
trigger restyles, which removes animation-driven rebuilds and the
`animation_*` fallbacks. Provider pages are never displayed, and the embedded
engine fires no animation events, so page scripts see only the resting
styles. Unset or `live` advances animations with document time.

All labels are fixed engine strings. No node ids, selectors, URLs or page text.

## Performance measurement contract

See [the telemetry design and metric catalog](PERFORMANCE_TELEMETRY.md) for phase
boundaries, client/server differences, instrumentation coverage and the experiment
protocol. HTTP handler time stops when the response object is returned; it is not
full SSE completion time. Existing histograms keep millisecond units and now have
finite buckets through 300 seconds so Meta AI's long tail is observable.

Additional measurements:

- `gateway_chat_input_requests_total{kind,transport}` counts validated API inputs.
  Kind is a bounded, untrusted client hint from `X-Chat-Gateway-Request-Kind`;
  `primary`, `title`, `compaction`, `generate`, `canary`, `audit_triage`,
  `self_improvement`, `provider_diagnose`, or `unspecified`. Diagnose chats
  do not go through `/v1/chat/completions`, so they are not counted here.
- `gateway_request_ttft_ms{provider,kind,transport}` measures request start to first
  backend content availability, including pacing and queues. It does not measure
  the browser UI rendering that content or a JSON client's full response.
- `gateway_chat_phase_duration_ms{provider,phase}` separates `pacing`, `slot`,
  `provider_context`, `backend_admission` and `persistence`. Phases can nest:
  backend admission is inside provider work. Returned errors are observed too.
- `gateway_audit_requests_closed_total{status}` counts audit records closed
  per final status (`completed`, `stream_error`, `client_disconnected`) plus
  `unanswered` for every record that did not deliver a successful answer.
  `gateway_audit_events_dropped_total` counts audit events lost to a full
  writer queue; it should stay 0 (see docs/REQUEST_AUDIT.md).
  `gateway_audit_records_evicted_total{reason}` counts records removed by
  each retention bound (`age`, `count`, `bytes`), and
  `gateway_audit_stored_bytes` is the content the audit ring held at its
  last sweep (bounded by `audit.max_bytes`).
  `gateway_audit_findings_total{kind}` counts failure occurrences the
  findings engine classified (`request`: unanswered requests; `attempt`:
  failed provider attempts, including ones failover hid; `telemetry`:
  detector windows that fired; #1971).
- `gateway_provider_completion_decisions_total{provider,reason}` distinguishes
  `idle_grace` from `explicit_signal`. A browser decision is not proof of durable
  API success; use the existing canonical provider outcome counter as well.
- `gateway_provider_tool_use_total{provider,tool}` counts calls a provider
  made to its own tools during a turn: code execution, connectors, browsing.
  `tool` is the provider's tool name, or `other` when that name is not a
  short safe label. ChatGPT reports these in its conversation stream. They
  are never delivered as the answer, and they run outside the gateway, so a
  call to a connector can act on real accounts (#1872, #1984). The
  `provider_tool_use` detector turns any increase into a finding.

`gateway_overhead_ms` includes pacing and other residual work; it is not a CPU
measurement. Request IDs remain in logs, never metric labels. Benchmark reports
retain failures, completion validation and sample counts rather than reporting
small-sample percentile estimates as service-level guarantees.
