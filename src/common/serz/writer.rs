use std::collections::HashMap;
use std::io::Write;

use super::{SerzNode, SerzPreamble, SerzReader, SerzTokenKey};

const TGPCDX_SERZ_PREFIX: &[u8; 10] = b"SERZ\0\0\x01\0\xFF\x43";
const MAX_STRING_POOL_SIZE: usize = 0xFFFF;

pub struct SerzWriter<W: Write> {
    writer: W,
    string_map: HashMap<String, u16>,
    token_slots: [Option<SerzTokenKey>; 255],
    token_map: HashMap<SerzTokenKey, u8>,
    next_token_slot: usize,
    pub(super) force_colon_sep: bool,
    preserve_names: bool,
}

pub fn encode_to_vec(root: &SerzNode, preamble: Option<&SerzPreamble>) -> Result<Vec<u8>, String> {
    encode(root, preamble, false)
}
pub(super) fn encode(
    root: &SerzNode,
    preamble: Option<&SerzPreamble>,
    preserve_names: bool,
) -> Result<Vec<u8>, String> {
    let mut buffer = Vec::with_capacity(64 * 1024);
    let mut writer = SerzWriter::new(&mut buffer);
    writer.preserve_names = preserve_names;
    writer.write_node(root, true, preamble)?;
    Ok(buffer)
}

pub fn encode_tgpcdx_to_vec(
    root: &SerzNode,
    preamble: Option<&SerzPreamble>,
) -> Result<Vec<u8>, String> {
    let default_preamble = SerzPreamble { flag: 0, val: 0 };
    let bytes = encode_to_vec(root, Some(preamble.unwrap_or(&default_preamble)))?;
    let decoded = validate_tgpcdx_binary(&bytes, None)?;
    let mut expected_blobs = Vec::new();
    let mut actual_blobs = Vec::new();
    collect_blob_data(root, &mut expected_blobs);
    collect_blob_data(&decoded, &mut actual_blobs);
    if expected_blobs != actual_blobs {
        return Err("SERZ blob payloads changed during serialization".into());
    }
    Ok(bytes)
}

pub fn validate_tgpcdx_binary(
    bytes: &[u8],
    expected_blob_lengths: Option<&[usize]>,
) -> Result<SerzNode, String> {
    if !bytes.starts_with(TGPCDX_SERZ_PREFIX) {
        return Err("invalid TgPcDx SERZ prefix".into());
    }
    let mut reader = SerzReader::new(bytes);
    let root = reader
        .parse()
        .map_err(|e| format!("SERZ validation: {e}"))?;
    if let Some(expected_lengths) = expected_blob_lengths {
        let mut actual_blobs = Vec::new();
        collect_blob_data(&root, &mut actual_blobs);
        let actual_lengths: Vec<usize> = actual_blobs.iter().map(|blob| blob.len()).collect();
        if actual_lengths != expected_lengths {
            return Err("SERZ blob lengths do not match the mip data".into());
        }
    }
    Ok(root)
}

fn collect_blob_data<'a>(node: &'a SerzNode, blobs: &mut Vec<&'a [u8]>) {
    match node {
        SerzNode::Element { children, .. } => {
            for child in children {
                collect_blob_data(child, blobs);
            }
        }
        SerzNode::Blob { data } => blobs.push(data),
        _ => {}
    }
}

