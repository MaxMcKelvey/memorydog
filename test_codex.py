#!/usr/bin/python3
"""Integration tests using a temporary Codex environment and a recording T3 CLI."""
import json
import gc
import time
import os
from pathlib import Path
import resource
import socket
import select
import shutil
import shlex
import subprocess
import sys
import tempfile
import uuid

ROOT = Path(__file__).resolve().parent
GUARD = ROOT / "bin/t3-memory-guard"
INSTALL = ROOT / "install.py"
THREAD = str(uuid.uuid4())


def execute(*args, **kwargs):
    return subprocess.check_output(args, text=True, timeout=20, **kwargs)


def adapter(command):
    request = {"tool_name": "Bash", "tool_input": {"command": command, "timeout": 9000}}
    reply = json.loads(execute(GUARD, "hook", "codex", input=json.dumps(request)))
    if not reply:
        return command
    output = reply["hookSpecificOutput"]
    assert output["permissionDecision"] == "allow"
    assert output["updatedInput"]["timeout"] == 9000
    return output["updatedInput"]["command"]


def test_mixed_pool(shell, parent):
    # Give one command the same config without access to the dispatch socket.
    home = Path.home()
    alternate = home / "no-socket"
    cfg = Path(".config/t3-memory-guard")
    shutil.copytree(home / cfg, alternate / cfg, ignore=shutil.ignore_patterns("*.sock"))

    def launch(directory):
        return subprocess.Popen(shell + ["command cat /proc/self/cgroup; read -r done"],
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                                env=dict(os.environ, HOME=str(directory)))

    with launch(home) as warm, launch(alternate) as fallback:
        paths = [Path("/sys/fs/cgroup" + p.stdout.readline().strip().split("::", 1)[1])
                 for p in (warm, fallback)]
        assert paths[0].parent.name == "jobs" and paths[1].parent.name.endswith("-t3guard.slice")
        pool = paths[1].parent
        assert pool in paths[0].parents, f"independent memory ceilings: {paths}"
        assert pool.parent.name == parent
        assert 100 < int((pool / "memory.max").read_text()) / 1024**2 < 256
        for child in (warm, fallback):
            child.communicate("done\n", timeout=5)
            assert child.returncode == 0
    print("PASS simultaneous socket and fallback jobs share one kernel ceiling", flush=True)


def test_descriptor_exhaustion():
    service = os.environ["TEST_WARM"]
    pid = int(execute("systemctl", "--user", "show", service, "-p", "MainPID", "--value"))
    limit = resource.prlimit(pid, resource.RLIMIT_NOFILE)
    # A zero soft limit also stops poll(2). Leave room for the listener poll.
    resource.prlimit(pid, resource.RLIMIT_NOFILE, (3, limit[1]))
    try:
        with socket.socket(socket.AF_UNIX) as peer:
            peer.connect(str(Path.home() / ".config/t3-memory-guard/dispatch.sock"))
            time.sleep(0.2)
    finally:
        resource.prlimit(pid, resource.RLIMIT_NOFILE, limit)
    assert int(execute("systemctl", "--user", "show", service, "-p", "MainPID", "--value")) == pid
    print("PASS dispatcher survives accept failure", flush=True)


