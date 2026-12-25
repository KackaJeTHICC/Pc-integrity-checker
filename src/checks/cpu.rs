//! CPU tests. Every core repeats calculations whose answers must be identical
//! each time and on every core. A stable CPU never disagrees with itself.

use crate::engine::{Check, Ctx};
use crate::model::*;
use crate::platform::{self, Cpu};
use crate::util::{bytes, mix, plural};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

type Kernel = fn(&mut Vec<u64>) -> u64;

/// Integer unit: multiply, divide, shift, carry chains.
fn integer(_: &mut Vec<u64>) -> u64 {
    let mut a = std::hint::black_box(0x1234_5678_9ABC_DEF1u64);
    let mut b = 0xFEDC_BA98_7654_3211u64;
    for i in 1..60_000u64 {
        let wide = a as u128 * b as u128;
        a = (wide as u64) ^ ((wide >> 64) as u64).rotate_left((i & 63) as u32);
        b = b.wrapping_add(a / (i | 1)).rotate_right(a.count_ones()) ^ (a % (i + 7));
        b |= 1;
    }
    a ^ b
}

/// Divider and square root, scalar floating point.
fn divide(_: &mut Vec<u64>) -> u64 {
    let mut x = std::hint::black_box(1.000_000_1f64);
    let mut h = 0u64;
    for i in 1..40_000u64 {
        x = (x * 1.618_033_988 + 1.0 / i as f64).sqrt() / 0.987_654_321 + 0.25;
        h = h.rotate_left(5) ^ x.to_bits();
    }
    h
}

const N: usize = 48;

/// Dense matrix products, the hottest thing a CPU can do. Compiled once per
/// instruction set, so AVX2 and AVX-512 units each get loaded.
#[inline(always)]
fn matrix(fma: bool) -> u64 {
    let mut a = [[0f64; N]; N];
    let mut b = [[0f64; N]; N];
    for i in 0..N {
        for j in 0..N {
            a[i][j] = (mix((i * N + j) as u64) >> 12) as f64 / (1u64 << 52) as f64 - 0.5;
            b[i][j] = (mix((i * N + j) as u64 ^ 77) >> 12) as f64 / (1u64 << 52) as f64 - 0.5;
        }
    }
    let (mut a, b) = (std::hint::black_box(a), std::hint::black_box(b));
    for _ in 0..12 {
        let mut c = [[0f64; N]; N];
        for i in 0..N {
            for k in 0..N {
                let f = a[i][k];
                for j in 0..N {
                    c[i][j] = if fma { f.mul_add(b[k][j], c[i][j]) } else { f * b[k][j] + c[i][j] };
                }
            }
        }
        for row in c.iter_mut().flatten() {
            *row *= 0.45;
        }
        a = c;
    }
    a.iter().flatten().fold(0, |h, v| mix(h ^ v.to_bits()))
}

fn matrix_plain(_: &mut Vec<u64>) -> u64 {
    matrix(false)
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx2,fma")]
    fn avx2_inner() -> u64 {
        super::matrix(true)
    }
    pub fn avx2(_: &mut Vec<u64>) -> u64 {
        // Only listed after the CPU reported AVX2 and FMA.
        unsafe { avx2_inner() }
    }

    #[target_feature(enable = "avx512f,avx512dq,avx512vl,fma")]
    fn avx512_inner() -> u64 {
        super::matrix(true)
    }
    pub fn avx512(_: &mut Vec<u64>) -> u64 {
        unsafe { avx512_inner() }
    }

    #[target_feature(enable = "aes,sse2")]
    fn aes_inner() -> u64 {
        let key = _mm_set_epi64x(0x0F0E_0D0C_0B0A_0908, 0x0706_0504_0302_0100);
        let mut lanes = [_mm_set1_epi64x(1), _mm_set1_epi64x(2), _mm_set1_epi64x(3), _mm_set1_epi64x(4)];
        for _ in 0..30_000 {
            for lane in &mut lanes {
                // Encrypt then undo, so both directions of the unit are used.
                let e = _mm_aesenc_si128(*lane, key);
                let d = _mm_aesdec_si128(e, key);
                *lane = _mm_add_epi64(_mm_xor_si128(e, d), key);
            }
        }
        let x = _mm_xor_si128(_mm_xor_si128(lanes[0], lanes[1]), _mm_xor_si128(lanes[2], lanes[3]));
        (_mm_cvtsi128_si64(x) ^ _mm_cvtsi128_si64(_mm_unpackhi_epi64(x, x))) as u64
    }
    pub fn aes(_: &mut Vec<u64>) -> u64 {
        unsafe { aes_inner() }
    }
}

