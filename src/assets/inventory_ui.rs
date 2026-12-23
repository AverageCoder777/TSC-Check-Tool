use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use slint::{ModelRc, SharedString, StandardListViewItem, VecModel};

use crate::common::domain::{ReferencedAsset, TileKind};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum InventorySortColumn {
    #[default]
    Path,
    Usage,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct InventorySort {
    pub(crate) column: InventorySortColumn,
    pub(crate) descending: bool,
}

pub fn has_suspicious_chars(value: &str) -> bool {
    !value.is_ascii()
}

pub(crate) fn asset_directory(assets_path: &Path, asset_path: &str) -> PathBuf {
    let normalized: Cow<'_, str> = if asset_path.contains('/') {
        Cow::Owned(asset_path.replace('/', "\\"))
    } else {
        Cow::Borrowed(asset_path)
    };
    match Path::new(normalized.as_ref()).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => assets_path.join(parent),
        _ => assets_path.to_path_buf(),
    }
}

pub(crate) fn existing_directory_upwards(path: &Path) -> Option<PathBuf> {
    path.ancestors().find(|p| p.is_dir()).map(Path::to_path_buf)
}

pub fn filtered_inventory(
    assets: &[ReferencedAsset],
    query: &str,
    sort: InventorySort,
    show_missing: bool,
    umlaut_filter: bool,
) -> Vec<usize> {
    let search = query.trim().to_lowercase();
    // checker publishes assets in path order. Filtering preserves this order.
    let mut indices: Vec<_> = assets
        .iter()
        .enumerate()
        .filter(|(_, asset)| matches_filters(asset, show_missing, umlaut_filter, &search))
        .map(|(i, _)| i)
        .collect();
    match sort.column {
        InventorySortColumn::Path if sort.descending => indices.reverse(),
        InventorySortColumn::Path => {}
        InventorySortColumn::Usage => indices.sort_by_key(|&i| {
            let count = assets[i].usage_count;
            if sort.descending {
                usize::MAX - count
            } else {
                count
            }
        }),
    }
    indices
}

pub fn inventory_row(asset: &ReferencedAsset) -> ModelRc<StandardListViewItem> {
    let mut tiles = String::new();
    format_tiles(asset, &mut BTreeMap::new(), &mut tiles);
    ModelRc::new(VecModel::from(vec![
        list_item(asset.path.as_str().into()),
        list_item(asset.usage_count.to_string().into()),
        list_item(tiles.into()),
    ]))
}

fn matches_filters(
    asset: &ReferencedAsset,
    show_missing: bool,
    umlaut_filter: bool,
    search: &str,
) -> bool {
    if show_missing && !asset.missing {
        return false;
    }
    if umlaut_filter {
        let suspicious = has_suspicious_chars(&asset.path)
            || asset.uses.iter().any(|u| {
                has_suspicious_chars(&u.tile) || has_suspicious_chars(&u.source_file_search)
            });
        if !suspicious {
            return false;
        }
    }
    if !search.is_empty() {
        let matches = asset.path_search.contains(search)
            || asset
                .uses
                .iter()
                .any(|u| u.tile_search.contains(search) || u.source_file_search.contains(search));
        if !matches {
            return false;
        }
    }
    true
}

pub fn can_delete_asset(asset: &ReferencedAsset) -> bool {
    !asset.uses.is_empty()
        && asset.uses.iter().all(|u| {
            matches!(
                u.tile_kind,
                TileKind::Scenery | TileKind::Loft | TileKind::Road
            )
        })
}

fn format_tiles<'a>(
    asset: &'a ReferencedAsset,
    by_tile: &mut BTreeMap<&'a str, usize>,
    out: &mut String,
) {
    by_tile.clear();
    for u in &asset.uses {
        *by_tile.entry(u.tile.as_str()).or_insert(0) += u.count as usize;
    }

    out.clear();
    for (i, (&tile, &count)) in by_tile.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let clean_tile = tile.trim_start_matches("тайл ");
        let _ = write!(out, "{clean_tile} ({count})");
    }
}

fn list_item(text: SharedString) -> StandardListViewItem {
    let mut item = StandardListViewItem::default();
    item.text = text;
    item
}
