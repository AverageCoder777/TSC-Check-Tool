use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::assets::geo_hardlink::{
    DuplicateGeoGroup, FileContentCache, GeoHardlinkPlan, apply_geo_hardlinks,
    plan_geo_hardlinks_with_cache_and_progress,
};
use crate::common::progress::{ScanProgress, ScanProgressCallback};
use crate::gettext;
use crate::{GeoHardlinkEntryItem, GeoHardlinkGroupItem, GeoHardlinkWindow};

#[derive(Clone, Debug)]
struct GroupState {
    group: DuplicateGeoGroup,
    checked: bool,
    linked_paths: HashSet<PathBuf>,
}

struct ControllerState {
    scan_roots: Vec<PathBuf>,
    geo_only: bool,
    search_query: String,
    all_groups: Vec<GroupState>,
    /// Индексы в `all_groups` после применения поиска.
    filtered_indices: Vec<usize>,
    selected_filtered_group: i32,
    selected_entry: i32,
    last_plan: Option<GeoHardlinkPlan>,
    content_cache: Arc<FileContentCache>,
}

impl ControllerState {
    fn new(initial_folder: Option<PathBuf>, geo_only: bool) -> Self {
        let scan_roots = initial_folder.into_iter().collect();
        Self {
            scan_roots,
            geo_only,
            search_query: String::new(),
            all_groups: Vec::new(),
            filtered_indices: Vec::new(),
            selected_filtered_group: -1,
            selected_entry: -1,
            last_plan: None,
            content_cache: Arc::new(FileContentCache::default()),
        }
    }

    fn current_group_mut(&mut self) -> Option<&mut GroupState> {
        if self.selected_filtered_group < 0 {
            return None;
        }
        let all_idx = *self
            .filtered_indices
            .get(self.selected_filtered_group as usize)?;
        self.all_groups.get_mut(all_idx)
    }

    fn current_group(&self) -> Option<&GroupState> {
        if self.selected_filtered_group < 0 {
            return None;
        }
        let all_idx = *self
            .filtered_indices
            .get(self.selected_filtered_group as usize)?;
        self.all_groups.get(all_idx)
    }
}

pub struct GeoHardlinkController {
    window: GeoHardlinkWindow,
    state: Arc<Mutex<ControllerState>>,
    scan_generation: Arc<AtomicU64>,
}

impl GeoHardlinkController {
    pub fn new(initial_folder: Option<PathBuf>) -> Self {
        let window = GeoHardlinkWindow::new().expect("failed to create GeoHardlinkWindow");
        let state = Arc::new(Mutex::new(ControllerState::new(initial_folder, true)));
        let scan_generation = Arc::new(AtomicU64::new(0));

        let controller = Self {
            window,
            state,
            scan_generation,
        };
        controller.bind_callbacks();

        let has_initial_folder = !state_ref(&controller.state).scan_roots.is_empty();
        if has_initial_folder {
            controller.run_scan();
        } else {
            controller.refresh_ui();
        }

        controller
    }

    pub fn show(&self) {
        let _ = self.window.show();
    }

    /// Устанавливает папки, кэш SHA-256 и режим поиска.
    ///
    /// `geo_only = false` включает сравнение файлов любых типов — используется
    /// при сканировании всей папки Assets.
    pub fn set_folders_with_cache(
        &self,
        folders: Vec<PathBuf>,
        content_cache: Option<Arc<FileContentCache>>,
        geo_only: bool,
    ) {
        {
            let mut st = state_ref(&self.state);
            st.scan_roots = folders;
            st.content_cache =
                content_cache.unwrap_or_else(|| Arc::new(FileContentCache::default()));
            st.geo_only = geo_only;
            st.selected_filtered_group = -1;
            st.selected_entry = -1;
        }
        self.window.set_geo_only(geo_only);
        self.run_scan();
    }

