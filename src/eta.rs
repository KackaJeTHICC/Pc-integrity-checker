//! How long a run takes. Before a check starts it is a guess from its settings
//! and the hardware, corrected by how long that check took on this PC last
//! time. While it runs, its own speed counts more and more.

use crate::model::Options;
use crate::platform::{self, Drive};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// Checks whose progress goes up evenly, so it can be trusted for timing.
const EVEN: [&str; 9] = ["cpu-load", "cpu-cores", "ram-test", "gpu-load", "gpu-memory", "combined-load", "drive-write", "drive-surface", "volumes"];

/// Real time divided by the guess, for each check, from earlier runs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Times(BTreeMap<String, f64>);

pub fn path() -> PathBuf {
    platform::data_dir().join("times.json")
}

impl Times {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::util::replace_file(path, &serde_json::to_vec(self)?)
    }

    /// Takes in how long a check took. Half of the old value stays, because one
    /// run on a busy PC should not spoil the next guess.
    pub fn learn(&mut self, id: &str, guess: f64, real: f64) {
        let now = (real.max(0.2) / guess.max(0.2)).clamp(0.05, 20.0);
        let f = self.0.entry(id.into()).or_insert(now);
        *f = (*f + now) / 2.0;
    }

    fn factor(&self, id: &str) -> f64 {
        self.0.get(id).copied().filter(|f| f.is_finite()).unwrap_or(1.0)
    }
}

/// What the guesses need to know about this PC.
#[derive(Clone, Debug, Default)]
pub struct Machine {
    pub drives: Vec<Drive>,
    pub cores: usize,
    pub free_ram: u64,
    pub times: Times,
}

impl Machine {
    pub fn read(times: Times) -> Self {
        Machine { drives: platform::drives(), cores: platform::cpus().iter().map(|c| c.core).collect::<HashSet<_>>().len(), free_ram: platform::memory().available, times }
    }

    /// Seconds a check should take here, going by its settings alone.
    pub fn guess(&self, id: &str, o: &Options) -> f64 {
        let drives = || self.drives.iter().filter(|d| !o.skip_drives.contains(&d.path));
        // Average over the whole drive. Big hard drives pack more per turn.
        let rate = |d: &Drive| match (d.bus.as_str(), d.rotational) {
            ("NVMe", _) => 2.5e9,
            (_, true) if d.size >= 8_000_000_000_000 => 1.9e8,
            (_, true) => 1.4e8,
            ("USB", _) => 1.5e8,
            _ => 4.5e8,
        };
        2.0 + match id {
            "cpu-load" => o.cpu_seconds as f64,
            "cpu-cores" => o.cpu_core_seconds as f64 * self.cores as f64,
            "gpu-load" => o.gpu_seconds as f64,
            "gpu-memory" => o.gpu_seconds as f64 + 10.0,
            "combined-load" => o.combined_seconds as f64,
            "ram-test" => o.ram_passes as f64 * (self.free_ram as f64 * o.ram_percent as f64 / 100.0 * 30.0 / 12e9 + o.ram_fade_seconds as f64 * 2.0),
            // All drives are read at the same time, so the slowest one counts.
            "drive-surface" => drives().map(|d| d.size as f64 * o.surface_percent as f64 / 100.0 / rate(d)).fold(0.0, f64::max),
            "drive-write" => drives().map(|d| (o.write_test_gb << 30) as f64 * 2.5 / rate(d)).sum(),
            "drive-speed" => 5.0 * drives().count() as f64,
            "system-files" => 600.0,
            "updates" | "drivers" | "volumes" => 40.0,
            "network" | "apps" => 10.0,
            _ => 0.0,
        }
    }

    /// The same, corrected by earlier runs on this PC.
    pub fn expect(&self, id: &str, o: &Options) -> f64 {
        self.guess(id, o) * self.times.factor(id)
    }
}

/// Seconds left in the check that runs now.
///
/// `own` is what the check itself says, `fraction` its progress.
pub fn current(id: &str, expected: f64, fraction: f64, elapsed: f64, own: Option<f64>) -> f64 {
    if let Some(own) = own {
        return own;
    }
    // A check that takes longer than expected is probably close to its end, but
    // the later it is, the longer it may still take.
    let guess = (expected - elapsed).max(elapsed * 0.1).max(1.0);
    if !EVEN.contains(&id) || fraction < 0.005 {
        return guess;
    }
    let measured = elapsed / fraction * (1.0 - fraction);
    let trust = (fraction * 5.0).max(elapsed / 120.0).min(1.0);
    measured * trust + guess * (1.0 - trust)
}

/// A drive being read. Hard drives get slower towards the end, down to about
/// half, because the inner tracks hold less.
pub struct Reading {
    rotational: bool,
    /// Share that was already read when this run began.
    from: f64,
    /// Seconds and share of the last looks, about a minute apart.
    looks: Vec<(f64, f64)>,
}

impl Reading {
    pub fn new(rotational: bool, from: f64) -> Self {
        Reading { rotational, from, looks: vec![(0.0, from)] }
    }

