#!/bin/sh
# Modified by the zynk project: this file differs from the upstream version it was derived from.
# See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
# managed by zynk; reinstalling the integration replaces this file.
# ZYNK_INTEGRATION_ID=kimi
# ZYNK_INTEGRATION_VERSION=7

action="${1:-}"
case "$action" in
  session|working|blocked|idle) ;;
  *) exit 0 ;;
esac

[ "${ZYNK_ENV:-${ZYNK_ENV:-}}" = "1" ] || exit 0
[ -n "${ZYNK_SOCKET_PATH:-${ZYNK_SOCKET_PATH:-}}" ] || exit 0
[ -n "${ZYNK_PANE_ID:-${ZYNK_PANE_ID:-}}" ] || exit 0
command -v python3 >/dev/null 2>&1 || exit 0

python3 -c '
import json
import os
import socket
import subprocess
import sys
import time

action = sys.argv[1]
try:
    payload = json.load(sys.stdin)
except Exception:
    payload = {}

session_id = payload.get("session_id")
if not isinstance(session_id, str) or not session_id:
    session_id = None

seq = time.time_ns()
params = {
    "pane_id": os.environ["ZYNK_PANE_ID"],
    "source": "zynk:kimi",
    "agent": "kimi",
    "seq": seq,
}
if action == "session":
    if session_id is None:
        raise SystemExit(0)
    method = "pane.report_agent_session"
else:
    method = "pane.report_agent"
    params["state"] = action
if session_id is not None:
    params["agent_session_id"] = session_id

request = json.dumps({"id": f"zynk:kimi:{seq}", "method": method, "params": params})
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
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(0.5)
        client.connect(os.environ["ZYNK_SOCKET_PATH"])
        client.sendall((request + "\n").encode())
        client.recv(4096)
except Exception:
    pass
' "$action" 2>/dev/null || true
