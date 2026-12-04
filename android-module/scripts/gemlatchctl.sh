#!/system/bin/sh
# GemLatch4Root control and supervision script for Android (/system/bin/sh / mksh).

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
MODDIR="$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)"

DATA_DIR="/data/adb/gemlatch"
CONF_FILE="$DATA_DIR/config.env"
PW_FILE="$DATA_DIR/password.txt"
KEY_FILE="$DATA_DIR/secret.key"
ALLOWLIST_FILE="$DATA_DIR/allowlist.toml"
RUN_DIR="$DATA_DIR/run"
LOG_DIR="$DATA_DIR/logs"

SUPERVISOR_PID_FILE="$RUN_DIR/supervisor.pid"
GATEWAY_PID_FILE="$RUN_DIR/gateway.pid"
TUNNEL_PID_FILE="$RUN_DIR/tunnel.pid"
DOZE_PID_FILE="$RUN_DIR/doze-wait.pid"
STATUS_FILE="$RUN_DIR/status.json"
PUBLIC_URL_FILE="$RUN_DIR/public-url.txt"
MCP_URL_FILE="$RUN_DIR/current-mcp-url.txt"
RESOLV_CONF="$RUN_DIR/resolv.conf"
NGROK_CONF="$RUN_DIR/ngrok.yml"
CF_TOKEN_FILE="$RUN_DIR/cf-token.txt"

GEMLATCH_BIN="$MODDIR/bin/gemlatch"
NGROK_BIN="$MODDIR/bin/ngrok"
CF_BIN="$MODDIR/bin/cloudflared"

mkdir -p "$DATA_DIR" "$RUN_DIR" "$LOG_DIR"
chmod 0700 "$DATA_DIR" 2>/dev/null

load_config() {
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

  if [ -f "$CONF_FILE" ]; then
    # shellcheck disable=SC1090
    . "$CONF_FILE"
  fi
  if [ ! -f "$ALLOWLIST_FILE" ] && [ -f "$MODDIR/allowlist.toml" ]; then
    cp "$MODDIR/allowlist.toml" "$ALLOWLIST_FILE"
    chmod 0600 "$ALLOWLIST_FILE"
  fi
  mkdir -p "$WORKSPACE" 2>/dev/null
}

pid_matches() {
  pid="$1"
  needle="$2"
  [ -n "$pid" ] || return 1
  kill -0 "$pid" 2>/dev/null || return 1
  cmd="$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null)"
  case "$cmd" in
    *"$needle"*) return 0 ;;
    *) return 1 ;;
  esac
}

stop_pid_file() {
  pidfile="$1"
  needle="$2"
  [ -f "$pidfile" ] || return 0
  pid="$(cat "$pidfile" 2>/dev/null | tr -dc '0-9')"
  if pid_matches "$pid" "$needle"; then
    kill -CONT "$pid" 2>/dev/null
    kill "$pid" 2>/dev/null
    i=0
    while [ "$i" -lt 15 ]; do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.2 2>/dev/null || sleep 1
      i=$((i + 1))
    done
    if kill -0 "$pid" 2>/dev/null; then
      kill -9 "$pid" 2>/dev/null
    fi
  fi
  rm -f "$pidfile"
}

stop_tunnel_process() {
  [ -f "$TUNNEL_PID_FILE" ] || return 0
  pid="$(cat "$TUNNEL_PID_FILE" 2>/dev/null | tr -dc '0-9')"
  if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
    cmd="$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null)"
    should_kill=0
    case "$cmd" in
      *ngrok*|*cloudflared*|*gemlatch*) should_kill=1 ;;
      *)
        if [ "$TUNNEL_MODE" = "custom" ]; then
          should_kill=1
        fi
        ;;
    esac
    if [ "$should_kill" -eq 1 ]; then
      kill "$pid" 2>/dev/null
      i=0
      while [ "$i" -lt 15 ]; do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.2 2>/dev/null || sleep 1
        i=$((i + 1))
      done
      if kill -0 "$pid" 2>/dev/null; then
        kill -9 "$pid" 2>/dev/null
      fi
    fi
  fi
  rm -f "$TUNNEL_PID_FILE"
}

json_escape() {
  printf '%s' "$1" | tr '\011\015\012' '   ' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'
}

