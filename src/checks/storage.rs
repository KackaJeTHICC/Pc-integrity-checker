//! Drive checks: full surface read, health data, free-space write test, speed.
//!
//! Nothing here ever opens a drive for writing. The write test only creates new
//! files in free space and deletes them again.

use crate::engine::{Check, Ctx, DriveMap, Tile};
use crate::eta;
use crate::history::{self, History};
use crate::model::*;
use crate::platform::{self, DirectFile, Drive, LockedMem, smart, smart::Health};
use crate::util::{bytes, duration, mix, plural};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const BLOCK: u64 = 4 << 20;
const TILES: usize = 1200;
/// Give up on a drive after this many bad spots. More reads only hurt it.
const MAX_BAD: usize = 200;
/// Longest time to spend on finding the exact bad sectors in one block. A drive
/// can take many seconds to give up on each sector.
const NARROW: Duration = Duration::from_secs(120);
/// Slow blocks to read a second time.
const MAX_RECHECK: usize = 200;

/// Where the surface test reads from. Real drives and test doubles.
pub trait Source: Sync {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
}

impl Source for DirectFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        DirectFile::read_at(self, buf, offset)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BadSpot {
    pub offset: u64,
    pub len: u64,
    /// Readable after all, but only on a later try.
    pub recovered: bool,
    pub error: String,
}

/// What reading a drive has shown so far. Also the starting point for going on.
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Surface {
    pub read: u64,
    pub bad: Vec<BadSpot>,
    /// Offsets that were slow twice, with the time of the second read.
    pub slow: Vec<(u64, Duration)>,
    pub gave_up: bool,
    pub gone: bool,
    /// Everything was read, and the slow spots a second time.
    pub finished: bool,
    /// Blocks done without a gap, counted from the start of the list.
    next: usize,
    /// Blocks that took long once: list position, offset, length.
    suspects: Vec<(usize, u64, u64)>,
    /// Time all good reads took together.
    busy: f64,
    pub seconds: f64,
}

/// The read of one drive, as kept for going on after an interruption.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DriveProgress {
    pub drive: Drive,
    percent: u32,
    pub surface: Surface,
    /// Health data from before the first read.
    health: Option<Health>,
    hottest: Option<i64>,
}

impl DriveProgress {
    fn new(drive: &Drive, percent: u32) -> Self {
        DriveProgress { drive: drive.clone(), percent, surface: Surface::default(), health: None, hottest: None }
    }

    /// Bytes to read in total.
    fn goal(&self) -> u64 {
        (blocks(self.drive.size, self.percent).len() as u64 * BLOCK).min(self.drive.size)
    }

    /// Share already read, from 0 to 1.
    pub fn part(&self) -> f64 {
        (self.surface.read as f64 / self.goal().max(1) as f64).min(1.0)
    }

    fn tiles(&self) -> Vec<Tile> {
        let mut all = vec![Tile::Untouched; TILES];
        let mut set = |offset: u64, tile| {
            if let Some(t) = all.get_mut((offset as u128 * TILES as u128 / self.drive.size.max(1) as u128) as usize) {
                *t = tile;
            }
        };
        blocks(self.drive.size, self.percent).iter().take(self.surface.next).for_each(|b| set(b * BLOCK, Tile::Good));
        self.surface.slow.iter().for_each(|s| set(s.0, Tile::Slow));
        self.surface.bad.iter().for_each(|b| set(b.offset, Tile::Bad));
        all
    }
}

/// Block offsets to read: all of them, or an even sample that always includes
/// the first and last blocks, where partition tables live.
fn blocks(size: u64, percent: u32) -> Vec<u64> {
    let all = size.div_ceil(BLOCK);
    if percent >= 100 || all <= 64 {
        return (0..all).collect();
    }
    let want = (all * percent as u64 / 100).max(64);
    (0..want).map(|i| (i as u128 * (all - 1) as u128 / (want - 1) as u128) as u64).collect()
}

/// Finds the exact unreadable sectors inside a failed range.
fn narrow(src: &dyn Source, buf: &mut [u8], offset: u64, len: u64, sector: u64, found: &mut Vec<BadSpot>, stop: &dyn Fn() -> bool) {
    if stop() || found.len() >= MAX_BAD {
        return;
    }
    let mut last = String::new();
    // Bigger pieces get one try, single sectors get three.
    let tries = if len <= sector { 3 } else { 1 };
    for attempt in 0..tries {
        match src.read_at(&mut buf[..len as usize], offset) {
            Ok(n) if n as u64 == len => {
                if attempt > 0 {
                    found.push(BadSpot { offset, len, recovered: true, error: last });
                }
                return;
            }
            Ok(n) => last = format!("only {n} of {len} bytes returned"),
            Err(e) => last = e.to_string(),
        }
    }
    if len <= sector {
        found.push(BadSpot { offset, len, recovered: false, error: last });
        return;
    }
    // Split into 8, but never below one sector.
    let piece = (len / 8).max(sector).next_multiple_of(sector);
    let mut at = 0;
    while at < len {
        narrow(src, buf, offset + at, piece.min(len - at), sector, found, stop);
        at += piece;
    }
}

