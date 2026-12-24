use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, ModelExt, Weak};

use crate::app::app_controller::{CheckerApp, LogLevel};
use crate::auditor::auditor_main::{
    AssetResourceKind, BrokenResourceRef, audit_folders_with_progress, filter_items, sort_items,
};
use crate::auditor::graph_view::{generate_full_directory_graph, open_dependency_graph_in_browser};
use crate::common::archive::ApArchiveCache;
use crate::common::external_editor;
use crate::common::fs_utils::{normalize_path, to_assets_relative_display};
#[cfg(windows)]
use crate::common::windows::open_in_explorer;
use crate::{AuditorState, FolderAuditorWindow};

struct BusyGuard(Arc<AtomicBool>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn find_assets_root(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("Assets"))
        })
        .map(Path::to_path_buf)
}

/// Является ли путь корнем всего каталога Assets (а не провайдером/продуктом).
fn is_whole_assets_folder(path: &Path) -> bool {
    let normalized = normalize_path(path);
    find_assets_root(&normalized).is_some_and(|root| root == normalized)
}

pub fn validate_audit_folder(path: &Path) -> Result<PathBuf, String> {
    if !path.is_dir() {
        return Err(crate::gettext!(
            "Specified path does not exist or is not a folder!"
        ));
    }
    let normalized = normalize_path(path);
    if find_assets_root(&normalized).is_none() {
        return Err(crate::gettext!("Folder must be inside RailWorks/Assets!"));
    }
    Ok(path.to_path_buf())
}

pub struct AuditorController {
    pub window: FolderAuditorWindow,
    pub state: Arc<Mutex<AuditorState>>,
    pub weak: Weak<FolderAuditorWindow>,
    pub app: Arc<Mutex<CheckerApp>>,
    pub audit_generation: Arc<AtomicU64>,
    pub is_busy: Arc<AtomicBool>,
}

