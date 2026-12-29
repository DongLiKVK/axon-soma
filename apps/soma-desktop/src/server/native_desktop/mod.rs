mod os_dialogs;
mod system_metrics;
mod unix_dialogs;
#[cfg(target_os = "windows")]
mod win_capture_cs;
#[cfg(target_os = "windows")]
mod win_scripts;
mod workspace_git;
mod workspace_tree;

pub(super) use os_dialogs::{handle_capture_screenshot, handle_notify, handle_pick_folder};
pub(super) use system_metrics::handle_system_metrics;
pub(super) use workspace_git::handle_workspace_git_info;
pub(super) use workspace_tree::{handle_reveal_path, handle_workspace_tree};

pub(super) fn clean_display_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.as_ref();
    if let Some((prefix, rest)) = trimmed.split_at_checked(8)
        && (prefix.eq_ignore_ascii_case(r"\\?\UNC\") || prefix.eq_ignore_ascii_case("//?/UNC/"))
    {
        return if prefix.starts_with('/') {
            format!(r"\\{}", rest.replace('/', r"\"))
        } else {
            format!(r"\\{rest}")
        };
    }
    if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        rest.to_string()
    } else if let Some(rest) = trimmed.strip_prefix("//?/") {
        rest.replace('/', r"\")
    } else {
        raw.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn clean_display_path_handles_case_insensitive_verbatim_and_unc() {
        assert_eq!(
            clean_display_path(Path::new(r"\\?\D:\测试工作区 空格\sub")),
            r"D:\测试工作区 空格\sub"
        );
        assert_eq!(
            clean_display_path(Path::new(r"\\?\UNC\server\share\项目")),
            r"\\server\share\项目"
        );
        assert_eq!(
            clean_display_path(Path::new(r"\\?\unc\server\share\proj")),
            r"\\server\share\proj"
        );
        assert_eq!(
            clean_display_path(Path::new("//?/UNC/server/share/proj")),
            r"\\server\share\proj"
        );
        assert_eq!(
            clean_display_path(Path::new("//?/C:/with spaces/测试")),
            r"C:\with spaces\测试"
        );
        assert_eq!(
            clean_display_path(Path::new(r"D:\DSH program\axon-soma")),
            r"D:\DSH program\axon-soma"
        );
    }
}
