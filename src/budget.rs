use crate::{AGENTS, MIB};
use anyhow::{Context, Result};
use std::{fs, path::Path, time::Duration};

pub(crate) fn field(text: &str, name: &str) -> Result<u64> {
    text.lines()
        .find_map(|line| {
            let (key, value) = line.split_once(' ')?;
            (key == name)
                .then(|| value.split_whitespace().next()?.parse().ok())
                .flatten()
        })
        .with_context(|| format!("missing {name}"))
}

pub fn number(dir: &Path, name: &str) -> Result<Option<u64>> {
    let value = fs::read_to_string(dir.join(name))?;
    Ok(match value.trim() {
        "max" => None,
        n => Some(n.parse()?),
    })
}

fn current(dir: &Path, name: &str) -> Result<u64> {
    number(dir, name)?.context("expected a finite size")
}

fn working_set(dir: &Path) -> Result<u64> {
    let bytes = current(dir, "memory.current")?;
    let stats = fs::read_to_string(dir.join("memory.stat"))?;
    let cold = field(&stats, "inactive_file")?
        .saturating_sub(field(&stats, "file_dirty")? + field(&stats, "file_writeback")?);
    Ok(bytes.saturating_sub(cold + field(&stats, "slab_reclaimable")?))
}

#[derive(Default)]
pub struct Pressure(u64);
impl Pressure {
    fn record(&mut self, used: u64, limit: u64) {
        if let Some(percent) = used.saturating_mul(100).checked_div(limit) {
            self.0 = self.0.max(percent);
        }
    }
    pub fn delay(&self) -> Duration {
        Duration::from_millis(match self.0 {
            0..=59 => 2500,
            60..=79 => 1000,
            80..=89 => 500,
            _ => 250,
        })
    }
}

fn ceiling(dir: &Path) -> Result<Option<u64>> {
    let max = number(dir, "memory.max")?;
    let high = number(dir, "memory.high")?;
    Ok(max.into_iter().chain(high).min())
}

pub fn has_limit(pool: &Path) -> Result<bool> {
    for dir in pool.ancestors().skip(1) {
        if ceiling(dir)?.is_some() {
            return Ok(true);
        }
        if dir.ends_with(AGENTS) {
            break;
        }
    }
    Ok(false)
}

pub fn sample(pool: &Path) -> Result<(Option<u64>, Pressure)> {
    let inside = working_set(pool)?;
    let mut pressure = Pressure::default();
    let mut bound = u64::MAX;
    for dir in pool.ancestors().skip(1) {
        if let Some(limit) = ceiling(dir)? {
            let used = working_set(dir)?;
            pressure.record(used, limit);
            let reserve = (limit / 20).min(512 * MIB);
            bound = bound.min(
                limit
                    .saturating_sub(used.saturating_sub(inside))
                    .saturating_sub(reserve),
            );
        }
        if let Some(swap) = number(dir, "memory.swap.max")? {
            pressure.record(current(dir, "memory.swap.current")?, swap);
        }
        if dir.ends_with(AGENTS) {
            break;
        }
    }
    let info = fs::read_to_string("/proc/meminfo")?;
    let total = field(&info, "MemTotal:")? * 1024;
    let avail = field(&info, "MemAvailable:")? * 1024;
    let swap = field(&info, "SwapTotal:")?;
    pressure.record(total.saturating_sub(avail), total);
    pressure.record(swap.saturating_sub(field(&info, "SwapFree:")?), swap);
    if bound == u64::MAX {
        return Ok((None, pressure));
    }
    bound = bound.min((avail + inside).saturating_sub(total / 20));
    let target = (bound / MIB).max(16) * MIB;
    pressure.record(inside, target);
    Ok((Some(target), pressure))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn auto_budget_stays_below_throttle_and_hard_limits() {
        let base = std::env::temp_dir().join(format!("guard-budget-{}", std::process::id()));
        let parent = base.join(AGENTS);
        let pool = parent.join("pool");
        fs::create_dir_all(&pool).unwrap();
        for (dir, mib) in [(&pool, 128), (&parent, 144)] {
            fs::write(dir.join("memory.current"), (mib * MIB).to_string()).unwrap();
            fs::write(
                dir.join("memory.stat"),
                "inactive_file 0\nfile_dirty 0\nfile_writeback 0\nslab_reclaimable 0\n",
            )
            .unwrap();
        }
        fs::write(parent.join("memory.swap.max"), "max").unwrap();
        for (high, max) in [("160", "256"), ("160", "max"), ("256", "160")] {
            for (name, value) in [("memory.high", high), ("memory.max", max)] {
                let bytes = value
                    .parse::<u64>()
                    .map_or("max".into(), |n| (n * MIB).to_string());
                fs::write(parent.join(name), bytes).unwrap();
            }
            assert!(has_limit(&pool).unwrap());
            let target = sample(&pool).unwrap().0.unwrap() / MIB;
            assert!(
                target <= 136,
                "allowed {target} MiB with 16 MiB outside and 160 MiB ceiling"
            );
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn pressure_uses_tightest_resource() {
        let mut p = Pressure::default();
        for (used, limit, ms) in [
            (0, 0, 2500),
            (59, 100, 2500),
            (60, 100, 1000),
            (8, 10, 500),
            (90, 100, 250),
            (10, 100, 250),
        ] {
            p.record(used, limit);
            assert_eq!(p.delay().as_millis(), ms);
        }
    }
}