impl AuditorController {
    pub fn new(app: Arc<Mutex<CheckerApp>>) -> Self {
        let window = FolderAuditorWindow::new().unwrap();
        let weak = window.as_weak();
        let state = Arc::new(Mutex::new(AuditorState::default()));
        Self {
            window,
            state,
            weak,
            app,
            audit_generation: Arc::new(AtomicU64::new(0)),
            is_busy: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn bind(&self, _ui_weak: Weak<crate::MainWindow>) {
        self.bind_pick_folder();
        self.bind_start_audit();
        self.bind_filter_and_sort();
        self.bind_row_selected();
        self.bind_graphs();
        self.bind_file_actions();
        self.bind_geo_hardlinks();
    }
    fn bind_geo_hardlinks(&self) {
        let state = self.state.clone();
        self.window.on_open_geo_hardlinks(move |folder_path| {
            let folders: Vec<PathBuf> = folder_path
                .as_str()
                .split([';', ','])
                .map(|s| s.trim().trim_matches('"').trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();

            let cache = state
                .lock()
                .ok()
                .map(|s| Arc::clone(&s.full_asset_graph.content_cache));

            // Для всего каталога Assets ищем дубликаты среди файлов всех типов.
            let geo_only = !folders.iter().any(|p| is_whole_assets_folder(p));

            crate::open_geo_hardlink_window(folders, cache, geo_only);
        });
    }

    fn bind_pick_folder(&self) {
        let handle = self.weak.clone();
        self.window.on_pick_folder(move || {
            let Some(w) = handle.upgrade() else { return };
            let current = w.get_folder_path().to_string();
            let mut dialog =
                rfd::FileDialog::new().set_title(crate::gettext!("Select folder(s) to check."));
            if !current.is_empty() {
                let first = current.split(';').next().unwrap_or("").trim();
                let p = Path::new(first);
                if p.is_dir() {
                    dialog = dialog.set_directory(p);
                }
            }
            if let Some(folders) = dialog.pick_folders() {
                let valid_folders: Vec<PathBuf> = folders
                    .into_iter()
                    .filter_map(|p| validate_audit_folder(&p).ok())
                    .collect();
                if valid_folders.is_empty() {
                    w.set_scan_status_text(
                        crate::gettext!(
                            "Error: selected folders must be located inside Assets directory!"
                        )
                        .into(),
                    );
                    return;
                }
                let joined = valid_folders
                    .iter()
                    .map(|p| p.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("; ");
                let has_whole_assets = valid_folders.iter().any(|p| is_whole_assets_folder(p));
                w.set_folder_path(joined.into());
                w.set_is_duplicates_mode(has_whole_assets);
                if has_whole_assets {
                    w.set_scan_status_text(
                        crate::gettext!(
                            "Select deep scan to audit Assets. Quick mode opens duplicate search."
                        )
                        .into(),
                    );
                } else {
                    w.set_scan_status_text(crate::gettext!("Ready for check").into());
                }
            }
        });
    }

    fn bind_start_audit(&self) {
        let handle = self.weak.clone();
        let state = self.state.clone();
        let audit_generation = self.audit_generation.clone();
        let is_busy = self.is_busy.clone();

        self.window.on_start_audit(move |folder_path| {
            if is_busy.swap(true, Ordering::SeqCst) {
                return;
            }
            let busy_guard = BusyGuard(is_busy.clone());

            let paths: Vec<PathBuf> = folder_path
                .as_str()
                .split([';', ','])
                .map(|s| s.trim().trim_matches('"').trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();

            if paths.is_empty() {
                eprintln!("[Auditor] No folder paths provided");
                return;
            }
            for p in &paths {
                if let Err(msg) = validate_audit_folder(p) {
                    eprintln!("[Auditor] Invalid folder path: {p:?} -> {msg}");
                    if let Some(w) = handle.upgrade() {
                        w.set_scan_status_text(msg.into());
                        w.set_is_scanning(false);
                        w.set_is_scan_completed(false);
                    }
                    return;
                }
            }

            let deep = handle.upgrade().is_some_and(|w| w.get_deep_scan());
            // Preserve the existing duplicate-only shortcut for a quick whole-library scan.
            if !deep && let Some(whole_assets) = paths
                .iter()
                .find(|p| is_whole_assets_folder(p))
                .cloned()
            {
                if let Ok(mut s) = state.lock() {
                    s.all_items = Arc::default();
                    s.display_items.clear();
                    s.dependency_graph = Default::default();
                    s.full_asset_graph = Default::default();
                    s.is_scan_completed = true;
                }

                if let Some(w) = handle.upgrade() {
                    w.set_folder_path(whole_assets.to_string_lossy().into_owned().into());
                    w.set_is_scanning(false);
                    w.set_is_scan_completed(true);
                    w.set_is_duplicates_mode(true);
                    w.set_scan_progress(0.0);
                    w.set_filtered_rows(slint::ModelRc::new(slint::VecModel::default()));
                    clear_selection(&w);
                    w.set_scan_stats("".into());
                    w.set_count_all(0);
                    w.set_count_geometry(0);
                    w.set_count_textures(0);
                    w.set_count_scripts(0);
                    w.set_count_sounds(0);
                    w.set_count_children(0);
                    w.set_count_dead(0);
                    w.set_scan_status_text(crate::gettext!(
                        "Whole Assets folder: duplicate search mode (hash comparison only). Opening the duplicate manager..."
                    ).into());
                }

                crate::open_geo_hardlink_window(vec![whole_assets], None, false);
                return;
            }

            if let Some(w) = handle.upgrade() {
                w.set_is_duplicates_mode(false);
                w.set_scan_progress(0.0);
                w.set_scan_status_text(crate::gettext!("Preparing to check...").into());
                w.set_filtered_rows(slint::ModelRc::new(slint::VecModel::default()));
                clear_selection(&w);
                w.set_is_scanning(true);
                w.set_is_scan_completed(false);
            }

            let (rw_path, max_threads) = crate::app_state()
                .lock()
                .map(|a| (a.clean_rw_path(), a.serz_process_limit.max(1)))
                .unwrap_or_else(|_| (PathBuf::new(), 8));

            let assets_root = find_assets_root(&paths[0]).unwrap_or_else(|| {
                let rw_assets = rw_path.join("Assets");
                if rw_assets.is_dir() {
                    rw_assets
                } else {
                    paths[0]
                        .parent()
                        .and_then(Path::parent)
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| paths[0].clone())
                }
            });

            let filter = handle
                .upgrade()
                .map(|w| filter_to_kind(w.get_current_filter()))
                .unwrap_or(None);

            let generation_id = audit_generation.fetch_add(1, Ordering::SeqCst) + 1;
            let generation = audit_generation.clone();
            let thread_handle = handle.clone();
            let thread_state = state.clone();
            let ap_cache = ApArchiveCache::for_audit();

            std::thread::spawn(move || {
                let _busy = busy_guard;

                let progress_handle = thread_handle.clone();
                let progress_gen = generation.clone();
                let progress_cb: Arc<dyn Fn(usize, usize) + Send + Sync> =
                    Arc::new(move |done, total| {
                        if progress_gen.load(Ordering::Relaxed) != generation_id {
                            return;
                        }
                        let h = progress_handle.clone();
                        let gen_inner = progress_gen.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if gen_inner.load(Ordering::Relaxed) != generation_id {
                                return;
                            }
                            if let Some(w) = h.upgrade() {
                                let progress = if total > 0 {
                                    done as f32 / total as f32
                                } else {
                                    0.0
                                };
                                w.set_scan_progress(progress);
                                let template = crate::gettext!("Scanning files: {} / {}...");
                                w.set_scan_status_text(
                                    template
                                        .replacen("{}", &done.to_string(), 1)
                                        .replacen("{}", &total.to_string(), 1)
                                        .into(),
                                );
                            }
                        });
                    });

                let audit_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    audit_folders_with_progress(
                        &paths,
                        &assets_root,
                        max_threads,
                        &ap_cache,
                        Some(progress_cb),deep,
                    )
                }));

                let (report, full_graph) = match audit_result {
                    Ok(r) => r,
                    Err(panic) => {
                        let msg = if let Some(s) = panic.downcast_ref::<&str>() {
                            (*s).to_string()
                        } else if let Some(s) = panic.downcast_ref::<String>() {
                            s.clone()
                        } else {
                            "unknown panic".to_string()
                        };
                        eprintln!("[Auditor] panic during audit: {msg}");
                        let h = thread_handle.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = h.upgrade() {
                                w.set_scan_status_text(
                                    crate::gettext!("Check failure: {}", msg).into(),
                                );
                                w.set_is_scanning(false);
                            }
                        });
                        return;
                    }
                };

                if generation.load(Ordering::SeqCst) != generation_id {
                    return;
                }

                let stats = report.stats.summary();
                let all_items = Arc::new(report.broken_references);
                let total_issues = all_items.iter().filter(|r|r.kind.missing()||matches!(r.kind,AssetResourceKind::Unused|AssetResourceKind::Unchecked)).count();
                let counts = CategoryCounts::from_items(&all_items);

                let (col, asc) = thread_state
                    .lock()
                    .map(|s| (s.sort_col, s.sort_asc))
                    .unwrap_or((0, true));

                let mut display_items = filter_items(&all_items, filter);
                sort_items(&all_items, &mut display_items, col, asc);

                if let Ok(mut s) = thread_state.lock() {
                    s.all_items = all_items.clone();
                    s.display_items = display_items.clone();
                    s.dependency_graph = report.dependency_graph;
                    s.full_asset_graph = full_graph;
                    s.is_scan_completed = true;
                }

                if generation.load(Ordering::SeqCst) != generation_id {
                    return;
                }

                let h = thread_handle;
                let _ = slint::invoke_from_event_loop(move || {
                    if generation.load(Ordering::Relaxed) != generation_id {
                        return;
                    }
                    if let Some(w) = h.upgrade() {
                        w.set_filtered_rows(map_broken_resources_to_ui(all_items, display_items));
                        w.set_scan_progress(1.0);
                        let final_msg = if total_issues == 0 {
                            crate::gettext!("Check completed: no missing or corrupted files.")
                        } else {
                            crate::gettext!("Check completed. Found problems: {}.", total_issues)
                        };
                        w.set_scan_status_text(final_msg.into());
                        w.set_scan_stats(stats.into());
                        clear_selection(&w);
                        w.set_count_all(counts.all);
                        w.set_count_geometry(counts.geometry);
                        w.set_count_textures(counts.textures);
                        w.set_count_scripts(counts.scripts);
                        w.set_count_sounds(counts.sounds);
                        w.set_count_children(counts.children);
                        w.set_count_dead(counts.dead);
                        w.set_count_missing(counts.missing);
                        w.set_count_animation(counts.animation);
                        w.set_count_used(counts.used);
                        w.set_count_external(counts.external);
                        w.set_count_dynamic(counts.dynamic);
                        w.set_count_possible(counts.possible);
                        w.set_count_unchecked(counts.unchecked);
                        w.set_count_blueprints(counts.blueprints);
                        w.set_count_warnings(counts.warnings);
                        w.set_is_scanning(false);
                        w.set_is_scan_completed(true);
                    }
                });
            });
        });
    }

    fn bind_filter_and_sort(&self) {
        {
            let handle = self.weak.clone();
            let state = self.state.clone();
            self.window.on_filter_changed(move |filter| {
                let Some(w) = handle.upgrade() else { return };
                let Ok(mut s) = state.lock() else { return };

                let mut items = filter_items(&s.all_items, filter_to_kind(filter));
                sort_items(&s.all_items, &mut items, s.sort_col, s.sort_asc);
                s.display_items = items.clone();
                let rows_model = map_broken_resources_to_ui(s.all_items.clone(), items);
                drop(s);

                w.set_current_filter(filter);
                w.set_filtered_rows(rows_model);
                clear_selection(&w);
            });
        }

        {
            let handle = self.weak.clone();
            let state = self.state.clone();
            self.window.on_sort_column(move |col| {
                let Some(w) = handle.upgrade() else { return };
                let Ok(mut s) = state.lock() else { return };

                let col = col as usize;
                if s.sort_col == col {
                    s.sort_asc = !s.sort_asc;
                } else {
                    s.sort_col = col;
                    s.sort_asc = true;
                }

                let col_now = s.sort_col;
                let asc_now = s.sort_asc;
                let all = s.all_items.clone();
                sort_items(&all, &mut s.display_items, col_now, asc_now);
                let rows_model = map_broken_resources_to_ui(all, s.display_items.clone());
                drop(s);

                w.set_sort_col(col_now as i32);
                w.set_sort_ascending(asc_now);
                w.set_filtered_rows(rows_model);
                clear_selection(&w);
            });
        }
    }

    fn bind_row_selected(&self) {
        let state = self.state.clone();
        let handle = self.weak.clone();

        self.window.on_row_selected(move |row| {
            let Some(w) = handle.upgrade() else { return };
            if row < 0 {
                clear_selection(&w);
                return;
            }

            let item = state
                .lock()
                .ok()
                .and_then(|s| s.displayed(row as usize).cloned());
            let Some(item) = item else {
                clear_selection(&w);
                return;
            };
            let path = primary_item_path(&item);
            let exists = path.is_file();
            w.set_editor_status("".into());
            w.set_links_expanded(false);
            w.set_selected_path(path.to_string_lossy().as_ref().into());
            w.set_structural_issue(item.reason.starts_with("TSC|"));
            w.set_xml_example("".into());
            w.set_example_guide("".into());
            w.set_details_expanded(false);
            if matches!(
                item.kind,
                AssetResourceKind::Unchecked | AssetResourceKind::StructureWarning
            ) {
                let info = super::diagnostics::explain(path, &item.reason);
                w.set_selected_reason(info.explanation.into());
                w.set_technical_error(
                    item.reason
                        .strip_prefix("TSC|")
                        .unwrap_or(&item.reason)
                        .into(),
                );
            } else {
                w.set_selected_reason("".into());
                w.set_technical_error("".into());
            }
            w.set_can_reveal(exists);
            w.set_can_edit(exists && editable(path));
            w.set_selected_row_index(row);
            w.set_incoming_refs(map_incoming_refs_to_ui(&item));
            w.set_is_selected_texture(is_existing_texture(path));
            w.set_has_missing_file_selected(item.kind.missing());
        });
    }

    fn bind_graphs(&self) {
        {
            let state = self.state.clone();
            let handle = self.weak.clone();
            self.window.on_show_graph_clicked(move || {
                let Some(w) = handle.upgrade() else { return };
                let row = w.get_selected_row_index();
                if row < 0 {
                    return;
                }
                let extracted = state.lock().ok().and_then(|s| {
                    let item = s.displayed(row as usize)?;
                    let np = normalize_path(primary_item_path(item));
                    let key = dependency_key(&np);
                    let incoming = s.dependency_graph.neighbours(&key, true);
                    let outgoing = s.dependency_graph.neighbours(&key, false);
                    let missing_refs = if item.kind.missing()
                        && !item.expected_path.as_os_str().is_empty()
                        && !item.expected_path.is_file()
                    {
                        vec![item.expected_path.clone()]
                    } else {
                        Vec::new()
                    };
                    Some((np, incoming, outgoing, missing_refs))
                });
                let Some((selected_path, incoming, outgoing, missing_refs)) = extracted else {
                    return;
                };
                let thread_handle = handle.clone();
                std::thread::spawn(move || {
                    if let Err(e) = open_dependency_graph_in_browser(
                        &selected_path,
                        &incoming,
                        &outgoing,
                        &missing_refs,
                    ) {
                        let msg = crate::gettext!("Failed to open dependency graph: {}", e);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = thread_handle.upgrade() {
                                w.set_editor_status(msg.into());
                            }
                        });
                    }
                });
            });
        }

        {
            let state = self.state.clone();
            let handle = self.weak.clone();
            self.window.on_open_full_graph(move || {
                let thread_handle = handle.clone();
                let state_clone = state.clone();
                std::thread::spawn(move || {
                    let extracted = state_clone
                        .lock()
                        .ok()
                        .filter(|s| s.is_scan_completed)
                        .map(|s| s.full_asset_graph.clone());
                    let Some(full_graph) = extracted else {
                        return;
                    };
                    if let Err(e) = generate_full_directory_graph(&full_graph, Path::new("")) {
                        let msg = crate::gettext!("Failed to build full graph: {}", e);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = thread_handle.upgrade() {
                                w.set_editor_status(msg.into());
                            }
                        });
                    }
                });
            });
        }
    }

    fn bind_file_actions(&self) {
        let handle = self.weak.clone();
        self.window.on_request_example(move ||{
            let Some(w)=handle.upgrade() else{return};
            if !w.get_can_edit() || !w.get_technical_error().contains("/iBlueprintLibrary-cAbsoluteBlueprintID/BlueprintID") {return;}
            let path=w.get_selected_path().to_string();
            let handle=handle.clone();
            std::thread::spawn(move ||{
                let Ok(bytes)=std::fs::read(&path) else{return};
                let Some(hint)=crate::common::serz::guidance::child_suggestion(&bytes) else{return};
                let _=slint::invoke_from_event_loop(move ||{
                    if let Some(w)=handle.upgrade() && w.get_selected_path().as_str()==path && w.get_structural_issue(){
                        w.set_example_guide(crate::gettext!("Find ChildName “{}”. Replace only the outer <BlueprintID> block between </ChildName> and <Matrix>. The example uses the nested path and removes the misplaced texture wrappers. Keep the render component, matrix and child ID unchanged. Verify the target before saving.",hint.child).into());
                        w.set_xml_example(hint.xml.into());
                    }
                });
            });
        });
        let handle = self.weak.clone();
        self.window.on_copy_example(move || {
            let Some(w) = handle.upgrade() else { return };
            let text = w.get_xml_example();
            if text.is_empty() {
                return;
            }
            let msg =
                match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.to_string())) {
                    Ok(()) => crate::gettext!("XML example copied"),
                    Err(e) => e.to_string(),
                };
            w.set_editor_status(msg.into());
        });
        let handle = self.weak.clone();
        self.window.on_copy_source(move || {
            let Some(w) = handle.upgrade() else { return };
            let path = w.get_selected_path();
            if path.is_empty() {
                return;
            }
            let status =
                match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(path.to_string())) {
                    Ok(()) => crate::gettext!("Path copied"),
                    Err(e) => e.to_string(),
                };
            w.set_editor_status(status.into());
        });
        let handle = self.weak.clone();
        self.window.on_edit_source(move || {
            let Some(w) = handle.upgrade() else { return };
            if !w.get_can_edit() {
                return;
            }
            let path = PathBuf::from(w.get_selected_path().as_str());
            if !path.is_file() || !editable(&path) {
                w.set_editor_status(crate::gettext!("File not found").into());
                return;
            }
            let weak = handle.clone();
            w.set_editor_status(crate::gettext!("Opening editor…").into());
            std::thread::spawn(move || {
                let selected = path.clone();
                let notify = move |result: Result<String, String>| {
                    let weak = weak.clone();
                    let selected = selected.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak.upgrade()
                            && w.get_selected_path().as_str() == selected.to_string_lossy()
                        {
                            w.set_editor_status(result.unwrap_or_else(|e| e).into());
                        }
                    });
                };
                if external_editor::uses_structured_serz_xml(&path) {
                    if let Err(e) =
                        external_editor::open_and_sync_with_vscode(&path, notify.clone())
                    {
                        notify(Err(e))
                    } else {
                        notify(Ok(String::new()))
                    }
                } else {
                    notify(external_editor::launch_editor(&path, false).map(|_| String::new()));
                }
            });
        });

        {
            let state = self.state.clone();
            let app = self.app.clone();
            self.window.on_open_missing_target_folder(move |row| {
                if row < 0 {
                    return;
                }
                let target_path = state.lock().ok().and_then(|s| {
                    s.displayed(row as usize)
                        .map(|item| item.expected_path.clone())
                });
                if let Some(path) = target_path
                    && let Some(dir) = path.ancestors().skip(1).find(|d| d.is_dir())
                {
                    if let Ok(mut app) = app.lock() {
                        app.log_event(
                            crate::gettext!("Parent folder opened in explorer: {}.", dir.display()),
                            LogLevel::Info,
                        );
                        crate::schedule_ui_sync();
                    }
                    println!("[Auditor] Opening existing parent folder: {dir:?}");
                    #[cfg(windows)]
                    open_in_explorer(dir);
                }
            });
        }

        {
            let app = self.app.clone();
            self.window.on_open_reference(move |path| {
                let path = PathBuf::from(path.as_str());
                if path.as_os_str().is_empty() {
                    return;
                }
                if let Ok(mut app) = app.lock() {
                    app.log_event(
                        crate::gettext!("File opened in explorer: {}.", path.display()),
                        LogLevel::Info,
                    );
                    crate::schedule_ui_sync();
                }
                println!("[Auditor] Opening referenced file: {path:?}");
                #[cfg(windows)]
                open_in_explorer(&path);
            });
        }
    }
}

