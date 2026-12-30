//! Windows support, built on documented system interfaces only.

mod checks;
mod disk;
mod dump;
mod net;
mod pnp;
mod probe;
mod query;
mod trace;
mod usb;
mod watch;

pub use checks::checks;
pub use disk::{DirectFile, drives, smart, volumes};
pub use pnp::pcie_links;
pub use watch::*;

use super::*;
use chrono::{DateTime, Local};
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Memory::*;
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows::Win32::System::SystemInformation::*;
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, SetThreadGroupAffinity};
use windows::core::{HSTRING, PCWSTR};

pub fn is_admin() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut info = TOKEN_ELEVATION::default();
        let mut len = 0;
        let ok = GetTokenInformation(token, TokenElevation, Some(&mut info as *mut _ as *mut _), size_of_val(&info) as u32, &mut len);
        let _ = CloseHandle(token);
        ok.is_ok() && info.TokenIsElevated != 0
    }
}

fn env_dir(name: &str) -> PathBuf {
    std::env::var_os(name).map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

pub fn data_dir() -> PathBuf {
    env_dir("LOCALAPPDATA").join("PC Integrity Checker")
}

pub fn documents_dir() -> PathBuf {
    // OneDrive often moves this folder, so ask where it really is.
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Documents, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    if let Ok(p) = unsafe { SHGetKnownFolderPath(&FOLDERID_Documents, KF_FLAG_DEFAULT, None) } {
        let path = unsafe { p.to_string() }.map(PathBuf::from);
        unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
        if let Ok(path) = path
            && path.is_dir()
        {
            return path;
        }
    }
    let home = env_dir("USERPROFILE");
    let documents = home.join("Documents");
    if documents.is_dir() { documents } else { home }
}

/// A system program by full path, so nothing on PATH can stand in for it, and
/// without a console window flashing up.
fn system_tool(name: &str) -> Command {
    let mut c = Command::new(env_dir("SystemRoot").join("System32").join(name));
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    c.creation_flags(CREATE_NO_WINDOW).stdin(std::process::Stdio::null());
    c
}

pub fn open_path(path: &Path) {
    let mut c = Command::new(env_dir("SystemRoot").join("explorer.exe"));
    let _ = c.arg(path).spawn();
}

pub fn boot_time() -> Option<DateTime<Local>> {
    let up = unsafe { GetTickCount64() };
    Some(Local::now() - chrono::Duration::milliseconds(up as i64))
}

/// Keeps the PC from going to sleep until dropped. Must live on one thread.
pub struct Awake(std::marker::PhantomData<*const ()>);

pub fn keep_awake() -> Awake {
    unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
    Awake(std::marker::PhantomData)
}

impl Drop for Awake {
    fn drop(&mut self) {
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    }
}

pub fn hardware_errors_since(since: DateTime<Local>) -> Vec<(String, usize)> {
    // The log service writes with a short delay.
    std::thread::sleep(Duration::from_millis(500));
    let mut found: Vec<(String, usize)> = vec![];
    for e in query::hardware_events(since).unwrap_or_default() {
        if let Some((text, weight)) = e.meaning()
            && weight > parse::Weight::Note
        {
            match found.iter_mut().find(|f| f.0 == text) {
                Some(f) => f.1 += 1,
                None => found.push((text.into(), 1)),
            }
        }
    }
    found
}

pub fn memory() -> Memory {
    let mut s = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    let _ = unsafe { GlobalMemoryStatusEx(&mut s) };
    Memory { total: s.ullTotalPhys, available: s.ullAvailPhys }
}

pub fn cpus() -> Vec<Cpu> {
    let mut len = 0u32;
    let mut list = vec![];
    unsafe {
        let _ = GetLogicalProcessorInformationEx(RelationProcessorCore, None, &mut len);
        // u64 elements keep the buffer aligned for the structure.
        let mut buf = vec![0u64; len as usize / 8 + 1];
        let base = buf.as_mut_ptr() as *mut u8;
        if GetLogicalProcessorInformationEx(RelationProcessorCore, Some(base as *mut _), &mut len).is_err() {
            len = 0;
        }
        let (mut at, mut core) = (0usize, 0usize);
        while at + 8 <= len as usize {
            let info = &*(base.add(at) as *const SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX);
            let p = &info.Anonymous.Processor;
            for g in 0..p.GroupCount as usize {
                let mask = &*p.GroupMask.as_ptr().add(g);
                for bit in 0..usize::BITS as u8 {
                    if mask.Mask >> bit & 1 == 1 {
                        list.push(Cpu { index: 0, group: mask.Group, number: bit, core, class: p.EfficiencyClass });
                    }
                }
            }
            core += 1;
            at += (info.Size as usize).max(8);
        }
    }
    if list.is_empty() {
        let n = std::thread::available_parallelism().map_or(1, |n| n.get());
        list = (0..n).map(|i| Cpu { index: 0, group: 0, number: i as u8, core: i, class: 0 }).collect();
    }
    list.sort_by_key(|c| (c.group, c.number));
    list.iter_mut().enumerate().for_each(|(i, c)| c.index = i);
    list
}

pub fn pin_thread(cpu: &Cpu) {
    let affinity = GROUP_AFFINITY { Mask: 1 << cpu.number, Group: cpu.group, ..Default::default() };
    let _ = unsafe { SetThreadGroupAffinity(GetCurrentThread(), &affinity, None) };
}

/// Bytes locked so far. Windows only locks what the minimum working set covers.
static LOCKED: AtomicUsize = AtomicUsize::new(0);
static GROW: Mutex<()> = Mutex::new(());

fn working_set(locked: usize) {
    let floor = locked + (64 << 20);
    let _ = unsafe {
        SetProcessWorkingSetSizeEx(
            GetCurrentProcess(),
            floor,
            floor + (256 << 20),
            QUOTA_LIMITS_HARDWS_MIN_DISABLE | QUOTA_LIMITS_HARDWS_MAX_DISABLE,
        )
    };
}

impl LockedMem {
    pub fn new(len: usize) -> Option<Self> {
        unsafe {
            let ptr = VirtualAlloc(None, len, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            if ptr.is_null() {
                return None;
            }
            let _guard = GROW.lock().unwrap_or_else(|e| e.into_inner());
            working_set(LOCKED.load(Ordering::Relaxed) + len);
            let locked = VirtualLock(ptr, len).is_ok();
            if locked {
                LOCKED.fetch_add(len, Ordering::Relaxed);
            }
            Some(LockedMem { ptr: ptr as *mut u8, len, locked })
        }
    }
}

impl Drop for LockedMem {
    fn drop(&mut self) {
        unsafe {
            let _ = VirtualFree(self.ptr as *mut _, 0, MEM_RELEASE);
        }
        if self.locked {
            let _guard = GROW.lock().unwrap_or_else(|e| e.into_inner());
            let left = LOCKED.fetch_sub(self.len, Ordering::Relaxed) - self.len;
            if left == 0 {
                working_set(0);
            }
        }
    }
}

pub fn video_memory(vendor: u32, device: u32) -> Option<VideoMemory> {
    use windows::Win32::Graphics::Dxgi::*;
    use windows::core::Interface;
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        for i in 0.. {
            let adapter = factory.EnumAdapters1(i).ok()?;
            let Ok(desc) = adapter.GetDesc1() else { continue };
            if (desc.VendorId, desc.DeviceId) != (vendor, device) {
                continue;
            }
            let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            let a3: IDXGIAdapter3 = adapter.cast().ok()?;
            a3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info).ok()?;
            return Some(VideoMemory {
                dedicated: desc.DedicatedVideoMemory as u64,
                available: info.Budget.saturating_sub(info.CurrentUsage),
            });
        }
    }
    None
}

