use crate::{AGENTS, MIB, POOL, budget, config, group, program, thread_id, valid_tool};
use anyhow::{Context, Result, ensure};
use dbus::{
    arg::{RefArg, Variant},
    blocking::{Connection, Proxy, stdintf::org_freedesktop_dbus::Properties},
};
use std::{
    env, fs,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const BUS: &str = "org.freedesktop.systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const TIMEOUT: Duration = Duration::from_secs(4);
type Props = Vec<(&'static str, Variant<Box<dyn RefArg>>)>;
fn prop(
    name: &'static str,
    value: impl RefArg + 'static,
) -> (&'static str, Variant<Box<dyn RefArg>>) {
    (name, Variant(Box::new(value)))
}
fn manager(bus: &Connection) -> Proxy<'_, &Connection> {
    bus.with_proxy(BUS, "/org/freedesktop/systemd1", TIMEOUT)
}
fn name(p: &Path) -> Result<&str> {
    p.file_name()
        .and_then(|n| n.to_str())
        .context("invalid cgroup name")
}
pub fn resize(pool: &Path, target: u64) -> Result<()> {
    if let Some(now) = budget::number(pool, "memory.max")?
        && now.abs_diff(target) < (32 * MIB).min(target / 50)
    {
        return Ok(());
    }
    let bus = Connection::new_session()?;
    let (): () = manager(&bus).method_call(
        MANAGER,
        "SetUnitProperties",
        (name(pool)?, true, vec![prop("MemoryMax", target)]),
    )?;
    Ok(())
}

pub fn control_group(unit: &str, interface: &str) -> Result<PathBuf> {
    let bus = Connection::new_session()?;
    let mgr = manager(&bus);
    let (object,): (dbus::Path<'static>,) = mgr.method_call(MANAGER, "GetUnit", (unit,))?;
    let proxy = bus.with_proxy(BUS, object, TIMEOUT);
    let path: String = proxy.get(interface, "ControlGroup")?;
    let dir = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
    ensure!(
        name(&dir)? == unit && dir.ancestors().any(|d| d.ends_with(AGENTS)),
        "unexpected control group"
    );
    Ok(dir)
}

pub fn balance(unit: &str) -> Result<()> {
    ensure!(
        unit.starts_with("app-t3code-agents-") && unit.ends_with(POOL),
        "unexpected pool"
    );
    let dir = control_group(unit, "org.freedesktop.systemd1.Slice")?;
    loop {
        let (limit, pressure) = match budget::sample(&dir) {
            Err(_) if !dir.exists() => return Ok(()),
            result => result?,
        };
        if let Some(target) = limit {
            resize(&dir, target)?;
        }
        thread::sleep(pressure.delay());
    }
}

pub fn attach(provider: &str, pid: u32, command: &str) -> Result<()> {
    let source = group(pid)?;
    if name(&source)?.starts_with("t3guard-") {
        return Ok(());
    }
    let thread = thread_id()?;
    ensure!(
        source.ancestors().any(|p| p.ends_with(AGENTS)) && name(&source)?.ends_with(".scope"),
        "expected a T3 agent scope"
    );
    if pid == std::process::id()
        && crate::dispatch::request(provider, &thread, command).unwrap_or(false)
    {
        return Ok(());
    }
    let cfg = config()?;
    let parent = source.parent().context("missing agent slice")?;
    let pool_name = format!("{}{POOL}", name(parent)?.trim_end_matches(".slice"));
    let pool = parent.join(&pool_name);
    let auto = cfg.mode == "auto" && budget::has_limit(&pool)?;
    let suffix = fs::read_to_string("/proc/sys/kernel/random/uuid")?;
    let job = &suffix.trim()[24..];
    let key = format!("{provider}-{thread}-{job}");
    let unit = format!("t3guard-{key}.scope");
    let label = env::var("CODEX_TOOL_CALL_ID")
        .ok()
        .filter(|s| valid_tool(s))
        .unwrap_or_else(|| job.to_string());
    let mut props: Props = vec![
        prop("PIDs", vec![pid]),
        prop(
            "Description",
            format!("T3 memory guard {} {label}", program(command)),
        ),
        prop(
            "Slice",
            if auto {
                pool_name.clone()
            } else {
                name(parent)?.to_owned()
            },
        ),
        prop("BindsTo", vec![name(&source)?.to_owned()]),
        prop("OnFailure", vec![format!("t3guard-report@{key}.service")]),
        prop("MemorySwapMax", cfg.swap_mib * MIB),
        prop("OOMPolicy", "kill".to_owned()),
    ];
    if auto {
        props.push(prop(
            "Wants",
            vec![format!("t3guard-auto@{pool_name}.service")],
        ));
    } else {
        props.extend([
            prop("MemoryHigh", cfg.high_mib * MIB),
            prop("MemoryMax", cfg.max_mib * MIB),
        ]);
    }
    let bus = Connection::new_session()?;
    let mgr = manager(&bus);
    let aux: Vec<(String, Props)> = Vec::new();
    let (_job,): (dbus::Path<'static>,) =
        mgr.method_call(MANAGER, "StartTransientUnit", (&unit, "fail", props, aux))?;
    // The D-Bus reply acknowledges a queued job. Wait for the kernel to move the shell.
    let target: PathBuf = if auto {
        pool.join(unit)
    } else {
        parent.join(unit)
    };
    let deadline = Instant::now() + TIMEOUT;
    let mut pause = Duration::from_micros(100);
    while group(pid)? != target {
        ensure!(Instant::now() < deadline, "timed out attaching command");
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(4));
    }
    ensure!(
        budget::number(&target, "memory.oom.group")? == Some(1),
        "group OOM disabled"
    );
    ensure!(
        budget::number(&target, "memory.swap.max")? == Some(cfg.swap_mib * MIB),
        "swap limit mismatch"
    );
    if auto {
        let limit = budget::sample(&pool)?
            .0
            .context("T3 limit disappeared during launch")?;
        resize(&pool, limit)?;
    } else {
        ensure!(
            budget::number(&target, "memory.max")? == Some(cfg.max_mib * MIB),
            "limit mismatch"
        );
    }
    Ok(())
}
