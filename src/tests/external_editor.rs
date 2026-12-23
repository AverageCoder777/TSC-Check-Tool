use super::*;
use crate::common::serz::{
    SerzNode, SerzPreamble, SerzReader, encode_tgpcdx_to_vec, encode_to_vec, validate_tgpcdx_binary,
};
use std::fs;
use tempfile;

#[test]
fn damaged_closing_tag_can_be_edited_and_recompiled() {
    let path = Path::new("repair.bin");
    let mut bytes = compile_checked(path, r#"<Root xmlns:d="http://www.kuju.com/TnT/2003/Delta"><A><Value d:type="cDeltaString">text</Value></A><After/></Root>"#).unwrap();
    let close = bytes.windows(2).position(|w| w == [0xff, 0x70]).unwrap();
    bytes.splice(close..close, [0xff, 0x70, 2, 0]);
    assert!(tracks_bin_to_xml(&bytes).is_err());
    let draft = crate::common::serz::recovery_xml(&bytes).unwrap();
    assert!(draft.contains("unexpected closing tag"));
    assert!(draft.contains("<After>"));
    assert!(compile_checked(path, &draft).is_err());
    let fixed = draft
        .rsplit_once("</Value>")
        .map(|(a, b)| format!("{a}{b}"))
        .unwrap();
    let rebuilt = compile_checked(path, &fixed).unwrap();
    assert!(tracks_bin_to_xml(&rebuilt).unwrap().contains("<After/>"));
    bytes.pop();
    let partial = crate::common::serz::recovery_xml(&bytes).unwrap();
    assert!(partial.contains("INCOMPLETE"));
    assert!(compile_checked(path, &format!("<Root/><!-- SERZ: INCOMPLETE -->")).is_err());
    assert!(crate::common::serz::recovery_xml(b"not SERZ").is_err());
}

fn texture_node(blob: Vec<u8>) -> SerzNode {
    SerzNode::Element {
        name: "cHcTexture".into(),
        id: 1,
        version: 1,
        children: vec![
            SerzNode::Property {
                name: "Name".into(),
                type_name: "cDeltaString".into(),
                value: "OldTexture".into(),
                alt_encoding: None,
            },
            SerzNode::Element {
                name: "cHcTextureData".into(),
                id: 2,
                version: 1,
                children: vec![SerzNode::Element {
                    name: "Mip".into(),
                    id: 3,
                    version: 1,
                    children: vec![SerzNode::Element {
                        name: "cHcImageDx".into(),
                        id: 4,
                        version: 1,
                        children: vec![SerzNode::Blob { data: blob }],
                    }],
                }],
            },
        ],
    }
}

fn find_property<'a>(node: &'a SerzNode, property_name: &str) -> Option<&'a str> {
    match node {
        SerzNode::Element { children, .. } => children
            .iter()
            .find_map(|child| find_property(child, property_name)),
        SerzNode::Property { name, value, .. } if name == property_name => Some(value),
        _ => None,
    }
}

fn collect_blobs<'a>(node: &'a SerzNode, blobs: &mut Vec<&'a [u8]>) {
    match node {
        SerzNode::Element { children, .. } => {
            for child in children {
                collect_blobs(child, blobs);
            }
        }
        SerzNode::Blob { data } => blobs.push(data),
        _ => {}
    }
}