    fn bind_callbacks(&self) {
        let weak = self.window.as_weak();
        let state = Arc::clone(&self.state);

        // Выбор папки через нативный диалог Windows/ОС
        {
            let weak = weak.clone();
            let state = Arc::clone(&state);
            let scan_generation = Arc::clone(&self.scan_generation);
            self.window.on_select_folder(move || {
                let Some(ui) = weak.upgrade() else { return };
                let current_dir = state_ref(&state).scan_roots.first().cloned();

                let mut dialog = rfd::FileDialog::new();
                if let Some(dir) = current_dir {
                    dialog = dialog.set_directory(dir);
                }

                if let Some(picked) = dialog.pick_folder() {
                    {
                        let mut st = state_ref(&state);
                        st.scan_roots = vec![picked];
                        // Папка выбрана вручную — данных аудитора для неё нет.
                        st.content_cache = Arc::new(FileContentCache::default());
                        st.selected_filtered_group = -1;
                        st.selected_entry = -1;
                    }
                    scan_and_sync(&ui, &state, &scan_generation);
                }
            });
        }

        // Повторное сканирование
        {
            let weak = weak.clone();
            let state = Arc::clone(&state);
            let scan_generation = Arc::clone(&self.scan_generation);
            self.window.on_rescan(move || {
                let Some(ui) = weak.upgrade() else { return };
                scan_and_sync(&ui, &state, &scan_generation);
            });
        }

        // Поиск
        {
            let weak = weak.clone();
            let state = Arc::clone(&state);
            self.window.on_search_changed(move |query| {
                let Some(ui) = weak.upgrade() else { return };
                {
                    let mut st = state_ref(&state);
                    st.search_query = query.to_string();
                    st.selected_filtered_group = -1;
                    st.selected_entry = -1;
                }
                rebuild_filtered_and_sync(&ui, &state);
            });
        }

        // Фильтр *.GeoPcDx only
        {
            let weak = weak.clone();
            let state = Arc::clone(&state);
            let scan_generation = Arc::clone(&self.scan_generation);
            self.window.on_filter_changed(move |geo_only| {
                let Some(ui) = weak.upgrade() else { return };
                {
                    let mut st = state_ref(&state);
                    st.geo_only = geo_only;
                    st.selected_filtered_group = -1;
                    st.selected_entry = -1;
                }
                scan_and_sync(&ui, &state, &scan_generation);
            });
        }

        // Выбор группы слева
        {
            let weak = weak.clone();
            let state = Arc::clone(&state);
            self.window.on_group_selected(move |idx| {
                let Some(ui) = weak.upgrade() else { return };
                {
                    let mut st = state_ref(&state);
                    st.selected_filtered_group = idx;
                    st.selected_entry = -1;
                }
                sync_entries_and_selection(&ui, &state);
            });
        }

        // Чекбокс группы
        {
            let weak = weak.clone();
            let state = Arc::clone(&state);
            self.window.on_group_toggled(move |idx, checked| {
                let Some(ui) = weak.upgrade() else { return };
                {
                    let mut st = state_ref(&state);
                    if let Some(&all_idx) = st.filtered_indices.get(idx as usize)
                        && let Some(group_state) = st.all_groups.get_mut(all_idx)
                    {
                        group_state.checked = checked;
                    }
                }
                sync_groups_and_summary(&ui, &state);
            });
        }

        // Выделить / снять выделение со всех отфильтрованных групп
        {
            let weak = weak.clone();
            let state = Arc::clone(&state);
            self.window.on_select_all_groups(move |checked| {
                let Some(ui) = weak.upgrade() else { return };
                {
                    let mut st = state_ref(&state);
                    let indices = st.filtered_indices.clone();
                    for all_idx in indices {
                        if let Some(group_state) = st.all_groups.get_mut(all_idx) {
                            group_state.checked = checked;
                        }
                    }
                }
                sync_groups_and_summary(&ui, &state);
            });
        }

        // Выбор файла справа
        {
            let weak = weak.clone();
            let state = Arc::clone(&state);
            self.window.on_entry_selected(move |idx| {
                let Some(ui) = weak.upgrade() else { return };
                state_ref(&state).selected_entry = idx;
                ui.set_selected_entry(idx);
            });
        }

        // Назначить выбранный файл эталоном (Source) группы
        {
            let weak = weak.clone();
            let state = Arc::clone(&state);
            self.window.on_set_canonical_entry(move |entry_idx| {
                let Some(ui) = weak.upgrade() else { return };
                if entry_idx <= 0 {
                    return;
                }
                {
                    let mut st = state_ref(&state);
                    let Some(group_state) = st.current_group_mut() else {
                        return;
                    };
                    let dup_idx = (entry_idx - 1) as usize;
                    if dup_idx >= group_state.group.duplicate_paths.len() {
                        return;
                    }

                    let old_canonical = std::mem::replace(
                        &mut group_state.group.canonical_path,
                        group_state.group.duplicate_paths[dup_idx].clone(),
                    );
                    group_state.group.duplicate_paths[dup_idx] = old_canonical;
                    group_state.linked_paths.clear();
                    st.selected_entry = 0;
                }
                sync_groups_and_summary(&ui, &state);
                sync_entries_and_selection(&ui, &state);
            });
        }

        // Открыть выбранный файл в Проводнике
        {
            let weak = weak.clone();
            let state = Arc::clone(&state);
            self.window.on_open_in_explorer(move |entry_idx| {
                let Some(_ui) = weak.upgrade() else { return };
                let target_path = {
                    let st = state_ref(&state);
                    let Some(group_state) = st.current_group() else {
                        return;
                    };
                    if entry_idx == 0 {
                        Some(group_state.group.canonical_path.clone())
                    } else if entry_idx > 0 {
                        group_state
                            .group
                            .duplicate_paths
                            .get((entry_idx - 1) as usize)
                            .cloned()
                    } else {
                        None
                    }
                };

                if let Some(path) = target_path {
                    open_path_in_explorer(&path);
                }
            });
        }

        // Копировать короткий хэш по двойному клику на группе
        {
            let state = Arc::clone(&state);
            self.window.on_copy_hash(move |short_hash| {
                let full_hash = {
                    let st = state_ref(&state);
                    st.current_group()
                        .map(|g| g.group.content_hash.clone())
                        .unwrap_or_else(|| short_hash.to_string())
                };
                copy_to_clipboard(&full_hash);
            });
        }

        // Применить hard links для выбранных групп
        {
            let weak = weak.clone();
            let state = Arc::clone(&state);
            let generation = Arc::clone(&self.scan_generation);
            self.window.on_apply_hardlinks(move || {
                let Some(ui) = weak.upgrade() else { return };
                ui.set_is_applying(true);

                let selected_groups: Vec<DuplicateGeoGroup> = {
                    let st = state_ref(&state);
                    st.all_groups
                        .iter()
                        .filter(|g| g.checked)
                        .map(|g| g.group.clone())
                        .collect()
                };

                if selected_groups.is_empty() {
                    ui.set_is_applying(false);
                    return;
                }

                let state = Arc::clone(&state);
                let weak = weak.clone();
                let generation = Arc::clone(&generation);
                let id = generation.load(Ordering::SeqCst);
                std::thread::spawn(move || {
                    let report = apply_geo_hardlinks(&GeoHardlinkPlan {
                        groups: selected_groups,
                        ..Default::default()
                    });
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = weak.upgrade() else { return };
                        ui.set_is_applying(false);
                        if generation.load(Ordering::SeqCst) != id {
                            return;
                        }
                        {
                            let mut st = state_ref(&state);
                            let mut by_path: HashMap<_, _> = st
                                .all_groups
                                .iter_mut()
                                .map(|gs| {
                                    (
                                        &gs.group.canonical_path,
                                        (&mut gs.linked_paths, &mut gs.checked),
                                    )
                                })
                                .collect();
                            for rec in report.records {
                                if rec.status.is_ok()
                                    && let Some((paths, checked)) =
                                        by_path.get_mut(&rec.canonical_path)
                                {
                                    paths.insert(rec.linked_path);
                                    **checked = false;
                                }
                            }
                        }
                        sync_groups_and_summary(&ui, &state);
                        sync_entries_and_selection(&ui, &state);

                        let mut status_msg = if report.failed_count == 0 {
                            format!(
                                "{}: {} ({})",
                                gettext!("Hardlinks created"),
                                report.linked_count,
                                format_bytes(report.reclaimed_bytes)
                            )
                        } else {
                            format!(
                                "{}: {} ok, {} errors",
                                gettext!("Hardlinks completed with errors"),
                                report.linked_count,
                                report.failed_count
                            )
                        };
                        if report.already_linked_count > 0 {
                            status_msg.push_str(&format!(
                                "  |  {}: {}",
                                gettext!("Already hardlinked"),
                                report.already_linked_count
                            ));
                        }
                        ui.set_summary_text(status_msg.into());
                    });
                });
            });
        }

        // Закрытие окна
        {
            let weak = weak.clone();
            self.window.on_close_window(move || {
                if let Some(ui) = weak.upgrade() {
                    let _ = ui.hide();
                }
            });
        }
    }

    fn run_scan(&self) {
        scan_and_sync(&self.window, &self.state, &self.scan_generation);
    }

    fn refresh_ui(&self) {
        rebuild_filtered_and_sync(&self.window, &self.state);
        sync_entries_and_selection(&self.window, &self.state);
    }
}

