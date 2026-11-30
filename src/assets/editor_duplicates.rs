//! Поиск дублирующихся DisplayName в списках редактора TSC по RouteProperties.xml,
//! .bin-файлам на диске и .ap-архивам подключённых продуктов.

use rayon::prelude::*;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use walkdir::WalkDir;
use zip::ZipArchive;

use crate::common::serz::{SerzNode, SerzReader};
use crate::common::translit::decode_xml_text;
use crate::routes::{decode_xml_bytes, is_suspicious_archive_member};

static PRELOAD_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<RBlueprintSetPreLoad\b[^>]*>(.*?)</RBlueprintSetPreLoad\s*>")
        .expect("valid regex")
});

static BLUEPRINT_SET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)<Provider\b[^>]*>([^<]*)</Provider\s*>.*?<Product\b[^>]*>([^<]*)</Product\s*>",
    )
    .expect("valid regex")
});

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BlueprintSetId {
    pub provider: String,
    pub product: String,
}

#[derive(Clone, Debug)]
pub struct EditorBlueprintRecord {
    pub provider: String,
    pub product: String,
    pub blueprint_path: String, // относительный путь внутри Provider\Product (с .bin)
    pub blueprint_type: String, // например, cSceneryBlueprint
    pub category: String,       // например, eTrees, eTrackInfrastructure
    pub display_name: String,   // имя для выбранного языка (или фолбэк)
    pub is_loose_on_disk: bool, // true — .bin лежит на диске, можно открыть в VS Code
    pub disk_path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct DuplicateNameGroup {
    pub display_name: String,
    pub entries: Vec<EditorBlueprintRecord>,
}

#[derive(Clone, Debug, Default)]
pub struct EditorDuplicatesScan {
    pub records: Vec<EditorBlueprintRecord>,
    pub scanned_sets: usize,
    pub total_blueprints: usize,
}

/// Удаляет `Assets\<Provider>\<Product>\Blueprints.pak`, чтобы TSC пересобрал кэш после правки .bin.
/// Возвращает `Ok(true)`, если файл существовал и был удалён.
pub fn delete_blueprints_pak(
    rw_path: &Path,
    provider: &str,
    product: &str,
) -> Result<bool, String> {
    let pak_path = rw_path
        .join("Assets")
        .join(provider)
        .join(product)
        .join("Blueprints.pak");
    match fs::remove_file(&pak_path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("Failed to delete {}: {err}", pak_path.display())),
    }
}

/// Читает `RouteProperties.xml` маршрута (с диска или из `.ap`) и извлекает `<RBlueprintSetPreLoad>`.
pub fn read_route_preloaded_sets(route_path: &Path) -> Result<Vec<BlueprintSetId>, String> {
    let xml = read_route_properties_xml(route_path)?;
    Ok(parse_preloaded_sets(&xml))
}

fn read_route_properties_xml(route_path: &Path) -> Result<String, String> {
    let disk_path = route_path.join("RouteProperties.xml");
    match fs::read(&disk_path) {
        Ok(bytes) => return Ok(decode_xml_bytes(&bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("Failed to read {}: {error}", disk_path.display()));
        }
    }

    let entries = fs::read_dir(route_path)
        .map_err(|error| format!("Failed to read {}: {error}", route_path.display()))?;
    for entry in entries.flatten() {
        let archive_path = entry.path();
        if !archive_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ap"))
        {
            continue;
        }
        let Ok(file) = fs::File::open(&archive_path) else {
            continue;
        };
        let Ok(mut archive) = ZipArchive::new(file) else {
            continue;
        };
        let target_name = archive
            .file_names()
            .filter_map(Result::ok)
            .find(|raw| {
                !raw.ends_with(['/', '\\'])
                    && raw
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or_default()
                        .eq_ignore_ascii_case("RouteProperties.xml")
            })
            .map(std::borrow::Cow::into_owned);

        if let Some(member_name) = target_name
            && let Ok(mut member) = archive.by_name(&member_name)
            && member.is_file()
            && !is_suspicious_archive_member(member.size(), member.compressed_size())
        {
            let mut bytes = Vec::new();
            if member.read_to_end(&mut bytes).is_ok() {
                return Ok(decode_xml_bytes(&bytes));
            }
        }
    }

    Err(format!(
        "RouteProperties.xml not found in {}",
        route_path.display()
    ))
}

fn parse_preloaded_sets(xml: &str) -> Vec<BlueprintSetId> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();

    for block in PRELOAD_BLOCK_RE.captures_iter(xml) {
        let Some(inner) = block.get(1).map(|m| m.as_str()) else {
            continue;
        };
        for cap in BLUEPRINT_SET_RE.captures_iter(inner) {
            let provider = decode_xml_text(cap.get(1).map_or("", |m| m.as_str()))
                .trim()
                .to_owned();
            let product = decode_xml_text(cap.get(2).map_or("", |m| m.as_str()))
                .trim()
                .to_owned();
            if provider.is_empty() || product.is_empty() {
                continue;
            }
            let key = (provider.to_lowercase(), product.to_lowercase());
            if seen.insert(key) {
                result.push(BlueprintSetId { provider, product });
            }
        }
    }

    result
}

