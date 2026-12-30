//! A flight recorder for pictures. Windows itself keeps the last events of its
//! graphics system in memory, and only an incident writes them to a file. It
//! listens to Windows, not to programs, and touches no other process.

use super::watch::debug_right;
use crate::frames::{DRIVER, Stall, Stream, Switch, cause, describe, stalls};
use chrono::{DateTime, Local};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use windows::Win32::System::Diagnostics::Etw::*;
use windows::Win32::Foundation::LUID;
use windows::core::{GUID, HSTRING, PCWSTR, PWSTR, w};

/// One recording into memory. They are apart so that busy events can't push out
/// rare ones.
struct Session {
    name: PCWSTR,
    /// Start of the file name.
    file: &'static str,
    /// Of 256 KB each.
    buffers: u32,
    /// Keep the way through the kernel with each event.
    ways: bool,
}
/// 48 MB, which hold a minute or more.
const FRAMES: Session = Session { name: w!("PC Integrity Checker frames"), file: "frames", buffers: 192, ways: false };
/// Every refresh signal and what each waiting picture waits for.
const SIGNALS: Session = Session { name: w!("PC Integrity Checker signals"), file: "signals", buffers: 128, ways: false };
/// Orders from Windows to the driver, with who gave them. Rare, so hours fit.
const ORDERS: Session = Session { name: w!("PC Integrity Checker orders"), file: "orders", buffers: 64, ways: true };
const ALL: [&Session; 3] = [&FRAMES, &SIGNALS, &ORDERS];
/// The kernel's graphics part and the program that draws the desktop.
const KERNEL: GUID = GUID::from_u128(0x802ec45a_1e99_4b83_9920_87c98277ba9d);
const DESKTOP: GUID = GUID::from_u128(0x9e9bba3c_2e38_40cb_99f4_9e8281425164);
/// Kernel events on the way of a picture to the screen, by Windows' own names.
const WANTED: [&str; 12] = [
    "Present", "Flip", "FlipMultiPlaneOverlay", "MMIOFlip", "MMIOFlipMultiPlaneOverlay", "IndependentFlip", "VSyncDPC", "VSyncDPCMultiPlane", "HSyncDPCMultiPlane", "PresentHistory", "PresentHistoryDetailed", "QueuePacket",
];
/// Not VSyncWaiterChange, which comes 700 times a second and pushes out the rest.
const SIGNAL_EVENTS: [&str; 8] = [
    "VSyncInterrupt", "SetInterruptTargetPresentId", "PendingFlipsForThisEntry", "MmIoFlipRetry", "MmIoFlipResubmit", "SelectPresentAtFlip", "ReprogramVSyncSuppressionForPresent", "VSyncTimeStatistics",
];
const ORDER_EVENTS: [&str; 10] = [
    "ControlInterrupt", "Cancel", "ResumeSchedulerForVidPnSource", "SetTimingsFromVidPn", "MonitorPowerState", "TdrPayloadVSync", "SetVidPnSourceVisibility", "DdiSetPowerState", "DdiQueryChildStatus", "ChildStatus",
];

#[derive(Clone)]
pub struct Screen {
    /// The numbers the driver events use.
    pub source: u32,
    pub target: u32,
    pub card: LUID,
    pub name: String,
}

impl Screen {
    pub fn label(&self) -> String {
        format!("screen {} ({})", self.source, self.name)
    }
}

/// What hangs on each output. Asked in good times, because the question may hang
/// during a freeze.
static SCREENS: Mutex<Vec<Screen>> = Mutex::new(Vec::new());

