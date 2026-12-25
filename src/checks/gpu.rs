//! Graphics tests, run as compute work so they need no window: video memory
//! patterns, sustained calculation with checked answers, transfers over PCIe,
//! and everything at once to stress the power supply.

use super::{cpu, memory};
use crate::engine::{Check, Ctx};
use crate::model::*;
use crate::platform::{self, DirectFile, LockedMem, PcieLink};
use crate::util::{bytes, mix, plural};
use anyhow::{Context, anyhow, bail};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wgpu::*;

/// A GPU that takes longer than this for one small job has hung.
const HANG: Duration = Duration::from_secs(30);

pub struct Gpu {
    pub info: AdapterInfo,
    device: Device,
    queue: Queue,
    lost: Arc<Mutex<Option<String>>>,
}

pub fn open_all(software: bool) -> Vec<anyhow::Result<Gpu>> {
    let backends = if cfg!(windows) { Backends::DX12 } else { Backends::VULKAN };
    let mut desc = InstanceDescriptor::new_without_display_handle();
    desc.backends = backends;
    let instance = Instance::new(desc);
    pollster::block_on(instance.enumerate_adapters(backends))
        .into_iter()
        .filter(|a| software || a.get_info().device_type != DeviceType::Cpu)
        .map(|a| open(&a))
        .collect()
}

fn open(adapter: &Adapter) -> anyhow::Result<Gpu> {
    let info = adapter.get_info();
    let (device, queue) = pollster::block_on(adapter.request_device(&DeviceDescriptor {
        required_limits: adapter.limits(),
        ..Default::default()
    }))
    .with_context(|| format!("Could not start {}", info.name))?;
    let lost = Arc::new(Mutex::new(None));
    let slot = lost.clone();
    device.set_device_lost_callback(move |reason, text| {
        if reason != DeviceLostReason::Destroyed {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
        }
    });
    // The default handler ends the program. Failures surface as lost devices or
    // failed reads instead.
    device.on_uncaptured_error(Arc::new(|_| {}));
    Ok(Gpu { info, device, queue, lost })
}

impl Gpu {
    fn wait(&self) -> anyhow::Result<()> {
        let done = self.device.poll(PollType::Wait { submission_index: None, timeout: Some(HANG) });
        if let Some(text) = self.lost.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            bail!("the graphics driver reset: {text}");
        }
        done.map(|_| ()).map_err(|e| anyhow!("the GPU stopped answering: {e}"))
    }

    fn buffer(&self, size: u64, usage: BufferUsages) -> Buffer {
        self.device.create_buffer(&BufferDescriptor { label: None, size, usage, mapped_at_creation: false })
    }

    /// Creates a buffer, or `None` when the GPU has no room for it.
    fn try_buffer(&self, size: u64, usage: BufferUsages) -> Option<Buffer> {
        let memory = self.device.push_error_scope(ErrorFilter::OutOfMemory);
        let other = self.device.push_error_scope(ErrorFilter::Validation);
        let buffer = self.buffer(size, usage);
        let failed = pollster::block_on(other.pop()).is_some() | pollster::block_on(memory.pop()).is_some();
        (!failed).then_some(buffer)
    }

    fn pipeline(&self, source: &str, entry: &str) -> ComputePipeline {
        let module = self.device.create_shader_module(ShaderModuleDescriptor {
            label: None,
            source: ShaderSource::Wgsl(source.into()),
        });
        self.device.create_compute_pipeline(&ComputePipelineDescriptor {
            label: None,
            layout: None,
            module: &module,
            entry_point: Some(entry),
            compilation_options: Default::default(),
            cache: None,
        })
    }

    fn bind(&self, pipeline: &ComputePipeline, buffers: &[&Buffer]) -> BindGroup {
        let entries: Vec<_> = buffers
            .iter()
            .enumerate()
            .map(|(i, b)| BindGroupEntry { binding: i as u32, resource: b.as_entire_binding() })
            .collect();
        self.device.create_bind_group(&BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &entries,
        })
    }

    fn submit(&self, record: impl FnOnce(&mut CommandEncoder)) {
        let mut encoder = self.device.create_command_encoder(&Default::default());
        record(&mut encoder);
        self.queue.submit([encoder.finish()]);
    }

    fn dispatch(encoder: &mut CommandEncoder, pipeline: &ComputePipeline, bind: &BindGroup, x: u32, y: u32) {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bind, &[]);
        pass.dispatch_workgroups(x, y, 1);
    }

    /// Waits for `staging` to hold its data and hands it over.
    fn read<R>(&self, staging: &Buffer, use_it: impl FnOnce(&[u8]) -> R) -> anyhow::Result<R> {
        let ok = Arc::new(AtomicBool::new(false));
        let flag = ok.clone();
        staging.map_async(MapMode::Read, .., move |r| flag.store(r.is_ok(), Ordering::Release));
        self.wait()?;
        if !ok.load(Ordering::Acquire) {
            bail!("the GPU did not return its results");
        }
        let result = {
            let view = staging.get_mapped_range(..).map_err(|e| anyhow!("{e}"))?;
            use_it(&view)
        };
        staging.unmap();
        Ok(result)
    }

    fn integrated(&self) -> bool {
        self.info.device_type == DeviceType::IntegratedGpu
    }
}