#[allow(clippy::too_many_arguments)]
pub fn scan(
    src: &dyn Source,
    size: u64,
    sector: u64,
    percent: u32,
    workers: usize,
    slow_after: Duration,
    mut from: Surface,
    stop: &(dyn Fn() -> bool + Sync),
    tick: &(dyn Fn(&Surface, usize, Tile) + Sync),
) -> Surface {
    if from.finished || from.gone || from.gave_up {
        return from;
    }
    let list = blocks(size, percent);
    // Blocks past the first gap are read again.
    from.next = from.next.min(list.len());
    from.read = list[..from.next].iter().map(|b| BLOCK.min(size - b * BLOCK)).sum();
    let next = AtomicU64::new(from.next as u64);
    let halt = AtomicBool::new(false);
    // The state, blocks done past a gap, and the speed of each good read.
    let out = Mutex::new((from, BTreeSet::new(), vec![]));
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                let Some(mut mem) = LockedMem::new(BLOCK as usize) else { return };
                let buf = mem.bytes();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed) as usize;
                    let Some(block) = list.get(i) else { break };
                    if stop() || halt.load(Ordering::Relaxed) {
                        break;
                    }
                    let offset = block * BLOCK;
                    let len = BLOCK.min(size - offset);
                    let begin = Instant::now();
                    let read = src.read_at(&mut buf[..len as usize], offset);
                    let took = begin.elapsed();
                    let mut tile = Tile::Good;
                    let mut found = vec![];
                    let mut slow = false;
                    match read {
                        Ok(n) if n as u64 == len => {
                            slow = took > slow_after;
                        }
                        _ => {
                            tile = Tile::Bad;
                            let limit = Instant::now() + NARROW;
                            let quit = || stop() || Instant::now() >= limit;
                            narrow(src, buf, offset, len, sector, &mut found, &quit);
                            if quit() && !found.iter().any(|b| !b.recovered) {
                                // Known to be bad, but no time to say where exactly.
                                found.push(BadSpot {
                                    offset,
                                    len,
                                    recovered: false,
                                    error: "not narrowed down further".into(),
                                });
                            }
                            if found.is_empty() {
                                found.push(BadSpot {
                                    offset,
                                    len,
                                    recovered: true,
                                    error: read.err().map_or("short read".into(), |e| e.to_string()),
                                });
                            }
                        }
                    }
                    let mut guard = out.lock().unwrap_or_else(|e| e.into_inner());
                    let (o, ahead, speeds) = &mut *guard;
                    o.read += len;
                    // A bad block whose search was cut short is read again when
                    // the run goes on.
                    if tile == Tile::Good || !stop() {
                        ahead.insert(i);
                        while ahead.remove(&o.next) {
                            o.next += 1;
                        }
                    }
                    if slow && o.suspects.len() < MAX_RECHECK && !o.suspects.iter().any(|s| s.0 == i) {
                        o.suspects.push((i, offset, len));
                    }
                    // A whole block without one readable sector, twice, means
                    // the drive dropped off, not that it has bad sectors.
                    let dead = found.iter().filter(|b| !b.recovered).map(|b| b.len).sum::<u64>();
                    if (dead >= len || found.len() >= MAX_BAD) && src.read_at(&mut buf[..sector as usize], 0).is_err() {
                        o.gone = true;
                        halt.store(true, Ordering::Relaxed);
                    }
                    if !found.is_empty() {
                        o.bad.retain(|b| b.offset < offset || b.offset >= offset + len);
                        o.bad.append(&mut found);
                    }
                    if o.bad.len() >= MAX_BAD {
                        o.gave_up = true;
                        halt.store(true, Ordering::Relaxed);
                    }
                    if tile == Tile::Good {
                        o.busy += took.as_secs_f64();
                        speeds.push(len as f64 / took.as_secs_f64().max(1e-9));
                    }
                    tick(o, (offset as u128 * TILES as u128 / size as u128) as usize, tile);
                }
            });
        }
    });
    let (mut o, _, mut speeds) = out.into_inner().unwrap_or_else(|e| e.into_inner());
    if !o.gone && !o.gave_up {
        if speeds.is_empty() && o.busy > 0.0 {
            // Everything was read before the interruption.
            speeds.push(o.read as f64 / o.busy);
        }
        o.suspects.sort_unstable();
        o.slow = recheck(src, size, &list, &o.suspects, slow_after, &speeds, stop);
        for (offset, _) in &o.slow {
            tick(&o, (*offset as u128 * TILES as u128 / size as u128) as usize, Tile::Slow);
        }
        o.finished = o.next == list.len() && !stop();
    }
    o.bad.sort_by_key(|b| b.offset);
    o.slow.sort_by_key(|s| s.0);
    o
}

/// Reads slow blocks once more. Other programs can slow down one read, but a
/// weak spot is slow every time.
fn recheck(
    src: &dyn Source,
    size: u64,
    list: &[u64],
    suspects: &[(usize, u64, u64)],
    slow_after: Duration,
    speeds: &[f64],
    stop: &(dyn Fn() -> bool + Sync),
) -> Vec<(u64, Duration)> {
    let mut slow = vec![];
    let Some(last) = suspects.last() else { return slow };
    let Some(mut mem) = LockedMem::new(BLOCK as usize) else { return slow };
    let buf = mem.bytes();
    // A slow drive, such as an old USB stick, is slow everywhere. Only blocks far
    // behind its own usual pace count.
    let mut sorted = speeds.to_vec();
    sorted.sort_by(f64::total_cmp);
    let usual = sorted.get(sorted.len() / 2).map_or(Duration::ZERO, |s| Duration::from_secs_f64(BLOCK as f64 / s.max(1.0)));
    let limit = slow_after.max(usual * 4);
    // The drive may still hold the newest blocks in its own memory and answer
    // from there. Push them out with other data first.
    const CACHE: u64 = 256 << 20;
    if (list.len() - last.0) as u64 * BLOCK < CACHE {
        for n in 0..(CACHE / BLOCK).min(size / BLOCK / 2) {
            if stop() {
                return slow;
            }
            let _ = src.read_at(buf, n * BLOCK);
        }
    }
    for (_, offset, len) in suspects {
        if stop() {
            break;
        }
        let begin = Instant::now();
        let _ = src.read_at(&mut buf[..*len as usize], *offset);
        if begin.elapsed() > limit {
            slow.push((*offset, begin.elapsed()));
        }
    }
    slow
}

fn chosen(ctx: &Ctx) -> Vec<Drive> {
    platform::drives().into_iter().filter(|d| !ctx.opts.skip_drives.contains(&d.path)).collect()
}

