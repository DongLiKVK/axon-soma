import pathlib, shutil, subprocess, sys

root = pathlib.Path(__file__).resolve().parent
if not shutil.which("node"):
    print("FAIL: node not found", file=sys.stderr)
    sys.exit(1)

js = r'''
const assert = require("node:assert/strict");
const { parseConfig } = require("./src/parser");
const sample = [
  "host = localhost # primary",
  'color = "#ff00aa" # brand',
  'dsn = "postgres://u:p@h/db?sslmode=require"',
  'quote = "say \\"hi\\""',
  "empty = ",
  "raw_url = https://example.com/?a=1&b=2 # trailing",
  "   # comment only",
].join("\r\n");
const parsed = parseConfig(sample);
assert.deepEqual(parsed, {
  host: "localhost",
  color: "#ff00aa",
  dsn: "postgres://u:p@h/db?sslmode=require",
  quote: 'say "hi"',
  empty: "",
  raw_url: "https://example.com/?a=1&b=2",
});
console.log("OK");
'''
r = subprocess.run(["node", "-e", js], cwd=str(root), capture_output=True, text=True)
if r.returncode != 0:
    print(r.stdout + r.stderr, file=sys.stderr)
    sys.exit(1)
print(r.stdout.strip())
