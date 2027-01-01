#!/usr/bin/python3 -I
"""Manage provider-specific integrations without replacing unrelated hooks."""
import argparse
import json
import os
from pathlib import Path
import shlex
import shutil
import stat
import subprocess
import tempfile

HOME = Path.home()
BASE = HOME / ".config/t3-memory-guard"
UNIT = HOME / ".config/systemd/user/t3guard-report@.service"
DISPATCH_UNIT = UNIT.with_name("t3guard-dispatch.service")
JOBS_UNIT = UNIT.with_name("t3guard-jobs.service")
AUTO_UNIT = UNIT.with_name("t3guard-auto@.service")
ROOT = Path(__file__).resolve().parent
SCRIPT = ROOT / "bin/t3-memory-guard"
PATHS = {
    "codex": Path(os.getenv("CODEX_HOME", HOME / ".codex")) / "hooks.json",
    "claude": Path(os.getenv("CLAUDE_CONFIG_DIR", HOME / ".claude")) / "settings.json",
    "cursor": HOME / ".cursor/hooks.json",
    "antigravity": HOME / ".gemini/config/hooks.json",
}
MARK = "# Managed by t3-memory-guard"


def write(path, content):
    if path.is_symlink():
        raise ValueError(f"refusing to replace symlink {path}")
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, mode="w", delete=False) as f:
        f.write(content)
        if path.exists():
            os.fchmod(f.fileno(), stat.S_IMODE(path.stat().st_mode))
    os.replace(f.name, path)


def as_json(data):
    return json.dumps(data, indent=2, ensure_ascii=False) + "\n"


def edit_hook(path, provider, install):
    if not path.exists() and not install:
        return
    data = json.loads(path.read_text()) if path.exists() else {}
    command = shlex.join([str(SCRIPT), "hook", provider])
    if provider == "cursor":
        data.setdefault("version", 1)
        event = "preToolUse"
        entry = {"command": command, "matcher": "Shell"}
    else:
        event = "PreToolUse"
        matcher = "run_command" if provider == "antigravity" else "^Bash$"
        entry = {"matcher": matcher, "hooks": [{"type": "command", "command": command}]}
    key = "t3-memory-guard" if provider == "antigravity" else "hooks"
    hooks = data.setdefault(key, {})
    entries = hooks.setdefault(event, [])
    if install:
        if entry in entries:
            return
        entries.append(entry)
    else:
        if entry not in entries:
            return
        entries.remove(entry)
        if not entries:
            del hooks[event]
        if not hooks:
            del data[key]
    write(path, as_json(data))


def edit_zsh(provider, install):
    path = Path(os.getenv("ZDOTDIR", HOME)) / ".zshenv"
    text = path.read_text() if path.exists() else ""
    start = f"{MARK} ({provider})\n"
    end = f"# End t3-memory-guard ({provider})\n"
    if start in text:
        before, rest = text.split(start, 1)
        if end not in rest:
            raise ValueError(f"incomplete memory guard block in {path}")
        text = before + rest.split(end, 1)[1]
    elif not install:
        return
    if install:
        if text and not text.endswith("\n"):
            text += "\n"
        entry = shlex.join([str(SCRIPT), "enter", provider])
        body = (ROOT / "fast.zsh").read_text().replace("@ENTER@", entry).replace("@PROVIDER@", provider)
        text += start + f"""if [[ ! -o interactive && -n "${{T3CODE_THREAD_ID:-}}" ]]; then
{body}fi
""" + end
    if not text and not path.is_symlink():
        path.unlink(missing_ok=True)
    else:
        write(path, text)


def agent_slice():
    parts = Path(Path("/proc/self/cgroup").read_text().strip().split("0::", 1)[1]).parts
    slices = [name for name in parts if name.startswith("app-t3code-agents") and
              name.endswith(".slice") and not name.endswith("-t3guard.slice")]
    return slices[-1] if slices else None


