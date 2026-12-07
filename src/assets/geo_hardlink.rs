use rayon::prelude::*;
use same_file::Handle;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::common::fs_utils::{modified_millis, normalize_path};
use crate::common::hash::sha256_file;
use crate::common::progress::{ScanProgress, ScanProgressCallback};

#[derive(Clone, Debug)]
pub struct DuplicateGeoGroup {
    /// Эталонный файл, на который будут ссылаться остальные копии в группе.
    pub canonical_path: PathBuf,
    /// Дубликаты с тем же размером и хэшем содержимого.
    pub duplicate_paths: Vec<PathBuf>,
    /// Размер одного файла в байтах.
    pub file_size_bytes: u64,
    /// Хэш содержимого (hex).
    pub content_hash: String,
}

#[derive(Clone, Debug, Default)]
pub struct GeoHardlinkPlan {
    pub groups: Vec<DuplicateGeoGroup>,
    pub scanned_files: usize,
    pub skipped_cross_volume: usize,
    /// Количество путей, которые уже являются жёсткими ссылками на другой
    /// файл из выборки. Такие пути не считаются дублями и не попадают в план.
    pub already_linked: usize,
    /// Файлы, которые не удалось прочитать при хэшировании (заблокированы и т.п.).
    pub skipped_unreadable: usize,
}

#[allow(dead_code)]
impl GeoHardlinkPlan {
    /// Сколько байт освободится после замены всех дублей на hard link.
    pub fn reclaimable_bytes(&self) -> u64 {
        self.groups
            .iter()
            .map(|g| {
                g.file_size_bytes
                    .saturating_mul(g.duplicate_paths.len() as u64)
            })
            .sum()
    }

    pub fn total_duplicates(&self) -> usize {
        self.groups.iter().map(|g| g.duplicate_paths.len()).sum()
    }
}

#[derive(Clone, Debug)]
pub struct HardlinkOpRecord {
    pub canonical_path: PathBuf,
    pub linked_path: PathBuf,
    pub file_size_bytes: u64,
    pub status: Result<(), String>,
}

#[derive(Clone, Debug, Default)]
pub struct GeoHardlinkApplyReport {
    pub records: Vec<HardlinkOpRecord>,
    pub linked_count: usize,
    pub already_linked_count: usize,
    pub failed_count: usize,
    pub reclaimed_bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HardlinkOutcome {
    /// Копия заменена жёсткой ссылкой.
    Linked,
    /// Путь уже является жёсткой ссылкой на эталон.
    AlreadyLinked,
}

#[derive(Clone, Debug)]
struct ContentHashEntry {
    size: u64,
    modified_ms: u64,
    hash: String,
}

/// Кэш SHA-256 содержимого файлов, собранный аудитором во время его прохода.
/// Позволяет geo-hardlink не перечитывать те же файлы повторно.
#[derive(Clone, Debug, Default)]
pub(crate) struct FileContentCache {
    entries: HashMap<PathBuf, ContentHashEntry>,
}

impl FileContentCache {
    pub(crate) fn insert(&mut self, path: &Path, size: u64, modified_ms: u64, hash: String) {
        self.entries.insert(
            cache_key(path),
            ContentHashEntry {
                size,
                modified_ms,
                hash,
            },
        );
    }

    /// Записывает хэш, заново снимая текущие размер и время модификации.
    #[cfg(test)]
    pub(crate) fn insert_current(&mut self, path: &Path, hash: String) {
        let Ok(metadata) = fs::metadata(path) else {
            return;
        };
        let Some(modified_ms) = modified_millis(&metadata) else {
            return;
        };
        self.insert(path, metadata.len(), modified_ms, hash);
    }