pub fn list() -> Vec<Screen> {
    SCREENS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn learn_screens() {
    let found = screens();
    if !found.is_empty() {
        *SCREENS.lock().unwrap_or_else(|e| e.into_inner()) = found;
    }
}

/// Names by source. Two cards can both have a first screen.
fn labels() -> BTreeMap<u32, String> {
    let mut out: BTreeMap<u32, String> = BTreeMap::new();
    for s in list() {
        out.entry(s.source).and_modify(|o| *o += &format!(" or {}", s.name)).or_insert(s.name);
    }
    out
}

fn screens() -> Vec<Screen> {
    use windows::Win32::Devices::Display::*;
    let mut out = vec![];
    unsafe {
        let (mut np, mut nm) = (0, 0);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_err() {
            return out;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None).is_err() {
            return out;
        }
        for p in paths.iter().take(np as usize) {
            let t = p.targetInfo;
            let mut n = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            n.header = DISPLAYCONFIG_DEVICE_INFO_HEADER { r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, size: size_of_val(&n) as u32, adapterId: t.adapterId, id: t.id };
            let name = if DisplayConfigGetDeviceInfo(&mut n.header) == 0 { String::from_utf16_lossy(&n.monitorFriendlyDeviceName).trim_end_matches('\0').to_string() } else { String::new() };
            let link = match t.outputTechnology {
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL => "DisplayPort",
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI => "HDMI",
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI => "DVI",
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15 => "VGA",
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED => "built in",
                _ => "other link",
            };
            let rate = t.refreshRate.Numerator as f64 / t.refreshRate.Denominator.max(1) as f64;
            let text = format!("{}, {rate:.0} Hz, {link}", if name.is_empty() { "unnamed monitor" } else { &name });
            out.push(Screen { source: p.sourceInfo.id, target: t.id, card: t.adapterId, name: text });
        }
    }
    out
}

const BUFFER_KB: u32 = 256;
/// Recordings kept on the drive.
const KEEP: usize = 6;

#[repr(C)]
struct Properties {
    head: EVENT_TRACE_PROPERTIES,
    name: [u16; 128],
    file: [u16; 512],
}

fn properties(session: &Session, file: Option<&Path>) -> Box<Properties> {
    let mut p = Box::new(Properties { head: EVENT_TRACE_PROPERTIES::default(), name: [0; 128], file: [0; 512] });
    p.head.Wnode.BufferSize = size_of::<Properties>() as u32;
    p.head.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
    p.head.Wnode.ClientContext = 1;
    p.head.BufferSize = BUFFER_KB;
    p.head.MinimumBuffers = session.buffers;
    p.head.MaximumBuffers = session.buffers;
    p.head.LogFileMode = EVENT_TRACE_BUFFERING_MODE;
    p.head.LoggerNameOffset = std::mem::offset_of!(Properties, name) as u32;
    if let Some(f) = file {
        p.head.LogFileNameOffset = std::mem::offset_of!(Properties, file) as u32;
        let last = p.file.len() - 1;
        for (to, c) in p.file[..last].iter_mut().zip(HSTRING::from(f).iter()) {
            *to = *c;
        }
    }
    p
}

fn control(session: &Session, code: EVENT_TRACE_CONTROL, file: Option<&Path>) -> anyhow::Result<()> {
    let mut p = properties(session, file);
    let r = unsafe { ControlTraceW(CONTROLTRACE_HANDLE::default(), session.name, &mut p.head, code) };
    anyhow::ensure!(r.is_ok(), "Windows error {}", r.0);
    Ok(())
}

/// Ends the recording. It outlives the program that began it, so the next start
/// and the removal call this too.
pub fn stop() {
    for s in ALL.into_iter().chain([&INTERRUPTS]) {
        let _ = control(s, EVENT_TRACE_CONTROL_STOP, None);
    }
}

/// Text at a place in a record, as Windows' event descriptions keep it.
fn text(info: &[u64], at: u32) -> String {
    if at == 0 {
        return String::new();
    }
    let words: &[u16] = bytemuck::cast_slice(info);
    String::from_utf16_lossy(&words.get(at as usize / 2..).unwrap_or_default().iter().copied().take_while(|c| *c != 0).collect::<Vec<_>>()).trim().to_string()
}

/// Calls a Windows function that first tells the size it needs.
fn sized(call: impl Fn(*mut u8, &mut u32) -> u32) -> Option<Vec<u64>> {
    let mut size = 0;
    call(std::ptr::null_mut(), &mut size);
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u64; size as usize / 8 + 2];
    (call(buf.as_mut_ptr() as *mut u8, &mut size) == 0).then_some(buf)
}

/// Task and step name of an event.
fn names(info: &[u64]) -> (String, String) {
    let head = unsafe { &*(info.as_ptr() as *const TRACE_EVENT_INFO) };
    (text(info, head.TaskNameOffset), text(info, head.OpcodeNameOffset))
}

/// The events of a provider worth recording. This Windows is asked for them,
/// because numbers and flags differ between versions.
fn choose(session: &Session, provider: &GUID) -> Vec<(EVENT_DESCRIPTOR, String)> {
    let Some(list) = sized(|p, n| unsafe { TdhEnumerateManifestProviderEvents(provider, Some(p as *mut _), n) }) else { return vec![] };
    let events = unsafe {
        let head = &*(list.as_ptr() as *const PROVIDER_EVENT_INFO);
        std::slice::from_raw_parts(head.EventDescriptorsArray.as_ptr(), head.NumberOfEvents as usize)
    };
    events
        .iter()
        .filter_map(|d| {
            let info = sized(|p, n| unsafe { TdhGetManifestEventInformation(provider, d, Some(p as *mut _), n) })?;
            let task = names(&info).0;
            let good = if session.file == SIGNALS.file {
                SIGNAL_EVENTS.contains(&task.as_str())
            } else if session.file == ORDERS.file {
                !WANTED.contains(&task.as_str()) && ORDER_EVENTS.iter().any(|k| task.contains(k))
            } else if *provider == KERNEL {
                WANTED.contains(&task.as_str())
            } else {
                let t = task.to_uppercase();
                // The rest is bookkeeping, or about headsets, magnifiers and pens.
                ["SCHEDULE_PRESENT", "SCHEDULE_RENDER", "DIRECTFLIP", "OVERLAY_PRESENT", "INDEPENDENTFLIP", "ETWGUID_PRESENT", "UNPRESENTED", "RENDERSKIPPED", "FLIP_CONSUMED"].iter().any(|k| t.contains(k)) && !["STATS", "HISTORYTOKEN", "RENDERTIME"].iter().any(|k| t.contains(k))
            };
            good.then_some((*d, task))
        })
        .collect()
}