impl<W: Write> SerzWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            string_map: HashMap::with_capacity(4096),
            token_slots: std::array::from_fn(|_| None),
            token_map: HashMap::with_capacity(256),
            next_token_slot: 0,
            force_colon_sep: true,
            preserve_names: false,
        }
    }

    fn write_string(&mut self, s: &str) -> Result<(), String> {
        if let Some(&id) = self.string_map.get(s) {
            self.writer
                .write_all(&id.to_le_bytes())
                .map_err(|e| e.to_string())?;
        } else {
            self.writer
                .write_all(&0xFFFFu16.to_le_bytes())
                .map_err(|e| e.to_string())?;
            let char_count = u32::try_from(s.chars().count())
                .map_err(|_| "SERZ string exceeds u32 length limit".to_string())?;
            self.writer
                .write_all(&char_count.to_le_bytes())
                .map_err(|e| e.to_string())?;
            self.writer
                .write_all(s.as_bytes())
                .map_err(|e| e.to_string())?;

            if self.string_map.len() < MAX_STRING_POOL_SIZE {
                let new_id = self.string_map.len() as u16;
                self.string_map.insert(s.to_string(), new_id);
            }
        }
        Ok(())
    }

    fn write_token(
        &mut self,
        opcode: u8,
        name: &str,
        type_name: &str,
        keep_e_name: bool,
    ) -> Result<(), String> {
        let canonical_name = if self.preserve_names {
            name.to_string()
        } else if name == "e" && !keep_e_name {
            String::new()
        } else if self.force_colon_sep && name.contains('-') {
            name.replace('-', "::")
        } else {
            name.to_string()
        };
        let key = SerzTokenKey {
            opcode,
            name: canonical_name.clone(),
            type_name: type_name.to_string(),
        };

        if let Some(&slot) = self.token_map.get(&key) {
            self.writer.write_all(&[slot]).map_err(|e| e.to_string())?;
        } else {
            self.writer
                .write_all(&[0xFF, opcode])
                .map_err(|e| e.to_string())?;

            if !matches!(opcode, 0x42 | 0x4E | 0x43) {
                self.write_string(&canonical_name)?;
            }
            if matches!(opcode, 0x56 | 0x41) {
                self.write_string(type_name)?;
            }

            let slot = self.next_token_slot as u8;
            if let Some(old_key) = &self.token_slots[self.next_token_slot] {
                self.token_map.remove(old_key);
            }
            self.token_slots[self.next_token_slot] = Some(key.clone());
            self.token_map.insert(key, slot);
            self.next_token_slot = (self.next_token_slot + 1) % 255;
        }
        Ok(())
    }

    fn decode_hex16(s: &str) -> Option<[u8; 8]> {
        let bytes = s.as_bytes();
        if bytes.len() != 16 {
            return None;
        }
        let mut res = [0u8; 8];
        let (pairs, _) = bytes.as_chunks::<2>();
        for (dst, &[hi, lo]) in res.iter_mut().zip(pairs) {
            let hi = (hi as char).to_digit(16)?;
            let lo = (lo as char).to_digit(16)?;
            *dst = ((hi << 4) | lo) as u8;
        }
        Some(res)
    }

    fn write_property_value(
        &mut self,
        type_name: &str,
        value: &str,
        alt_encoding: Option<&str>,
    ) -> Result<(), String> {
        match type_name {
            "cDeltaString" => self.write_string(value)?,
            "bool" => {
                let b = match value {
                    "1" | "true" => 1,
                    "0" | "false" => 0,
                    _ => {
                        return Err(crate::gettext!(
                            "Invalid bool value: '{}' (expected 0, 1, true or false)",
                            value
                        ));
                    }
                };
                self.writer.write_all(&[b]).map_err(|e| e.to_string())?;
            }
            "sUInt32" => {
                let v = value.parse::<u32>().map_err(|e| format!("{e}: {value}"))?;
                self.writer
                    .write_all(&v.to_le_bytes())
                    .map_err(|e| e.to_string())?;
            }
            "sInt32" => {
                let v = value.parse::<i32>().map_err(|e| format!("{e}: {value}"))?;
                self.writer
                    .write_all(&v.to_le_bytes())
                    .map_err(|e| e.to_string())?;
            }
            "sUInt16" => {
                let v = value.parse::<u16>().map_err(|e| format!("{e}: {value}"))?;
                self.writer
                    .write_all(&v.to_le_bytes())
                    .map_err(|e| e.to_string())?;
            }
            "sInt16" => {
                let v = value.parse::<i16>().map_err(|e| format!("{e}: {value}"))?;
                self.writer
                    .write_all(&v.to_le_bytes())
                    .map_err(|e| e.to_string())?;
            }
            "sUInt8" => {
                let v = value.parse::<u8>().map_err(|e| format!("{e}: {value}"))?;
                self.writer.write_all(&[v]).map_err(|e| e.to_string())?;
            }
            "sInt8" => {
                let v = value.parse::<i8>().map_err(|e| format!("{e}: {value}"))?;
                self.writer
                    .write_all(&v.to_le_bytes())
                    .map_err(|e| e.to_string())?;
            }
            "sFloat32" => {
                let alt_f = alt_encoding
                    .and_then(Self::decode_hex16)
                    .map(|bytes| f64::from_le_bytes(bytes) as f32);
                let f = if value.is_empty() {
                    alt_f.ok_or_else(|| "empty sFloat32 value".to_string())?
                } else {
                    let parsed = value.parse::<f32>().map_err(|e| format!("{e}: {value}"))?;
                    // SERZ displays six significant digits. Only reuse the hidden precision
                    // for the original display value. An epsilon swallows small user edits.
                    match alt_f {
                        Some(alt)
                            if parsed.to_bits() == alt.to_bits()
                                || (parsed.is_nan() && alt.is_nan())
                                || value == SerzReader::display_f32(alt) =>
                        {
                            alt
                        }
                        _ => parsed,
                    }
                };
                self.writer
                    .write_all(&f.to_le_bytes())
                    .map_err(|e| e.to_string())?;
            }
            "sFloat64" => {
                let alt_bytes = alt_encoding.and_then(Self::decode_hex16);
                let bytes = if value.is_empty() {
                    alt_bytes.ok_or_else(|| "empty sFloat64 value".to_string())?
                } else {
                    let parsed = value.parse::<f64>().map_err(|e| format!("{e}: {value}"))?;
                    match alt_bytes {
                        Some(raw) => {
                            let alt = f64::from_le_bytes(raw);
                            if parsed.is_nan() && alt.is_nan() {
                                raw
                            } else {
                                parsed.to_le_bytes()
                            }
                        }
                        None => parsed.to_le_bytes(),
                    }
                };
                self.writer.write_all(&bytes).map_err(|e| e.to_string())?;
            }
            "sUInt64" => {
                let v = value.parse::<u64>().map_err(|e| format!("{e}: {value}"))?;
                self.writer
                    .write_all(&v.to_le_bytes())
                    .map_err(|e| e.to_string())?;
            }
            "sInt64" => {
                let v = value.parse::<i64>().map_err(|e| format!("{e}: {value}"))?;
                self.writer
                    .write_all(&v.to_le_bytes())
                    .map_err(|e| e.to_string())?;
            }
            _ => self.write_string(value)?,
        }
        Ok(())
    }

    pub fn write_node(
        &mut self,
        node: &SerzNode,
        is_root: bool,
        preamble: Option<&SerzPreamble>,
    ) -> Result<(), String> {
        self.write_node_inner(node, is_root, preamble, false)
    }
    fn write_node_inner(
        &mut self,
        node: &SerzNode,
        is_root: bool,
        preamble: Option<&SerzPreamble>,
        keep_e_name: bool,
    ) -> Result<(), String> {
        if is_root {
            self.writer.write_all(b"SERZ").map_err(|e| e.to_string())?;
            self.writer
                .write_all(&0x00010000u32.to_le_bytes())
                .map_err(|e| e.to_string())?;

            if let Some(p) = preamble {
                self.write_token(0x43, "", "", false)?;
                self.writer
                    .write_all(&[p.flag])
                    .map_err(|e| e.to_string())?;
                self.writer
                    .write_all(&p.val.to_le_bytes())
                    .map_err(|e| e.to_string())?;
            }
        }

        match node {
            SerzNode::Element {
                name, id, children, ..
            } => {
                let version =
                    u32::try_from(children.len()).map_err(|_| "Too many SERZ children")?;
                self.write_token(0x50, name, "", false)?;
                self.writer
                    .write_all(&id.to_le_bytes())
                    .map_err(|e| e.to_string())?;
                self.writer
                    .write_all(&version.to_le_bytes())
                    .map_err(|e| e.to_string())?;

                let child_keep_e = name == "Element";
                for child in children {
                    self.write_node_inner(child, false, None, child_keep_e)?;
                }

                self.write_token(0x70, name, "", keep_e_name)?;
            }
            SerzNode::Property {
                name,
                type_name,
                value,
                alt_encoding,
            } => {
                self.write_token(0x56, name, type_name, keep_e_name)?;
                self.write_property_value(type_name, value, alt_encoding.as_deref())?;
            }
            SerzNode::Array {
                name,
                type_name,
                values,
            } => {
                self.write_token(0x41, name, type_name, false)?;
                let count = u8::try_from(values.len())
                    .map_err(|_| format!("SERZ array '{name}' exceeds 255 elements"))?;
                self.writer.write_all(&[count]).map_err(|e| e.to_string())?;
                for val in values {
                    self.write_property_value(type_name, val, None)?;
                }
            }
            SerzNode::Reference { name, target_id } => {
                self.write_token(0x52, name, "", false)?;
                self.writer
                    .write_all(&target_id.to_le_bytes())
                    .map_err(|e| e.to_string())?;
            }
            SerzNode::Blob { data } => {
                self.write_token(0x42, "", "", false)?;
                let len = u32::try_from(data.len())
                    .map_err(|_| "SERZ blob exceeds the u32 length limit".to_string())?;
                self.writer
                    .write_all(&len.to_le_bytes())
                    .map_err(|e| e.to_string())?;
                self.writer.write_all(data).map_err(|e| e.to_string())?;
            }
            SerzNode::Nil => {
                self.write_token(0x4E, "", "", false)?;
            }
            SerzNode::Directive { flag, val } => {
                self.write_token(0x43, "", "", false)?;
                self.writer.write_all(&[*flag]).map_err(|e| e.to_string())?;
                self.writer
                    .write_all(&val.to_le_bytes())
                    .map_err(|e| e.to_string())?;
            }
        }

        Ok(())
    }
}

