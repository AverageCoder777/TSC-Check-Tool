use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, Model, ModelExt, ModelRc, SharedString, VecModel, Weak};

use crate::MissingAssetsWindow;
use crate::app::app_controller::{CheckerApp, LogLevel};
use crate::assets::RouteAssetType;
use crate::assets::ap_picker_controller::ApPickerState;
use crate::assets::inventory_ui::{asset_directory, existing_directory_upwards};
use crate::common::domain::{RouteFile, TileKind};
use crate::scenarios::blueprint::ap_archive_entries;

pub struct MissingAssetsController {
    pub window: MissingAssetsWindow,
    pub weak: Weak<MissingAssetsWindow>,
    pub app: Arc<Mutex<CheckerApp>>,
    pub clipboard: Arc<Mutex<Option<arboard::Clipboard>>>,
}

impl MissingAssetsController {
    pub fn new(app: Arc<Mutex<CheckerApp>>) -> Self {
        let window = MissingAssetsWindow::new().unwrap();
        let weak = window.as_weak();
        let clipboard = Arc::new(Mutex::new(arboard::Clipboard::new().ok()));
        Self {
            window,
            weak,
            app,
            clipboard,
        }
    }

    fn refresh_missing_view(app: &CheckerApp, mw: &MissingAssetsWindow, query: &str) {
        let Some(result) = app.result.as_ref() else {
            return;
        };
        let rows: Vec<_> = result
            .missing_assets
            .iter()
            .map(|m| {
                let path = m.path.as_str();
                let cut = path.rfind(['/', '\\']).map_or(0, |i| i + 1);
                let safe = crate::assets::is_safe_for_global_replacement(path, &m.uses);
                crate::MissingRow {
                    path: path.into(),
                    search_key: path.to_lowercase().into(),
                    directory: path[..cut].into(),
                    file: path[cut..].into(),
                    uses: m.uses.len() as i32,
                    repair: m.suggested_repair.as_deref().unwrap_or_default().into(),
                    corrupted: m.is_corrupted_link,
                    kind: RouteAssetType::label(m.asset_type).into(),
                    replaceable: safe,
                    deletable: safe
                        && matches!(m.asset_type, RouteAssetType::Scenery | RouteAssetType::Loft),
                }
            })
            .collect();
        mw.set_can_repair_all(rows.iter().any(|r| !r.repair.is_empty()));
        mw.set_all_missing(ModelRc::new(VecModel::from(rows)));
        mw.set_selected_asset(-1);
        Self::filter_missing(mw, query);
    }

    fn filter_missing(mw: &MissingAssetsWindow, query: &str) {
        let selected = selected_asset_path(mw, mw.get_selected_asset());
        let q = query.trim().to_lowercase();
        let all = mw.get_all_missing();
        let filtered = if q.is_empty() {
            all
        } else {
            ModelRc::new(all.filter(move |row| row.search_key.contains(&q)))
        };
        let selected = selected.and_then(|path| filtered.iter().position(|row| row.path == path));
        mw.set_missing_assets(filtered);
        mw.set_selected_asset(selected.map_or(-1, |i| i as i32));
        if selected.is_none() {
            mw.set_active_tile_list(ModelRc::default());
            mw.set_active_tile_asset("".into());
        }
    }

    pub fn bind(&self) {
        self.bind_clipboard_and_close();
        self.bind_repairs();
        self.bind_inspect_tiles();
        self.bind_replace_missing();
        self.bind_delete_from_route();
        self.bind_search();
    }

