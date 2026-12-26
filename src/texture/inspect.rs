//! Texture metadata, inspection, and internal name editing.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use super::decode::{ChannelMode, decode_mip_to_rgba};
use super::format::{
    DdsCompression, format_label_and_dds_name, mip_level_bytes, tgpcdx_dds_compression,
};
use super::serz_parse::{
    ImageMip, all_image_blocks, collect_serz_image_mips_owned, count_c_hc_textures,
    extract_blob_size, extract_format, extract_tag, extract_unnamed_u16, image_mips_from_bytes,
    parse_bool_tag,
};
use crate::app::settings::log_file;
use crate::common::serz::{SerzNode, SerzReader, encode_tgpcdx_to_vec, validate_tgpcdx_binary};

/// Экстрагированные метаданные текстуры .TgPcDx для панели информации.
#[derive(Debug, Clone)]
pub struct TextureInfo {
    pub name: String,
    pub is_swizzled: bool,
    pub width: u32,
    pub height: u32,
    pub mip_count: u32,
    pub min_width: u32,
    pub min_height: u32,
    pub raw_format: String,
    pub format_label: String,
    pub dds_format: Option<&'static str>,
    pub texture_count: u32,
    pub mip_storage_mode: String,
    pub flags_u16: u16,
    pub file_size_bytes: u64,
    pub total_blob_bytes: u64,
    pub header_bytes: u64,
    pub name_matches_filename: bool,
    pub has_bak: bool,
}

#[derive(Default)]
struct RawInspectStats {
    name: String,
    texture_count: u32,
    block_count: usize,
    width: u32,
    height: u32,
    min_width: u32,
    min_height: u32,
    raw_format: String,
    is_swizzled: bool,
    flags_u16: u16,
    total_blob_bytes: u64,
}

pub(super) fn texture_at(root: &mut SerzNode, index: usize) -> Result<&mut SerzNode, String> {
    fn visit<'a>(node: &'a mut SerzNode, skip: &mut usize) -> Option<&'a mut SerzNode> {
        if matches!(node, SerzNode::Element {name,..} if name == "cHcTexture") {
            if *skip == 0 {
                return Some(node);
            }
            *skip -= 1;
        }
        let SerzNode::Element { children, .. } = node else {
            return None;
        };
        children.iter_mut().find_map(|child| visit(child, skip))
    }
    visit(root, &mut { index }).ok_or_else(|| "Texture index out of range".into())
}

pub(super) fn load_tgpcdx_bundle(
    data: &[u8],
    path: Option<&Path>,
    index: usize,
) -> Result<(Vec<ImageMip>, Option<TextureInfo>, Vec<String>), String> {
    let mut root = if data.starts_with(b"SERZ") {
        SerzReader::new(data)
            .parse()
            .map_err(|e| crate::gettext!("serz parse: {}", e))?
    } else {
        let xml = std::str::from_utf8(data).map_err(|e| e.to_string())?;
        if count_c_hc_textures(xml) <= 1 && index == 0 {
            let info = inspect_tgpcdx_with_path(data, path).ok();
            let labels = vec![info.as_ref().map(|i| i.name.clone()).unwrap_or_default()];
            return Ok((
                super::decode::prepare_mips(image_mips_from_bytes(data)?)?,
                info,
                labels,
            ));
        }
        SerzNode::from_xml_str(xml)?.0
    };
    let mut labels: Vec<_> = super::serz_parse::find_all_elements(&root, "cHcTexture")
        .iter()
        .map(|node| {
            let SerzNode::Element { children, .. } = node else {
                unreachable!()
            };
            find_name_property(children).unwrap_or_default().to_owned()
        })
        .collect();
    let group_stats = if labels.len() > 1 {
        let mut stats = RawInspectStats::default();
        collect_serz_stats(&root, &mut stats);
        Some(stats)
    } else {
        None
    };
    let node = if labels.is_empty() && index == 0 {
        labels.push(String::new());
        &mut root
    } else {
        texture_at(&mut root, index)?
    };
    let mut info = inspect_serz_node(node, data.len() as u64, path)?;
    info.texture_count = labels.len() as u32;
    if let Some(stats) = group_stats {
        info.total_blob_bytes = stats.total_blob_bytes;
        info.header_bytes = info.file_size_bytes.saturating_sub(info.total_blob_bytes);
    }
    let mut mips = Vec::new();
    collect_serz_image_mips_owned(node, &mut mips)?;
    Ok((super::decode::prepare_mips(mips)?, Some(info), labels))
}

