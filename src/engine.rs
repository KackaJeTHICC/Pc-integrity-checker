//! Runs checks one after another on a worker thread.

use crate::checks::storage::DriveProgress;
use crate::eta::{self, Machine, Times};
use crate::journal::{Journal, Running};
use crate::model::*;
use crate::platform;
use crate::resume::{self, Plan, Unfinished};
use chrono::Local;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Title of the last finding of a check that was stopped halfway.
const STOPPED: &str = "Stopped by you before it finished";
pub const HARDWARE_ERRORS: &str = "The hardware reported errors during this test";

pub trait Check: Send + Sync {
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    fn category(&self) -> Category;
    /// One or two plain sentences: what is tested, and what is not.
    fn about(&self) -> &'static str;
    /// Puts sustained load on hardware or takes minutes.
    fn heavy(&self) -> bool {
        false
    }
    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()>;
}

/// State of one tile of the drive map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tile {
    Untouched,
    Good,
    Slow,
    Bad,
}

#[derive(Clone, Debug, Default)]
pub struct DriveMap {
    pub title: String,
    pub tiles: Vec<Tile>,
}

/// Snapshot the window reads every frame.
#[derive(Clone, Default)]
pub struct Live {
    pub names: Vec<String>,
    ids: Vec<String>,
    /// Seconds each check should take. Empty until the hardware is known.
    expected: Vec<f64>,
    began: Option<Instant>,
    /// Seconds left by the running check's own count, and when it said so.
    own: Option<(f64, Instant)>,
    pub index: usize,
    pub fraction: f32,
    pub message: String,
    pub log: Vec<String>,
    /// One for each drive being read right now.
    pub maps: Vec<DriveMap>,
    pub results: Vec<CheckResult>,
    pub done: bool,
    /// Set when the finished report could not be stored.
    pub save_error: Option<String>,
}

impl Live {
    /// Best guess of the seconds until the whole run is done.
    pub fn left(&self) -> Option<f64> {
        if self.done || self.expected.len() != self.ids.len() {
            return None;
        }
        let own = self.own.map(|(left, at)| (left - at.elapsed().as_secs_f64()).max(1.0));
        let now = eta::current(self.ids.get(self.index)?, self.expected[self.index], self.fraction as f64, self.began?.elapsed().as_secs_f64(), own);
        Some(now + self.expected[self.index + 1..].iter().sum::<f64>())
    }
}

#[derive(Clone)]
pub struct Ctx {
    pub opts: Arc<Options>,
    cancel: Arc<AtomicBool>,
    live: Arc<Mutex<Live>>,
    /// How far the drive read has come, for going on after an interruption.
    drives: Arc<Mutex<Vec<DriveProgress>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Ctx {
    pub fn new(opts: Options) -> Self {
        Ctx {
            opts: Arc::new(opts),
            cancel: Arc::default(),
            live: Arc::default(),
            drives: Arc::default(),
        }
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn progress(&self, fraction: f64, message: impl Into<String>) {
        let mut live = lock(&self.live);
        live.fraction = fraction.clamp(0.0, 1.0) as f32;
        live.message = message.into();
    }

    /// For checks that can tell better than their progress how long they need.
    pub fn set_left(&self, seconds: Option<f64>) {
        lock(&self.live).own = seconds.map(|s| (s, Instant::now()));
    }

    pub fn log(&self, line: impl Into<String>) {
        let line = format!("{}  {}", Local::now().format("%H:%M:%S"), line.into());
        let mut live = lock(&self.live);
        live.log.push(line);
        let extra = live.log.len().saturating_sub(500);
        live.log.drain(..extra);
    }

    pub fn set_maps(&self, maps: Vec<DriveMap>) {
        lock(&self.live).maps = maps;
    }

    pub fn set_map_title(&self, map: usize, title: String) {
        if let Some(m) = lock(&self.live).maps.get_mut(map) {
            m.title = title;
        }
    }

    pub fn set_tile(&self, map: usize, index: usize, tile: Tile) {
        if let Some(t) = lock(&self.live).maps.get_mut(map).and_then(|m| m.tiles.get_mut(index)) {
            // Never let a later good read hide an earlier problem in the tile.
            if tile as u8 > *t as u8 {
                *t = tile;
            }
        }
    }

    pub fn drives(&self) -> Vec<DriveProgress> {
        lock(&self.drives).clone()
    }

    pub fn set_drives(&self, drives: Vec<DriveProgress>) {
        *lock(&self.drives) = drives;
    }

    pub fn set_drive(&self, index: usize, change: impl FnOnce(&mut DriveProgress)) {
        if let Some(d) = lock(&self.drives).get_mut(index) {
            change(d);
        }
    }

    pub fn live(&self) -> Live {
        lock(&self.live).clone()
    }

    /// Sleeps in short steps. Returns false when the run was cancelled.
    pub fn sleep(&self, time: Duration) -> bool {
        let end = Instant::now() + time;
        while Instant::now() < end {
            if self.cancelled() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50).min(end - Instant::now().min(end)));
        }
        !self.cancelled()
    }
}

