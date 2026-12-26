use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use slint::{ComponentHandle, Weak};

use super::decode::{ChannelMode, apply_channel_mode, decode_mip_to_rgba};
use super::inspect::{load_tgpcdx_bundle, restore_tgpcdx_from_backup, texture_info_text_with_view};
use super::serz_parse::ImageMip;
use super::{
    TextureInfo, backups, convert_dds_to_tgpcdx_report, export_tgpcdx_to_dds, rename_texture,
    rgba_to_slint_image,
};
use crate::app::LogLevel;
use crate::auditor::AuditorController;
use crate::common::external_editor;
use crate::{AuditorState, MainWindow, TextureViewerWindow, log_event};

pub type LoadedTexture = (u32, u32, Vec<u8>, PathBuf);
pub type SharedTextureState = Arc<Mutex<Option<LoadedTexture>>>;

struct ViewerState {
    index: usize,
    path: PathBuf,
    mips: Vec<ImageMip>,
    current_mip: usize,
    current_rgba: Arc<Vec<u8>>,
    channel_mode: ChannelMode,
    info: Option<TextureInfo>,
}

type SharedViewerState = Arc<Mutex<Option<ViewerState>>>;

struct TextureSnapshot {
    index: usize,
    mip: usize,
    labels: Vec<String>,
    backups: Vec<String>,
    path: PathBuf,
    mips: Vec<ImageMip>,
    width: u32,
    height: u32,
    rgba: Arc<Vec<u8>>,
    preview_rgba: Vec<u8>,
    info: Option<TextureInfo>,
    info_text: String,
    name: String,
    writable: bool,
}

pub struct TextureController {
    pub window: TextureViewerWindow,
    pub weak: Weak<TextureViewerWindow>,
    pub tex_state: SharedTextureState,
    viewer_state: SharedViewerState,
    pub preview_generation: Arc<AtomicU64>,
    pub auditor_state: Arc<Mutex<AuditorState>>,
}

impl TextureController {
    pub fn new(auditor_state: Arc<Mutex<AuditorState>>) -> Self {
        let window = TextureViewerWindow::new().unwrap();
        let weak = window.as_weak();
        Self {
            window,
            weak,
            tex_state: Arc::new(Mutex::new(None)),
            viewer_state: Arc::new(Mutex::new(None)),
            preview_generation: Arc::new(AtomicU64::new(0)),
            auditor_state,
        }
    }

    pub fn bind(&self, auditor: &AuditorController) {
        self.bind_preview(auditor);
        self.bind_buttons();
    }

    pub fn bind_buttons(&self) {
        self.bind_editor();
        self.bind_view_controls();
        self.bind_dds_actions();
        self.bind_edits();
        self.bind_pixel_probe();
    }

    fn bind_preview(&self, auditor: &AuditorController) {
        let auditor_state = self.auditor_state.clone();
        let tex_state = self.tex_state.clone();
        let viewer_state = self.viewer_state.clone();
        let viewer_weak = self.weak.clone();
        let ui_weak = crate::UI_WEAK.get().cloned();
        let preview_generation = self.preview_generation.clone();

        auditor.window.on_preview_texture(move |row| {
            if row < 0 {
                return;
            }
            if let Some(v) = viewer_weak.upgrade()
                && (v.get_dirty() || v.get_busy())
            {
                let _ = v.show();
                return;
            }
            let target_item = auditor_state
                .lock()
                .ok()
                .and_then(|g| g.displayed(row as usize).cloned());
            let Some(item) = target_item else { return };

            let path = if is_tgpcdx_file(&item.expected_path) {
                item.expected_path
            } else if is_tgpcdx_file(&item.parent_file) {
                item.parent_file
            } else {
                return;
            };

            let generation_id = preview_generation.fetch_add(1, Ordering::AcqRel) + 1;
            let gen_ref = preview_generation.clone();
            let tex_state = tex_state.clone();
            let viewer_state = viewer_state.clone();
            let viewer_weak = viewer_weak.clone();
            let ui_weak = ui_weak.clone();

            thread::spawn(move || {
                if gen_ref.load(Ordering::Acquire) != generation_id {
                    return;
                }
                let snapshot = match load_texture_snapshot(&path, ChannelMode::Rgb) {
                    Ok(s) => s,
                    Err(e) => {
                        let msg =
                            crate::gettext!("Failed to open texture {}: {}", path.display(), e);
                        notify(&viewer_weak, &ui_weak, &msg, LogLevel::Error);
                        return;
                    }
                };
                if gen_ref.load(Ordering::Acquire) != generation_id {
                    return;
                }

                let _ = slint::invoke_from_event_loop(move || {
                    if gen_ref.load(Ordering::Acquire) != generation_id {
                        return;
                    }
                    if let Some(v) = viewer_weak.upgrade() {
                        if v.get_dirty() || v.get_busy() {
                            return;
                        }
                        store_snapshot(&tex_state, &viewer_state, &snapshot, ChannelMode::Rgb);
                        apply_texture_to_viewer(&v, &snapshot, true);
                        let _ = v.show();
                    }
                });
            });
        });
    }