fn enable(what: &Session, session: CONTROLTRACE_HANDLE, provider: &GUID) -> anyhow::Result<()> {
    let events = choose(what, provider);
    let mut ids: Vec<u16> = events.iter().map(|e| e.0.Id).collect();
    ids.sort_unstable();
    ids.dedup();
    ids.truncate(64);
    anyhow::ensure!(!ids.is_empty(), "Windows does not know the events");
    // The top bits only name the log an event goes to.
    let keywords = events.iter().fold(0, |k, e| k | e.0.Keyword) & 0x0000_FFFF_FFFF_FFFF;
    let level = events.iter().map(|e| e.0.Level).max().unwrap_or(5);
    // Kind of list, padding, count, then the numbers.
    let mut filter: Vec<u16> = vec![1, ids.len() as u16];
    filter.extend(&ids);
    let list = EVENT_FILTER_DESCRIPTOR { Ptr: filter.as_ptr() as u64, Size: (filter.len() * 2) as u32, Type: EVENT_FILTER_TYPE_EVENT_ID };
    // The rare ones also say through which drivers the order came.
    let mut filters = vec![list];
    if what.ways {
        filters.push(EVENT_FILTER_DESCRIPTOR { Type: EVENT_FILTER_TYPE_STACKWALK, ..list });
    }
    let parameters = ENABLE_TRACE_PARAMETERS { Version: ENABLE_TRACE_PARAMETERS_VERSION_2, EnableProperty: if filters.len() > 1 { EVENT_ENABLE_PROPERTY_STACK_TRACE } else { 0 }, EnableFilterDesc: filters.as_mut_ptr(), FilterDescCount: filters.len() as u32, ..Default::default() };
    let r = unsafe { EnableTraceEx2(session, provider, EVENT_CONTROL_CODE_ENABLE_PROVIDER.0, level, keywords, 0, 0, Some(&parameters)) };
    anyhow::ensure!(r.is_ok(), "Windows error {}", r.0);
    Ok(())
}

fn begin(what: &Session) -> anyhow::Result<()> {
    let mut p = properties(what, None);
    let mut session = CONTROLTRACE_HANDLE::default();
    let r = unsafe { StartTraceW(&mut session, what.name, &mut p.head) };
    anyhow::ensure!(r.is_ok(), "Windows error {}", r.0);
    let kernel = enable(what, session, &KERNEL);
    let desktop = if what.file == FRAMES.file { enable(what, session, &DESKTOP) } else { Err(anyhow::anyhow!("not asked")) };
    if let (Err(e), Err(_)) = (kernel, desktop) {
        let _ = control(what, EVENT_TRACE_CONTROL_STOP, None);
        return Err(e);
    }
    Ok(())
}

/// Starts the recordings into memory. Only the first one has to work. The others
/// come back as sentences if they don't.
pub fn start() -> anyhow::Result<Vec<String>> {
    stop();
    begin(&FRAMES)?;
    Ok([&SIGNALS, &ORDERS].into_iter().filter_map(|s| begin(s).err().map(|e| format!("The {} of the graphics system can't be recorded: {e}", s.file))).collect())
}

/// Time stamp in the name of a recording.
fn stamp(path: &Path) -> Option<String> {
    let name = path.file_stem()?.to_str()?;
    ALL.iter().find_map(|s| name.strip_prefix(s.file)?.strip_prefix('-')).map(String::from)
}

/// Writes what is in memory to files and says what it shows. Recording goes on.
pub fn save(dir: &Path, programs: &HashMap<u32, String>) -> anyhow::Result<Vec<String>> {
    std::fs::create_dir_all(dir)?;
    // The name says it was not looked at yet, in case a shutdown comes first.
    let stamp = Local::now().format("%Y-%m-%d-%H%M%S").to_string();
    for s in [&SIGNALS, &ORDERS] {
        let _ = control(s, EVENT_TRACE_CONTROL_FLUSH, Some(&dir.join(format!("{}-{stamp}.part", s.file))));
    }
    control(&FRAMES, EVENT_TRACE_CONTROL_FLUSH, Some(&dir.join(format!("{}-{stamp}.part", FRAMES.file))))?;
    finish(dir, &stamp, programs, &modules())
}

fn finish(dir: &Path, stamp: &str, programs: &HashMap<u32, String>, modules: &[(u64, String)]) -> anyhow::Result<Vec<String>> {
    let lines = read(dir, stamp, programs, modules);
    for s in ALL {
        let file = dir.join(format!("{}-{stamp}.part", s.file));
        let _ = std::fs::rename(&file, file.with_extension("etl"));
    }
    let mut all: Vec<(String, PathBuf)> = std::fs::read_dir(dir)?.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "etl" || e == "txt")).filter_map(|p| Some((self::stamp(&p)?, p))).collect();
    all.sort();
    let mut stamps: Vec<String> = all.iter().map(|a| a.0.clone()).collect();
    stamps.dedup();
    let old = &stamps[..stamps.len().saturating_sub(KEEP)];
    for (_, p) in all.iter().filter(|a| old.contains(&a.0)) {
        let _ = std::fs::remove_file(p);
    }
    lines
}

