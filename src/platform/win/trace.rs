//! A flight recorder for pictures. Windows itself keeps the last events of its
//! graphics system in memory, and only an incident writes them to a file. It
//! listens to Windows, not to programs, and touches no other process.

use crate::frames::{DRIVER, Stream, describe};
use chrono::{DateTime, Local};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use windows::Win32::System::Diagnostics::Etw::*;
use windows::core::{GUID, HSTRING, PCWSTR, PWSTR, w};

const SESSION: PCWSTR = w!("PC Integrity Checker frames");
/// The kernel's graphics part and the program that draws the desktop.
const KERNEL: GUID = GUID::from_u128(0x802ec45a_1e99_4b83_9920_87c98277ba9d);
const DESKTOP: GUID = GUID::from_u128(0x9e9bba3c_2e38_40cb_99f4_9e8281425164);
/// Kernel events on the way of a picture to the screen, by Windows' own names.
const WANTED: [&str; 12] = [
    "Present", "Flip", "FlipMultiPlaneOverlay", "MMIOFlip", "MMIOFlipMultiPlaneOverlay", "IndependentFlip", "VSyncDPC", "VSyncDPCMultiPlane", "HSyncDPCMultiPlane", "PresentHistory", "PresentHistoryDetailed", "QueuePacket",
];
/// What hangs on each output, by the number the driver events use. Asked in
/// good times, because the question may hang during a freeze.
static SCREENS: Mutex<BTreeMap<u32, String>> = Mutex::new(BTreeMap::new());

pub fn learn_screens() {
    let found = screens();
    if !found.is_empty() {
        *SCREENS.lock().unwrap_or_else(|e| e.into_inner()) = found;
    }
}

fn screens() -> BTreeMap<u32, String> {
    use windows::Win32::Devices::Display::*;
    let mut out: BTreeMap<u32, String> = BTreeMap::new();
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
            // Two cards can both have a first screen.
            out.entry(p.sourceInfo.id).and_modify(|o| *o += &format!(" or {text}")).or_insert(text);
        }
    }
    out
}

/// Buffers of 256 KB, 48 MB together, which hold a minute or more.
const BUFFER_KB: u32 = 256;
const BUFFERS: u32 = 192;
/// Recordings kept on the drive.
const KEEP: usize = 6;

#[repr(C)]
struct Properties {
    head: EVENT_TRACE_PROPERTIES,
    name: [u16; 128],
    file: [u16; 512],
}

