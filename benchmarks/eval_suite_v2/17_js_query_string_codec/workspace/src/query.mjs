export function parseQuery(raw) {
  const out = {};
  for (const part of raw.split("&")) {
    const [k, v = ""] = part.split("=");
    out[k] = v;
  }
  return out;
}