/// Where a run keeps its files. `None` leaves that file out.
#[derive(Default)]
pub struct Places {
    pub journal: Option<PathBuf>,
    /// Folder that keeps a copy of every report. The copy is written before the
    /// crash journal goes away, so no result is ever lost.
    pub archive: Option<PathBuf>,
    /// Folder for runs that can go on later.
    pub unfinished: Option<PathBuf>,
    /// How long the checks took before, for guessing the time left.
    pub times: Option<PathBuf>,
}

impl Places {
    pub fn standard() -> Self {
        Places { journal: Some(crate::journal::path()), archive: Some(crate::report::archive_dir()), unfinished: Some(resume::dir()), times: Some(eta::path()) }
    }
}

pub struct Run {
    pub ctx: Ctx,
    thread: Option<std::thread::JoinHandle<RunReport>>,
}

impl Run {
    pub fn start(checks: Vec<Arc<dyn Check>>, opts: Options, places: Places) -> Run {
        Self::launch(checks, opts, places, None)
    }

    /// Goes on with a run that was stopped or cut short.
    pub fn resume(from: Unfinished, places: Places) -> Run {
        Self::launch(from.checks(), from.options(&platform::drives()), places, Some(from))
    }

    fn launch(checks: Vec<Arc<dyn Check>>, opts: Options, places: Places, from: Option<Unfinished>) -> Run {
        let ctx = Ctx::new(opts);
        {
            let mut live = lock(&ctx.live);
            if let Some(u) = &from {
                live.names = vec![String::new(); u.plan.total.saturating_sub(checks.len())];
                live.index = live.names.len();
                live.ids = live.names.clone();
                live.results = u.report.results.clone();
            }
            live.ids.extend(checks.iter().map(|c| c.id().to_string()));
            live.names.extend(checks.iter().map(|c| c.name().to_string()));
        }
        let worker = ctx.clone();
        let thread = std::thread::spawn(move || run_all(&checks, &worker, places, from));
        Run { ctx, thread: Some(thread) }
    }

    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Waits for the run to end and returns the report. Only answers once.
    pub fn take_report(&mut self) -> Option<RunReport> {
        self.thread.take()?.join().ok()
    }
}