/// Recordings the last run could not look at, with the time they were saved.
pub fn leftovers(dir: &Path, programs: &HashMap<u32, String>) -> Vec<(DateTime<Local>, Vec<String>)> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "part")).collect();
    files.sort();
    files
        .into_iter()
        .filter(|f| f.file_name().is_some_and(|n| n.to_string_lossy().starts_with(FRAMES.file)))
        .filter_map(|f| {
            let time = std::fs::metadata(&f).and_then(|m| m.modified()).map_or_else(|_| Local::now(), DateTime::from);
            // Drivers sit elsewhere after a restart, so their names would be wrong.
            Some((time, finish(dir, &stamp(&f)?, programs, &[]).unwrap_or_else(|e| vec![format!("A recording was cut short by the shutdown: {e:#}")])))
        })
        .collect()
}

/// Where each part of the kernel starts.
fn modules() -> Vec<(u64, String)> {
    use windows::Win32::System::ProcessStatus::{EnumDeviceDrivers, GetDeviceDriverBaseNameW};
    let mut list = vec![std::ptr::null_mut(); 2048];
    let mut size = 0;
    // Without this right Windows only says zero.
    debug_right(true);
    let ok = unsafe { EnumDeviceDrivers(list.as_mut_ptr(), size_of_val(&list[..]) as u32, &mut size) }.is_ok();
    list.truncate(if ok { size as usize / size_of::<usize>() } else { 0 });
    let mut out: Vec<(u64, String)> = list
        .into_iter()
        .filter(|b| !b.is_null())
        .map(|b| {
            let mut name = [0u16; 128];
            let n = unsafe { GetDeviceDriverBaseNameW(b, &mut name) } as usize;
            (b as u64, String::from_utf16_lossy(&name[..n]))
        })
        .collect();
    debug_right(false);
    out.sort();
    out
}

/// The way to an event through the kernel, nearest first.
fn stack(e: &EVENT_RECORD, modules: &[(u64, String)]) -> Vec<String> {
    let items = if e.ExtendedData.is_null() { &[][..] } else { unsafe { std::slice::from_raw_parts(e.ExtendedData, e.ExtendedDataCount as usize) } };
    let Some(item) = items.iter().find(|i| i.ExtType as u32 == EVENT_HEADER_EXT_TYPE_STACK_TRACE64) else { return vec![] };
    let count = (item.DataSize as usize / 8).saturating_sub(1);
    (1..=count)
        .map(|n| unsafe { std::ptr::read_unaligned((item.DataPtr as *const u64).add(n)) })
        .filter(|a| a >> 47 != 0)
        .map(|a| match modules[..modules.partition_point(|m| m.0 <= a)].last() {
            Some((base, name)) => format!("{name}+{:#x}", a - base),
            None => format!("{a:#x}"),
        })
        .collect()
}

/// Every field of an event with its name. Ends early at a field of a kind that
/// can't be walked over.
fn fields(event: *const EVENT_RECORD) -> String {
    let e = unsafe { &*event };
    let Some(info) = sized(|p, n| unsafe { TdhGetEventInformation(event, None, Some(p as *mut _), n) }) else { return String::new() };
    let mut data = if e.UserData.is_null() { &[][..] } else { unsafe { std::slice::from_raw_parts(e.UserData as *const u8, e.UserDataLength as usize) } };
    let head = info.as_ptr() as *const TRACE_EVENT_INFO;
    let list = unsafe { std::slice::from_raw_parts((&raw const (*head).EventPropertyInfoArray) as *const EVENT_PROPERTY_INFO, (*head).TopLevelPropertyCount as usize) };
    let mut out = vec![];
    for p in list {
        let name = text(&info, p.NameOffset);
        if p.Flags.0 != 0 || unsafe { p.Anonymous2.count } > 1 {
            out.push(format!("{name}..."));
            break;
        }
        let kind = unsafe { p.Anonymous1.nonStructType };
        let map = (kind.MapNameOffset != 0).then(|| PCWSTR((info.as_ptr() as *const u8).wrapping_add(kind.MapNameOffset as usize) as *const u16));
        let map = map.and_then(|m| sized(|p, n| unsafe { TdhGetEventMapInformation(event, m, Some(p as *mut _), n) }));
        let mut buf = [0u16; 256];
        let (mut size, mut used) = (size_of_val(&buf) as u32, 0u16);
        let r = unsafe { TdhFormatProperty(head, map.as_ref().map(|m| m.as_ptr() as *const _), 8, kind.InType, kind.OutType, p.Anonymous3.length, data, &mut size, Some(PWSTR(buf.as_mut_ptr())), &mut used) };
        if r != 0 {
            out.push(format!("{name}?"));
            break;
        }
        out.push(format!("{name}={}", String::from_utf16_lossy(&buf).split('\0').next().unwrap_or_default().trim()));
        data = data.get(used as usize..).unwrap_or_default();
    }
    out.join(" ")
}

