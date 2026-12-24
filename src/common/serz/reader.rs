//! Binary SERZ reader and streaming XML serializer.

use std::fmt::Write as _;
use std::io::{Cursor, Read};

use super::{SerzNode, SerzPreamble, SerzTokenKey};

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

pub(crate) enum FieldEvent {
    CountMismatch(u32, u32),
    Field(String, String),
    Start(String),
    Value(String, String, String),
    End,
}

pub struct SerzReader<'a> {
    pub(super) cursor: Cursor<&'a [u8]>,
    pub(super) data_len: usize,
    pub(super) string_pool: Vec<String>,
    token_table: [Option<SerzTokenKey>; 255],
    next_token_slot: usize,
    pub preamble: Option<SerzPreamble>,
}

impl<'a> SerzReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            cursor: Cursor::new(data),
            data_len: data.len(),
            string_pool: Vec::new(),
            token_table: std::array::from_fn(|_| None),
            next_token_slot: 0,
            preamble: None,
        }
    }

    pub(super) fn read_exact_buf(&mut self, buf: &mut [u8]) -> Result<(), String> {
        let pos = self.cursor.position();
        self.cursor.read_exact(buf).map_err(|e| {
            format!(
                "Reading error on 0x{pos:X} offset (byte {pos}): {e} (expected: {} bytes, count in file: {})",
                buf.len(),
                self.data_len
            )
        })
    }

    pub(super) fn read_u8(&mut self) -> Result<u8, String> {
        let mut b = [0u8; 1];
        self.read_exact_buf(&mut b)?;
        Ok(b[0])
    }

    fn read_u16(&mut self) -> Result<u16, String> {
        let mut b = [0u8; 2];
        self.read_exact_buf(&mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    pub(super) fn read_u32(&mut self) -> Result<u32, String> {
        let mut b = [0u8; 4];
        self.read_exact_buf(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> Result<u64, String> {
        let mut b = [0u8; 8];
        self.read_exact_buf(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    pub(super) fn read_f32(&mut self) -> Result<f32, String> {
        let mut b = [0u8; 4];
        self.read_exact_buf(&mut b)?;
        Ok(f32::from_le_bytes(b))
    }

    fn read_f64(&mut self) -> Result<f64, String> {
        let mut b = [0u8; 8];
        self.read_exact_buf(&mut b)?;
        Ok(f64::from_le_bytes(b))
    }

    fn read_serz_string(&mut self) -> Result<String, String> {
        let marker = self.read_u16()?;
        if marker == 0xFFFF {
            let char_count = self.read_u32()? as usize;
            let start = self.cursor.position() as usize;
            let rest = &self.cursor.get_ref()[start..];
            let mut end = char_count;
            if end > rest.len() {
                return Err(format!("Truncated SERZ string at 0x{start:X}"));
            }
            // Length counts Unicode scalars, not bytes. ASCII needs no temporary buffer.
            if !rest[..end].is_ascii() {
                end = 0;
                for _ in 0..char_count {
                    end += match rest.get(end) {
                        Some(0..=127) => 1,
                        Some(194..=223) => 2,
                        Some(224..=239) => 3,
                        Some(240..=244) => 4,
                        _ => return Err(format!("Invalid UTF-8 at 0x{:X}", start + end)),
                    };
                }
            }
            let raw = rest.get(..end).ok_or("Truncated UTF-8 string")?;
            let s = std::str::from_utf8(raw)
                .map_err(|e| format!("SERZ string at 0x{start:X}: {e}"))?
                .to_owned();
            self.cursor.set_position((start + end) as u64);
            if self.string_pool.len() < u16::MAX as usize {
                self.string_pool.push(s.clone());
            }
            Ok(s)
        } else {
            let id = marker as usize;
            self.string_pool.get(id).cloned().ok_or_else(|| {
                format!(
                    "Индекс строки 0x{id:04X} ({id}) вне границ пула ({}) на 0x{:X}",
                    self.string_pool.len(),
                    self.cursor.position() - 2
                )
            })
        }
    }

    fn encode_le_hex(bytes: &[u8; 8]) -> String {
        let mut out = String::with_capacity(16);
        for &b in bytes {
            out.push(HEX_UPPER[(b >> 4) as usize] as char);
            out.push(HEX_UPPER[(b & 0x0F) as usize] as char);
        }
        out
    }

    pub(super) fn display_f32(val: f32) -> String {
        if val == 0.0 {
            return "0".to_string();
        }
        // Whole numbers below the scientific-notation threshold are common in transforms.
        // Trimming trailing zeroes from an integer like 100000 would turn it into 1.
        if val.abs() < 1_000_000.0 && val.fract() == 0.0 {
            return (val as i32).to_string();
        }
        if val.is_nan() {
            return "NaN".to_string();
        }
        if val.is_infinite() {
            return if val > 0.0 { "INF" } else { "-INF" }.to_string();
        }

        let exp = val.abs().log10().floor() as i32;
        if !(-4..6).contains(&exp) {
            let s = format!("{val:.5e}");
            if let Some((mantissa, exp_part)) = s.split_once('e') {
                let m_trimmed = mantissa.trim_end_matches('0').trim_end_matches('.');
                if let Ok(e_num) = exp_part.parse::<i32>() {
                    let sign = if e_num >= 0 { '+' } else { '-' };
                    format!("{m_trimmed}e{sign}{:03}", e_num.abs())
                } else {
                    s
                }
            } else {
                s
            }
        } else {
            let dec_places = (6 - (exp + 1)).max(0) as usize;
            let mut s = format!("{val:.dec_places$}");
            if dec_places > 0 {
                s.truncate(s.trim_end_matches('0').trim_end_matches('.').len());
            }
            s
        }
    }

    pub(super) fn read_property_value(
        &mut self,
        type_name: &str,
    ) -> Result<(String, Option<String>), String> {
        match type_name {
            "cDeltaString" => Ok((self.read_serz_string()?, None)),
            "bool" => Ok((
                if self.read_u8()? != 0 { "1" } else { "0" }.to_string(),
                None,
            )),
            "sUInt32" => Ok((self.read_u32()?.to_string(), None)),
            "sInt32" => Ok(((self.read_u32()? as i32).to_string(), None)),
            "sUInt16" => Ok((self.read_u16()?.to_string(), None)),
            "sInt16" => Ok(((self.read_u16()? as i16).to_string(), None)),
            "sUInt8" => Ok((self.read_u8()?.to_string(), None)),
            "sInt8" => Ok(((self.read_u8()? as i8).to_string(), None)),
            "sFloat32" => {
                let val = self.read_f32()?;
                let alt = Self::encode_le_hex(&(val as f64).to_le_bytes());
                Ok((Self::display_f32(val), Some(alt)))
            }
            "sFloat64" => {
                let val = self.read_f64()?;
                let alt = Self::encode_le_hex(&val.to_le_bytes());
                Ok((val.to_string(), Some(alt)))
            }
            "sUInt64" => Ok((self.read_u64()?.to_string(), None)),
            "sInt64" => Ok(((self.read_u64()? as i64).to_string(), None)),
            _ => Ok((self.read_serz_string()?, None)),
        }
    }

    pub(super) fn next_token(&mut self) -> Result<SerzTokenKey, String> {
        let marker = self.read_u8()?;
        if marker == 0xFF {
            let opcode = self.read_u8()?;
            let name = if !matches!(opcode, 0x42 | 0x4E | 0x43) {
                self.read_serz_string()?
            } else {
                String::new()
            };
            let type_name = if matches!(opcode, 0x56 | 0x41) {
                self.read_serz_string()?
            } else {
                String::new()
            };

            let token = SerzTokenKey {
                opcode,
                name,
                type_name,
            };
            let slot = self.next_token_slot;
            self.token_table[slot] = Some(token.clone());
            self.next_token_slot = (self.next_token_slot + 1) % 255;
            Ok(token)
        } else {
            let id = marker as usize;
            if id >= 255 {
                return Err(format!(
                    "Token ID 0x{id:02X} out of range on 0x{:X}",
                    self.cursor.position() - 1
                ));
            }
            self.token_table[id].clone().ok_or_else(|| {
                format!(
                    "Token in slot 0x{id:02X} not initialized on 0x{:X}",
                    self.cursor.position() - 1
                )
            })
        }
    }

    pub(super) fn read_root(&mut self) -> Result<SerzTokenKey, String> {
        let mut magic = [0u8; 4];
        self.read_exact_buf(&mut magic)?;
        if &magic != b"SERZ" {
            return Err(format!("Incorrect signature: {magic:?}"));
        }

        let version = self.read_u32()?;
        if version != 0x10000 {
            return Err(format!("Unsupported SERZ version {version:#x}"));
        }

        let root_token = loop {
            let token = self.next_token()?;
            match token.opcode {
                0x50 => break token,
                0x43 => {
                    let flag = self.read_u8()?;
                    let val = self.read_u32()?;
                    if self.preamble.is_some() {
                        return Err("Duplicate SERZ preamble".into());
                    }
                    self.preamble = Some(SerzPreamble { flag, val });
                }
                other => {
                    return Err(format!("Unexpected opcode before root: 0x{other:02X}"));
                }
            }
        };

        Ok(root_token)
    }

    fn advance(&mut self, n: usize) -> Result<(), String> {
        let end = self
            .cursor
            .position()
            .checked_add(n as u64)
            .filter(|&v| v <= self.data_len as u64)
            .ok_or("Truncated SERZ payload")?;
        self.cursor.set_position(end);
        Ok(())
    }

    /// Consume tokens directly. String arrays must still populate the shared pool.
    pub(crate) fn visit_fields(&mut self, mut emit: impl FnMut(FieldEvent)) -> Result<(), String> {
        use FieldEvent::*;
        let root = self.read_root()?;
        self.advance(4)?;
        let mut stack = vec![(root.name.clone(), self.read_u32()?, 0u32)];
        emit(Start(root.name));
        while !stack.is_empty() {
            let offset = self.cursor.position();
            if offset as usize == self.data_len {
                return Err(format!(
                    "Missing SERZ end: </{}> at 0x{offset:X}",
                    stack.last().unwrap().0
                ));
            }
            let t = self.next_token()?;
            if t.opcode != 0x70 {
                stack.last_mut().unwrap().2 += 1;
            }
            match t.opcode {
                0x50 => {
                    if stack.len() >= 128 {
                        return Err("SERZ nesting limit exceeded".into());
                    }
                    self.advance(4)?;
                    stack.push((t.name.clone(), self.read_u32()?, 0u32));
                    emit(Start(t.name));
                }
                0x70 => {
                    let (expected, declared, actual) = stack.pop().unwrap();
                    if expected != t.name {
                        if expected.contains("Blueprint") || t.name.contains("Blueprint") {
                            return Err(format!(
                                "Blueprint conflict: <{expected}> / </{}> (0x{offset:X})",
                                t.name
                            ));
                        }
                        return Err(format!("0x{offset:X}  </{}> → </{expected}>", t.name));
                    }
                    if declared != actual {
                        emit(CountMismatch(declared, actual));
                    }
                    emit(End);
                }
                0x56 | 0x41 => {
                    let array = t.opcode == 0x41;
                    let count = if array { self.read_u8()? as usize } else { 1 };
                    let width = match t.type_name.as_str() {
                        "bool" | "sUInt8" | "sInt8" => 1,
                        "sUInt16" | "sInt16" => 2,
                        "sFloat32" | "sUInt32" | "sInt32" => 4,
                        "sFloat64" | "sUInt64" | "sInt64" => 8,
                        _ => 0,
                    };
                    if array {
                        if width == 0 {
                            for _ in 0..count {
                                self.read_serz_string()?;
                            }
                        } else {
                            self.advance(count * width)?;
                        }
                        emit(Field(t.name, "array".into()));
                    } else if width == 0 {
                        emit(Value(t.name, self.read_serz_string()?, t.type_name));
                    } else if t.name.to_ascii_lowercase().contains("wang") {
                        emit(Value(
                            t.name,
                            self.read_property_value(&t.type_name)?.0,
                            t.type_name,
                        ));
                    } else {
                        self.advance(count * width)?;
                        emit(Field(t.name, t.type_name));
                    }
                }
                0x42 => {
                    let len = self.read_u32()? as usize;
                    self.advance(len)?;
                }
                0x52 => {
                    self.advance(4)?;
                    emit(Field(t.name, "ref".into()));
                }
                0x43 => self.advance(5)?,
                0x4e => (),
                other => return Err(format!("Unsupported opcode: 0x{other:02X}")),
            }
        }
        if self.cursor.position() as usize != self.data_len {
            return Err("Trailing SERZ data".into());
        }
        Ok(())
    }

    pub fn parse(&mut self) -> Result<SerzNode, String> {
        let root_token = self.read_root()?;
        let root = self.parse_element_body(root_token.name, 0)?;
        if self.cursor.position() as usize != self.data_len {
            return Err(format!(
                "Trailing SERZ data at 0x{:X}",
                self.cursor.position()
            ));
        }
        Ok(root)
    }

    fn parse_element_body(&mut self, name: String, depth: usize) -> Result<SerzNode, String> {
        if depth >= 128 {
            return Err("SERZ nesting limit exceeded".into());
        }
        let id = self.read_u32()?;
        let version = self.read_u32()?;
        let mut children = Vec::new();

        loop {
            let token = self.next_token()?;
            match token.opcode {
                0x50 => children.push(self.parse_element_body(token.name, depth + 1)?),
                0x70 if token.name == name => break,
                0x70 => {
                    return Err(format!(
                        "Mismatched SERZ closing tag {:?}, expected {name:?}",
                        token.name
                    ));
                }
                _ => children.push(self.read_leaf(token)?),
            }
        }

        Ok(SerzNode::Element {
            name,
            id,
            version,
            children,
        })
    }

    pub(super) fn read_leaf(&mut self, token: SerzTokenKey) -> Result<SerzNode, String> {
        match token.opcode {
            0x56 => {
                let (value, alt_encoding) = self.read_property_value(&token.type_name)?;
                Ok(SerzNode::Property {
                    name: token.name,
                    type_name: token.type_name,
                    value,
                    alt_encoding,
                })
            }
            0x41 => {
                let count = self.read_u8()? as usize;
                let mut values = Vec::with_capacity(count);
                for _ in 0..count {
                    if token.type_name == "sFloat32" {
                        values.push(self.read_f32()?.to_string());
                    } else {
                        let (v, _) = self.read_property_value(&token.type_name)?;
                        values.push(v);
                    }
                }
                Ok(SerzNode::Array {
                    name: token.name,
                    type_name: token.type_name,
                    values,
                })
            }
            0x52 => {
                let target_id = self.read_u32()?;
                Ok(SerzNode::Reference {
                    name: token.name,
                    target_id,
                })
            }
            0x42 => {
                let len = self.read_u32()? as usize;
                let start = self.cursor.position() as usize;
                let data = self.cursor.get_ref()[start..]
                    .get(..len)
                    .ok_or("Truncated SERZ blob")?
                    .to_vec();
                self.cursor.set_position((start + len) as u64);
                Ok(SerzNode::Blob { data })
            }
            0x4E => Ok(SerzNode::Nil),
            0x43 => {
                let flag = self.read_u8()?;
                let val = self.read_u32()?;
                Ok(SerzNode::Directive { flag, val })
            }
            other => Err(format!(
                "Unsupported opcode: 0x{other:02X} на 0x{:X}",
                self.cursor.position()
            )),
        }
    }

    // Render tokens independently. A bad closing tag must not discard later siblings.
    pub(super) fn recovery_body(&mut self, out: &mut String) -> Result<(), String> {
        let mut offset = self.cursor.position();
        let mut token = self.read_root()?;
        let mut stack = Vec::new();
        loop {
            let depth = stack.len();
            match token.opcode {
                0x50 => {
                    if depth >= 128 {
                        return Err("SERZ nesting limit exceeded".into());
                    }
                    let id = self.read_u32()?;
                    // Counts in a broken tree may be stale. Recompute from the edited XML.
                    let _child_count = self.read_u32()?;
                    write_start(&token.name, id, 0, depth, depth == 0, false, out);
                    out.push_str(">\n");
                    stack.push(token.name);
                }
                0x70 => {
                    if stack.last() == Some(&token.name) {
                        stack.pop();
                    } else {
                        let _ =
                            writeln!(out, "<!-- SERZ: unexpected closing tag at 0x{offset:X} -->");
                        if let Some(i) = stack.iter().rposition(|n| n == &token.name) {
                            stack.truncate(i);
                        }
                    }
                    push_indent(out, stack.len());
                    out.push_str("</");
                    push_xml_tag(out, &token.name);
                    out.push_str(">\n");
                }
                _ => write_xml(&self.read_leaf(token)?, depth, false, true, out),
            }
            if self.cursor.position() as usize == self.data_len {
                break;
            }
            offset = self.cursor.position();
            token = self.next_token()?;
        }
        if !stack.is_empty() {
            out.push_str("<!-- SERZ: missing closing tags at EOF -->\n");
        }
        Ok(())
    }

    pub fn to_xml(node: &SerzNode, indent: usize, is_root: bool) -> String {
        let mut out = String::with_capacity(4096);
        write_xml(node, indent, is_root, false, &mut out);
        out
    }
}

fn push_text(out: &mut String, text: &str) {
    let mut start = 0;
    for (i, b) in text.bytes().enumerate() {
        let entity = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'\r' => "&#13;",
            _ => continue,
        };
        out.push_str(&text[start..i]);
        out.push_str(entity);
        start = i + 1;
    }
    out.push_str(&text[start..]);
}

fn push_indent(out: &mut String, indent: usize) {
    for _ in 0..indent {
        out.push('\t');
    }
}

fn push_xml_tag(out: &mut String, name: &str) {
    if name.is_empty() {
        out.push('e');
    } else if !name.contains("::") {
        out.push_str(name);
    } else {
        for (i, part) in name.split("::").enumerate() {
            if i > 0 {
                out.push('-');
            }
            out.push_str(part);
        }
    }
}

fn write_start(
    name: &str,
    id: u32,
    version: u32,
    indent: usize,
    is_root: bool,
    include_serz_ver: bool,
    out: &mut String,
) {
    push_indent(out, indent);
    out.push('<');
    push_xml_tag(out, name);
    if is_root {
        out.push_str(" xmlns:d=\"http://www.kuju.com/TnT/2003/Delta\" d:version=\"1.0\"");
    }
    if id > 0 {
        let _ = write!(out, " d:id=\"{id}\"");
    }
    if include_serz_ver && version > 0 {
        let _ = write!(out, " d:serz_ver=\"{version}\"");
    }
}

pub(super) fn write_xml(
    node: &SerzNode,
    indent: usize,
    is_root: bool,
    include_serz_ver: bool,
    out: &mut String,
) {
    match node {
        SerzNode::Element {
            name,
            id,
            version,
            children,
        } => {
            write_start(name, *id, *version, indent, is_root, include_serz_ver, out);
            if !is_root && children.is_empty() {
                out.push_str("/>\n");
                return;
            }
            out.push_str(">\n");
            for child in children {
                write_xml(child, indent + 1, false, include_serz_ver, out);
            }
            push_indent(out, indent);
            out.push_str("</");
            push_xml_tag(out, name);
            out.push_str(">\n");
        }
        SerzNode::Property {
            name,
            type_name,
            value,
            alt_encoding,
        } => {
            push_indent(out, indent);
            out.push('<');
            push_xml_tag(out, name);
            let _ = write!(out, " d:type=\"{type_name}\"");
            if let Some(alt) = alt_encoding {
                let _ = write!(out, " d:alt_encoding=\"{alt}\" d:precision=\"string\"");
            }
            out.push('>');
            push_text(out, value);
            out.push_str("</");
            push_xml_tag(out, name);
            out.push_str(">\n");
        }
        SerzNode::Array {
            name,
            type_name,
            values,
        } => {
            push_indent(out, indent);
            out.push('<');
            push_xml_tag(out, name);
            let _ = write!(
                out,
                " d:numElements=\"{}\" d:elementType=\"{type_name}\"",
                values.len()
            );
            if type_name == "sFloat32" || type_name == "sFloat64" {
                out.push_str(" d:precision=\"string\"");
            }
            out.push('>');
            for (i, val) in values.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                push_text(out, val);
            }
            out.push_str("</");
            push_xml_tag(out, name);
            out.push_str(">\n");
        }
        SerzNode::Reference { name, target_id } => {
            push_indent(out, indent);
            out.push('<');
            push_xml_tag(out, name);
            let _ = write!(out, " d:type=\"ref\">{target_id}</");
            push_xml_tag(out, name);
            out.push_str(">\n");
        }
        SerzNode::Nil => {
            push_indent(out, indent);
            out.push_str("<d:nil/>\n");
        }
        SerzNode::Blob { data } => {
            push_indent(out, indent);
            let _ = write!(out, "<d:blob d:size=\"{}\">", data.len());
            out.reserve(data.len() * 2 + data.len() / 8 + 16);
            for (line_idx, chunk) in data.chunks(32).enumerate() {
                if line_idx > 0 {
                    out.push('\n');
                }
                for (group_idx, sub) in chunk.chunks(8).enumerate() {
                    if group_idx > 0 {
                        out.push(' ');
                    }
                    for &b in sub {
                        out.push(HEX_UPPER[(b >> 4) as usize] as char);
                        out.push(HEX_UPPER[(b & 0x0F) as usize] as char);
                    }
                }
            }
            out.push_str("</d:blob>\n");
        }
        SerzNode::Directive { .. } => {}
    }
}
