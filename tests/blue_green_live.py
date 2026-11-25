#!/usr/bin/env python3
"""Real Node/nginx blue-green checks. Only stdlib; owns every service it stops."""
import argparse
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


def clean_env():
    # An inherited GIT_DIR/GIT_WORK_TREE must never redirect this fixture into a user's checkout.
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_TERMINAL_PROMPT="0")
    return env


def run(argv, cwd=None):
    return subprocess.run(argv, cwd=cwd, env=clean_env(), check=True, text=True,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=30).stdout.strip()


def http(port):
    request = urllib.request.Request(f"http://127.0.0.1:{port}/health",
                                     headers={"Connection": "close"})
    try:
        response = urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request, timeout=1)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        return {"status": response.status, **json.loads(response.read())}


def wait_for(callback, timeout=8):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            value = callback()
            if value:
                return value
        except Exception as error:
            last = error
        time.sleep(0.025)
    raise RuntimeError(f"readiness deadline exceeded: {last}")


def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=4)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait(timeout=4)
    return child.returncode


def unused_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


class Supervisor:
    def __init__(self, root):
        self.root = root
        self.ports = {}
        while len(set(self.ports.values())) != 3:
            self.ports = {name: unused_port() for name in ("blue", "green", "proxy")}
        self.nodes = {}
        self.children = []
        self.files = []
        self.actions = []
        self.nginx = None
        self.partial_failure = False
        self.lock = threading.RLock()

    def spawn(self, argv, label, env=None, cwd=None):
        log = open(self.root / f"{label}.log", "ab", buffering=0)
        self.files.append(log)
        child = subprocess.Popen(argv, stdout=log, stderr=subprocess.STDOUT,
                                 env=clean_env() if env is None else env,
                                 cwd=self.root if cwd is None else cwd, start_new_session=True)
        self.children.append((label, child))
        return child

    def snapshot(self):
        return {label: {"pid": child.pid, "running": child.poll() is None,
                        "returncode": child.poll()} for label, child in self.children}

    def node_start(self, slot, sha):
        check(run(["git", "rev-parse", "HEAD"], self.root / slot) == sha,
              "candidate worktree does not contain the requested release")
        if slot in self.nodes:
            stop(self.nodes.pop(slot))
        env = dict(clean_env(), PORT=str(self.ports[slot]), GIT_SYNC_SLOT=slot, RELEASE_SHA=sha)
        self.nodes[slot] = self.spawn([shutil.which("node"), str(self.root / slot / "server.js")],
                                      f"node-{slot}-{sha[:8]}", env)
        wait_for(lambda: http(self.ports[slot]))  # Even HTTP 503 proves the process started.
        check(self.nodes[slot].poll() is None, "Node exited during startup")

    def expected(self, port, slot, sha):
        result = http(port)
        return result if (result.get("status") == 200 and result.get("ready") is True
                          and result.get("slot") == slot and result.get("release") == sha) else None

    def config(self, slot):
        root = str(self.root)
        # The fixture path comes exclusively from tempfile.mkdtemp, with no nginx metacharacters.
        return f'''worker_processes 1;
pid {root}/nginx.pid;
error_log {root}/nginx-error.log info;
events {{ worker_connections 128; }}
http {{
  access_log {root}/nginx-access.log;
  client_body_temp_path {root}/client-temp;
  proxy_temp_path {root}/proxy-temp;
  fastcgi_temp_path {root}/fastcgi-temp;
  uwsgi_temp_path {root}/uwsgi-temp;
  scgi_temp_path {root}/scgi-temp;
  server {{
    listen 127.0.0.1:{self.ports['proxy']};
    location / {{ proxy_pass http://127.0.0.1:{self.ports[slot]}; }}
  }}
}}
'''

    def switch(self, slot, sha):
        path = self.root / "nginx.conf"
        path.write_text(self.config(slot))
        argv = [shutil.which("nginx"), "-p", str(self.root) + "/", "-c", str(path)]
        run(argv + ["-t"])
        if self.nginx is None:
            self.nginx = self.spawn(argv + ["-g", "daemon off;"], "nginx")
        else:
            check(self.nginx.poll() is None, "nginx master exited")
            self.nginx.send_signal(signal.SIGHUP)
        wait_for(lambda: self.expected(self.ports["proxy"], slot, sha))

    def action(self, request):
        with self.lock:
            action, slot, sha = request["action"], request["slot"], request["sha"]
            check(slot in ("blue", "green"), f"invalid slot {slot!r}")
            event = {**request, "time": time.time()}
            self.actions.append(event)
            if action == "deploy":
                self.node_start(slot, sha)
            elif action == "stop":
                if slot in self.nodes:
                    status = stop(self.nodes.pop(slot))
                    check(status == 0, f"Node {slot} required forced or unsuccessful shutdown: {status}")
            elif action in ("switch", "rollback"):
                self.switch(slot, sha)
                if action == "switch" and self.partial_failure:
                    # Ensure the sampler observes the real intermediate route before failure.
                    time.sleep(0.15)
                    raise RuntimeError("injected failure after successful nginx reload")
            elif action == "health":
                response = http(self.ports[slot])
                event["response"] = response
                check(response.get("status") == 200 and response.get("ready") is True
                      and response.get("slot") == slot and response.get("release") == sha,
                      "candidate is not ready")
            elif action == "verify":
                check(self.expected(self.ports["proxy"], slot, sha), "proxy slot/SHA mismatch")
            else:
                raise RuntimeError(f"unknown action {action}")
            event["ok"] = True
            return {"ok": True}

    def cleanup(self):
        results = {}
        for label, child in reversed(self.children):
            try:
                results[label] = {"pid": child.pid, "returncode": stop(child),
                                  "reaped": child.poll() is not None}
            except Exception as error:
                results[label] = {"pid": child.pid, "error": str(error), "reaped": False}
        for file in self.files:
            file.close()
        return results


