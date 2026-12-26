import pathlib, re, shutil, subprocess, sys

root = pathlib.Path(__file__).resolve().parent
for p in sorted((root / "src").glob("*.js")):
    if re.search(r"\bregisterRoute\b", p.read_text(encoding="utf-8")):
        print(f"FAIL: leftover registerRoute in {p.name}", file=sys.stderr)
        sys.exit(1)

if not shutil.which("node"):
    print("FAIL: node not found", file=sys.stderr)
    sys.exit(1)

js = '''
const assert = require("node:assert/strict");
const { createApp } = require("./src/index");
const app = createApp();
assert.deepEqual(app.dispatch({ method: "GET", path: "/health" }), { status: 200, body: "ok" });
assert.deepEqual(app.dispatch({ method: "GET", path: "/secret" }), { status: 401, body: "unauthorized" });
assert.deepEqual(app.dispatch({ method: "GET", path: "/secret", user: "ada" }), { status: 200, body: "hello ada" });
assert.deepEqual(app.dispatch({ method: "GET", path: "/missing" }), { status: 404, body: "not found" });
console.log("OK");
'''
r = subprocess.run(["node", "-e", js], cwd=str(root), capture_output=True, text=True)
if r.returncode != 0:
    print(r.stdout + r.stderr, file=sys.stderr)
    sys.exit(1)
print(r.stdout.strip())
