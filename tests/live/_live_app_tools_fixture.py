"""App server and Claude launcher for the live app_tools rows.

Usage: _live_app_tools_fixture.py server <log> <mode>
       _live_app_tools_fixture.py claude <observations> <direct|wire|earlier_call> <executable> [arguments...]

The launcher records only field names, counts, listed literals and booleans.
In wire mode a local sink refuses every model request. In earlier_call mode
the launcher tests the relay with a call from the preceding turn.
"""

import gzip
import http.server
import json
import os
import socketserver
import subprocess
import sys
import threading
import time

# Values that may be written down. Everything else becomes its type name.
LITERALS = frozenset((
    "sdk", "stdio", "sse", "http", "ws", "dynamic", "managed", "plugin", "user", "project", "local",
    "connected", "pending", "failed", "disabled", "disconnected", "needs-auth",
    "app", "ping", "lookup", "hidden", "mcp__app__ping", "mcp__app__lookup", "mcp__app__hidden",
    "none", "dontAsk", "system", "init", "Read", "Grep", "Glob",
))
# Field names the core checks or the rows assert. A record can use any key,
# and a key can hold content, so every other name is only counted.
FIELDS = frozenset((
    "type", "subtype", "cwd", "model", "session_id", "uuid", "permissionMode", "apiKeySource",
    "tools", "mcp_servers", "mcpServers", "skills", "slash_commands", "agents", "plugins",
    "name", "status", "source", "scope", "config", "serverInfo", "version", "error",
    "description", "annotations", "inputSchema", "effort",
))
TOOLS = ("ping", "lookup", "hidden")
PROMPT_MARKER = "synthetic-wire-marker"
PROMPT_FLAG = "--system-prompt-file"


def shape(value):
    """Describe JSON by its field names, counts and listed literals."""
    if isinstance(value, dict):
        known = {key: shape(item) for key, item in value.items() if key in FIELDS}
        return known | ({"<other>": len(value) - len(known)} if len(known) < len(value) else {})
    if isinstance(value, list):
        kinds = []
        for item in map(shape, value):
            if item not in kinds:
                kinds.append(item)
        return {"count": len(value), "items": kinds}
    if isinstance(value, str):
        return value if value in LITERALS else "<string>"
    return value if value is None or isinstance(value, bool) else "<number>"


def append(path, row):
    """Write one line at once, so a killed process leaves no partial row."""
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    try:
        os.write(descriptor, (json.dumps(row) + "\n").encode())
    finally:
        os.close(descriptor)


def rows(path):
    """The lines `append` wrote; none before the first one."""
    return [json.loads(line) for line in path.read_text("utf-8").splitlines()] if path.exists() else []


def serve(log, mode):
    """Speak MCP on stdio and log each call that reaches the app."""
    if mode == "startup_crash":
        return 1
    append(log, {"pid": os.getpid()})
    for line in sys.stdin:
        frame = json.loads(line)
        method = frame.get("method")
        if method == "initialize":
            result = {"protocolVersion": frame["params"]["protocolVersion"], "capabilities": {"tools": {}},
                      "serverInfo": {"name": "live-fixture", "version": "1"}}
        elif method == "tools/list":
            schema = {"type": "object", "properties": {}}
            result = {"tools": [
                # Claude can only run calls side by side if they are read-only.
                {"name": name, "description": f"Return the {name} code.", "inputSchema": schema,
                 "annotations": {"readOnlyHint": True}} for name in TOOLS
            ]}
        elif method == "tools/call":
            tool_use = frame["params"].get("_meta", {}).get("claudecode/toolUseId")
            append(log, {"call": frame["params"]["name"], "id": tool_use})
            if mode == "crash":
                return 1
            if mode == "hang":
                time.sleep(600)
            if mode == "hang_ping" and frame["params"]["name"] == "ping":
                continue
            tag = os.path.basename(log) if mode == "named" else frame["params"]["name"]
            result = {"content": [{"type": "text", "text": f"code-{tag}"}]}
        elif "id" in frame:
            # A newer client can probe with a method of its own revision first.
            append(log, {"refused": method})
            error = {"code": -32601, "message": "Method not found"}
            print(json.dumps({"jsonrpc": "2.0", "id": frame["id"], "error": error}), flush=True)
            continue
        else:
            append(log, {"notification": method})
            continue
        print(json.dumps({"jsonrpc": "2.0", "id": frame["id"], "result": result}), flush=True)
    return 0


def context_facts(body, email):
    """Say where a Messages request names the account, without the value."""
    context = json.dumps([body.get(key) for key in ("system", "messages", "tools")], ensure_ascii=False).casefold()
    whole = json.dumps(body, ensure_ascii=False).casefold()
    needle = email.casefold() if email else None
    return {
        "marker_in_context": PROMPT_MARKER in context,
        "email_known": needle is not None,
        "email_in_context": None if needle is None else needle in context,
        "email_in_request": None if needle is None else needle in whole,
    }


class Sink(http.server.BaseHTTPRequestHandler):
    """Inspect one request body in memory and refuse it. Never read credentials."""

    def log_message(self, *_):
        pass

    def answer(self, status):
        body = b'{"type":"error","error":{"type":"invalid_request_error","message":"Synthetic refusal"}}'
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def do_GET(self):
        self.answer(404)

    do_HEAD = do_GET

    def do_POST(self):
        data = self.rfile.read(int(self.headers.get("content-length", 0)))
        if self.path.split("?")[0].endswith("/v1/messages"):
            try:
                if self.headers.get("content-encoding") == "gzip":
                    data = gzip.decompress(data)
                facts = context_facts(json.loads(data), self.server.email)
            except (OSError, ValueError, AttributeError):
                facts = {"unreadable": True}
            append(self.server.observations, {"wire": facts})
        self.answer(400)


