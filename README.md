# memorydog

Memorydog protects local T3 Code agents from runaway Linux shell commands.

The Rust service sleeps until a protected command arrives. The Codex zsh
integration sends a local socket request and waits for the kernel to place the
shell in a memory group. The workload then runs independently of the monitor.
Linux can schedule them on separate cores. Socket and fallback commands share
one Linux memory ceiling. The monitor and reporter run outside that ceiling.

Auto mode shares one pool among commands in the same T3 slice. A kernel
out-of-memory kill stops the selected command and its descendants. The agent
stays in its original scope. The guard sends the originating thread a job ID
and memory details without command arguments. T3 queues the message if the
thread is busy. An idle thread can start a new turn.

## Install for a provider

Install from a local T3 agent on a Linux host with cgroup v2 and systemd 255.
The installer needs Python 3, Cargo with Rust 2024 edition support, and a C
compiler for the bundled D-Bus library. It builds the locked release binary
at `bin/t3-memory-guard`. The runtime uses Rust. Keep this directory in place.

Installation inside T3 enables `t3guard-dispatch.service` at user login.
A separate `t3guard-jobs.service` keeps a delegated cgroup in the current
agent slice using a single sleeping process. Restarting the dispatcher
preserves running commands. It recovers the source scope from a cgroup
extended attribute and uses the job ID for recovered notifications.
Fixed mode, other slices, and missing socket or extended attribute support
use a slower per-command systemd scope.

After upgrading, run `systemctl --user restart t3guard-dispatch.service`
from an ordinary terminal after all guarded tasks finish. Older dispatchers
and the jobs service can terminate their workloads when stopped.

Run the command for each provider you want to enable.

| Provider | Command | Default integration |
| --- | --- | --- |
| Codex | `./install.py install codex` | Noninteractive T3 zsh commands in `~/.zshenv` |
| Claude Code | `./install.py install claude` | Bash hook in `~/.claude/settings.json` |
| Cursor | `./install.py install cursor` | Shell hook in `~/.cursor/hooks.json` |
| Google Antigravity | `./install.py install antigravity` | run_command hook in `~/.gemini/config/hooks.json` |

Only Codex has runtime test coverage. For a provider with an isolated profile,
pass `--hooks-file /absolute/path/to/file.json` with the path that profile loads.
Start a new session after a hook change. Review hooks in the provider if prompted.

Use `--mode hook` for a Codex session that uses another shell. Review the hook
with `/hooks` in Codex. Use `--mode both` to add the zsh fallback to a hook.
A nested command inherits its existing guard. A hook runs the command in a new
shell, so changes to shell variables or the working directory can be local to that command.

## Exclude small commands

Edit `~/.config/t3-memory-guard/fast-commands`. Use one command name per line.
Changes apply at the next launch. An empty file disables exclusions.
The Codex zsh integration checks the list before contacting the service.
Native provider hooks run the binary to check exclusions.

Simple invocations such as `cd ..`, `ls -la`, `cat README.md`, `grep foo file`,
`rg foo`, and `find . -type f` bypass the guard. Pipelines, command
substitutions, chains, glob patterns, `find -exec`, and `rg --pre` keep the
guard. The check is conservative about punctuation and quoting.

Exclusions match names, so a custom program with the same name can bypass
protection. Excluded jobs still count toward the T3 limit. They get no
separate memory group or kill notification. Remove a name to protect it, or
prefix one invocation with `command`, as in `command rg foo`.

## Change the limits

Edit `~/.config/t3-memory-guard/config.json`. New commands read the file at launch.
Set `mode` to `auto` for a shared budget or `fixed` for a per-command cap.
Older configurations without `mode` keep fixed limits.

| Key | Default | Meaning |
| --- | ---: | --- |
| `mode` | `auto` | Share available memory among guarded commands in the same T3 slice |
| `max_mib` | 6144 | Fixed cap when using fixed mode or when both T3 RAM thresholds are unlimited |
| `high_mib` | 6144 | Fixed mode reclaim threshold. Keep this positive and at most `max_mib`. |
| `swap_mib` | 0 | Additional swap allowance per command in either mode |
| `t3_home` | T3 data directory | The reporter uses the active runtime listed in `runtime/service-state.json`. |