fn admin_note(out: &mut Outcome) -> bool {
    if platform::is_admin() {
        return true;
    }
    out.advise(Status::Unknown, "Raw drive access needs administrator rights", "", "Start the app as administrator.");
    false
}

pub struct SurfaceTest;

impl Check for SurfaceTest {
    fn id(&self) -> &'static str {
        "drive-surface"
    }
    fn name(&self) -> &'static str {
        "Drive surface read"
    }
    fn category(&self) -> Category {
        Category::Storage
    }
    fn about(&self) -> &'static str {
        "Reads the drives directly, sector by sector, and pins down every spot that fails or is slow. Deep mode reads all of every drive, empty space included. Read-only, so your files are never at risk."
    }
    fn heavy(&self) -> bool {
        true
    }

    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
        if !admin_note(out) {
            return Ok(());
        }
        let drives = chosen(ctx);
        anyhow::ensure!(!drives.is_empty(), "No drives to test.");
        let percent = ctx.opts.surface_percent.clamp(1, 100);
        read_all(ctx, &drives, percent).into_iter().for_each(|r| out.merge(r));
        let any = out.coverage.is_some();
        if percent < 100 && any {
            out.add(
                Status::Info,
                format!("Only a {percent}% sample was read"),
                "A sample finds a drive that is failing broadly, not a few bad sectors. Run deep mode to read all of it.",
            );
        }
        Ok(())
    }
}

/// Reads all drives and returns the result of each.
fn read_all(ctx: &Ctx, drives: &[Drive], percent: u32) -> Vec<Outcome> {
    // Pick up what an interrupted run already read. A drive without a serial
    // number looks like its twin, so the same path goes first.
    let mut before: Vec<DriveProgress> = ctx.drives().into_iter().filter(|p| p.percent == percent).collect();
    let mut state: Vec<DriveProgress> = drives
        .iter()
        .map(|d| {
            let at = before.iter().position(|p| p.drive.same(d) && p.drive.path == d.path).or_else(|| before.iter().position(|p| p.drive.same(d)));
            at.map_or_else(|| DriveProgress::new(d, percent), |i| DriveProgress { drive: d.clone(), ..before.remove(i) })
        })
        .collect();
    ctx.set_maps(state.iter().map(|p| DriveMap { title: p.drive.label(), tiles: p.tiles() }).collect());
    // Drives that are not connected now keep their place for the next time.
    state.extend(before.iter().cloned());
    ctx.set_drives(state);
    // The run takes as long as the slowest drive, so that one sets the bar.
    let parts = Mutex::new(vec![(0f64, "starting".to_string()); drives.len()]);
    let lefts = Mutex::new(vec![None; drives.len()]);
    let report = |n: usize, part: f64, text: String, left: Option<f64>| {
        {
            let mut l = lefts.lock().unwrap_or_else(|e| e.into_inner());
            l[n] = left;
            // Not known before every drive has shown its speed.
            let all: Option<Vec<f64>> = l.iter().copied().collect();
            ctx.set_left(all.map(|a| a.into_iter().fold(0.0, f64::max)));
        }
        let mut p = parts.lock().unwrap_or_else(|e| e.into_inner());
        ctx.set_map_title(n, format!("{}: {text}", drives[n].label()));
        p[n] = (part, text);
        let least = p.iter().map(|p| p.0).fold(1.0, f64::min);
        // Every drive is named, because this line is what a crash leaves behind.
        let lines: Vec<String> = p.iter().zip(drives).filter(|(p, _)| p.0 < 1.0).map(|(p, d)| format!("{}: {}", d.label(), p.1)).collect();
        drop(p);
        ctx.progress(least, lines.join("\n"));
    };
    // Drives don't slow each other down, so read them all at the same time.
    let mut all: Vec<Outcome> = std::thread::scope(|s| {
        let report = &report;
        let jobs: Vec<_> = drives.iter().enumerate().map(|(n, d)| s.spawn(move || read_drive(ctx, n, d, percent, &|part, text, left| report(n, part, text, left)))).collect();
        jobs.into_iter()
            .zip(drives)
            .map(|(j, d)| {
                j.join().unwrap_or_else(|_| {
                    let mut out = Outcome::default();
                    out.add(Status::Unknown, format!("{}: the test crashed inside the app", d.label()), "");
                    out
                })
            })
            .collect()
    });
    for p in &before {
        let mut out = Outcome::default();
        judge_before(p, &mut out);
        if !p.surface.finished {
            out.add(Status::Unknown, format!("{} is not connected any more", p.drive.label()), "It was there before the interruption, but was not read to the end.");
        }
        all.push(out);
    }
    all
}

/// Judges what was read before an interruption.
fn judge_before(p: &DriveProgress, out: &mut Outcome) {
    if p.surface.read > 0 {
        out.coverage = Some(format!("{}: {} of {}", p.drive.model, bytes(p.surface.read), bytes(p.drive.size)));
        describe(&p.drive.label(), &p.drive, &p.surface, out);
    }
}

