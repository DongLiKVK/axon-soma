import pathlib, shutil, subprocess, sys, tempfile

root = pathlib.Path(__file__).resolve().parent
src = root / "src"
if not shutil.which("rustc"):
    print("FAIL: rustc not found", file=sys.stderr)
    sys.exit(1)

hidden_mod = '#[cfg(test)]\nmod hidden_tests {\n    use super::{parse_kv_pairs, ParseError};\n    #[test]\n    fn error_variants_and_comments() {\n        let ok = parse_kv_pairs("# c\\n\\na = 10\\nb = -5\\n").unwrap();\n        assert_eq!(ok, vec![("a".into(), 10), ("b".into(), -5)]);\n        assert_eq!(parse_kv_pairs("badline"), Err(ParseError::MissingEquals(1)));\n        assert_eq!(parse_kv_pairs("  = 3"), Err(ParseError::EmptyKey(1)));\n        assert_eq!(parse_kv_pairs("x = nope"), Err(ParseError::InvalidInt(1)));\n    }\n}\n'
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
