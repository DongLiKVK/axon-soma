use crate::pricing::compute_subtotal;
use crate::LineItem;

pub fn format_summary(items: &[LineItem]) -> String {
    format!("total={}", compute_subtotal(items))
}
