//! The readability fixtures of rewrapped prose: a paragraph of comments or of Markdown whose
//! line breaks moved reads once, in its new wrapping, with only the words that changed marked,
//! unless its shape, a tool or a line ending may read its lines, which then show in both
//! versions.

use indoc::{formatdoc, indoc};
use review_core::analysis::{EditKind, Proof, Unit};

use super::{review, rows};
use crate::config::DiffLayout;
use crate::rows::once::Script;
use crate::rows::once::tests::read_back;

/// What a file's change shows: its unified rows, the steps of its chunks' scripts that put one
/// gap for another without a change, layout and rewraps, and its units.
struct Shown {
    rows: Vec<String>,
    exempt: Vec<(EditKind, String, String)>,
    units: Vec<Unit>,
}

/// What `path` changed from `base` to `head` shows, each of its chunks checked to read back as
/// its two versions.
fn shown(path: &str, base: &str, head: &str) -> Shown {
    let (_dir, review) = review(&[(path, base)], &[(path, head)]);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    let units = view.diff().units.to_vec();
    let mut exempt = Vec::new();
    for chunk in units.iter().filter_map(Unit::chunk) {
        read_back(Script::of(chunk));
        exempt.extend(
            chunk
                .edits
                .iter()
                .filter(|edit| matches!(edit.kind, EditKind::Layout | EditKind::Rewrap))
                .map(|edit| {
                    (
                        edit.kind,
                        chunk.removed[edit.removed.clone()].to_owned(),
                        chunk.added[edit.added.clone()].to_owned(),
                    )
                }),
        );
    }
    Shown {
        rows: rows(view, path, DiffLayout::Unified),
        exempt,
        units,
    }
}

/// The steps of `path`'s change from `base` to `head` that put one gap for another, checked to
/// show both versions: its rows open with its old lines and hold new ones, and none is quiet.
fn both_versions(path: &str, base: &str, head: &str) -> Vec<(EditKind, String, String)> {
    let Shown { rows, exempt, .. } = shown(path, base, head);
    assert!(
        rows.first().is_some_and(|row| row.starts_with('-'))
            && rows.iter().any(|row| row.starts_with('+'))
            && rows.iter().all(|row| !row.starts_with('≈')),
        "{rows:#?}"
    );
    exempt
}

/// A rewrap of a comment's line break: `removed` put for `added`.
fn rewrap(removed: &str, added: &str) -> (EditKind, String, String) {
    (EditKind::Rewrap, removed.to_owned(), added.to_owned())
}

