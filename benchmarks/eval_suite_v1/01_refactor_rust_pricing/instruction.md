Refactor the Rust pricing library across `src/pricing.rs`, `src/invoice.rs`, `src/summary.rs`, and `src/lib.rs`:

1. Rename `pricing::compute_subtotal` to `pricing::calculate_net_total`.
2. Change its signature from `(items: &[LineItem]) -> i64` to `(items: &[LineItem], discount_bps: u32) -> i64`.
3. Apply the basis-point discount using integer arithmetic: `subtotal - (subtotal * discount_bps as i64) / 10_000`.
4. Update `invoice::invoice_total(items: &[LineItem], discount_bps: u32) -> i64` and `summary::format_summary(items: &[LineItem], discount_bps: u32) -> String` to accept and forward `discount_bps`, and update the existing test in `src/lib.rs`.
5. No occurrence of `compute_subtotal` may remain anywhere in `src/`.
