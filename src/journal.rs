//! Crash journal.
//!
//! Faulty RAM, a weak power supply or an unstable overclock usually takes the
//! whole PC down, and an ordinary report dies with it. Before each check and
//! every few seconds during it, the engine writes what it is doing to disk. On
//! the next start the leftover file says which test the PC died in.

use crate::checks::storage::DriveProgress;
use crate::model::{Category, CheckResult, RunReport, Status};
use crate::resume::{Plan, Unfinished, keep};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Running {
    pub id: String,
    pub name: String,
    pub category: Category,
    pub message: String,
    pub since: DateTime<Local>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Journal {
    pub report: RunReport,
    pub heartbeat: DateTime<Local>,
    pub running: Option<Running>,
    /// What it takes to go on later. Missing in files from before 0.3.1.
    #[serde(default)]
    pub plan: Option<Plan>,
    #[serde(default)]
    pub drives: Vec<DriveProgress>,
}

/// What a leftover journal means.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// The PC restarted while a check was running.
    PcWentDown,
    /// Somebody, or Windows Update, restarted the PC in the normal way.
    Restarted(String),
    /// The PC stayed up, so only the app ended.
    AppEnded,
}

pub fn path() -> PathBuf {
    crate::platform::data_dir().join("run-in-progress.json")
}

impl Journal {
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::util::replace_file(path, &serde_json::to_vec(self)?)
    }

    pub fn load(path: &Path) -> Option<Journal> {
        // A power cut can damage the newest copy, so fall back to the other one.
        [path.to_path_buf(), path.with_extension("tmp")].iter().find_map(|p| serde_json::from_slice(&std::fs::read(p).ok()?).ok())
    }

    pub fn verdict(&self, boot: Option<DateTime<Local>>) -> Verdict {
        match boot {
            Some(boot) if boot > self.heartbeat => Verdict::PcWentDown,
            _ => Verdict::AppEnded,
        }
    }

    /// Earliest time a request for the restart that ended this run can have
    /// come. Never before the run itself, or the restart before it would excuse
    /// a crash.
    fn restart_window(&self) -> DateTime<Local> {
        (self.heartbeat - chrono::Duration::minutes(10)).max(self.report.started)
    }

    /// What is needed to go on with this run.
    fn unfinished(&self, verdict: &Verdict) -> Option<Unfinished> {
        let plan = self.plan.clone()?;
        let mut report = self.clone().into_report(verdict);
        let mut crashed_in = None;
        if self.running.is_some()
            && let Some(kept) = report.results.pop().and_then(|r| keep(&r))
            && kept.status >= Status::Warn
        {
            crashed_in = Some(kept.id.clone());
            report.results.push(kept);
        }
        Some(Unfinished { report, plan, drives: self.drives.clone(), crashed_in })
    }

    /// The interrupted run as a report, with the interruption as a result.
    pub fn into_report(self, verdict: &Verdict) -> RunReport {
        use crate::model::Finding;
        let mut report = self.report;
        if let Some(running) = self.running {
            let when = self.heartbeat.format("%Y-%m-%d %H:%M:%S");
            let (status, title, advice) = match verdict {
                Verdict::PcWentDown => (
                    Status::Fail,
                    format!("The PC restarted or lost power during \"{}\"", running.name),
                    "Unless you restarted it yourself, treat this as a failed test. \
                     Remove any overclock, undervolt and XMP/EXPO profile and run the same test again. \
                     If it still dies, suspect the part under test, then the power supply and cooling.",
                ),
                Verdict::Restarted(by) => (
                    Status::Unknown,
                    format!("The PC was restarted during \"{}\"", running.name),
                    if by.is_empty() {
                        "It shut down in order, so this was no crash. Run this check again."
                    } else {
                        "A program or person asked for the restart, so this was no crash. Run this check again. Pause Windows Update before a long test."
                    },
                ),
                // The window draws with the same graphics driver, so a driver
                // crash takes the app with it.
                Verdict::AppEnded if running.id.starts_with("gpu-") || running.id == "combined-load" => (
                    Status::Warn,
                    format!("The app ended during \"{}\"", running.name),
                    "If you didn't close it yourself, the graphics driver probably crashed. \
                     Remove any GPU overclock, reinstall the graphics driver and run this check again.",
                ),
                Verdict::AppEnded => (
                    Status::Unknown,
                    format!("The app ended during \"{}\"", running.name),
                    "The PC itself stayed up. Run this check again.",
                ),
            };
            report.results.push(CheckResult {
                id: running.id,
                name: running.name,
                category: running.category,
                status,
                seconds: (self.heartbeat - running.since).num_seconds().max(0) as f64,
                coverage: None,
                findings: vec![Finding {
                    status,
                    title,
                    detail: match verdict {
                        Verdict::Restarted(by) if !by.is_empty() => format!("Asked for by {by}. Last sign of life {when}: {}", running.message),
                        _ => format!("Last sign of life {when}: {}", running.message),
                    },
                    advice: Some(advice.into()),
                }],
                facts: vec![],
            });
        }
        report.finished = Some(self.heartbeat);
        report
    }
}

