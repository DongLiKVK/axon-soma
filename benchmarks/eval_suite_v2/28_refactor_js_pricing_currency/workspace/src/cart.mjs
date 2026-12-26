import { applyTax } from "./tax.mjs";

export function calculateTotal(items, taxRate = 0) {
  const subtotal = items.reduce((acc, x) => acc + x, 0);
  return applyTax(subtotal, taxRate);
}
