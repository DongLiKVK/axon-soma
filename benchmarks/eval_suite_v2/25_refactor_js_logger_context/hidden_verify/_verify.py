import shutil, subprocess, sys

if not shutil.which("node"):
    print("FAIL: node not found", file=sys.stderr)
    sys.exit(1)

script = 'import assert from "node:assert/strict";\nimport { formatLog } from "./src/logger.mjs";\nimport { logRequest } from "./src/http_handler.mjs";\nimport { logJob } from "./src/worker.mjs";\n\nassert.equal(formatLog("WARN", "hello"), "[WARN] hello");\nassert.equal(logRequest("/ok", { status: 200, id: "r1" }), "[INFO] req /ok | id=r1 status=200");\nassert.equal(logJob("j9", { attempt: 2 }), "[INFO] job j9 | attempt=2");\nconsole.log("OK");\n'
res = subprocess.run(["node", "--input-type=module", "-e", script], capture_output=True, text=True, encoding="utf-8", errors="replace")
print(res.stdout)
if res.returncode != 0:
    print(res.stderr, file=sys.stderr)
    sys.exit(res.returncode)