/// Reads one drive from start to end and judges what came back.
fn read_drive(ctx: &Ctx, map: usize, d: &Drive, percent: u32, report: &(dyn Fn(f64, String, Option<f64>) + Sync)) -> Outcome {
    let mut out = Outcome::default();
    let name = d.label();
    let health = platform::smart(d);
    let Some(earlier) = ctx.drives().into_iter().nth(map) else { return out };
    if health.as_ref().is_some_and(|h| h.failing == Some(true)) {
        out.advise(
            Status::Fail,
            format!("{name} was left alone because it says it is failing"),
            "Hours of reading could finish it off.",
            "Back up this drive now and replace it.",
        );
        judge_before(&earlier, &mut out);
        report(1.0, "left alone".into(), Some(0.0));
        return out;
    }
    let source = match DirectFile::open_drive(&d.path) {
        Ok(f) => f,
        Err(e) => {
            judge_before(&earlier, &mut out);
            out.add(Status::Unknown, format!("Could not open {name}"), e.to_string());
            report(1.0, "could not be opened".into(), Some(0.0));
            return out;
        }
    };
    let going_on = earlier.surface.read > 0;
    ctx.log(format!("{} {name}", if going_on { "Going on with" } else { "Reading" }));
    let workers = if d.rotational || ["USB", "Card"].contains(&d.bus.as_str()) { 1 } else { 4 };
    let slow = Duration::from_millis(if d.rotational { 1000 } else { 700 });
    let goal = earlier.goal();
    let before = earlier.health.or(health);
    ctx.set_drive(map, |p| p.health = before.clone());
    let (first, spent) = (earlier.surface.read, earlier.surface.seconds);
    let begin = Instant::now();
    let pace = Mutex::new(eta::Reading::new(d.rotational, (first as f64 / goal as f64).min(1.0)));
    let done = AtomicBool::new(false);
    let (s, hottest) = std::thread::scope(|t| {
        let heat = t.spawn(|| {
            let mut hottest = earlier.hottest;
            let mut next = Instant::now();
            while !done.load(Ordering::Relaxed) {
                if Instant::now() >= next {
                    hottest = hottest.max(platform::smart(d).and_then(|h| h.temperature));
                    ctx.set_drive(map, |p| p.hottest = hottest);
                    next = Instant::now() + Duration::from_secs(30);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            hottest.max(platform::smart(d).and_then(|h| h.temperature))
        });
        let stored = Mutex::new(Instant::now());
        let store = |s: &Surface| {
            ctx.set_drive(map, |p| {
                p.surface = s.clone();
                p.surface.seconds = spent + begin.elapsed().as_secs_f64();
            })
        };
        let s = scan(&source, d.size, d.sector.max(512) as u64, percent, workers, slow, earlier.surface, &|| ctx.cancelled(), &|s, tile, state| {
            let part = (s.read as f64 / goal as f64).min(1.0);
            let rate = s.read.saturating_sub(first) as f64 / begin.elapsed().as_secs_f64().max(0.001);
            ctx.set_tile(map, tile, state);
            let mut last = stored.lock().unwrap_or_else(|e| e.into_inner());
            if last.elapsed() > Duration::from_secs(1) {
                *last = Instant::now();
                store(s);
            }
            // The end is only reached after the slow spots were read again.
            let left = pace.lock().unwrap_or_else(|e| e.into_inner()).left(begin.elapsed().as_secs_f64(), part);
            let time = left.map_or(String::new(), |l| format!(", {} left", eta::roughly(l)));
            report(part.min(0.999), format!("{:.1}%, {}/s{time}", part * 100.0, bytes(rate as u64)), left);
        });
        store(&s);
        done.store(true, Ordering::Relaxed);
        (s, heat.join().ok().flatten())
    });
    let spent = spent + begin.elapsed().as_secs_f64();
    if !ctx.cancelled() {
        report(1.0, format!("finished in {}", duration(spent)), Some(0.0));
    }
    out.coverage = Some(format!("{}: {} of {}", d.model, bytes(s.read.min(d.size)), bytes(d.size)));
    describe(&name, d, &s, &mut out);
    if s.read < goal && !s.gone && !s.gave_up && !ctx.cancelled() {
        out.add(Status::Unknown, format!("{name} was not read to the end"), format!("Only {} of {}. Close some programs to free memory and try again.", bytes(s.read), bytes(goal)));
    }
    if let (Some(a), Some(b)) = (&before, platform::smart(d)) {
        smart::judge_change(&name, a, &b, &mut out);
    }
    let mut text = format!("{} read in {}", bytes(s.read.min(d.size)), duration(spent));
    if let Some(t) = hottest {
        text += &format!(", up to {t} °C");
        // Already too warm before the test: the health check says that.
        let limit = smart::too_hot(d.rotational);
        if t >= limit && before.and_then(|h| h.temperature).is_some_and(|b| b < limit) {
            out.advise(Status::Warn, format!("{name} heated up to {t} °C while being read"), "", "Improve the airflow over it or add a heatsink.");
        }
    }
    out.fact(&d.model, text);
    out
}

fn describe(name: &str, d: &Drive, s: &Surface, out: &mut Outcome) {
    let hard: Vec<_> = s.bad.iter().filter(|b| !b.recovered).collect();
    if s.gone {
        out.advise(
            Status::Fail,
            format!("{name} stopped responding during the read"),
            format!("After {}.", bytes(s.read)),
            "Check its cable, slot and power first. If it happens again, back up what you can and replace it.",
        );
        return;
    }
    if !hard.is_empty() {
        let list: Vec<String> = hard.iter().take(20).map(|b| {
            let (at, count) = (b.offset / d.sector as u64, b.len / d.sector as u64);
            if count > 1 { format!("somewhere in sectors {at} to {} ({})", at + count - 1, b.error) } else { format!("sector {at} ({})", b.error) }
        }).collect();
        out.advise(
            Status::Fail,
            format!("{name} has {}{}", plural(hard.len(), "unreadable spot", "unreadable spots"), if s.gave_up { " or more" } else { "" }),
            format!("{}{}", list.join("\n"), if s.gave_up { "\nStopped early so the test doesn't wear out a dying drive." } else { "" }),
            "Back up this drive now, before anything else. Files stored there are already damaged. Then replace the drive.",
        );
    }
    let soft = s.bad.len() - hard.len();
    if soft > 0 {
        out.advise(
            Status::Warn,
            format!("{name} needed several tries at {}", plural(soft, "spot", "spots")),
            "The data came back in the end.",
            "Back up this drive and check the cable. Spots like these often become unreadable.",
        );
    }
    if !s.slow.is_empty() {
        let worst = s.slow.iter().map(|x| x.1).max().unwrap_or_default();
        let many = s.slow.len() as u64 * BLOCK * 200 > s.read; // over 0.5%
        out.add(
            if many || d.rotational { Status::Warn } else { Status::Info },
            format!("{name} was slow twice at {}", plural(s.slow.len(), "spot", "spots")),
            format!("The slowest 4 MB took {} ms. Weak areas do this, but so does a drive busy with other work.", worst.as_millis()),
        );
    }
    if s.bad.is_empty() && s.read > 0 {
        out.add(Status::Pass, format!("{name}: no read errors in {}", bytes(s.read.min(d.size))), "");
    }
}

pub struct DriveHealth;

impl Check for DriveHealth {
    fn id(&self) -> &'static str {
        "drive-health"
    }
    fn name(&self) -> &'static str {
        "Drive health data"
    }
    fn category(&self) -> Category {
        Category::Storage
    }
    fn about(&self) -> &'static str {
        "Reads what each drive records about itself: wear, bad sectors, media errors, temperature. Remembers the values and says if they got worse since the last check. Many USB enclosures hide this. A clean record alone proves little, which is why the surface read exists."
    }

    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
        if !admin_note(out) {
            return Ok(());
        }
        let drives = chosen(ctx);
        anyhow::ensure!(!drives.is_empty(), "No drives found.");
        let mut past = History::load(&history::path());
        for d in &drives {
            if let Some(text) = smart::bad_firmware(&d.model, &d.firmware) {
                out.advise(
                    Status::Warn,
                    format!("{} runs firmware {} with a known fault", d.label(), d.firmware),
                    text,
                    "Back up the drive, then update its firmware with the maker's own program, such as Samsung Magician.",
                );
            }
            match platform::smart(d) {
                Some(h) => {
                    smart::facts(&h, &d.label(), out);
                    smart::judge(&d.label(), &h, d.rotational, out);
                    past.compare(d, &h, chrono::Local::now(), out);
                }
                None => out.add(Status::Unknown, format!("{} gives no health data", d.label()), "Common for USB, RAID and virtual drives."),
            }
        }
        if let Err(e) = past.save(&history::path()) {
            ctx.log(format!("Could not store the drive history: {e}"));
        }
        Ok(())
    }
}