/// Вариант с указанием пути на диске: позволяет сверить имя и проверить .bak.
pub fn inspect_tgpcdx_with_path(data: &[u8], path: Option<&Path>) -> Result<TextureInfo, String> {
    if data.starts_with(b"SERZ") {
        let mut reader = SerzReader::new(data);
        let root = reader
            .parse()
            .map_err(|e| crate::gettext!("serz parse: {}", e))?;
        return inspect_serz_node(&root, data.len() as u64, path);
    }

    let xml = std::str::from_utf8(data).map_err(|e| crate::gettext!("invalid text: {}", e))?;
    let blocks = all_image_blocks(xml);
    if blocks.is_empty() {
        return Err(crate::gettext!("no image blocks"));
    }

    let mut stats = RawInspectStats {
        name: extract_tag(xml, "Name", "cDeltaString").unwrap_or_default(),
        texture_count: count_c_hc_textures(xml).max(1),
        block_count: blocks.len(),
        min_width: u32::MAX,
        min_height: u32::MAX,
        ..Default::default()
    };

    for block in &blocks {
        let w: u32 = extract_tag(block, "Width", "sUInt16")
            .or_else(|| extract_tag(block, "Width", "sUInt32"))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let h: u32 = extract_tag(block, "Height", "sUInt16")
            .or_else(|| extract_tag(block, "Height", "sUInt32"))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        stats.total_blob_bytes += extract_blob_size(block);
        if w == 0 || h == 0 {
            continue;
        }
        stats.width = stats.width.max(w);
        stats.height = stats.height.max(h);
        stats.min_width = stats.min_width.min(w);
        stats.min_height = stats.min_height.min(h);
        if stats.raw_format.is_empty() {
            stats.raw_format = extract_tag(block, "Format", "cDeltaString")
                .unwrap_or_else(|| extract_format(block));
        }
        if !stats.is_swizzled {
            stats.is_swizzled = parse_bool_tag(block, "IsSwizzled");
        }
        if stats.flags_u16 == 0 {
            stats.flags_u16 = extract_unnamed_u16(block);
        }
    }
    if stats.raw_format.is_empty() {
        stats.raw_format = extract_format(blocks[0]);
    }

    finalize_texture_info(stats, data.len() as u64, path)
}

fn inspect_serz_node(
    root: &SerzNode,
    data_len: u64,
    path: Option<&Path>,
) -> Result<TextureInfo, String> {
    let mut stats = RawInspectStats {
        min_width: u32::MAX,
        min_height: u32::MAX,
        ..Default::default()
    };
    collect_serz_stats(root, &mut stats);
    if stats.block_count == 0 {
        return Err("no image blocks".into());
    }
    stats.texture_count = stats.texture_count.max(1);
    finalize_texture_info(stats, data_len, path)
}

