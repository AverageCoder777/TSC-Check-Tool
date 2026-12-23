use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::{CheckerApp, LogLevel};
use crate::assets::editor_duplicates::{
    DuplicateNameGroup, EditorDuplicatesScan, delete_blueprints_pak, group_duplicates,
};
use crate::{DuplicateEntryItem, DuplicateGroupItem, EditorDuplicatesWindow};

struct EditorDuplicatesUiState {
    route_name: String,
    scan: EditorDuplicatesScan,
    groups: Vec<(Arc<DuplicateNameGroup>, String)>,
    filtered_groups: Vec<Arc<DuplicateNameGroup>>,
    search: String,
    scenery_only: bool,
    per_category: bool,
    selected_group: Option<usize>,
}

impl Default for EditorDuplicatesUiState {
    fn default() -> Self {
        Self {
            route_name: String::new(),
            scan: EditorDuplicatesScan::default(),
            groups: Vec::new(),
            filtered_groups: Vec::new(),
            search: String::new(),
            scenery_only: true,
            per_category: false,
            selected_group: None,
        }
    }
}

pub(crate) struct EditorDuplicatesController {
    pub(crate) window: EditorDuplicatesWindow,
    pub(crate) weak: slint::Weak<EditorDuplicatesWindow>,
    app: Arc<Mutex<CheckerApp>>,
    state: Arc<Mutex<EditorDuplicatesUiState>>,
}

impl EditorDuplicatesController {
    pub(crate) fn new(app: Arc<Mutex<CheckerApp>>) -> Self {
        let window =
            EditorDuplicatesWindow::new().expect("Failed to create EditorDuplicatesWindow");
        let weak = window.as_weak();
        Self {
            window,
            weak,
            app,
            state: Arc::new(Mutex::new(EditorDuplicatesUiState::default())),
        }
    }

