//! Keep the systemd service warm. Only cgroup setup and the kernel move precede the command.
use crate::{
    MIB, POOL, PROVIDERS, base, budget, config, group, notify, program, scope, valid_thread,
    valid_tool,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::FileTypeExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

// The kernel keeps this metadata exactly as long as the command cgroup.
const SOURCE: &str = "user.memorydog.source";

struct Job {
    path: PathBuf,
    events: Watch,
    source: Option<Watch>,
    provider: String,
    thread: String,
    label: String,
    executable: String,
    stall: crate::stall::Stall,
    stopped: bool,
}

struct Watch {
    file: File,
    dir: PathBuf,
    retry: bool,
}

impl Watch {
    fn open(dir: &Path) -> Result<Self> {
        Ok(Self {
            file: File::open(dir.join("cgroup.events"))?,
            dir: dir.to_owned(),
            retry: false,
        })
    }

    fn fd(&self) -> RawFd {
        // An unreadable descriptor can stay ready. Retry on the next budget tick.
        if self.retry {
            -1
        } else {
            self.file.as_raw_fd()
        }
    }

    fn empty(&mut self, ready: bool, tick: bool) -> bool {
        if !ready && !(tick && self.retry) {
            return false;
        }
        match populated(&mut self.file) {
            Ok(value) => {
                self.retry = false;
                !value
            }
            Err(err) => {
                if matches!(self.dir.try_exists(), Ok(false)) {
                    return true;
                }
                if !self.retry {
                    eprintln!(
                        "Cannot read {} events, retrying: {err:#}",
                        self.dir.display()
                    );
                }
                self.retry = true;
                false
            }
        }
    }
}

fn populated(file: &mut File) -> Result<bool> {
    file.rewind()?;
    let mut s = String::new();
    file.read_to_string(&mut s)?;
    match s.lines().find_map(|line| line.strip_prefix("populated ")) {
        Some("1") => Ok(true),
        Some("0") => Ok(false),
        _ => anyhow::bail!("invalid populated flag"),
    }
}
fn set(dir: &Path, name: &str, value: impl ToString) -> Result<()> {
    fs::write(dir.join(name), value.to_string())?;
    Ok(())
}
fn update(pool: &Path) -> Result<Option<Instant>> {
    let (target, pressure) = budget::sample(pool)?;
    let Some(target) = target else {
        // New commands use fixed scopes. Retain the last cap for existing jobs.
        return Ok(None);
    };
    scope::resize(pool, target)?;
    Ok(Some(Instant::now() + pressure.delay()))
}
pub fn request(provider: &str, id: &str, command: &str) -> Result<bool> {
    let mut stream = UnixStream::connect(base()?.join("dispatch.sock"))?;
    stream.set_read_timeout(Some(Duration::from_millis(250)))?;
    let tool = std::env::var("CODEX_TOOL_CALL_ID")
        .ok()
        .filter(|text| valid_tool(text))
        .unwrap_or_else(|| "-".into());
    writeln!(stream, "{provider} {id} {tool} {}", program(command))?;
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer)?;
    Ok(answer == "ok\n")
}

fn peer(stream: &UnixStream) -> Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred is a writable ucred and len is its exact size.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    ensure!(rc == 0 && cred.pid > 1, "missing peer credentials");
    Ok(cred.pid as u32)
}
fn register(stream: &UnixStream, pool: &Path, parent: &Path) -> Result<Job> {
    stream.set_read_timeout(Some(Duration::from_millis(100)))?;
    let pid = peer(stream)?;
    let source = group(pid)?;
    ensure!(source.parent() == Some(parent), "other T3 slice");
    let mut input = String::new();
    BufReader::new(stream.take(256)).read_line(&mut input)?;
    let mut fields = input.split_ascii_whitespace();
    let provider = fields.next().context("missing provider")?;
    let thread = fields.next().context("missing thread")?;
    let label = fields.next().unwrap_or("");
    let executable = program(fields.next().unwrap_or(""));
    ensure!(
        PROVIDERS.contains(&provider) && valid_thread(thread),
        "bad request"
    );
    let unit = source.file_name().and_then(|n| n.to_str()).unwrap_or("");
    ensure!(
        unit.starts_with("t3code-") && unit.ends_with(".scope"),
        "not a T3 scope"
    );
    let cfg = config()?;
    ensure!(cfg.mode == "auto", "fixed mode");
    let mut source_events = Watch::open(&source)?;
    ensure!(populated(&mut source_events.file)?, "empty source");
    let id = fs::read_to_string("/proc/sys/kernel/random/uuid")?;
    let job = &id.trim()[24..];
    let path = pool.join(format!("t3guard-{provider}-{thread}-{job}.scope"));
    fs::create_dir(&path)?;
    let setup = || -> Result<Watch> {
        rustix::fs::setxattr(
            &path,
            SOURCE,
            unit.as_bytes(),
            rustix::fs::XattrFlags::empty(),
        )?;
        set(&path, "memory.oom.group", 1)?;
        set(&path, "memory.swap.max", cfg.swap_mib * MIB)?;
        let mut events = Watch::open(&path)?;
        ensure!(group(pid)? == source, "peer moved");
        set(&path, "cgroup.procs", pid)?;
        ensure!(!events.empty(true, false), "peer exited");
        Ok(events)
    };
    let events = setup().inspect_err(|_| {
        let _ = fs::remove_dir(&path);
    })?;
    Ok(Job {
        stall: Default::default(),
        stopped: false,
        path,
        events,
        source: Some(source_events),
        provider: provider.into(),
        thread: thread.into(),
        label: if valid_tool(label) { label } else { job }.into(),
        executable: executable.into(),
    })
}

