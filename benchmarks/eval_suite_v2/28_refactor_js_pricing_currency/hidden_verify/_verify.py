import shutil, subprocess, sys

if not shutil.which("node"):
    print("FAIL: node not found", file=sys.stderr)
    sys.exit(1)

script = 'import assert from "node:assert/strict";\nimport { checkout } from "./src/checkout.mjs";\n\nassert.equal(checkout([1000], 0.1).total, 1100);\nassert.equal(checkout([1000, 500], { taxRate: 0.1, discountCents: 500 }).total, 1100);\nassert.equal(checkout([100], { taxRate: 0.2, discountCents: 500 }).total, 0);\nconsole.log("OK");\n'
res = subprocess.run(["node", "--input-type=module", "-e", script], capture_output=True, text=True, encoding="utf-8", errors="replace")
print(res.stdout)
if res.returncode != 0:
    print(res.stderr, file=sys.stderr)
    sys.exit(res.returncode)
