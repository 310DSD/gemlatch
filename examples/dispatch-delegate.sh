#!/usr/bin/env bash
# Single-turn dispatch helper for `gemlatch delegate` on Linux / macOS.
set -euo pipefail

TASK_FILE=""
TARGET_DIR="$(pwd)"
MODE="new"
MENTION="${GEMLATCH_MENTION:-gemlatch}"
UI_MODE="${GEMLATCH_UI_MODE:-}"
WEB_MODEL="${GEMLATCH_WEB_MODEL:-}"
GEMLATCH_BIN="${GEMLATCH_BIN:-}"
TIMEOUT_SEC=600
APPROVAL_TIMEOUT_SEC=180
PORT=3006
CDP_PORT=9222
FORCE=0
ALLOW_CROSS_ROOT=0
AUTO_SWITCH_WORKSPACE=0
CHECK_ONLY=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --task-file) TASK_FILE="$2"; shift 2 ;;
    --target-dir) TARGET_DIR="$2"; shift 2 ;;
    --mode) MODE="$2"; shift 2 ;;
    --mention) MENTION="$2"; shift 2 ;;
    --ui-mode) UI_MODE="$2"; shift 2 ;;
    --web-model) WEB_MODEL="$2"; shift 2 ;;
    --gemlatch-bin) GEMLATCH_BIN="$2"; shift 2 ;;
    --timeout-sec) TIMEOUT_SEC="$2"; shift 2 ;;
    --approval-timeout-sec) APPROVAL_TIMEOUT_SEC="$2"; shift 2 ;;
    --port) PORT="$2"; shift 2 ;;
    --cdp-port) CDP_PORT="$2"; shift 2 ;;
    --force) FORCE=1; shift ;;
    --allow-cross-root) ALLOW_CROSS_ROOT=1; shift ;;
    --auto-switch-workspace) AUTO_SWITCH_WORKSPACE=1; shift ;;
    --check-only) CHECK_ONLY=1; shift ;;
    *)
      echo "{\"ok\":false,\"error\":\"unknown_argument\",\"message\":\"Unknown argument: $1\"}"
      exit 1
      ;;
  esac
done

if [[ -z "$TASK_FILE" ]]; then
  echo '{"ok":false,"error":"missing_task_file","message":"--task-file is required"}'
  exit 1
fi
if [[ ! -f "$TASK_FILE" ]]; then
  echo "{\"ok\":false,\"error\":\"task_file_missing\",\"message\":\"Task file not found: $TASK_FILE\"}"
  exit 1
fi
if [[ ! -d "$TARGET_DIR" ]]; then
  echo "{\"ok\":false,\"error\":\"target_dir_missing\",\"message\":\"Target directory not found: $TARGET_DIR\"}"
  exit 1
fi
if [[ "$MODE" != "new" && "$MODE" != "continue" ]]; then
  echo "{\"ok\":false,\"error\":\"invalid_mode\",\"message\":\"--mode must be new or continue\"}"
  exit 1
fi
if ! command -v python3 >/dev/null 2>&1; then
  echo '{"ok":false,"error":"python3_missing","message":"python3 is required to parse /health JSON and canonicalize paths"}'
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ -n "$GEMLATCH_BIN" ]]; then
  BIN_PATH="$GEMLATCH_BIN"
elif command -v gemlatch >/dev/null 2>&1; then
  BIN_PATH="$(command -v gemlatch)"
elif [[ -x "$SCRIPT_DIR/../target/release/gemlatch" ]]; then
  BIN_PATH="$SCRIPT_DIR/../target/release/gemlatch"
else
  echo '{"ok":false,"error":"gemlatch_not_found","message":"Cannot locate gemlatch binary via --gemlatch-bin, GEMLATCH_BIN, PATH, or ../target/release/gemlatch"}'
  exit 1
fi

if [[ ! -x "$BIN_PATH" ]]; then
  echo "{\"ok\":false,\"error\":\"gemlatch_not_executable\",\"message\":\"Binary is not executable: $BIN_PATH\"}"
  exit 1
fi

HEALTH_URL="http://127.0.0.1:${PORT}/health"
if ! HEALTH_RAW="$(curl --noproxy '*' -fsS --max-time 3 "$HEALTH_URL" 2>/dev/null)"; then
  echo "{\"ok\":false,\"error\":\"gateway_unreachable\",\"message\":\"Cannot reach gemlatch gateway at ${HEALTH_URL}\"}"
  exit 1
