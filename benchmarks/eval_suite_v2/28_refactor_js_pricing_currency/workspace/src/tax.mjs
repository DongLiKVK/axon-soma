export function applyTax(subtotal, taxRate) {
  return Math.round(subtotal * (1 + taxRate));
}
