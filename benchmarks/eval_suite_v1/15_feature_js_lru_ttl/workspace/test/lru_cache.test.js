const assert = require("node:assert/strict");
const { LruCache } = require("../src/lru_cache");

const c = new LruCache(2);
c.set("a", 1);
c.set("b", 2);
assert.equal(c.get("a"), 1);
c.set("c", 3);
assert.equal(c.get("b"), undefined);
console.log("starter ok");
