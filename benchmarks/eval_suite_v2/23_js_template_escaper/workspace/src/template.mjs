export function renderTemplate(tpl, ctx) {
  return tpl.replace(/\{\{([^}]+)\}\}/g, (_, key) => String(ctx[key] ?? ""));
}
