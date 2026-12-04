#!/usr/bin/env python3
"""Native cross-domain authority test using isolated, one-shot user jobs."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import statistics
import subprocess
import sys
import time


def run(argv, **kwargs):
    return subprocess.run(argv, capture_output=True, text=True, timeout=10, **kwargs)


def write(path, value):
    path.write_text(json.dumps(value, sort_keys=True) + "\n")


def manager():
    result = run(["/bin/launchctl", "managername"])
    assert result.returncode == 0, result.stderr
    return result.stdout.strip()


def environment(case):
    home = case / "home"
    config = case / "c"
    runtime = case / "r"
    for path in (home, config / "zynk-dev", runtime, case / "db"):
        path.mkdir(parents=True, exist_ok=True, mode=0o700)
    (config / "zynk-dev" / "config.toml").write_text('onboarding = false\n')
    return {
        "HOME": str(home), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "SHELL": "/bin/sh", "TERM": "xterm-256color", "ZYNK_LOG": "zynk=info",
        "XDG_CONFIG_HOME": str(config), "XDG_RUNTIME_DIR": str(runtime),
        "XDG_DATA_HOME": str(case / "data"), "XDG_CACHE_HOME": str(case / "cache"),
        "XDG_STATE_HOME": str(case / "state"), "ZYNK_SQLITE_HOME": str(case / "db"),
        "ZYNK_SOCKET_PATH": str(runtime / "api.sock"),
        "ZYNK_CLIENT_SOCKET_PATH": str(runtime / "client.sock"),
    }


def request(case, method, params):
    import socket
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(8)
        stream.connect(str(case / "r" / "api.sock"))
        stream.sendall(json.dumps({"id": "checkpoint", "method": method, "params": params}).encode() + b"\n")
        with stream.makefile("rb") as reader:
            return json.loads(reader.readline(1024 * 1024))


def wait_file(path, timeout=20):
    deadline = time.monotonic() + timeout
    while not path.exists():
        assert time.monotonic() < deadline, str(path)
        time.sleep(0.02)
    return json.loads(path.read_text())


def start_owner(root, case):
    env = environment(case)
    child = subprocess.Popen([str(root / "zynk"), "server"], env=env, cwd=case,
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    started = time.monotonic()
    try:
        while True:
            try:
                ping = request(case, "ping", {})
                break
            except (OSError, ValueError):
                assert child.poll() is None, "owner exited during startup"
                assert time.monotonic() - started < 10, "owner readiness deadline"
                time.sleep(0.01)
        assert ping["result"]["capabilities"]["pane_authority"]["state"] == "ready", ping
        created = request(case, "workspace.create", {"focus": True, "label": "cross-domain"})
        pane = created["result"]["root_pane"]["pane_id"]
        records = list((case / "r").glob(".zynk-authority-*/owner.json"))
        assert len(records) == 1, records
        record = json.loads(records[0].read_text())
        assert record["owner"][5] == child.pid, record
        logs = list((case / "c").rglob("zynk-server.log"))
        metrics = [int(value) for path in logs for value in re.findall(r"Darwin authority setup completed.*?elapsed_ms=(\d+)", path.read_text())]
        assert len(metrics) == 1, [(str(path), path.read_text()) for path in logs]
        ready = {"pid": child.pid, "harness_pid": os.getpid(), "uid": os.geteuid(), "manager": manager(), "label": record["label"],
                 "domain": record["domain"], "pane": pane, "registration_ms": metrics[0],
                 "ready_wall_ms": round((time.monotonic() - started) * 1000, 3)}
        write(case / "ready.json", ready)
        return child, ready
    except BaseException:
        if child.poll() is None:
            child.kill()
        child.wait(timeout=5)
        raise


def stop_owner(case, child, ready):
    try:
        stopped = request(case, "server.stop", {})
        assert "error" not in stopped, stopped
        child.wait(timeout=8)
    finally:
        if child.poll() is None:
            child.kill()
            child.wait(timeout=5)
    deadline = time.monotonic() + 5
    while list((case / "r").glob(".zynk-authority-*/owner.json")):
        assert time.monotonic() < deadline, "authority descriptor residue"
        time.sleep(0.02)
    check = run(["/bin/launchctl", "print", ready["domain"] + "/" + ready["label"]])
    assert check.returncode == 113, (check.returncode, check.stdout, check.stderr)
    write(case / "stopped.json", {"pid": child.pid, "exit": child.returncode, "job_absent": True})


def client(root, case):
    ready = wait_file(case / "ready.json")
    result = run([str(root / "zynk"), "__authority-call"], env=environment(case), cwd=case,
                 input=json.dumps({"id": "cross-domain-client", "method": "pane.current", "params": {"caller_pane_id": ready["pane"]}}))
    reply = json.loads(result.stdout)
    assert reply["id"] == "cross-domain-client", (reply, result.stderr)
    assert reply["error"]["code"] == "caller_outside_pane", (reply, result.stderr)
    assert result.returncode == 1, result
    value = {"pid": os.getpid(), "uid": os.geteuid(), "manager": manager(), "label": ready["label"],
             "server_pid": ready["pid"], "reply": reply, "exit": result.returncode,
             "meaning": "audited same-label reply; outside-pane principal correctly refused"}
    write(case / "client.json", value)
    return value


def job(root, case, mode, domain, sudo_gui):
    label = "gg.zevs.zynk.m0b.checkpoint." + hashlib.sha256(str(root).encode()).hexdigest()[:24] + "." + mode
    plist = root / (label + ".plist")
    definition = {"Label": label, "RunAtLoad": True, "KeepAlive": False, "LaunchOnlyOnce": True,
                  "LimitLoadToSessionType": "Aqua" if domain.startswith("gui/") else "Background",
                  "ProgramArguments": [sys.executable, str(Path(__file__).resolve()), str(root), "--mode", mode, "--case", str(case)],
                  "StandardOutPath": str(root / (mode + ".stdout")), "StandardErrorPath": str(root / (mode + ".stderr"))}
    plist.write_bytes(plistlib.dumps(definition))
    command = ["/bin/launchctl", "bootstrap", domain, str(plist)]
    if domain.startswith("gui/") and sudo_gui:
        command = ["/usr/bin/sudo", "-n"] + command
    result = run(command)
    assert result.returncode == 0, (command, result.stderr)
    return domain + "/" + label


def bootout(label):
    result = run(["/bin/launchctl", "bootout", label])
    # A helper job with no MachServices can already have been removed when
    # its one-shot process exits. Still require a positive absent-job query.
    assert result.returncode in (0, 3), (label, result.stderr)
    result = run(["/bin/launchctl", "print", label])
    assert result.returncode == 113, (label, result.returncode, result.stdout)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("root", type=Path)
    parser.add_argument("--mode", choices=("run", "owner", "client"), default="run")
    parser.add_argument("--case", type=Path)
    parser.add_argument("--sudo-gui", action="store_true")
    args = parser.parse_args()
    root = args.root.resolve()
    assert root.name.startswith("zynk-m0b-"), root
    assert os.geteuid() != 0
    if args.mode == "client":
        client(root, args.case)
        return
    if args.mode == "owner":
        child, ready = start_owner(root, args.case)
        try:
            deadline = time.monotonic() + 45
            while not (args.case / "release").exists():
                assert time.monotonic() < deadline, "owner release deadline"
                time.sleep(0.02)
        finally:
            stop_owner(args.case, child, ready)
        return
    uid = os.geteuid()
    current = manager()
    assert current in ("Aqua", "Background", "StandardIO"), current
    other = ("user/" if current == "Aqua" else "gui/") + str(uid)
    reachable = run(["/bin/launchctl", "print", other])
    assert reachable.returncode == 0, (other, reachable.stderr)
    samples = []
    owned_pids = []
    first = root / "a"
    first.mkdir(mode=0o700)
    child, ready = start_owner(root, first)
    label = None
    try:
        label = job(root, first, "client", other, args.sudo_gui)
        remote_client = wait_file(first / "client.json")
        assert remote_client["manager"] != current, remote_client
        assert remote_client["label"] == ready["label"]
    finally:
        try:
            if label:
                bootout(label)
        finally:
            stop_owner(first, child, ready)
    samples.append(ready["registration_ms"])
    owned_pids.extend([child.pid, remote_client["pid"]])
    second = root / "b"
    second.mkdir(mode=0o700)
    label = job(root, second, "owner", other, args.sudo_gui)
    try:
        opposite_owner = wait_file(second / "ready.json")
        direct_client = client(root, second)
        assert opposite_owner["manager"] != direct_client["manager"], (opposite_owner, direct_client)
    finally:
        (second / "release").touch()
        try:
            wait_file(second / "stopped.json")
        finally:
            bootout(label)
    samples.append(opposite_owner["registration_ms"])
    owned_pids.extend([opposite_owner["pid"], opposite_owner["harness_pid"]])
    for index in range(3):
        case = root / ("s" + str(index))
        case.mkdir(mode=0o700)
        process, measured = start_owner(root, case)
        stop_owner(case, process, measured)
        samples.append(measured["registration_ms"])
        owned_pids.append(process.pid)
    scan = run(["/bin/ps", "-p", ",".join(map(str, owned_pids)), "-o", "pid=,stat=,command="])
    assert not scan.stdout.strip() and not scan.stderr.strip(), (owned_pids, scan.stdout, scan.stderr)
    result = {"uid": uid, "manager": current, "other_domain": other,
              "binary_sha256": hashlib.sha256((root / "zynk").read_bytes()).hexdigest(),
              "first_owner": ready, "opposite_client": remote_client,
              "opposite_owner": opposite_owner, "first_domain_client": direct_client,
              "registration_ms": samples, "median_registration_ms": statistics.median(samples),
              "owned_jobs_absent": True, "owned_servers_joined": True,
              "owned_process_scan": scan.stdout, "joined_pids": owned_pids}
    write(root / "RESULT.json", result)
    print(json.dumps(result, sort_keys=True), flush=True)


if __name__ == "__main__":
    main()