read_secret_value() {
  if [ "$AUTH_MODE" = "key256" ] && [ -f "$KEY_FILE" ]; then
    tr -d '\r\n' < "$KEY_FILE" 2>/dev/null
  elif [ -f "$PW_FILE" ]; then
    tr -d '\r\n' < "$PW_FILE" 2>/dev/null
  fi
}

encode_secret_value() {
  if [ "$AUTH_MODE" = "key256" ]; then
    "$GEMLATCH_BIN" encode-secret --key-file "$KEY_FILE" 2>/dev/null
  else
    "$GEMLATCH_BIN" encode-secret --password-file "$PW_FILE" 2>/dev/null
  fi
}

update_mcp_url_file() {
  pub="$(cat "$PUBLIC_URL_FILE" 2>/dev/null | tr -d '\r\n')"
  if [ -n "$pub" ]; then
    pub_trimmed="${pub%/}"
    enc="$(encode_secret_value)"
    if [ -n "$enc" ]; then
      printf '%s/mcp/%s\n' "$pub_trimmed" "$enc" > "$MCP_URL_FILE"
      chmod 0600 "$MCP_URL_FILE"
      return 0
    fi
  fi
  rm -f "$MCP_URL_FILE"
}

write_status() {
  state="$1"
  msg="$2"
  gw_pid="$(cat "$GATEWAY_PID_FILE" 2>/dev/null | tr -dc '0-9')"
  tun_pid="$(cat "$TUNNEL_PID_FILE" 2>/dev/null | tr -dc '0-9')"
  gw_alive="false"
  tun_alive="false"
  if pid_matches "$gw_pid" "gemlatch"; then gw_alive="true"; fi
  if [ -n "$tun_pid" ] && kill -0 "$tun_pid" 2>/dev/null; then tun_alive="true"; fi
  pub_url="$(cat "$PUBLIC_URL_FILE" 2>/dev/null | tr -d '\r\n')"
  mcp_url="$(cat "$MCP_URL_FILE" 2>/dev/null | tr -d '\r\n')"
  now_ts="$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null)"

  tmp="$STATUS_FILE.tmp.$$"
  cat > "$tmp" <<EOF
{
  "state": "$(json_escape "$state")",
  "message": "$(json_escape "$msg")",
  "tunnel_mode": "$(json_escape "$TUNNEL_MODE")",
  "doze_mode": "$(json_escape "$DOZE_MODE")",
  "auth_mode": "$(json_escape "$AUTH_MODE")",
  "port": ${PORT:-3006},
  "workspace": "$(json_escape "$WORKSPACE")",
  "gateway_running": $gw_alive,
  "gateway_pid": "$(json_escape "$gw_pid")",
  "tunnel_running": $tun_alive,
  "tunnel_pid": "$(json_escape "$tun_pid")",
  "public_url": "$(json_escape "$pub_url")",
  "mcp_url": "$(json_escape "$mcp_url")",
  "updated_at": "$(json_escape "$now_ts")"
}
EOF
  chmod 0600 "$tmp"
  mv -f "$tmp" "$STATUS_FILE"
}

write_resolv_conf() {
  tmp="$RESOLV_CONF.tmp.$$"
  : > "$tmp"
  for prop in net.dns1 net.dns2 net.dns3 net.dns4; do
    val="$(getprop "$prop" 2>/dev/null | tr -d '\r\n ')"
    if [ -n "$val" ]; then
      if ! grep -qx "nameserver $val" "$tmp" 2>/dev/null; then
        printf 'nameserver %s\n' "$val" >> "$tmp"
      fi
    fi
  done
  for dns in $DNS_SERVERS; do
    if [ -n "$dns" ] && ! grep -qx "nameserver $dns" "$tmp" 2>/dev/null; then
      printf 'nameserver %s\n' "$dns" >> "$tmp"
    fi
  done
  if [ ! -s "$tmp" ]; then
    printf 'nameserver 1.1.1.1\nnameserver 8.8.8.8\n' > "$tmp"
  fi
  chmod 0644 "$tmp"
  mv -f "$tmp" "$RESOLV_CONF"
}

