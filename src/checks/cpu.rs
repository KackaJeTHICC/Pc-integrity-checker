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

    /// Multiply, shift and shuffle on eight 32-bit lanes.
    #[target_feature(enable = "avx2")]
    fn avx2_integer_inner() -> u64 {
        let mut a = _mm256_set_epi32(8, 7, 6, 5, 4, 3, 2, 1);
        let mut b = _mm256_set1_epi32(0x2C1B_3C6D);
        let turn = _mm256_set_epi32(0, 7, 6, 5, 4, 3, 2, 1);
        let odd = _mm256_set1_epi32(1);
        for _ in 0..120_000 {
            a = _mm256_mullo_epi32(_mm256_xor_si256(a, _mm256_srli_epi32::<15>(a)), _mm256_or_si256(b, odd));
            b = _mm256_add_epi32(_mm256_permutevar8x32_epi32(b, turn), _mm256_shuffle_epi8(a, _mm256_set1_epi64x(0x0102_0304_0506_0700)));
            a = _mm256_xor_si256(a, _mm256_mul_epu32(b, a));
        }
        let mut out = [0u64; 4];
        unsafe { _mm256_storeu_si256(out.as_mut_ptr() as *mut _, _mm256_xor_si256(a, b)) };
        out.iter().fold(0, |h, w| super::mix(h ^ w))
    }
    pub fn avx2_integer(_: &mut Vec<u64>) -> u64 {
        unsafe { avx2_integer_inner() }
    }

    #[target_feature(enable = "sha,sse2,ssse3,sse4.1")]
    fn sha_inner() -> u64 {
        let mut state = [_mm_set_epi64x(0x6A09_E667_BB67_AE85, 0x510E_527F_9B05_688C), _mm_set_epi64x(0x3C6E_F372_A54F_F53A, 0x1F83_D9AB_5BE0_CD19)];
        let mut words = [_mm_set1_epi64x(1), _mm_set1_epi64x(2), _mm_set1_epi64x(3), _mm_set1_epi64x(4)];
        for _ in 0..60_000 {
            // The message schedule, then four rounds.
            let next = _mm_sha256msg1_epu32(words[0], words[1]);
            let next = _mm_add_epi32(next, _mm_alignr_epi8::<4>(words[3], words[2]));
            let next = _mm_sha256msg2_epu32(next, words[3]);
            words = [words[1], words[2], words[3], next];
            state[1] = _mm_sha256rnds2_epu32(state[1], state[0], next);
            state[0] = _mm_sha256rnds2_epu32(state[0], state[1], _mm_shuffle_epi32::<0x0E>(next));
        }
        let x = _mm_xor_si128(state[0], state[1]);
        (_mm_cvtsi128_si64(x) ^ _mm_cvtsi128_si64(_mm_unpackhi_epi64(x, x)).rotate_left(1)) as u64
    }
    pub fn sha(_: &mut Vec<u64>) -> u64 {
        unsafe { sha_inner() }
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

/// Packs text and unpacks it again. Unpacking is full of branches that are hard
/// to predict, and unstable CPUs tend to get it wrong before anything else.
fn unpack(buf: &mut Vec<u64>) -> u64 {
    const SIZE: usize = 1 << 16;
    const WORDS: [&[u8]; 8] = [b"memory ", b"drive ", b"a ", b"processor ", b"is ", b"voltage ", b"checked ", b"0123456789"];
    let mut text: Vec<u8> = Vec::with_capacity(SIZE + 16);
    let mut n = 0;
    while text.len() < SIZE {
        let r = mix(n);
        text.extend_from_slice(WORDS[(r % 8) as usize]);
        if r >> 60 == 0 {
            text.extend_from_slice(&r.to_le_bytes());
        }
        n += 1;
    }
    text.truncate(SIZE);
    let text = std::hint::black_box(text);

    // Tokens: 0, length, plain bytes; or length (4 and up), distance in two bytes.
    let mut last = vec![usize::MAX; 1 << 13];
    let mut packed: Vec<u8> = Vec::with_capacity(SIZE);
    let mut plain: Vec<u8> = vec![];
    let flush = |plain: &mut Vec<u8>, packed: &mut Vec<u8>| {
        for part in plain.chunks(255) {
            packed.extend([0, part.len() as u8]);
            packed.extend_from_slice(part);
        }
        plain.clear();
    };
    let mut at = 0;
    while at < text.len() {
        let mut len = 0;
        let mut from = 0;
        if at + 4 <= text.len() {
            let key = u32::from_le_bytes([text[at], text[at + 1], text[at + 2], text[at + 3]]);
            let slot = &mut last[(key.wrapping_mul(0x9E37_79B1) >> 19) as usize];
            from = std::mem::replace(slot, at);
            if from != usize::MAX && at - from <= 0xFFFF {
                len = text[at..].iter().zip(&text[from..]).take(255).take_while(|(a, b)| a == b).count();
            }
        }
        if len >= 4 {
            flush(&mut plain, &mut packed);
            let back = ((at - from) as u16).to_le_bytes();
            packed.extend([len as u8, back[0], back[1]]);
            at += len;
        } else {
            plain.push(text[at]);
            at += 1;
        }
    }
    flush(&mut plain, &mut packed);

    let mut hash = packed.len() as u64;
    for _ in 0..8 {
        let mut out: Vec<u8> = Vec::with_capacity(SIZE);
        let mut rest = std::hint::black_box(packed.as_slice());
        // A wrong value must end in a wrong answer, never in a crash.
        while let [kind, a, tail @ ..] = rest {
            if *kind == 0 {
                let n = (*a as usize).min(tail.len());
                out.extend_from_slice(&tail[..n]);
                rest = &tail[n..];
            } else {
                let [b, tail @ ..] = tail else { break };
                let back = u16::from_le_bytes([*a, *b]) as usize;
                if back == 0 || back > out.len() || out.len() > SIZE {
                    break;
                }
                for _ in 0..*kind {
                    out.push(out[out.len() - back]);
                }
                rest = tail;
            }
        }
        if out != text {
            return !hash;
        }
        buf.clear();
        hash = out.chunks_exact(8).fold(hash, |h, c| mix(h ^ u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]])));
    }
    hash
}