/// Opens Windows Memory Diagnostic, which asks when to restart.
pub fn schedule_boot_memory_test() -> io::Result<()> {
    system_tool("mdsched.exe").spawn().map(|_| ())
}

/// Plays a sound from memory without waiting for it to end.
pub fn play_wav(wav: &'static [u8]) -> bool {
    unsafe { PlaySoundW(PCWSTR(wav.as_ptr() as *const u16), None, SND_MEMORY | SND_ASYNC).as_bool() }
}

/// Follows the processor clock and any limits the firmware puts on it.
pub struct LimitWatch(Sampler<Option<String>>);

impl LimitWatch {
    pub fn start() -> Self {
        LimitWatch(Sampler::start(|wait: &dyn Fn(Duration) -> bool| {
            use windows::Win32::System::Performance::*;
            unsafe {
                let mut q = PDH_HQUERY::default();
                if PdhOpenQueryW(PCWSTR::null(), 0, &mut q) != 0 {
                    return None;
                }
                let add = |path: &str| {
                    let mut c = PDH_HCOUNTER::default();
                    (PdhAddEnglishCounterW(q, &HSTRING::from(path), 0, &mut c) == 0).then_some(c)
                };
                let base = add(r"\Processor Information(_Total)\Processor Frequency");
                let speed = add(r"\Processor Information(_Total)\% Processor Performance");
                let limit = add(r"\Processor Information(_Total)\% Performance Limit");
                let value = |c: Option<PDH_HCOUNTER>| {
                    let mut v = PDH_FMT_COUNTERVALUE::default();
                    (PdhGetFormattedCounterValue(c?, PDH_FMT_DOUBLE, None, &mut v) == 0).then_some(v.Anonymous.doubleValue)
                };
                PdhCollectQueryData(q);
                let (mut speeds, mut lowest, mut mhz) = (vec![], f64::MAX, 0.0);
                while wait(Duration::from_secs(1)) {
                    PdhCollectQueryData(q);
                    speeds.extend(value(speed).filter(|v| *v > 0.0));
                    lowest = value(limit).filter(|v| *v > 0.0).map_or(lowest, |v| v.min(lowest));
                    mhz = value(base).unwrap_or(mhz);
                }
                PdhCloseQuery(q);
                if speeds.is_empty() {
                    return None;
                }
                let mean = speeds.iter().sum::<f64>() / speeds.len() as f64;
                let mut text = format!("{mean:.0}% of the base clock on average");
                if mhz > 0.0 {
                    text += &format!(", about {:.2} GHz", mhz * mean / 100_000.0);
                }
                if lowest < 99.0 {
                    text += &format!("; firmware capped it at {lowest:.0}% at times");
                }
                Some(text)
            }
        }))
    }

