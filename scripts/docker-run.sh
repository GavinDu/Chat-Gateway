#!/usr/bin/env bash
set -Eeuo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="${CHAT_GATEWAY_IMAGE:-chat-gateway-rs:local}"
CONTAINER="${CHAT_GATEWAY_CONTAINER:-chat-gateway}"
DATA_VOLUME="${CHAT_GATEWAY_DATA_VOLUME:-chat-gateway-data}"
SESSION_VOLUME="${CHAT_GATEWAY_SESSION_VOLUME:-chat-gateway-sessions}"
KEY_VOLUME="${CHAT_GATEWAY_KEY_VOLUME:-chat-gateway-vault-key}"
CONFIG_VOLUME="${CHAT_GATEWAY_CONFIG_VOLUME:-chat-gateway-config}"
NETWORK="${CHAT_GATEWAY_NETWORK:-chat-gateway-local}"
PORT="${PORT:-8080}"
CONFIG="${CHAT_GATEWAY_CONFIG:-$ROOT/config.yaml}"
EXTENSION_ID="${CHAT_GATEWAY_EXTENSION_ID:-}"
# Front door of an installation that upgrades without a gap (docs/UPGRADES.md).
EDGE_CONTAINER="${CHAT_GATEWAY_EDGE_CONTAINER:-$CONTAINER-edge}"
EDGE_VOLUME="${CHAT_GATEWAY_EDGE_VOLUME:-$CONTAINER-edge}"
# A gateway gets CPU before builds and checks, which run with a low weight.
CPU_SHARES="${CHAT_GATEWAY_CPU_SHARES:-4096}"
MEMORY_LIMIT="${CHAT_GATEWAY_MEMORY_LIMIT:-4g}"
MEMORY_SWAP_LIMIT="${CHAT_GATEWAY_MEMORY_SWAP_LIMIT:-4g}"

usage() {
  cat <<'EOF'
Chat Gateway Docker helper

Usage:
  scripts/docker-run.sh init
  scripts/docker-run.sh build
  scripts/docker-run.sh start
  scripts/docker-run.sh stop
  scripts/docker-run.sh restart
  scripts/docker-run.sh status
  scripts/docker-run.sh logs
  scripts/docker-run.sh pairing-code (legacy paired-mode only)
  scripts/docker-run.sh login <provider>
  scripts/docker-run.sh chatgpt-connect [profile]
  scripts/docker-run.sh chatgpt-enable-plan [profile]
  scripts/docker-run.sh chatgpt-auth-status
  scripts/docker-run.sh chatgpt-disconnect [profile]
  scripts/docker-run.sh enable-manus (edit existing config only; restart separately)
  scripts/docker-run.sh manus-status (read-only, redacted local enabled flag)
  scripts/docker-run.sh manus-runtime-status (read-only, loopback gateway state)

Environment:
  PORT                         Published loopback port (default: 8080)
  CHAT_GATEWAY_EXTENSION_ID    Chrome extension ID from chrome://extensions
  CHAT_GATEWAY_CONFIG          Config file (default: ./config.yaml)
  CHAT_GATEWAY_CONFIG_VOLUME  Private config volume (default: chat-gateway-config)
  CHAT_GATEWAY_CPU_SHARES      Runtime CPU weight (default: 4096)
  CHAT_GATEWAY_MEMORY_LIMIT    Runtime memory ceiling (default: 4g)
  CHAT_GATEWAY_MEMORY_SWAP_LIMIT Memory + swap ceiling (default: 4g)
  CHAT_GATEWAY_IMAGE           Image tag (default: chat-gateway-rs:local)
  CHAT_GATEWAY_BUILD_PLATFORM  Optional target platform (for example linux/arm64)
  CHAT_GATEWAY_BUILD_TARGET    Optional Dockerfile target (for example builder)
  CHAT_GATEWAY_BUILD_CACHE_FROM Optional Buildx cache source
  CHAT_GATEWAY_BUILD_CACHE_TO   Optional Buildx cache destination

With the front door installed (docs/UPGRADES.md), start, stop and restart go
through scripts/upgrade.py: restart installs CHAT_GATEWAY_IMAGE beside the
running version and then sends new requests to it.

The gateway port is published on 127.0.0.1 only. Provider sessions are stored
in an encrypted vault inside Docker-managed volumes. The vault key is stored
in a separate Docker-managed volume and is never passed as an environment value.
EOF
}