#[derive(Default)]
struct CategoryCounts {
    all: i32,
    geometry: i32,
    textures: i32,
    scripts: i32,
    sounds: i32,
    children: i32,
    dead: i32,
    missing: i32,
    animation: i32,
    used: i32,
    external: i32,
    dynamic: i32,
    possible: i32,
    unchecked: i32,
    blueprints: i32,
    warnings: i32,
}

impl CategoryCounts {
    fn from_items(items: &[BrokenResourceRef]) -> Self {
        let mut counts = Self {
            all: items.len() as i32,
            ..Self::default()
        };
        for item in items {
            counts.missing += i32::from(item.kind.missing());
            match item.kind {
                AssetResourceKind::Used => counts.used += 1,
                AssetResourceKind::External => counts.external += 1,
                AssetResourceKind::Dynamic => counts.dynamic += 1,
                AssetResourceKind::Possible => counts.possible += 1,
                AssetResourceKind::Unchecked => counts.unchecked += 1,
                AssetResourceKind::StructureWarning => counts.warnings += 1,
                AssetResourceKind::Blueprint => {
                    counts.blueprints += 1;
                    counts.all -= 1;
                }
                AssetResourceKind::Animation => counts.animation += 1,
                AssetResourceKind::Geometry => counts.geometry += 1,
                AssetResourceKind::Texture => counts.textures += 1,
                AssetResourceKind::Script => counts.scripts += 1,
                AssetResourceKind::Sound => counts.sounds += 1,
                AssetResourceKind::ChildBlueprint => counts.children += 1,
                AssetResourceKind::Unused => counts.dead += 1,
                _ => {}
            }
        }
        counts
    }
}

