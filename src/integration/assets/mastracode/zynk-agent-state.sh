#!/bin/sh
# installed by zynk
# managed by zynk; reinstalling or updating the integration overwrites this file.
# add custom hooks beside this file instead of editing it.
# ZYNK_INTEGRATION_ID=mastracode
# ZYNK_INTEGRATION_VERSION=2

set -eu

action="${1:-}"
hook_input_file="$(mktemp "${TMPDIR:-/tmp}/zynk-mastracode-hook.XXXXXX")" || exit 0
trap 'rm -f "$hook_input_file"' EXIT HUP INT TERM
cat >"$hook_input_file" 2>/dev/null || true

case "$action" in
  working|idle|blocked|release) ;;
  *) exit 0 ;;
esac

[ "${ZYNK_ENV:-}" = "1" ] || exit 0
[ -n "${ZYNK_SOCKET_PATH:-}" ] || exit 0
[ -n "${ZYNK_PANE_ID:-}" ] || exit 0
command -v python3 >/dev/null 2>&1 || exit 0

ZYNK_ACTION="$action" ZYNK_HOOK_INPUT_FILE="$hook_input_file" python3 - <<'PY'
import json
import os
import random
import socket
import subprocess
import sys
import time

source = "zynk:mastracode"
action = os.environ.get("ZYNK_ACTION", "")
pane_id = os.environ.get("ZYNK_PANE_ID")
socket_path = os.environ.get("ZYNK_SOCKET_PATH")
hook_input_file = os.environ.get("ZYNK_HOOK_INPUT_FILE")

if not pane_id or not socket_path:
    raise SystemExit(0)

hook_input = {}
if hook_input_file:
    try:
        with open(hook_input_file, encoding="utf-8") as handle:
            content = handle.read()
        if content.strip():
            hook_input = json.loads(content)
    except Exception:
        hook_input = {}

request_id = f"{source}:{int(time.time() * 1000)}:{random.randrange(1_000_000):06d}"
report_seq = time.time_ns()
session_id = hook_input.get("session_id")
if isinstance(session_id, str) and session_id:
    agent_session_id = session_id
else:
    agent_session_id = None
if action == "release":
    request = {
        "id": request_id,
        "method": "pane.release_agent",
        "params": {
            "pane_id": pane_id,
            "source": source,
            "agent": "mastracode",
            "seq": report_seq,
        },
    }
else:
    request = {
        "id": request_id,
        "method": "pane.report_agent",
        "params": {
            "pane_id": pane_id,
            "source": source,
            "agent": "mastracode",
            "state": action,
            "seq": report_seq,
        },
    }
    if agent_session_id:
        request["params"]["agent_session_id"] = agent_session_id

if sys.platform == "darwin":
    authority_request = json.loads(request) if isinstance(request, str) else request
    if authority_request["method"] in ("pane.report_agent", "pane.report_agent_session"):
        for timeout in (0.5, 1.5):
            try:
                candidate = os.environ.get("ZYNK_BIN_PATH")
                binary = candidate if candidate and os.path.isfile(candidate) and os.access(candidate, os.X_OK) else "zynk"
                result = subprocess.run(
                    [binary, "__authority-call"],
                    input=json.dumps(authority_request).encode(),
                    capture_output=True, timeout=timeout, check=False,
                )
                response = json.loads(result.stdout)
                if result.returncode == 0 and response.get("id") == authority_request["id"] and not response.get("error"):
                    break
            except Exception:
                pass
        raise SystemExit(0)

try:
    client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    client.settimeout(0.5)
    client.connect(socket_path)
    client.sendall((json.dumps(request) + "\n").encode())
    try:
        client.recv(4096)
    except Exception:
        pass
    client.close()
except Exception:
    pass
PY