    pub(crate) fn lookup(&self, path: &Path, size: u64, modified_ms: u64) -> Option<&str> {
        let entry = self.entries.get(&cache_key(path))?;
        (entry.size == size && entry.modified_ms == modified_ms).then_some(entry.hash.as_str())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

fn cache_key(path: &Path) -> PathBuf {
    PathBuf::from(normalize_path(path).to_string_lossy().to_lowercase())
}

#[derive(Clone, Debug)]
struct FileCandidate {
    path: PathBuf,
    size: u64,
    modified_ms: Option<u64>,
}

/// Сканирует указанные корневые папки (например, папки рескинов) и находит группы
/// идентичных по содержимому файлов. Если `extension_filter` задан, учитываются
/// только файлы этого расширения (например, `GeoPcDx`), иначе — все файлы.
#[allow(dead_code)]
pub fn plan_geo_hardlinks(
    scan_roots: &[PathBuf],
    extension_filter: Option<&str>,
) -> io::Result<GeoHardlinkPlan> {
    plan_geo_hardlinks_with_cache(scan_roots, extension_filter, None)
}

/// То же, что [`plan_geo_hardlinks`], но умеет переиспользовать SHA-256,
/// который аудитор уже посчитал при чтении файлов.
#[allow(dead_code)]
pub(crate) fn plan_geo_hardlinks_with_cache(
    scan_roots: &[PathBuf],
    extension_filter: Option<&str>,
    content_cache: Option<&FileContentCache>,
) -> io::Result<GeoHardlinkPlan> {
    plan_geo_hardlinks_with_cache_and_progress(scan_roots, extension_filter, content_cache, None)
}

/// Вариант [`plan_geo_hardlinks_with_cache`] с обратным вызовом прогресса.
/// Нужен для окна поиска дублей, чтобы длительное хэширование не выглядело
/// как зависание приложения.
pub(crate) fn plan_geo_hardlinks_with_cache_and_progress(
    scan_roots: &[PathBuf],
    extension_filter: Option<&str>,
    content_cache: Option<&FileContentCache>,
    progress: Option<ScanProgressCallback>,
) -> io::Result<GeoHardlinkPlan> {
    let mut files_by_size: HashMap<u64, Vec<FileCandidate>> = HashMap::new();
    let mut scanned_files = 0usize;

    let mut report_collected = |count: usize| {
        if let Some(callback) = &progress {
            callback(ScanProgress {
                fraction: 0.0,
                status: crate::gettext!("Collecting files: {}...", count),
            });
        }
    };

    for root in scan_roots {
        if !root.exists() {
            continue;
        }
        collect_loose_files(
            root,
            extension_filter,
            &mut files_by_size,
            &mut scanned_files,
            &mut report_collected,
        )?;
    }
    report_collected(scanned_files);

    // Оставляем только файлы с одинаковым размером (и минимум 2 экземпляра).
    // Хэшируем их параллельно: на всём каталоге Assets это основной объём работы.
    let candidates: Vec<(u64, FileCandidate)> = files_by_size
        .into_iter()
        .filter(|(size, candidates)| *size != 0 && candidates.len() >= 2)
        .flat_map(|(size, candidates)| candidates.into_iter().map(move |c| (size, c)))
        .collect();
    let total_candidates = candidates.len();
    let hashed_count = AtomicUsize::new(0);
    let last_reported_permille = AtomicUsize::new(0);

    let total_for_progress = total_candidates.max(1);
    let hashed: Vec<(u64, String, PathBuf)> = candidates
        .into_par_iter()
        .filter_map(|(size, candidate)| {
            let result = (|| {
                let cached =
                    content_cache
                        .zip(candidate.modified_ms)
                        .and_then(|(cache, modified_ms)| {
                            cache.lookup(&candidate.path, candidate.size, modified_ms)
                        });

                let hash = match cached {
                    Some(hash) => hash.to_string(),
                    // Заблокированный/недоступный файл не должен срывать весь скан
                    // (особенно при проверке всей папки Assets).
                    None => compute_file_hash(&candidate.path).ok()?,
                };

                Some((size, hash, candidate.path))
            })();

            let done = hashed_count.fetch_add(1, Ordering::Relaxed) + 1;
            let permille = done.saturating_mul(1000) / total_for_progress;
            let previous = last_reported_permille.fetch_max(permille, Ordering::Relaxed);
            if permille > previous
                && let Some(callback) = &progress
            {
                callback(ScanProgress {
                    fraction: done as f32 / total_for_progress as f32,
                    status: crate::gettext!("Hashing files: {} / {}...", done, total_candidates),
                });
            }

            result
        })
        .collect();
    let skipped_unreadable = total_candidates.saturating_sub(hashed.len());

    let mut files_by_size_and_hash: HashMap<(u64, String), Vec<PathBuf>> = HashMap::new();
    for (size, hash, path) in hashed {
        files_by_size_and_hash
            .entry((size, hash))
            .or_default()
            .push(path);
    }

    let mut groups = Vec::new();
    let mut skipped_cross_volume = 0usize;
    let mut already_linked = 0usize;

    for ((file_size_bytes, content_hash), mut paths) in files_by_size_and_hash {
        if paths.len() < 2 {
            continue;
        }

        // Детерминированный порядок: первый путь становится эталоном.
        paths.sort();

        // Схлопываем пути, которые уже указывают на один и тот же физический
        // файл. Жёсткие ссылки всегда имеют одинаковый размер и хэш, поэтому
        // после успешной хардлинковки при повторном сканировании они снова
        // попали бы в одну группу. Без этой проверки программа продолжала бы
        // показывать уже слинкованные файлы как дубликаты.
        let mut seen_handles: HashSet<Handle> = HashSet::with_capacity(paths.len());
        let mut distinct: Vec<PathBuf> = Vec::with_capacity(paths.len());
        for path in paths {
            if let Ok(handle) = Handle::from_path(&path)
                && !seen_handles.insert(handle)
            {
                already_linked += 1;
                continue;
            }
            distinct.push(path);
        }

        if distinct.len() < 2 {
            continue;
        }

        distinct.sort();
        let canonical_path = distinct.remove(0);

        let mut valid_duplicates = Vec::new();
        for dup in distinct {
            if same_windows_volume(&canonical_path, &dup) {
                valid_duplicates.push(dup);
            } else {
                skipped_cross_volume += 1;
            }
        }

        if !valid_duplicates.is_empty() {
            groups.push(DuplicateGeoGroup {
                canonical_path,
                duplicate_paths: valid_duplicates,
                file_size_bytes,
                content_hash,
            });
        }
    }

    // Сначала самые «тяжёлые» по экономии места группы.
    groups.sort_by(|a, b| {
        let saved_a = a.file_size_bytes * a.duplicate_paths.len() as u64;
        let saved_b = b.file_size_bytes * b.duplicate_paths.len() as u64;
        saved_b
            .cmp(&saved_a)
            .then_with(|| a.canonical_path.cmp(&b.canonical_path))
    });

    Ok(GeoHardlinkPlan {
        groups,
        scanned_files,
        skipped_cross_volume,
        already_linked,
        skipped_unreadable,
    })
}

/// Применяет план: для каждого дубля удаляет копию и создаёт жёсткую ссылку
/// на `canonical_path`. Перед вызовом сделайте бэкап, если не уверены в
/// наборе файлов.
pub fn apply_geo_hardlinks(plan: &GeoHardlinkPlan) -> GeoHardlinkApplyReport {
    let mut report = GeoHardlinkApplyReport::default();

    for group in &plan.groups {
        for dup_path in &group.duplicate_paths {
            let res = replace_with_hardlink(&group.canonical_path, dup_path);
            let status = match res {
                Ok(HardlinkOutcome::Linked) => {
                    report.linked_count += 1;
                    report.reclaimed_bytes =
                        report.reclaimed_bytes.saturating_add(group.file_size_bytes);
                    Ok(())
                }
                Ok(HardlinkOutcome::AlreadyLinked) => {
                    report.already_linked_count += 1;
                    Ok(())
                }
                Err(err) => {
                    report.failed_count += 1;
                    Err(err.to_string())
                }
            };

            report.records.push(HardlinkOpRecord {
                canonical_path: group.canonical_path.clone(),
                linked_path: dup_path.clone(),
                file_size_bytes: group.file_size_bytes,
                status,
            });
        }
    }

    report
}

/// Заменяет `duplicate` жёсткой ссылкой на `canonical`.
///
/// Сначала ссылка создаётся под временным именем в каталоге дубликата, и только
/// после этого атомарно переименовывается поверх оригинала. Если создание
/// ссылки не удалось, исходный файл остаётся на месте.
fn replace_with_hardlink(canonical: &Path, duplicate: &Path) -> io::Result<HardlinkOutcome> {
    if canonical == duplicate {
        return Ok(HardlinkOutcome::AlreadyLinked);
    }

    if !canonical.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("source file does not exist: {}", canonical.display()),
        ));
    }
    if !duplicate.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("duplicate file does not exist: {}", duplicate.display()),
        ));
    }

    if same_file::is_same_file(canonical, duplicate)? {
        return Ok(HardlinkOutcome::AlreadyLinked);
    }

    if !same_windows_volume(canonical, duplicate) {
        return Err(io::Error::other(crate::gettext!(
            "files are located on different volumes"
        )));
    }

    let parent = duplicate.parent().ok_or_else(|| {
        io::Error::other(crate::gettext!("duplicate path has no parent directory"))
    })?;

    // На Windows атрибут read-only запрещает замену файла.
    make_writable(duplicate)?;

    let temp_path = temporary_link_path(parent, duplicate);
    fs::hard_link(canonical, &temp_path)?;

    // На Windows `rename` использует MoveFileEx(MOVEFILE_REPLACE_EXISTING) и
    // заменяет существующий файл. При ошибке временная ссылка удаляется, а
    // оригинальный дубликат остаётся нетронутым.
    if let Err(err) = fs::rename(&temp_path, duplicate) {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }

    Ok(HardlinkOutcome::Linked)
}

