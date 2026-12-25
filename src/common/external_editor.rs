//! External editor (VS Code / system default) integration with two-way sync.

use std::ffi::OsString;
use std::fs;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::SystemTime;

use crate::assets::read_serz_xml;
use crate::common::serz::{
    SerzNode, SerzReader, compile_tracks_xml_to_bin, encode_tgpcdx_to_vec, encode_to_vec,
    tracks_bin_to_xml,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static ACTIVE_EDITORS: OnceLock<Mutex<Vec<JoinHandle<()>>>> = OnceLock::new();

fn active_editors() -> &'static Mutex<Vec<JoinHandle<()>>> {
    ACTIVE_EDITORS.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn wait_for_active_editors() {
    loop {
        let handles: Vec<JoinHandle<()>> = active_editors()
            .lock()
            .map(|mut list| std::mem::take(&mut *list))
            .unwrap_or_default();
        if handles.is_empty() {
            break;
        }
        for handle in handles {
            let _ = handle.join();
        }
    }
}

fn has_extension_ignore_ascii_case(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

pub(crate) fn uses_structured_serz_xml(path: &Path) -> bool {
    has_extension_ignore_ascii_case(path, "bin")
        || has_extension_ignore_ascii_case(path, "proxybin")
        || has_extension_ignore_ascii_case(path, "GeoPcDx")
        || has_extension_ignore_ascii_case(path, "TgPcDx")
        || has_extension_ignore_ascii_case(path, "XSec")
}

fn compile_xml_for_target(target_bin: &Path, xml: &str) -> Result<Vec<u8>, String> {
    if uses_structured_serz_xml(target_bin) {
        let bytes = compile_tracks_xml_to_bin(xml)?;
        if has_extension_ignore_ascii_case(target_bin, "TgPcDx") {
            let mut reader = SerzReader::new(&bytes);
            let root = reader.parse().map_err(|error| {
                crate::gettext!("Failed to check deserialized TgPcDx: {}", error)
            })?;
            encode_tgpcdx_to_vec(&root, reader.preamble.as_ref())
        } else {
            Ok(bytes)
        }
    } else {
        let (node, preamble) = SerzNode::from_xml_str(xml)?;
        encode_to_vec(&node, preamble.as_ref())
    }
}

pub fn open_and_sync_with_vscode(
    binary_asset_path: &Path,
    status_callback: impl Fn(Result<String, String>) + Send + Sync + 'static,
) -> Result<(), String> {
    let temp_xml_path = generate_temp_xml_path(binary_asset_path);
    // Разрешаем временный XML с проверкой mtime: перегенерируем, если .bin новее или .bin.xml отсутствует.
    let Some(initial_xml) = resolve_temp_xml(binary_asset_path, &temp_xml_path)? else {
        status_callback(Ok("Closed without saving".into()));
        return Ok(());
    };

    let binary_path = binary_asset_path.to_path_buf();
    let handle = thread::spawn(move || {
        let result = run_sync_loop(&binary_path, &temp_xml_path, &initial_xml, "ExternalEditor");
        status_callback(result);
    });
    if let Ok(mut list) = active_editors().lock() {
        list.retain(|h| !h.is_finished());
        list.push(handle);
    }
    Ok(())
}

pub fn run_headless(target: &Path) -> Result<(), String> {
    let temp_xml_path = generate_temp_xml_path(target);
    let Some(initial_xml) = resolve_temp_xml(target, &temp_xml_path)
        .inspect_err(|e| show_native_error(&crate::gettext!("Error"), e))?
    else {
        return Ok(());
    };
    run_sync_loop(target, &temp_xml_path, &initial_xml, "Headless").map(|_| ())
}

fn run_sync_loop(
    binary_path: &Path,
    xml_path: &Path,
    initial_xml: &str,
    log_tag: &str,
) -> Result<String, String> {
    loop {
        // Запуск редактора с блокирующим ожиданием закрытия окна/вкладки.
        match launch_editor(xml_path, true) {
            Ok(mut child) => {
                let _ = child.wait();
            }
            Err(e) => {
                let err = crate::gettext!("Failed to open editor: {}", e);
                show_native_error(&crate::gettext!("Launch error"), &err);
                return Err(err);
            }
        }

        if !xml_path.exists() {
            let msg = "File has been deleted. Sync cancelled.".to_string();
            println!("[{log_tag}] {msg}");
            return Ok(msg);
        }

        let final_xml = match fs::read_to_string(xml_path) {
            Ok(s) => s,
            Err(e) => {
                let err = crate::gettext!("Failed to read {}: {}", xml_path.display(), e);
                show_native_error(&crate::gettext!("Read error"), &err);
                return Err(err);
            }
        };

        if final_xml == initial_xml || final_xml.trim().is_empty() {
            let _ = fs::remove_file(xml_path);
            let msg = "Closed without saving".to_string();
            println!("[{log_tag}] {msg}");
            return Ok(msg);
        }

        match compile_edit(binary_path, &final_xml, Some(initial_xml)) {
            Ok((bytes, duplicates)) => {
                if !duplicates.is_empty() {
                    match ask_duplicate_ids(&duplicates) {
                        DuplicateChoice::Retry => continue,
                        DuplicateChoice::KeepXml => {
                            return Err(crate::gettext!(
                                "File saved as XML ({}), binary without changes.",
                                xml_path.display()
                            ));
                        }
                        DuplicateChoice::Apply => {}
                    }
                }
                let backup = create_backup_file(binary_path)?;
                if let Err(e) = write_binary_atomic(binary_path, &bytes) {
                    if let Some(backup_path) = backup
                        && !binary_path.exists()
                    {
                        let _ = fs::rename(&backup_path, binary_path);
                    }
                    let err = crate::gettext!("Error writing to binary: {}", e);
                    show_native_error(&crate::gettext!("Write error"), &err);
                    return Err(err);
                }
                let _ = fs::remove_file(xml_path);
                let msg = "Successfully imported to binary".to_string();
                println!("[{log_tag}] {msg}");
                return Ok(msg);
            }
            Err(err) => {
                if ask_retry_on_xml_error(&err) {
                    continue;
                }
                return Err(crate::gettext!(
                    "File saved as XML ({}), binary without changes.",
                    xml_path.display()
                ));
            }
        }
    }
}

#[cfg(test)]
fn compile_checked(path: &Path, xml: &str) -> Result<Vec<u8>, String> {
    compile_edit(path, xml, None).map(|(bytes, _)| bytes)
}

fn compile_edit(
    path: &Path,
    xml: &str,
    original: Option<&str>,
) -> Result<(Vec<u8>, Vec<u32>), String> {
    if xml.contains(crate::common::serz::INCOMPLETE) {
        return Err(incomplete_warning());
    }
    if has_extension_ignore_ascii_case(path, "bin") {
        let issues = crate::common::serz::structure::check_xml(xml)?;
        let errors = issues
            .iter()
            .filter(|i| !i.warning)
            .map(|i| i.guidance())
            .collect::<Vec<_>>();
        if !errors.is_empty() {
            return Err(errors.join("\n"));
        }
    }
    let bytes = compile_xml_for_target(path, xml)?;
    let verified = SerzReader::new(&bytes).parse().map_err(|error| {
        crate::gettext!(
            "Serialization error: generated binary is corrupted: {}",
            error
        )
    })?;
    let duplicates = check_links(&verified, original)?;
    drop(verified);
    if has_extension_ignore_ascii_case(path, "bin") {
        let mut inspector = crate::common::serz::blueprint::Inspector::default();
        SerzReader::new(&bytes).visit_fields(|event| inspector.observe_class(&event))?;
        if let Some(reason) = inspector.finish(false).conflict {
            return Err(crate::gettext!(
                "Cannot verify the object type ({}).",
                reason
            ));
        }
    }
    Ok((bytes, duplicates))
}

// Only report new ambiguities. Existing add-ons can reuse IDs or
// contain external references. Never change identity on the user's behalf.
fn check_links(tree: &SerzNode, original: Option<&str>) -> Result<Vec<u32>, String> {
    use std::collections::BTreeMap;
    #[derive(Default)]
    struct Links {
        ids: BTreeMap<u32, usize>,
        refs: BTreeMap<u32, usize>,
    }
    impl Links {
        fn collect(&mut self, node: &SerzNode) {
            match node {
                SerzNode::Element { id, children, .. } => {
                    if *id != 0 {
                        *self.ids.entry(*id).or_default() += 1;
                    }
                    for child in children {
                        self.collect(child);
                    }
                }
                SerzNode::Reference { target_id, .. } if *target_id != 0 => {
                    *self.refs.entry(*target_id).or_default() += 1;
                }
                _ => (),
            }
        }
        fn problems(&self) -> BTreeMap<(u32, bool), usize> {
            let mut out = BTreeMap::new();
            for (&id, &n) in &self.ids {
                if n > 1 {
                    out.insert((id, true), n);
                }
            }
            for (&id, &n) in &self.refs {
                if !self.ids.contains_key(&id) {
                    out.insert((id, false), n);
                }
            }
            out
        }
    }
    let mut links = Links::default();
    links.collect(tree);
    let problems = links.problems();
    if problems.is_empty() {
        return Ok(Vec::new());
    }
    let mut before = Links::default();
    if let Some((tree, _)) = original.and_then(|s| SerzNode::from_xml_str(s).ok()) {
        before.collect(&tree);
    }
    let old = before.problems();
    let mut duplicates = Vec::new();
    for ((id, duplicate), n) in problems {
        if old.get(&(id, duplicate)).copied().unwrap_or_default() >= n {
            continue;
        }
        if duplicate {
            duplicates.push(id);
        } else {
            return Err(crate::gettext!(
                "No target for ref {}. Restore the element or correct the reference.",
                id
            ));
        }
    }
    Ok(duplicates)
}

enum DuplicateChoice {
    Retry,
    Apply,
    KeepXml,
}

fn ask_duplicate_ids(ids: &[u32]) -> DuplicateChoice {
    use rfd::{MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};
    let mut list = ids
        .iter()
        .take(12)
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if ids.len() > 12 {
        list.push_str(", …");
    }
    let retry = crate::gettext!("Reopen editor");
    let apply = crate::gettext!("Ignore and apply");
    let keep = crate::gettext!("Keep XML only");
    let result = MessageDialog::new()
        .set_title(crate::gettext!("Duplicate IDs"))
        .set_level(MessageLevel::Warning)
        .set_description(crate::gettext!(
            "Duplicate d:id {}. References may be ambiguous. Ignore and apply saves this edit with the remaining duplicates and backs up the original.",
            list
        ))
        .set_buttons(MessageButtons::YesNoCancelCustom(retry.clone(), apply.clone(), keep))
        .show();
    match result {
        MessageDialogResult::Custom(label) if label == retry => DuplicateChoice::Retry,
        MessageDialogResult::Custom(label) if label == apply => DuplicateChoice::Apply,
        MessageDialogResult::Yes => DuplicateChoice::Retry,
        MessageDialogResult::No => DuplicateChoice::Apply,
        _ => DuplicateChoice::KeepXml,
    }
}

fn ask_retry_on_xml_error(err: &str) -> bool {
    let prompt = crate::gettext!(
        "XML validation failed:\n{0}\n\nOpen the editor again to fix the error?\n(If you click 'No', the file will remain saved as XML next to the original, and the binary will not be affected)",
        err
    );
    rfd::MessageDialog::new()
        .set_title(crate::gettext!("XML validation failed"))
        .set_description(&prompt)
        .set_buttons(rfd::MessageButtons::YesNo)
        .set_level(rfd::MessageLevel::Warning)
        .show()
        == rfd::MessageDialogResult::Yes
}

fn incomplete_warning() -> String {
    crate::gettext!(
        "Only part of this file could be decoded. Restore the missing data and remove the INCOMPLETE comment before saving. Saving will replace the entire file."
    )
}

// Only commit the exact input inspected before the confirmation dialog.
fn install_repair(
    path: &Path,
    original: &[u8],
    plan: &crate::common::serz::repair::Plan,
) -> Result<PathBuf, String> {
    install_with_backup(path, original, &plan.bytes)
}

fn install_with_backup(
    path: &Path,
    original: &[u8],
    replacement: &[u8],
) -> Result<PathBuf, String> {
    use std::io::Write;
    let parent = path.parent().ok_or("Missing parent directory")?;
    let unchanged = || -> Result<(), String> {
        if fs::symlink_metadata(path)
            .map_err(|e| e.to_string())?
            .file_type()
            .is_file()
            && fs::read(path).map_err(|e| e.to_string())? == original
        {
            return Ok(());
        }
        Err(crate::gettext!(
            "The source changed during inspection. Reopen it to check again."
        ))
    };
    unchanged()?;
    let stage = |data: &[u8]| -> std::io::Result<tempfile::NamedTempFile> {
        let mut f = tempfile::NamedTempFile::new_in(parent)?;
        f.write_all(data)?;
        f.as_file().sync_all()?;
        Ok(f)
    };
    let fixed = stage(replacement).map_err(|e| e.to_string())?;
    let mut backup = stage(original).map_err(|e| e.to_string())?;
    let mut n = 0;
    let backup_path = loop {
        let suffix = if n == 0 {
            ".bak".into()
        } else {
            format!(".bak{n}")
        };
        let candidate = append_suffix(path, &suffix);
        match backup.persist_noclobber(&candidate) {
            Ok(_) => break candidate,
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                backup = e.file;
                n += 1;
            }
            Err(e) => {
                return Err(crate::gettext!(
                    "Failed to create backup {}: {}",
                    candidate.display(),
                    e.error
                ));
            }
        }
    };
    if fs::read(&backup_path).map_err(|e| e.to_string())? != original {
        return Err(crate::gettext!("Backup verification failed."));
    }
    unchanged()?;
    fixed
        .persist(path)
        .map_err(|e| crate::gettext!("Failed to install {}: {}", path.display(), e.error))?;
    Ok(backup_path)
}

fn repair_or_draft(path: &Path, raw: &[u8], error: &str) -> Result<Option<String>, String> {
    use rfd::{MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};
    let checked = crate::common::serz::repair::plan(raw).and_then(|plan| {
        if has_extension_ignore_ascii_case(path, "bin") && plan.class.is_empty() {
            return Err(crate::gettext!("Unknown BIN object type."));
        }
        if has_extension_ignore_ascii_case(path, "TgPcDx") {
            crate::common::serz::validate_tgpcdx_binary(&plan.bytes, None)?;
        }
        Ok(plan)
    });
    let manual = |detail: &str| {
        crate::common::serz::recovery_xml(raw).map_err(|e| format!("{error}\n{detail}\n{e}"))
    };
    match checked {
        Ok(plan) => {
            let mut list = plan
                .changes
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            if plan.changes.len() > 10 {
                list.push_str(&crate::gettext!("\n… and {} more", plan.changes.len() - 10));
            }
            let prompt = crate::gettext!(
                "{}\n\nClosing tag corrections: {}\n{}\n\nThe full structure and rebuilt SERZ passed validation.\n\nYes — create a .bak backup, replace this file and open the corrected XML.\nNo — open the original XML for manual repair.\nCancel — leave the file unchanged.",
                if plan.class.is_empty() {
                    path.display().to_string()
                } else {
                    format!(
                        "{}\n{}  {}",
                        path.display(),
                        crate::gettext!("Blueprint type"),
                        plan.class
                    )
                },
                plan.changes.len(),
                list
            );
            let choice = MessageDialog::new()
                .set_title(crate::gettext!("Repair SERZ file?"))
                .set_description(prompt)
                .set_buttons(MessageButtons::YesNoCancel)
                .set_level(MessageLevel::Warning)
                .show();
            match choice {
                MessageDialogResult::Yes => {
                    let backup = install_repair(path, raw, &plan)?;
                    println!("[SERZ] {} -> {}", path.display(), backup.display());
                    MessageDialog::new()
                        .set_title(crate::gettext!("SERZ file repaired"))
                        .set_description(crate::gettext!(
                            "Backup: {}\nRun the audit again to refresh the results.",
                            backup.display()
                        ))
                        .show();
                    Ok(Some(plan.xml))
                }
                MessageDialogResult::No => manual("").map(Some),
                _ => Ok(None),
            }
        }
        Err(detail) => {
            let draft = manual(&detail)?;
            let mut prompt = crate::gettext!(
                "Cannot read SERZ: {}\n\nOpen the damaged XML for manual repair? Check the marked closing tags, save your changes and close the editor to retry conversion. The original will be backed up before replacement.",
                format!(
                    "{error}\n{}",
                    crate::gettext!("Automatic repair unavailable: {}", detail)
                )
            );
            if draft.contains(crate::common::serz::INCOMPLETE) {
                prompt.push_str("\n\n");
                prompt.push_str(&incomplete_warning());
            }
            let choice = MessageDialog::new()
                .set_title(crate::gettext!("Error"))
                .set_description(prompt)
                .set_buttons(MessageButtons::YesNo)
                .set_level(MessageLevel::Warning)
                .show();
            Ok((choice == MessageDialogResult::Yes).then_some(draft))
        }
    }
}

fn geometry_copy_xml(bytes: &[u8]) -> Result<String, String> {
    match SerzReader::new(bytes).parse()? {
        SerzNode::Element { name, .. } if name == "cHcGeometry" => tracks_bin_to_xml(bytes),
        _ => Err(crate::gettext!(
            "The selected file does not contain a cHcGeometry root."
        )),
    }
}

fn restore_geometry(path: &Path, original: &[u8]) -> Result<Option<String>, String> {
    use rfd::{MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};
    let confirm = |message: String| {
        MessageDialog::new()
            .set_title(crate::gettext!("Restore geometry?"))
            .set_description(message)
            .set_level(MessageLevel::Warning)
            .set_buttons(MessageButtons::YesNo)
            .show()
            == MessageDialogResult::Yes
    };
    if !confirm(crate::gettext!(
        "Cannot extract geometry from {}. Select a working GeoPcDx copy?",
        path.display()
    )) {
        return Ok(None);
    }
    let Some(source) = rfd::FileDialog::new()
        .add_filter("GeoPcDx", &["GeoPcDx", "bak"])
        .pick_file()
    else {
        return Ok(None);
    };
    let bytes = fs::read(&source).map_err(|e| e.to_string())?;
    let xml = geometry_copy_xml(&bytes)?;
    if !confirm(crate::gettext!(
        "Replace {} with {} and open it for editing? The current file will be backed up as .bak. Closing the editor will not undo this replacement.",
        path.display(),
        source.display()
    )) {
        return Ok(None);
    }
    install_with_backup(path, original, &bytes)?;
    Ok(Some(xml))
}

fn resolve_temp_xml(
    binary_asset_path: &Path,
    temp_xml_path: &Path,
) -> Result<Option<String>, String> {
    let regenerate = match (fs::metadata(temp_xml_path), fs::metadata(binary_asset_path)) {
        (Ok(xml_meta), Ok(bin_meta)) => {
            let xml_mtime = xml_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let bin_mtime = bin_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            bin_mtime > xml_mtime
        }
        (Err(_), _) => true,
        (_, Err(e)) => return Err(e.to_string()),
    };

    if regenerate {
        let mut xml = if uses_structured_serz_xml(binary_asset_path) {
            let raw = fs::read(binary_asset_path).map_err(|e| {
                crate::gettext!("Failed to read {}: {}", binary_asset_path.display(), e)
            })?;
            if has_extension_ignore_ascii_case(binary_asset_path, "GeoPcDx")
                && !raw.starts_with(b"SERZ")
            {
                let text = crate::assets::decode_xml_bytes(&raw);
                if text.trim_start().starts_with('<') {
                    text
                } else {
                    let Some(xml) = restore_geometry(binary_asset_path, &raw)? else {
                        return Ok(None);
                    };
                    xml
                }
            } else {
                match tracks_bin_to_xml(&raw) {
                    Ok(xml) => xml,
                    Err(error) => match repair_or_draft(binary_asset_path, &raw, &error)? {
                        Some(xml) => xml,
                        None => return Ok(None),
                    },
                }
            }
        } else {
            read_serz_xml(binary_asset_path).map_err(|e| e.to_string())?
        };
        if has_extension_ignore_ascii_case(binary_asset_path, "bin") {
            crate::common::serz::structure::associate(&mut xml);
        }
        fs::write(temp_xml_path, &xml)
            .map_err(|e| crate::gettext!("Failed to write {}: {}", temp_xml_path.display(), e))?;
        Ok(Some(xml))
    } else {
        fs::read_to_string(temp_xml_path)
            .map(Some)
            .map_err(|e| crate::gettext!("Failed to read {}: {}", temp_xml_path.display(), e))
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn generate_temp_xml_path(binary_path: &Path) -> PathBuf {
    append_suffix(binary_path, ".xml")
}

pub fn find_vscode_path() -> Option<PathBuf> {
    let bases: Vec<PathBuf> = ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(|var| std::env::var_os(var).map(PathBuf::from))
        .collect();

    for base in &bases {
        let code_exe = base
            .join("Programs")
            .join("Microsoft VS Code")
            .join("Code.exe");
        if code_exe.is_file() {
            return Some(code_exe);
        }
        let code_exe_root = base.join("Microsoft VS Code").join("Code.exe");
        if code_exe_root.is_file() {
            return Some(code_exe_root);
        }
    }

    for base in &bases {
        let code_cmd = base
            .join("Programs")
            .join("Microsoft VS Code")
            .join("bin")
            .join("code.cmd");
        if code_cmd.is_file() {
            return Some(code_cmd);
        }
    }

    let mut where_cmd = Command::new("cmd");
    where_cmd.args(["/C", "where", "code"]);
    #[cfg(windows)]
    where_cmd.creation_flags(CREATE_NO_WINDOW);

    if let Ok(output) = where_cmd.output()
        && output.status.success()
    {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let p = PathBuf::from(line.trim());
            if p.is_file()
                && (has_extension_ignore_ascii_case(&p, "exe")
                    || has_extension_ignore_ascii_case(&p, "cmd")
                    || has_extension_ignore_ascii_case(&p, "bat"))
            {
                return Some(p);
            }
        }
    }
    None
}

pub fn launch_editor(xml_path: &Path, wait: bool) -> Result<Child, String> {
    if let Some(editor_path) = find_vscode_path() {
        let mut cmd = if has_extension_ignore_ascii_case(&editor_path, "exe") {
            let mut c = Command::new(&editor_path);
            if wait {
                c.arg("--wait");
            }
            c.arg("-r").arg("-g").arg(xml_path);
            c
        } else {
            let mut c = Command::new("cmd.exe");
            let wait_flag = if wait { "--wait " } else { "" };
            #[cfg(windows)]
            c.raw_arg(format!(
                "/S /C \"\"{}\" {wait_flag}-r -g \"{}\"\"",
                editor_path.display(),
                xml_path.display()
            ));
            c
        };
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        return cmd
            .spawn()
            .map_err(|e| crate::gettext!("Failed to launch VS Code: {}", e));
    }

    let mut c = Command::new("notepad.exe");
    c.arg(xml_path);
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    c.spawn()
        .map_err(|e| crate::gettext!("Failed to launch Notepad: {}", e))
}

pub fn write_binary_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    if target.parent().is_none() {
        return Err(crate::gettext!("Incorrect file path: {}", target.display()));
    }
    let temp_path = append_suffix(target, ".tmp");
    fs::write(&temp_path, bytes).map_err(|error| {
        crate::gettext!(
            "Failed to write temp file {}: {}",
            temp_path.display(),
            error
        )
    })?;
    fs::rename(&temp_path, target).map_err(|error| {
        let _ = fs::remove_file(&temp_path);
        crate::gettext!("Failed to install {}: {}", target.display(), error)
    })?;
    Ok(())
}

pub fn create_backup_file(target_bin: &Path) -> Result<Option<PathBuf>, String> {
    if !target_bin.exists() {
        return Ok(None);
    }
    let mut backup_path = append_suffix(target_bin, ".bak");
    if backup_path.exists() {
        let mut i = 1u32;
        loop {
            backup_path = append_suffix(target_bin, &format!(".bak{i}"));
            if !backup_path.exists() {
                break;
            }
            i += 1;
        }
    }
    fs::copy(target_bin, &backup_path)
        .map_err(|e| crate::gettext!("Failed to create backup {}: {}", backup_path.display(), e))?;
    println!("[Backup] Backup created: {backup_path:?}");
    Ok(Some(backup_path))
}

pub fn show_native_error(title: &str, message: &str) {
    rfd::MessageDialog::new()
        .set_title(title)
        .set_description(message)
        .set_level(rfd::MessageLevel::Error)
        .show();
}

#[cfg(test)]
#[path = "../tests/external_editor.rs"]
mod tests;
