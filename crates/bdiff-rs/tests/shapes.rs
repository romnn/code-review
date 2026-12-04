//! The shapes of change the paper names, each as BDiff explains it.

use bdiff_rs::{Config, diff};
use indoc::indoc;

/// A file of `lines`, each ended.
fn text(lines: &[&str]) -> String {
    lines.join("\n") + "\n"
}

/// The script's lines as the paper's tool writes them.
fn script(before: &str, after: &str) -> Vec<String> {
    diff(before, after, &Config::default())
        .to_string()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn an_unchanged_file_has_no_actions() {
    let text = indoc! {"
        alpha
        beta
    "};
    assert_eq!(script(text, text), Vec::<String>::new());
}

/// A function moved past another reads as the shorter block moving, and an edit as an update
/// where it stands.
#[test]
fn a_moved_block_is_one_move() {
    let before = indoc! {"
        def first():
            return 1

        def second(values):
            total = 0
            for value in values:
                total += value
            return total

        def third():
            return 3
    "};
    let after = indoc! {"
        def first():
            return 1

        def third():
            return 3

        def second(values):
            total = 0
            for value in values:
                total += value * 2
            return total
    "};
    assert_eq!(
        script(before, after),
        [
            "Move a 2-line block from line 10 to line 4",
            "Insert line 6",
            "Update line 7 to line 10",
            "Delete line 9"
        ]
    );
}

/// A block written again with some lines changed is a copy with updates inside it, and its
/// source stays.
#[test]
fn a_copied_block_is_a_copy() {
    let before = indoc! {"
        fn area(width: u32, height: u32) -> u32 {
            width * height
        }

        fn main() {
            area(2, 3);
        }
    "};
    let after = indoc! {"
        fn area(width: u32, height: u32) -> u32 {
            width * height
        }

        fn volume(width: u32, height: u32, depth: u32) -> u32 {
            width * height * depth
        }

        fn main() {
            area(2, 3);
        }
    "};
    assert_eq!(
        script(before, after),
        [
            "Copy a 4-line block from line 1 to line 5",
            "  Update line 1 to line 5",
            "  Update line 2 to line 6"
        ]
    );
}

/// A line wrapped onto two is a split, and the reverse a merge, whatever the indentation of
/// the pieces.
#[test]
fn a_wrapped_line_is_a_split_and_an_unwrapped_one_a_merge() {
    let one = indoc! {"
        start()
        result = compute(alpha, beta, gamma)
        finish()
    "};
    let two = indoc! {"
        start()
        result = compute(
            alpha, beta, gamma)
        finish()
    "};
    assert_eq!(script(one, two), ["Split line 2 to lines 2-3"]);
    assert_eq!(script(two, one), ["Merge lines 2-3 to line 2"]);
}

/// Lines edited where they stand are updates, never a block moved onto itself.
#[test]
fn lines_edited_in_place_are_updates() {
    let before = indoc! {"
        header
        let width = 10;
        let height = 20;
        let depth = 30;
        footer
    "};
    let after = indoc! {"
        header
        let width = 11;
        let height = 21;
        let depth = 31;
        footer
    "};
    assert_eq!(
        script(before, after),
        [
            "Update line 2 to line 2",
            "Update line 3 to line 3",
            "Update line 4 to line 4"
        ]
    );
}

/// A block needs two lines of code, so one line that moved is deleted and inserted.
#[test]
fn one_line_is_no_block() {
    let before = indoc! {"
        alpha
        beta
        gamma
        delta
        epsilon
    "};
    let after = indoc! {"
        beta
        gamma
        delta
        epsilon
        alpha
    "};
    assert_eq!(script(before, after), ["Delete line 1", "Insert line 5"]);
}

/// A block maps line for line, so a block moved with a line inserted into it is two moves.
#[test]
fn a_block_moved_with_an_insertion_is_two_moves() {
    let before = indoc! {"
        def keep(): pass
        config = load_settings(path)
        server = start_server(config)
        register_handlers(server)
        server.serve_forever()
        def other(): pass
        def more(): pass
    "};
    let after = indoc! {"
        def keep(): pass
        def other(): pass
        def more(): pass
        config = load_settings(path)
        server = start_server(config)
        log_startup(server)
        register_handlers(server)
        server.serve_forever()
    "};
    assert_eq!(
        script(before, after),
        [
            "Move a 2-line block from line 2 to line 4",
            "Insert line 6",
            "Move a 2-line block from line 4 to line 7"
        ]
    );
}

/// A block that only changed its indentation is a move in place, shallower here.
#[test]
fn a_dedented_block_moves_left() {
    let before = indoc! {"
        if ready:
            send(message)
            log(message)
        done()
    "};
    let after = indoc! {"
        send(message)
        log(message)
        done()
    "};
    assert_eq!(
        script(before, after),
        [
            "Delete line 1",
            "Move a 2-line block from line 2 to line 1 with moving left 4 whitespaces"
        ]
    );
}

/// Lines whose only change is whitespace that is not their indentation, such as trailing spaces
/// or a tab for as many spaces, are updates where they stand, never a block moved onto itself.
#[test]
fn whitespace_changed_in_place_is_updates() {
    // Written line by line, so the trailing spaces and tabs show.
    let before = text(&[
        "def first():",
        "    return 1   ",
        "def second():",
        "    return 2  ",
    ]);
    let after = text(&[
        "def first():",
        "    return 1",
        "def second():",
        "    return 2",
    ]);
    assert_eq!(
        script(&before, &after),
        ["Update line 2 to line 2", "Update line 4 to line 4"]
    );
    let spaces = text(&["if ready:", "    send()", "    log()"]);
    let tabs = text(&["if ready:", "\tsend()", "\tlog()"]);
    assert_eq!(
        script(&spaces, &tabs),
        ["Update line 2 to line 2", "Update line 3 to line 3"]
    );
}

/// The paper's weight only breaks ties: a block that moved as it was wins over a nearer one
/// that needs an update, however far away it moved from.
#[test]
fn a_weight_never_outweighs_a_saving() {
    let block: Vec<String> = (0..200).map(|line| format!("step_{line}(state)")).collect();
    let mut edited = block.clone();
    edited[100] = "step_100(other_state)".to_owned();
    let filler: Vec<String> = (0..11_000).map(|line| format!("filler_{line}()")).collect();
    let before: Vec<String> = ["start()".to_owned()]
        .into_iter()
        .chain(edited)
        .chain(filler.iter().cloned())
        .chain(block.iter().cloned())
        .collect();
    // Both sources go, and the block arrives re-indented, so the diff keeps neither in place.
    let after: Vec<String> = ["start()".to_owned(), "inserted()".to_owned()]
        .into_iter()
        .chain(block.iter().map(|line| format!("    {line}")))
        .chain(filler)
        .collect();
    let script = script(&(before.join("\n") + "\n"), &(after.join("\n") + "\n"));
    let moves: Vec<&String> = script
        .iter()
        .filter(|action| action.starts_with("Move"))
        .collect();
    assert_eq!(
        moves,
        ["Move a 200-line block from line 11202 to line 3 with moving right 4 whitespaces"]
    );
}
