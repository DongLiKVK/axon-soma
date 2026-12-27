mod os_dialogs;
mod unix_dialogs;
#[cfg(target_os = "windows")]
mod win_scripts;
mod workspace_git;
mod workspace_tree;

pub(super) use os_dialogs::{handle_capture_screenshot, handle_notify, handle_pick_folder};
pub(super) use workspace_git::handle_workspace_git_info;
pub(super) use workspace_tree::{handle_reveal_path, handle_workspace_tree};

pub(super) fn clean_display_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    }
}