class Requests(socketserver.UnixStreamServer):
    allow_reuse_address = False


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        try:
            request = json.loads(self.rfile.readline(16384))
            result = self.server.supervisor.action(request)
        except Exception as error:
            result = {"ok": False, "error": str(error)}
        self.wfile.write(json.dumps(result).encode() + b"\n")


def hook(socket_path, action):
    slot = os.environ.get("GIT_SYNC_SLOT", "")
    if action == "stop-old":
        slot = os.environ.get("GIT_SYNC_PREVIOUS_SLOT", "")
        action = "stop"
    request = {"action": action, "slot": slot,
               "sha": os.environ.get("GIT_SYNC_TARGET_SHA", "")}
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(25)
        client.connect(socket_path)
        client.sendall(json.dumps(request).encode() + b"\n")
        with client.makefile("rb") as reader:
            response = json.loads(reader.readline(16384))
    print(json.dumps(response))
    return 0 if response["ok"] else 1


def configuration(root, socket_path):
    command = " ".join(map(shlex.quote, [sys.executable, str(Path(__file__).resolve()),
                                         "--hook", str(socket_path)]))
    def cmd(action):
        return f"{command} {action}"
    slots = {slot: {"workdir": str(root / slot), "deploy": [cmd("deploy")],
                    "healthcheck": cmd("health"), "activate": [cmd("switch")],
                    "cleanup_failed": [cmd("stop")]} for slot in ("blue", "green")}
    # JSON is a YAML 1.2 subset and accepted by serde_yaml; no PyYAML dependency.
    return {"config": {"branch": "main", "remote": "origin", "interval": 1,
                        "command_timeout_secs": 30, "git_timeout_secs": 10,
                        "healthcheck_timeout_secs": 5, "healthcheck_attempts": 2,
                        "blue_green": {"enabled": True, "initial_active_slot": "blue",
                                       "verify_active": cmd("verify"), "rollback": [cmd("rollback")],
                                       "stop_old": [cmd("stop-old")], "stop_old_delay_secs": 1,
                                       **slots},
                        "logging": {"path": str(root / "agent.log"), "format": "json"}}}


