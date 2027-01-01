use crate::{AGENTS, MIB};
use anyhow::{Context, Result};
use std::{fs, io, path::Path, time::Duration};

fn field(text: &str, name: &str) -> Result<u64> {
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

pub fn has_limit(pool: &Path) -> Result<bool> {
    for dir in pool.ancestors().skip(1) {
        if number(dir, "memory.max")?.is_some() {
            return Ok(true);
        }
        if dir.ends_with(AGENTS) {
            break;
        }
    }
    Ok(false)
}

pub fn sample(pool: &Path) -> Result<(Option<u64>, Pressure)> {
    let inside = match working_set(pool) {
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            0
        }
        other => other?,
    };
    let mut pressure = Pressure::default();
    let mut bound = u64::MAX;
    for dir in pool.ancestors().skip(1) {
        let max = number(dir, "memory.max")?;
        let high = number(dir, "memory.high")?;
        let used = if max.is_some() || high.is_some() {
            working_set(dir)?
        } else {
            0
        };
        if let Some(high) = high {
            pressure.record(used, high);
        }
        if let Some(limit) = max {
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