/// Runs data through a buffer that spills from L1 into L2 and L3.
fn caches(buf: &mut Vec<u64>) -> u64 {
    const WORDS: usize = 3 << 17; // 3 MB
    buf.resize(WORDS, 0);
    for (i, w) in buf.iter_mut().enumerate() {
        *w = mix(i as u64);
    }
    let buf = std::hint::black_box(buf);
    buf.copy_within(0..WORDS / 2, WORDS / 2);
    let mut at = 0usize;
    let mut h = 0u64;
    for _ in 0..60_000 {
        let v = buf[at];
        h = h.rotate_left(7) ^ v;
        buf[at] = v.rotate_left(1);
        at = (v ^ h) as usize % WORDS;
    }
    buf.iter().fold(h, |h, w| h.rotate_left(1) ^ w)
}

pub fn kernels() -> Vec<(&'static str, Kernel)> {
    let mut list: Vec<(&'static str, Kernel)> = vec![
        ("integer math", integer),
        ("division and square root", divide),
        ("cache", caches),
    ];
    #[cfg(target_arch = "x86_64")]
    {
        let avx2 = is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma");
        if avx2 {
            list.push(("AVX2 matrix math", x86::avx2));
        }
        if is_x86_feature_detected!("avx512f")
            && is_x86_feature_detected!("avx512dq")
            && is_x86_feature_detected!("avx512vl")
            && avx2
        {
            list.push(("AVX-512 matrix math", x86::avx512));
        }
        if is_x86_feature_detected!("aes") {
            list.push(("AES unit", x86::aes));
        }
    }
    if list.len() == 3 {
        list.push(("matrix math", matrix_plain));
    }
    list
}

