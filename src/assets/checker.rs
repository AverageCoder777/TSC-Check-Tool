use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::iter::*;
use zip::ZipArchive;

use crate::assets::{
    analysis_cache::*, fuzzy::*, reference::*, replacement::asset_key,
    resolver::resolve_asset_path, scanner::*, types::classify_route_asset_type,
};
use crate::common::domain::*;
use crate::common::serz::{SerzNode, SerzReader};
use crate::common::translit::*;

type ArchiveNames = std::sync::Arc<HashSet<String>>;
pub type ApCache = HashMap<PathBuf, Vec<ArchiveNames>>;
pub(super) type ZipCache = HashMap<PathBuf, ZipArchive<fs::File>>;

pub struct FileAnalysis {
    from_cache: bool,
    file: RouteFile,
    stamp: Option<FileStamp>,
    uses: Vec<(String, u32, AssetKind)>,
    error: Option<String>,
}

/// Сравнивает имя SERZ-узла с эталоном через `-`, считая `::` эквивалентным `-` (без аллокаций).
fn name_matches_dash(name: &str, expected_dash: &str) -> bool {
    let mut name_parts = name.split("::").flat_map(|p| p.split('-'));
    let mut exp_parts = expected_dash.split('-');
    loop {
        match (name_parts.next(), exp_parts.next()) {
            (Some(a), Some(b)) if a == b => continue,
            (None, None) => return true,
            _ => return false,
        }
    }
}

fn analyze_route_file_with_stamp(
    route_file: &RouteFile,
    stamp: Option<FileStamp>,
    zip_cache: &mut ZipCache,
) -> FileAnalysis {
    let is_binary = route_file
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("bin"));

    let bytes = match route_file {
        RouteFile::Path(file_path) => match fs::read(file_path) {
            Ok(data) => data,
            Err(error) => {
                return FileAnalysis {
                    from_cache: false,
                    file: route_file.clone(),
                    stamp,
                    uses: Vec::new(),
                    error: Some(crate::gettext!(
                        "{}: failed to read file: {}",
                        file_path.display(),
                        error
                    )),
                };
            }
        },
        RouteFile::Archive { archive, name, .. } => {
            match read_archive_member_bytes(archive, name, zip_cache) {
                Ok(data) => data,
                Err(error) => {
                    return FileAnalysis {
                        from_cache: false,
                        file: route_file.clone(),
                        stamp,
                        uses: Vec::new(),
                        error: Some(error),
                    };
                }
            }
        }
    };

    if is_binary && !may_contain_asset_reference_bytes(&bytes) {
        return FileAnalysis {
            from_cache: false,
            file: route_file.clone(),
            stamp,
            uses: Vec::new(),
            error: None,
        };
    }
    if is_binary {
        let mut reader = SerzReader::new(&bytes);
        let node = match reader.parse() {
            Ok(node) => node,
            Err(error) => {
                return FileAnalysis {
                    from_cache: false,
                    file: route_file.clone(),
                    stamp,
                    uses: Vec::new(),
                    error: Some(format!("{}: {error}", route_file.display())),
                };
            }
        };
        return FileAnalysis {
            from_cache: false,
            file: route_file.clone(),
            stamp,
            uses: extract_asset_references_from_serz(&node),
            error: None,
        };
    }

    let xml_text = crate::routes::decode_xml_bytes(&bytes);
    let references = extract_asset_references_with_locations(&xml_text);

    FileAnalysis {
        from_cache: false,
        file: route_file.clone(),
        stamp,
        uses: count_asset_uses(references),
        error: None,
    }
}

/// Обходит дерево `SerzNode` напрямую и извлекает ссылки на ассеты,
/// без промежуточной сериализации в XML. Результат идентичен
/// `extract_asset_references_with_locations`, но без аллокации большой строки.
pub(crate) fn extract_asset_references_from_serz(node: &SerzNode) -> Vec<(String, u32, AssetKind)> {
    let mut raw_refs: Vec<(String, AssetKind)> = Vec::new();
    let mut context: Option<AssetKind> = None;
    walk_serz_for_blueprints(node, &mut raw_refs, &mut context);
    count_asset_uses_iter(raw_refs)
}

