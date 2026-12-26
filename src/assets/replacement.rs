use super::*;
use crate::assets::reference::extract_asset_references_with_locations;
use crate::common::{
    domain::{AssetReplacementReport, AssetUse, RouteFile, TileKind},
    serz::{SerzNode, SerzPreamble, SerzReader, encode_binary_tree},
};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

pub fn is_safe_for_global_replacement(relative_path: &str, uses: &[AssetUse]) -> bool {
    !is_protected_network_asset(relative_path, uses)
}

pub fn delete_scenery_asset(
    route_path: &Path,
    asset_path: &str,
    uses: &[AssetUse],
) -> Result<(usize, usize, Vec<String>), String> {
    if uses.is_empty() {
        return Err(crate::gettext!(
            "No places of use were found for the object."
        ));
    }
    for usage in uses {
        if usage.tile_kind != TileKind::Scenery {
            return Err(crate::gettext!(
                "Deleting track infrastructure and route parameters is only available in the game editor."
            ));
        }
        if usage.source_file.is_protected_pathway() {
            return Err(crate::gettext!(
                "You can't change the track infrastructure parts through the program!"
            ));
        }
    }

    delete_asset_from_tiles(
        route_path,
        asset_path,
        uses,
        "Scenery",
        |root, provider, product, blueprint| {
            root.remove_c_dynamic_entities(provider, product, blueprint)
                + root.remove_loft_ribbons(provider, product, blueprint)
        },
    )
}

pub fn delete_loft_asset(
    route_path: &Path,
    asset_path: &str,
    uses: &[AssetUse],
) -> Result<(usize, usize, Vec<String>), String> {
    if uses.is_empty() {
        return Err(crate::gettext!(
            "No places of use were found for the object."
        ));
    }
    for usage in uses {
        if usage.source_file.is_protected_pathway() {
            return Err(crate::gettext!(
                "You can't change the track infrastructure parts through the program!"
            ));
        }
        if usage.tile_kind != TileKind::Loft && usage.tile_kind != TileKind::Road {
            return Err(crate::gettext!(
                "Deletion working only for Loft/Road tiles: {}",
                usage.source_file.display()
            ));
        }
    }

    delete_asset_from_tiles(
        route_path,
        asset_path,
        uses,
        "Loft/Road",
        |root, provider, product, blueprint| root.remove_loft_ribbons(provider, product, blueprint),
    )
}

fn delete_asset_from_tiles<F>(
    route_path: &Path,
    asset_path: &str,
    uses: &[AssetUse],
    tile_label: &str,
    mut remove_fn: F,
) -> Result<(usize, usize, Vec<String>), String>
where
    F: FnMut(&mut SerzNode, &str, &str, &str) -> usize,
{
    let (provider, product, blueprint) = asset_blueprint_ref(asset_path);
    let source_files =
        collect_and_validate_source_files(route_path, uses, &crate::gettext!("deletions"))?;

    let mut staged = Vec::new();
    let mut removed_instances = 0usize;
    let mut untouched = Vec::new();

    for source_file in source_files {
        let is_binary = source_file
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("bin"));
        if !is_binary {
            return Err(crate::gettext!(
                "Deletion working only for BIN-tiles {}: {}",
                tile_label,
                source_file.display()
            ));
        }

        let temp = create_temporary_work_directory(&source_work_parent(&source_file, route_path))?;
        let file_path = source_file.materialize(temp.path())?;
        let bytes = fs::read(&file_path).map_err(|error| {
            crate::gettext!(
                "Failed to read {} before deletion: {}",
                source_file.display(),
                error
            )
        })?;
        let mut reader = SerzReader::new(&bytes);
        let mut root = reader.parse().map_err(|error| {
            crate::gettext!(
                "Failed to read {} before deletion: {}",
                source_file.display(),
                error
            )
        })?;

        let count = remove_fn(&mut root, &provider, &product, &blueprint);
        if count == 0 {
            untouched.push(source_file.display().to_string());
            continue;
        }

        let (converted_path, _) = stage_modified_bin(
            &root,
            reader.preamble.as_ref(),
            &source_file,
            temp.path(),
            "deleted.bin",
            "Deletion aborted.",
        )?;
        removed_instances += count;
        staged.push((source_file, temp, converted_path));
    }

    if staged.is_empty() {
        return Err(crate::gettext!(
            "In tiles {} found no uses of {}. Update check and repeat.",
            tile_label,
            asset_path
        ));
    }

    let mut transaction = FileTransaction::new();
    let mut replaced_files = 0usize;
    for (source_file, _temp, converted_path) in staged {
        match install_route_file(route_path, &source_file, &converted_path) {
            Ok(backup) => {
                transaction.record_route(source_file.install_target(route_path), backup);
                replaced_files += 1;
            }
            Err(error) => {
                if let Err(rollback) = transaction.rollback() {
                    return Err(format!("{error}. Rollback failed: {rollback}"));
                }
                return Err(crate::gettext!(
                    "Deleted entries: {}; successful changed files: {}. Error in {}: {}.",
                    removed_instances,
                    replaced_files,
                    source_file.display(),
                    error
                ));
            }
        }
    }
    transaction.commit();
    Ok((replaced_files, removed_instances, untouched))
}

