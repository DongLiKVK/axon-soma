const assert = require("node:assert/strict");
const { parseConfig } = require("./src/parser");
assert.deepEqual(parseConfig("host=localhost\nport=8080"), { host: "localhost", port: "8080" });
console.log("basic ok");