/// Рекурсивный обход дерева SerzNode. Контекст (транспорт/декор/лофт)
/// определяется ближайшим родительским элементом.
fn walk_serz_for_blueprints(
    node: &SerzNode,
    refs: &mut Vec<(String, AssetKind)>,
    context: &mut Option<AssetKind>,
) {
    if let SerzNode::Element { name, children, .. } = node {
        let prev_context = *context;

        // Устанавливаем контекст при входе в соответствующий элемент.
        if name == "iRailVehicleBlueprint" {
            *context = Some(AssetKind::Vehicle);
        } else if name == "SceneryRenderBlueprint" {
            *context = Some(AssetKind::Scenery);
        } else if name == "RenderBlueprint" {
            *context = Some(AssetKind::Loft);
        }

        // Блок абсолютного блюпринта: извлекаем Provider/Product/BlueprintID.
        if name_matches_dash(name, "iBlueprintLibrary-cAbsoluteBlueprintID") {
            if let Some((provider, product, blueprint)) = extract_blueprint_ids(children) {
                let kind = context.unwrap_or(AssetKind::Other);
                if let Some(path) = asset_relative_path(&provider, &product, &blueprint) {
                    refs.push((path, kind));
                }
            }
        } else {
            // Запасной вариант: «голые» подряд идущие свойства
            // Provider → Product → BlueprintID без обёртки.
            check_bare_blueprint_children(children, refs, context.unwrap_or(AssetKind::Other));
        }

        for child in children {
            walk_serz_for_blueprints(child, refs, context);
        }

        *context = prev_context;
    }
}

/// Извлекает (Provider, Product, BlueprintID) из потомков элемента
/// `iBlueprintLibrary-cAbsoluteBlueprintID`, повторяя логику из
/// `serz::replace_blueprint_references` / `collect_from_absolute_blueprint_id`.
fn extract_blueprint_ids(children: &[SerzNode]) -> Option<(String, String, String)> {
    let mut provider: Option<String> = None;
    let mut product: Option<String> = None;
    let mut blueprint: Option<String> = None;

    for child in children {
        match child {
            // BlueprintSetID → iBlueprintLibrary-cBlueprintSetID с Provider/Product.
            SerzNode::Element {
                name,
                children: bs_children,
                ..
            } if name == "BlueprintSetID" => {
                for bs_child in bs_children {
                    if let SerzNode::Element {
                        name: ibs_name,
                        children: ibs_children,
                        ..
                    } = bs_child
                        && name_matches_dash(ibs_name, "iBlueprintLibrary-cBlueprintSetID")
                    {
                        for prop in ibs_children {
                            if let SerzNode::Property { name, value, .. } = prop {
                                if provider.is_none() && name == "Provider" {
                                    provider = Some(value.trim().to_owned());
                                }
                                if product.is_none() && name == "Product" {
                                    product = Some(value.trim().to_owned());
                                }
                            }
                        }
                    }
                }
            }
            // BlueprintID как прямое свойство текущего блока.
            SerzNode::Property { name, value, .. }
                if blueprint.is_none() && name == "BlueprintID" =>
            {
                blueprint = Some(value.trim().to_owned());
            }
            _ => {}
        }
    }

    let (provider, product, blueprint) = (provider?, product?, blueprint?);
    if provider.is_empty() || product.is_empty() || blueprint.is_empty() {
        return None;
    }
    Some((provider, product, blueprint))
}

/// Проверяет прямых потомков элемента на последовательность
/// Provider → Product → BlueprintID (без обёртки iBlueprintLibrary-cAbsoluteBlueprintID).
fn check_bare_blueprint_children(
    children: &[SerzNode],
    refs: &mut Vec<(String, AssetKind)>,
    kind: AssetKind,
) {
    let mut i = 0;
    while i + 2 < children.len() {
        if let (
            SerzNode::Property {
                name: n1,
                value: v1,
                ..
            },
            SerzNode::Property {
                name: n2,
                value: v2,
                ..
            },
            SerzNode::Property {
                name: n3,
                value: v3,
                ..
            },
        ) = (&children[i], &children[i + 1], &children[i + 2])
            && n1 == "Provider"
            && n2 == "Product"
            && n3 == "BlueprintID"
        {
            let provider = v1.trim().to_owned();
            let product = v2.trim().to_owned();
            let blueprint = v3.trim().to_owned();
            if !provider.is_empty()
                && !product.is_empty()
                && let Some(path) = asset_relative_path(&provider, &product, &blueprint)
            {
                refs.push((path, kind));
            }
            i += 3;
            continue;
        }
        i += 1;
    }
}

