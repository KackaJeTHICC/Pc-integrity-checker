//! Parsing and judging of system text and codes. Free of system calls, so it is
//! tested on every platform.

#![cfg_attr(not(windows), allow(dead_code))]

use chrono::{DateTime, Local, NaiveDate};

/// One Windows event log entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub provider: String,
    pub id: u32,
    pub time: DateTime<Local>,
    /// 1 critical, 2 error, 3 warning, 4 information.
    pub level: u32,
    pub data: Vec<(String, String)>,
}

impl Event {
    /// What this event says about the hardware, or `None` if nothing.
    pub fn meaning(&self) -> Option<(&'static str, Weight)> {
        match meaning(&self.provider, self.id)? {
            // Windows gives new kinds of errors new numbers now and then.
            (_, Weight::Note) if self.level <= 2 && self.provider.ends_with("WHEA-Logger") => Some(("hardware error of another kind (WHEA)", Weight::Problem)),
            m => Some(m),
        }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.data.iter().find(|d| d.0 == name).map(|d| d.1.as_str())
    }
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    for quote in ['\'', '"'] {
        let key = format!(" {name}={quote}");
        if let Some(at) = tag.find(&key) {
            let rest = &tag[at + key.len()..];
            return Some(unescape(&rest[..rest.find(quote)?]));
        }
    }
    None
}

/// Text of the first `<name>` element, attributes allowed.
pub fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}");
    let mut from = 0;
    loop {
        let at = from + xml[from..].find(&open)?;
        let rest = &xml[at + open.len()..];
        // Skip longer names that merely start the same way.
        if !rest.starts_with(['>', ' ', '/']) {
            from = at + open.len();
            continue;
        }
        let end = rest.find('>')?;
        if rest[..end].ends_with('/') {
            return Some("");
        }
        let body = &rest[end + 1..];
        return Some(&body[..body.find(&format!("</{name}>"))?]);
    }
}

pub fn event(xml: &str) -> Option<Event> {
    let system = element(xml, "System")?;
    let provider = &system[system.find("<Provider")?..];
    let created = &system[system.find("<TimeCreated")?..];
    let mut data = vec![];
    let mut rest = element(xml, "EventData").unwrap_or("");
    while let Some(at) = rest.find("<Data") {
        rest = &rest[at..];
        let Some(end) = rest.find('>') else { break };
        let tag = &rest[..end];
        let name = attribute(tag, "Name").unwrap_or_else(|| format!("{}", data.len() + 1));
        if tag.ends_with('/') {
            data.push((name, String::new()));
            rest = &rest[end + 1..];
            continue;
        }
        let Some(close) = rest.find("</Data>") else { break };
        data.push((name, unescape(&rest[end + 1..close])));
        rest = &rest[close + 7..];
    }
    if data.is_empty() {
        // Some providers write their own elements instead of `Data`.
        let mut rest = element(xml, "UserData").unwrap_or("");
        while let Some(at) = rest.find('<') {
            rest = &rest[at + 1..];
            let Some(end) = rest.find('>') else { break };
            let name = rest[..end].split([' ', '/']).next().unwrap_or("");
            let body = &rest[end + 1..];
            if !name.is_empty() && body.find('<').is_some_and(|b| body[b..].starts_with(&format!("</{name}>"))) {
                data.push((name.to_string(), unescape(&body[..body.find('<').unwrap_or(0)])));
            }
        }
    }
    Some(Event {
        level: element(system, "Level").and_then(|l| l.trim().parse().ok()).unwrap_or(4),
        provider: attribute(&provider[..provider.find('>')?], "Name")?,
        id: element(system, "EventID")?.trim().parse().ok()?,
        time: DateTime::parse_from_rfc3339(&attribute(&created[..created.find('>')?], "SystemTime")?).ok()?.with_timezone(&Local),
        data,
    })
}

