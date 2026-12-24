//! Red Hat XML follows xml-model on temporary *.bin.xml documents. No global
//! file associations or schema attributes are added to the user's assets.
use super::{RULES, Rule};
use std::{fmt::Write as _, fs, io, path::Path, sync::LazyLock};

const DELTA: &str = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="http://www.kuju.com/TnT/2003/Delta"><xs:attribute name="type" type="xs:string"/></xs:schema>"#;

fn xsd_type(name: &str) -> &str {
    match name {
        "sUInt8" => "unsignedByte",
        "sUInt16" => "unsignedShort",
        "sUInt32" => "unsignedInt",
        "sUInt64" => "unsignedLong",
        "sInt8" => "byte",
        "sInt16" => "short",
        "sInt32" => "int",
        "sInt64" => "long",
        "sFloat32" => "float",
        "sFloat64" => "double",
        "bool" => "boolean",
        "ref" => "integer",
        _ => "string",
    }
}

fn type_id(name: &str) -> String {
    format!("T_{}", name.replace('/', "__"))
}

fn write_rule(out: &mut String, name: &str, r: &Rule) {
    let (group, limits) = match r.mode {
        "seq" => ("sequence", ""),
        "all" => ("all", ""),
        "one" => ("choice", ""),
        "optional" => ("choice", r#" minOccurs="0""#),
        _ => ("choice", r#" minOccurs="0" maxOccurs="unbounded""#),
    };
    writeln!(
        out,
        r#"<xs:complexType name="{}"><xs:{group}{limits}>"#,
        type_id(name)
    )
    .unwrap();
    for c in &r.children {
        let min = usize::from(group == "choice" || c.count == b'!');
        let max = if c.count == b'*' && group != "choice" {
            "unbounded"
        } else {
            "1"
        };
        let ty = if let Some(nested) = c.nested {
            type_id(nested)
        } else if matches!(c.ty, "node" | "any" | "array") {
            "xs:anyType".into()
        } else {
            format!("P_{}", c.ty)
        };
        writeln!(
            out,
            r#"<xs:element name="{}" type="{ty}" minOccurs="{min}" maxOccurs="{max}"/>"#,
            c.name
        )
        .unwrap();
    }
    write!(out, "</xs:{group}>").unwrap();
    // Element-only content already accepts XML whitespace but no text.
    if name == "Children" {
        out.push_str(r#"<xs:attribute ref="d:type" fixed="cDeltaString"/>"#);
    }
    out.push_str(r#"<xs:anyAttribute processContents="skip"/></xs:complexType>"#);
    out.push('\n');
}

static SCHEMA: LazyLock<String> = LazyLock::new(|| {
    let mut out = String::from(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:d="http://www.kuju.com/TnT/2003/Delta">
<xs:import namespace="http://www.kuju.com/TnT/2003/Delta" schemaLocation="delta.xsd"/>
<xs:element name="cBlueprintLoader" type="T_cBlueprintLoader"/>
"#,
    );
    let mut rules = RULES.iter().collect::<Vec<_>>();
    rules.sort_by_key(|(name, _)| **name);
    let mut properties = std::collections::BTreeSet::new();
    for (&name, r) in rules {
        write_rule(&mut out, name, r);
        for c in &r.children {
            if !matches!(c.ty, "node" | "any" | "array") {
                properties.insert(c.ty);
            }
        }
    }
    for p in properties {
        writeln!(out,r#"<xs:complexType name="P_{p}"><xs:simpleContent><xs:extension base="xs:{}"><xs:attribute ref="d:type" fixed="{p}" use="required"/><xs:anyAttribute processContents="skip"/></xs:extension></xs:simpleContent></xs:complexType>"#,xsd_type(p)).unwrap();
    }
    out.push_str("</xs:schema>");
    out
});

fn store(path: &Path, text: &str) -> io::Result<()> {
    if fs::read(path).is_ok_and(|b| b == text.as_bytes()) {
        return Ok(());
    }
    fs::write(path, text)
}
fn install(dir: &Path) -> io::Result<String> {
    fs::create_dir_all(dir)?;
    store(&dir.join("delta.xsd"), DELTA)?;
    let path = dir.join("blueprints.xsd");
    store(&path, &SCHEMA)?;
    let mut uri = String::from("file://");
    let path = path.to_string_lossy().replace('\\', "/");
    if !path.starts_with('/') {
        uri.push('/');
    }
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/:_-.".contains(&b) {
            uri.push(b as char);
        } else {
            write!(uri, "%{b:02X}").unwrap();
        }
    }
    Ok(uri)
}
pub(super) fn associate(xml: &mut String, dir: &Path) -> io::Result<()> {
    if xml.contains("<?xml-model") || !xml.contains("<cBlueprintLoader") {
        return Ok(());
    }
    let uri = install(dir)?;
    let start = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let index = xml.len() - start.len()
        + if start.starts_with("<?xml ") {
            start.find("?>").map_or(0, |i| i + 2)
        } else {
            0
        };
    xml.insert_str(
        index,
        &format!(
            "\n<?xml-model href=\"{uri}\" schematypens=\"http://www.w3.org/2001/XMLSchema\"?>\n"
        ),
    );
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn editor_binding_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let mut xml = String::from(
            r#"<?xml version="1.0"?><cBlueprintLoader><Blueprint><cSceneryBlueprint/></Blueprint></cBlueprintLoader>"#,
        );
        let before = crate::common::serz::compile_tracks_xml_to_bin(&xml).unwrap();
        associate(&mut xml, &dir.path().join("Тест #1")).unwrap();
        associate(&mut xml, dir.path()).unwrap();
        assert_eq!(xml.matches("<?xml-model").count(), 1);
        assert!(xml.contains("%20%231"));
        assert_eq!(
            before,
            crate::common::serz::compile_tracks_xml_to_bin(&xml).unwrap()
        );
    }
    #[test]
    #[ignore = "Export generated schemas for integration tests"]
    fn export_xsd() {
        install(&std::env::current_dir().unwrap().join("target/schema")).unwrap();
    }
}