/// Name and screen field of a kind of event.
type What = (String, Option<&'static [u16]>);

#[derive(Default)]
struct Reader {
    /// By provider, number and version.
    kinds: HashMap<(u128, u16, u8), What>,
    streams: BTreeMap<(u32, Option<u32>, String), Vec<i64>>,
    first: i64,
    last: i64,
    /// Spans whose events are kept with all their fields.
    spans: Vec<(i64, i64)>,
    modules: Vec<(u64, String)>,
    rows: std::collections::VecDeque<Row>,
}

/// One event in full.
struct Row {
    time: i64,
    name: String,
    screen: Option<u32>,
    /// Whether an order turned the refresh signal on.
    on: Option<bool>,
    program: u32,
    fields: String,
    stack: Vec<String>,
}
/// The newest ones stay.
const MOST_ROWS: usize = 60_000;

/// These carry the number of their screen.
fn driver_event(name: &str) -> bool {
    name.contains("Sync") || name.starts_with("MMIO")
}

fn property(event: *const EVENT_RECORD, name: &[u16]) -> Option<u32> {
    let d = PROPERTY_DATA_DESCRIPTOR { PropertyName: name.as_ptr() as u64, ArrayIndex: u32::MAX, Reserved: 0 };
    let mut buf = [0u8; 4];
    (unsafe { TdhGetProperty(event, None, &[d], &mut buf) } == 0).then(|| u32::from_le_bytes(buf))
}

unsafe extern "system" fn each(event: *mut EVENT_RECORD) {
    let e = unsafe { &*event };
    let reader = unsafe { &mut *(e.UserContext as *mut Reader) };
    let (provider, d, time) = (e.EventHeader.ProviderId, e.EventHeader.EventDescriptor, e.EventHeader.TimeStamp);
    if provider != KERNEL && provider != DESKTOP {
        return;
    }
    let (name, screen) = reader
        .kinds
        .entry((provider.to_u128(), d.Id, d.Version))
        .or_insert_with(|| {
            let (task, step) = sized(|p, n| unsafe { TdhGetEventInformation(event, None, Some(p as *mut _), n) }).map_or_else(|| (format!("Event {}", d.Id), String::new()), |i| names(&i));
            // Only signals of the screens themselves are worth splitting.
            let fields: [&'static [u16]; 2] = unsafe { [w!("VidPnSourceId").as_wide_with_end(), w!("VidPnTargetId").as_wide_with_end()] };
            let screen = fields.into_iter().find(|f| (driver_event(&task)) && property(event, f).is_some());
            let step = if step.is_empty() || step == "Info" { String::new() } else { format!(" {step}") };
            (format!("{task}{step}"), screen)
        })
        .clone();
    if reader.first == 0 {
        reader.first = time;
    }
    reader.last = reader.last.max(time);
    // These come from interrupts, where the running program is chance.
    let driver = driver_event(&name);
    if reader.spans.iter().any(|s| (s.0..=s.1).contains(&time)) {
        let source = property(event, unsafe { w!("VidPnSourceId").as_wide_with_end() });
        let target = property(event, unsafe { w!("VidPnTargetId").as_wide_with_end() });
        // Windows' names for the values: 0 is on, the others are kinds of off.
        let states: [&[u16]; 4] = unsafe { [w!("VsyncState").as_wide_with_end(), w!("CrtcVsyncState").as_wide_with_end(), w!("InterruptState").as_wide_with_end(), w!("State").as_wide_with_end()] };
        let on = name.contains("ControlInterrupt").then(|| states.into_iter().find_map(|s| property(event, s))).flatten().map(|v| v == 0);
        let screen = source.or_else(|| target.and_then(|t| list().into_iter().find(|s| s.target == t).map(|s| s.source)));
        let row = Row { time, name: name.clone(), screen, on, program: e.EventHeader.ProcessId, fields: fields(event), stack: stack(e, &reader.modules) };
        if reader.rows.len() >= MOST_ROWS {
            reader.rows.pop_front();
        }
        reader.rows.push_back(row);
    }
    let key = if driver { (0, screen.and_then(|f| property(event, f)), name) } else { (e.EventHeader.ProcessId, None, name) };
    reader.streams.entry(key).or_default().push(time);
}

/// Hands every event of a file to a function.
fn play(file: &Path, each: unsafe extern "system" fn(*mut EVENT_RECORD), context: *mut core::ffi::c_void) -> anyhow::Result<()> {
    let mut path: Vec<u16> = HSTRING::from(file).iter().copied().chain([0]).collect();
    let mut log = EVENT_TRACE_LOGFILEW { LogFileName: PWSTR(path.as_mut_ptr()), Context: context, ..Default::default() };
    log.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_EVENT_RECORD;
    log.Anonymous2.EventRecordCallback = Some(each);
    unsafe {
        let h = OpenTraceW(&mut log);
        anyhow::ensure!(h.Value != u64::MAX, "The recording could not be opened: {}", windows::core::Error::from_thread());
        let r = ProcessTrace(&[h], None, None);
        let _ = CloseTrace(h);
        anyhow::ensure!(r.is_ok(), "The recording could not be read, Windows error {}", r.0);
    }
    Ok(())
}

fn walk(file: &Path, mut reader: Box<Reader>) -> anyhow::Result<Box<Reader>> {
    play(file, each, &mut *reader as *mut Reader as *mut _)?;
    Ok(reader)
}

/// Windows' own log of interrupts. Busy, so it only runs for seconds.
const INTERRUPTS: Session = Session { name: w!("PC Integrity Checker interrupts"), file: "interrupts", buffers: 128, ways: false };
const PERF_INFO: GUID = GUID::from_u128(0xce1dbfb4_137e_4da6_87b0_3f59aa102cbc);

#[derive(Default)]
struct Counter {
    /// Start address of the routine and whether it is the interrupt itself or
    /// the work after it.
    calls: HashMap<(u64, bool), u32>,
}

unsafe extern "system" fn count(event: *mut EVENT_RECORD) {
    let e = unsafe { &*event };
    let direct = match e.EventHeader.EventDescriptor.Opcode {
        67 | 50 => true,
        66 | 68 | 69 => false,
        _ => return,
    };
    // Both kinds start with a time and the address.
    if e.EventHeader.ProviderId == PERF_INFO && e.UserDataLength >= 16 {
        let routine = unsafe { std::ptr::read_unaligned((e.UserData as *const u64).add(1)) };
        *unsafe { &mut *(e.UserContext as *mut Counter) }.calls.entry((routine, direct)).or_default() += 1;
    }
}

/// Counts which drivers get interrupts while `what` runs.
pub fn interrupts(dir: &Path, what: impl FnOnce()) -> anyhow::Result<String> {
    let file = dir.join("interrupts.tmp");
    let _ = control(&INTERRUPTS, EVENT_TRACE_CONTROL_STOP, None);
    let mut p = properties(&INTERRUPTS, Some(&file));
    p.head.LogFileMode = EVENT_TRACE_FILE_MODE_SEQUENTIAL | EVENT_TRACE_SYSTEM_LOGGER_MODE;
    p.head.MaximumFileSize = 200;
    p.head.EnableFlags = EVENT_TRACE_FLAG_INTERRUPT | EVENT_TRACE_FLAG_DPC;
    let mut session = CONTROLTRACE_HANDLE::default();
    let r = unsafe { StartTraceW(&mut session, INTERRUPTS.name, &mut p.head) };
    let begin = std::time::Instant::now();
    what();
    // An answer can come within milliseconds, which is too short to count.
    std::thread::sleep(std::time::Duration::from_secs(2).saturating_sub(begin.elapsed()));
    anyhow::ensure!(r.is_ok(), "Windows error {}", r.0);
    let seconds = begin.elapsed().as_secs_f64();
    control(&INTERRUPTS, EVENT_TRACE_CONTROL_STOP, None)?;
    let mut counter = Box::<Counter>::default();
    let done = play(&file, count, &mut *counter as *mut Counter as *mut _);
    let _ = std::fs::remove_file(&file);
    done?;
    let modules = modules();
    let mut sums: BTreeMap<String, (u32, u32)> = BTreeMap::new();
    for ((routine, direct), n) in counter.calls {
        let name = modules[..modules.partition_point(|m| m.0 <= routine)].last().map_or("unknown", |m| m.1.as_str());
        let s = sums.entry(name.to_string()).or_default();
        *(if direct { &mut s.0 } else { &mut s.1 }) += n;
    }
    let mut list: Vec<_> = sums.into_iter().collect();
    // Graphics drivers first, because they are the question.
    list.sort_by_key(|(n, s)| (!["amdkmdag", "nvlddmkm", "igdkmd", "dxgkrnl"].iter().any(|g| n.to_lowercase().starts_with(g)), std::cmp::Reverse(s.0 + s.1)));
    let text: Vec<String> = list.iter().take(8).map(|(n, (i, d))| format!("{n} {i} interrupts and {d} follow-ups")).collect();
    Ok(format!("interrupts in {seconds:.1} s: {}", if text.is_empty() { "none seen".into() } else { text.join(", ") }))
}

/// The number in the name of a driver stream.
fn number(who: &str) -> Option<u32> {
    who.split("screen ").nth(1)?.split(' ').next()?.parse().ok()
}

/// The drivers an order came through, without the kernel's own bookkeeping.
fn way(stack: &[String]) -> String {
    let mut names: Vec<&str> = stack.iter().filter_map(|s| s.split('+').next()).filter(|n| !n.eq_ignore_ascii_case("ntoskrnl.exe")).collect();
    names.dedup();
    names.truncate(4);
    if names.is_empty() { "way not known".into() } else { format!("through {}", names.join(" < ")) }
}

/// Goes from the stalled screens to the order or signal that was missing.
fn explain(dir: &Path, stamp: &str, first: i64, length: f64, found: &[Stall], programs: &HashMap<u32, String>, modules: &[(u64, String)]) -> Vec<String> {
    let seconds = |t: i64| (t - first) as f64 / 1e7;
    let back = |s: f64| first + (s * 1e7) as i64;
    let open = |s: &Session, spans: Vec<(i64, i64)>| walk(&dir.join(format!("{}-{stamp}.part", s.file)), Box::new(Reader { spans, modules: modules.to_vec(), ..Default::default() }));
    let orders = open(&ORDERS, vec![(0, i64::MAX)]);
    // Refresh signals come by the hundred each second, so only the moments that matter.
    let around: Vec<(i64, i64)> = found.iter().flat_map(|s| [(s.from - 0.2, s.from + 0.3), (s.asked - 0.1, s.asked + 0.3), (s.to.unwrap_or(length) - 0.3, s.to.unwrap_or(length) + 0.1)]).map(|(a, b)| (back(a), back(b))).collect();
    let signals = open(&SIGNALS, around);
    let mut out = vec![];
    for (what, r) in [("orders to the driver", &orders), ("refresh signals", &signals)] {
        if let Err(e) = r {
            out.push(format!("The recording of the {what} is missing: {e}"));
        }
    }
    let clock = |t: i64| DateTime::from_timestamp_micros(t / 10 - 11_644_473_600_000_000).unwrap_or_default().with_timezone(&Local).format("%H:%M:%S%.6f").to_string();
    let who = |p: u32| programs.get(&p).cloned().unwrap_or_else(|| format!("program {p}"));
    let show = |r: &Row| {
        let screen = r.screen.map_or(String::new(), |s| format!(", screen {s}"));
        let way = if r.stack.is_empty() { String::new() } else { format!(" | through {}", r.stack.join(" < ")) };
        format!("{} {}{screen}: {} | in {}{way}", clock(r.time), r.name, r.fields, who(r.program))
    };
    let mut rows: Vec<&Row> = [&orders, &signals].into_iter().flatten().flat_map(|r| &r.rows).collect();
    rows.sort_by_key(|r| r.time);
    let file = dir.join(format!("{}-{stamp}.txt", FRAMES.file));
    // The moments that matter, or the last two minutes if nothing stalled.
    let spans: Vec<(f64, f64)> = if found.is_empty() { vec![(length - 120.0, f64::MAX)] } else { found.iter().flat_map(|s| [(s.from - 5.0, s.asked + 5.0), (s.to.unwrap_or(length) - 5.0, s.to.unwrap_or(length) + 2.0)]).collect() };
    rows.retain(|r| spans.iter().any(|s| (s.0..=s.1).contains(&seconds(r.time))));
    let _ = std::fs::write(&file, rows.iter().map(|r| show(r) + "\r\n").collect::<String>());
    // Back to before the last refresh signal, with orders in it at all.
    let reaches = |from: f64| orders.as_ref().is_ok_and(|r| r.first != 0 && seconds(r.first) < from - 1.0);
    for s in found {
        let complete = reaches(s.from);
        let screen = number(&s.who);
        let orders_here: Vec<&Row> = orders.iter().flat_map(|r| &r.rows).filter(|r| r.screen.is_some() && r.screen == screen).collect();
        let switches: Vec<Switch> = orders_here.iter().filter_map(|r| Some(Switch { time: seconds(r.time), on: r.on?, by: format!("{}, {}", who(r.program), way(&r.stack)) })).collect();
        // By target number here, because the raw signal comes from the output.
        let targets: Vec<u32> = list().into_iter().filter(|l| Some(l.source) == screen).map(|l| l.target).collect();
        let raw: Vec<f64> = signals.iter().flat_map(|r| &r.streams).filter(|((_, t, name), _)| name.starts_with("VSyncInterrupt") && t.is_some_and(|t| targets.contains(&t))).flat_map(|(_, times)| times.iter().map(|t| seconds(*t))).collect();
        let moment = |t: f64| clock(back(t));
        out.push(cause(s, length, &switches, complete, &raw, &moment));
        let near = |r: &&&Row| {
            let t = seconds(r.time);
            (s.from - 0.5..s.asked + 1.0).contains(&t) || s.to.is_some_and(|e| (e - 0.5..e + 0.1).contains(&t))
        };
        out.extend(orders_here.iter().filter(near).take(12).map(|r| format!("Order: {}", show(r))));
    }
    if !rows.is_empty() && !found.is_empty() {
        out.push(format!("Every order and signal around it is in {}", file.display()));
    }
    out
}

fn read(dir: &Path, stamp: &str, programs: &HashMap<u32, String>, modules: &[(u64, String)]) -> anyhow::Result<Vec<String>> {
    let reader = walk(&dir.join(format!("{}-{stamp}.part", FRAMES.file)), Box::default())?;
    anyhow::ensure!(reader.first != 0, "The recording is empty");
    let screens = labels();
    let seconds = |t: i64| (t - reader.first) as f64 / 1e7;
    // Several processes of one program count as one.
    let mut merged: BTreeMap<(String, String), Vec<f64>> = BTreeMap::new();
    for ((pid, screen, what), times) in &reader.streams {
        let who = match (pid, screen) {
            (0, Some(s)) => format!("{DRIVER}, screen {s}{}", screens.get(s).map_or(String::new(), |n| format!(" ({n})"))),
            (0, None) => DRIVER.into(),
            (p, _) => programs.get(p).cloned().unwrap_or_else(|| format!("program {p}")),
        };
        merged.entry((who, what.clone())).or_default().extend(times.iter().map(|t| seconds(*t)));
    }
    let streams: Vec<Stream> = merged
        .into_iter()
        .map(|((who, what), mut times)| {
            times.sort_by(f64::total_cmp);
            Stream { who, what, times }
        })
        .collect();
    // Windows counts from 1601 in steps of 100 ns.
    let begin = DateTime::from_timestamp_micros(reader.first / 10 - 11_644_473_600_000_000).unwrap_or_default().with_timezone(&Local);
    let length = seconds(reader.last);
    let mut lines = describe(&streams, begin, length);
    let more = explain(dir, stamp, reader.first, length, &stalls(&streams, length), programs, modules);
    // Right below the sentences about the stall.
    let at = lines.iter().rposition(|l| l.starts_with(crate::frames::STALLED)).map_or(1, |p| p + 1).min(lines.len());
    lines.splice(at..at, more);
    for (n, name) in &screens {
        if !streams.iter().any(|s| s.what.contains("VSync") && s.who.starts_with(&format!("{DRIVER}, screen {n} "))) {
            lines.push(format!("No refresh signal at all came from screen {n} ({name}). That is normal if nothing changed on it, and a fault if it should have shown something new"));
        }
    }
    Ok(lines)
}

trait WithEnd {
    /// The text with its closing zero, as Windows wants it.
    unsafe fn as_wide_with_end(&self) -> &'static [u16];
}

impl WithEnd for PCWSTR {
    unsafe fn as_wide_with_end(&self) -> &'static [u16] {
        unsafe { std::slice::from_raw_parts(self.0, self.len() + 1) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_windows_knows_the_events() {
        for (s, p) in [(&FRAMES, KERNEL), (&FRAMES, DESKTOP), (&SIGNALS, KERNEL), (&ORDERS, KERNEL)] {
            println!("--- {}", s.file);
            let list = choose(s, &p);
            for (d, name) in &list {
                println!("{} v{} level {} keyword {:#x} {name}", d.Id, d.Version, d.Level, d.Keyword);
            }
            assert!(!list.is_empty() && list.iter().map(|l| l.0.Id).collect::<std::collections::BTreeSet<_>>().len() <= 64);
        }
        for name in ["SCHEDULE_PRESENT", "SCHEDULE_RENDER"] {
            assert!(choose(&FRAMES, &DESKTOP).iter().any(|k| k.1 == name), "{name}");
        }
        let kernel = choose(&FRAMES, &KERNEL);
        for name in ["Present", "VSyncDPC", "QueuePacket"] {
            assert!(kernel.iter().any(|k| k.1 == name), "{name}");
        }
        assert!(choose(&SIGNALS, &KERNEL).iter().any(|k| k.1 == "VSyncInterrupt"));
        assert!(choose(&ORDERS, &KERNEL).iter().any(|k| k.1.contains("ControlInterrupt")));
    }

    /// Needs administrator rights and a desktop, so CI asks for it by name.
    #[test]
    #[ignore = "records the graphics system"]
    fn events_are_read_in_full() {
        const TRY: Session = Session { name: w!("PC Integrity Checker test"), file: "frames", buffers: 64, ways: true };
        let _ = control(&TRY, EVENT_TRACE_CONTROL_STOP, None);
        begin(&TRY).unwrap();
        let mut window = std::process::Command::new("winver").spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(4));
        let file = std::env::temp_dir().join("pcic-try.etl");
        let saved = control(&TRY, EVENT_TRACE_CONTROL_FLUSH, Some(&file));
        let _ = window.kill();
        let _ = window.wait();
        let _ = control(&TRY, EVENT_TRACE_CONTROL_STOP, None);
        saved.unwrap();
        let r = walk(&file, Box::new(Reader { spans: vec![(0, i64::MAX)], modules: modules(), ..Default::default() })).unwrap();
        std::fs::remove_file(&file).unwrap();
        let mut seen = std::collections::BTreeSet::new();
        for row in r.rows.iter().filter(|r| seen.insert(r.name.clone())) {
            println!("{}: {} | {}", row.name, row.fields, row.stack.join(" < "));
        }
        assert!(r.rows.iter().any(|r| r.fields.matches('=').count() > 3), "no fields");
        assert!(r.rows.iter().any(|r| r.stack.iter().any(|s| s.contains("dxgkrnl.sys+"))), "no way through the kernel");
    }
}