fn collect_and_validate_source_files(
    route_path: &Path,
    uses: &[AssetUse],
    action_genitive: &str,
) -> Result<HashSet<RouteFile>, String> {
    let canonical_route = route_path
        .canonicalize()
        .map_err(|error| crate::gettext!("Couldn't check the route folder: {}", error))?;
    let mut source_files = HashSet::with_capacity(uses.len());
    for usage in uses {
        let source = usage.source_file.clone();
        if source.route_name(route_path).is_none() {
            return Err(crate::gettext!(
                "File for {} located off the route: {}",
                action_genitive,
                source.display()
            ));
        }
        if let RouteFile::Path(path) = &source {
            let canonical_source = path.canonicalize().map_err(|error| {
                crate::gettext!("Failed to check route file {}: {}", source.display(), error)
            })?;
            if !canonical_source.starts_with(&canonical_route) || !canonical_source.is_file() {
                return Err(crate::gettext!(
                    "File for {} located off the route or unavailable: {}",
                    action_genitive,
                    source.display()
                ));
            }
        }
        if let RouteFile::Archive { archive, name, .. } = &source
            && (archive.parent() != Some(route_path)
                || Path::new(name)
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_))))
        {
            return Err(format!(
                "Invalid route archive member: {}",
                source.display()
            ));
        }
        source_files.insert(source);
    }
    Ok(source_files)
}

fn source_work_parent(source_file: &RouteFile, route_path: &Path) -> PathBuf {
    match source_file {
        RouteFile::Path(path) => path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| route_path.to_path_buf()),
        RouteFile::Archive { .. } => route_path.to_path_buf(),
    }
}

fn stage_modified_bin(
    root: &SerzNode,
    preamble: Option<&SerzPreamble>,
    source_file: &RouteFile,
    temp_dir: &Path,
    output_name: &str,
    abort_suffix: &str,
) -> Result<(PathBuf, usize), String> {
    let bytes = encode_binary_tree(root, preamble).map_err(|error| {
        crate::gettext!(
            "Failed to prepare changed BIN {}: {}",
            source_file.display(),
            error
        )
    })?;
    let mut validation_reader = SerzReader::new(&bytes);
    let decoded = validation_reader
        .parse()
        .map_err(|error| format!("{}: {error}. {abort_suffix}", source_file.display()))?;
    if &decoded != root || validation_reader.preamble.as_ref() != preamble {
        return Err(format!(
            "{}: SERZ data changed during serialization. {abort_suffix}",
            source_file.display()
        ));
    }
    let converted_path = temp_dir.join(output_name);
    fs::write(&converted_path, &bytes).map_err(|error| {
        crate::gettext!(
            "Failed to prepare changed BIN {}: {}",
            source_file.display(),
            error
        )
    })?;
    Ok((converted_path, bytes.len()))
}

/// Разбирает путь ассета `Provider/Product/....xml` на provider, product и
/// нормализованный blueprint (с расширением .xml, обратными слешами).
fn asset_blueprint_ref(asset_path: &str) -> (String, String, String) {
    let mut parts = asset_path.split(['/', '\\']);
    let provider = parts.next().unwrap_or_default().to_string();
    let product = parts.next().unwrap_or_default().to_string();
    let mut blueprint_path = PathBuf::new();
    for part in parts {
        blueprint_path.push(part);
    }
    let blueprint = blueprint_path
        .with_extension("xml")
        .to_string_lossy()
        .replace('/', "\\");
    (provider, product, blueprint)
}