/// Считает вхождения пар (путь, тип), сохраняя порядок первого появления.
fn count_asset_uses_iter(
    refs: impl IntoIterator<Item = (String, AssetKind)>,
) -> Vec<(String, u32, AssetKind)> {
    let mut counts = indexmap::IndexMap::new();
    for (path, kind) in refs {
        *counts.entry((path, kind)).or_insert(0u32) += 1;
    }
    counts
        .into_iter()
        .map(|((path, kind), count)| (path, count, kind))
        .collect()
}

/// Считает, сколько раз каждый ассет встречается в файле.
///
/// Порядок первого появления сохраняется: по нему собирается список
/// использований в инвентаре. Вместе с ассетом запоминается, что он из себя
/// представляет: объект маршрута или файл состава.
pub fn count_asset_uses(references: Vec<AssetReference>) -> Vec<(String, u32, AssetKind)> {
    count_asset_uses_iter(references.into_iter().map(|r| (r.path, r.kind)))
}

#[cfg(test)]
pub fn may_contain_asset_reference(file_path: &Path) -> bool {
    fs::read(file_path).map_or(true, |bytes| may_contain_asset_reference_bytes(&bytes))
}

pub(crate) fn check_route<F>(
    route_path: &Path,
    assets_path: &Path,
    ignore_scenarios: bool,
    max_concurrent_serz: usize,
    report_progress: F,
) -> Result<CheckResult, String>
where
    F: Fn(&str) + Sync,
{
    report_progress(&crate::gettext!("Scanning route files..."));
    let collected_route_files = collect_route_files(route_path, ignore_scenarios)?;
    let mut route_files: Vec<RouteFile> = collected_route_files
        .into_iter()
        .map(RouteFile::Path)
        .collect();
    let outside: HashSet<String> = route_files
        .iter()
        .filter_map(|file| file.route_name(route_path).map(|name| name.to_lowercase()))
        .collect();
    for member in collect_archive_members(route_path, ignore_scenarios)? {
        if let Some(name) = member.route_name(route_path)
            && outside.contains(&name.to_lowercase())
        {
            continue;
        }
        route_files.push(member);
    }
    let mut structure_issues = validate_route_structure(route_path, assets_path, &route_files);
    let is_tracks_bin = |route_file: &RouteFile| {
        route_file
            .route_name(route_path)
            .is_some_and(|name| name.eq_ignore_ascii_case("Networks/Tracks.bin"))
    };
    route_files.sort_by_key(|a| !is_tracks_bin(a));
    let all_files = route_files;
    let normal_binary_count = all_files
        .iter()
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("bin"))
        })
        .count();
    let worker_count = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(2)
        .min(max_concurrent_serz.max(1))
        .min(normal_binary_count.max(1));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_count)
        .build()
        .map_err(|error| crate::gettext!("Failed to create file check pool: {}", error))?;
    let mut cache = AnalysisCache::load(route_path);
    let total_files = all_files.len();
    let processed = AtomicUsize::new(0);

    if total_files > 0 {
        report_progress(&crate::gettext!(
            "Analyzing files. 1 out of {0}; threads: {1}",
            total_files,
            worker_count
        ));
    }

    let analyses: Vec<FileAnalysis> = pool.install(|| {
        all_files
            .par_iter()
            .map_init(ZipCache::new, |zip_cache, route_file| {
                let done = processed.fetch_add(1, Ordering::Relaxed) + 1;
                if done.is_multiple_of(32) || done == total_files {
                    report_progress(&crate::gettext!(
                        "Analyzing files. {0} out of {1}; threads: {2}",
                        done,
                        total_files,
                        worker_count
                    ));
                }

                let name = route_file.route_name(route_path);
                let stamp = route_file.stamp();
                if let (Some(name), Some(stamp)) = (&name, stamp)
                    && let Some(cached) = cache.get(name, stamp)
                {
                    return FileAnalysis {
                        from_cache: true,
                        file: route_file.clone(),
                        stamp: Some(stamp),
                        uses: cached.uses.clone(),
                        error: None,
                    };
                }
                analyze_route_file_with_stamp(route_file, stamp, zip_cache)
            })
            .collect()
    });

    let mut asset_uses: HashMap<String, Vec<AssetUse>> = HashMap::new();
    // Написание пути, как оно встретилось в маршруте: ключ в asset_uses приведён
    // к нижнему регистру, потому что игра регистр не различает.
    let mut asset_names: HashMap<String, String> = HashMap::new();
    let mut conversion_errors = Vec::new();

    let mut dirty = false;
    for analysis in analyses {
        if !analysis.from_cache
            && analysis.error.is_none()
            && let Some(name) = analysis.file.route_name(route_path)
            && let Some(stamp) = analysis.stamp
        {
            dirty = true;
            cache.put(
                name,
                CachedFile {
                    stamp,
                    uses: analysis.uses.clone(),
                },
            );
        }
        let tile = route_tile_label(route_path, &analysis.file);
        let tile_search = tile.to_lowercase();
        let source_file_search = analysis.file.display().to_lowercase();
        for (asset, count, kind) in analysis.uses {
            if kind.is_vehicle() {
                continue;
            }
            let key = asset_key(&asset);
            asset_names
                .entry(key.clone())
                .or_insert_with(|| asset.clone());
            asset_uses.entry(key).or_default().push(AssetUse {
                source_file: analysis.file.clone(),
                tile: tile.clone(),
                tile_kind: analysis.file.tile_kind(),
                kind,
                count,
                tile_search: tile_search.clone(),
                source_file_search: source_file_search.clone(),
            });
        }
        if let Some(error) = analysis.error {
            conversion_errors.push(format!(
                "{} — {error}",
                analysis
                    .file
                    .route_name(route_path)
                    .unwrap_or_else(|| analysis.file.display())
            ));
        }
    }
    conversion_errors.sort();

    // Удаляем из кэша файлы, которых в маршруте больше нет, и сохраняем кэш.
    let current_files: HashMap<String, ()> = all_files
        .iter()
        .filter_map(|path| path.route_name(route_path))
        .map(|name| (name, ()))
        .collect();
    let removed = cache.retain(&current_files);
    if (dirty || removed)
        && let Err(error) = cache.save(route_path)
    {
        structure_issues.push(crate::gettext!("Failed to save check cache: {}", error));
    }

    report_progress(&crate::gettext!(
        "Unique links: {0}. Searching for .ap archives...",
        asset_uses.len(),
    ));
    let absent: HashSet<&str> = pool.install(|| {
        asset_uses
            .par_iter()
            .filter_map(|(path, _)| {
                (!assets_path.join(path.replace('/', "\\")).is_file()).then_some(path.as_str())
            })
            .collect()
    });
    let product_dirs: HashSet<PathBuf> = absent
        .iter()
        .filter_map(|relative_asset| {
            let mut parts = relative_asset.split('/');
            let (Some(provider), Some(product), Some(_)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return None;
            };
            Some(assets_path.join(provider).join(product))
        })
        .collect();

    let (ap_cache, archive_errors) = scan_product_ap_archives(&product_dirs, &pool)?;
    structure_issues.extend(archive_errors);

    let route_properties_warnings = match super::preload::read_pairs(route_path) {
        Ok(pairs) => {
            let declared: HashSet<_> = pairs
                .into_iter()
                .map(|(p, x)| (p.to_lowercase(), x.to_lowercase()))
                .collect();
            let mut missing = std::collections::BTreeMap::new();
            for asset in asset_names.values() {
                let mut parts = asset.split(['/', '\\']);
                let (Some(provider), Some(product), Some(_)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                let pair = (provider.trim().to_owned(), product.trim().to_owned());
                let key = (pair.0.to_lowercase(), pair.1.to_lowercase());
                if !key.0.is_empty()
                    && !key.1.is_empty()
                    && !(key.0 == "kuju" && key.1 == "railsimulatorcore")
                    && !declared.contains(&key)
                {
                    missing
                        .entry(key)
                        .and_modify(|old: &mut (String, String)| {
                            if pair < *old {
                                *old = pair.clone();
                            }
                        })
                        .or_insert(pair);
                }
            }
            missing.into_values().collect()
        }
        Err(error) => {
            if !structure_issues.contains(&error) {
                structure_issues.push(error);
            }
            Vec::new()
        }
    };

    let unresolved: HashSet<String> = absent
        .into_iter()
        .filter(|path| !asset_exists_in_ap_cache(assets_path, path, &ap_cache))
        .map(str::to_owned)
        .collect();
    let (missing_assets, asset_inventory) = resolve_missing_and_corrupted(
        asset_uses,
        &asset_names,
        &unresolved,
        assets_path,
        &mut structure_issues,
    );

    Ok(CheckResult {
        checked_route: route_path.to_owned(),
        missing_assets,
        asset_inventory: asset_inventory.into(),
        conversion_errors,
        structure_issues,
        route_properties_warnings,
    })
}

