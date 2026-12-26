use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock, RwLock};

use rayon::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::assets::geo_hardlink::FileContentCache;
use crate::common::archive::ApArchiveCache;
use crate::common::fs_utils::{modified_millis, normalize_path, strip_shader_prefix};
use crate::common::hash::{sha256_file, sha256_hex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AssetResourceKind {
    Geometry,
    Texture,
    Animation,
    Script,
    Sound,
    ChildBlueprint,
    Unused,
    Used,
    Dynamic,
    Possible,
    External,
    Unchecked,
    Missing,
    Blueprint,
    StructureWarning,
}

impl AssetResourceKind {
    pub fn missing(self) -> bool {
        matches!(
            self,
            Self::Geometry
                | Self::Sound
                | Self::Script
                | Self::Texture
                | Self::Animation
                | Self::ChildBlueprint
        )
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Geometry => "Geometry",
            Self::Texture => "Texture",
            Self::Animation => "Animation",
            Self::Script => "Script",
            Self::Sound => "Sound",
            Self::ChildBlueprint => "Child object",
            Self::Used => "Used",
            Self::Dynamic => "Dynamic",
            Self::Possible => "Uncertain",
            Self::External => "External",
            Self::Unchecked => "Error",
            Self::Blueprint => "Blueprint type",
            Self::StructureWarning => "Structure warning",
            Self::Missing => "Missing",
            Self::Unused => "Unused",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BrokenResourceRef {
    pub parent_file: PathBuf,
    pub all_parents: Vec<PathBuf>,
    pub expected_path: PathBuf,
    pub kind: AssetResourceKind,
    pub count: usize,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct DependencyGraph {
    pub paths: Arc<indexmap::IndexSet<PathBuf>>,
    pub outgoing: Arc<Edges>,
    pub incoming: Edges,
}
type Id = usize;
type Edges = HashMap<Id, HashSet<Id>>;
impl DependencyGraph {
    pub fn neighbours(&self, p: &Path, incoming: bool) -> Vec<PathBuf> {
        let Some(id) = self.paths.get_index_of(p) else {
            return vec![];
        };
        let edges = if incoming {
            &self.incoming
        } else {
            self.outgoing.as_ref()
        };
        edges
            .get(&id)
            .into_iter()
            .flatten()
            .map(|&i| self.paths[i].clone())
            .collect()
    }
}

#[derive(Debug, Default)]
pub struct AuditReport {
    pub stats: performance::Performance,
    pub broken_references: Vec<BrokenResourceRef>,
    pub dependency_graph: DependencyGraph,
}

#[derive(Debug, Clone, Default)]
pub struct FullAssetGraph {
    pub files_on_disk: HashSet<PathBuf>,
    pub paths: Arc<indexmap::IndexSet<PathBuf>>,
    pub forward_edges: Arc<Edges>,
    pub missing_files: HashSet<PathBuf>,
    pub dead_files: HashSet<PathBuf>,
    /// SHA-256 прочитанных аудитором файлов — переиспользуется geo-hardlink.
    pub content_cache: Arc<FileContentCache>,
}

/// Потокобезопасный кэш содержимого директорий и папок провайдеров.
/// Исключает повторные `fs::read_dir` и `stat` при проверке сотен кандидатов.
struct DirCache {
    dirs: RwLock<HashMap<PathBuf, Arc<HashSet<String>>>>,
    providers: HashSet<String>,
}

impl DirCache {
    fn new(assets_root: &Path) -> Self {
        let mut providers = HashSet::new();
        if let Ok(entries) = fs::read_dir(assets_root) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    providers.insert(entry.file_name().to_string_lossy().to_ascii_lowercase());
                }
            }
        }
        Self {
            dirs: RwLock::new(HashMap::new()),
            providers,
        }
    }

    #[inline]
    fn has_provider(&self, name: &str) -> bool {
        !name.is_empty()
            && !name.starts_with('.')
            && self.providers.contains(&name.to_ascii_lowercase())
    }

    fn dir_entries(&self, dir: &Path) -> Arc<HashSet<String>> {
        if let Ok(guard) = self.dirs.read()
            && let Some(set) = guard.get(dir)
        {
            return Arc::clone(set);
        }

        let mut files = HashSet::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_file()) {
                    let name = entry.file_name();
                    let stripped = strip_shader_prefix(&name.to_string_lossy());
                    files.insert(stripped.to_ascii_lowercase());
                }
            }
        }

        let arc = Arc::new(files);
        if let Ok(mut guard) = self.dirs.write() {
            guard
                .entry(dir.to_path_buf())
                .or_insert_with(|| Arc::clone(&arc));
        }
        arc
    }

    fn loose_path_exists(&self, path: &Path) -> bool {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let target = strip_shader_prefix(&name.to_string_lossy()).to_ascii_lowercase();
        self.dir_entries(parent).contains(&target)
    }
}

macro_rules! static_tag_regex {
    ($name:ident, $tag:expr) => {
        fn $name() -> &'static Regex {
            static RE: OnceLock<Regex> = OnceLock::new();
            RE.get_or_init(|| {
                Regex::new(&format!(
                    r"(?is)<{tag}(?:\s[^>]*)?>(.*?)</{tag}>",
                    tag = $tag
                ))
                .unwrap()
            })
        }
    };
}

static_tag_regex!(re_texture_by_name, "TextureByName");
static_tag_regex!(re_e_tag, "e");
static_tag_regex!(re_texture_name, "TextureName");
static_tag_regex!(re_texture, "Texture");
static_tag_regex!(re_hc_material, "cHcExplicitStateMaterial");
static_tag_regex!(re_dx_material, "cEffectMaterialDx");
static_tag_regex!(re_shader_name, "ShaderName");
static_tag_regex!(re_visible, "Visible");
#[inline]
fn ends_with_ignore_ascii_case(s: &str, suffix: &str) -> bool {
    let b = s.as_bytes();
    let suf = suffix.as_bytes();
    b.len()
        .checked_sub(suf.len())
        .is_some_and(|start| b[start..].eq_ignore_ascii_case(suf))
}

