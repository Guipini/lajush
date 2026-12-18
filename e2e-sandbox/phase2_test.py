#!/usr/bin/env python3
"""End-to-end test for lajush Phase 2 (seamless update: versioned shim).

Verifies, with two stamped builds of the same source (OLD and NEW, built
with different LAJUSH_COMMIT values so `--version` tells them apart, and
different release tags), that:

 1. `lajush install` moves a single-file install in a `bin` directory into
    the versioned layout, and client settings name the launcher.
 2. `--version` and `lajush run` through the launcher report the OLD
    version, and a worker spawned after a swap reports the NEW one.
 3. A staged version whose binary does not run is never swapped to, and
    the server keeps answering on the old version; a refused newest
    staged version does not block an older good one.
 4. A staged NEW version is picked up by a running relay at its next
    request, with no reply lost and no session restart; the pickup is
    proven by the relay's core processes (their exe paths), not by
    echoing a version string back.
 5. `lajush update --rollback` goes back to the previous version, and a
    second rollback goes forward again; a running relay follows a
    rollback to the version it served before.
 6. `lajush uninstall` takes the client entries out and leaves the
    install on disk.

Usage:
    python3 phase2_test.py --old-bin OLD --new-bin NEW \
        --old-tag v0.0.9 --new-tag v0.0.10 \
        --old-commit 1111111 --new-commit 2222222 [--work-dir DIR]

OLD and NEW must be release-stamped builds (LAJUSH_LANE set at build
time); NEW's tag must be later than OLD's on the same lane. The test never
touches the network or the real HOME: every path is under --work-dir,
and the update-check marker is pre-created beside each versioned
binary, so a server's first background check is not due (with
LAJUSH_UPDATE_CHECK_SECS=604800) and no release list is fetched.
"""
import argparse
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time

EXE = ".exe" if os.name == "nt" else ""
IS_LINUX = sys.platform.startswith("linux")


def check(cond, msg):
    if not cond:
        raise AssertionError(msg)
    print("ok:", msg)


class Server:
    """A `lajush mcp` process with a thread reading its stdout lines."""

    def __init__(self, argv, env, stderr_file):
        self.proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=stderr_file,
            env=env,
        )
        self.lines = queue.Queue()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()
        self.next_id = 0

    def _read(self):
        try:
            for line in self.proc.stdout:
                self.lines.put(line)
        except Exception:
            pass

    def send(self, obj):
        self.proc.stdin.write(json.dumps(obj).encode() + b"\n")
        self.proc.stdin.flush()

    def call(self, method, params=None):
        self.next_id += 1
        obj = {"jsonrpc": "2.0", "id": self.next_id, "method": method}
        if params is not None:
            obj["params"] = params
        self.send(obj)
        return self.next_id

    def recv(self, timeout=60):
        try:
            line = self.lines.get(timeout=timeout)
        except queue.Empty:
            raise TimeoutError("no reply within %ss" % timeout)
        return json.loads(line)

    def expect(self, rid, timeout=60):
        reply = self.recv(timeout)
        check(reply.get("id") == rid, "reply id %s arrived" % rid)
        check("result" in reply, "reply %s has a result: %s" % (rid, reply))
        return reply["result"]

    def initialize(self):
        rid = self.call(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "phase2-e2e", "version": "0"},
            },
        )
        self.expect(rid)
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def tools_list(self):
        rid = self.call("tools/list")
        result = self.expect(rid)
        tools = [t["name"] for t in result.get("tools", [])]
        check(bool(tools), "tools/list names tools: %s" % tools)
        return tools

    def run(self, command, timeout=60):
        rid = self.call("tools/call", {"name": "run", "arguments": {"command": command}})
        result = self.expect(rid, timeout)
        content = result.get("content", [])
        text = "".join(c.get("text", "") for c in content if c.get("type") == "text")
        return text

    def close(self):
        try:
            self.proc.stdin.close()
        except Exception:
            pass
        try:
            code = self.proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            code = self.proc.wait(timeout=10)
        return code


def run_cmd(argv, env, timeout=120):
    proc = subprocess.run(argv, capture_output=True, text=True, env=env, timeout=timeout)
    return proc


def worker_exes():
    """Exe paths of running `lajush worker` processes (Linux only)."""
    exes = []
    for pid in os.listdir("/proc"):
        if not pid.isdigit():
            continue
        try:
            with open("/proc/%s/cmdline" % pid, "rb") as f:
                parts = f.read().split(b"\0")
            if len(parts) >= 2 and parts[1] == b"worker" and b"lajush" in parts[0]:
                exes.append(os.readlink("/proc/%s/exe" % pid))
        except Exception:
            continue
    return exes