fn collect_serz_stats(node: &SerzNode, stats: &mut RawInspectStats) {
    let SerzNode::Element { name, children, .. } = node else {
        return;
    };

    if name == "cHcTexture" {
        stats.texture_count += 1;
        if stats.name.is_empty()
            && let Some(prop) = find_name_property(children)
        {
            stats.name = prop.to_owned();
        }
    } else if name == "cHcImageDx" {
        stats.block_count += 1;
        let mut w = 0u32;
        let mut h = 0u32;
        let mut fmt: Option<&str> = None;
        let mut swizzled = false;
        let mut flags = 0u16;
        let mut seen_blob = false;

        for child in children {
            match child {
                SerzNode::Property {
                    name,
                    type_name,
                    value,
                    ..
                } => match name.as_str() {
                    "Width" => w = value.trim().parse().unwrap_or(0),
                    "Height" => h = value.trim().parse().unwrap_or(0),
                    "Format" if type_name == "cDeltaString" => fmt = Some(value.trim()),
                    "IsSwizzled" => {
                        let v = value.trim();
                        swizzled = v == "1"
                            || v.eq_ignore_ascii_case("true")
                            || v.eq_ignore_ascii_case("yes")
                            || v.parse::<u32>().is_ok_and(|n| n != 0);
                    }
                    "e" if type_name == "sUInt16" && (!seen_blob || flags == 0) => {
                        if let Ok(v) = value.trim().parse::<u16>() {
                            flags = v;
                        }
                    }
                    _ => {}
                },
                SerzNode::Blob { data } => {
                    seen_blob = true;
                    stats.total_blob_bytes += data.len() as u64;
                }
                _ => {}
            }
        }

        if w > 0 && h > 0 {
            stats.width = stats.width.max(w);
            stats.height = stats.height.max(h);
            stats.min_width = stats.min_width.min(w);
            stats.min_height = stats.min_height.min(h);
        }
        if stats.raw_format.is_empty()
            && let Some(f) = fmt
            && !f.is_empty()
        {
            stats.raw_format = f.to_owned();
        }
        if !stats.is_swizzled {
            stats.is_swizzled = swizzled;
        }
        if stats.flags_u16 == 0 {
            stats.flags_u16 = flags;
        }
        return;
    }

    for child in children {
        collect_serz_stats(child, stats);
    }
}

fn finalize_texture_info(
    mut stats: RawInspectStats,
    data_len: u64,
    path: Option<&Path>,
) -> Result<TextureInfo, String> {
    if stats.width == 0 || stats.height == 0 {
        return Err(crate::gettext!("invalid dimensions"));
    }
    if stats.min_width == u32::MAX {
        stats.min_width = stats.width;
        stats.min_height = stats.height;
    }

    let (mip_count, min_width, min_height, mip_storage_mode) = if stats.block_count <= 1 {
        let fmt = tgpcdx_dds_compression(&stats.raw_format);
        let mut levels = 1u32;
        let mut mw = stats.width;
        let mut mh = stats.height;
        let mut sum = mip_level_bytes(stats.width, stats.height, fmt).unwrap_or(0) as u64;
        if fmt != DdsCompression::Unknown && stats.total_blob_bytes > sum {
            while sum < stats.total_blob_bytes && !(mw == 1 && mh == 1) {
                let w = (mw / 2).max(1);
                let h = (mh / 2).max(1);
                let sz = mip_level_bytes(w, h, fmt).unwrap_or(0) as u64;
                if sz == 0 || sz > stats.total_blob_bytes - sum {
                    break;
                }
                sum += sz;
                levels += 1;
                mw = w;
                mh = h;
            }
        }
        (levels, mw, mh, "Blob (1× cHcImageDx)".to_owned())
    } else {
        (
            stats.block_count as u32,
            stats.min_width,
            stats.min_height,
            crate::gettext!("Separate nodes ({}× cHcImageDx)", stats.block_count),
        )
    };

    let (format_label, dds_format) = format_label_and_dds_name(&stats.raw_format);
    let (file_size_bytes, has_bak, name_matches_filename) = match path {
        Some(p) => {
            let fs_size = fs::metadata(p).map(|m| m.len()).unwrap_or(data_len);
            let has = fs::metadata(append_path_suffix(p, ".bak")).is_ok();
            let file_stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let internal_tail = stats.name.rsplit(['\\', '/']).next().unwrap_or(&stats.name);
            let matches = !file_stem.is_empty() && file_stem.eq_ignore_ascii_case(internal_tail);
            (fs_size, has, matches)
        }
        None => (data_len, false, false),
    };

    let header_bytes = file_size_bytes.saturating_sub(stats.total_blob_bytes);

    Ok(TextureInfo {
        name: stats.name,
        is_swizzled: stats.is_swizzled,
        width: stats.width,
        height: stats.height,
        mip_count,
        min_width,
        min_height,
        raw_format: stats.raw_format,
        format_label,
        dds_format,
        texture_count: stats.texture_count,
        mip_storage_mode,
        flags_u16: stats.flags_u16,
        file_size_bytes,
        total_blob_bytes: stats.total_blob_bytes,
        header_bytes,
        name_matches_filename,
        has_bak,
    })
}

