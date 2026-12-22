#!/usr/bin/env bash
# Smoke test of mb-bridged: the routes, the state of the CDP and the 503 of a
# dead CDP.  It runs the daemon exactly as it runs on the phone (no browser
# here, so the CDP is down) and checks that the answer is the diagnostic one.
set -euo pipefail

PORT=18787
CDP=19999
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN="$ROOT/rust/target/release/mb-bridged"
HOME_DIR=$(mktemp -d)

[ -x "$BIN" ] || { echo "missing $BIN (cargo build --release --manifest-path rust/Cargo.toml)"; exit 1; }

MB_BRIDGE_PORT=$PORT THORIUM_CDP_PORT=$CDP HOME=$HOME_DIR PREFIX=$HOME_DIR/usr \
  "$BIN" >"$HOME_DIR/log" 2>&1 &
PID=$!
trap 'kill $PID 2>/dev/null || true' EXIT

for _ in $(seq 1 30); do
  curl -sf -m 2 "http://127.0.0.1:$PORT/health" >/dev/null 2>&1 && break
  sleep 0.3
done

TOK=$(cat "$HOME_DIR/mb-bridge/token")
H=$(curl -sf -m 5 "http://127.0.0.1:$PORT/health")
echo "health: $H"
echo "$H" | grep -q '"cdp_socket"' || { echo "FAIL: /health has no cdp_socket"; exit 1; }
echo "$H" | grep -q '"cdp_ok"'    || { echo "FAIL: /health has no cdp_ok"; exit 1; }

I=$(curl -sf -m 5 -H "Authorization: Bearer $TOK" "http://127.0.0.1:$PORT/info")
echo "info: $I"
echo "$I" | grep -q '"cdp"' || { echo "FAIL: /info has no cdp"; exit 1; }

CODE=$(curl -s -o "$HOME_DIR/cdp.json" -w '%{http_code}' -m 20 \
  -H "Authorization: Bearer $TOK" "http://127.0.0.1:$PORT/cdp/json/version")
BODY=$(cat "$HOME_DIR/cdp.json")
echo "cdp: HTTP $CODE $BODY"
[ "$CODE" = "503" ] || { echo "FAIL: expected 503, got $CODE"; exit 1; }
echo "$BODY" | grep -q 'Thorium CDP unavailable' || { echo "FAIL: no diagnostic in the 503"; exit 1; }
echo "$BODY" | grep -q '"socket"' || { echo "FAIL: no socket flag in the 503"; exit 1; }

echo "SMOKE_OK"
