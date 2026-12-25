//! Checks that only make sense on Windows. All of them only read; none installs,
//! repairs or changes anything.

use super::super::parse::{self, Weight};
use super::{disk, env_dir, memory, net, pnp, query, system_tool, usb};
use crate::engine::{Check, Ctx};
use crate::model::*;
use crate::platform::{Memory, volumes};
use crate::util::{bytes, plural};
use chrono::{Datelike, Local, Utc};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const WINDOWS_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

struct Simple {
    id: &'static str,
    name: &'static str,
    category: Category,
    about: &'static str,
    run: fn(&Ctx, &mut Outcome) -> anyhow::Result<()>,
}

impl Check for Simple {
    fn id(&self) -> &'static str {
        self.id
    }
    fn name(&self) -> &'static str {
        self.name
    }
    fn category(&self) -> Category {
        self.category
    }
    fn about(&self) -> &'static str {
        self.about
    }
    fn run(&self, ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
        ctx.progress(0.0, "Working");
        (self.run)(ctx, out)
    }
}

pub fn checks() -> Vec<Arc<dyn Check>> {
    use Category::*;
    let list = [
        Simple { id: "overview", name: "System overview", category: Overview, about: "Lists the main parts of this PC and flags an old BIOS.", run: overview },
        Simple { id: "ram-modules", name: "RAM modules and speed", category: Memory, about: "Looks at each stick: rated speed against actual speed, mixed kits, single channel, memory hidden from Windows.", run: modules },
        Simple { id: "history", name: "Crash and error history", category: System, about: "Searches 90 days of the Windows log for hardware errors, blue screens, sudden power loss, drive resets and graphics driver hangs.", run: history },
        Simple { id: "app-crashes", name: "Program crashes", category: System, about: "Looks through 30 days of crashed programs. Many different programs crashing on bad memory access is a typical sign of faulty RAM or an unstable CPU.", run: app_crashes },
        Simple { id: "devices", name: "Devices with problems", category: Devices, about: "Finds devices that failed to start, lack a driver or could not be recognised, USB included.", run: devices },
        Simple { id: "pcie", name: "PCIe links", category: Devices, about: "Compares the lanes and speed each PCIe device uses with what it supports. Devices slow their link when idle, so graphics cards are measured again under load.", run: pcie },
        Simple { id: "usb", name: "USB speed", category: Devices, about: "Finds USB 3 devices that run at USB 2 speed because of the port, the cable or a hub.", run: usb_speed },
        Simple { id: "displays", name: "Screens", category: Graphics, about: "Checks if each screen runs at the best refresh rate for its resolution.", run: displays },
        Simple { id: "battery", name: "Battery wear", category: Power, about: "Compares what the battery holds today with what it held when new.", run: battery },
        Simple { id: "network", name: "Network", category: Network, about: "Checks link speed, damaged packets, packet loss to your router and to the internet, and name lookup.", run: network },
        Simple { id: "clock", name: "Clock", category: System, about: "Compares the PC clock with a web server. A clock that keeps drifting points at the mainboard battery.", run: clock },
        Simple { id: "security", name: "Security settings", category: System, about: "Checks virus protection, firewall, Secure Boot, TPM and memory integrity.", run: security },
        Simple { id: "services", name: "Failed services", category: System, about: "Lists services that should be running but stopped with an error.", run: services },
        Simple { id: "updates", name: "Windows updates", category: Updates, about: "Asks Windows Update what is missing and checks if this Windows version still gets security fixes. Installs nothing.", run: updates },
        Simple { id: "drivers", name: "Drivers", category: Updates, about: "Asks Windows Update and NVIDIA for newer drivers, and lists old ones. AMD, Intel and mainboard makers publish no lookup a program can use, so those need a look at their site.", run: drivers },
        Simple { id: "apps", name: "App updates", category: Updates, about: "Asks the Windows package manager which installed programs are out of date. Installs nothing.", run: apps },
        Simple { id: "volumes", name: "File systems", category: Storage, about: "Runs the Windows disk checker in read-only mode on each volume.", run: file_systems },
        Simple { id: "system-files", name: "Windows system files", category: System, about: "Verifies the Windows component store and every protected system file. Repairs nothing. Takes several minutes.", run: system_files },
    ];
    list.into_iter().map(|c| Arc::new(c) as Arc<dyn Check>).collect()
}

/// WMI dates look like 20240131000000.000000+000.
fn wmi_date(s: &str) -> Option<chrono::NaiveDate> {
    chrono::NaiveDate::parse_from_str(s.get(..8)?, "%Y%m%d").ok()
}