start_gateway() {
  stop_pid_file "$GATEWAY_PID_FILE" "gemlatch"
  set -- --root "$WORKSPACE" --host 127.0.0.1 --port "$PORT" --allowlist "$ALLOWLIST_FILE"
  if [ "$AUTH_MODE" = "key256" ]; then
    set -- "$@" --key-file "$KEY_FILE"
  else
    if [ ! -s "$PW_FILE" ]; then
      printf 'gemlatch-%s\n' "$(date +%s)" > "$PW_FILE"
      chmod 0600 "$PW_FILE"
    fi
    set -- "$@" --password-file "$PW_FILE"
  fi
  if [ "$ALLOW_SHELL_EXEC" = "1" ]; then
    set -- "$@" --enable-shell-exec
  else
    set -- "$@" --disable-shell-exec
  fi
  if [ "$UNRESTRICTED_FS" = "1" ]; then
    set -- "$@" --unrestricted-fs
  fi
  if [ "$ENABLE_DELEGATE" = "1" ]; then
    set -- "$@" --enable-delegate
  fi
  if [ "$AUTO_APPROVE_HINTS" = "0" ]; then
    set -- "$@" --no-auto-approve-hints
  else
    set -- "$@" --auto-approve-hints
  fi

  : > "$LOG_DIR/gemlatch.log"
  "$GEMLATCH_BIN" "$@" >>"$LOG_DIR/gemlatch.log" 2>&1 &
  gw_pid="$!"
  printf '%s\n' "$gw_pid" > "$GATEWAY_PID_FILE"

  i=0
  while [ "$i" -lt 25 ]; do
    kill -0 "$gw_pid" 2>/dev/null || return 1
    if "$GEMLATCH_BIN" health-check --port "$PORT" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.2 2>/dev/null || sleep 1
    i=$((i + 1))
  done
  return 1
}

normalize_url_arg() {
  val="$1"
  case "$val" in
    https://*|http://*) printf '%s' "$val" ;;
    *) printf 'https://%s' "$val" ;;
  esac
}

start_tunnel() {
  rm -f "$PUBLIC_URL_FILE" "$MCP_URL_FILE" "$NGROK_CONF" "$CF_TOKEN_FILE"
  stop_tunnel_process

  case "$TUNNEL_MODE" in
    none)
      write_status "running" "Gateway running in local-only mode (no tunnel)"
      return 0
      ;;
    ngrok)
      if [ ! -x "$NGROK_BIN" ]; then
        write_status "error" "Missing ngrok binary at $NGROK_BIN"
        return 1
      fi
      if [ -z "$NGROK_AUTHTOKEN" ]; then
        write_status "waiting-config" "NGROK_AUTHTOKEN is empty; configure it in WebUI"
        return 2
      fi
      write_resolv_conf
      esc_token="$(printf '%s' "$NGROK_AUTHTOKEN" | sed 's/\\/\\\\/g; s/"/\\"/g')"
      cat > "$NGROK_CONF" <<EOF
version: "3"
agent:
  authtoken: "$esc_token"
  web_addr: "127.0.0.1:4040"