/// How serious an event kind is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Weight {
    Note,
    Problem,
    Fault,
}

/// What a hardware-related event means, or `None` if it is not one.
fn meaning(provider: &str, id: u32) -> Option<(&'static str, Weight)> {
    let p = provider.to_ascii_lowercase();
    Some(match (p.as_str(), id) {
        ("microsoft-windows-whea-logger", 1 | 18 | 20 | 46) => ("fatal hardware error (WHEA)", Weight::Fault),
        ("microsoft-windows-whea-logger", 17) => ("corrected PCIe error (WHEA)", Weight::Problem),
        ("microsoft-windows-whea-logger", 19) => ("corrected processor error (WHEA)", Weight::Problem),
        ("microsoft-windows-whea-logger", 47) => ("corrected memory error (WHEA)", Weight::Problem),
        ("microsoft-windows-whea-logger", _) => ("other hardware error report (WHEA)", Weight::Note),
        ("disk", 7) => ("bad block on a drive", Weight::Fault),
        ("disk", 11) => ("drive controller error", Weight::Problem),
        ("disk", 51) => ("drive error while paging", Weight::Problem),
        ("disk", 153) => ("drive request had to be repeated", Weight::Problem),
        ("disk", 154) => ("drive request failed on a hardware error", Weight::Fault),
        ("disk", 52) => ("drive predicts its own failure", Weight::Fault),
        ("storahci" | "stornvme" | "iastora" | "iastorac" | "iastoravd", 129) => ("drive stopped answering and was reset", Weight::Problem),
        ("ntfs" | "microsoft-windows-ntfs", 55) => ("damaged file system structure", Weight::Problem),
        ("display", 4101) => ("graphics driver hung and was restarted", Weight::Problem),
        ("nvlddmkm", 13 | 14 | 153) => ("NVIDIA graphics error", Weight::Problem),
        ("microsoft-windows-memorydiagnostics-results", 1102 | 1202) => ("RAM errors found by the restart memory test", Weight::Fault),
        ("microsoft-windows-kernel-processor-power", 37) => ("firmware is limiting the processor speed", Weight::Note),
        _ => return None,
    })
}

#[derive(Debug, Default, PartialEq)]
pub struct Crashes {
    pub total: usize,
    /// Programs and how often each crashed, most often first.
    pub programs: Vec<(String, usize)>,
    /// How many different programs crashed in a way bad hardware can cause.
    pub suspicious: usize,
}

/// Sums up "Application Error" events. Their values come in a fixed order:
/// program, version, time, module, version, time, exception code.
pub fn crashes(events: &[Event]) -> Crashes {
    let mut count = std::collections::BTreeMap::<String, usize>::new();
    let mut suspicious = std::collections::BTreeSet::new();
    for e in events {
        let value = |n: usize| e.data.get(n).map_or("", |d| d.1.trim());
        let program = value(0).to_string();
        if program.is_empty() {
            continue;
        }
        let code = value(6).to_ascii_lowercase();
        // Bad address, failed page read, invalid or privileged instruction.
        if ["c0000005", "c0000006", "c000001d", "c0000096"].contains(&code.trim_start_matches("0x")) {
            suspicious.insert(program.to_ascii_lowercase());
        }
        *count.entry(program).or_default() += 1;
    }
    let mut programs: Vec<_> = count.into_iter().collect();
    programs.sort_by_key(|p| std::cmp::Reverse(p.1));
    Crashes { total: programs.iter().map(|p| p.1).sum(), programs, suspicious: suspicious.len() }
}