    /// Time to get from one share to another, in units of the speed at the start.
    fn way(&self, from: f64, to: f64) -> f64 {
        if self.rotational { 2.0 * ((1.0 - from / 2.0) / (1.0 - to / 2.0)).ln() } else { to - from }
    }

    /// Seconds left at `share`, `elapsed` seconds into this run.
    pub fn left(&mut self, elapsed: f64, share: f64) -> Option<f64> {
        if elapsed < 2.0 || share <= self.from {
            return None;
        }
        let rest = self.way(share, 1.0);
        let average = elapsed / self.way(self.from, share).max(1e-12) * rest;
        // The last one or two minutes show what the drive does right now, for
        // example while a game loads from it.
        if elapsed - self.looks[self.looks.len() - 1].0 >= 60.0 {
            self.looks.push((elapsed, share));
            let extra = self.looks.len().saturating_sub(3);
            self.looks.drain(..extra);
        }
        let (at, was) = self.looks[self.looks.len().saturating_sub(2)];
        let lately = if elapsed - at > 20.0 && share > was { (elapsed - at) / self.way(was, share).max(1e-12) * rest } else { average };
        Some((average + lately) / 2.0)
    }
}

/// Words for a time that is only roughly known, so it does not flicker.
pub fn roughly(seconds: f64) -> String {
    let m = (seconds / 60.0).max(0.0);
    match m {
        m if m < 0.75 => "less than a minute".into(),
        m if m < 1.5 => "about a minute".into(),
        m if m < 59.5 => format!("about {:.0} min", m),
        m if m < 600.0 => {
            let five = (m / 5.0).round() as u64 * 5;
            if five.is_multiple_of(60) { format!("about {} h", five / 60) } else { format!("about {} h {} min", five / 60, five % 60) }
        }
        m => format!("about {:.0} h", m / 60.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guesses_follow_the_settings_and_learn_from_real_runs() {
        let drive = |size, rotational| Drive { size, rotational, bus: "SATA".into(), ..Default::default() };
        let mut m = Machine { drives: vec![drive(16_000_000_000_000, true), drive(1_000_000_000_000, false)], cores: 8, free_ram: 32 << 30, times: Times::default() };
        let hours = m.guess("drive-surface", &Options::deep()) / 3600.0;
        assert!((20.0..28.0).contains(&hours), "{hours}");
        assert!(m.guess("drive-surface", &Options::quick()) < 1800.0);
        assert_eq!(m.expect("cpu-load", &Options::quick()), 62.0);
        m.times.learn("cpu-load", 62.0, 124.0);
        assert_eq!(m.expect("cpu-load", &Options::quick()), 124.0);
        m.times.learn("cpu-load", 62.0, 62.0);
        assert_eq!(m.expect("cpu-load", &Options::quick()), 93.0);
    }

    #[test]
    fn a_running_check_is_judged_by_its_own_speed() {
        // Twice as slow as expected, which shows after a while.
        assert_eq!(current("cpu-load", 100.0, 0.5, 100.0, None), 100.0);
        assert_eq!(current("cpu-load", 100.0, 0.0, 10.0, None), 90.0);
        // Its progress says nothing about time, so the guess stands.
        assert_eq!(current("system-files", 600.0, 0.5, 60.0, None), 540.0);
        assert!(current("system-files", 600.0, 0.5, 900.0, None) >= 60.0);
        assert_eq!(current("drive-surface", 5.0, 0.5, 5.0, Some(77.0)), 77.0);
    }

    #[test]
    fn hard_drives_get_slower_towards_the_end() {
        let mut even = Reading::new(false, 0.0);
        assert!((even.left(10.0, 0.1).unwrap() - 90.0).abs() < 0.01);
        assert!(even.left(1.0, 0.1).is_none());
        // Play a whole drive and compare with the truth all along.
        let (mut r, whole) = (Reading::new(true, 0.0), 80_000.0);
        let total = 2.0 * 2f64.ln();
        for t in (60..79_000).step_by(60) {
            let share = 2.0 * (1.0 - (-(t as f64) / whole * total / 2.0).exp());
            let left = r.left(t as f64, share).unwrap();
            assert!((left - (whole - t as f64)).abs() < whole * 0.01, "at {t}: {left}");
        }
        // Now something else keeps the drive busy.
        let mut r = Reading::new(false, 0.0);
        for m in 1..=100 {
            r.left(m as f64 * 60.0, m as f64 / 1000.0);
        }
        let before = r.left(6000.0, 0.1).unwrap();
        for m in 1..=5 {
            r.left(6000.0 + m as f64 * 60.0, 0.1 + m as f64 / 10_000.0);
        }
        assert!(r.left(6310.0, 0.1005).unwrap() > before * 1.5);
    }

    #[test]
    fn rough_times_read_well() {
        assert_eq!([20.0, 70.0, 600.0, 3600.0, 12_000.0, 90_000.0].map(roughly), ["less than a minute", "about a minute", "about 10 min", "about 1 h", "about 3 h 20 min", "about 25 h"]);
    }
}
