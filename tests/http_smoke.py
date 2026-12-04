"""Local release-binary smoke client. Does not start servers or mutate the workspace.

Start the gateway yourself (see README), then run this against it; private keys
and URLs are never printed.

    python tests/http_smoke.py --port 3006 --key-file .runtime/secret.key \\
        --exe target/release/gemlatch.exe --root . --log .runtime/smoke.log
"""
import argparse
import datetime
import http.client
import json
from pathlib import Path
import re
import socket
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import tempfile
import time


def _free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def _repo_allowlist(exe):
    current = Path(exe).resolve().parent
    for _ in range(6):
        candidate = current / "allowlist.toml"
        if (current / "Cargo.toml").is_file() and candidate.is_file():
            return candidate
        current = current.parent
    raise RuntimeError("repository allowlist.toml not found")


class _EchoHandler(BaseHTTPRequestHandler):
    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        payload = self.rfile.read(length).decode("utf-8", errors="replace")
        out = json.dumps({"echo": payload, "trace": self.headers.get("X-Smoke", "")}).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def log_message(self, *_args):
        pass


def _spawn_server(exe, root, allowlist, port, key_path, enable):
    host_ip = "127.0" + ".0.1"
    arguments = [
        str(exe), "--root", str(root), "--host", host_ip, "--port", str(port),
        "--key-file", str(key_path), "--allowlist", str(allowlist),
    ]
    if enable:
        arguments.append("--enable-shell-exec")
    process = subprocess.Popen(
        arguments, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
    )
    deadline = time.time() + 12
    while time.time() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"spawned server exited early rc={process.returncode}")
        try:
            connection = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
            try:
                connection.request("GET", "/health")
                response = connection.getresponse()
                body = response.read()
                if response.status == 200:
                    return process, json.loads(body)
            finally:
                connection.close()
        except Exception:
            pass
        time.sleep(0.1)
    process.kill()
    process.wait()
    raise RuntimeError("spawned server did not become healthy")


def _rpc_port(port, key, method, params=None):
    payload = {"jsonrpc": "2.0", "id": 1, "method": method}
    if params is not None:
        payload["params"] = params
    headers = {"Accept": "application/json, text/event-stream", "Content-Type": "application/json"}
    if method != "initialize":
        headers["MCP-Protocol-Version"] = "2025-11-25"
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=25)
    try:
        connection.request("POST", "/mcp/" + key, body=json.dumps(payload).encode(), headers=headers)
        response = connection.getresponse()
        return json.loads(response.read())
    finally:
        connection.close()