/// Name and usual suspects of common blue screen codes.
pub fn bugcheck(code: u32) -> (&'static str, &'static str) {
    match code {
        0x0A => ("IRQL_NOT_LESS_OR_EQUAL", "a driver, sometimes RAM"),
        0x1A => ("MEMORY_MANAGEMENT", "RAM first, then a driver"),
        0x1E => ("KMODE_EXCEPTION_NOT_HANDLED", "a driver, sometimes RAM"),
        0x3B => ("SYSTEM_SERVICE_EXCEPTION", "a driver"),
        0x50 => ("PAGE_FAULT_IN_NONPAGED_AREA", "RAM or a driver"),
        0x7A => ("KERNEL_DATA_INPAGE_ERROR", "a drive, its cable, or RAM"),
        0x7E => ("SYSTEM_THREAD_EXCEPTION_NOT_HANDLED", "a driver"),
        0x9F => ("DRIVER_POWER_STATE_FAILURE", "a driver"),
        0xC2 => ("BAD_POOL_CALLER", "a driver"),
        0xD1 => ("DRIVER_IRQL_NOT_LESS_OR_EQUAL", "a driver"),
        0xEF => ("CRITICAL_PROCESS_DIED", "system files or a drive"),
        0xF4 => ("CRITICAL_OBJECT_TERMINATION", "a drive"),
        0x101 => ("CLOCK_WATCHDOG_TIMEOUT", "the CPU or an unstable overclock"),
        0x116 | 0x117 | 0x119 | 0x141 => ("VIDEO_TDR_FAILURE", "the graphics card or its driver"),
        0x124 => ("WHEA_UNCORRECTABLE_ERROR", "hardware: CPU, RAM, PCIe, voltage or heat"),
        0x133 => ("DPC_WATCHDOG_VIOLATION", "a driver or drive firmware"),
        0x139 => ("KERNEL_SECURITY_CHECK_FAILURE", "a driver or RAM"),
        0x154 => ("UNEXPECTED_STORE_EXCEPTION", "a drive or RAM"),
        _ => ("", "unknown"),
    }
}

/// Codes where hardware is the first suspect.
pub fn points_at_hardware(code: u32) -> bool {
    matches!(code, 0x1A | 0x50 | 0x7A | 0xF4 | 0x101 | 0x116 | 0x117 | 0x119 | 0x124 | 0x141 | 0x154)
}

/// NVIDIA's own version from the Windows driver version: 32.0.15.6094 is 560.94.
pub fn nvidia_version(windows: &str) -> Option<String> {
    let digits: String = windows.split('.').skip(2).collect::<Vec<_>>().concat();
    let last = digits.get(digits.len().checked_sub(5)?..)?;
    last.bytes().all(|b| b.is_ascii_digit()).then(|| format!("{}.{}", &last[..3], &last[3..]))
}

pub fn newer(a: &str, b: &str) -> bool {
    let parts = |s: &str| s.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    parts(a) > parts(b)
}

#[derive(Debug, Default, PartialEq)]
pub struct SfcLog {
    pub finished: bool,
    pub damaged: Vec<String>,
}