/// Валидация и нормализация внутреннего имени текстуры.
pub fn validate_and_normalize_internal_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(crate::gettext!("Internal texture name cannot be empty"));
    }
    if !trimmed.is_ascii() {
        return Err(crate::gettext!(
            "Internal name must contain only ASCII symbols (without Cyrillic)"
        ));
    }

    const FORBIDDEN_EXTS: [&str; 4] = [".tgpcdx", ".dds", ".ace", ".tgpc"];
    if FORBIDDEN_EXTS.iter().any(|ext| {
        trimmed.len() >= ext.len() && trimmed[trimmed.len() - ext.len()..].eq_ignore_ascii_case(ext)
    }) {
        return Err(crate::gettext!(
            "Internal name must not contain a file extension (.tgpcdx, .dds, .ace): {}",
            trimmed
        ));
    }

    if trimmed.ends_with(['/', '\\'])
        || trimmed.split(['/', '\\']).any(|s| matches!(s, "." | ".."))
        || trimmed.bytes().any(|b| {
            b.is_ascii_control() || matches!(b, b'"' | b'<' | b'>' | b'|' | b'?' | b'*' | b':')
        })
    {
        return Err(crate::gettext!(
            "Internal name contains invalid characters."
        ));
    }
    Ok(trimmed.replace('/', "\\"))
}

#[cfg(test)]
pub fn update_tgpcdx_internal_name(path: &Path, name: &str) -> Result<(), String> {
    rename_texture(path, 0, None, name)
}

// Serialize read-modify-write operations across windows in this process.
pub(super) static FILE_EDIT: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) fn rename_texture(
    path: &Path,
    index: usize,
    expected: Option<&str>,
    name: &str,
) -> Result<(), String> {
    let _lock = FILE_EDIT.lock().map_err(|e| e.to_string())?;
    let normalized = validate_and_normalize_internal_name(name)?;
    let data = fs::read(path).map_err(|e| e.to_string())?;
    if !data.starts_with(b"SERZ") {
        return Err(crate::gettext!("TgPcDx save requires a binary SERZ file"));
    }
    let mut reader = SerzReader::new(&data);
    let mut root = reader.parse().map_err(|e| e.to_string())?;
    let SerzNode::Element { children, .. } = texture_at(&mut root, index)? else {
        unreachable!()
    };
    let value = children
        .iter_mut()
        .find_map(|child| match child {
            SerzNode::Property {
                name,
                type_name,
                value,
                ..
            } if name == "Name" && type_name == "cDeltaString" => Some(value),
            _ => None,
        })
        .ok_or_else(|| {
            crate::gettext!(
                "cHcTexture node with a child Name (cDeltaString) was not found in file."
            )
        })?;
    if expected.is_some_and(|old| old != value) {
        return Err(crate::gettext!("Texture changed on disk. Reopen the file."));
    }
    if *value == normalized {
        return Ok(());
    }
    *value = normalized.clone();
    let bytes = encode_tgpcdx_to_vec(&root, reader.preamble.as_ref())?;
    if validate_tgpcdx_binary(&bytes, None)? != root {
        return Err("Texture verification failed".into());
    }
    commit_texture(path, &data, &bytes)?;
    append_tgpcdx_log(&crate::gettext!(
        "Internal texture name updated {}: {}",
        normalized,
        path.display()
    ));
    Ok(())
}

