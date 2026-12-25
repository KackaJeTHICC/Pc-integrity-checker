//! RAM test. Takes as much free memory as the system gives up, locks it so it
//! can't be paged out, and runs the pattern families memtest86 made standard.

use crate::engine::{Check, Ctx};
use crate::model::*;
use crate::platform::{self, LockedMem};
use crate::util::{bytes, duration, mix, plural};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const CHUNK: usize = 64 << 20;
const KEEP_ERRORS: usize = 64;
/// Past this point more errors add nothing, and counting them takes ages.
const ENOUGH_ERRORS: u64 = 100_000;

/// The value every word should hold, computed from its index alone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pattern {
    /// The same word everywhere, inverted on every other word if `alternate`.
    Fill { word: u64, alternate: bool },
    /// Each word holds its own index. Finds address line faults, where two
    /// addresses reach the same cell.
    Address { invert: bool },
    Random { seed: u64, invert: bool },
}

impl Pattern {
    pub fn inverse(self) -> Pattern {
        match self {
            Pattern::Fill { word, alternate } => Pattern::Fill { word: !word, alternate },
            Pattern::Address { invert } => Pattern::Address { invert: !invert },
            Pattern::Random { seed, invert } => Pattern::Random { seed, invert: !invert },
        }
    }

    /// Runs `body` with this pattern as a plain closure, so each loop is
    /// compiled for each pattern instead of matching on every word.
    #[inline(always)]
    fn with<R>(self, body: impl PatternBody<R>) -> R {
        match self {
            Pattern::Fill { word, alternate: false } => body.run(move |_| word),
            Pattern::Fill { word, alternate: true } => {
                body.run(move |i| word ^ (i & 1).wrapping_neg())
            }
            Pattern::Address { invert } => {
                let mask = (invert as u64).wrapping_neg();
                body.run(move |i| i ^ mask)
            }
            Pattern::Random { seed, invert } => {
                let mask = (invert as u64).wrapping_neg();
                body.run(move |i| mix(i ^ seed) ^ mask)
            }
        }
    }
}

trait PatternBody<R> {
    fn run(self, value: impl Fn(u64) -> u64 + Copy) -> R;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BadWord {
    pub index: u64,
    pub address: usize,
    pub expected: u64,
    pub actual: u64,
    /// Reading it again gave the right value, so the cell held good data and
    /// the transfer went wrong.
    pub transient: bool,
}

#[derive(Default)]
pub struct Errors {
    pub count: AtomicU64,
    pub bits: AtomicU64,
    pub kept: Mutex<Vec<BadWord>>,
}

impl Errors {
    #[cold]
    #[inline(never)]
    fn record(&self, word: *const u64, index: u64, expected: u64, actual: u64) {
        self.bits.fetch_or(expected ^ actual, Ordering::Relaxed);
        // Only the first few errors get a closer look, because it is slow.
        if self.count.fetch_add(1, Ordering::Relaxed) >= KEEP_ERRORS as u64 {
            return;
        }
        let mut transient = false;
        for _ in 0..4 {
            flush(word);
            if unsafe { word.read_volatile() } == expected {
                transient = true;
            }
        }
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if kept.len() < KEEP_ERRORS {
            kept.push(BadWord { index, address: word as usize, expected, actual, transient });
        }
    }
}

/// Pushes a line out of the CPU caches so the next read comes from the module.
#[inline(always)]
fn flush(p: *const u64) {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        std::arch::x86_64::_mm_clflush(p as *const u8);
        std::arch::x86_64::_mm_mfence();
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = p;
}

/// Writes around the caches, straight to memory.
#[inline(always)]
fn store(p: *mut u64, v: u64) {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        std::arch::x86_64::_mm_stream_si64(p as *mut i64, v as i64);
    }
    #[cfg(not(target_arch = "x86_64"))]
    unsafe {
        p.write_volatile(v);
    }
}

#[inline(always)]
fn fence() {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        std::arch::x86_64::_mm_sfence();
    }
    std::sync::atomic::fence(Ordering::SeqCst);
}

struct Fill<'a>(&'a mut [u64], u64);
impl PatternBody<()> for Fill<'_> {
    #[inline(always)]
    fn run(self, value: impl Fn(u64) -> u64 + Copy) {
        for (i, w) in self.0.iter_mut().enumerate() {
            store(w, value(self.1 + i as u64));
        }
        fence();
    }
}

