import shutil, subprocess, sys

if not shutil.which("node"):
    print("FAIL: node not found", file=sys.stderr)
    sys.exit(1)

script = 'import assert from "node:assert/strict";\nimport { EventEmitter } from "./src/emitter.ts";\n\nconst em = new EventEmitter();\nlet count = 0;\nconst inc = () => { count += 1; };\nem.once("ping", inc);\nem.emit("ping");\nem.emit("ping");\nassert.equal(count, 1);\n\nconst never = () => { count += 100; };\nem.once("cancel", never);\nem.off("cancel", never);\nem.emit("cancel");\nassert.equal(count, 1);\nconsole.log("OK");\n'
res = subprocess.run(["node", "--input-type=module", "-e", script], capture_output=True, text=True, encoding="utf-8", errors="replace")
print(res.stdout)
if res.returncode != 0:
    print(res.stderr, file=sys.stderr)
    sys.exit(res.returncode)