def has_tag(exe, tag):
    """Whether exe path `exe` is the binary of version `tag` (either
    separator: Windows paths use backslashes)."""
    exe = exe.replace("\\", "/")
    return ("/%s/" % tag) in exe or exe.endswith("/%s" % tag)


def core_exes(pid):
    """Exe paths proving the versions relay `pid` is serving from:
    the relay's own exe (its first core and shell run in the relay
    process when it runs the pointer's binary, as after migration on
    Linux, where the launcher execs that binary) plus its
    `lajush core` children (cores moved to, and a first core that is
    a different file than the relay). There is no worker process.

    `pid` is the launcher's pid (the driver starts relays as
    `Server([launcher, "mcp"])`). That pid IS the relay on both
    platforms: `mcp` is a supervisor command, so it runs the relay
    in-process instead of shimming (on Linux `run_as` would `exec`
    anyway). A core started after a swap is spawned from the
    versioned binary directly, so it is a direct child; after a swap
    the old core stays idle by design (in the relay process itself
    when it started there), so no "exactly one" holds here."""
    if IS_LINUX:
        exes = [os.readlink("/proc/%s/exe" % pid)]
        for p in os.listdir("/proc"):
            if not p.isdigit():
                continue
            try:
                with open("/proc/%s/status" % p) as f:
                    ppid = None
                    for line in f:
                        if line.startswith("PPid:"):
                            ppid = int(line.split()[1])
                            break
                if ppid != pid:
                    continue
                with open("/proc/%s/cmdline" % p, "rb") as f:
                    parts = f.read().split(b"\0")
                if len(parts) >= 2 and parts[1] == b"core" and b"lajush" in parts[0]:
                    exes.append(os.readlink("/proc/%s/exe" % p))
            except Exception:
                continue
        return exes
    # Windows: `pid` IS the relay, and its moved-to cores are its
    # children; its first core may run in the relay process itself.
    # One query lists every `lajush*` process; keep the relay's own
    # exe and walk down from `pid` through `lajush core` processes,
    # keeping the leaf cores' exe paths. Other servers' trees are
    # never entered, because the walk starts at `pid`.
    ps = ('Get-CimInstance Win32_Process -Filter "Name like \'lajush%\'" '
          '| ForEach-Object { ($_.ProcessId, $_.ParentProcessId, $_.ExecutablePath, $_.CommandLine) -join "`t" }')
    proc = subprocess.run(["powershell", "-NoProfile", "-Command", ps],
                          capture_output=True, text=True, timeout=60)
    check(proc.returncode == 0, "process lookup succeeds: %s" % proc.stderr.strip())
    children = {}
    own_exe = None
    for line in proc.stdout.splitlines():
        parts = line.split("\t", 3)
        if len(parts) < 4:
            continue
        try:
            child_pid = int(parts[0])
            parent_pid = int(parts[1])
        except ValueError:
            continue
        children.setdefault(parent_pid, []).append((child_pid, parts[2], parts[3]))
        if child_pid == pid:
            own_exe = parts[2]
    exes = [own_exe] if own_exe else []
    seen = set()
    stack = [pid]
    while stack:
        parent = stack.pop()
        for (child_pid, exe, cmdline) in children.get(parent, ()):
            if child_pid in seen:
                continue
            if " core" not in cmdline:
                continue
            seen.add(child_pid)
            # A `lajush core` process with a `lajush core` child is a
            # shim wrapper (an older relay's first core): descend to
            # the real core instead of reporting the launcher's path.
            if any(" core" in c[2] for c in children.get(child_pid, ())):
                stack.append(child_pid)
            else:
                exes.append(exe)
    return exes


def wait_for_worker(tag, timeout=15):
    deadline = time.time() + timeout
    while time.time() < deadline:
        for exe in worker_exes():
            if ("/%s/" % tag) in exe or exe.endswith("/%s" % tag):
                return exe
        time.sleep(0.2)
    return None