const MEMORY_SHADER: &str = "
struct Params { base: u32, seed: u32, mode: u32, pad: u32 }
struct Results { count: atomic<u32>, bits: atomic<u32>, slots: array<vec4<u32>, 8> }
@group(0) @binding(0) var<storage, read_write> data: array<u32>;
@group(0) @binding(1) var<uniform> p: Params;
@group(0) @binding(2) var<storage, read_write> results: Results;

fn hash(v: u32) -> u32 {
    var x = v;
    x = (x ^ (x >> 16u)) * 0x45d9f3bu;
    x = (x ^ (x >> 16u)) * 0x45d9f3bu;
    return x ^ (x >> 16u);
}
fn expected(i: u32) -> u32 {
    if (p.mode == 0u) { return p.seed; }
    if (p.mode == 1u) { return (i + p.base) ^ p.seed; }
    return hash((i + p.base) ^ p.seed);
}
fn index(id: vec3<u32>) -> u32 { return id.y * 4194304u + id.x; }

@compute @workgroup_size(256)
fn write(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = index(id);
    if (i < arrayLength(&data)) { data[i] = expected(i); }
    // Keeps the binding layout the same for both entry points.
    if (p.pad == 1u) { atomicStore(&results.count, 0u); }
}
@compute @workgroup_size(256)
fn verify(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = index(id);
    if (i >= arrayLength(&data)) { return; }
    let got = data[i];
    let want = expected(i);
    if (got != want) {
        let n = atomicAdd(&results.count, 1u);
        atomicOr(&results.bits, got ^ want);
        if (n < 8u) { results.slots[n] = vec4<u32>(i + p.base, want, got, 1u); }
    }
}";

/// 16384 groups of 256 words per row, matching `index` in the shader.
fn groups(words: u64) -> (u32, u32) {
    let groups = words.div_ceil(256);
    if groups <= 16384 { (groups as u32, 1) } else { (16384, groups.div_ceil(16384) as u32) }
}

#[derive(Default, Debug)]
pub struct VramResult {
    pub tested: u64,
    pub passes: u32,
    pub errors: u64,
    pub bits: u32,
    pub samples: Vec<[u32; 4]>,
}

