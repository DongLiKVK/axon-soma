import pathlib, shutil, subprocess, sys, tempfile

root = pathlib.Path(__file__).resolve().parent
src = root / "src"
if not shutil.which("rustc"):
    print("FAIL: rustc not found", file=sys.stderr)
    sys.exit(1)

hidden_mod = '#[cfg(test)]\nmod hidden_tests {\n    use super::{diff_maps, DiffEntry};\n    use std::collections::BTreeMap;\n    #[test]\n    fn sorted_diff() {\n        let mut b = BTreeMap::new();\n        b.insert("a".into(), "1".into());\n        b.insert("b".into(), "2".into());\n        b.insert("c".into(), "3".into());\n        let mut a = BTreeMap::new();\n        a.insert("a".into(), "1".into());\n        a.insert("b".into(), "20".into());\n        a.insert("d".into(), "4".into());\n        assert_eq!(diff_maps(&b, &a), vec![\n            DiffEntry::Changed { key: "b".into(), before: "2".into(), after: "20".into() },\n            DiffEntry::Removed { key: "c".into(), value: "3".into() },\n            DiffEntry::Added { key: "d".into(), value: "4".into() },\n        ]);\n    }\n}\n'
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
