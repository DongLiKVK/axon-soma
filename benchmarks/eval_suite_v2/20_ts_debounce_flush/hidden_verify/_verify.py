import shutil, subprocess, sys

if not shutil.which("node"):
    print("FAIL: node not found", file=sys.stderr)
    sys.exit(1)

script = 'import assert from "node:assert/strict";\nimport { createDebouncer } from "./src/debounce.ts";\n\nlet nextId = 1;\nconst timers = new Map();\nconst sched = {\n  setTimeout(cb, ms) { const id = nextId++; timers.set(id, { cb, ms }); return id; },\n  clearTimeout(id) { timers.delete(id); },\n};\nconst calls = [];\nconst d = createDebouncer((x) => calls.push(x), 100, sched);\nd.call("a");\nd.call("b");\nassert.equal(d.pending(), true);\nassert.deepEqual(calls, []);\nd.flush();\nassert.deepEqual(calls, ["b"]);\nassert.equal(d.pending(), false);\n\nd.call("c");\nd.cancel();\nfor (const t of [...timers.values()]) t.cb();\nassert.deepEqual(calls, ["b"]);\n\nconst leadCalls = [];\nconst dl = createDebouncer((x) => leadCalls.push(x), 50, sched, { leading: true });\ndl.call(1);\ndl.call(2);\nassert.deepEqual(leadCalls, [1]);\ndl.flush();\nassert.deepEqual(leadCalls, [1, 2]);\nconsole.log("OK");\n'
res = subprocess.run(["node", "--input-type=module", "-e", script], capture_output=True, text=True, encoding="utf-8", errors="replace")
print(res.stdout)
if res.returncode != 0:
    print(res.stderr, file=sys.stderr)
    sys.exit(res.returncode)
