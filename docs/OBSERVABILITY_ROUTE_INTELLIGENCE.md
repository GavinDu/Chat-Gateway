# Observability, route intelligence, and Hermes Docker management

This note challenges a research proposal for Chat Gateway "self-evolving"
operations, then ranks what is worth building. The proposal has two parts:
a custom Docker control plane for Hermes, and a first-class Observability
and Route Intelligence subsystem. The ranking uses measured impact on
answer quality (correct, complete answers, fewer failures) and latency
(end-to-end and first content). Every claim below is from this repository
at `0619b228` (`main` after PR #2340).

The live deployment is one owner's Mac mini. Chat Gateway runs in Docker
through `scripts/docker-run.sh` and, after `scripts/upgrade.py adopt`, the
zero-downtime front door. There is no Compose project in this repository.
Hermes Agent runs natively on the Mac and talks to `http://127.0.0.1:8080/v1`
([HERMES_OPERATIONS.md](HERMES_OPERATIONS.md)).

## Verdict summary

| Proposal area | Verdict | Why |
|---|---|---|
| Do not mount the Docker socket into Hermes | **Keep** | Hermes already has no socket. The gateway image is distroless and unprivileged ([DOCKER.md](DOCKER.md)). |
| Custom FastAPI/MCP Docker control plane, socket proxy, three networks | **Drop** | The real need is already covered by `upgrade.py`, the front door, and a small host command surface. Hermes is not a container. A second privileged service would add failure modes without improving answers or latency. |
| Hermes MCP tools for start/stop/restart/compose/remove | **Drop** for this deployment | Hermes' accepted change surface is one sentence of guidance ([HERMES_EVOLUTION.md](HERMES_EVOLUTION.md)). Container lifecycle belongs to the owner and `upgrade.py`. |
| One trace per request, W3C context, spans for attempts | **Keep; already largely present** | [REQUEST_AUDIT.md](REQUEST_AUDIT.md), `src/audit.rs`. Gaps are per-request routing evidence and first-content split, not a new tracer. |
| Routing decision audit with candidates, exclusions, weights | **Keep, scoped** | Attempt skips and demotions are already spans. The candidate order and the #2163 weight snapshot are not on the request. That is the first slice. |
| Separate execution audit from sampled telemetry; no secrets in ordinary telemetry | **Keep; already the design** | Audit is owner-private; `/metrics` and findings are content-free. Do not add a second store. |
| Per-layer p50–p99, TTFT, phase timings | **Keep aggregates; add per-request join** | Prometheus already has `gateway_request_ttft_ms`, `gateway_provider_ttft_ms`, and `gateway_chat_phase_duration_ms` ([METRICS.md](METRICS.md), [PERFORMANCE_TELEMETRY.md](PERFORMANCE_TELEMETRY.md)). A slow request cannot be diagnosed from histograms alone. |
| OpenTelemetry SDK, OTLP, Grafana, Tempo, dedicated UI | **Drop for now** | PERFORMANCE_TELEMETRY.md already defers the collector. A single-owner Mac does not need a second observability stack. Hermes reads `/v1/audit/*` with the audit key (#2332, PR #2340). |
| Terminal-outcome invariant | **Keep, as a derived class** | Records already close as `completed`, `stream_error`, `client_disconnected`, or `abandoned`. Timeouts currently hide inside `completed` + `outcome=error` and a `timeout@…` trail. A derived `terminal` field is enough; changing the stored status would break `scripts/evolve.py`. |
| Six-phase epic, execution graphs, continuous routing optimization | **Defer** | #2163 phase 1 still does not write the weight snapshot onto the request. Optimization without that evidence would guess. |
| Link to #1756 and #1621 | **Stale** | Both issues are closed (2026-12-13). Remaining first-content failures live in open issues such as #2080, #2217, #2261, #2339. |

## Part A — Hermes Docker management

### What the proposal asks

Three layers: Hermes, a custom control plane (FastAPI, MCP, policy, SQLite
audit, Compose deploy), `tecnativa/docker-socket-proxy`, then the Docker
host. Hermes never sees the socket. Tools range from list/inspect/logs to
compose deploy, rollback, remove, and volume delete, with approval tiers.

### What already exists

- **Install and upgrade.** `python3 scripts/upgrade.py run --ref <commit>`
  builds, checks, switches, watches, and rolls back
  ([UPGRADES.md](UPGRADES.md), PR #2328). The front door is the only
  published port. Two versions share provider leases (`src/provider_lease.rs`).
- **Local Docker helper.** `scripts/docker-run.sh` start/stop/status/logs
  ([DOCKER.md](DOCKER.md)). Loopback bind only.
- **Hermes observation, not control.** Hermes can read audit records,
  `/metrics`, and `/v1/admin/scorecard` with an `audit` key. It cannot
  change gateway state through that key ([REQUEST_AUDIT.md](REQUEST_AUDIT.md)).
- **Self-improvement.** `scripts/evolve.py` files content-free issues.
  `scripts/hermes_evolve.py` may add one guidance sentence. Neither
  restarts containers.

There is no `docker-compose.yml` in the tree. The proposal's Compose
networks (`hermes_net`, `docker_control`, `monitoring`) do not match how
this gateway is run.

### What is wrong or risky

1. **The architecture assumes Hermes and Chat Gateway are sibling
   containers.** They are not. Hermes is a native Mac process. Putting
   Hermes on `hermes_net` would be a new deployment, not a hardening of
   the current one.
2. **`POST=1` on the socket proxy is still a write API.** The proposal
   itself says this. A custom control plane in front of it is a second
   policy engine to keep correct. `upgrade.py` already refuses to install
   a candidate that fails health, identity, or watch checks.
3. **Autonomous restart/stop of "all containers"** would include the
   gateway that is serving Hermes. The proposal mentions protecting
   Hermes from stopping itself; the live risk is Hermes restarting the
   gateway mid-turn. The front door exists so upgrades do not drop
   in-flight requests. An agent restart would undo that.
4. **Volume delete and compose deploy** are owner operations. The
   session vault key and conversation database live in named volumes
   ([DOCKER.md](DOCKER.md)). A mistaken delete is unrecoverable without
   a backup.
5. **A new Python MCP service** is another process to authenticate,
   audit, and keep off the public network. The gateway already has an
   audit SQLite writer and an audit-scoped key.

### What would be worth doing later, if anything

A host-side allowlist of read-only Docker commands (`status`, `logs` of
`chat-gateway` / `chat-gateway-edge`) could help Hermes diagnose "the
gateway is down". That is a small script with the owner's existing Docker
CLI, not a control plane. Lifecycle stays with `upgrade.py` and the owner.

**Verdict: drop the control plane. Keep the socket-not-in-Hermes rule.
Reuse upgrade.py.**

## Part B — Observability and route intelligence

### What already exists, and how well

**Request-chain audit (`src/audit.rs`, [REQUEST_AUDIT.md](REQUEST_AUDIT.md)).**
Every `/v1/*` request opens a record, adopts or generates a W3C
`traceparent`, and closes exactly once. Writes go through a bounded queue
(4096) to one SQLite writer; a full queue drops and counts
`gateway_audit_events_dropped_total`. The request path never waits on
disk. Spans already cover dispatch, provider output, failures, waits,
refusal/prompt-size/tool-turn demotion, and consumer boundaries
(`first_observed_ms` on `reducer_finished`). Content stays in the
owner-only database. This is the tracing foundation the proposal asks to
build.

**How well:** good for "what happened to this request". Weak for "why
this provider, and where did the first-content time go". `/health` shows
shadow routing weights (#2163 phase 1, `src/api/health.rs`,
`src/routing_weights.rs`), but the request record does not. Phase
histograms exist; they are not joined to the request id.

**Metrics (`src/metrics.rs`, [METRICS.md](METRICS.md)).** Request TTFT
(handler start to first backend content), provider TTFT, chat phases
(`pacing`, `slot`, `provider_context`, `backend_admission`,
`persistence`), provider work, completion tail, browser loop lag, Meta AI
step timings. Labels are bounded. This is the right aggregate surface.

**Scorecard and provider status.** `/v1/admin/scorecard` scores answered
conversations per 100. `/v1/admin/provider-status` reports recent
performance windows from the audit (`src/audit/provider_stats.rs`).

**Findings, triage, evolve.** Unanswered requests and failed attempts
become content-free findings (#1971). `scripts/audit_triage.py` and
`scripts/evolve.py` file issues. Open quality/performance evidence
includes:

| Issue | Signal |
|---|---|
| [#2345](https://github.com/GavinDu/Chat-Gateway/issues/2345) | answered 6 of 11 chat requests in the last hour |
| [#2339](https://github.com/GavinDu/Chat-Gateway/issues/2339) | ChatGPT under-32k median 50.92 s (threshold 45) |
| [#2080](https://github.com/GavinDu/Chat-Gateway/issues/2080) | first-event wait matched the client timeout; audit said `client_disconnected`, not provider timeout |
| [#2217](https://github.com/GavinDu/Chat-Gateway/issues/2217) | Qwen first-stream-event timeouts and delivery_unknown |
| [#2074](https://github.com/GavinDu/Chat-Gateway/issues/2074) | daily cap labelled `candidate_skipped` (handler now records `daily_cap` on the trail; the issue is still open) |
| [#2163](https://github.com/GavinDu/Chat-Gateway/issues/2163) | weighted routing; phase 1 asked for the weight snapshot on the audit record |

**Closed telemetry issues the proposal still cites.** #1756 and #1621
were ChatGPT observation gaps. They closed on 2026-12-13. ChatGPT attempt
diagnostics and the metadata network tap remain
([PERFORMANCE_TELEMETRY.md](PERFORMANCE_TELEMETRY.md)). They are not a
reason to start a new tracing epic.

### What is genuinely missing and valuable

1. **Per-request routing decision.** Candidate order after priority,
   prompt-size, refusal, and tool-turn demotion; `pool_strategy`; the
   shadow weight snapshot. Without this, #2163 cannot be evaluated from
   the audit, and a low answer rate (#2345) cannot say whether the first
   candidate was already demoted or unavailable.
2. **Per-request first-content split.** Gateway request TTFT versus
   provider attempt TTFT. Aggregates exist; a 50 s ChatGPT turn (#2339)
   cannot be attributed to pacing/slot versus provider generation from
   the request record. `attempt_dispatched` already stores `queue_ms`.
3. **Per-request phase spans** for the same phases Prometheus already
   records, so one request's wait is visible next to its routing
   decision. Must stay off the disk path (existing audit queue).
4. **Derived terminal class** on the audit answer: `completed`,
   `timed_out`, `failed`, `client_disconnected`, `abandoned`,
   `stream_error`, `in_flight`. Stored `status` stays unchanged so
   evolve/scorecard keep working. This makes #2080-style endings
   countable when the trail contains `timeout@`.
5. **Invariant tests** that every accepted audited chat request closes,
   and that a successful scripted turn carries routing and first-content
   evidence with no prompt text in those new spans.

These five improve diagnosis of failures and slow turns. They do not by
themselves make answers faster. Speed work stays on the measured
bottlenecks (completion tail, composer waits, first-event deadlines).

### What is overbuilt for this deployment

- A new OpenTelemetry pipeline, OTLP exporter, Grafana, Tempo, and a
  trace-explorer UI. Hermes and the owner already query
  `GET /v1/audit/requests/{id}`. PERFORMANCE_TELEMETRY.md already says
  not to put an exporter on the chat path.
- Ten named streaming timestamps and inter-chunk gap histograms as a
  first epic. Useful later for SSE stall diagnosis; not the first slice.
- Counterfactual "predicted versus actual" routing quality. Weights are
  shadow-only; routing still uses `priority` or `round_robin`
  (`src/config.rs`). Counterfactuals before phase 2 of #2163 would
  score a policy that is not in production.
- A separate observability test crate and a six-phase program. The
  existing `request_audit` router tests and `scripts/check_invariants.py`
  are the right place for the new proofs.
- Browser-pool lease-wait waterfalls beyond the existing `slot` phase
  and page-lock histograms, until a request record shows slot wait
  dominating.

### What is wrong or risky

- **A second telemetry store** would split the evidence evolve.py and
  Hermes already read.
- **Putting prompts, cookies, or tokens in "ordinary telemetry"** would
  violate the public-repo rule. New spans must stay content-free.
- **Synchronous export or UI rendering on the request path** would add
  latency. The audit queue already drops rather than blocking.
- **Replacing audit `status` with `timed_out` / `cancelled`** would
  change findings, scorecard classes, and evolve rows.
- **Letting an LLM diagnose before deterministic rules** inverts the
  current design: findings and evolve detectors run on numbers first;
  the model sees redacted structure only (#1975).

## Prioritized plan

Ranked by expected effect on answer quality and first-content latency.
Each step is independently testable.

### P0 — first slice (this change)

1. Record a content-free `routing_decision` span: model, pool strategy,
   candidate order, prompt size, shadow weights.
2. Record `chat_phase` spans for the existing phase names, joined by
   request id.
3. Record `first_content_timing` with `request_ttft_ms`,
   `provider_ttft_ms`, and `gateway_before_provider_ms`.
4. Expose derived `terminal` on audit reads; prove every accepted
   audited chat request closes.
5. Document the fields in [REQUEST_AUDIT.md](REQUEST_AUDIT.md). No UI,
   no OTLP, no routing-policy change.

Acceptance: scripted JSON and SSE turns show the new spans; failover
records the candidate list that was actually tried; new spans contain no
prompt text; audit drop counter stays the backpressure path; fmt,
clippy, tests, and `scripts/check_invariants.py` pass.

### P1 — use the evidence (follow-up issues)

6. Teach `scripts/evolve.py` to report per-build request TTFT versus
   provider TTFT and timeout terminals, so #2339-style slow turns name
   the wait versus the provider.
7. Finish #2163 phase 1 evaluation from the new `routing_decision`
   spans (success, TTFT, failovers) before enabling weighted routing.
8. #2080: first-event deadline below the client timeout, so hangs
   become provider timeouts instead of `client_disconnected`.

### P2 — only after P0/P1 evidence

9. Optional read-only host helper for gateway container status/logs.
10. SSE inter-chunk gap on the request record, if stall findings need it.
11. Weighted routing (#2163 phase 2) only if the shadow comparison wins
    on answer rate and TTFT.

### Explicitly not planned

- Custom Docker control plane, socket proxy, Hermes Compose management.
- OpenTelemetry collector, Grafana, Tempo, observability UI.
- Continuous LLM routing optimization.
- New work on closed #1756 / #1621.

## Privacy and critical path

New spans carry provider names, counts, durations, strategy names, and
weight components. They do not carry prompts, answers, cookies, tokens,
or provider error text. They use the existing audit span queue. If the
queue is full, the span is dropped and counted; the chat request
continues.

## First-slice measurement

Scripted JSON turns through the production chat handler, audit enabled,
debug build, n=40 sequential requests. Provider time is near zero, so
this is gateway and audit overhead, not live first-content.

| Build | Run | p50 ms | p95 ms | max ms |
|---|---|---|---|---|
| `main` `0619b228` | 1 | 243.2 | 263.2 | 485.2 |
| `main` `0619b228` | 2 | 157.1 | 408.3 | 412.3 |
| this slice | 1 | 200.2 | 449.9 | 463.1 |
| this slice | 2 | 271.0 | 294.9 | 298.8 |

The run-to-run spread is larger than any difference between the two
builds. The new spans did not show a reliable latency change on this
fixture. Live provider TTFT was not measured here.
