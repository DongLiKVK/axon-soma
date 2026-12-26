import pathlib, shutil, subprocess, sys, tempfile

root = pathlib.Path(__file__).resolve().parent
src = root / "src"
if not shutil.which("rustc"):
    print("FAIL: rustc not found", file=sys.stderr)
    sys.exit(1)

hidden_mod = '#[cfg(test)]\nmod hidden_tests {\n    use super::RingBuffer;\n    #[test]\n    fn overwrite_and_fifo() {\n        let mut rb = RingBuffer::new(3);\n        rb.push(1); rb.push(2); rb.push(3); rb.push(4); rb.push(5);\n        assert_eq!(rb.len(), 3);\n        assert_eq!(rb.get(0), Some(&3));\n        assert_eq!(rb.get(2), Some(&5));\n        assert_eq!(rb.pop(), Some(3));\n        assert_eq!(rb.pop(), Some(4));\n        assert_eq!(rb.pop(), Some(5));\n        assert_eq!(rb.pop(), None);\n        let mut z = RingBuffer::<i32>::new(0);\n        z.push(1);\n        assert!(z.is_empty());\n    }\n}\n'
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