/// Проверяет, есть ли RouteProperties.xml либо на диске, либо внутри
/// любого .ap-архива в папке маршрута.
fn route_properties_exists(route_path: &Path) -> bool {
    if route_path.join("RouteProperties.xml").is_file() {
        return true;
    }
    let Ok(entries) = fs::read_dir(route_path) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_ap_archive(&path) {
            continue;
        }
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        let Ok(archive) = ZipArchive::new(file) else {
            continue;
        };
        for raw_name in archive.file_names().flatten() {
            if raw_name.ends_with(['/', '\\']) {
                continue;
            }
            let base = raw_name.rsplit(['/', '\\']).next().unwrap_or_default();
            if base.eq_ignore_ascii_case("RouteProperties.xml") {
                return true;
            }
        }
    }
    false
}

/// Resolve the same loose override or archive member for scanning and editing.
pub(super) fn read_route_properties(route_path: &Path) -> Result<(RouteFile, Vec<u8>), String> {
    let path = route_path.join("RouteProperties.xml");
    match fs::read(&path) {
        Ok(bytes) => return Ok((RouteFile::Path(path), bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    let mut archives = fs::read_dir(route_path)
        .map_err(|e| e.to_string())?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    archives.sort();
    for archive in archives.into_iter().filter(|p| is_ap_archive(p)) {
        let file = fs::File::open(&archive).map_err(|e| e.to_string())?;
        let mut zip = ZipArchive::new(file).map_err(|e| e.to_string())?;
        let name = zip
            .file_names()
            .flatten()
            .find(|raw| raw.eq_ignore_ascii_case("RouteProperties.xml"))
            .map(|n| n.into_owned());
        if let Some(name) = name {
            let mut member = zip.by_name(&name).map_err(|e| e.to_string())?;
            if crate::routes::is_suspicious_archive_member(member.size(), member.compressed_size())
            {
                return Err("Unexpected RouteProperties.xml size".into());
            }
            let mut bytes = Vec::new();
            member.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            return Ok((
                RouteFile::Archive {
                    archive,
                    name,
                    stamp: None,
                },
                bytes,
            ));
        }
    }
    Err(crate::gettext!("RouteProperties.xml not found"))
}

pub(crate) fn validate_route_structure(
    route_path: &Path,
    assets_path: &Path,
    files: &[RouteFile],
) -> Vec<String> {
    let mut issues = Vec::new();
    if !route_properties_exists(route_path) {
        issues.push(crate::gettext!("RouteProperties.xml not found"));
    }
    if !assets_path.is_dir() {
        issues.push(crate::gettext!("Assets folder not found"));
    }
    if files.is_empty() {
        issues.push(crate::gettext!("no any .bin or .xml for check"));
    }
    if let Ok(directories) = unexpected_route_directories(route_path)
        && !directories.is_empty()
    {
        issues.push(crate::gettext!(
            "unexpected route folders: {}",
            directories.join(", ")
        ));
    }
    if let Ok(leftover) = leftover_temporary_work_directories(route_path)
        && !leftover.is_empty()
    {
        issues.push(crate::gettext!(
            "route folder still have temp program folders (can be deleted): {}",
            leftover.join(", ")
        ));
    }
    issues
}

struct ProductApScan {
    dir: PathBuf,
    files: Vec<ArchiveNames>,
    errors: Vec<String>,
}

pub(crate) fn scan_product_ap_archives(
    product_dirs: &HashSet<PathBuf>,
    pool: &rayon::ThreadPool,
) -> Result<(ApCache, Vec<String>), String> {
    let scans: Vec<ProductApScan> = pool.install(|| {
        product_dirs
            .par_iter()
            .map(|dir| scan_single_product_dir(dir))
            .collect::<Result<Vec<_>, _>>()
    })?;

    let mut ap_cache = HashMap::with_capacity(scans.len());
    let mut archive_errors = Vec::new();
    for scan in scans {
        ap_cache.insert(scan.dir, scan.files);
        archive_errors.extend(scan.errors);
    }
    archive_errors.sort();
    archive_errors.dedup();

    Ok((ap_cache, archive_errors))
}

fn scan_single_product_dir(product_dir: &Path) -> Result<ProductApScan, String> {
    let mut files = Vec::new();
    let mut errors = Vec::new();

    let entries = match fs::read_dir(product_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ProductApScan {
                dir: product_dir.to_path_buf(),
                files,
                errors,
            });
        }
        Err(error) => {
            return Err(crate::gettext!(
                "Failed to read {}: {}",
                product_dir.display(),
                error
            ));
        }
    };

    for archive_path in entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_ap_archive(path))
    {
        if crate::common::archive::is_academy_marker(&archive_path) {
            continue;
        }
        match read_ap_archive_files(&archive_path) {
            Ok(names) => files.push(names),
            Err(error) => errors.push(error),
        }
    }

    Ok(ProductApScan {
        dir: product_dir.to_path_buf(),
        files,
        errors,
    })
}

