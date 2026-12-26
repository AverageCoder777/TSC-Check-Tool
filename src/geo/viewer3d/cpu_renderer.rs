use std::borrow::Cow;

use glam::{Mat4, Vec2, Vec3, Vec4};

use super::model::LoadedModel;
use super::{Camera, sample_rgba};
use crate::geo::{GeoRenderMode, GeoVertex};

const LIGHT_DIR: Vec3 = Vec3::new(-0.398_014_9, 0.696_526_05, 0.597_022_35);
const BG_COLOR: [u8; 4] = [28, 32, 40, 255];
const WIRE_COLOR: [u8; 4] = [105, 190, 245, 255];

#[derive(Clone, Copy)]
struct ProjectedVertex {
    position: Vec3,
    normal_view: Vec3,
    normal: Vec3,
    inv_w: f32,
    uv: Vec2,
}

pub(super) fn render_cpu(model: &LoadedModel, camera: Camera) -> (u32, u32, Vec<u8>) {
    const MAX_DIMENSION: u32 = 1200;
    let (width, height) = camera.render_size(MAX_DIMENSION);
    let pixel_count = (width * height) as usize;

    let mut pixels = vec![0u8; pixel_count * 4];
    pixels.as_chunks_mut::<4>().0.fill(BG_COLOR);
    let mut depth = vec![f32::INFINITY; pixel_count];

    let aspect = width as f32 / height as f32;
    let matrices = camera.compute_matrices(aspect, model.radius);

    let projected: Vec<Option<ProjectedVertex>> = model
        .model
        .vertices
        .iter()
        .map(|vertex| {
            project_vertex(
                vertex,
                matrices.view,
                matrices.view_projection,
                model.center,
                width,
                height,
            )
        })
        .collect();

    let total_indices = model.model.indices.len();
    let mut blended = Vec::new();
    let decoded_textures: Vec<(u32, u32, Cow<'_, [u8]>)> = model
        .textures
        .iter()
        .map(|tex| (tex.width, tex.height, tex.rgba_pixels()))
        .collect();
    let fallback_rgba = (
        model.texture.width,
        model.texture.height,
        model.texture.rgba_pixels(),
    );

    for (index, submesh) in model
        .model
        .submeshes
        .iter()
        .enumerate()
        .filter(|(_, s)| s.visible)
    {
        let start = (submesh.first_index as usize).min(total_indices);
        let end = start
            .saturating_add(submesh.index_count as usize)
            .min(total_indices);
        let (tex_w, tex_h, tex_pixels) = decoded_textures
            .get(submesh.texture_index as usize)
            .map(|(w, h, p)| (*w, *h, p.as_ref()))
            .unwrap_or((fallback_rgba.0, fallback_rgba.1, fallback_rgba.2.as_ref()));
        let alpha_cutoff = (submesh.alpha_cutoff.clamp(0.0, 1.0) * 255.0) as u8;

        for &[i0, i1, i2] in model.model.indices[start..end].as_chunks::<3>().0 {
            let (Some(a), Some(b), Some(c)) = (
                projected.get(i0 as usize).copied().flatten(),
                projected.get(i1 as usize).copied().flatten(),
                projected.get(i2 as usize).copied().flatten(),
            ) else {
                continue;
            };
            if camera.wireframe {
                draw_line(
                    &mut pixels,
                    width,
                    height,
                    a.position.truncate(),
                    b.position.truncate(),
                );
                draw_line(
                    &mut pixels,
                    width,
                    height,
                    b.position.truncate(),
                    c.position.truncate(),
                );
                draw_line(
                    &mut pixels,
                    width,
                    height,
                    c.position.truncate(),
                    a.position.truncate(),
                );
            } else if submesh.render_mode == GeoRenderMode::Blended {
                let z = (a.position.z + b.position.z + c.position.z) / 3.;
                blended.push((z, index, [i0, i1, i2]));
            } else {
                raster_triangle(
                    &mut pixels,
                    &mut depth,
                    width,
                    height,
                    [a, b, c],
                    (tex_w, tex_h, tex_pixels),
                    submesh.render_mode,
                    alpha_cutoff,
                    camera.debug_mode,
                    camera.selected == Some(index),
                    submesh.mirrored,
                );
            }
        }
    }

    blended.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (_, index, indices) in blended {
        let batch = &model.model.submeshes[index];
        let texture = decoded_textures
            .get(batch.texture_index as usize)
            .unwrap_or(&fallback_rgba);
        let vertices = indices.map(|i| projected[i as usize].unwrap());
        raster_triangle(
            &mut pixels,
            &mut depth,
            width,
            height,
            vertices,
            (texture.0, texture.1, texture.2.as_ref()),
            batch.render_mode,
            0,
            camera.debug_mode,
            camera.selected == Some(index),
            batch.mirrored,
        );
    }
    (width, height, pixels)
}

fn project_vertex(
    vertex: &GeoVertex,
    view: Mat4,
    view_projection: Mat4,
    center: Vec3,
    width: u32,
    height: u32,
) -> Option<ProjectedVertex> {
    // Convert Train Simulator LH coordinates to RH by flipping X on both position and normal.
    let centered = Vec3::from_array(vertex.position) - center;
    let world = Vec3::new(-centered.x, centered.y, centered.z);
    let clip = view_projection * Vec4::new(world.x, world.y, world.z, 1.0);
    if clip.w <= f32::EPSILON {
        return None;
    }
    let ndc = clip.truncate() / clip.w;
    if !ndc.is_finite() {
        return None;
    }
    let normal =
        Vec3::new(-vertex.normal[0], vertex.normal[1], vertex.normal[2]).normalize_or_zero();
    let normal_view = view.transform_vector3(normal).normalize_or_zero();
    Some(ProjectedVertex {
        position: Vec3::new(
            (ndc.x * 0.5 + 0.5) * width as f32,
            (0.5 - ndc.y * 0.5) * height as f32,
            ndc.z,
        ),
        normal_view,
        normal,
        inv_w: clip.w.recip(),
        uv: Vec2::from_array(vertex.uv),
    })
}

#[allow(clippy::too_many_arguments)]
fn raster_triangle(
    pixels: &mut [u8],
    depth: &mut [f32],
    width: u32,
    height: u32,
    vertices: [ProjectedVertex; 3],
    texture: (u32, u32, &[u8]),
    render_mode: GeoRenderMode,
    alpha_cutoff: u8,
    mode: u32,
    selected: bool,
    mirrored: bool,
) {
    let [a, b, c] = vertices;
    let a2 = a.position.truncate();
    let b2 = b.position.truncate();
    let c2 = c.position.truncate();

    let area = (b2 - a2).perp_dot(c2 - a2);
    if area.abs() < f32::EPSILON {
        return;
    }
    let inv_area = 1.0 / area;

    let raw_min_x = a2.x.min(b2.x).min(c2.x);
    let raw_max_x = a2.x.max(b2.x).max(c2.x);
    let raw_min_y = a2.y.min(b2.y).min(c2.y);
    let raw_max_y = a2.y.max(b2.y).max(c2.y);
    if raw_max_x < 0.0 || raw_max_y < 0.0 || raw_min_x >= width as f32 || raw_min_y >= height as f32
    {
        return;
    }

    let min_x = raw_min_x.floor().max(0.0) as u32;
    let max_x = raw_max_x.ceil().min(width as f32 - 1.0) as u32;
    let min_y = raw_min_y.floor().max(0.0) as u32;
    let max_y = raw_max_y.ceil().min(height as f32 - 1.0) as u32;

    for y in min_y..=max_y {
        let py = y as f32 + 0.5;
        let row_offset = (y * width) as usize;
        for x in min_x..=max_x {
            let point = Vec2::new(x as f32 + 0.5, py);
            let w0 = (b2 - point).perp_dot(c2 - point) * inv_area;
            let w1 = (c2 - point).perp_dot(a2 - point) * inv_area;
            let w2 = 1.0 - w0 - w1;
            if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                continue;
            }
            let z = a.position.z * w0 + b.position.z * w1 + c.position.z * w2;
            if !(0.0..=1.0).contains(&z) {
                continue;
            }
            let offset = row_offset + x as usize;
            if z >= depth[offset] {
                continue;
            }
            // Depth is linear in screen space. Varyings require reciprocal clip w.
            let weights = Vec3::new(w0 * a.inv_w, w1 * b.inv_w, w2 * c.inv_w);
            let [w0, w1, w2] = (weights / weights.element_sum()).to_array();
            let uv = a.uv * w0 + b.uv * w1 + c.uv * w2;
            let texel = sample_rgba(texture.0, texture.1, texture.2, uv.to_array());
            if (render_mode == GeoRenderMode::Cutout && texel[3] < alpha_cutoff)
                || (render_mode == GeoRenderMode::Blended && texel[3] < 5)
            {
                continue;
            }
            let normal_view =
                (a.normal_view * w0 + b.normal_view * w1 + c.normal_view * w2).normalize_or_zero();
            let light = 0.35 + normal_view.dot(LIGHT_DIR).abs() * 0.65;
            let base = Vec3::new(texel[0] as f32, texel[1] as f32, texel[2] as f32);
            let mut color = match mode {
                1 => Vec3::new(210., 215., 222.) * light,
                2 => {
                    ((a.normal * w0 + b.normal * w1 + c.normal * w2).normalize_or_zero()
                        + Vec3::ONE)
                        * 127.5
                }
                3 => {
                    Vec3::splat(if (uv * 16.).floor().element_sum().rem_euclid(2.) < 1. {
                        60.
                    } else {
                        230.
                    }) * light
                }
                4 => {
                    if (area < 0.) != mirrored {
                        Vec3::new(140., 180., 235.) * light
                    } else {
                        Vec3::new(240., 50., 50.)
                    }
                }
                5 => base,
                _ => base * light,
            };
            if selected {
                color = color.lerp(Vec3::new(255., 160., 30.), 0.55);
            }
            let start = offset * 4;
            if render_mode == GeoRenderMode::Blended {
                let alpha = texel[3] as f32 / 255.;
                for channel in 0..3 {
                    pixels[start + channel] = (color[channel] * alpha
                        + pixels[start + channel] as f32 * (1. - alpha))
                        as u8;
                }
            } else {
                pixels[start..start + 3].copy_from_slice(&color.to_array().map(|v| v as u8));
                pixels[start + 3] = 255;
                depth[offset] = z;
            }
        }
    }
}

