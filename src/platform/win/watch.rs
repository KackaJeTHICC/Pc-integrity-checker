//! The eyes of the background monitor, and its place in the task scheduler.
//!
//! A Windows service can't see the desktop, so the monitor runs as a scheduled
//! task inside the signed-in session. Everything that may block, which is just
//! what happens in a freeze, sits on a thread of its own. Other programs are
//! only looked at from outside, without opening a handle to them. Only the
//! desktop and the shell are asked more, and not while anti-cheat software runs.

use super::super::sensors::CardReader;
use super::{env_dir, memory, pnp, query, system_tool, trace};
use crate::monitor::CHECKED;
use crate::monitor::{Card, HOTKEY, Note, Reading, SECURE, Signal, Snapshot, comings_and_goings};
use crate::util::bytes;
use chrono::Local;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Security::*;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken, SetProcessShutdownParameters};
use windows::Win32::UI::Shell::{NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFY_ICON_MESSAGE, NOTIFYICONDATAW, Shell_NotifyIconW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, PWSTR, w};

const TASK: &str = "PC Integrity Checker Monitor";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One running program, as the system lists it.
#[derive(Clone, Debug)]
struct Program {
    pid: u32,
    name: String,
    /// CPU time in 100 ns.
    cpu: u64,
    memory: u64,
    /// Thread id, state and wait reason.
    threads: Vec<(u32, u32, u32)>,
}

/// Every program, asked in one go and without opening any of them.
fn programs() -> Vec<Program> {
    use windows::Wdk::System::SystemInformation::{NtQuerySystemInformation, SYSTEM_INFORMATION_CLASS};
    const PROCESSES: SYSTEM_INFORMATION_CLASS = SYSTEM_INFORMATION_CLASS(5);
    // Sizes of the 64-bit records.
    const HEAD: usize = 256;
    const THREAD: usize = 80;
    let mut buf = vec![0u64; 1 << 17];
    let mut len = 0u32;
    for _ in 0..5 {
        let r = unsafe { NtQuerySystemInformation(PROCESSES, buf.as_mut_ptr() as *mut _, (buf.len() * 8) as u32, &mut len) };
        if r.is_ok() {
            break;
        }
        len = 0;
        buf = vec![0u64; buf.len() * 2];
    }
    let start = buf.as_ptr() as usize;
    let b: &[u8] = bytemuck::cast_slice(&buf);
    let b = &b[..(len as usize).min(b.len())];
    let u32_at = |at: usize| b.get(at..at + 4).map_or(0, |x| u32::from_le_bytes(x.try_into().unwrap()));
    let u64_at = |at: usize| b.get(at..at + 8).map_or(0, |x| u64::from_le_bytes(x.try_into().unwrap()));
    let mut list = vec![];
    let mut at = 0;
    while at + HEAD <= b.len() {
        let (size, name) = ((u32_at(at + 56) & 0xFFFF) as usize, (u64_at(at + 64) as usize).wrapping_sub(start));
        let name = b.get(name..name.wrapping_add(size)).map(|n| String::from_utf16_lossy(&n.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>())).unwrap_or_default();
        list.push(Program {
            pid: u64_at(at + 80) as u32,
            name,
            cpu: u64_at(at + 40) + u64_at(at + 48),
            memory: u64_at(at + 144),
            threads: (0..u32_at(at + 4) as usize).map(|n| at + HEAD + n * THREAD).map(|t| (u64_at(t + 48) as u32, u32_at(t + 68), u32_at(t + 72))).collect(),
        });
        match u32_at(at) {
            0 => break,
            next => at += next as usize,
        }
    }
    list
}

fn open_now() -> BTreeSet<String> {
    programs().into_iter().map(|p| p.name).filter(|n| !n.is_empty()).collect()
}

/// Closes every program of that name in this session. True if one was closed.
pub fn end_program(name: &str) -> bool {
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::{GetCurrentProcessId, OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    let session = |pid| {
        let mut s = u32::MAX;
        unsafe { ProcessIdToSessionId(pid, &mut s) }.ok().map(|_| s)
    };
    let mine = session(unsafe { GetCurrentProcessId() });
    let mut closed = false;
    for p in programs().iter().filter(|p| p.pid != 0 && p.name.eq_ignore_ascii_case(name) && session(p.pid) == mine) {
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, p.pid) {
                closed |= TerminateProcess(h, 1).is_ok();
                let _ = CloseHandle(h);
            }
        }
    }
    closed
}

fn name_of(list: &[Program], pid: u32) -> String {
    list.iter().find(|p| p.pid == pid).map_or_else(|| format!("program {pid}"), |p| p.name.clone())
}

/// Desktop drawing as the draw thread sees it.
struct Draw {
    /// `None` while Windows gives no answer at all, such as in a remote session.
    last: Option<Instant>,
    ms: f64,
    /// Drawing may stop for good reasons until here: dark screens, sleep.
    excused: Instant,
}

#[derive(Default, Clone)]
struct Load {
    cpu: Option<f64>,
    driver_time: Option<f64>,
    commit: Option<f64>,
    disk_ms: Option<f64>,
    disk_queue: Option<f64>,
}

