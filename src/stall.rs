//! Stop a large, continuously stalled job even when reclaim prevents a kernel OOM.
use crate::budget::{field, number};
use anyhow::{Context, Result};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    full_us: u64,
    scanned: u64,
}

impl Sample {
    fn read(dir: &Path, at: Instant) -> Result<Self> {
        let psi = fs::read_to_string(dir.join("memory.pressure"))?;
        let full_us = psi
            .lines()
            .find_map(|line| {
                line.strip_prefix("full ")?
                    .split_whitespace()
                    .find_map(|part| part.strip_prefix("total="))
            })
            .context("missing full memory pressure")?
            .parse()?;
        let scanned = field(
            &fs::read_to_string(dir.join("memory.stat"))?,
            "pgscan_direct",
        )?;
        Ok(Self {
            at,
            full_us,
            scanned,
        })
    }
}

#[derive(Default)]
pub struct Stall {
    previous: Option<Sample>,
    severe: bool,
}

impl Stall {
    // Return the size of a candidate only after two consecutive severe windows.
    pub fn candidate(&mut self, dir: &Path, now: Instant, cap: u64) -> Result<Option<u64>> {
        if self
            .previous
            .as_ref()
            .is_some_and(|s| now.duration_since(s.at) < WINDOW)
        {
            return Ok(None);
        }
        let bytes = number(dir, "memory.current")?.context("missing job usage")?;
        if bytes < cap / 4 {
            *self = Self::default();
            return Ok(None);
        }
        let current = Sample::read(dir, now)?;
        let Some(prev) = self.previous.replace(current) else {
            return Ok(None);
        };
        let elapsed = now.duration_since(prev.at);
        let stalled = current.full_us.saturating_sub(prev.full_us);
        let severe = elapsed <= WINDOW * 2
            && current.scanned > prev.scanned
            && u128::from(stalled) * 2 >= elapsed.as_micros();
        let stop = self.severe && severe;
        self.severe = severe;
        if severe {
            eprintln!(
                "Memory stall {} usage={bytes} cap={cap} full_us={stalled} elapsed_us={} scanned={} sustained={stop}",
                dir.display(),
                elapsed.as_micros(),
                current.scanned - prev.scanned
            );
        }
        Ok(stop.then_some(bytes))
    }
}
