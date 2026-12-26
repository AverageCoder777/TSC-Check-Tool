#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod app;
mod assets;
mod auditor;
mod common;
mod geo;
mod i18n;
mod routes;
mod scenarios;
mod texture;

slint::include_modules!();

use std::cell::RefCell;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use crate::assets::ap_picker_controller::ApPickerController;
use crate::assets::editor_duplicates_controller::EditorDuplicatesController;
use crate::assets::geo_hardlink_controller::GeoHardlinkController;
use crate::assets::inventory_controller::InventoryController;
use crate::assets::missing_assets_controller::MissingAssetsController;

static UI_WEAK: OnceLock<slint::Weak<MainWindow>> = OnceLock::new();
static UI_SYNC_PENDING: AtomicBool = AtomicBool::new(false);
static APP: OnceLock<Arc<Mutex<app::CheckerApp>>> = OnceLock::new();

thread_local! {
    static INVENTORY_CONTROLLER: RefCell<Option<InventoryController>> = const { RefCell::new(None) };
    static MISSING_ASSETS_CONTROLLER: RefCell<Option<MissingAssetsController>> = const { RefCell::new(None) };
    static AP_PICKER_CONTROLLER: RefCell<Option<ApPickerController>> = const { RefCell::new(None) };
    static INCOMPLETE_FOLDERS_CONTROLLER: RefCell<Option<routes::IncompleteFoldersController>> = const { RefCell::new(None) };
    static ROUTE_PROPERTIES_WARNING_WINDOW: RefCell<Option<RoutePropertiesWarningWindow>> = const { RefCell::new(None) };
    static EDITOR_DUPLICATES_CONTROLLER: RefCell<Option<EditorDuplicatesController>> = const { RefCell::new(None) };
    static GEO_HARDLINK_CONTROLLER: RefCell<Option<GeoHardlinkController>> = const { RefCell::new(None) };
}

pub(crate) fn open_geo_hardlink_window(
    initial_folders: Vec<std::path::PathBuf>,
    content_cache: Option<std::sync::Arc<crate::assets::geo_hardlink::FileContentCache>>,
    geo_only: bool,
) {
    GEO_HARDLINK_CONTROLLER.with(|cell| {
        let mut opt = cell.borrow_mut();
        let ctrl = opt.get_or_insert_with(|| GeoHardlinkController::new(None));
        if !initial_folders.is_empty() {
            ctrl.set_folders_with_cache(initial_folders, content_cache, geo_only);
        }
        ctrl.show();
    });
}

pub(crate) fn schedule_ui_sync() {
    let Some(weak) = UI_WEAK.get().cloned() else {
        return;
    };
    if UI_SYNC_PENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = slint::invoke_from_event_loop(move || {
        UI_SYNC_PENDING.store(false, Ordering::SeqCst);
        if let Some(ui) = weak.upgrade() {
            sync_ui(&ui);
        }
    });
}

fn app_state() -> Arc<Mutex<app::CheckerApp>> {
    APP.get().cloned().expect("app state not initialized")
}

pub(crate) fn log_event(ui: &MainWindow, message: &str, level: app::LogLevel) {
    if let Ok(mut app) = app_state().lock() {
        app.status = message.to_owned();
        app.log_event(message.to_owned(), level);
        sync_log(ui, &mut app);
        ui.set_status(message.into());
        if matches!(level, app::LogLevel::Error) {
            ui.set_show_log(true);
        }
    }
}

fn sync_log(ui: &MainWindow, app: &mut app::CheckerApp) {
    use slint::Model;
    let added = std::mem::take(&mut app.pending_log_adds);
    let removed = std::mem::take(&mut app.pending_log_removes);
    if added == 0 && removed == 0 {
        return;
    }
    let line = |e: &app::app_controller::LogEntry| LogLine {
        text: e.text.as_str().into(),
        color: match e.level {
            app::LogLevel::Error => slint::Color::from_rgb_u8(239, 68, 68),
            app::LogLevel::Warning => slint::Color::from_rgb_u8(245, 158, 11),
            app::LogLevel::Success => slint::Color::from_rgb_u8(34, 197, 94),
            _ => slint::Color::from_rgb_u8(204, 204, 204),
        },
    };
    let current = ui.get_log_lines();
    if let Some(model) = current.as_any().downcast_ref::<slint::VecModel<LogLine>>()
        && added + removed <= 32
        && removed <= model.row_count()
    {
        if added == 1 && removed == 1 {
            model.set_row_data(0, line(&app.check_log[0]));
        } else {
            for _ in 0..removed {
                model.remove(0);
            }
            for entry in app.check_log.iter().take(added).rev() {
                model.insert(0, line(entry));
            }
        }
        while model.row_count() > app.check_log.len() {
            model.remove(model.row_count() - 1);
        }
    } else {
        let rows = app.check_log.iter().map(line).collect::<Vec<_>>();
        ui.set_log_lines(slint::ModelRc::new(slint::VecModel::from(rows)));
    }
}