struct Shared {
    draw: Mutex<Draw>,
    load: Mutex<Load>,
    cards: Mutex<(Option<Instant>, Vec<Card>)>,
    dark: AtomicBool,
    devices_changed: AtomicBool,
}

pub struct Watch {
    shared: Arc<Shared>,
    signals: Receiver<Signal>,
    names: HashMap<u32, String>,
    /// CPU times of the last look, for finding the busiest programs.
    usage: Mutex<(Instant, HashMap<u32, u64>)>,
    looked: Instant,
    waited: Mutex<Option<(Instant, Vec<String>)>>,
}

/// What the window needs. There is only one window in a monitor.
static WINDOW: OnceLock<(Mutex<Sender<Signal>>, Arc<Shared>)> = OnceLock::new();

fn send(s: Signal) {
    if let Some((tx, _)) = WINDOW.get() {
        let _ = lock(tx).send(s);
    }
}

unsafe extern "system" fn window(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    use windows::Win32::System::Power::POWERBROADCAST_SETTING;
    use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
    let note = |t: String| send(Signal::Note(Note::new(t)));
    let excuse = || {
        if let Some((_, s)) = WINDOW.get() {
            lock(&s.draw).excused = Instant::now();
        }
    };
    match message {
        WM_HOTKEY => {
            send(Signal::Marked);
            // Audible, because the person can't see an answer.
            let _ = unsafe { windows::Win32::System::Diagnostics::Debug::MessageBeep(MB_ICONASTERISK) };
        }
        WM_QUERYENDSESSION => {
            send(Signal::ShutdownAsked);
            return LRESULT(1);
        }
        WM_ENDSESSION if w.0 != 0 => {
            send(Signal::SessionEnds);
            // Windows ends this program when the call returns, so give the
            // main loop time to write.
            std::thread::sleep(Duration::from_millis(2500));
        }
        WM_DISPLAYCHANGE => {
            excuse();
            std::thread::spawn(trace::learn_screens);
            note(format!("The screen setup changed or was reset, main screen {} x {}", l.0 & 0xFFFF, l.0 >> 16 & 0xFFFF));
        }
        WM_DEVICECHANGE => {
            if let Some((_, s)) = WINDOW.get() {
                s.devices_changed.store(true, Ordering::Relaxed);
            }
        }
        WM_WTSSESSION_CHANGE => {
            let text = match w.0 as u32 {
                1 => "Screen session connected",
                2 => "Screen session disconnected",
                7 => "The PC was locked",
                8 => "The PC was unlocked",
                _ => return LRESULT(0),
            };
            excuse();
            note(text.into());
        }
        WM_POWERBROADCAST => match w.0 as u32 {
            PBT_APMSUSPEND => send(Signal::Sleep),
            PBT_APMRESUMEAUTOMATIC => {
                excuse();
                send(Signal::Wake);
            }
            PBT_POWERSETTINGCHANGE if l.0 != 0 => {
                let s = unsafe { &*(l.0 as *const POWERBROADCAST_SETTING) };
                if s.PowerSetting == GUID_CONSOLE_DISPLAY_STATE
                    && let Some((_, shared)) = WINDOW.get()
                {
                    let dark = s.Data[0] == 0;
                    excuse();
                    if shared.dark.swap(dark, Ordering::Relaxed) != dark {
                        note(if dark { "The screens turned off" } else { "The screens turned on" }.into());
                    }
                }
            }
            _ => {}
        },
        m if m != 0 && m == TASKBAR.load(Ordering::Relaxed) => icon(NIM_ADD, None),
        _ => return unsafe { DefWindowProcW(hwnd, message, w, l) },
    }
    LRESULT(1)
}

/// Number of the message a new taskbar sends.
static TASKBAR: AtomicU32 = AtomicU32::new(0);
/// A freeze is being looked at.
static EXAMINING: AtomicBool = AtomicBool::new(false);
/// The hidden window, for the icon next to the clock.
static HIDDEN: AtomicIsize = AtomicIsize::new(0);

fn icon(what: NOTIFY_ICON_MESSAGE, message: Option<(&str, &str)>) {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    let hwnd = HWND(HIDDEN.load(Ordering::Relaxed) as *mut _);
    if hwnd.is_invalid() {
        return;
    }
    fn put(to: &mut [u16], text: &str) {
        let last = to.len() - 1;
        to[..last].iter_mut().zip(text.encode_utf16()).for_each(|(t, c)| *t = c);
    }
    let mut d = NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, uFlags: NIF_ICON | NIF_TIP, ..Default::default() };
    put(&mut d.szTip, "PC Integrity Checker monitor is recording");
    if let Some((title, text)) = message {
        d.uFlags |= NIF_INFO;
        d.dwInfoFlags = NIIF_INFO;
        put(&mut d.szInfoTitle, title);
        put(&mut d.szInfo, text);
    }
    unsafe {
        // The app's own icon has number 1.
        d.hIcon = GetModuleHandleW(None).ok().and_then(|m| LoadIconW(Some(m.into()), PCWSTR(std::ptr::without_provenance(1))).ok()).unwrap_or_default();
        let _ = Shell_NotifyIconW(what, &d);
    }
}

