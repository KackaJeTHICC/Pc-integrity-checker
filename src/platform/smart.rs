//! Drive health data: parsing what drives report and judging it.

use crate::model::{Outcome, Status};
use crate::util::{bytes, plural};
use serde::{Deserialize, Serialize};

/// Health values in one shape for NVMe and SATA drives. A value the drive does
/// not report is `None`, never zero.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Health {
    pub source: String,
    /// The drive itself predicts its failure.
    pub failing: Option<bool>,
    pub reasons: Vec<String>,
    pub temperature: Option<i64>,
    /// Share of rated write life used. Can pass 100.
    pub worn_percent: Option<u64>,
    pub spare_percent: Option<(u64, u64)>,
    pub power_on_hours: Option<u64>,
    pub power_cycles: Option<u64>,
    pub unsafe_shutdowns: Option<u64>,
    pub written: Option<u64>,
    /// Data the drive could not read back or repair.
    pub media_errors: Option<u64>,
    pub reallocated: Option<u64>,
    pub pending: Option<u64>,
    pub uncorrectable: Option<u64>,
    pub cable_errors: Option<u64>,
    /// Minutes spent above the temperature where the drive slows down.
    pub hot_minutes: Option<u64>,
}

fn u128_at(b: &[u8], at: usize) -> u64 {
    let v = u128::from_le_bytes(b[at..at + 16].try_into().unwrap());
    v.min(u64::MAX as u128) as u64
}

/// Parses the NVMe SMART / Health Information log page (02h).
pub fn parse_nvme(b: &[u8]) -> Option<Health> {
    if b.len() < 192 || b[..192].iter().all(|x| *x == 0) {
        return None;
    }
    let warn = b[0];
    let reasons = [
        "spare area below its limit",
        "temperature outside its limits",
        "reliability degraded by media errors",
        "switched to read-only",
        "backup power for the cache failed",
        "persistent memory region unreliable",
    ];
    let kelvin = u16::from_le_bytes([b[1], b[2]]) as i64;
    Some(Health {
        source: "NVMe health log".into(),
        // Bit 1 is only a temperature warning, not a failure prediction.
        failing: Some(warn & !0b10 != 0),
        reasons: (0..6).filter(|i| warn >> i & 1 == 1).map(|i| reasons[i].to_string()).collect(),
        temperature: (kelvin > 0).then_some(kelvin - 273),
        spare_percent: Some((b[3] as u64, b[4] as u64)),
        worn_percent: Some(b[5] as u64),
        written: Some(u128_at(b, 48).saturating_mul(512_000)),
        power_cycles: Some(u128_at(b, 112)),
        power_on_hours: Some(u128_at(b, 128)),
        unsafe_shutdowns: Some(u128_at(b, 144)),
        media_errors: Some(u128_at(b, 160)),
        hot_minutes: b.get(192..200).map(|t| {
            let n = |at| u32::from_le_bytes([t[at], t[at + 1], t[at + 2], t[at + 3]]) as u64;
            n(0) + n(4)
        }),
        ..Default::default()
    })
}

/// Parses the 512-byte ATA SMART attribute table and its matching threshold
/// table. Only attributes with the same meaning across vendors are used.
pub fn parse_ata(data: &[u8], thresholds: &[u8]) -> Option<Health> {
    if data.len() < 362 || data[..362].iter().all(|x| *x == 0) {
        return None;
    }
    let mut h = Health { source: "ATA SMART".into(), failing: Some(false), ..Default::default() };
    for a in data[2..362].chunks_exact(12) {
        let (id, value) = (a[0], a[3]);
        if id == 0 {
            continue;
        }
        let raw = u64::from_le_bytes([a[5], a[6], a[7], a[8], a[9], a[10], 0, 0]);
        let raw32 = raw & 0xFFFF_FFFF;
        match id {
            5 => h.reallocated = Some(raw32),
            9 => h.power_on_hours = Some(raw32),
            12 => h.power_cycles = Some(raw32),
            // The low byte is the temperature; the rest often holds min and max.
            190 if h.temperature.is_none() => h.temperature = Some((raw & 0xFF) as i64),
            194 => h.temperature = Some((raw & 0xFF) as i64),
            197 => h.pending = Some(raw32),
            198 => h.uncorrectable = Some(raw32),
            199 => h.cable_errors = Some(raw32),
            _ => {}
        }
        let limit = thresholds
            .get(2..362)
            .and_then(|t| t.chunks_exact(12).find(|t| t[0] == id))
            .map_or(0, |t| t[1]);
        let predicts_failure = a[1] & 1 == 1;
        if limit > 0 && value > 0 && value <= limit {
            h.reasons.push(format!("attribute {id} is at {value}, limit {limit}"));
            if predicts_failure {
                h.failing = Some(true);
            }
        }
    }
    Some(h)
}

/// Temperature in °C from which a drive needs better cooling.
pub fn too_hot(rotational: bool) -> i64 {
    if rotational { 55 } else { 75 }
}