    fn bind_editor(&self) {
        let viewer_weak = self.weak.clone();
        let tex_state = self.tex_state.clone();
        let viewer_state = self.viewer_state.clone();
        let preview_gen = self.preview_generation.clone();
        let ui_weak = crate::UI_WEAK.get().cloned();

        self.window.on_open_in_editor(move || {
            let Some(path) = current_texture_path(&viewer_state) else {
                notify(
                    &viewer_weak,
                    &ui_weak,
                    &crate::gettext!("There is no loaded texture to open in editor."),
                    LogLevel::Warning,
                );
                return;
            };
            let gen_at_start = preview_gen.load(Ordering::Acquire);
            let cb_path = path.clone();
            let cb_viewer = viewer_weak.clone();
            let cb_ui = ui_weak.clone();
            let cb_tex = tex_state.clone();
            let cb_state = viewer_state.clone();
            let cb_gen = preview_gen.clone();

            if let Err(error) =
                external_editor::open_and_sync_with_vscode(&path, move |result| match result {
                    Ok(message) => {
                        if cb_gen.load(Ordering::Acquire) != gen_at_start {
                            return;
                        }
                        let Some((mode, index, mip)) = cb_state.lock().ok().and_then(|g| {
                            g.as_ref().map(|s| (s.channel_mode, s.index, s.current_mip))
                        }) else {
                            return;
                        };
                        match load_selected(&cb_path, mode, index, mip) {
                            Ok(snapshot) => {
                                let (tex, state, generation) =
                                    (cb_tex.clone(), cb_state.clone(), cb_gen.clone());
                                notify(&cb_viewer, &cb_ui, &message, LogLevel::Info);
                                let vw = cb_viewer.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(v) = vw.upgrade() {
                                        if generation.load(Ordering::Acquire) != gen_at_start
                                            || v.get_dirty()
                                        {
                                            return;
                                        }
                                        store_snapshot(&tex, &state, &snapshot, mode);
                                        apply_texture_to_viewer(&v, &snapshot, false);
                                    }
                                });
                            }
                            Err(error) => {
                                let msg = crate::gettext!(
                                    "File changed, but preview could not be updated: {}",
                                    error
                                );
                                notify(&cb_viewer, &cb_ui, &msg, LogLevel::Error);
                            }
                        }
                    }
                    Err(error) => {
                        let msg = crate::gettext!("Editor error: {}", error);
                        notify(&cb_viewer, &cb_ui, &msg, LogLevel::Error);
                    }
                })
            {
                let msg = crate::gettext!("Failed to open file in editor: {}", error);
                notify(&viewer_weak, &ui_weak, &msg, LogLevel::Error);
            }
        });
    }

    fn bind_view_controls(&self) {
        // Переключение режима каналов (RGB / RGBA / Alpha / R / G / B) в фоновом потоке
        let viewer_weak = self.weak.clone();
        let viewer_state = self.viewer_state.clone();
        let preview_gen = self.preview_generation.clone();
        self.window.on_select_channel(move |index| {
            let Some(v) = viewer_weak.upgrade() else {
                return;
            };
            let next_mode = ChannelMode::from_index(index);
            v.set_channel_mode(next_mode.as_index());

            let gen_id = preview_gen.fetch_add(1, Ordering::AcqRel) + 1;
            let (rgba, w, h, info_text) = {
                let Ok(mut guard) = viewer_state.lock() else {
                    return;
                };
                let Some(st) = guard.as_mut() else { return };
                st.channel_mode = next_mode;
                let mip = &st.mips[st.current_mip];
                let info_text = format_info_text(
                    st.info.as_ref(),
                    &st.path,
                    next_mode,
                    st.current_mip,
                    mip.width,
                    mip.height,
                );
                (st.current_rgba.clone(), mip.width, mip.height, info_text)
            };

            let vw = viewer_weak.clone();
            let gen_ref = preview_gen.clone();
            thread::spawn(move || {
                let preview = apply_channel_mode(&rgba, next_mode).into_owned();
                if gen_ref.load(Ordering::Acquire) != gen_id {
                    return;
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if gen_ref.load(Ordering::Acquire) != gen_id {
                        return;
                    }
                    if let Some(v) = vw.upgrade() {
                        v.set_texture_image(rgba_to_slint_image(w, h, &preview));
                        v.set_info_text(info_text.into());
                    }
                });
            });
        });

        // Выбор уровня мипмапа (+1 / -1)
        let viewer_weak_mip = self.weak.clone();
        let tex_state_mip = self.tex_state.clone();
        let viewer_state_mip = self.viewer_state.clone();
        let preview_gen_mip = self.preview_generation.clone();
        let ui_weak_mip = crate::UI_WEAK.get().cloned();
        self.window.on_step_mip(move |delta| {
            let gen_id = preview_gen_mip.fetch_add(1, Ordering::AcqRel) + 1;
            let (target_mip, mip_index, mip_count, mode, path, info) = {
                let Ok(guard) = viewer_state_mip.lock() else {
                    return;
                };
                let Some(st) = guard.as_ref() else { return };
                if st.mips.len() <= 1 {
                    return;
                }
                let next_idx = (st.current_mip as i32 + delta)
                    .clamp(0, st.mips.len().saturating_sub(1) as i32)
                    as usize;
                if next_idx == st.current_mip {
                    return;
                }
                (
                    st.mips[next_idx].clone(),
                    next_idx,
                    st.mips.len(),
                    st.channel_mode,
                    st.path.clone(),
                    st.info.clone(),
                )
            };

            let vw = viewer_weak_mip.clone();
            let uiw = ui_weak_mip.clone();
            let tex_state = tex_state_mip.clone();
            let viewer_state = viewer_state_mip.clone();
            let gen_ref = preview_gen_mip.clone();

            thread::spawn(move || {
                let rgba = match decode_mip_to_rgba(&target_mip) {
                    Ok(r) => Arc::new(r),
                    Err(e) => {
                        let msg = crate::gettext!("Failed to decode mip #{}: {}", mip_index, e);
                        notify(&vw, &uiw, &msg, LogLevel::Error);
                        return;
                    }
                };
                let preview = apply_channel_mode(&rgba, mode).into_owned();
                if gen_ref.load(Ordering::Acquire) != gen_id {
                    return;
                }

                let raw = (*rgba).clone();
                let info_text = format_info_text(
                    info.as_ref(),
                    &path,
                    mode,
                    mip_index,
                    target_mip.width,
                    target_mip.height,
                );
                let mip_label = format!(
                    "Mip {}/{} ({}×{})",
                    mip_index + 1,
                    mip_count,
                    target_mip.width,
                    target_mip.height
                );

                let _ = slint::invoke_from_event_loop(move || {
                    if gen_ref.load(Ordering::Acquire) != gen_id {
                        return;
                    }
                    if let Some(v) = vw.upgrade() {
                        if let Ok(mut guard) = viewer_state.lock()
                            && let Some(st) = guard.as_mut()
                        {
                            st.current_mip = mip_index;
                            st.current_rgba = rgba;
                        }
                        if let Ok(mut ts) = tex_state.lock() {
                            *ts = Some((target_mip.width, target_mip.height, raw, path));
                        }
                        v.set_texture_image(rgba_to_slint_image(
                            target_mip.width,
                            target_mip.height,
                            &preview,
                        ));
                        v.set_texture_orig_width(target_mip.width as i32);
                        v.set_texture_orig_height(target_mip.height as i32);
                        v.set_mip_index(mip_index as i32);
                        v.set_mip_label(mip_label.into());
                        v.set_info_text(info_text.into());
                        v.set_pixel_info("".into());
                    }
                });
            });
        });
    }

    fn bind_dds_actions(&self) {
        // Экспорт в DDS
        let viewer_state = self.viewer_state.clone();
        let viewer_weak = self.weak.clone();
        let ui_weak = crate::UI_WEAK.get().cloned();
        self.window.on_export_dds(move || {
            let Some(path) = current_texture_path(&viewer_state) else {
                notify(
                    &viewer_weak,
                    &ui_weak,
                    &crate::gettext!("There is no loaded texture to export."),
                    LogLevel::Warning,
                );
                return;
            };
            let index = viewer_state
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|st| st.index))
                .unwrap_or(0);
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("texture");
            let Some(out) = rfd::FileDialog::new()
                .add_filter("DirectDraw Surface (*.dds)", &["dds"])
                .set_file_name(format!("{stem}.dds"))
                .save_file()
            else {
                return;
            };

            let vw = viewer_weak.clone();
            let uiw = ui_weak.clone();
            thread::spawn(move || {
                let (msg, level) = match export_tgpcdx_to_dds(&path, &out, index) {
                    Ok(()) => (
                        crate::gettext!("DDS exported: {}", out.display()),
                        LogLevel::Success,
                    ),
                    Err(e) => (
                        crate::gettext!("DDS export failure: {}", e),
                        LogLevel::Error,
                    ),
                };
                notify(&vw, &uiw, &msg, level);
            });
        });
    }

    fn bind_edits(&self) {
        let vw = self.weak.clone();
        let state = self.viewer_state.clone();
        let generation = self.preview_generation.clone();
        let tex = self.tex_state.clone();
        let ui = crate::UI_WEAK.get().cloned();
        let run = move |action: TextureAction| {
            let Some(v) = vw.upgrade() else { return };
            if v.get_busy() {
                return;
            }
            let (path, index, mip, mode, original) = {
                let Ok(guard) = state.lock() else { return };
                let Some(st) = guard.as_ref() else { return };
                (
                    st.path.clone(),
                    st.index,
                    st.current_mip,
                    st.channel_mode,
                    st.info.as_ref().map(|i| i.name.clone()),
                )
            };
            v.set_busy(true);
            let id = generation.fetch_add(1, Ordering::AcqRel) + 1;
            let (generation, vw, state, tex, ui) = (
                generation.clone(),
                vw.clone(),
                state.clone(),
                tex.clone(),
                ui.clone(),
            );
            thread::spawn(move || {
                let reset = !matches!(action, TextureAction::Rename(_));
                let result = (|| -> Result<_, String> {
                    let (selected, level, message) = match action {
                        TextureAction::Select(i) => (i, 0, String::new()),
                        TextureAction::Rename(name) => {
                            rename_texture(&path, index, original.as_deref(), &name)?;
                            (
                                index,
                                mip,
                                crate::gettext!("Internal texture name saved: {}", path.display()),
                            )
                        }
                        TextureAction::Restore(suffix) => {
                            restore_tgpcdx_from_backup(&path, &suffix)?;
                            (0, 0, crate::gettext!("Restored from {}", suffix))
                        }
                        TextureAction::Import(input) => {
                            let report = convert_dds_to_tgpcdx_report(
                                &input,
                                &path,
                                index,
                                original.as_deref(),
                            )?;
                            (
                                index,
                                0,
                                crate::ngettext!(
                                    "DDS imported: {0} ({1} mipmap, {2} B)",
                                    "DDS imported: {0} ({1} mipmaps, {2} B)",
                                    report.mip_count,
                                    report.dds_format,
                                    report.mip_count,
                                    report.total_bytes
                                ),
                            )
                        }
                    };
                    let snapshot = load_selected(&path, mode, selected, level).map_err(|e| {
                        if message.is_empty() {
                            e
                        } else {
                            crate::gettext!("File changed, but preview could not be updated: {}", e)
                        }
                    })?;
                    Ok((snapshot, message))
                })();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(v) = vw.upgrade() else { return };
                    v.set_busy(false);
                    if generation.load(Ordering::Acquire) != id {
                        return;
                    }
                    let (message, level) = match result {
                        Ok((snapshot, message)) => {
                            store_snapshot(&tex, &state, &snapshot, mode);
                            apply_texture_to_viewer(&v, &snapshot, false);
                            if reset {
                                v.invoke_fit_image();
                            }
                            (message, LogLevel::Success)
                        }
                        Err(e) => {
                            v.set_texture_index(index as i32);
                            (e, LogLevel::Error)
                        }
                    };
                    v.set_status_text(message.as_str().into());
                    if !message.is_empty()
                        && let Some(main) = ui.and_then(|w| w.upgrade())
                    {
                        log_event(&main, &message, level);
                    }
                });
            });
        };
        let select = run.clone();
        self.window.on_select_texture(move |index| {
            if index >= 0 {
                select(TextureAction::Select(index as usize))
            }
        });
        let rename = run.clone();
        self.window.on_save_texture_internal_name(move |name| {
            rename(TextureAction::Rename(name.to_string()))
        });
        let import = run.clone();
        self.window.on_replace_from_dds(move || {
            if let Some(input) = rfd::FileDialog::new()
                .add_filter("DirectDraw Surface (*.dds)", &["dds"])
                .pick_file()
            {
                import(TextureAction::Import(input))
            }
        });
        self.window.on_restore_backup(move |suffix| {
            if rfd::MessageDialog::new()
                .set_title(crate::gettext!("Restore .bak"))
                .set_description(crate::gettext!(
                    "Restore {}? The current file will be backed up first.",
                    suffix
                ))
                .set_buttons(rfd::MessageButtons::YesNo)
                .set_level(rfd::MessageLevel::Warning)
                .show()
                == rfd::MessageDialogResult::Yes
            {
                run(TextureAction::Restore(suffix.to_string()))
            }
        });
        let state = self.viewer_state.clone();
        let vw = self.weak.clone();
        self.window.on_texture_name_from_file(move || {
            let Some(v) = vw.upgrade() else { return };
            let Some(path) = current_texture_path(&state) else {
                return;
            };
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                return;
            };
            let name = v.get_texture_name();
            let prefix = name.rfind(['\\', '/']).map_or("", |i| &name[..=i]);
            v.set_texture_name(format!("{prefix}{stem}").into());
        });
    }

    fn bind_pixel_probe(&self) {
        let viewer_weak = self.weak.clone();
        let viewer_state = self.viewer_state.clone();
        self.window.on_probe_pixel(move |mx, my, vw, vh| {
            let Some(v) = viewer_weak.upgrade() else {
                return;
            };
            let zoom = v.get_zoom_factor();
            if zoom <= 0.0 {
                return;
            }
            let pan_x = v.get_pan_x();
            let pan_y = v.get_pan_y();

            let text = {
                let Ok(guard) = viewer_state.lock() else {
                    return;
                };
                let Some(st) = guard.as_ref() else { return };
                let mip = &st.mips[st.current_mip];
                let w = mip.width as f32;
                let h = mip.height as f32;
                let img_x = (vw - w * zoom) * 0.5 + pan_x;
                let img_y = (vh - h * zoom) * 0.5 + pan_y;
                let px = ((mx - img_x) / zoom).floor() as i64;
                let py = ((my - img_y) / zoom).floor() as i64;

                if px >= 0 && py >= 0 && (px as u32) < mip.width && (py as u32) < mip.height {
                    let offset = ((py as usize) * (mip.width as usize) + (px as usize)) * 4;
                    if let Some(&[r, g, b, a]) = st.current_rgba.get(offset..offset + 4) {
                        format!(
                            "X: {px}, Y: {py} | RGBA({r}, {g}, {b}, {a}) #{r:02X}{g:02X}{b:02X}{a:02X}"
                        )
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                }
            };
            v.set_pixel_info(text.into());
        });
    }
    pub fn load_file_sync(&self, path: &Path) -> Result<(), String> {
        let snapshot = load_texture_snapshot(path, ChannelMode::Rgb)?;
        store_snapshot(
            &self.tex_state,
            &self.viewer_state,
            &snapshot,
            ChannelMode::Rgb,
        );
        apply_texture_to_viewer(&self.window, &snapshot, true);
        Ok(())
    }
}