/// Tests up to `target` bytes of video memory for at least one full pass and
/// until `time` is up. `spoil` lets a test damage a word before it is checked.
pub fn test_memory(
    gpu: &Gpu,
    target: u64,
    time: Duration,
    stop: &dyn Fn() -> bool,
    tick: &dyn Fn(f64, String),
    spoil: Option<(usize, u64, u32)>,
) -> anyhow::Result<VramResult> {
    let limits = gpu.device.limits();
    let chunk = limits.max_storage_buffer_binding_size.min(limits.max_buffer_size).min(256 << 20) / 4096 * 4096;
    let write = gpu.pipeline(MEMORY_SHADER, "write");
    let verify = gpu.pipeline(MEMORY_SHADER, "verify");
    let usage = BufferUsages::STORAGE | BufferUsages::COPY_DST;
    let results = gpu.buffer(144, BufferUsages::STORAGE | BufferUsages::COPY_SRC | BufferUsages::COPY_DST);
    let staging = gpu.buffer(144, BufferUsages::MAP_READ | BufferUsages::COPY_DST);
    let mut parts = vec![];
    let mut size = 0;
    while size < target && !stop() {
        let len = chunk.min((target - size).next_multiple_of(4096));
        let Some(data) = gpu.try_buffer(len, usage) else { break };
        let params = gpu.buffer(16, BufferUsages::UNIFORM | BufferUsages::COPY_DST);
        let w = gpu.bind(&write, &[&data, &params, &results]);
        let v = gpu.bind(&verify, &[&data, &params, &results]);
        parts.push((data, params, w, v, (size / 4) as u32, groups(len / 4)));
        size += len;
    }
    if parts.is_empty() {
        bail!("no free video memory");
    }
    let mut r = VramResult { tested: size, ..Default::default() };
    let begin = Instant::now();
    'passes: loop {
        let k = r.passes;
        let random = mix(k as u64) as u32;
        let walking = 0x0101_0101u32 << (k % 8);
        let patterns = [
            (0, 0),
            (0, u32::MAX),
            (0, 0xAAAA_AAAA),
            (0, 0x5555_5555),
            (0, walking),
            (0, !walking),
            (1, 0),
            (1, u32::MAX),
            (2, random),
            (2, !random),
        ];
        for (n, (mode, seed)) in patterns.iter().enumerate() {
            for (_, params, w, _, base, (x, y)) in &parts {
                gpu.queue.write_buffer(params, 0, bytemuck::cast_slice(&[*base, *seed, *mode, 0u32]));
                gpu.submit(|e| Gpu::dispatch(e, &write, w, *x, *y));
            }
            gpu.wait()?;
            if let Some((part, word, value)) = spoil {
                gpu.queue.write_buffer(&parts[part].0, word * 4, &value.to_le_bytes());
            }
            gpu.queue.write_buffer(&results, 0, &[0; 144]);
            for (_, _, _, v, _, (x, y)) in &parts {
                gpu.submit(|e| Gpu::dispatch(e, &verify, v, *x, *y));
            }
            gpu.submit(|e| e.copy_buffer_to_buffer(&results, 0, &staging, 0, 144));
            let words: Vec<u32> = gpu.read(&staging, bytemuck::pod_collect_to_vec)?;
            r.errors += words[0] as u64;
            r.bits |= words[1];
            for slot in words[4..].chunks_exact(4).filter(|s| s[3] == 1) {
                if r.samples.len() < 8 {
                    r.samples.push(slot.try_into()?);
                }
            }
            let part = (n + 1) as f64 / patterns.len() as f64;
            let by_time = begin.elapsed().as_secs_f64() / time.as_secs_f64().max(0.1);
            tick(if k == 0 { part.min(by_time.max(part * 0.5)) } else { by_time }, format!("{}, pass {}", bytes(size), k + 1));
            let over = begin.elapsed() >= time && k > 0;
            if stop() || over {
                break 'passes;
            }
        }
        r.passes += 1;
        if begin.elapsed() >= time {
            break;
        }
    }
    Ok(r)
}

/// How much of a GPU's memory is worth taking.
fn memory_target(gpu: &Gpu) -> (u64, Option<u64>) {
    if gpu.integrated() || gpu.info.device_type == DeviceType::Cpu {
        // Shared with the system and covered by the RAM test.
        return (1 << 30, None);
    }
    match platform::video_memory(gpu.info.vendor, gpu.info.device) {
        Some(m) if m.dedicated > 0 => (m.available / 100 * 92, Some(m.dedicated)),
        _ => (1 << 30, None),
    }
}