/// A calculation and its one right answer. Every answer follows from IEEE 754
/// and the instruction set alone, so it is the same on every healthy CPU.
#[derive(Clone, Copy)]
pub struct Test {
    pub name: &'static str,
    run: Kernel,
    right: u64,
}

pub fn kernels() -> Vec<Test> {
    let test = |name, run: Kernel, right| Test { name, run, right };
    let mut list = vec![
        test("integer math", integer, GOLD_INTEGER),
        test("division and square root", divide, GOLD_DIVIDE),
        test("cache", caches, GOLD_CACHES),
        test("unpacking data", unpack, GOLD_UNPACK),
        test("matrix math", matrix_plain, GOLD_MATRIX),
    ];
    #[cfg(target_arch = "x86_64")]
    {
        let avx2 = is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma");
        if avx2 {
            list.push(test("AVX2 matrix math", x86::avx2, GOLD_FMA));
            list.push(test("AVX2 integer math", x86::avx2_integer, GOLD_LANES));
        }
        if is_x86_feature_detected!("avx512f")
            && is_x86_feature_detected!("avx512dq")
            && is_x86_feature_detected!("avx512vl")
            && avx2
        {
            list.push(test("AVX-512 matrix math", x86::avx512, GOLD_FMA));
        }
        if is_x86_feature_detected!("aes") {
            list.push(test("AES unit", x86::aes, GOLD_AES));
        }
        if is_x86_feature_detected!("sha") && is_x86_feature_detected!("ssse3") && is_x86_feature_detected!("sse4.1") {
            list.push(test("SHA unit", x86::sha, GOLD_SHA));
        }
    }
    list
}

const GOLD_INTEGER: u64 = 0x9528544b8a2a8c80;
const GOLD_DIVIDE: u64 = 0xc34a3ff6003047c6;
const GOLD_CACHES: u64 = 0xac8ebbf2b3428d49;
const GOLD_UNPACK: u64 = 0x3a26fa3f4aa8b19f;
const GOLD_MATRIX: u64 = 0xa8ec19350e737232;
const GOLD_FMA: u64 = 0x47550f6948e47918;
const GOLD_LANES: u64 = 0x422b6eed6b2835eb;
const GOLD_AES: u64 = 0xc61dffc87cc5bb67;
const GOLD_SHA: u64 = 0xd41fd6f2860131c9;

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

/// Loads the given CPUs until `stop` says so. `pulse` switches all of them on
/// and off together, which hits the voltage regulators harder than steady load.
/// Returns rounds finished per CPU.
fn load(
    cpus: &[Cpu],
    list: &[Test],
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
                    for test in list {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if pulse {
                            let phase = start.elapsed().as_millis() as u64 % 200;
                            if phase >= 100 {
                                std::thread::sleep(Duration::from_millis(200 - phase));
                            }
                        }
                        if (test.run)(&mut buf) != test.right {
                            wrong.add(cpu.index, test.name);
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
    let stop = AtomicBool::new(false);
    let rounds: Vec<AtomicU64> = cpus.iter().map(|_| AtomicU64::new(0)).collect();
    let mut rate = vec![];
    std::thread::scope(|s| {
        s.spawn(|| load(&cpus, &list, pulse, wrong, &stop, &rounds));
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
            kernels().iter().map(|k| k.name).collect::<Vec<_>>().join(", ")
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
                s.spawn(|| load(std::slice::from_ref(cpu), &list, false, &wrong, &stop, &rounds));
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
    fn every_kernel_gives_its_known_answer() {
        // Also proves that the compiler and the system don't matter: the tests
        // run on Linux and Windows, on CPUs of different makers.
        let mut buf = vec![];
        let bad: Vec<String> = kernels()
            .iter()
            .flat_map(|k| [(k.run)(&mut buf), (k.run)(&mut buf)].map(|got| (k, got)))
            .filter(|(k, got)| *got != k.right)
            .map(|(k, got)| format!("{}: {got:#x}", k.name))
            .collect();
        assert!(bad.is_empty(), "{bad:#?}");
    }

    #[test]
    fn no_kernel_takes_long_enough_to_blur_the_load_pulses() {
        for k in kernels() {
            let begin = Instant::now();
            (k.run)(&mut vec![]);
            assert!(begin.elapsed() < Duration::from_millis(if cfg!(debug_assertions) { 2000 } else { 80 }), "{} took {:?}", k.name, begin.elapsed());
        }
    }

    #[test]
    fn a_wrong_answer_names_the_core() {
        let cpus = vec![Cpu { index: 0, group: 0, number: 0, core: 0, class: 0 }];
        let wrong = Wrong::default();
        // Deliberately wrong expectations.
        let list: Vec<Test> = kernels().into_iter().map(|k| Test { right: k.right ^ 1, ..k }).collect();
        let stop = AtomicBool::new(false);
        let rounds = [AtomicU64::new(0)];
        std::thread::scope(|s| {
            s.spawn(|| load(&cpus, &list, false, &wrong, &stop, &rounds));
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
