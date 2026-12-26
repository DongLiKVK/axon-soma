import pathlib, shutil, subprocess, sys, tempfile

root = pathlib.Path(__file__).resolve().parent
src = root / "src"
if not shutil.which("rustc"):
    print("FAIL: rustc not found", file=sys.stderr)
    sys.exit(1)

hidden_mod = '#[cfg(test)]\nmod hidden_tests {\n    use super::backoff_delay_ms;\n    #[test]\n    fn no_overflow_and_caps() {\n        assert_eq!(backoff_delay_ms(100, 0, 5000), 100);\n        assert_eq!(backoff_delay_ms(100, 3, 5000), 800);\n        assert_eq!(backoff_delay_ms(100, 100, 5000), 5000);\n        assert_eq!(backoff_delay_ms(u64::MAX, 2, 1000), 1000);\n        assert_eq!(backoff_delay_ms(0, 10, 5000), 0);\n    }\n}\n'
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
