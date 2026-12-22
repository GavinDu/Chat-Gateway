# Provider benchmarks

The repository currently contains two complementary probes. Neither can report
browser-page RSS or isolate provider-switch overhead until the gateway exposes
a stable per-provider measurement/control-plane interface. Do not interpret
synthetic timings as provider performance.

## Recommended gateway probe (Rust)

Run an offline smoke test:

```sh
cargo run --locked --example provider_bench -- --fake --smoke
```

For a live, explicitly configured gateway:

```sh
cargo run --locked --example provider_bench -- \
  --url http://127.0.0.1:8080/v1/chat/completions \
  --api-key "$CHAT_GATEWAY_API_KEY" \
  --model chatgpt/<configured-model> \
  --providers chatgpt,claude \
  --iterations 20 \
  --pid "$(pgrep -n chat-gateway-rs)"
```

Live mode sends requests to the supplied gateway URL and reports total request
time and time to the first non-empty streamed content delta. The Rust harness
also prints per-provider median and p95 total/TTFT summaries so alternating
provider samples are not hidden by a single aggregate statistic. Pin the model to a
provider using `<provider>/<model>`; the example alternates the provider list.
`provider_switch_ttft_ms_median` is the TTFT of a request immediately after the
provider name changes. It includes provider startup/queue/network/upstream work
and is **not** an isolated switch-cost measurement. When `--pid` is supplied,
RSS is read for that process; this is gateway-process RSS, not per-page RSS.
Without `--pid`, RSS is `n/a`.

Fake mode starts a local synthetic SSE endpoint with a fixed delay. It validates
the request and measurement path only. Its fake gateway-overhead value is a
calculation against that configured delay, not a production estimate.

## JSON reporting probe (Python)

Run repeatable offline reporting:

```sh
python3 scripts/provider_bench.py --mode fake --iterations 20
```

For a live OpenAI-compatible endpoint:

```sh
export CHAT_GATEWAY_BENCH_ENDPOINT=http://127.0.0.1:8080/v1
export CHAT_GATEWAY_BENCH_API_KEY=...
export CHAT_GATEWAY_BENCH_MODEL=...
python3 scripts/provider_bench.py --mode live --iterations 10
```

The Python fake mode reports synthetic TTFT and switch timings. Python live mode
reports TTFT only; its RSS fields describe the Python benchmark process, not the
gateway or browser pages. The JSON includes a UTC timestamp, Python version,
platform identifier, sample count, median and p95. Add the gateway revision,
host/OS details, provider, model and endpoint class when publishing results.
Never commit credentials or raw prompts.

## Measurement contract

| Measurement | Available today | Interpretation |
|---|---|---|
| TTFT | Rust live and Python live | End-to-end request-to-first-content latency |
| Total request time | Rust live | End-to-end request duration |
| Provider switch | Rust alternating-provider sequence; Python fake only | Rust value is next-provider TTFT, not isolated switch cost; Python is synthetic |
| RSS | Rust with `--pid`; Python own process | Process RSS only; not per-provider page RSS |
| Gateway overhead | Rust fake only | Synthetic delay subtraction; not a live decomposition |

For publishable measurements, record the exact gateway commit, host/OS/CPU,
provider, configured model, iteration count, warm/cold state, and whether the
run was fake or live. Keep raw credentials and prompts out of reports.

This protocol separates repeatable offline memory measurements from measurements
that require a live, authenticated browser-backed provider. Do not compare live
runs unless the machine, provider, session state, configuration, and warm/cold
start conditions are recorded.

## Offline memory baseline

Use the repository's isolated SQLite microbenchmark:

```sh
cargo bench --locked --bench memory_sqlite
```

For a short smoke run:

```sh
cargo bench --locked --bench memory_sqlite -- --smoke
```

The benchmark creates a unique temporary directory and database. It reports
sample count, average, p50, p95, and throughput for SQLite turn writes, context
construction, provider/tab lookups, and conversation deletion. These values
measure the memory layer only; they are not provider TTFT or browser startup
measurements.

## Live provider measurement protocol