fn replacement_view(p: &assets::ReplacementStatus) -> ReplacementView {
    use assets::ReplacementStage::*;
    let phase = match p.stage {
        Starting => crate::gettext!("Checking replacement asset"),
        Preparing => crate::gettext!("Preparing and verifying files"),
        Preload => crate::gettext!("Checking RouteProperties.xml"),
        Installing => crate::gettext!("Saving files"),
        RollingBack => crate::gettext!("Restoring originals"),
        Complete => crate::gettext!("Replacement complete"),
    };
    ReplacementView {
        active: true,
        phase: phase.into(),
        file: p.file.as_str().into(),
        fraction: p.fraction(),
        counts: crate::gettext!(
            "Prepared {0}/{1}   ·   Saved {2}/{1}   ·   References {3}/{4}   ·   Backups {5}",
            p.prepared,
            p.total,
            p.installed,
            p.references,
            p.expected,
            p.backups
        )
        .into(),
        elapsed: format!("{:02}:{:02}", p.elapsed / 60, p.elapsed % 60).into(),
    }
}

fn sync_ui(ui: &MainWindow) {
    if let Ok(mut app) = app_state().lock() {
        app.receive_background_results();
        if app.result.is_none() {
            AP_PICKER_CONTROLLER.with(|cell| {
                if let Some(c) = cell.borrow().as_ref()
                    && c.window.window().is_visible()
                {
                    let _ = c.window.hide();
                }
            });
            MISSING_ASSETS_CONTROLLER.with(|cell| {
                if let Some(c) = cell.borrow().as_ref()
                    && c.window.window().is_visible()
                {
                    let _ = c.window.hide();
                }
            });
            ROUTE_PROPERTIES_WARNING_WINDOW.with(|cell| {
                if let Some(w) = cell.borrow().as_ref()
                    && w.window().is_visible()
                {
                    let _ = w.hide();
                }
            });
        }
        if !app.is_checking()
            && app
                .result
                .as_ref()
                .is_some_and(|r| !r.missing_assets.is_empty())
            && !app.missing_assets_shown
        {
            MISSING_ASSETS_CONTROLLER.with(|cell| {
                if let Some(c) = cell.borrow().as_ref() {
                    c.sync_missing_popup(&mut app);
                }
            });
        }

        if !app.is_checking()
            && app.result.is_some()
            && app
                .result
                .as_ref()
                .map(|r| !r.route_properties_warnings.is_empty())
                .unwrap_or(false)
            && !app.route_properties_warnings_shown
        {
            ROUTE_PROPERTIES_WARNING_WINDOW.with(|cell| {
                let mut cell = cell.borrow_mut();
                if cell.is_none() {
                    *cell = Some(RoutePropertiesWarningWindow::new().unwrap());
                }
                if let Some(window) = cell.as_mut() {
                    let warnings: Vec<slint::SharedString> = app
                        .result
                        .as_ref()
                        .unwrap()
                        .route_properties_warnings
                        .iter()
                        .map(|(provider, product)| crate::gettext!(
                            "Provider/product «{} / {}» used on route, but not declared in RouteProperties.xml.",
                            provider, product
                        ).into())
                        .collect();
                    window.set_save_error(Default::default());
                    let revision = app.result_revision;
                    let save = window.as_weak();
                    window.on_add_missing(move || {
                        let Some(w) = save.upgrade() else { return };
                        let shared = app_state();
                        let Ok(mut state) = shared.lock() else { return };
                        let selected = state.selected_route.and_then(|i| state.routes.get(i));
                        let Some(result) = state.result.as_ref().filter(|r| {
                            state.result_revision == revision
                                && selected.is_some_and(|route| route.path == r.checked_route)
                                && !state.is_checking()
                                && state.asset_replacement.is_none()
                                && state.asset_replacement_queue.is_empty()
                        }) else {
                            w.set_save_error(crate::gettext!("Check the route again before saving.").into());
                            return;
                        };
                        match assets::add_missing_products(&result.checked_route, &result.route_properties_warnings) {
                            Ok(count) => {
                                state.result.as_mut().unwrap().route_properties_warnings.clear();
                                let message = crate::gettext!("Products added to RouteProperties.xml: {}", count);
                                state.status = message.clone();
                                state.log_event(message, app::LogLevel::Success);
                                let _ = w.hide();
                                schedule_ui_sync();
                            }
                            Err(error) => {
                                w.set_save_error(error.clone().into());
                                state.log_event(error, app::LogLevel::Error);
                                schedule_ui_sync();
                            }
                        }
                    });
                    window.set_warnings(slint::ModelRc::new(slint::VecModel::from(warnings)));
                    let weak = window.as_weak();
                    let copy = window.as_weak();
                    window.on_copy_warnings(move || {
                        use slint::Model;
                        if let Some(w) = copy.upgrade()
                            && let Ok(mut clipboard) = arboard::Clipboard::new()
                        {
                            let text = w
                                .get_warnings()
                                .iter()
                                .map(|line| line.to_string())
                                .collect::<Vec<_>>()
                                .join("\n");
                            let _ = clipboard.set_text(text);
                        }
                    });
                    window.on_close_warning(move || {
                        if let Some(w) = weak.upgrade() {
                            let _ = w.hide();
                        }
                    });
                    window.show().unwrap();
                }
            });
            app.route_properties_warnings_shown = true;
        }

        let q = ui.get_search_query().to_string();
        let search_changed = app.synced_search_query != q;
        app.search_query = q.clone();
        let routes_dirty = search_changed
            || app.synced_routes_revision != app.routes_revision
            || app.synced_ignored_count != app.ignored_route_ids.len()
            || app.synced_incomplete_count != app.incomplete_folders.len()
            || app.synced_thumbnails != app.route_thumbnails_enabled;
        if routes_dirty {
            let query = q.trim().to_lowercase();
            let filtered_routes: Vec<&common::domain::Route> = app
                .routes
                .iter()
                .filter(|r| query.is_empty() || r.name.to_lowercase().contains(&query))
                .collect();
            let filtered_selected_idx = app
                .selected_route
                .and_then(|sel_idx| {
                    let sel_path = &app.routes.get(sel_idx)?.path;
                    filtered_routes.iter().position(|r| &r.path == sel_path)
                })
                .map(|i| i as i32)
                .unwrap_or(-1);
            ui.set_route_items(routes::route_model(
                &filtered_routes,
                app.route_thumbnails_enabled,
            ));
            ui.set_selected_route(filtered_selected_idx);
            let incomplete: Vec<slint::SharedString> = app
                .incomplete_folders
                .iter()
                .map(|f| f.id.clone().into())
                .collect();
            ui.set_incomplete_folders(slint::ModelRc::new(slint::VecModel::from(incomplete)));
            app.synced_search_query = q.clone();
            app.synced_routes_revision = app.routes_revision;
            app.synced_ignored_count = app.ignored_route_ids.len();
            app.synced_incomplete_count = app.incomplete_folders.len();
            app.synced_thumbnails = app.route_thumbnails_enabled;
        }
        if let Some(route) = app.selected_route.and_then(|i| app.routes.get(i)) {
            ui.set_selected_route_name(route.name.clone().into());
            ui.set_selected_route_id(route.id.clone().into());
        } else {
            ui.set_selected_route_name("".into());
            ui.set_selected_route_id("".into());
        }
        ui.set_status(app.status.clone().into());
        sync_log(ui, &mut app);
        ui.set_has_result(app.result.is_some());
        ui.set_inventory_count(
            app.result
                .as_ref()
                .map_or(0, |r| r.asset_inventory.len() as i32),
        );
        ui.set_editor_duplicates_count(app.editor_duplicates_count as i32);
        if app.editor_duplicates_dirty {
            EDITOR_DUPLICATES_CONTROLLER.with(|cell| {
                if let Some(controller) = cell.borrow().as_ref() {
                    controller.sync_from_app(&mut app);
                }
            });
            app.editor_duplicates_dirty = false;
        }
        EDITOR_DUPLICATES_CONTROLLER.with(|cell| {
            if let Some(controller) = cell.borrow().as_ref() {
                controller.sync_scan_progress(&app);
            }
        });
        ui.set_missing_assets_count(
            app.result
                .as_ref()
                .map(|r| r.missing_assets.len() as i32)
                .unwrap_or(0),
        );
        ui.set_is_checking(app.is_checking() || app.asset_replacement.is_some());
        let view = if app.asset_replacement.is_some() {
            let status = app
                .replacement_progress
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            replacement_view(&status)
        } else {
            ReplacementView::default()
        };
        ui.set_replacement(view.clone());
        INVENTORY_CONTROLLER.with(|cell| {
            if let Some(c) = cell.borrow().as_ref() {
                c.window.set_replacement(view.clone())
            }
        });
        MISSING_ASSETS_CONTROLLER.with(|cell| {
            if let Some(c) = cell.borrow().as_ref() {
                c.window.set_replacement(view)
            }
        });
        ui.set_show_incomplete_warning(app.show_incomplete_warning);
        ui.set_route_thumbnails_enabled(app.route_thumbnails_enabled);
    }
    INVENTORY_CONTROLLER.with(|cell| {
        if let Some(controller) = cell.borrow().as_ref() {
            controller.refresh();
        }
    });
}