/// Ключ ассета в списке: игра не различает регистр, поэтому пути, отличающиеся
/// только регистром, относятся к одному и тому же ассету.
pub fn asset_key(path: &str) -> String {
    path.to_lowercase()
}

/// Asset BINs must contain a complete SERZ blueprint, not just a plausible filename.
pub(super) fn blueprint_type(bytes: &[u8]) -> Result<String, String> {
    let root = SerzReader::new(bytes).parse()?;
    let invalid = || crate::gettext!("Expected a SERZ blueprint in the selected asset");
    let SerzNode::Element { name, children, .. } = &root else {
        return Err(invalid());
    };
    let blueprint = if name == "cBlueprintLoader" {
        let contents = children
            .iter()
            .find_map(|child| match child {
                SerzNode::Element { name, children, .. } if name == "Blueprint" => Some(children),
                _ => None,
            })
            .ok_or_else(invalid)?;
        match contents.as_slice() {
            [SerzNode::Element { name, .. }] => name,
            _ => return Err(invalid()),
        }
    } else {
        name
    };
    if !blueprint.ends_with("Blueprint") || blueprint == "Blueprint" {
        return Err(invalid());
    }
    Ok(blueprint.clone())
}

pub(super) fn encode_route_xml(original: &[u8], xml: &str) -> Vec<u8> {
    if original.starts_with(&[0xff, 0xfe]) || original.starts_with(&[0xfe, 0xff]) {
        let le = original[0] == 0xff;
        std::iter::once(0xfeff)
            .chain(xml.encode_utf16())
            .flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() })
            .collect()
    } else {
        let mut bytes = Vec::with_capacity(xml.len() + 3);
        if original.starts_with(b"\xef\xbb\xbf") {
            bytes.extend_from_slice(b"\xef\xbb\xbf");
        }
        bytes.extend_from_slice(xml.as_bytes());
        bytes
    }
}

/// Заменяет все вхождения отсутствующего ассета в файлах маршрута на выбранный `.bin`.
pub(crate) fn replace_missing_asset(
    route_path: &Path,
    assets_path: &Path,
    old_asset: &str,
    replacement_path: &Path,
    uses: &[AssetUse],
    progress: &ReplacementProgress,
) -> Result<AssetReplacementReport, String> {
    let replacement_path = replacement_path
        .canonicalize()
        .map_err(|error| crate::gettext!("Failed to check new asset: {}", error))?;
    let assets_root = assets_path
        .canonicalize()
        .map_err(|error| crate::gettext!("Failed to check Assets folder: {}", error))?;
    let replacement_relative = replacement_path
        .strip_prefix(&assets_root)
        .map_err(|_| crate::gettext!("New object must be inside Assets folder."))?;
    if !replacement_path.is_file()
        || !replacement_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("bin"))
    {
        return Err(crate::gettext!(
            "To replace, select an existing asset BIN file."
        ));
    }

    let bytes = fs::read(&replacement_path).map_err(|e| e.to_string())?;
    replace_with_blueprint(
        route_path,
        old_asset,
        replacement_relative,
        &bytes,
        uses,
        progress,
    )
}

fn strip_path_prefix_ignore_ascii_case<'a>(path: &'a str, segment: &str) -> Option<&'a str> {
    let bytes = path.as_bytes();
    let seg_bytes = segment.as_bytes();
    if bytes.len() > seg_bytes.len()
        && bytes[..seg_bytes.len()].eq_ignore_ascii_case(seg_bytes)
        && bytes[seg_bytes.len()] == b'/'
    {
        Some(&path[seg_bytes.len() + 1..])
    } else {
        None
    }
}

