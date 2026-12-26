import { calculateTotal } from "./cart.mjs";

export function checkout(items, taxRate = 0) {
  return { total: calculateTotal(items, taxRate) };
}
