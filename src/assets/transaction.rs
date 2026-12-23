use std::fs;
use std::path::{Path, PathBuf};

use crate::assets::{scanner::create_temporary_work_directory, umlaut::StagedUmlautFile};
use crate::common::domain::RouteFile;
use crate::common::serz::{SerzNode, encode_to_vec};

#[derive(Default)]
pub(crate) struct FileTransaction {
    records: Vec<(PathBuf, Option<PathBuf>)>,
    committed: bool,
}

impl FileTransaction {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record(&mut self, original: PathBuf, backup: PathBuf) {
        self.record_route(original, Some(backup));
    }

    pub(crate) fn record_route(&mut self, original: PathBuf, backup: Option<PathBuf>) {
        self.records.push((original, backup));
    }

    pub(crate) fn commit(&mut self) {
        self.committed = true;
    }

    pub(crate) fn rollback(&mut self) -> Result<(), String> {
        if self.committed {
            return Ok(());
        }
        let mut errors = Vec::new();
        for (original, backup) in self.records.iter().rev() {
            let result = match backup {
                Some(path) => fs::rename(path, original),
                None => fs::remove_file(original),
            };
            if let Err(e) = result {
                errors.push(format!("{} ({backup:?}): {e}", original.display()));
            }
        }
        self.committed = true;
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join(", "))
        }
    }
}

impl Drop for FileTransaction {
    fn drop(&mut self) {
        if let Err(e) = self.rollback() {
            eprintln!("Rollback failed: {e}");
        }
    }
}

pub(crate) fn install_converted_asset(
    source_path: &Path,
    converted_path: &Path,
) -> Result<PathBuf, String> {
    let backup_path = next_backup_path(source_path)?;
    println!("[Backup] Backup created: {}", backup_path.display());
    fs::rename(source_path, &backup_path)
        .map_err(|error| format!("Failed to save backup {}: {error}", backup_path.display()))?;
    if let Err(error) = fs::rename(converted_path, source_path) {
        return match fs::rename(&backup_path, source_path) {
            Ok(()) => Err(format!(
                "Failed to write new file: {error}. Original restored."
            )),
            Err(restore_error) => Err(format!(
                "Failed to write new file: {error}. Failed to restore original {}: {restore_error}",
                backup_path.display()
            )),
        };
    }
    Ok(backup_path)
}

pub(crate) fn next_backup_path(source_path: &Path) -> Result<PathBuf, String> {
    let file_name = source_path
        .file_name()
        .ok_or_else(|| format!("Incorrect path to file: {}", source_path.display()))?;
    for index in 1_u64.. {
        let mut backup_name = file_name.to_os_string();
        backup_name.push(format!(".bak{index}"));
        let backup_path = source_path.with_file_name(backup_name);
        if !backup_path.exists() {
            return Ok(backup_path);
        }
    }
    Err(format!(
        "Failed to create backup name for {}",
        source_path.display()
    ))
}

pub fn stage_serz_xml(source: &Path, target: &Path, xml: &str) -> Result<StagedUmlautFile, String> {
    let parent = source
        .parent()
        .ok_or_else(|| format!("Incorrect path to asset: {}", source.display()))?;
    // Нативная сериализация XML -> BIN в памяти до создания временного каталога.
    let (node, preamble) = SerzNode::from_xml_str(xml)?;
    let bytes = encode_to_vec(&node, preamble.as_ref()).map_err(|error| {
        format!(
            "Failed to prepare changed file {}: {error}",
            source.display()
        )
    })?;
    let temp = create_temporary_work_directory(parent)?;
    let staged = temp.path().join("transliterated.bin");
    fs::write(&staged, bytes).map_err(|error| {
        format!(
            "Failed to prepare changed file {}: {error}",
            source.display()
        )
    })?;
    Ok(StagedUmlautFile {
        source: RouteFile::Path(source.to_path_buf()),
        target: target.to_path_buf(),
        staged,
        _temp: temp,
    })
}

pub fn stage_renamed_file(source: &Path, target: &Path) -> Result<StagedUmlautFile, String> {
    let parent = source
        .parent()
        .ok_or_else(|| format!("Incorrect asset path: {}", source.display()))?;
    let file_name = source
        .file_name()
        .ok_or_else(|| format!("Incorrect asset path: {}", source.display()))?;
    let temp = create_temporary_work_directory(parent)?;
    let staged = temp.path().join(file_name);
    fs::copy(source, &staged)
        .map_err(|error| format!("Failed to prepare renaming {}: {error}", source.display()))?;
    Ok(StagedUmlautFile {
        source: RouteFile::Path(source.to_path_buf()),
        target: target.to_path_buf(),
        staged,
        _temp: temp,
    })
}

pub fn install_staged_file(staged: &StagedUmlautFile) -> Result<(), String> {
    match &staged.source {
        RouteFile::Path(_) => fs::rename(&staged.staged, &staged.target)
            .map_err(|error| format!("Failed to install {}: {error}", staged.target.display())),
        RouteFile::Archive { .. } => {
            if let Some(parent) = staged.target.parent() {
                fs::create_dir_all(parent).map_err(|error| {
                    format!("Failed to create folder {}: {error}", parent.display())
                })?;
            }
            fs::copy(&staged.staged, &staged.target)
                .map(|_| ())
                .map_err(|error| format!("Failed to write {}: {error}", staged.target.display()))
        }
    }
}

pub fn install_route_file(
    route_path: &Path,
    source_file: &RouteFile,
    converted_path: &Path,
) -> Result<Option<PathBuf>, String> {
    let target = source_file.install_target(route_path);
    if let RouteFile::Path(original) = source_file
        && target == *original
    {
        return install_converted_asset(original, converted_path).map(Some);
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create folder {}: {error}", parent.display()))?;
    }
    // A loose override created after the scan must never be replaced with stale archive data.
    tempfile::NamedTempFile::new_in(target.parent().ok_or("Missing route folder")?)
        .and_then(|mut staged| {
            std::io::copy(&mut fs::File::open(converted_path)?, staged.as_file_mut())?;
            staged.persist_noclobber(&target).map_err(|e| e.error)
        })
        .map_err(|e| {
            format!(
                "Cannot install {}: {e}. Refresh the route scan.",
                target.display()
            )
        })?;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rollback_restores_original_and_removes_new_override() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.bin");
        let backup = dir.path().join("original.bak");
        let loose = dir.path().join("override.bin");
        fs::write(&original, b"new").unwrap();
        fs::write(&backup, b"old").unwrap();
        fs::write(&loose, b"new").unwrap();
        let mut tx = FileTransaction::new();
        tx.record(original.clone(), backup);
        tx.record_route(loose.clone(), None);
        tx.rollback().unwrap();
        assert_eq!(fs::read(original).unwrap(), b"old");
        assert!(!loose.exists());
    }
    #[test]
    fn rollback_reports_missing_backup_without_removing_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("tile.bin");
        fs::write(&target, b"keep").unwrap();
        let mut tx = FileTransaction::new();
        tx.record(target.clone(), dir.path().join("missing"));
        assert!(tx.rollback().is_err());
        assert_eq!(fs::read(target).unwrap(), b"keep");
    }
}
