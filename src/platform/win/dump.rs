//! A picture of the Windows kernel while it runs, the same kind Task Manager
//! can make. It holds what every kernel thread and the graphics driver wait
//! for. It stays on the PC. Programs' own memory is left out.

use super::watch::debug_right;
use chrono::Local;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

/// How many to keep. Each takes some gigabytes.
const KEEP: usize = 2;
/// Leave this much free at least.
pub const FREE: u64 = 25 << 30;
/// Windows gives up after this.
const LIMIT: Duration = Duration::from_secs(120);

/// SYSDBG_LIVEDUMP_CONTROL, second version.
#[repr(C)]
struct Control {
    version: u32,
    code: u32,
    parameters: [usize; 4],
    file: HANDLE,
    cancel: HANDLE,
    flags: u32,
    pages: u32,
    selective: *const core::ffi::c_void,
}
const LIVE_DUMP: u32 = 37;
/// Better no picture than a PC without memory.
const ABORT_IF_MEMORY_PRESSURE: u32 = 1 << 3;

windows::core::link!("ntdll.dll" "system" fn NtSystemDebugControl(command: u32, input: *const core::ffi::c_void, input_len: u32, output: *mut core::ffi::c_void, output_len: u32, done: *mut u32) -> i32);

fn dumps(dir: &Path) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|f| f.path())
        .filter(|p| p.extension().is_some_and(|e| e == "dmp") && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("kernel-")))
        .collect();
    all.sort();
    all
}

pub fn take(dir: &Path, need: u64) -> anyhow::Result<String> {
    let free = super::disk::free(dir).unwrap_or(0);
    anyhow::ensure!(free >= need, "only {} GB are free, it wants {} GB", free >> 30, need >> 30);
    let path = dir.join(format!("kernel-{}.dmp", Local::now().format("%Y-%m-%d-%H%M%S")));
    let file = std::fs::File::create(&path)?;
    let begin = Instant::now();
    let status = unsafe {
        let cancel = CreateEventW(None, true, false, None)?;
        let control = Control { version: 2, code: 0x161, parameters: [0; 4], file: HANDLE(file.as_raw_handle()), cancel, flags: ABORT_IF_MEMORY_PRESSURE, pages: 0, selective: std::ptr::null() };
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let status = std::thread::scope(|s| {
            let event = cancel.0 as usize;
            s.spawn(move || {
                if wait.recv_timeout(LIMIT) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                    let _ = SetEvent(HANDLE(event as *mut _));
                }
            });
            debug_right(true);
            let r = NtSystemDebugControl(LIVE_DUMP, &control as *const _ as *const _, size_of::<Control>() as u32, std::ptr::null_mut(), 0, std::ptr::null_mut());
            debug_right(false);
            drop(done);
            r
        });
        let _ = CloseHandle(cancel);
        status
    };
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    drop(file);
    if status < 0 || size == 0 {
        let _ = std::fs::remove_file(&path);
        anyhow::bail!("Windows refused with {status:#010x}");
    }
    for old in dumps(dir).iter().rev().skip(KEEP) {
        let _ = std::fs::remove_file(old);
    }
    Ok(format!("took a snapshot of the Windows kernel: {} ({:.1} GB in {:.0} seconds)", path.display(), size as f64 / 1e9, begin.elapsed().as_secs_f64()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_structure_has_windows_layout() {
        assert_eq!(size_of::<Control>(), 72);
        assert_eq!(std::mem::offset_of!(Control, file), 40);
    }

    /// Needs administrator rights, so CI asks for it by name.
    #[test]
    #[ignore = "writes a few gigabytes"]
    fn a_snapshot_can_be_taken() {
        let dir = std::env::temp_dir().join("pcic-dump");
        std::fs::create_dir_all(&dir).unwrap();
        println!("{}", take(&dir, 4 << 30).unwrap());
        let head = { let mut b = [0u8; 8]; std::io::Read::read_exact(&mut std::fs::File::open(&dumps(&dir)[0]).unwrap(), &mut b).unwrap(); b };
        assert_eq!(&head, b"PAGEDU64");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