require_docker() {
  command -v docker >/dev/null 2>&1 || { echo "docker is required" >&2; exit 1; }
  docker info >/dev/null 2>&1 || { echo "Docker daemon is not reachable" >&2; exit 1; }
}

build_image() {
  require_docker
  if ! docker buildx version >/dev/null 2>&1; then
    echo "Docker Buildx is required; the legacy builder is unsupported." >&2
    echo "macOS/Homebrew: brew install docker-buildx; follow its CLI plugin setup instructions." >&2
    echo "Docker Desktop includes Buildx. Linux: install docker-buildx-plugin from Docker's repository." >&2
    exit 1
  fi
  local args=(buildx build --load --pull --tag "$IMAGE")
  if [[ -n "${CHAT_GATEWAY_BUILD_PLATFORM:-}" ]]; then
    args+=(--platform "$CHAT_GATEWAY_BUILD_PLATFORM")
  fi
  if [[ -n "${CHAT_GATEWAY_BUILD_TARGET:-}" ]]; then
    args+=(--target "$CHAT_GATEWAY_BUILD_TARGET")
  fi
  if [[ -n "${CHAT_GATEWAY_BUILD_CACHE_FROM:-}" ]]; then
    args+=(--cache-from "$CHAT_GATEWAY_BUILD_CACHE_FROM")
  fi
  if [[ -n "${CHAT_GATEWAY_BUILD_CACHE_TO:-}" ]]; then
    args+=(--cache-to "$CHAT_GATEWAY_BUILD_CACHE_TO")
  fi
  # A clean source tree alone authorizes commit attribution. Dirty, missing,
  # or non-Git checkouts use unknown, never the latest remote/main SHA.
  local source_sha="unknown" working_tree_status="" candidate_sha="" build_timestamp
  if command -v git >/dev/null 2>&1 && \
      working_tree_status="$(git -C "$ROOT" status --porcelain --untracked-files=normal 2>/dev/null)" && \
      [[ -z "$working_tree_status" ]]; then
    candidate_sha="$(git -C "$ROOT" rev-parse --verify HEAD 2>/dev/null || true)"
    if [[ "$candidate_sha" =~ ^[a-f0-9]{40}$ ]]; then
      source_sha="$candidate_sha"
    fi
  fi
  build_timestamp="$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  args+=(--build-arg "CHAT_GATEWAY_SOURCE_SHA=$source_sha")
  args+=(--build-arg "CHAT_GATEWAY_BUILD_TIMESTAMP=$build_timestamp")
  args+=("$ROOT")
  # Preserve build failure status; never fall back to a stale image or builder.
  docker "${args[@]}"
}

absolute_config() {
  local dir base
  dir="$(cd "$(dirname "$CONFIG")" && pwd)"
  base="$(basename "$CONFIG")"
  CONFIG="$dir/$base"
}

open_browser() {
  local url="$1"
  if command -v open >/dev/null 2>&1; then
    open "$url"
  elif command -v xdg-open >/dev/null 2>&1; then
    xdg-open "$url" >/dev/null 2>&1 &
  elif command -v powershell.exe >/dev/null 2>&1; then
    powershell.exe -NoProfile -Command "Start-Process '$url'" >/dev/null
  else
    echo "Open this URL in your external browser: $url"
  fi
}