Only run against providers that are enabled intentionally, whose terms permit
the intended automation, and for which a valid session has been established.
Do not include cookies, tokens, prompts, or response bodies in benchmark output.

1. Record the git commit, OS/CPU/RAM, Rust version, provider ID, configuration
   (with secrets removed), and whether the browser worker and provider session
   were warm or cold.
2. Start the gateway and confirm `/ready` succeeds. Record process RSS after
   warm-up and after a fixed idle interval.
3. Send a fixed, non-sensitive prompt using the same model and output limit for
   each sample. Record request start, first streamed token, and completion time.
   Report TTFT and total latency as p50/p95, with sample count and failures.
4. Measure provider switching separately: alternate between two deliberately
   enabled providers using the same prompt and report the first request after
   each switch separately from steady-state requests.
5. Repeat the run at least three times and report each run; do not pool results
   across different machines, provider session states, or configuration.
6. Stop the gateway cleanly and preserve only aggregate measurements.

The loopback `/metrics` endpoint exposes request timing, provider queue wait,
TTFT, provider work, total chat duration, and estimated gateway overhead. When
available, use these counters to cross-check client-side timing. The metrics
endpoint is loopback-only and may require an admin-scoped API key when key
authentication is enabled.

### Reproducible concurrency sweep

Run the opt-in live harness against one deliberately enabled, authenticated
provider. It sends independent conversations at concurrency 1, 2 and 4 by
default, measures end-to-end TTFT from request submission, total latency,
failures, and optional before/after gateway RSS:

```sh
CHAT_GATEWAY_API_KEY=<local-api-key> \
python3 scripts/provider_concurrency_benchmark.py \
  --provider chatgpt --model <provider-model> --samples 8 --pid <gateway-pid>
```

Use a non-sensitive test account and prompt. The harness validates the
gateway's provider identity header and a successful SSE `finish_reason: stop`
followed by `[DONE]`. The HTTP client refuses redirects and rejects non-local
cleartext gateway targets. Output contains
aggregate timing/failure counts only; it does not print prompts, response text,
cookies or credentials. With `--pid`, RSS includes before/after snapshots and a best-effort sampled
peak at 50 ms intervals for the **gateway process only**. These are not
browser page-process RSS measurements. Run at least three times per machine/session state and keep
provider-specific results separate. A nonzero exit indicates one or more
failed requests; do not silently discard failures when comparing latency.

### Provider-switch latency sweep

Measure first-request latency after changing providers separately from a
same-provider follow-up. Supply an ordered sequence with explicit provider/model
pairs. All steps in one repetition reuse the **same gateway conversation ID**
across providers, including after an unsuccessful step; a new conversation
starts for each repetition. This measures gateway-level handoffs rather than
unrelated per-provider conversations. Upstream thread reopen still needs
separate authenticated verification.

```sh
CHAT_GATEWAY_API_KEY=<local-api-key> \
python3 scripts/provider_switch_benchmark.py \
  --step chatgpt=<chatgpt-model> \
  --step claude=<claude-model> \
  --step chatgpt=<chatgpt-model> \
  --step gemini=<gemini-model> \
  --step gemini=<gemini-model> \
  --repeat 3
```

The report separates initial provider requests, first requests after a provider
switch, and same-provider follow-ups. It includes p50/p95 TTFT and total latency
plus failure counts. It never prints prompts, response text, credentials or
conversation IDs. Run only against deliberately enabled, authenticated
providers; compare like-for-like model and session conditions. Use consecutive
same-provider steps to measure actual same-provider follow-up latency.
Failed requests
make the command exit nonzero and are not silently dropped from the failure
report.

## Reporting template

| Field | Value |
|---|---|
| Commit / run date | |
| Machine / OS / Rust version | |
| Provider and model | |
| Warm or cold browser/session | |
| Sample count / failed requests | |
| TTFT p50 / p95 | |
| Total latency p50 / p95 | |
| Provider-switch first-request p50 / p95 | |
| RSS after warm-up / idle | |
| Notes / deviations | |

Do not publish a result table with empty measurements represented as zero. Mark
unmeasured fields as unavailable and keep live-provider results separate from
the offline SQLite baseline.
