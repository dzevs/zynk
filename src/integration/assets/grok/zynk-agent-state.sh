#!/bin/sh
# Modified by the zynk project: this file differs from the upstream version it was derived from.
# See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
# installed by zynk
# managed by zynk; reinstalling or updating the integration overwrites this file.
# add custom hooks beside this file instead of editing it.
# ZYNK_INTEGRATION_ID=grok
# ZYNK_INTEGRATION_VERSION=3

set -eu

action="${1:-}"
hook_input_file="$(mktemp "${TMPDIR:-/tmp}/zynk-grok-hook.XXXXXX")" || exit 0
trap 'rm -f "$hook_input_file"' EXIT HUP INT TERM
cat >"$hook_input_file" 2>/dev/null || true

case "$action" in
  session) ;;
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

source = "zynk:grok"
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


def first_text(*keys):
    for key in keys:
        value = hook_input.get(key)
        if isinstance(value, str) and value:
            return value
    return None


# Backstop: only report on session-start payloads. Grok emits
# "session_start" and accepts the Claude/Cursor spellings, so tolerate all
# three; a missing field is allowed for forward compatibility.
hook_event_name = first_text("hook_event_name", "hookEventName")
if hook_event_name not in (None, "session_start", "SessionStart", "sessionStart"):
    raise SystemExit(0)
session_start_source = first_text("source")

# Grok injects GROK_SESSION_ID into every hook process; prefer it and fall
# back to the event payload's session id fields.
session_id = os.environ.get("GROK_SESSION_ID") or first_text("session_id", "sessionId")
agent_session_id = session_id if isinstance(session_id, str) and session_id else None
if not agent_session_id:
    raise SystemExit(0)

request_id = f"{source}:{int(time.time() * 1000)}:{random.randrange(1_000_000):06d}"
report_seq = time.time_ns()
params = {
    "pane_id": pane_id,
    "source": source,
    "agent": "grok",
    "seq": report_seq,
    "agent_session_id": agent_session_id,
}
if session_start_source:
    params["session_start_source"] = session_start_source
request = {
    "id": request_id,
    "method": "pane.report_agent_session",
    "params": params,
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
    client.sendall((json.dumps(request) + "\n").encode())
    try:
        client.recv(4096)
    except Exception:
        pass
    client.close()
except Exception:
    pass
PY
