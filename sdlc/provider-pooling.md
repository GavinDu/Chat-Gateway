# Provider Pooling Reference

The architecture the debugging and verification loops assume. Read this
before changing anything in the chat path.

## Hard limits (not tunable in code)

- **Browser threads.** Each browser thread runs one provider operation at
  a time (`worker.rs`, 30s queue deadline → `ProviderBusy`). ChatGPT has
  its own thread by default (`obscura.dedicated_provider_threads`, #1912;
  default `chatgpt`, `metaai`, `gemini`, `lumo`);
  every other enabled provider shares one, so a long generation there
  blocks the others on that thread.
- **One permit per provider.** Concurrent requests to the same provider
  serialize on the provider semaphore (`queue_timeout_seconds`, default
  30s).
- **Degraded cooldown escalates on consecutive post-admission failures**:
  15s, then 120s, then a 300s cap. Admission-stage failures (busy slot,
  rejected input, unreachable backend) always re-arm the base 15s.
  A claimed-but-failed admission extends the cooldown without serving.

## Ordering: rank, then affinity (failover and failback are structural)

- Providers sort by `priority` ascending (MetaAI 2 before ChatGPT 4);
  `model=auto` resolves to all enabled providers in that order (or rotates
  it with `pool_strategy: round_robin`).
- Then two content-free demotions, each recorded as an audit span:
  `prompt_size_routing` moves ChatGPT behind the others for a new
  conversation whose prompt exceeds 32,000 bytes (its editor is slow to take
  large pastes, #2031); `refusal_routing` moves a provider that refused this
  conversation or prompt shape within `refusal_memory_seconds` behind the
  others (#1951). A demoted provider is still tried when nobody else can
  serve.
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
| `timeout_seconds` (per provider) | 120; example config: 300 for Meta AI, ChatGPT and Manus, 150 for Claude | — | Absolute cap per attempt. Slow-but-alive generations die here, so size it above the longest expected task; a stall dies at the idle cutoff first. |
| `queue_timeout_seconds` | 30 | — | Per-acquire wait on the provider permit. |
| `min_request_interval_ms` | 5000 | — | Pacing between requests to one provider. |
| `daily_request_cap` (per provider) | 100 | ≥1 | Requests per UTC day, counted in memory (a restart resets it). A capped provider is skipped until UTC midnight; the audit currently records this as `candidate_skipped` (#2058). |
| `server.busy_wait_seconds` | 300 | 0–900 | How long a request whose candidates are only *busy* queues for a slot (#1984). |
| `server.refusal_wait_seconds` | 120 | 0–600 | How long a refused turn waits for a cooling alternative instead of failing after the availability budget (#1951). |
| `server.refusal_memory_seconds` | 1800 | — | How long a refusal demotes that provider for the same conversation or prompt shape. |
| `obscura.dedicated_provider_threads` | `[chatgpt, metaai, gemini, lumo]` | provider names | Providers that get their own browser thread. |
| `obscura.max_cached_provider_pages` | 6 | 1–9 | Per-thread LRU of cached provider pages. |
| `obscura.warm_pages.max_reuses_per_page` | 50 | 0–10000 | Recycle a cached page after this many completed turns; `0` disables. |
| `obscura.warm_pages.max_page_age_secs` | 21600 | 0–604800 | Recycle a cached page after this age; `0` disables. |
| `obscura.warm_pages.idle_ttl_secs` | 3600 | 0–604800 | Recycle a cached page after this idle time; `0` disables. |
| `obscura.warm_pages.in_page_new_chat_enabled` | false | bool | Master switch for in-page New chat. Keep off until a live canary. |
| `obscura.warm_pages.in_page_new_chat_providers` | `[]` | provider names | Providers allowed to try in-page New chat when the switch is on. Empty means `chatgpt`, `gemini`, and `lumo`. Qwen stays deferred. Meta AI stays ineligible until its turn selectors can see a completed reply. Leftover turns after a reset fail closed and fall back to full navigation. |
| `obscura.warm_pages.new_chat_timeout_ms` | 3000 | 100–15000 | Give up the in-page reset and cold-navigate after this wait. |
| `obscura.warm_pages.account_check_ttl_secs` | 300 | 0–3600 | Skip a recent warm ChatGPT account check; `0` always checks. |

## Modes

- **Debug a specific provider**: pin the model, optionally set
  `availability_wait_seconds: 0`. Fast failure, single candidate, no
  pool masking the signal.
- **Production**: `model: auto` + default (or higher) wait budget. The
  pool absorbs cooldowns and permit races; rank order + affinity handle
  failover/failback.

## Failure semantics (stable contract)

- All candidates busy → the request queues up to `busy_wait_seconds`;
  after that `429 provider_busy` + `Retry-After: 1`. While a non-demoted
  provider is busy, a refusal-demoted one is not used early
  (`refusal_routing_wait` span, #2044).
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