    pub(crate) fn bind(&self) {
        // Поиск
        let weak = self.weak.clone();
        let state = self.state.clone();
        self.window.on_search_changed(move |query| {
            if let Ok(mut st) = state.lock() {
                st.search = query.to_string();
                st.selected_group = None;
                apply_search(&weak, &mut st);
            }
        });

        // Чекбоксы фильтров
        let weak = self.weak.clone();
        let state = self.state.clone();
        self.window
            .on_filters_changed(move |scenery_only, per_category| {
                if let Ok(mut st) = state.lock() {
                    st.scenery_only = scenery_only;
                    st.per_category = per_category;
                    st.selected_group = None;
                    rebuild_and_apply(&weak, &mut st);
                }
            });

        // Смена языка локализации -> перескан
        let app = self.app.clone();
        let weak = self.weak.clone();
        self.window.on_language_changed(move |lang| {
            if let Some(w) = weak.upgrade() {
                w.set_is_scanning(true);
            }
            if let Ok(mut app) = app.lock() {
                app.start_editor_duplicates_scan(Some(lang.to_string()));
            }
        });

        // Выбор группы слева
        let weak = self.weak.clone();
        let state = self.state.clone();
        self.window.on_group_selected(move |idx| {
            if let Ok(mut st) = state.lock() {
                st.selected_group = (idx >= 0).then_some(idx as usize);
                apply_selected_group_entries(&weak, &st);
            }
        });

        self.window.on_entry_selected(|_| {});

        // Копирование DisplayName по дабл-клику
        self.window.on_copy_name(move |name| {
            if let Ok(mut clipboard) = arboard::Clipboard::new() {
                let _ = clipboard.set_text(name.to_string());
            }
        });

        // Открытие в проводнике (файл .bin на диске или папка продукта для .ap)
        let state = self.state.clone();
        let app = self.app.clone();
        self.window.on_open_in_explorer(move |entry_idx| {
            let target = resolve_entry_path(&state, &app, entry_idx, true);
            #[cfg(windows)]
            if let Some(path) = target {
                crate::common::windows::open_in_explorer(&path);
            }
            #[cfg(not(windows))]
            let _ = target;
        });

        // Редактирование .bin в VS Code + автоудаление Blueprints.pak и перескан при изменении
        let state = self.state.clone();
        let app = self.app.clone();
        let weak = self.weak.clone();
        self.window.on_edit_in_vscode(move |entry_idx| {
            let target = (|| {
                if entry_idx < 0 {
                    return None;
                }
                let st = state.lock().ok()?;
                let group_idx = st.selected_group?;
                let entry = st
                    .filtered_groups
                    .get(group_idx)?
                    .entries
                    .get(entry_idx as usize)?;
                if !entry.is_loose_on_disk || !entry.disk_path.is_file() {
                    return None;
                }
                let rw_path = app.lock().ok()?.clean_rw_path();
                Some((
                    entry.disk_path.clone(),
                    rw_path,
                    entry.provider.clone(),
                    entry.product.clone(),
                ))
            })();

            let Some((path, rw_path, provider, product)) = target else {
                return;
            };

            let app_after = app.clone();
            let weak_after = weak.clone();
            thread::spawn(move || {
                let mtime_before = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                match crate::common::external_editor::run_headless(&path) {
                    Ok(()) => {
                        let mtime_after = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                        if mtime_before != mtime_after {
                            let pak_deleted = delete_blueprints_pak(&rw_path, &provider, &product);
                            if let Ok(mut app) = app_after.lock() {
                                match pak_deleted {
                                    Ok(true) => app.log_event(
                                        crate::gettext!(
                                            "Deleted Blueprints.pak for {0}\\{1}",
                                            provider,
                                            product
                                        ),
                                        LogLevel::Info,
                                    ),
                                    Err(err) => app.log_event(err, LogLevel::Warning),
                                    Ok(false) => {}
                                }
                                app.start_editor_duplicates_scan(None);
                            }
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(w) = weak_after.upgrade() {
                                    w.set_is_scanning(true);
                                }
                            });
                        }
                    }
                    Err(err) => {
                        crate::common::external_editor::show_native_error("External Editor", &err);
                    }
                }
            });
        });

        // Пересканировать вручную
        let app = self.app.clone();
        let weak = self.weak.clone();
        self.window.on_rescan(move || {
            if let Some(w) = weak.upgrade() {
                w.set_is_scanning(true);
            }
            if let Ok(mut app) = app.lock() {
                app.start_editor_duplicates_scan(None);
            }
        });

        // Закрытие окна
        let weak = self.weak.clone();
        self.window.on_close_window(move || {
            if let Some(w) = weak.upgrade() {
                let _ = w.hide();
            }
        });
    }

    /// Синхронизирует данные из `CheckerApp` в окно (вызывается после завершения фонового скана).
    pub(crate) fn sync_from_app(&self, app: &mut CheckerApp) {
        let route_name = app
            .selected_route
            .and_then(|i| app.routes.get(i))
            .map(|r| r.name.clone())
            .unwrap_or_default();

        if let Ok(mut st) = self.state.lock() {
            st.route_name = route_name;
            st.scan = app.editor_duplicates.clone().unwrap_or_default();
            st.selected_group = None;
            rebuild_and_apply(&self.weak, &mut st);
        }

        self.sync_scan_progress(app);
    }

    /// Переносит в окно текущий прогресс фонового сканирования.
    pub(crate) fn sync_scan_progress(&self, app: &CheckerApp) {
        let progress = app
            .editor_duplicates_progress
            .lock()
            .map(|progress| progress.clone())
            .unwrap_or_default();
        if let Some(w) = self.weak.upgrade() {
            w.set_scan_progress(progress.fraction.clamp(0.0, 1.0));
            w.set_scan_status_text(progress.status.into());
            w.set_is_scanning(app.is_scanning_editor_duplicates());
        }
    }

    /// Открытие окна по кнопке из `MainWindow`.
    pub(crate) fn show_window(&self, app: &mut CheckerApp) {
        let selected_route_path = app
            .selected_route
            .and_then(|i| app.routes.get(i))
            .map(|r| r.path.clone());

        let needs_scan = selected_route_path.is_some()
            && app.editor_duplicates_route != selected_route_path
            && !app.is_scanning_editor_duplicates();

        if needs_scan {
            app.start_editor_duplicates_scan(None);
        }

        self.sync_from_app(app);
        if let Some(w) = self.weak.upgrade() {
            let _ = w.show();
        }
    }
}