fi

PREFLIGHT_JSON="$(
  python3 - "$HEALTH_RAW" "$TARGET_DIR" "$ALLOW_CROSS_ROOT" "$AUTO_SWITCH_WORKSPACE" <<'PY'
import json, os, sys

health_raw, target_dir = sys.argv[1], sys.argv[2]
allow_cross = sys.argv[3] == "1"
auto_switch = sys.argv[4] == "1"
try:
    h = json.loads(health_raw)
except Exception as e:
    print(json.dumps({"ok": False, "error": "gateway_invalid_health", "message": str(e)}))
    sys.exit(1)

if h.get("status") != "ok":
    print(json.dumps({"ok": False, "error": "gateway_unhealthy", "message": f"status={h.get('status')}"}))
    sys.exit(1)
if not h.get("delegate"):
    print(json.dumps({"ok": False, "error": "delegate_disabled", "message": "Gateway has delegate disabled; restart with --enable-delegate."}))
    sys.exit(1)

unrestricted_fs = bool(h.get("unrestricted_fs", False))
fs_mode = h.get("fs_mode") or ("unrestricted" if unrestricted_fs else "sandbox")
root = h.get("root") or ""
target_real = os.path.realpath(target_dir)
will_switch = False
if root:
    root_real = os.path.realpath(root)
    inside = target_real == root_real or target_real.startswith(root_real + os.sep)
    if not inside and not unrestricted_fs:
        if auto_switch:
            will_switch = True
        elif not allow_cross:
            print(json.dumps({
                "ok": False,
                "error": "outside_gateway_root",
                "message": f"TargetDir '{target_real}' is outside gateway root '{root_real}'. Pass --auto-switch-workspace or --allow-cross-root to override.",
                "target_dir": target_real,
                "gateway_root": root_real,
                "fs_mode": fs_mode,
            }))
            sys.exit(1)

print(json.dumps({
    "ok": True,
    "gateway_root": root,
    "target_dir": target_real,
    "fs_mode": fs_mode,
    "unrestricted_fs": unrestricted_fs,
    "will_switch": will_switch,
}))
PY
)" || {
  echo "$PREFLIGHT_JSON"
  exit 1
}

WILL_SWITCH="$(python3 -c 'import json,sys; print("1" if json.loads(sys.argv[1]).get("will_switch") else "0")' "$PREFLIGHT_JSON")"
TARGET_REAL="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1]).get("target_dir",""))' "$PREFLIGHT_JSON")"

if [[ "$CHECK_ONLY" -eq 1 ]]; then
  echo "$PREFLIGHT_JSON"
  exit 0
fi

CMD=(
  "$BIN_PATH" delegate
  --task-file "$TASK_FILE"
  --port "$PORT"
  --cdp-port "$CDP_PORT"
  --timeout-sec "$TIMEOUT_SEC"
  --approval-timeout-sec "$APPROVAL_TIMEOUT_SEC"
  --format json
)

if [[ "$MODE" == "continue" ]]; then
  CMD+=(--continue)
else
  CMD+=(--new-chat)
  if [[ -n "$MENTION" ]]; then
    CMD+=(--mention "$MENTION")
  fi
fi

if [[ -n "$UI_MODE" ]]; then
  CMD+=(--ui-mode "$UI_MODE")
fi
if [[ -n "$WEB_MODEL" ]]; then
  CMD+=(--web-model "$WEB_MODEL")
fi
if [[ "$FORCE" -eq 1 ]]; then
  CMD+=(--force)
fi
if [[ "$WILL_SWITCH" -eq 1 && -n "$TARGET_REAL" ]]; then
  CMD+=(--workspace "$TARGET_REAL")
fi

run_once() {
  local err_file
  err_file="$(mktemp)"
  set +e
  "${CMD[@]}" 2>"$err_file"
  local rc=$?
  set -e
  LAST_STDERR="$(cat "$err_file")"
  rm -f "$err_file"
  return "$rc"
}

LAST_STDERR=""
set +e
run_once
RC=$?
set -e

if [[ "$RC" -eq 1 && "$MODE" == "new" && "$LAST_STDERR" == *"input box did not become ready within 25s"* ]]; then
  sleep 2
  set +e
  run_once
  RC=$?
  set -e
fi

if [[ -n "$LAST_STDERR" ]]; then
  printf '%s\n' "$LAST_STDERR" >&2
fi
exit "$RC"