fn oom_killed(events: &str) -> Result<bool> {
    let count = events
        .lines()
        .find_map(|l| l.strip_prefix("oom_kill "))
        .context("missing oom_kill counter")?
        .parse::<u64>()?;
    Ok(count > 0)
}

fn finish(job: &Job) -> Result<()> {
    let events = match fs::read_to_string(job.path.join("memory.events")) {
        Err(_) if !job.path.try_exists()? => return Ok(()),
        result => result?,
    };
    let cause = if job.stopped {
        Some(("MemoryDog", "sustained memory stalls"))
    } else if oom_killed(&events)? {
        Some(("Linux", "an out-of-memory event"))
    } else {
        None
    };
    if let Some((actor, event)) = cause {
        let peak = crate::peak_detail(budget::number(&job.path, "memory.peak").ok().flatten());
        let msg = format!(
            "[Memory guard] {actor} stopped the {} {} command tree ({}) after {event}. This command shared T3's dynamic memory budget.{peak} Reduce concurrency or split the workload before retrying.",
            job.provider, job.executable, job.label
        );
        let thread = job.thread.clone();
        thread::Builder::new().spawn(move || {
            if let Err(e) = notify(&thread, &msg) {
                eprintln!("Notification failed: {e:#}")
            }
        })?;
    }
    if let Err(e) = fs::remove_dir(&job.path) {
        eprintln!("Cannot remove finished cgroup: {e}");
    }
    Ok(())
}
fn pollfd(fd: RawFd, events: i16) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

fn recover(path: &Path, parent: &Path) -> Result<Job> {
    let key = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("t3guard-")?.strip_suffix(".scope"))
        .context("unexpected job directory")?;
    let (provider, thread, label) = crate::job_key(key)?;
    let mut events = Watch::open(path)?;
    // poll only signals future changes. Check for an exit during downtime too.
    events.retry = true;
    // A crash between mkdir and setxattr leaves an empty job without metadata.
    let source = if populated(&mut events.file)? {
        recover_source(path, parent)?
    } else {
        None
    };
    Ok(Job {
        stall: Default::default(),
        stopped: false,
        path: path.into(),
        events,
        source,
        provider: provider.into(),
        thread: thread.into(),
        label: label.into(),
        executable: "shell".into(),
    })
}