fn clear_selection(w: &FolderAuditorWindow) {
    w.set_selected_row_index(-1);
    w.set_is_selected_texture(false);
    w.set_has_missing_file_selected(false);
    w.set_incoming_refs(slint::ModelRc::new(
        slint::VecModel::<crate::RefLinkItem>::default(),
    ));
    w.set_selected_path("".into());
    w.set_structural_issue(false);
    w.set_xml_example("".into());
    w.set_example_guide("".into());
    w.set_details_expanded(false);
    w.set_technical_error("".into());
    w.set_selected_reason("".into());
    w.set_can_edit(false);
    w.set_can_reveal(false);
    w.set_editor_status("".into());
    w.set_links_expanded(false);
}

fn editable(path: &Path) -> bool {
    external_editor::uses_structured_serz_xml(path)
        || path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lua") || e.eq_ignore_ascii_case("xml"))
}

fn primary_item_path(item: &BrokenResourceRef) -> &Path {
    if item.kind == AssetResourceKind::Unused {
        &item.expected_path
    } else {
        &item.parent_file
    }
}

fn dependency_key(path: &Path) -> PathBuf {
    let np = normalize_path(path);
    PathBuf::from(np.to_string_lossy().to_lowercase())
}

fn is_existing_texture(path: &Path) -> bool {
    let is_tex_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tgpcdx") || e.eq_ignore_ascii_case("dds"));
    is_tex_ext && path.is_file()
}