#[inline]
fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    let b = s.as_bytes();
    let pre = prefix.as_bytes();
    b.len() >= pre.len() && b[..pre.len()].eq_ignore_ascii_case(pre)
}

#[inline]
fn contains_ignore_ascii_case(s: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    s.as_bytes()
        .windows(n.len())
        .any(|w| w.eq_ignore_ascii_case(n))
}

#[inline]
fn path_lower_key(path: &Path) -> PathBuf {
    PathBuf::from(normalize_path(path).to_string_lossy().to_lowercase())
}

fn tag_text_cached(xml: &str, re: &Regex) -> Option<String> {
    re.captures(xml)
        .and_then(|c| c.get(1))
        .map(|m| unescape_xml_entities(m.as_str().trim()))
        .filter(|s| !s.is_empty())
}

#[inline]
fn is_numeric_token(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && t.parse::<f64>().is_ok()
}

fn is_blacklisted_sound_tag(tag: &str) -> bool {
    const BLACKLIST: &[&str] = &[
        "innervisualsoundradius",
        "outervisualsoundradius",
        "highestlevel_1ishighest",
        "lowestlevel_10islowest",
        "volume",
        "pitch",
        "mindistance",
        "maxdistance",
        "loop",
        "priority",
    ];
    BLACKLIST.iter().any(|b| tag.eq_ignore_ascii_case(b))
        || contains_ignore_ascii_case(tag, "editorrenderdata")
}

pub fn strip_lod_and_shader_prefix(raw: &str) -> String {
    if let Some(pos) = raw.rfind(['\\', '/']) {
        let (dir, file) = raw.split_at(pos + 1);
        if file.starts_with('[')
            && let Some(end) = file.find(']')
        {
            return format!("{dir}{}", &file[end + 1..]);
        }
    } else if raw.starts_with('[')
        && let Some(end) = raw.find(']')
    {
        return raw[end + 1..].to_string();
    }
    raw.to_string()
}

