#!/bin/sh
# Modified by the zynk project: this file differs from the upstream version it was derived from.
# See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
# managed by zynk; reinstalling the integration replaces this file.
# ZYNK_INTEGRATION_ID=letta
# ZYNK_INTEGRATION_VERSION=1

[ "${1:-}" = "session" ] || exit 0
[ "${ZYNK_ENV:-}" = "1" ] || exit 0
[ -n "${ZYNK_PANE_ID:-}" ] || exit 0
[ -n "${ZYNK_SOCKET_PATH:-}" ] || exit 0
command -v python3 >/dev/null 2>&1 || exit 0

# Letta can inject hook stdout into a prompt. Every outcome stays silent.
python3 -c '
import json
import os
import re
import subprocess
import sys
import time

def component(value):
    return isinstance(value, str) and 0 < len(value) <= 512 and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", value)

try:
    data = sys.stdin.buffer.read(1024 * 1024 + 1)
    if len(data) > 1024 * 1024:
        raise ValueError
    payload = json.loads(data)
    if payload.get("event_type", "SessionStart") != "SessionStart":
        raise ValueError
    if "is_new_session" in payload and not isinstance(payload["is_new_session"], bool):
        raise ValueError
    conversation = payload.get("conversation_id")
    if not component(conversation):
        raise ValueError
    if conversation == "default":
        agent = payload.get("agent_id")
        if not component(agent):
            raise ValueError
        session = "default:" + agent
    else:
        session = conversation
    if len(session) > 512:
        raise ValueError
    candidate = os.environ.get("ZYNK_BIN_PATH")
    binary = candidate if candidate and os.path.isfile(candidate) and os.access(candidate, os.X_OK) else "zynk"
    sequence = time.time_ns()
    start_source = "new" if payload.get("is_new_session") is True else "resume"
    if sys.platform == "darwin":
        request = {
            "id": "zynk:letta:" + str(sequence),
            "method": "pane.report_agent_session",
            "params": {
                "pane_id": os.environ["ZYNK_PANE_ID"], "source": "zynk:letta", "agent": "letta",
                "agent_session_id": session, "seq": sequence, "session_start_source": start_source,
            },
        }
        for timeout in (0.5, 1.5):
            try:
                result = subprocess.run([binary, "__authority-call"], input=json.dumps(request).encode(),
                                        capture_output=True, timeout=timeout, check=False)
                response = json.loads(result.stdout)
                if result.returncode == 0 and response.get("id") == request["id"] and not response.get("error"):
                    break
            except Exception:
                pass
    else:
        subprocess.run([
            binary, "pane", "report-agent-session", os.environ["ZYNK_PANE_ID"],
            "--source", "zynk:letta", "--agent", "letta", "--agent-session-id", session,
            "--seq", str(sequence), "--session-start-source", start_source,
        ], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
           timeout=1, check=False)
except Exception:
    pass
' >/dev/null 2>&1 || true