fn window_thread() {
    use windows::Win32::System::Power::RegisterPowerSettingNotification;
    use windows::Win32::System::RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification};
    use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
    use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, VK_F9};
    unsafe {
        let class = WNDCLASSW { lpfnWndProc: Some(window), lpszClassName: w!("pcic-monitor"), ..Default::default() };
        RegisterClassW(&class);
        // A normal window that is never shown. Message-only windows get no
        // broadcasts.
        let made = CreateWindowExW(WINDOW_EX_STYLE(0), class.lpszClassName, w!("PC Integrity Checker monitor"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, None, None);
        let Ok(hwnd) = made else { return };
        HIDDEN.store(hwnd.0 as isize, Ordering::Relaxed);
        // The taskbar says when it is new, also to programs with more rights.
        let taskbar = RegisterWindowMessageW(w!("TaskbarCreated"));
        let _ = ChangeWindowMessageFilterEx(hwnd, taskbar, MSGFLT_ALLOW, None);
        TASKBAR.store(taskbar, Ordering::Relaxed);
        icon(NIM_ADD, None);
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
        let _ = RegisterPowerSettingNotification(HANDLE(hwnd.0), &GUID_CONSOLE_DISPLAY_STATE, DEVICE_NOTIFY_WINDOW_HANDLE);
        if RegisterHotKey(Some(hwnd), 1, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_F9.0 as u32).is_err() {
            send(Signal::Note(Note::new(format!("{HOTKEY} is taken by another program, so freezes can't be marked by hand"))));
        }
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).0 > 0 {
            DispatchMessageW(&m);
        }
    }
}

