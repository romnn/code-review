use std::fmt::Write as _;

use crate::invoice::Invoice;

/// Renders `invoice` as plain text for the printer.
pub fn render(invoice: &Invoice) -> String {
    let mut out = String::new();
    writeln!(out, "INVOICE {}", invoice.number).unwrap();
    writeln!(out, "Bill to: {}", invoice.customer).unwrap();
    writeln!(out, "{}", "-".repeat(40)).unwrap();
    for line in &invoice.lines {
        writeln!(out, "{:<20} {:>3} x {:>5} {:>7}", line.name, line.quantity, line.unit, line.total).unwrap();
    }
    writeln!(out, "{}", "-".repeat(40)).unwrap();
    writeln!(out, "{:<20} {:>19}", "Subtotal", invoice.subtotal).unwrap();
    writeln!(out, "{:<20} {:>19}", format!("VAT {} %", invoice.vat_percent), invoice.vat).unwrap();
    writeln!(out, "{:<20} {:>19}", "Total", invoice.total).unwrap();
    writeln!(out, "{:<20} {:>19}", "Due", invoice.due).unwrap();
    out
}
