import pathlib, shutil, subprocess, sys, tempfile

root = pathlib.Path(__file__).resolve().parent
src = root / "src"
if not shutil.which("rustc"):
    print("FAIL: rustc not found", file=sys.stderr)
    sys.exit(1)

hidden_mod = '#[cfg(test)]\nmod hidden_tests {\n    use super::merge_intervals;\n    #[test]\n    fn merges_properly() {\n        assert_eq!(merge_intervals(&[(5, 8), (1, 3), (3, 5), (2, 4), (10, 10), (9, 7)]), vec![(1, 8)]);\n        assert_eq!(merge_intervals(&[(10, 12), (1, 2)]), vec![(1, 2), (10, 12)]);\n        assert_eq!(merge_intervals(&[]), Vec::<(i64, i64)>::new());\n    }\n}\n'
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
