//! Remembers what each drive reported about itself, so the next check can tell
//! an old scar from damage that is still growing.

use crate::model::{Outcome, Status};
use crate::platform::Drive;
use crate::platform::smart::Health;
use crate::util::bytes;
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

/// Readings kept for each drive. The first one always stays.
const KEEP: usize = 60;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reading {
    pub when: DateTime<Local>,
    pub health: Health,
}

#[derive(Default, Serialize, Deserialize)]
pub struct History(BTreeMap<String, Vec<Reading>>);

pub fn path() -> PathBuf {
    crate::platform::data_dir().join("drive-history.json")
}

fn key(d: &Drive) -> String {
    format!("{}|{}|{}", d.model, d.serial, d.size)
}

impl History {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(tmp, path)
    }

    /// Compares `now` with the last reading, then adds it. Drives without a
    /// serial number can't be told apart, so they are left out.
    pub fn compare(&mut self, d: &Drive, now: &Health, when: DateTime<Local>, out: &mut Outcome) {
        if d.serial.is_empty() {
            return;
        }
        let list = self.0.entry(key(d)).or_default();
        if let (Some(first), Some(last)) = (list.first(), list.last()) {
            judge(&d.label(), first, last, now, when, out);
        }
        list.push(Reading { when, health: now.clone() });
        if list.len() > KEEP {
            list.remove(1);
        }
    }
}

fn judge(name: &str, first: &Reading, last: &Reading, now: &Health, when: DateTime<Local>, out: &mut Outcome) {
    let since = last.when.format("%Y-%m-%d");
    let old = &last.health;
    let counters = [
        ("replaced sectors", old.reallocated, now.reallocated),
        ("unreadable sectors", old.pending, now.pending),
        ("uncorrectable sectors", old.uncorrectable, now.uncorrectable),
        ("media errors", old.media_errors, now.media_errors),
        ("transfer errors on the cable", old.cable_errors, now.cable_errors),
    ];
    for (what, a, b) in counters {
        let (Some(a), Some(b)) = (a, b) else { continue };
        if b <= a {
            continue;
        }
        let cable = what.contains("cable");
        out.advise(
            if cable { Status::Warn } else { Status::Fail },
            format!("{name}: {what} grew from {a} to {b} since {since}"),
            "Compared with the last check on this PC.",
            if cable { "Replace the SATA cable or use another port." } else { "The drive is getting worse. Back it up now and replace it." },
        );
    }
    let days = (when - first.when).num_days();
    if days >= 1 {
        let mut parts = vec![];
        if let (Some(a), Some(b)) = (first.health.written, now.written)
            && b >= a
        {
            parts.push(format!("{} written", bytes(b - a)));
        }
        if let (Some(a), Some(b)) = (first.health.worn_percent, now.worn_percent)
            && b >= a
        {
            parts.push(format!("wear went from {a}% to {b}%"));
            // One percent is the smallest step, so wait for a few of them.
            if b >= a + 3 && b < 100 {
                let left = (100 - b) as i64 * days / (b - a) as i64;
                parts.push(format!("at this pace its rated write life lasts another {} months", left / 30));
                if left < 365 {
                    out.add(Status::Warn, format!("{name} wears out fast"), "At the current pace it passes its rated write life within a year. Find out which program writes so much.");
                }
            }
        }
        if !parts.is_empty() {
            out.fact(format!("{name} since {}", first.when.format("%Y-%m-%d")), parts.join(", "));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn drive() -> Drive {
        Drive {
            path: "x".into(),
            model: "SSD".into(),
            serial: "S1".into(),
            firmware: String::new(),
            bus: "NVMe".into(),
            size: 1 << 40,
            sector: 512,
            rotational: false,
            removable: false,
        }
    }

    #[test]
    fn growth_since_the_last_check_is_a_failure_but_old_damage_is_not() {
        let now = Local::now();
        let mut h = History::default();
        let mut check = |errors, day| {
            let mut out = Outcome::default();
            h.compare(&drive(), &Health { media_errors: Some(errors), ..Default::default() }, now + Duration::days(day), &mut out);
            out
        };
        assert!(check(7, 0).findings.is_empty(), "nothing to compare with yet");
        assert!(check(7, 10).findings.is_empty());
        let out = check(9, 20);
        assert_eq!(out.worst(), Status::Fail);
        assert!(out.findings[0].title.contains("from 7 to 9"));
    }

    #[test]
    fn fast_wear_is_projected() {
        let now = Local::now();
        let mut h = History::default();
        let worn = |p| Health { worn_percent: Some(p), written: Some(p << 40), ..Default::default() };
        let mut out = Outcome::default();
        h.compare(&drive(), &worn(50), now, &mut out);
        h.compare(&drive(), &worn(60), now + Duration::days(30), &mut out);
        // 10% a month, 40% left: four months.
        assert_eq!(out.worst(), Status::Warn);
        assert!(out.facts[0].1.contains("another 4 months"), "{:?}", out.facts);
    }

    #[test]
    fn survives_disk_and_keeps_the_first_reading() {
        let path = std::env::temp_dir().join(format!("pcic-h-{}.json", std::process::id()));
        let start = Local::now();
        let mut h = History::default();
        for n in 0..KEEP as i64 + 20 {
            h.compare(&drive(), &Health { power_on_hours: Some(n as u64), ..Default::default() }, start + Duration::hours(n), &mut Outcome::default());
        }
        h.save(&path).unwrap();
        let back = History::load(&path);
        std::fs::remove_file(&path).unwrap();
        let list = &back.0[&key(&drive())];
        assert_eq!(list.len(), KEEP);
        assert_eq!(list[0].health.power_on_hours, Some(0));
        assert_eq!(list[KEEP - 1].health.power_on_hours, Some(KEEP as u64 + 19));
    }

    #[test]
    fn drives_without_a_serial_are_not_mixed_up() {
        let mut h = History::default();
        let d = Drive { serial: String::new(), ..drive() };
        h.compare(&d, &Health::default(), Local::now(), &mut Outcome::default());
        assert!(h.0.is_empty());
    }
}
