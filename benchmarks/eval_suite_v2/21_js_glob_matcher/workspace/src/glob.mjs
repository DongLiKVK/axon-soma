export function matchGlob(pattern, path) {
  const re = new RegExp("^" + pattern.replace(/\*/g, ".*") + "$");
  return re.test(path);
}