struct Verify<'a>(&'a [u64], u64, &'a Errors);
impl PatternBody<()> for Verify<'_> {
    #[inline(always)]
    fn run(self, value: impl Fn(u64) -> u64 + Copy) {
        let Verify(words, base, errors) = self;
        for (b, block) in std::hint::black_box(words).chunks(512).enumerate() {
            let start = base + b as u64 * 512;
            let mut diff = 0;
            for (i, w) in block.iter().enumerate() {
                diff |= w ^ value(start + i as u64);
            }
            if diff != 0 {
                // The fast loop saw a wrong value. Look again word by word. If
                // it has vanished by now, still count it: it was wrong once.
                let mut found = false;
                for (i, w) in block.iter().enumerate() {
                    let want = value(start + i as u64);
                    let got = unsafe { (w as *const u64).read_volatile() };
                    if got != want {
                        found = true;
                        errors.record(w, start + i as u64, want, got);
                    }
                }
                if !found {
                    let want = value(start);
                    errors.record(block.as_ptr(), start, want, want ^ diff);
                }
            }
        }
    }
}

/// Reads each word, checks it and writes its inverse right away, which couples
/// each cell with its neighbours changing around it.
struct Invert<'a>(&'a mut [u64], u64, &'a Errors, bool);
impl PatternBody<()> for Invert<'_> {
    #[inline(always)]
    fn run(self, value: impl Fn(u64) -> u64 + Copy) {
        let Invert(words, base, errors, down) = self;
        let n = words.len();
        let p = words.as_mut_ptr();
        for k in 0..n {
            let i = if down { n - 1 - k } else { k };
            unsafe {
                let w = p.add(i);
                let want = value(base + i as u64);
                let got = w.read_volatile();
                if got != want {
                    errors.record(w, base + i as u64, want, got);
                }
                w.write_volatile(!want);
            }
        }
    }
}

#[inline(never)]
pub fn fill(words: &mut [u64], base: u64, p: Pattern) {
    p.with(Fill(words, base))
}

#[inline(never)]
pub fn verify(words: &[u64], base: u64, p: Pattern, errors: &Errors) {
    p.with(Verify(words, base, errors))
}

#[inline(never)]
pub fn invert(words: &mut [u64], base: u64, p: Pattern, down: bool, errors: &Errors) {
    p.with(Invert(words, base, errors, down))
}

const STRIDE: usize = 20;

/// Every 20th word gets the pattern, then everything else is overwritten twice
/// with the inverse. Defeats caches and prefetch, and disturbs the neighbours.
#[inline(never)]
pub fn stride_write(words: &mut [u64], offset: usize, word: u64) {
    for w in words.iter_mut().skip(offset).step_by(STRIDE) {
        store(w, word);
    }
    for _ in 0..2 {
        for (i, w) in words.iter_mut().enumerate() {
            if i % STRIDE != offset {
                store(w, !word);
            }
        }
        fence();
    }
}

#[inline(never)]
pub fn stride_verify(words: &[u64], base: u64, offset: usize, word: u64, errors: &Errors) {
    for (i, w) in words.iter().enumerate().skip(offset).step_by(STRIDE) {
        let got = unsafe { (w as *const u64).read_volatile() };
        if got != word {
            errors.record(w, base + i as u64, word, got);
        }
    }
}

/// One step over all of the memory under test.
#[derive(Clone, Copy, Debug)]
enum Step {
    Fill(Pattern),
    Verify(Pattern),
    Invert(Pattern, bool),
    /// Copy the first half of each block over the second half.
    BlockMove(u64),
    BlockVerify(u64),
    StrideWrite(usize, u64),
    StrideVerify(usize, u64),
    Fade(Duration),
}

impl Step {
    /// Rough cost relative to one plain pass, for the progress bar.
    fn weight(self) -> f64 {
        match self {
            Step::StrideWrite(..) => 2.5,
            Step::StrideVerify(..) => 0.6,
            Step::Fade(_) => 0.0,
            _ => 1.0,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Step::Fill(_) => "writing patterns",
            Step::Verify(_) => "reading back",
            Step::Invert(..) => "moving inversions",
            Step::BlockMove(_) | Step::BlockVerify(_) => "block moves",
            Step::StrideWrite(..) | Step::StrideVerify(..) => "neighbour disturbance",
            Step::Fade(_) => "holding data to see if bits fade",
        }
    }

    fn apply(self, words: &mut [u64], base: u64, errors: &Errors) {
        match self {
            Step::Fill(p) => fill(words, base, p),
            Step::Verify(p) => verify(words, base, p, errors),
            Step::Invert(p, down) => invert(words, base, p, down, errors),
            Step::BlockMove(seed) => {
                let half = words.len() / 2;
                let (a, b) = words.split_at_mut(half);
                fill(a, base, Pattern::Random { seed, invert: false });
                std::hint::black_box(b).copy_from_slice(std::hint::black_box(a));
            }
            Step::BlockVerify(seed) => {
                let half = words.len() / 2;
                verify(&words[half..], base, Pattern::Random { seed, invert: false }, errors);
            }
            Step::StrideWrite(offset, word) => stride_write(words, offset, word),
            Step::StrideVerify(offset, word) => stride_verify(words, base, offset, word, errors),
            Step::Fade(_) => {}
        }
    }
}

