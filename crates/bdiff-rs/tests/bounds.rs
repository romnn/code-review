//! Inputs that would make an unbounded diff slow or large finish, explaining less of them.

use bdiff_rs::{Action, Config, diff};
use indoc::{formatdoc, indoc};

/// A thousand copies of a line, each edited the same way, are too many alike pairs to weigh:
/// they are deleted and inserted, quickly.
#[test]
fn a_dense_hunk_is_deleted_and_inserted() {
    let before = "value = 1\n".repeat(1024);
    let after = "value = 2\n".repeat(1024);
    let script = diff(&before, &after, &Config::default());
    let deleted = script
        .actions
        .iter()
        .filter(|action| matches!(action, Action::Delete { .. }))
        .count();
    let inserted = script
        .actions
        .iter()
        .filter(|action| matches!(action, Action::Insert { .. }))
        .count();
    assert_eq!((deleted, inserted), (1024, 1024));
}

/// Twenty thousand copies of a line, and the same lines added again re-indented, finish
/// without weighing every pair of them.
#[test]
fn repeated_lines_finish() {
    let before = "push(item)\n".repeat(20_000);
    let after = format!("{before}{}", "    push(item)\n".repeat(20_000));
    let script = diff(&before, &after, &Config::default());
    assert_eq!(script.actions.len(), 20_000);
}

/// Lines of a megabyte are alike only when their code is the same.
#[test]
fn a_huge_line_compares_only_exactly() {
    let line = "x".repeat(1_000_000);
    let before = formatdoc! {"
        {line}a
        end
    "};
    let after = formatdoc! {"
        {line}b
        end
    "};
    let script = diff(&before, &after, &Config::default());
    assert_eq!(
        script.actions,
        [Action::Delete { left: 0 }, Action::Insert { right: 0 }]
    );
}

/// A context as large as a file can be reaches its ends without overflowing.
#[test]
fn a_whole_file_context_reaches_its_ends() {
    let config = Config {
        context_lines: usize::MAX,
        ..Config::default()
    };
    let before = indoc! {"
        a
        keep
        b
    "};
    let after = indoc! {"
        a
        keep
        c
    "};
    let script = diff(before, after, &config);
    assert_eq!(script.actions.len(), 2);
}

/// Many lines stripped of trailing spaces where they stand, too many alike pairs to weigh as
/// updates, are deleted and inserted, never copied onto themselves.
#[test]
fn a_dense_hunk_is_never_copied_onto_itself() {
    let call = |line: usize| format!("enqueue_inventory_record_for_processing(value_{line:02});");
    let before = (0..65)
        .map(|line| call(line) + "  ")
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let after = (0..65).map(call).collect::<Vec<_>>().join("\n") + "\n";
    let script = diff(&before, &after, &Config::default());
    assert!(
        script
            .actions
            .iter()
            .all(|action| matches!(action, Action::Delete { .. } | Action::Insert { .. })),
        "{script}"
    );
}

/// A reversed, re-indented copy of many alike lines, each with one exact seed on a diagonal of
/// its own, grows its blocks within a budget.
#[test]
fn reversed_alike_lines_finish() {
    let calls: Vec<String> = (0..20_000)
        .map(|line| format!("register_handler_for_event(event_{line:05});"))
        .collect();
    let before = calls.join("\n") + "\n";
    let after = before.clone()
        + &calls
            .iter()
            .rev()
            .map(|call| format!("    {call}"))
            .collect::<Vec<_>>()
            .join("\n")
        + "\n";
    let script = diff(&before, &after, &Config::default());
    assert!(script.actions.len() >= 20_000);
}

/// Contexts of long lines joined are alike only when they are the same, however large the
/// context.
#[test]
fn a_long_context_is_compared_only_exactly() {
    let config = Config {
        context_lines: usize::MAX,
        ..Config::default()
    };
    let long: Vec<String> = (0..50)
        .map(|line| {
            (0..2_000u32)
                .filter_map(|offset| char::from_u32(0x4e00 + line * 2_000 + offset))
                .collect()
        })
        .collect();
    let block = ["alpha_value = compute(1)", "beta_value = compute(2)"];
    let before = [long.as_slice(), &block.map(str::to_owned)]
        .concat()
        .join("\n")
        + "\n";
    let after = [
        &block.map(str::to_owned),
        long.as_slice(),
        &block.map(str::to_owned),
    ]
    .concat()
    .join("\n")
        + "\n";
    let script = diff(&before, &after, &Config::default());
    let wide = diff(&before, &after, &config);
    assert_eq!(script.actions.len(), wide.actions.len());
}