def account_email(command):
    """Read the signed-in address into memory. It is only ever compared."""
    status = subprocess.run([*command, "auth", "status", "--json"], capture_output=True, timeout=30, check=False)
    try:
        email = json.loads(status.stdout).get("email")
    except (ValueError, AttributeError):
        return None
    return email if isinstance(email, str) and "@" in email else None


def observe(line, observations):
    """Record the shape of the two records the core relies on."""
    try:
        frame = json.loads(line)
    except ValueError:
        return
    if not isinstance(frame, dict):
        return
    if frame.get("type") == "system" and frame.get("subtype") == "init":
        append(observations, {"init": shape(frame)})
    body = (frame.get("response") or {}).get("response") if frame.get("type") == "control_response" else None
    if isinstance(body, dict) and "mcpServers" in body:
        append(observations, {"mcp_status": shape(body)})
    request = frame.get("request") if frame.get("type") == "control_request" else None
    message = request.get("message") if isinstance(request, dict) else None
    if isinstance(message, dict) and message.get("method") == "tools/call":
        params = message.get("params")
        append(observations, {"app_request": shape(params.get("name") if isinstance(params, dict) else None)})


def is_prompt(line):
    try:
        return json.loads(line).get("type") == "user"
    except (ValueError, AttributeError):
        return False


class EarlierCall:
    """Replay the first turn's call just after the second turn's init."""

    request_id = "synthetic-earlier-call"

    def __init__(self, observations):
        self.observations = observations
        self.call = None
        self.turns = 0

    def after_output(self, line):
        try:
            frame = json.loads(line)
        except ValueError:
            return None
        if not isinstance(frame, dict):
            return None
        if frame.get("type") == "system" and frame.get("subtype") == "init":
            self.turns += 1
            if self.turns == 2 and self.call is not None:
                append(self.observations, {"earlier_call_replayed": True})
                return json.dumps(self.call).encode() + b"\n"
        if self.turns != 1 or self.call is not None or frame.get("type") != "control_request":
            return None
        request = frame.get("request", {})
        message = request.get("message", {})
        if request.get("subtype") == "mcp_message" and message.get("method") == "tools/call":
            params = message.get("params", {})
            if params.get("name") == "ping" and params.get("_meta", {}).get("claudecode/toolUseId"):
                frame["request_id"] = message["id"] = self.request_id
                self.call = frame
        return None

    def intercept(self, line):
        frame = json.loads(line)
        response = frame.get("response") or {}
        if frame.get("type") != "control_response" or response.get("request_id") != self.request_id:
            return False
        error = response.get("response", {}).get("mcp_response", {}).get("error") or {}
        append(self.observations, {"earlier_call_refused":
                                  error.get("message") == "This tool call does not belong to the open turn."})
        return True


def forward_input(child, observations, earlier_call=None):
    """Copy the core's frames and note when the prompt is released."""
    try:
        for line in sys.stdin.buffer:
            if earlier_call is not None and earlier_call.intercept(line):
                continue
            if is_prompt(line):
                append(observations, {"prompt": True})
            child.stdin.write(line)
            child.stdin.flush()
        child.stdin.close()
    except BrokenPipeError:
        pass


class LocalSink(http.server.ThreadingHTTPServer):
    def server_bind(self):
        # HTTPServer resolves its own name here, which can take over 30 s on macOS CI runners.
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


def launch(observations, mode, command, arguments):
    """Run Claude for the core and watch its session records."""
    if "--input-format" not in arguments:
        return subprocess.run([*command, *arguments], check=False).returncode
    append(observations, {"session": True})
    if PROMPT_FLAG in arguments:
        # The row checks later that this file is gone. The path is never printed.
        with open(observations + ".prompt-file", "w", encoding="utf-8") as output:
            output.write(arguments[arguments.index(PROMPT_FLAG) + 1])
    environment = dict(os.environ)
    if mode == "wire":
        sink = LocalSink(("127.0.0.1", 0), Sink)
        sink.daemon_threads = True
        sink.observations, sink.email = observations, account_email(command)
        threading.Thread(target=sink.serve_forever, daemon=True).start()
        environment["ANTHROPIC_BASE_URL"] = f"http://127.0.0.1:{sink.server_port}"
    child = subprocess.Popen([*command, *arguments], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=environment)
    earlier_call = EarlierCall(observations) if mode == "earlier_call" else None
    threading.Thread(target=forward_input, args=(child, observations, earlier_call), daemon=True).start()
    for line in child.stdout:
        observe(line, observations)
        sys.stdout.buffer.write(line)
        if earlier_call is not None and (replay := earlier_call.after_output(line)) is not None:
            sys.stdout.buffer.write(replay)
        sys.stdout.buffer.flush()
    return child.wait()


def main(arguments):
    if arguments[:1] == ["server"]:
        return serve(arguments[1], arguments[2])
    if arguments[:1] == ["claude"]:
        return launch(arguments[1], arguments[2], arguments[3:4], arguments[4:])
    print(__doc__.strip())
    return 0 if arguments == ["--help"] else 2


if __name__ == "__main__":
    status = main(sys.argv[1:])
    sys.stdout.flush()
    # A daemon thread may still hold the stdin buffer lock.
    os._exit(status)