enum TextureAction {
    Select(usize),
    Rename(String),
    Import(PathBuf),
    Restore(String),
}

fn is_tgpcdx_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("tgpcdx"))
        && path.is_file()
}

fn current_texture_path(viewer_state: &SharedViewerState) -> Option<PathBuf> {
    viewer_state
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|s| s.path.clone()))
}

fn is_readonly(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.permissions().readonly())
        .unwrap_or(false)
}

fn load_texture_snapshot(path: &Path, mode: ChannelMode) -> Result<TextureSnapshot, String> {
    load_selected(path, mode, 0, 0)
}

fn load_selected(
    path: &Path,
    mode: ChannelMode,
    index: usize,
    mip: usize,
) -> Result<TextureSnapshot, String> {
    let data = fs::read(path).map_err(|e| e.to_string())?;
    let (mips, info, labels) = load_tgpcdx_bundle(&data, Some(path), index)?;
    let mip = mip.min(mips.len().saturating_sub(1));
    let base = mips.get(mip).ok_or("no image blocks")?;
    let width = base.width;
    let height = base.height;
    let rgba = Arc::new(decode_mip_to_rgba(base)?);
    let preview_rgba = apply_channel_mode(&rgba, mode).into_owned();
    let info_text = format_info_text(info.as_ref(), path, mode, mip, width, height);
    let name = info.as_ref().map(|i| i.name.clone()).unwrap_or_default();
    let writable = data.starts_with(b"SERZ") && !is_readonly(path);

    Ok(TextureSnapshot {
        path: path.to_path_buf(),
        mips,
        width,
        height,
        rgba,
        preview_rgba,
        info,
        info_text,
        name,
        writable,
        index,
        mip,
        labels,
        backups: backups(path),
    })
}