fn each_gpu(ctx: &Ctx, out: &mut Outcome, mut body: impl FnMut(&Gpu, &mut Outcome) -> anyhow::Result<()>) {
    let gpus = open_all(ctx.opts.software_gpu);
    if gpus.is_empty() {
        out.add(Status::Skipped, "No graphics processor found that can run this test", "");
    }
    for gpu in gpus {
        if ctx.cancelled() {
            break;
        }
        match gpu {
            Err(e) => out.add(Status::Unknown, "A graphics processor could not be tested", format!("{e:#}")),
            Ok(gpu) => {
                if let Err(e) = body(&gpu, out) {
                    broke(&gpu, &e, out);
                }
            }
        }
    }
}

fn broke(gpu: &Gpu, e: &anyhow::Error, out: &mut Outcome) {
    out.advise(
        Status::Fail,
        format!("{} failed during the test", gpu.info.name),
        format!("{e:#}"),
        "Remove any GPU overclock or undervolt, reinstall the graphics driver, check the power cables to the card, and test again.",
    );
}

pub struct VideoMemoryTest;

impl Check for VideoMemoryTest {
    fn id(&self) -> &'static str {
        "gpu-memory"
    }
    fn name(&self) -> &'static str {
        "Video memory and PCIe transfer"
    }
    fn category(&self) -> Category {
        Category::Graphics
    }
    fn about(&self) -> &'static str {
        "Fills free video memory with patterns and checks it on the GPU itself. Then sends data over PCIe both ways, compares every byte and looks at the link speed while it is busy."
    }
    fn heavy(&self) -> bool {
        true
    }

    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
        let mut covered = vec![];
        let watch = platform::GpuWatch::start();
        each_gpu(ctx, out, |gpu, out| {
            let name = gpu.info.name.clone();
            let (target, dedicated) = memory_target(gpu);
            let time = Duration::from_secs(ctx.opts.gpu_seconds);
            let r = test_memory(gpu, target, time, &|| ctx.cancelled(), &|f, m| ctx.progress(f * 0.9, format!("{name}: {m}")), None)?;
            covered.push(match dedicated {
                Some(d) => format!("{name}: {} of {}, {}", bytes(r.tested), bytes(d), plural(r.passes as usize, "full pass", "full passes")),
                None => format!("{name}: {}, {}", bytes(r.tested), plural(r.passes as usize, "full pass", "full passes")),
            });
            if r.errors > 0 {
                let samples: Vec<String> = r.samples.iter().map(|s| format!("word {:#x}: wrote {:08x}, read {:08x}", s[0], s[1], s[2])).collect();
                out.advise(
                    Status::Fail,
                    format!("{name}: video memory returned wrong data {}", plural(r.errors as usize, "time", "times")),
                    format!("Affected data bits: {:032b}\n{}", r.bits, samples.join("\n")),
                    "Remove any video memory overclock and test again. If it still fails, the card is faulty.",
                );
            } else if r.passes > 0 {
                out.add(Status::Pass, format!("{name}: {} tested without an error", bytes(r.tested)), "");
            }
            ctx.progress(0.92, format!("{name}: PCIe transfers"));
            transfers(gpu, out)
        });
        watch.report(out);
        out.coverage = Some(covered.join("; "));
        Ok(())
    }
}