pub fn patch_tgpcdx_blobs(
    orig_bytes: &[u8],
    new_mips: &[(u32, u32, Vec<u8>)],
) -> Result<Vec<u8>, String> {
    if !orig_bytes.starts_with(b"SERZ") {
        return Err("File is not binary SERZ type".into());
    }

    let mut reader = SerzReader::new(orig_bytes);
    let mut blob_spans: Vec<(usize, usize)> = Vec::new();

    let mut magic = [0u8; 4];
    reader.read_exact_buf(&mut magic)?;
    let _ver = reader.read_u32()?;

    let root_name = loop {
        let tok = reader.next_token()?;
        match tok.opcode {
            0x50 => break tok.name,
            0x43 => {
                let _flag = reader.read_u8()?;
                let _val = reader.read_u32()?;
            }
            other => return Err(format!("Unexpected opcode before root: 0x{other:02X}")),
        }
    };

    fn scan_element(
        reader: &mut SerzReader<'_>,
        spans: &mut Vec<(usize, usize)>,
        name: String,
        depth: usize,
    ) -> Result<(), String> {
        if depth >= 128 {
            return Err("SERZ nesting limit exceeded".into());
        }
        let _id = reader.read_u32()?;
        let _ver = reader.read_u32()?;
        loop {
            let tok = reader.next_token()?;
            match tok.opcode {
                0x50 => scan_element(reader, spans, tok.name, depth + 1)?,
                0x56 => {
                    let _ = reader.read_property_value(&tok.type_name)?;
                }
                0x41 => {
                    let count = reader.read_u8()? as usize;
                    for _ in 0..count {
                        if tok.type_name == "sFloat32" {
                            let _ = reader.read_f32()?;
                        } else {
                            let _ = reader.read_property_value(&tok.type_name)?;
                        }
                    }
                }
                0x52 => {
                    let _ = reader.read_u32()?;
                }
                0x42 => {
                    let len_pos = reader.cursor.position() as usize;
                    let len = reader.read_u32()? as usize;
                    let data_end = len_pos
                        .checked_add(4)
                        .and_then(|v| v.checked_add(len))
                        .ok_or("Blob offset overflow")?;
                    if data_end > reader.data_len {
                        return Err("Blob exceeds file boundaries".into());
                    }
                    reader.cursor.set_position(data_end as u64);
                    spans.push((len_pos, data_end));
                }
                0x4E => {}
                0x43 => {
                    let _ = reader.read_u8()?;
                    let _ = reader.read_u32()?;
                }
                0x70 if tok.name == name => break,
                other => return Err(format!("Unsupported opcode: 0x{other:02X}")),
            }
        }
        Ok(())
    }

    scan_element(&mut reader, &mut blob_spans, root_name, 0)?;
    if reader.cursor.position() as usize != reader.data_len {
        return Err("Trailing SERZ data".into());
    }

    if blob_spans.len() != new_mips.len() {
        return Err(format!(
            "Mipmap count do not match. Original: {}, in DDS: {}",
            blob_spans.len(),
            new_mips.len()
        ));
    }

    let mut out = Vec::with_capacity(orig_bytes.len());
    let mut prev = 0usize;
    for ((len_pos, data_end), (_, _, new_data)) in blob_spans.iter().zip(new_mips.iter()) {
        out.extend_from_slice(&orig_bytes[prev..*len_pos]);
        let new_len = u32::try_from(new_data.len())
            .map_err(|_| "SERZ blob exceeds the u32 length limit".to_string())?;
        out.extend_from_slice(&new_len.to_le_bytes());
        out.extend_from_slice(new_data);
        prev = *data_end;
    }
    out.extend_from_slice(&orig_bytes[prev..]);
    Ok(out)
}