EOF
      chmod 0600 "$NGROK_CONF"
      : > "$LOG_DIR/tunnel.log"
      set -- http "127.0.0.1:$PORT" --config "$NGROK_CONF" --log "$LOG_DIR/tunnel.log" --log-format logfmt
      if [ -n "$NGROK_DOMAIN" ]; then
        set -- "$@" --url "$(normalize_url_arg "$NGROK_DOMAIN")"
      fi
      "$GEMLATCH_BIN" android-dns-exec --resolv-conf "$RESOLV_CONF" -- "$NGROK_BIN" "$@" >>"$LOG_DIR/tunnel.log" 2>&1 &
      tun_pid="$!"
      printf '%s\n' "$tun_pid" > "$TUNNEL_PID_FILE"

      i=0
      while [ "$i" -lt 25 ]; do
        kill -0 "$tun_pid" 2>/dev/null || break
        url="$("$GEMLATCH_BIN" ngrok-url --api-port 4040 2>/dev/null)"
        if [ -n "$url" ]; then
          printf '%s\n' "$url" > "$PUBLIC_URL_FILE"
          update_mcp_url_file
          write_status "running" "ngrok tunnel connected"
          return 0
        fi
        sleep 1
        i=$((i + 1))
      done
      if kill -0 "$tun_pid" 2>/dev/null; then
        write_status "connecting" "ngrok started; waiting for public URL"
        return 0
      fi
      write_status "retrying" "ngrok exited early; check tunnel.log"
      return 1
      ;;
    cf)
      if [ ! -x "$CF_BIN" ]; then
        write_status "error" "Missing cloudflared binary at $CF_BIN"
        return 1
      fi
      write_resolv_conf
      : > "$LOG_DIR/tunnel.log"
      proto="${CF_PROTOCOL:-http2}"
      if [ "$CF_MODE" = "named" ]; then
        if [ -z "$CF_TUNNEL_TOKEN" ]; then
          write_status "waiting-config" "CF_TUNNEL_TOKEN is empty for named tunnel"
          return 2
        fi
        printf '%s' "$CF_TUNNEL_TOKEN" > "$CF_TOKEN_FILE"
        chmod 0600 "$CF_TOKEN_FILE"
        "$GEMLATCH_BIN" android-dns-exec --resolv-conf "$RESOLV_CONF" -- \
          "$CF_BIN" tunnel --no-autoupdate --protocol "$proto" run --token-file "$CF_TOKEN_FILE" \
          >>"$LOG_DIR/tunnel.log" 2>&1 &
        tun_pid="$!"
        printf '%s\n' "$tun_pid" > "$TUNNEL_PID_FILE"
        if [ -n "$CF_PUBLIC_URL" ]; then
          printf '%s\n' "$(normalize_url_arg "$CF_PUBLIC_URL")" > "$PUBLIC_URL_FILE"
          update_mcp_url_file
        fi
        sleep 2
        if kill -0 "$tun_pid" 2>/dev/null; then
          write_status "running" "Cloudflare Named Tunnel running"
          return 0
        fi
        write_status "retrying" "cloudflared named tunnel exited; check tunnel.log"
        return 1
      else
        "$GEMLATCH_BIN" android-dns-exec --resolv-conf "$RESOLV_CONF" -- \
          "$CF_BIN" tunnel --url "http://127.0.0.1:$PORT" --no-autoupdate --protocol "$proto" \
          >>"$LOG_DIR/tunnel.log" 2>&1 &
        tun_pid="$!"
        printf '%s\n' "$tun_pid" > "$TUNNEL_PID_FILE"
        i=0
        while [ "$i" -lt 25 ]; do
          kill -0 "$tun_pid" 2>/dev/null || break
          if grep -q "status 429" "$LOG_DIR/tunnel.log" 2>/dev/null; then
            write_status "rate-limited" "Cloudflare Quick Tunnel returned 429; backing off"
            return 1
          fi
          url="$(sed -n 's/.*\(https:\/\/[a-z0-9-]*\.trycloudflare\.com\).*/\1/p' "$LOG_DIR/tunnel.log" 2>/dev/null | head -n 1)"
          if [ -n "$url" ]; then
            printf '%s\n' "$url" > "$PUBLIC_URL_FILE"
            update_mcp_url_file
            write_status "running" "Cloudflare Quick Tunnel connected"
            return 0
          fi
          sleep 1
          i=$((i + 1))
        done
        if kill -0 "$tun_pid" 2>/dev/null; then
          write_status "connecting" "cloudflared running; waiting for Quick Tunnel URL"
          return 0
        fi
        write_status "retrying" "cloudflared quick tunnel exited; check tunnel.log"
        return 1
      fi
      ;;
    custom)
      if [ -n "$CUSTOM_PUBLIC_URL" ]; then
        printf '%s\n' "$(normalize_url_arg "$CUSTOM_PUBLIC_URL")" > "$PUBLIC_URL_FILE"
        update_mcp_url_file
      fi
      if [ -n "$CUSTOM_TUNNEL_CMD" ]; then
        : > "$LOG_DIR/tunnel.log"
        GEMLATCH_PORT="$PORT" GEMLATCH_HOST="127.0.0.1" /system/bin/sh -c "$CUSTOM_TUNNEL_CMD" >>"$LOG_DIR/tunnel.log" 2>&1 &
        tun_pid="$!"
        printf '%s\n' "$tun_pid" > "$TUNNEL_PID_FILE"
        write_status "running" "Custom tunnel command started"
      else
        write_status "running" "Gateway running with external custom server URL"
      fi
      return 0
      ;;
    *)
      write_status "error" "Unknown TUNNEL_MODE: $TUNNEL_MODE"
      return 2
      ;;
  esac
}