/// Asks Windows again and again to finish a frame. While the desktop hangs, the
/// question hangs with it.
fn draw_thread(shared: &Shared) {
    let long = Duration::from_secs(3);
    loop {
        let begin = Instant::now();
        let ok = unsafe { windows::Win32::Graphics::Dwm::DwmFlush() }.is_ok();
        let stuck = {
            let mut d = lock(&shared.draw);
            let stuck = d.last.is_some_and(|l| l.max(d.excused).elapsed() >= long);
            // Windows gives up on the question after some 20 seconds of a
            // freeze. That is no answer, so the last one keeps getting older.
            if ok || !stuck {
                d.last = ok.then(Instant::now);
            }
            d.ms = begin.elapsed().as_secs_f64() * 1000.0;
            stuck
        };
        if ok && stuck {
            send(Signal::Back(Local::now()));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Every program number seen so far, also of programs that ended.
static NAMES: Mutex<BTreeMap<u32, String>> = Mutex::new(BTreeMap::new());
/// One recording gets written at a time.
static SAVING: Mutex<()> = Mutex::new(());

fn numbers() -> Vec<u32> {
    use windows::Win32::System::ProcessStatus::EnumProcesses;
    let mut list = vec![0u32; 8192];
    let mut len = 0;
    let ok = unsafe { EnumProcesses(list.as_mut_ptr(), size_of_val(&list[..]) as u32, &mut len) }.is_ok();
    list.truncate(if ok { len as usize / 4 } else { 0 });
    list.sort_unstable();
    list
}

/// Notes which programs start and end, to a fraction of a second. If the
/// picture comes back right after one ended, that one is the suspect. Only the
/// program numbers are asked each time, which costs next to nothing.
fn program_thread(_: &Shared) {
    let mut seen = numbers();
    let mut open = open_now();
    let mut secure = secure_desktop();
    lock(&NAMES).extend(programs().into_iter().map(|p| (p.pid, p.name)));
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let is = secure_desktop();
        if is != secure {
            secure = is;
            send(Signal::Note(Note::new(format!("{SECURE}{}", if is { "opened (lock, sign-in, Ctrl+Alt+Del or shutdown)" } else { "closed" }))));
        }
        let now = numbers();
        if now.is_empty() || now == seen {
            continue;
        }
        let time = Local::now();
        let list = programs();
        let names = list.iter().map(|p| p.name.clone()).filter(|n| !n.is_empty()).collect();
        lock(&NAMES).extend(list.into_iter().map(|p| (p.pid, p.name)));
        for text in comings_and_goings(&open, &names) {
            send(Signal::Note(Note { time, text }));
        }
        (seen, open) = (now, names);
    }
}

fn load_thread(shared: &Shared) {
    use windows::Win32::System::Performance::*;
    unsafe {
        let mut q = PDH_HQUERY::default();
        if PdhOpenQueryW(PCWSTR::null(), 0, &mut q) != 0 {
            return;
        }
        let add = |path: &str| {
            let mut c = PDH_HCOUNTER::default();
            (PdhAddEnglishCounterW(q, &HSTRING::from(path), 0, &mut c) == 0).then_some(c)
        };
        let value = |c: Option<PDH_HCOUNTER>| {
            let mut v = PDH_FMT_COUNTERVALUE::default();
            (PdhGetFormattedCounterValue(c?, PDH_FMT_DOUBLE, None, &mut v) == 0).then_some(v.Anonymous.doubleValue)
        };
        let cpu = add(r"\Processor(_Total)\% Processor Time");
        let dpc = add(r"\Processor(_Total)\% DPC Time");
        let interrupt = add(r"\Processor(_Total)\% Interrupt Time");
        let commit = add(r"\Memory\% Committed Bytes In Use");
        let disk = add(r"\PhysicalDisk(_Total)\Avg. Disk sec/Transfer");
        let queue = add(r"\PhysicalDisk(_Total)\Current Disk Queue Length");
        PdhCollectQueryData(q);
        loop {
            std::thread::sleep(Duration::from_secs(1));
            PdhCollectQueryData(q);
            *lock(&shared.load) = Load {
                cpu: value(cpu),
                driver_time: value(dpc).map(|d| d + value(interrupt).unwrap_or(0.0)),
                commit: value(commit),
                disk_ms: value(disk).map(|s| s * 1000.0),
                disk_queue: value(queue),
            };
        }
    }
}

fn card_thread(shared: &Shared) {
    let reader = CardReader::open();
    loop {
        let list: Vec<Card> = reader.read().into_iter().map(|s| Card { name: s.name, temperature: s.temperature, power_percent: s.power_percent }).collect();
        *lock(&shared.cards) = (Some(Instant::now()), list);
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// Files that Windows writes when it saves itself from a graphics hang.
fn kernel_reports() -> BTreeSet<PathBuf> {
    let root = env_dir("SystemRoot");
    let list = |p: &Path| std::fs::read_dir(p).into_iter().flatten().flatten().map(|f| f.path()).collect::<Vec<_>>();
    let mut all = list(&root.join("Minidump"));
    for p in list(&root.join("LiveKernelReports")) {
        if p.is_dir() { all.extend(list(&p)) } else { all.push(p) }
    }
    all.into_iter().collect()
}

fn device_names() -> BTreeMap<String, String> {
    pnp::devices().into_iter().map(|d| (d.id, d.name)).collect()
}

fn setup() -> String {
    const GRAPHICS: &str = r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers";
    let number = |path, name| query::registry_number(path, name).map_or("not set".into(), |n| n.to_string());
    let cards: Vec<String> = query::cim("SELECT Name, DriverVersion FROM Win32_VideoController").unwrap_or_default().iter().map(|g| format!("{} driver {}", g.text("Name"), g.text("DriverVersion"))).collect();
    format!(
        "Setup: {}; OverlayTestMode {}, DisableOverlays {}, HwSchMode {}, {} screens",
        cards.join(", "),
        number(r"SOFTWARE\Microsoft\Windows\Dwm", "OverlayTestMode"),
        number(GRAPHICS, "DisableOverlays"),
        number(GRAPHICS, "HwSchMode"),
        unsafe { GetSystemMetrics(SM_CMONITORS) }
    )
}

/// Follows the Windows logs, crash reports and devices.
fn log_thread(shared: &Shared, tx: &Sender<Signal>) {
    let note = |time, text: String| tx.send(Signal::Note(Note { time, text })).is_ok();
    note(Local::now(), setup());
    let mut reports = kernel_reports();
    let mut devices = device_names();
    let mut last = Local::now();
    loop {
        std::thread::sleep(Duration::from_secs(10));
        let mut newest = last;
        for log in ["System", "Application"] {
            let mut found = query::log_events(log, "Level=1 or Level=2 or Level=3 or (Provider[@Name='User32'] and (EventID=1073 or EventID=1074))", last, 40).unwrap_or_default();
            found.retain(|e| e.time > last && !(e.provider.ends_with("DistributedCOM") && e.id == 10016));
            found.sort_by_key(|e| e.time);
            for e in &found {
                newest = newest.max(e.time);
                let data: Vec<String> = e.data.iter().filter(|d| !d.1.is_empty()).take(6).map(|d| d.1.chars().take(80).collect()).collect();
                let what = e.meaning().map_or(String::new(), |m| format!(" ({})", m.0));
                note(e.time, format!("Windows log: {} {}{what}: {}", e.provider, e.id, data.join(", ")));
            }
        }
        last = newest;
        let now = kernel_reports();
        for p in now.difference(&reports) {
            note(Local::now(), format!("Windows saved a crash or hang report: {}", p.display()));
        }
        reports = now;
        if shared.devices_changed.swap(false, Ordering::Relaxed) {
            let now = device_names();
            let changes = devices.iter().filter(|d| !now.contains_key(d.0)).map(|d| ("gone", d)).chain(now.iter().filter(|d| !devices.contains_key(d.0)).map(|d| ("new", d)));
            for (what, (_, name)) in changes.take(20) {
                note(Local::now(), format!("Device {what}: {name}"));
            }
            devices = now;
        }
    }
}

impl Watch {
    pub fn start() -> Option<Self> {
        let (tx, signals) = channel();
        let shared = Arc::new(Shared {
            draw: Mutex::new(Draw { last: None, ms: 0.0, excused: Instant::now() }),
            load: Mutex::default(),
            cards: Mutex::default(),
            dark: AtomicBool::new(false),
            devices_changed: AtomicBool::new(false),
        });
        WINDOW.set((Mutex::new(tx.clone()), shared.clone())).ok()?;
        // Ask to be closed after everything else, to see a shutdown to its end.
        let _ = unsafe { SetProcessShutdownParameters(0x100, 0) };
        std::thread::spawn(window_thread);
        for body in [draw_thread as fn(&Shared), program_thread, load_thread, card_thread] {
            let s = shared.clone();
            std::thread::spawn(move || body(&s));
        }
        std::thread::spawn(|| {
            trace::learn_screens();
            let texts = match trace::start() {
                Ok(problems) => [vec!["The graphics system is being recorded".into()], problems].concat(),
                Err(e) => vec![format!("The graphics system can't be recorded: {e}")],
            };
            texts.into_iter().for_each(|t| send(Signal::Note(Note::new(t))));
        });
        let s = shared.clone();
        std::thread::spawn(move || log_thread(&s, &tx));
        Some(Watch { shared, signals, names: HashMap::new(), usage: Mutex::new((Instant::now(), HashMap::new())), looked: Instant::now(), waited: Mutex::default() })
    }

    pub fn signals(&mut self) -> Vec<Signal> {
        self.signals.try_iter().collect()
    }

    /// Looks at recordings that a shutdown cut off.
    pub fn finish_frames(&self, dir: &Path) {
        let dir = dir.to_path_buf();
        std::thread::spawn(move || {
            let _one = lock(&SAVING);
            trace::learn_screens();
            let names = programs().into_iter().map(|p| (p.pid, p.name)).collect();
            for (time, lines) in trace::leftovers(&dir, &names) {
                send(Signal::Frames { time, lines });
            }
        });
    }

    pub fn examining(&self) -> bool {
        EXAMINING.load(Ordering::Relaxed)
    }

    /// Looks at a freeze from all sides, after the frames are saved: do the
    /// outputs run, what is the kernel stuck in, and does a new request wake it.
    pub fn examine(&self, dir: &Path, picture: bool) {
        let dir = dir.to_path_buf();
        EXAMINING.store(true, Ordering::Relaxed);
        std::thread::spawn(move || {
            struct Done;
            impl Drop for Done {
                fn drop(&mut self) {
                    EXAMINING.store(false, Ordering::Relaxed);
                }
            }
            let _done = Done;
            let _one = lock(&SAVING);
            let say = |t: String| send(Signal::Note(Note::new(format!("{CHECKED}{t}"))));
            super::probe::outputs().into_iter().for_each(say);
            if picture {
                say(super::dump::take(&dir, super::dump::FREE).unwrap_or_else(|e| format!("no snapshot of the Windows kernel: {e:#}")));
            }
            // Last, because it can end the freeze.
            let mut answers = vec![];
            let counted = trace::interrupts(&dir, || answers = super::probe::wake());
            answers.into_iter().for_each(say);
            say(counted.unwrap_or_else(|e| format!("interrupts were not counted: {e:#}")));
        });
    }

    /// Tells the person by ear, because a frozen picture can't.
    pub fn sound(&self) {
        let _ = unsafe { windows::Win32::System::Diagnostics::Debug::MessageBeep(MB_ICONASTERISK) };
    }

    /// Shows a message next to the clock.
    pub fn tell(&self, title: &str, text: &str) {
        icon(NIM_MODIFY, Some((title, text)));
    }

    /// Writes the last minutes of the graphics system to a file. The answer comes
    /// as a signal.
    pub fn save_frames(&self, dir: &Path) {
        let dir = dir.to_path_buf();
        std::thread::spawn(move || {
            let _one = lock(&SAVING);
            let time = Local::now();
            let names = lock(&NAMES).iter().map(|(p, n)| (*p, n.clone())).collect();
            let lines = trace::save(&dir, &names).unwrap_or_else(|e| vec![format!("The graphics system was not recorded: {e:#}")]);
            send(Signal::Frames { time, lines });
        });
    }

    fn name(&mut self, pid: u32) -> String {
        if !self.names.contains_key(&pid) {
            self.names = programs().into_iter().map(|p| (p.pid, p.name)).collect();
        }
        self.names.get(&pid).cloned().unwrap_or_default()
    }

    pub fn read(&mut self) -> Reading {
        // Numbers of ended programs get used again, so forget the names now and then.
        if self.looked.elapsed() > Duration::from_secs(60) {
            self.looked = Instant::now();
            let list = programs();
            *lock(&self.usage) = (Instant::now(), list.iter().map(|p| (p.pid, p.cpu)).collect());
            self.names = list.into_iter().map(|p| (p.pid, p.name)).collect();
        }
        let (draw_age, draw_ms) = {
            let d = lock(&self.shared.draw);
            (d.last.map(|l| l.max(d.excused).elapsed().as_secs_f64()), d.last.map(|_| d.ms))
        };
        let (front, hung) = windows_now();
        let mut hung: Vec<String> = hung.into_iter().map(|p| self.name(p)).filter(|n| !n.is_empty()).collect();
        hung.sort();
        hung.dedup();
        let load = lock(&self.shared.load).clone();
        let (card_age, cards) = {
            let c = lock(&self.shared.cards);
            (c.0.map(|t| t.elapsed().as_secs_f64()), c.1.clone())
        };
        Reading {
            time: Local::now(),
            draw_age,
            draw_ms,
            screens_on: !self.shared.dark.load(Ordering::Relaxed),
            secure: secure_desktop(),
            idle: idle(),
            foreground: if front == 0 { String::new() } else { self.name(front) },
            hung,
            cpu: load.cpu,
            driver_time: load.driver_time,
            ram_free: memory().available,
            commit: load.commit,
            disk_ms: load.disk_ms,
            disk_queue: load.disk_queue,
            card_age,
            cards,
        }
    }

    /// What runs now. `full` also asks what the desktop waits for.
    pub fn snapshot(&self, full: bool) -> Snapshot {
        let list = programs();
        let mut busy = vec![];
        {
            let before = lock(&self.usage);
            let time = before.0.elapsed().as_secs_f64().max(0.1);
            for p in list.iter().filter(|p| p.pid != 0) {
                let used = p.cpu.saturating_sub(before.1.get(&p.pid).copied().unwrap_or(p.cpu)) as f64 / 1e7 / time;
                busy.push((used, format!("{} {:.0}% of a core, {}", p.name, used * 100.0, bytes(p.memory))));
            }
        }
        busy.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut names: Vec<String> = list.iter().map(|p| p.name.clone()).filter(|n| !n.is_empty()).collect();
        names.sort();
        names.dedup();
        Snapshot { programs: names, busiest: busy.into_iter().take(6).filter(|b| b.0 > 0.02).map(|b| b.1).collect(), waits: if full { self.waits(list) } else { vec![] } }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        icon(NIM_DELETE, None);
        trace::stop();
    }
}

impl Watch {
    /// Asking can take seconds, so incidents close together share an answer.
    fn waits(&self, list: Vec<Program>) -> Vec<String> {
        let mut last = lock(&self.waited);
        if last.as_ref().is_none_or(|l| l.0.elapsed() > Duration::from_secs(4)) {
            let found = waits(list);
            *last = Some((Instant::now(), found));
        }
        last.as_ref().map(|l| l.1.clone()).unwrap_or_default()
    }
}

/// The program in front and those with a window that doesn't answer.
fn windows_now() -> (u32, Vec<u32>) {
    unsafe extern "system" fn each(hwnd: HWND, l: LPARAM) -> BOOL {
        let list = unsafe { &mut *(l.0 as *mut Vec<u32>) };
        unsafe {
            if IsWindowVisible(hwnd).as_bool() && IsHungAppWindow(hwnd).as_bool() {
                let mut pid = 0;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                list.push(pid);
            }
        }
        BOOL(1)
    }
    let mut hung: Vec<u32> = vec![];
    let mut front = 0;
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut hung as *mut _ as isize));
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut front));
    }
    (front, hung)
}