fn run_all(checks: &[Arc<dyn Check>], ctx: &Ctx, places: Places, from: Option<Unfinished>) -> RunReport {
    // A guard on Windows, nothing on systems that need no such call.
    #[allow(clippy::let_unit_value)]
    let _awake = platform::keep_awake();
    let mut report = RunReport { options: Some((*ctx.opts).clone()), ..RunReport::new(ctx.opts.mode.clone()) };
    let ids = |list: &[Arc<dyn Check>]| list.iter().map(|c| c.id().to_string()).collect::<Vec<_>>();
    let mut plan = Plan { opts: (*ctx.opts).clone(), skipped: vec![], left: ids(checks), total: checks.len() };
    if !plan.opts.skip_drives.is_empty() {
        plan.skipped = platform::drives().into_iter().filter(|d| plan.opts.skip_drives.contains(&d.path)).collect();
    }
    if let Some(u) = from {
        report = u.report;
        if let Some(end) = report.finished.take() {
            report.paused_seconds += (Local::now() - end).num_seconds().max(0) as f64;
        }
        report.app_version = env!("CARGO_PKG_VERSION").into();
        report.resumed += 1;
        // A left out drive that is not connected now stays left out later.
        plan.skipped = u.plan.skipped;
        plan.total = u.plan.total.max(checks.len());
        ctx.set_drives(u.drives);
    }
    let before = plan.total - checks.len();
    let mut machine = Machine::read(places.times.as_deref().map(Times::load).unwrap_or_default());
    // Of drives from an earlier run only the rest gets read.
    let rest = 1.0 - ctx.drives().iter().map(DriveProgress::part).reduce(f64::min).unwrap_or(0.0);
    {
        let mut live = lock(&ctx.live);
        live.expected = vec![0.0; live.names.len() - checks.len()];
        live.expected.extend(checks.iter().map(|c| machine.expect(c.id(), &ctx.opts) * if c.id() == "drive-surface" { rest } else { 1.0 }));
    }
    let mut kept = None;
    for (index, check) in checks.iter().enumerate() {
        plan.left = ids(&checks[index..]);
        if ctx.cancelled() {
            break;
        }
        {
            let mut live = lock(&ctx.live);
            live.index = before + index;
            live.fraction = 0.0;
            live.message = "Starting".into();
            live.began = Some(Instant::now());
            live.own = None;
            live.maps.clear();
        }
        ctx.log(check.name());
        let result = {
            let _beat = places.journal.as_ref().map(|p| Heartbeat::start(p.clone(), ctx, &report, &plan, &**check));
            run_one(&**check, ctx)
        };
        lock(&ctx.live).results.push(result.clone());
        if result.findings.last().is_some_and(|f| f.title == STOPPED) {
            // Not done, so it stays on the list of what is left.
            kept = Some(result);
            break;
        }
        // A check that gave no answer says nothing about the time it needs.
        let whole = rest == 1.0 || check.id() != "drive-surface";
        if let Some(path) = places.times.as_ref().filter(|_| whole && result.status != Status::Skipped && result.status != Status::Unknown) {
            machine.times.learn(check.id(), machine.guess(check.id(), &ctx.opts), result.seconds);
            let _ = machine.times.save(path);
        }
        report.results.push(result);
        plan.left = ids(&checks[index + 1..]);
        ctx.set_drives(vec![]);
    }
    report.cancelled = !plan.left.is_empty();
    report.finished = Some(Local::now());
    if let Some(dir) = &places.unfinished {
        let drives = lock(&ctx.drives).clone();
        let worth_it = !report.results.is_empty() || drives.iter().any(|d| d.surface.read > 0);
        if report.cancelled && worth_it {
            let mut so_far = report.clone();
            so_far.results.extend(kept.as_ref().and_then(resume::keep));
            let stored = Unfinished { report: so_far, plan, drives, crashed_in: None }.save(dir);
            if let Err(e) = stored {
                lock(&ctx.live).save_error = Some(e.to_string());
            }
        } else {
            resume::remove(dir, report.started);
        }
    }
    report.results.extend(kept);
    if let Some(Err(e)) = places.archive.map(|dir| crate::report::save(&report, &dir)) {
        lock(&ctx.live).save_error = Some(e.to_string());
    }
    if let Some(path) = &places.journal {
        crate::journal::clear(path);
    }
    lock(&ctx.live).done = true;
    report
}