fn map_incoming_refs_to_ui(item: &BrokenResourceRef) -> slint::ModelRc<crate::RefLinkItem> {
    if item.kind == AssetResourceKind::Unused || item.all_parents.is_empty() {
        return Default::default();
    }
    let mut parents: Vec<&PathBuf> = item.all_parents.iter().collect();
    parents.sort_by(|a, b| {
        a.to_string_lossy()
            .to_ascii_lowercase()
            .cmp(&b.to_string_lossy().to_ascii_lowercase())
    });

    let rows: Vec<crate::RefLinkItem> = parents
        .into_iter()
        .map(|p| crate::RefLinkItem {
            display: to_assets_relative_display(p).into(),
            path: p.to_string_lossy().into_owned().into(),
        })
        .collect();

    slint::ModelRc::new(slint::VecModel::from(rows))
}

fn split_source_display(display: &str) -> (String, String) {
    match display.rfind(['\\', '/']) {
        Some(idx) => (display[..=idx].to_owned(), display[idx + 1..].to_owned()),
        None => (String::new(), display.to_owned()),
    }
}

fn filter_to_kind(filter: crate::AuditorFilter) -> Option<AssetResourceKind> {
    match filter {
        crate::AuditorFilter::All => None,
        crate::AuditorFilter::Warnings => Some(AssetResourceKind::StructureWarning),
        crate::AuditorFilter::Blueprints => Some(AssetResourceKind::Blueprint),
        crate::AuditorFilter::Geometry => Some(AssetResourceKind::Geometry),
        crate::AuditorFilter::Texture => Some(AssetResourceKind::Texture),
        crate::AuditorFilter::Animation => Some(AssetResourceKind::Animation),
        crate::AuditorFilter::Script => Some(AssetResourceKind::Script),
        crate::AuditorFilter::Sound => Some(AssetResourceKind::Sound),
        crate::AuditorFilter::ChildBlueprint => Some(AssetResourceKind::ChildBlueprint),
        crate::AuditorFilter::Missing => Some(AssetResourceKind::Missing),
        crate::AuditorFilter::Used => Some(AssetResourceKind::Used),
        crate::AuditorFilter::External => Some(AssetResourceKind::External),
        crate::AuditorFilter::Dynamic => Some(AssetResourceKind::Dynamic),
        crate::AuditorFilter::Possible => Some(AssetResourceKind::Possible),
        crate::AuditorFilter::Unchecked => Some(AssetResourceKind::Unchecked),
        crate::AuditorFilter::Unused => Some(AssetResourceKind::Unused),
    }
}

