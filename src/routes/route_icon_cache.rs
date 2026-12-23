use crate::{RouteItem, common::domain::Route};
use slint::{Model, ModelNotify, ModelRc, ModelTracker, SharedString};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::UNIX_EPOCH;

type LoadRequest = (u64, PathBuf);
static CACHE_GENERATION: AtomicU64 = AtomicU64::new(0);
static ICON_LOAD_TX: OnceLock<mpsc::Sender<LoadRequest>> = OnceLock::new();
thread_local! {
    static ROUTE_ICON_CACHE: RefCell<HashMap<PathBuf, slint::Image>> = RefCell::new(HashMap::new());
    static IN_FLIGHT_ICONS: RefCell<HashSet<PathBuf>> = RefCell::new(HashSet::new());
}

/// Инициализирует каналы и запускает фоновый поток чтения иконок.
pub(crate) fn init() {
    if ICON_LOAD_TX.get().is_some() {
        return;
    }
    let (icon_load_tx, icon_load_rx) = mpsc::channel::<LoadRequest>();
    if ICON_LOAD_TX.set(icon_load_tx).is_err() {
        return;
    }

    thread::spawn(move || {
        let cache_dir = crate::app::settings::route_thumbnails_dir();
        while let Ok((generation, path)) = icon_load_rx.recv() {
            if generation != CACHE_GENERATION.load(Ordering::Relaxed) {
                continue;
            }
            let pixels = cached_thumbnail(&path, &cache_dir);
            if generation != CACHE_GENERATION.load(Ordering::Relaxed) {
                continue;
            }
            let _ = slint::invoke_from_event_loop(move || {
                if generation != CACHE_GENERATION.load(Ordering::Relaxed) {
                    return;
                }
                IN_FLIGHT_ICONS.with(|set| set.borrow_mut().remove(&path));
                let image = pixels
                    .map(|buffer| slint::Image::from_rgba8(buffer))
                    .unwrap_or_default();
                ROUTE_ICON_CACHE.with(|cache| cache.borrow_mut().insert(path.clone(), image));
                if let Some(ui) = crate::UI_WEAK.get().and_then(|weak| weak.upgrade()) {
                    let model = ui.get_route_items();
                    if let Some(routes) = model.as_any().downcast_ref::<RouteModel>() {
                        for (row, (_, icon)) in routes.rows.iter().enumerate() {
                            if icon.as_ref() == Some(&path) {
                                routes.notify.row_changed(row);
                            }
                        }
                    }
                }
            });
        }
    });
}

pub(crate) fn clear_route_icon_cache() {
    CACHE_GENERATION.fetch_add(1, Ordering::Relaxed);
    ROUTE_ICON_CACHE.with(|cache| cache.borrow_mut().clear());
    IN_FLIGHT_ICONS.with(|set| set.borrow_mut().clear());
}

fn icon_for_row(path: &Path) -> slint::Image {
    if let Some(image) = ROUTE_ICON_CACHE.with(|cache| cache.borrow().get(path).cloned()) {
        return image;
    }
    request_route_icon_load(path);
    slint::Image::default()
}

fn request_route_icon_load(icon_path: &Path) {
    let already_handled = IN_FLIGHT_ICONS.with(|set| set.borrow().contains(icon_path));
    if already_handled {
        return;
    }
    let Some(tx) = ICON_LOAD_TX.get() else {
        return;
    };
    let generation = CACHE_GENERATION.load(Ordering::Relaxed);
    let owned = icon_path.to_path_buf();
    if tx.send((generation, owned.clone())).is_ok() {
        IN_FLIGHT_ICONS.with(|set| set.borrow_mut().insert(owned));
    }
}

// Slint asks for data only for visible rows and the selected route preview.
struct RouteModel {
    rows: Vec<(SharedString, Option<PathBuf>)>,
    notify: ModelNotify,
}