// Fluent exposes its accent as read-only. Keep the Slint 1.19 context
// access here so standard controls use the same hue as our custom rows.
fn apply_accent<W: slint::ComponentHandle>(window: &W)
where
    for<'a> Theme<'a>: slint::Global<'a, W>,
{
    let theme = window.global::<Theme>();
    let accent = theme.get_accent();
    let restore = move || {
        if let Ok(context) = slint::private_unstable_api::ensure_context()
            && context.accent_color() != accent
        {
            context.set_accent_color(accent);
        }
    };
    restore();
    theme.on_restore_accent(restore);
}

fn open_texture_viewer(path: &Path) {
    if !path.is_file() {
        return;
    }
    let controller = texture::texture_controller::TextureController::new(Arc::new(Mutex::new(
        AuditorState::default(),
    )));
    apply_accent(&controller.window);
    controller.bind_buttons();
    if let Err(error) = controller.load_file_sync(path) {
        common::external_editor::show_native_error("Error", &error);
        std::process::exit(1);
    }
    let _ = controller.window.run();
    common::external_editor::wait_for_active_editors();
    std::process::exit(0);
}

fn handle_cli_args() {
    let cli_args: Vec<String> = std::env::args().collect();
    if cli_args.iter().any(|a| a == "--register-shell") {
        if let Ok(exe) = std::env::current_exe() {
            println!("Windows registry entry (save as .reg and import):");
            println!("Windows Registry Editor Version 5.00");
            println!();
            println!("[HKEY_CLASSES_ROOT\\.bin\\shell\\Open with TSC Check Tool\\command]");
            println!("@=\"\\\"{}\\\" \\\"%1\\\"\"", exe.display());
            println!();
            println!("[HKEY_CLASSES_ROOT\\.GeoPcDx\\shell\\Open with TSC Check Tool\\command]");
            println!("@=\"\\\"{}\\\" \\\"%1\\\"\"", exe.display());
            println!();
            println!("[HKEY_CLASSES_ROOT\\.XSec\\shell\\Open with TSC Check Tool\\command]");
            println!("@=\"\\\"{}\\\" \\\"%1\\\"\"", exe.display());
            println!();
            println!("[HKEY_CLASSES_ROOT\\.TgPcDx\\shell\\Open with TSC Check Tool\\command]");
            println!("@=\"\\\"{}\\\" \\\"%1\\\"\"", exe.display());
        }
        std::process::exit(0);
    }
    if let Some(target) = cli_args.get(1) {
        if target.eq_ignore_ascii_case("view-texture")
            && let Some(p) = cli_args.get(2)
        {
            open_texture_viewer(Path::new(p));
        }
        let path = PathBuf::from(target);
        if path.is_file()
            && path
                .extension()
                .map(|e| e.eq_ignore_ascii_case("tgpcdx"))
                .unwrap_or(false)
        {
            open_texture_viewer(&path);
        }
        let is_asset = path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("bin") || e.eq_ignore_ascii_case("xsec"))
                .unwrap_or(false);
        if is_asset {
            println!("[ExternalEditor] Starting synchronization for: {:?}", path);
            match common::external_editor::run_headless(&path) {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    eprintln!("{}", e);
                    std::process::exit(1);
                }
            }
        }
        if path.is_file()
            && path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("geopcdx"))
        {
            if let Err(error) = geo::viewer3d::show_geo_viewer(&path) {
                common::external_editor::show_native_error("GeoPcDx Viewer", &error);
                std::process::exit(1);
            }
            common::external_editor::wait_for_active_editors();
            std::process::exit(0);
        }
    }
}

