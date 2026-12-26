pub fn normalize_posix_path(path: &str) -> String {
    path.replace("//", "/")
}