def bump_tag(tag):
    """One release later than `tag` (v0.0.9 -> v0.0.10, v0.0.8-alpha.9
    -> v0.0.8-alpha.10): the tag a corrupt staged version hides under."""
    # A lane tag first: the lane and its build number are the last
    # segment. A plain release tag has no lane, so its patch number is
    # the last segment instead — one pattern cannot bump both, because
    # the plain form's patch number is the same digits the lane form's
    # version part already consumed (v0.0.9 failed the single pattern).
    m = re.match(r"^(v\d+\.\d+\.\d+-[a-z]+\.)(\d+)$", tag)
    if m is not None:
        return m.group(1) + str(int(m.group(2)) + 1)
    m = re.match(r"^(v\d+\.\d+\.)(\d+)$", tag)
    check(m is not None, "new tag %s can be bumped for the corrupt case" % tag)
    return m.group(1) + str(int(m.group(2)) + 1)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--old-bin", required=True)
    parser.add_argument("--new-bin", required=True)
    parser.add_argument("--old-tag", required=True)
    parser.add_argument("--new-tag", required=True)
    parser.add_argument("--old-commit", required=True)
    parser.add_argument("--new-commit", required=True)
    parser.add_argument("--work-dir")
    args = parser.parse_args()

    work = args.work_dir or tempfile.mkdtemp(prefix="lajush-phase2-")
    prefix = os.path.join(work, "prefix")
    home = os.path.join(work, "home")
    bindir = os.path.join(prefix, "bin")
    root = os.path.join(prefix, "lib", "lajush")
    os.makedirs(bindir, exist_ok=True)
    os.makedirs(os.path.join(home, ".claude"), exist_ok=True)
    if os.name == "nt":
        os.makedirs(os.path.join(home, "AppData", "Roaming"), exist_ok=True)
    print("work dir:", work)

    launcher = os.path.join(bindir, "lajush" + EXE)
    shutil.copy(args.old_bin, launcher)
    os.chmod(launcher, 0o755)

    env = dict(os.environ)
    for var in ("XDG_CONFIG_HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME", "GROK_HOME",
                "PI_CODING_AGENT_DIR", "PI_CONFIG_DIR"):
        env.pop(var, None)
    env["LAJUSH_RELAY"] = "on"
    env["LAJUSH_SHARED"] = "off"
    # No update check during the test: the swap under test is staged by hand.
    env["LAJUSH_UPDATE_CHECK_SECS"] = "604800"
    if os.name == "nt":
        env["USERPROFILE"] = home
        env["APPDATA"] = os.path.join(home, "AppData", "Roaming")
    else:
        env["HOME"] = home
    fake_gh_dir = os.path.join(work, "fake-gh")
    os.makedirs(fake_gh_dir, exist_ok=True)
    if os.name == "nt":
        src = os.path.join(fake_gh_dir, "gh.cs")
        with open(src, "w") as f:
            f.write("class P { static int Main() { return 0; } }")
        csc = os.path.join(os.environ.get("SystemRoot", "C:\\Windows"),
                           "Microsoft.NET", "Framework64", "v4.0.30319", "csc.exe")
        proc = subprocess.run([csc, "/nologo", "/out:" + os.path.join(fake_gh_dir, "gh.exe"), src],
                              capture_output=True, text=True, timeout=120)
        check(proc.returncode == 0, "fake gh.exe compiles: %s" % proc.stdout.strip())
    else:
        fake_gh = os.path.join(fake_gh_dir, "gh")
        with open(fake_gh, "w") as f:
            f.write("#!/bin/sh\nexit 0\n")
        os.chmod(fake_gh, 0o755)
    env["PATH"] = fake_gh_dir + os.pathsep + bindir + os.pathsep + env.get("PATH", "")

    def version():
        proc = run_cmd([launcher, "--version"], env)
        check(proc.returncode == 0, "--version exits 0: %s" % proc.stdout.strip())
        return proc.stdout.strip()

    def pointer():
        with open(os.path.join(root, "current")) as f:
            return f.read().strip()

    def touch_marker(tag):
        """Pre-create the update-check marker beside a versioned binary,
        so a server running from it does not fire its first background
        check immediately (a missing marker means 'due now') and fetch
        the release list in the middle of the test."""
        open(os.path.join(root, tag, "lajush" + EXE + ".update-check"), "w").close()

    def stage(tag, src):
        """A staged version directory, the way check_and_stage leaves one:
        the binary with its bash/sh copies beside it."""
        d = os.path.join(root, tag)
        os.makedirs(d, exist_ok=True)
        for name in ("lajush" + EXE, "bash" + EXE, "sh" + EXE):
            shutil.copy(src, os.path.join(d, name))
            if EXE == "":
                os.chmod(os.path.join(d, name), 0o755)
        touch_marker(tag)

    def stage_garbage(tag):
        """A staged version directory whose binary does not run."""
        d = os.path.join(root, tag)
        os.makedirs(d, exist_ok=True)
        for name in ("lajush" + EXE, "bash" + EXE, "sh" + EXE):
            with open(os.path.join(d, name), "wb") as f:
                f.write(b"not a program")
        return d

    def brief_mcp(expect_version):
        """Start `lajush mcp`, let it apply a staged version (or refuse
        one), and check the server that ends up answering."""
        err_path = os.path.join(work, "mcp-%d.err" % time.time_ns())
        with open(err_path, "w") as err:
            server = Server([launcher, "mcp"], env, err)
            try:
                server.initialize()
                server.tools_list()
                out = server.run("echo hello-from-%s" % expect_version)
                check("hello-from-%s" % expect_version in out,
                      "mcp answers on the %s server" % expect_version)
            finally:
                code = server.close()
        check(code == 0, "mcp exits 0 (stderr in %s)" % err_path)
        return err_path

    # 1. install migrates the single-file install into the layout.
    out = version()
    check(args.old_commit in out, "--version names the OLD build before migration: %s" % out)
    proc = run_cmd([launcher, "install"], env)
    check(proc.returncode == 0, "install exits 0: %s%s" % (proc.stdout, proc.stderr))
    with open(os.path.join(home, ".claude.json")) as f:
        settings = json.load(f)
    command = settings["mcpServers"]["lajush"]["command"]
    check(command == launcher, "client settings name the launcher: %s" % command)
    check(os.path.isfile(os.path.join(root, args.old_tag, "lajush" + EXE)),
          "old version directory exists")
    check(pointer() == args.old_tag, "pointer names the OLD tag: %s" % pointer())
    touch_marker(args.old_tag)
    # The launcher process also runs the background update check, with
    # its marker beside the launcher; without this it fetches the real
    # newest release mid-test and swaps the pointer under the test.
    open(os.path.join(bindir, "lajush" + EXE + ".update-check"), "w").close()
    proc = run_cmd([launcher, "install"], env)
    check(proc.returncode == 0, "install again exits 0: %s%s" % (proc.stdout, proc.stderr))
    check(pointer() == args.old_tag, "re-install leaves the pointer on the OLD tag: %s" % pointer())
    for name in ("bash" + EXE, "sh" + EXE):
        check(os.path.isfile(os.path.join(bindir, name)), "launcher copy %s exists" % name)
        check(os.path.isfile(os.path.join(root, args.old_tag, name)),
              "version copy %s exists" % name)
    out = version()
    check(args.old_commit in out, "--version names the OLD build through the launcher: %s" % out)
    proc = run_cmd([launcher, "run", "echo hi"], env)
    check(proc.returncode == 0 and proc.stdout.strip() == "hi", "run works through the launcher")

    # 2. A running relay on the OLD version.
    err_path = os.path.join(work, "relay.err")
    with open(err_path, "w") as err:
        relay = Server([launcher, "mcp"], env, err)
        relay_pid = relay.proc.pid
        try:
            relay.initialize()
            relay.tools_list()
            out = relay.run("echo hello-from-old-core")
            check("hello-from-old-core" in out, "relay answers on the OLD core")
            old_cores = core_exes(relay_pid)
            # The first core and its shell run in the relay process
            # itself (the launcher exe, pointer on OLD): no child core.
            check(pointer() == args.old_tag and (len(old_cores) == 1 or any(has_tag(exe, args.old_tag) for exe in old_cores)),
                  "relay's first core serves OLD (in-process or child core): %s" % old_cores)

            # 3. Stage a corrupt newer version on its own: a fresh server
            # refuses it and keeps serving old.
            garbage_tag = bump_tag(args.new_tag)
            garbage_dir = stage_garbage(garbage_tag)
            brief_mcp("old")
            check(pointer() == args.old_tag,
                  "corrupt staged version refused, pointer still OLD: %s" % pointer())
            # The server's prune may already have removed the refused
            # directory; only remove it when it is still there.
            if os.path.isdir(garbage_dir):
                shutil.rmtree(garbage_dir)

            # A refused newest does not block an older good staged
            # version: stage the corrupt one again with NEW, and a fresh
            # server skips the corrupt version and applies NEW.
            garbage_dir = stage_garbage(garbage_tag)
            stage(args.new_tag, args.new_bin)
            brief_mcp("new")
            check(pointer() == args.new_tag, "pointer names the NEW tag: %s" % pointer())
            if os.path.isdir(garbage_dir):
                shutil.rmtree(garbage_dir)

            # 4. The running relay moves to the NEW core at its next request.
            check(relay.proc.poll() is None, "relay process is still the same one")
            check(relay.proc.pid == relay_pid, "relay PID unchanged: no restart")
            relay.tools_list()
            out = relay.run("echo hello-from-new-core")
            check("hello-from-new-core" in out, "relay answers on the NEW core")
            cores = core_exes(relay_pid)
            check(any(has_tag(exe, args.new_tag) for exe in cores),
                  "relay moved to a NEW core: %s" % cores)
            check(len(cores) >= 2,
                  "relay kept its OLD local core beside the NEW child core: %s" % cores)
            if IS_LINUX:
                sleeper = subprocess.Popen(
                    [launcher, "run_batch", "sleep 30"],
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                    env=env)
                try:
                    exe = wait_for_worker(args.new_tag)
                    check(exe is not None,
                          "a worker spawned after the swap runs from the NEW version")
                    check(("/%s/" % args.new_tag) in exe, "worker exe is the NEW version: %s" % exe)
                finally:
                    sleeper.terminate()
                    try:
                        sleeper.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        sleeper.kill()
                        sleeper.wait(timeout=10)
        finally:
            code = relay.close()
    check(code == 0, "relay exits 0 (stderr in %s)" % err_path)

    # 5. New processes are NEW; a bash copy through the shim runs as bash.
    out = version()
    check(args.new_commit in out, "--version names the NEW build after the swap: %s" % out)
    proc = run_cmd([os.path.join(bindir, "bash" + EXE), "-c", "echo hi-from-bash"], env)
    check(proc.returncode == 0 and proc.stdout.strip() == "hi-from-bash",
          "bash copy through the shim runs as bash: %s%s" % (proc.stdout, proc.stderr))

    # 6. Rollback goes back, and a second rollback goes forward again.
    proc = run_cmd([launcher, "update", "--rollback"], env)
    check(proc.returncode == 0 and ("rolled back to %s" % args.old_tag) in proc.stdout,
          "rollback reports the OLD tag: %s%s" % (proc.stdout, proc.stderr))
    out = version()
    check(args.old_commit in out, "--version names the OLD build after rollback: %s" % out)
    proc = run_cmd([launcher, "update", "--rollback"], env)
    check(proc.returncode == 0 and ("rolled back to %s" % args.new_tag) in proc.stdout,
          "second rollback reports the NEW tag: %s%s" % (proc.stdout, proc.stderr))
    out = version()
    check(args.new_commit in out, "--version names the NEW build after the second rollback: %s" % out)

    # 6b. A running relay follows a rollback to the version it served
    # before: start a relay on NEW, roll back while it runs, and check
    # its cores move to OLD (a rollback to an already-served version
    # used to be silently ignored by running relays).
    err_path = os.path.join(work, "relay2.err")
    with open(err_path, "w") as err:
        relay2 = Server([launcher, "mcp"], env, err)
        relay2_pid = relay2.proc.pid
        try:
            relay2.initialize()
            relay2.tools_list()
            cores = core_exes(relay2_pid)
            check(pointer() == args.new_tag and (len(cores) == 1 or any(has_tag(exe, args.new_tag) for exe in cores)),
                  "second relay's first core serves NEW (in-process or child core): %s" % cores)
            proc = run_cmd([launcher, "update", "--rollback"], env)
            check(proc.returncode == 0 and ("rolled back to %s" % args.old_tag) in proc.stdout,
                  "rollback while a relay runs reports the OLD tag: %s%s" % (proc.stdout, proc.stderr))
            check(pointer() == args.old_tag, "pointer names the OLD tag after the running rollback: %s" % pointer())
            relay2.tools_list()
            out = relay2.run("echo hello-from-old-core-again")
            check("hello-from-old-core-again" in out, "relay answers after the running rollback")
            cores = core_exes(relay2_pid)
            check(any(has_tag(exe, args.old_tag) for exe in cores),
                  "relay moved back to an OLD core on rollback: %s" % cores)
        finally:
            code = relay2.close()
    check(code == 0, "second relay exits 0 (stderr in %s)" % err_path)
    # Leave the pointer on NEW for the uninstall step below.
    proc = run_cmd([launcher, "update", "--rollback"], env)
    check(proc.returncode == 0 and ("rolled back to %s" % args.new_tag) in proc.stdout,
          "rollback back to NEW after the running test: %s%s" % (proc.stdout, proc.stderr))

    # 7. Uninstall takes the client entries out and leaves the install.
    proc = run_cmd([launcher, "uninstall"], env)
    check(proc.returncode == 0, "uninstall exits 0: %s%s" % (proc.stdout, proc.stderr))
    settings_path = os.path.join(home, ".claude.json")
    if os.path.exists(settings_path):
        with open(settings_path) as f:
            settings = json.load(f)
        check("lajush" not in settings.get("mcpServers", {}),
              "client settings no longer name lajush")
    check(os.path.isfile(os.path.join(root, "current")), "layout still on disk after uninstall")
    check(os.path.isdir(os.path.join(root, args.new_tag)), "new version still on disk after uninstall")

    print("PHASE2 E2E: PASS")


if __name__ == "__main__":
    main()
