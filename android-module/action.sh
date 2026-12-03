#!/system/bin/sh
MODDIR="${0%/*}"
CTL="$MODDIR/scripts/gemlatchctl.sh"

echo "=== GemLatch4Root Action ==="
if "$CTL" is-running >/dev/null 2>&1; then
  echo "Service is running. Restarting to apply latest config..."
  "$CTL" restart
else
  echo "Service is stopped. Starting..."
  "$CTL" start
fi

sleep 2
echo ""
"$CTL" summary
