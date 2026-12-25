//! Runs checks one after another on a worker thread.

use crate::journal::{Journal, Running};
use crate::model::*;
use crate::platform;
use chrono::Local;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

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

#[derive(Clone)]
pub struct Ctx {
    pub opts: Arc<Options>,
    cancel: Arc<AtomicBool>,
    live: Arc<Mutex<Live>>,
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

pub struct Run {
    pub ctx: Ctx,
    thread: Option<std::thread::JoinHandle<RunReport>>,
}

impl Run {
    /// `archive` is the folder that keeps a copy of every report. The copy is
    /// written before the crash journal goes away, so no result is ever lost.
    pub fn start(checks: Vec<Arc<dyn Check>>, opts: Options, journal: Option<PathBuf>, archive: Option<PathBuf>) -> Run {
        let ctx = Ctx::new(opts);
        lock(&ctx.live).names = checks.iter().map(|c| c.name().to_string()).collect();
        let worker = ctx.clone();
        let thread = std::thread::spawn(move || run_all(&checks, &worker, journal, archive));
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

fn run_all(checks: &[Arc<dyn Check>], ctx: &Ctx, journal: Option<PathBuf>, archive: Option<PathBuf>) -> RunReport {
    // A guard on Windows, nothing on systems that need no such call.
    #[allow(clippy::let_unit_value)]
    let _awake = platform::keep_awake();
    let mut report = RunReport {
        app_version: env!("CARGO_PKG_VERSION").into(),
        started: Local::now(),
        finished: None,
        mode: ctx.opts.mode.clone(),
        cancelled: false,
        results: vec![],
    };
    for (index, check) in checks.iter().enumerate() {
        if ctx.cancelled() {
            break;
        }
        {
            let mut live = lock(&ctx.live);
            live.index = index;
            live.fraction = 0.0;
            live.message = "Starting".into();
            live.maps.clear();
        }
        ctx.log(check.name());
        let result = {
            let _beat = journal.as_ref().map(|p| Heartbeat::start(p.clone(), ctx, &report, &**check));
            run_one(&**check, ctx)
        };
        lock(&ctx.live).results.push(result.clone());
        report.results.push(result);
    }
    report.cancelled = ctx.cancelled();
    report.finished = Some(Local::now());
    if let Some(Err(e)) = archive.map(|dir| crate::report::save(&report, &dir)) {
        lock(&ctx.live).save_error = Some(e.to_string());
    }
    if let Some(path) = &journal {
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
                format!("The hardware reported errors during this test: {what}"),
                format!("{count} new in the system log since the test started."),
                "Logged hardware errors under load are real, even if every result came out right.",
            );
        }
    }
    if ctx.cancelled() {
        out.add(Status::Unknown, "Stopped by you before it finished", "");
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
    fn start(path: PathBuf, ctx: &Ctx, report: &RunReport, check: &dyn Check) -> Self {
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
        let mut run = Run::start(checks, Options::quick(), None, None);
        let report = run.take_report().unwrap();
        let got: Vec<_> = report.results.iter().map(|r| r.status).collect();
        assert_eq!(got, [Status::Pass, Status::Unknown, Status::Unknown, Status::Unknown]);
        assert!(report.results[2].findings[0].detail.contains("boom"));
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
        let mut run = Run::start(checks, Options::quick(), Some(path.clone()), Some(archive.clone()));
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
        assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 2, "one page and one data file");
        std::fs::remove_dir_all(&archive).unwrap();
    }
}