/// Keep archive blueprints in the product archive. A loose file would override
/// the user's selection in game, so reject this ambiguous case.
pub(crate) fn replace_from_archive(
    route_path: &Path,
    assets_path: &Path,
    old_asset: &str,
    archive: &Path,
    entry: &str,
    uses: &[AssetUse],
    progress: &ReplacementProgress,
) -> Result<AssetReplacementReport, String> {
    let assets = assets_path.canonicalize().map_err(|e| e.to_string())?;
    let archive = archive.canonicalize().map_err(|e| e.to_string())?;
    let relative = archive
        .strip_prefix(&assets)
        .map_err(|_| "Archive must be inside Assets")?;
    if relative.components().count() != 3
        || !archive
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("ap"))
        || !Path::new(entry)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("bin"))
        || Path::new(entry)
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err("Select a BIN in an Assets/Provider/Product archive".into());
    }
    let product_dir = relative.parent().ok_or("Missing product directory")?;
    let mut parts = product_dir.iter();
    let provider = parts
        .next()
        .and_then(|v| v.to_str())
        .ok_or("Invalid provider")?;
    let product = parts
        .next()
        .and_then(|v| v.to_str())
        .ok_or("Invalid product")?;
    let entry_path = entry.replace('\\', "/");
    let inner = strip_path_prefix_ignore_ascii_case(&entry_path, provider)
        .and_then(|rest| strip_path_prefix_ignore_ascii_case(rest, product))
        .or_else(|| strip_path_prefix_ignore_ascii_case(&entry_path, product))
        .unwrap_or(&entry_path);
    let rel = product_dir.join(inner);
    let virtual_path = assets.join(&rel);
    if virtual_path.try_exists().map_err(|e| e.to_string())? {
        return Err(crate::gettext!(
            "A loose file overrides this archive entry. Select the file directly: {}",
            virtual_path.display()
        ));
    }
    let bytes = super::checker::read_archive_member_bytes(
        &archive,
        entry,
        &mut super::checker::ZipCache::new(),
    )?;
    replace_with_blueprint(route_path, old_asset, &rel, &bytes, uses, progress)
}

