import shutil, subprocess, sys

if not shutil.which("node"):
    print("FAIL: node not found", file=sys.stderr)
    sys.exit(1)

script = 'import assert from "node:assert/strict";\nimport { ByteLRU } from "./src/byte_lru.ts";\n\nconst c = new ByteLRU(10);\nc.set("a", "1234");\nc.set("b", "5678");\nassert.equal(c.totalBytes, 8);\nassert.equal(c.get("a"), "1234"); // refresh a\nc.set("c", "90"); // total=10\nassert.equal(c.totalBytes, 10);\nc.set("d", "!"); // evicts b\nassert.equal(c.get("b"), undefined);\nassert.equal(c.get("a"), "1234");\nc.set("a", "你好"); // 6 bytes in UTF-8\nassert.ok(c.totalBytes <= 10);\nc.set("huge", "x".repeat(20));\nassert.equal(c.get("huge"), undefined);\nassert.ok(c.totalBytes <= 10);\nconsole.log("OK");\n'
res = subprocess.run(["node", "--input-type=module", "-e", script], capture_output=True, text=True, encoding="utf-8", errors="replace")
print(res.stdout)
if res.returncode != 0:
    print(res.stderr, file=sys.stderr)
    sys.exit(res.returncode)