fn map_broken_resources_to_ui(
    items: Arc<Vec<BrokenResourceRef>>,
    indices: Vec<usize>,
) -> slint::ModelRc<crate::BrokenResourceItem> {
    let order: Vec<_> = indices.into_iter().enumerate().collect();
    slint::ModelRc::new(slint::VecModel::from(order).map(move |(idx, i)| {
        let r = &items[i];
        let is_dead = r.kind == AssetResourceKind::Unused;
        let parent_display = to_assets_relative_display(&r.parent_file);
        let (source_dir, source_name) = split_source_display(&parent_display);
        crate::BrokenResourceItem {
            id: idx as i32,
            is_issue: r.kind.missing() || r.kind == AssetResourceKind::Unchecked,
            kind_str: crate::gettext!(r.kind.label()).into(),
            expected_path: if matches!(
                r.kind,
                AssetResourceKind::Unchecked | AssetResourceKind::StructureWarning
            ) {
                super::diagnostics::explain(&r.parent_file, &r.reason)
                    .title
                    .into()
            } else if !r.kind.missing() {
                crate::gettext!(&r.reason).into()
            } else {
                to_assets_relative_display(&r.expected_path).into()
            },
            source_dir: source_dir.into(),
            source_name: source_name.into(),
            sources_count: r.all_parents.len() as i32,
            is_dead,
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn whole_assets_folder_is_detected_and_allowed() {
        let dir = tempdir().unwrap();
        let assets = dir.path().join("Assets");
        let product = assets.join("Kuju").join("RailSimulator");
        fs::create_dir_all(&product).unwrap();

        assert!(is_whole_assets_folder(&assets));
        assert!(!is_whole_assets_folder(&product));
        assert_eq!(validate_audit_folder(&assets).unwrap(), assets);
        assert!(validate_audit_folder(&product).is_ok());
    }

    #[test]
    fn folder_outside_assets_is_rejected() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("NotAssets");
        fs::create_dir_all(&outside).unwrap();

        assert!(validate_audit_folder(&outside).is_err());
        assert!(!is_whole_assets_folder(&outside));
    }

    #[test]
    fn source_display_is_split_into_dir_and_file() {
        assert_eq!(
            split_source_display(r"Assets\RSSLO_Routes\Stuttgart_Ulm\Weather\file.bin"),
            (
                r"Assets\RSSLO_Routes\Stuttgart_Ulm\Weather\".to_string(),
                "file.bin".to_string()
            )
        );
        assert_eq!(
            split_source_display("file.bin"),
            (String::new(), "file.bin".to_string())
        );
    }
}
