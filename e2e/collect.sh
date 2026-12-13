#!/usr/bin/env bash
# Snapshot gateway observability for an investigation case.
# Sanitized by construction: bounded health fields, gateway_* metrics,
# and selected request lifecycle lines only. Never add request/response bodies.
# Usage: bash e2e/collect.sh <case-dir> [minutes-back]
set -euo pipefail
cd "$(dirname "$0")/.."

CASE_DIR="${1:?usage: bash e2e/collect.sh <case-dir> [minutes-back]}"
BACK="${2:-60}"
ORIGIN="${CHAT_GATEWAY_ORIGIN:-http://127.0.0.1:8080}"
mkdir -p "$CASE_DIR"

curl -sS --max-time 10 "$ORIGIN/health" \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); print(json.dumps({"status":d.get("status"),"build":d.get("build"),"providers":[{"name":p["name"],"session_state":p["session_state"],"routable":p["routable"],"successful_chat_observed":p.get("successful_chat_observed"),"last_session_error":p.get("last_session_error")} for p in d.get("providers",[])]}, indent=2))' \
  > "$CASE_DIR/health.json"

# Keep every gateway-owned metric family, including HTTP, relay-import,
# timeout, lifecycle and browser series. Never collect arbitrary exporters.
curl -sS --max-time 10 "$ORIGIN/metrics" \
  | grep -E '^(# (HELP|TYPE) gateway_|gateway_)' \
  > "$CASE_DIR/metrics.txt" || true

# Request-correlated completion lines carry no prompt/response content.
# Full request IDs are truncated to 8 chars on write.
docker logs --since "${BACK}m" chat-gateway 2>&1 \
  | sed 's/\\x1b\\[[0-9;]*m//g' \
  | grep -E "provider request completed|provider attempt failed|cooling down|all eligible provider attempts|chat request lifecycle completed|chat request dispatched to stream|provider send timed out without terminal response|send loop cancelled before terminal completion|generation complete" \
  | sed -E 's/request_id="?([a-f0-9]{8})[a-f0-9-]*"?/request_id=\\1/g; s/request_id=Some\\("([a-f0-9]{8})[a-f0-9-]*"\\)/request_id=\\1/g; s/attempt_id=[a-f0-9-]+/attempt_id=<redacted>/g' \
  | cut -c1-420 \
  > "$CASE_DIR/requests.log" || true

CAPTURED_AT="$(python3 -c 'from datetime import datetime, timezone; print(datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z"))')"
printf 'case: %s\\norigin: %s\\nwindow: last %s minutes\\ncaptured_at_utc: %s\\n' \
  "$CASE_DIR" "$ORIGIN" "$BACK" "$CAPTURED_AT" \
  > "$CASE_DIR/capture.txt"
echo "wrote $CASE_DIR/{health.json,metrics.txt,requests.log,capture.txt}"