init_config() {
  if [[ -e "$CONFIG" ]]; then
    echo "Config already exists: $CONFIG"
    return
  fi
  cp "$ROOT/config.example.yaml" "$CONFIG"
  chmod 600 "$CONFIG" 2>/dev/null || true
  echo "Created $CONFIG. Enable only providers you are authorized to use."
}

enable_manus_config() {
  # Existing owner config takes priority over the shipping example. Change
  # only the uniquely identified Manus provider when explicitly requested.
  # Never implicitly create a new provider, overwrite secrets or restart Docker.
  if [[ ! -f "$CONFIG" || -L "$CONFIG" ]]; then
    echo "Existing regular config.yaml required; run init or inspect CHAT_GATEWAY_CONFIG." >&2
    return 1
  fi
  local temporary
  temporary="$(mktemp "${CONFIG}.manus.XXXXXX")"
  chmod 600 "$temporary"
  if ! awk '
    # Edit only the literal top-level providers: list. The same nested
    # "- name: manus" structure under workflows or tools is not a provider.
    /^[^[:space:]#]/ {
      in_providers = $0 ~ /^providers:[[:space:]]*(#.*)?$/
      if (in_providers) provider_sections++
      provider = ""
    }
    in_providers && /^  - / {
      # Any new list item ends the previous provider, even if malformed.
      provider = $2 == "name:" && $3 == "manus" ? "manus" : ""
      if (provider == "manus") found++
    }
    in_providers && provider == "manus" && /^    enabled:[[:space:]]*/ {
      if ($2 == "false") {
        sub(/enabled:[[:space:]]*false/, "enabled: true")
        enabled++
      } else if ($2 == "true") {
        enabled++
      } else {
        invalid++
      }
    }
    { print }
    END {
      # Reject missing/duplicate Manus or enabled fields. A narrower
      # recognized subset is safer than modifying an unexpected YAML layout.
      if (provider_sections != 1 || found != 1 || enabled != 1 || invalid != 0) exit 1
    }
  ' "$CONFIG" > "$temporary"; then
    rm -f "$temporary"
    echo "Refused to edit: expected one top-level providers block with exactly one Manus provider and enabled: true/false in the standard config layout." >&2
    return 1
  fi
  mv "$temporary" "$CONFIG"
  echo "Manus enabled in $CONFIG (other providers unchanged)."
  echo "Restart Chat Gateway explicitly to apply. Sign in and link Manus separately; enabling does not prove account login or permission to automate."
}

manus_config_status() {
  # Owner-local read-only state; config contains private settings, so neither
  # the path nor ANY surrounding bytes are printed (even on parse failure).
  # A saved config flag never proves the website session is authenticated.
  if [[ ! -f "$CONFIG" || -L "$CONFIG" ]]; then
    echo "Manus configuration: unavailable" >&2
    return 1
  fi
  local flag
  if ! flag="$(awk '
    /^[^[:space:]#]/ {
      in_providers = $0 ~ /^providers:[[:space:]]*(#.*)?$/
      if (in_providers) sections++
      provider = ""
    }
    in_providers && /^  - / {
      provider = $2 == "name:" && $3 == "manus" ? "manus" : ""
      if (provider == "manus") found++
    }
    in_providers && provider == "manus" && /^    enabled:[[:space:]]*/ {
      if ($2 == "true" || $2 == "false") {
        flags++
        value = $2
      } else {
        invalid++
      }
    }
    END {
      if (sections == 1 && found == 1 && flags == 1 && invalid == 0) print value
      else exit 1
    }
  ' "$CONFIG" 2>/dev/null)"; then
    echo "Manus configuration: unverifiable" >&2
    return 1
  fi
  case "$flag" in
    true) echo "Manus configuration: enabled (login unverified)" ;;
    false) echo "Manus configuration: disabled" ;;
    *) echo "Manus configuration: unverifiable" >&2; return 1 ;;
  esac
}

