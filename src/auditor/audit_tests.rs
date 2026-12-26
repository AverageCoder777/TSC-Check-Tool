use super::*;
use AssetResourceKind::*;
use std::io::Write;
use tempfile::tempdir;
fn scan(p: &Path, deep: bool) -> Vec<BrokenResourceRef> {
    let assets = p.parent().unwrap().parent().unwrap();
    audit(
        &[p.to_owned()],
        assets,
        2,
        &ApArchiveCache::new(),
        None,
        deep,
        &assets.parent().unwrap().join("cache"),
    )
    .0
    .broken_references
}
fn has(rows: &[BrokenResourceRef], name: &str, kind: AssetResourceKind) -> bool {
    rows.iter()
        .any(|r| r.kind == kind && r.expected_path.ends_with(name))
}
#[test]
fn academy_marker_is_skipped_only_in_its_product() {
    let d = tempdir().unwrap();
    let p = d.path().join("Assets/dtg/Academy");
    fs::create_dir_all(&p).unwrap();
    let marker = p.join("AcademyAssetsTest.AP");
    fs::write(&marker, []).unwrap();
    for deep in [false, true] {
        assert!(scan(&p, deep).is_empty());
    }
    assert_eq!(fs::read(marker).unwrap().len(), 0);
    let other = p.with_file_name("Other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("AcademyAssetsTest.AP"), []).unwrap();
    assert!(has(&scan(&other, true), "AcademyAssetsTest.AP", Unchecked));
}

#[test]
fn binary_entities_caps_and_child() {
    use crate::common::serz::{SerzNode, encode_to_vec};
    let d = tempdir().unwrap();
    let p = d.path().join("Assets/Prov/Pack");
    fs::create_dir_all(&p).unwrap();
    let node = SerzNode::Element {
        name: "Root".into(),
        id: 0,
        version: 1,
        children: [
            ("TextureID", r"Prov\Pack\A&B"),
            ("CrossSectionCapID", r"Prov\Pack\MissingCap"),
            ("GeometryID", r"Prov\Pack\[00]Model"),
        ]
        .into_iter()
        .map(|(k, v)| SerzNode::Property {
            name: k.into(),
            type_name: "cDeltaString".into(),
            value: v.into(),
            alt_encoding: None,
        })
        .collect(),
    };
    fs::write(p.join("root.bin"), encode_to_vec(&node, None).unwrap()).unwrap();
    for f in [
        "A&B.TgPcDx",
        "Model.GeoPcDx",
        "Child.GeoPcDx",
        "Child.XSec",
        "Child.bin",
    ] {
        fs::write(p.join(f), "<Root/>").unwrap();
    }
    fs::write(p.join("ref.bin"),"<iBlueprintLibrary-cAbsoluteBlueprintID><Provider>Prov</Provider><Product>Pack</Product><BlueprintID>Child.xml</BlueprintID></iBlueprintLibrary-cAbsoluteBlueprintID>").unwrap();
    let rows = scan(&p, true);
    assert!(
        has(&rows, "A&B.TgPcDx", Used) && !rows.iter().any(|r| r.kind == Texture),
        "{rows:?}"
    );
    assert!(has(&rows, "Model.GeoPcDx", Used));
    assert!(has(&rows, "MissingCap.xsec", Geometry));
    assert!(has(&rows, "Child.GeoPcDx", Unused) && has(&rows, "Child.XSec", Unused));
}
#[test]
fn external_archive_and_incremental_changes() {
    let d = tempdir().unwrap();
    let p = d.path().join("Assets/P/Base");
    let other = p.with_file_name("Reskin");
    fs::create_dir_all(&p).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::write(p.join("mesh.GeoPcDx"), "<TextureName>body</TextureName>").unwrap();
    fs::write(p.join("body.TgPcDx"), "").unwrap();
    let xml = r"<GeometryID>P\Base\[00]mesh</GeometryID>";
    let file = other.join("loco.bin");
    fs::write(&file, xml).unwrap();
    assert!(has(&scan(&p, false), "mesh.GeoPcDx", Possible));
    for _ in 0..2 {
        let rows = scan(&p, true);
        assert!(
            has(&rows, "mesh.GeoPcDx", External) && has(&rows, "body.TgPcDx", External),
            "{rows:?}"
        );
    }
    fs::write(&file, "<Root/>").unwrap();
    assert!(has(&scan(&p, true), "mesh.GeoPcDx", Unused));
    let mut zip = zip::ZipWriter::new(fs::File::create(other.join("main.ap")).unwrap());
    zip.start_file("engine.bin", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(xml.as_bytes()).unwrap();
    drop(zip.finish().unwrap());
    assert!(has(&scan(&p, true), "mesh.GeoPcDx", External));
    fs::remove_file(other.join("main.ap")).unwrap();
    assert!(has(&scan(&p, true), "mesh.GeoPcDx", Unused));
    fs::write(file, b"SERZ").unwrap();
    let rows = scan(&p, true);
    assert!(has(&rows, "mesh.GeoPcDx", Possible) && has(&rows, "loco.bin", Unchecked));
}
#[test]
fn runtime_families() {
    let d = tempdir().unwrap();
    let p = d.path().join("Assets/P/Pack");
    fs::create_dir_all(&p).unwrap();
    fs::write(
        p.join("Engine.lua"),
        r#"local tex = "Signs\\Destination_" .. number"#,
    )
    .unwrap();
    fs::write(p.join("Other.out"), b"\0Nameplate_01\0").unwrap();
    fs::write(p.join("Destination_42.TgPcDx"), "").unwrap();
    fs::write(p.join("Nameplate_01.GeoPcDx"), "<Root/>").unwrap();
    fs::write(p.join("Other.TgPcDx"), "").unwrap();
    let rows = scan(&p, true);
    assert!(
        has(&rows, "Destination_42.TgPcDx", Dynamic)
            && has(&rows, "Nameplate_01.GeoPcDx", Dynamic)
            && has(&rows, "Other.TgPcDx", Possible),
        "{rows:?}"
    );
}

#[test]
fn indirect_script_dependencies_and_node_switches() {
    let d = tempdir().unwrap();
    let p = d.path().join("Assets/P/Pack");
    let signs = p.join("Signs");
    fs::create_dir_all(&signs).unwrap();
    fs::write(
        p.join("engine.lua"),
        r#"Call("ActivateNode", "old_plate", 1)
 local board = "Nameplate_" .. i"#,
    )
    .unwrap();
    fs::write(
        p.join("Nameplate_42.GeoPcDx"),
        r"<TextureName>Signs\brass</TextureName>",
    )
    .unwrap();
    fs::write(signs.join("brass.TgPcDx"), "").unwrap();
    fs::write(signs.join("old_plate.TgPcDx"), "").unwrap();
    let rows = audit(
        &[signs],
        &d.path().join("Assets"),
        2,
        &ApArchiveCache::new(),
        None,
        true,
        &d.path().join("cache"),
    )
    .0
    .broken_references;
    assert!(
        has(&rows, "brass.TgPcDx", Dynamic) && has(&rows, "old_plate.TgPcDx", Possible),
        "{rows:?}"
    );
}

#[test]
fn graph_reuse_and_target_invalidation() {
    let d = tempdir().unwrap();
    let root = d.path().join("Assets");
    let p = root.join("P/Pack");
    let other = root.join("P/Other");
    fs::create_dir_all(&p).unwrap();
    fs::create_dir_all(&other).unwrap();
    for name in ["a.bin", "b.bin"] {
        fs::write(p.join(name), r"<GeometryID>P\Other\model</GeometryID>").unwrap();
    }
    let run = || {
        audit(
            std::slice::from_ref(&p),
            &root,
            2,
            &ApArchiveCache::for_audit(),
            None,
            true,
            &d.path().join("cache"),
        )
        .0
    };
    let first = run();
    assert_eq!(first.stats.parsed, 2);
    assert_eq!(first.stats.memo_hits, 1);
    let warm = run();
    assert_eq!(
        (warm.stats.parsed, warm.stats.hits, warm.stats.graph_hits),
        (0, 2, 2)
    );
    assert!(has(&warm.broken_references, "model.GeoPcDx", Geometry));
    fs::write(other.join("model.GeoPcDx"), "<Root/>").unwrap();
    let added = run();
    assert_eq!(added.stats.parsed, 1);
    assert!(!has(&added.broken_references, "model.GeoPcDx", Geometry));
    fs::write(p.join("a.bin"), "<Root/>").unwrap();
    let edit = run();
    assert_eq!((edit.stats.parsed, edit.stats.graph_hits), (1, 1));
    fs::remove_file(other.join("model.GeoPcDx")).unwrap();
    let deleted = run();
    assert!(has(&deleted.broken_references, "model.GeoPcDx", Geometry));
    assert_eq!(deleted.stats.parsed, 0);
}
#[test]
fn streaming_skips_mesh_payload_without_losing_strings() {
    use crate::common::serz::{SerzNode::*, encode_to_vec};
    let model = Element {
        name: "Mesh".into(),
        id: 0,
        version: 1,
        children: vec![
            Array {
                name: "Verts".into(),
                type_name: "sFloat32".into(),
                values: vec!["1.5".into(); 128],
            },
            Blob {
                data: vec![0xab; 65536],
            },
            Array {
                name: "Labels".into(),
                type_name: "cDeltaString".into(),
                values: vec!["body".into()],
            },
            Property {
                name: "TextureName".into(),
                type_name: "cDeltaString".into(),
                value: "body".into(),
                alt_encoding: None,
            },
        ],
    };
    let data = encode_to_vec(&model, None).unwrap();
    let parse = |bytes: &[u8]| references::parse(bytes, "geopcdx", Path::new("Assets/P/Pack"));
    assert_eq!(parse(&data).unwrap(), vec![(Texture, "body".into())]);
    assert!(parse(&data[..1024]).is_err());
    assert!(parse(&data[..data.len() - 1]).is_err());
}

#[test]
fn editor_warnings_survive_incremental_scan() {
    let dir = tempdir().unwrap();
    let product = dir.path().join("Assets/Prov/Pack");
    fs::create_dir_all(&product).unwrap();
    let render = r#"<RenderComponent><cSceneryRenderBlueprint><GeometryID d:type="cDeltaString">model</GeometryID></cSceneryRenderBlueprint></RenderComponent>"#;
    let xml = format!(
        r#"<cBlueprintLoader xmlns:d="http://www.kuju.com/TnT/2003/Delta"><Blueprint><cSceneryBlueprint>{render}{render}</cSceneryBlueprint></Blueprint></cBlueprintLoader>"#
    );
    fs::write(
        product.join("repeat.bin"),
        crate::common::serz::compile_tracks_xml_to_bin(&xml).unwrap(),
    )
    .unwrap();
    fs::write(product.join("ref.bin"), r#"<cWeatherPatternExtensionBlueprint xmlns:d="http://www.kuju.com/TnT/2003/Delta"><Weather><cWeatherTypeEntry><CloudDescription d:type="ref">4294967296</CloudDescription></cWeatherTypeEntry></Weather></cWeatherPatternExtensionBlueprint>"#).unwrap();
    fs::write(
        product.join("mixed.bin"),
        xml.replace("</cSceneryBlueprint>", "<Children/></cSceneryBlueprint>"),
    )
    .unwrap();
    for _ in 0..2 {
        let rows = scan(&product, true);
        for name in ["repeat.bin", "ref.bin"] {
            assert!(has(&rows, name, StructureWarning), "{name}");
            assert!(!has(&rows, name, Unchecked));
        }
        assert!(has(&rows, "mixed.bin", Unchecked));
    }
}

#[test]
fn blueprint_profiles_survive_incremental_scan() {
    let dir = tempdir().unwrap();
    let product = dir.path().join("Assets/Prov/Pack");
    fs::create_dir_all(&product).unwrap();
    for (name, class, component) in [
        ("ok.bin", "cEngineBlueprint", "cEngineComponentBlueprint"),
        ("wrong.bin", "cWagonBlueprint", "cEngineComponentBlueprint"),
        ("extra.bin", "cAddonBlueprint", "cAddonComponentBlueprint"),
    ] {
        let xml = format!(
            "<cBlueprintLoader><Blueprint><{class}><RailVehicleComponent><{component}/></RailVehicleComponent></{class}></Blueprint></cBlueprintLoader>"
        );
        fs::write(
            product.join(name),
            crate::common::serz::compile_tracks_xml_to_bin(&xml).unwrap(),
        )
        .unwrap();
    }
    fs::write(product.join("bogey.bin"),"<cSceneryBlueprint><WheelRadius>1</WheelRadius><WheelGauge>2</WheelGauge></cSceneryBlueprint>").unwrap();
    for _ in 0..2 {
        let rows = scan(&product, true);
        assert!(
            rows.iter()
                .any(|r| r.kind == Blueprint && r.reason == "cEngineBlueprint")
        );
        assert!(
            rows.iter()
                .any(|r| r.kind == Blueprint && r.reason == "cAddonBlueprint")
        );
        assert!(has(&rows, "wrong.bin", Unchecked));
        assert!(has(&rows, "bogey.bin", Unchecked));
        assert_eq!(filter_items(&rows, Some(Blueprint)).len(), 2);
        assert!(has(&rows, "extra.bin", StructureWarning));
        assert_eq!(filter_items(&rows, None).len(), 3);
    }
}

#[test]
fn unnamed_binary_texture_from_external_model() {
    use crate::common::serz::{SerzNode::*, encode_to_vec};
    let d = tempdir().unwrap();
    let p = d.path().join("Assets/AP/Base");
    let other = p.with_file_name("Train");
    fs::create_dir_all(p.join("Textures")).unwrap();
    fs::create_dir_all(&other).unwrap();
    let model = Element {
        name: "TextureByName".into(),
        id: 0,
        version: 1,
        children: vec![Property {
            name: String::new(),
            type_name: "cDeltaString".into(),
            value: r"textures\[00]logo".into(),
            alt_encoding: None,
        }],
    };
    fs::write(p.join("logo.GeoPcDx"), encode_to_vec(&model, None).unwrap()).unwrap();
    fs::write(p.join("Textures/logo.TgPcDx"), "").unwrap();
    fs::write(
        other.join("logo.bin"),
        r"<GeometryID>AP\Base\[00]logo</GeometryID>",
    )
    .unwrap();
    for _ in 0..2 {
        assert!(has(&scan(&p, true), "logo.TgPcDx", External));
    }
}
