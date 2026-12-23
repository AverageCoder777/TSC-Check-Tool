use super::*;
use std::time::{Duration, Instant};
#[derive(Default)]
pub(super) struct Counters {
    pub hits: AtomicUsize,
    pub parsed: AtomicUsize,
    pub graph_hits: AtomicUsize,
    pub memo_hits: AtomicUsize,
    pub failed_writes: AtomicUsize,
    pub bytes: AtomicUsize,
    pub loose_us: AtomicUsize,
    pub archive_us: AtomicUsize,
    pub resolved_us: AtomicUsize,
}
pub(super) fn add(counter: &AtomicUsize, n: usize) {
    counter.fetch_add(n, AtomicOrdering::Relaxed);
}
#[derive(Default, Debug)]
pub struct Performance {
    pub total: Duration,
    pub walk: Duration,
    pub index: Duration,
    pub graph: Duration,
    pub hash: Duration,
    pub hits: usize,
    pub parsed: usize,
    pub graph_hits: usize,
    pub memo_hits: usize,
    pub failed_writes: usize,
    pub bytes: usize,
    pub loose: Duration,
    pub archives: Duration,
    pub resolution: Duration,
    pub peak: usize,
}
impl Performance {
    pub(super) fn finish(&mut self, c: Counters, start: Instant) {
        self.total = start.elapsed();
        self.peak = peak_memory();
        self.hits = c.hits.into_inner();
        self.parsed = c.parsed.into_inner();
        self.graph_hits = c.graph_hits.into_inner();
        self.memo_hits = c.memo_hits.into_inner();
        self.failed_writes = c.failed_writes.into_inner();
        self.bytes = c.bytes.into_inner();
        self.loose = Duration::from_micros(c.loose_us.into_inner() as u64);
        self.archives = Duration::from_micros(c.archive_us.into_inner() as u64);
        self.resolution = Duration::from_micros(c.resolved_us.into_inner() as u64);
    }
    pub fn summary(&self) -> String {
        let seconds = |v: Duration| format!("{:.2}", v.as_secs_f64());
        let mut text = crate::gettext!(
            "Total {} s   Walk {} s   Index {} s   Graph {} s   Hash {} s   Process peak {} MiB",
            seconds(self.total),
            seconds(self.walk),
            seconds(self.index),
            seconds(self.graph),
            seconds(self.hash),
            self.peak / 1048576
        );
        text.push('\n');
        text.push_str(&crate::gettext!(
            "Worker time (s): loose {}   AP {}   resolution {}   Index {} MiB   Write errors {}",
            seconds(self.loose),
            seconds(self.archives),
            seconds(self.resolution),
            format!("{:.2}", self.bytes as f64 / 1048576.),
            self.failed_writes
        ));
        text.push('\n');
        text.push_str(&crate::gettext!(
            "Sources cached {}   Parsed {}   Reused graph rows {}   Repeated lookups {}",
            self.hits,
            self.parsed,
            self.graph_hits,
            self.memo_hits
        ));
        text
    }
}
#[cfg(windows)]
fn peak_memory() -> usize {
    #[repr(C)]
    struct Counters {
        size: u32,
        faults: u32,
        peak: usize,
        rest: [usize; 7],
    }
    #[link(name = "psapi")]
    unsafe extern "system" {
        fn GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            info: *mut Counters,
            size: u32,
        ) -> i32;
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
    }
    let size = std::mem::size_of::<Counters>() as u32;
    let mut info = Counters {
        size,
        faults: 0,
        peak: 0,
        rest: [0; 7],
    };
    // SAFETY: the pseudo handle refers to this process and info has PROCESS_MEMORY_COUNTERS layout.
    unsafe {
        GetProcessMemoryInfo(GetCurrentProcess(), &mut info, size);
    }
    info.peak
}
#[cfg(not(windows))]
fn peak_memory() -> usize {
    0
}