fn is_not_preload(entry: &walkdir::DirEntry) -> bool {
    !entry
        .file_name()
        .to_str()
        .is_some_and(|n| n.eq_ignore_ascii_case("preload"))
}

fn is_under_preload(rel_path: &str) -> bool {
    rel_path
        .split(['/', '\\'])
        .any(|part| part.eq_ignore_ascii_case("preload"))
}

/// Сканирует все `.bin` (на диске и в `.ap`) всех подключённых в маршруте продуктов.
pub fn scan_route_editor_blueprints(
    rw_path: &Path,
    route_path: &Path,
    preferred_lang: &str,
) -> Result<EditorDuplicatesScan, String> {
    let sets = read_route_preloaded_sets(route_path)?;
    let assets_root = rw_path.join("Assets");

    let per_set: Vec<Option<(usize, Vec<EditorBlueprintRecord>)>> = sets
        .into_par_iter()
        .map(|set| scan_product_dir(&assets_root, &set, preferred_lang))
        .collect();

    let mut scan = EditorDuplicatesScan::default();
    for outcome in per_set.into_iter().flatten() {
        scan.scanned_sets += 1;
        scan.total_blueprints += outcome.0;
        scan.records.extend(outcome.1);
    }

    Ok(scan)
}

fn scan_product_dir(
    assets_root: &Path,
    set: &BlueprintSetId,
    preferred_lang: &str,
) -> Option<(usize, Vec<EditorBlueprintRecord>)> {
    let product_dir = assets_root.join(&set.provider).join(&set.product);
    if !product_dir.is_dir() {
        return None;
    }

    // 1. Собираем все .bin на диске (они имеют приоритет над .ap)
    let mut disk_bins: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_rel_lower: HashSet<String> = HashSet::new();

    for entry in WalkDir::new(&product_dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(is_not_preload)
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("bin"))
        {
            continue;
        }
        let Ok(rel) = path.strip_prefix(&product_dir) else {
            continue;
        };
        let rel_win = rel.to_string_lossy().replace('/', "\\");
        let key = rel_win.to_lowercase();
        if seen_rel_lower.insert(key) {
            disk_bins.push((rel_win, path.to_path_buf()));
        }
    }

    let mut total_bins = disk_bins.len();

    let mut records: Vec<EditorBlueprintRecord> = disk_bins
        .into_par_iter()
        .filter_map(|(rel_win, full_path)| {
            let bytes = fs::read(&full_path).ok()?;
            parse_blueprint_bytes(&bytes, set, rel_win, full_path, true, preferred_lang)
        })
        .collect();

    // 2. Добираем .bin из .ap-архивов в корне продукта (пропуская перекрытые диском)
    let Ok(dir_entries) = fs::read_dir(&product_dir) else {
        return Some((total_bins, records));
    };

    for entry in dir_entries.flatten() {
        let ap_path = entry.path();
        if !ap_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ap"))
            || !ap_path.is_file()
        {
            continue;
        }
        let Ok(file) = fs::File::open(&ap_path) else {
            continue;
        };
        let Ok(mut archive) = ZipArchive::new(file) else {
            continue;
        };

        let bin_members: Vec<(String, String)> = archive
            .file_names()
            .filter_map(Result::ok)
            .filter(|raw| {
                !raw.ends_with(['/', '\\'])
                    && Path::new(raw.as_ref())
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("bin"))
                    && !is_under_preload(raw.as_ref())
            })
            .filter_map(|raw| {
                let rel_win = raw.replace('/', "\\");
                let key = rel_win.to_lowercase();
                if seen_rel_lower.insert(key) {
                    Some((raw.into_owned(), rel_win))
                } else {
                    None
                }
            })
            .collect();

        total_bins += bin_members.len();

        let mut raw_payloads: Vec<(String, Vec<u8>)> = Vec::with_capacity(bin_members.len());
        for (raw_name, rel_win) in bin_members {
            let Ok(mut member) = archive.by_name(&raw_name) else {
                continue;
            };
            if !member.is_file()
                || is_suspicious_archive_member(member.size(), member.compressed_size())
            {
                continue;
            }
            let mut bytes = Vec::with_capacity(member.size().min(1024 * 1024) as usize);
            if member.read_to_end(&mut bytes).is_ok() && bytes.starts_with(b"SERZ") {
                raw_payloads.push((rel_win, bytes));
            }
        }

        let ap_records: Vec<EditorBlueprintRecord> = raw_payloads
            .into_par_iter()
            .filter_map(|(rel_win, bytes)| {
                let disk_path = product_dir.join(&rel_win);
                parse_blueprint_bytes(&bytes, set, rel_win, disk_path, false, preferred_lang)
            })
            .collect();
        records.extend(ap_records);
    }

    Some((total_bins, records))
}

