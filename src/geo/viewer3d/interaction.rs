use super::{Camera, GeoViewerWindow, LoadedModel, set_status};
use crate::geo::texture::resolve_texture_data;
use glam::{Vec2, Vec3};
use std::path::{Path, PathBuf};

pub(super) fn strings(values: impl Iterator<Item = String>) -> slint::ModelRc<slint::SharedString> {
    slint::ModelRc::new(slint::VecModel::from(
        values.map(Into::into).collect::<Vec<_>>(),
    ))
}

// Intersect the clipped near-to-far ray with visible triangles in model coordinates.
pub(super) fn pick(
    loaded: &LoadedModel,
    camera: Camera,
    x: f32,
    y: f32,
    gpu: bool,
) -> Option<usize> {
    let model = &loaded.model;
    let inverse = camera
        .compute_matrices(camera.width as f32 / camera.height as f32, loaded.radius)
        .view_projection
        .inverse();
    let point = |z| {
        inverse.project_point3(Vec3::new(x * 2. - 1., 1. - y * 2., z)) * Vec3::new(-1., 1., 1.)
            + loaded.center
    };
    let origin = point(0.);
    let ray = point(1.) - origin;
    let mut best = ray.length();
    let dir = ray.normalize_or_zero();
    let mut hit = None;
    for (index, batch) in model
        .submeshes
        .iter()
        .enumerate()
        .filter(|(_, b)| b.visible)
    {
        let start = batch.first_index as usize;
        let end = start
            .saturating_add(batch.index_count as usize)
            .min(model.indices.len());
        let Some(indices) = model.indices.get(start..end) else {
            continue;
        };
        let texture = loaded.textures.get(batch.texture_index as usize);
        let mut pixels = None;
        for &[a, b, c] in indices.as_chunks::<3>().0 {
            let [Some(a), Some(b), Some(c)] = [a, b, c].map(|i| model.vertices.get(i as usize))
            else {
                continue;
            };
            let p = Vec3::from_array(a.position);
            let e1 = Vec3::from_array(b.position) - p;
            let e2 = Vec3::from_array(c.position) - p;
            let h = dir.cross(e2);
            let det = e1.dot(h);
            if det.abs() < 1e-10 {
                continue;
            }
            // GPU vertices reflect the X axis, reversing the triangle winding.
            if gpu && !camera.wireframe && camera.debug_mode != 4 && (det > 0.) != batch.mirrored {
                continue;
            }
            let s = origin - p;
            let u = s.dot(h) / det;
            if !(0.0..=1.0).contains(&u) {
                continue;
            }
            let q = s.cross(e1);
            let v = dir.dot(q) / det;
            if v < 0. || u + v > 1. {
                continue;
            }
            let t = e2.dot(q) / det;
            if !(0.0..best).contains(&t) {
                continue;
            }
            if !camera.wireframe
                && !(gpu && camera.debug_mode == 4)
                && batch.render_mode != crate::geo::GeoRenderMode::Opaque
                && let Some(tex) = texture
            {
                let uv = Vec2::from_array(a.uv) * (1. - u - v)
                    + Vec2::from_array(b.uv) * u
                    + Vec2::from_array(c.uv) * v;
                let rgba = pixels.get_or_insert_with(|| tex.rgba_pixels());
                let alpha =
                    super::sample_rgba(tex.width, tex.height, rgba, uv.to_array())[3] as f32 / 255.;
                let cutoff = if batch.render_mode == crate::geo::GeoRenderMode::Cutout {
                    batch.alpha_cutoff
                } else {
                    0.02
                };
                if alpha < cutoff {
                    continue;
                }
            }
            best = t;
            hit = Some(index);
        }
    }
    hit
}

pub(super) fn show_material(
    loaded: &LoadedModel,
    selected: Option<usize>,
    window: &slint::Weak<GeoViewerWindow>,
) {
    let weak = window.clone();
    let batch = selected.and_then(|i| loaded.model.submeshes.get(i));
    let texture = batch
        .map(|b| b.texture_index as usize)
        .filter(|i| *i < loaded.model.textures.len());
    let details = batch
        .map(|b| {
            let name = texture
                .map(|i| loaded.model.textures[i].as_str())
                .unwrap_or("—");
            let size = texture
                .and_then(|i| loaded.textures.get(i))
                .map(|t| format!("{}×{}", t.width, t.height))
                .unwrap_or_default();
            format!(
                "{} · LOD{} · {} △\n#{} {}\n{} · {:?} · α {:.2}\n{} {}",
                b.node_name,
                b.lod_level,
                b.triangle_count,
                b.material_index,
                b.material_name,
                b.shader_name,
                b.render_mode,
                b.alpha_cutoff,
                name,
                size
            )
        })
        .unwrap_or_default();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak.upgrade() {
            w.set_selected_batch(selected.map_or(-1, |i| i as i32));
            w.set_material_info(details.into());
            w.set_material_texture(texture.map_or(-1, |i| i as i32));
            if let Some(i) = texture {
                w.set_texture_index(i as i32);
            }
            if selected.is_some() {
                w.set_batches_expanded(true);
            }
        }
    });
}

pub(super) fn open_texture(path: PathBuf, name: String, window: slint::Weak<GeoViewerWindow>) {
    std::thread::spawn(move || {
        let launch = || -> Result<(), String> {
            let (source, bytes) = resolve_texture_data(&path, &name, &mut Default::default())
                .ok_or_else(|| crate::gettext!("Missing: {0}", name))?;
            let mut command =
                std::process::Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
            command.arg("view-texture");
            if Path::new(&source).is_file() {
                command.arg(source).status().map_err(|e| e.to_string())?;
            } else {
                // Keep archive members read-only and alive until the viewer exits.
                let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
                let tmp = dir.path().join("preview.TgPcDx");
                std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
                let original = tmp.metadata().map_err(|e| e.to_string())?.permissions();
                let mut perms = original.clone();
                perms.set_readonly(true);
                std::fs::set_permissions(&tmp, perms).map_err(|e| e.to_string())?;
                let status = command.arg(&tmp).status();
                let _ = std::fs::set_permissions(&tmp, original);
                status.map_err(|e| e.to_string())?;
            }
            Ok(())
        };
        if let Err(e) = launch() {
            set_status(&window, e);
        }
    });
}