fn plan(pass: u32, fade: u64) -> Vec<Step> {
    let mut steps = vec![];
    for invert in [false, true] {
        let p = Pattern::Address { invert };
        steps.extend([Step::Fill(p), Step::Verify(p)]);
    }
    // Moving inversions: solid, checkerboard, then one walking bit per pass.
    let walking = 0x0101_0101_0101_0101u64 << (pass % 8);
    for word in [0, 0x5555_5555_5555_5555, walking] {
        let p = Pattern::Fill { word, alternate: false };
        steps.extend([
            Step::Fill(p),
            Step::Invert(p, false),
            Step::Invert(p.inverse(), true),
            Step::Verify(p),
        ]);
    }
    let p = Pattern::Fill { word: 0xAAAA_AAAA_AAAA_AAAA, alternate: true };
    steps.extend([Step::Fill(p), Step::Verify(p)]);

    let seed = mix(0xC0FF_EE00 + pass as u64);
    let p = Pattern::Random { seed, invert: false };
    steps.extend([
        Step::Fill(p),
        Step::Invert(p, false),
        Step::Verify(p.inverse()),
        Step::BlockMove(seed ^ 1),
        Step::BlockVerify(seed ^ 1),
    ]);
    let offset = (pass as usize * 7) % STRIDE;
    let word = mix(seed);
    steps.extend([Step::StrideWrite(offset, word), Step::StrideVerify(offset, word)]);
    if fade > 0 {
        for word in [0, u64::MAX] {
            let p = Pattern::Fill { word, alternate: false };
            steps.extend([Step::Fill(p), Step::Fade(Duration::from_secs(fade)), Step::Verify(p)]);
        }
    }
    steps
}

/// Sends every chunk through `step` on all threads and waits for the last one.
fn sweep(mem: &mut [LockedMem], threads: usize, step: Step, errors: &Errors, stop: &(dyn Fn(usize) -> bool + Sync)) {
    let chunks: Vec<Mutex<&mut [u64]>> = mem.iter_mut().map(|m| Mutex::new(m.words())).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(chunk) = chunks.get(i) else { break };
                    if stop(i) {
                        break;
                    }
                    let mut words = chunk.lock().unwrap_or_else(|e| e.into_inner());
                    step.apply(&mut words, (i * CHUNK / 8) as u64, errors);
                }
            });
        }
    });
}

pub struct Tested {
    pub bytes: u64,
    pub locked: bool,
    pub passes_done: u32,
    pub traffic: u64,
}

/// Runs the test on `target` bytes until the passes are done, `until` is
/// reached or the run is cancelled.
pub fn run_test(
    ctx: &Ctx,
    target: u64,
    passes: u32,
    fade: u64,
    until: Option<Instant>,
    errors: &Errors,
    report: &(dyn Fn(f64, String) + Sync),
) -> anyhow::Result<Tested> {
    let reserve = reserve();
    let mut mem = vec![];
    let mut locked = true;
    let want = (target as usize / CHUNK).max(1);
    while mem.len() < want && !ctx.cancelled() {
        if platform::memory().available < reserve + CHUNK as u64 {
            break;
        }
        let Some(m) = LockedMem::new(CHUNK) else { break };
        locked &= m.locked;
        mem.push(m);
        if mem.len().is_multiple_of(8) {
            report(0.0, format!("Claiming memory: {}", bytes((mem.len() * CHUNK) as u64)));
        }
    }
    anyhow::ensure!(!mem.is_empty(), "Not enough free memory. Close some programs and try again.");
    let size = (mem.len() * CHUNK) as u64;
    let threads = platform::cpus().iter().map(|c| c.core).collect::<std::collections::HashSet<_>>().len();
    let plans: Vec<_> = (0..passes).map(|p| plan(p, fade)).collect();
    let total: f64 = plans.iter().flatten().map(|s| s.weight()).sum();
    let mut done = 0.0;
    let mut traffic = 0.0;
    let mut passes_done = 0;
    let hopeless = || errors.count.load(Ordering::Relaxed) > ENOUGH_ERRORS;
    let over = || ctx.cancelled() || hopeless() || until.is_some_and(|t| Instant::now() >= t);
    'all: for (pass, steps) in plans.iter().enumerate() {
        for step in steps {
            if over() {
                break 'all;
            }
            let bad = errors.count.load(Ordering::Relaxed);
            let note = if bad > 0 { format!(", {bad} errors so far") } else { String::new() };
            let text = format!("{}, pass {} of {passes}, {}{note}", bytes(size), pass + 1, step.label());
            if let Step::Fade(time) = step {
                report(done / total, text);
                ctx.sleep(*time);
                continue;
            }
            let count = mem.len() as f64;
            sweep(&mut mem, threads, *step, errors, &|i| {
                report((done + step.weight() * i as f64 / count) / total, text.clone());
                over()
            });
            done += step.weight();
            traffic += step.weight() * size as f64;
        }
        if over() {
            break;
        }
        passes_done += 1;
    }
    Ok(Tested { bytes: size, locked, passes_done, traffic: traffic as u64 })
}

