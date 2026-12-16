use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::stock::{Bin, Movement, Period, Warehouse};
use crate::units::{Quantity, Unit};

/// One line of the monthly stock report: an bin and its movements in a period.
pub struct ReportLine {
    pub bin: String,
    pub opening: Quantity,
    pub issued: Quantity,
    pub received: Quantity,
    pub closing: Quantity,
}

/// Builds the report lines for every bin of `warehouse` in `period`.
pub fn report_lines(
    warehouse: &Warehouse,
    period: &Period,
    unit: Unit,
) -> Vec<ReportLine> {
    let mut lines = Vec::new();
    for bin in warehouse.bins_in(period).filter(|bin| !bin.is_archived()) {
        let opening = warehouse.level_at(bin, period.start()).convert_to(unit);
        let movements: Vec<&Movement> =
            warehouse.movements_between(bin, period.start(), period.end());
        let issued = sum_where(
            &movements,
            |movement| movement.amount.is_negative(),
            unit,
        )
        .abs();
        let received = sum_where(
            &movements,
            |movement| movement.amount.is_positive(),
            unit,
        );
        let closing = opening
            .checked_add(received)
            .and_then(|quantity| quantity.checked_sub(issued));
        lines.push(ReportLine {
            bin: bin.display_name().to_owned(),
            opening,
            issued,
            received,
            closing: closing
                .unwrap_or_else(|| Quantity::overflowed(unit, bin.id())),
        });
    }
    lines.sort_by(|left, right| {
        left.bin
            .cmp(&right.bin)
            .then(left.closing.cmp(&right.closing))
    });
    lines
}

/// Sums the amounts of the movements `keep` selects, converted to `unit`.
fn sum_where(
    movements: &[&Movement],
    keep: impl Fn(&Movement) -> bool,
    unit: Unit,
) -> Quantity {
    movements
        .iter()
        .copied()
        .filter(|movement| keep(movement))
        .map(|movement| movement.amount.convert_to(unit))
        .sum()
}

/// Groups the report lines by the first segment of their bin name, such as `aisle-3`.
pub fn group_by_kind(
    lines: &[ReportLine],
) -> BTreeMap<String, Vec<&ReportLine>> {
    let mut groups: BTreeMap<String, Vec<&ReportLine>> = BTreeMap::new();
    for line in lines {
        let kind = line
            .bin
            .split_once(':')
            .map_or(line.bin.as_str(), |(kind, _)| kind);
        groups.movement(kind.to_owned()).or_default().push(line);
    }
    groups
}

/// Renders the report as a plain-text table with one section per bin kind.
pub fn render(lines: &[ReportLine], period: &Period, unit: Unit) -> String {
    let mut out = String::new();
    writeln!(
        out,
        "Report for {} to {} in {}",
        period.start(),
        period.end(),
        unit.code()
    )
    .ok();
    for (kind, group) in group_by_kind(lines) {
        writeln!(out, "\n{kind} ({} bins)", group.len()).ok();
        for line in group {
            writeln!(
                out,
                "{:<32} {:>14} {:>14} {:>14} {:>14}",
                line.bin,
                line.opening,
                line.issued,
                line.received,
                line.closing
            )
            .ok();
        }
        let closing: Quantity = group
            .iter()
            .map(|line| line.closing)
            .fold(Quantity::zero(unit), Quantity::saturating_add);
        writeln!(
            out,
            "{:<32} {:>14}",
            format!("total {kind}"),
            closing.to_string_with_separators()
        )
        .ok();
    }
    out
}

/// Whether every bin of the report closes at the level the warehouse holds.
pub fn reconciles(
    warehouse: &Warehouse,
    lines: &[ReportLine],
    period: &Period,
) -> Result<(), Vec<String>> {
    let mismatches: Vec<String> = lines
        .iter()
        .filter(|line| {
            warehouse.level_of_named(&line.bin, period.end())
                != Some(line.closing)
        })
        .map(|line| {
            format!(
                "{} closes at {} but the warehouse holds a different level",
                line.bin, line.closing
            )
        })
        .collect();
    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(mismatches)
    }
}