#[test]
fn texture_editor_xml_round_trip_preserves_binary_blob() {
    let blob = vec![0xFF, 0xAA, 0x80, 0x42, 0x00, 0xFE, 0xFF, 0x01];
    let preamble = SerzPreamble {
        flag: 0x01,
        val: 0x1234_5678,
    };
    let original = encode_tgpcdx_to_vec(&texture_node(blob.clone()), Some(&preamble)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("texture.TgPcDx");
    let temp_xml = generate_temp_xml_path(&target);
    fs::write(&target, &original).unwrap();

    let xml = resolve_temp_xml(&target, &temp_xml).unwrap().unwrap();
    let edited_xml = xml.replace("OldTexture", "RenamedTexture");
    assert_ne!(xml, edited_xml);
    let saved = compile_xml_for_target(&target, &edited_xml).unwrap();
    let invalid_blob_size = edited_xml.replace(
        &format!("d:size=\"{}\"", blob.len()),
        &format!("d:size=\"{}\"", blob.len() + 1),
    );
    assert!(compile_xml_for_target(&target, &invalid_blob_size).is_err());

    assert_eq!(&saved[..10], b"SERZ\0\0\x01\0\xFF\x43");
    let root = validate_tgpcdx_binary(&saved, Some(&[blob.len()])).unwrap();
    assert_eq!(find_property(&root, "Name"), Some("RenamedTexture"));
    let mut saved_blobs = Vec::new();
    collect_blobs(&root, &mut saved_blobs);
    assert_eq!(saved_blobs, vec![blob.as_slice()]);
    let parsed_preamble = {
        let mut reader = SerzReader::new(&saved);
        reader.parse().unwrap();
        reader.preamble.unwrap()
    };
    assert_eq!(parsed_preamble.flag, 0x01);
    assert_eq!(parsed_preamble.val, 0x1234_5678);
}

#[test]
fn geometry_editor_xml_round_trip_preserves_binary_blob() {
    let blob = vec![0xFF, 0xAA, 0x80, 0x42, 0x00, 0xFE, 0xFF, 0x01];
    let preamble = SerzPreamble {
        flag: 0x01,
        val: 0x1234_5678,
    };
    let original = encode_to_vec(&texture_node(blob.clone()), Some(&preamble)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("model.GeoPcDx");
    let temp_xml = generate_temp_xml_path(&target);
    fs::write(&target, &original).unwrap();

    let xml = resolve_temp_xml(&target, &temp_xml).unwrap().unwrap();
    let edited_xml = xml.replace("OldTexture", "RenamedTexture");
    let saved = compile_xml_for_target(&target, &edited_xml).unwrap();

    let mut reader = SerzReader::new(&saved);
    let root = reader.parse().unwrap();
    assert_eq!(find_property(&root, "Name"), Some("RenamedTexture"));
    let mut saved_blobs = Vec::new();
    collect_blobs(&root, &mut saved_blobs);
    assert_eq!(saved_blobs, vec![blob.as_slice()]);
    assert_eq!(reader.preamble.as_ref(), Some(&preamble));
}

#[test]
fn tracks_small_height_edit_preserves_other_floats() {
    let root = SerzNode::Element {
        name: "cRecordSet".into(),
        id: 42,
        version: 2,
        children: vec![
            SerzNode::Property {
                name: "_height".into(),
                type_name: "sFloat32".into(),
                value: f32::from_bits(0x409b85f0).to_string(),
                alt_encoding: None,
            },
            SerzNode::Property {
                name: "_other".into(),
                type_name: "sFloat64".into(),
                value: "1.23456789012345".into(),
                alt_encoding: None,
            },
        ],
    };
    let path = Path::new("Tracks.bin");
    let original = encode_to_vec(&root, None).unwrap();
    let xml = tracks_bin_to_xml(&original).unwrap();
    assert_eq!(compile_xml_for_target(path, &xml).unwrap(), original);
    let edited = xml.replace(">4.8601</_height>", ">4.86011</_height>");
    assert_ne!(xml, edited);
    let bytes = compile_xml_for_target(path, &edited).unwrap();
    let mut expected = root.clone();
    if let SerzNode::Element { children, .. } = &mut expected
        && let SerzNode::Property { value, .. } = &mut children[0]
    {
        *value = "4.86011".into();
    }
    assert_eq!(bytes, encode_to_vec(&expected, None).unwrap());
    let edited = xml.replace("1.23456789012345", "1.23456789012346");
    assert_ne!(compile_xml_for_target(path, &edited).unwrap(), original);
}

#[test]
fn automatic_repair_backs_up_verified_input_and_refuses_stale_plan() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wagon.bin");
    let valid = compile_checked(&path, "<Root><Front/><Rear/></Root>").unwrap();
    let mut raw = valid.clone();
    raw.truncate(raw.len() - 4);
    let plan = crate::common::serz::repair::plan(&raw).unwrap();
    fs::write(&path, b"new contents").unwrap();
    assert!(install_repair(&path, &raw, &plan).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"new contents");
    assert!(!dir.path().join("wagon.bin.bak").exists());
    fs::write(&path, &raw).unwrap();
    fs::write(dir.path().join("wagon.bin.bak"), b"older").unwrap();
    let backup = install_repair(&path, &raw, &plan).unwrap();
    assert_eq!(
        fs::read(dir.path().join("wagon.bin.bak")).unwrap(),
        b"older"
    );
    assert_eq!(fs::read(backup).unwrap(), raw);
    assert_eq!(fs::read(&path).unwrap(), valid);
    assert_eq!(
        resolve_temp_xml(&path, &generate_temp_xml_path(&path))
            .unwrap()
            .unwrap(),
        plan.xml
    );
}
