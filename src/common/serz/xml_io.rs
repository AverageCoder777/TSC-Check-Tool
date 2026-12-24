use std::fmt::Write as _;

use xml::attribute::OwnedAttribute;
use xml::reader::{EventReader, XmlEvent};

use super::reader::write_xml;
use super::{SerzNode, SerzPreamble, SerzReader, SerzWriter};

impl SerzNode {
    pub fn from_xml_str(xml: &str) -> Result<(Self, Option<SerzPreamble>), String> {
        let root = parse_xml_root(xml)?;
        Ok((root, None))
    }
}

pub fn tracks_bin_to_xml(raw_bytes: &[u8]) -> Result<String, String> {
    let mut reader = SerzReader::new(raw_bytes);
    let ast = reader.parse()?;

    let mut out = xml_header(&reader);
    write_xml(&ast, 0, true, true, &mut out);
    Ok(out)
}

pub(crate) const INCOMPLETE: &str = "<!-- SERZ: INCOMPLETE";

pub(crate) fn recovery_xml(raw: &[u8]) -> Result<String, String> {
    let mut reader = SerzReader::new(raw);
    let mut body = String::new();
    if let Err(error) = reader.recovery_body(&mut body) {
        if body.is_empty() {
            return Err(error);
        }
        let _ = writeln!(
            body,
            "{INCOMPLETE} at 0x{:X}. Restore missing data and remove this comment before saving. -->",
            reader.cursor.position()
        );
    }
    let mut out = xml_header(&reader);
    out.push_str(&body);
    Ok(out)
}

fn xml_header(reader: &SerzReader<'_>) -> String {
    let sep_str = if reader.string_pool.iter().any(|s| s.contains("::")) {
        "colon"
    } else {
        "dash"
    };

    let mut out = String::with_capacity(reader.data_len.saturating_mul(2).max(4096));
    out.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<!-- serz-meta: preamble=");
    match &reader.preamble {
        Some(p) => {
            let _ = write!(out, "{:02X}{:08X}", p.flag, p.val);
        }
        None => out.push_str("none"),
    }
    let _ = writeln!(out, "; sep={sep_str} -->");
    out
}

pub fn compile_tracks_xml_to_bin(xml: &str) -> Result<Vec<u8>, String> {
    let mut preamble: Option<SerzPreamble> = None;
    let mut use_colon_sep = true;

    if let Some(meta_start) = xml.find("serz-meta:")
        && let Some(meta_end) = xml[meta_start..].find("-->")
    {
        let meta = &xml[meta_start + "serz-meta:".len()..meta_start + meta_end];
        for part in meta.split(';') {
            let part = part.trim();
            if let Some(p_hex) = part.strip_prefix("preamble=") {
                if p_hex != "none" {
                    if p_hex.len() != 10 || !p_hex.is_ascii() {
                        return Err(crate::gettext!("Invalid serz-meta preamble: {}", p_hex));
                    }
                    let flag = u8::from_str_radix(&p_hex[0..2], 16).map_err(|_| {
                        crate::gettext!("Invalid serz-meta preamble flag: {}", p_hex)
                    })?;
                    let val = u32::from_str_radix(&p_hex[2..10], 16).map_err(|_| {
                        crate::gettext!("Invalid serz-meta preamble value: {}", p_hex)
                    })?;
                    preamble = Some(SerzPreamble { flag, val });
                }
            } else if let Some(sep) = part.strip_prefix("sep=") {
                use_colon_sep = sep.trim() == "colon";
            }
        }
    }

    let root = parse_xml_root(xml)?;
    let mut buffer = Vec::with_capacity(512 * 1024);
    let mut writer = SerzWriter::new(&mut buffer);
    writer.force_colon_sep = use_colon_sep;
    writer.write_node(&root, true, preamble.as_ref())?;
    Ok(buffer)
}

fn parse_xml_root(xml: &str) -> Result<SerzNode, String> {
    let parser = EventReader::new(xml.as_bytes());
    let mut iter = parser.into_iter();
    loop {
        match iter.next() {
            None => return Err("no root element".to_string()),
            Some(Err(e)) => return Err(e.to_string()),
            Some(Ok(XmlEvent::StartElement {
                name, attributes, ..
            })) => {
                let root = parse_element(&mut iter, name.local_name, attributes)?;
                for event in iter {
                    event.map_err(|e| e.to_string())?;
                }
                return Ok(root);
            }
            Some(Ok(_)) => continue,
        }
    }
}