/// Deletes the test folder when the test ends, however it ends.
struct Scratch(PathBuf);

const SCRATCH: &str = "pc-integrity-checker-write-test";

impl Scratch {
    fn new(root: &std::path::Path) -> io::Result<Self> {
        let dir = root.join(SCRATCH);
        // Leftovers from a run that crashed. Only files this test names.
        clean(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(Scratch(dir))
    }
}

fn clean(dir: &std::path::Path) {
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = f.file_name().to_string_lossy().into_owned();
        if name.starts_with("block-") && name.ends_with(".tmp") {
            let _ = std::fs::remove_file(f.path());
        }
    }
    let _ = std::fs::remove_dir(dir);
}

impl Drop for Scratch {
    fn drop(&mut self) {
        clean(&self.0);
    }
}

fn stamp(buf: &mut [u64], position: u64, salt: u64) {
    for (i, w) in buf.iter_mut().enumerate() {
        *w = mix((position + i as u64) ^ salt);
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct WriteResult {
    pub written: u64,
    pub verified: u64,
    /// Offsets of 4 MB blocks that came back different.
    pub wrong: Vec<u64>,
    pub errors: Vec<String>,
}

/// Fills new files with known data, drops caches, and reads everything back.
/// `spoil` lets a test damage the data in between.
pub fn write_test(
    dir: &std::path::Path,
    total: u64,
    stop: &dyn Fn() -> bool,
    tick: &dyn Fn(f64, &str),
    spoil: &dyn Fn(&std::path::Path),
) -> io::Result<WriteResult> {
    const FILE: u64 = 1 << 30;
    let mut r = WriteResult::default();
    let mut mem = LockedMem::new(BLOCK as usize).ok_or_else(|| io::Error::other("out of memory"))?;
    let salt = mix(std::time::UNIX_EPOCH.elapsed().map_or(0, |t| t.as_nanos() as u64) ^ std::process::id() as u64);
    let mut files = vec![];
    let mut at = 0;
    'write: while at < total {
        let path = dir.join(format!("block-{}.tmp", files.len()));
        let file = DirectFile::create_new(&path)?;
        let len = FILE.min(total - at);
        let mut pos = 0;
        while pos < len {
            if stop() {
                break 'write;
            }
            stamp(mem.words(), (at + pos) / 8, salt);
            if let Err(e) = file.write_all_at(mem.bytes(), pos) {
                r.errors.push(format!("Writing at {}: {e}", bytes(at + pos)));
                break;
            }
            pos += BLOCK;
            r.written += BLOCK;
            tick((at + pos) as f64 / total as f64 / 2.0, "writing");
        }
        if let Err(e) = file.flush() {
            r.errors.push(format!("Flushing: {e}"));
        }
        files.push((path, file, at, pos));
        at += len;
        if !r.errors.is_empty() {
            break;
        }
    }
    let mut want = vec![0u64; BLOCK as usize / 8];
    for (path, file, start, len) in &files {
        spoil(path);
        let mut pos = 0;
        while pos < *len && !stop() {
            mem.bytes().fill(0);
            match file.read_at(mem.bytes(), pos) {
                Ok(n) if n as u64 == BLOCK => {
                    stamp(&mut want, (start + pos) / 8, salt);
                    if mem.words() != want.as_slice() {
                        r.wrong.push(start + pos);
                    }
                }
                Ok(n) => r.errors.push(format!("Reading at {}: only {n} bytes", bytes(start + pos))),
                Err(e) => r.errors.push(format!("Reading at {}: {e}", bytes(start + pos))),
            }
            r.verified += BLOCK;
            pos += BLOCK;
            tick(0.5 + r.verified as f64 / total as f64 / 2.0, "reading back");
        }
    }
    Ok(r)
}

pub struct FreeSpaceTest;

impl Check for FreeSpaceTest {
    fn id(&self) -> &'static str {
        "drive-write"
    }
    fn name(&self) -> &'static str {
        "Free-space write test"
    }
    fn category(&self) -> Category {
        Category::Storage
    }
    fn about(&self) -> &'static str {
        "Writes known data into free space, reads it back and compares every byte, then deletes it. Catches drives that corrupt data silently or lie about their size. Uses a little of an SSD's write life."
    }
    fn heavy(&self) -> bool {
        true
    }

    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
        let gb = ctx.opts.write_test_gb;
        if gb == 0 {
            out.add(Status::Skipped, "Turned off", "Set how much to write in the options to use it.");
            return Ok(());
        }
        let volumes = platform::volumes();
        anyhow::ensure!(!volumes.is_empty(), "No writable volumes found.");
        let mut covered = vec![];
        for (n, v) in volumes.iter().enumerate() {
            if ctx.cancelled() {
                break;
            }
            // Always leave room for the system to breathe.
            let keep = (v.total / 20).max(5 << 30);
            let size = (gb << 30).min(v.free.saturating_sub(keep)) / BLOCK * BLOCK;
            if size < 256 << 20 {
                out.add(Status::Skipped, format!("Not enough free space on {}", v.label), "");
                continue;
            }
            let begin = Instant::now();
            let run = Scratch::new(&v.root).and_then(|dir| {
                write_test(
                    &dir.0,
                    size,
                    &|| ctx.cancelled(),
                    &|f, what| ctx.progress((n as f64 + f) / volumes.len() as f64, format!("{} {what} {}", v.label, bytes(size))),
                    &|_| {},
                )
            });
            let r = match run {
                Ok(r) => r,
                Err(e) => {
                    out.add(Status::Unknown, format!("Could not test {}", v.label), e.to_string());
                    continue;
                }
            };
            covered.push(format!("{} {}", v.label, bytes(r.verified)));
            out.fact(format!("Drive {}", v.label.trim_end_matches(':')), format!("{} written and read back in {}", bytes(r.verified), duration(begin.elapsed().as_secs_f64())));
            if !r.wrong.is_empty() {
                out.advise(
                    Status::Fail,
                    format!("{} returned different data than was written", v.label),
                    format!("{} of 4 MB came back wrong, with no error from the drive.", plural(r.wrong.len(), "block", "blocks")),
                    "Stop storing anything important on it. Run the RAM test as well, because bad RAM causes this too. If RAM passes, replace the drive.",
                );
            }
            if !r.errors.is_empty() {
                out.advise(Status::Fail, format!("{} failed while being written or read", v.label), r.errors.iter().take(10).cloned().collect::<Vec<_>>().join("\n"), "Back up this drive.");
            }
            if r.wrong.is_empty() && r.errors.is_empty() && !ctx.cancelled() {
                out.add(Status::Pass, format!("{} {} written, read back and identical", v.label, bytes(r.verified)), "");
            }
        }
        out.coverage = Some(covered.join("; "));
        Ok(())
    }
}