def fixture(root, source):
    git = lambda *args, cwd=root: run(["git", *args], cwd)
    git("init", "--bare", "--initial-branch=main", str(root / "origin.git"))
    git("init", "--initial-branch=main", str(root / "author"))
    author = root / "author"
    git("config", "user.email", "live-test@example.invalid", cwd=author)
    git("config", "user.name", "Live test", cwd=author)
    (author / "server.js").write_text(source)
    (author / "release.txt").write_text("v1\n")
    git("add", ".", cwd=author)
    git("commit", "-m", "v1", cwd=author)
    git("remote", "add", "origin", str(root / "origin.git"), cwd=author)
    git("push", "origin", "main", cwd=author)
    git("clone", str(root / "origin.git"), str(root / "control"))
    for slot in ("blue", "green"):
        git("worktree", "add", "--detach", str(root / slot), "HEAD", cwd=root / "control")
    return git("rev-parse", "HEAD", cwd=author)


def release(root, version, source=None):
    author = root / "author"
    if source is not None:
        (author / "server.js").write_text(source)
    (author / "release.txt").write_text(version + "\n")
    run(["git", "add", "."], author)
    run(["git", "commit", "-m", version], author)
    run(["git", "push", "origin", "main"], author)
    return run(["git", "rev-parse", "HEAD"], author)


def stage(root, supervisor, binary, name, expected_slot, expected_sha, success, output):
    samples = []
    done = threading.Event()
    def sample():
        while not done.is_set():
            try:
                samples.append({"time": time.time(), **http(supervisor.ports["proxy"])})
            except Exception as error:
                samples.append({"time": time.time(), "error": str(error)})
            done.wait(0.02)
    before = supervisor.snapshot()
    initial = http(supervisor.ports["proxy"])
    target_sha = run(["git", "rev-parse", "HEAD"], root / "author")
    candidate_slot = "green" if initial["slot"] == "blue" else "blue"
    allowed = {(initial["slot"], initial["release"]), (candidate_slot, target_sha)}
    sampler = threading.Thread(target=sample, daemon=True)
    sampler.start()
    child = None
    try:
        child = supervisor.spawn([str(binary), "-c", str(root / "config.json"), "--once", "--no-tui"],
                                  f"agent-{name}", cwd=root / "control")
        child.wait(timeout=70)
        time.sleep(0.15)
    finally:
        if child is not None and child.poll() is None:
            stop(child)
        done.set()
        sampler.join(timeout=3)
        state_path = root / "control/.git/git-sync-runtime/state.yaml"
        report = {"name": name, "expected_slot": expected_slot, "expected_sha": expected_sha,
                  "agent_exit": None if child is None else child.poll(), "before": before,
                  "after": supervisor.snapshot(), "samples": samples,
                  "state_yaml": state_path.read_text() if state_path.exists() else None,
                  "actions": list(supervisor.actions)}
        (output / f"{name}.json").write_text(json.dumps(report, indent=2))
    check((child.returncode == 0) == success, f"{name}: unexpected agent status {child.returncode}")
    final = wait_for(lambda: supervisor.expected(supervisor.ports["proxy"], expected_slot, expected_sha))
    check(samples and all(s.get("status") == 200 and s.get("ready") is True
                          for s in samples), f"{name}: traffic errors, see samples")
    check(all((s.get("slot"), s.get("release")) in allowed for s in samples),
          f"{name}: unexpected slot/release pair in traffic")
    if name == "bad-health":
        check(all((s.get("slot"), s.get("release")) == (expected_slot, expected_sha)
                  for s in samples), "unhealthy candidate received proxy traffic")
    check(any(s.get("slot") == expected_slot and s.get("release") == expected_sha for s in samples),
          f"{name}: expected route was never sampled")
    state = report["state_yaml"] or ""
    check(f"phase: {'complete' if success else 'failed'}" in state, f"{name}: unexpected durable phase")
    if success:
        check(f"deployed_sha: {expected_sha}" in state, f"{name}: missing deployed SHA")
    else:
        candidate = "green" if expected_slot == "blue" else "blue"
        check(candidate not in supervisor.nodes, f"{name}: failed candidate was not cleaned up")
        check("switched: false" in state, f"{name}: rollback uncertainty remains")
    return {"name": name, "passed": True, "final": final, "sample_count": len(samples)}