def setup():
    cargo = shutil.which("cargo") or str(HOME / ".cargo/bin/cargo")
    subprocess.run([cargo, "build", "--release", "--locked", "--target-dir", ROOT / "target"],
                   cwd=ROOT, check=True)
    SCRIPT.parent.mkdir(exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=SCRIPT.parent, delete=False) as binary:
        with (ROOT / "target/release" / SCRIPT.name).open("rb") as src:
            shutil.copyfileobj(src, binary)
        os.fchmod(binary.fileno(), 0o755)
    os.replace(binary.name, SCRIPT)
    listing = BASE / "fast-commands"
    if not listing.exists():
        write(listing, (ROOT / "fast-commands").read_text())
    if not Path("/sys/fs/cgroup/cgroup.controllers").exists():
        raise RuntimeError("requires cgroup v2")
    cfg = BASE / "config.json"
    if not cfg.exists():
        write(cfg, as_json({"mode": "auto", "high_mib": 6144, "max_mib": 6144, "swap_mib": 0,
                            "t3_home": os.getenv("T3CODE_HOME", str(HOME / ".t3"))}))
    for path in (UNIT, AUTO_UNIT, DISPATCH_UNIT, JOBS_UNIT):
        if path.exists() and not path.read_text().startswith(MARK):
            raise ValueError(f"unmanaged service at {path}")
    executable = str(SCRIPT).replace("%", "%%").replace('"', '\\"')
    parent = agent_slice()
    if parent:
        write(JOBS_UNIT, f"""{MARK}
[Unit]
Description=Hold the delegated T3 command groups

[Service]
ExecStart=/usr/bin/sleep infinity
ExitType=cgroup
Slice={parent.removesuffix(".slice")}-t3guard.slice
OOMPolicy=continue
Delegate=memory
DelegateSubgroup=anchor
Restart=always
RestartSec=2
""")
        write(DISPATCH_UNIT, f"""{MARK}
[Unit]
Description=Prepare T3 command memory groups
Wants={JOBS_UNIT.name}
After={JOBS_UNIT.name}

[Service]
ExecStart="{executable}" dispatch {JOBS_UNIT.name}
UMask=0077
Restart=on-failure
RestartSec=2

[Install]
WantedBy=default.target
""")
    write(AUTO_UNIT, f"""{MARK}
[Unit]
Description=Adjust shared T3 memory budget for %i
StopWhenUnneeded=yes
StartLimitIntervalSec=0

[Service]
ExecStart="{executable}" balance %i
Restart=on-failure
RestartSec=3
""")
    write(UNIT, f"""{MARK}
[Unit]
Description=Report T3 command memory failure %i

[Service]
Type=oneshot
ExecStart="{executable}" report %i
TimeoutStartSec=40
""")
    subprocess.run(["systemctl", "--user", "daemon-reload"], check=True)
    if parent:
        active = subprocess.run(["systemctl", "--user", "is-active", "--quiet", DISPATCH_UNIT.name])
        subprocess.run(["systemctl", "--user", "enable", "--now", DISPATCH_UNIT.name], check=True)
        if active.returncode == 0:
            print("After guarded jobs finish, run systemctl --user restart t3guard-dispatch.service "
                  "from an ordinary terminal to load the new binary.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["install", "uninstall"])
    parser.add_argument("provider", choices=PATHS)
    parser.add_argument("--hooks-file", type=Path, help="Override provider's global hook file")
    parser.add_argument("--mode", choices=["hook", "zsh", "both"],
                        help="Default to zsh for Codex and hook for others")
    parser.add_argument("--remove-shared", action="store_true",
                        help="Also remove the reporter after uninstalling the last provider")
    args = parser.parse_args()
    if args.remove_shared and args.action != "uninstall":
        parser.error("--remove-shared only applies to uninstall")
    install = args.action == "install"
    mode = args.mode or ("zsh" if args.provider == "codex" else "hook")
    if install:
        setup()
    if mode in ("hook", "both"):
        edit_hook(args.hooks_file or PATHS[args.provider], args.provider, install)
    if mode in ("zsh", "both"):
        edit_zsh(args.provider, install)
    if args.remove_shared:
        if DISPATCH_UNIT.exists() and DISPATCH_UNIT.read_text().startswith(MARK):
            subprocess.run(["systemctl", "--user", "disable", "--now", DISPATCH_UNIT.name], check=True)
            (BASE / "dispatch.sock").unlink(missing_ok=True)
        if JOBS_UNIT.exists() and JOBS_UNIT.read_text().startswith(MARK):
            subprocess.run(["systemctl", "--user", "stop", JOBS_UNIT.name], check=True)
        for path in (UNIT, AUTO_UNIT, DISPATCH_UNIT, JOBS_UNIT):
            if path.exists() and path.read_text().startswith(MARK):
                path.unlink()
        subprocess.run(["systemctl", "--user", "daemon-reload"], check=True)
    print(args.action, args.provider, mode)


if __name__ == "__main__":
    main()