fn properties(file: Option<&Path>) -> Box<Properties> {
    let mut p = Box::new(Properties { head: EVENT_TRACE_PROPERTIES::default(), name: [0; 128], file: [0; 512] });
    p.head.Wnode.BufferSize = size_of::<Properties>() as u32;
    p.head.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
    p.head.Wnode.ClientContext = 1;
    p.head.BufferSize = BUFFER_KB;
    p.head.MinimumBuffers = BUFFERS;
    p.head.MaximumBuffers = BUFFERS;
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

fn control(code: EVENT_TRACE_CONTROL, file: Option<&Path>) -> anyhow::Result<()> {
    let mut p = properties(file);
    let r = unsafe { ControlTraceW(CONTROLTRACE_HANDLE::default(), SESSION, &mut p.head, code) };
    anyhow::ensure!(r.is_ok(), "Windows error {}", r.0);
    Ok(())
}

/// Ends the recording. It outlives the program that began it, so the next start
/// and the removal call this too.
pub fn stop() {
    let _ = control(EVENT_TRACE_CONTROL_STOP, None);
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
fn choose(provider: &GUID) -> Vec<(EVENT_DESCRIPTOR, String)> {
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
            let good = if *provider == KERNEL {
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

fn enable(session: CONTROLTRACE_HANDLE, provider: &GUID) -> anyhow::Result<()> {
    let events = choose(provider);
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
    let mut description = EVENT_FILTER_DESCRIPTOR { Ptr: filter.as_ptr() as u64, Size: (filter.len() * 2) as u32, Type: EVENT_FILTER_TYPE_EVENT_ID };
    let parameters = ENABLE_TRACE_PARAMETERS { Version: ENABLE_TRACE_PARAMETERS_VERSION_2, EnableFilterDesc: &mut description, FilterDescCount: 1, ..Default::default() };
    let r = unsafe { EnableTraceEx2(session, provider, EVENT_CONTROL_CODE_ENABLE_PROVIDER.0, level, keywords, 0, 0, Some(&parameters)) };
    anyhow::ensure!(r.is_ok(), "Windows error {}", r.0);
    Ok(())
}

/// Starts the recording into memory.
pub fn start() -> anyhow::Result<()> {
    stop();
    let mut p = properties(None);
    let mut session = CONTROLTRACE_HANDLE::default();
    let r = unsafe { StartTraceW(&mut session, SESSION, &mut p.head) };
    anyhow::ensure!(r.is_ok(), "Windows error {}", r.0);
    let kernel = enable(session, &KERNEL);
    let desktop = enable(session, &DESKTOP);
    if let (Err(e), Err(_)) = (&kernel, &desktop) {
        stop();
        anyhow::bail!("{e}");
    }
    Ok(())
}

/// Writes what is in memory to a file and says what it shows. Recording goes on.
pub fn save(dir: &Path, programs: &HashMap<u32, String>) -> anyhow::Result<Vec<String>> {
    std::fs::create_dir_all(dir)?;
    // The name says it was not looked at yet, in case a shutdown comes first.
    let file = dir.join(format!("frames-{}.part", Local::now().format("%Y-%m-%d-%H%M%S")));
    control(EVENT_TRACE_CONTROL_FLUSH, Some(&file))?;
    let mut old: Vec<PathBuf> = std::fs::read_dir(dir)?.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "etl")).collect();
    old.sort();
    for p in old.iter().rev().skip(KEEP) {
        let _ = std::fs::remove_file(p);
    }
    finish(&file, programs)
}

fn finish(file: &Path, programs: &HashMap<u32, String>) -> anyhow::Result<Vec<String>> {
    let lines = read(file, programs);
    let _ = std::fs::rename(file, file.with_extension("etl"));
    lines
}

/// Recordings the last run could not look at, with the time they were saved.
pub fn leftovers(dir: &Path, programs: &HashMap<u32, String>) -> Vec<(DateTime<Local>, Vec<String>)> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "part")).collect();
    files.sort();
    files
        .into_iter()
        .map(|f| {
            let time = std::fs::metadata(&f).and_then(|m| m.modified()).map_or_else(|_| Local::now(), DateTime::from);
            (time, finish(&f, programs).unwrap_or_else(|e| vec![format!("A recording was cut short by the shutdown: {e:#}")]))
        })
        .collect()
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
            let screen = fields.into_iter().find(|f| (task.contains("Sync") || task.starts_with("MMIO")) && property(event, f).is_some());
            let step = if step.is_empty() || step == "Info" { String::new() } else { format!(" {step}") };
            (format!("{task}{step}"), screen)
        })
        .clone();
    if reader.first == 0 {
        reader.first = time;
    }
    reader.last = reader.last.max(time);
    // These come from interrupts, where the running program is chance.
    let driver = name.contains("Sync") || name.starts_with("MMIO");
    let key = if driver { (0, screen.and_then(|f| property(event, f)), name) } else { (e.EventHeader.ProcessId, None, name) };
    reader.streams.entry(key).or_default().push(time);
}

fn read(file: &Path, programs: &HashMap<u32, String>) -> anyhow::Result<Vec<String>> {
    let mut path: Vec<u16> = HSTRING::from(file).iter().copied().chain([0]).collect();
    let mut reader = Reader::default();
    let mut log = EVENT_TRACE_LOGFILEW { LogFileName: PWSTR(path.as_mut_ptr()), Context: &mut reader as *mut _ as *mut _, ..Default::default() };
    log.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_EVENT_RECORD;
    log.Anonymous2.EventRecordCallback = Some(each);
    unsafe {
        let h = OpenTraceW(&mut log);
        anyhow::ensure!(h.Value != u64::MAX, "The recording could not be opened: {}", windows::core::Error::from_thread());
        let r = ProcessTrace(&[h], None, None);
        let _ = CloseTrace(h);
        anyhow::ensure!(r.is_ok(), "The recording could not be read, Windows error {}", r.0);
    }
    anyhow::ensure!(reader.first != 0, "The recording is empty");
    let screens = SCREENS.lock().unwrap_or_else(|e| e.into_inner()).clone();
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
    let mut lines = describe(&streams, begin, seconds(reader.last));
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
        for p in [KERNEL, DESKTOP] {
            let list = choose(&p);
            for (d, name) in &list {
                println!("{} v{} level {} keyword {:#x} {name}", d.Id, d.Version, d.Level, d.Keyword);
            }
            assert!(!list.is_empty());
        }
        for name in ["SCHEDULE_PRESENT", "SCHEDULE_RENDER"] {
            assert!(choose(&DESKTOP).iter().any(|k| k.1 == name), "{name}");
        }
        let kernel = choose(&KERNEL);
        for name in ["Present", "VSyncDPC", "QueuePacket"] {
            assert!(kernel.iter().any(|k| k.1 == name), "{name}");
        }
    }
}