fn store_snapshot(
    tex_state: &SharedTextureState,
    viewer_state: &SharedViewerState,
    snapshot: &TextureSnapshot,
    mode: ChannelMode,
) {
    if let Ok(mut st) = tex_state.lock() {
        *st = Some((
            snapshot.width,
            snapshot.height,
            (*snapshot.rgba).clone(),
            snapshot.path.clone(),
        ));
    }
    if let Ok(mut vs) = viewer_state.lock() {
        *vs = Some(ViewerState {
            path: snapshot.path.clone(),
            mips: snapshot.mips.clone(),
            current_mip: snapshot.mip,
            index: snapshot.index,
            current_rgba: snapshot.rgba.clone(),
            channel_mode: mode,
            info: snapshot.info.clone(),
        });
    }
}

fn apply_texture_to_viewer(v: &TextureViewerWindow, snapshot: &TextureSnapshot, reset_view: bool) {
    v.set_texture_image(rgba_to_slint_image(
        snapshot.width,
        snapshot.height,
        &snapshot.preview_rgba,
    ));
    v.set_texture_orig_width(snapshot.width as i32);
    v.set_texture_orig_height(snapshot.height as i32);
    v.set_mip_index(snapshot.mip as i32);
    v.set_mip_count(snapshot.mips.len() as i32);
    v.set_mip_label(
        format!(
            "Mip {}/{} ({}×{})",
            snapshot.mip + 1,
            snapshot.mips.len(),
            snapshot.width,
            snapshot.height
        )
        .into(),
    );
    if reset_view {
        v.set_zoom_factor(if snapshot.width > 640 || snapshot.height > 480 {
            (640.0 / snapshot.width as f32).min(480.0 / snapshot.height as f32)
        } else {
            1.0
        });
        v.set_pan_x(0.0);
        v.set_pan_y(0.0);
        v.set_channel_mode(ChannelMode::Rgb.as_index());
        v.set_status_text("".into());
        v.set_pixel_info("".into());
    }
    v.set_info_text(snapshot.info_text.as_str().into());
    v.set_texture_name(snapshot.name.as_str().into());
    v.set_texture_name_enabled(snapshot.writable);
    v.set_pixel_info("".into());
    v.set_saved_name(snapshot.name.as_str().into());
    v.set_texture_labels(slint::ModelRc::new(slint::VecModel::from(
        snapshot
            .labels
            .iter()
            .enumerate()
            .map(|(i, name)| slint::SharedString::from(format!("{} · {}", i + 1, name)))
            .collect::<Vec<_>>(),
    )));
    v.set_texture_index(snapshot.index as i32);
    v.set_backup_labels(slint::ModelRc::new(slint::VecModel::from(
        snapshot
            .backups
            .iter()
            .map(|s| slint::SharedString::from(s.as_str()))
            .collect::<Vec<_>>(),
    )));
    v.set_backup_index(0);
}

fn format_info_text(
    info: Option<&TextureInfo>,
    path: &Path,
    mode: ChannelMode,
    mip_index: usize,
    mip_w: u32,
    mip_h: u32,
) -> String {
    match info {
        Some(i) => texture_info_text_with_view(i, path, mode, mip_index, mip_w, mip_h),
        None => format!(
            "{mip_w} × {mip_h} px  [{}]  TGPCDX  {}",
            mode.label(),
            path.display()
        ),
    }
}

fn notify(
    viewer_weak: &Weak<TextureViewerWindow>,
    ui_weak: &Option<Weak<MainWindow>>,
    msg: &str,
    level: LogLevel,
) {
    let msg = msg.to_owned();
    let vw = viewer_weak.clone();
    let uiw = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(v) = vw.upgrade() {
            v.set_status_text(msg.as_str().into());
        }
        if let Some(ui) = uiw.and_then(|w| w.upgrade()) {
            log_event(&ui, &msg, level);
        }
    });
}
