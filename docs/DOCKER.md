# Docker deployment

The image is distroless and runs as the unprivileged `nonroot` user (UID/GID
65532). The embedded Obscura browser is part of the binary, so the image needs
no separate browser. It needs a configuration file and writable storage for
the SQLite conversation memory, the request audit and provider sessions.

## Supported helper (macOS with Colima or Docker Desktop, and Linux)

`scripts/docker-run.sh` is the supported way to build, install and run the
gateway locally:

```sh
bash scripts/docker-run.sh init      # copies config.example.yaml once; never overwrites config.yaml
bash scripts/docker-run.sh build     # buildx build of the current checkout, tagged chat-gateway-rs:local
bash scripts/docker-run.sh start     # or: restart
bash scripts/docker-run.sh status
bash scripts/docker-run.sh logs
bash scripts/docker-run.sh stop
```

What `start` sets up:

- The port is published on host loopback only (`127.0.0.1:<port>:<port>`,
  `PORT`, default 8080). `CHAT_GATEWAY_DOCKER_LOCAL_BIND=1` lets the process
  bind the container interface for that publication. Never widen it.
- The tokenless local extension relay (`CHAT_GATEWAY_LOCAL_RELAY_NO_PAIRING=1`,
  see [BROWSER_EXTENSION.md](BROWSER_EXTENSION.md)).
- The encrypted session vault (`CHAT_GATEWAY_SESSION_STORE=vault`). Its key is a
  private file in its own volume, mounted read-only; it is never printed or
  passed as an environment value.
- Four named volumes: `chat-gateway-config` (read-only config, mode `0600`,
  copied from the owner-only host file over stdin), `chat-gateway-data`
  (conversations, audit, raw capture), `chat-gateway-sessions` and
  `chat-gateway-vault-key`. Back up the session and key volumes together; the
  sessions cannot be decrypted without the key. Override names with
  `CHAT_GATEWAY_CONFIG_VOLUME`, `CHAT_GATEWAY_DATA_VOLUME`,
  `CHAT_GATEWAY_SESSION_VOLUME` and `CHAT_GATEWAY_KEY_VOLUME` to run isolated
  gateways side by side.
- A 4 GiB memory ceiling including swap (`CHAT_GATEWAY_MEMORY_LIMIT`,
  `CHAT_GATEWAY_MEMORY_SWAP_LIMIT`).
- Optional raw provider capture: `CHAT_GATEWAY_PROVIDER_RAW_CAPTURE=1` writes
  provider traffic to `/app/data/raw-capture`, a ring bounded by
  `CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_MAX_BYTES` (default 1 GiB). These files
  hold private content: keep them local and never commit them. Read them with
  `docker cp chat-gateway:/app/data/raw-capture -`.

Other commands: `login <provider>` opens the provider's official sign-in page
in the host browser; `chatgpt-connect`, `chatgpt-auth-status` and
`chatgpt-disconnect` manage the opt-in ChatGPT OAuth transport
([CHATGPT_OAUTH.md](CHATGPT_OAUTH.md)); `pairing-code` is only for the legacy
paired relay; `enable-manus`, `manus-status` and `manus-runtime-status` handle
the Manus entry. To enable only ChatGPT and Meta AI in an existing config, run
`python3 scripts/focus_providers.py --apply` (and `--restore` to undo); it
changes only the `enabled` flags and never restarts the gateway.

To install a new version while the running one keeps serving, put the front
door in place once: see [UPGRADES.md](UPGRADES.md).

A restart continues the providers' daily counts, pacing and block cooldowns
from the data volume (`provider-leases/`). Other in-memory state, such as
refusal memory, starts again.

## Manual run on Linux

The gateway binds `127.0.0.1` inside its network namespace. On Linux, host
networking keeps that loopback-only boundary:

```sh
docker build -t chat-gateway-rs:local .
mkdir -p data sessions && sudo chown 65532:65532 data sessions && chmod 700 data sessions
docker run --rm --network host \
  --mount type=bind,src="$PWD/config.yaml",dst=/config.yaml,readonly \
  --mount type=bind,src="$PWD/data",dst=/app/data \
  --mount type=bind,src="$PWD/sessions",dst=/app/sessions \
  chat-gateway-rs:local --config /config.yaml
```

Do not publish `8080:8080` instead: a loopback bind inside the container is
not authenticated remote access. On Docker Desktop host networking differs by
version; use the helper there.

## Build problems

- The helper requires Docker Buildx (`brew install docker-buildx` with
  Homebrew/Colima; Docker Desktop includes it; Linux: `docker-buildx-plugin`).
- `ld terminated with signal 9 [Killed]` is an out-of-memory release linker.
  The Dockerfile links with single-threaded LLD; give the Docker VM more RAM.
  The manual workflow **Docker ARM64 Low Memory (Manual)** builds with 2 GiB
  and no swap; see [CI_PERFORMANCE.md](CI_PERFORMANCE.md).
- A release build inside the Colima VM competes with the running gateway's
  browser for CPU. `python3 scripts/upgrade.py build --ref <commit>` builds
  with a low CPU weight; otherwise build while the gateway is idle
  ([OPENCODE_OPERATIONS.md](OPENCODE_OPERATIONS.md)).

## Release checks

`bash scripts/docker-main-e2e.sh` (with `CHAT_GATEWAY_E2E_COMMIT=<merge sha>`)
builds the release image through the helper from a clean `main` checkout, then
checks the entrypoint, HTTP, pairing and graceful shutdown in a disposable
container and volume. `scripts/docker-runtime-smoke.sh` is the same isolated
smoke for any tagged image. The full order of gates is in
[DEVELOPMENT_WORKFLOW.md](DEVELOPMENT_WORKFLOW.md).

## Persistence

- `/app/data` holds the SQLite conversation store and the request audit; back
  it up with SQLite's backup API or stop the gateway first.
- `/app/sessions` may hold reusable provider authentication material. Keep it
  out of logs, images and source control.