pub fn unescape_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut decoded = String::with_capacity(input.len());
    let mut remaining = input;
    while let Some(ampersand) = remaining.find('&') {
        decoded.push_str(&remaining[..ampersand]);
        remaining = &remaining[ampersand + 1..];
        let Some(semicolon) = remaining.find(';') else {
            decoded.push('&');
            decoded.push_str(remaining);
            remaining = "";
            break;
        };
        let entity = &remaining[..semicolon];
        let character = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            value if value.starts_with("#x") || value.starts_with("#X") => {
                u32::from_str_radix(&value[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            value if value.starts_with('#') => {
                value[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        if let Some(ch) = character {
            decoded.push(ch);
        } else {
            decoded.push('&');
            decoded.push_str(entity);
            decoded.push(';');
        }
        remaining = &remaining[semicolon + 1..];
    }
    decoded.push_str(remaining);
    decoded
}

fn provider_product_from_root(product_root: &Path) -> Option<(String, String)> {
    let comps: Vec<_> = product_root.components().collect();
    let after_assets = comps
        .iter()
        .rposition(|c| c.as_os_str().eq_ignore_ascii_case("Assets"))
        .map(|idx| &comps[idx + 1..])
        .unwrap_or(&[]);
    let (prov, prod) = if after_assets.len() >= 2 {
        (
            after_assets[0].as_os_str().to_string_lossy().into_owned(),
            after_assets[1].as_os_str().to_string_lossy().into_owned(),
        )
    } else if comps.len() >= 2 {
        (
            comps[comps.len() - 2]
                .as_os_str()
                .to_string_lossy()
                .into_owned(),
            comps[comps.len() - 1]
                .as_os_str()
                .to_string_lossy()
                .into_owned(),
        )
    } else {
        return None;
    };
    if prov.is_empty() || prod.is_empty() {
        None
    } else {
        Some((prov, prod))
    }
}

#[inline]
fn is_valid_texture_path(raw: &str) -> bool {
    !raw.is_empty() && !raw.contains(['<', '>', '\n', '\r', '\t'])
}

fn has_valid_texture_stem(raw: &str) -> bool {
    let file = raw.rsplit(['\\', '/']).next().unwrap_or(raw);
    let stripped = strip_shader_prefix(file);
    let stem = stripped.trim();
    let stem = match stem.rfind('.') {
        Some(i) => &stem[..i],
        None => stem,
    };
    let stem = stem.trim();
    !stem.is_empty()
        && !stem
            .chars()
            .all(|c| c.is_whitespace() || c.is_ascii_digit() || c == '[' || c == ']')
}

fn material_has_valid_texture(inner: &str) -> bool {
    for cap in re_texture_by_name().captures_iter(inner) {
        let block_inner = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        for ecap in re_e_tag().captures_iter(block_inner) {
            let raw = unescape_xml_entities(ecap.get(1).map(|m| m.as_str()).unwrap_or("").trim());
            if is_valid_texture_path(&raw) && has_valid_texture_stem(&raw) {
                return true;
            }
        }
        let raw = unescape_xml_entities(block_inner.trim());
        if !raw.contains('<') && is_valid_texture_path(&raw) && has_valid_texture_stem(&raw) {
            return true;
        }
    }
    for re in [re_texture_name(), re_texture()] {
        for cap in re.captures_iter(inner) {
            let raw = unescape_xml_entities(cap.get(1).map(|m| m.as_str()).unwrap_or("").trim());
            if is_valid_texture_path(&raw) && has_valid_texture_stem(&raw) {
                return true;
            }
        }
    }
    false
}

fn filter_material_blocks(xml: &str) -> Cow<'_, str> {
    let has_hc = contains_ignore_ascii_case(xml, "cHcExplicitStateMaterial");
    let has_dx = contains_ignore_ascii_case(xml, "cEffectMaterialDx");
    if !has_hc && !has_dx {
        return Cow::Borrowed(xml);
    }

    let filter_one = |caps: &regex::Captures| -> String {
        let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
        let inner = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let shader = tag_text_cached(inner, re_shader_name()).unwrap_or_default();
        if shader.eq_ignore_ascii_case("Invisible") {
            return String::new();
        }
        let visible = tag_text_cached(inner, re_visible()).unwrap_or_default();
        let visible_false =
            visible.eq_ignore_ascii_case("0") || visible.eq_ignore_ascii_case("false");
        if visible_false && !material_has_valid_texture(inner) {
            return String::new();
        }
        full.to_string()
    };

    let mut result = Cow::Borrowed(xml);
    if has_hc {
        result = Cow::Owned(
            re_hc_material()
                .replace_all(&result, filter_one)
                .into_owned(),
        );
    }
    if has_dx {
        result = Cow::Owned(
            re_dx_material()
                .replace_all(&result, filter_one)
                .into_owned(),
        );
    }
    result
}

pub fn extract_geo_texture_references(xml: &str) -> Vec<String> {
    let filtered = filter_material_blocks(xml);
    let mut out = Vec::new();
    for cap in re_texture_by_name().captures_iter(&filtered) {
        let inner = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        for ecap in re_e_tag().captures_iter(inner) {
            let raw = unescape_xml_entities(ecap.get(1).map(|m| m.as_str()).unwrap_or("").trim());
            if is_valid_texture_path(&raw) && has_valid_texture_stem(&raw) {
                out.push(normalize_texture_reference(&raw));
            }
        }
        let raw = unescape_xml_entities(inner.trim());
        if !raw.contains('<') && is_valid_texture_path(&raw) && has_valid_texture_stem(&raw) {
            out.push(normalize_texture_reference(&raw));
        }
    }
    for re in [re_texture_name(), re_texture()] {
        for cap in re.captures_iter(&filtered) {
            let raw = unescape_xml_entities(cap.get(1).map(|m| m.as_str()).unwrap_or("").trim());
            if is_valid_texture_path(&raw) && has_valid_texture_stem(&raw) {
                out.push(normalize_texture_reference(&raw));
            }
        }
    }
    let mut seen = HashSet::with_capacity(out.len());
    out.retain(|p| seen.insert(p.clone()));
    out
}

pub fn normalize_texture_reference(raw: &str) -> String {
    let stripped = strip_shader_prefix(raw);
    if ends_with_ignore_ascii_case(&stripped, ".tgpcdx") {
        stripped
    } else {
        format!("{stripped}.TgPcDx")
    }
}

pub fn product_root_for(path: &Path, assets_root: &Path) -> PathBuf {
    let dir = if path.is_file() {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    if let Ok(rel) = dir.strip_prefix(assets_root) {
        let mut comps = rel.components();
        return match (comps.next(), comps.next()) {
            (Some(c0), Some(c1)) => assets_root.join(c0).join(c1),
            (Some(c0), None) => assets_root.join(c0),
            (None, _) => assets_root.to_path_buf(),
        };
    }
    dir.to_path_buf()
}

fn ensure_extension(raw: &str, kind: AssetResourceKind) -> String {
    const KNOWN_EXTS: &[&str] = &[
        ".geopcdx",
        ".tgpcdx",
        ".bin",
        ".xsec",
        ".lua",
        ".out",
        ".outz",
        ".ia",
        ".ban",
        ".xml",
        ".dav",
        ".proxybin",
        ".proxyxml",
    ];
    if KNOWN_EXTS
        .iter()
        .any(|ext| ends_with_ignore_ascii_case(raw, ext))
    {
        return raw.to_string();
    }
    match kind {
        AssetResourceKind::Texture => format!("{raw}.TgPcDx"),
        AssetResourceKind::Geometry => format!("{raw}.GeoPcDx"),
        AssetResourceKind::Animation => format!("{raw}.ban"),
        AssetResourceKind::ChildBlueprint => format!("{raw}.bin"),
        _ => raw.to_string(),
    }
}

fn candidate_relatives(raw: &str, kind: AssetResourceKind) -> Vec<String> {
    let raw_norm = raw.replace('/', "\\");
    let stripped = strip_lod_and_shader_prefix(&raw_norm);
    let mut bases = Vec::with_capacity(2);
    if stripped != raw_norm {
        bases.push(stripped);
        bases.push(raw_norm);
    } else {
        bases.push(raw_norm);
    }

    let mut out = Vec::new();
    for base in bases {
        let cleaned = if base.contains('/') {
            base.replace('/', "\\")
        } else {
            base
        };
        match kind {
            AssetResourceKind::Script => {
                let stem = if ends_with_ignore_ascii_case(&cleaned, ".lua")
                    || ends_with_ignore_ascii_case(&cleaned, ".out")
                    || ends_with_ignore_ascii_case(&cleaned, ".outz")
                {
                    match cleaned.rfind('.') {
                        Some(i) => &cleaned[..i],
                        None => &cleaned,
                    }
                } else {
                    &cleaned
                };
                out.push(format!("{stem}.out"));
                out.push(format!("{stem}.lua"));
            }
            AssetResourceKind::Texture => {
                let with_ext = ensure_extension(&cleaned, kind);
                let needs_textures_prefix = !starts_with_ignore_ascii_case(&with_ext, "textures\\");
                out.push(with_ext.clone());
                if needs_textures_prefix {
                    out.push(format!("textures\\{with_ext}"));
                }
            }
            AssetResourceKind::Animation => {
                let stem = if ends_with_ignore_ascii_case(&cleaned, ".ia")
                    || ends_with_ignore_ascii_case(&cleaned, ".ban")
                {
                    match cleaned.rfind('.') {
                        Some(i) => &cleaned[..i],
                        None => &cleaned,
                    }
                } else {
                    &cleaned
                };
                out.push(format!("{stem}.ban"));
                out.push(format!("{stem}.ia"));
                out.push(cleaned);
            }
            AssetResourceKind::ChildBlueprint => {
                if ends_with_ignore_ascii_case(&cleaned, ".bin")
                    || ends_with_ignore_ascii_case(&cleaned, ".xml")
                    || ends_with_ignore_ascii_case(&cleaned, ".geopcdx")
                    || ends_with_ignore_ascii_case(&cleaned, ".tgpcdx")
                    || ends_with_ignore_ascii_case(&cleaned, ".xsec")
                {
                    out.push(cleaned);
                } else {
                    out.push(format!("{cleaned}.bin"));
                    out.push(format!("{cleaned}.xml"));
                }
            }
            AssetResourceKind::Sound => {
                if ends_with_ignore_ascii_case(&cleaned, ".proxybin")
                    || ends_with_ignore_ascii_case(&cleaned, ".proxyxml")
                    || ends_with_ignore_ascii_case(&cleaned, ".bin")
                    || ends_with_ignore_ascii_case(&cleaned, ".xml")
                    || ends_with_ignore_ascii_case(&cleaned, ".dav")
                {
                    out.push(cleaned);
                } else {
                    out.push(format!("{cleaned}.proxybin"));
                    out.push(format!("{cleaned}.proxyxml"));
                    out.push(format!("{cleaned}.bin"));
                    out.push(format!("{cleaned}.xml"));
                    out.push(format!("{cleaned}.dav"));
                }
            }
            _ => {
                out.push(ensure_extension(&cleaned, kind));
            }
        }
    }

    let mut seen = HashSet::with_capacity(out.len());
    out.retain(|s| seen.insert(s.clone()));
    out
}

fn is_provider_under_assets(first: &str, assets_root: &Path, dir_cache: Option<&DirCache>) -> bool {
    if first.is_empty() || first.starts_with('.') {
        return false;
    }
    match dir_cache {
        Some(cache) => cache.has_provider(first),
        None => assets_root.join(first).is_dir(),
    }
}

fn normalize_asset_ref(raw: &str) -> String {
    let mut norm = raw.replace('\\', "/");
    if starts_with_ignore_ascii_case(&norm, "assets/") {
        norm.drain(.."assets/".len());
    }
    strip_shader_prefix(&norm).replace('/', "\\")
}

fn candidate_paths(
    raw: &str,
    parent: &Path,
    product_root: &Path,
    assets_root: &Path,
    kind: AssetResourceKind,
    dir_cache: Option<&DirCache>,
) -> Vec<PathBuf> {
    let norm = normalize_asset_ref(raw);
    let rels = candidate_relatives(&norm, kind);
    let mut cands = Vec::with_capacity(rels.len() * 3);

    for rel in &rels {
        let first = rel.split(['\\', '/']).find(|s| !s.is_empty()).unwrap_or("");
        let provider_under_assets = is_provider_under_assets(first, assets_root, dir_cache);

        if kind == AssetResourceKind::Texture {
            if provider_under_assets {
                cands.push(normalize_path(&assets_root.join(rel)));
                cands.push(normalize_path(&parent.join(rel)));
                cands.push(normalize_path(&product_root.join(rel)));
            } else {
                cands.push(normalize_path(&parent.join(rel)));
                cands.push(normalize_path(&product_root.join(rel)));
                cands.push(normalize_path(&assets_root.join(rel)));
            }
        } else {
            let is_relative = rel.starts_with(".\\")
                || rel.starts_with("..\\")
                || rel.starts_with("./")
                || rel.starts_with("../");
            let local_subfolder = [
                "cab",
                "cabs",
                "textures",
                "texture",
                "audio",
                "sound",
                "sounds",
                "scripts",
                "script",
                "anim",
                "anims",
                "animation",
                "animations",
            ]
            .iter()
            .any(|s| first.eq_ignore_ascii_case(s));

            if is_relative {
                cands.push(normalize_path(&parent.join(rel)));
                cands.push(normalize_path(&product_root.join(rel)));
            } else if provider_under_assets {
                cands.push(normalize_path(&assets_root.join(rel)));
            } else if local_subfolder
                || !loose_path_exists_cached(&assets_root.join(rel), dir_cache)
            {
                cands.push(normalize_path(&parent.join(rel)));
                cands.push(normalize_path(&product_root.join(rel)));
                cands.push(normalize_path(&assets_root.join(rel)));
            } else {
                cands.push(normalize_path(&assets_root.join(rel)));
                cands.push(normalize_path(&parent.join(rel)));
                cands.push(normalize_path(&product_root.join(rel)));
            }
        }
    }

    let mut seen = HashSet::with_capacity(cands.len());
    cands.retain(|p| seen.insert(p.clone()));
    cands
}

fn loose_path_exists(path: &Path) -> bool {
    if path.is_file() {
        return true;
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let target = strip_shader_prefix(&name.to_string_lossy());
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let entry_name = entry.file_name();
            if strip_shader_prefix(&entry_name.to_string_lossy()).eq_ignore_ascii_case(&target) {
                return true;
            }
        }
    }
    false
}

#[inline]
fn loose_path_exists_cached(path: &Path, dir_cache: Option<&DirCache>) -> bool {
    match dir_cache {
        Some(cache) => cache.loose_path_exists(path),
        None => loose_path_exists(path),
    }
}

fn register_texture_siblings_with(
    target: &Path,
    dir_cache: Option<&DirCache>,
    mut add_path: impl FnMut(PathBuf),
) {
    let (Some(dir), Some(stem_os)) = (target.parent(), target.file_stem()) else {
        return;
    };
    let stem = stem_os.to_string_lossy();
    const SEASON_SUFFIXES: [&str; 4] = ["_Wi", "_Su", "_Sp", "_Au"];
    let base: &str = if SEASON_SUFFIXES
        .iter()
        .any(|suf| ends_with_ignore_ascii_case(&stem, suf))
    {
        &stem[..stem.len().saturating_sub(3)]
    } else {
        &stem
    };
    for suf in SEASON_SUFFIXES {
        let seasonal = dir.join(format!("{base}{suf}.TgPcDx"));
        if loose_path_exists_cached(&seasonal, dir_cache) {
            add_path(normalize_path(&seasonal));
        }
    }
    if ends_with_ignore_ascii_case(&stem, "_nm") {
        let base_nm = &stem[..stem.len().saturating_sub(3)];
        let nmc = dir.join(format!("{base_nm}_nmc.TgPcDx"));
        if loose_path_exists_cached(&nmc, dir_cache) {
            add_path(normalize_path(&nmc));
        }
    } else if ends_with_ignore_ascii_case(&stem, "_nmc") {
        let base_nmc = &stem[..stem.len().saturating_sub(4)];
        let nm = dir.join(format!("{base_nmc}_nm.TgPcDx"));
        if loose_path_exists_cached(&nm, dir_cache) {
            add_path(normalize_path(&nm));
        }
    }
}

fn is_dynamic_runtime_asset(path: &Path) -> bool {
    const DYNAMIC_DIRS: &[&str] = &[
        "primarynumbers",
        "secondarynumbers",
        "digits",
        "numbers",
        "ebula",
        "fahrplan",
        "timetable",
        "matrix",
        "zzt",
        "zst",
        "destination",
        "destinations",
    ];
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| DYNAMIC_DIRS.iter().any(|d| s.eq_ignore_ascii_case(d)))
    })
}

