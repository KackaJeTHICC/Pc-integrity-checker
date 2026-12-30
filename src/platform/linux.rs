//! Linux support. Enough to run every shared check; the system-specific checks
//! that Windows has are still to be written here.

use super::*;
use crate::engine::Check;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

fn read(path: impl AsRef<Path>) -> Option<String> {
    Some(fs::read_to_string(path).ok()?.trim().to_string())
}

pub fn checks() -> Vec<Arc<dyn Check>> {
    vec![]
}

pub fn is_admin() -> bool {
    unsafe { libc::geteuid() == 0 }
}

pub fn data_dir() -> PathBuf {
    if is_admin() {
        return "/var/lib/pc-integrity-checker".into();
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    home.join(".local/state/pc-integrity-checker")
}

pub fn documents_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

pub fn open_path(path: &Path) {
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

pub fn boot_time() -> Option<chrono::DateTime<chrono::Local>> {
    let up: f64 = read("/proc/uptime")?.split(' ').next()?.parse().ok()?;
    Some(chrono::Local::now() - chrono::Duration::milliseconds((up * 1000.0) as i64))
}

pub fn keep_awake() {}

/// Background monitoring needs its own eyes here, which are still to be written.
pub struct Watch;

impl Watch {
    pub fn start() -> Option<Self> {
        None
    }
    pub fn signals(&mut self) -> Vec<crate::monitor::Signal> {
        vec![]
    }
    pub fn read(&mut self) -> crate::monitor::Reading {
        unreachable!("never started")
    }
    pub fn save_frames(&self, _dir: &Path) {}
    pub fn finish_frames(&self, _dir: &Path) {}
    pub fn sound(&self) {}
    pub fn examining(&self) -> bool {
        false
    }
    pub fn examine(&self, _dir: &Path, _picture: bool) {}
    pub fn tell(&self, _title: &str, _text: &str) {}
    pub fn snapshot(&self, _full: bool) -> crate::monitor::Snapshot {
        Default::default()
    }
}

pub fn end_program(_name: &str) -> bool {
    false
}

pub fn session_id() -> String {
    String::new()
}

pub fn single_instance(path: &Path) -> Option<fs::File> {
    fs::File::create(path).ok()
}

pub fn monitor_available() -> bool {
    false
}

pub fn monitor_installed() -> bool {
    false
}

pub fn monitor_outdated() -> bool {
    false
}

pub fn monitor_install() -> anyhow::Result<()> {
    anyhow::bail!("Monitoring is not available on this system yet.")
}

pub fn delete_logs() -> anyhow::Result<()> {
    crate::monitor::delete_logs(&crate::monitor::dir())
}

pub fn monitor_remove() -> anyhow::Result<()> {
    Ok(())
}

pub fn hardware_errors_since(_since: chrono::DateTime<chrono::Local>) -> Vec<(String, usize)> {
    vec![]
}

pub struct LimitWatch;
impl LimitWatch {
    pub fn start() -> Self {
        LimitWatch
    }
    pub fn finish(self) -> Option<String> {
        None
    }
}

pub fn memory() -> Memory {
    let text = read("/proc/meminfo").unwrap_or_default();
    let get = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.trim().strip_suffix(" kB")?.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    Memory { total: get("MemTotal:"), available: get("MemAvailable:") }
}

pub fn cpus() -> Vec<Cpu> {
    let count = std::thread::available_parallelism().map_or(1, |n| n.get());
    (0..count)
        .map(|n| {
            let dir = format!("/sys/devices/system/cpu/cpu{n}/topology");
            let id = |f: &str| read(format!("{dir}/{f}")).and_then(|s| s.parse::<usize>().ok());
            let core = id("core_id").map_or(n, |c| c + id("physical_package_id").unwrap_or(0) * 1024);
            Cpu { index: n, group: 0, number: n as u8, core, class: 0 }
        })
        .collect()
}

pub fn pin_thread(cpu: &Cpu) {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu.index, &mut set);
        libc::sched_setaffinity(0, size_of_val(&set), &set);
    }
}

impl LockedMem {
    pub fn new(len: usize) -> Option<Self> {
        unsafe {
            let ptr = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            if ptr == libc::MAP_FAILED {
                return None;
            }
            let locked = libc::mlock(ptr, len) == 0;
            Some(LockedMem { ptr: ptr as *mut u8, len, locked })
        }
    }
}

impl Drop for LockedMem {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr as *mut _, self.len);
        }
    }
}

