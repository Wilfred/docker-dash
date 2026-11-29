//! Host resource readings from procfs and the filesystem holding the dashboard.
use procfs_core::{FromRead, LoadAverage, Meminfo};
use std::path::Path;

#[derive(Default)]
pub(super) struct Machine {
    pub memory_used_bytes: Option<u64>,
    pub load_average: Option<[f32; 3]>,
    pub disk_total_bytes: Option<u64>,
    pub disk_used_bytes: Option<u64>,
    pub disk_available_bytes: Option<u64>,
}

/// Reads blocking files, so call from a blocking task.
pub(super) fn read(proc_path: &Path, disk_path: &Path) -> Machine {
    let memory_used_bytes = Meminfo::from_file(proc_path.join("meminfo"))
        .ok()
        .and_then(|m| Some(m.mem_total.saturating_sub(m.mem_available?)));
    let load_average = LoadAverage::from_file(proc_path.join("loadavg"))
        .ok()
        .map(|l| [l.one, l.five, l.fifteen]);
    let disk = rustix::fs::statvfs(disk_path).ok();
    let blocks = |count: fn(&rustix::fs::StatVfs) -> u64| {
        disk.as_ref().map(|d| count(d).saturating_mul(d.f_frsize))
    };
    let disk_total_bytes = blocks(|d| d.f_blocks);
    let disk_free_bytes = blocks(|d| d.f_bfree);
    Machine {
        memory_used_bytes,
        load_average,
        disk_used_bytes: disk_total_bytes
            .zip(disk_free_bytes)
            .map(|(total, free)| total.saturating_sub(free)),
        disk_total_bytes,
        disk_available_bytes: blocks(|d| d.f_bavail),
    }
}