fn record_broken_ref(
    kind: AssetResourceKind,
    expected: PathBuf,
    parent_file: &Path,
    broken: &mut Vec<BrokenResourceRef>,
    seen: &mut HashMap<(AssetResourceKind, PathBuf, PathBuf), usize>,
) {
    let key = (kind, expected.clone(), parent_file.to_path_buf());
    if let Some(&idx) = seen.get(&key) {
        broken[idx].count += 1;
    } else {
        seen.insert(key, broken.len());
        broken.push(BrokenResourceRef {
            parent_file: parent_file.to_path_buf(),
            all_parents: vec![parent_file.to_path_buf()],
            expected_path: expected,
            kind,
            count: 1,
            reason: String::new(),
        });
    }
}

fn resolve_candidates(
    cands: Vec<PathBuf>,
    kind: AssetResourceKind,
    ctx: &index::Context,
) -> index::Edges {
    let dir_cache = ctx.dirs;
    let assets_root = ctx.root;
    let ap_cache = ctx.ap;
    let mut result = index::Edges::default();
    let Some(expected) = cands.first() else {
        return result;
    };
    let matched_loose = cands.iter().find(|p| dir_cache.loose_path_exists(p));
    let archived = if matched_loose.is_none() {
        cands.iter().find(|p| {
            let Ok(rel) = p.strip_prefix(assets_root) else {
                return false;
            };
            let pack = rel.components().take(2).collect::<PathBuf>();
            if ctx.deep
                && !ctx
                    .inventory
                    .archives
                    .contains(Path::new(&pack.to_string_lossy().to_lowercase()))
            {
                return false;
            }
            let product = assets_root.join(pack);
            p.strip_prefix(&product)
                .is_ok_and(|r| ap_cache.lookup(&product, &r.to_string_lossy()))
        })
    } else {
        None
    };
    let exists = matched_loose.is_some() || archived.is_some();
    let resolved = matched_loose.or(archived).unwrap_or(expected);
    result.targets.push(path_lower_key(resolved));

    if kind == AssetResourceKind::Texture
        && let Some(loose_target) = matched_loose.or(archived)
    {
        register_texture_siblings_with(loose_target, Some(dir_cache), |p| {
            result.targets.push(path_lower_key(&p));
        });
    }

    if !exists {
        result.missing.push((kind, expected.clone()));
    }
    result
}

