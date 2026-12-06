use std::fs;
use std::io::Error;
use std::path::Path;

use crate::common::hash::sha256_hex;
use crate::common::serz::SerzReader;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SerzError {
    #[error(transparent)]
    Io(#[from] Error),
    #[error("Invalid output: {0}")]
    InvalidOutput(String),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AssetError {
    #[error(transparent)]
    Io(#[from] Error),
    #[error("{0}")]
    Message(String),
}

impl From<String> for AssetError {
    fn from(value: String) -> Self {
        Self::Message(value)
    }
}

impl From<AssetError> for String {
    fn from(value: AssetError) -> Self {
        value.to_string()
    }
}

pub(crate) fn read_serz_xml(asset_path: &Path) -> Result<String, SerzError> {
    let bytes = fs::read(asset_path)?;
    serz_xml_from_bytes(&bytes)
}

/// Читает файл один раз и одновременно возвращает XML и SHA-256 исходных
/// байтов. Используется аудитором, чтобы geo-hardlink не перечитывал файлы.
pub(crate) fn read_serz_xml_with_hash(
    asset_path: &Path,
) -> Result<(String, String, u64), SerzError> {
    let bytes = fs::read(asset_path)?;
    let hash = sha256_hex(&bytes);
    let size = bytes.len() as u64;
    let xml = serz_xml_from_bytes(&bytes)?;
    Ok((xml, hash, size))
}

fn serz_xml_from_bytes(bytes: &[u8]) -> Result<String, SerzError> {
    if !bytes.starts_with(b"SERZ") {
        return Ok(decode_xml_bytes(bytes));
    }
    let mut reader = SerzReader::new(bytes);
    let node = reader.parse().map_err(SerzError::InvalidOutput)?;
    Ok(SerzReader::to_xml(&node, 0, true))
}

pub(crate) fn decode_xml_bytes(bytes: &[u8]) -> String {
    if let Some((encoding, bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        let (decoded, _) = encoding.decode_without_bom_handling(&bytes[bom_len..]);
        return decoded.into_owned();
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    let (decoded, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(bytes);
    decoded.into_owned()
}
