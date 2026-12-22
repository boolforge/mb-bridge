#!/usr/bin/env bash
# THE PROOF, WITH ONE COMMAND, FROM THE PC OF THE OWNER.
#
# The PC of the owner is the only machine that can reach the phone (Tailscale
# + adb).  This script:
#   1. shows that the INSTALLED binary carries the CDP state (cdp_ok/cdp_socket),
#   2. restarts the bridge (detached, so the closing of the adb shell cannot
#      take it down again) and waits for the tunnel,
#   3. runs the kill-then-heal cycle on the phone,
#   4. captures /cdp/json/version and the DevTools MCP tab list THROUGH the
#      tunnel,
#   5. prints everything, so the output can be pasted into the report.
#
# USAGE:  bash owner-proof.sh
#         DEVICE=1.2.3.4:5555 bash owner-proof.sh     (if the device is not the
#                                                       only one adb sees)
#
# NOTE ON THE PORT: the stable port is the PROXY's (127.0.0.1:9222 on the
# phone) or the tunnel's /cdp route.  The DevTools port OF THE BROWSER is
# dynamic (it changes with every restart of Thorium), so a bookmark or a page
# pointed at it is guaranteed to break: never use it.

set -u

ADB=${ADB:-adb}
B=/data/data/com.termux/files/usr/bin
H=/data/data/com.termux/files/home
RAW=https://raw.githubusercontent.com/boolforge/mb-bridge/feature/thorium-always-on
WORK=$(mktemp -d)

echo "==============================================================="
echo " 0. THE DEVICE (adb + the Tailscale route to the phone)"
echo "==============================================================="
# adb does not remember the phone between shells: if no device is listed, connect
# to the known addresses first (the Tailscale one and the LAN one).
if ! "$ADB" devices | awk 'NR>1 && $2=="device" {found=1} END {exit !found}'; then
  for CAND in "${PHONE:-100.73.87.10:5555}" 192.168.1.124:5555; do
    echo "connecting to $CAND ..."
    "$ADB" connect "$CAND" || true
  done
fi
"$ADB" devices || true
DEVICE=${DEVICE:-}
if [ -z "$DEVICE" ]; then
  DEVICE=$("$ADB" devices | awk 'NR>1 && $2=="device" {print $1; exit}')
fi
if [ -z "$DEVICE" ]; then
  echo "NO DEVICE: adb sees none.  The proof needs the Tailscale route to the"
  echo "phone (the sandbox of the agent cannot reach it: the egress filter"
  echo "resets every outbound TCP).  Fix the route and run this again."
  exit 1
fi
echo "device: $DEVICE"
echo

echo "==============================================================="
echo " 1. THE INSTALLED BINARY (the one that matters on the phone)"
echo "==============================================================="
"$ADB" -s "$DEVICE" shell su -c "ls -la $B/mb-bridged; grep -a -c 'cdp_ok' $B/mb-bridged; grep -a -c 'cdp_socket' $B/mb-bridged" || true
echo "(the two counts must be 1: the daemon reports the state of the CDP)"
echo

echo "==============================================================="
echo " 2. RESTART THE BRIDGE (detached)"
echo "==============================================================="
"$ADB" -s "$DEVICE" shell su -c "cd $H && HOME=$H PREFIX=$H/usr LD_LIBRARY_PATH=$H/usr/lib PATH=$H/usr/bin:/system/bin:/usr/bin setsid nohup $B/mb-bridge start > /data/local/tmp/mb-bridge-start.log 2>&1 < /dev/null &" || true
sleep 12
echo "--- the log of the start (this is where a failure shows up):"
"$ADB" -s "$DEVICE" shell su -c "tail -20 /data/local/tmp/mb-bridge-start.log" || true
"$ADB" -s "$DEVICE" shell su -c "netstat -ltn 2>/dev/null | grep 8787" || true
echo

URL=$(curl -s --max-time 20 https://gist.githubusercontent.com/boolforge/140f1631034883b23b7cf4eda151c9f7/raw/beacon.json | python3 -c 'import json,sys;print(json.load(sys.stdin).get("tunnel_url",""))' 2>/dev/null)
echo "tunnel: $URL"
for _ in $(seq 1 20); do
  curl -sf -m 10 "$URL/health" >/dev/null 2>&1 && break
  sleep 3
done
echo "--- /health through the tunnel (the state of the CDP is in it):"
curl -s --max-time 20 "$URL/health"; echo
echo

echo "==============================================================="
echo " 3. THE KILL-THEN-HEAL CYCLE (on the phone)"
echo "==============================================================="
curl -sL --max-time 30 "$RAW/ci/phone-proof.sh" -o "$WORK/phone-proof.sh" || true
"$ADB" -s "$DEVICE" push "$WORK/phone-proof.sh" /data/local/tmp/phone-proof.sh >/dev/null || true
"$ADB" -s "$DEVICE" shell su -c "sh /data/local/tmp/phone-proof.sh" || true
echo

echo "==============================================================="
echo " 4. THE TUNNEL: /cdp/json/version AND THE DEVTOOLS MCP TAB LIST"
echo "==============================================================="
TOKEN=$("$ADB" -s "$DEVICE" shell su -c "cat $H/mb-bridge/token" 2>/dev/null | tr -d '\r')
echo "--- GET $URL/cdp/json/version  (the proxy's port, never the browser's)"
curl -s --max-time 45 -H "Authorization: Bearer $TOKEN" "$URL/cdp/json/version"
echo
echo "--- POST $URL/mcp/thorium-devtools (tools/list)"
curl -s --max-time 60 -X POST "$URL/mcp/thorium-devtools" \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | head -c 1500
echo
echo "--- POST $URL/mcp/thorium-devtools (list_pages)"
curl -s --max-time 60 -X POST "$URL/mcp/thorium-devtools" \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_pages","arguments":{}}}' | head -c 2500
echo
echo "==============================================================="
echo " DONE: paste everything above into the report."
echo "==============================================================="