fn transfers(gpu: &Gpu, out: &mut Outcome) -> anyhow::Result<()> {
    const SIZE: u64 = 64 << 20;
    let name = &gpu.info.name;
    let up = gpu.buffer(SIZE, BufferUsages::MAP_WRITE | BufferUsages::COPY_SRC);
    let card = gpu.buffer(SIZE, BufferUsages::COPY_SRC | BufferUsages::COPY_DST);
    let down = gpu.buffer(SIZE, BufferUsages::MAP_READ | BufferUsages::COPY_DST);
    let mut wrong = 0u64;
    let mut link: Option<PcieLink> = None;
    let (mut best_up, mut best_down) = (0f64, 0f64);
    for round in 0..6u64 {
        let data: Vec<u64> = (0..SIZE / 8).map(|i| mix(i ^ round << 40)).collect();
        up.map_async(MapMode::Write, .., |_| {});
        gpu.wait()?;
        up.get_mapped_range_mut(..).map_err(|e| anyhow!("{e}"))?.slice(..).copy_from_slice(bytemuck::cast_slice(&data));
        up.unmap();
        // One copy first. Only GPUs that finish it quickly get the longer burst
        // needed for a fair speed reading; slow ones would run into the limit.
        let copy = |from: &Buffer, to: &Buffer| -> anyhow::Result<f64> {
            let mut speed = 0.0;
            for times in [1, 8] {
                let begin = Instant::now();
                gpu.submit(|e| (0..times).for_each(|_| e.copy_buffer_to_buffer(from, 0, to, 0, SIZE)));
                gpu.wait()?;
                let took = begin.elapsed();
                speed = (SIZE * times) as f64 / took.as_secs_f64();
                if took > Duration::from_millis(500) {
                    break;
                }
            }
            Ok(speed)
        };
        best_up = best_up.max(copy(&up, &card)?);
        // Links drop to a low speed when idle, so look right after the traffic.
        for l in platform::pcie_links().into_iter().filter(|l| (l.vendor, l.device) == (gpu.info.vendor, gpu.info.device)) {
            if link.as_ref().is_none_or(|b| l.speed * l.width > b.speed * b.width) {
                link = Some(l);
            }
        }
        best_down = best_down.max(copy(&card, &down)?);
        wrong += gpu.read(&down, |b| {
            bytemuck::cast_slice::<u8, u64>(b).iter().zip(&data).filter(|(a, b)| a != b).count() as u64
        })?;
    }
    out.fact(format!("{name} transfer speed"), format!("{}/s to the card, {}/s back", bytes(best_up as u64), bytes(best_down as u64)));
    if wrong > 0 {
        out.advise(
            Status::Fail,
            format!("{name}: {wrong} words changed on the way to the card and back"),
            "",
            "Reseat the card. If you use a riser cable, test without it. Then test the RAM.",
        );
    } else {
        let way = if gpu.integrated() { "copied to graphics memory" } else { "moved over PCIe" };
        out.add(Status::Pass, format!("{name}: {} {way} and back intact", bytes(SIZE * 6)), "");
    }
    // The link of graphics inside the processor says nothing.
    if let Some(l) = link.filter(|_| !gpu.integrated()) {
        out.fact(format!("{name} link while busy"), l.text());
        if l.width < l.max_width && platform::has_battery() {
            out.add(
                Status::Info,
                format!("{name} uses {} of its {} PCIe lanes", l.width, l.max_width),
                "Normal in a laptop. Most connect only half of the lanes.",
            );
        } else if l.width < l.max_width {
            out.advise(
                Status::Warn,
                format!("{name} uses only {} of its {} PCIe lanes", l.width, l.max_width),
                l.text(),
                "Put the card in the top full-length slot and reseat it. An M.2 drive can also take lanes away; the mainboard manual says which slots share.",
            );
        } else if l.speed < l.max_speed {
            out.add(
                Status::Info,
                format!("{name} runs at PCIe Gen {} and could do Gen {}", l.speed, l.max_speed),
                "Normal if your CPU or mainboard is older than the card. Otherwise check the PCIe speed setting in the BIOS and any riser cable.",
            );
        }
    }
    Ok(())
}