fn draw_line(pixels: &mut [u8], width: u32, height: u32, start: Vec2, end: Vec2) {
    let steps = (end - start).abs().max_element().ceil() as usize;
    if steps == 0 {
        return;
    }
    let inv_steps = 1.0 / steps as f32;
    let max_w = width as i32;
    let max_h = height as i32;
    for step in 0..=steps {
        let point = start.lerp(end, step as f32 * inv_steps);
        let x = point.x as i32;
        let y = point.y as i32;
        if x < 0 || y < 0 || x >= max_w || y >= max_h {
            continue;
        }
        let offset = ((y as u32 * width + x as u32) * 4) as usize;
        pixels[offset..offset + 4].copy_from_slice(&WIRE_COLOR);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn foreshortening_corrects_uv_but_not_depth() {
        let vertex = |x, y, u, w| ProjectedVertex {
            position: Vec3::new(x, y, 0.5),
            normal: Vec3::Z,
            normal_view: Vec3::Z,
            uv: Vec2::new(u, 0.),
            inv_w: w,
        };
        let vertices = [
            vertex(0., 0., 0., 1.),
            vertex(4., 0., 1., 0.1),
            vertex(0., 4., 0., 1.),
        ];
        let mut pixels = [0; 64];
        let mut depth = [f32::INFINITY; 16];
        raster_triangle(
            &mut pixels,
            &mut depth,
            4,
            4,
            vertices,
            (2, 1, &[255, 0, 0, 255, 0, 0, 255, 255]),
            GeoRenderMode::Opaque,
            0,
            5,
            false,
            false,
        );
        // Pixel center (2.5, 0.5) has affine u=0.625 and perspective u=1/7.
        assert_eq!(&pixels[8..12], &[255, 0, 0, 255]);
        assert_eq!(depth[2], 0.5);
    }
}
