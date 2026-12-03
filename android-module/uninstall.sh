#!/system/bin/sh
MODDIR="${0%/*}"
CTL="$MODDIR/scripts/gemlatchctl.sh"

if [ -x "$CTL" ]; then
  "$CTL" stop >/dev/null 2>&1
fi

rm -rf /data/adb/gemlatch/run /data/adb/gemlatch/logs
