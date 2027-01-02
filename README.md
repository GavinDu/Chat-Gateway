# chat-gateway-rs v2.0.0 - Obscura Native

An OpenAI-compatible chat API in front of browser chat websites, with a
unified conversation memory, automatic failover, OpenAI tool calls for coding
agents, and a request audit that records every request for automatic issue
detection. It runs on the **embedded Obscura engine** (the `obscura` crate
linked in-process; no external browser process).

Adapters exist for **9 providers**: Qwen, Meta AI, Claude, ChatGPT, Gemini,
Grok, Mistral, Perplexity and Manus. **ChatGPT and Meta AI** are the ones in
active use and verified live, including OpenCode agent runs through
`model: auto`; the others are disabled by default and unverified here
([OPENCODE_OPERATIONS.md](docs/OPENCODE_OPERATIONS.md#what-each-provider-can-do)).
All documentation is listed in [Documentation](#documentation) at the end.

## Quick start

For repeatable provider acceptance, use the
[provider verification standard](docs/PROVIDER_VERIFICATION_STANDARD.md) and
[required run inputs](docs/PROVIDER_VERIFICATION_INPUTS.md). They cover Chrome
capture, Obscura execution, JSON/SSE delivery and recovery for all nine providers.

**Interactive provider login:** the separately supported [Replit-native browser
runtime](browser-login/README.md) uses sandboxed Playwright Chromium, CDP frames
and an encrypted vault. The default distroless Docker image does **not** package
this runtime and explicitly rejects embedded-browser admission; its extension
relay remains a separate option. Never expose the native login listener publicly.

```bash
cp config.example.yaml config.yaml
# Read docs/PROVIDERS_POLICY.md and enable only providers whose terms
# permit your intended use. The example enables Manus only; the other
# eight providers start disabled. Linking a browser session is separate.
# Existing config.yaml files are never replaced by this copy command.
cargo run -- --config config.yaml
```

The server listens on `server.port` (default 8080, `PORT` env overrides).


## Security boundary: local login relay

The gateway binds to `127.0.0.1` only by default. This is intentional: the
login UI and `/login/api/*` endpoints can control provider browser sessions
and persist reusable authentication material, so they are **local-machine
control surfaces**, not a remotely accessible login service.

The supported Docker helper has one explicit exception: the process binds to
the container interface only when `CHAT_GATEWAY_DOCKER_LOCAL_BIND=1` is set,
and the helper publishes the port exclusively on host loopback
(`127.0.0.1:<port>:<port>`). Do not change that publication to `0.0.0.0`,
a LAN address, a reverse proxy, or a tunnel. The Docker option exists so a
normal host Chrome/Firefox browser and the local browser extension can reach
the container without exposing the login control plane to the network.

The HTTP middleware also rejects requests whose `Host` is not an explicit
loopback authority, rejects unsafe `Origin` values, and rejects cross-site
Fetch Metadata for login API routes. These checks defend against DNS-rebinding
and cross-site browser requests; they are defense in depth, not authentication.
Local automation clients that omit `Origin` are supported, but should only be
used by trusted local processes.

Do not expose this service through a reverse proxy, tunnel, port-forward, or container port publication unless the optional private HTTPS mode below is fully configured. Local loopback remains the default. Do not log or share provider session files: they may contain reusable authentication material.


### Optional private HTTPS remote mode

Remote mode is opt-in. It requires CHAT_GATEWAY_REMOTE_ORIGIN (exact HTTPS origin), CHAT_GATEWAY_TRUSTED_PROXY=1, CHAT_GATEWAY_API_KEY (at least 32 non-whitespace characters), and CHAT_GATEWAY_EXTENSION_ID (exact Chrome extension ID). The trusted edge must terminate TLS, strip client-supplied forwarded headers, set X-Forwarded-Proto: https, and be the only network path to the gateway process. Remote interactive /login controls remain disabled. If the hosting platform cannot guarantee these proxy and network properties, keep remote mode disabled. See docs/BROWSER_EXTENSION.md for setup.
## Docker run and external browser sign-in

The supported local Docker workflow builds the image, stores conversation data
and provider sessions in Docker-managed volumes, and keeps the AES-256-GCM
session-vault key in a separate Docker-managed volume. The key is mounted
read-only into the gateway from a private `0600` file; it is not printed or
passed as an environment value.

```bash
bash scripts/docker-run.sh init
# Edit config.yaml: enable only providers you are authorized to use.
# The example enables Manus, but init never overwrites existing config.yaml.
# If you already initialized an older copy, set the Manus provider's
# enabled: true explicitly before restart.
bash scripts/docker-run.sh build
bash scripts/docker-run.sh start
bash scripts/docker-run.sh logs
```

To enable Manus in an **already initialized** local `config.yaml` without
overwriting any other provider, run `bash scripts/docker-run.sh enable-manus`
and then explicitly `bash scripts/docker-run.sh restart`. The helper only
accepts a single existing Manus entry in the standard YAML layout; it refuses
missing/duplicate entries and never logs into Manus or starts the gateway on
its own. Sign in on the official website and link the browser session through
the extension separately, after checking your permitted usage.

### ChatGPT and Meta AI only

To enable only ChatGPT and Meta AI in an existing private `config.yaml`, run
`python3 scripts/focus_providers.py --apply`, then `bash scripts/docker-run.sh
restart`. It changes only the `enabled` flags of a standard-layout config,
saves the previous flags to an owner-private `config.yaml.focus-flags.json`,
and never enables ChatGPT or Meta AI unless they are already enabled; `--restore`
puts the saved flags back. Review the provider terms and your account
authorization first ([PROVIDERS_POLICY.md](docs/PROVIDERS_POLICY.md)).

Load the repository's `extension/` directory from `chrome://extensions`. In its popup,
enter `http://127.0.0.1:8080` and choose **Connect to gateway**. In the
current local-only Docker mode the extension connects **without a pairing code,
approval tab, or installation token**. Chrome may request permission to access
the loopback gateway origin; this browser host permission is not a gateway
authentication/pairing step. The extension remembers the local connection
across restarts. An explicit `CHAT_GATEWAY_EXTENSION_ID` can optionally pin
access to one installed extension ID.

Provider status appears in the extension and refreshes automatically. Choose
**Connect account** for a provider and grant its required permissions. On the first
connection, existing browser cookies sync in the background and the official
website opens to reuse its signed-in session or complete sign-in, including any
password, passkey, MFA or CAPTCHA. Subsequent refreshes do not open extra tabs. Later cookie changes
sync automatically. Provider sessions are encrypted in the gateway's vault;
passwords and MFA values remain on the provider website. A saved session or
browser cookies are shown separately from a verified login.

A pairing code is not needed for a current local-only connection. The legacy
`bash scripts/docker-run.sh pairing-code` command remains available for older
compatible clients and explicitly configured private remote gateways, not
for the current no-pairing local Docker mode. Provider-site sign-in and
explicit provider cookie permissions still require separate user action.

For example, `bash scripts/docker-run.sh login chatgpt` opens the provider's
normal sign-in page in the host browser. Supported provider arguments are
`chatgpt`, `claude`, `gemini`, `grok`, `qwen`, `metaai`, `mistral`,
`perplexity`, `manus`, and `lumo`. A Manus browser session still has to be
linked through the extension; this command only opens the official sign-in
website. Agent task execution and authenticated chat must be verified before
considering the provider operational.

The browser extension currently transfers cookies only. Relay localStorage
import is deliberately disabled until provider-specific storage-key
allowlists are reviewed; a provider whose authentication depends on
localStorage may therefore need additional integration before its session can
be linked successfully. The extension's cookie permissions are provider
scoped; grant only the provider domains you intend to link.

Useful commands:

```bash
bash scripts/docker-run.sh status
bash scripts/docker-run.sh logs
bash scripts/docker-run.sh stop
bash scripts/docker-run.sh restart
```

The data, session, and vault-key volumes are named
`chat-gateway-data`, `chat-gateway-sessions`, and
`chat-gateway-vault-key` by default. Back up the session and key volumes
together: encrypted session files cannot be recovered without the matching
key volume. Do not remove the key volume while retaining session data.
The published gateway port is host-loopback-only; never widen it.

The embedded browser keeps up to six cached provider pages by default
(`obscura.max_cached_provider_pages`, range 1–9), enough for each enabled
provider to keep its page. ChatGPT, Meta AI, Gemini and Lumo each get their
own browser thread by default (`obscura.dedicated_provider_threads`). Cached
pages recycle after `obscura.warm_pages.max_reuses_per_page` (50),
`max_page_age_secs` (21600) or `idle_ttl_secs` (3600); `0` disables that
limit. A cheap health probe runs before reuse and falls back to a cold page
open. Fresh chats still fully navigate unless
`obscura.warm_pages.in_page_new_chat_enabled` is on and the provider is listed
in `in_page_new_chat_providers`; leftover conversation turns after the reset
fail closed and fall back to that same full navigation. Qwen stays deferred.
Meta AI stays ineligible until its transcript selectors can see a completed
reply. The live canary model id for Meta AI is `meta-ai`. Other enabled providers open
on demand; idle pages are evicted and restored from the encrypted session vault
when needed. Browser-driving operations are serialized to bound transient heaps;
chat admission waits use the configured provider queue timeout. The Docker
helper also applies a 4 GiB runtime memory ceiling (including swap) so a runaway
page cannot consume the entire host VM. Override with
`CHAT_GATEWAY_MEMORY_LIMIT` and `CHAT_GATEWAY_MEMORY_SWAP_LIMIT` when deploying
with a different measured memory budget. Background
model-picker discovery is disabled by default. These settings reduce repeated
SPA loads and memory pressure without deleting saved sessions.

`/health` reports session observations separately from
`successful_chat_observed`, which records whether a completed chat has been
observed for that provider in this gateway process. `ready` / routable state
alone does not establish successful chat. A background composer probe does not
clear a recorded failed-chat cooldown.

## API (OpenAI compatible)

- `GET /health` - status, build commit, configured providers and their session state
- `GET /ready` - 200 when at least one enabled provider is not known to need login
- `GET /v1/models` - `auto` first when at least one enabled provider is
  available, then configured aliases + discovered catalog (discovery
  is opt-in with `obscura.discover_models_on_startup: true`; configured aliases
  remain available without loading every provider app), with
  `x_gateway_capabilities` per model. `auto` is owned by `chat-gateway`
  and routes across providers
- `POST /v1/chat/completions` - streaming (SSE) or JSON, with OpenAI function tools
- `GET /v1/audit/requests`, `GET /v1/audit/requests/:id`, `GET /v1/audit/findings` -
  the request audit ([REQUEST_AUDIT.md](docs/REQUEST_AUDIT.md))
- `/v1/conversations…`, `/v1/memory/…` - conversation export and personal memory (below)
- `GET /metrics` - Prometheus metrics ([METRICS.md](docs/METRICS.md))
- `GET /v1/admin/provider-status[?provider=NAME]` - per provider: overall `status`
  (ok/degraded/unavailable/disabled), `last_issue` in one line (current session or
  challenge problem first, else the newest failure or telemetry finding, with `resolved`),
  `performance` for `last_10m`, `last_1h`, `last_1d` and `average` (all retained audit
  history): attempts, succeeded, failed, skipped, success rate, failures by reason, total
  and first-output time (mean/p50/p95), plus the full `/health` state. Content-free; admin key
- `POST /v1/admin/providers/:provider/reset` - operator retry: releases a provider's
  challenge/session circuit breakers (admin key required); it does not assert a healthy login

```bash
curl http://localhost:8080/v1/models
curl http://localhost:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"auto","messages":[{"role":"user","content":"Hello"}]}'
# auto is listed first by GET /v1/models when a provider is available.
# auto = priority order from config; a model alias routes to its provider,
# and on failure the next eligible provider is tried.
```

**Request content support:** browser-backed providers accept plain-text message content and arrays containing only `{"type":"text","text":"..."}` parts. Image, file, audio, and unknown non-text content parts are not supported: the gateway returns a structured HTTP 400 error identifying the exact `messages[i].content[j]` location before provider dispatch. This applies to both JSON and SSE chat requests. Attachment payloads, URLs, and filenames are not echoed in the error response. The gateway does not upload, inspect, or claim to process attachments; callers must provide supported text content only. Per-adapter modality declarations and capability status are tracked in [docs/MULTIMODAL_SUPPORT_MATRIX.md](docs/MULTIMODAL_SUPPORT_MATRIX.md).

Pass the `X-Conversation-Id` response header back on later turns to
continue the conversation: context is rebuilt from the unified memory
store (sliding window, ~8k tokens by default) and the conversation keeps
affinity to its last provider.

Responses include `X-Gateway-Provider` and `X-Gateway-Model` when the selected values are valid HTTP header values. Every answer ends with a reference such as `chatgpt-s6761c3a2-r53889bc0` (errors end with `[ref …]`) that opens the request's audit record. Usage token counts are estimates (`x_usage_estimated: true`), not provider-billed token counts; streaming responses emit the assistant role in the initial chunk and usage in the final chunk.

## Agents and tool calls

The gateway accepts OpenAI function tools (`tools`, `tool_choice`,
assistant `tool_calls`, `role: tool` results). It adds a short, versioned
instruction block and a compact tool protocol to the provider prompt, turns
fenced `tool_call` blocks in the answer into OpenAI `tool_calls`, and never
runs a tool itself; the client does. Invalid calls get one correction, a text
plan inside a tool loop gets one nudge, refusals are final for that provider
and fail over, and prompts are never reworded to pass a provider's filter.
Details, OpenCode configuration and known gaps:
[OPENCODE_OPERATIONS.md](docs/OPENCODE_OPERATIONS.md).

## Provider error notices

If a provider returns its own error text instead of a reply, the gateway
fails over to another provider and can ask the original provider, in a
separate session, to explain the error. The client never sees the notice
or the diagnose chat. See [PROVIDER_ERROR_DIAGNOSE.md](docs/PROVIDER_ERROR_DIAGNOSE.md).

## Request audit and automatic issue detection

Every request is recorded with its attempts, spans and outcome (content is
kept in a bounded local ring; diagnostics stay content-free). The gateway
raises findings from its own records; `scripts/audit_triage.py` files them as
GitHub issues, and `scripts/evolve.py` collects content-free rows from real
traffic, detects regressions per build, files issues and closes them once the
signal is gone. Both run hourly as local launchd jobs on the owner's machine.
See [REQUEST_AUDIT.md](docs/REQUEST_AUDIT.md).

## Architecture

```
Axum HTTP side (multi-thread)
  -> router: candidates in priority (or round-robin) order, affinity,
     prompt-size and refusal demotion, pacing, busy queue, failover
  -> ObscuraPool (command channel + per-provider permits)
    -> browser threads (current-thread runtime + LocalSet each):
       ChatGPT on its own thread, the other providers on a shared one
      -> embedded Obscura Browser, cached provider pages (LRU, restored
         from the encrypted session vault on demand)
      -> provider adapters: type the prompt, read the answer
  -> UnifiedMemory (SQLite conversation store; sliding-window context)
  -> Audit (SQLite request records, spans, findings)
```

Obscura pages wrap a V8 runtime behind interior mutability and are neither
`Clone` nor `Send`, so every page lives on its browser thread; the HTTP side
only sees channels. Answers are read from the provider's own network traffic
where the gateway decodes it (ChatGPT's conversation event stream, Meta AI's
websocket frames), with DOM polling as the general path and fallback.

## Durable conversation storage (SQLite)

Conversation history now lives in `data/conversations.sqlite3`, not a rewritten
JSON snapshot. SQLite is the source of truth: reads use a consistent database
snapshot, and each turn (ordered messages plus provider/tab affinity) or deletion
commits as one transaction. Failed writes roll back completely. Independent
gateway connections serialize writes using `BEGIN IMMEDIATE` with a 30-second
busy timeout, reconciling transcripts against the latest committed history.
Identical completed-turn replays are idempotent; full and sliding-window
transcripts append only their unseen suffix.

`GET /v1/conversations/:conversation_id` exports the complete stored conversation
as JSON, including messages and provider/tab metadata. It returns `404` when the
conversation does not exist. Treat exports as sensitive data: they contain prompts
and responses and should be stored only in a protected location. `DELETE` on the
same path permanently removes the conversation from the active SQLite database;
older JSON or SQLite backups may still contain it.

`CHAT_GATEWAY_MEMORY_PATH` can select a database path. For compatibility, an
existing override ending in `.json` remains the **import source**, and its sibling
`.sqlite3` file becomes the database. Without an override, or with a direct
database override, the import source is `data/conversations.json`.

### JSON import and schema migrations

On first startup, the gateway creates the current schema (currently version 13,
recorded in `PRAGMA user_version`) and imports the legacy JSON snapshot in the
**same transaction**. Existing supported schema versions 1–12 are upgraded
transactionally at startup. A completion
marker prevents reimport on later starts, including after conversation deletion.
Version 9 clears legacy provider-thread synchronization markers once because
older versions did not establish their provenance. Thread URLs, models and
canonical transcripts are retained; the next send must use Replay rather than
trusting the old marker. This does not verify remote thread identity.
Version 10 adds a private durable conversation incarnation and generation
counter, used for provider request and mapping publication fencing. Version 11
adds durable, owner-scoped admission leases for explicit absent IDs. A lease
expires after one hour and is not extended by reuse. Creating a conversation
revokes leases for that exact globally unique ID, including competing owners;
unrelated IDs are unaffected. Expired leases are reclaimed at startup and
admission; capacity is limited to 128 leases per owner and 8192 globally.
No empty conversation or permanent tombstone is persisted. A DELETE of an ID
that is already absent retains its existing not-found semantics.
Version 12 adds private durable consent epochs and item revisions. These
advance independently of wall-clock timestamps, remain outside public memory
API/export payloads, and provide a foundation for later dispatch revalidation.
Version 13 adds optional derived message fingerprints.
Older binaries cannot open a newer schema; preserve a pre-upgrade SQLite backup.
The import clears legacy synthetic `tab-*` values while preserving real
provider-thread URLs and message history. The source JSON is never modified,
renamed, or deleted automatically. Keep it
until you have verified history and affinity after restart, then archive it
securely or remove it yourself. Old JSON backups still contain deleted history.
After migration, restoring that JSON into a new empty database resurrects the
history in that backup; use a current SQLite backup for recovery.

Malformed JSON, mismatched conversation IDs, database corruption, foreign-key or
message-order violations, missing/modified schema definitions, and unsupported
schema/application versions stop startup with diagnostics instead of starting
with empty memory. A failed initial import leaves no committed schema or partial
history, and can be retried after correcting the source. Future schema upgrades
must be explicit, transactional migrations; unknown versions are never reset.

On Unix, database files are created/tightened to owner-only `0600`, and SQLite's
rollback journal inherits those permissions. Database symlink paths are rejected.
Use a private, trusted data directory on local storage; do not share it with
untrusted users or put it on a filesystem without SQLite locking guarantees.

### Backup and restore

Stop the gateway before copying the database, or use SQLite's online backup API:

```bash
sqlite3 data/conversations.sqlite3 ".backup 'conversations-backup.sqlite3'"
chmod 600 conversations-backup.sqlite3
```

Keep backups private. Do not copy only the main file while a transaction is
active, discard journal/WAL sidecars, or edit a live database. To restore, stop
all gateway processes, preserve the current database and all sidecars together,
restore the backup at the configured path with owner-only permissions, and
restart. Never run the older JSON-only gateway against this SQLite path.

Regression checks:

```bash
cargo test --locked memory::tests
cargo test --locked
cargo fmt --all -- --check
```

## Provider sessions

Sessions live in `sessions/<provider>.json`:
`{ local_storage, cookies: [{name, value, domain, path, secure,
http_only}], ts }`. At warm-up, cookies are restored into the browser's
cookie store **before** the first navigation, then localStorage is
injected after navigation to the provider origin, followed by a
reload-equivalent navigation. Note the cookie store is shared by the
one embedded browser (all providers), which matches how the pages are
warmed.

### Encrypted session vault (opt-in)

See [Session Vault Operations](docs/SESSION_VAULT_OPERATIONS.md) for production secret injection, inventory/deletion commands, rotation, and recovery procedures.

For encrypted persistence, set `CHAT_GATEWAY_SESSION_STORE=vault` and
provide `CHAT_GATEWAY_VAULT_KEY` as exactly 64 hexadecimal characters
(32 bytes). Supply the key through your deployment's secret manager; do not
commit it, put it in logs, or pass it as a command-line argument. Vault files
are stored as `sessions/<provider>.vault` and use AES-256-GCM with a fresh
random nonce and provider-bound authenticated data. Writes use the same
atomic, private-file handling as ordinary session snapshots.

When vault mode is enabled, a missing/invalid key, a tampered vault, or a
provider mismatch fails closed. On first load, an existing plaintext
`sessions/<provider>.json` is migrated to an encrypted vault; the plaintext
file is removed only after the encrypted file is written successfully. Keep
the key backed up securely: vault files cannot be recovered without it.
Key rotation is an explicit maintenance operation, not an automatic
background task. Follow [Session Vault Operations](docs/SESSION_VAULT_OPERATIONS.md)
for `--vault-list`, `--vault-delete-provider`, `--vault-rotate-key`, and
`--vault-restore-backup`, including the required old-key retention and recovery
steps. Do not switch the configured key until rotation completes and the
encrypted records have been verified after restart. Without
`CHAT_GATEWAY_SESSION_STORE=vault`, legacy plaintext storage remains enabled
for compatibility.

## Providers

All 9 adapters share one interaction core (`src/providers/common.rs`):
fallback selector lists for input/send/response/picker
([PROVIDER_SELECTORS.md](docs/PROVIDER_SELECTORS.md), `provider-dom/`),
picker-based model discovery, evaluate-based typing, and a response-poll
loop that yields deltas and ends on a terminal signal or after
`completion_idle_ms` without growth. ChatGPT and Meta AI also have
provider-specific paths (`src/providers/chatgpt/`, `src/providers/metaai.rs`)
that read the answer from the provider's own stream and recognize refusals.
Qwen's input list is i18n-robust. Perplexity answers are stripped of `[n]`
citation markers.

Test one adapter live:

```bash
cargo run -- --config config.yaml --test-adapter qwen
```

## Login UI (`/login`)

Open `http://localhost:<port>/login` in a browser to log providers in
through the gateway itself — the Rust-form successor to Go's dashboard
login flow. The page lists all 9 providers with session status
(`sessions/<provider>.json` present?) and login state, and lets you
Start / Cancel / Complete a login session per provider.

How a login works:

1. Press **Start** for a provider. The gateway opens a dedicated page
   for it on the browser thread (separate from the warm provider pages,
   so in-flight sends are not disturbed) and navigates to the
   provider's chat URL; a logged-out user is bounced to the provider's
   own login screen by the provider.
2. Follow the page from the **Active login session** panel: it shows the
   live URL, title, detected form fields and buttons, and a text
   snapshot, refreshed by polling. Drive the page with relay actions —
   click-by-selector, type-into-selector, Enter, click-a-listed-button,
   or navigate to another https URL for SSO hops.
3. When the panel reports **likely logged in** (best-effort signal: the
   URL is not a login URL *and* the provider's chat input is present),
   press **Complete**. The gateway captures cookies (from the
   browser-wide CookieStore) + localStorage into
   `sessions/<provider>.json` — the exact format the normal send path
   restores — and swaps the login page in as the provider's warm page,
   so the next send boots with the new session immediately. Idle login
   pages are dropped after 30 minutes without UI contact.

API (all JSON except the page itself):

- `GET /login` — the dashboard page (single self-contained HTML file).
- `GET /login/api/status` — all providers: enabled, session present
  (+ timestamp), login active, current URL, title, logged-in signal.
- `POST /login/api/:provider/start` — open a login page (replaces any
  previous one for that provider).
- `POST /login/api/:provider/cancel` — drop the login page.
- `POST /login/api/:provider/complete` — capture the session + swap the
  warm page.
- `GET /login/api/:provider/view` — live view data (URL, title, state,
  fields, buttons, snapshot; field *values* are never read).
- `POST /login/api/:provider/act` — one relay action
  (`{action: click|click_button|type|enter|navigate, selector?, text?,
  url?, index?}`).

Honest limits of the login UI:

- **Relay-only, no screenshots.** The public obscura API exposes no
  screenshot method (it exists only in the inner obscura-browser crate,
  unreachable because `obscura::Page` wraps its inner page in a
  `pub(crate)` field) and no keyboard/mouse API. A screenshot path
  would require driving pages through the inner crate directly — a
  second, separate browser stack that shares neither the pool's pages
  nor its cookie store — so it was deliberately not built. You steer by
  the URL/title/fields/snapshot view, not by pixels.
- **No credential handling by the gateway.** There is no
  username/password form here. Relayed text lives in memory only for
  the action that types it; it is never logged, stored, or echoed back.
  Prefer SSO / passkey options where the provider offers them.
- **Captchas, 2FA prompts, and SSO popups cannot be solved by the
  relay.** Type a 2FA code into the code field when it appears; if a
  provider's bot checks refuse synthetic input (dispatched
  KeyboardEvents are not trusted keystrokes), that provider cannot be
  logged in through this UI and needs a session captured elsewhere.
- **Logged-in detection is best-effort** (URL keywords + chat-input
  presence), not a guarantee. **Cookies are browser-wide** in this
  engine, so a captured session file may contain other providers'
  cookies too; restore is domain-scoped, so this is harmless but worth
  knowing. Sessions expire — when a provider reports
  `session_expired`, re-capture it here.

## Performance benchmarks

Run the reproducible, provider-independent SQLite memory microbenchmark:

```bash
cargo bench --locked --bench memory_sqlite
```

It reports average, p50, p95, and throughput for durable `store_turn`,
context construction with a 500-turn transcript, provider/tab affinity reads,
and deletion. Each run uses a unique temporary directory and never opens the
repository's real data or provider-session files. Results depend on the host,
filesystem, Rust toolchain, and workload. This is a memory-layer microbenchmark,
not an end-to-end provider TTFT or browser startup benchmark.

A reference CI run on GitHub Actions `ubuntu-24.04` (Ubuntu 24.04.5, x86_64,
Rust 1.99.1, optimized bench profile; 500 samples per operation) reported:

| Operation | Average | p50 | p95 |
| --- | ---: | ---: | ---: |
| SQLite `store_turn` | 1.03 ms | 1.01 ms | 1.26 ms |
| `build_context` with 500 stored turns | 446.94 µs | 444.39 µs | 474.90 µs |
| Provider + tab affinity lookup | 648.29 µs | 647.63 µs | 661.49 µs |
| SQLite delete | 862.71 µs | 838.62 µs | 1.02 ms |

These are one CI run's observed values, not performance guarantees or regression
thresholds. Repeat on the target deployment hardware before making capacity or
latency decisions.

Run the provider request probe against a deterministic fake SSE backend (also
used by CI) or an already-running local gateway:

```bash
cargo run --locked --example provider_bench -- --fake --smoke
cargo run --locked --example provider_bench -- --url http://127.0.0.1:8080/v1/chat/completions --providers chatgpt,claude --model <configured-model> --iterations 20 --pid <gateway-pid>
```

Live mode requires an available gateway, a configured model name advertised by
each selected provider, and a valid API key when authentication is enabled; the
probe pins each request as `provider/model`. Pass `--api-key <secret>` rather
than putting secrets in URLs. Install `curl` on the machine running the probe.
It reports per-request total time and TTFT, TTFT samples after switching
provider labels, and (when `--pid` is provided) process-wide RSS snapshots in
KiB. Fake mode reports a synthetic overhead estimate by subtracting its fixed
30 ms fake upstream delay from TTFT; that number is a harness sanity check, not
a production gateway-overhead result. Live results include gateway plus
provider work. Use `/metrics` to inspect queue/provider timing separately.
Record OS, CPU, Rust version, provider configuration, and sample count alongside
results; live provider behavior and host load can materially affect measurements.


## Notes / honest limits

- One persistent page per provider: concurrent sends to the same
  provider are serialized on that page (bounded by
  `session_pool_size` permits on the HTTP side).
- Provider startup and per-page incremental RSS are not isolated by the SQLite microbenchmark. Use the provider probe above for request-level TTFT, provider-switch samples, and optional process-wide RSS snapshots; it does not claim to isolate per-page memory.


## Optional local API-key authentication

The server binds to loopback only. For shared local development environments, configure `auth.keys[]` with a key name, the lowercase SHA-256 hash of its secret, and its scopes: `chat` (send requests), `audit` (read records, metrics and the scorecard, with secrets masked) and `admin`. Store only the hash in YAML; optionally limit a key with `provider_allowlist` and `tool_allowlist` (client tools it may offer to a provider); generate a one-time secret with `chat-gateway-rs --create-api-key NAME` and save the printed secret immediately. The plaintext is not persisted or logged. 

When `auth.keys` is non-empty, every route except `/health` requires `Authorization: Bearer <secret>`. Chat routes require the `chat` scope; login/session-control routes and conversation export/deletion require `admin`. An empty key list disables API-key auth for backward-compatible loopback-only use; Host/Origin checks are not authentication and the listener must not be exposed remotely.

Each configured key name maps to the stable owner ID `key:<name>` and key names must be unique (case-insensitive). A key can list, continue, export, delete, or attach provider-thread mappings only for its own conversations; another key's conversation ID is not sufficient to access its context. Existing conversations migrated from older SQLite schemas are assigned to the `local` owner and are not automatically transferred to a configured key. Back up the database before enabling multi-key auth; if you need to transfer legacy data, stop the gateway and explicitly assign ownership in a reviewed migration rather than sharing bearer IDs.

## Conversation memory, export, and retention

Treat exported conversations as sensitive user data; protect access to exports and include them in backup-retention and deletion procedures.

Conversation turns are persisted in the gateway's SQLite memory store so the API can rebuild context across requests. Automatic age-based retention is opt-in through `memory.retention_days` in the configuration: `0` (the default) disables automatic purge; positive values retain conversations for that many days. The background worker checks hourly and deletes expired conversations from the live SQLite store, cascading to messages and provider-thread mappings. The setting does not erase exports or independent database backups, which remain subject to the operator's backup-retention policy.

- `GET /v1/conversations?limit=50&offset=0` lists conversation IDs, provider names, and message counts without returning message bodies. `limit` defaults to 50 and is capped at 100; `offset` defaults to 0.
- `GET /v1/conversations/:conversation_id` exports the stored conversation record, including its messages and provider/tab metadata, as JSON.
- `GET /v1/conversations/:conversation_id/export.md` exports the same conversation as Markdown with role-labelled messages.
- `GET /v1/conversations/:conversation_id/provider-threads/:provider` reads a provider-specific remote-thread mapping; `PUT` upserts it. Both require an `admin` API key when authentication is enabled. Writes accept only HTTPS URLs on the expected provider domain.
- `DELETE /v1/conversations/:conversation_id` deletes a conversation from the live memory store. Deletion from separate backups is governed by the operator's backup-retention policy. Clients should treat an export as a data copy and apply their own access controls and deletion policy to downloaded files.
- When API-key authentication is enabled, conversation listing, export, and deletion require the `admin` scope. Treat exported JSON and SQLite backups as potentially sensitive conversation data.
- An unknown conversation returns `404 conversation_not_found`; malformed IDs return a client error. Export does not include provider cookies or session files.

The TTL applies only to the live store. Do not interpret live-store deletion as proof that copies in backups or downloaded exports have been erased.

## Provider memory egress policy

Gateway-injected personal long-term memory is denied to all providers by default. Linking a provider or signing in is not consent to disclose personal memory. The policy is enforced immediately before the provider send, after routing/failover has selected a candidate; an unknown provider or malformed allowlist fails closed.

Inspect the effective decision for every provider before enabling the feature with `cargo run -- --show-memory-egress-policy`. The command prints only provider IDs and allow/deny decisions; it does not print memory values or secrets.

To explicitly allow personal long-term memory for specific providers, set `CHAT_GATEWAY_MEMORY_EGRESS_ALLOWLIST` to a comma-separated list of provider IDs, for example:

```sh
CHAT_GATEWAY_MEMORY_EGRESS_ALLOWLIST=chatgpt,claude
```

Inspect the effective policy with `GET /v1/admin/memory-egress-policy`; when API-key authentication is enabled, this endpoint requires the `admin` scope. It reports only the configured provider IDs and whether personal-memory retrieval is wired, never memory contents.

Use only destinations you have deliberately authorized. An unset or empty variable denies personal long-term memory to every provider. Invalid provider IDs cause requests to fail with a generic policy error; logs do not include memory contents. Current-turn content and the conversation transcript are separate data classes and are not blocked by this personal-memory setting.

Personal long-term memory retrieval is wired into the chat request path, but is **disabled by default for each owner**. Both the owner's explicit opt-in and an explicit allowlist entry for the selected provider are required. The gateway retrieves at most 20 eligible, non-expired owner-scoped items when any provider is allowlisted; the final provider prompt receives only policy-authorized items. The canonical context and Delta/Replay plan use the same estimated 8,000-token budget whether memory is enabled or disabled. Each candidate may include only previously selected, still-authorized personal memory that fits in the residual estimated space after its canonical prompt is rendered, capped at an estimated 512 tokens. Selection uses the same renderer as provider injection, including escaped fields and framing. If no space remains, personal memory is omitted rather than trimming canonical context. Candidate authorization reflects the committed eligibility and version read before dispatch; a later revocation cannot retroactively withdraw content already handed to a provider. This is not an exact provider tokenizer limit or a hard provider character limit. A status of `personal_memory_retrieval_wired: true` means the code path exists, not that an owner has opted in or a provider is allowed.

Owner-scoped controls (require the `admin` scope when API-key authentication is configured):

| Method and route | Purpose |
| --- | --- |
| `GET /v1/memory/settings` | Read the owner's opt-in setting. |
| `PUT /v1/memory/settings` | Set `{"enabled": true}` or `{"enabled": false}`. |
| `GET /v1/memory/items` | List saved items and the opt-in setting. |
| `PUT /v1/memory/items` | Explicitly save or replace a memory key/value; requires opt-in. Optional provenance must refer to an owned conversation. |
| `GET /v1/memory/export` | Export the owner's saved memory as JSON. |
| `DELETE /v1/memory/items/:item_id` | Delete one owned memory item. |
| `DELETE /v1/memory/items` | Delete all owned memory items with `{"confirm": true}`. |

There is no automatic extraction of personal memory from chat transcripts. Disabling retrieval does not delete saved items; use the deletion controls to remove them. Changes affect subsequent retrieval, not data already sent to a provider, downloaded exports, backups, or necessarily an in-flight request that has already retrieved memory. This policy does not classify or redact sensitive text explicitly included in the current prompt or conversation history.
 
## Metrics and request timing

The loopback-only `/metrics` endpoint exposes Prometheus text metrics for HTTP request counts and handler latency, plus provider queue wait, time to first token (TTFT), provider work, total chat duration, estimated gateway overhead, and the one-hot `gateway_provider_session_state` gauge (`unknown`, `ready`, `degraded` or `needs_login`). When API-key authentication is enabled, `/metrics` requires an `admin` scope. Route labels are normalized to a bounded vocabulary to avoid high-cardinality metrics.

See [docs/METRICS.md](docs/METRICS.md) for metric definitions and interpretation.

## Provider pacing and challenge protection

Each provider has a configurable `min_request_interval_ms` (default `5000`) and `daily_request_cap` (default `100`) in `config.yaml`. The gateway reserves request slots before sending and applies bounded jitter between sends. A provider that reaches its UTC-day cap is skipped until the counter resets at UTC midnight. The counter lives in memory, so a restart also resets it, and a capped provider currently shows in the audit as `candidate_skipped` (#2058). A detected CAPTCHA/security challenge disables that provider for the lifetime of the process and requires operator review/restart; the gateway does not attempt to solve or bypass the challenge. These defaults are conservative starting points, not a guarantee that a provider's own policies permit automation.

## Provider session health

`GET /health` reports each configured provider's runtime `session_state`: `unknown` until a successful send, `ready` after a successful response, `degraded` after a failed attempt (a cooldown of 15 s, then 120 s, then 300 s for consecutive failures, with one retry when it expires), or `needs_login` after an explicit `session_expired` provider error. `needs_login` providers are skipped by routing and do not count toward `/ready`. After a successful `/login` completion, the gateway clears the expired state immediately and makes the provider routable again; no restart is required. A successful send or session verification then reports the provider as `ready`.

Provider send selectors avoid generic submit buttons and icon-only guesses when possible. If a provider's specific send selector is unavailable, the adapter's bounded Enter-key fallback is used instead of clicking an unrelated control.

## Documentation

| Topic | Document |
| --- | --- |
| Development and release gates | [AGENTS.md](AGENTS.md), [docs/DEVELOPMENT_WORKFLOW.md](docs/DEVELOPMENT_WORKFLOW.md), [docs/TESTING_CHECKLIST.md](docs/TESTING_CHECKLIST.md), [docs/CI_PERFORMANCE.md](docs/CI_PERFORMANCE.md) |
| Working playbooks (develop, debug, verify) and pooling reference | [sdlc/](sdlc/README.md) |
| Docker install and operation | [docs/DOCKER.md](docs/DOCKER.md) |
| OpenCode and other agents | [docs/OPENCODE_OPERATIONS.md](docs/OPENCODE_OPERATIONS.md), [integrations/opencode/](integrations/opencode/canonical-session/README.md) |
| Upgrades while requests keep running | [docs/UPGRADES.md](docs/UPGRADES.md) |
| Request audit, findings, triage, improvement loop | [docs/REQUEST_AUDIT.md](docs/REQUEST_AUDIT.md) |
| Provider error diagnose and failover | [docs/PROVIDER_ERROR_DIAGNOSE.md](docs/PROVIDER_ERROR_DIAGNOSE.md) |
| Metrics and logs | [docs/METRICS.md](docs/METRICS.md), [docs/PERFORMANCE_TELEMETRY.md](docs/PERFORMANCE_TELEMETRY.md) |
| Conversation wire format | [docs/GATEWAY_CONVERSATION_IR.md](docs/GATEWAY_CONVERSATION_IR.md) |
| Browser extension and relay | [docs/BROWSER_EXTENSION.md](docs/BROWSER_EXTENSION.md), [docs/NATIVE_MESSAGING_BRIDGE.md](docs/NATIVE_MESSAGING_BRIDGE.md), [docs/adr/0001-browser-relay.md](docs/adr/0001-browser-relay.md) |
| Embedded login runtime | [browser-login/README.md](browser-login/README.md) |
| Sessions and the vault | [docs/SESSION_VAULT_OPERATIONS.md](docs/SESSION_VAULT_OPERATIONS.md), [docs/SESSION_VAULT_DESIGN.md](docs/SESSION_VAULT_DESIGN.md), [docs/adr/ADR-132-fingerprint-replay-boundary.md](docs/adr/ADR-132-fingerprint-replay-boundary.md) |
| ChatGPT OAuth transport (opt-in) | [docs/CHATGPT_OAUTH.md](docs/CHATGPT_OAUTH.md) |
| Provider policy, selectors, fixtures, modalities | [docs/PROVIDERS_POLICY.md](docs/PROVIDERS_POLICY.md), [docs/PROVIDER_SELECTORS.md](docs/PROVIDER_SELECTORS.md), [docs/PROVIDER_HTML_FIXTURES.md](docs/PROVIDER_HTML_FIXTURES.md), [docs/MULTIMODAL_SUPPORT_MATRIX.md](docs/MULTIMODAL_SUPPORT_MATRIX.md) |
| Provider verification and canaries | [docs/PROVIDER_VERIFICATION_STANDARD.md](docs/PROVIDER_VERIFICATION_STANDARD.md), [docs/PROVIDER_VERIFICATION_INPUTS.md](docs/PROVIDER_VERIFICATION_INPUTS.md), [docs/LIVE_PROVIDER_CANARY.md](docs/LIVE_PROVIDER_CANARY.md), [docs/ADAPTER_CANARY.md](docs/ADAPTER_CANARY.md) |
| Credential diagnosis | [docs/CREDENTIAL_ISOLATION.md](docs/CREDENTIAL_ISOLATION.md), [docs/CREDENTIAL_DIAGNOSIS.md](docs/CREDENTIAL_DIAGNOSIS.md), [docs/verification/opencode-failure-cohorts.md](docs/verification/opencode-failure-cohorts.md) |
| Benchmarks | [docs/PROVIDER_BENCHMARK.md](docs/PROVIDER_BENCHMARK.md) |
| Evidence and historical E2E cases | [e2e/README.md](e2e/README.md), [e2e/INDEX.md](e2e/INDEX.md) |
