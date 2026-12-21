//! The readability fixtures of rewrapped prose: a paragraph of comments or of Markdown whose
//! line breaks moved reads once, in its new wrapping, with only the words that changed marked,
//! unless its shape, a tool or a line ending may read its lines, which then show in both
//! versions.

use indoc::{formatdoc, indoc};
use review_core::analysis::{Proof, Unit};

use super::{review, rows};
use crate::config::DiffLayout;
use crate::rows::once::Script;
use crate::rows::once::tests::read_back;

/// The unified rows of `path` changed from `base` to `head`, each of its chunks checked to read
/// back as its two versions, and its units.
fn shown(path: &str, base: &str, head: &str) -> (Vec<String>, Vec<Unit>) {
    let (_dir, review) = review(&[(path, base)], &[(path, head)]);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    let units = view.diff().units.to_vec();
    for chunk in units.iter().filter_map(Unit::chunk) {
        read_back(Script::of(chunk));
    }
    (rows(view, path, DiffLayout::Unified), units)
}

/// The unified rows of `path` changed from `base` to `head`.
fn rows_of(path: &str, base: &str, head: &str) -> Vec<String> {
    shown(path, base, head).0
}

/// A comment rewrapped with a word changed reads once in its new wrapping, only that word
/// marked: a TypeScript doc comment, a Python comment, and a sentence inserted before a
/// comment's words, which it pushes onto the next line.
#[test]
fn a_rewrapped_comment_shows_once() {
    assert_eq!(
        rows_of(
            "price.ts",
            indoc! {"
                /**
                 * Formats a price in the shop's currency, rounding half to even so totals
                 * add up across a basket.
                 */
                export function price() {}
            "},
            indoc! {"
                /**
                 * Formats a price in the buyer's currency, rounding half to
                 * even so totals add up across a basket.
                 */
                export function price() {}
            "},
        ),
        [
            "~  * Formats a price in the {shop}[buyer]'s currency, rounding half to",
            "~  * even so totals add up across a basket.",
        ]
    );
    assert_eq!(
        rows_of(
            "lock.py",
            indoc! {"
                import time


                # Waits for the lock, giving up after a minute so a stuck holder never blocks
                # the caller for good.
                def wait():
                    time.sleep(1)
            "},
            indoc! {"
                import time


                # Waits for the lock, giving up after a minute so a
                # stuck holder never blocks the caller for long.
                def wait():
                    time.sleep(1)
            "},
        ),
        [
            "~ # Waits for the lock, giving up after a minute so a",
            "~ # stuck holder never blocks the caller for {good.}[long.]",
        ]
    );
    assert_eq!(
        rows_of(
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
        ),
        [
            "~ /// [A job whose queue runs its limit waits. ]Returns the ids of the jobs that",
            "~ /// started, most urgent first.",
        ]
    );
}

/// A comment only rewrapped reads once, marking nothing, as a change of its lines: its proof is
/// a rewrap, never formatting, so it never reads as a reformatting.
#[test]
fn a_rewrap_alone_shows_once_but_not_quietly() {
    let (rows, units) = shown(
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
    let proofs: Vec<Proof> = units.iter().map(|unit| unit.proof).collect();
    assert_eq!(proofs, [Proof::Rewrap]);
}

/// A word changed where a line broke is marked: one that a moved line break now stands
/// before reads once, and two replaced across a line break show both versions, each marked.
#[test]
fn a_word_changed_at_a_line_break_is_marked() {
    assert_eq!(
        rows_of(
            "lock.rs",
            indoc! {"
                /// Waits for the lock, giving up after a minute so a
                /// quiet holder never blocks the caller for good.
                fn wait() {}
            "},
            indoc! {"
                /// Waits for the lock, giving up after a minute so a sleepy holder
                /// never blocks the caller for good.
                fn wait() {}
            "},
        ),
        [
            "~ /// Waits for the lock, giving up after a minute so a {quiet}[sleepy] holder",
            "~ /// never blocks the caller for good.",
        ]
    );
    assert_eq!(
        rows_of(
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
        ),
        [
            "- /// Waits for the lock, giving up after a minute so [a]",
            "- /// [quiet] holder never blocks the caller for good.",
            "+ /// Waits for the lock, giving up after a minute so [an idle] holder",
            "+ /// never blocks the caller for good.",
        ]
    );
}

/// A Markdown paragraph in a quote reads once, its quote markers the margin of its lines.
#[test]
fn a_rewrapped_quote_shows_once() {
    assert_eq!(
        rows_of(
            "NOTES.md",
            indoc! {"
                # Notes

                > The harbor office keeps a log of every vessel that enters or leaves the
                > harbor, and answers questions about it.
            "},
            indoc! {"
                # Notes

                > The harbormaster keeps a log of every vessel that enters or
                > leaves the harbor, and answers questions about it.
            "},
        ),
        [
            "~ > The {harbor office}[harbormaster] keeps a log of every vessel that enters or",
            "~ > leaves the harbor, and answers questions about it.",
        ]
    );
}

/// A comment whose shape matters shows both versions: one holding a fenced or an indented code
/// block or a list item, and a Markdown list item whose line lost the indentation that kept it
/// under the item.
#[test]
fn prose_with_a_shape_shows_both_versions() {
    let base = indoc! {"
        /// Waits for the lock, giving up after a minute so a stuck holder never blocks
        /// the caller for good.
        ///
        {block}
        fn wait() {}
    "};
    let head = indoc! {"
        /// Waits for the lock, giving up after a minute so a
        /// stuck holder never blocks the caller for long.
        ///
        {block}
        fn wait() {}
    "};
    let with_block = |block: &str| {
        let (base, head) = (
            base.replace("{block}", block),
            head.replace("{block}", block),
        );
        rows_of("lock.rs", &base, &head)
    };
    let expected = [
        "- /// Waits for the lock, giving up after a minute so a[ stuck holder never blocks]",
        "- /// the caller for [good].",
        "+ /// Waits for the lock, giving up after a minute so a",
        "+ /// [stuck holder never blocks ]the caller for [long].",
    ];
    assert_eq!(
        with_block(indoc! {"
            /// ```
            /// wait();
            /// ```"}),
        expected
    );
    assert_eq!(with_block("///     wait();"), expected);
    assert_eq!(
        rows_of(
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
        ),
        [
            "- /// - giving up after a minute so a stuck holder never blocks\
             [ the caller for good.]",
            "+ /// - giving up after a minute so a stuck holder never blocks",
            "+ ///   the caller for long.",
        ]
    );
    assert_eq!(
        rows_of(
            "README.md",
            indoc! {"
                - The harbor office keeps a log of every vessel that enters or leaves the
                  harbor, and answers questions about it.
            "},
            indoc! {"
                - The harbormaster keeps a log of every vessel that enters or
                leaves the harbor, and answers questions about it.
            "},
        ),
        [
            "- - The [harbor office] keeps a log of every vessel that enters or leaves the",
            "-   harbor, and answers questions about it.",
            "+ - The [harbormaster] keeps a log of every vessel that enters or",
            "+ leaves the harbor, and answers questions about it.",
        ]
    );
}

/// A comment a tool may read line by line shows both versions: Go's generated-code marker
/// broken across lines, a doc comment inside a Rust macro, which sees each of its lines, and a
/// comment whose marker changed.
#[test]
fn comments_a_tool_reads_show_both_versions() {
    assert_eq!(
        rows_of(
            "schema.go",
            indoc! {"
                // Code generated by schemagen from schema.json. DO NOT EDIT.

                package schema
            "},
            indoc! {"
                // Code generated by schemagen from schema.json. DO NOT
                // EDIT.

                package schema
            "},
        ),
        [
            "- // Code generated by schemagen from schema.json. DO NOT[ EDIT.]",
            "+ // Code generated by schemagen from schema.json. DO NOT",
            "+ // EDIT.",
        ]
    );
    assert_eq!(
        rows_of(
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
        [
            "-     /// Waits for the lock, giving up after a minute so a[ stuck holder never]",
            "-     /// blocks the caller for [good].",
            "+     /// Waits for the lock, giving up after a minute so a",
            "+     /// [stuck holder never ]blocks the caller for [long].",
        ]
    );
    assert_eq!(
        rows_of(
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
        [
            "- // Waits for the lock, giving up after a minute so a[ stuck holder never blocks]",
            "- // the caller for good.",
            "+ //[/] Waits for the lock, giving up after a minute so a",
            "+ /// stuck holder never blocks the caller for long.",
        ]
    );
}

/// A break that is more than a space shows both versions: a paragraph break inserted into a
/// rewrapped comment, and a Markdown hard line break added or removed.
/// A paragraph break that moves between two chunks shows the words it moved where they left and
/// where they arrived.
#[test]
fn breaks_that_are_no_space_show_both_versions() {
    assert_eq!(
        rows_of(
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
        ),
        [
            "- /// Waits for the lock, giving up after a minute[ so a stuck holder never blocks]",
            "- /// the caller for [good].",
            "+ /// Waits for the lock, giving up after a minute[.]",
            "+ ///",
            "+ /// [So a stuck holder never blocks ]the caller for [long].",
        ]
    );
    assert_eq!(
        rows_of(
            "lock.rs",
            indoc! {"
                /// Waits for the lock, giving up after a minute.
                ///
                /// So a stuck holder never blocks the caller for good.
                fn wait() {}
            "},
            indoc! {"
                /// Waits for the lock, giving up after a minute. So a
                ///
                /// stuck holder never blocks the caller for long.
                fn wait() {}
            "},
        ),
        [
            "~ /// Waits for the lock, giving up after a minute.[ So a]",
            "- /// [So a ]stuck holder never blocks the caller for [good].",
            "+ /// stuck holder never blocks the caller for [long].",
        ]
    );
    let paragraph = indoc! {"
        The harbor office keeps a log of every vessel that enters or leaves the
        harbor, and answers questions about it.
    "};
    let hard = formatdoc! {"
        The harbormaster keeps a log of every vessel that enters or{spaces}
        leaves the harbor, and answers questions about it.
    ", spaces = "  "};
    assert_eq!(
        rows_of("README.md", paragraph, &hard),
        [
            "- The [harbor office] keeps a log of every vessel that enters or leaves the",
            "- harbor, and answers questions about it.",
            "+ The [harbormaster] keeps a log of every vessel that enters or  ",
            "+ leaves the harbor, and answers questions about it.",
        ]
    );
    assert_eq!(
        rows_of(
            "README.md",
            indoc! {r"
                The harbormaster keeps a log of every vessel that enters or\
                leaves the harbor, and answers questions about it.
            "},
            paragraph,
        ),
        [
            r"- The [harbormaster] keeps a log of every vessel that enters or[\]",
            "- leaves the harbor, and answers questions about it.",
            "+ The [harbor office] keeps a log of every vessel that enters or leaves the",
            "+ harbor, and answers questions about it.",
        ]
    );
}

/// A rewrap that changes a line ending, or the final newline, shows both versions.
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
    let expected = [
        "- The [harbor office] keeps a log of every vessel that enters or leaves the",
        "- harbor, and answers questions about it.",
        "+ The [harbormaster] keeps a log of every vessel that enters or",
        "+ leaves the harbor, and answers questions about it.",
    ];
    assert_eq!(rows_of("README.md", &crlf(paragraph), rewrapped), expected);
    assert_eq!(
        rows_of("README.md", paragraph, rewrapped.trim_end()),
        expected
    );
    // The comment's last line turns LF.
    let head = [
        crlf("/// Waits for the lock, giving up after a minute so a\n"),
        "/// stuck holder never blocks the caller for long.\n".to_owned(),
        crlf("fn wait() {}\n"),
    ]
    .concat();
    assert_eq!(
        rows_of(
            "lock.rs",
            &crlf(indoc! {"
                /// Waits for the lock, giving up after a minute so a stuck holder never blocks
                /// the caller for good.
                fn wait() {}
            "}),
            &head,
        ),
        [
            "- /// Waits for the lock, giving up after a minute so a stuck holder never blocks",
            "- /// the caller for [good].",
            "+ /// Waits for the lock, giving up after a minute so a",
            "+ /// stuck holder never blocks the caller for [long].",
        ]
    );
}