fn is_ap_archive(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("ap"))
}

fn read_ap_archive_files(archive_path: &Path) -> Result<ArchiveNames, String> {
    use std::sync::{LazyLock, Mutex};
    type Index = HashMap<PathBuf, (std::time::SystemTime, u64, ArchiveNames)>;
    static INDEX: LazyLock<Mutex<Index>> = LazyLock::new(Default::default);
    let stamp = fs::metadata(archive_path)
        .ok()
        .and_then(|m| Some((m.modified().ok()?, m.len())));
    if let Some(stamp) = stamp
        && let Ok(cache) = INDEX.lock()
        && let Some((mtime, len, names)) = cache.get(archive_path)
        && (*mtime, *len) == stamp
    {
        return Ok(names.clone());
    }
    let mut files = HashSet::new();
    let archive_file = fs::File::open(archive_path).map_err(|error| {
        crate::gettext!(
            "Failed to open archive {}: {}",
            archive_path.display(),
            error
        )
    })?;
    let archive = ZipArchive::new(archive_file).map_err(|error| {
        crate::gettext!(
            "Failed to read archive {}: {}",
            archive_path.display(),
            error
        )
    })?;

    for name in archive.file_names().flatten() {
        files.insert(name.replace('/', "\\").trim().to_lowercase());
    }
    let names = ArchiveNames::new(files);
    if let Some((mtime, len)) = stamp
        && let Ok(mut cache) = INDEX.lock()
    {
        if cache.len() >= 128 {
            cache.clear();
        }
        cache.insert(archive_path.to_owned(), (mtime, len, names.clone()));
    }
    Ok(names)
}

