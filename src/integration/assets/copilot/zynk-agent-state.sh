#!/bin/sh
# Modified by the zynk project: this file differs from the upstream version it was derived from.
# See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
# installed by zynk
# managed by zynk; reinstalling or updating the integration overwrites this file.
# add custom hooks beside this file instead of editing it.
# ZYNK_INTEGRATION_ID=copilot
# ZYNK_INTEGRATION_VERSION=4

set -eu

hook_input_file="$(mktemp "${TMPDIR:-/tmp}/zynk-copilot-hook.XXXXXX")" || exit 0
trap 'rm -f "$hook_input_file"' EXIT HUP INT TERM
cat >"$hook_input_file" 2>/dev/null || true

[ "${ZYNK_ENV:-${ZYNK_ENV:-}}" = "1" ] || exit 0
[ -n "${ZYNK_SOCKET_PATH:-${ZYNK_SOCKET_PATH:-}}" ] || exit 0
[ -n "${ZYNK_PANE_ID:-${ZYNK_PANE_ID:-}}" ] || exit 0
command -v python3 >/dev/null 2>&1 || exit 0

ZYNK_HOOK_INPUT_FILE="$hook_input_file" python3 - <<'PY'
import json
import os
import random
import socket
import subprocess
import sys
import time

source = "zynk:copilot"
pane_id = os.environ.get("ZYNK_PANE_ID") or os.environ.get("ZYNK_PANE_ID")
socket_path = os.environ.get("ZYNK_SOCKET_PATH") or os.environ.get("ZYNK_SOCKET_PATH")
hook_input_file = os.environ.get("ZYNK_HOOK_INPUT_FILE")

if not pane_id or not socket_path:
    raise SystemExit(0)

hook_input = {}
if hook_input_file:
    try:
        with open(hook_input_file, encoding="utf-8") as handle:
            content = handle.read()
        if content.strip():
            parsed = json.loads(content)
            if isinstance(parsed, dict):
                hook_input = parsed
    except Exception:
        hook_input = {}

def first_text(*keys):
    for key in keys:
        value = hook_input.get(key)
        if isinstance(value, str) and value:
            return value
    return None

def normalize_event(event):
    return event.replace("_", "").replace("-", "").lower()

event = first_text("hook_event_name", "hookEventName")
if event:
    if normalize_event(event) != "sessionstart":
        raise SystemExit(0)
elif "prompt" in hook_input or first_text("tool_name", "toolName", "notification_type", "notificationType", "stop_reason", "stopReason", "reason"):
    raise SystemExit(0)

session_id = hook_input.get("session_id")
if not isinstance(session_id, str) or not session_id:
    session_id = hook_input.get("sessionId")
if not isinstance(session_id, str) or not session_id:
    raise SystemExit(0)

request = {
    "id": f"{source}:{int(time.time() * 1000)}:{random.randrange(1_000_000):06d}",
    "method": "pane.report_agent_session",
    "params": {
        "pane_id": pane_id,
        "source": source,
        "agent": "copilot",
        "agent_session_id": session_id,
        "seq": time.time_ns(),
    },
}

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
    client.sendall((json.dumps(request) + "\n").encode("utf-8"))
    try:
        client.recv(4096)
    except Exception:
        pass
    client.close()
except Exception:
    pass
PY
