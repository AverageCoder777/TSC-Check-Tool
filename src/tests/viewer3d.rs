use super::*;
use std::path::Path;
use tempfile;

fn write_triangle_geometry(path: &Path, texture: &str) {
    let mut vertex_bytes = Vec::new();
    for position in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
        for value in position
            .into_iter()
            .chain([0.0, 0.0, 1.0])
            .chain([0.0, 0.0])
        {
            vertex_bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    let vertex_hex = vertex_bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<String>();
    let index_hex = [0_u16, 1, 2]
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .map(|byte| format!("{byte:02X}"))
        .collect::<String>();
    let xml = format!(
        r#"<Root xmlns:d="http://www.kuju.com/TnT/2003/Delta">
            <cHcVertexBuffer>
                <VertexStride d:type="sUInt32">32</VertexStride>
                <VertexData><blob>{vertex_hex}</blob></VertexData>
            </cHcVertexBuffer>
            <cHcIndexBuffer>
                <IndexSize d:type="sUInt32">2</IndexSize>
                <IndexData><blob>{index_hex}</blob></IndexData>
            </cHcIndexBuffer>
            <TextureByName><e d:type="cDeltaString">{texture}</e></TextureByName>
        </Root>"#
    );
    std::fs::write(path, xml).unwrap();
}

#[test]
fn loads_only_the_selected_geopcdx_without_blueprint_children() {
    let directory = tempfile::tempdir().unwrap();
    let geometry_path = directory.path().join("Main.GeoPcDx");
    let child_geometry_path = directory.path().join("Bogie.GeoPcDx");
    write_triangle_geometry(&geometry_path, r"Textures\main.TgPcDx");
    write_triangle_geometry(&child_geometry_path, r"Textures\bogie.TgPcDx");
    std::fs::write(
        directory.path().join("Main.bin"),
        r#"<Root xmlns:d="http://www.kuju.com/TnT/2003/Delta">
            <cWagonBlueprint>
                <GeometryID d:type="cDeltaString">Main.GeoPcDx</GeometryID>
                <ContainerComponent><Children>
                    <cEntityContainerBlueprint-sChild>
                        <BlueprintID d:type="cDeltaString">Bogie.xml</BlueprintID>
                    </cEntityContainerBlueprint-sChild>
                </Children></ContainerComponent>
            </cWagonBlueprint>
        </Root>"#,
    )
    .unwrap();
    std::fs::write(
        directory.path().join("Bogie.bin"),
        r#"<Root><cEngineBlueprint>
            <GeometryID d:type="cDeltaString">Bogie.GeoPcDx</GeometryID>
        </cEngineBlueprint></Root>"#,
    )
    .unwrap();

    let loaded = LoadedModel::load(&geometry_path).unwrap();

    assert_eq!(loaded.model.vertices.len(), 3);
    assert_eq!(loaded.model.indices.len(), 3);
    assert_eq!(loaded.model.textures, [r"Textures\main.TgPcDx"]);
    assert_eq!(
        loaded.stats(),
        "3 vertices  •  1 / 1 triangles  •  1 / 1 draw batches  •  1 textures"
    );
}

#[test]
fn picking_projection_lods_and_cpu_preview() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("triangle.GeoPcDx");
    write_triangle_geometry(&path, "test");
    let mut loaded = LoadedModel::load(&path).unwrap();
    for ortho in [true, false] {
        let camera = Camera {
            width: 128,
            height: 128,
            orthographic: ortho,
            distance: 2.,
            yaw: 0.,
            pitch: 0.,
            debug_mode: 5,
            ..Default::default()
        };
        assert_eq!(
            interaction::pick(&loaded, camera, 0.65, 0.65, false),
            Some(0)
        );
        assert_eq!(interaction::pick(&loaded, camera, 0.01, 0.01, false), None);
        let (_, _, pixels) = render_cpu(&loaded, camera);
        let offset = (83 * 128 + 83) * 4;
        assert_eq!(&pixels[offset..offset + 4], &[255, 0, 255, 255]);
        for pitch in [-std::f32::consts::FRAC_PI_2, std::f32::consts::FRAC_PI_2] {
            let top = Camera { pitch, ..camera };
            assert!(
                top.compute_matrices(1., 1.)
                    .view_projection
                    .inverse()
                    .is_finite()
            );
        }
    }
    loaded.model.submeshes[0].lod_level = 2;
    apply_batch_preset(&mut loaded, None, "lod0");
    assert!(!loaded.model.submeshes[0].visible);
    apply_batch_preset(&mut loaded, None, "lod2");
    assert!(loaded.model.submeshes[0].visible);
    assert_eq!(
        Camera {
            width: 2400,
            height: 1200,
            ..Default::default()
        }
        .render_size(1200),
        (1200, 600)
    );
}

#[test]
fn transparent_layers_are_drawn_back_to_front() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("layers.GeoPcDx");
    write_triangle_geometry(&path, "test");
    let mut loaded = LoadedModel::load(&path).unwrap();
    let model = &mut loaded.model;
    let back = model.vertices.clone();
    for mut v in back {
        v.position[2] -= 0.25;
        model.vertices.push(v);
    }
    model.indices.extend_from_slice(&[3, 4, 5]);
    model.submeshes[0].render_mode = crate::geo::GeoRenderMode::Blended;
    model.submeshes[0].texture_index = 0;
    let mut second = model.submeshes[0].clone();
    second.first_index = 3;
    second.texture_index = 1;
    model.submeshes.push(second);
    loaded.textures = [[255, 0, 0, 128], [0, 0, 255, 128]]
        .into_iter()
        .map(|p| {
            std::sync::Arc::new(Texture {
                width: 1,
                height: 1,
                data: TextureData::Rgba8(p.to_vec()),
            })
        })
        .collect();
    let camera = Camera {
        width: 64,
        height: 64,
        orthographic: true,
        yaw: 0.,
        pitch: 0.,
        distance: 2.,
        debug_mode: 5,
        ..Default::default()
    };
    let (_, _, pixels) = render_cpu(&loaded, camera);
    let offset = (40 * 64 + 40) * 4;
    assert!(pixels[offset] > pixels[offset + 2]);
    loaded.model.submeshes.reverse();
    assert_eq!(pixels, render_cpu(&loaded, camera).2);
}

#[test]
#[ignore = "requires a wgpu adapter supporting immediates"]
fn gpu_unlit_triangle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gpu.GeoPcDx");
    write_triangle_geometry(&path, "test");
    let mut loaded = LoadedModel::load(&path).unwrap();
    loaded.model.submeshes[0].mirrored = true;
    let (gpu, status) = create_gpu_renderer(&loaded);
    let mut gpu = gpu.expect(&status);
    gpu.set_debug_mode(5);
    let camera = Camera {
        width: 128,
        height: 128,
        orthographic: true,
        yaw: 0.,
        pitch: 0.,
        distance: 2.,
        ..Default::default()
    };
    let (_, _, pixels) = gpu.render(camera, loaded.radius).unwrap();
    assert_eq!(
        interaction::pick(&loaded, camera, 0.65, 0.65, true),
        Some(0)
    );
    let offset = (83 * 128 + 83) * 4;
    assert_ne!(&pixels[offset..offset + 4], &pixels[..4]);
}