/// Memory left alone so the PC stays usable while the test runs.
fn reserve() -> u64 {
    (platform::memory().total / 16).clamp(512 << 20, 2 << 30)
}

/// Turns raw errors into something a person can act on.
pub fn explain(errors: &Errors, out: &mut Outcome) {
    let count = errors.count.load(Ordering::Relaxed);
    if count == 0 {
        return;
    }
    let bits = errors.bits.load(Ordering::Relaxed);
    let kept = errors.kept.lock().unwrap_or_else(|e| e.into_inner());
    let lines: Vec<String> = (0..64).filter(|b| bits >> b & 1 == 1).map(|b: u32| b.to_string()).collect();
    let mut detail = if count > ENOUGH_ERRORS { "Stopped early, because this many errors leave no doubt. ".to_string() } else { String::new() };
    detail += &if lines.len() <= 8 {
        format!("Only data bit {} ever went wrong. That pattern points at one chip or one bad contact. ", lines.join(", "))
    } else {
        format!("{} of 64 data bits went wrong. ", lines.len())
    };
    let transient = kept.iter().filter(|k| k.transient).count();
    if transient * 2 > kept.len() {
        detail += "Most words read correctly on a second try, so the cells hold data but the transfer fails. That is typical of too much speed or too little voltage. ";
    } else {
        detail += "Wrong words stayed wrong when read again. ";
    }
    for k in kept.iter().take(5) {
        detail += &format!("\nword {:#x}: wrote {:016x}, read {:016x}", k.index, k.expected, k.actual);
    }
    out.advise(
        Status::Fail,
        format!("RAM returned wrong data {}", plural(count as usize, "time", "times")),
        detail,
        "Turn off XMP/EXPO and any overclock in the BIOS and run this again. If errors remain, test one stick at a time to find the bad one, then try that stick in another slot. Don't trust this PC with important files until it passes.",
    );
}

pub struct RamTest;