/// Judges one reading.
pub fn judge(name: &str, h: &Health, rotational: bool, out: &mut Outcome) {
    let start = out.findings.len();
    let backup = "Back up this drive now and replace it.";
    if h.failing == Some(true) {
        out.advise(Status::Fail, format!("{name} says it is failing"), h.reasons.join(", "), backup);
    } else if !h.reasons.is_empty() {
        out.add(Status::Warn, format!("{name} raised a health warning"), h.reasons.join(", "));
    }
    if let Some(n) = h.pending.filter(|n| *n > 0) {
        out.advise(
            Status::Fail,
            format!("{name} has {}", plural(n as usize, "sector it can't read", "sectors it can't read")),
            "The drive is waiting for a write to these sectors before it can replace them.",
            backup,
        );
    }
    if let Some(n) = h.media_errors.filter(|n| *n > 0) {
        out.advise(
            Status::Warn,
            format!("{name} logged {}", plural(n as usize, "media error", "media errors")),
            "Data the drive could not read back or repair at some point in its life.",
            "Keep backups current. If the number grows, replace the drive.",
        );
    }
    if let Some(n) = h.uncorrectable.filter(|n| *n > 0) {
        out.advise(Status::Warn, format!("{name} counts {n} uncorrectable sectors"), "", "Keep backups current. If the number grows, replace the drive.");
    }
    if let Some(n) = h.reallocated.filter(|n| *n > 0) {
        let status = if n >= 50 { Status::Fail } else { Status::Warn };
        out.advise(
            status,
            format!("{name} has replaced {}", plural(n as usize, "bad sector", "bad sectors")),
            "The drive swapped worn-out sectors for spare ones.",
            "Keep backups current. A number that keeps growing means the drive is dying.",
        );
    }
    if let Some(n) = h.cable_errors.filter(|n| *n > 0) {
        out.advise(
            if n > 100 { Status::Warn } else { Status::Info },
            format!("{name} counted {n} transfer errors on its cable"),
            "This number never resets, so it may be old.",
            "If it grows between runs, replace the SATA cable or use another port.",
        );
    }
    match h.worn_percent {
        Some(w) if w >= 100 => out.advise(
            Status::Warn,
            format!("{name} is past its rated write life ({w}% used)"),
            "",
            "It may run on for a long time, but plan a replacement and keep backups.",
        ),
        Some(w) if w >= 80 => out.add(Status::Warn, format!("{name} has used {w}% of its rated write life"), ""),
        _ => {}
    }
    let hot = too_hot(rotational);
    if let Some(t) = h.temperature.filter(|t| (hot..150).contains(t)) {
        out.advise(Status::Warn, format!("{name} is running at {t} °C"), "", "Improve airflow or add a heatsink.");
    }
    if out.findings.len() == start {
        out.add(Status::Pass, format!("{name} reports good health"), "");
    }
}

/// Compares readings from before and after a test. Growth during a test is far
/// stronger evidence than any single number.
pub fn judge_change(name: &str, before: &Health, after: &Health, out: &mut Outcome) {
    let grew = [
        ("replaced sectors", before.reallocated, after.reallocated),
        ("unreadable sectors", before.pending, after.pending),
        ("uncorrectable sectors", before.uncorrectable, after.uncorrectable),
        ("media errors", before.media_errors, after.media_errors),
        ("cable errors", before.cable_errors, after.cable_errors),
    ];
    for (what, a, b) in grew {
        if let (Some(a), Some(b)) = (a, b)
            && b > a
        {
            out.advise(
                Status::Fail,
                format!("{name}: {what} grew from {a} to {b} during the test"),
                "The damage is happening now, not in the past.",
                if what == "cable errors" { "Replace the cable or try another port, then test again." } else { "Back up this drive now and replace it." },
            );
        }
    }
    if let (Some(a), Some(b)) = (before.hot_minutes, after.hot_minutes)
        && b > a
    {
        out.advise(
            Status::Warn,
            format!("{name} ran too hot for {} during the test", plural((b - a) as usize, "minute", "minutes")),
            "Counted by the drive itself. Drives slow down when that happens.",
            "Add a heatsink or improve the airflow over it.",
        );
    }
}

/// Firmware versions known to damage or wear out the drive they run on.
pub fn bad_firmware(model: &str, firmware: &str) -> Option<&'static str> {
    // Samsung published fixed versions for both in early 2023.
    match firmware {
        "3B2QGXA7" if model.contains("980 PRO") => Some("This version can make the drive lock itself to read-only and die. Version 5B2QGXA7 fixes it."),
        "0B2QJXD7" if model.contains("990 PRO") => Some("This version wears the drive out far too fast. Version 1B2QJXD7 fixes it. Lost health does not come back."),
        _ => None,
    }
}