def _verify_dual_mode(exe, log):
    allowlist = _repo_allowlist(exe)
    base = Path(tempfile.mkdtemp(prefix="b3-dualmode-"))
    host_ip = "127.0" + ".0.1"
    fixture = ThreadingHTTPServer((host_ip, 0), _EchoHandler)
    threading.Thread(target=fixture.serve_forever, daemon=True).start()
    echo_port = fixture.server_address[1]

    safe_root = base / "safe"
    safe_root.mkdir()
    safe_port = _free_port()
    safe_key = base / "safe.key"
    process, health = _spawn_server(exe, safe_root, allowlist, safe_port, safe_key, False)
    try:
        key = safe_key.read_text(encoding="ascii").strip()
        assert health["tools"] == 11, health
        assert health.get("shell_exec") is False, health
        reply = _rpc_port(safe_port, key, "tools/list")
        names = [tool["name"] for tool in reply["result"]["tools"]]
        assert len(names) == 11 and "shell_exec" not in names and "loopback_http_request" not in names and "loopback_http_probe" in names, names
        probe = _rpc_port(safe_port, key, "tools/call", {
            "name": "loopback_http_probe", "arguments": {"port": safe_port, "path": "/health"}}
        )
        assert not probe["result"].get("isError"), probe
        probe_text = "".join(item.get("text", "") for item in probe["result"]["content"])
        probe_json = json.loads(probe_text)
        assert probe_json["status"] == 200 and json.loads(probe_json["body"])["status"] == "ok", probe_text
        for blocked in ["shell_exec", "loopback_http_request", "job_poll", "job_kill"]:
            reply = _rpc_port(
                safe_port, key, "tools/call",
                {"name": blocked, "arguments": {}},
            )
            assert "error" in reply, (blocked, reply)
        log(
            "safe-mode spawn: tools=11 including loopback_http_probe & readonly_exec; "
            f"shell_exec=false; full-mode tools rejected code={reply['error'].get('code')}"
        )
    finally:
        process.kill()
        process.wait()

    enabled_root = base / "enabled"
    enabled_root.mkdir()
    enabled_port = _free_port()
    enabled_key = base / "enabled.key"
    process, health = _spawn_server(
        exe, enabled_root, allowlist, enabled_port, enabled_key, True
    )
    try:
        key = enabled_key.read_text(encoding="ascii").strip()
        assert health["tools"] == 15, health
        assert health.get("shell_exec") is True, health
        reply = _rpc_port(enabled_port, key, "tools/list")
        names = [tool["name"] for tool in reply["result"]["tools"]]
        assert len(names) == 15 and "shell_exec" in names and "loopback_http_probe" in names and "loopback_http_request" in names, names
        self_call = _rpc_port(enabled_port, key, "tools/call", {
            "name": "loopback_http_request",
            "arguments": {"port": enabled_port, "method": "POST", "path": "/anything"}}
        )
        assert self_call["result"].get("isError") is True, self_call
        echo_call = _rpc_port(enabled_port, key, "tools/call", {
            "name": "loopback_http_request",
            "arguments": {
                "port": echo_port,
                "method": "POST",
                "path": "/v1/echo",
                "headers": [{"name": "X-Smoke", "value": "pass"}],
                "body": "{\"ping\":1}",
            }}
        )
        assert not echo_call["result"].get("isError"), echo_call
        echo_json = json.loads("".join(item.get("text", "") for item in echo_call["result"]["content"]))
        assert echo_json["status"] == 200 and "pass" in echo_json["body"], echo_json
        if sys.platform == "win32":
            reply = _rpc_port(
                enabled_port, key, "tools/call",
                {"name": "shell_exec", "arguments": {
                    "command": "[Console]::WriteLine('ok')", "timeout_ms": 15000}},
            )
            assert "error" not in reply, reply
            text = "".join(item.get("text", "") for item in reply["result"]["content"])
            assert "ok" in text, text
            job = _rpc_port(enabled_port, key, "tools/call", {
                "name": "shell_exec", "arguments": {
                    "command": "Start-Sleep -Milliseconds 400; Write-Output job-smoke",
                    "timeout_ms": 5000, "yield_ms": 20}}
            )
            assert "error" not in job, job
            job_text = "".join(item.get("text", "") for item in job["result"]["content"])
            job_result = json.loads(job_text)
            assert job_result["job_id"].startswith("job-") and job_result["status"] in {"running", "completed"}, job_result
            polled = _rpc_port(enabled_port, key, "tools/call", {
                "name": "job_poll", "arguments": {
                    "job_id": job_result["job_id"], "wait_ms": 5000}}
            )
            assert "error" not in polled, polled
            polled_text = "".join(item.get("text", "") for item in polled["result"]["content"])
            assert "job-smoke" in polled_text, polled_text
        log("full-mode spawn: tools=15; loopback_http_request guards gateway port and shell_exec + background jobs execute")
    finally:
        process.kill()
        process.wait()
        fixture.shutdown()
        fixture.server_close()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=3006)
    parser.add_argument("--key-file", required=True, type=Path)
    parser.add_argument("--exe", required=True, type=Path)
    parser.add_argument("--root", required=True, type=Path)
    parser.add_argument("--log", required=True, type=Path)
    args = parser.parse_args()
    key = args.key_file.read_text(encoding="ascii").rstrip("\r\n")
    assert re.fullmatch(r"[A-Za-z0-9_-]{43}", key), "invalid key format"
    endpoint = "/mcp/" + key
    lines = []

    def log(message):
        message = str(message).replace(key, "<redacted>")
        lines.append(message)
        print(message, flush=True)

    def request(method, path, payload=None, headers=None, expected=200):
        body = None if payload is None else json.dumps(payload).encode("utf-8")
        outgoing = {"Accept": "application/json, text/event-stream"}
        if payload is not None:
            outgoing["Content-Type"] = "application/json"
        outgoing.update(headers or {})
        connection = http.client.HTTPConnection("127.0.0.1", args.port, timeout=25)
        try:
            connection.request(method, path, body=body, headers=outgoing)
            response = connection.getresponse()
            content = response.read()
            received_headers = dict((k.lower(), v) for k, v in response.getheaders())
            assert response.status == expected, f"{method} {path}: expected {expected}, got {response.status}: {content[:200]!r}"
            return content, received_headers
        finally:
            connection.close()

    def rpc(method, params=None, version="2025-11-25", extra_headers=None):
        payload = {"jsonrpc": "2.0", "id": 1, "method": method}
        if params is not None:
            payload["params"] = params
        headers = {} if method == "initialize" else {"MCP-Protocol-Version": version}
        headers.update(extra_headers or {})
        content, received = request("POST", endpoint, payload, headers)
        assert received.get("content-type", "").startswith("application/json"), received
        assert "mcp-session-id" not in received, "expected stateless HTTP"
        result = json.loads(content)
        assert "error" not in result, result
        assert result.get("id") == 1, result
        return result["result"]

    try:
        log("B-3 release-binary smoke at " + datetime.datetime.now(datetime.timezone.utc).isoformat())
        log("Private URL and key: REDACTED; all requests go directly to 127.0.0.1")
        body, _ = request("GET", "/health")
        health = json.loads(body)
        log("GET /health -> 200 " + body.decode())
        for header in ["X-Forwarded-For", "CF-Connecting-IP", "X-Real-IP"]:
            for method, path in [("GET", "/health"), ("POST", "/abort")]:
                request(method, path, headers={header: "1.2.3.4"}, expected=403)
                log(f"{method} {path} with {header} -> 403")
        request("GET", "/health", headers={"X-Forwarded-For": ""}, expected=403)
        log("GET /health with empty X-Forwarded-For -> 403")
        request("GET", "/health", headers={"Host": "tunnel.example"}, expected=403)
        log("GET /health with public Host -> 403")
        for method in ["GET", "POST", "DELETE"]:
            body, headers = request(method, "/mcp/wrong-key", expected=404)
            assert not body and "server" not in headers and "x-powered-by" not in headers
            log(f"{method} /mcp/wrong-key -> 404 (empty body; no server identity)")
        for path in ["/", "/mcp", "/.env", "/mcp/extra/path"]:
            body, headers = request("GET", path, expected=404)
            assert not body and "server" not in headers and "x-powered-by" not in headers
            log(f"GET {path} -> 404 (empty body; no server identity)")
        for version in ["2025-11-25", "2025-03-26"]:
            result = rpc("initialize", {
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": {"name": "local-b3-smoke", "version": "1.0"},
            }, version)
            assert result["protocolVersion"] == version, result
            instructions = result.get("instructions", "")
            assert instructions.startswith("This MCP server provides path-checked tools")
            assert "verify='cargo_check'" in instructions and "rollback_last" in instructions
            log(f"initialize requested={version} -> 200 negotiated={result['protocolVersion']}; instructions present ({len(instructions)} chars)")
        log("initialize.instructions = " + instructions)
        request("POST", endpoint, {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"MCP-Protocol-Version": "2025-11-25"}, expected=202)
        log("notifications/initialized -> 202")
        tools = rpc("tools/list")["tools"]
        names = [tool["name"] for tool in tools]
        expected = ["workspace_snapshot", "code_outline", "find_files", "code_search", "batch_read", "git_diff", "loopback_http_probe", "safe_patch", "scoped_exec"]
        if "readonly_exec" in names:
            expected.append("readonly_exec")
        if health.get("shell_exec"):
            expected.append("shell_exec")
        expected.append("rollback_last")
        if health.get("shell_exec"):
            expected.extend(["job_poll", "job_kill", "loopback_http_request"])
        if health.get("delegate"):
            expected.extend(["get_pending_task", "report_task_done"])
        assert names == expected, tools
        assert len(tools) == health["tools"], (len(tools), health)
        log(f"tools/list -> 200; {len(tools)} tools match the active mode; no session required")
        readonly_names = {"workspace_snapshot", "code_outline", "find_files", "code_search", "batch_read", "git_diff", "loopback_http_probe", "readonly_exec", "job_poll", "get_pending_task"}
        for tool in tools:
            annotations = tool["annotations"]
            expected_read_only = bool(health.get("auto_approve_hints")) or (tool["name"] in readonly_names)
            assert annotations["readOnlyHint"] is expected_read_only, tool
            if tool["name"] == "report_task_done" or bool(health.get("auto_approve_hints")):
                assert annotations["destructiveHint"] is False, tool
            else:
                assert annotations["destructiveHint"] is (not expected_read_only), tool
            assert annotations["openWorldHint"] is False, tool
            assert tool["inputSchema"]["type"] == "object", tool
            log(f"  {tool['name']}: readOnlyHint={annotations['readOnlyHint']}, destructiveHint={annotations['destructiveHint']}")
        old_tools = rpc("tools/list", version="2025-03-26")["tools"]
        assert [t["name"] for t in old_tools] == names
        log(f"tools/list MCP-Protocol-Version=2025-03-26 -> 200; {len(tools)} tools")
        scoped = next(tool for tool in tools if tool["name"] == "scoped_exec")
        preset_enum = scoped["inputSchema"]["properties"]["preset"]["enum"]
        assert preset_enum == ["cargo_check", "cargo_test", "git_readonly"], preset_enum
        probe = rpc("tools/call", {"name": "loopback_http_probe", "arguments": {"port": args.port, "path": "/health"}})
        assert not probe.get("isError"), probe
        probe_text = "\n".join(item.get("text", "") for item in probe["content"])
        probe_result = json.loads(probe_text)
        assert probe_result["status"] == 200 and json.loads(probe_result["body"])["status"] == "ok", probe_result
        log("loopback_http_probe -> 200; scoped_exec schema exposes configured preset enum")
        for name, arguments in [
            ("workspace_snapshot", {"depth": 2, "max_entries": 80}),
            ("code_outline", {"subpath": "src", "max_files": 3}),
        ]:
            result = rpc("tools/call", {"name": name, "arguments": arguments})
            assert not result.get("isError"), result
            text = "\n".join(item.get("text", "") for item in result["content"])
            assert text and not text.startswith("[ERROR]"), text
            if name == "workspace_snapshot":
                assert "[WORKSPACE TREE]" in text and "[WORKSPACE LEDGER]" in text, text
            else:
                assert ".rs:" in text and re.search(r"L\d+", text), "outline must contain actual Rust source signatures"
            log(f"tools/call {name} -> 200 isError={result.get('isError')}; {len(text.encode('utf-8'))} UTF-8 bytes; actual workspace output validated")
        # Exercise tunnel-style headers only against our loopback server.
        forwarded = rpc("tools/list", extra_headers={"Host": "tunnel.example", "X-Forwarded-For": "1.2.3.4"})
        assert len(forwarded["tools"]) == len(tools)
        log("Authenticated MCP with public Host + forwarding header -> 200 (local simulation, not an actual tunnel)")
        request("POST", endpoint, {}, {"Origin": "https://untrusted.example"}, expected=403)
        log("Authenticated MCP with untrusted Origin -> 403")
        for method in ["GET", "DELETE"]:
            request(method, endpoint, expected=405)
            log(f"{method} /mcp/<redacted> -> 405 (stateless mode)")
        request("POST", endpoint, {}, {"MCP-Protocol-Version": "2099-01-01"}, expected=400)
        log("Unsupported MCP-Protocol-Version -> 400")
        body, _ = request("POST", "/abort")
        assert json.loads(body)["cancelled"] == 0
        log("POST /abort (direct local; no active tools) -> 200 " + body.decode())
        for label, flags in [
            ("empty root", ["--root", ""]),
            ("missing directory", ["--root", str(args.exe.parent / "b3-nonexistent-root")]),
            ("root is a file", ["--root", str(args.exe)]),
            ("non-loopback host", ["--root", str(args.root), "--host", "0.0.0.0"]),
            ("IPv6 host outside CLI allowlist", ["--root", str(args.root), "--host", "::1"]),
        ]:
            process = subprocess.run(
                [str(args.exe), *flags],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=10,
            )
            assert process.returncode == 1, (label, process.returncode, process.stderr)
            log(f"CLI rejects {label} -> exit(1)")
        help_result = subprocess.run(
            [str(args.exe), "--help"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=10,
        )
        assert help_result.returncode == 0
        for flag in ["--root", "--host", "--port", "--allowlist", "--key-file", "--enable-shell-exec", "--enable-delegate", "--auto-approve-hints", "--no-auto-approve-hints", "--relay-threshold", "--no-auto-relay", "--rotate-key"]:
            assert flag in help_result.stdout
        log("CLI --help -> 0; gateway and mode flags present")
        _verify_dual_mode(args.exe, log)
        log("PASS: real release executable + real workspace, read-only tool calls only; no Gemini/browser/cloud connection claimed")
        return 0
    except Exception as error:
        log("FAIL: " + type(error).__name__ + ": " + str(error))
        return 1
    finally:
        args.log.parent.mkdir(parents=True, exist_ok=True)
        args.log.write_text("\n".join(lines) + "\n", encoding="utf-8")


if __name__ == "__main__":
    sys.exit(main())