impl Check for RamTest {
    fn id(&self) -> &'static str {
        "ram-test"
    }
    fn name(&self) -> &'static str {
        "RAM pattern test"
    }
    fn category(&self) -> Category {
        Category::Memory
    }
    fn about(&self) -> &'static str {
        "Writes and re-reads patterns across all the memory it can claim. Memory in use by Windows and open programs can't be tested this way, so close everything first."
    }
    fn heavy(&self) -> bool {
        true
    }

    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
        let started = Instant::now();
        let before = platform::memory();
        let free = before.available.saturating_sub(reserve());
        let target = free / 100 * ctx.opts.ram_percent as u64;
        let errors = Errors::default();
        let t = run_test(ctx, target, ctx.opts.ram_passes, ctx.opts.ram_fade_seconds, None, &errors, &|f, m| {
            ctx.progress(f, m)
        })?;
        let share = t.bytes as f64 * 100.0 / before.total as f64;
        out.coverage = Some(format!(
            "{} of {} ({share:.0}%), {} of {} passes",
            bytes(t.bytes),
            bytes(before.total),
            t.passes_done,
            ctx.opts.ram_passes
        ));
        out.fact("Data moved", bytes(t.traffic));
        out.fact("Time", duration(started.elapsed().as_secs_f64()));
        explain(&errors, out);
        if errors.count.load(Ordering::Relaxed) == 0 && t.passes_done > 0 {
            out.add(Status::Pass, format!("{} tested without an error", bytes(t.bytes)), "");
        }
        if !t.locked {
            out.add(
                Status::Info,
                "Part of the memory could not be locked",
                "The system may have moved some of it to disk during the test, which makes the test weaker.",
            );
        }
        if share < 95.0 {
            out.advise(
                Status::Info,
                format!("{:.0}% of the RAM was not tested", 100.0 - share),
                "The operating system and open programs were using it. No program can test that part while the system runs.",
                "To test all of it, use the \"Test all RAM at next restart\" button on the Tools page, or boot MemTest86+ from a USB stick.",
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Pattern; 7] = [
        Pattern::Fill { word: 0, alternate: false },
        Pattern::Fill { word: 0xAAAA_AAAA_AAAA_AAAA, alternate: true },
        Pattern::Address { invert: false },
        Pattern::Address { invert: true },
        Pattern::Random { seed: 7, invert: false },
        Pattern::Random { seed: 7, invert: true },
        Pattern::Fill { word: 0x0101_0101_0101_0101, alternate: false },
    ];

    fn count(e: &Errors) -> u64 {
        e.count.load(Ordering::Relaxed)
    }

    #[test]
    fn good_memory_has_no_errors() {
        let mut m = vec![0u64; 5000];
        for p in ALL {
            let e = Errors::default();
            fill(&mut m, 99, p);
            verify(&m, 99, p, &e);
            invert(&mut m, 99, p, false, &e);
            verify(&m, 99, p.inverse(), &e);
            invert(&mut m, 99, p.inverse(), true, &e);
            verify(&m, 99, p, &e);
            assert_eq!(count(&e), 0, "{p:?}");
        }
    }

    #[test]
    fn a_single_flipped_bit_is_found_and_located() {
        for p in ALL {
            for at in [0usize, 511, 512, 4999] {
                let mut m = vec![0u64; 5000];
                let e = Errors::default();
                fill(&mut m, 0, p);
                m[at] ^= 1 << 37;
                verify(&m, 0, p, &e);
                assert_eq!(count(&e), 1, "{p:?} at {at}");
                assert_eq!(e.bits.load(Ordering::Relaxed), 1 << 37);
                let k = e.kept.lock().unwrap()[0];
                assert_eq!(k.index, at as u64);
                assert!(!k.transient);
            }
        }
    }

    #[test]
    fn moving_inversion_catches_a_bad_word_in_both_directions() {
        for down in [false, true] {
            let p = Pattern::Fill { word: 0, alternate: false };
            let mut m = vec![0u64; 1000];
            let e = Errors::default();
            fill(&mut m, 0, p);
            m[640] = 4;
            invert(&mut m, 0, p, down, &e);
            assert_eq!(count(&e), 1);
        }
    }

    #[test]
    fn address_pattern_finds_two_addresses_sharing_a_cell() {
        let mut m = vec![0u64; 4096];
        let e = Errors::default();
        let p = Pattern::Address { invert: false };
        fill(&mut m, 0, p);
        m[100] = m[100 + 2048]; // address line 11 stuck
        verify(&m, 0, p, &e);
        assert_eq!(e.bits.load(Ordering::Relaxed), 2048);
    }

    #[test]
    fn stride_test_checks_only_its_own_words() {
        for offset in 0..STRIDE {
            let mut m = vec![0u64; 1003];
            let e = Errors::default();
            stride_write(&mut m, offset, 0xF0F0);
            stride_verify(&m, 0, offset, 0xF0F0, &e);
            assert_eq!(count(&e), 0);
            m[offset + STRIDE * 3] ^= 1;
            stride_verify(&m, 0, offset, 0xF0F0, &e);
            assert_eq!(count(&e), 1);
        }
    }

    #[test]
    fn block_move_detects_corruption_in_the_copy() {
        let mut m = vec![0u64; 2048];
        let e = Errors::default();
        Step::BlockMove(5).apply(&mut m, 0, &e);
        Step::BlockVerify(5).apply(&mut m, 0, &e);
        assert_eq!(count(&e), 0);
        m[1500] ^= 8;
        Step::BlockVerify(5).apply(&mut m, 0, &e);
        assert_eq!(count(&e), 1);
    }

    #[test]
    fn the_full_plan_runs_clean_on_real_memory() {
        let ctx = Ctx::new(Options::quick());
        let e = Errors::default();
        let t = run_test(&ctx, 128 << 20, 1, 0, None, &e, &|_, _| {}).unwrap();
        assert_eq!((t.bytes, t.passes_done, count(&e)), (128 << 20, 1, 0));
    }

    #[test]
    fn one_bad_bit_is_explained_as_one_chip() {
        let e = Errors::default();
        let w = 0u64;
        e.record(&w, 3, 16, 0);
        let mut out = Outcome::default();
        explain(&e, &mut out);
        assert_eq!(out.worst(), Status::Fail);
        assert!(out.findings[0].detail.contains("data bit 4"));
    }
}
