//! Read-only suggestions. Never rewrite a document or choose between targets.
use super::{SerzNode, SerzReader, reader::write_xml};
use SerzNode::{Element, Property};

pub(crate) struct Suggestion {
    pub child: String,
    pub xml: String,
}

fn block<'a>(node: &'a SerzNode, key: &str) -> Option<&'a [SerzNode]> {
    match node {
        Element {
            name,
            id: 0,
            children,
            ..
        } if name == key => Some(children),
        _ => None,
    }
}
fn scalar<'a>(node: &'a SerzNode, key: &str) -> Option<&'a str> {
    match node {
        Property {
            name,
            type_name,
            value,
            alt_encoding: None,
        } if name == key && type_name == "cDeltaString" => Some(value),
        _ => None,
    }
}
fn wrapper(name: &str, children: Vec<SerzNode>) -> SerzNode {
    Element {
        name: name.into(),
        id: 0,
        version: children.len() as u32,
        children,
    }
}

const ABS: &str = "iBlueprintLibrary::cAbsoluteBlueprintID";
const SET: &str = "iBlueprintLibrary::cBlueprintSetID";

fn misplaced_link(node: &SerzNode) -> Option<SerzNode> {
    let [abs] = block(node, "BlueprintID")? else {
        return None;
    };
    let [set_id] = block(abs, ABS)? else {
        return None;
    };
    let [set] = block(set_id, "BlueprintSetID")? else {
        return None;
    };
    let [provider, product, rest @ ..] = block(set, SET)? else {
        return None;
    };
    let nested = match rest {
        [secondary] => secondary,
        [primary, secondary] if block(primary, "PrimaryNamedTextureSet")?.is_empty() => secondary,
        _ => return None,
    };
    let [inner] = block(nested, "SecondaryNamedTextureSet")? else {
        return None;
    };
    let [inner_id, target] = block(inner, ABS)? else {
        return None;
    };
    let [inner_set] = block(inner_id, "BlueprintSetID")? else {
        return None;
    };
    let [p, q] = block(inner_set, SET)? else {
        return None;
    };
    if !scalar(p, "Provider")?.is_empty() || !scalar(q, "Product")?.is_empty() {
        return None;
    }
    let vendor = scalar(provider, "Provider")?;
    let pack = scalar(product, "Product")?.trim_end_matches(['\r', '\n']);
    let path = scalar(target, "BlueprintID")?;
    if [vendor, pack, path]
        .iter()
        .any(|s| s.is_empty() || s.trim() != *s || s.chars().any(char::is_control))
        || !path.to_ascii_lowercase().ends_with(".xml")
    {
        return None;
    }
    let mut cleaned = product.clone();
    if let Property { value, .. } = &mut cleaned {
        *value = pack.into();
    }
    let new_set = wrapper(SET, vec![provider.clone(), cleaned]);
    let new_id = wrapper("BlueprintSetID", vec![new_set]);
    Some(wrapper(
        "BlueprintID",
        vec![wrapper(ABS, vec![new_id, target.clone()])],
    ))
}