#[path = "index.rs"]
mod index;
#[path = "performance.rs"]
mod performance;
#[path = "references.rs"]
mod references;
use index::ext;

fn reach(roots: HashSet<Id>, edges: &Edges) -> HashSet<Id> {
    let mut queue: VecDeque<_> = roots.iter().cloned().collect();
    let mut visited = roots;
    while let Some(p) = queue.pop_front() {
        if let Some(targets) = edges.get(&p) {
            for t in targets {
                if visited.insert(*t) {
                    queue.push_back(*t)
                }
            }
        }
    }
    visited
}

fn status(
    path: &Path,
    kind: AssetResourceKind,
    parents: Vec<PathBuf>,
    reason: &str,
) -> BrokenResourceRef {
    BrokenResourceRef {
        parent_file: path.into(),
        expected_path: path.into(),
        all_parents: parents,
        kind,
        count: 1,
        reason: reason.into(),
    }
}

pub fn audit_folders_with_progress(
    target_folders: &[PathBuf],
    assets_root: &Path,
    max_concurrent: usize,
    ap_cache: &ApArchiveCache,
    progress: Option<Arc<dyn Fn(usize, usize) + Send + Sync>>,
    deep: bool,
) -> (AuditReport, FullAssetGraph) {
    let cache = crate::app::settings::ap_index_cache_file().with_file_name("auditor-v2");
    audit(
        target_folders,
        assets_root,
        max_concurrent,
        ap_cache,
        progress,
        deep,
        &cache,
    )
}

