import pathlib, shutil, subprocess, sys, tempfile

root = pathlib.Path(__file__).resolve().parent
src = root / "src"
if not shutil.which("rustc"):
    print("FAIL: rustc not found", file=sys.stderr)
    sys.exit(1)

hidden_mod = '''
#[cfg(test)]
mod hidden_utf8_tests {
    use super::truncate::truncate_utf8;

    #[test]
    fn cjk_and_emoji_no_panic() {
        let cjk = "你好世界Axon";
        let out = truncate_utf8(cjk, 10);
        assert!(out.len() <= 10);
        assert!(out.ends_with("..."));
        assert_eq!(out, "你好...");

        let emoji = "🚀🔥✨!";
        let out2 = truncate_utf8(emoji, 10);
        assert!(out2.len() <= 10);
        assert_eq!(out2, "🚀...");
    }

    #[test]
    fn tiny_max_bytes() {
        assert_eq!(truncate_utf8("你好", 0), "");
        assert_eq!(truncate_utf8("你好", 2), "");
        assert_eq!(truncate_utf8("abc", 3), "abc");
        assert_eq!(truncate_utf8("abcdef", 3), "...");
        assert_eq!(truncate_utf8("abcdef", 2), "ab");
        assert_eq!(truncate_utf8("你好", 5), "你".chars().take(0).collect::<String>() + "...");
    }
}
'''
with tempfile.TemporaryDirectory() as td:
    td_path = pathlib.Path(td)
    tmp_src = td_path / "src"
    shutil.copytree(src, tmp_src)
    lib_text = (tmp_src / "lib.rs").read_text(encoding="utf-8")
    (tmp_src / "lib.rs").write_text(lib_text + "\n" + hidden_mod, encoding="utf-8")
    exe = td_path / ("t.exe" if sys.platform == "win32" else "t")
    r1 = subprocess.run(["rustc", "--edition", "2021", "--test", str(tmp_src / "lib.rs"), "-o", str(exe)], capture_output=True, text=True)
    if r1.returncode != 0:
        print(r1.stderr, file=sys.stderr)
        sys.exit(r1.returncode)
    r2 = subprocess.run([str(exe)], capture_output=True, text=True)
    print(r2.stdout)
    if r2.returncode != 0:
        print(r2.stderr, file=sys.stderr)
        sys.exit(r2.returncode)