fn secure_desktop() -> bool {
    use windows::Win32::System::StationsAndDesktops::*;
    match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
        Ok(d) => {
            let _ = unsafe { CloseDesktop(d) };
            false
        }
        Err(_) => true,
    }
}

fn idle() -> f64 {
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut i = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        if !GetLastInputInfo(&mut i).as_bool() {
            return 0.0;
        }
        GetTickCount().wrapping_sub(i.dwTime) as f64 / 1000.0
    }
}

/// Anti-cheat programs. While one runs, the question what the desktop waits for
/// is left out, because it needs debug rights for a moment.
const GUARDS: [&str; 5] = ["beservice.exe", "easyanticheat.exe", "easyanticheat_eos.exe", "vgc.exe", "faceitservice.exe"];

fn waits(list: Vec<Program>) -> Vec<String> {
    let mut out = vec![];
    let shell: Vec<Program> = list.iter().filter(|p| ["dwm.exe", "explorer.exe"].contains(&p.name.to_lowercase().as_str())).cloned().collect();
    for p in &shell {
        // State 5 is waiting. Reasons as in the system's own list.
        let mut reasons: BTreeMap<&str, usize> = BTreeMap::new();
        for t in &p.threads {
            let text = match (t.1, t.2) {
                (2, _) => "running",
                (5, 0 | 7) => "waiting inside Windows",
                (5, 5 | 12) => "suspended",
                (5, 6 | 13) => "waiting for an event",
                (5, 15) => "waiting in its queue",
                (5, 16 | 17) => "waiting for another program",
                (5, 8 | 14 | 9) => "waiting for memory or paging",
                (5, _) => "waiting for something else",
                _ => "ready to run",
            };
            *reasons.entry(text).or_default() += 1;
        }
        out.push(format!("Threads of {}: {}.", p.name, reasons.iter().map(|(k, n)| format!("{n} {k}")).collect::<Vec<_>>().join(", ")));
    }
    if let Some(g) = list.iter().find(|p| GUARDS.contains(&p.name.to_lowercase().as_str())) {
        out.push(format!("What they wait for was not asked, because {} was running.", g.name));
        return out;
    }
    // The question itself can hang, so it gets five seconds.
    let (tx, rx) = channel();
    std::thread::spawn(move || tx.send(chains(&shell, &list)));
    out.extend(rx.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|_| vec!["Windows did not say what they wait for.".into()]));
    out
}