#[macro_export]
macro_rules! gettext {
    ($s:expr) => {
        $crate::i18n::tr($s)
    };
    ($s:expr, $($arg:expr),+ $(,)?) => {
        $crate::i18n::tr_fmt($s, &[$(&$arg as &dyn std::fmt::Display),+])
    };
}

#[macro_export]
macro_rules! ngettext {
    ($singular:expr, $plural:expr, $n:expr) => {
        $crate::i18n::ntr($singular, $plural, ($n) as u64)
    };
    ($singular:expr, $plural:expr, $n:expr, $($arg:expr),+ $(,)?) => {
        $crate::i18n::ntr_fmt(
            $singular,
            $plural,
            ($n) as u64,
            &[$(&$arg as &dyn std::fmt::Display),+],
        )
    };
}

pub(crate) struct AuditorState {
    all_items: Arc<Vec<auditor::BrokenResourceRef>>,
    display_items: Vec<usize>,
    sort_col: usize,
    sort_asc: bool,
    dependency_graph: auditor::DependencyGraph,
    full_asset_graph: auditor::FullAssetGraph,
    is_scan_completed: bool,
}

impl AuditorState {
    fn displayed(&self, row: usize) -> Option<&auditor::BrokenResourceRef> {
        self.all_items.get(*self.display_items.get(row)?)
    }
}