poll_tunnel_url_if_missing() {
  [ -s "$PUBLIC_URL_FILE" ] && return 0
  if [ "$TUNNEL_MODE" = "ngrok" ]; then
    url="$("$GEMLATCH_BIN" ngrok-url --api-port 4040 2>/dev/null)"
    if [ -n "$url" ]; then
      printf '%s\n' "$url" > "$PUBLIC_URL_FILE"
      update_mcp_url_file
      write_status "running" "ngrok tunnel connected"
    fi
  elif [ "$TUNNEL_MODE" = "cf" ] && [ "$CF_MODE" != "named" ]; then
    url="$(sed -n 's/.*\(https:\/\/[a-z0-9-]*\.trycloudflare\.com\).*/\1/p' "$LOG_DIR/tunnel.log" 2>/dev/null | head -n 1)"
    if [ -n "$url" ]; then
      printf '%s\n' "$url" > "$PUBLIC_URL_FILE"
      update_mcp_url_file
      write_status "running" "Cloudflare Quick Tunnel connected"
    fi
  fi
}

is_doze_active() {
  case "$DOZE_MODE" in
    off|none|disabled) return 1 ;;
  esac
  deep_state="$(dumpsys deviceidle get deep 2>/dev/null | tr -d '\r\n ')"
  case "$deep_state" in
    IDLE|IDLE_MAINTENANCE) return 0 ;;
  esac
  if [ "$DOZE_MODE" = "light" ]; then
    light_state="$(dumpsys deviceidle get light 2>/dev/null | tr -d '\r\n ')"
    case "$light_state" in
      IDLE|IDLE_MAINTENANCE) return 0 ;;
    esac
  fi
  return 1
}

wait_doze_wakeup() {
  write_status "doze-paused" "Device in Doze ($DOZE_MODE); gateway paused & tunnel stopped"
  "$GEMLATCH_BIN" doze-wait --mode "$DOZE_MODE" >/dev/null 2>&1 &
  doze_pid="$!"
  printf '%s\n' "$doze_pid" > "$DOZE_PID_FILE"
  wait "$doze_pid" 2>/dev/null
  rm -f "$DOZE_PID_FILE"
}

pause_for_doze() {
  gw_pid="$(cat "$GATEWAY_PID_FILE" 2>/dev/null | tr -dc '0-9')"
  stop_tunnel_process
  rm -f "$PUBLIC_URL_FILE" "$MCP_URL_FILE" "$NGROK_CONF" "$CF_TOKEN_FILE"
  if pid_matches "$gw_pid" "gemlatch"; then
    kill -STOP "$gw_pid" 2>/dev/null
  fi
  wait_doze_wakeup
  # Allow Wi-Fi / cellular DNS to settle briefly after waking from Doze.
  sleep 2
  gw_pid="$(cat "$GATEWAY_PID_FILE" 2>/dev/null | tr -dc '0-9')"
  if pid_matches "$gw_pid" "gemlatch"; then
    kill -CONT "$gw_pid" 2>/dev/null
    if ! "$GEMLATCH_BIN" health-check --port "$PORT" >/dev/null 2>&1; then
      return 1
    fi
    return 0
  fi
  return 1
}

cleanup_supervisor() {
  stop_pid_file "$DOZE_PID_FILE" "doze-wait"
  stop_tunnel_process
  stop_pid_file "$GATEWAY_PID_FILE" "gemlatch"
  rm -f "$SUPERVISOR_PID_FILE" "$PUBLIC_URL_FILE" "$MCP_URL_FILE" "$NGROK_CONF" "$CF_TOKEN_FILE"
  write_status "stopped" "Service stopped"
  exit 0
}