fn replace_with_blueprint(
    route_path: &Path,
    old_asset: &str,
    replacement_relative: &Path,
    bytes: &[u8],
    uses: &[AssetUse],
    progress: &ReplacementProgress,
) -> Result<AssetReplacementReport, String> {
    let replacement_parts: Vec<String> = replacement_relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    if replacement_parts.len() < 3
        || replacement_parts
            .iter()
            .any(|component| component == "." || component == "..")
    {
        return Err(crate::gettext!(
            "Path of new object must have format Provider/Product/....bin."
        ));
    }
    let replacement_provider = replacement_parts[0].clone();
    let replacement_product = replacement_parts[1].clone();
    let mut replacement_blueprint = PathBuf::new();
    for component in &replacement_parts[2..] {
        replacement_blueprint.push(component);
    }
    let replacement_blueprint = replacement_blueprint
        .with_extension("xml")
        .to_string_lossy()
        .replace('/', "\\");
    let new_asset = replacement_relative.to_string_lossy().replace('\\', "/");
    if asset_key(old_asset) == asset_key(&new_asset) {
        return Err(crate::gettext!("Select a different replacement asset."));
    }
    if uses.is_empty() {
        return Err(crate::gettext!(
            "No usage locations were found for the missing asset."
        ));
    }

    let asset_type = classify_route_asset_type(old_asset, uses);
    if !is_safe_for_global_replacement(old_asset, uses) {
        return Err(crate::gettext!(
            "You can't change the track infrastructure parts through the program!"
        ));
    }
    let root_tag = blueprint_type(bytes)?;
    let tag = root_tag.as_str();

    match asset_type {
        RouteAssetType::Scenery => {
            if ![
                "cSceneryBlueprint",
                "cAnimSceneryBlueprint",
                "cTimeSceneryBlueprint",
                "cSimpleWaterBlueprint",
                "cPrecipitationBlueprint",
            ]
            .contains(&tag)
            {
                return Err(crate::gettext!(
                    "Type of selected asset mismatched with type of missing asset."
                ));
            }
        }
        RouteAssetType::Loft => {
            if ![
                "cLoftBlueprint",
                "cTrackSectionBlueprint",
                "cRoadSectionBlueprint",
            ]
            .contains(&tag)
            {
                return Err(crate::gettext!(
                    "Type of selected asset mismatched with type of missing asset."
                ));
            }
        }
        RouteAssetType::Road => {
            if tag != "cRoadSectionBlueprint" {
                return Err(crate::gettext!(
                    "Type of selected asset mismatched with type of missing asset."
                ));
            }
        }
        RouteAssetType::TrackRules => {
            return Err(crate::gettext!(
                "You can't change the track infrastructure parts through the program!"
            ));
        }
        _ => {}
    }

    let source_files =
        collect_and_validate_source_files(route_path, uses, &crate::gettext!("replacements"))?;

    let mut expected = std::collections::HashMap::new();
    for usage in uses {
        *expected.entry(&usage.source_file).or_insert(0usize) += usage.count as usize;
    }
    progress.update(ReplacementStage::Preparing, |p| {
        p.total = source_files.len();
        p.expected = expected.values().sum();
    });
    let old_key = asset_key(old_asset);

    let (old_provider, old_product, old_blueprint) = asset_blueprint_ref(old_asset);

    // Bound the number of decoded SERZ trees held at once. All writes still
    // happen serially, only after every file passed round-trip validation.
    use rayon::prelude::*;
    let files: Vec<_> = source_files.into_iter().collect();
    let chunk_size = files.len().div_ceil(2).max(1);
    let replacement_xml = [
        escape_xml_text(&replacement_provider),
        escape_xml_text(&replacement_product),
        escape_xml_text(&replacement_blueprint),
    ];
    let stage_batch = |files: &[RouteFile]| {
        let mut archives = super::checker::ZipCache::new();
        let mut staged = Vec::with_capacity(files.len());
        for source_file in files.iter().cloned() {
            let expected_count = expected[&source_file];
            let label = source_file.file_name();
            progress.update(ReplacementStage::Preparing, |p| p.file.clone_from(&label));
            let is_binary = source_file
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("bin"));
            if !is_binary
                && !source_file
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("xml"))
            {
                return Err(crate::gettext!(
                    "Unknown route file format: {}",
                    source_file.display()
                ));
            }

            let temp =
                create_temporary_work_directory(&source_work_parent(&source_file, route_path))?;
            let bytes = match &source_file {
                RouteFile::Path(path) => {
                    fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?
                }
                RouteFile::Archive { archive, name, .. } => {
                    super::checker::read_archive_member_bytes(archive, name, &mut archives)?
                }
            };
            if is_binary {
                let mut reader = SerzReader::new(&bytes);
                let mut root = reader.parse().map_err(|error| {
                    crate::gettext!(
                        "Failed to read {} before replace: {}",
                        source_file.display(),
                        error
                    )
                })?;
                let count = root.replace_blueprint_references(
                    &old_provider,
                    &old_product,
                    &old_blueprint,
                    &replacement_provider,
                    &replacement_product,
                    &replacement_blueprint,
                );
                if count == 0 || count != expected_count {
                    return Err(format!(
                        "Expected {expected_count} references, found {count} in {}. Refresh the route scan.",
                        source_file.display()
                    ));
                }
                let (converted_path, serialized_len) = stage_modified_bin(
                    &root,
                    reader.preamble.as_ref(),
                    &source_file,
                    temp.path(),
                    "replacement.bin",
                    "Replacement cancelled, original not modified.",
                )?;
                println!(
                    "[Replacement] Serialized {serialized_len} bytes for {}",
                    source_file.display()
                );
                staged.push((source_file, temp, converted_path));
            } else {
                let xml_path = temp.path().join("source.xml");
                let xml = replace_xml(&bytes, &old_key, &replacement_xml, expected_count)
                    .map_err(|e| format!("{}: {e}", source_file.display()))?;
                fs::write(&xml_path, xml).map_err(|e| e.to_string())?;
                staged.push((source_file, temp, xml_path));
            }
            progress.update(ReplacementStage::Preparing, |p| {
                p.file = label;
                p.prepared += 1;
                p.references += expected_count;
            });
        }

        Ok::<_, String>(staged)
    };
    let batches = files
        .par_chunks(chunk_size)
        .map(stage_batch)
        .collect::<Result<Vec<_>, _>>()?;
    let mut staged: Vec<_> = batches.into_iter().flatten().collect();
    let replaced_instances = expected.values().sum::<usize>();
    if staged.is_empty() {
        return Err(crate::gettext!(
            "No usage of {} found in the source code of the route. Update check and repeat.",
            old_asset
        ));
    }

    progress.update(ReplacementStage::Preload, |p| {
        p.file = "RouteProperties.xml".into()
    });
    let (properties, original) = super::checker::read_route_properties(route_path)?;
    let target = properties.install_target(route_path);
    // If the route properties themselves contain the replaced reference, merge
    // both edits and install the file exactly once.
    let pending = staged
        .iter()
        .position(|(source, _, _)| source.install_target(route_path) == target);
    let pending_bytes = pending
        .map(|idx| fs::read(&staged[idx].2))
        .transpose()
        .map_err(|e| e.to_string())?;
    let updated = super::preload::add(
        pending_bytes.as_deref().unwrap_or(&original),
        &replacement_provider,
        &replacement_product,
    )?;
    let preload_added = updated.is_some();
    let extra_properties = preload_added && pending.is_none();
    if let Some(bytes) = updated {
        if let Some(idx) = pending {
            fs::write(&staged[idx].2, bytes).map_err(|e| e.to_string())?;
            staged.swap(0, idx);
        } else {
            if let RouteFile::Path(path) = &properties {
                let root = route_path.canonicalize().map_err(|e| e.to_string())?;
                if !path
                    .canonicalize()
                    .map_err(|e| e.to_string())?
                    .starts_with(root)
                {
                    return Err("RouteProperties.xml is outside the route".into());
                }
            }
            let temp = create_temporary_work_directory(route_path)?;
            let file = temp.path().join("RouteProperties.xml");
            fs::write(&file, bytes).map_err(|e| e.to_string())?;
            staged.insert(0, (properties, temp, file));
        }
    }

    progress.update(ReplacementStage::Installing, |p| {
        p.file = staged[0].0.file_name()
    });
    let mut backups = Vec::new();
    let mut transaction = FileTransaction::new();
    let mut replaced_files = 0;
    for (source_file, _temp, converted_path) in staged {
        match install_route_file(route_path, &source_file, &converted_path) {
            Ok(backup) => {
                transaction.record_route(source_file.install_target(route_path), backup.clone());
                if let Some(backup_path) = backup {
                    backups.push(backup_path);
                }
                if !extra_properties || source_file.install_target(route_path) != target {
                    replaced_files += 1;
                }
                progress.update(ReplacementStage::Installing, |p| {
                    p.file = source_file.file_name();
                    p.installed = replaced_files;
                    p.backups = backups.len();
                });
            }
            Err(error) => {
                progress.update(ReplacementStage::RollingBack, |p| {
                    p.file = source_file.file_name()
                });
                if let Err(rollback) = transaction.rollback() {
                    return Err(format!("{error}. Rollback failed: {rollback}"));
                }
                return Err(crate::gettext!(
                    "Replacement cancelled. Changes rolled back. Error in {}: {}",
                    source_file.display(),
                    error
                ));
            }
        }
    }
    transaction.commit();
    progress.update(ReplacementStage::Complete, |p| p.file.clear());
    Ok(AssetReplacementReport {
        preload_added,
        replaced_files,
        replaced_instances,
        backups,
        replacement_asset: new_asset,
        log_file: None,
        log_error: None,
    })
}

