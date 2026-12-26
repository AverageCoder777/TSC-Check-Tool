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

pub(super) fn pairs(xml: &str) -> HashSet<(String, String)> {
    Document::parse(xml)
        .map(|d| set_pairs(d.root_element()))
        .unwrap_or_default()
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
    let mut xml = crate::routes::decode_xml_bytes(original);
    if encode_route_xml(original, &xml) != original {
        return Err("Unsupported RouteProperties.xml encoding".into());
    }
    let doc = Document::parse(&xml).map_err(|e| format!("RouteProperties.xml: {e}"))?;
    let root = doc.root_element();
    if !root.has_tag_name("cRouteProperties") {
        return Err("Invalid RouteProperties.xml root".into());
    }
    let matches = |(p, x): &(String, String)| {
        p.to_lowercase() == provider.to_lowercase() && x.to_lowercase() == product.to_lowercase()
    };
    if set_pairs(root).iter().any(matches) {
        return Ok(None);
    }
    let ids: HashSet<u32> = doc
        .descendants()
        .flat_map(|n| n.attributes())
        .filter(|a| a.name() == "id")
        .filter_map(|a| a.value().parse().ok())
        .collect();
    let id = (1..=u32::MAX)
        .find(|n| !ids.contains(n))
        .ok_or("No unused blueprint set ID")?;
    let nl = if xml.contains("\r\n") { "\r\n" } else { "\n" };
    let ns = if root.lookup_namespace_uri(Some("d")).is_none() {
        r#" xmlns:d="http://www.kuju.com/TnT/2003/Delta""#
    } else {
        ""
    };
    let entry = format!(
        "\t\t<{SET}{ns} d:id=\"{id}\">{nl}\t\t\t<Provider d:type=\"cDeltaString\">{}</Provider>{nl}\t\t\t<Product d:type=\"cDeltaString\">{}</Product>{nl}\t\t</{SET}>{nl}",
        escape_xml_text(provider),
        escape_xml_text(product)
    );
    let mut lists = root.children().filter(|n| n.has_tag_name(LIST));
    let list = lists.next();
    if lists.next().is_some() {
        return Err("Multiple RBlueprintSetPreLoad lists in RouteProperties.xml".into());
    }
    let target = list.unwrap_or(root);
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
    if !pairs(&xml).iter().any(matches) {
        return Err("Failed to verify RouteProperties.xml preload entry".into());
    }
    Ok(Some(encode_route_xml(original, &xml)))
}