fn parse_blueprint_bytes(
    bytes: &[u8],
    set: &BlueprintSetId,
    blueprint_path: String,
    disk_path: PathBuf,
    is_loose_on_disk: bool,
    preferred_lang: &str,
) -> Option<EditorBlueprintRecord> {
    if !bytes.starts_with(b"SERZ") {
        return None;
    }
    let mut reader = SerzReader::new(bytes);
    let root = reader.parse().ok()?;
    let (blueprint_type, category, display_name) = extract_browse_metadata(&root, preferred_lang)?;

    Some(EditorBlueprintRecord {
        provider: set.provider.clone(),
        product: set.product.clone(),
        blueprint_path,
        blueprint_type,
        category,
        display_name,
        is_loose_on_disk,
        disk_path,
    })
}

/// Извлекает `(blueprint_type, category, display_name)` из AST `cBlueprintLoader`.
fn extract_browse_metadata(
    root: &SerzNode,
    preferred_lang: &str,
) -> Option<(String, String, String)> {
    let blueprint_container = find_child_element(root, "Blueprint")?;
    let bp_node = first_child_element(blueprint_container)?;
    let bp_type = element_name(bp_node)?.to_owned();

    let browse_wrapper = find_child_element(bp_node, "BrowseInformation")?;
    let browse_info = first_child_element(browse_wrapper)?;

    let category = find_property_value(browse_info, "Category")
        .unwrap_or_default()
        .trim()
        .to_owned();
    if category.eq_ignore_ascii_case("eExcludeFromBrowserList") {
        return None;
    }

    let display_name = find_child_element(browse_info, "DisplayName")
        .and_then(first_child_element)
        .and_then(|loc_node| extract_localized_string(loc_node, preferred_lang))?;

    Some((bp_type, category, display_name))
}

fn extract_localized_string(loc_node: &SerzNode, preferred_lang: &str) -> Option<String> {
    let SerzNode::Element { children, .. } = loc_node else {
        return None;
    };
    let mut english = None;
    let mut fallback = None;

    for child in children {
        let SerzNode::Property { name, value, .. } = child else {
            continue;
        };
        if name.eq_ignore_ascii_case("Key") {
            continue;
        }
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        if name.eq_ignore_ascii_case(preferred_lang) {
            return Some(trimmed.to_owned());
        }
        if english.is_none() && name.eq_ignore_ascii_case("English") {
            english = Some(trimmed.to_owned());
        }
        if fallback.is_none() {
            fallback = Some(trimmed.to_owned());
        }
    }

    english.or(fallback)
}

/// Группирует записи и возвращает только конфликтующие дубли (`entries.len() > 1`).
pub fn group_duplicates(
    records: &[EditorBlueprintRecord],
    scenery_only: bool,
    per_category: bool,
) -> Vec<DuplicateNameGroup> {
    let mut map: HashMap<(String, String), (String, Vec<EditorBlueprintRecord>)> = HashMap::new();

    for rec in records {
        if scenery_only && !rec.blueprint_type.eq_ignore_ascii_case("cSceneryBlueprint") {
            continue;
        }
        let name_key = rec.display_name.to_lowercase();
        let cat_key = if per_category {
            rec.category.to_lowercase()
        } else {
            String::new()
        };
        let entry = map
            .entry((name_key, cat_key))
            .or_insert_with(|| (rec.display_name.clone(), Vec::new()));
        entry.1.push(rec.clone());
    }

    let mut groups: Vec<DuplicateNameGroup> = map
        .into_values()
        .filter(|(_, entries)| entries.len() > 1)
        .map(|(display_name, mut entries)| {
            entries.sort_by(|a, b| {
                a.provider
                    .to_lowercase()
                    .cmp(&b.provider.to_lowercase())
                    .then_with(|| a.product.to_lowercase().cmp(&b.product.to_lowercase()))
                    .then_with(|| {
                        a.blueprint_path
                            .to_lowercase()
                            .cmp(&b.blueprint_path.to_lowercase())
                    })
            });
            DuplicateNameGroup {
                display_name,
                entries,
            }
        })
        .collect();

    groups.sort_by(|a, b| {
        b.entries.len().cmp(&a.entries.len()).then_with(|| {
            a.display_name
                .to_lowercase()
                .cmp(&b.display_name.to_lowercase())
        })
    });

    groups
}

fn element_name(node: &SerzNode) -> Option<&str> {
    match node {
        SerzNode::Element { name, .. } => Some(name.as_str()),
        _ => None,
    }
}

fn find_child_element<'a>(parent: &'a SerzNode, target: &str) -> Option<&'a SerzNode> {
    let SerzNode::Element { children, .. } = parent else {
        return None;
    };
    children
        .iter()
        .find(|child| matches!(child, SerzNode::Element { name, .. } if name.eq_ignore_ascii_case(target)))
}

fn first_child_element(parent: &SerzNode) -> Option<&SerzNode> {
    let SerzNode::Element { children, .. } = parent else {
        return None;
    };
    children
        .iter()
        .find(|child| matches!(child, SerzNode::Element { .. }))
}

fn find_property_value<'a>(parent: &'a SerzNode, target: &str) -> Option<&'a str> {
    let SerzNode::Element { children, .. } = parent else {
        return None;
    };
    children.iter().find_map(|child| match child {
        SerzNode::Property { name, value, .. } if name.eq_ignore_ascii_case(target) => {
            Some(value.as_str())
        }
        _ => None,
    })
}
