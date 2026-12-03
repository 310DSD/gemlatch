#!/system/bin/sh
MODDIR="${0%/*}"

# Wait until Android completes boot before starting network & tunnel supervisor.
while [ "$(getprop sys.boot_completed 2>/dev/null)" != "1" ]; do
  sleep 2
done

# Give connectivity/Wi-Fi/cellular stack a short moment after boot_completed.
sleep 3

chmod 0755 "$MODDIR/scripts/gemlatchctl.sh" 2>/dev/null
chmod 0755 "$MODDIR/bin/gemlatch" "$MODDIR/bin/ngrok" "$MODDIR/bin/cloudflared" 2>/dev/null

( "$MODDIR/scripts/gemlatchctl.sh" start </dev/null >/dev/null 2>&1 & )