const LOAD_SHADER: &str = "
struct Params { rounds: u32, a: u32, b: u32, c: u32 }
@group(0) @binding(0) var<storage, read_write> answers: array<vec4<u32>>;
@group(0) @binding(1) var<uniform> p: Params;

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    var h = vec4<u32>(id.x, id.x ^ 0x9e3779b9u, id.x * 31u + 7u, ~id.x);
    var f = vec4<f32>(h & vec4<u32>(1023u)) / 1024.0 + 0.5;
    var g = f.wzyx;
    for (var i = 0u; i < p.rounds; i++) {
        h = (h ^ (h >> vec4<u32>(15u))) * vec4<u32>(0x2c1b3c6du) + h.yzwx;
        h = (h ^ (h << vec4<u32>(7u))) + vec4<u32>(i);
        f = fma(f, g, vec4<f32>(0.25)) * 0.5;
        g = fma(g, f, vec4<f32>(0.125)) * 0.75 + 0.1;
        f = f + g.yzwx * 0.01;
    }
    answers[id.x] = h ^ bitcast<vec4<u32>>(f) ^ (bitcast<vec4<u32>>(g) << vec4<u32>(1u));
}";

#[derive(Default, Debug)]
pub struct LoadResult {
    pub jobs: u64,
    pub wrong: u64,
    /// Jobs finished per second at the start and at the end.
    pub first_rate: f64,
    pub last_rate: f64,
}

/// Repeats one calculation and compares every answer with the first one.
pub fn load(gpu: &Gpu, time: Duration, stop: &dyn Fn() -> bool, tick: &dyn Fn(f64, u64)) -> anyhow::Result<LoadResult> {
    const ITEMS: u64 = 64 * 4096;
    const SIZE: u64 = ITEMS * 16;
    const SLOTS: usize = 3;
    let pipeline = gpu.pipeline(LOAD_SHADER, "main");
    let params = gpu.buffer(16, BufferUsages::UNIFORM | BufferUsages::COPY_DST);
    let slots: Vec<_> = (0..SLOTS)
        .map(|_| {
            let answers = gpu.buffer(SIZE, BufferUsages::STORAGE | BufferUsages::COPY_SRC);
            let bind = gpu.bind(&pipeline, &[&answers, &params]);
            (answers, bind, gpu.buffer(SIZE, BufferUsages::MAP_READ | BufferUsages::COPY_DST))
        })
        .collect();
    let send = |slot: &(Buffer, BindGroup, Buffer)| {
        gpu.submit(|e| {
            Gpu::dispatch(e, &pipeline, &slot.1, (ITEMS / 64) as u32, 1);
            e.copy_buffer_to_buffer(&slot.0, 0, &slot.2, 0, SIZE);
        })
    };
    // Size one job to about a tenth of a second. Much longer and Windows would
    // reset the driver; much shorter and the GPU idles between jobs. Start tiny,
    // because the slowest GPUs are thousands of times slower than the fastest.
    let mut rounds = 1u32;
    let reference: Vec<u8> = loop {
        gpu.queue.write_buffer(&params, 0, bytemuck::cast_slice(&[rounds, 0, 0, 0]));
        send(&slots[0]);
        gpu.wait()?;
        let begin = Instant::now();
        send(&slots[0]);
        gpu.wait()?;
        let took = begin.elapsed();
        let answers = gpu.read(&slots[0].2, |b| b.to_vec())?;
        if took > Duration::from_millis(70) || rounds >= 1 << 22 || stop() {
            break answers;
        }
        rounds *= 2;
    };
    let mut r = LoadResult::default();
    let begin = Instant::now();
    let mut rates: Vec<f64> = vec![];
    while begin.elapsed() < time && !stop() {
        let turn = Instant::now();
        slots.iter().for_each(send);
        for slot in &slots {
            r.wrong += gpu.read(&slot.2, |b| {
                if b == reference { 0 } else { b.chunks(16).zip(reference.chunks(16)).filter(|(a, b)| a != b).count() as u64 }
            })?;
            r.jobs += 1;
        }
        rates.push(SLOTS as f64 / turn.elapsed().as_secs_f64());
        tick(begin.elapsed().as_secs_f64() / time.as_secs_f64(), r.wrong);
    }
    if rates.len() >= 20 {
        let mean = |s: &[f64]| s.iter().sum::<f64>() / s.len() as f64;
        r.first_rate = mean(&rates[1..rates.len() / 10 + 2]);
        r.last_rate = mean(&rates[rates.len() * 4 / 5..]);
    }
    Ok(r)
}