pub fn run_one(check: &dyn Check, ctx: &Ctx) -> CheckResult {
    let started = Instant::now();
    let wall = Local::now();
    let mut out = Outcome::default();
    let run = catch_unwind(AssertUnwindSafe(|| check.run(ctx, &mut out)));
    match run {
        Ok(Ok(())) => {}
        Ok(Err(e)) => out.add(Status::Unknown, "The check could not finish", format!("{e:#}")),
        Err(p) => {
            let text = p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            out.add(Status::Unknown, "The check crashed inside the app", text);
        }
    }
    // Hardware often reports trouble (corrected ECC, PCIe retries, machine
    // checks) without any wrong data reaching the test, so ask after each one.
    if check.heavy() {
        for (what, count) in platform::hardware_errors_since(wall) {
            out.advise(
                Status::Fail,
                format!("{HARDWARE_ERRORS}: {what}"),
                format!("{count} new in the system log since the test started."),
                "Logged hardware errors under load are real, even if every result came out right.",
            );
        }
    }
    if ctx.cancelled() {
        out.add(Status::Unknown, STOPPED, "");
    } else if out.findings.is_empty() {
        out.add(Status::Unknown, "The check returned nothing", "");
    }
    CheckResult {
        id: check.id().into(),
        name: check.name().into(),
        category: check.category(),
        status: out.worst(),
        seconds: started.elapsed().as_secs_f64(),
        coverage: out.coverage,
        findings: out.findings,
        facts: out.facts,
    }
}