pub(super) fn backups(path: &Path) -> Vec<String> {
    let Some(name) = path.file_name() else {
        return vec![];
    };
    let Some(parent) = path.parent() else {
        return vec![];
    };
    let prefix = format!("{}.bak", name.to_string_lossy());
    let mut list: Vec<_> = fs::read_dir(if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    })
    .into_iter()
    .flatten()
    .flatten()
    .filter_map(|entry| {
        let file = entry.file_name();
        let n = file.to_str()?.strip_prefix(&prefix)?;
        if !entry.file_type().ok()?.is_file() {
            return None;
        }
        let i = if n.is_empty() {
            0
        } else {
            n.parse::<u32>().ok()?
        };
        let suffix = backup_suffix(i);
        (suffix == format!(".bak{n}")).then_some((i, suffix))
    })
    .collect();
    list.sort_unstable_by_key(|x| std::cmp::Reverse(x.0));
    list.into_iter().map(|x| x.1).collect()
}

fn backup_suffix(i: u32) -> String {
    if i == 0 {
        ".bak".into()
    } else {
        format!(".bak{i}")
    }
}

pub(super) fn commit_texture(path: &Path, original: &[u8], bytes: &[u8]) -> Result<(), String> {
    if original == bytes {
        return Ok(());
    }
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.permissions().readonly() {
        return Err(crate::gettext!(
            "File is read-only (possibly inside a .ap archive): {}. Unpack it before editing.",
            path.display()
        ));
    }
    if fs::read(path).map_err(|e| e.to_string())? != original {
        return Err(crate::gettext!("Texture changed on disk. Reopen the file."));
    }
    let first = backups(path)
        .first()
        .and_then(|suffix| suffix.strip_prefix(".bak"))
        .map_or(0, |n| n.parse::<u32>().unwrap_or(0).saturating_add(1));
    for i in first..=u32::MAX {
        let backup = append_path_suffix(path, &backup_suffix(i));
        match fs::File::create_new(&backup) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
            Ok(mut file) => {
                if let Err(e) = file.write_all(original).and_then(|_| file.sync_all()) {
                    drop(file);
                    let _ = fs::remove_file(backup);
                    return Err(e.to_string());
                }
                return write_output_bytes(path, bytes);
            }
        }
    }
    Err("Too many backups".into())
}

pub(super) fn restore_tgpcdx_from_backup(path: &Path, suffix: &str) -> Result<(), String> {
    let _lock = FILE_EDIT.lock().map_err(|e| e.to_string())?;
    if !backups(path).iter().any(|b| b == suffix) {
        return Err(crate::gettext!("Backup file not found: {}", suffix));
    }
    let bytes = fs::read(append_path_suffix(path, suffix)).map_err(|e| e.to_string())?;
    let root = validate_tgpcdx_binary(&bytes, None)?;
    let textures = super::serz_parse::find_all_elements(&root, "cHcTexture");
    if textures.is_empty() {
        return Err("No textures in backup".into());
    }
    for texture in textures {
        let mut blocks = Vec::new();
        super::serz_parse::collect_serz_image_mips(texture, &mut blocks)?;
        if blocks.is_empty() {
            return Err("Missing image data".into());
        }
        let mips = super::decode::prepare_mips(blocks)?;
        for pair in mips.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if a.format != b.format
                || (a.width == 1 && a.height == 1)
                || (b.width, b.height) != ((a.width / 2).max(1), (a.height / 2).max(1))
            {
                return Err("Invalid backup mip chain".into());
            }
        }
        for mip in mips {
            let size = mip_level_bytes(mip.width, mip.height, tgpcdx_dds_compression(&mip.format));
            if size != Some(mip.data.len()) {
                return Err("Invalid backup mip length".into());
            }
            decode_mip_to_rgba(&mip)?;
        }
    }
    let current = fs::read(path).map_err(|e| e.to_string())?;
    commit_texture(path, &current, &bytes)
}

