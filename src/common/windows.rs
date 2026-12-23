#[cfg(windows)]
use std::{
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    thread,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
pub(crate) fn open_in_explorer(target_path: &Path) {
    let path = target_path.to_path_buf();
    thread::spawn(move || {
        let (display_path, spawn_result) = if path.is_file() {
            let normalized = normalize_explorer_path(&path);
            let res = Command::new("explorer.exe")
                .creation_flags(CREATE_NO_WINDOW)
                .raw_arg(format!("/select,\"{normalized}\""))
                .spawn();
            (path, res)
        } else {
            let mut current = path.as_path();
            while !current.exists() {
                match current.parent() {
                    Some(parent) => current = parent,
                    None => break,
                }
            }
            let normalized = PathBuf::from(normalize_explorer_path(current));
            let res = Command::new("explorer.exe")
                .creation_flags(CREATE_NO_WINDOW)
                .arg(&normalized)
                .spawn();
            (normalized, res)
        };

        if let Err(error) = spawn_result {
            eprintln!(
                "Failed to open {} in explorer: {error}",
                display_path.display()
            );
        }
    });
}

#[cfg(windows)]
fn normalize_explorer_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(&text);
    stripped.replace('/', "\\")
}

/// GUI builds never allocate a console. Reuse an existing one for CLI output
/// (notably --register-shell) and diagnostics when launched from a terminal.
#[cfg(windows)]
pub(crate) fn attach_parent_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // SAFETY: this documented sentinel takes no pointers. Explorer normally
    // has no console, in which case failure is expected and harmless.
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS); }
}
