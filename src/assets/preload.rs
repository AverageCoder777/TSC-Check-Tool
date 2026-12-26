//! Edit just the preload list, preserving the original XML representation elsewhere.
use super::{escape_xml_text, replacement::encode_route_xml};
use roxmltree::{Document, Node};
use std::collections::HashSet;

const LIST: &str = "RBlueprintSetPreLoad";
const SET: &str = "iBlueprintLibrary-cBlueprintSetID";

fn set_pairs(root: Node<'_, '_>) -> HashSet<(String, String)> {
    root.children()
        .filter(|n| n.has_tag_name(LIST))
        .flat_map(|list| list.children().filter(|n| n.has_tag_name(SET)))
        .filter_map(|set| {
            let field = |tag: &str| {
                set.children()
                    .find(|n| n.has_tag_name(tag))?
                    .text()
                    .map(|s| s.trim().to_owned())
            };
            Some((field("Provider")?, field("Product")?))
        })
        .collect()
}

type Pair = (String, String);

fn parse(xml: &str) -> Result<Document<'_>, String> {
    let doc = Document::parse(xml).map_err(|e| format!("RouteProperties.xml: {e}"))?;
    let root = doc.root_element();
    if !root.has_tag_name("cRouteProperties") {
        return Err("Invalid RouteProperties.xml root".into());
    }
    if root.children().filter(|n| n.has_tag_name(LIST)).count() > 1 {
        return Err("Multiple RBlueprintSetPreLoad lists in RouteProperties.xml".into());
    }
    Ok(doc)
}

pub(super) fn pairs(xml: &str) -> Result<HashSet<Pair>, String> {
    Ok(set_pairs(parse(xml)?.root_element()))
}

fn decode(original: &[u8]) -> Result<String, String> {
    let xml = crate::routes::decode_xml_bytes(original);
    if encode_route_xml(original, &xml) != original {
        return Err("Unsupported RouteProperties.xml encoding".into());
    }
    Ok(xml)
}

pub(super) fn read_pairs(route: &std::path::Path) -> Result<HashSet<Pair>, String> {
    let (_, bytes) = super::checker::read_route_properties(route)?;
    pairs(&decode(&bytes)?)
}

fn key((provider, product): &Pair) -> Pair {
    (provider.to_lowercase(), product.to_lowercase())
}

fn line_start(xml: &str, at: usize) -> usize {
    let start = xml[..at].rfind('\n').map_or(0, |p| p + 1);
    if xml[start..at].trim().is_empty() {
        start
    } else {
        at
    }
}

pub(super) fn add(
    original: &[u8],
    provider: &str,
    product: &str,
) -> Result<Option<Vec<u8>>, String> {
    Ok(add_many(original, &[(provider.to_owned(), product.to_owned())])?.map(|(bytes, _)| bytes))
}

fn add_many(original: &[u8], requested: &[Pair]) -> Result<Option<(Vec<u8>, usize)>, String> {
    let mut xml = decode(original)?;
    let doc = parse(&xml)?;
    let root = doc.root_element();
    let mut expected: HashSet<_> = set_pairs(root).iter().map(key).collect();
    let missing: Vec<_> = requested
        .iter()
        .filter(|pair| expected.insert(key(pair)))
        .collect();
    if missing.is_empty() {
        return Ok(None);
    }
    let ids: HashSet<u32> = doc
        .descendants()
        .flat_map(|n| n.attributes())
        .filter(|a| a.name() == "id")
        .filter_map(|a| a.value().parse().ok())
        .collect();
    let mut unused = (1..=u32::MAX).filter(|n| !ids.contains(n));
    let nl = if xml.contains("\r\n") { "\r\n" } else { "\n" };
    let list = root.children().find(|n| n.has_tag_name(LIST));
    let target = list.unwrap_or(root);
    let ns = if target.lookup_namespace_uri(Some("d")) == Some("http://www.kuju.com/TnT/2003/Delta")
    {
        ""
    } else {
        r#" xmlns:d="http://www.kuju.com/TnT/2003/Delta""#
    };
    let mut entry = String::new();
    for (provider, product) in &missing {
        let id = unused.next().ok_or("No unused blueprint set ID")?;
        entry.push_str(&format!(
            "\t\t<{SET}{ns} d:id=\"{id}\">{nl}\t\t\t<Provider d:type=\"cDeltaString\">{}</Provider>{nl}\t\t\t<Product d:type=\"cDeltaString\">{}</Product>{nl}\t\t</{SET}>{nl}",
            escape_xml_text(provider),
            escape_xml_text(product)
        ));
    }
    let range = target.range();
    let body = if list.is_some() {
        entry
    } else {
        format!("\t<{LIST}>{nl}{entry}\t</{LIST}>{nl}")
    };
    let (edit, content) = if xml[range.clone()].ends_with("/>") {
        let indent = if list.is_some() { "\t" } else { "" };
        (
            range.end - 2..range.end,
            format!(">{nl}{body}{indent}</{}>", target.tag_name().name()),
        )
    } else {
        let close = xml[range.clone()]
            .rfind("</")
            .ok_or("Missing XML closing tag")?
            + range.start;
        let at = if list.is_none() {
            root.children()
                .find(|n| n.has_tag_name("AuthoredLanguage"))
                .map_or(close, |n| n.range().start)
        } else {
            close
        };
        let pos = line_start(&xml, at);
        (pos..pos, body)
    };
    xml.replace_range(edit, &content);
    if pairs(&xml)?.iter().map(key).collect::<HashSet<_>>() != expected {
        return Err("Failed to verify RouteProperties.xml preload entry".into());
    }
    Ok(Some((encode_route_xml(original, &xml), missing.len())))
}

pub(crate) fn add_missing_products(
    route: &std::path::Path,
    requested: &[Pair],
) -> Result<usize, String> {
    use crate::common::domain::RouteFile;
    use std::fs;

    let (source, original) = super::checker::read_route_properties(route)?;
    let Some((bytes, count)) = add_many(&original, requested)? else {
        return Ok(0);
    };
    let temp = tempfile::tempdir_in(route).map_err(|e| e.to_string())?;
    let staged = temp.path().join("RouteProperties.xml");
    fs::write(&staged, bytes).map_err(|e| e.to_string())?;
    if let RouteFile::Path(path) = &source {
        if fs::symlink_metadata(path)
            .map_err(|e| e.to_string())?
            .file_type()
            .is_symlink()
            || fs::read(path).map_err(|e| e.to_string())? != original
        {
            return Err("RouteProperties.xml changed or is a symbolic link".into());
        }
    }
    super::install_route_file(route, &source, &staged)?;
    Ok(count)
}