pub(super) fn find_name_property(children: &[SerzNode]) -> Option<&str> {
    children.iter().find_map(|child| match child {
        SerzNode::Property {
            name,
            type_name,
            value,
            ..
        } if name == "Name" && type_name == "cDeltaString" => Some(value.as_str()),
        _ => None,
    })
}

// Same-volume atomic replacement. Never remove the destination or a user's .old/.tmp.
pub fn write_output_bytes(output: &Path, bytes: &[u8]) -> Result<(), String> {
    validate_tgpcdx_binary(bytes, None)?;
    let mut tmp = tempfile::NamedTempFile::new_in(output.parent().unwrap_or(Path::new(".")))
        .map_err(|e| e.to_string())?;
    tmp.write_all(bytes)
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|e| e.to_string())?;
    let staged = tmp.into_temp_path();
    fs::rename(&staged, output).map_err(|e| e.to_string())
}

pub(super) fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

/// Appends a log message to the TgPcDx log file.
pub fn append_tgpcdx_log(message: &str) {
    let log_path = log_file();
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = writeln!(f, "{message}");
    }
}

/// Расширенная карточка текстуры с учётом режима каналов и текущего уровня мипмапа.
pub(crate) fn texture_info_text_with_view(
    info: &TextureInfo,
    path: &Path,
    mode: ChannelMode,
    mip_index: usize,
    mip_w: u32,
    mip_h: u32,
) -> String {
    let dds_name = info.dds_format.unwrap_or("unknown");
    let mut s = String::with_capacity(512);
    if !info.name.is_empty() {
        let mark = if info.name_matches_filename {
            "✓".to_owned()
        } else {
            crate::gettext!("⚠ file name is different")
        };
        let _ = writeln!(
            s,
            "{}",
            crate::gettext!("Internal name: {0} {1}", info.name, mark)
        );
    }
    let _ = writeln!(
        s,
        "{}",
        crate::gettext!(
            "Resolution: {0}×{1} px | Textures in group: {2} | Mipmaps: {3} ({0}×{1} → {4}×{5}) [{6}]",
            info.width,
            info.height,
            info.texture_count,
            info.mip_count,
            info.min_width,
            info.min_height,
            info.mip_storage_mode,
        )
    );
    let _ = writeln!(
        s,
        "{}",
        crate::gettext!(
            "Format: {0} [{1}] | DDS: {2} | IsSwizzled: {3} | Flags(u16): {4}",
            info.format_label,
            info.raw_format,
            dds_name,
            u8::from(info.is_swizzled),
            info.flags_u16,
        )
    );
    let bak = if info.has_bak {
        crate::gettext!("yes")
    } else {
        crate::gettext!("no")
    };
    let _ = writeln!(
        s,
        "{}",
        crate::gettext!(
            "File size: {0} ({1} B) | Pixels (blob): {2} B | Header: {3} B | Backup (.bak): {4}",
            format_size_bytes(info.file_size_bytes),
            format_bytes_spaces(info.file_size_bytes),
            format_bytes_spaces(info.total_blob_bytes),
            format_bytes_spaces(info.header_bytes),
            bak,
        )
    );
    let _ = writeln!(
        s,
        "{}",
        crate::gettext!(
            "View: {0} | Active mip: #{1} ({2}×{3} px) | Import requires: DDS {4} (power of two, with mipmaps)",
            mode.label(),
            mip_index + 1,
            mip_w,
            mip_h,
            dds_name,
        )
    );
    let _ = write!(s, "TGPCDX  {}", path.display());
    s
}

fn format_size_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        let value = format!("{:.1}", bytes as f64 / (1024.0 * 1024.0));
        crate::gettext!("{} MiB", value)
    } else {
        let value = format!("{:.1}", bytes as f64 / 1024.0);
        crate::gettext!("{} KiB", value)
    }
}

fn format_bytes_spaces(n: u64) -> String {
    let s = n.to_string();
    let len = s.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}