fn replace_xml(
    bytes: &[u8],
    old_key: &str,
    replacement: &[String; 3],
    expected_count: usize,
) -> Result<Vec<u8>, String> {
    let xml = crate::routes::decode_xml_bytes(bytes);
    if encode_route_xml(bytes, &xml) != bytes {
        return Err("Invalid or unsupported XML encoding".into());
    }
    let references = extract_asset_references_with_locations(&xml);
    let mut edits: Vec<_> = references
        .into_iter()
        .filter(|reference| !reference.kind.is_vehicle() && asset_key(&reference.path) == old_key)
        .flat_map(|reference| {
            [
                (reference.provider_range, &replacement[0]),
                (reference.product_range, &replacement[1]),
                (reference.blueprint_range, &replacement[2]),
            ]
        })
        .collect();
    let instances = edits.len() / 3;
    if instances == 0 || instances != expected_count {
        return Err(format!(
            "Expected {expected_count} references, found {instances}. Refresh the route scan."
        ));
    }
    // References arrive in document order. Build the result once instead of
    // repeatedly shifting the remainder of a large tile.
    edits.sort_unstable_by_key(|(range, _)| range.start);
    let mut result = String::with_capacity(xml.len());
    let mut cursor = 0;
    for (range, value) in edits {
        if range.start < cursor {
            return Err("Overlapping XML references".to_owned());
        }
        result.push_str(&xml[cursor..range.start]);
        result.push_str(value);
        cursor = range.end;
    }
    result.push_str(&xml[cursor..]);
    let xml = encode_route_xml(bytes, &result);
    for event in xml::reader::EventReader::new(xml.as_slice()) {
        event.map_err(|e| e.to_string())?;
    }
    Ok(xml)
}
