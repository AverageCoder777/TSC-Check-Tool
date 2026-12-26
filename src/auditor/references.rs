use super::*;
use crate::common::serz::{FieldEvent, SerzReader};
use AssetResourceKind::*;

type Refs = Vec<(AssetResourceKind, String)>;
#[derive(Default)]
struct Frame {
    tag: String,
    start: usize,
    invisible: bool,
    wang: bool,
    bases: Vec<String>,
    blueprint: Option<[String; 3]>,
}

#[cfg(test)]
pub(super) fn parse(bytes: &[u8], ext: &str, product: &Path) -> Result<Refs, String> {
    parse_profiled(bytes, ext, product, &mut None)
}
pub(super) fn parse_profiled(
    bytes: &[u8],
    ext: &str,
    product: &Path,
    profile: &mut Option<Box<crate::common::serz::blueprint::Profile>>,
) -> Result<Refs, String> {
    use FieldEvent::*;
    let binary = bytes.starts_with(b"SERZ");
    let mut inspector = crate::common::serz::blueprint::Inspector::default();
    let mut stack: Vec<Frame> = vec![];
    let mut refs = vec![];
    let mut visit = |event| {
        if ext == "bin" {
            if binary {
                inspector.observe(&event);
            } else {
                inspector.observe_class(&event);
            }
        }
        match event {
            Field(_, _) | CountMismatch(..) => (),
            Start(name) => {
                let tag = name.to_ascii_lowercase();
                let blueprint =
                    (tag == "iblueprintlibrary-cabsoluteblueprintid").then(Default::default);
                stack.push(Frame {
                    tag,
                    start: refs.len(),
                    blueprint,
                    ..Default::default()
                });
            }
            Value(name, value, _) => {
                let tag = name.to_ascii_lowercase();
                let v = value.trim();
                if let Some(fields) = stack.iter_mut().rev().find_map(|f| f.blueprint.as_mut()) {
                    match tag.as_str() {
                        "provider" => fields[0] = v.into(),
                        "product" => fields[1] = v.into(),
                        "blueprintid" => fields[2] = v.into(),
                        _ => (),
                    }
                    return;
                }
                if tag == "shadername"
                    && v.eq_ignore_ascii_case("invisible")
                    && let Some(f) = stack.iter_mut().rev().find(|f| {
                        matches!(
                            f.tag.as_str(),
                            "chcexplicitstatematerial" | "ceffectmaterialdx"
                        )
                    })
                {
                    f.invisible = true;
                }
                if let Some(f) = stack.last_mut()
                    && f.tag == "cmixtexdescriptor"
                {
                    if tag.contains("wang") && matches!(v, "true" | "eTrue" | "1") {
                        f.wang = true
                    }
                    if tag.starts_with("base")
                        && tag.ends_with("texturename")
                        && !v.is_empty()
                        && !is_numeric_token(v)
                    {
                        f.bases.push(v.into());
                        return;
                    }
                }
                let parent = if tag == "path" && stack.iter().any(|f| f.tag == "scriptcomponent") {
                    "scriptcomponent"
                } else {
                    stack.last().map_or("", |f| &f.tag)
                };
                leaf(&tag, v, ext, parent, &mut refs);
            }
            End => {
                let f = stack.pop().expect("balanced reader events");
                if f.invisible {
                    refs.truncate(f.start);
                    return;
                }
                if let Some([mut provider, mut pack, mut id]) = f.blueprint
                    && !id.is_empty()
                    && !is_numeric_token(&id)
                {
                    if provider.is_empty() || pack.is_empty() {
                        let (p, q) = provider_product_from_root(product).unwrap_or_default();
                        if provider.is_empty() {
                            provider = p
                        }
                        if pack.is_empty() {
                            pack = q
                        }
                    }
                    if ends_with_ignore_ascii_case(&id, ".xml") {
                        id.truncate(id.len() - 4);
                    }
                    refs.push((
                        ChildBlueprint,
                        format!(
                            "{provider}\\{pack}\\{}",
                            ensure_extension(&id, ChildBlueprint)
                        ),
                    ));
                }
                for base in f.bases {
                    if f.wang {
                        for c in 'A'..='H' {
                            refs.push((Texture, format!("{base}_{c}")))
                        }
                    } else {
                        refs.push((Texture, base))
                    }
                }
            }
        }
    };
    let mut issues = None;
    if binary {
        SerzReader::new(bytes).visit_fields(&mut visit)?;
    } else {
        use xml::reader::XmlEvent::*;
        let xml = crate::assets::decode_xml_bytes(bytes);
        if ext.eq_ignore_ascii_case("geopcdx") && !xml.trim_start().starts_with('<') {
            return Err(format!(
                "Unknown GeoPcDx: {} bytes, prefix {:02X?}",
                bytes.len(),
                &bytes[..bytes.len().min(8)]
            ));
        }
        if xml.trim().is_empty() {
            return Err("Empty input".into());
        }
        if ext == "bin" {
            issues = Some(crate::common::serz::structure::check_xml(&xml)?);
        }
        let mut elements: Vec<(String, String, bool)> = vec![];
        for event in xml::reader::EventReader::from_str(&xml) {
            match event.map_err(|e| format!("XML: {e}"))? {
                StartElement { name, .. } => {
                    if elements.len() > 256 {
                        return Err("XML depth".into());
                    }
                    if let Some(frame) = elements.last_mut()
                        && !frame.2
                    {
                        visit(Start(frame.0.clone()));
                        frame.2 = true;
                    }
                    elements.push((name.local_name, String::new(), false));
                }
                Characters(t) | CData(t) => {
                    if let Some(f) = elements.last_mut() {
                        f.1.push_str(&t)
                    }
                }
                EndElement { .. } => {
                    let (name, value, branch) = elements.pop().ok_or("XML")?;
                    if branch {
                        visit(End)
                    } else {
                        visit(Value(name, value, String::new()))
                    }
                }
                _ => (),
            }
        }
    }
    if ext == "bin" {
        let mut result = inspector.finish(false);
        if let Some(issues) = issues {
            result.issues = issues;
        }
        *profile = Some(Box::new(result));
    }
    Ok(refs)
}