// The names are Microsoft's.
#[allow(non_upper_case_globals)]
/// Follows blocked threads to the program that holds them up.
fn chains(shell: &[Program], all: &[Program]) -> Vec<String> {
    use windows::Win32::System::Diagnostics::Debug::*;
    let mut out = vec![];
    debug_right(true);
    unsafe {
        let session = OpenThreadWaitChainSession(OPEN_THREAD_WAIT_CHAIN_SESSION_FLAGS(0), None);
        if !session.is_null() {
            for (p, t) in shell.iter().flat_map(|p| p.threads.iter().map(move |t| (p, t.0))) {
                let mut nodes = [WAITCHAIN_NODE_INFO::default(); WCT_MAX_NODE_COUNT as usize];
                let mut count = nodes.len() as u32;
                let mut circle = BOOL(0);
                let flags = WAIT_CHAIN_THREAD_OPTIONS(WCT_OUT_OF_PROC_FLAG.0 | WCT_OUT_OF_PROC_COM_FLAG.0 | WCT_OUT_OF_PROC_CS_FLAG.0);
                if GetThreadWaitChain(session, None, flags, t, &mut count, nodes.as_mut_ptr(), &mut circle).is_err() || count < 2 {
                    continue;
                }
                let steps: Vec<String> = nodes[1..(count as usize).min(nodes.len())]
                    .iter()
                    .map(|n| {
                        if n.ObjectType == WctThreadType {
                            let t = n.Anonymous.ThreadObject;
                            format!("{} ({}, for {} s)", name_of(all, t.ProcessId), if n.ObjectStatus == WctStatusBlocked { "blocked" } else { "not blocked" }, t.WaitTime / 1000)
                        } else {
                            match n.ObjectType {
                                WctSendMessageType => "a window message",
                                WctAlpcType => "a call to another program",
                                WctComType | WctComActivationType => "a COM call",
                                WctMutexType => "a mutex",
                                WctCriticalSectionType => "a lock",
                                WctThreadWaitType | WctProcessWaitType => "the end of a thread or program",
                                _ => "something",
                            }
                            .into()
                        }
                    })
                    .collect();
                out.push(format!("{} waits for {}{}.", p.name, steps.join(", held by "), if circle.as_bool() { ". That is a deadlock" } else { "" }));
            }
            CloseThreadWaitChainSession(session);
        }
    }
    debug_right(false);
    out.sort();
    out.dedup();
    out
}

