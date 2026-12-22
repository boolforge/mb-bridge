#!/system/bin/sh
# The kill-then-heal cycle of the Thorium CDP, ON THE PHONE.
#
# It kills the Thorium browser (the owner of the DevTools socket), watches the
# supervisor heal it and prints the version and the tab list through the PROXY
# (127.0.0.1:9222, the stable port).
#
# NEVER the DevTools port of the browser: that port is dynamic (it changes with
# every restart of Thorium), so anything pointed at it breaks on the next
# restart.  The stable front doors are the proxy's port and the tunnel's /cdp.
#
# Run it as root on the phone:  sh /data/local/tmp/phone-proof.sh

PKG=org.chromium.thorium
ACT=com.google.android.apps.chrome.Main
AM=/system/bin/am
PROXY=http://127.0.0.1:9222
BIN=/data/data/com.termux/files/usr/bin

echo "== 1. the state before the kill =="
echo "browser_pid=$(pidof $PKG 2>/dev/null) socket_count=$(grep -c chrome_devtools_remote /proc/net/unix)"
$BIN/thorium-cdp-ctl status
echo

echo "== 2. KILL the browser (the socket must die with it) =="
$AM force-stop $PKG
sleep 5
echo "browser_pid=$(pidof $PKG 2>/dev/null) socket_count=$(grep -c chrome_devtools_remote /proc/net/unix)"
echo "proxy: $(curl -s -m 8 $PROXY/json/version)"
echo

echo "== 3. the heal (the supervisor of mb-bridged, or the watchdog) =="
i=0
while [ $i -lt 120 ]; do
  sleep 2
  i=$((i+2))
  if curl -sf -m 6 $PROXY/json/version >/data/local/tmp/proof-version.json 2>/dev/null; then
    echo "the CDP answered again after ${i}s"
    break
  fi
done
if [ -s /data/local/tmp/proof-version.json ]; then
  cat /data/local/tmp/proof-version.json
else
  echo "the CDP did NOT come back"
  exit 1
fi
echo
echo "== 4. the tab list (through the proxy, i.e. through the socket) =="
curl -s -m 10 $PROXY/json/list
echo