import shutil, subprocess, sys

if not shutil.which("node"):
    print("FAIL: node not found", file=sys.stderr)
    sys.exit(1)

script = 'import assert from "node:assert/strict";\nimport { deepMerge } from "./src/deep_merge.mjs";\n\nconst a = { db: { host: "localhost", port: 5432 }, tags: ["v1"] };\nconst b = JSON.parse(\'{"db":{"port":5433},"__proto__":{"polluted":true},"tags":["v2"]}\');\nconst merged = deepMerge(a, b);\nassert.equal(a.db.port, 5432);\nassert.deepEqual(merged, { db: { host: "localhost", port: 5433 }, tags: ["v2"] });\nassert.equal(({}).polluted, undefined);\nconsole.log("OK");\n'
res = subprocess.run(["node", "--input-type=module", "-e", script], capture_output=True, text=True, encoding="utf-8", errors="replace")
print(res.stdout)
if res.returncode != 0:
    print(res.stderr, file=sys.stderr)
    sys.exit(res.returncode)