/// Запускает сканирование дубликатов в фоне, чтобы окно не зависало на
/// больших папках (например, на всём каталоге Assets).
fn scan_and_sync(
    ui: &GeoHardlinkWindow,
    state: &Arc<Mutex<ControllerState>>,
    scan_generation: &Arc<AtomicU64>,
) {
    let generation_id = scan_generation.fetch_add(1, Ordering::SeqCst) + 1;

    let (roots, ext_filter, content_cache) = {
        let st = state_ref(state);
        let ext = st.geo_only.then(|| "GeoPcDx".to_string());
        (st.scan_roots.clone(), ext, Arc::clone(&st.content_cache))
    };

    let folder_label = roots
        .first()
        .and_then(|p| {
            p.file_name()
                .or_else(|| Some(p.as_os_str()))
                .and_then(|s| s.to_str())
        })
        .unwrap_or("")
        .to_string();
    ui.set_target_folder_name(folder_label.into());
    ui.set_is_scanning(true);

    // Старые результаты не должны выглядеть как текущие, пока идёт новый скан.
    {
        let mut st = state_ref(state);
        st.all_groups.clear();
        st.filtered_indices.clear();
        st.last_plan = None;
        st.selected_filtered_group = -1;
        st.selected_entry = -1;
    }
    ui.set_groups(ModelRc::new(VecModel::default()));
    ui.set_entries(ModelRc::new(VecModel::default()));
    ui.set_summary_text(gettext!("Scanning files and hashing duplicates...").into());
    ui.set_scan_progress(0.0);
    ui.set_scan_status_text(gettext!("Collecting files...").into());

    let weak = ui.as_weak();
    let state = Arc::clone(state);
    let generation = Arc::clone(scan_generation);
    let progress_generation = Arc::clone(scan_generation);

    std::thread::spawn(move || {
        let progress_cb: ScanProgressCallback = {
            let weak = weak.clone();
            let generation = Arc::clone(&progress_generation);
            Arc::new(move |progress: ScanProgress| {
                if generation.load(Ordering::Relaxed) != generation_id {
                    return;
                }
                let weak = weak.clone();
                let generation = Arc::clone(&generation);
                let _ = slint::invoke_from_event_loop(move || {
                    if generation.load(Ordering::Relaxed) != generation_id {
                        return;
                    }
                    if let Some(ui) = weak.upgrade() {
                        ui.set_scan_progress(progress.fraction.clamp(0.0, 1.0));
                        ui.set_scan_status_text(progress.status.into());
                    }
                });
            })
        };

        let cache = (!content_cache.is_empty()).then_some(content_cache.as_ref());
        let plan_result = plan_geo_hardlinks_with_cache_and_progress(
            &roots,
            ext_filter.as_deref(),
            cache,
            Some(progress_cb),
        );

        let _ = slint::invoke_from_event_loop(move || {
            if generation.load(Ordering::SeqCst) != generation_id {
                return;
            }
            let Some(ui) = weak.upgrade() else { return };

            match plan_result {
                Ok(mut plan) => {
                    {
                        let mut st = state_ref(&state);
                        st.all_groups = std::mem::take(&mut plan.groups)
                            .into_iter()
                            .map(|group| GroupState {
                                group,
                                checked: true,
                                linked_paths: HashSet::new(),
                            })
                            .collect();
                        st.last_plan = Some(plan);
                        st.selected_filtered_group = -1;
                        st.selected_entry = -1;
                    }

                    ui.set_is_scanning(false);
                    ui.set_scan_progress(1.0);
                    ui.set_scan_status_text(gettext!("Scan completed.").into());
                    rebuild_filtered_and_sync(&ui, &state);
                    sync_entries_and_selection(&ui, &state);
                }
                Err(err) => {
                    {
                        let mut st = state_ref(&state);
                        st.all_groups.clear();
                        st.filtered_indices.clear();
                        st.last_plan = None;
                        st.selected_filtered_group = -1;
                        st.selected_entry = -1;
                    }
                    ui.set_is_scanning(false);
                    ui.set_scan_progress(1.0);
                    ui.set_scan_status_text(format!("{}: {err}", gettext!("Scan failed")).into());
                    ui.set_summary_text(format!("{}: {err}", gettext!("Scan failed")).into());
                    ui.set_groups(ModelRc::new(VecModel::default()));
                    ui.set_entries(ModelRc::new(VecModel::default()));
                }
            }
        });
    });
}