    fn bind_clipboard_and_close(&self) {
        {
            let clipboard = self.clipboard.clone();
            self.window.on_copy_to_clipboard(move |text| {
                set_clipboard_text(&clipboard, text.to_string());
            });
        }
        {
            let clipboard = self.clipboard.clone();
            let app = self.app.clone();
            self.window.on_copy_all_to_clipboard(move || {
                let text = {
                    let Ok(app) = app.lock() else { return };
                    match &app.result {
                        Some(result) => result
                            .missing_assets
                            .iter()
                            .map(|m| m.path.as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                        None => String::new(),
                    }
                };
                set_clipboard_text(&clipboard, text);
            });
        }
        {
            let handle = self.weak.clone();
            self.window.on_close_missing(move || {
                if let Some(mw) = handle.upgrade() {
                    let _ = mw.hide();
                }
            });
        }
    }

    fn bind_repairs(&self) {
        {
            let app = self.app.clone();
            let handle = self.weak.clone();
            self.window.on_repair_corrupted(move |idx| {
                let Some(mw) = handle.upgrade() else { return };
                let Some(selected_path) = selected_asset_path(&mw, idx) else {
                    return;
                };
                let Ok(mut app) = app.lock() else { return };
                let Some(missing) = app.result.as_ref().and_then(|r| {
                    r.missing_assets
                        .iter()
                        .find(|m| m.path.eq_ignore_ascii_case(&selected_path))
                        .cloned()
                }) else {
                    return;
                };
                if let Some(repair) = missing.suggested_repair.clone() {
                    let clean_repair = repair.trim_start_matches(['/', '\\']).replace('/', "\\");
                    let replacement = app.clean_rw_path().join("Assets").join(&clean_repair);
                    let corrupted = missing.path.clone();
                    app.start_asset_replacement(
                        missing,
                        replacement,
                        false,
                        repair,
                        BTreeMap::new(),
                    );
                    app.log_event(
                        crate::gettext!("Path corrected: {0} -> {1}.", corrupted, clean_repair),
                        LogLevel::Info,
                    );
                    crate::schedule_ui_sync();
                }
            });
        }
        {
            let app = self.app.clone();
            self.window.on_repair_all_corrupted(move || {
                let Ok(mut app) = app.lock() else { return };
                let assets_path = app.clean_rw_path().join("Assets");
                let queue: VecDeque<_> = match app.result.as_ref() {
                    Some(res) => res
                        .missing_assets
                        .iter()
                        .filter_map(|missing| {
                            let repair = missing.suggested_repair.as_ref()?;
                            if repair.trim().is_empty() {
                                return None;
                            }
                            let clean = repair.trim_start_matches(['/', '\\']).replace('/', "\\");
                            let replacement = assets_path.join(clean);
                            Some((missing.clone(), replacement, repair.clone()))
                        })
                        .collect(),
                    None => VecDeque::new(),
                };
                let repairable_count = queue.len();
                if repairable_count == 0 {
                    return;
                }
                app.asset_replacement_queue = queue;
                app.missing_assets_shown = false;
                app.log_event(
                    crate::ngettext!(
                        "Mass path correction: fixed {0} object.",
                        "Mass path correction: fixed {0} objects.",
                        repairable_count,
                        repairable_count
                    ),
                    LogLevel::Info,
                );
                app.start_next_asset_replacement();
            });
        }
    }

    fn bind_inspect_tiles(&self) {
        let app = self.app.clone();
        let handle = self.weak.clone();
        self.window.on_inspect_tiles(move |idx| {
            let Some(mw) = handle.upgrade() else { return };
            let Some(selected_path) = selected_asset_path(&mw, idx) else {
                return;
            };
            let (asset, tiles) = app
                .lock()
                .ok()
                .and_then(|app| {
                    let missing = app
                        .result
                        .as_ref()?
                        .missing_assets
                        .iter()
                        .find(|m| m.path.eq_ignore_ascii_case(&selected_path))?;
                    let mut counts: BTreeMap<&str, (TileKind, usize, String)> = BTreeMap::new();
                    for usage in &missing.uses {
                        let file_path = match &usage.source_file {
                            RouteFile::Path(path) => path.to_string_lossy().into_owned(),
                            RouteFile::Archive { name, .. } => name.clone(),
                        };
                        counts
                            .entry(usage.tile.as_str())
                            .and_modify(|e| e.1 += 1)
                            .or_insert((usage.tile_kind, 1, file_path));
                    }
                    let tiles: Vec<crate::TileEntry> = counts
                        .into_iter()
                        .map(|(tile, (kind, count, file_path))| {
                            let badge = tile_kind_badge(kind);
                            crate::TileEntry {
                                label: format!("{badge} {tile} ({count})").into(),
                                file_path: file_path.into(),
                            }
                        })
                        .collect();
                    Some((missing.path.clone(), tiles))
                })
                .unwrap_or_default();
            mw.set_active_tile_asset(asset.into());
            mw.set_active_tile_list(ModelRc::new(VecModel::from(tiles)));
        });
    }

    fn bind_replace_missing(&self) {
        let app = self.app.clone();
        let handle = self.weak.clone();
        self.window.on_replace_missing(move |idx| {
            let Some(mw) = handle.upgrade() else { return };
            let Some(selected_path) = selected_asset_path(&mw, idx) else {
                return;
            };
            let (missing, rw_path, result_revision) = {
                let Ok(app) = app.lock() else { return };
                let Some(missing) = app.result.as_ref().and_then(|r| {
                    r.missing_assets
                        .iter()
                        .find(|m| m.path.eq_ignore_ascii_case(&selected_path))
                        .cloned()
                }) else {
                    return;
                };
                (missing, app.clean_rw_path(), app.result_revision)
            };
            if !crate::assets::is_safe_for_global_replacement(&missing.path, &missing.uses) {
                if let Ok(mut app) = app.lock() {
                    app.log_event(
                        crate::gettext!("The replacement of track infrastructure is blocked to prevent damage to the route."),
                        LogLevel::Warning,
                    );
                    crate::schedule_ui_sync();
                }
                return;
            }
            let assets_path = rw_path.join("Assets");
            let start_dir = existing_directory_upwards(&asset_directory(&assets_path, &missing.path))
                .unwrap_or_else(|| assets_path.clone());
            let Some(replacement) = rfd::FileDialog::new()
                .set_title(crate::gettext!("Select BIN of new object or open AP archive with it"))
                .add_filter(crate::gettext!("RW Assets (*.bin, *.ap)"), &["bin", "ap"])
                .add_filter(crate::gettext!("RW Blueprint (*.bin)"), &["bin"])
                .add_filter(crate::gettext!("AP Archive (*.ap)"), &["ap"])
                .set_directory(&start_dir)
                .pick_file()
            else {
                return;
            };

            let is_ap = replacement
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("ap"));
            if is_ap {
                let entries:Vec<_> = ap_archive_entries(&replacement).into_iter().filter(|name|name.to_ascii_lowercase().ends_with(".bin")).collect();
                let archive_name = replacement
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                crate::AP_PICKER_CONTROLLER.with(|cell| {
                    let borrowed = cell.borrow();
                    let Some(pc) = borrowed.as_ref() else { return };
                    if let Ok(mut st) = pc.state.lock() {
                        *st = Some(ApPickerState {
                            result_revision,
                            archive_path: replacement.clone(),
                            missing: missing.clone(),
                            search_keys: entries.iter().map(|e| e.to_lowercase()).collect(),
                        });
                    }
                    if let Some(pw) = pc.weak.upgrade() {
                        pw.set_archive_name(archive_name.into());
                        let all: Vec<SharedString> = entries.into_iter().map(Into::into).collect();
                        let model = ModelRc::new(VecModel::from(all));
                        pw.set_entries(model.clone());
                        pw.set_filtered_entries(model);
                        pw.set_search_query("".into());
                        pw.set_selected_index(-1);
                        pw.set_extracting(false);
                        let _ = pw.show();
                    }
                });
            } else if let Ok(mut app) = app.lock() {
                let replacement_relative = replacement
                    .strip_prefix(&assets_path)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| {
                        replacement
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    });
                app.start_asset_replacement(
                    missing,
                    replacement,
                    false,
                    replacement_relative,
                    BTreeMap::new(),
                );
            }
        });
    }

    fn bind_delete_from_route(&self) {
        let app = self.app.clone();
        let handle = self.weak.clone();
        self.window.on_delete_from_route(move |idx| {
            let Some(mw) = handle.upgrade() else { return };
            let Some(selected_path) = selected_asset_path(&mw, idx) else {
                return;
            };

            let (route_path, asset_type, uses) = {
                let Ok(app) = app.lock() else { return };
                let Some(result) = app.result.as_ref() else {
                    return;
                };
                let Some(missing) = result
                    .missing_assets
                    .iter()
                    .find(|m| m.path.eq_ignore_ascii_case(&selected_path))
                else {
                    return;
                };
                let route_path = app
                    .selected_route
                    .and_then(|i| app.routes.get(i))
                    .map(|r| r.path.clone())
                    .unwrap_or_default();
                (route_path, missing.asset_type, missing.uses.clone())
            };
            if route_path.as_os_str().is_empty()
                || !matches!(asset_type, RouteAssetType::Scenery | RouteAssetType::Loft)
            {
                return;
            }

            let confirmed = rfd::MessageDialog::new()
                .set_title(crate::gettext!("Object deletion"))
                .set_description(crate::gettext!("Delete object from route:\n{}", selected_path))
                .set_buttons(rfd::MessageButtons::OkCancel)
                .show();
            if confirmed != rfd::MessageDialogResult::Ok {
                return;
            }

            let outcome = match asset_type {
                RouteAssetType::Scenery => {
                    crate::assets::delete_scenery_asset(&route_path, &selected_path, &uses)
                }
                RouteAssetType::Loft => {
                    crate::assets::delete_loft_asset(&route_path, &selected_path, &uses)
                }
                _ => return,
            };

            match outcome {
                Ok((files, occurrences, untouched)) => {
                    if let Ok(mut app) = app.lock() {
                        if let Some(result) = app.result.as_mut() {
                            result
                                .missing_assets
                                .retain(|m| !m.path.eq_ignore_ascii_case(&selected_path));
                        }
                        app.log_event(
                            crate::gettext!("Object {0} deleted (tiles: {1}, uses: {2}).", selected_path, files, occurrences),
                            LogLevel::Info,
                        );
                        if !untouched.is_empty() {
                            app.log_event(
                                crate::gettext!(
                                    "Warning: it was not possible to delete occurrences of the object {0} in the following tiles: {1}",
                                    selected_path,
                                    untouched.join(", ")
                                ),
                                LogLevel::Warning,
                            );
                        }
                        crate::schedule_ui_sync();

                        let query = mw.get_missing_search_query().to_string();
                        Self::refresh_missing_view(&app, &mw, &query);
                        mw.set_selected_asset(-1);
                    }
                }
                Err(error) => {
                    if let Ok(mut app) = app.lock() {
                        app.log_event(error, LogLevel::Error);
                        crate::schedule_ui_sync();
                    }
                }
            }
        });
    }

    fn bind_search(&self) {
        let handle = self.weak.clone();
        self.window.on_search_changed(move |query| {
            if let Some(mw) = handle.upgrade() {
                Self::filter_missing(&mw, &query);
            }
        });
    }

    pub fn sync_missing_popup(&self, app: &mut CheckerApp) {
        if app.is_checking()
            || app
                .result
                .as_ref()
                .is_none_or(|r| r.missing_assets.is_empty())
            || app.missing_assets_shown
        {
            return;
        }
        let Some(mw) = self.weak.upgrade() else {
            return;
        };
        Self::refresh_missing_view(app, &mw, "");
        // Сброс поля поиска откладываем, чтобы не заблокировать мьютекс приложения.
        let weak = self.weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(mw) = weak.upgrade() {
                mw.set_missing_search_query("".into());
            }
        });
        let _ = mw.show();
        app.missing_assets_shown = true;
    }
}

fn selected_asset_path(mw: &MissingAssetsWindow, idx: i32) -> Option<String> {
    if idx < 0 {
        return None;
    }
    mw.get_missing_assets()
        .row_data(idx as usize)
        .map(|s| s.path.to_string())
        .filter(|s| !s.is_empty())
}

fn set_clipboard_text(clipboard: &Mutex<Option<arboard::Clipboard>>, text: String) {
    if let Ok(mut lock) = clipboard.lock() {
        if lock.is_none() {
            *lock = arboard::Clipboard::new().ok();
        }
        if let Some(ctx) = lock.as_mut() {
            let _ = ctx.set_text(text);
        }
    }
}

fn tile_kind_badge(kind: TileKind) -> &'static str {
    match kind {
        TileKind::Scenery => "[Scenery]",
        TileKind::Loft => "[Loft]",
        TileKind::Road => "[Road]",
        TileKind::Track => "[Track]",
        TileKind::TracksMaster => "[Tracks.bin]",
        TileKind::LoftsMaster => "[Lofts.bin]",
        TileKind::RoadsMaster => "[Roads.bin]",
        TileKind::RouteProps => "[Properties]",
    }
}