fn make_writable(path: &Path) -> io::Result<()> {
    let metadata = fs::metadata(path)?;
    let mut permissions = metadata.permissions();
    if permissions.readonly() {
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

static TEMP_LINK_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temporary_link_path(parent: &Path, duplicate: &Path) -> PathBuf {
    let mut name = OsString::from(".");
    if let Some(file_name) = duplicate.file_name() {
        name.push(file_name);
    }
    name.push(format!(
        ".tsc-hardlink-{}-{}.tmp",
        std::process::id(),
        TEMP_LINK_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    parent.join(name)
}

fn collect_loose_files(
    dir: &Path,
    extension_filter: Option<&str>,
    out: &mut HashMap<u64, Vec<FileCandidate>>,
    scanned_files: &mut usize,
    on_progress: &mut dyn FnMut(usize),
) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // Недоступная папка не должна срывать скан всего каталога Assets.
        Err(_) => return Ok(()),
    };

    for entry in entries {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };

        // Пропускаем симлинки на папки, чтобы не уйти в цикл.
        if file_type.is_symlink() {
            continue;
        }

        if file_type.is_dir() {
            collect_loose_files(&path, extension_filter, out, scanned_files, on_progress)?;
        } else if file_type.is_file() {
            if let Some(ext) = extension_filter {
                let matches = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|s| s.eq_ignore_ascii_case(ext))
                    .unwrap_or(false);
                if !matches {
                    continue;
                }
            }

            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let len = metadata.len();
            *scanned_files += 1;
            if *scanned_files % 256 == 0 {
                on_progress(*scanned_files);
            }
            out.entry(len).or_default().push(FileCandidate {
                path,
                size: len,
                modified_ms: modified_millis(&metadata),
            });
        }
    }
    Ok(())
}

