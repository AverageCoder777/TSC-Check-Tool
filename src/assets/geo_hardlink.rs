use rayon::prelude::*;
use same_file::Handle;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::common::fs_utils::{modified_millis, normalize_path};
use crate::common::hash::{sha256_file, sha256_reader};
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

impl FileCandidate {
    fn cached_hash<'a>(&self, cache: Option<&'a FileContentCache>) -> Option<&'a str> {
        cache?.lookup(&self.path, self.size, self.modified_ms?)
    }
}

// Для крупных файлов читаем начало только один раз. Совпадение CRC
// допускает файл к полному SHA-256, но никогда не доказывает равенство.
fn hash_large_files(
    mut files: Vec<FileCandidate>,
    linked: &AtomicUsize,
    skipped: &AtomicUsize,
) -> Vec<(String, PathBuf)> {
    files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let mut unique = HashMap::new();
    for file in files {
        match fs::File::open(&file.path).and_then(Handle::from_file) {
            Ok(handle) => match unique.entry(handle) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(file);
                }
                std::collections::hash_map::Entry::Occupied(_) => {
                    linked.fetch_add(1, Ordering::Relaxed);
                }
            },
            Err(_) => {
                skipped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    if unique.len() < 2 {
        return Vec::new();
    }
    let mut prefixes = HashMap::new();
    for (handle, file) in unique {
        let mut prefix = vec![0; 4096];
        if handle.as_file().read_exact(&mut prefix).is_err() {
            skipped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        prefixes
            .entry(crc32fast::hash(&prefix))
            .or_insert_with(Vec::new)
            .push((handle, file, prefix));
    }
    prefixes
        .into_values()
        .filter(|v| v.len() > 1)
        .flatten()
        .collect::<Vec<_>>()
        .into_par_iter()
        .filter_map(|(handle, file, prefix)| {
            match sha256_reader(prefix.as_slice().chain(handle.as_file())) {
                Ok(hash) => Some((hash, file.path)),
                Err(_) => {
                    skipped.fetch_add(1, Ordering::Relaxed);
                    None
                }
            }
        })
        .collect()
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

    let mut roots = scan_roots.to_vec();
    roots.sort();
    let mut visited: Vec<&PathBuf> = Vec::new();
    for root in &roots {
        if visited.iter().any(|parent| root.starts_with(parent)) || !root.is_dir() {
            continue;
        }
        visited.push(root);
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
    files_by_size.retain(|size, files| *size > 0 && files.len() > 1);
    let total_candidates: usize = files_by_size.values().map(Vec::len).sum();
    let hashed_count = AtomicUsize::new(0);
    let skipped = AtomicUsize::new(0);
    let linked = AtomicUsize::new(0);
    let advance = |count: usize| {
        let Some(callback) = &progress else { return };
        let prev = hashed_count.fetch_add(count, Ordering::Relaxed);
        let done = prev + count;
        if done * 1000 / total_candidates > prev * 1000 / total_candidates {
            callback(ScanProgress {
                fraction: done as f32 / total_candidates as f32,
                status: crate::gettext!("Hashing files: {} / {}...", done, total_candidates),
            });
        }
    };

    let cross_volume = AtomicUsize::new(0);
    // Обрабатываем размеры независимо, не храним все хэши Assets до конца скана.
    let mut groups: Vec<_> = files_by_size
        .into_par_iter()
        .flat_map_iter(|(size, files)| {
            let count = files.len();
            // При частичном попадании в кэш нужны полные хэши всей группы.
            let prefilter = size >= 256 * 1024
                && count <= 64
                && !files.iter().any(|f| f.cached_hash(content_cache).is_some());
            let hashed = if prefilter {
                hash_large_files(files, &linked, &skipped)
            } else {
                files
                    .into_par_iter()
                    .filter_map(|file| {
                        let hash = file
                            .cached_hash(content_cache)
                            .map(str::to_owned)
                            .or_else(|| compute_file_hash(&file.path).ok());
                        if hash.is_none() {
                            skipped.fetch_add(1, Ordering::Relaxed);
                        }
                        advance(1);
                        Some((hash?, file.path))
                    })
                    .collect()
            };
            let mut by_hash = HashMap::new();
            for (hash, path) in hashed {
                by_hash.entry(hash).or_insert_with(Vec::new).push(path);
            }
            let mut result = Vec::new();
            for (content_hash, mut paths) in by_hash {
                if paths.len() < 2 {
                    continue;
                }
                paths.sort_unstable();
                if !prefilter {
                    let before = paths.len();
                    let mut handles = HashSet::new();
                    paths.retain(|path| match Handle::from_path(path) {
                        Ok(handle) => handles.insert(handle),
                        Err(_) => true,
                    });
                    linked.fetch_add(before - paths.len(), Ordering::Relaxed);
                }
                if paths.len() < 2 {
                    continue;
                }
                let mut volumes = HashMap::new();
                for path in paths {
                    volumes
                        .entry(volume_prefix(&path))
                        .or_insert_with(Vec::new)
                        .push(path);
                }
                for mut paths in volumes.into_values() {
                    if paths.len() == 1 {
                        cross_volume.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    result.push(DuplicateGeoGroup {
                        canonical_path: paths.remove(0),
                        duplicate_paths: paths,
                        file_size_bytes: size,
                        content_hash: content_hash.clone(),
                    });
                }
            }
            if prefilter {
                advance(count);
            }
            result
        })
        .collect();
    let skipped_unreadable = skipped.into_inner();
    let already_linked = linked.into_inner();
    let skipped_cross_volume = cross_volume.into_inner();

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
        let source = verified_file(&group.canonical_path, group);
        for dup_path in &group.duplicate_paths {
            let res = match &source {
                Ok(handle) => replace_with_hardlink(group, handle, dup_path),
                Err(err) => Err(io::Error::other(err.to_string())),
            };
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

// План может устареть, даже если длина и время изменения совпадают.
fn verified_file(path: &Path, group: &DuplicateGeoGroup) -> io::Result<Handle> {
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ | FILE_SHARE_DELETE: допускаем rename, запрещаем запись.
        options.share_mode(1 | 4);
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() != group.file_size_bytes {
        return Err(io::Error::other(format!(
            "File changed since scan: {}",
            path.display()
        )));
    }
    let handle = Handle::from_file(options.open(path)?)?;
    if sha256_reader(handle.as_file())? != group.content_hash {
        return Err(io::Error::other(format!(
            "File changed since scan: {}",
            path.display()
        )));
    }
    Ok(handle)
}

/// Заменяет `duplicate` жёсткой ссылкой на `canonical`.
///
/// Сначала ссылка создаётся под временным именем в каталоге дубликата, и только
/// после этого атомарно переименовывается поверх оригинала. Если создание
/// ссылки не удалось, исходный файл остаётся на месте.
fn replace_with_hardlink(
    group: &DuplicateGeoGroup,
    source: &Handle,
    duplicate: &Path,
) -> io::Result<HardlinkOutcome> {
    let canonical = &group.canonical_path;
    if Handle::from_path(duplicate)? == *source {
        return Ok(HardlinkOutcome::AlreadyLinked);
    }
    let target = verified_file(duplicate, group)?;

    if !same_windows_volume(canonical, duplicate) {
        return Err(io::Error::other(crate::gettext!(
            "files are located on different volumes"
        )));
    }

    let parent = duplicate.parent().ok_or_else(|| {
        io::Error::other(crate::gettext!("duplicate path has no parent directory"))
    })?;

    let temp_path = temporary_link_path(parent, duplicate);
    fs::hard_link(canonical, &temp_path)?;
    let replace = || -> io::Result<()> {
        if Handle::from_path(&temp_path)? != *source || Handle::from_path(duplicate)? != target {
            return Err(io::Error::other("File changed during verification"));
        }
        #[cfg(windows)]
        let original = target.as_file().metadata()?.permissions();
        #[cfg(windows)]
        if original.readonly() {
            let mut writable = original.clone();
            writable.set_readonly(false);
            fs::set_permissions(duplicate, writable)?;
        }
        let result = fs::rename(&temp_path, duplicate);
        #[cfg(windows)]
        if result.is_err() && original.readonly() {
            let _ = fs::set_permissions(duplicate, original);
        }
        result
    };
    if let Err(err) = replace() {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    Ok(HardlinkOutcome::Linked)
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
            if len == 0 {
                continue;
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
    volume_prefix(a) == volume_prefix(b)
}

fn volume_prefix(path: &Path) -> Option<String> {
    match path.components().next() {
        Some(Component::Prefix(p)) => Some(normalize_prefix(p.kind())),
        _ => None,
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
    #[ignore = "synthetic I/O benchmark, writes 128 MiB"]
    fn benchmark_distinct_large_prefixes() {
        use std::time::Instant;
        let dir = tempdir().unwrap();
        let paths: Vec<_> = (0..64)
            .map(|i| {
                let path = dir.path().join(i.to_string());
                write_geo(&path, &vec![i; 2 * 1024 * 1024]);
                path
            })
            .collect();
        let roots = [dir.path().to_owned()];
        let _ = plan_geo_hardlinks(&roots, None).unwrap();
        for _ in 0..3 {
            let start = Instant::now();
            paths.par_iter().for_each(|path| {
                std::hint::black_box(compute_file_hash(path).unwrap());
            });
            let full = start.elapsed();
            let start = Instant::now();
            let plan = plan_geo_hardlinks(&roots, None).unwrap();
            let filtered = start.elapsed();
            assert_eq!(plan.scanned_files, 64);
            assert_eq!(plan.skipped_unreadable, 0);
            assert!(plan.groups.is_empty());
            eprintln!("full SHA-256: {full:?}, filtered scan: {filtered:?}");
        }
    }

    #[test]
    fn stale_plan_preserves_changed_files() {
        for change_source in [true, false] {
            let dir = tempdir().unwrap();
            let (a, b, mut data) = create_duplicate_pair(dir.path());
            let plan = plan_geo_hardlinks(&[dir.path().to_owned()], None).unwrap();
            data[100] ^= 1;
            let changed = if change_source { &a } else { &b };
            fs::write(changed, &data).unwrap();
            let report = apply_geo_hardlinks(&plan);
            assert_eq!(report.failed_count, 1);
            assert!(!same_file::is_same_file(&a, &b).unwrap());
            assert_eq!(fs::read(changed).unwrap(), data);
        }
    }

    #[test]
    fn large_files_require_full_match_and_support_partial_cache() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let a = root.join("a");
        let b = root.join("nested/b");
        let mut data = vec![42; 512 * 1024];
        write_geo(&a, &data);
        write_geo(&b, &data);
        fs::hard_link(&a, root.join("alias")).unwrap();
        data[500000] ^= 1;
        write_geo(&root.join("same_prefix"), &data);
        data[0] ^= 1;
        write_geo(&root.join("different_prefix"), &data);
        let mut cache = FileContentCache::default();
        cache.insert_current(&a, compute_file_hash(&a).unwrap());
        for cache in [None, Some(&cache)] {
            let plan =
                plan_geo_hardlinks_with_cache(&[root.to_owned(), root.join("nested")], None, cache)
                    .unwrap();
            assert_eq!(plan.scanned_files, 5);
            assert_eq!(plan.total_duplicates(), 1);
            assert_eq!(plan.already_linked, 1);
            assert_eq!(plan.skipped_unreadable, 0);
            assert_eq!(plan.groups[0].duplicate_paths, vec![b.clone()]);
            assert_eq!(plan.groups[0].content_hash, compute_file_hash(&a).unwrap());
        }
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