fn overview(_: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    if let Some(s) = query::cim("SELECT Manufacturer, Model, HypervisorPresent FROM Win32_ComputerSystem")?.first() {
        let model = s.text("Model");
        out.fact("PC", format!("{} {model}", s.text("Manufacturer")));
        if ["Virtual", "VMware", "KVM", "QEMU", "HVM domU"].iter().any(|v| model.contains(v)) {
            out.add(Status::Info, "This is a virtual machine", "Tests here say little about the physical hardware below it.");
        }
    }
    let build = query::registry_text(WINDOWS_KEY, "CurrentBuildNumber").unwrap_or_default();
    out.fact(
        "Windows",
        format!(
            "{} {} (build {build}.{})",
            query::cim("SELECT Caption FROM Win32_OperatingSystem")?.first().map(|r| r.text("Caption")).unwrap_or_default(),
            query::registry_text(WINDOWS_KEY, "DisplayVersion").unwrap_or_default(),
            query::registry_number(WINDOWS_KEY, "UBR").unwrap_or(0)
        ),
    );
    for c in query::cim("SELECT Name, NumberOfCores, NumberOfLogicalProcessors FROM Win32_Processor")? {
        out.fact("Processor", format!("{}, {} cores, {} threads", c.text("Name"), c.text("NumberOfCores"), c.text("NumberOfLogicalProcessors")));
    }
    const CPU_KEY: &str = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";
    // Eight bytes, with the version in the upper half.
    let microcode = query::registry_bytes(CPU_KEY, "Update Revision").and_then(|b| Some(u32::from_le_bytes(b.get(4..8)?.try_into().ok()?))).unwrap_or(0);
    if microcode > 0 {
        out.fact("CPU microcode", format!("0x{microcode:X}"));
    }
    let text = |name| query::registry_text(CPU_KEY, name).unwrap_or_default();
    if let Some((serious, why)) = parse::cpu_microcode(&text("ProcessorNameString"), &text("Identifier"), microcode) {
        out.advise(
            if serious { Status::Warn } else { Status::Info },
            format!("The CPU runs microcode 0x{microcode:X}, and 0x12F is out"),
            why,
            "Install the newest BIOS from the mainboard or PC maker. If the PC already crashes at random, the CPU may be damaged. Intel extended the warranty for these chips.",
        );
    }
    out.fact("RAM", bytes(memory().total));
    for g in query::cim("SELECT Name, DriverVersion FROM Win32_VideoController")? {
        out.fact("Graphics", format!("{}, driver {}", g.text("Name"), g.text("DriverVersion")));
    }
    for d in crate::platform::drives() {
        out.fact("Drive", d.label());
    }
    let board = query::cim("SELECT Manufacturer, Product FROM Win32_BaseBoard")?;
    let board = board.first().map(|b| format!("{} {}", b.text("Manufacturer"), b.text("Product"))).unwrap_or_default();
    out.fact("Mainboard", board.clone());
    if let Some(b) = query::cim("SELECT SMBIOSBIOSVersion, ReleaseDate FROM Win32_BIOS")?.first() {
        let date = wmi_date(&b.text("ReleaseDate"));
        out.fact("BIOS", format!("{} from {}", b.text("SMBIOSBIOSVersion"), date.map_or("unknown date".into(), |d| d.to_string())));
        let years = date.map_or(0, |d| (Local::now().date_naive() - d).num_days() / 365);
        if years >= 2 {
            out.advise(
                Status::Info,
                format!("The BIOS is {years} years old"),
                "There may be a newer one. No program can look this up for all makers.",
                format!("Search the maker's support page for \"{board}\". Update only if a newer version fixes something you need, and never during a storm or on a low battery."),
            );
        }
    }
    if crate::platform::on_battery() {
        out.add(Status::Warn, "The PC runs on battery", "Plug in the charger. On battery the PC slows down, and it may shut off in the middle of a test.");
    }
    if let Some(boot) = crate::platform::boot_time() {
        let days = (Local::now() - boot).num_days();
        out.fact("Running since", boot.format("%Y-%m-%d %H:%M").to_string());
        if days >= 14 {
            out.add(Status::Info, format!("The PC has not restarted for {days} days"), "Restart before a deep test to free memory and finish pending updates.");
        }
    }
    if out.findings.is_empty() {
        out.add(Status::Pass, "Parts listed", "");
    }
    Ok(())
}

fn modules(_: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    let list = query::cim("SELECT * FROM Win32_PhysicalMemory")?;
    if list.is_empty() {
        out.add(Status::Unknown, "The BIOS does not describe the RAM modules", "");
        return Ok(());
    }
    let mut installed = 0;
    let mut known = 0;
    let mut parts = std::collections::BTreeSet::new();
    for m in &list {
        let size = m.number("Capacity").unwrap_or(0);
        installed += size;
        let (rated, actual) = (m.number("Speed").unwrap_or(0), m.number("ConfiguredClockSpeed").unwrap_or(0));
        let place = format!("{} {}", m.text("BankLabel"), m.text("DeviceLocator"));
        parts.insert(m.text("PartNumber"));
        out.fact(
            place.trim(),
            format!(
                "{} {} {}, {}",
                bytes(size),
                m.text("Manufacturer"),
                m.text("PartNumber"),
                if actual > 0 { format!("runs at {actual} MT/s, rated {rated} MT/s") } else { "speed not reported".into() }
            ),
        );
        known += (actual > 0) as usize;
        if actual > 0 && rated > actual + 50 {
            out.advise(
                Status::Warn,
                format!("RAM in {} runs at {actual} instead of {rated} MT/s", place.trim()),
                "",
                "Turn on XMP or EXPO in the BIOS, then run the RAM test. Some CPUs and boards can't reach the rated speed, most often with four sticks.",
            );
        }
    }
    if list.len() == 1 {
        out.add(Status::Info, "Only one RAM module", "On most PCs a matching second stick doubles memory speed. Soldered memory may already use two channels.");
    }
    if parts.len() > 1 {
        out.add(Status::Info, "Different RAM modules are mixed", "Often fine, but the first thing to suspect if the PC is unstable.");
    }
    let Memory { total, .. } = memory();
    let hidden = installed.saturating_sub(total);
    // Integrated graphics may take a few GB.
    if hidden > (installed / 8).max(3 << 30) {
        out.advise(
            Status::Warn,
            format!("Windows can use only {} of {}", bytes(total), bytes(installed)),
            "A large graphics reservation explains part of this on some PCs.",
            "Reseat the sticks, check \"Maximum memory\" in msconfig, and update the BIOS.",
        );
    }
    if known < list.len() {
        out.add(Status::Unknown, "The BIOS does not report the speed of every module", "Normal inside a virtual machine.");
    } else if out.findings.is_empty() || out.worst() <= Status::Info {
        out.add(Status::Pass, format!("{} running at the speed set for them", plural(list.len(), "module", "modules")), "");
    }
    Ok(())
}