/// Проверяет, что два пути находятся на одном диске/томе Windows (например, оба на `C:` или `D:`).
fn same_windows_volume(a: &Path, b: &Path) -> bool {
    let prefix_a = a.components().find_map(|c| match c {
        Component::Prefix(p) => Some(normalize_prefix(p.kind())),
        _ => None,
    });
    let prefix_b = b.components().find_map(|c| match c {
        Component::Prefix(p) => Some(normalize_prefix(p.kind())),
        _ => None,
    });

    match (prefix_a, prefix_b) {
        (Some(pa), Some(pb)) => pa == pb,
        // Относительные пути без явного префикса диска считаем совместимыми.
        (None, None) => true,
        _ => false,
    }
}

fn normalize_prefix(kind: Prefix<'_>) -> String {
    match kind {
        Prefix::VerbatimDisk(d) | Prefix::Disk(d) => (d as char).to_ascii_uppercase().to_string(),
        Prefix::VerbatimUNC(server, share) | Prefix::UNC(server, share) => format!(
            "\\\\{}\\{}",
            server.to_string_lossy().to_ascii_lowercase(),
            share.to_string_lossy().to_ascii_lowercase()
        ),
        other => format!("{other:?}").to_ascii_lowercase(),
    }
}

fn compute_file_hash(path: &Path) -> io::Result<String> {
    sha256_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_geo(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn create_duplicate_pair(root: &Path) -> (PathBuf, PathBuf, Vec<u8>) {
        let a = root.join("reskin_a").join("model.GeoPcDx");
        let b = root.join("reskin_b").join("model.GeoPcDx");
        let content = (0..4096u32).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        write_geo(&a, &content);
        write_geo(&b, &content);
        (a, b, content)
    }

    #[test]
    fn apply_replaces_duplicate_with_hard_link() {
        let dir = tempdir().unwrap();
        let (a, b, content) = create_duplicate_pair(dir.path());

        let plan = plan_geo_hardlinks(&[dir.path().to_path_buf()], Some("GeoPcDx")).unwrap();
        assert_eq!(plan.groups.len(), 1);
        assert_eq!(plan.total_duplicates(), 1);

        let report = apply_geo_hardlinks(&plan);
        assert_eq!(report.failed_count, 0);
        assert_eq!(report.linked_count, 1);
        assert_eq!(report.reclaimed_bytes, content.len() as u64);

        assert!(same_file::is_same_file(&a, &b).unwrap());
        assert_eq!(fs::read(&a).unwrap(), content);
        assert_eq!(fs::read(&b).unwrap(), content);
    }

    #[test]
    fn rescan_ignores_already_hardlinked_files() {
        let dir = tempdir().unwrap();
        let (a, b, _) = create_duplicate_pair(dir.path());

        let plan = plan_geo_hardlinks(&[dir.path().to_path_buf()], Some("GeoPcDx")).unwrap();
        let report = apply_geo_hardlinks(&plan);
        assert_eq!(report.failed_count, 0);
        assert!(same_file::is_same_file(&a, &b).unwrap());

        let rescan = plan_geo_hardlinks(&[dir.path().to_path_buf()], Some("GeoPcDx")).unwrap();
        assert!(rescan.groups.is_empty());
        assert_eq!(rescan.already_linked, 1);
        assert_eq!(rescan.reclaimable_bytes(), 0);
    }

    #[test]
    fn applying_the_same_plan_twice_is_safe() {
        let dir = tempdir().unwrap();
        let (a, b, _) = create_duplicate_pair(dir.path());

        let plan = plan_geo_hardlinks(&[dir.path().to_path_buf()], Some("GeoPcDx")).unwrap();
        let first = apply_geo_hardlinks(&plan);
        assert_eq!(first.linked_count, 1);

        let second = apply_geo_hardlinks(&plan);
        assert_eq!(second.linked_count, 0);
        assert_eq!(second.already_linked_count, 1);
        assert_eq!(second.reclaimed_bytes, 0);
        assert_eq!(second.failed_count, 0);
        assert!(same_file::is_same_file(&a, &b).unwrap());
    }

    #[test]
    fn content_cache_is_used_by_cached_planner() {
        let dir = tempdir().unwrap();
        let (a, b, _) = create_duplicate_pair(dir.path());

        let mut cache = FileContentCache::default();
        cache.insert_current(&a, compute_file_hash(&a).unwrap());
        cache.insert_current(&b, compute_file_hash(&b).unwrap());
        assert_eq!(cache.len(), 2);

        let metadata = fs::metadata(&a).unwrap();
        let modified = modified_millis(&metadata).unwrap();
        assert!(cache.lookup(&a, metadata.len(), modified).is_some());
        assert!(cache.lookup(&a, metadata.len() + 1, modified).is_none());

        let plan = plan_geo_hardlinks_with_cache(
            &[dir.path().to_path_buf()],
            Some("GeoPcDx"),
            Some(&cache),
        )
        .unwrap();
        assert_eq!(plan.groups.len(), 1);
        assert_eq!(plan.total_duplicates(), 1);
    }

    #[test]
    fn cached_planner_finds_non_geo_duplicates() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("nested").join("b.txt");
        write_geo(&a, b"same text");
        write_geo(&b, b"same text");

        let mut cache = FileContentCache::default();
        cache.insert_current(&a, compute_file_hash(&a).unwrap());
        cache.insert_current(&b, compute_file_hash(&b).unwrap());

        let plan =
            plan_geo_hardlinks_with_cache(&[dir.path().to_path_buf()], None, Some(&cache)).unwrap();
        assert_eq!(plan.groups.len(), 1);
        assert_eq!(plan.total_duplicates(), 1);
    }

    #[test]
    fn read_only_duplicate_can_be_replaced() {
        let dir = tempdir().unwrap();
        let (a, b, _) = create_duplicate_pair(dir.path());

        let mut permissions = fs::metadata(&b).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&b, permissions).unwrap();

        let plan = plan_geo_hardlinks(&[dir.path().to_path_buf()], Some("GeoPcDx")).unwrap();
        let report = apply_geo_hardlinks(&plan);

        assert_eq!(report.failed_count, 0);
        assert_eq!(report.linked_count, 1);
        assert!(same_file::is_same_file(&a, &b).unwrap());
    }
}