fn parse_next<I>(iter: &mut I) -> Result<Option<SerzNode>, String>
where
    I: Iterator<Item = Result<XmlEvent, xml::reader::Error>>,
{
    loop {
        match iter.next() {
            None => return Ok(None),
            Some(Err(e)) => return Err(e.to_string()),
            Some(Ok(XmlEvent::StartElement {
                name, attributes, ..
            })) => {
                return parse_element(iter, name.local_name, attributes).map(Some);
            }
            Some(Ok(XmlEvent::EndElement { .. })) => return Ok(None),
            Some(Ok(XmlEvent::Characters(text) | XmlEvent::CData(text)))
                if !text.trim().is_empty() =>
            {
                return Err(crate::gettext!(
                    "Text outside a typed property. Check d:type or d:elementType."
                ));
            }
            Some(Ok(_)) => continue,
        }
    }
}

fn read_element_text<I>(iter: &mut I) -> Result<String, String>
where
    I: Iterator<Item = Result<XmlEvent, xml::reader::Error>>,
{
    let mut text = String::new();
    for event in iter.by_ref() {
        match event.map_err(|e| e.to_string())? {
            XmlEvent::Characters(s) | XmlEvent::Whitespace(s) | XmlEvent::CData(s) => {
                text.push_str(&s)
            }
            XmlEvent::StartElement { .. } => return Err("Nested tag in SERZ value".into()),
            XmlEvent::EndElement { .. } => break,
            _ => {}
        }
    }
    Ok(text)
}

fn parse_id(text: &str) -> Result<u32, std::num::ParseIntError> {
    text.parse::<u32>()
        .or_else(|_| text.parse::<i32>().map(|v| v as u32))
}

fn decode_hex_strict(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len() / 2);
    let mut hi: Option<u8> = None;
    for ch in text.chars() {
        if ch.is_ascii_whitespace() {
            continue;
        }
        let digit = ch
            .to_digit(16)
            .ok_or_else(|| "SERZ blob contains invalid hexadecimal data".to_string())?
            as u8;
        if let Some(h) = hi.take() {
            out.push((h << 4) | digit);
        } else {
            hi = Some(digit);
        }
    }
    if hi.is_some() {
        return Err("SERZ blob contains an incomplete hexadecimal byte".into());
    }
    Ok(out)
}

fn parse_element<I>(
    iter: &mut I,
    raw_name: String,
    attrs: Vec<OwnedAttribute>,
) -> Result<SerzNode, String>
where
    I: Iterator<Item = Result<XmlEvent, xml::reader::Error>>,
{
    let name = raw_name;
    let mut id = 0u32;
    let mut type_name: Option<String> = None;
    let mut alt_encoding: Option<String> = None;
    let mut array = false;
    let mut element_type: Option<String> = None;

    for attr in attrs {
        match attr.name.local_name.as_str() {
            "id" => {
                id = parse_id(&attr.value)
                    .map_err(|_| crate::gettext!("Invalid d:id in <{}>: {}", name, attr.value))?;
            }
            // Counts and precision hints are derived on serialization.
            // Never reuse them as a size or allocation bound.
            "type" => type_name = Some(attr.value),
            "alt_encoding" => alt_encoding = Some(attr.value),
            "numElements" => array = true,
            "elementType" => element_type = Some(attr.value),
            _ => {}
        }
    }

    if name == "blob" {
        return Ok(SerzNode::Blob {
            data: decode_hex_strict(&read_element_text(iter)?)?,
        });
    }
    if name == "nil" {
        if !read_element_text(iter)?.trim().is_empty() {
            return Err("Unexpected value in d:nil".into());
        }
        return Ok(SerzNode::Nil);
    }
    if array || element_type.is_some() {
        if type_name.is_some() {
            return Err(format!("<{name}>: d:type + d:elementType"));
        }
        let type_name = element_type
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| crate::gettext!("Missing d:elementType in <{}>", name))?;
        let text = read_element_text(iter)?;
        let values = text.split_whitespace().map(str::to_owned).collect();
        return Ok(SerzNode::Array {
            name,
            type_name,
            values,
        });
    }

    if let Some(t) = type_name {
        let text = read_element_text(iter)?;
        if t == "ref" {
            let trimmed = text.trim();
            let target_id = parse_id(trimmed)
                .map_err(|_| crate::gettext!("Invalid reference ID in <{}>: {}", name, trimmed))?;
            return Ok(SerzNode::Reference { name, target_id });
        }
        return Ok(SerzNode::Property {
            name,
            value: if t == "cDeltaString" {
                text
            } else {
                text.trim().to_string()
            },
            type_name: t,
            alt_encoding,
        });
    }

    let mut children = Vec::new();
    while let Some(child) = parse_next(iter)? {
        children.push(child);
    }
    Ok(SerzNode::Element {
        name,
        id,
        version: u32::try_from(children.len()).map_err(|_| "Too many SERZ children")?,
        children,
    })
}