pub(crate) fn child_suggestion(raw: &[u8]) -> Option<Suggestion> {
    fn walk(node: &SerzNode, hits: &mut Vec<Suggestion>, names: &mut Vec<String>) {
        let Element { name, children, .. } = node else {
            return;
        };
        if name == "cEntityContainerBlueprint::sChild" {
            if let Some(label) = children.first().and_then(|n| scalar(n, "ChildName")) {
                names.push(label.into());
                if !label.trim().is_empty()
                    && !label.chars().any(char::is_control)
                    && let [_, link, matrix, tail @ ..] = children.as_slice()
                    && matches!(matrix,Element{name,..} if name=="Matrix")
                    && (tail.is_empty()
                        || matches!(tail,[p] if scalar(p,"ParentNodeName").is_some()))
                    && let Some(suggested) = misplaced_link(link)
                {
                    let mut xml = String::new();
                    write_xml(&suggested, 0, false, true, &mut xml);
                    hits.push(Suggestion {
                        child: label.into(),
                        xml,
                    });
                }
            }
        }
        for child in children {
            walk(child, hits, names);
        }
    }
    let tree = SerzReader::new(raw).parse().ok()?;
    let (mut hits, mut names) = (vec![], vec![]);
    walk(&tree, &mut hits, &mut names);
    if hits.len() != 1 {
        return None;
    }
    let hit = hits.pop()?;
    (names.iter().filter(|n| **n == hit.child).count() == 1).then_some(hit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::serz::{compile_tracks_xml_to_bin, structure::check_xml, tracks_bin_to_xml};

    fn verify(raw: &[u8]) -> Suggestion {
        let hint = child_suggestion(raw).unwrap();
        let xml = tracks_bin_to_xml(raw).unwrap();
        let original = check_xml(&xml).unwrap();
        assert!(original.iter().any(|issue| {
            issue
                .guidance()
                .contains("/iBlueprintLibrary-cAbsoluteBlueprintID/BlueprintID")
        }));
        let marker = format!(">{}</ChildName>", hint.child);
        let pos = xml.find(&marker).unwrap();
        let start = pos + xml[pos..].find("<BlueprintID ").unwrap();
        let end = pos + xml[pos..].find("<Matrix").unwrap();
        let corrected = format!("{}{}{}", &xml[..start], hint.xml, &xml[end..]);
        assert!(check_xml(&corrected).unwrap().is_empty());
        let bytes = compile_tracks_xml_to_bin(&corrected).unwrap();
        let mut inspector = super::super::blueprint::Inspector::default();
        SerzReader::new(&bytes)
            .visit_fields(|evt| inspector.observe(&evt))
            .unwrap();
        let profile = inspector.finish(false);
        assert!(profile.conflict.is_none() && profile.issues.is_empty());
        assert!(child_suggestion(&bytes).is_none());
        hint
    }

    #[test]
    fn unambiguous_child_only() {
        let src = r#"<cBlueprintLoader xmlns:d="http://www.kuju.com/TnT/2003/Delta"><Blueprint><cSceneryBlueprint>
        <ContainerComponent><cEntityContainerBlueprint><Children><cEntityContainerBlueprint-sChild>
        <ChildName d:type="cDeltaString">Lamp</ChildName>
        <BlueprintID><iBlueprintLibrary-cAbsoluteBlueprintID><BlueprintSetID><iBlueprintLibrary-cBlueprintSetID>
        <Provider d:type="cDeltaString">Test</Provider><Product d:type="cDeltaString">Pack&#13;</Product>
        <SecondaryNamedTextureSet><iBlueprintLibrary-cAbsoluteBlueprintID><BlueprintSetID><iBlueprintLibrary-cBlueprintSetID>
        <Provider d:type="cDeltaString"/><Product d:type="cDeltaString"/>
        </iBlueprintLibrary-cBlueprintSetID></BlueprintSetID><BlueprintID d:type="cDeltaString">A&amp;B.xml</BlueprintID>
        </iBlueprintLibrary-cAbsoluteBlueprintID></SecondaryNamedTextureSet></iBlueprintLibrary-cBlueprintSetID></BlueprintSetID></iBlueprintLibrary-cAbsoluteBlueprintID></BlueprintID>
        <Matrix/></cEntityContainerBlueprint-sChild></Children></cEntityContainerBlueprint></ContainerComponent>
        </cSceneryBlueprint></Blueprint></cBlueprintLoader>"#;
        let hint = verify(&compile_tracks_xml_to_bin(src).unwrap());
        assert!(hint.xml.contains("A&amp;B.xml"));
        assert!(!hint.xml.contains("&#13;"));
        let extra = src.replace(
            "<SecondaryNamedTextureSet>",
            "<Extra/><SecondaryNamedTextureSet>",
        );
        assert!(child_suggestion(&compile_tracks_xml_to_bin(&extra).unwrap()).is_none());
    }
    #[test]
    #[ignore = "Read-only check of installed PowerLines samples"]
    fn check_pole_links() {
        let dir = std::path::PathBuf::from(std::env::var_os("POLE_SAMPLES").unwrap());
        for side in ["Links", "Rechts"] {
            let file = dir.join(format!("vT_LichtstrommastHolz_Laterne{side}.bin"));
            let raw = std::fs::read(file).unwrap();
            let hint = verify(&raw);
            assert_eq!(hint.child, "Licht");
            assert!(
                hint.xml
                    .contains(r"Scenery\Lights\PointLightTTBgrau128.xml")
            );
            assert!(hint.xml.contains(">Berlin-Leipzig</Product>"));
            assert!(!hint.xml.contains("TextureSet"));
            let xml = tracks_bin_to_xml(&raw).unwrap();
            for ambiguous in [
                xml.replace("></Provider>", ">Other</Provider>"),
                xml.replace("PointLightTTBgrau128.xml", ""),
            ] {
                assert!(
                    child_suggestion(&compile_tracks_xml_to_bin(&ambiguous).unwrap()).is_none()
                );
            }
            println!("{}", hint.xml);
        }
    }
}
