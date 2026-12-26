function parseConfig(text) {
  const result = {};
  for (const rawLine of text.split("\n")) {
    const line = rawLine.split("#")[0].trim();
    if (!line) continue;
    const parts = line.split("=");
    if (parts.length !== 2) continue;
    result[parts[0].trim()] = parts[1].trim();
  }
  return result;
}

module.exports = { parseConfig };