/// Rewrites the journal every few seconds until dropped.
struct Heartbeat {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Heartbeat {
    fn start(path: PathBuf, ctx: &Ctx, report: &RunReport, plan: &Plan, check: &dyn Check) -> Self {
        let mut journal = Journal {
            report: report.clone(),
            heartbeat: Local::now(),
            running: Some(Running {
                id: check.id().into(),
                name: check.name().into(),
                category: check.category(),
                message: "Starting".into(),
                since: Local::now(),
            }),
            plan: Some(plan.clone()),
            drives: ctx.drives(),
        };
        // The first write happens before the check starts, on purpose.
        if let Err(e) = journal.save(&path) {
            ctx.log(format!("Could not write the crash journal: {e}"));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (flag, ctx) = (stop.clone(), ctx.clone());
        let thread = std::thread::spawn(move || {
            let mut last = Instant::now();
            while !flag.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
                if last.elapsed() < Duration::from_secs(3) {
                    continue;
                }
                last = Instant::now();
                journal.heartbeat = Local::now();
                if let Some(r) = journal.running.as_mut() {
                    r.message = lock(&ctx.live).message.clone();
                }
                journal.drives = ctx.drives();
                let _ = journal.save(&path);
            }
        });
        Heartbeat { stop, thread: Some(thread) }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(&'static str, fn(&Ctx, &mut Outcome) -> anyhow::Result<()>);
    impl Check for Fake {
        fn id(&self) -> &'static str {
            self.0
        }
        fn name(&self) -> &'static str {
            self.0
        }
        fn category(&self) -> Category {
            Category::Overview
        }
        fn about(&self) -> &'static str {
            ""
        }
        fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
            (self.1)(ctx, out)
        }
    }

    #[test]
    fn errors_panics_and_silence_never_count_as_a_pass() {
        let checks: Vec<Arc<dyn Check>> = vec![
            Arc::new(Fake("ok", |_, o| {
                o.add(Status::Pass, "fine", "");
                Ok(())
            })),
            Arc::new(Fake("err", |_, o| {
                o.add(Status::Pass, "half", "");
                anyhow::bail!("nope")
            })),
            Arc::new(Fake("panic", |_, _| panic!("boom"))),
            Arc::new(Fake("silent", |_, _| Ok(()))),
        ];
        let mut run = Run::start(checks, Options::quick(), Places::default());
        let report = run.take_report().unwrap();
        let got: Vec<_> = report.results.iter().map(|r| r.status).collect();
        assert_eq!(got, [Status::Pass, Status::Unknown, Status::Unknown, Status::Unknown]);
        assert!(report.results[2].findings[0].detail.contains("boom"));
    }

    #[test]
    fn the_time_left_is_known_during_a_run_and_learned_from_it() {
        let path = std::env::temp_dir().join(format!("pcic-t-{}.json", std::process::id()));
        let check = || -> Arc<dyn Check> {
            Arc::new(Fake("cpu-load", |c, o| {
                c.progress(0.5, "half");
                c.sleep(Duration::from_millis(400));
                o.add(Status::Pass, "fine", "");
                Ok(())
            }))
        };
        let last: Arc<dyn Check> = Arc::new(Fake("system-files", |c, _| {
            c.set_left(Some(1000.0));
            c.sleep(Duration::from_secs(30));
            Ok(())
        }));
        let mut run = Run::start(vec![check(), last], Options::quick(), Places { times: Some(path.clone()), ..Places::default() });
        let wait = |index: usize, more: fn(&Live) -> bool| {
            let begin = Instant::now();
            loop {
                let live = run.ctx.live();
                if live.index == index && live.left().is_some() && more(&live) {
                    return live.left().unwrap();
                }
                assert!(begin.elapsed() < Duration::from_secs(20), "no time left known");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        assert!(wait(0, |_| true) > 600.0, "the later check counts too");
        let left = wait(1, |l| l.own.is_some());
        assert!((990.0..=1000.0).contains(&left), "{left}");
        run.ctx.cancel();
        run.take_report();
        assert!(run.ctx.live().left().is_none());
        let machine = Machine { times: Times::load(&path), ..Machine::default() };
        assert!(machine.expect("cpu-load", &Options::quick()) < 10.0, "it was much faster than guessed");
        assert_eq!(machine.expect("system-files", &Options::quick()), 602.0, "a stopped check teaches nothing");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn cancel_stops_the_run_and_the_journal_is_cleaned_up() {
        let path = std::env::temp_dir().join(format!("pcic-e-{}.json", std::process::id()));
        let archive = path.with_extension("reports");
        let checks: Vec<Arc<dyn Check>> = vec![
            Arc::new(Fake("wait", |c, _| {
                c.sleep(Duration::from_secs(30));
                Ok(())
            })),
            Arc::new(Fake("never", |_, _| panic!("must not run"))),
        ];
        let mut run = Run::start(checks, Options::quick(), Places { journal: Some(path.clone()), archive: Some(archive.clone()), ..Places::default() });
        let begin = Instant::now();
        while !path.exists() && begin.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(path.exists(), "journal must exist while a check runs");
        run.ctx.cancel();
        let report = run.take_report().unwrap();
        assert!(begin.elapsed() < Duration::from_secs(10));
        assert!(report.cancelled);
        assert_eq!(report.results.len(), 1);
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 3, "a page, a data file and a text for AI");
        std::fs::remove_dir_all(&archive).unwrap();
    }

    #[test]
    fn a_stopped_run_goes_on_with_what_is_left() {
        let dir = std::env::temp_dir().join(format!("pcic-r-{}", std::process::id()));
        let places = || Places { unfinished: Some(dir.clone()), ..Places::default() };
        let first = || -> Arc<dyn Check> {
            Arc::new(Fake("first", |_, o| {
                o.add(Status::Warn, "from the first part", "");
                Ok(())
            }))
        };
        let slow: Arc<dyn Check> = Arc::new(Fake("slow", |c, o| {
            o.add(Status::Fail, "found before the stop", "");
            c.sleep(Duration::from_secs(30));
            Ok(())
        }));
        let mut run = Run::start(vec![first(), slow], Options::quick(), places());
        while run.ctx.live().index == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(50));
        run.ctx.cancel();
        assert!(run.take_report().unwrap().cancelled);
        let u = resume::list(&dir).pop().unwrap();
        assert_eq!((u.plan.left.as_slice(), u.plan.total), (["slow".to_string()].as_slice(), 2));

        let quick: Arc<dyn Check> = Arc::new(Fake("slow", |_, o| {
            o.add(Status::Pass, "fine this time", "");
            Ok(())
        }));
        let mut run = Run::launch(vec![quick], Options::quick(), places(), Some(u));
        let r = run.take_report().unwrap();
        let live = run.ctx.live();
        assert_eq!((live.index, live.names.len()), (1, 2));
        assert_eq!(r.results.iter().map(|r| r.status).collect::<Vec<_>>(), [Status::Warn, Status::Fail, Status::Pass]);
        assert_eq!((r.cancelled, r.resumed), (false, 1));
        assert!(resume::list(&dir).is_empty(), "a finished run is not offered again");
        std::fs::remove_dir(&dir).unwrap();
    }
}