    pub fn finish(mut self) -> Option<String> {
        self.0.finish()?
    }
}

/// Sensors of every card through the graphics driver interface Task Manager
/// uses. NVIDIA cards are left out when their own library already answers.
pub fn gpu_sensors(nvidia_done: bool) -> Vec<sensors::Sample> {
    use windows::Wdk::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Dxgi::*;
    let mut list = vec![];
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return list };
        for i in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(i) else { break };
            let Ok(desc) = adapter.GetDesc1() else { continue };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 || (nvidia_done && desc.VendorId == 0x10DE) {
                continue;
            }
            let mut open = D3DKMT_OPENADAPTERFROMLUID { AdapterLuid: desc.AdapterLuid, ..Default::default() };
            if D3DKMTOpenAdapterFromLuid(&mut open).is_err() {
                continue;
            }
            let mut data = D3DKMT_ADAPTER_PERFDATA::default();
            let mut ask = D3DKMT_QUERYADAPTERINFO {
                hAdapter: open.hAdapter,
                Type: KMTQAITYPE_ADAPTERPERFDATA,
                pPrivateDriverData: &mut data as *mut _ as *mut _,
                PrivateDriverDataSize: size_of_val(&data) as u32,
            };
            let ok = D3DKMTQueryAdapterInfo(&mut ask).is_ok();
            let _ = D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: open.hAdapter });
            if !ok {
                continue;
            }
            // Tenths of a unit. Drivers leave what they don't know at zero.
            let tenths = |v: u32| (v > 0).then_some(v as f64 / 10.0);
            let name = &desc.Description;
            list.push(sensors::Sample {
                key: format!("{:x}-{:x}", desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart),
                name: String::from_utf16_lossy(&name[..name.iter().position(|c| *c == 0).unwrap_or(name.len())]),
                temperature: tenths(data.Temperature),
                power_percent: tenths(data.Power),
                fan_rpm: (data.FanRPM > 0).then_some(data.FanRPM as f64),
                ..Default::default()
            });
        }
    }
    list
}

pub fn has_battery() -> bool {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut s = SYSTEM_POWER_STATUS::default();
    // 128 means no battery, 255 means unknown.
    unsafe { GetSystemPowerStatus(&mut s) }.is_ok() && s.BatteryFlag & 128 == 0
}

pub fn on_battery() -> bool {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut s = SYSTEM_POWER_STATUS::default();
    // 0 means unplugged, 1 plugged in, 255 unknown.
    has_battery() && unsafe { GetSystemPowerStatus(&mut s) }.is_ok() && s.ACLineStatus == 0
}

/// Who restarted the PC on purpose in that time, if anyone did.
pub fn planned_restart(from: DateTime<Local>, to: DateTime<Local>) -> Option<String> {
    let inside = |e: &parse::Event| e.time <= to;
    // Windows writes 1074 when a person or program asks for a restart, and 6006
    // when the log closes in order. A crash leaves neither.
    let asked = query::events("Provider[@Name='User32'] and EventID=1074", from, 100).unwrap_or_default();
    if let Some(e) = asked.iter().find(|e| inside(e)) {
        let program = e.data.first().map_or("", |d| d.1.as_str());
        return Some(program.rsplit('\\').next().unwrap_or(program).split(" (").next().unwrap_or("").to_string());
    }
    let closed = query::events("Provider[@Name='EventLog'] and EventID=6006", from, 100).unwrap_or_default();
    closed.iter().any(inside).then(String::new)
}
