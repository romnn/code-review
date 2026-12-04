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