fn asset_exists_in_ap_cache(assets_path: &Path, relative_asset: &str, ap_cache: &ApCache) -> bool {
    let parts: Vec<&str> = relative_asset.split('/').collect();
    if parts.len() < 3 {
        return false;
    }
    let product_dir = assets_path.join(parts[0]).join(parts[1]);
    let Some(archives) = ap_cache.get(&product_dir) else {
        return false;
    };

    let contains = |key: &str| archives.iter().any(|files| files.contains(key));
    let inner_path = parts[2..].join("\\").to_lowercase();
    let product_path = parts[1..].join("\\").to_lowercase();
    let full_path = relative_asset.replace('/', "\\").to_lowercase();

    if contains(&inner_path) || contains(&product_path) || contains(&full_path) {
        return true;
    }
    has_broken_character(relative_asset)
        && [inner_path, product_path, full_path].iter().any(|base| {
            contains(&replace_broken_characters(base, "ss"))
                || contains(&replace_broken_characters(base, "ß"))
        })
}

pub(crate) fn resolve_missing_and_corrupted(
    asset_uses: HashMap<String, Vec<AssetUse>>,
    asset_names: &HashMap<String, String>,
    unresolved: &HashSet<String>,
    assets_path: &Path,
    structure_issues: &mut Vec<String>,
) -> (Vec<MissingAsset>, Vec<ReferencedAsset>) {
    let mut asset_inventory = Vec::with_capacity(asset_uses.len());
    let mut missing_assets = Vec::new();

    for (relative_asset, uses) in asset_uses {
        let display_path = asset_names
            .get(&relative_asset)
            .cloned()
            .unwrap_or_else(|| relative_asset.clone());
        let mut is_missing = unresolved.contains(&relative_asset);
        let mut suggested_repair = None;
        if is_missing {
            match resolve_asset_path(assets_path, &relative_asset) {
                Ok(Some(_)) => is_missing = false,
                Err(error) => structure_issues.push(error),
                Ok(None) if has_corrupted_or_nonascii(&relative_asset) => {
                    if let Some((_, repair)) = fuzzy_resolve_disk_path(assets_path, &relative_asset)
                    {
                        suggested_repair = Some(repair);
                        is_missing = false;
                    }
                }
                Ok(None) => {}
            }
        }
        let is_corrupted = suggested_repair.is_some();
        if is_missing || is_corrupted {
            missing_assets.push(MissingAsset {
                path: display_path.clone(),
                uses: uses.clone(),
                suggested_repair,
                is_corrupted_link: is_corrupted,
                asset_type: classify_route_asset_type(&display_path, &uses),
            });
        }
        let path_search = display_path.to_lowercase();
        asset_inventory.push(ReferencedAsset {
            usage_count: uses.iter().map(|u| u.count as usize).sum(),
            path: display_path,
            uses,
            missing: is_missing,
            path_search,
        });
    }

    missing_assets.sort_by(|left, right| left.path.cmp(&right.path));
    asset_inventory.sort_by(|left, right| left.path.cmp(&right.path));
    (missing_assets, asset_inventory)
}

