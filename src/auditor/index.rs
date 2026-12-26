use super::*;
use performance::{Counters, add};
use std::hash::{Hash, Hasher};
use std::time::Instant;

#[derive(Default)]
pub(super) struct Inventory {
    pub products: HashMap<PathBuf, u64>,
    pub archives: HashSet<PathBuf>,
    pub providers: u64,
}
impl Inventory {
    pub fn observe(&mut self, root: &Path, path: &Path, archive: bool) {
        let mut hash = std::hash::DefaultHasher::new();
        path.hash(&mut hash);
        if archive {
            let meta = fs::metadata(path).ok();
            meta.as_ref().map(|m| m.len()).hash(&mut hash);
            meta.and_then(|m| m.modified().ok()).hash(&mut hash);
        }
        let Some(pack) = scope(root, path) else {
            return;
        };
        if archive {
            self.archives.insert(pack.clone());
        }
        *self.products.entry(pack).or_default() ^= hash.finish();
    }
}
fn scope(root: &Path, path: &Path) -> Option<PathBuf> {
    let rel = path.strip_prefix(root).ok()?;
    Some(PathBuf::from(
        rel.components()
            .take(2)
            .collect::<PathBuf>()
            .to_string_lossy()
            .to_lowercase(),
    ))
}

#[derive(Default, Serialize, Deserialize)]
struct Shard {
    entries: Entries,
    providers: u64,
    watch: HashMap<PathBuf, u64>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Edges {
    pub targets: Vec<PathBuf>,
    pub missing: Vec<(AssetResourceKind, PathBuf)>,
    pub script: bool,
}
pub(super) struct Context<'a> {
    pub deep: bool,
    pub inventory: &'a Inventory,
    pub root: &'a Path,
    pub ap: &'a ApArchiveCache,
    pub dirs: &'a DirCache,
}

