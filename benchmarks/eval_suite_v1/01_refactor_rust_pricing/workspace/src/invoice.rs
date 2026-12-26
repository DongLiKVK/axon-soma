use crate::pricing::compute_subtotal;
use crate::LineItem;

pub fn invoice_total(items: &[LineItem]) -> i64 {
    compute_subtotal(items)
}
