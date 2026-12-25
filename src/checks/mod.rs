//! Checks that run on any operating system, plus the full list for this one.

pub mod cpu;
pub mod gpu;
pub mod memory;
pub mod storage;

use crate::engine::Check;
use std::sync::Arc;

/// Every check for this system, in the order they run: fast fact finding first,
/// then load, then the long drive reads.
pub fn all() -> Vec<Arc<dyn Check>> {
    let mut list = crate::platform::checks();
    let shared: Vec<Arc<dyn Check>> = vec![
        Arc::new(storage::DriveHealth),
        Arc::new(storage::DriveSpeed),
        Arc::new(cpu::MemorySpeed),
        Arc::new(cpu::CpuCores),
        Arc::new(cpu::CpuLoad),
        Arc::new(memory::RamTest),
        Arc::new(gpu::VideoMemoryTest),
        Arc::new(gpu::GpuLoad),
        Arc::new(gpu::CombinedLoad),
        Arc::new(storage::FreeSpaceTest),
        Arc::new(storage::SurfaceTest),
    ];
    list.extend(shared);
    list
}