/// What an earlier run left behind.
pub enum Leftover {
    Nothing,
    /// Another copy of the app wrote to the journal seconds ago.
    StillRunning,
    Interrupted(Box<RunReport>, Verdict),
}

/// Looks for an interrupted run and clears its journal. What it takes to go on
/// is stored in the folder `unfinished`.
pub fn leftover(path: &Path, unfinished: &Path) -> Leftover {
    let Some(journal) = Journal::load(path) else { return Leftover::Nothing };
    let boot = crate::platform::boot_time();
    let mut verdict = journal.verdict(boot);
    if let (Verdict::PcWentDown, Some(boot)) = (&verdict, boot)
        && let Some(by) = crate::platform::planned_restart(journal.restart_window(), boot)
    {
        verdict = Verdict::Restarted(by);
    }
    let age = Local::now() - journal.heartbeat;
    if verdict == Verdict::AppEnded && age < chrono::Duration::seconds(8) && age > chrono::Duration::seconds(-8) {
        return Leftover::StillRunning;
    }
    // On an error the journal stays, so nothing is lost and the next start tries again.
    if journal.unfinished(&verdict).is_none_or(|u| u.save(unfinished).is_ok()) {
        clear(path);
    }
    Leftover::Interrupted(Box::new(journal.into_report(&verdict)), verdict)
}

pub fn clear(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(path.with_extension("tmp"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn journal() -> Journal {
        let now = Local::now();
        Journal {
            report: RunReport { started: now, ..RunReport::new("Deep") },
            heartbeat: now,
            running: Some(Running {
                id: "ram".into(),
                name: "RAM".into(),
                category: Category::Memory,
                message: "pass 2".into(),
                since: now - Duration::seconds(30),
            }),
            plan: Some(Plan { opts: crate::model::Options::deep(), skipped: vec![], left: vec!["ram".into(), "b".into()], total: 3 }),
            drives: vec![],
        }
    }

    #[test]
    fn a_reboot_after_the_last_heartbeat_is_a_failure() {
        let j = journal();
        let v = j.verdict(Some(j.heartbeat + Duration::seconds(40)));
        assert_eq!(v, Verdict::PcWentDown);
        let r = j.into_report(&v);
        assert_eq!(r.worst(), Status::Fail);
        assert!(r.results[0].findings[0].detail.contains("pass 2"));
    }

    #[test]
    fn a_cut_short_run_can_go_on() {
        let j = journal();
        let u = j.unfinished(&Verdict::AppEnded).unwrap();
        assert!(u.report.results.is_empty() && u.crashed_in.is_none());
        assert_eq!(u.plan.left, ["ram", "b"]);
        let u = j.unfinished(&Verdict::PcWentDown).unwrap();
        assert_eq!(u.crashed_in.as_deref(), Some("ram"));
        assert_eq!(u.report.worst(), Status::Fail, "the crash stays in the final report");
    }

    #[test]
    fn a_closed_app_is_not_blamed_on_the_pc() {
        let j = journal();
        let v = j.verdict(Some(j.heartbeat - Duration::hours(5)));
        assert_eq!(v, Verdict::AppEnded);
        assert_eq!(j.into_report(&v).worst(), Status::Unknown);
    }

    #[test]
    fn a_planned_restart_is_not_a_failure() {
        let v = Verdict::Restarted("MoUsoCoreWorker.exe".into());
        let r = journal().into_report(&v);
        assert_eq!(r.worst(), Status::Unknown);
        assert!(r.results[0].findings[0].detail.contains("MoUsoCoreWorker.exe"));
    }

    #[test]
    fn the_restart_before_a_run_does_not_excuse_a_crash() {
        let mut j = journal();
        j.report.started = j.heartbeat - Duration::minutes(3);
        assert_eq!(j.restart_window(), j.report.started);
        j.report.started = j.heartbeat - Duration::hours(3);
        assert_eq!(j.restart_window(), j.heartbeat - Duration::minutes(10));
    }

    #[test]
    fn a_damaged_journal_falls_back_to_the_other_copy() {
        let p = std::env::temp_dir().join(format!("pcic-j2-{}.json", std::process::id()));
        journal().save(&p).unwrap();
        std::fs::rename(&p, p.with_extension("tmp")).unwrap();
        std::fs::write(&p, [0u8; 200]).unwrap();
        assert_eq!(Journal::load(&p).unwrap().running.unwrap().id, "ram");
        clear(&p);
        assert!(Journal::load(&p).is_none());
    }

    #[test]
    fn survives_a_round_trip() {
        let p = std::env::temp_dir().join(format!("pcic-j-{}.json", std::process::id()));
        journal().save(&p).unwrap();
        assert_eq!(Journal::load(&p).unwrap().running.unwrap().id, "ram");
        clear(&p);
        assert!(Journal::load(&p).is_none());
    }
}