pub struct DriveSpeed;

impl Check for DriveSpeed {
    fn id(&self) -> &'static str {
        "drive-speed"
    }
    fn name(&self) -> &'static str {
        "Drive read speed"
    }
    fn category(&self) -> Category {
        Category::Storage
    }
    fn about(&self) -> &'static str {
        "Measures long reads and small random reads on each drive and compares them with what that type of drive should manage at the least."
    }

    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
        if !admin_note(out) {
            return Ok(());
        }
        let drives = chosen(ctx);
        anyhow::ensure!(!drives.is_empty(), "No drives found.");
        for (n, d) in drives.iter().enumerate() {
            ctx.progress(n as f64 / drives.len() as f64, d.label());
            let file = match DirectFile::open_drive(&d.path) {
                Ok(f) => f,
                Err(e) => {
                    out.add(Status::Unknown, format!("Could not open {}", d.label()), e.to_string());
                    continue;
                }
            };
            let time = Duration::from_secs(3);
            let threads = if d.rotational { 1 } else { 4 };
            let (long, a) = measure(&file, d.size, BLOCK, threads, time, false);
            let (small, b) = measure(&file, d.size, 4096.max(d.sector as u64), 1, time, true);
            if let Some(e) = a.or(b) {
                out.advise(Status::Fail, format!("{} returned an error while being measured", d.label()), e, "Run the drive surface read. It shows how far the damage goes.");
                continue;
            }
            let ms = 1000.0 * 4096.0 / small.max(1.0);
            out.fact(d.label(), format!("{}/s long reads, {ms:.2} ms per small random read", bytes(long as u64)));
            let mb = long / 1e6;
            let floor = match (d.bus.as_str(), d.rotational) {
                ("NVMe", _) => 800.0,
                ("SATA", false) => 200.0,
                ("SATA", true) => 60.0,
                _ => 0.0,
            };
            if mb < floor {
                out.advise(
                    Status::Warn,
                    format!("{} reads at only {mb:.0} MB/s", d.label()),
                    format!("Even an old drive of this type should pass {floor:.0} MB/s."),
                    "Check which slot or port it uses, that it isn't overheating, and that nothing else was using it during the test.",
                );
            } else {
                out.add(Status::Pass, format!("{} reads at {mb:.0} MB/s", d.label()), "");
            }
        }
        Ok(())
    }
}

