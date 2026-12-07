use std::sync::Arc;

/// Универсальный прогресс длительной фоновой операции.
#[derive(Clone, Debug, Default)]
pub(crate) struct ScanProgress {
    /// Доля выполненной работы от 0.0 до 1.0.
    pub fraction: f32,
    /// Текст, который показывается пользователю рядом с индикатором.
    pub status: String,
}

pub(crate) type ScanProgressCallback = Arc<dyn Fn(ScanProgress) + Send + Sync>;