impl Model for RouteModel {
    type Data = RouteItem;
    fn row_count(&self) -> usize {
        self.rows.len()
    }
    fn row_data(&self, index: usize) -> Option<RouteItem> {
        let (name, path) = self.rows.get(index)?;
        Some(RouteItem {
            name: name.clone(),
            icon_source: path.as_deref().map(icon_for_row).unwrap_or_default(),
        })
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub(crate) fn route_model(routes: &[&Route], thumbnails: bool) -> ModelRc<RouteItem> {
    let rows = routes
        .iter()
        .map(|r| {
            let icon = if thumbnails {
                r.icon_path.clone()
            } else {
                None
            };
            (r.name.as_str().into(), icon)
        })
        .collect();
    ModelRc::new(RouteModel {
        rows,
        notify: ModelNotify::default(),
    })
}

type Pixels = slint::SharedPixelBuffer<slint::Rgba8Pixel>;
const MAX_WIDTH: u32 = 320;
const MAX_HEIGHT: u32 = 160;

// One replaceable entry per source path. Bump the magic when the layout
// or thumbnail sizing policy changes.
const MAGIC: &[u8; 4] = b"RTH1";

fn source_stamp(path: &Path) -> Option<[u8; 24]> {
    let meta = fs::metadata(path).ok()?;
    let time = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    let mut stamp = [0; 24];
    stamp[..8].copy_from_slice(&meta.len().to_le_bytes());
    stamp[8..].copy_from_slice(&time.as_nanos().to_le_bytes());
    Some(stamp)
}

fn cache_path(dir: &Path, path: &Path) -> PathBuf {
    let key = crate::common::hash::sha256_hex(path.as_os_str().as_encoded_bytes());
    dir.join(format!("{key}.rgba"))
}

fn read_thumbnail(file: &Path, stamp: &[u8; 24]) -> Option<Pixels> {
    let mut input = fs::File::open(file).ok()?;
    let mut header = [0u8; 40];
    input.read_exact(&mut header).ok()?;
    if &header[..4] != MAGIC || &header[4..28] != stamp {
        return None;
    }
    let width = u32::from_le_bytes(header[28..32].try_into().ok()?);
    let height = u32::from_le_bytes(header[32..36].try_into().ok()?);
    if !(1..=MAX_WIDTH).contains(&width) || !(1..=MAX_HEIGHT).contains(&height) {
        return None;
    }
    let mut pixels = Pixels::new(width, height);
    input.read_exact(pixels.make_mut_bytes()).ok()?;
    let mut crc = crc32fast::Hasher::new();
    crc.update(&header[..36]);
    crc.update(pixels.as_bytes());
    (crc.finalize().to_le_bytes() == header[36..]).then_some(pixels)
}

fn write_thumbnail(file: &Path, stamp: &[u8; 24], pixels: &Pixels) -> io::Result<()> {
    let dir = file.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    let mut header = [0u8; 40];
    header[..4].copy_from_slice(MAGIC);
    header[4..28].copy_from_slice(stamp);
    header[28..32].copy_from_slice(&pixels.width().to_le_bytes());
    header[32..36].copy_from_slice(&pixels.height().to_le_bytes());
    let mut crc = crc32fast::Hasher::new();
    crc.update(&header[..36]);
    crc.update(pixels.as_bytes());
    header[36..].copy_from_slice(&crc.finalize().to_le_bytes());
    tmp.write_all(&header)?;
    tmp.write_all(pixels.as_bytes())?;
    tmp.persist(file)?;
    Ok(())
}

fn cached_thumbnail(path: &Path, dir: &Path) -> Option<Pixels> {
    let Some(stamp) = source_stamp(path) else {
        return load_thumbnail(path);
    };
    let file = cache_path(dir, path);
    if let Some(pixels) = read_thumbnail(&file, &stamp) {
        return Some(pixels);
    }
    let pixels = load_thumbnail(path)?;
    // A changed source or an unwritable cache must not break the preview.
    if source_stamp(path) == Some(stamp) {
        let _ = write_thumbnail(&file, &stamp, &pixels);
    }
    Some(pixels)
}

fn load_thumbnail(path: &Path) -> Option<Pixels> {
    let reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let image = reader.decode().ok()?;
    // The largest preview is 160 x 80 logical pixels. Allow for 200% scaling.
    let image = if image.width() > MAX_WIDTH || image.height() > MAX_HEIGHT {
        image.thumbnail(MAX_WIDTH, MAX_HEIGHT)
    } else {
        image
    }
    .into_rgba8();
    Some(slint::SharedPixelBuffer::clone_from_slice(
        image.as_raw(),
        image.width(),
        image.height(),
    ))
}

#[cfg(test)]
pub(crate) fn pending_icons() -> usize {
    IN_FLIGHT_ICONS.with(|set| set.borrow().len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_fits_preview_and_handles_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.png");
        image::RgbaImage::new(800, 600).save(&path).unwrap();
        let thumbnail = load_thumbnail(&path).unwrap();
        assert_eq!((thumbnail.width(), thumbnail.height()), (213, 160));
        std::fs::write(&path, b"invalid").unwrap();
        assert!(load_thumbnail(&path).is_none());
    }

    #[test]
    fn disk_cache_reuses_pixels_and_rebuilds_invalid_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.png");
        let cache = dir.path().join("thumbnails");
        let file = cache_path(&cache, &path);
        image::RgbaImage::new(8, 8).save(&path).unwrap();
        let first = cached_thumbnail(&path, &cache).unwrap();
        let stamp = source_stamp(&path).unwrap();
        assert_eq!(
            read_thumbnail(&file, &stamp).unwrap().as_bytes(),
            first.as_bytes()
        );
        // A distinct valid buffer proves that the disk hit bypasses the decoder.
        let mut marker = first.clone();
        marker.make_mut_bytes()[0] = 123;
        write_thumbnail(&file, &stamp, &marker).unwrap();
        assert_eq!(cached_thumbnail(&path, &cache).unwrap().as_bytes()[0], 123);
        let mut broken = fs::read(&file).unwrap();
        broken[40] ^= 1;
        fs::write(&file, broken).unwrap();
        assert_eq!(
            cached_thumbnail(&path, &cache).unwrap().as_bytes(),
            first.as_bytes()
        );
        assert!(read_thumbnail(&file, &stamp).is_some());
        fs::write(&file, b"partial").unwrap();
        assert!(cached_thumbnail(&path, &cache).is_some());
        image::RgbaImage::new(111, 32).save(&path).unwrap();
        assert_eq!(cached_thumbnail(&path, &cache).unwrap().width(), 111);
        assert!(read_thumbnail(&file, &stamp).is_none());
        assert!(cached_thumbnail(&path, &path).is_some());
        fs::remove_file(&path).unwrap();
        assert!(cached_thumbnail(&path, &cache).is_none());
    }

    #[test]
    #[ignore = "requires a configured RailWorks installation"]
    fn profile_thumbnail_cache() {
        let app = crate::app::CheckerApp::default();
        let data = crate::routes::scan_routes_with_cache(
            &app.clean_rw_path(),
            &app.ignored_route_ids,
            true,
            4,
            None,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let icons: Vec<_> = data
            .result
            .routes
            .iter()
            .filter_map(|r| r.icon_path.as_deref())
            .take(13)
            .collect();
        assert!(!icons.is_empty());
        for pass in ["cold", "warm"] {
            let start = std::time::Instant::now();
            let hits = icons
                .iter()
                .filter_map(|path| cached_thumbnail(path, dir.path()))
                .count();
            eprintln!("{pass}: {hits} thumbnails {:?}", start.elapsed());
            assert_eq!(hits, icons.len());
            for path in &icons {
                assert!(
                    read_thumbnail(&cache_path(dir.path(), path), &source_stamp(path).unwrap())
                        .is_some()
                );
            }
        }
        let bytes: u64 = fs::read_dir(dir.path())
            .unwrap()
            .map(|f| f.unwrap().metadata().unwrap().len())
            .sum();
        eprintln!("disk bytes: {bytes}");
    }
}