fn resolve_entry_path(
    state: &Arc<Mutex<EditorDuplicatesUiState>>,
    app: &Arc<Mutex<CheckerApp>>,
    entry_idx: i32,
    fallback_to_product_dir: bool,
) -> Option<PathBuf> {
    if entry_idx < 0 {
        return None;
    }
    let st = state.lock().ok()?;
    let group_idx = st.selected_group?;
    let entry = st
        .filtered_groups
        .get(group_idx)?
        .entries
        .get(entry_idx as usize)?;

    if entry.is_loose_on_disk {
        return Some(entry.disk_path.clone());
    }
    if !fallback_to_product_dir {
        return None;
    }
    let rw_path = app.lock().ok()?.clean_rw_path();
    Some(
        rw_path
            .join("Assets")
            .join(&entry.provider)
            .join(&entry.product),
    )
}

fn rebuild_and_apply(weak: &slint::Weak<EditorDuplicatesWindow>, st: &mut EditorDuplicatesUiState) {
    st.groups = group_duplicates(&st.scan.records, st.scenery_only, st.per_category)
        .into_iter()
        .map(|g| {
            let mut key = g.display_name.to_lowercase();
            for entry in &g.entries {
                for part in [&entry.provider, &entry.product, &entry.blueprint_path] {
                    key.push('\0');
                    key.push_str(&part.to_lowercase());
                }
            }
            (Arc::new(g), key)
        })
        .collect();
    apply_search(weak, st);
}

fn apply_search(weak: &slint::Weak<EditorDuplicatesWindow>, st: &mut EditorDuplicatesUiState) {
    let q = st.search.trim().to_lowercase();
    st.filtered_groups = st
        .groups
        .iter()
        .filter(|(_, key)| q.is_empty() || key.contains(&q))
        .map(|(g, _)| g.clone())
        .collect();

    let Some(w) = weak.upgrade() else {
        return;
    };

    w.set_route_name(st.route_name.clone().into());
    w.set_summary_text(
        crate::gettext!(
            "Scanned packs: {0} | Blueprints: {1} | Conflicts: {2}",
            st.scan.scanned_sets,
            st.scan.total_blueprints,
            st.filtered_groups.len(),
        )
        .into(),
    );

    let group_items: Vec<DuplicateGroupItem> = st
        .filtered_groups
        .iter()
        .map(|g| {
            let cats: BTreeSet<&str> = g.entries.iter().map(|e| e.category.as_str()).collect();
            DuplicateGroupItem {
                display_name: g.display_name.clone().into(),
                count: g.entries.len() as i32,
                categories: cats.into_iter().collect::<Vec<_>>().join(", ").into(),
            }
        })
        .collect();
    w.set_groups(ModelRc::new(VecModel::from(group_items)));
    w.set_selected_group(-1);
    apply_selected_group_entries(weak, st);
}

fn apply_selected_group_entries(
    weak: &slint::Weak<EditorDuplicatesWindow>,
    st: &EditorDuplicatesUiState,
) {
    let Some(w) = weak.upgrade() else {
        return;
    };
    let items: Vec<DuplicateEntryItem> = st
        .selected_group
        .and_then(|idx| st.filtered_groups.get(idx))
        .map(|g| {
            g.entries
                .iter()
                .map(|e| DuplicateEntryItem {
                    provider_product: format!("{}\\{}", e.provider, e.product).into(),
                    blueprint_path: e.blueprint_path.clone().into(),
                    blueprint_type: e.blueprint_type.clone().into(),
                    category: e.category.clone().into(),
                    is_loose: e.is_loose_on_disk,
                })
                .collect()
        })
        .unwrap_or_default();
    w.set_entries(ModelRc::new(VecModel::from(items)));
    w.set_selected_entry(-1);
}