use std::io::{Read, Seek, Write};
type Entries = HashMap<PathBuf, Entry>;
const PROFILES: &str = "blueprints-v8.bin";
// Earlier indexes skipped unnamed SERZ texture entries.
const INDEX: &str = "index-v2.bin";
fn save<W: Write + Seek>(w: W, entries: &Shard) -> std::io::Result<W> {
    let mut zip = zip::ZipWriter::new(w);
    zip.start_file(
        INDEX,
        zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .large_file(true),
    )?;
    let mut writer = std::io::BufWriter::new(&mut zip);
    bincode::serde::encode_into_std_write(entries, &mut writer, bincode::config::standard())
        .map_err(std::io::Error::other)?;
    writer.flush()?;
    drop(writer);
    // Keep v2 references readable. Old shards only need a fresh scan
    // of loose BINs and archives containing them.
    zip.start_file(
        PROFILES,
        zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .large_file(true),
    )?;
    let profiles: Vec<_> = entries
        .entries
        .iter()
        .flat_map(|(path, e)| {
            e.2.iter()
                .enumerate()
                .filter_map(move |(i, s)| s.profile.as_ref().map(|p| (path, i, p)))
        })
        .collect();
    let mut writer = std::io::BufWriter::new(&mut zip);
    bincode::serde::encode_into_std_write(profiles, &mut writer, bincode::config::standard())
        .map_err(std::io::Error::other)?;
    writer.flush()?;
    drop(writer);
    Ok(zip.finish()?)
}
// Legacy JSON caches only contain raw references. Never change the old cache.
fn legacy(path: &Path) -> Option<Shard> {
    let dir = path.parent()?;
    if dir.file_name()? != "auditor-v2" {
        return None;
    }
    let old = dir.with_file_name("auditor-v1").join(path.file_name()?);
    let mut zip = zip::ZipArchive::new(fs::File::open(old).ok()?).ok()?;
    let reader = std::io::BufReader::new(zip.by_name("index.json").ok()?);
    Some(Shard {
        entries: serde_json::from_reader(reader).ok()?,
        ..Default::default()
    })
}
fn restore(path: &Path) -> Option<Shard> {
    let mut zip = zip::ZipArchive::new(fs::File::open(path).ok()?).ok()?;
    let mut reader = std::io::BufReader::new(zip.by_name(INDEX).ok()?);
    let mut shard: Shard = bincode::serde::decode_from_std_read(
        &mut reader,
        bincode::config::standard().with_limit::<1073741824>(),
    )
    .ok()?;
    // Consume EOF so the ZIP reader also verifies the CRC.
    if reader.read(&mut [0]).ok()? != 0 {
        return None;
    }
    drop(reader);
    // Older profiles never checked the declared SERZ child counts.
    if let Ok(file) = zip.by_name(PROFILES) {
        let mut reader = std::io::BufReader::new(file);
        let profiles: Vec<(PathBuf, usize, Box<crate::common::serz::blueprint::Profile>)> =
            bincode::serde::decode_from_std_read(
                &mut reader,
                bincode::config::standard().with_limit::<1073741824>(),
            )
            .ok()?;
        if reader.read(&mut [0]).ok()? != 0 {
            return None;
        }
        for (path, i, profile) in profiles {
            shard.entries.get_mut(&path)?.2.get_mut(i)?.profile = Some(profile);
        }
    }
    Some(shard)
}
#[derive(Serialize, Deserialize, Default)]
pub(super) struct Source {
    pub path: PathBuf,
    pub refs: Vec<(AssetResourceKind, String)>,
    #[serde(default)]
    pub tokens: Vec<String>,
    pub failed: bool,
    #[serde(skip)]
    pub detail: Option<String>,
    #[serde(skip)]
    pub profile: Option<Box<crate::common::serz::blueprint::Profile>>,
    #[serde(default)]
    pub edges: Option<Edges>,
    #[serde(skip)]
    pub hash: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Entry(u64, u64, Vec<Source>);

pub(super) fn ext(p: &Path) -> String {
    p.extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
}
pub(super) fn supported(e: &str) -> bool {
    matches!(e, "bin" | "geopcdx" | "xsec" | "lua" | "out" | "outz")
}

fn script(bytes: &[u8], lua: bool) -> Vec<String> {
    static TOKENS: OnceLock<Regex> = OnceLock::new();
    let re = TOKENS.get_or_init(|| Regex::new(r#"[\p{L}\d_./\\-]{3,}"#).unwrap());
    let text = String::from_utf8_lossy(bytes);
    let mut tokens = HashSet::new();
    for line in text.lines() {
        let line = if lua {
            line.split("--").next().unwrap_or("")
        } else {
            line
        };
        if lua && line.contains("ActivateNode") && !line.contains("SetTexture") {
            continue;
        }
        for m in re.find_iter(line) {
            let raw = m.as_str().replace('/', "\\").to_lowercase();
            let stem = Path::new(&raw)
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy();
            if stem.len() >= 3
                && !is_numeric_token(&stem)
                && (!lua || raw.contains('\\') || line[..m.start()].ends_with(['\'', '"']))
            {
                if raw.contains('\\') {
                    tokens.insert(raw.clone());
                }
                tokens.insert(stem.into_owned());
            }
        }
    }
    tokens.into_iter().collect()
}

fn parse(path: PathBuf, bytes: &[u8], product: &Path) -> Source {
    let e = ext(&path);
    let mut s = Source {
        path,
        ..Default::default()
    };
    if matches!(e.as_str(), "lua" | "out" | "outz") {
        s.tokens = script(bytes, e == "lua");
        s.failed = bytes.is_empty() || (e != "lua" && s.tokens.is_empty());
    } else {
        match references::parse_profiled(bytes, &e, product, &mut s.profile) {
            Ok(r) => s.refs = r,
            Err(e) => {
                s.failed = true;
                s.detail = Some(e)
            }
        }
    }
    s
}

fn read(path: &Path, product: &Path, hash: bool) -> Result<Vec<Source>, String> {
    let rel = path.strip_prefix(product).map_err(|e| e.to_string())?;
    if ext(path) != "ap" {
        let bytes = fs::read(path).map_err(|e| e.to_string())?;
        let mut source = parse(rel.into(), &bytes, product);
        if hash {
            source.hash = Some(sha256_hex(&bytes))
        }
        return Ok(vec![source]);
    }
    let mut zip = zip::ZipArchive::new(fs::File::open(path).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let mut out = vec![];
    let mut bytes = Vec::new();
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).map_err(|e| e.to_string())?;
        if f.is_dir() {
            continue;
        }
        let member = f.enclosed_name().ok_or("Archive path")?.to_path_buf();
        if !supported(&ext(&member)) {
            continue;
        }
        bytes.clear();
        let name = rel.parent().unwrap_or(Path::new("")).join(member);
        if let Err(e) = f.read_to_end(&mut bytes) {
            out.push(Source {
                path: name,
                detail: Some(e.to_string()),
                failed: true,
                ..Default::default()
            })
        } else {
            out.push(parse(name, &bytes, product))
        }
    }
    Ok(out)
}

// Per-product shards. Store unresolved references, so changes to targets never
// require invalidating unchanged source files. Rebuild reverse edges each run.
pub(super) fn load(
    product: &Path,
    paths: &[PathBuf],
    cache: Option<&Path>,
    tick: impl Fn() + Sync,
    stats: &Counters,
    ctx: Option<&Context>,
) -> Vec<Source> {
    let file = cache.map(|c| {
        c.join(format!(
            "{}.zip",
            sha256_hex(product.to_string_lossy().as_bytes())
        ))
    });
    let binary = file.as_deref().and_then(restore);
    let migrate = binary.is_none() && file.is_some();
    let mut shard = binary
        .or_else(|| {
            let mut old = legacy(file.as_deref()?)?;
            old.entries
                .retain(|path, _| !matches!(ext(path).as_str(), "geopcdx" | "xsec" | "ap"));
            Some(old)
        })
        .unwrap_or_default();
    let mut old = std::mem::take(&mut shard.entries);
    let invalidate = ctx.is_some_and(|c| {
        c.inventory.providers != shard.providers
            || shard.watch.iter().any(|(key, last)| {
                c.inventory.products.get(key).copied().unwrap_or_default() != *last
            })
    });
    if invalidate {
        shard.watch.clear();
    }

    let mut entries = HashMap::new();
    let mut changed = vec![];
    for p in paths {
        let rel = p.strip_prefix(product).unwrap_or(p);
        let meta = fs::metadata(p).ok();
        let stamp = meta.as_ref().and_then(|m| {
            m.modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_nanos()
                .try_into()
                .ok()
        });
        let len = meta.map(|m| m.len()).unwrap_or(0);
        if let Some(entry) = old.remove(rel)
            && stamp == Some(entry.0)
            && len == entry.1
            && !entry.2.iter().any(|s| {
                s.failed
                    || (s.profile.is_none()
                        && s.path
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("bin")))
            })
        {
            add(&stats.hits, entry.2.len());
            entries.insert(rel.to_owned(), entry);
            tick()
        } else {
            changed.push((p, rel, stamp, len))
        }
    }
    let mut dirty = migrate || invalidate || !changed.is_empty() || !old.is_empty();
    drop(old);
    let fresh: Vec<_> = changed
        .into_par_iter()
        .map(|(p, rel, stamp, len)| {
            let start = Instant::now();
            let sources = read(p, product, cache.is_none()).unwrap_or_else(|e| {
                vec![Source {
                    path: rel.into(),
                    detail: Some(e),
                    failed: true,
                    ..Default::default()
                }]
            });
            add(
                if ext(p) == "ap" {
                    &stats.archive_us
                } else {
                    &stats.loose_us
                },
                start.elapsed().as_micros() as usize,
            );
            add(&stats.parsed, sources.len());
            tick();
            (
                rel.to_owned(),
                Entry(stamp.unwrap_or(u64::MAX), len, sources),
            )
        })
        .collect();
    entries.extend(fresh);
    if let Some(ctx) = ctx {
        let start = Instant::now();
        shard.providers = ctx.inventory.providers;
        let mut memo = HashMap::new();
        for s in entries.values_mut().flat_map(|e| &mut e.2) {
            if s.refs.is_empty() {
                continue;
            }
            if !invalidate && s.edges.is_some() {
                add(&stats.graph_hits, 1);
                continue;
            }
            dirty = true;
            let parent = product.join(s.path.parent().unwrap_or(Path::new("")));
            let mut edges = Edges::default();
            for (kind, raw) in &s.refs {
                edges.script |= *kind == AssetResourceKind::Script;
                let key = (parent.clone(), *kind, raw.clone());
                let result = memo
                    .entry(key)
                    .and_modify(|_| add(&stats.memo_hits, 1))
                    .or_insert_with(|| {
                        let candidates =
                            candidate_paths(raw, &parent, product, ctx.root, *kind, Some(ctx.dirs));
                        for p in &candidates {
                            if let Some(pack) = scope(ctx.root, p) {
                                let stamp = ctx
                                    .inventory
                                    .products
                                    .get(&pack)
                                    .copied()
                                    .unwrap_or_default();
                                shard.watch.insert(pack, stamp);
                            }
                        }
                        resolve_candidates(candidates, *kind, ctx)
                    });
                edges.targets.extend(result.targets.iter().cloned());
                edges.missing.extend(result.missing.iter().cloned());
            }
            s.edges = Some(edges);
        }
        add(&stats.resolved_us, start.elapsed().as_micros() as usize);
    }
    shard.entries = entries;
    if dirty && let Some(ref file) = file {
        let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
        let write = || -> std::io::Result<()> {
            drop(save(fs::File::create(&tmp)?, &shard)?);
            fs::rename(&tmp, &file)
        };
        if let Err(e) = write() {
            add(&stats.failed_writes, 1);
            eprintln!("Auditor cache: {e}")
        }
    }
    if let Some(file) = file
        && let Ok(meta) = fs::metadata(file)
    {
        add(&stats.bytes, meta.len() as usize)
    }
    shard
        .entries
        .into_values()
        .flat_map(|e| e.2)
        .map(|mut s| {
            if ctx.is_some() {
                s.refs = Vec::new();
            }
            s.path = product.join(s.path);
            s
        })
        .collect()
}

#[test]
fn sample_index_size() {
    let entries: HashMap<PathBuf, Entry> = (0..10000)
        .map(|i| {
            let path = PathBuf::from(format!(r"RailVehicles\Class66\Engine\Engine_{i}.bin"));
            let refs = vec![
                (
                    AssetResourceKind::Geometry,
                    format!(r"Provider\Pack\RailVehicles\Class66\Engine\[00]body_{i}"),
                ),
                (
                    AssetResourceKind::Script,
                    r"Provider\Pack\RailVehicles\Class66\Scripts\Engine".into(),
                ),
                (
                    AssetResourceKind::ChildBlueprint,
                    r"Provider\Pack\RailVehicles\Class66\Lights\Lamp.bin".into(),
                ),
            ];
            (
                path.clone(),
                Entry(
                    1760000000000000000 + i * 172133,
                    12345 + i * 11,
                    vec![Source {
                        path,
                        refs,
                        ..Default::default()
                    }],
                ),
            )
        })
        .collect();
    let bytes = serde_json::to_vec(&entries).unwrap().len();
    println!("sample index 10000 entries: {bytes} bytes");
    let count = entries.len();
    let archive = save(
        std::io::Cursor::new(Vec::new()),
        &Shard {
            entries,
            ..Default::default()
        },
    )
    .unwrap()
    .into_inner();
    println!("compressed: {} bytes", archive.len());
    assert!(archive.len() < bytes);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("index.zip");
    fs::write(&file, archive).unwrap();
    assert_eq!(restore(&file).unwrap().entries.len(), count);
}

#[test]
#[ignore = "set AUDITOR_SAMPLE to a product directory or semicolon-separated products"]
fn measure_product_cache() {
    let dir = tempfile::tempdir().unwrap();
    for product in std::env::split_paths(&std::env::var_os("AUDITOR_SAMPLE").unwrap()) {
        let paths: Vec<_> = walkdir::WalkDir::new(&product)
            .into_iter()
            .map(Result::unwrap)
            .filter(|e| {
                e.file_type().is_file() && (supported(&ext(e.path())) || ext(e.path()) == "ap")
            })
            .map(|e| e.into_path())
            .collect();
        let cache = dir.path().join(product.file_name().unwrap());
        fs::create_dir_all(&cache).unwrap();
        let root = product.parent().unwrap().parent().unwrap();
        let mut inventory = Inventory::default();
        for p in &paths {
            inventory.observe(root, p, ext(p) == "ap");
        }
        for pass in 0..2 {
            let start = Instant::now();
            let counters = Counters::default();
            let dirs = DirCache::new(root);
            let ap = ApArchiveCache::for_audit();
            let ctx = Context {
                root,
                inventory: &inventory,
                ap: &ap,
                dirs: &dirs,
                deep: true,
            };
            let sources = load(&product, &paths, Some(&cache), || {}, &counters, Some(&ctx));
            let hits = counters.hits.into_inner();
            let rows = counters.graph_hits.into_inner();
            println!("Cache hits {hits}, reused graph rows {rows}");
            if pass == 1 {
                assert_eq!(hits, sources.len());
            }
            let size: u64 = fs::read_dir(&cache)
                .unwrap()
                .map(|e| e.unwrap().metadata().unwrap().len())
                .sum();
            let failures: Vec<_> = sources.iter().filter(|s| s.failed).collect();
            println!(
                "{product:?}: {} sources, {} failed, {} edges, {size} bytes, {:?}",
                sources.len(),
                failures.len(),
                sources
                    .iter()
                    .filter_map(|s| s.edges.as_ref())
                    .map(|e| e.targets.len())
                    .sum::<usize>(),
                start.elapsed()
            );
            for f in failures.iter().take(3) {
                println!("failed {:?}", f.path)
            }
        }
    }
}

#[test]
fn import_legacy_references() {
    let d = tempfile::tempdir().unwrap();
    let v1 = d.path().join("auditor-v1");
    fs::create_dir_all(&v1).unwrap();
    let mut zip = zip::ZipWriter::new(fs::File::create(v1.join("test.zip")).unwrap());
    zip.start_file("index.json", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(
        br#"{"root.bin":[1,2,[{"path":"root.bin","refs":[["Texture","body"]],"failed":false}]]}"#,
    )
    .unwrap();
    drop(zip.finish().unwrap());
    let shard = legacy(&d.path().join("auditor-v2/test.zip")).unwrap();
    assert_eq!(shard.entries[Path::new("root.bin")].2[0].refs[0].1, "body");
}

#[test]
fn profiles_without_count_validation_require_rescan() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profiles.zip");
    let mut shard = Shard::default();
    for (file, body) in [
        ("ok.bin", "<cSceneryBlueprint/>"),
        (
            "lamp.bin",
            r#"<cSceneryBlueprint xmlns:d="urn:d"><ContainerComponent><cEntityContainerBlueprint><Children d:type="cDeltaString">nonempty</Children></cEntityContainerBlueprint></ContainerComponent></cSceneryBlueprint>"#,
        ),
    ] {
        let source = parse(file.into(), body.as_bytes(), dir.path());
        shard.entries.insert(file.into(), Entry(1, 1, vec![source]));
    }
    let mut bytes = save(std::io::Cursor::new(Vec::new()), &shard)
        .unwrap()
        .into_inner();
    fs::write(&path, &bytes).unwrap();
    let current = restore(&path).unwrap();
    assert!(
        current.entries[Path::new("lamp.bin")].2[0]
            .profile
            .is_some()
    );
    // Simulate the old member name in both ZIP headers (payload unchanged).
    while let Some(pos) = bytes
        .windows(PROFILES.len())
        .position(|w| w == PROFILES.as_bytes())
    {
        bytes[pos..pos + PROFILES.len()].copy_from_slice(b"blueprints-v3.bin");
    }
    fs::write(&path, bytes).unwrap();
    let old = restore(&path).unwrap();
    assert!(old.entries[Path::new("ok.bin")].2[0].profile.is_none());
    assert!(old.entries[Path::new("lamp.bin")].2[0].profile.is_none());
}