def scenario(name, args, source, output):
    root = Path(tempfile.mkdtemp(prefix="bg-live-", dir="/tmp"))
    os.chmod(root, 0o700)
    result = {"scenario": name, "fixture": str(root), "passed": False, "stages": []}
    supervisor = Supervisor(root)
    server = thread = None
    try:
        v1 = fixture(root, source)
        socket_path = root / "supervisor.sock"
        server = Requests(str(socket_path), Handler)
        server.supervisor = supervisor
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        thread.start()
        (root / "config.json").write_text(json.dumps(configuration(root, socket_path), indent=2))
        supervisor.node_start("blue", v1)
        supervisor.switch("blue", v1)
        v2 = release(root, "v2")
        result["releases"] = {"v1": v1, "v2": v2}
        if name == "success":
            result["stages"].append(stage(root, supervisor, args.binary, "v1-to-v2", "green", v2, True, output))
            v3 = release(root, "v3")
            result["releases"]["v3"] = v3
            result["stages"].append(stage(root, supervisor, args.binary, "v2-to-v3", "blue", v3, True, output))
        elif name == "bad-health":
            check("let ready = true;" in source, "server source cannot inject health failure")
            bad = source.replace("let ready = true;", "let ready = false;", 1)
            bad_sha = release(root, "bad-health", bad)
            result["releases"]["bad"] = bad_sha
            result["stages"].append(stage(root, supervisor, args.binary, name, "blue", v1, False, output))
        else:
            supervisor.partial_failure = True
            result["stages"].append(stage(root, supervisor, args.binary, name, "blue", v1, False, output))
            events = supervisor.actions
            check(any(a["action"] == "rollback" and a["sha"] == v1 for a in events),
                  "rollback did not receive previous release SHA")
            samples = json.loads((output / f"{name}.json").read_text())["samples"]
            check(any(s.get("slot") == "green" and s.get("release") == v2 for s in samples),
                  "partial switch never served candidate traffic")
        result["passed"] = True
    except Exception as error:
        result["error"] = str(error)
    finally:
        if server:
            server.shutdown()
            server.server_close()
        if thread:
            thread.join(timeout=3)
        result["actions"] = supervisor.actions
        result["before_cleanup"] = supervisor.snapshot()
        result["cleanup"] = supervisor.cleanup()
        result["after_cleanup"] = supervisor.snapshot()
        if not all(item.get("reaped") for item in result["cleanup"].values()):
            result["passed"] = False
            result["cleanup_error"] = "one or more owned child processes were not reaped"
        (output / f"{name}-summary.json").write_text(json.dumps(result, indent=2))
    return result


def main():
    if len(sys.argv) > 1 and sys.argv[1] == "--hook":
        check(len(sys.argv) == 4, "usage: --hook SOCKET ACTION")
        return hook(sys.argv[2], sys.argv[3])
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True, help="built Rust git-sync-rs binary")
    parser.add_argument("--server-source", type=Path, required=True, help="workspace src/server.js")
    parser.add_argument("--output-dir", type=Path, required=True, help="new evidence directory (retained)")
    args = parser.parse_args()
    def interrupted(signum, frame):
        raise KeyboardInterrupt(f"received signal {signum}")
    signal.signal(signal.SIGTERM, interrupted)
    args.binary = args.binary.resolve()
    check(args.binary.is_file(), "Rust binary is missing")
    for name in ("node", "nginx", "git"):
        check(shutil.which(name), f"{name} is required; install it before running this test")
    args.output_dir.mkdir(parents=True, exist_ok=False, mode=0o700)
    source = args.server_source.read_text()
    results = [scenario(name, args, source, args.output_dir)
               for name in ("success", "bad-health", "partial-switch")]
    report = {"passed": all(r["passed"] for r in results), "scenarios": results,
              "evidence": str(args.output_dir.resolve())}
    (args.output_dir / "report.json").write_text(json.dumps(report, indent=2))
    print(json.dumps(report, indent=2))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:
        print(f"live test failed: {error}", file=sys.stderr)
        sys.exit(1)
