//! Everything that depends on the operating system.
//!
//! To support another system, write a module with the same public items as
//! `win` and `linux`. Checks in `crate::checks` need nothing else.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::*;

pub mod parse;
mod sensors;
pub mod smart;

pub use sensors::GpuWatch;

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub struct Memory {
    pub total: u64,
    pub available: u64,
}

/// One logical processor.
#[derive(Clone, Debug, PartialEq)]
pub struct Cpu {
    pub index: usize,
    /// Windows processor group. Always 0 elsewhere.
    pub group: u16,
    pub number: u8,
    pub core: usize,
    /// Cores of the same kind share a class. Higher is faster.
    pub class: u8,
}

/// A physical drive.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Drive {
    pub path: String,
    pub model: String,
    pub serial: String,
    pub firmware: String,
    pub bus: String,
    pub size: u64,
    pub sector: u32,
    pub rotational: bool,
    pub removable: bool,
}

impl Drive {
    /// The same piece of hardware, even if its path changed with a restart.
    pub fn same(&self, other: &Drive) -> bool {
        (&self.model, &self.serial, self.size) == (&other.model, &other.serial, other.size)
    }

    pub fn label(&self) -> String {
        format!("{} ({}, {})", self.model, crate::util::bytes(self.size), self.bus)
    }
}

/// A mounted, writable file system on a fixed drive.
#[derive(Clone, Debug, PartialEq)]
pub struct Volume {
    pub root: std::path::PathBuf,
    pub label: String,
    pub total: u64,
    pub free: u64,
}

/// Dedicated graphics memory as the driver reports it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoMemory {
    pub dedicated: u64,
    /// What this program may use now without being pushed to system memory.
    pub available: u64,
}

/// A page-aligned buffer the system is asked not to page out.
pub struct LockedMem {
    ptr: *mut u8,
    len: usize,
    pub locked: bool,
}

// The buffer is plain memory owned by this value alone.
unsafe impl Send for LockedMem {}
unsafe impl Sync for LockedMem {}

impl LockedMem {
    pub fn words(&mut self) -> &mut [u64] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u64, self.len / 8) }
    }

    pub fn bytes(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

/// Runs `body` on its own thread until finished or dropped.
struct Sampler<T> {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<T>>,
}

impl<T: Send + 'static> Sampler<T> {
    fn start(body: impl FnOnce(&dyn Fn(Duration) -> bool) -> T + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            // Waits, and says if sampling should go on.
            body(&|time| {
                let end = Instant::now() + time;
                while Instant::now() < end && !flag.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                !flag.load(Ordering::Relaxed)
            })
        });
        Sampler { stop, thread: Some(thread) }
    }

    fn finish(&mut self) -> Option<T> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take()?.join().ok()
    }
}

impl<T> Drop for Sampler<T> {
    fn drop(&mut self) {
        // A test that failed halfway must not leave its watcher running.
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// State of one PCIe link. Speeds are PCIe generations, widths are lanes.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PcieLink {
    pub name: String,
    pub vendor: u32,
    pub device: u32,
    pub speed: u32,
    pub width: u32,
    pub max_speed: u32,
    pub max_width: u32,
}

impl PcieLink {
    pub fn text(&self) -> String {
        format!("Gen {} x{} (device supports Gen {} x{})", self.speed, self.width, self.max_speed, self.max_width)
    }
}
