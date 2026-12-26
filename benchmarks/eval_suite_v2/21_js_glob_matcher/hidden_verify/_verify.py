import shutil, subprocess, sys

if not shutil.which("node"):
    print("FAIL: node not found", file=sys.stderr)
    sys.exit(1)

script = 'import assert from "node:assert/strict";\nimport { matchGlob } from "./src/glob.mjs";\n\nassert.equal(matchGlob("src/*.js", "src/app.js"), true);\nassert.equal(matchGlob("src/*.js", "src/sub/app.js"), false);\nassert.equal(matchGlob("src/**/*.js", "src/app.js"), true);\nassert.equal(matchGlob("src/**/*.js", "src/a/b/app.js"), true);\nassert.equal(matchGlob("file.v1+2.txt", "fileXv112Xtxt"), false);\nassert.equal(matchGlob("file.v1+2.txt", "file.v1+2.txt"), true);\nassert.equal(matchGlob("a?c", "abc"), true);\nassert.equal(matchGlob("a?c", "a/c"), false);\nconsole.log("OK");\n'
res = subprocess.run(["node", "--input-type=module", "-e", script], capture_output=True, text=True, encoding="utf-8", errors="replace")
print(res.stdout)
if res.returncode != 0:
    print(res.stderr, file=sys.stderr)
    sys.exit(res.returncode)