pub fn facts(h: &Health, name: &str, out: &mut Outcome) {
    let mut parts = vec![];
    if let Some(t) = h.temperature {
        parts.push(format!("{t} °C"));
    }
    if let Some(v) = h.worn_percent {
        parts.push(format!("{v}% of write life used"));
    }
    if let Some((now, limit)) = h.spare_percent {
        parts.push(format!("{now}% spare left (limit {limit}%)"));
    }
    if let Some(v) = h.written {
        parts.push(format!("{} written", bytes(v)));
    }
    if let Some(v) = h.power_on_hours {
        parts.push(format!("{v} hours on"));
    }
    if let Some(v) = h.power_cycles {
        parts.push(format!("{v} power cycles"));
    }
    if let Some(v) = h.unsafe_shutdowns {
        parts.push(format!("{v} unsafe shutdowns"));
    }
    out.fact(name, format!("{} [{}]", parts.join(", "), h.source));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nvme() -> Vec<u8> {
        let mut b = vec![0u8; 512];
        b[1..3].copy_from_slice(&310u16.to_le_bytes());
        (b[3], b[4], b[5]) = (100, 10, 3);
        b[48] = 2; // data units written, 512,000 bytes each
        b[128] = 200;
        b
    }

    #[test]
    fn reads_a_healthy_nvme_log() {
        let h = parse_nvme(&nvme()).unwrap();
        assert_eq!(h.temperature, Some(37));
        assert_eq!(h.written, Some(1_024_000));
        assert_eq!(h.power_on_hours, Some(200));
        let mut out = Outcome::default();
        judge("SSD", &h, false, &mut out);
        assert_eq!(out.worst(), Status::Pass);
    }

    #[test]
    fn nvme_read_only_is_a_failure_but_heat_is_a_warning() {
        let judged = |bit: u8| {
            let mut b = nvme();
            b[0] = bit;
            let mut out = Outcome::default();
            judge("SSD", &parse_nvme(&b).unwrap(), false, &mut out);
            out.worst()
        };
        assert_eq!(judged(0b1000), Status::Fail);
        assert_eq!(judged(0b0010), Status::Warn);
    }

    #[test]
    fn an_empty_answer_is_not_a_healthy_drive() {
        assert!(parse_nvme(&[0; 512]).is_none());
        assert!(parse_ata(&[0; 512], &[0; 512]).is_none());
    }

    fn ata(attrs: &[(u8, u8, u8, u64)]) -> Vec<u8> {
        let mut b = vec![0u8; 512];
        b[0] = 16;
        for (i, (id, flags, value, raw)) in attrs.iter().enumerate() {
            let at = 2 + i * 12;
            (b[at], b[at + 1], b[at + 3], b[at + 4]) = (*id, *flags, *value, *value);
            b[at + 5..at + 11].copy_from_slice(&raw.to_le_bytes()[..6]);
        }
        b
    }

    #[test]
    fn ata_pending_sectors_fail_even_when_the_drive_says_ok() {
        let h = parse_ata(&ata(&[(5, 1, 100, 0), (197, 0, 100, 8), (194, 0, 60, 0x0014_002D_0024)]), &[0; 512]).unwrap();
        assert_eq!((h.pending, h.temperature, h.failing), (Some(8), Some(36), Some(false)));
        let mut out = Outcome::default();
        judge("HDD", &h, true, &mut out);
        assert_eq!(out.worst(), Status::Fail);
    }

    #[test]
    fn ata_attribute_under_its_limit_predicts_failure() {
        let mut limits = vec![0u8; 512];
        (limits[2], limits[3]) = (5, 36);
        let h = parse_ata(&ata(&[(5, 1, 20, 900)]), &limits).unwrap();
        assert_eq!(h.failing, Some(true));
    }

    #[test]
    fn firmware_with_a_known_fault_is_recognised() {
        assert!(bad_firmware("Samsung SSD 980 PRO 2TB", "3B2QGXA7").is_some());
        assert!(bad_firmware("Samsung SSD 980 PRO 2TB", "5B2QGXA7").is_none());
        assert!(bad_firmware("Other", "3B2QGXA7").is_none());
    }

    #[test]
    fn heat_during_a_test_is_a_warning() {
        let at = |minutes: u32| {
            let mut b = nvme();
            b[192..196].copy_from_slice(&minutes.to_le_bytes());
            parse_nvme(&b).unwrap()
        };
        let mut out = Outcome::default();
        judge_change("SSD", &at(5), &at(8), &mut out);
        assert_eq!(out.worst(), Status::Warn);
        assert!(out.findings[0].title.contains("3 minutes"));
    }

    #[test]
    fn growth_during_a_test_is_a_failure() {
        let a = Health { reallocated: Some(3), ..Default::default() };
        let b = Health { reallocated: Some(4), ..Default::default() };
        let mut out = Outcome::default();
        judge_change("HDD", &a, &a, &mut out);
        assert!(out.findings.is_empty());
        judge_change("HDD", &a, &b, &mut out);
        assert_eq!(out.worst(), Status::Fail);
    }
}