fn audit(
    target_folders: &[PathBuf],
    assets_root: &Path,
    max_concurrent: usize,
    ap_cache: &ApArchiveCache,
    progress: Option<Arc<dyn Fn(usize, usize) + Send + Sync>>,
    deep: bool,
    cache: &Path,
) -> (AuditReport, FullAssetGraph) {
    use AssetResourceKind::*;
    use std::hash::{Hash, Hasher};
    use std::time::Instant;
    let start = Instant::now();
    let mut stats = performance::Performance::default();
    let counters = performance::Counters::default();
    let mut inventory = index::Inventory::default();
    let dir_cache = DirCache::new(assets_root);
    for provider in &dir_cache.providers {
        let mut h = std::hash::DefaultHasher::new();
        provider.hash(&mut h);
        inventory.providers ^= h.finish();
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(max_concurrent.max(1))
        .build()
        .unwrap();
    let selected: Vec<_> = target_folders.iter().map(|p| path_lower_key(p)).collect();
    let inside = |p: &Path| selected.iter().any(|d| p.starts_with(d));
    let roots = if deep {
        vec![assets_root.to_owned()]
    } else {
        let mut roots: Vec<_> = target_folders
            .iter()
            .map(|p| product_root_for(p, assets_root))
            .collect();
        roots.sort();
        roots.dedup();
        let copy = roots.clone();
        roots.retain(|p| !copy.iter().any(|q| q != p && p.starts_with(q)));
        roots
    };
    let mut content_cache = FileContentCache::default();
    let mut products: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    let mut candidates = vec![];
    let mut files_on_disk = HashSet::new();
    let mut errors = vec![];
    let mut blueprints = vec![];
    let mut to_hash = vec![];
    let mut total = 0;
    for root in roots {
        for result in walkdir::WalkDir::new(root) {
            let entry = match result {
                Ok(e) => e,
                Err(e) => {
                    errors.push(status(
                        e.path().unwrap_or(assets_root),
                        Unchecked,
                        vec![],
                        &e.to_string(),
                    ));
                    continue;
                }
            };
            if !entry.file_type().is_file() {
                continue;
            }
            let p = entry.path();
            let e = ext(p);
            if e == "ap" && crate::common::archive::is_academy_marker(p) {
                continue;
            }
            if deep {
                inventory.observe(assets_root, p, e == "ap");
            }
            if deep && !index::supported(&e) && e != "ap" && e != "tgpcdx" {
                continue;
            }
            let key = path_lower_key(p);
            let local = inside(&key);
            if local && !deep && !index::supported(&e) && e != "ap" {
                to_hash.push(p.to_owned())
            }
            if local && matches!(e.as_str(), "bin" | "geopcdx" | "xsec" | "tgpcdx") {
                files_on_disk.insert(key);
                if e != "bin" {
                    candidates.push(p.to_owned())
                }
            }
            if e == "ap" || index::supported(&e) {
                let product = assets_root.join(
                    p.strip_prefix(assets_root)
                        .unwrap_or(p)
                        .parent()
                        .unwrap_or(Path::new(""))
                        .components()
                        .take(2)
                        .collect::<PathBuf>(),
                );
                products.entry(product).or_default().push(p.to_owned());
                total += 1;
            }
        }
    }
    stats.walk = start.elapsed();
    let graph_start = Instant::now();
    total += to_hash.len();
    let processed = AtomicUsize::new(0);
    let tick = || {
        let n = processed.fetch_add(1, AtomicOrdering::Relaxed) + 1;
        if let Some(cb) = &progress
            && (n == total || n.is_multiple_of(100))
        {
            cb(n, total)
        }
    };
    let mut nodes = indexmap::IndexSet::<PathBuf>::new();
    let mut outgoing_map = Edges::new();
    let mut incoming_map = Edges::new();
    let mut roots = HashSet::new();
    let mut indirect_models = HashSet::new();
    let mut broken_all = vec![];
    let mut scripts: HashMap<PathBuf, HashMap<String, PathBuf>> = HashMap::new();
    let mut failed = HashSet::new();
    let mut incomplete = !errors.is_empty();
    let mut script_consumers = HashSet::new();
    let disk = deep.then(|| {
        let _ = fs::create_dir_all(cache);
        cache
    });
    let ctx = index::Context {
        deep,
        inventory: &inventory,
        root: assets_root,
        dirs: &dir_cache,
        ap: ap_cache,
    };
    let mut products = products.into_iter();
    // Bound live shards independently of the size of the library.
    loop {
        let batch: Vec<_> = products.by_ref().take(max_concurrent.clamp(1, 4)).collect();
        if batch.is_empty() {
            break;
        }
        let reading = Instant::now();
        let loaded: Vec<_> = pool.install(|| {
            batch
                .into_par_iter()
                .map(|(product, paths)| {
                    let sources = index::load(&product, &paths, disk, &tick, &counters, Some(&ctx));
                    (product, sources)
                })
                .collect()
        });
        stats.index += reading.elapsed();
        for (product, sources) in loaded {
            let product_key = path_lower_key(&product);
            for source in sources {
                let p = source.path;
                let key = path_lower_key(&p);
                let local = inside(&key);
                if local
                    && let Some(hash) = source.hash
                    && let Ok(meta) = fs::metadata(&p)
                    && let Some(time) = modified_millis(&meta)
                {
                    content_cache.insert(&p, meta.len(), time, hash)
                }
                let e = ext(&p);
                let script = matches!(e.as_str(), "lua" | "out" | "outz");
                if let Some(profile) = source.profile {
                    if !profile.issues.is_empty()
                        && (local || profile.issues.iter().any(|i| !i.warning))
                    {
                        let mut issues = profile.issues;
                        issues.sort_by_key(|i| (i.warning, i.code != "empty_component"));
                        let kind = if issues[0].warning && profile.conflict.is_none() {
                            StructureWarning
                        } else {
                            Unchecked
                        };
                        let mut detail = issues
                            .iter()
                            .map(|issue| issue.guidance())
                            .collect::<Vec<_>>();
                        if let Some(conflict) = &profile.conflict {
                            detail.push(conflict.clone());
                        }
                        detail.push(crate::gettext!("Save the XML, close its tab and run the audit again. SERZ counts are recalculated automatically."));
                        errors.push(status(
                            &p,
                            kind,
                            vec![],
                            &format!("TSC|{}\n{}", issues[0].title(), detail.join("\n\n")),
                        ));
                    } else if let Some(conflict) = &profile.conflict {
                        // References were decoded successfully. Keep the graph usable.
                        errors.push(status(&p, Unchecked, vec![], conflict));
                    }
                    if profile.conflict.is_none() && local && !profile.class.is_empty() {
                        blueprints.push(status(&p, Blueprint, vec![], &profile.class));
                    }
                }
                if source.failed {
                    failed.insert(key.clone());
                    if !script {
                        incomplete = true
                    }
                    errors.push(status(
                        &p,
                        Unchecked,
                        vec![],
                        source.detail.as_deref().unwrap_or("Read or decode failed"),
                    ));
                }
                if script {
                    scripts.entry(product_key.clone()).or_default();
                    for token in source.tokens {
                        let mut parts = token.split('\\').filter(|s| !s.is_empty());
                        let (scope, stem) = match (parts.next(), parts.next(), parts.next()) {
                            (Some(provider), Some(pack), Some(_))
                                if dir_cache.has_provider(provider) && pack != ".." =>
                            {
                                (
                                    path_lower_key(&assets_root.join(provider).join(pack)),
                                    Path::new(&token)
                                        .file_stem()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                        .into_owned(),
                                )
                            }
                            _ if token.contains('\\') => continue,
                            _ => (product_key.clone(), token),
                        };
                        scripts
                            .entry(scope)
                            .or_default()
                            .entry(stem)
                            .or_insert_with(|| p.clone());
                    }
                    continue;
                }
                let Some(edges) = source.edges else { continue };
                let id = nodes.insert_full(key).0;
                if e == "bin" {
                    roots.insert(id);
                } else if !local && matches!(e.as_str(), "geopcdx" | "xsec") {
                    indirect_models.insert(p.clone());
                }
                if edges.script {
                    script_consumers.insert(product_key.clone());
                }
                if local {
                    let mut seen = HashMap::new();
                    for (kind, path) in edges.missing {
                        record_broken_ref(kind, path, &p, &mut broken_all, &mut seen);
                    }
                }
                for target in edges.targets {
                    let keep = local || inside(&target);
                    let tid = nodes.insert_full(target).0;
                    if keep {
                        incoming_map.entry(tid).or_default().insert(id);
                    }
                    outgoing_map.entry(id).or_default().insert(tid);
                }
            }
        }
    }
    drop(inventory.products);
    drop(dir_cache);

    let hash_start = Instant::now();
    let hashes: Vec<_> = pool.install(|| {
        to_hash
            .par_iter()
            .filter_map(|p| {
                tick();
                let meta = fs::metadata(p).ok()?;
                Some((p, meta.len(), modified_millis(&meta)?, sha256_file(p).ok()?))
            })
            .collect()
    });
    for (p, size, time, hash) in hashes {
        content_cache.insert(p, size, time, hash)
    }
    stats.hash = hash_start.elapsed();
    // Регистронезависимая дедупликация битых ссылок
    let mut deduped: Vec<BrokenResourceRef> = Vec::with_capacity(broken_all.len());
    let mut seen: HashMap<(AssetResourceKind, PathBuf), usize> = HashMap::new();
    for mut b in broken_all {
        let key = (b.kind, path_lower_key(&b.expected_path));
        if let Some(&idx) = seen.get(&key) {
            deduped[idx].count += b.count;
            for p in b.all_parents {
                if !deduped[idx].all_parents.contains(&p) {
                    deduped[idx].all_parents.push(p);
                }
            }
            if deduped[idx].parent_file.as_os_str().is_empty() {
                deduped[idx].parent_file = deduped[idx]
                    .all_parents
                    .first()
                    .cloned()
                    .unwrap_or_default();
            }
        } else {
            seen.insert(key, deduped.len());
            if b.all_parents.is_empty() {
                b.all_parents = vec![b.parent_file.clone()];
            }
            if b.parent_file.as_os_str().is_empty() {
                b.parent_file = b.all_parents.first().cloned().unwrap_or_default();
            }
            deduped.push(b);
        }
    }

    let visited = reach(roots, &outgoing_map);
    let mut external = HashSet::new();
    let base = path_lower_key(assets_root);
    let product_of = |p: &Path| -> PathBuf {
        p.strip_prefix(&base)
            .unwrap_or(p)
            .components()
            .take(2)
            .collect()
    };
    for (p, targets) in &outgoing_map {
        if !visited.contains(p) {
            continue;
        }
        let product = product_of(&nodes[*p]);
        for t in targets {
            if product_of(&nodes[*t]) != product {
                external.insert(*t);
            }
        }
    }
    let external = reach(external, &outgoing_map);
    let mut dynamic = HashSet::new();
    let mut evidence = HashMap::new();
    let mut uncertain = HashSet::new();
    // A runtime-switched mesh outside the selection can own a texture inside it.
    for p in candidates.iter().chain(indirect_models.iter()) {
        let key = path_lower_key(p);
        let id = nodes.insert_full(key.clone()).0;
        if visited.contains(&id) {
            continue;
        }
        let product = assets_root.join(
            p.strip_prefix(assets_root)
                .unwrap_or(p)
                .components()
                .take(2)
                .collect::<PathBuf>(),
        );
        let rel = p.strip_prefix(&product).unwrap_or(p).to_string_lossy();
        let scope = path_lower_key(&product);
        let tokens = scripts.get(&scope);
        let stem = key.file_stem().unwrap_or_default().to_string_lossy();
        let matched = tokens.and_then(|m| {
            stem.char_indices()
                .map(|(i, _)| i)
                .chain([stem.len()])
                .rev()
                .find_map(|i| m.get(&stem[..i]))
        });
        if let Some(script) = matched {
            evidence.insert(key.clone(), script.clone());
            let sid = nodes.insert_full(path_lower_key(script)).0;
            incoming_map.entry(id).or_default().insert(sid);
            outgoing_map.entry(sid).or_default().insert(id);
            dynamic.insert(id);
        } else if is_dynamic_runtime_asset(p)
            || ((!deep || inventory.archives.contains(&product_of(&key)))
                && ap_cache.lookup(&product, &rel))
        {
            dynamic.insert(id);
        } else if tokens.is_some() || script_consumers.contains(&scope) {
            uncertain.insert(id);
        }
    }
    drop(scripts);
    drop(indirect_models);
    drop(script_consumers);
    let dynamic = reach(dynamic, &outgoing_map);
    let uncertain = reach(uncertain, &outgoing_map);
    deduped.extend(errors);
    deduped.append(&mut blueprints);
    for p in candidates {
        let key = path_lower_key(&p);
        if failed.contains(&key) {
            continue;
        }
        let id = nodes.get_index_of(&key).unwrap();
        let (kind, reason) = if external.contains(&id) {
            (External, "Referenced from another product")
        } else if visited.contains(&id) {
            (Used, "Reachable from a blueprint")
        } else if dynamic.contains(&id) {
            (
                Dynamic,
                if evidence.contains_key(&key) {
                    "Script string or prefix"
                } else {
                    "Runtime family, archive override or dynamic dependency"
                },
            )
        } else if incomplete {
            (Possible, "Incomplete index: see analysis errors")
        } else if uncertain.contains(&id) {
            (Possible, "Script in product; runtime use unresolved")
        } else if !deep {
            (Possible, "Quick scan: external references unchecked")
        } else {
            (Unused, "No reference found in indexed Assets")
        };
        let parents = if let Some(script) = evidence.remove(&key) {
            vec![script]
        } else {
            incoming_map
                .get(&id)
                .map(|s| s.iter().map(|&i| nodes[i].clone()).collect())
                .unwrap_or_default()
        };
        deduped.push(status(&p, kind, parents, reason));
    }
    outgoing_map
        .retain(|p, targets| inside(&nodes[*p]) || targets.iter().any(|t| inside(&nodes[*t])));
    drop(visited);
    drop(external);
    drop(uncertain);
    drop(dynamic);
    let mut missing_files: HashSet<PathBuf> = HashSet::new();
    let mut dead_files: HashSet<PathBuf> = HashSet::new();
    for b in &deduped {
        if b.kind == AssetResourceKind::Unused {
            dead_files.insert(path_lower_key(&b.expected_path));
        } else if b.kind.missing() {
            missing_files.insert(path_lower_key(&b.expected_path));
        }
    }

    let outgoing_map = Arc::new(outgoing_map);
    let nodes = Arc::new(nodes);
    let full_graph = FullAssetGraph {
        paths: nodes.clone(),
        files_on_disk,
        forward_edges: outgoing_map.clone(),
        missing_files,
        dead_files,
        content_cache: Arc::new(content_cache),
    };

    ap_cache.flush_deferred();
    stats.graph = graph_start
        .elapsed()
        .saturating_sub(stats.index + stats.hash);
    stats.finish(counters, start);
    (
        AuditReport {
            stats,
            broken_references: deduped,
            dependency_graph: DependencyGraph {
                paths: nodes,
                outgoing: outgoing_map,
                incoming: incoming_map,
            },
        },
        full_graph,
    )
}

pub fn filter_items(items: &[BrokenResourceRef], filter: Option<AssetResourceKind>) -> Vec<usize> {
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            filter.map_or(item.kind != AssetResourceKind::Blueprint, |kind| {
                item.kind == kind || kind == AssetResourceKind::Missing && item.kind.missing()
            })
        })
        .map(|(i, _)| i)
        .collect()
}