Auto mode uses the lower finite value of `memory.high` (throttling) and
`memory.max` (hard limit) at each level from the T3 agents slice down to
the parent of the pool. This leaves room for the agent before reclaim
starts slowing down the entire slice. It subtracts estimated active memory outside
the pool and reserves 5% of each limit, up to 512 MiB. It discounts clean
inactive file pages and reclaimable kernel caches. It also checks host
`MemAvailable` and leaves 5% of physical RAM for the host. Swap adds no RAM
to this calculation.

The controller sleeps indefinitely with no active jobs. During a job it
uses the highest usage percentage across the pool, T3 RAM limits and
throttle threshold, host RAM, and available finite swap limits.

| Usage | Time between checks |
| --- | --- |
| Below 60% | 2.5 seconds |
| 60% to below 80% | 1 second |
| 80% to below 90% | 500 milliseconds |
| 90% or more | 250 milliseconds |

Kernel limits remain active between checks. The controller ignores changes
below 2% of the target or 32 MiB, whichever is smaller.
The pool has a 16 MiB minimum for shell startup. T3's own hard limit and
throttling threshold always apply. A sudden allocation can reach an ancestor
limit before the controller responds.

One command can use all free space in the pool. When the pool runs out of
memory, Linux selects a victim. Its command group stops, which can include
a running job when outside demand shrinks the budget.

### Sustained memory stalls

The dispatcher also checks for commands stuck reclaiming memory even when
Linux never triggers an OOM. While the pool stays at least 90% full, it
checks jobs using at least a quarter of the pool limit. A job qualifies if
all its active tasks spend at least half the time stalled on memory
(Linux PSI `full`) and direct reclaim scans pages in each of two consecutive
10-second windows. The dispatcher stops the largest qualifying command tree,
resets the timers and reports the stall to the originating thread.

The journal records usage, the cap, stall duration and pages scanned for
each severe window. Missing pressure data disables stall detection for
that job. Fixed and fallback scopes retain kernel enforcement only.
Auto fallback scopes share the same throttle-aware pool limit.

## Check protection

Run these commands from the agent shell.

```sh
group=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)
echo "$group"
cat "$group/memory.max" "$group/memory.swap.max" "$group/memory.oom.group"
while [[ $group != *-t3guard.slice && $group != / ]]; do group=$(dirname "$group"); done
if [[ $group != / ]]; then cat "$group/memory.max"; fi
```

In auto mode the command scope shows `max`, `0`, and `1` by default. The
last line shows the shared byte limit in the guard slice.
In fixed mode the command scope shows `6442450944`, `0`, and `1` by default.

Run `/usr/bin/python3 -B test_codex.py` after installation to test both modes.
The tests adjust a temporary child slice, trigger real memory stalls and out-of-memory kills,
and send the notifications to a recording CLI.

The guard requires a local T3 agent scope and a UUID in `T3CODE_THREAD_ID`.
The zsh fallback warns and lets the command run if setup fails. The hook
wrapper exits with status 125 on setup failure. Commands that skip both
integrations, remote workers, external daemons, and processes that move to
another cgroup can escape the limit. The agent's own memory remains subject
to T3's aggregate limit. T3 can account for the new scopes separately.

## Check delivery failures

Run `journalctl --user -u t3guard-dispatch.service -u 't3guard-report@*' --since today`
to see reports and delivery errors. Check the thread before
retrying a message to avoid duplicate turns.

## Uninstall

Use an ordinary terminal after all jobs finish. Use the same provider and options as installation. For example,
`./install.py uninstall codex` removes the Codex zsh block.
Add `--remove-shared` when removing the last provider after guarded jobs finish.
This removes the controller and reporting services and keeps your limits file.