fn judge_load(name: &str, r: &LoadResult, out: &mut Outcome) {
    if r.wrong > 0 {
        out.advise(
            Status::Fail,
            format!("{name} calculated wrong {}", plural(r.wrong as usize, "time", "times")),
            "The same job gave different answers. In games this shows as flicker, artifacts or crashes.",
            "Remove any GPU overclock or undervolt, check cooling and power cables, and test again.",
        );
    } else if r.jobs > 0 {
        out.add(Status::Pass, format!("{name}: {} jobs, every answer right", r.jobs), "");
    }
    if r.first_rate > 0.0 && r.last_rate < r.first_rate * 0.7 {
        out.add(
            Status::Warn,
            format!("{name} lost {:.0}% of its speed under load", (1.0 - r.last_rate / r.first_rate) * 100.0),
            "Usually heat or a power limit. Check that the fans spin and the heatsink is clean.",
        );
    }
}

pub struct GpuLoad;

impl Check for GpuLoad {
    fn id(&self) -> &'static str {
        "gpu-load"
    }
    fn name(&self) -> &'static str {
        "Graphics full load"
    }
    fn category(&self) -> Category {
        Category::Graphics
    }
    fn about(&self) -> &'static str {
        "Keeps each graphics processor fully busy with a calculation and compares every answer. Catches wrong results, driver resets and slowdowns from heat."
    }
    fn heavy(&self) -> bool {
        true
    }

    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
        let watch = platform::GpuWatch::start();
        each_gpu(ctx, out, |gpu, out| {
            let name = &gpu.info.name;
            let r = load(gpu, Duration::from_secs(ctx.opts.gpu_seconds.max(2)), &|| ctx.cancelled(), &|f, wrong| {
                ctx.progress(f, if wrong > 0 { format!("{name}: {wrong} wrong answers") } else { name.clone() })
            })?;
            judge_load(name, &r, out);
            Ok(())
        });
        watch.report(out);
        Ok(())
    }
}

pub struct CombinedLoad;