fn rebuild_filtered_and_sync(ui: &GeoHardlinkWindow, state: &Arc<Mutex<ControllerState>>) {
    {
        let mut st = state_ref(state);
        let query = st.search_query.trim().to_lowercase();

        st.filtered_indices = st
            .all_groups
            .iter()
            .enumerate()
            .filter_map(|(idx, gs)| {
                if query.is_empty() {
                    return Some(idx);
                }

                let file_name_match = gs
                    .group
                    .canonical_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_lowercase().contains(&query))
                    .unwrap_or(false);

                let hash_match = gs.group.content_hash.to_lowercase().contains(&query);

                let path_match = std::iter::once(&gs.group.canonical_path)
                    .chain(gs.group.duplicate_paths.iter())
                    .any(|p| p.to_string_lossy().to_lowercase().contains(&query));

                (file_name_match || hash_match || path_match).then_some(idx)
            })
            .collect();
    }

    sync_groups_and_summary(ui, state);
}

fn sync_groups_and_summary(ui: &GeoHardlinkWindow, state: &Arc<Mutex<ControllerState>>) {
    let st = state_ref(state);
    let root_base = st.scan_roots.first().cloned();

    let mut ui_items: Vec<GeoHardlinkGroupItem> = Vec::with_capacity(st.filtered_indices.len());
    let mut selected_groups_count = 0usize;
    let mut selected_reclaimable_bytes = 0u64;

    for &all_idx in &st.filtered_indices {
        let Some(gs) = st.all_groups.get(all_idx) else {
            continue;
        };
        let dup_count = gs.group.duplicate_paths.len();
        let linked_count = gs
            .group
            .duplicate_paths
            .iter()
            .filter(|p| gs.linked_paths.contains(*p))
            .count();
        let remaining_duplicates = dup_count.saturating_sub(linked_count);
        let group_savings = gs
            .group
            .file_size_bytes
            .saturating_mul(remaining_duplicates as u64);

        if gs.checked && remaining_duplicates > 0 {
            selected_groups_count += 1;
            selected_reclaimable_bytes = selected_reclaimable_bytes.saturating_add(group_savings);
        }

        let file_name = gs
            .group
            .canonical_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        let canonical_display = root_base
            .as_ref()
            .and_then(|base| gs.group.canonical_path.strip_prefix(base).ok())
            .unwrap_or(&gs.group.canonical_path)
            .to_string_lossy()
            .to_string();

        let short_hash: String = gs.group.content_hash.chars().take(8).collect();

        ui_items.push(GeoHardlinkGroupItem {
            file_name: file_name.into(),
            canonical_path: canonical_display.into(),
            duplicates_count: remaining_duplicates as i32,
            file_size_text: format_bytes(gs.group.file_size_bytes).into(),
            reclaimable_text: format_bytes(group_savings).into(),
            short_hash: short_hash.into(),
            checked: gs.checked,
        });
    }

    // Учитываем только ещё не слинкованные дубликаты, чтобы после применения
    // хардлинков «потенциальная экономия» не оставалась старой.
    let total_reclaimable = st
        .all_groups
        .iter()
        .map(|gs| {
            let linked_count = gs
                .group
                .duplicate_paths
                .iter()
                .filter(|p| gs.linked_paths.contains(*p))
                .count();
            let remaining = gs.group.duplicate_paths.len().saturating_sub(linked_count);
            gs.group.file_size_bytes.saturating_mul(remaining as u64)
        })
        .sum::<u64>();
    let scanned_files = st.last_plan.as_ref().map(|p| p.scanned_files).unwrap_or(0);
    let skipped_cross_volume = st
        .last_plan
        .as_ref()
        .map(|p| p.skipped_cross_volume)
        .unwrap_or(0);
    let already_linked = st.last_plan.as_ref().map(|p| p.already_linked).unwrap_or(0);
    let skipped_unreadable = st
        .last_plan
        .as_ref()
        .map(|p| p.skipped_unreadable)
        .unwrap_or(0);

    let mut summary = if st.scan_roots.is_empty() {
        gettext!("Select a folder to scan for duplicate files").to_string()
    } else {
        format!(
            "{}: {}  |  {}: {}",
            gettext!("Scanned"),
            scanned_files,
            gettext!("Potential savings"),
            format_bytes(total_reclaimable)
        )
    };

    if skipped_cross_volume > 0 {
        summary.push_str(&format!(
            "  |  {}: {}",
            gettext!("Skipped cross-volume"),
            skipped_cross_volume
        ));
    }

    if already_linked > 0 {
        summary.push_str(&format!(
            "  |  {}: {}",
            gettext!("Already hardlinked"),
            already_linked
        ));
    }

    if skipped_unreadable > 0 {
        summary.push_str(&format!(
            "  |  {}: {}",
            gettext!("Skipped unreadable"),
            skipped_unreadable
        ));
    }

    ui.set_groups(ModelRc::new(VecModel::from(ui_items)));
    ui.set_selected_group(st.selected_filtered_group);
    ui.set_selected_groups_count(selected_groups_count as i32);
    ui.set_selected_reclaimable_text(format_bytes(selected_reclaimable_bytes).into());
    ui.set_summary_text(summary.into());
}