fn measure(src: &dyn Source, size: u64, block: u64, threads: usize, time: Duration, random: bool) -> (f64, Option<String>) {
    let total = AtomicU64::new(0);
    let next = AtomicU64::new(0);
    let slots = (size / block).max(1);
    let error = Mutex::new(None);
    let begin = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let Some(mut mem) = LockedMem::new(block as usize) else { return };
                while begin.elapsed() < time && error.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let slot = if random { mix(i) % slots } else { (slots / 3 + i) % slots };
                    match src.read_at(mem.bytes(), slot * block) {
                        Ok(n) => {
                            total.fetch_add(n as u64, Ordering::Relaxed);
                        }
                        Err(e) => *error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.to_string()),
                    }
                }
            });
        }
    });
    let rate = total.load(Ordering::Relaxed) as f64 / begin.elapsed().as_secs_f64();
    (rate, error.into_inner().unwrap_or_else(|e| e.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A drive in memory with faults at chosen sectors.
    struct Fake {
        size: u64,
        bad: Vec<u64>,
        flaky: Mutex<Vec<u64>>,
        slow: Option<u64>,
        /// Blocks the drive answers from its own memory once read.
        cache: usize,
        recent: Mutex<Vec<u64>>,
        dies_after: Option<u64>,
        reads: AtomicU64,
        seen: Mutex<std::collections::BTreeSet<u64>>,
    }

    impl Fake {
        fn new(size: u64) -> Self {
            Fake { size, bad: vec![], flaky: Mutex::default(), slow: None, cache: 0, recent: Mutex::default(), dies_after: None, reads: AtomicU64::new(0), seen: Mutex::default() }
        }
        fn scan(&self, percent: u32) -> Surface {
            scan(self, self.size, 512, percent, 3, Duration::from_millis(30), Surface::default(), &|| false, &|_, _, _| {})
        }
    }

    impl Source for Fake {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            let end = offset + buf.len() as u64;
            assert!(end <= self.size, "read past the end");
            assert!(offset.is_multiple_of(512) && buf.len().is_multiple_of(512), "unaligned read");
            let n = self.reads.fetch_add(1, Ordering::Relaxed);
            if self.dies_after.is_some_and(|d| n >= d) {
                return Err(io::Error::other("device gone"));
            }
            self.seen.lock().unwrap().insert(offset);
            let hit = |s: &u64| s * 512 >= offset && s * 512 < end;
            let cached = {
                let mut r = self.recent.lock().unwrap();
                let known = r.contains(&offset);
                r.push(offset);
                let old = r.len().saturating_sub(self.cache);
                r.drain(..old);
                known
            };
            if self.slow.as_ref().is_some_and(hit) && !cached {
                std::thread::sleep(Duration::from_millis(40));
            }
            if self.bad.iter().any(hit) {
                return Err(io::Error::other("CRC error"));
            }
            let mut flaky = self.flaky.lock().unwrap();
            if buf.len() == 512 || !flaky.iter().any(hit) {
                if let Some(i) = flaky.iter().position(hit) {
                    flaky.remove(i);
                    return Err(io::Error::other("CRC error"));
                }
                return Ok(buf.len());
            }
            Err(io::Error::other("CRC error"))
        }
    }

    #[test]
    fn a_full_scan_touches_every_block_including_a_short_tail() {
        let d = Fake::new(10 * BLOCK + 1536);
        let s = d.scan(100);
        assert_eq!(s.read, d.size);
        assert!(s.bad.is_empty() && !s.gave_up);
        assert_eq!(d.seen.lock().unwrap().len(), 11);
    }

    #[test]
    fn bad_sectors_are_located_exactly() {
        let mut d = Fake::new(8 * BLOCK);
        d.bad = vec![0, 9001, 9002, 8 * BLOCK / 512 - 1];
        let s = d.scan(100);
        let at: Vec<u64> = s.bad.iter().filter(|b| !b.recovered).map(|b| b.offset / 512).collect();
        assert_eq!(at, d.bad);
        assert!(s.bad.iter().all(|b| b.len == 512));
    }

    #[test]
    fn a_sector_that_reads_on_retry_is_a_warning_not_a_failure() {
        let d = Fake::new(4 * BLOCK);
        d.flaky.lock().unwrap().push(5000);
        let s = d.scan(100);
        assert_eq!(s.bad.len(), 1);
        assert!(s.bad[0].recovered);
        assert_eq!(s.bad[0].offset, 5000 * 512);
    }

    #[test]
    fn slow_spots_are_reported() {
        let mut d = Fake::new(4 * BLOCK);
        d.slow = Some(BLOCK / 512 + 3);
        let s = d.scan(100);
        assert_eq!(s.slow.iter().map(|x| x.0).collect::<Vec<_>>(), [BLOCK]);
    }

    #[test]
    fn the_drives_own_cache_does_not_hide_a_slow_spot() {
        let mut d = Fake::new(400 * BLOCK);
        d.cache = 16;
        d.slow = Some(399 * BLOCK / 512);
        assert_eq!(d.scan(100).slow.len(), 1);
    }

    #[test]
    fn a_drive_that_is_slow_everywhere_has_no_slow_spots() {
        struct Stick;
        impl Source for Stick {
            fn read_at(&self, buf: &mut [u8], _: u64) -> io::Result<usize> {
                std::thread::sleep(Duration::from_millis(8));
                Ok(buf.len())
            }
        }
        let s = scan(&Stick, 6 * BLOCK, 512, 100, 1, Duration::from_millis(4), Surface::default(), &|| false, &|_, _, _| {});
        assert!(s.slow.is_empty() && s.read == 6 * BLOCK);
    }

    #[test]
    fn stopping_early_does_not_turn_a_bad_spot_into_a_good_one() {
        let mut d = Fake::new(BLOCK);
        d.bad = vec![100];
        let reads = &d.reads;
        let stop = || reads.load(Ordering::Relaxed) >= 3;
        let s = scan(&d, d.size, 512, 100, 1, Duration::from_secs(1), Surface::default(), &stop, &|_, _, _| {});
        assert!(s.bad.iter().any(|b| !b.recovered), "{:?}", s.bad);
    }

    #[test]
    fn an_interrupted_scan_goes_on_where_it_was() {
        let mut d = Fake::new(40 * BLOCK + 1536);
        d.bad = vec![9, 30 * BLOCK / 512 + 5];
        d.slow = Some(3 * BLOCK / 512);
        let blocks_read = Mutex::new(0);
        let stop = || *blocks_read.lock().unwrap() >= 12;
        let part = scan(&d, d.size, 512, 100, 3, Duration::from_millis(30), Surface::default(), &stop, &|_, _, _| *blocks_read.lock().unwrap() += 1);
        assert!(!part.finished && part.next >= 12 && part.next < 20, "{}", part.next);
        let part: Surface = serde_json::from_slice(&serde_json::to_vec(&part).unwrap()).unwrap();
        d.seen.lock().unwrap().clear();
        let s = scan(&d, d.size, 512, 100, 3, Duration::from_millis(30), part.clone(), &|| false, &|_, _, _| {});
        assert!(s.finished);
        assert_eq!(s.read, d.size, "nothing is counted twice");
        assert_eq!(s.bad.iter().map(|b| b.offset / 512).collect::<Vec<_>>(), d.bad);
        assert_eq!(s.slow.len(), 1, "a slow spot from the first part is still checked");
        let seen = d.seen.lock().unwrap();
        // The slow spot and the reads that empty the cache are allowed.
        assert!((part.next as u64..41).all(|b| seen.contains(&(b * BLOCK))));
        drop(seen);
        d.reads.store(0, Ordering::Relaxed);
        assert_eq!(scan(&d, d.size, 512, 100, 3, Duration::from_millis(30), s, &|| false, &|_, _, _| {}).read, d.size);
        assert_eq!(d.reads.load(Ordering::Relaxed), 0, "a finished drive is not read again");
    }

    #[test]
    fn a_read_error_shows_up_in_the_speed_test() {
        let mut d = Fake::new(8 * BLOCK);
        d.bad = (0..8 * BLOCK / 512).collect();
        assert!(measure(&d, d.size, BLOCK, 2, Duration::from_millis(50), false).1.is_some());
    }

    #[test]
    fn a_dying_drive_is_left_alone_after_enough_errors() {
        let mut d = Fake::new(8 * BLOCK);
        d.bad = (1000..3000).collect();
        let s = d.scan(100);
        assert!(s.gave_up && !s.gone);
        assert!(s.bad.len() < MAX_BAD + 10);
    }

    #[test]
    fn a_vanished_drive_is_not_mistaken_for_bad_sectors() {
        let mut d = Fake::new(64 * BLOCK);
        d.dies_after = Some(5);
        assert!(d.scan(100).gone);
    }

    #[test]
    fn several_drives_are_read_at_once_and_judged_apart() {
        // A plain file opens the same way a drive does.
        let path = std::env::temp_dir().join(format!("pcic-drive-{}.bin", std::process::id()));
        std::fs::write(&path, vec![7u8; 3 * BLOCK as usize]).unwrap();
        let drive = |path: &str, size| Drive {
            path: path.into(),
            model: "Test".into(),
            serial: String::new(),
            firmware: String::new(),
            bus: "Test".into(),
            size,
            sector: 4096,
            rotational: false,
            removable: false,
        };
        let real = path.to_string_lossy().into_owned();
        let ctx = Ctx::new(Options::deep());
        let r = read_all(&ctx, &[drive(&real, 3 * BLOCK), drive("/no/such/drive", BLOCK), drive(&real, 5 * BLOCK)], 100);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(r[0].worst(), Status::Pass, "{:?}", r[0]);
        assert_eq!(r[1].worst(), Status::Unknown);
        assert_eq!(r[2].worst(), Status::Fail, "the last blocks are missing");
        let live = ctx.live();
        assert_eq!(live.maps.len(), 3);
        assert_eq!(live.fraction, 1.0);
        assert!(live.maps[0].tiles.contains(&Tile::Good) && live.maps[2].tiles.contains(&Tile::Bad));
        assert!(live.maps[0].title.contains("finished"));

        // Going on: the finished drive is done, and an unplugged one is not forgotten.
        let state = ctx.drives();
        assert!(state[0].surface.finished && state[0].part() == 1.0);
        let ctx = Ctx::new(Options::deep());
        ctx.set_drives(state);
        let r = read_all(&ctx, &[drive("/no/such/drive", BLOCK)], 100);
        assert_eq!(r.iter().map(Outcome::worst).collect::<Vec<_>>(), [Status::Unknown, Status::Pass, Status::Fail]);
    }

    #[test]
    fn a_sample_covers_both_ends() {
        let b = blocks(1000 * BLOCK, 10);
        assert_eq!((b[0], *b.last().unwrap(), b.len()), (0, 999, 100));
        assert_eq!(blocks(10 * BLOCK, 1).len(), 10);
    }

    #[test]
    fn write_test_finds_silent_corruption_and_cleans_up() {
        let root = std::env::temp_dir().join(format!("pcic-w-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        {
            let dir = Scratch::new(&root).unwrap();
            let r = write_test(&dir.0, 4 * BLOCK, &|| false, &|_, _| {}, &|_| {}).unwrap();
            assert_eq!((r.verified, r.wrong.len(), r.errors.len()), (4 * BLOCK, 0, 0));
        }
        {
            let dir = Scratch::new(&root).unwrap();
            let r = write_test(&dir.0, 4 * BLOCK, &|| false, &|_, _| {}, &|p| {
                use std::io::{Seek, Write};
                let mut f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
                f.seek(io::SeekFrom::Start(BLOCK * 2 + 77)).unwrap();
                f.write_all(&[0xEE; 3]).unwrap();
                f.sync_all().unwrap();
            })
            .unwrap();
            assert_eq!(r.wrong, [2 * BLOCK]);
        }
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0, "nothing may be left behind");
        std::fs::remove_dir(&root).unwrap();
    }
}