fn leaf(t: &str, value: &str, ext: &str, parent: &str, out: &mut Refs) {
    let v = value.trim().lines().next().unwrap_or("").trim();
    if v.is_empty() || is_numeric_token(v) {
        return;
    }

    let kind = if matches!(
        t,
        "crosssectionid"
            | "crosssectioncapid"
            | "crosssectionstartcapid"
            | "crosssectionendcapid"
            | "middlesection"
            | "startsection"
            | "endsection"
            | "crosssection"
    ) {
        let path = if ends_with_ignore_ascii_case(v, ".xsec")
            || ends_with_ignore_ascii_case(v, ".geopcdx")
        {
            v.to_owned()
        } else {
            format!("{v}.xsec")
        };
        out.push((Geometry, path));
        return;
    } else if ext != "bin" {
        // SERZ stores list items without a name. XML renders them as <e>.
        if !((matches!(t, "" | "e") && matches!(parent, "texturebyname" | "texture"))
            || matches!(t, "texturebyname" | "texture" | "texturename"))
        {
            return;
        }
        Texture
    } else if t.ends_with("geometryid")
        || matches!(
            t,
            "uncoupledgeometry" | "coupledgeometry" | "receivinggeometry"
        )
    {
        Geometry
    } else if t == "scriptcomponent" || (parent == "scriptcomponent" && t == "path") {
        Script
    } else if t.ends_with("animname") || t.ends_with("animationname") {
        Animation
    } else if [
        "textureid",
        "texturenormalid",
        "normalmapid",
        "normalid",
        "textureslot",
    ]
    .iter()
    .any(|s| t.ends_with(s))
    {
        Texture
    } else if !is_blacklisted_sound_tag(t)
        && ["audio", "sound", "proxy"].iter().any(|s| t.contains(s))
    {
        Sound
    } else {
        return;
    };
    if kind == Texture && (!is_valid_texture_path(v) || !has_valid_texture_stem(v)) {
        return;
    }
    out.push((kind, v.to_owned()))
}
#[cfg(test)]
pub(super) fn extract_bin_references(xml: &str, product: &Path) -> Refs {
    parse(
        format!(r#"<Root xmlns:d="urn:d">{xml}</Root>"#).as_bytes(),
        "bin",
        product,
    )
    .unwrap()
}

#[test]
fn unknown_geometry_is_not_an_xml_error() {
    let raw = [0x80, 0x7e, 0xff, 0xff];
    let reason = parse(&raw, "geopcdx", Path::new(".")).unwrap_err();
    assert!(reason.starts_with("Unknown GeoPcDx:"));
    assert!(parse(b"<broken>", "geopcdx", Path::new(".")).unwrap_err().starts_with("XML:"));
}