fn cmp_path_ignore_ascii_case(a: &Path, b: &Path) -> Ordering {
    let a = a.to_string_lossy();
    let b = b.to_string_lossy();
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

pub fn sort_items(items: &[BrokenResourceRef], indices: &mut [usize], col: usize, asc: bool) {
    indices.sort_by(|&i, &j| {
        let (a, b) = (&items[i], &items[j]);
        let cmp = match col {
            0 => (a.kind as usize).cmp(&(b.kind as usize)),
            1 if a.kind == AssetResourceKind::Blueprint
                && b.kind == AssetResourceKind::Blueprint =>
            {
                a.reason
                    .cmp(&b.reason)
                    .then_with(|| a.parent_file.cmp(&b.parent_file))
            }
            1 => cmp_path_ignore_ascii_case(&a.expected_path, &b.expected_path),
            _ => cmp_path_ignore_ascii_case(&a.parent_file, &b.parent_file),
        };
        if asc { cmp } else { cmp.reverse() }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn unused_geometry_and_xsec_are_reported_as_dead() {
        let dir = tempdir().unwrap();
        let assets = dir.path().join("Assets");
        let product = assets.join("Kuju").join("RailSimulator");
        let scenery = product.join("Scenery");
        fs::create_dir_all(&scenery).unwrap();
        fs::write(product.join("root.bin"), b"<cBlueprintLoader />").unwrap();
        let geo = scenery.join("orphan.GeoPcDx");
        fs::write(&geo, b"<cHcGeometry />").unwrap();
        let xsec = scenery.join("orphan.xsec");
        fs::write(&xsec, b"<cHcCrossSection />").unwrap();

        let (report, graph) = audit(
            std::slice::from_ref(&product),
            &assets,
            1,
            &ApArchiveCache::new(),
            None,
            true,
            &dir.path().join("cache"),
        );

        let unused: HashSet<&Path> = report
            .broken_references
            .iter()
            .filter(|r| r.kind == AssetResourceKind::Unused)
            .map(|r| r.expected_path.as_path())
            .collect();
        assert!(
            unused.contains(geo.as_path()),
            "unused GeoPcDx was not reported: {:?}",
            report.broken_references
        );
        assert!(
            unused.contains(xsec.as_path()),
            "unused XSec was not reported: {:?}",
            report.broken_references
        );
        assert!(graph.dead_files.contains(&path_lower_key(&geo)));
        assert!(graph.dead_files.contains(&path_lower_key(&xsec)));
    }

    #[test]
    fn audit_collects_content_cache_for_all_files() {
        let dir = tempdir().unwrap();
        let assets = dir.path().join("Assets");
        let product = assets.join("Kuju").join("RailSimulator");
        fs::create_dir_all(&product).unwrap();
        let geo = product.join("mesh.GeoPcDx");
        let geo_content = b"<cHcGeometry />";
        fs::write(&geo, geo_content).unwrap();
        // Файл, который аудитор не разбирает как зависимость, но тоже должен
        // попасть в кэш для поиска дублей.
        let texture = product.join("body.TgPcDx");
        let texture_content = b"SERZ\0\0\x01\0texture";
        fs::write(&texture, texture_content).unwrap();
        let plain = product.join("readme.txt");
        let plain_content = b"some text";
        fs::write(&plain, plain_content).unwrap();

        let (_report, graph) = audit(
            std::slice::from_ref(&product),
            &assets,
            1,
            &ApArchiveCache::new(),
            None,
            false,
            &dir.path().join("cache"),
        );

        for (path, content) in [
            (&geo, geo_content.as_slice()),
            (&texture, texture_content.as_slice()),
            (&plain, plain_content.as_slice()),
        ] {
            let metadata = fs::metadata(path).unwrap();
            let modified = modified_millis(&metadata).unwrap();
            let expected = sha256_hex(content);
            assert_eq!(
                graph.content_cache.lookup(path, metadata.len(), modified),
                Some(expected.as_str()),
                "missing cache entry for {}",
                path.display()
            );
        }
    }
}

#[cfg(test)]
#[path = "../tests/auditor.rs"]
mod parser_tests;

#[cfg(test)]
#[path = "audit_tests.rs"]
mod audit_tests;