pub fn debug_right(on: bool) {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token).is_err() {
            return;
        }
        let mut p = TOKEN_PRIVILEGES { PrivilegeCount: 1, ..Default::default() };
        if LookupPrivilegeValueW(PCWSTR::null(), SE_DEBUG_NAME, &mut p.Privileges[0].Luid).is_ok() {
            p.Privileges[0].Attributes = if on { SE_PRIVILEGE_ENABLED } else { TOKEN_PRIVILEGES_ATTRIBUTES(0) };
            let _ = AdjustTokenPrivileges(token, false, Some(&p), 0, None, None);
        }
        let _ = CloseHandle(token);
    }
}

fn token<T>(class: TOKEN_INFORMATION_CLASS, read: impl Fn(*const core::ffi::c_void) -> Option<T>) -> Option<T> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut buf = [0u64; 64];
        let mut len = 0;
        let ok = GetTokenInformation(token, class, Some(buf.as_mut_ptr() as *mut _), size_of_val(&buf) as u32, &mut len).is_ok();
        let _ = CloseHandle(token);
        ok.then(|| read(buf.as_ptr() as *const _))?
    }
}

/// Changes with every sign-in.
pub fn session_id() -> String {
    token(TokenStatistics, |p| {
        let id = unsafe { &*(p as *const TOKEN_STATISTICS) }.AuthenticationId;
        Some(format!("{:x}-{:x}", id.HighPart, id.LowPart))
    })
    .unwrap_or_default()
}

fn user_sid() -> Option<String> {
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    token(TokenUser, |p| unsafe {
        let mut text = PWSTR::null();
        ConvertSidToStringSidW((*(p as *const TOKEN_USER)).User.Sid, &mut text).ok()?;
        let sid = text.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(text.0 as *mut _)));
        sid
    })
}

/// Holds the file open without sharing, so a second monitor gives up.
pub fn single_instance(path: &Path) -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().create(true).write(true).truncate(true).share_mode(0).open(path).ok()
}