fn sync_entries_and_selection(ui: &GeoHardlinkWindow, state: &Arc<Mutex<ControllerState>>) {
    let st = state_ref(state);
    let root_base = st.scan_roots.first().cloned();

    let Some(gs) = st.current_group() else {
        ui.set_entries(ModelRc::new(VecModel::default()));
        ui.set_selected_entry(-1);
        return;
    };

    let mut entry_items: Vec<GeoHardlinkEntryItem> =
        Vec::with_capacity(1 + gs.group.duplicate_paths.len());

    let format_rel = |p: &Path| -> String {
        root_base
            .as_ref()
            .and_then(|base| p.strip_prefix(base).ok())
            .unwrap_or(p)
            .to_string_lossy()
            .to_string()
    };

    entry_items.push(GeoHardlinkEntryItem {
        relative_path: format_rel(&gs.group.canonical_path).into(),
        full_path: gs.group.canonical_path.to_string_lossy().to_string().into(),
        is_canonical: true,
        status_text: gettext!("Source").into(),
        is_linked: false,
    });

    for dup in &gs.group.duplicate_paths {
        let is_linked = gs.linked_paths.contains(dup);
        let status = if is_linked {
            gettext!("Hardlinked")
        } else {
            gettext!("Duplicate")
        };

        entry_items.push(GeoHardlinkEntryItem {
            relative_path: format_rel(dup).into(),
            full_path: dup.to_string_lossy().to_string().into(),
            is_canonical: false,
            status_text: status.into(),
            is_linked,
        });
    }

    ui.set_entries(ModelRc::new(VecModel::from(entry_items)));
    ui.set_selected_entry(st.selected_entry);
}

fn state_ref(state: &Arc<Mutex<ControllerState>>) -> MutexGuard<'_, ControllerState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn open_path_in_explorer(path: &Path) {
    {
        if path.exists() {
            let _ = Command::new("explorer")
                .args(["/select,", &path.to_string_lossy()])
                .spawn();
        } else if let Some(parent) = path.parent() {
            let _ = Command::new("explorer").arg(parent).spawn();
        }
    }
}

fn copy_to_clipboard(text: &str) {
    {
        let escaped = text.replace('\'', "''");
        let _ = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("Set-Clipboard -Value '{escaped}'"),
            ])
            .spawn();
    }
}
