use crate::LineItem;

pub fn compute_subtotal(items: &[LineItem]) -> i64 {
    items.iter().map(|i| i.unit_cents * i.qty).sum()
}
