pub mod pricing;
pub mod invoice;
pub mod summary;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineItem {
    pub sku: String,
    pub unit_cents: i64,
    pub qty: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_invoice() {
        let items = vec![LineItem { sku: "A1".into(), unit_cents: 1000, qty: 2 }];
        assert!(invoice::invoice_total(&items) > 0);
    }
}