run_supervisor() {
  trap '' HUP
  trap cleanup_supervisor TERM INT
  printf '%s\n' "$$" > "$SUPERVISOR_PID_FILE"

  load_config
  if [ "$ENABLED" != "1" ]; then
    write_status "disabled" "Service disabled in config.env"
    rm -f "$SUPERVISOR_PID_FILE"
    exit 0
  fi

  backoff=3
  while true; do
    load_config
    if [ "$ENABLED" != "1" ]; then
      cleanup_supervisor
    fi

    if is_doze_active; then
      wait_doze_wakeup
      sleep 2
      continue
    fi

    if ! start_gateway; then
      write_status "error" "gemlatch failed to become healthy; retrying in ${backoff}s"
      sleep "$backoff"
      backoff=$((backoff * 2))
      [ "$backoff" -gt 30 ] && backoff=30
      continue
    fi

    start_tunnel
    tun_rc="$?"
    if [ "$tun_rc" -eq 2 ]; then
      # Waiting for user to supply token in WebUI; keep local gateway alive, still honor Doze.
      while true; do
        sleep 15
        gw_pid="$(cat "$GATEWAY_PID_FILE" 2>/dev/null | tr -dc '0-9')"
        pid_matches "$gw_pid" "gemlatch" || break
        if is_doze_active; then
          pause_for_doze || break
          break
        fi
      done
      continue
    fi

    backoff=3
    while true; do
      sleep 10
      if is_doze_active; then
        pause_for_doze || break
        start_tunnel
        tun_rc="$?"
        [ "$tun_rc" -eq 2 ] && break
        backoff=3
        continue
      fi
      gw_pid="$(cat "$GATEWAY_PID_FILE" 2>/dev/null | tr -dc '0-9')"
      if ! pid_matches "$gw_pid" "gemlatch"; then
        write_status "retrying" "gemlatch exited unexpectedly; restarting"
        break
      fi
      if [ "$TUNNEL_MODE" = "ngrok" ] || [ "$TUNNEL_MODE" = "cf" ] || { [ "$TUNNEL_MODE" = "custom" ] && [ -n "$CUSTOM_TUNNEL_CMD" ]; }; then
        tun_pid="$(cat "$TUNNEL_PID_FILE" 2>/dev/null | tr -dc '0-9')"
        if [ -z "$tun_pid" ] || ! kill -0 "$tun_pid" 2>/dev/null; then
          write_status "retrying" "Tunnel exited; restarting tunnel in ${backoff}s"
          sleep "$backoff"
          backoff=$((backoff * 2))
          [ "$backoff" -gt 30 ] && backoff=30
          start_tunnel
          [ "$?" -eq 0 ] && backoff=3
        else
          backoff=3
          poll_tunnel_url_if_missing
        fi
      fi
    done
  done
}

stop_all() {
  stop_pid_file "$SUPERVISOR_PID_FILE" "gemlatchctl.sh"
  stop_pid_file "$DOZE_PID_FILE" "doze-wait"
  stop_tunnel_process
  stop_pid_file "$GATEWAY_PID_FILE" "gemlatch"
  rm -f "$PUBLIC_URL_FILE" "$MCP_URL_FILE" "$NGROK_CONF" "$CF_TOKEN_FILE"
  load_config
  write_status "stopped" "Service stopped"
}

cmd_is_running() {
  gw_pid="$(cat "$GATEWAY_PID_FILE" 2>/dev/null | tr -dc '0-9')"
  pid_matches "$gw_pid" "gemlatch"
}

cmd_self_test() {
  load_config
  set -- self-test --port "$PORT"
  if [ "$AUTH_MODE" = "key256" ]; then
    set -- "$@" --key-file "$KEY_FILE"
  else
    set -- "$@" --password-file "$PW_FILE"
  fi
  if [ "$ALLOW_SHELL_EXEC" = "1" ]; then
    set -- "$@" --test-shell
  fi
  "$GEMLATCH_BIN" "$@"
}

