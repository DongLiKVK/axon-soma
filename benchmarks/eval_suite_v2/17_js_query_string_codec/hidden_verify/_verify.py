import shutil, subprocess, sys

if not shutil.which("node"):
    print("FAIL: node not found", file=sys.stderr)
    sys.exit(1)

script = 'import assert from "node:assert/strict";\nimport { parseQuery } from "./src/query.mjs";\n\nconst q = parseQuery("?q=hello+world&tag=a&tag=b&__proto__=polluted&constructor=bad&empty=");\nassert.equal(q.q, "hello world");\nassert.deepEqual(q.tag, ["a", "b"]);\nassert.equal(q.empty, "");\nassert.equal(({}).polluted, undefined);\nassert.equal(Object.prototype.hasOwnProperty.call(q, "__proto__"), false);\nconsole.log("OK");\n'
res = subprocess.run(["node", "--input-type=module", "-e", script], capture_output=True, text=True, encoding="utf-8", errors="replace")
print(res.stdout)
if res.returncode != 0:
    print(res.stderr, file=sys.stderr)
    sys.exit(res.returncode)
