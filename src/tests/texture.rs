use super::*;
use crate::common::serz::*;
use std::fs;
use tempfile;

#[test]
fn save_button_preserves_binary_blob_and_serz_markers() {
    fn collect_blobs(node: &SerzNode, blobs: &mut Vec<Vec<u8>>) {
        match node {
            SerzNode::Element { children, .. } => {
                for child in children {
                    collect_blobs(child, blobs);
                }
            }
            SerzNode::Blob { data } => blobs.push(data.clone()),
            _ => {}
        }
    }

    fn markers(bytes: &[u8]) -> Vec<[u8; 2]> {
        bytes
            .windows(2)
            .filter(|pair| pair[0] == 0xFF && matches!(pair[1], 0x42 | 0x43 | 0x50 | 0x56 | 0x70))
            .map(|pair| [pair[0], pair[1]])
            .collect()
    }

    let blob = vec![0x00, 0xFF, 0xAA, 0x80, 0x12, 0xFF, 0xAB, 0x42];
    let root = SerzNode::Element {
        name: "cHcTextureGroup".into(),
        id: 1,
        version: 1,
        children: vec![SerzNode::Element {
            name: "cHcTexture".into(),
            id: 2,
            version: 1,
            children: vec![
                SerzNode::Property {
                    name: "Name".into(),
                    type_name: "cDeltaString".into(),
                    value: "Provider\\Product\\Original".into(),
                    alt_encoding: None,
                },
                SerzNode::Element {
                    name: "cHcImageDx".into(),
                    id: 3,
                    version: 1,
                    children: vec![
                        SerzNode::Property {
                            name: "Format".into(),
                            type_name: "cDeltaString".into(),
                            value: "HC_IMAGE_FORMAT_COMPRESSED".into(),
                            alt_encoding: None,
                        },
                        SerzNode::Property {
                            name: "Width".into(),
                            type_name: "sUInt16".into(),
                            value: "4".into(),
                            alt_encoding: None,
                        },
                        SerzNode::Property {
                            name: "Height".into(),
                            type_name: "sUInt16".into(),
                            value: "4".into(),
                            alt_encoding: None,
                        },
                        SerzNode::Blob { data: blob.clone() },
                    ],
                },
            ],
        }],
    };
    let preamble = SerzPreamble { flag: 0, val: 0 };
    let original = encode_tgpcdx_to_vec(&root, Some(&preamble)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("texture.TgPcDx");
    fs::write(&path, &original).unwrap();

    // This is the same save function invoked by TextureController's button callback.
    update_tgpcdx_internal_name(&path, "Provider\\Product\\Renamed").unwrap();

    let saved = fs::read(&path).unwrap();
    assert_eq!(&saved[..10], b"SERZ\0\0\x01\0\xFF\x43");
    assert_eq!(markers(&saved), markers(&original));

    let mut reader = SerzReader::new(&saved);
    let saved_tree = reader.parse().unwrap();
    let mut saved_blobs = Vec::new();
    collect_blobs(&saved_tree, &mut saved_blobs);
    assert_eq!(saved_blobs, vec![blob]);
}

#[test]
fn update_tgpcdx_internal_name_rejects_empty() {
    let dir = tempfile::tempdir().unwrap();
    let tg_path = dir.path().join("x.TgPcDx");
    std::fs::write(&tg_path, b"").unwrap();
    assert!(update_tgpcdx_internal_name(&tg_path, "   ").is_err());
}

#[test]
fn update_tgpcdx_internal_name_rejects_xml_input() {
    let dir = tempfile::tempdir().unwrap();
    let tg_path = dir.path().join("x.TgPcDx");
    let xml = b"<cHcTexture><Name d:type=\"cDeltaString\">Old</Name></cHcTexture>";
    std::fs::write(&tg_path, xml).unwrap();

    assert!(update_tgpcdx_internal_name(&tg_path, "New").is_err());
    assert_eq!(std::fs::read(&tg_path).unwrap(), xml);
}

fn group_bytes() -> Vec<u8> {
    let group = SerzNode::Element {
        name: "cHcTextureGroup".into(),
        id: 1,
        version: 2,
        children: [r"P\A", r"P\B"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| {
                let prop = |key: &str, ty: &str, val: &str| SerzNode::Property {
                    name: key.into(),
                    type_name: ty.into(),
                    value: val.into(),
                    alt_encoding: None,
                };
                SerzNode::Element {
                    name: "cHcTexture".into(),
                    id: i as u32 + 2,
                    version: 2,
                    children: vec![
                        prop("Name", "cDeltaString", name),
                        SerzNode::Element {
                            name: "cHcImageDx".into(),
                            id: 4 + i as u32,
                            version: 4,
                            children: vec![
                                prop("Format", "cDeltaString", "HC_IMAGE_FORMAT_COMPRESSED"),
                                prop("Width", "sUInt16", "4"),
                                prop("Height", "sUInt16", "4"),
                                SerzNode::Blob {
                                    data: vec![i as u8; 8],
                                },
                            ],
                        },
                    ],
                }
            })
            .collect(),
    };
    encode_tgpcdx_to_vec(&group, None).unwrap()
}

#[test]
fn group_edits_and_recovery_are_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("group.TgPcDx");
    let original = group_bytes();
    fs::write(&path, &original).unwrap();
    rename_texture(&path, 0, None, r"P\A").unwrap();
    assert_eq!(fs::read(&path).unwrap(), original);
    assert!(backups(&path).is_empty());
    rename_texture(&path, 1, Some(r"P\B"), "P/C").unwrap();
    let changed = fs::read(&path).unwrap();
    for index in 0..2 {
        let (mips, info, labels) = load_tgpcdx_bundle(&changed, None, index).unwrap();
        assert_eq!(labels, [r"P\A", r"P\C"]);
        assert_eq!(info.unwrap().name, labels[index]);
        assert_eq!(mips.len(), 1);
        assert_eq!(mips[0].data, [index as u8; 8]);
    }
    assert!(rename_texture(&path, 1, Some(r"P\B"), "Wrong").is_err());
    fs::write(append_path_suffix(&path, ".bak1"), b"SERZbroken").unwrap();
    assert!(restore_tgpcdx_from_backup(&path, ".bak1").is_err());
    assert_eq!(fs::read(&path).unwrap(), changed);
    restore_tgpcdx_from_backup(&path, ".bak").unwrap();
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(backups(&path), [".bak2", ".bak1", ".bak"]);
    restore_tgpcdx_from_backup(&path, ".bak2").unwrap();
    assert_eq!(fs::read(&path).unwrap(), changed);
    assert_eq!(
        fs::read(append_path_suffix(&path, ".bak3")).unwrap(),
        original
    );
}

