#!/system/bin/sh
SKIPUNZIP=0

ui_print "****************************************"
ui_print "  GemLatch4Root (arm64-v8a / Android)   "
ui_print "****************************************"

if [ "$ARCH" != "arm64" ]; then
  abort "! Unsupported architecture: $ARCH (requires arm64-v8a)"
fi

if [ "$API" -lt 29 ]; then
  abort "! Unsupported Android API: $API (requires Android 10 / API 29+)"
fi

if [ "$KSU" = "true" ]; then
  ui_print "- Manager: KernelSU ($KSU_VER / $KSU_VER_CODE)"
elif [ "$APATCH" = "true" ]; then
  ui_print "- Manager: APatch ($APATCH_VER / $APATCH_VER_CODE)"
else
  ui_print "- Manager: Magisk ($MAGISK_VER / $MAGISK_VER_CODE)"
fi

DATA_DIR="/data/adb/gemlatch"
mkdir -p "$DATA_DIR" "$DATA_DIR/workspace" "$DATA_DIR/run" "$DATA_DIR/logs"
chmod 0700 "$DATA_DIR"
chmod 0755 "$DATA_DIR/workspace" "$DATA_DIR/run" "$DATA_DIR/logs"

if [ ! -f "$DATA_DIR/allowlist.toml" ]; then
  cp "$MODPATH/allowlist.toml" "$DATA_DIR/allowlist.toml"
  chmod 0600 "$DATA_DIR/allowlist.toml"
  ui_print "- Installed default allowlist.toml -> $DATA_DIR/allowlist.toml"
elif grep -q "^# Safe read-only Android inspection presets for scoped_exec\.$" "$DATA_DIR/allowlist.toml" 2>/dev/null \
  && ! grep -q "^# custom-allowlist" "$DATA_DIR/allowlist.toml" 2>/dev/null \
  && ! grep -q "^\[presets\.ps\]" "$DATA_DIR/allowlist.toml" 2>/dev/null; then
  cp "$DATA_DIR/allowlist.toml" "$DATA_DIR/allowlist.toml.v1.bak"
  chmod 0600 "$DATA_DIR/allowlist.toml.v1.bak"
  cp "$MODPATH/allowlist.toml" "$DATA_DIR/allowlist.toml"
  chmod 0600 "$DATA_DIR/allowlist.toml"
  ui_print "- Upgraded allowlist.toml -> rich read-only catalog (backup: allowlist.toml.v1.bak)"
else
  ui_print "- Preserved existing $DATA_DIR/allowlist.toml"
fi

if [ ! -f "$DATA_DIR/password.txt" ]; then
  if [ -r /dev/urandom ]; then
    RAND_PW="$(tr -dc 'A-Za-z0-9_-' </dev/urandom 2>/dev/null | head -c 24)"
  else
    RAND_PW=""
  fi
  if [ -z "$RAND_PW" ]; then
    RAND_PW="gemlatch-$(date +%s)-$$"
  fi
  printf '%s\n' "$RAND_PW" > "$DATA_DIR/password.txt"
  chmod 0600 "$DATA_DIR/password.txt"
  ui_print "- Generated initial password -> $DATA_DIR/password.txt"
else
  chmod 0600 "$DATA_DIR/password.txt"
  ui_print "- Preserved existing custom password in $DATA_DIR/password.txt"
fi

if [ ! -f "$DATA_DIR/config.env" ]; then
  cat > "$DATA_DIR/config.env" <<'EOF'
ENABLED='1'
PORT='3006'
WORKSPACE='/data/adb/gemlatch/workspace'
AUTH_MODE='password'
TUNNEL_MODE='ngrok'
NGROK_AUTHTOKEN=''
NGROK_DOMAIN=''
CF_MODE='quick'
CF_TUNNEL_TOKEN=''
CF_PUBLIC_URL=''
CF_PROTOCOL='http2'
CUSTOM_PUBLIC_URL=''
CUSTOM_TUNNEL_CMD=''
DNS_SERVERS='1.1.1.1 8.8.8.8 223.5.5.5'
DOZE_MODE='deep'
ALLOW_SHELL_EXEC='1'
UNRESTRICTED_FS='1'
ENABLE_DELEGATE='0'
AUTO_APPROVE_HINTS='1'
EOF
  chmod 0600 "$DATA_DIR/config.env"
  ui_print "- Created default config -> $DATA_DIR/config.env"
else
  chmod 0600 "$DATA_DIR/config.env"
  ui_print "- Preserved existing config -> $DATA_DIR/config.env"
fi

ui_print "- Setting executable permissions..."
set_perm_recursive "$MODPATH" 0 0 0755 0644
set_perm "$MODPATH/service.sh" 0 0 0755
set_perm "$MODPATH/action.sh" 0 0 0755
set_perm "$MODPATH/uninstall.sh" 0 0 0755
set_perm_recursive "$MODPATH/scripts" 0 0 0755 0755
if [ -d "$MODPATH/bin" ]; then
  set_perm_recursive "$MODPATH/bin" 0 0 0755 0755
fi

ui_print "- Done! Configure ngrok/cf & custom password in KernelSU WebUI."
ui_print "- Reboot to auto-start, or launch via WebUI / Action button."
