import pathlib, shutil, subprocess, sys

root = pathlib.Path(__file__).resolve().parent
if not shutil.which("node"):
    print("FAIL: node not found", file=sys.stderr)
    sys.exit(1)

user_test = (root / "test/lru_cache.test.js").read_text(encoding="utf-8")
assert "stats" in user_test and "defaultTtlMs" in user_test, "new regression tests missing in test/lru_cache.test.js"

r0 = subprocess.run(["node", "test/lru_cache.test.js"], cwd=str(root), capture_output=True, text=True)
if r0.returncode != 0:
    print(r0.stdout + r0.stderr, file=sys.stderr)
    sys.exit(1)

js = '''
const assert = require("node:assert/strict");
const { LruCache } = require("./src/lru_cache");

let t = 0;
const c = new LruCache(1, { nowFn: () => t });
c.set("x", 10, 100);
assert.equal(c.get("x"), 10);
c.set("y", 20);
assert.equal(c.get("x"), undefined);
c.set("y", 21, 50);
t = 50;
assert.equal(c.get("y"), undefined);
assert.deepEqual(c.stats(), { hits: 1, misses: 2, evictions: 1, expired: 1 });
console.log("OK");
'''
r = subprocess.run(["node", "-e", js], cwd=str(root), capture_output=True, text=True)
if r.returncode != 0:
    print(r.stdout + r.stderr, file=sys.stderr)
    sys.exit(1)
print(r.stdout.strip())