pub fn drives() -> Vec<Drive> {
    let mut list = vec![];
    for entry in fs::read_dir("/sys/block").into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let dir = entry.path();
        let Some(blocks) = read(dir.join("size")).and_then(|s| s.parse::<u64>().ok()) else { continue };
        if blocks == 0 || ["loop", "ram", "zram", "dm-", "md", "sr"].iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let flag = |f: &str| read(dir.join(f)).as_deref() == Some("1");
        list.push(Drive {
            path: format!("/dev/{name}"),
            model: read(dir.join("device/model")).unwrap_or_else(|| name.clone()),
            serial: read(dir.join("device/serial")).unwrap_or_default(),
            firmware: read(dir.join("device/firmware_rev")).or_else(|| read(dir.join("device/rev"))).unwrap_or_default(),
            bus: if name.starts_with("nvme") { "NVMe" } else if name.starts_with("vd") { "Virtual" } else { "SATA/USB" }.into(),
            size: blocks * 512,
            sector: read(dir.join("queue/logical_block_size")).and_then(|s| s.parse().ok()).unwrap_or(512),
            rotational: flag("queue/rotational"),
            removable: flag("removable"),
        });
    }
    list.sort_by(|a, b| a.path.cmp(&b.path));
    list
}

pub fn volumes() -> Vec<Volume> {
    let mut list: Vec<Volume> = vec![];
    let mut seen = std::collections::HashSet::new();
    for line in read("/proc/mounts").unwrap_or_default().lines() {
        let mut parts = line.split(' ');
        let (Some(device), Some(root), Some(_), Some(flags)) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if !device.starts_with("/dev/") || !flags.split(',').any(|f| f == "rw") || !Path::new(root).is_dir() {
            continue;
        }
        if !seen.insert(device.to_string()) {
            continue;
        }
        if let Some((total, free)) = space(Path::new(root)) {
            list.push(Volume { root: root.into(), label: device.into(), total, free });
        }
    }
    list
}

fn space(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(c.as_ptr(), &mut s) == 0).then(|| (s.f_blocks * s.f_frsize, s.f_bavail * s.f_frsize))
    }
}

/// A file or drive opened around the page cache.
pub struct DirectFile(fs::File);

impl DirectFile {
    /// Opens a drive for reading only.
    pub fn open_drive(path: &str) -> io::Result<Self> {
        Ok(DirectFile(fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECT).open(path)?))
    }

    /// Creates a new file. Fails if it already exists.
    pub fn create_new(path: &Path) -> io::Result<Self> {
        let mut o = fs::OpenOptions::new();
        o.read(true).write(true).create_new(true);
        match o.clone().custom_flags(libc::O_DIRECT).open(path) {
            Ok(f) => Ok(DirectFile(f)),
            // tmpfs and a few others refuse O_DIRECT after creating the file.
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
                let _ = fs::remove_file(path);
                Ok(DirectFile(o.open(path)?))
            }
            Err(e) => Err(e),
        }
    }

    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.0.read_at(buf, offset)
    }

    pub fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.0.write_all_at(buf, offset)
    }

    pub fn flush(&self) -> io::Result<()> {
        self.0.sync_all()?;
        unsafe {
            libc::posix_fadvise(self.0.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        }
        Ok(())
    }
}

pub fn smart(_drive: &Drive) -> Option<smart::Health> {
    None
}

pub fn video_memory(_vendor: u32, _device: u32) -> Option<VideoMemory> {
    None
}

/// PCIe links as (device name, current speed, current width, max speed, max width).
pub fn pcie_links() -> Vec<PcieLink> {
    vec![]
}

/// Opens the system's own memory test, which runs before the system starts.
pub fn schedule_boot_memory_test() -> io::Result<()> {
    Err(io::Error::other("Not available on Linux yet. Boot MemTest86+ from the GRUB menu or a USB stick."))
}

pub fn play_wav(_wav: &'static [u8]) -> bool {
    false
}

/// Sensors of cards other than NVIDIA's.
pub fn gpu_sensors(_nvidia_done: bool) -> Vec<sensors::Sample> {
    vec![]
}

pub fn has_battery() -> bool {
    fs::read_dir("/sys/class/power_supply").into_iter().flatten().flatten().any(|e| read(e.path().join("type")).as_deref() == Some("Battery"))
}

pub fn on_battery() -> bool {
    has_battery() && !fs::read_dir("/sys/class/power_supply").into_iter().flatten().flatten().any(|e| read(e.path().join("online")).as_deref() == Some("1"))
}

/// Who restarted the system on purpose in that time, if anyone did.
pub fn planned_restart(_from: chrono::DateTime<chrono::Local>, _to: chrono::DateTime<chrono::Local>) -> Option<String> {
    None
}