manus_runtime_status() {
  # Read only the local gateway's existing redacted nine-provider status
  # contract. Never inspect or transmit cookies, vault keys or full config.
  if [[ ! "$PORT" =~ ^[0-9]{1,5}$ ]] || (( 10#$PORT < 1 || 10#$PORT > 65535 )); then
    echo "Manus runtime status: unavailable" >&2
    return 1
  fi
  if ! command -v curl >/dev/null 2>&1 || ! command -v python3 >/dev/null 2>&1; then
    echo "Manus runtime status: unavailable" >&2
    return 1
  fi
  # Stream untrusted HTTP bytes directly to the size-bounded parser. Only
  # its allowlisted lines may enter a shell variable; pipefail prevents a
  # late curl failure from printing a falsely successful runtime status.
  local safe_output
  if ! safe_output="$(curl --noproxy '*' --max-time 8 --connect-timeout 3 --max-filesize 131072 \
    --fail --silent --request POST "http://127.0.0.1:$PORT/relay/v1/status" 2>/dev/null |
    python3 -B "$ROOT/scripts/manus_runtime_status.py" 2>/dev/null)"; then
    echo "Manus runtime status: unavailable" >&2
    return 1
  fi
  printf '%s\n' "$safe_output"
}

ensure_volumes_and_key() {
  docker volume create "$DATA_VOLUME" >/dev/null
  docker volume create "$SESSION_VOLUME" >/dev/null
  docker volume create "$KEY_VOLUME" >/dev/null
  docker volume create "$CONFIG_VOLUME" >/dev/null
  docker network inspect "$NETWORK" >/dev/null 2>&1 || docker network create "$NETWORK" >/dev/null

  # Generate the 256-bit vault key inside a dedicated Docker volume. The
  # gateway mounts this volume read-only and reads the key from a 0600 file.
  docker run --rm --network none \
    --mount "type=volume,source=$KEY_VOLUME,target=/vault" \
    alpine:3.22 sh -eu -c '
      umask 077
      if [ ! -s /vault/vault.key ]; then
        od -An -N32 -tx1 /dev/urandom | tr -d " \n" > /vault/vault.key.tmp
        chmod 600 /vault/vault.key.tmp
        mv /vault/vault.key.tmp /vault/vault.key
      fi
      test "$(wc -c < /vault/vault.key | tr -d " ")" = 64
      chmod 600 /vault/vault.key
      chown 65532:65532 /vault/vault.key
      if [ ! -s /vault/pairing-admin.key ]; then
        od -An -N32 -tx1 /dev/urandom | tr -d " \n" > /vault/pairing-admin.key.tmp
        chmod 600 /vault/pairing-admin.key.tmp
        mv /vault/pairing-admin.key.tmp /vault/pairing-admin.key
      fi
      chown 65532:65532 /vault/pairing-admin.key
    ' >/dev/null
}

copy_private_config() {
  # Transfer through Docker stdin so an owner-only host config never needs to
  # become world-readable or be accessible through the VM's host bind mounts.
  # Each version keeps the config it started with, so going back to it after
  # an upgrade does not pick up a newer file.
  local target="${1:-config.yaml}"
  docker run --rm --interactive --network none \
    --mount "type=volume,source=$CONFIG_VOLUME,target=/config" \
    alpine:3.22 sh -eu -c '
      umask 077
      chmod 700 /config
      chown 65532:65532 /config
      cat > "/config/$1.tmp"
      chmod 600 "/config/$1.tmp"
      chown 65532:65532 "/config/$1.tmp"
      mv "/config/$1.tmp" "/config/$1"
    ' sh "$target" < "$CONFIG" >/dev/null
}

container_exists() {
  docker container inspect "$CONTAINER" >/dev/null 2>&1
}

check_start_settings() {
  absolute_config
  if [[ ! -f "$CONFIG" ]]; then
    echo "Missing $CONFIG. Run '$0 init' and edit it first." >&2
    exit 1
  fi
  if [[ ! "$PORT" =~ ^[0-9]+$ ]] || (( PORT < 1 || PORT > 65535 )); then
    echo "PORT must be between 1 and 65535" >&2
    exit 1
  fi
  if [[ ! "$CPU_SHARES" =~ ^[0-9]+$ ]]; then
    echo "CHAT_GATEWAY_CPU_SHARES must be a number" >&2
    exit 1
  fi
}

# Fills GATEWAY_ARGS with what every gateway container has in common.
gateway_args() {
  GATEWAY_ARGS=(
    --network "$NETWORK" --cpu-shares "$CPU_SHARES"
    --memory "$MEMORY_LIMIT" --memory-swap "$MEMORY_SWAP_LIMIT"
    -e "PORT=$PORT"
    -e "CHAT_GATEWAY_DOCKER_LOCAL_BIND=1"
    -e "CHAT_GATEWAY_LOCAL_RELAY_NO_PAIRING=1"
    -e "CHAT_GATEWAY_SESSION_STORE=vault"
    -e "CHAT_GATEWAY_VAULT_KEY_FILE=/run/secrets/vault.key"
    --label "chat-gateway.config-source=$CONFIG"
    --mount "type=volume,source=$CONFIG_VOLUME,target=/run/config,readonly"
    --mount "type=volume,source=$DATA_VOLUME,target=/app/data"
    --mount "type=volume,source=$SESSION_VOLUME,target=/app/sessions"
    --mount "type=volume,source=$KEY_VOLUME,target=/run/secrets,readonly"
  )
  if [[ -n "$EXTENSION_ID" ]]; then
    GATEWAY_ARGS+=(-e "CHAT_GATEWAY_EXTENSION_ID=$EXTENSION_ID")
  fi
  # Opt-in raw provider traffic capture (owner debugging only). Files stay
  # inside the private data volume; copy them out with docker cp.
  if [[ "${CHAT_GATEWAY_PROVIDER_RAW_CAPTURE:-}" == "1" ]]; then
    GATEWAY_ARGS+=(-e "CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_DIR=/app/data/raw-capture")
    if [[ -n "${CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_MAX_BYTES:-}" ]]; then
      if [[ ! "$CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_MAX_BYTES" =~ ^[1-9][0-9]*$ ]]; then
        echo "CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_MAX_BYTES must be a positive byte count" >&2
        exit 1
      fi
      GATEWAY_ARGS+=(-e "CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_MAX_BYTES=$CHAT_GATEWAY_PROVIDER_RAW_CAPTURE_MAX_BYTES")
    fi
    echo "WARNING: provider raw capture enabled; raw provider responses are written to /app/data/raw-capture" >&2
  fi
}

# One version behind the front door, or a candidate under test. It publishes
# no port; only containers on its network reach it. Called by upgrade.py.
start_version() {
  local name="$1" role="$2" restart="unless-stopped"
  if [[ ! "$name" =~ ^[a-zA-Z0-9][a-zA-Z0-9_.-]*$ || ! "$role" =~ ^(version|check)$ ]]; then
    echo "Usage: $0 start-version <name> <version|check>" >&2
    exit 2
  fi
  [[ "$role" == "check" ]] && restart="no"
  require_docker
  check_start_settings
  ensure_volumes_and_key
  copy_private_config "$name.yaml"
  gateway_args
  # The front door waits for the last request before it stops a version; the
  # long limits only matter when a version is stopped by hand.
  docker run -d --name "$name" --restart "$restart" --stop-timeout 345 \
    --label "chat-gateway.owner=$CONTAINER" --label "chat-gateway.role=$role" \
    -e "CHAT_GATEWAY_DRAIN_SECONDS=330" \
    "${GATEWAY_ARGS[@]}" "$IMAGE" --config "/run/config/$name.yaml" >/dev/null
}

# The only container that publishes the port, on host loopback.
start_edge() {
  require_docker
  check_start_settings
  docker volume create "$EDGE_VOLUME" >/dev/null
  docker network inspect "$NETWORK" >/dev/null 2>&1 || docker network create "$NETWORK" >/dev/null
  docker run --rm --network none --mount "type=volume,source=$EDGE_VOLUME,target=/edge" \
    alpine:3.22 sh -eu -c 'chmod 700 /edge; chown 65532:65532 /edge' >/dev/null
  docker run -d --name "$EDGE_CONTAINER" --restart unless-stopped --stop-timeout 345 \
    --network "$NETWORK" --cpu-shares "$CPU_SHARES" --memory 512m --memory-swap 512m \
    --label "chat-gateway.owner=$CONTAINER" --label "chat-gateway.role=edge" \
    --read-only --cap-drop ALL --security-opt no-new-privileges \
    -p "127.0.0.1:$PORT:$PORT" \
    -e "PORT=$PORT" -e "CHAT_GATEWAY_DOCKER_LOCAL_BIND=1" \
    -e "CHAT_GATEWAY_EDGE_DIR=/edge" -e "CHAT_GATEWAY_DRAIN_SECONDS=330" \
    --mount "type=volume,source=$EDGE_VOLUME,target=/edge" \
    "$IMAGE" --edge >/dev/null
}

has_edge() {
  docker container inspect "$EDGE_CONTAINER" >/dev/null 2>&1
}

# Behind a front door, commands about "the gateway" mean the active version.
use_active_version() {
  if has_edge; then
    CONTAINER="$(python3 "$ROOT/scripts/upgrade.py" active)"
  fi
}

start_gateway() {
  require_docker
  check_start_settings
  ensure_volumes_and_key
  copy_private_config
  if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
    bash "$0" build
  fi
  if container_exists; then
    docker rm -f "$CONTAINER" >/dev/null
  fi

  gateway_args
  docker run -d --name "$CONTAINER" --restart unless-stopped \
    -p "127.0.0.1:$PORT:$PORT" \
    "${GATEWAY_ARGS[@]}" "$IMAGE" --config /run/config/config.yaml >/dev/null

  local startup_timeout="${CHAT_GATEWAY_STARTUP_TIMEOUT_SECONDS:-60}"
  if [[ ! "$startup_timeout" =~ ^[0-9]+$ ]] || (( startup_timeout < 1 || startup_timeout > 600 )); then
    echo "CHAT_GATEWAY_STARTUP_TIMEOUT_SECONDS must be between 1 and 600" >&2
    exit 1
  fi
  local health_url="http://127.0.0.1:$PORT/health"
  local deadline=$((SECONDS + startup_timeout))
  until curl --fail --silent --show-error "$health_url" >/dev/null 2>&1; do
    if (( SECONDS >= deadline )); then
      echo "Chat Gateway did not become healthy within ${startup_timeout}s." >&2
      echo "The container is left running for diagnosis. Inspect it with '$0 logs' or '$0 status'." >&2
      exit 1
    fi
    sleep 1
  done

  echo "Chat Gateway is healthy at http://127.0.0.1:$PORT"
  echo "Container: $CONTAINER"
  echo "Persistent data: $DATA_VOLUME, $SESSION_VOLUME"
  echo "Encrypted-vault key: $KEY_VOLUME (mounted read-only; key is not printed)"
  if [[ -z "$EXTENSION_ID" ]]; then
    echo "CHAT_GATEWAY_EXTENSION_ID can optionally restrict relay access to one extension ID."
  fi
  echo "Local relay: no pairing, approval page or install token. Open the Chrome extension to connect."
  echo "Provider website authentication and Chrome cookie permissions are still required."
}

case "${1:-}" in
  init)
    init_config
    ;;
  enable-manus)
    enable_manus_config
    ;;
  manus-status)
    manus_config_status
    ;;
  manus-runtime-status)
    manus_runtime_status
    ;;
  build)
    build_image
    ;;
  start-version)
    start_version "${2:-}" "${3:-}"
    ;;
  start-edge)
    start_edge
    ;;
  start)
    require_docker
    if has_edge; then exec python3 "$ROOT/scripts/upgrade.py" start; fi
    start_gateway
    ;;
  stop)
    require_docker
    if has_edge; then exec python3 "$ROOT/scripts/upgrade.py" stop; fi
    # Longer than the gateway's own 30 s drain, which Docker's default 10 s cut.
    docker stop --time 45 "$CONTAINER" >/dev/null 2>&1 || true
    ;;
  restart)
    require_docker
    if has_edge; then exec python3 "$ROOT/scripts/upgrade.py" deploy --image "$IMAGE" --again; fi
    docker stop --time 45 "$CONTAINER" >/dev/null 2>&1 || true
    docker rm "$CONTAINER" >/dev/null 2>&1 || true
    start_gateway
    ;;
  status)
    require_docker
    use_active_version
    if container_exists; then
      docker ps --filter "name=^/$CONTAINER$" --format 'table {{.Names}}\t{{.Status}}\t{{.Ports}}'
      if curl --fail --silent --max-time 5 "http://127.0.0.1:$PORT/health" >/dev/null 2>&1; then
        echo "Health: healthy"
      else
        echo "Health: unhealthy (inspect with '$0 logs')" >&2
        exit 1
      fi
      # The running container's immutable image ID is distinct from a mutable
      # local tag. Never use git HEAD here to claim the installed version.
      image_id="$(docker inspect --format '{{.Image}}' "$CONTAINER" 2>/dev/null || true)"
      image_revision="$(docker inspect --format '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$CONTAINER" 2>/dev/null || true)"
      [[ "$image_id" =~ ^sha256:[a-f0-9]{64}$ ]] || image_id="unknown"
      [[ "$image_revision" =~ ^[a-f0-9]{40}$ ]] || image_revision="unknown"
      binary_revision="unknown"
      if command -v python3 >/dev/null 2>&1; then
        # Parse only allowlisted build identity from bounded JSON, never echo
        # arbitrary gateway output, upstream errors, prompts or credentials.
        binary_revision="$(curl --fail --silent --max-time 5 "http://127.0.0.1:$PORT/health" | python3 -c '