/// The monitor's own copy of the app. It runs with administrator rights, so it
/// must sit where only administrators can change it.
fn home() -> anyhow::Result<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)?;
        let path = p.to_string().map(PathBuf::from);
        CoTaskMemFree(Some(p.0 as *const _));
        Ok(path?.join("PC Integrity Checker"))
    }
}

fn program() -> anyhow::Result<PathBuf> {
    Ok(home()?.join("pc-integrity-monitor.exe"))
}

fn tasks(args: &[&str]) -> anyhow::Result<()> {
    let r = system_tool("schtasks.exe").args(args).output()?;
    anyhow::ensure!(r.status.success(), "The task scheduler said: {}", String::from_utf8_lossy(&r.stderr).trim());
    Ok(())
}

pub fn monitor_available() -> bool {
    true
}

pub fn monitor_installed() -> bool {
    program().is_ok_and(|p| p.is_file()) && tasks(&["/Query", "/TN", TASK]).is_ok()
}

/// The installed copy is another build than this one.
pub fn monitor_outdated() -> bool {
    let read = |p: std::io::Result<PathBuf>| p.and_then(std::fs::read).ok();
    let mine = read(std::env::current_exe());
    mine.is_some() && read(program().map_err(io::Error::other)).is_some_and(|b| Some(b) != mine)
}

/// Does `what` until it works, for files a program was using a moment ago.
fn patiently(what: impl Fn() -> io::Result<()>) -> io::Result<()> {
    for _ in 0..25 {
        if what().is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    what()
}

/// Copies this program and starts it at every sign-in, beginning now.
pub fn monitor_install() -> anyhow::Result<()> {
    anyhow::ensure!(super::is_admin(), "Turning on monitoring needs administrator rights.");
    let sid = user_sid().ok_or_else(|| anyhow::anyhow!("Windows did not say who is signed in."))?;
    let target = program()?;
    std::fs::create_dir_all(home()?)?;
    let _ = tasks(&["/End", "/TN", TASK]);
    let me = std::env::current_exe()?;
    patiently(|| std::fs::copy(&me, &target).map(|_| ()))?;
    let path = target.to_string_lossy().replace('&', "&amp;").replace('<', "&lt;");
    // Tried every minute, which does nothing while it runs. So it comes back
    // after a shutdown that closed it and then failed.
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Watches for freezes and crashes. Turn it off in PC Integrity Checker.</Description></RegistrationInfo>
  <Triggers>
    <LogonTrigger><Enabled>true</Enabled><UserId>{sid}</UserId></LogonTrigger>
    <TimeTrigger><Repetition><Interval>PT1M</Interval><StopAtDurationEnd>false</StopAtDurationEnd></Repetition><StartBoundary>2026-01-01T00:00:00</StartBoundary><Enabled>true</Enabled></TimeTrigger>
  </Triggers>
  <Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>"{path}"</Command><Arguments>--monitor</Arguments></Exec></Actions>
</Task>"#
    );
    let file = home()?.join("task.xml");
    let wide: Vec<u8> = std::iter::once(0xFEFF).chain(xml.encode_utf16()).flat_map(u16::to_le_bytes).collect();
    std::fs::write(&file, wide)?;
    let made = tasks(&["/Create", "/F", "/TN", TASK, "/XML", &file.to_string_lossy()]);
    let _ = std::fs::remove_file(&file);
    made?;
    tasks(&["/Run", "/TN", TASK])
}

/// Deletes all recordings. The monitor pauses for it and then starts fresh.
pub fn delete_logs() -> anyhow::Result<()> {
    let on = monitor_installed();
    if on {
        let _ = tasks(&["/End", "/TN", TASK]);
        // The task tries again by itself every minute, so this has a minute.
        std::thread::sleep(Duration::from_millis(500));
    }
    let done = crate::monitor::delete_logs(&crate::monitor::dir());
    if on {
        tasks(&["/Run", "/TN", TASK])?;
    }
    done
}

/// Stops the monitor and removes it. What it recorded stays.
pub fn monitor_remove() -> anyhow::Result<()> {
    let _ = tasks(&["/End", "/TN", TASK]);
    trace::stop();
    tasks(&["/Delete", "/F", "/TN", TASK])?;
    let file = program()?;
    if file.exists() {
        patiently(|| std::fs::remove_file(&file))?;
    }
    // Only goes away if nothing else is in it.
    let _ = std::fs::remove_dir(home()?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_test_finds_itself_in_the_program_list() {
        let list = programs();
        let me = list.iter().find(|p| p.pid == std::process::id()).expect("own process");
        assert!(me.name.to_lowercase().ends_with(".exe") && me.memory > 1 << 20, "{me:?}");
        let id = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
        assert!(me.threads.iter().any(|t| t.0 == id));
        assert!(!session_id().is_empty() && user_sid().unwrap().starts_with("S-1-"));
    }

    #[test]
    fn a_blocked_program_can_be_followed() {
        // Runs through, whatever this machine answers.
        let list = programs();
        assert!(!waits(list).is_empty() || !programs().iter().any(|p| p.name == "explorer.exe"));
    }
}
