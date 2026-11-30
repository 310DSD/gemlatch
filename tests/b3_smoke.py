"""Local release-binary smoke client. Does not start servers or mutate the workspace.

Start the gateway yourself (see README), then run this against it; private keys
and URLs are never printed.

    python tests/b3_smoke.py --port 3006 --key-file .runtime/secret.key \\
        --exe target/release/gemlatch.exe --root . --log .runtime/smoke.log
"""
import argparse
import datetime
import http.client
import json
from pathlib import Path
import re
import subprocess
import sys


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
        assert health["tools"] == 7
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
            assert instructions.startswith("This MCP server provides sandboxed access")
            assert "verify='cargo_check'" in instructions and "rollback_last" in instructions
            log(f"initialize requested={version} -> 200 negotiated={result['protocolVersion']}; instructions present ({len(instructions)} chars)")
        log("initialize.instructions = " + instructions)
        request("POST", endpoint, {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"MCP-Protocol-Version": "2025-11-25"}, expected=202)
        log("notifications/initialized -> 202")
        tools = rpc("tools/list")["tools"]
        names = ["workspace_snapshot", "code_outline", "code_search", "batch_read", "safe_patch", "scoped_exec", "rollback_last"]
        assert [tool["name"] for tool in tools] == names, tools
        assert len(tools) == 7
        log("tools/list -> 200; exactly 7 tools; no session required")
        for index, tool in enumerate(tools):
            annotations = tool["annotations"]
            assert annotations["readOnlyHint"] is (index < 4), tool
            assert annotations["destructiveHint"] is (index >= 4), tool
            assert tool["inputSchema"]["type"] == "object", tool
            log(f"  {tool['name']}: readOnlyHint={annotations['readOnlyHint']}, destructiveHint={annotations['destructiveHint']}")
        old_tools = rpc("tools/list", version="2025-03-26")["tools"]
        assert [t["name"] for t in old_tools] == names
        log("tools/list MCP-Protocol-Version=2025-03-26 -> 200; 7 tools")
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
        assert len(forwarded["tools"]) == 7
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
            process = subprocess.run([str(args.exe), *flags], capture_output=True, text=True, timeout=10)
            assert process.returncode == 1, (label, process.returncode, process.stderr)
            log(f"CLI rejects {label} -> exit(1)")
        help_result = subprocess.run([str(args.exe), "--help"], capture_output=True, text=True, timeout=10)
        assert help_result.returncode == 0
        for flag in ["--root", "--host", "--port", "--allowlist", "--key-file", "--rotate-key"]:
            assert flag in help_result.stdout
        log("CLI --help -> 0; all 6 flags present")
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