fn history(ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    const DAYS: i64 = 90;
    let since = Local::now() - chrono::Duration::days(DAYS);
    ctx.progress(0.2, "Reading the event log");
    let mut groups: BTreeMap<(std::cmp::Reverse<Weight>, &str), Vec<parse::Event>> = BTreeMap::new();
    for e in query::hardware_events(since)? {
        if let Some((text, weight)) = e.meaning() {
            groups.entry((std::cmp::Reverse(weight), text)).or_default().push(e);
        }
    }
    for ((weight, text), list) in &groups {
        let last = list.iter().map(|e| e.time).max().unwrap_or(since);
        let status = match weight.0 {
            Weight::Fault => Status::Fail,
            Weight::Problem => Status::Warn,
            Weight::Note => Status::Info,
        };
        let example: Vec<String> = list[0].data.iter().filter(|d| !d.1.is_empty() && d.1.len() < 80).take(4).map(|(k, v)| format!("{k}: {v}")).collect();
        out.add(
            status,
            format!("{}: {}", plural(list.len(), "time", "times"), text),
            format!("Last on {}. {}", last.format("%Y-%m-%d %H:%M"), example.join(", ")),
        );
    }
    ctx.progress(0.6, "Looking for blue screens");
    // Kernel-Power 41 carries the blue screen code, or 0 for plain power loss.
    let restarts = query::events("Provider[@Name='Microsoft-Windows-Kernel-Power'] and EventID=41", since, 1000)?;
    let mut lost = vec![];
    let mut codes: BTreeMap<u32, Vec<_>> = BTreeMap::new();
    for e in &restarts {
        match e.get("BugcheckCode").and_then(|c| c.parse::<u32>().ok()).unwrap_or(0) {
            0 => lost.push(e.time),
            code => codes.entry(code).or_default().push(e.time),
        }
    }
    for (code, times) in codes {
        let (name, suspect) = parse::bugcheck(code);
        out.add(
            if parse::points_at_hardware(code) { Status::Fail } else { Status::Warn },
            format!("{} with code 0x{code:X} {name}", plural(times.len(), "blue screen", "blue screens")),
            format!("Last on {}. Usual suspect: {suspect}.", times.iter().max().unwrap_or(&since).format("%Y-%m-%d %H:%M")),
        );
    }
    if !lost.is_empty() {
        out.advise(
            if lost.len() >= 3 { Status::Warn } else { Status::Info },
            format!("The PC lost power or froze {}", plural(lost.len(), "time", "times")),
            format!("Last on {}. Holding the power button counts too.", lost.iter().max().unwrap_or(&since).format("%Y-%m-%d %H:%M")),
            "If you didn't cause these, suspect the power supply, overheating or RAM. Run \"Everything at once\".",
        );
    }
    let tested = query::events("Provider[@Name='Microsoft-Windows-MemoryDiagnostics-Results'] and (EventID=1101 or EventID=1201)", since, 100).unwrap_or_default();
    if let Some(e) = tested.first() {
        out.fact("Restart memory test", format!("found no errors on {}", e.time.format("%Y-%m-%d %H:%M")));
    }
    let dumps = std::fs::read_dir(env_dir("SystemRoot").join("Minidump")).map_or(0, |d| d.flatten().count());
    out.fact("Crash dumps on disk", dumps.to_string());
    out.coverage = Some(format!("Last {DAYS} days, or as far back as the log goes"));
    if out.worst() < Status::Warn || out.findings.is_empty() {
        out.add(Status::Pass, "No serious hardware errors in the log", "");
    }
    Ok(())
}

fn app_crashes(_: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    const DAYS: i64 = 30;
    let since = Local::now() - chrono::Duration::days(DAYS);
    let events = query::log_events("Application", "Provider[@Name='Application Error'] and EventID=1000", since, 5000)?;
    let c = parse::crashes(&events);
    out.coverage = Some(format!("Last {DAYS} days"));
    for (name, n) in c.programs.iter().take(15) {
        out.fact(name, plural(*n, "crash", "crashes"));
    }
    if c.programs.is_empty() {
        out.add(Status::Pass, "No program crashed", "");
    } else if c.suspicious >= 5 {
        out.advise(
            Status::Warn,
            format!("{} different programs crashed in a way bad hardware causes", c.suspicious),
            "They touched wrong memory addresses or hit invalid instructions. One program doing that has a bug. Many doing it share a cause.",
            "Run the RAM test and the CPU tests in deep mode. Remove any overclock and XMP or EXPO profile first if they fail.",
        );
    } else {
        out.add(Status::Info, format!("{} crashed {}", plural(c.programs.len(), "program", "programs"), plural(c.total, "time", "times")), "Few programs, so this looks like bugs in them, not like bad hardware.");
    }
    Ok(())
}

fn devices(_: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    let all = pnp::devices();
    anyhow::ensure!(!all.is_empty(), "Windows returned no devices.");
    for d in all.iter().filter(|d| d.problem != 0) {
        let usb = d.id.starts_with("USB\\VID_0000");
        let (status, advice) = match d.problem {
            22 => (Status::Info, "Someone turned it off in Device Manager. Turn it on there if you need it."),
            14 => (Status::Info, "Restart the PC."),
            _ if usb => (Status::Warn, "Try another port and cable. If it fails everywhere, the USB device is broken."),
            _ => (Status::Warn, "Install its driver from the PC or part maker's site. If that doesn't help, reseat or replace the part."),
        };
        out.advise(status, format!("{}: {}", d.name, parse::device_problem(d.problem)), format!("Code {}, {}", d.problem, d.id), advice);
    }
    out.coverage = Some(plural(all.len(), "device", "devices"));
    if out.worst() < Status::Warn || out.findings.is_empty() {
        out.add(Status::Pass, format!("No broken devices among {}", all.len()), "");
    }
    Ok(())
}

fn pcie(_: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    let links = super::pcie_links();
    if links.is_empty() {
        out.add(Status::Skipped, "No PCIe links reported", "Normal inside a virtual machine.");
        return Ok(());
    }
    for l in &links {
        out.fact(&l.name, l.text());
        if l.width < l.max_width {
            out.advise(
                Status::Info,
                format!("{} uses {} of {} lanes", l.name, l.width, l.max_width),
                "Normal for ports and chips wired with fewer lanes. For a plug-in card or SSD it can mean a bad seat, a dirty contact or a shared slot.",
                "If this is a card you can remove, reseat it or try another slot.",
            );
        }
    }
    let slow = links.iter().filter(|l| l.speed < l.max_speed).count();
    if slow > 0 {
        out.add(
            Status::Info,
            format!("{} below top speed right now", plural(slow, "link runs", "links run")),
            "Usually power saving or an older slot. The graphics test measures its card again under load.",
        );
    }
    out.coverage = Some(plural(links.len(), "link", "links"));
    if out.findings.is_empty() {
        out.add(Status::Pass, "Every link runs at full width and speed", "");
    }
    Ok(())
}

