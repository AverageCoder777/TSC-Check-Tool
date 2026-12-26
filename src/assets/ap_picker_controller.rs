use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, Model, ModelExt, ModelRc, VecModel, Weak};

use crate::ApAssetPickerWindow;
use crate::app::app_controller::CheckerApp;
use crate::common::domain;
#[derive(Clone)]
pub struct ApPickerState {
    pub archive_path: PathBuf,
    pub missing: domain::MissingAsset,
    pub result_revision: u64,
    pub search_keys: Vec<String>,
}

pub struct ApPickerController {
    pub window: ApAssetPickerWindow,
    pub weak: Weak<ApAssetPickerWindow>,
    pub app: Arc<Mutex<CheckerApp>>,
    pub state: Arc<Mutex<Option<ApPickerState>>>,
}

impl ApPickerController {
    pub fn new(app: Arc<Mutex<CheckerApp>>) -> Self {
        let window = ApAssetPickerWindow::new().unwrap();
        let weak = window.as_weak();
        let state = Arc::new(Mutex::new(None));
        Self {
            window,
            weak,
            app,
            state,
        }
    }

    pub fn bind(&self) {
        self.bind_search();
        self.bind_select_and_cancel();
        self.bind_confirm_selection();
    }

    fn bind_search(&self) {
        let state = self.state.clone();
        let handle = self.weak.clone();
        self.window.on_search_changed(move |query| {
            let Some(pw) = handle.upgrade() else { return };
            let query = query.trim().to_lowercase();
            let entries = pw.get_entries();
            let model = if query.is_empty() {
                entries
            } else {
                let Ok(guard) = state.lock() else { return };
                let Some(s) = guard.as_ref() else { return };
                let indices: Vec<_> = s
                    .search_keys
                    .iter()
                    .enumerate()
                    .filter(|(_, key)| key.contains(&query))
                    .map(|(i, _)| i)
                    .collect();
                ModelRc::new(
                    VecModel::from(indices).map(move |i| entries.row_data(i).unwrap_or_default()),
                )
            };
            pw.set_filtered_entries(model);
            pw.set_selected_index(-1);
        });
    }

    fn bind_select_and_cancel(&self) {
        {
            let handle = self.weak.clone();
            self.window.on_select_entry(move |idx| {
                if let Some(pw) = handle.upgrade() {
                    pw.set_selected_index(idx);
                }
            });
        }
        {
            let handle = self.weak.clone();
            self.window.on_cancel(move || {
                if let Some(pw) = handle.upgrade() {
                    pw.set_extracting(false);
                    let _ = pw.hide();
                }
            });
        }
    }

    fn bind_confirm_selection(&self) {
        let state = self.state.clone();
        let handle = self.weak.clone();
        let app = self.app.clone();

        self.window.on_confirm_selection(move || {
            let Some(pw) = handle.upgrade() else { return };
            if pw.get_extracting() {
                return;
            }
            let idx = pw.get_selected_index();
            if idx < 0 {
                return;
            }
            let Some(entry) = pw
                .get_filtered_entries()
                .row_data(idx as usize)
                .map(|v| v.to_string())
            else {
                return;
            };
            let Some((archive_path, missing, revision)) = state.lock().ok().and_then(|guard| {
                let s = guard.as_ref()?;
                Some((s.archive_path.clone(), s.missing.clone(), s.result_revision))
            }) else {
                return;
            };

            if let Ok(mut app) = app.lock()
                && app.result_revision == revision
                && Path::new(&entry)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("bin"))
            {
                app.start_asset_replacement(missing, archive_path, false, entry, BTreeMap::new());
                let _ = pw.hide();
            }
        });
    }
}