import json, re, sys
try:
    raw = sys.stdin.buffer.read(262145)
    if len(raw) > 262144:
        raise ValueError("oversize")
    doc = json.loads(raw)
    rev = doc.get("build", {}).get("source_sha", "unknown")
    print(rev if isinstance(rev, str) and re.fullmatch(r"[a-f0-9]{40}", rev) else "unknown")
except (ValueError, TypeError, AttributeError, UnicodeDecodeError):
    print("unknown")
' 2>/dev/null)" || binary_revision="unknown"
      fi
      [[ "$binary_revision" =~ ^[a-f0-9]{40}$ ]] || binary_revision="unknown"
      echo "Running image ID: $image_id"
      echo "Image revision: $image_revision"
      echo "Binary revision: $binary_revision"
      if [[ "$image_revision" == "unknown" || "$binary_revision" == "unknown" ]]; then
        echo "Build provenance: unverifiable"
      elif [[ "$image_revision" == "$binary_revision" ]]; then
        echo "Build provenance: match"
      else
        echo "Build provenance: mismatch"
      fi
    else
      echo "Container $CONTAINER is not created."
    fi
    ;;
  logs)
    require_docker
    use_active_version
    docker logs --follow "$CONTAINER"
    ;;
  pairing-code)
    require_docker
    use_active_version
    if ! container_exists; then
      echo "Gateway container not found. Start the gateway first." >&2
      exit 1
    fi
    admin_secret="$(docker run --rm --mount "type=volume,source=$KEY_VOLUME,target=/vault,readonly" alpine:3.22 cat /vault/pairing-admin.key)"
    response="$(curl --fail --silent --show-error --max-time 10 -X POST "http://127.0.0.1:$PORT/relay/v1/pairing-code/rotate" -H "Authorization: Bearer $admin_secret")"
    unset admin_secret
    code="$(printf '%s\n' "$response" | sed -n 's/.*"code"[[:space:]]*:[[:space:]]*"\([0-9]\{8\}\)".*/\1/p')"
    if [[ ! "$code" =~ ^[0-9]{8}$ ]]; then
      echo "Gateway did not return a valid pairing code" >&2
      exit 1
    fi
    printf '%s\n' "$code"
    ;;
  chatgpt-connect|chatgpt-enable-plan|chatgpt-auth-status|chatgpt-disconnect)
    require_docker
    ensure_volumes_and_key
    oauth_profile="${2:-default}"
    oauth_port="${CHAT_GATEWAY_OAUTH_PORT:-14845}"
    if [[ ! "$oauth_port" =~ ^[0-9]{1,5}$ ]] || (( 10#$oauth_port < 1024 || 10#$oauth_port > 65535 )); then
      echo "CHAT_GATEWAY_OAUTH_PORT must be between 1024 and 65535" >&2
      exit 2
    fi
    oauth_args=(--rm --log-driver none --network "$NETWORK" --memory 256m --memory-swap 256m
      --mount "type=volume,source=$SESSION_VOLUME,target=/app/sessions"
      --mount "type=volume,source=$KEY_VOLUME,target=/run/secrets,readonly"
      -e CHAT_GATEWAY_SESSION_STORE=vault
      -e CHAT_GATEWAY_VAULT_KEY_FILE=/run/secrets/vault.key)
    case "$1" in
      chatgpt-connect|chatgpt-enable-plan)
        oauth_login_args=()
        if [[ "$1" == "chatgpt-enable-plan" ]]; then oauth_login_args+=(--chatgpt-enable-plan); fi
        oauth_args+=(-p "127.0.0.1:$oauth_port:$oauth_port" -e CHAT_GATEWAY_DOCKER_LOCAL_BIND=1)
        docker run "${oauth_args[@]}" "$IMAGE" --chatgpt-connect --chatgpt-profile "$oauth_profile" --chatgpt-callback-port "$oauth_port" "${oauth_login_args[@]}" | while IFS= read -r line; do
          case "$line" in
            "http://127.0.0.1:$oauth_port/")
              echo "Continue with ChatGPT in your browser and review the requested plan access."
              open_browser "$line"
              ;;
            *) printf '%s\n' "$line" ;;
          esac
        done
        ;;
      chatgpt-auth-status) docker run "${oauth_args[@]}" "$IMAGE" --chatgpt-auth-status ;;
      chatgpt-disconnect) docker run "${oauth_args[@]}" "$IMAGE" --chatgpt-logout --chatgpt-profile "$oauth_profile" ;;
    esac
    ;;
  login)
    require_docker
    provider="${2:-}"
    case "$provider" in
      chatgpt) url="https://chatgpt.com/" ;;
      claude) url="https://claude.ai/" ;;
      gemini) url="https://gemini.google.com/" ;;
      grok) url="https://grok.com/" ;;
      qwen) url="https://chat.qwen.ai/" ;;
      metaai) url="https://www.meta.ai/" ;;
      mistral) url="https://chat.mistral.ai/" ;;
      perplexity) url="https://www.perplexity.ai/" ;;
      manus) url="https://manus.im/app" ;;
      lumo) url="https://lumo.proton.me/" ;;
      *) echo "Usage: $0 login <chatgpt|claude|gemini|grok|qwen|metaai|mistral|perplexity|manus|lumo>" >&2; exit 2 ;;
    esac
    echo "Sign in in your normal external browser, complete MFA/CAPTCHA there, then use the Chat Gateway Relay extension to link $provider."
    echo "The extension transfers provider cookies to the encrypted Docker vault; passwords are never collected by the gateway."
    open_browser "$url"
    ;;
  *)
    usage
    exit 2
    ;;
esac
