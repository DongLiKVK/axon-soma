import pathlib, shutil, subprocess, sys, tempfile

root = pathlib.Path(__file__).resolve().parent
src = root / "src"
if not shutil.which("rustc"):
    print("FAIL: rustc not found", file=sys.stderr)
    sys.exit(1)

hidden_mod = '#[cfg(test)]\nmod hidden_tests {\n    use super::{Counter, exporter, service};\n    #[test]\n    fn labeled_and_legacy_metrics() {\n        let mut c = Counter::default();\n        service::track_hit(&mut c, "/home");\n        service::track_hit_labeled(&mut c, "/api", "POST");\n        c.record_with_labels("/api", &[("z", "1"), ("a", "2")], 5);\n        let lines = exporter::export_lines(&c);\n        assert!(lines.contains(&"/home=1".to_string()));\n        assert!(lines.contains(&"/api[method:POST]=1".to_string()));\n        assert!(lines.contains(&"/api[a:2,z:1]=5".to_string()));\n    }\n}\n'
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