#[test]
fn unswizzle_rectangular_bc_blocks() {
    let block = super::serz_parse::ImageMip {
        format: "HC_IMAGE_FORMAT_COMPRESSED".into(),
        width: 16,
        height: 8,
        swizzled: true,
        data: (0..8).flat_map(|i| [i; 8]).collect(),
    };
    let mips = super::decode::prepare_mips(vec![block]).unwrap();
    assert_eq!(
        mips[0]
            .data
            .chunks_exact(8)
            .map(|p| p[0])
            .collect::<Vec<_>>(),
        [0, 1, 4, 5, 2, 3, 6, 7]
    );
}

#[test]
fn export_and_import_selected_member() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("group.TgPcDx");
    let dds = dir.path().join("image.dds");
    fs::write(&path, group_bytes()).unwrap();
    export_tgpcdx_to_dds(&path, &dds, 1).unwrap();
    let exported = ddsfile::Dds::read(fs::File::open(&dds).unwrap()).unwrap();
    assert_eq!(exported.data, [1; 8]);
    assert!(convert_dds_to_tgpcdx_report(&dds, &path, 0, Some("stale")).is_err());
    convert_dds_to_tgpcdx_report(&dds, &path, 0, Some(r"P\A")).unwrap();
    let result = fs::read(path).unwrap();
    for index in 0..2 {
        let (mips, _, labels) = load_tgpcdx_bundle(&result, None, index).unwrap();
        assert_eq!(mips[0].data, [1; 8]);
        assert_eq!(labels, [r"P\A", r"P\B"]);
    }
}