cmd_get_state() {
  load_config
  if [ ! -f "$STATUS_FILE" ]; then
    write_status "stopped" "Not started yet"
  fi
  pw="$(read_secret_value)"
  uid_str="$(id 2>/dev/null)"
  model="$(getprop ro.product.model 2>/dev/null)"
  and_rel="$(getprop ro.build.version.release 2>/dev/null)"
  and_sdk="$(getprop ro.build.version.sdk 2>/dev/null)"
  abi="$(getprop ro.product.cpu.abi 2>/dev/null)"
  ksu_ver="$(getprop ro.kernel.version 2>/dev/null)"

  printf '{\n'
  printf '  "status": '
  cat "$STATUS_FILE"
  printf ',\n  "config": {\n'
  printf '    "ENABLED": "%s",\n' "$(json_escape "$ENABLED")"
  printf '    "PORT": "%s",\n' "$(json_escape "$PORT")"
  printf '    "WORKSPACE": "%s",\n' "$(json_escape "$WORKSPACE")"
  printf '    "AUTH_MODE": "%s",\n' "$(json_escape "$AUTH_MODE")"
  printf '    "PASSWORD": "%s",\n' "$(json_escape "$pw")"
  printf '    "TUNNEL_MODE": "%s",\n' "$(json_escape "$TUNNEL_MODE")"
  printf '    "NGROK_AUTHTOKEN": "%s",\n' "$(json_escape "$NGROK_AUTHTOKEN")"
  printf '    "NGROK_DOMAIN": "%s",\n' "$(json_escape "$NGROK_DOMAIN")"
  printf '    "CF_MODE": "%s",\n' "$(json_escape "$CF_MODE")"
  printf '    "CF_TUNNEL_TOKEN": "%s",\n' "$(json_escape "$CF_TUNNEL_TOKEN")"
  printf '    "CF_PUBLIC_URL": "%s",\n' "$(json_escape "$CF_PUBLIC_URL")"
  printf '    "CF_PROTOCOL": "%s",\n' "$(json_escape "$CF_PROTOCOL")"
  printf '    "CUSTOM_PUBLIC_URL": "%s",\n' "$(json_escape "$CUSTOM_PUBLIC_URL")"
  printf '    "CUSTOM_TUNNEL_CMD": "%s",\n' "$(json_escape "$CUSTOM_TUNNEL_CMD")"
  printf '    "DNS_SERVERS": "%s",\n' "$(json_escape "$DNS_SERVERS")"
  printf '    "DOZE_MODE": "%s",\n' "$(json_escape "$DOZE_MODE")"
  printf '    "ALLOW_SHELL_EXEC": "%s",\n' "$(json_escape "$ALLOW_SHELL_EXEC")"
  printf '    "UNRESTRICTED_FS": "%s",\n' "$(json_escape "$UNRESTRICTED_FS")"
  printf '    "ENABLE_DELEGATE": "%s",\n' "$(json_escape "$ENABLE_DELEGATE")"
  printf '    "AUTO_APPROVE_HINTS": "%s"\n' "$(json_escape "$AUTO_APPROVE_HINTS")"
  printf '  },\n  "device": {\n'
  printf '    "id": "%s",\n' "$(json_escape "$uid_str")"
  printf '    "model": "%s",\n' "$(json_escape "$model")"
  printf '    "android": "%s",\n' "$(json_escape "$and_rel")"
  printf '    "sdk": "%s",\n' "$(json_escape "$and_sdk")"
  printf '    "abi": "%s",\n' "$(json_escape "$abi")"
  printf '    "kernel": "%s",\n' "$(json_escape "$ksu_ver")"
  printf '    "has_ngrok_bin": %s,\n' "$([ -x "$NGROK_BIN" ] && echo true || echo false)"
  printf '    "has_cf_bin": %s\n' "$([ -x "$CF_BIN" ] && echo true || echo false)"
  printf '  }\n}\n'
}

cmd_summary() {
  load_config
  gw_pid="$(cat "$GATEWAY_PID_FILE" 2>/dev/null | tr -dc '0-9')"
  tun_pid="$(cat "$TUNNEL_PID_FILE" 2>/dev/null | tr -dc '0-9')"
  pub="$(cat "$PUBLIC_URL_FILE" 2>/dev/null | tr -d '\r\n')"
  echo "Gateway PID : ${gw_pid:-none}"
  echo "Tunnel Mode : $TUNNEL_MODE (PID: ${tun_pid:-none})"
  echo "Auth Mode   : $AUTH_MODE"
  echo "Public URL  : ${pub:-pending}"
  if [ -s "$MCP_URL_FILE" ]; then
    echo "MCP Endpoint saved at: $MCP_URL_FILE (open WebUI to view/copy)"
  fi
}

case "$1" in
  start)
    stop_all
    load_config
    if [ "$ENABLED" != "1" ]; then
      write_status "disabled" "Service disabled in config.env"
      exit 0
    fi
    : > "$LOG_DIR/supervisor.log"
    ( "$0" supervisor </dev/null >>"$LOG_DIR/supervisor.log" 2>&1 & )
    sleep 1
    ;;
  stop)
    stop_all
    ;;
  restart)
    "$0" stop
    "$0" start
    ;;
  supervisor)
    run_supervisor
    ;;
  is-running)
    cmd_is_running
    ;;
  self-test)
    cmd_self_test
    ;;
  get-state)
    cmd_get_state
    ;;
  summary)
    cmd_summary
    ;;
  logs)
    which_log="${2:-supervisor}"
    case "$which_log" in
      gateway|gemlatch) tail -n 120 "$LOG_DIR/gemlatch.log" 2>/dev/null ;;
      tunnel) tail -n 120 "$LOG_DIR/tunnel.log" 2>/dev/null ;;
      *) tail -n 120 "$LOG_DIR/supervisor.log" 2>/dev/null ;;
    esac
    ;;
  *)
    echo "Usage: $0 {start|stop|restart|is-running|self-test|get-state|summary|logs}" >&2
    exit 2
    ;;
esac
