mod budget;
mod dispatch;
mod hooks;
mod scope;
mod stall;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    env, fs,
    io::Write,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
};

const MIB: u64 = 1024 * 1024;
const AGENTS: &str = "app-t3code-agents.slice";
const POOL: &str = "-t3guard.slice";
const PROVIDERS: [&str; 4] = ["codex", "claude", "cursor", "antigravity"];
const PROGRAMS: &str = "cargo make ninja cmake clang gcc g++ python python3 pytest node npm npx pnpm yarn bun deno java gradle gradlew go rustc git docker bash sh zsh dotnet pip uv ffmpeg";

#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    mode: String,
    high_mib: u64,
    max_mib: u64,
    swap_mib: u64,
    t3_home: PathBuf,
}
fn base() -> Result<PathBuf> {
    Ok(PathBuf::from(env::var("HOME")?).join(".config/t3-memory-guard"))
}
fn config() -> Result<Config> {
    let c: Config = serde_json::from_slice(&fs::read(base()?.join("config.json"))?)?;
    ensure!(
        matches!(c.mode.as_str(), "" | "fixed" | "auto"),
        "invalid mode"
    );
    ensure!(
        c.high_mib > 0 && c.high_mib <= c.max_mib && c.max_mib.max(c.swap_mib) <= u64::MAX / MIB,
        "invalid limits"
    );
    Ok(c)
}
fn group(pid: u32) -> Result<PathBuf> {
    let raw = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    let path = raw
        .lines()
        .find_map(|s| s.strip_prefix("0::/"))
        .context("expected cgroup v2")?;
    Ok(Path::new("/sys/fs/cgroup").join(path))
}
fn valid_thread(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit() && !b.is_ascii_uppercase()
            }
        })
}
fn thread_id() -> Result<String> {
    let id = env::var("T3CODE_THREAD_ID")?;
    ensure!(valid_thread(&id), "invalid T3 thread ID");
    Ok(id)
}
fn valid_tool(s: &str) -> bool {
    ["call-", "call_", "exec-", "exec_"]
        .iter()
        .any(|p| s.starts_with(p))
        && (6..=101).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
fn program(cmd: &str) -> &str {
    cmd.split_whitespace()
        .next()
        .and_then(|s| s.rsplit('/').next())
        .filter(|name| PROGRAMS.split_whitespace().any(|p| p == *name))
        .unwrap_or("shell")
}

fn job_key(key: &str) -> Result<(&str, &str, &str)> {
    let (provider, rest) = key.split_once('-').context("invalid job")?;
    let (thread, job) = rest.rsplit_once('-').context("invalid job")?;
    ensure!(
        PROVIDERS.contains(&provider)
            && valid_thread(thread)
            && job.len() == 12
            && job.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid job"
    );
    Ok((provider, thread, job))
}

fn report(key: &str) -> Result<()> {
    let (provider, thread, job) = job_key(key)?;
    let unit = format!("t3guard-{key}.scope");
    let output = Command::new("systemctl")
        .args([
            "--user",
            "show",
            &unit,
            "-p",
            "Result,MemoryMax,MemoryPeak,Description,Slice",
        ])
        .output()?;
    ensure!(output.status.success(), "cannot inspect failed scope");
    let raw = String::from_utf8(output.stdout)?;
    let info: HashMap<_, _> = raw.lines().filter_map(|s| s.split_once('=')).collect();
    if info.get("Result") != Some(&"oom-kill") {
        return Ok(());
    }
    let mut words = info
        .get("Description")
        .context("missing description")?
        .split_whitespace()
        .rev();
    let label = words.next().filter(|s| valid_tool(s)).unwrap_or(job);
    let name = program(words.next().unwrap_or(""));
    let detail = if info.get("Slice").is_some_and(|s| s.ends_with(POOL)) {
        "This command shared T3's dynamic memory budget.".to_owned()
    } else {
        format!(
            "Command limit {} MiB.",
            info.get("MemoryMax")
                .context("missing limit")?
                .parse::<u64>()?
                / MIB
        )
    };
    let peak = peak_detail(info.get("MemoryPeak").and_then(|s| s.parse().ok()));
    let message = format!(
        "[Memory guard] Linux stopped the {provider} {name} command tree ({label}) after an out-of-memory event. {detail}{peak} Reduce concurrency or split the workload before retrying."
    );
    notify(thread, &message)?;
    let _ = Command::new("systemctl")
        .args(["--user", "reset-failed", &unit])
        .status();
    Ok(())
}

fn peak_detail(bytes: Option<u64>) -> String {
    bytes
        .filter(|n| (MIB..(1 << 63)).contains(n))
        .map(|n| format!(" Peak {} MiB.", n / MIB))
        .unwrap_or_default()
}

fn notify(thread: &str, message: &str) -> Result<()> {
    println!("{message}");
    let home = config()?.t3_home;
    let runtime = home.join("runtime");
    let state: Value = serde_json::from_slice(&fs::read(runtime.join("service-state.json"))?)?;
    let version = state["activeVersion"]
        .as_str()
        .context("missing T3 version")?;
    ensure!(
        version.starts_with(|c: char| c.is_ascii_alphanumeric())
            && version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".+_-".contains(c)),
        "invalid runtime version"
    );
    let cli = runtime.join("versions").join(version).join("t3");
    let mut child = Command::new(cli)
        .args(["thread", "send", "--base-dir"])
        .arg(home)
        .args([thread, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    child
        .stdin
        .take()
        .context("missing stdin")?
        .write_all(message.as_bytes())?;
    ensure!(child.wait()?.success(), "notification failed");
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("Memory guard failed: {e:#}");
        process::exit(125);
    }
}
fn run() -> Result<()> {
    let mut args = env::args().skip(1);
    let mode = args.next().context("missing operation")?;
    let arg = args.next().context("missing argument")?;
    if mode == "dispatch" {
        return dispatch::serve(&arg);
    }
    if mode == "balance" {
        return scope::balance(&arg);
    }
    if mode == "report" {
        return report(&arg);
    }
    ensure!(PROVIDERS.contains(&arg.as_str()), "unknown provider");
    // SAFETY: getppid has no arguments or memory preconditions.
    let parent = unsafe { libc::getppid() } as u32;
    match mode.as_str() {
        "hook" => hooks::hook(&arg),
        "enter" => {
            ensure!(
                fs::read_to_string(format!("/proc/{parent}/comm"))?.trim() == "zsh",
                "expected zsh parent"
            );
            let cmdline = fs::read(format!("/proc/{parent}/cmdline"))?;
            let mut fields = cmdline.split(|b| *b == 0);
            fields.find(|a| *a == b"-c");
            let cmd = String::from_utf8_lossy(fields.next().unwrap_or_default());
            scope::attach(&arg, parent, &cmd)
        }
        "run" => {
            let cmd = args.next().context("missing command")?;
            scope::attach(&arg, process::id(), &cmd)?;
            let shell = fs::read_link(format!("/proc/{parent}/exe"))
                .ok()
                .filter(|p| {
                    matches!(
                        p.file_name().and_then(|s| s.to_str()),
                        Some("bash" | "zsh" | "sh" | "dash")
                    )
                })
                .unwrap_or_else(|| {
                    env::var_os("SHELL")
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("/bin/sh"))
                });
            Err(Command::new(shell).args(["-c", &cmd]).exec().into())
        }
        _ => bail!("unknown operation"),
    }
}
