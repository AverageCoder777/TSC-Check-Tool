use super::*;

fn parse(xml: &str) -> SerzNode {
    SerzNode::from_xml_str(&format!(
        r#"<Root xmlns:d="http://www.kuju.com/TnT/2003/Delta">{xml}</Root>"#
    ))
    .unwrap()
    .0
}

#[test]
fn rejects_partial_records_and_trailing_bytes() {
    let root = parse("<Element><Nested/></Element>");
    let mut bytes = encode_binary_tree(&root, None).unwrap();
    for end in 0..bytes.len() {
        assert!(
            SerzReader::new(&bytes[..end]).parse().is_err(),
            "accepted {end} bytes"
        );
    }
    let len = bytes.len();
    bytes[len - 2] = 1;
    assert!(SerzReader::new(&bytes).parse().is_err());
    bytes[len - 2] = 0;
    bytes.push(0);
    assert!(SerzReader::new(&bytes).parse().is_err());
}

#[test]
fn binary_round_trip_preserves_arrays_strings_names_and_preamble() {
    let root = parse(
        r#"<A-B d:numElements="4" d:elementType="sFloat32">0.00000001 -0 1.2345678 0</A-B><e d:type="cDeltaString"> Путь &amp; &lt;Ä&gt; </e>"#,
    );
    let preamble = SerzPreamble { flag: 1, val: 42 };
    let mut bytes = encode_binary_tree(&root, Some(&preamble)).unwrap();
    let mut reader = SerzReader::new(&bytes);
    let decoded = reader.parse().unwrap();
    assert_eq!(decoded, root);
    assert_eq!(reader.preamble, Some(preamble));
    let xml = SerzReader::to_xml(&decoded, 0, true);
    assert_eq!(SerzNode::from_xml_str(&xml).unwrap().0, root);
    let i = bytes.windows(2).position(|w| w == "Ä".as_bytes()).unwrap();
    bytes[i] = 255;
    assert!(SerzReader::new(&bytes).parse().is_err());
}

fn reference(path: &str) -> String {
    format!(
        r#"<BlueprintID><iBlueprintLibrary-cAbsoluteBlueprintID><BlueprintSetID><iBlueprintLibrary-cBlueprintSetID><Provider d:type="cDeltaString">P</Provider><Product d:type="cDeltaString">X</Product></iBlueprintLibrary-cBlueprintSetID></BlueprintSetID><BlueprintID d:type="cDeltaString">{path}</BlueprintID></iBlueprintLibrary-cAbsoluteBlueprintID></BlueprintID>"#
    )
}

#[test]
fn deletion_uses_direct_blueprint_and_keeps_repeated_prefix() {
    let other = format!(
        "<cDynamicEntity><Component>{}</Component>{}</cDynamicEntity>",
        reference("P/X/a.xml"),
        reference("a.xml")
    );
    let mut root = parse(&format!(
        "{other}<cDynamicEntity>{}</cDynamicEntity>",
        reference("P/X/a.xml")
    ));
    assert_eq!(root.remove_c_dynamic_entities("P", "X", "P/X/a.bin"), 1);
    assert_eq!(root, parse(&other));
}

#[test]
fn deleting_ribbon_keeps_container_and_mixed_sections() {
    let section = |id| {
        format!(
            "<Network-cSectionGenericProperties>{}</Network-cSectionGenericProperties>",
            reference(id)
        )
    };
    let a = section("a.xml");
    let b = section("b.xml");
    let container = |extra: &str| {
        format!(
            "<Network-cRoadRibbonContainer><Ribbon>{extra}<Network-cRoadRibbon>{a}{b}</Network-cRoadRibbon></Ribbon><Node/></Network-cRoadRibbonContainer>"
        )
    };
    let mut root = parse(&container(&format!(
        "<Network-cRoadRibbon>{a}</Network-cRoadRibbon>"
    )));
    assert_eq!(root.remove_loft_ribbons("P", "X", "a.xml"), 1);
    assert_eq!(root, parse(&container("")));
}

#[test]
fn accepts_signed_serz_ids_and_rejects_malformed_blob() {
    let root = parse(r#"<Node d:id="-1"><Link d:type="ref">-1</Link></Node>"#);
    assert_eq!(
        root,
        parse(r#"<Node d:id="4294967295"><Link d:type="ref">4294967295</Link></Node>"#)
    );
    assert!(SerzNode::from_xml_str("<Root><blob>ABz</blob></Root>").is_err());
}

#[test]
fn six_digit_float_keeps_significant_zeroes() {
    let root = parse(r#"<F d:type="sFloat32">100000</F>"#);
    let bytes = encode_binary_tree(&root, None).unwrap();
    let decoded = SerzReader::new(&bytes).parse().unwrap();
    assert_eq!(encode_binary_tree(&decoded, None).unwrap(), bytes);
}

#[test]
fn replacement_is_scoped_to_one_absolute_reference() {
    let mut root = parse(&format!("{}{}", reference("a.xml"), reference("P/X/a.xml")));
    assert_eq!(
        root.replace_blueprint_references("P", "X", "a.bin", "Q", "Y", "b.xml"),
        1
    );
    let changed = reference("b.xml")
        .replace(">P<", ">Q<")
        .replace(">X<", ">Y<");
    assert_eq!(root, parse(&format!("{changed}{}", reference("P/X/a.xml"))));
}

#[test]
fn report_stale_binary_child_count_and_recalculate_on_save() {
    let wrong = r#"<Root xmlns:d="urn:d" d:serz_ver="7"><Part/></Root>"#;
    let issues = structure::check_xml(wrong).unwrap();
    assert_eq!(issues[0].code, "count");
    assert!(issues[0].warning);
    let mut bytes = compile_tracks_xml_to_bin(wrong).unwrap();
    let mut reader = SerzReader::new(&bytes);
    reader.read_root().unwrap();
    let pos = reader.cursor.position() as usize + 4;
    bytes[pos..pos + 4].copy_from_slice(&7u32.to_le_bytes());
    let mut inspector = blueprint::Inspector::default();
    SerzReader::new(&bytes)
        .visit_fields(|evt| inspector.observe(&evt))
        .unwrap();
    let profile = inspector.finish(false);
    assert_eq!(profile.issues[0].code, "count");
    let rebuilt = compile_tracks_xml_to_bin(&tracks_bin_to_xml(&bytes).unwrap()).unwrap();
    assert_eq!(
        rebuilt,
        compile_tracks_xml_to_bin("<Root><Part/></Root>").unwrap()
    );
}