def test_live_budget(shell, parent):
    def cap():
        # The controller sleeps at most 2.5 seconds when pressure is low.
        time.sleep(2.9)
        return int((pool / "memory.max").read_text()) // 1024**2

    def launch():
        return subprocess.Popen(shell + ["cat /proc/self/cgroup; read -r done"],
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    with launch() as first, launch() as second:
        a, b = [Path("/sys/fs/cgroup" + proc.stdout.readline().strip().split("::", 1)[1])
                for proc in (first, second)]
        pool = next(d for d in a.parents if d.name.endswith("-t3guard.slice"))
        assert a != b and pool in b.parents and pool.name == parent[:-6] + "-t3guard.slice", pool
        initial = cap()
        load = bytearray(48 * 1024**2)
        pressure = cap()
        del load
        gc.collect()
        free = cap()
        execute("systemctl", "--user", "set-property", "--runtime", parent, "MemoryHigh=160M")
        throttled = cap()
        assert 70 < throttled <= 152 and throttled < free - 35, (free, throttled)
        print(f"PASS 160 MiB throttle bounds pool at {throttled} MiB before 256 MiB hard limit", flush=True)
        execute("systemctl", "--user", "set-property", "--runtime", parent, "MemoryMax=160M", "MemoryHigh=infinity")
        smaller = cap()
        assert 170 < initial < 256 and pressure < initial - 35, (initial, pressure)
        assert free > pressure + 35 and 70 < smaller < 160, (free, smaller)
        print(f"PASS live shared budget in MiB: {initial} -> {pressure} -> {free} -> {smaller}", flush=True)
        for child in (first, second):
            child.communicate("done\n", timeout=5)
            assert child.returncode == 0


def stall_workload():
    # Apply reclaim pressure only inside our disposable job, below the pool OOM cap.
    job = Path("/sys/fs/cgroup" + Path("/proc/self/cgroup").read_text().strip().split("::")[1])
    pool = job.parents[2]
    assert job.parent.name == "jobs" and pool.parent.name == os.environ["TEST_PARENT"]
    assert pool.parent.name.startswith("app-t3code-agents-test")
    cap = int((pool / "memory.max").read_text())
    assert 100 * 1024**2 < cap < 256 * 1024**2
    load = bytearray(int(cap * 0.95) - int((pool / "memory.current").read_text()))
    with tempfile.TemporaryFile() as file:
        file.write(bytes(1024**2))
        file.flush()
        os.fsync(file.fileno())
        (job / "memory.high").write_text(str(cap // 2))
        end = time.monotonic() + 35
        while time.monotonic() < end:
            os.pread(file.fileno(), 1024**2, 0)
            os.posix_fadvise(file.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
    del load


def test_stall(shell):
    pipe = Path.home() / "receipt"
    os.mkfifo(pipe)
    try:
        with open(pipe, "r+b", buffering=0) as receipt:
            command = shlex.join(["exec", sys.executable, "-B", __file__, "stall"])
            result = subprocess.run(shell + [command], timeout=45)
            assert result.returncode == -9, result
            assert select.select([receipt], [], [], 10)[0], "missing stall notification"
            notice = json.loads(receipt.readline())
            assert "sustained memory stalls" in notice["message"], notice
            assert os.environ["T3CODE_THREAD_ID"] in notice["args"]
            print("PASS sustained memory stall stopped and reported before OOM", flush=True)
    finally:
        pipe.unlink()


def test_child():
    # This process models the provider process that stays in the original scope.
    home = Path.home()
    assert Path("/proc/self/cgroup").read_text().strip().endswith(os.environ["SOURCE"])
    shell = ["/usr/bin/zsh", "-c"]
    auto = os.environ["TEST_MODE"] == "auto"
    snapshot = "__CODEX_SNAPSHOT_OVERRIDE_SET_0=1\nexec '/usr/bin/zsh' -c "
    snapshot_env = dict(os.environ, CODEX_TOOL_CALL_ID="exec-test")
    assert execute(*shell, snapshot + "'cat /proc/self/cgroup'", env=snapshot_env).strip().endswith(os.environ["SOURCE"])
    assert "/t3guard-codex-" in execute(*shell, snapshot + "'command cat /proc/self/cgroup'", env=snapshot_env)
    for command in ("cd ..", "ls -lah", "grep x file", "rg foo", "find . -type f", "cat /proc/self/cgroup"):
        assert adapter(command) == command
    for command in ("find . -exec echo x +", "cd .. && make", "rg --pre=python x", "ls | python", "echo $(python x)"):
        assert adapter(command) != command
    for command in ("cat /proc/self/cgroup", "grep 0 /proc/self/cgroup",
                    "cat '/proc/self/cgroup'", "head -n 1 /proc/self/cgroup"):
        assert execute(*shell, command).strip().endswith(os.environ["SOURCE"]), command
    for command in ("find /proc/self/cgroup -exec cat /proc/self/cgroup '{}' +",
                    "rg -z 0 /proc/self/cgroup", "rg --pre=cat 0 /proc/self/cgroup",
                    "cd .. && cat /proc/self/cgroup", "cat /proc/self/cgroup | cat",
                    "echo $(cat /proc/self/cgroup)"):
        assert "/t3guard-codex-" in execute(*shell, command), command
    print("PASS Codex fast path and guarded compound commands", flush=True)
    if auto:
        parent = os.environ["TEST_PARENT"]
        execute("systemctl", "--user", "set-property", "--runtime", parent, "MemoryMax=256M")
        if os.getenv("TEST_WARM"):
            test_descriptor_exhaustion()
            test_mixed_pool(shell, parent)
            test_stall(shell)
        test_live_budget(shell, parent)
    direct = execute(*shell, 'cat /proc/self/cgroup', env={k: v for k, v in os.environ.items()
                                                        if k != "T3CODE_THREAD_ID"})
    assert direct.strip().endswith(os.environ["SOURCE"])
    print("PASS shell without T3 thread untouched", flush=True)
    cmd = """printf '%s\\n' "a'b" | tr a-z A-Z
cat /proc/self/cgroup
zsh -c 'cat /proc/self/cgroup'
exit 23"""
    result = subprocess.run(shell + [adapter(cmd)], capture_output=True, text=True, timeout=10)
    assert result.returncode == 23, result
    value, scope, nested = result.stdout.splitlines()
    assert value == "A'B" and scope == nested and "/t3guard-codex-" in scope
    print("PASS nested commands, quoting, pipeline, exit status and double-wrap protection", flush=True)
    standalone = execute("/bin/bash", "-c", adapter("command cat /proc/self/cgroup"))
    assert "/t3guard-codex-" in standalone
    assert standalone != scope + "\n"
    if os.getenv("TEST_WARM"):
        assert "/jobs/t3guard-codex-" in standalone, standalone
    print("PASS Codex hook alone in bash", flush=True)
    # Trigger only after checking the limits and substituting the notification receiver.
    command = """cat /proc/self/cgroup
read -r ready || exit 2
sleep 60 &
echo $! > "$HOME/sleeper"
python3 -c 'a=bytearray(192*1024**2)' &
wait"""
    with subprocess.Popen(shell + [command], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          text=True) as proc:
        assert select.select([proc.stdout], [], [], 10)[0], "no command scope"
        location = proc.stdout.readline().strip().split("::", 1)[1]
        directory = Path("/sys/fs/cgroup" + location)
        unit = directory.name
        assert unit.startswith("t3guard-codex-" + os.environ["T3CODE_THREAD_ID"])
        if auto:
            assert (directory / "memory.max").read_text().strip() == "max"
            pool = next(d for d in directory.parents if d.name.endswith("-t3guard.slice"))
            assert 64 < int((pool / "memory.max").read_text()) / 1024**2 < 160
        else:
            assert (directory / "memory.max").read_text().strip() == str(64 * 1024**2)
        assert (directory / "memory.swap.max").read_text().strip() == "0"
        assert (directory / "memory.oom.group").read_text().strip() == "1"
        key = unit.removeprefix("t3guard-").removesuffix(".scope")
        reporter = f"t3guard-report@{key}.service"
        override = Path(os.environ["XDG_RUNTIME_DIR"]) / "systemd/user" / (reporter + ".d")
        warm = bool(os.getenv("TEST_WARM"))
        try:
            if not warm:
                override.mkdir(parents=True)
                (override / "test.conf").write_text(f"[Service]\nEnvironment=HOME={home}\n")
                execute("systemctl", "--user", "daemon-reload")
                settings = execute("systemctl", "--user", "show", reporter, "-p", "Environment")
                assert f"HOME={home}" in settings, settings
            else:
                survivor = subprocess.Popen(shell + ["command cat /proc/self/cgroup; read -r answer; echo $answer"],
                                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
                assert "/jobs/t3guard-codex-" in survivor.stdout.readline()
                execute("systemctl", "--user", "restart", os.environ["TEST_WARM"])
                assert proc.poll() is None and survivor.poll() is None
                dispatcher = int(execute("systemctl", "--user", "show", os.environ["TEST_WARM"],
                                         "-p", "MainPID", "--value"))
                limits = resource.prlimit(dispatcher, resource.RLIMIT_NPROC)
                resource.prlimit(dispatcher, resource.RLIMIT_NPROC, (0, limits[1]))
            pipe = home / "receipt"
            os.mkfifo(pipe)
            with open(pipe, "r+b", buffering=0) as receipt:
                proc.stdin.write("start\n")
                proc.stdin.flush()
                try:
                    assert proc.wait(timeout=15) == -9
                except subprocess.TimeoutExpired:
                    if warm:
                        (directory / "cgroup.kill").write_text("1")
                    else:
                        execute("systemctl", "--user", "stop", unit)
                    raise
                if warm:
                    # Force thread creation to fail while the OOM arrives.
                    time.sleep(0.3)
                    assert directory.exists(), "lost the pending OOM report"
                    resource.prlimit(dispatcher, resource.RLIMIT_NPROC, limits)
                assert select.select([receipt], [], [], 15)[0], "missing OOM notification"
                notice = json.loads(receipt.readline())
            assert "-t3guard.slice/" not in notice["group"], "reporter inside workload budget"
            if warm:
                assert survivor.communicate("alive\n", timeout=5)[0].strip() == "alive"
                assert survivor.returncode == 0
                print("PASS independent command survives dispatcher restart, OOM and large reporter")
            args = notice["args"]
            assert args == ["thread", "send", "--base-dir", str(home / ".t3"),
                            os.environ["T3CODE_THREAD_ID"], "-"], args
            expected = "dynamic memory budget" if auto else "64 MiB"
            assert expected in notice["message"] and "out-of-memory" in notice["message"]
            assert "Peak 0 MiB" not in notice["message"]
            sleeper = Path("/proc") / (home / "sleeper").read_text().strip() / "stat"
            assert not sleeper.exists() or sleeper.read_text().split()[2] == "Z"
            print("PASS real group OOM killed background workload, sibling and shell")
            print("PASS targeted notification through systemd to recording CLI:", notice["message"])
            assert execute(*shell, "echo alive").strip() == "alive"
            print("PASS originating process can run another command")
        finally:
            if warm:
                survivor.communicate(timeout=5)
            if not warm:
                (override / "test.conf").unlink(missing_ok=True)
                override.rmdir()
                execute("systemctl", "--user", "daemon-reload")


def test(mode, warm=False):
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        cfg = home / ".config/t3-memory-guard"
        cfg.mkdir(parents=True)
        (cfg / "fast-commands").write_text((ROOT / "fast-commands").read_text())
        (cfg / "config.json").write_text(json.dumps(
            dict(mode=mode, high_mib=64, max_mib=64, swap_mib=0, t3_home=str(home / ".t3"))))
        runtime = home / ".t3/runtime"
        cli = runtime / "versions/test/t3"
        cli.parent.mkdir(parents=True)
        (runtime / "service-state.json").write_text('{"activeVersion":"test"}')
        cli.write_text("""#!/usr/bin/python3
from pathlib import Path
import sys, json, os
if os.getenv("TEST_LARGE_REPORT"):
    load = bytearray(170 * 1024**2)
with (Path.home() / 'receipt').open('w') as f:
    print(json.dumps(dict(args=sys.argv[1:], message=sys.stdin.read(), group=Path("/proc/self/cgroup").read_text())), file=f)
""")
        cli.chmod(0o700)
        source = "t3code-codex-test-" + uuid.uuid4().hex[:8] + ".scope"
        parent = "app-t3code-agents-test" + uuid.uuid4().hex[:8] + ".slice"
        env = dict(os.environ, TEST_MODE=mode, TEST_PARENT=parent, HOME=tmp, ZDOTDIR=tmp, T3CODE_THREAD_ID=THREAD,
                   SOURCE=source, CODEX_HOME=str(home / ".codex"))
        # Exercise the installer helpers in isolation, never touch the real provider files.
        import install
        os.environ["ZDOTDIR"] = tmp
        profile = home / ".zshenv"
        profile.write_text("# Existing zsh settings\n")
        hooks = home / "hooks.json"
        original = {"hooks": {"PreToolUse": [{"matcher": "other", "hooks": []}]}}
        hooks.write_text(json.dumps(original))
        for _ in range(2):
            install.edit_zsh("codex", True)
            install.edit_hook(hooks, "codex", True)
        assert profile.read_text().count("enter codex") == 1
        assert len(json.loads(hooks.read_text())["hooks"]["PreToolUse"]) == 2
        service = "guard-check-" + uuid.uuid4().hex[:10] + ".service"
        jobs_unit = "t3guard-jobs-" + uuid.uuid4().hex[:10] + ".service"
        try:
            if warm:
                env["TEST_WARM"] = service
                execute("systemd-run", "--user", "--quiet", "--unit=" + jobs_unit,
                        "--slice=" + parent[:-6] + "-t3guard.slice",
                        "-p", "OOMPolicy=continue", "-p", "Delegate=memory", "-p", "DelegateSubgroup=anchor",
                        "-p", "ExitType=cgroup", "/usr/bin/sleep", "infinity")
                execute("systemd-run", "--user", "--quiet", "--unit=" + service,
                        "--setenv=HOME=" + tmp, "--setenv=TEST_LARGE_REPORT=1", GUARD, "dispatch", jobs_unit)
                time.sleep(0.25)
                assert (cfg / "dispatch.sock").is_socket()
            subprocess.run(["systemd-run", "--user", "--quiet", "--scope", "--unit", source,
                            "--slice=" + parent, sys.executable, __file__, "child"],
                           env=env, check=True, timeout=110 if warm else 55)
        finally:
            if warm:
                execute("systemctl", "--user", "stop", service, jobs_unit)
            if mode == "auto":
                execute("systemctl", "--user", "revert", parent, parent[:-6] + "-t3guard.slice")
        install.edit_zsh("codex", False)
        install.edit_hook(hooks, "codex", False)
        assert profile.read_text() == "# Existing zsh settings\n"
        assert json.loads(hooks.read_text()) == original
        print("PASS idempotent Codex install and uninstall preserve existing settings")


if __name__ == "__main__":
    if sys.argv[1:] == ["child"]:
        test_child()
    elif sys.argv[1:] == ["stall"]:
        stall_workload()
    else:
        for mode in ("fixed", "auto"):
            test(mode)
        test("auto", warm=True)
