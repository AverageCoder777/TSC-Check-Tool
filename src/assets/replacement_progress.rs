use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ReplacementStage {
    #[default]
    Starting,
    Preparing,
    Preload,
    Installing,
    RollingBack,
    Complete,
}

#[derive(Clone, Default, Debug)]
pub(crate) struct ReplacementStatus {
    pub stage: ReplacementStage,
    pub total: usize,
    pub prepared: usize,
    pub installed: usize,
    pub references: usize,
    pub expected: usize,
    pub backups: usize,
    pub file: String,
    pub elapsed: u64,
}

impl ReplacementStatus {
    pub fn fraction(&self) -> f32 {
        if self.stage == ReplacementStage::Complete {
            return 1.0;
        }
        if self.total == 0 {
            return 0.0;
        }
        // One preparation and one installation per file, followed by commit.
        (self.prepared + self.installed) as f32 / (2 * self.total + 1) as f32
    }
}

/// Serialize notifications from both preparation workers and cap UI refreshes.
pub(crate) struct ReplacementProgress<'a> {
    state: Mutex<(ReplacementStatus, Instant)>,
    start: Instant,
    notify: &'a (dyn Fn(&ReplacementStatus) + Sync),
}
impl<'a> ReplacementProgress<'a> {
    pub fn new(notify: &'a (dyn Fn(&ReplacementStatus) + Sync)) -> Self {
        let now = Instant::now();
        Self {
            state: Mutex::new((ReplacementStatus::default(), now)),
            start: now,
            notify,
        }
    }
    pub(super) fn update(
        &self,
        stage: ReplacementStage,
        change: impl FnOnce(&mut ReplacementStatus),
    ) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (p, last) = &mut *guard;
        let force = stage != p.stage;
        p.stage = stage;
        change(p);
        if force || last.elapsed() >= Duration::from_millis(80) {
            p.elapsed = self.start.elapsed().as_secs();
            (self.notify)(p);
            *last = Instant::now();
        }
    }
}
