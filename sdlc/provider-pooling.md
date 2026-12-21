# Provider Pooling Reference

The architecture the debugging and verification loops assume. Read this
before changing anything in the chat path.

## Hard limits (not tunable in code)

- **One global browser operation gate.** The worker runs a single provider
  operation at a time across ALL providers (`worker.rs`, 30s queue
  deadline → `ProviderBusy`). A 120s MetaAI generation blocks ChatGPT
  attempts no matter what the pool does; each blocked pass burns up to
  30s of wait budget.
- **One permit per provider.** Concurrent requests to the same provider
  serialize on the provider semaphore (`queue_timeout_seconds`, default
  30s).
- **Degraded cooldown escalates on consecutive post-admission failures**:
  15s, then 120s, then a 300s cap. Admission-stage failures (busy slot,
  rejected input, unreachable backend) always re-arm the base 15s.
  A claimed-but-failed admission extends the cooldown without serving.

## Ordering: rank, then affinity (failover and failback are structural)

- Providers sort by `priority` ascending (MetaAI 2 before ChatGPT 4);
  `model=auto` resolves to all enabled providers in that order.
- A conversation's previous provider is moved to the front (affinity),
  but the rest of the list stays — failover still tries the next
  routable candidate on pre-content errors.
- Every pool pass re-evaluates in rank order, so when the higher-rank
  provider recovers it is retried first: failback is automatic, no
  state machine needed.
- **Pinned models (`metaai/meta-ai`) restrict the pool to one provider
  by design.** Multi-provider pooling requires `model=auto`. `auto`
  keeps the provider page's default model (no UI model switch).

## Knobs

| Knob | Default | Range | Effect |
|------|---------|-------|--------|
| `server.availability_wait_seconds` | 30 | 0–600 | Server-side hold when no candidate is routable; retries after the earliest cooldown. `0` = legacy fast-fail (use for provider debugging). |
| `server.pool_strategy` | `priority` | `priority`, `round_robin` | Candidate order. `priority` tries rank head first every request; `round_robin` rotates the starting provider so sustained load spreads across the pool (useful against per-account provider rate limits). Affinity still pins follow-ups; admission still skips unroutable entries. |
| `completion_idle_ms` (per provider) | 15000 | 1000–60000 | Stable-text fallback in the worker **plus** gateway stall cutoff (quiet period + 30s margin, only after first content). |
| `timeout_seconds` (per provider) | 120 / 150 / 300 (metaai) | — | Absolute cap per attempt. Slow-but-alive generations die here, so size it above the longest expected task; a stall dies at the idle cutoff first. |
| `queue_timeout_seconds` | 30 | — | Per-acquire wait on the provider permit. |
| `min_request_interval_ms` | 5000 | — | Pacing between requests to one provider. |

## Modes

- **Debug a specific provider**: pin the model, optionally set
  `availability_wait_seconds: 0`. Fast failure, single candidate, no
  pool masking the signal.
- **Production**: `model: auto` + default (or higher) wait budget. The
  pool absorbs cooldowns and permit races; rank order + affinity handle
  failover/failback.

## Failure semantics (stable contract)

- All candidates busy → `429 provider_busy` + `Retry-After: 1`.
- Budget exhausted with recovery expected → **`429`** with
  `Retry-After: <earliest pool cooldown, seconds>` (escalated up to 300s
  after consecutive post-admission failures; code stays
  `provider_unavailable`). 429 is deliberate: OpenAI clients honor the
  hint on 429 and ignore it on 5xx, so this is what actually stops the
  hot-loop. Login-gated exhaustion stays `502` with no hint, since waiting
  cannot help.
- `Timeout` errors are retryable; `needs_login` never waits; login-gated
  pools fail fast immediately.
- Pool waits are logged (`all pool providers cooling down…`) with
  `availability_wait` phase metrics on the pool head — the operations
  trail for any "why did this take 40s" question.