fn may_contain_asset_reference_bytes(bytes: &[u8]) -> bool {
    let marker = BLUEPRINT_ID_MARKER.as_bytes();
    marker.is_empty() || memchr::memmem::find(bytes, marker).is_some()
}

pub(super) fn read_archive_member_bytes(
    archive_path: &Path,
    member_name: &str,
    zip_cache: &mut ZipCache,
) -> Result<Vec<u8>, String> {
    let zip = match zip_cache.entry(archive_path.to_path_buf()) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::hash_map::Entry::Vacant(entry) => {
            let file = fs::File::open(archive_path).map_err(|error| {
                crate::gettext!(
                    "Failed to open archive {}: {}",
                    archive_path.display(),
                    error
                )
            })?;
            let archive = ZipArchive::new(file).map_err(|error| {
                crate::gettext!(
                    "Failed to read archive {}: {}",
                    archive_path.display(),
                    error
                )
            })?;
            entry.insert(archive)
        }
    };

    // collect_archive_members сохраняет точное имя записи из архива, поэтому by_name работает за O(1).
    let mut member = zip.by_name(member_name).map_err(|error| {
        crate::gettext!(
            "Cannot find {} in {}: {}",
            member_name,
            archive_path.display(),
            error
        )
    })?;

    if crate::routes::is_suspicious_archive_member(member.size(), member.compressed_size()) {
        return Err(format!("Unexpected archive member size: {member_name}"));
    }
    let mut bytes = Vec::with_capacity(member.size().min(64 * 1024 * 1024) as usize);
    member.read_to_end(&mut bytes).map_err(|error| {
        crate::gettext!(
            "Failed to read {} from {}: {}",
            member_name,
            archive_path.display(),
            error
        )
    })?;
    Ok(bytes)
}