impl Default for AuditorState {
    fn default() -> Self {
        Self {
            all_items: Arc::default(),
            display_items: Vec::new(),
            sort_col: 2,
            sort_asc: true,
            dependency_graph: auditor::DependencyGraph::default(),
            full_asset_graph: auditor::FullAssetGraph::default(),
            is_scan_completed: false,
        }
    }
}

fn main() {
    #[cfg(windows)]
    common::windows::attach_parent_console();
    app::settings::migrate_data();
    handle_cli_args();
    let (log_tx, log_rx) = mpsc::channel::<app::LogEntry>();
    let log_path = app::settings::log_file();
    thread::spawn(move || {
        if let Some(parent) = log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .expect("Failed to open log file ");
        let mut writer = BufWriter::new(file);
        for entry in log_rx {
            let _ = writeln!(
                writer,
                "[{}] {}",
                chrono::Local::now().format("%H:%M:%S"),
                entry.text
            );
            let _ = writer.flush();
        }
    });

    routes::init();

    let mut app = app::CheckerApp::default();
    app::settings::apply_saved_language(&app.language);
    app.log_tx = Some(log_tx);
    let app = Arc::new(Mutex::new(app));
    let _ = APP.set(app.clone());
    let app_for_controllers = app.clone();

    let ui = MainWindow::new().unwrap();
    apply_accent(&ui);
    let _ = UI_WEAK.set(ui.as_weak());
    let ui_handle = ui.as_weak();
    if let Ok(mut app) = app.lock() {
        app.start_route_scan();
        ui.set_route_thumbnails_enabled(app.route_thumbnails_enabled);
    }

    let incomplete_controller =
        routes::IncompleteFoldersController::new(app_for_controllers.clone());
    incomplete_controller.bind();
    INCOMPLETE_FOLDERS_CONTROLLER.with(|cell| {
        *cell.borrow_mut() = Some(incomplete_controller);
    });

    let missing_controller = MissingAssetsController::new(app_for_controllers.clone());
    missing_controller.bind();
    MISSING_ASSETS_CONTROLLER.with(|cell| {
        *cell.borrow_mut() = Some(missing_controller);
    });

    let editor_duplicates_controller = EditorDuplicatesController::new(app_for_controllers.clone());
    editor_duplicates_controller.bind();
    EDITOR_DUPLICATES_CONTROLLER.with(|cell| {
        *cell.borrow_mut() = Some(editor_duplicates_controller);
    });

    let ap_picker_controller = ApPickerController::new(app_for_controllers.clone());
    ap_picker_controller.bind();
    AP_PICKER_CONTROLLER.with(|cell| {
        *cell.borrow_mut() = Some(ap_picker_controller);
    });

    let ui_handle2 = ui.as_weak();
    let app = app_for_controllers.clone();
    ui.on_route_selected(move |idx| {
        if let Some(ui) = ui_handle2.upgrade() {
            ui.set_selected_route(idx);
        }
        if let Ok(mut app) = app.lock() {
            let q = app.search_query.trim().to_lowercase();
            let next = usize::try_from(idx).ok().and_then(|i| {
                app.routes
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| q.is_empty() || r.name.to_lowercase().contains(&q))
                    .nth(i)
                    .map(|(index, _)| index)
            });
            if app.selected_route != next {
                app.invalidate_route_result();
                app.editor_duplicates = None;
                app.editor_duplicates_count = 0;
                app.editor_duplicates_route = None;
                app.selected_route = next;
            }
            app.refresh_scenarios();
            schedule_ui_sync();
            let hide = app.hide_quick_drive_free_roam;
            let scen: Vec<ScenarioItem> = app
                .scenarios
                .iter()
                .filter(|s| !hide || !scenarios::is_hidden_scenario_type(&s.scenario_type))
                .map(|s| ScenarioItem {
                    name: s.name.clone().into(),
                    scenario_type: s.scenario_type.clone().into(),
                })
                .collect();
            if let Some(ui) = ui_handle2.upgrade() {
                ui.set_scenario_items(slint::ModelRc::new(slint::VecModel::from(scen)));
                ui.set_selected_scenario(-1);
                if let Some(route) = app.selected_route.and_then(|i| app.routes.get(i)) {
                    ui.set_selected_route_name(route.name.clone().into());
                    ui.set_selected_route_id(route.id.clone().into());
                } else {
                    ui.set_selected_route_name("".into());
                    ui.set_selected_route_id("".into());
                }
            }
        }
    });

    let app = app_for_controllers.clone();
    ui.on_search_changed(move |query| {
        if let Ok(mut app) = app.lock() {
            app.search_query = query.to_string();
            schedule_ui_sync();
        }
    });

    let app = app_for_controllers.clone();
    ui.on_start_check(move || {
        if let Ok(mut app) = app.lock() {
            app.start_check();
        }
    });

    let ui_handle_reset = ui_handle;
    let app = app_for_controllers.clone();
    ui.on_reset_log(move || {
        if let Some(ui) = ui_handle_reset.upgrade()
            && let Ok(mut app) = app.lock()
        {
            app.check_log.clear();
            app.has_ephemeral_progress = false;
            app.pending_log_adds = 0;
            app.pending_log_removes = 0;
            ui.set_log_lines(slint::ModelRc::new(slint::VecModel::from(
                Vec::<LogLine>::new(),
            )));
        }
    });

    let inventory =
        assets::inventory_controller::InventoryController::new(app_for_controllers.clone());
    inventory.bind();
    let inventory_weak_for_show = inventory.weak.clone();
    INVENTORY_CONTROLLER.with(|cell| {
        *cell.borrow_mut() = Some(inventory);
    });

    let settings = app::SettingsController::new(app_for_controllers.clone());
    settings.bind();

    let scenario = scenarios::ScenarioController::new(app_for_controllers.clone());
    scenario.bind(&ui);

    let ui_weak_open = ui.as_weak();
    let app = app_for_controllers.clone();
    ui.on_open_route_folder(move || {
        let path = {
            let Ok(app) = app.lock() else {
                return;
            };
            app.selected_route
                .and_then(|idx| app.routes.get(idx))
                .map(|route| route.path.clone())
        };
        #[cfg(windows)]
        {
            let Some(path) = path else {
                return;
            };
            common::windows::open_in_explorer(&path);
            if let Some(ui) = ui_weak_open.upgrade() {
                log_event(
                    &ui,
                    &crate::gettext!("Folder is open in explorer: {}.", path.display()),
                    app::LogLevel::Info,
                );
            }
        }
    });

    let app = app_for_controllers.clone();
    ui.on_show_missing(|| {
        if let Ok(mut app) = app_state().lock() {
            app.missing_assets_shown = false;
            schedule_ui_sync();
        }
    });
    ui.on_show_inventory(move || {
        if let Ok(mut app) = app.lock() {
            app.open_asset_inventory();
            if let Some(inv) = inventory_weak_for_show.upgrade() {
                if let Ok(mut state) = app.asset_inventory_state.lock() {
                    inv.set_show_missing_only(false);
                    inv.set_selected_asset(-1);
                    inv.set_search_query(state.search.clone().as_str().into());
                    InventoryController::update_inventory_view(&inv, &mut state);
                }
                let _ = inv.show();
            }
        }
    });

    ui.on_open_settings(move || {
        settings.show();
    });

    let ui_handle_copy_guid = ui.as_weak();
    ui.on_copy_guid(move |guid| {
        if let Ok(mut clipboard) = arboard::Clipboard::new() {
            let _ = clipboard.set_text(guid.to_string());
        }
        if let Some(ui) = ui_handle_copy_guid.upgrade() {
            log_event(
                &ui,
                &crate::gettext!("GUID copied into clipboard: {}", guid),
                app::LogLevel::Info,
            );
        }
    });

    let auditor = auditor::AuditorController::new(app_for_controllers.clone());
    let auditor_weak_for_open_folder = auditor.weak.clone();
    ui.on_open_folder_auditor(move || {
        if let Some(w) = auditor_weak_for_open_folder.upgrade() {
            let _ = w.show();
        }
    });
    auditor.bind(ui.as_weak());

    let texture_controller =
        texture::texture_controller::TextureController::new(auditor.state.clone());
    texture_controller.bind(&auditor);

    let app = app_for_controllers.clone();
    ui.on_dismiss_incomplete_warning_once(move || {
        if let Ok(mut app) = app.lock() {
            app.show_incomplete_warning = false;
            schedule_ui_sync();
        }
    });

    let app = app_for_controllers.clone();
    ui.on_dismiss_incomplete_warning_forever(move || {
        if let Ok(mut app) = app.lock() {
            app.show_incomplete_warning = false;
            app.ignore_incomplete_warning = true;
            let mut config = crate::app::settings::load_config();
            config.ignore_incomplete_warning = true;
            let _ = crate::app::settings::save_config(&config);
            schedule_ui_sync();
        }
    });

    let app = app_for_controllers.clone();
    ui.on_show_incomplete_folders_list(move || {
        if let Ok(mut app) = app.lock() {
            app.show_incomplete_warning = false;
            schedule_ui_sync();
            INCOMPLETE_FOLDERS_CONTROLLER.with(|cell| {
                if let Some(controller) = cell.borrow().as_ref() {
                    controller.show(&app);
                }
            });
        }
    });
    let app = app_for_controllers.clone();
    ui.on_show_editor_duplicates(move || {
        if let Ok(mut app) = app.lock() {
            EDITOR_DUPLICATES_CONTROLLER.with(|cell| {
                if let Some(controller) = cell.borrow().as_ref() {
                    controller.show_window(&mut app);
                }
            });
        }
    });

    sync_ui(&ui);
    ui.run().unwrap();
    common::external_editor::wait_for_active_editors();
}

#[cfg(test)]
pub(crate) use app::settings::*;
#[cfg(test)]
pub(crate) use assets::*;
#[cfg(test)]
pub(crate) use common::domain::*;
#[cfg(test)]
pub(crate) use common::translit::*;
#[cfg(test)]
pub(crate) use routes::*;

#[cfg(test)]
#[path = "tests/main.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/ui.rs"]
mod ui_tests;