fn usb_speed(_: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    let ports = usb::ports(&pnp::devices());
    if ports.is_empty() {
        out.add(Status::Skipped, "No USB devices found", "");
        return Ok(());
    }
    for p in &ports {
        out.fact(&p.name, if p.fast { "USB 3 speed" } else if p.able { "USB 2 speed, could do USB 3" } else { "USB 2 speed or less" });
        if p.able && !p.fast {
            out.advise(
                Status::Warn,
                format!("{} runs at USB 2 speed but can do USB 3", p.name),
                "That is about ten times slower.",
                "Plug it straight into a USB 3 port, often blue or marked SS, with its own cable. If it stays slow there, the cable or the port has a bad contact.",
            );
        }
    }
    out.coverage = Some(plural(ports.len(), "device", "devices"));
    if out.findings.is_empty() {
        out.add(Status::Pass, "Every USB device runs as fast as it can", "");
    }
    Ok(())
}

fn displays(_: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    use windows::Win32::Graphics::Gdi::*;
    use windows::core::{HSTRING, PCWSTR};
    let text = |w: &[u16]| String::from_utf16_lossy(&w[..w.iter().position(|c| *c == 0).unwrap_or(w.len())]);
    let mut count = 0;
    for i in 0.. {
        let mut d = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
        unsafe {
            if !EnumDisplayDevicesW(PCWSTR::null(), i, &mut d, 0).as_bool() {
                break;
            }
            if !d.StateFlags.contains(DISPLAY_DEVICE_ATTACHED_TO_DESKTOP) {
                continue;
            }
            let device = text(&d.DeviceName);
            let wide = HSTRING::from(&device);
            let mut screen = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
            let _ = EnumDisplayDevicesW(&wide, 0, &mut screen, 0);
            let name = match text(&screen.DeviceString) {
                n if n.is_empty() => device.clone(),
                n => format!("{n} ({})", device.trim_start_matches(r"\\.\")),
            };
            let mode = |n| {
                let mut m = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
                EnumDisplaySettingsW(&wide, n, &mut m).as_bool().then_some((m.dmPelsWidth, m.dmPelsHeight, m.dmDisplayFrequency))
            };
            let Some(now) = mode(ENUM_CURRENT_SETTINGS) else { continue };
            count += 1;
            let modes: Vec<_> = (0..).map_while(|n| mode(ENUM_DISPLAY_SETTINGS_MODE(n))).collect();
            let best = modes.iter().filter(|m| (m.0, m.1) == (now.0, now.1)).map(|m| m.2).max().unwrap_or(now.2);
            let biggest = modes.iter().max_by_key(|m| m.0 as u64 * m.1 as u64).copied().unwrap_or(now);
            out.fact(&name, format!("{} x {} at {} Hz", now.0, now.1, now.2));
            // 59 against 60 is only rounding.
            if best > now.2 + 5 {
                out.advise(
                    Status::Warn,
                    format!("{name} runs at {} Hz but can do {best} Hz", now.2),
                    "",
                    "Settings > System > Display > Advanced display. If the higher rate is unstable, use a better cable.",
                );
            }
            if biggest.0 as u64 * biggest.1 as u64 > now.0 as u64 * now.1 as u64 {
                out.add(Status::Info, format!("{name} is not at its highest resolution"), format!("It offers {} x {}.", biggest.0, biggest.1));
            }
        }
    }
    if count == 0 {
        out.add(Status::Skipped, "No screen attached", "");
    } else if out.findings.is_empty() {
        out.add(Status::Pass, "Every screen runs at its best refresh rate", "");
    }
    Ok(())
}

fn battery(_: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    if query::cim("SELECT DeviceID FROM Win32_Battery")?.is_empty() {
        out.add(Status::Skipped, "This PC has no battery", "");
        return Ok(());
    }
    let file = std::env::temp_dir().join(format!("pcic-battery-{}.xml", std::process::id()));
    let run = system_tool("powercfg.exe").args(["/batteryreport", "/xml", "/output"]).arg(&file).output();
    let xml = std::fs::read(&file).map(|b| String::from_utf8_lossy(&b).into_owned());
    let _ = std::fs::remove_file(&file);
    run?;
    for (name, design, full, cycles) in parse::batteries(&xml?) {
        if design == 0 || full == 0 {
            out.add(Status::Unknown, format!("{name} does not report its capacity"), "");
            continue;
        }
        let health = full * 100 / design;
        let mut text = format!("holds {:.1} of {:.1} Wh", full as f64 / 1000.0, design as f64 / 1000.0);
        if cycles > 0 {
            text += &format!(", {cycles} cycles");
        }
        out.fact(&name, text);
        match health {
            0..50 => out.advise(Status::Fail, format!("The battery holds only {health}% of what it did when new"), "", "Replace it. If the case bulges, stop using it now."),
            50..75 => out.add(Status::Warn, format!("The battery is worn to {health}%"), "Expect clearly shorter run time."),
            _ => out.add(Status::Pass, format!("The battery holds {}% of its original charge", health.min(100)), ""),
        }
    }
    Ok(())
}

fn network(ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    const SPACE: &str = r"ROOT\StandardCimv2";
    let adapters = query::wmi(SPACE, "SELECT * FROM MSFT_NetAdapter WHERE Virtual = FALSE")?;
    let stats = query::wmi(SPACE, "SELECT * FROM MSFT_NetAdapterStatisticsSettingData").unwrap_or_default();
    let mut up = 0;
    for a in &adapters {
        const CONNECTED: u64 = 1;
        const WIRED: u64 = 14;
        let name = a.text("Name");
        let chip = a.text("InterfaceDescription");
        if a.number("MediaConnectState") != Some(CONNECTED) {
            out.fact(&name, format!("{chip}, not connected"));
            continue;
        }
        up += 1;
        let mbit = a.number("Speed").unwrap_or(0) / 1_000_000;
        out.fact(&name, format!("{chip}, {mbit} Mbit/s"));
        if a.number("NdisPhysicalMedium") == Some(WIRED) {
            if (1..=100).contains(&mbit) {
                out.advise(
                    Status::Warn,
                    format!("{name} is connected at only {mbit} Mbit/s"),
                    "Almost every wired port made in the last 15 years does 1000.",
                    "Usually a damaged or old cable. Swap it first, then try another router port.",
                );
            }
            if a.flag("FullDuplex") == Some(false) {
                out.add(Status::Warn, format!("{name} runs in half duplex"), "A cable or switch port problem.");
            }
        }
        if let Some(s) = stats.iter().find(|s| s.text("Name") == name) {
            let bad = s.number("ReceivedPacketErrors").unwrap_or(0) + s.number("OutboundPacketErrors").unwrap_or(0);
            let good = s.number("ReceivedUnicastPackets").unwrap_or(0) + s.number("SentUnicastPackets").unwrap_or(0);
            if bad > 0 {
                out.add(
                    if bad * 10_000 > good { Status::Warn } else { Status::Info },
                    format!("{name} counted {bad} damaged packets"),
                    format!("Out of {good} since the adapter started. Points at the cable, port or adapter."),
                );
            }
        }
    }
    if up == 0 {
        out.add(Status::Warn, "No network connection", "");
        return Ok(());
    }
    // With several ways out, such as cable and Wi-Fi, Windows takes the one with
    // the lowest cost.
    let mut routes = query::wmi(SPACE, "SELECT NextHop, RouteMetric, InterfaceMetric FROM MSFT_NetRoute WHERE DestinationPrefix = '0.0.0.0/0'").unwrap_or_default();
    routes.sort_by_key(|r| r.number("RouteMetric").unwrap_or(0) + r.number("InterfaceMetric").unwrap_or(0));
    let router = routes.iter()
        .find_map(|r| r.text("NextHop").parse::<std::net::Ipv4Addr>().ok().filter(|a| !a.is_unspecified()));
    let targets = [("your router", router), ("the internet (1.1.1.1)", Some([1, 1, 1, 1].into()))];
    for (n, (name, ip)) in targets.into_iter().enumerate() {
        let Some(ip) = ip else { continue };
        ctx.progress(0.3 + 0.3 * n as f64, format!("Pinging {name}"));
        let r = net::ping(ip, 50, &|| !ctx.cancelled())?;
        let good: Vec<u32> = r.iter().flatten().copied().collect();
        if r.is_empty() {
            return Ok(());
        }
        if good.is_empty() {
            out.add(Status::Info, format!("No ping answer from {name}"), "Some routers and networks block pings, so this alone proves nothing.");
            continue;
        }
        let lost = (r.len() - good.len()) * 100 / r.len();
        let mean = good.iter().sum::<u32>() as f64 / good.len() as f64;
        out.fact(format!("Ping to {name}"), format!("{mean:.0} ms on average, {} ms at worst, {lost}% lost", good.iter().max().unwrap_or(&0)));
        if lost >= 4 {
            out.advise(
                Status::Warn,
                format!("{lost}% of packets to {name} got lost"),
                "",
                if n == 0 { "The problem is inside your home: cable, Wi-Fi signal or router." } else { "If the router loses none, the problem is your line or provider." },
            );
        } else {
            out.add(Status::Pass, format!("Stable connection to {name}"), "");
        }
    }
    ctx.progress(0.95, "Looking up a name");
    use std::net::ToSocketAddrs;
    let begin = Instant::now();
    match ("www.microsoft.com", 443).to_socket_addrs() {
        Ok(_) => out.fact("Name lookup", format!("{} ms", begin.elapsed().as_millis())),
        Err(e) => out.advise(Status::Warn, "Looking up web addresses fails", e.to_string(), "Try another DNS server in the network settings."),
    }
    Ok(())
}

fn clock(_: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    // The address Windows itself uses to test the connection.
    let r = net::http_get("www.msftconnecttest.com", "/connecttest.txt").or_else(|_| net::https_get("www.microsoft.com", "/robots.txt"))?;
    let server = chrono::DateTime::parse_from_rfc2822(&r.date)?;
    let off = (Utc::now() - server.to_utc()).num_seconds();
    if off.abs() > 120 {
        out.advise(
            Status::Warn,
            format!("The clock is off by {}", crate::util::duration(off.abs() as f64)),
            "",
            "Sync it in Settings > Time. If it is wrong again after the PC was unplugged, replace the coin battery on the mainboard.",
        );
    } else {
        out.add(Status::Pass, "The clock is right", "");
    }
    Ok(())
}

fn security(_: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    let mut on = vec![];
    match query::wmi(r"ROOT\Microsoft\Windows\Defender", "SELECT * FROM MSFT_MpComputerStatus") {
        Ok(rows) if rows.first().is_some_and(|d| d.flag("RealTimeProtectionEnabled") == Some(true)) => {
            on.push("virus protection");
            let age = rows[0].number("AntivirusSignatureAge").unwrap_or(0);
            if (8..60_000).contains(&age) {
                out.add(Status::Warn, format!("Virus definitions are {age} days old"), "Run Windows Update.");
            }
        }
        _ => {
            let other = query::wmi(r"ROOT\SecurityCenter2", "SELECT displayName FROM AntiVirusProduct").unwrap_or_default();
            let names: Vec<_> = other.iter().map(|r| r.text("displayName")).filter(|n| !n.contains("Defender")).collect();
            if names.is_empty() {
                out.advise(Status::Warn, "No active virus protection found", "", "Open Windows Security and turn on real-time protection.");
            } else {
                out.fact("Virus protection", names.join(", "));
            }
        }
    }
    let firewall = r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy";
    let off: Vec<&str> = [("StandardProfile", "private"), ("PublicProfile", "public"), ("DomainProfile", "domain")]
        .into_iter()
        .filter(|(k, _)| query::registry_number(&format!(r"{firewall}\{k}"), "EnableFirewall") == Some(0))
        .map(|p| p.1)
        .collect();
    if off.is_empty() {
        on.push("firewall");
    } else {
        out.add(Status::Warn, format!("The Windows firewall is off for {} networks", off.join(", ")), "Fine only if another firewall replaces it.");
    }
    match query::registry_number(r"SYSTEM\CurrentControlSet\Control\SecureBoot\State", "UEFISecureBootEnabled") {
        Some(1) => on.push("Secure Boot"),
        _ => out.add(Status::Info, "Secure Boot is off or not supported", "Turn it on in the BIOS. Some games and Windows 11 itself expect it."),
    }
    let tpm = query::wmi(r"ROOT\CIMV2\Security\MicrosoftTpm", "SELECT * FROM Win32_Tpm").unwrap_or_default();
    match tpm.first() {
        Some(t) if t.flag("IsEnabled_InitialValue") == Some(true) => {
            on.push("TPM");
            out.fact("TPM version", t.text("SpecVersion").split(',').next().unwrap_or("").to_string());
        }
        _ => out.add(Status::Info, "No active TPM found", "Look for \"fTPM\" or \"PTT\" in the BIOS."),
    }
    let guard = query::wmi(r"ROOT\Microsoft\Windows\DeviceGuard", "SELECT SecurityServicesRunning FROM Win32_DeviceGuard").unwrap_or_default();
    if guard.first().is_some_and(|g| g.numbers("SecurityServicesRunning").contains(&2)) {
        on.push("memory integrity");
    } else {
        out.add(Status::Info, "Memory integrity is off", "Windows Security > Device security > Core isolation. It costs a little speed.");
    }
    if !on.is_empty() {
        out.add(Status::Pass, format!("On: {}", on.join(", ")), "");
    }
    Ok(())
}

fn services(_: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    // 1077 means "never started since boot", which is normal for many.
    let rows = query::cim("SELECT DisplayName, Name, ExitCode, ServiceSpecificExitCode FROM Win32_Service WHERE StartMode = 'Auto' AND State = 'Stopped' AND ExitCode <> 0 AND ExitCode <> 1077")?;
    for s in &rows {
        out.add(Status::Warn, format!("{} stopped with error {}", s.text("DisplayName"), s.text("ExitCode")), s.text("Name"));
    }
    if rows.is_empty() {
        out.add(Status::Pass, "No automatic service stopped with an error", "");
    }
    Ok(())
}

struct Missing {
    title: String,
    severity: String,
    driver: Option<String>,
}

fn windows_update(filter: &str) -> anyhow::Result<Vec<Missing>> {
    use windows::Win32::System::Com::*;
    use windows::Win32::System::UpdateAgent::*;
    use windows::core::{BSTR, Interface};
    unsafe {
        // Fine if COM is already running on this thread.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let session: IUpdateSession = CoCreateInstance(&UpdateSession, None, CLSCTX_INPROC_SERVER)?;
        let found = session.CreateUpdateSearcher()?.Search(&BSTR::from(filter))?.Updates()?;
        (0..found.Count()?)
            .map(|i| {
                let u = found.get_Item(i)?;
                let driver = u.cast::<IWindowsDriverUpdate>().ok().map(|d| {
                    // OLE dates count days from 1899-12-30.
                    let date = d.DriverVerDate().ok().and_then(|days| {
                        chrono::NaiveDate::from_ymd_opt(1899, 12, 30)?.checked_add_days(chrono::Days::new(days.max(0.0) as u64))
                    });
                    format!("{}, dated {}", d.DriverModel().map(|m| m.to_string()).unwrap_or_default(), date.map_or("unknown".into(), |d| d.to_string()))
                });
                Ok(Missing {
                    title: u.Title()?.to_string(),
                    severity: u.MsrcSeverity().map(|s| s.to_string()).unwrap_or_default(),
                    driver,
                })
            })
            .collect()
    }
}

fn updates(ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    let build: u32 = query::registry_text(WINDOWS_KEY, "CurrentBuildNumber").and_then(|b| b.parse().ok()).unwrap_or(0);
    let version = query::registry_text(WINDOWS_KEY, "DisplayVersion").unwrap_or_default();
    let edition = query::registry_text(WINDOWS_KEY, "EditionID").unwrap_or_default();
    let long = edition.starts_with("Enterprise") || edition.starts_with("Education");
    let server = edition.starts_with("Server");
    // Long-term editions follow their own calendar.
    let special = server || edition.ends_with('S') || edition.contains("IoT");
    match parse::support_end(build).filter(|_| !special) {
        Some((normal, extended)) => {
            let end = if long { extended } else { normal };
            let left = (end - Local::now().date_naive()).num_days();
            if left < 0 {
                out.advise(
                    Status::Warn,
                    format!("This Windows version ({version}) gets no more security updates since {end}"),
                    "Paid extended updates are not counted here.",
                    "Install the newest Windows 11 version through Windows Update.",
                );
            } else {
                out.add(Status::Pass, format!("Windows {version} gets security updates until {end}"), "");
            }
        }
        None => out.fact("Support", format!("No end date known to this app for {edition} build {build}")),
    }
    let pending = query::registry_key_exists(r"SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired")
        || query::registry_key_exists(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending");
    if pending {
        out.advise(Status::Warn, "Installed updates wait for a restart", "", "Restart before running a deep test.");
    }
    ctx.progress(0.3, "Asking Windows Update, this can take a few minutes");
    let list = windows_update("IsInstalled=0 and IsHidden=0 and Type='Software'")?;
    for u in &list {
        let serious = matches!(u.severity.as_str(), "Critical" | "Important");
        out.add(if serious { Status::Warn } else { Status::Info }, format!("Not installed: {}", u.title), &*u.severity);
    }
    if list.is_empty() {
        out.add(Status::Pass, "No updates missing", "");
    }
    Ok(())
}

fn drivers(ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    let all = pnp::devices();
    ctx.progress(0.1, "Asking NVIDIA");
    nvidia(&all, out);
    let now = Utc::now();
    let mut seen = std::collections::BTreeSet::new();
    let classes = ["Display", "Net", "MEDIA", "HDC", "SCSIAdapter", "Bluetooth", "System", "USB"];
    for d in all.iter().filter(|d| classes.contains(&d.class.as_str()) && !d.driver_provider.is_empty()) {
        // Microsoft's own drivers carry a fixed 2006 date and update with Windows.
        if d.driver_provider.contains("Microsoft") || !seen.insert((d.inf.clone(), d.driver_version.clone())) {
            continue;
        }
        let date = d.driver_date.map_or("unknown date".into(), |t| t.format("%Y-%m-%d").to_string());
        out.fact(&d.name, format!("{} {} from {date}", d.driver_provider, d.driver_version));
        // Chipset drivers use made-up old dates (Intel uses 1968 and 1970).
        let years = d.driver_date.map_or(0, |t| if t.year() < 2009 { 0 } else { (now - t).num_days() / 365 });
        let limit = if d.class == "Display" { 1 } else { 4 };
        if years >= limit && d.class != "System" {
            out.advise(
                Status::Info,
                format!("The driver for {} is {}", d.name, plural(years as usize, "year old", "years old")),
                "An old driver is not a fault, and there may be no newer one.",
                format!("Look on the site of {} or of the PC maker.", d.driver_provider),
            );
        }
    }
    ctx.progress(0.4, "Asking Windows Update, this can take a few minutes");
    let list = windows_update("IsInstalled=0 and IsHidden=0 and Type='Driver'")?;
    for u in &list {
        out.advise(
            Status::Info,
            format!("Newer driver in Windows Update: {}", u.title),
            u.driver.clone().unwrap_or_default(),
            "Settings > Windows Update > Advanced options > Optional updates.",
        );
    }
    if list.is_empty() {
        out.add(Status::Pass, "Windows Update offers no newer drivers", "");
    }
    Ok(())
}

/// Compares the installed GeForce driver with NVIDIA's current one.
fn nvidia(all: &[pnp::Device], out: &mut Outcome) {
    let Some(card) = all.iter().find(|d| d.class == "Display" && d.id.contains("VEN_10DE")) else { return };
    let Some(have) = parse::nvidia_version(&card.driver_version) else { return };
    // One Game Ready driver serves all current GeForce cards, so the entry of
    // one card (RTX 4090, Windows 11) stands for all. Older series moved to a
    // separate branch, and this lookup would mislead there.
    if !["GeForce RTX", "GeForce GTX 16"].iter().any(|n| card.name.contains(n)) {
        out.add(Status::Info, format!("{} uses NVIDIA driver {have}", card.name), "Check nvidia.com/drivers for a newer one. This card may be on a separate driver branch.");
        return;
    }
    let path = "/services_toolkit/services/com/nvidia/services/AjaxDriverService.php?func=DriverManualLookup&psfid=127&pfid=995&osID=135&languageCode=1033&isWHQL=1&dch=1&sort1=0&numberOfResults=1";
    let latest = net::https_get("gfwsl.geforce.com", path).and_then(|r| Ok(serde_json::from_slice::<serde_json::Value>(&r.body)?)).ok();
    let latest = latest.as_ref().and_then(|v| v.pointer("/IDS/0/downloadInfo/Version")?.as_str());
    match latest {
        Some(new) if parse::newer(new, &have) => out.advise(
            Status::Info,
            format!("NVIDIA driver {new} is out, you have {have}"),
            card.name.clone(),
            "Get it from nvidia.com/drivers or the NVIDIA app.",
        ),
        Some(_) => out.add(Status::Pass, format!("The NVIDIA driver is current ({have})"), ""),
        None => out.add(Status::Unknown, "NVIDIA did not answer the version lookup", format!("You have {have}. Compare at nvidia.com/drivers.")),
    }
}

/// Runs a program to its end, or stops it when the user cancels.
fn run_tool(ctx: &Ctx, mut command: std::process::Command) -> anyhow::Result<Option<std::process::ExitStatus>> {
    let mut child = command.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if ctx.cancelled() {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn apps(ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    ctx.progress(0.2, "Asking the package manager");
    use std::os::windows::process::CommandExt;
    let exe = env_dir("LOCALAPPDATA").join(r"Microsoft\WindowsApps\winget.exe");
    // Source terms are for the user to accept, so without them this just fails.
    let run = std::process::Command::new(exe)
        .args(["upgrade", "--disable-interactivity"])
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(mut run) = run else {
        out.add(Status::Unknown, "The Windows package manager (winget) is not installed", "Get \"App Installer\" from the Microsoft Store to use this check.");
        return Ok(());
    };
    let pipe = run.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut all = vec![];
        if let Some(mut p) = pipe {
            let _ = std::io::Read::read_to_end(&mut p, &mut all);
        }
        all
    });
    // It can hang on a bad connection, so it gets a time limit.
    let begin = Instant::now();
    let status = loop {
        if let Some(s) = run.try_wait()? {
            break s;
        }
        if ctx.cancelled() || begin.elapsed() > Duration::from_secs(180) {
            let _ = run.kill();
            let _ = run.wait();
            out.add(Status::Unknown, "winget did not finish in time", "");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let text = String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned();
    // The table starts under a line of dashes in every language.
    let rows: Vec<&str> = text
        .lines()
        .skip_while(|l| !l.trim_start().starts_with("-----"))
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .filter(|l| l.split_whitespace().count() >= 4)
        .collect();
    if rows.is_empty() && !status.success() {
        out.add(Status::Unknown, "winget gave no answer", "Run \"winget upgrade\" once in a terminal and accept its terms, then try again.");
    } else if rows.is_empty() {
        out.add(Status::Pass, "winget knows no newer version of your programs", "");
    } else {
        // The last line may be winget's own summary.
        out.advise(Status::Info, "Some programs have updates", rows.join("\n"), "Run \"winget upgrade --all\" in a terminal to install them.");
    }
    Ok(())
}

fn file_systems(ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    let list = volumes();
    for (n, v) in list.iter().enumerate() {
        ctx.progress(n as f64 / list.len() as f64, format!("Checking {}", v.label));
        let percent = v.free * 100 / v.total.max(1);
        out.fact(&v.label, format!("{} free of {} ({percent}%)", bytes(v.free), bytes(v.total)));
        if percent < 10 {
            out.add(Status::Warn, format!("{} is almost full ({percent}% free)", v.label), "SSDs slow down and wear faster when full, and updates may fail.");
        }
        if disk::is_dirty(&v.label).unwrap_or(false) {
            out.advise(Status::Warn, format!("{} is marked for repair", v.label), "", format!("Run \"chkdsk {} /f\" as administrator and restart.", v.label));
        }
        let mut code = None;
        // Files that change during the check look like errors. Real errors show up
        // both times.
        for _ in 0..2 {
            let mut tool = system_tool("chkdsk.exe");
            tool.arg(&v.label);
            let Some(status) = run_tool(ctx, tool)? else { return Ok(()) };
            code = status.code();
            if code != Some(3) {
                break;
            }
        }
        match code {
            Some(0) => out.add(Status::Pass, format!("{} has no file system errors", v.label), ""),
            Some(3) => out.advise(
                Status::Warn,
                format!("The disk checker found errors on {} twice, or could not finish", v.label),
                "On a volume in heavy use this can still be a false alarm, because files change during the check.",
                format!("Run \"chkdsk {} /scan\" as administrator for a firm answer.", v.label),
            ),
            code => out.add(Status::Info, format!("The disk checker ended with code {} on {}", code.unwrap_or(-1), v.label), ""),
        }
    }
    anyhow::ensure!(!list.is_empty(), "No volumes found.");
    Ok(())
}

fn system_files(ctx: &Ctx, out: &mut Outcome) -> anyhow::Result<()> {
    if !super::is_admin() {
        out.add(Status::Unknown, "This check needs administrator rights", "");
        return Ok(());
    }
    let repair = "Open a terminal as administrator, run \"DISM /Online /Cleanup-Image /RestoreHealth\", then \"sfc /scannow\". If it keeps coming back, test the RAM and the drive.";
    ctx.progress(0.0, "Component store");
    match store_health(ctx) {
        Ok(0) => out.add(Status::Pass, "The Windows component store is healthy", ""),
        Ok(1) => out.advise(Status::Fail, "The Windows component store is damaged but can be repaired", "", repair),
        Ok(_) => out.advise(Status::Fail, "The Windows component store is damaged beyond repair", "", "Reinstall Windows over itself with the Media Creation Tool, keeping files and apps."),
        Err(e) if ctx.cancelled() => return Err(e),
        Err(e) => out.add(Status::Unknown, "The component store could not be checked", format!("{e:#}")),
    }
    ctx.progress(0.5, "Protected system files, this takes several minutes");
    let since = Local::now().naive_local() - chrono::Duration::seconds(1);
    let mut tool = system_tool("sfc.exe");
    tool.arg("/verifyonly");
    if run_tool(ctx, tool)?.is_none() {
        return Ok(());
    }
    let log = std::fs::read(env_dir("SystemRoot").join(r"Logs\CBS\CBS.log"))?;
    let r = parse::sfc_log(&String::from_utf8_lossy(&log), since);
    if !r.damaged.is_empty() {
        out.advise(Status::Fail, format!("{} damaged", plural(r.damaged.len(), "system file is", "system files are")), r.damaged.join("\n"), repair);
    } else if r.finished {
        out.add(Status::Pass, "Every protected system file is intact", "");
    } else {
        out.add(Status::Unknown, "The system file checker did not finish", "Restart the PC and try again.");
    }
    Ok(())
}

/// Deep scan of the component store through the DISM library. Returns 0 for
/// healthy, 1 for repairable and 2 for beyond repair.
fn store_health(ctx: &Ctx) -> anyhow::Result<i32> {
    use core::ffi::c_void;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    use windows::Win32::System::Threading::{CreateEventW, SetEvent};
    use windows::core::{HRESULT, PCWSTR, s, w};
    type Progress = extern "system" fn(u32, u32, *const c_void);
    type Initialize = unsafe extern "system" fn(i32, PCWSTR, PCWSTR) -> HRESULT;
    type OpenSession = unsafe extern "system" fn(PCWSTR, PCWSTR, PCWSTR, *mut u32) -> HRESULT;
    type CheckHealth = unsafe extern "system" fn(u32, i32, HANDLE, Option<Progress>, *const c_void, *mut i32) -> HRESULT;
    type CloseSession = unsafe extern "system" fn(u32) -> HRESULT;
    type Shutdown = unsafe extern "system" fn() -> HRESULT;

    struct Watch<'a>(&'a Ctx, HANDLE);
    extern "system" fn progress(now: u32, total: u32, user: *const c_void) {
        let watch = unsafe { &*(user as *const Watch) };
        watch.0.progress(now as f64 / total.max(1) as f64 / 2.0, "Component store");
        if watch.0.cancelled() {
            let _ = unsafe { SetEvent(watch.1) };
        }
    }

    unsafe {
        let lib = LoadLibraryExW(w!("dismapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
        macro_rules! load {
            ($name:literal, $kind:ty) => {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, $kind>(
                    GetProcAddress(lib, s!($name)).ok_or_else(|| anyhow::anyhow!("{} is missing", $name))?,
                )
            };
        }
        let initialize = load!("DismInitialize", Initialize);
        let open = load!("DismOpenSession", OpenSession);
        let check = load!("DismCheckImageHealth", CheckHealth);
        let close = load!("DismCloseSession", CloseSession);
        let shutdown = load!("DismShutdown", Shutdown);
        initialize(0, PCWSTR::null(), PCWSTR::null()).ok()?;
        let result = (|| {
            let mut session = 0;
            open(w!("DISM_{53BFAE52-B167-4E2F-A258-0A37B57FF845}"), PCWSTR::null(), PCWSTR::null(), &mut session).ok()?;
            let watch = Watch(ctx, CreateEventW(None, true, false, None)?);
            let mut state = -1;
            let r = check(session, 1, watch.1, Some(progress), &watch as *const _ as *const c_void, &mut state).ok();
            let _ = close(session);
            let _ = CloseHandle(watch.1);
            r.map(|_| state)
        })();
        let _ = shutdown();
        Ok(result?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_pc_answers_the_basic_questions() {
        assert!(memory().total > 1 << 30);
        assert!(!crate::platform::cpus().is_empty());
        assert!(!pnp::devices().is_empty());
        assert!(crate::platform::drives().iter().any(|d| d.size > 1 << 30), "a drive must be visible");
        assert!(!volumes().is_empty());
        assert!(query::registry_text(WINDOWS_KEY, "CurrentBuildNumber").is_some());
    }

    #[test]
    fn the_event_log_can_be_read() {
        let since = Local::now() - chrono::Duration::days(30);
        let list = query::events("Provider[@Name='EventLog'] or Provider[@Name='Microsoft-Windows-Kernel-General']", since, 50).unwrap();
        assert!(!list.is_empty());
        query::hardware_events(since).unwrap();
    }
}