/// Wrong answers, counted per CPU and kernel.
#[derive(Default)]
pub struct Wrong(pub Mutex<BTreeMap<(usize, &'static str), u64>>);

impl Wrong {
    fn add(&self, cpu: usize, kernel: &'static str) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()).entry((cpu, kernel)).or_default() += 1;
    }

    pub fn total(&self) -> u64 {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).values().sum()
    }

    pub fn explain(&self, cpus: &[Cpu], out: &mut Outcome) {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if map.is_empty() {
            return;
        }
        let mut detail = String::new();
        let mut cores = std::collections::BTreeSet::new();
        for ((cpu, kernel), n) in map.iter() {
            let core = cpus.get(*cpu).map_or(*cpu, |c| c.core);
            cores.insert(core);
            detail += &format!("Core {core} (thread {cpu}): {kernel}, {}\n", plural(*n as usize, "wrong answer", "wrong answers"));
        }
        out.advise(
            Status::Fail,
            format!("The CPU calculated wrong on {}", plural(cores.len(), "core", "cores")),
            detail.trim_end(),
            "Remove any overclock, undervolt, PBO or Curve Optimizer setting, update the BIOS, and test again. If a core still fails at stock settings, the CPU is faulty and should be replaced under warranty.",
        );
    }
}

/// The right answer of each kernel, by majority over all CPUs, so one bad core
/// can't define what is correct.
fn answers(cpus: &[Cpu], list: &[(&'static str, Kernel)], wrong: &Wrong) -> Vec<u64> {
    let all: Vec<Vec<u64>> = cpus
        .iter()
        .map(|cpu| {
            std::thread::scope(|s| {
                s.spawn(|| {
                    platform::pin_thread(cpu);
                    let mut buf = vec![];
                    list.iter().map(|k| (k.1)(&mut buf)).collect()
                })
                .join()
                .unwrap_or_default()
            })
        })
        .collect();
    (0..list.len())
        .map(|k| {
            let right = majority(all.iter().filter_map(|a| a.get(k).copied()));
            for (cpu, a) in cpus.iter().zip(&all) {
                if a.get(k) != Some(&right) {
                    wrong.add(cpu.index, list[k].0);
                }
            }
            right
        })
        .collect()
}

fn majority(values: impl Iterator<Item = u64>) -> u64 {
    let mut votes: BTreeMap<u64, usize> = BTreeMap::new();
    for v in values {
        *votes.entry(v).or_default() += 1;
    }
    votes.into_iter().max_by_key(|(_, n)| *n).map_or(0, |(v, _)| v)
}

/// Loads the given CPUs until `stop` says so. `pulse` switches all of them on
/// and off together, which hits the voltage regulators harder than steady load.
/// Returns rounds finished per CPU.
fn load(
    cpus: &[Cpu],
    list: &[(&'static str, Kernel)],
    right: &[u64],
    pulse: bool,
    wrong: &Wrong,
    stop: &AtomicBool,
    rounds: &[AtomicU64],
) {
    let start = Instant::now();
    std::thread::scope(|s| {
        for (cpu, rounds) in cpus.iter().zip(rounds) {
            s.spawn(move || {
                platform::pin_thread(cpu);
                let mut buf = vec![];
                while !stop.load(Ordering::Relaxed) {
                    for ((name, kernel), right) in list.iter().zip(right) {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if pulse {
                            let phase = start.elapsed().as_millis() as u64 % 200;
                            if phase >= 100 {
                                std::thread::sleep(Duration::from_millis(200 - phase));
                            }
                        }
                        if kernel(&mut buf) != *right {
                            wrong.add(cpu.index, name);
                        }
                        rounds.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
}

/// All-core load for `time`. Returns finished rounds per second, one entry per
/// second of the test.
pub fn stress(ctx: &Ctx, time: Duration, pulse: bool, wrong: &Wrong, tick: &dyn Fn(f64)) -> Vec<u64> {
    let cpus = platform::cpus();
    let list = kernels();
    let right = answers(&cpus, &list, wrong);
    let stop = AtomicBool::new(false);
    let rounds: Vec<AtomicU64> = cpus.iter().map(|_| AtomicU64::new(0)).collect();
    let mut rate = vec![];
    std::thread::scope(|s| {
        s.spawn(|| load(&cpus, &list, &right, pulse, wrong, &stop, &rounds));
        let begin = Instant::now();
        let mut last = 0;
        while begin.elapsed() < time && ctx.sleep(Duration::from_secs(1).min(time)) {
            let now = rounds.iter().map(|r| r.load(Ordering::Relaxed)).sum();
            rate.push(now - last);
            last = now;
            tick(begin.elapsed().as_secs_f64() / time.as_secs_f64());
        }
        stop.store(true, Ordering::Relaxed);
    });
    rate
}

/// How far speed fell from the start to the end of a steady load, 0.0 to 1.0.
pub fn slowdown(rate: &[u64]) -> Option<f64> {
    if rate.len() < 20 {
        return None;
    }
    let median = |s: &[u64]| {
        let mut v = s.to_vec();
        v.sort_unstable();
        v[v.len() / 2] as f64
    };
    let first = median(&rate[1..6]);
    let last = median(&rate[rate.len() * 3 / 4..]);
    (first > 0.0).then(|| (1.0 - last / first).max(0.0))
}

pub struct CpuLoad;

impl Check for CpuLoad {
    fn id(&self) -> &'static str {
        "cpu-load"
    }
    fn name(&self) -> &'static str {
        "CPU full load"
    }
    fn category(&self) -> Category {
        Category::Processor
    }
    fn about(&self) -> &'static str {
        "Runs every core flat out and checks each answer, then switches the load on and off quickly to stress the voltage supply. Also measures if the CPU slows down as it heats up."
    }
    fn heavy(&self) -> bool {
        true
    }

    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
        let cpus = platform::cpus();
        let wrong = Wrong::default();
        let total = ctx.opts.cpu_seconds.max(4);
        let steady = Duration::from_secs(total * 3 / 4);
        let pulses = Duration::from_secs(total / 4);
        let watch = platform::LimitWatch::start();
        let rate = stress(ctx, steady, false, &wrong, &|f| ctx.progress(f * 0.75, "All cores, steady load"));
        let limits = watch.finish();
        stress(ctx, pulses, true, &wrong, &|f| ctx.progress(0.75 + f * 0.25, "All cores, load pulses"));
        out.coverage = Some(format!(
            "{} threads, {}",
            cpus.len(),
            kernels().iter().map(|k| k.0).collect::<Vec<_>>().join(", ")
        ));
        wrong.explain(&cpus, out);
        if wrong.total() == 0 && !ctx.cancelled() {
            out.add(Status::Pass, "Every answer was right on every core", "");
        }
        if let Some(limits) = limits {
            out.fact("Clock under load", limits.clone());
        }
        match slowdown(&rate) {
            Some(drop) if drop > 0.5 => out.advise(
                Status::Warn,
                format!("The CPU lost {:.0}% of its speed while hot", drop * 100.0),
                "Speed at the end of the steady load compared with the first seconds.",
                "Check that the cooler sits right, its fan spins, the dust is out, and the thermal paste is not years old. On a thin laptop a big drop can be normal.",
            ),
            Some(drop) if drop > 0.2 => out.add(
                Status::Info,
                format!("The CPU slowed by {:.0}% under sustained load", drop * 100.0),
                "Common when short boost limits run out, most of all on laptops.",
            ),
            Some(_) => out.add(Status::Pass, "Speed held steady under load", ""),
            None => {}
        }
        Ok(())
    }
}

pub struct CpuCores;

impl Check for CpuCores {
    fn id(&self) -> &'static str {
        "cpu-cores"
    }
    fn name(&self) -> &'static str {
        "CPU core by core"
    }
    fn category(&self) -> Category {
        Category::Processor
    }
    fn about(&self) -> &'static str {
        "Tests one core at a time, when it boosts to its highest clock. Finds single weak cores and bad undervolts that an all-core test misses. Then checks that cores exchange data correctly."
    }
    fn heavy(&self) -> bool {
        true
    }

    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
        let cpus = platform::cpus();
        let list = kernels();
        let wrong = Wrong::default();
        let right = answers(&cpus, &list, &wrong);
        let mut first: Vec<Cpu> = vec![];
        for c in &cpus {
            if !first.iter().any(|f| f.core == c.core) {
                first.push(c.clone());
            }
        }
        let time = Duration::from_secs(ctx.opts.cpu_core_seconds.max(1));
        let mut speeds = vec![];
        for (n, cpu) in first.iter().enumerate() {
            if ctx.cancelled() {
                break;
            }
            ctx.progress(n as f64 / (first.len() + 1) as f64, format!("Core {} of {}", n + 1, first.len()));
            let stop = AtomicBool::new(false);
            let rounds = [AtomicU64::new(0)];
            std::thread::scope(|s| {
                s.spawn(|| load(std::slice::from_ref(cpu), &list, &right, false, &wrong, &stop, &rounds));
                ctx.sleep(time);
                stop.store(true, Ordering::Relaxed);
            });
            speeds.push((cpu.clone(), rounds[0].load(Ordering::Relaxed) as f64 / time.as_secs_f64()));
        }
        out.coverage = Some(format!("{} of {} cores for {} s each", speeds.len(), first.len(), time.as_secs()));
        wrong.explain(&cpus, out);
        for (core, speed, usual) in slow_cores(&speeds) {
            out.add(
                Status::Info,
                format!("Core {core} ran at {:.0}% of the speed of its peers", speed / usual * 100.0),
                "Another program may have been using it. If it shows up on every run, the core may be limited or throttling.",
            );
        }
        ctx.progress(first.len() as f64 / (first.len() + 1) as f64, "Cores passing data to each other");
        let mut lost = 0;
        for (n, a) in first.iter().enumerate() {
            let b = &first[(n + 1) % first.len()];
            if a.core != b.core && !ctx.cancelled() {
                lost += exchange(a, b, 100_000);
            }
        }
        if lost > 0 {
            out.advise(
                Status::Fail,
                format!("{lost} messages between cores arrived damaged"),
                "Cores share data through the cache and the link between chiplets.",
                "Remove any overclock, above all of the memory controller or Infinity Fabric, and test again.",
            );
        }
        if wrong.total() == 0 && lost == 0 && !ctx.cancelled() {
            out.add(Status::Pass, format!("{} passed on its own", plural(first.len(), "core", "cores, each")), "");
        }
        Ok(())
    }
}

/// Cores far below the median of their own kind. Performance and efficiency
/// cores are compared separately.
fn slow_cores(speeds: &[(Cpu, f64)]) -> Vec<(usize, f64, f64)> {
    let mut found = vec![];
    for class in speeds.iter().map(|s| s.0.class).collect::<std::collections::BTreeSet<_>>() {
        let mut peers: Vec<f64> = speeds.iter().filter(|s| s.0.class == class).map(|s| s.1).collect();
        peers.sort_by(f64::total_cmp);
        let usual = peers[peers.len() / 2];
        for (cpu, speed) in speeds.iter().filter(|s| s.0.class == class) {
            if *speed < usual * 0.7 {
                found.push((cpu.core, *speed, usual));
            }
        }
    }
    found
}

/// Sends messages from one core to another through shared cache lines. Returns
/// how many arrived damaged.
fn exchange(a: &Cpu, b: &Cpu, count: u64) -> u64 {
    #[repr(align(128))]
    #[derive(Default)]
    struct Line([AtomicU64; 8]);
    let data = Line::default();
    let sent = Line::default();
    let seen = Line::default();
    std::thread::scope(|s| {
        s.spawn(|| {
            platform::pin_thread(a);
            for n in 1..=count {
                for (i, d) in data.0.iter().enumerate() {
                    d.store(mix(n * 8 + i as u64), Ordering::Relaxed);
                }
                sent.0[0].store(n, Ordering::Release);
                let mut spins = 0u32;
                while seen.0[0].load(Ordering::Acquire) != n {
                    spins += 1;
                    if spins > 10_000 { std::thread::yield_now() } else { std::hint::spin_loop() }
                }
            }
        });
        s.spawn(|| {
            platform::pin_thread(b);
            let mut bad = 0;
            for n in 1..=count {
                let mut spins = 0u32;
                while sent.0[0].load(Ordering::Acquire) != n {
                    spins += 1;
                    if spins > 10_000 { std::thread::yield_now() } else { std::hint::spin_loop() }
                }
                let ok = data.0.iter().enumerate().all(|(i, d)| d.load(Ordering::Relaxed) == mix(n * 8 + i as u64));
                bad += !ok as u64;
                seen.0[0].store(n, Ordering::Release);
            }
            bad
        })
        .join()
        .unwrap_or(count)
    })
}

pub struct MemorySpeed;

impl Check for MemorySpeed {
    fn id(&self) -> &'static str {
        "ram-speed"
    }
    fn name(&self) -> &'static str {
        "RAM speed"
    }
    fn category(&self) -> Category {
        Category::Memory
    }
    fn about(&self) -> &'static str {
        "Measures how fast and how quickly memory answers. A result far below what your memory should do hints at a wrong BIOS setting or a stick missing from dual channel."
    }

    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
        ctx.progress(0.1, "Measuring read speed");
        let threads = platform::cpus().len().min(16);
        let per = 128 << 20;
        let bufs: Vec<Vec<u64>> = std::thread::scope(|s| {
            let jobs: Vec<_> = (0..threads).map(|t| s.spawn(move || vec![t as u64 + 1; per / 8])).collect();
            jobs.into_iter().filter_map(|j| j.join().ok()).collect()
        });
        let mut best = 0f64;
        for _ in 0..4 {
            let begin = Instant::now();
            std::thread::scope(|s| {
                for b in &bufs {
                    s.spawn(move || std::hint::black_box(std::hint::black_box(b).iter().fold(0u64, |a, w| a.wrapping_add(*w))));
                }
            });
            best = best.max((bufs.len() * per) as f64 / begin.elapsed().as_secs_f64());
        }
        drop(bufs);
        ctx.progress(0.5, "Measuring delay");
        // One long random loop through 256 MB: each step waits for the last.
        let n = (256 << 20) / 8;
        let mut next: Vec<u64> = (0..n as u64).collect();
        for i in (1..n).rev() {
            next.swap(i, (mix(i as u64) % i as u64) as usize);
        }
        let steps = 4_000_000u64;
        let begin = Instant::now();
        let mut at = 0u64;
        for _ in 0..steps {
            at = next[at as usize];
        }
        std::hint::black_box(at);
        let ns = begin.elapsed().as_nanos() as f64 / steps as f64;
        out.fact("Read speed", format!("{}/s", bytes(best as u64)));
        out.fact("Random access delay", format!("{ns:.0} ns"));
        out.add(
            Status::Info,
            format!("{}/s read, {ns:.0} ns delay", bytes(best as u64)),
            "As a guide, two sticks of DDR4-3200 reach about 40 to 48 GB/s and DDR5-6000 about 60 to 85 GB/s. Half of that suggests single channel.",
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernels_always_give_the_same_answer() {
        for (name, k) in kernels() {
            let mut buf = vec![];
            let first = k(&mut buf);
            assert_ne!(first, 0, "{name}");
            for _ in 0..3 {
                assert_eq!(k(&mut buf), first, "{name}");
            }
        }
    }

    #[test]
    fn answers_match_on_every_machine() {
        // Fixed values: these kernels use only operations IEEE 754 and the
        // instruction set define exactly, so any other result is a bug or a
        // broken CPU.
        let mut b = vec![];
        assert_eq!(integer(&mut b), GOLDEN_INTEGER);
        assert_eq!(divide(&mut b), GOLDEN_DIVIDE);
        assert_eq!(caches(&mut b), GOLDEN_CACHES);
    }
    const GOLDEN_INTEGER: u64 = 0x9528544b8a2a8c80;
    const GOLDEN_DIVIDE: u64 = 0xc34a3ff6003047c6;
    const GOLDEN_CACHES: u64 = 0xac8ebbf2b3428d49;

    #[test]
    fn one_bad_core_cannot_outvote_the_rest() {
        assert_eq!(majority([5, 5, 9, 5].into_iter()), 5);
    }

    #[test]
    fn a_wrong_answer_names_the_core() {
        let cpus = vec![Cpu { index: 0, group: 0, number: 0, core: 0, class: 0 }];
        let wrong = Wrong::default();
        let list = kernels();
        let right = vec![1; list.len()]; // deliberately wrong expectations
        let stop = AtomicBool::new(false);
        let rounds = [AtomicU64::new(0)];
        std::thread::scope(|s| {
            s.spawn(|| load(&cpus, &list, &right, false, &wrong, &stop, &rounds));
            while rounds[0].load(Ordering::Relaxed) < 3 {
                std::thread::yield_now();
            }
            stop.store(true, Ordering::Relaxed);
        });
        let mut out = Outcome::default();
        wrong.explain(&cpus, &mut out);
        assert_eq!(out.worst(), Status::Fail);
        assert!(out.findings[0].detail.contains("Core 0"));
    }

    #[test]
    fn slowdown_needs_enough_samples_and_ignores_noise() {
        assert_eq!(slowdown(&[100; 10]), None);
        assert!(slowdown(&[100; 40]).unwrap() < 0.01);
        let mut r = vec![100; 10];
        r.extend([40; 30]);
        assert!((slowdown(&r).unwrap() - 0.6).abs() < 0.01);
    }

    #[test]
    fn slow_core_is_compared_with_its_own_kind() {
        let cpu = |core, class| Cpu { index: core, group: 0, number: core as u8, core, class };
        let speeds = [(cpu(0, 1), 100.0), (cpu(1, 1), 98.0), (cpu(2, 1), 40.0), (cpu(3, 0), 45.0), (cpu(4, 0), 46.0)];
        let slow = slow_cores(&speeds);
        assert_eq!(slow.iter().map(|s| s.0).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn cores_exchange_messages_intact() {
        let cpus = platform::cpus();
        if cpus.len() > 1 {
            assert_eq!(exchange(&cpus[0], &cpus[1], 5000), 0);
        }
    }
}
