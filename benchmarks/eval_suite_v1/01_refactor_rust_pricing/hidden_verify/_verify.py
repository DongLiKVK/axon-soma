import pathlib, re, shutil, subprocess, sys, tempfile

root = pathlib.Path(__file__).resolve().parent
src = root / "src"
for p in sorted(src.glob("*.rs")):
    text = p.read_text(encoding="utf-8")
    if re.search(r"\bcompute_subtotal\b", text):
        print(f"FAIL: leftover compute_subtotal in {p.name}", file=sys.stderr)
        sys.exit(1)

if not shutil.which("rustc"):
    print("FAIL: rustc not found", file=sys.stderr)
    sys.exit(1)

lib_text = (src / "lib.rs").read_text(encoding="utf-8")
hidden_mod = '''
#[cfg(test)]
mod hidden_bench_tests {
    use super::*;

    #[test]
    fn test_zero_and_bps_discounts() {
        let items = vec![
            LineItem { sku: "X".into(), unit_cents: 1000, qty: 2 },
            LineItem { sku: "Y".into(), unit_cents: 500, qty: 1 },
        ];
        assert_eq!(pricing::calculate_net_total(&items, 0), 2500);
        assert_eq!(pricing::calculate_net_total(&items, 1500), 2125);
        assert_eq!(pricing::calculate_net_total(&items, 10000), 0);
        assert_eq!(invoice::invoice_total(&items, 1000), 2250);
        assert_eq!(summary::format_summary(&items, 2000), "total=2000");
    }

    #[test]
    fn test_empty_and_clamped_bps() {
        let empty: Vec<LineItem> = vec![];
        assert_eq!(pricing::calculate_net_total(&empty, 2500), 0);
        let one = vec![LineItem { sku: "Z".into(), unit_cents: 999, qty: 1 }];
        assert_eq!(pricing::calculate_net_total(&one, 333), 999 - (999 * 333) / 10_000);
    }
}
'''
with tempfile.TemporaryDirectory() as td:
    td_path = pathlib.Path(td)
    tmp_src = td_path / "src"
    shutil.copytree(src, tmp_src)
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