fn recover_source(path: &Path, parent: &Path) -> Result<Option<Watch>> {
    let mut buf = [0; 256];
    let len = rustix::fs::getxattr(path, SOURCE, &mut buf[..])?;
    let unit = std::str::from_utf8(&buf[..len])?;
    ensure!(
        unit.starts_with("t3code-") && unit.ends_with(".scope") && !unit.contains('/'),
        "invalid source"
    );
    let source = parent.join(unit);
    match Watch::open(&source) {
        Ok(mut watch) => {
            watch.retry = true;
            Ok(Some(watch))
        }
        Err(_) if !source.try_exists()? => {
            set(path, "cgroup.kill", 1)?;
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn check_stalls(pool: &Path, jobs: &mut [Job], now: Instant) -> Result<()> {
    let cap = budget::number(pool, "memory.max")?.context("no pool limit")?;
    let used = budget::number(pool, "memory.current")?.context("no pool usage")?;
    let mut largest = None;
    for (index, job) in jobs.iter_mut().enumerate() {
        if used < cap - cap / 10 || job.stopped || job.source.is_none() {
            job.stall = Default::default();
            continue;
        }
        match job.stall.candidate(&job.path, now, cap) {
            Ok(Some(bytes)) if largest.is_none_or(|(size, _)| bytes > size) => {
                largest = Some((bytes, index));
            }
            // Missing PSI or a disappearing cgroup must never trigger a kill.
            Err(_) => job.stall = Default::default(),
            _ => {}
        }
    }
    if let Some((bytes, index)) = largest {
        let job = &mut jobs[index];
        set(&job.path, "cgroup.kill", 1)?;
        job.stopped = true;
        eprintln!(
            "Stopped {} after sustained stalls: job={bytes} pool={used} cap={cap}",
            job.path.display()
        );
        for job in jobs {
            job.stall = Default::default();
        }
    }
    Ok(())
}

pub fn serve(unit: &str) -> Result<()> {
    ensure!(
        unit.starts_with("t3guard-jobs") && unit.ends_with(".service"),
        "invalid job service"
    );
    let root = scope::control_group(unit, "org.freedesktop.systemd1.Service")?;
    let pool = root.parent().unwrap();
    ensure!(
        pool.file_name()
            .is_some_and(|n| n.to_string_lossy().ends_with(POOL)),
        "jobs service must run in the shared guard slice"
    );
    let parent = pool.parent().unwrap();
    set(&root, "cgroup.subtree_control", "+memory")?;
    let jobs_dir = root.join("jobs");
    fs::create_dir_all(&jobs_dir)?;
    set(&jobs_dir, "cgroup.subtree_control", "+memory")?;
    let address = base()?.join("dispatch.sock");
    if address
        .symlink_metadata()
        .is_ok_and(|s| s.file_type().is_socket())
    {
        ensure!(
            UnixStream::connect(&address).is_err(),
            "another dispatcher is active"
        );
        fs::remove_file(&address)?;
    }
    let listener = UnixListener::bind(&address)?;
    let mut jobs = Vec::new();
    for entry in fs::read_dir(&jobs_dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            jobs.push(recover(&entry.path(), parent)?);
        }
    }
    let mut deadline = Instant::now();
    let mut admitting = false;
    loop {
        let mut fds = vec![pollfd(listener.as_raw_fd(), libc::POLLIN)];
        for job in &jobs {
            fds.push(pollfd(job.events.fd(), libc::POLLPRI));
            fds.push(pollfd(
                job.source.as_ref().map_or(-1, Watch::fd),
                libc::POLLPRI,
            ));
        }
        let wait = if jobs.is_empty() {
            -1
        } else {
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as i32
                + 1
        };
        // SAFETY: the descriptor array stays allocated and unchanged for the entire poll.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        let tick = Instant::now() >= deadline;
        for i in (0..jobs.len()).rev() {
            let job = &mut jobs[i];
            if job.events.empty(fds[2 * i + 1].revents != 0, tick) {
                job.source = None;
                match finish(job) {
                    Ok(()) => {
                        jobs.swap_remove(i);
                    }
                    Err(err) => {
                        eprintln!("Cannot finish command, retrying: {err:#}");
                        job.events.retry = true;
                    }
                }
            } else if job
                .source
                .as_mut()
                .is_some_and(|s| s.empty(fds[2 * i + 2].revents != 0, tick))
            {
                match set(&job.path, "cgroup.kill", 1) {
                    Ok(()) => job.source = None,
                    Err(err) => {
                        eprintln!("Cannot stop orphaned command, retrying: {err:#}");
                        if let Some(source) = &mut job.source {
                            source.retry = true;
                        }
                    }
                }
            }
        }
        let incoming = fds[0].revents != 0;
        if (incoming && (jobs.is_empty() || !admitting)) || tick {
            let next = update(pool).unwrap_or_else(|err| {
                eprintln!("Budget update failed: {err:#}");
                None
            });
            admitting = next.is_some();
            if tick
                && admitting
                && !jobs.is_empty()
                && let Err(err) = check_stalls(pool, &mut jobs, Instant::now())
            {
                eprintln!("Cannot check memory stalls: {err:#}");
            }
            deadline = next.unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
        }
        if fds[0].revents != 0 {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(err) => {
                    // An exhausted file table leaves the listener continuously ready.
                    eprintln!("Cannot accept dispatch request, retrying: {err}");
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            if admitting && budget::has_limit(pool).unwrap_or(false) {
                match register(&stream, &jobs_dir, parent) {
                    Ok(job) => {
                        jobs.push(job);
                        let _ = stream.write_all(b"ok\n");
                    }
                    Err(e) => {
                        eprintln!("Using scope fallback: {e:#}");
                        let _ = stream.write_all(b"fallback\n");
                    }
                }
            } else {
                let _ = stream.write_all(b"fallback\n");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustained_stalls_stop_only_the_largest_reclaiming_job() {
        let pool = std::env::temp_dir().join(format!("guard-stall-{}", std::process::id()));
        fs::create_dir(&pool).unwrap();
        set(&pool, "memory.max", 100 * MIB).unwrap();
        let mut jobs = Vec::new();
        for (index, size) in [30, 35, 35].into_iter().enumerate() {
            let path = pool.join(format!("job-{index}"));
            fs::create_dir(&path).unwrap();
            set(&path, "memory.current", size * MIB).unwrap();
            set(&path, "cgroup.events", "populated 1").unwrap();
            jobs.push(Job {
                events: Watch::open(&path).unwrap(),
                source: Some(Watch::open(&path).unwrap()),
                path,
                stall: Default::default(),
                stopped: false,
                provider: String::new(),
                thread: String::new(),
                label: String::new(),
                executable: String::new(),
            });
        }
        let start = Instant::now();
        for step in 0..=6 {
            // A drop in pool usage breaks the streak. Job 2 never reclaims.
            set(
                &pool,
                "memory.current",
                if step == 2 { 80 * MIB } else { 100 * MIB },
            )
            .unwrap();
            for (i, job) in jobs.iter().enumerate() {
                let pages = if i == 2 { 0 } else { step };
                set(&job.path, "memory.stat", format!("pgscan_direct {pages}")).unwrap();
                set(
                    &job.path,
                    "memory.pressure",
                    format!("some total=0\nfull avg10=55.00 total={}", step * 6_000_000),
                )
                .unwrap();
            }
            check_stalls(&pool, &mut jobs, start + Duration::from_secs(step * 10)).unwrap();
            for (i, job) in jobs.iter().enumerate() {
                let stopped = step >= 5 && i == 1;
                assert_eq!(job.stopped, stopped, "step {step}, job {i}");
                assert_eq!(job.path.join("cgroup.kill").exists(), stopped);
            }
        }
        fs::remove_dir_all(pool).unwrap();
    }

    #[test]
    fn read_failure_keeps_watch_until_confirmed_empty() {
        let dir = group(std::process::id()).unwrap();
        let mut watch = Watch::open(&dir).unwrap();
        // A directory descriptor returns an I/O error on read.
        watch.file = File::open(&dir).unwrap();
        assert!(!watch.empty(true, false));
        assert_eq!(watch.fd(), -1);
        watch.file = File::open(dir.join("cgroup.events")).unwrap();
        assert!(!watch.empty(false, true));
        assert!(watch.fd() >= 0);
    }

    #[test]
    fn require_confirmed_oom_counter() {
        assert!(oom_killed("oom 1\n").is_err());
        assert!(oom_killed("oom_kill unknown\n").is_err());
        assert!(!oom_killed("oom_kill 0\n").unwrap());
        assert!(oom_killed("oom 2\noom_kill 1\n").unwrap());
        assert!(crate::peak_detail(None).is_empty());
    }

    #[test]
    fn malformed_events_are_not_empty_groups() {
        let mut file = File::open("/dev/null").unwrap();
        assert!(
            populated(&mut file).is_err(),
            "missing populated flag treated as an empty group"
        );
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use crate::AGENTS;

    #[test]
    fn unlimited_parent_does_not_turn_fixed_caps_into_one_shared_limit() {
        let base = std::env::temp_dir().join(format!(
            "memorydog-{}",
            fs::read_to_string("/proc/sys/kernel/random/uuid")
                .unwrap()
                .trim()
        ));
        let parent = base.join(AGENTS);
        let pool = parent.join("jobs");
        fs::create_dir_all(&pool).unwrap();
        for name in ["memory.max", "memory.high", "memory.swap.max"] {
            fs::write(parent.join(name), "max").unwrap();
        }
        fs::write(pool.join("memory.current"), "0").unwrap();
        fs::write(
            pool.join("memory.stat"),
            "inactive_file 0\nfile_dirty 0\nfile_writeback 0\nslab_reclaimable 0\n",
        )
        .unwrap();
        fs::write(pool.join("memory.max"), "max").unwrap();
        let result = update(&pool);
        let limit = budget::number(&pool, "memory.max").unwrap();
        fs::remove_dir_all(&base).unwrap();
        assert!(result.unwrap().is_none());
        assert_eq!(
            limit, None,
            "unbounded T3 requires per-command scope fallback"
        );
    }
}