impl Check for CombinedLoad {
    fn id(&self) -> &'static str {
        "combined-load"
    }
    fn name(&self) -> &'static str {
        "Everything at once"
    }
    fn category(&self) -> Category {
        Category::Power
    }
    fn about(&self) -> &'static str {
        "Loads CPU, RAM, graphics and drives together while checking all results. The closest software gets to testing the power supply: if the PC shuts off here, the next start will say so."
    }
    fn heavy(&self) -> bool {
        true
    }

    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
        let time = Duration::from_secs(ctx.opts.combined_seconds.max(5));
        let until = Instant::now() + time;
        let stop = || ctx.cancelled() || Instant::now() >= until;
        let gpus: Vec<Gpu> = open_all(ctx.opts.software_gpu).into_iter().flatten().collect();
        let wrong = cpu::Wrong::default();
        let ram = memory::Errors::default();
        let read = AtomicU64::new(0);
        let drive_errors = AtomicU64::new(0);
        let target = platform::memory().available / 3;
        let watch = platform::GpuWatch::start();
        let (mem, cards) = std::thread::scope(|s| {
            let mem = s.spawn(|| memory::run_test(ctx, target, 1000, 0, Some(until), &ram, &|_, _| {}));
            let cards: Vec<_> = gpus.iter().map(|g| s.spawn(move || load(g, time, &stop, &|_, _| {}))).collect();
            if platform::is_admin() {
                for d in platform::drives() {
                    let (read, errors) = (&read, &drive_errors);
                    s.spawn(move || {
                        let (Ok(f), Some(mut buf)) = (DirectFile::open_drive(&d.path), LockedMem::new(1 << 20)) else { return };
                        let mut n = 0;
                        while !stop() && errors.load(Ordering::Relaxed) < 20 {
                            match f.read_at(buf.bytes(), (mix(n) % (d.size >> 20).max(1)) << 20) {
                                Ok(len) => read.fetch_add(len as u64, Ordering::Relaxed),
                                Err(_) => errors.fetch_add(1, Ordering::Relaxed),
                            };
                            n += 1;
                        }
                    });
                }
            }
            cpu::stress(ctx, time, false, &wrong, &|f| ctx.progress(f, "CPU, RAM, graphics and drives together"));
            let cards: Vec<_> = cards.into_iter().map(|c| c.join()).collect();
            (mem.join(), cards)
        });
        watch.report(out);
        wrong.explain(&platform::cpus(), out);
        memory::explain(&ram, out);
        let mut parts = vec!["CPU".to_string()];
        match mem {
            Ok(Ok(t)) => parts.push(format!("{} RAM", bytes(t.bytes))),
            Ok(Err(e)) => out.add(Status::Info, "RAM was left out", format!("{e:#}")),
            Err(_) => out.add(Status::Unknown, "The RAM part crashed inside the app", ""),
        }
        for (gpu, r) in gpus.iter().zip(cards) {
            match r {
                Ok(Ok(r)) => {
                    judge_load(&gpu.info.name, &r, out);
                    parts.push(gpu.info.name.clone());
                }
                Ok(Err(e)) => broke(gpu, &e, out),
                Err(_) => out.add(Status::Unknown, format!("{}: the test crashed inside the app", gpu.info.name), ""),
            }
        }
        let bad = drive_errors.load(Ordering::Relaxed);
        if bad > 0 {
            out.advise(Status::Fail, format!("{bad} drive reads failed under full load"), "", "Run the drive surface read to see which drive it is.");
        }
        let amount = read.load(Ordering::Relaxed);
        if amount > 0 {
            parts.push(format!("{} from drives", bytes(amount)));
        }
        out.coverage = Some(parts.join(", "));
        if out.worst() < Status::Warn && !ctx.cancelled() {
            out.add(Status::Pass, "The PC stayed up and every result was right", "");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Any adapter will do, software ones included. Machines without one skip.
    fn gpu() -> Option<Gpu> {
        let gpu = open_all(true).into_iter().flatten().next();
        if gpu.is_none() {
            eprintln!("no graphics adapter here, nothing tested");
        }
        gpu
    }

    #[test]
    fn dispatch_covers_every_word() {
        for words in [1u64, 256, 257, 4_194_304, 4_194_305, 67_108_864] {
            let (x, y) = groups(words);
            assert!(x as u64 * y as u64 * 256 >= words, "{words}");
            assert!(x <= 65535 && y <= 65535);
        }
    }

    #[test]
    fn clean_video_memory_passes() {
        let Some(g) = gpu() else { return };
        let r = test_memory(&g, 40 << 20, Duration::ZERO, &|| false, &|_, _| {}, None).unwrap();
        assert_eq!((r.tested, r.passes, r.errors), (40 << 20, 1, 0));
    }

    #[test]
    fn a_wrong_word_in_video_memory_is_found() {
        let Some(g) = gpu() else { return };
        // Past the first dispatch row, so the index math is covered too.
        let word = 5_000_000;
        let r = test_memory(&g, 40 << 20, Duration::ZERO, &|| false, &|_, _| {}, Some((0, word, 0x1234_5678))).unwrap();
        assert_eq!(r.errors, 10, "one per pattern");
        assert!(r.samples.iter().all(|s| s[0] == word as u32 && s[2] == 0x1234_5678));
    }

    #[test]
    fn repeated_jobs_agree_and_transfers_are_intact() {
        let Some(g) = gpu() else { return };
        let r = load(&g, Duration::from_secs(1), &|| false, &|_, _| {}).unwrap();
        assert!(r.jobs > 0 && r.wrong == 0, "{r:?}");
        let mut out = Outcome::default();
        transfers(&g, &mut out).unwrap();
        assert!(out.worst() <= Status::Info, "{out:?}");
    }
}
