//! Runs that were stopped, closed or cut short, and how to go on with them.

use crate::checks::storage::DriveProgress;
use crate::engine::{Check, HARDWARE_ERRORS};
use crate::model::*;
use crate::platform::Drive;
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What a run set out to do and what is still missing.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    pub opts: Options,
    /// Drives left out. Their paths can change with a restart, so the drives
    /// themselves are kept.
    pub skipped: Vec<Drive>,
    /// Ids of the checks without a result, in order.
    pub left: Vec<String>,
    pub total: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Unfinished {
    /// Results so far. Its start time also names the file.
    pub report: RunReport,
    pub plan: Plan,
    pub drives: Vec<DriveProgress>,
    /// The check in which the PC or the graphics driver went down.
    pub crashed_in: Option<String>,
}

pub fn dir() -> PathBuf {
    crate::platform::data_dir().join("unfinished")
}

fn file(dir: &Path, started: DateTime<Local>) -> PathBuf {
    dir.join(format!("run-{}.json", started.format("%Y-%m-%d-%H%M%S%3f")))
}

/// What to keep of a check that will run again. A fault it already found must
/// not vanish because the second try happens to pass.
pub fn keep(r: &CheckResult) -> Option<CheckResult> {
    let mut r = r.clone();
    // The drive read goes on where it was, so it brings its own findings back.
    let continues = r.id == "drive-surface";
    let crash = r.findings.len() == 1 && r.coverage.is_none();
    r.findings.retain(|f| f.status >= Status::Warn && (!continues || crash || f.title.starts_with(HARDWARE_ERRORS)));
    r.status = r.findings.iter().map(|f| f.status).max()?;
    r.name += ", earlier try";
    Some(r)
}

impl Unfinished {
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)?;
        crate::util::replace_file(&file(dir, self.report.started), &serde_json::to_vec(self)?)
    }

    /// Checks to run, leaving out any this version no longer has.
    pub fn checks(&self) -> Vec<Arc<dyn Check>> {
        let all = crate::checks::all();
        self.plan.left.iter().filter_map(|id| all.iter().find(|c| c.id() == id).cloned()).collect()
    }

    /// The settings of the run, with the paths the left out drives have today.
    pub fn options(&self, drives: &[Drive]) -> Options {
        let mut o = self.plan.opts.clone();
        o.skip_drives = drives.iter().filter(|d| self.plan.skipped.iter().any(|s| s.same(d))).map(|d| d.path.clone()).collect();
        o
    }

    /// Gives up on one check and keeps the rest.
    pub fn without(mut self, id: &str) -> Self {
        self.plan.left.retain(|l| l != id);
        if id == "drive-surface" {
            self.drives.clear();
        }
        self
    }

    pub fn summary(&self) -> String {
        let mut parts = vec![format!("{} of {} checks done", self.plan.total.saturating_sub(self.plan.left.len()), self.plan.total)];
        parts.extend(self.drives.iter().map(|d| format!("{}: {:.1}% read", d.drive.label(), d.part() * 100.0)));
        parts.join(", ")
    }
}

/// Every unfinished run, newest first.
pub fn list(dir: &Path) -> Vec<Unfinished> {
    let mut all: Vec<Unfinished> =
        std::fs::read_dir(dir).into_iter().flatten().flatten().filter(|f| f.path().extension().is_some_and(|e| e == "json")).filter_map(|f| serde_json::from_slice(&std::fs::read(f.path()).ok()?).ok()).collect();
    all.sort_by_key(|u| std::cmp::Reverse(u.report.started));
    all
}

pub fn remove(dir: &Path, started: DateTime<Local>) {
    let _ = std::fs::remove_file(file(dir, started));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(id: &str, findings: &[(Status, &str)]) -> CheckResult {
        let mut out = Outcome::default();
        findings.iter().for_each(|f| out.add(f.0, f.1, ""));
        CheckResult { id: id.into(), name: id.into(), category: Category::Memory, status: out.worst(), seconds: 1.0, coverage: Some("x".into()), findings: out.findings, facts: vec![] }
    }

    #[test]
    fn a_fault_found_before_the_pause_is_kept() {
        let r = keep(&result("ram-test", &[(Status::Fail, "wrong data"), (Status::Unknown, "Stopped"), (Status::Pass, "ok")])).unwrap();
        assert_eq!((r.status, r.findings.len()), (Status::Fail, 1));
        assert!(keep(&result("ram-test", &[(Status::Unknown, "Stopped")])).is_none());
        assert!(keep(&result("drive-surface", &[(Status::Fail, "unreadable"), (Status::Unknown, "Stopped")])).is_none());
    }

    #[test]
    fn left_out_drives_are_found_again_under_a_new_path() {
        let drive = |path: &str, serial: &str| Drive { path: path.into(), model: "M".into(), serial: serial.into(), firmware: String::new(), bus: "SATA".into(), size: 9, sector: 512, rotational: true, removable: false };
        let u = Unfinished {
            report: RunReport::new("Deep"),
            plan: Plan { opts: Options { skip_drives: vec!["1".into()], ..Options::deep() }, skipped: vec![drive("1", "A")], left: vec!["drive-surface".into(), "gone-check".into()], total: 5 },
            drives: vec![],
            crashed_in: None,
        };
        assert_eq!(u.options(&[drive("1", "B"), drive("2", "A")]).skip_drives, ["2"]);
        assert_eq!(u.checks().len(), 1);
        assert_eq!(u.summary(), "3 of 5 checks done");
        assert!(u.clone().without("drive-surface").checks().is_empty());
        let dir = std::env::temp_dir().join(format!("pcic-u-{}", std::process::id()));
        u.save(&dir).unwrap();
        u.save(&dir).unwrap();
        assert_eq!(list(&dir).len(), 1);
        remove(&dir, list(&dir)[0].report.started);
        assert!(list(&dir).is_empty());
        std::fs::remove_dir(&dir).unwrap();
    }
}