/// A comment only rewrapped reads once, marking nothing, as a change of its lines: its proof is
/// a rewrap, never formatting, so it never reads as a reformatting.
#[test]
fn a_rewrap_alone_shows_once_but_not_quietly() {
    let Shown {
        rows,
        exempt,
        units,
    } = shown(
        "lock.rs",
        indoc! {"
            /// Waits for the lock, giving up after a minute so a stuck holder never blocks
            /// the caller for good.
            fn wait() {}
        "},
        indoc! {"
            /// Waits for the lock, giving up after a minute so a
            /// stuck holder never blocks the caller for good.
            fn wait() {}
        "},
    );
    assert_eq!(
        rows,
        [
            "~ /// Waits for the lock, giving up after a minute so a",
            "~ /// stuck holder never blocks the caller for good.",
        ]
    );
    assert_eq!(exempt, [rewrap(" ", "\n/// "), rewrap("\n/// ", " ")]);
    let proofs: Vec<Proof> = units.iter().map(|unit| unit.proof).collect();
    assert_eq!(proofs, [Proof::Rewrap]);
}

/// A comment rewrapped with words changed reads once in its new wrapping, only those words
/// marked: one that a moved line break now stands before, in a Python comment, and a sentence
/// inserted before a comment's words, which it pushes onto the next line.
#[test]
fn a_rewrapped_comment_shows_once() {
    let Shown { rows, exempt, .. } = shown(
        "lock.py",
        indoc! {"
            import time


            # Waits for the lock, giving up after a minute so a
            # quiet holder never blocks the caller for good.
            def wait():
                time.sleep(1)
        "},
        indoc! {"
            import time


            # Waits for the lock, giving up after a minute so a sleepy holder
            # never blocks the caller for good.
            def wait():
                time.sleep(1)
        "},
    );
    assert_eq!(
        rows,
        [
            "~ # Waits for the lock, giving up after a minute so a {quiet}[sleepy] holder",
            "~ # never blocks the caller for good.",
        ]
    );
    assert_eq!(exempt, [rewrap("\n# ", " "), rewrap(" ", "\n# ")]);
    let Shown { rows, exempt, .. } = shown(
        "jobs.rs",
        indoc! {"
            /// Returns the ids of the jobs that started, most urgent first.
            fn start() {}
        "},
        indoc! {"
            /// A job whose queue runs its limit waits. Returns the ids of the jobs that
            /// started, most urgent first.
            fn start() {}
        "},
    );
    assert_eq!(
        rows,
        [
            "~ /// [A job whose queue runs its limit waits. ]Returns the ids of the jobs that",
            "~ /// started, most urgent first.",
        ]
    );
    assert_eq!(exempt, [rewrap(" ", "\n/// ")]);
}

/// Two words replaced across a line break show both versions, each marked.
#[test]
fn words_replaced_across_a_line_break_show_both_versions() {
    assert_eq!(
        shown(
            "lock.rs",
            indoc! {"
                /// Waits for the lock, giving up after a minute so a
                /// quiet holder never blocks the caller for good.
                fn wait() {}
            "},
            indoc! {"
                /// Waits for the lock, giving up after a minute so an idle holder
                /// never blocks the caller for good.
                fn wait() {}
            "},
        )
        .rows,
        [
            "- /// Waits for the lock, giving up after a minute so [a]",
            "- /// [quiet] holder never blocks the caller for good.",
            "+ /// Waits for the lock, giving up after a minute so [an idle] holder",
            "+ /// never blocks the caller for good.",
        ]
    );
}

/// A comment whose shape matters shows both versions, no line break put for a space: one whose
/// code moved a line break inside a literal between its fences, one whose list item was
/// rewrapped, and Markdown in a list or a quote, whose margins a rewrap may change.
#[test]
fn prose_with_a_shape_shows_both_versions() {
    let Shown { rows, exempt, .. } = shown(
        "lock.rs",
        indoc! {r#"
            /// Waits for the lock, giving up after a minute so a stuck holder never blocks
            /// the caller for good.
            ///
            /// ```
            /// let reason = "a stuck holder never
            /// blocks";
            /// ```
            fn wait() {}
        "#},
        indoc! {r#"
            /// Waits for the lock, giving up after a minute so a
            /// stuck holder never blocks the caller for good.
            ///
            /// ```
            /// let reason = "a stuck holder
            /// never blocks";
            /// ```
            fn wait() {}
        "#},
    );
    // Each version of the literal shows whole, its line break where that version has it.
    let unmarked: Vec<String> = rows
        .iter()
        .map(|row| row.replace(['[', ']', '{', '}'], ""))
        .collect();
    for line in [
        r#"- /// let reason = "a stuck holder never"#,
        r#"- /// blocks";"#,
        r#"+ /// let reason = "a stuck holder"#,
        r#"+ /// never blocks";"#,
    ] {
        assert!(unmarked.iter().any(|row| row == line), "{line}: {rows:#?}");
    }
    assert_eq!(exempt, []);
    let exempt = both_versions(
        "lock.rs",
        indoc! {"
            /// Waits for the lock:
            /// - giving up after a minute so a stuck holder never blocks the caller for good.
            fn wait() {}
        "},
        indoc! {"
            /// Waits for the lock:
            /// - giving up after a minute so a stuck holder never blocks
            ///   the caller for long.
            fn wait() {}
        "},
    );
    assert_eq!(exempt, []);
    for (base, head) in [
        (
            indoc! {"
                - The harbor office keeps a log of every vessel that enters or leaves the
                  harbor, and answers questions about it.
            "},
            indoc! {"
                - The harbormaster keeps a log of every vessel that enters or
                  leaves the harbor, and answers questions about it.
            "},
        ),
        (
            indoc! {"
                > The harbor office keeps a log of every vessel that enters or leaves the
                > harbor, and answers questions about it.
            "},
            indoc! {"
                > The harbormaster keeps a log of every vessel that enters or
                > leaves the harbor, and answers questions about it.
            "},
        ),
    ] {
        assert_eq!(both_versions("README.md", base, head), []);
    }
}

/// A comment a tool may read line by line shows both versions, no line break put for a space:
/// Go's generated-code marker broken across the lines of a group, doc comments in a Rust
/// macro, which reads each of their lines, a comment whose marker changed, and a block comment,
/// whose opener a rewrap may change.
#[test]
fn comments_a_tool_reads_show_both_versions() {
    let cases = [
        (
            "schema.go",
            indoc! {"
                // Code generated by the old tool. DO NOT EDIT.
                // Keep this file.

                package schema
            "},
            indoc! {"
                // Code generated by the new tool. DO NOT
                // EDIT. Keep this file.

                package schema
            "},
        ),
        (
            "lock.rs",
            indoc! {"
                items! {
                    /// Waits for the lock, giving up after a minute so a stuck holder never
                    /// blocks the caller for good.
                    fn wait() {}
                }
            "},
            indoc! {"
                items! {
                    /// Waits for the lock, giving up after a minute so a
                    /// stuck holder never blocks the caller for long.
                    fn wait() {}
                }
            "},
        ),
        (
            "lock.rs",
            indoc! {"
                // Waits for the lock, giving up after a minute so a stuck holder never blocks
                // the caller for good.
                fn wait() {}
            "},
            indoc! {"
                /// Waits for the lock, giving up after a minute so a
                /// stuck holder never blocks the caller for long.
                fn wait() {}
            "},
        ),
        (
            "lock.rs",
            indoc! {"
                /* Waits for the lock, giving up after a minute so a stuck holder never
                 * blocks the caller for good. */
                fn wait() {}
            "},
            indoc! {"
                /** Waits for the lock, giving up after a minute so a
                 * stuck holder never blocks the caller for good. */
                fn wait() {}
            "},
        ),
    ];
    for (path, base, head) in cases {
        assert_eq!(both_versions(path, base, head), [], "{path}: {head}");
    }
}

/// A break that is more than a space shows both versions, no line break put for a space: a
/// paragraph break inserted into a rewrapped comment, a Markdown hard line break added or
/// removed, and a line break moved into a link's title, which Rustdoc keeps.
#[test]
fn breaks_that_are_no_space_show_both_versions() {
    let exempt = both_versions(
        "lock.rs",
        indoc! {"
            /// Waits for the lock, giving up after a minute so a stuck holder never blocks
            /// the caller for good.
            fn wait() {}
        "},
        indoc! {"
            /// Waits for the lock, giving up after a minute.
            ///
            /// So a stuck holder never blocks the caller for long.
            fn wait() {}
        "},
    );
    assert_eq!(exempt, []);
    let paragraph = indoc! {"
        The harbor office keeps a log of every vessel that enters or leaves the
        harbor, and answers questions about it.
    "};
    let hard = formatdoc! {"
        The harbormaster keeps a log of every vessel that enters or{spaces}
        leaves the harbor, and answers questions about it.
    ", spaces = "  "};
    assert_eq!(both_versions("README.md", paragraph, &hard), []);
    let backslash = indoc! {r"
        The harbormaster keeps a log of every vessel that enters or\
        leaves the harbor, and answers questions about it.
    "};
    assert_eq!(both_versions("README.md", backslash, paragraph), []);
    // The link is one word, so the line break inside its title shows; only the line break
    // between the two sentences is a rewrap.
    let exempt = both_versions(
        "guide.rs",
        indoc! {r#"
            /// The guide is [here](/docs "Fast default mode").
            /// It returns early.
            fn guide() {}
        "#},
        indoc! {r#"
            /// The guide is [here](/docs "Fast
            /// default mode"). It returns promptly.
            fn guide() {}
        "#},
    );
    assert_eq!(exempt, [rewrap("\n/// ", " ")]);
}

/// A line break put between two words that touched shows both versions: the line it breaks
/// keeps its words, so shown once it would end where the old line went on.
#[test]
fn a_break_between_touching_words_shows_both_versions() {
    let exempt = both_versions(
        "timer.rs",
        indoc! {"
            /// The timer is fast.Then it stops.
            fn timer() {}
        "},
        indoc! {"
            /// The timer is fast.
            /// Then it stops.
            fn timer() {}
        "},
    );
    assert_eq!(exempt, []);
}

/// A rewrap that changes a line ending shows both versions, no line break put for a space: the
/// whole paragraph's, one that moved with a line break, and the final newline.
#[test]
fn a_changed_line_ending_shows_both_versions() {
    let crlf = |text: &str| text.replace('\n', "\r\n");
    let paragraph = indoc! {"
        The harbor office keeps a log of every vessel that enters or leaves the
        harbor, and answers questions about it.
    "};
    let rewrapped = indoc! {"
        The harbormaster keeps a log of every vessel that enters or
        leaves the harbor, and answers questions about it.
    "};
    assert_eq!(both_versions("README.md", &crlf(paragraph), rewrapped), []);
    assert_eq!(
        both_versions("README.md", paragraph, rewrapped.trim_end()),
        []
    );
    // The first line break turns CRLF as it moves, and a word changes.
    let head = [crlf("Alpha\n"), "beta gamma revised.\n".to_owned()].concat();
    assert_eq!(
        both_versions(
            "README.md",
            indoc! {"
                Alpha beta
                gamma delta.
            "},
            &head
        ),
        []
    );
    let head = [
        crlf("/// Alpha\n"),
        "/// beta gamma revised.\n".to_owned(),
        "fn alpha() {}\n".to_owned(),
    ]
    .concat();
    assert_eq!(
        both_versions(
            "alpha.rs",
            indoc! {"
                /// Alpha beta
                /// gamma delta.
                fn alpha() {}
            "},
            &head
        ),
        []
    );
}
