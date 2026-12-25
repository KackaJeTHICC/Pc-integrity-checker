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
    pub data: Vec<(String, String)>,
}

impl Event {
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
    Some(Event {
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
pub fn meaning(provider: &str, id: u32) -> Option<(&'static str, Weight)> {
    let p = provider.to_ascii_lowercase();
    Some(match (p.as_str(), id) {
        ("microsoft-windows-whea-logger", 1 | 18 | 20) => ("fatal hardware error (WHEA)", Weight::Fault),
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
        ("microsoft-windows-kernel-processor-power", 37) => ("firmware is limiting the processor speed", Weight::Note),
        _ => return None,
    })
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
        _ => return None,
    })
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
        assert_eq!(meaning(&e.provider, e.id).unwrap().1, Weight::Problem);
        assert!(event("<Event/>").is_none());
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
        assert_eq!(support_end(19045).unwrap().0, NaiveDate::from_ymd_opt(2025, 10, 14).unwrap());
    }
}