/// Reads the `[SR]` lines the system file checker wrote since `since`. The log
/// is always in English, unlike the program's own output.
pub fn sfc_log(text: &str, since: chrono::NaiveDateTime) -> SfcLog {
    let mut r = SfcLog::default();
    for line in text.lines().filter(|l| l.contains("[SR]")) {
        let time = line.get(..19).and_then(|t| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S").ok());
        if time.is_none_or(|t| t < since) {
            continue;
        }
        let text = line.split("[SR]").nth(1).unwrap_or("").trim();
        if text.starts_with("Verify complete") {
            r.finished = true;
        } else if text.starts_with("Cannot") {
            // ...member file [l:9]'name.dll' of Component...
            let name = text.split('\'').nth(1).or(text.split('"').nth(1)).unwrap_or(text).to_string();
            if !r.damaged.contains(&name) {
                r.damaged.push(name);
            }
        }
    }
    r
}

/// Battery capacities from `powercfg /batteryreport /xml`:
/// (name, design mWh, full mWh, cycles).
pub fn batteries(xml: &str) -> Vec<(String, u64, u64, u64)> {
    let mut list = vec![];
    let mut rest = element(xml, "Batteries").unwrap_or("");
    while let Some(b) = element(rest, "Battery") {
        let n = |k| element(b, k).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        list.push((unescape(element(b, "Id").unwrap_or("Battery")), n("DesignCapacity"), n("FullChargeCapacity"), n("CycleCount")));
        let end = b.as_ptr() as usize - rest.as_ptr() as usize + b.len();
        rest = &rest[end..];
    }
    list
}

/// Last day with security updates for Home and Pro, and for Enterprise and
/// Education. `None` for versions this app does not know.
pub fn support_end(build: u32) -> Option<(NaiveDate, NaiveDate)> {
    let d = |y, m, d| NaiveDate::from_ymd_opt(y, m, d);
    Some(match build {
        ..22000 => (d(2025, 10, 14)?, d(2025, 10, 14)?),
        22000 => (d(2023, 10, 10)?, d(2024, 10, 8)?),
        22621 => (d(2024, 10, 8)?, d(2025, 10, 14)?),
        22631 => (d(2025, 11, 11)?, d(2026, 11, 10)?),
        26100 => (d(2026, 10, 13)?, d(2027, 10, 12)?),
        26200 => (d(2027, 10, 12)?, d(2028, 10, 10)?),
        26300 => (d(2028, 10, 10)?, d(2029, 10, 9)?),
        28000 => (d(2028, 3, 14)?, d(2029, 3, 13)?),
        _ => return None,
    })
}

/// What a missing CPU microcode update means. Desktop chips of the 13th and 14th
/// Core generation damage themselves on versions before 0x12B.
pub fn cpu_microcode(name: &str, identifier: &str, revision: u32) -> Option<(bool, &'static str)> {
    // Family 6, model 183, stepping 1. Other steppings count their versions
    // differently, and Intel says the mobile chips don't have the fault.
    let affected = name.contains("Core") && !name.contains("HX") && identifier.contains("Family 6 Model 183 Stepping 1");
    match revision {
        0 => None,
        r if affected && r < 0x12B => Some((true, "Older versions let this CPU ask for too much voltage, which slowly damages it for good and causes crashes.")),
        r if affected && r < 0x12F => Some((false, "The main fix is in place. The newer one covers a rare case: PCs that run for days with little to do.")),
        _ => None,
    }
}

/// The PCIe link of a graphics card with a switch of its own. AMD and Intel
/// cards have one between the slot and the chip, and the chip only reports the
/// link to that switch, not the one to the mainboard.
pub fn slot_links<T>(list: &[T], id: impl Fn(&T) -> &str, parent: impl Fn(&T) -> &str, bridge: impl Fn(&T) -> bool) -> Vec<(usize, usize)> {
    let on_card = |t: &T| {
        let id = id(t).to_ascii_uppercase();
        const INTEL: [&str; 6] = ["DEV_4FA0", "DEV_4FA1", "DEV_4FA4", "DEV_E2FF", "DEV_E2F0", "DEV_E2F1"];
        bridge(t) && (id.contains("VEN_1002") || id.contains("VEN_8086") && INTEL.iter().any(|d| id.contains(d)))
    };
    let find = |name: &str| list.iter().position(|t| !name.is_empty() && id(t).eq_ignore_ascii_case(name));
    let mut found = vec![];
    for (i, t) in list.iter().enumerate().filter(|(_, t)| !bridge(t)) {
        let mut top = None;
        let mut next = find(parent(t));
        while let Some(n) = next.filter(|n| on_card(&list[*n]) && top != Some(*n)) {
            top = Some(n);
            next = find(parent(&list[n]));
        }
        found.extend(top.map(|n| (i, n)));
    }
    found
}

/// Plain reason for the most common Device Manager problem codes.
pub fn device_problem(code: u32) -> &'static str {
    match code {
        1 => "not configured, driver missing",
        10 => "cannot start",
        12 => "not enough free resources",
        14 => "needs a restart",
        18 => "driver must be reinstalled",
        19 | 37 | 39 | 40 | 41 => "driver is broken or missing",
        22 => "disabled",
        24 => "not present or not working",
        28 => "no driver installed",
        31 => "not working, driver could not load",
        32 => "driver service is disabled",
        43 => "stopped because it reported a problem",
        48 => "driver blocked, it is known to cause trouble",
        52 => "driver signature could not be verified",
        _ => "not working",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = "<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'><System><Provider Name='Microsoft-Windows-WHEA-Logger' Guid='{c26c4f3c}'/><EventID>17</EventID><Version>1</Version><Level>3</Level><TimeCreated SystemTime='2026-01-05T10:11:12.1234567Z'/><EventRecordID>5</EventRecordID></System><EventData><Data Name='ErrorSource'>4</Data><Data Name='Empty'/><Data>a &amp; b</Data></EventData></Event>";

    #[test]
    fn parses_an_event() {
        let e = event(XML).unwrap();
        assert_eq!((e.provider.as_str(), e.id), ("Microsoft-Windows-WHEA-Logger", 17));
        assert_eq!(e.time.to_utc().to_rfc3339(), "2026-01-05T10:11:12.123456700+00:00");
        assert_eq!(e.get("ErrorSource"), Some("4"));
        assert_eq!(e.data[2].1, "a & b");
        assert_eq!(e.meaning().unwrap().1, Weight::Problem);
        let new = event(&XML.replace(">17<", ">999<").replace("<Level>3", "<Level>2")).unwrap();
        assert_eq!(new.meaning().unwrap().1, Weight::Problem);
        let note = event(&XML.replace(">17<", ">999<").replace("<Level>3", "<Level>4")).unwrap();
        assert_eq!(note.meaning().unwrap().1, Weight::Note);
        assert!(event("<Event/>").is_none());
    }

    #[test]
    fn parses_an_event_with_its_own_elements() {
        let xml = XML.split("<EventData>").next().unwrap().replace("WHEA-Logger", "MemoryDiagnostics-Results").replace(">17<", ">1102<").replace("<Level>3", "<Level>2")
            + "<UserData><Results xmlns='x'><LaunchType>Manual</LaunchType><CompletionType>Fail</CompletionType><NumBadPages>7</NumBadPages></Results></UserData></Event>";
        let e = event(&xml).unwrap();
        assert_eq!((e.level, e.get("CompletionType"), e.get("NumBadPages")), (2, Some("Fail"), Some("7")));
        assert_eq!(e.meaning().unwrap().1, Weight::Fault);
    }

    #[test]
    fn crashes_are_counted_by_program_and_kind() {
        let crash = |app: &str, code: &str| Event {
            provider: "Application Error".into(),
            id: 1000,
            time: Local::now(),
            level: 2,
            data: [app, "1.0", "t", "x.dll", "1", "t", code, "0"].iter().enumerate().map(|(i, v)| (i.to_string(), v.to_string())).collect(),
        };
        let c = crashes(&[crash("a.exe", "c0000005"), crash("a.exe", "0xC000001D"), crash("b.exe", "e0434352"), Event { data: vec![], ..crash("", "") }]);
        assert_eq!(c, Crashes { total: 3, programs: vec![("a.exe".into(), 2), ("b.exe".into(), 1)], suspicious: 1 });
    }

    #[test]
    fn old_microcode_is_only_a_problem_on_affected_chips() {
        let desktop = "Intel64 Family 6 Model 183 Stepping 1";
        let name = "13th Gen Intel(R) Core(TM) i9-13900K";
        assert!(cpu_microcode(name, desktop, 0x11D).unwrap().0);
        assert!(!cpu_microcode(name, desktop, 0x12B).unwrap().0);
        assert!(cpu_microcode(name, desktop, 0x12F).is_none());
        assert!(cpu_microcode("Intel(R) Core(TM) i7-13700HX", desktop, 0x11D).is_none());
        assert!(cpu_microcode("Intel(R) Core(TM) i5-13400", "Intel64 Family 6 Model 191 Stepping 2", 0x37).is_none());
        assert!(cpu_microcode(name, desktop, 0).is_none(), "not reported");
    }

    #[test]
    fn the_slot_link_is_found_behind_a_switch_on_the_card() {
        // (id, parent, bridge)
        let list = [
            (r"PCI\VEN_1022&DEV_1483\0", "", true),
            (r"PCI\VEN_1002&DEV_1478\1", r"PCI\VEN_1022&DEV_1483\0", true),
            (r"PCI\VEN_1002&DEV_1479\2", r"PCI\VEN_1002&DEV_1478\1", true),
            (r"PCI\VEN_1002&DEV_73BF\3", r"PCI\VEN_1002&DEV_1479\2", false),
            (r"PCI\VEN_10DE&DEV_2206\4", r"PCI\VEN_1022&DEV_1483\0", false),
        ];
        assert_eq!(slot_links(&list, |t| t.0, |t| t.1, |t| t.2), [(3, 1)]);
    }

    #[test]
    fn event_id_with_qualifiers() {
        let e = event(&XML.replace("<EventID>17", "<EventID Qualifiers='49156'>7")).unwrap();
        assert_eq!(e.id, 7);
    }

    #[test]
    fn nvidia_versions() {
        assert_eq!(nvidia_version("32.0.15.6094").as_deref(), Some("560.94"));
        assert_eq!(nvidia_version("31.0.15.3623").as_deref(), Some("536.23"));
        assert_eq!(nvidia_version("1.2"), None);
        assert!(newer("566.03", "560.94"));
        assert!(newer("1000.1", "566.03"));
        assert!(!newer("560.94", "560.94"));
    }

    #[test]
    fn sfc_log_counts_only_this_run() {
        let log = "2026-01-01 09:00:00, Info  CSI 1 [SR] Cannot repair member file [l:7]'old.dll' of X\n\
                   2026-01-01 10:00:05, Info  CSI 2 [SR] Verifying 100 components\n\
                   2026-01-01 10:00:06, Info  CSI 3 [SR] Cannot repair member file [l:7]'bad.dll' of X, hash mismatch\n\
                   2026-01-01 10:00:07, Info  CSI 4 [SR] Cannot repair member file [l:7]'bad.dll' of X, hash mismatch\n\
                   2026-01-01 10:00:09, Info  CSI 5 [SR] Verify complete\n";
        let since = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap().and_hms_opt(10, 0, 0).unwrap();
        assert_eq!(sfc_log(log, since), SfcLog { finished: true, damaged: vec!["bad.dll".into()] });
        assert!(!sfc_log("", since).finished);
    }

    #[test]
    fn battery_report() {
        let xml = "<BatteryReport><Batteries><Battery><Id>ONE</Id><DesignCapacity>50000</DesignCapacity><FullChargeCapacity>31000</FullChargeCapacity><CycleCount>400</CycleCount></Battery><Battery><Id>TWO</Id><DesignCapacity>1</DesignCapacity><FullChargeCapacity>1</FullChargeCapacity></Battery></Batteries></BatteryReport>";
        assert_eq!(batteries(xml), [("ONE".into(), 50000, 31000, 400), ("TWO".into(), 1, 1, 0)]);
        assert!(batteries("<BatteryReport><Batteries></Batteries></BatteryReport>").is_empty());
    }

    #[test]
    fn unknown_windows_versions_get_no_verdict() {
        assert!(support_end(99999).is_none());
        assert!(support_end(26300).unwrap().0 > support_end(26200).unwrap().0);
        assert_eq!(support_end(19045).unwrap().0, NaiveDate::from_ymd_opt(2025, 10, 14).unwrap());
    }
}
