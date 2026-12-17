//! cr's own part of highlighting: the scopes, which share the blob's deadline with the
//! highlighting, the size limit, the CPU budget, and the third-party notices of what illumine
//! embeds.
//! illumine's own tests cover the highlighting itself.

use std::time::Duration;

use indoc::indoc;

use super::*;

/// A deadline no test reaches, so debug builds' slowness never turns highlights plain.
fn far() -> Deadline<'static> {
    Deadline::after(Duration::from_secs(600))
}

/// A small Rust file with two scopes.
const LEDGER: &str = indoc! {"
    impl Ledger {
        fn apply(&mut self) {
            self.n += 1;
        }
    }
"};

/// The scopes and the highlighting share the file's deadline: one that has passed leaves the
/// breadcrumbs and the lines empty and says it ran out, while the same file within its budget
/// has both.
#[test]
fn a_spent_budget_leaves_the_breadcrumbs_empty() {
    let resolved = resolve("lib.rs", LEDGER);
    let spent = highlight_until(&resolved, LEDGER, Deadline::after(Duration::ZERO));
    assert!(spent.scopes.scopes().is_empty(), "{:?}", spent.scopes);
    assert!(spent.lines.iter().all(Vec::is_empty), "{:?}", spent.lines);
    assert!(spent.out_of_time);
    let whole = highlight_until(&resolved, LEDGER, far());
    assert_eq!(whole.scopes.scopes().len(), 2);
    assert!(whole.lines.iter().any(|line| !line.is_empty()));
    assert!(!whole.out_of_time);
}

/// Scopes that run out of time say so even where nothing else highlights.
#[test]
fn scopes_that_run_out_say_so() {
    let resolved = Resolved {
        syntax: Syntax::Plain,
        scopes: Some(Proof::Rust),
    };
    let spent = highlight_until(&resolved, LEDGER, Deadline::after(Duration::ZERO));
    assert!(spent.scopes.scopes().is_empty(), "{:?}", spent.scopes);
    assert!(spent.out_of_time);
}

/// The budget counts the highlighting thread's CPU time, so time the thread spends waiting, as
/// on a machine busy with other work, never runs it out.
#[test]
fn waiting_does_not_spend_the_budget() {
    let resolved = resolve("lib.rs", LEDGER);
    // Highlight once first, so the second run does not pay for loading the language.
    assert!(!highlight_until(&resolved, LEDGER, far()).out_of_time);
    let budget = Duration::from_millis(250);
    let deadline = Deadline::after(budget);
    std::thread::sleep(2 * budget);
    let syntax = highlight_until(&resolved, LEDGER, deadline);
    assert!(!syntax.out_of_time);
    assert_eq!(syntax.scopes.scopes().len(), 2);
    assert!(syntax.lines.iter().any(|line| !line.is_empty()));
}

/// A deeply nested file, such as a notebook of 100,000 nested arrays, highlights on a worker
/// with a 2 MiB stack without overflowing it.
///
/// It runs under the real budget, since highlighting a file this deep in full takes minutes in a
/// debug build.
/// A slow machine can spend the scopes' share of it before they finish, which leaves them empty
/// by design, so the test checks them only when they finished; review-core's own test walks such
/// a tree in full.
#[test]
fn deep_nesting_highlights_without_overflowing_the_stack() {
    let depth = 100_000;
    let text = format!(r#"{{"cells": {}{}}}"#, "[".repeat(depth), "]".repeat(depth));
    let syntax = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || analyze("deep.ipynb", &text))
        .unwrap()
        .join()
        .expect("highlighting returns instead of overflowing the stack");
    let labels: Vec<&str> = syntax
        .scopes
        .scopes()
        .iter()
        .map(|scope| scope.label.as_str())
        .collect();
    assert!(
        labels.is_empty() || labels == ["cells"],
        "scopes are all or nothing: {labels:?}"
    );
}

/// The scopes are the formatting proof's language whose grammar the resolved language links,
/// kept through languages that share one: JSON with comments and JSON-LD have JSON's, hellnah's
/// policies TOML's, and Markdown, templates and the files illumine's other grammars or bat
/// highlight have none.
#[test]
fn scopes_follow_the_resolved_languages_grammar() {
    let scopes = |path: &str| resolve(path, "{}").scopes;
    // Linked grammars, also under another language's name
    assert_eq!(scopes("src/lib.rs"), Some(Proof::Rust));
    assert_eq!(scopes("web/app.jsx"), Some(Proof::JavaScript));
    assert_eq!(scopes("web/package.json"), Some(Proof::Json));
    assert_eq!(scopes("web/tsconfig.json"), Some(Proof::Json));
    assert_eq!(scopes("web/context.jsonld"), Some(Proof::Json));
    assert_eq!(scopes("hellnah/policy.toml"), Some(Proof::Toml));
    // No named scopes
    assert_eq!(scopes("README.md"), None);
    assert_eq!(scopes("config.json.j2"), None);
    assert_eq!(scopes("chart/templates/deployment.yaml"), None);
    assert_eq!(scopes("build.sh"), None);
    assert_eq!(scopes("Main.kt"), None);
}

/// A text over the most the engine reads as text stays plain, without scopes.
#[test]
fn a_text_over_the_limit_stays_plain() {
    let limit = usize::try_from(review_core::git::MAX_TEXT_BLOB_BYTES).unwrap();
    let text = "fn a() {}\n".repeat(limit / 10 + 1);
    let syntax = highlight_until(&resolve("big.rs", &text), &text, far());
    assert_eq!(syntax, SideSyntax::default());
}

/// A near-8 MiB file, the most the engine reads as text, stays within the budget; run in
/// release with `--run-ignored only` on an otherwise idle machine, where the wall time it
/// measures is about the CPU time the budget counts.
#[test]
#[ignore = "release only: a debug build says nothing about the budget"]
fn a_near_limit_file_keeps_to_the_budget() {
    let unit = indoc! {r#"
        /// Applies one entry.
        pub fn apply(ledger: &mut Ledger, entry: Entry) -> Result<(), Error> {
            let amount = entry.amount.checked_mul(100).ok_or(Error::Overflow)?;
            ledger.total += amount; // "text" 'c' 42
            Ok(())
        }
    "#};
    let limit = usize::try_from(review_core::git::MAX_TEXT_BLOB_BYTES).unwrap();
    let text = unit.repeat((limit - 1024) / unit.len());
    let started = std::time::Instant::now();
    let syntax = highlight_until(&resolve("big.rs", &text), &text, far());
    let elapsed = started.elapsed();
    eprintln!(
        "{} bytes in {elapsed:?}, {} lines highlighted",
        text.len(),
        syntax.lines.iter().filter(|line| !line.is_empty()).count()
    );
    assert!(
        elapsed < BUDGET + Duration::from_secs(1),
        "took {elapsed:?}"
    );
}

/// The repository's `THIRD-PARTY-SYNTAXES`, which release archives ship next to `cr`.
const THIRD_PARTY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../THIRD-PARTY-SYNTAXES");

/// The committed `THIRD-PARTY-SYNTAXES` holds illumine's notices of what `cr` embeds through it:
/// Helix's queries, tree-house, the tree-sitter runtime and grammars, bat's syntaxes and the
/// palettes; run `task third-party` to write it again after illumine changes them.
#[test]
fn third_party_syntaxes_are_acknowledged() {
    let expected = illumine::notices();
    // Written only when asked, from the task.
    if std::env::var_os("REVIEW_WRITE_THIRD_PARTY").is_some() {
        std::fs::write(THIRD_PARTY, &expected).unwrap();
    }
    let committed = std::fs::read_to_string(THIRD_PARTY).unwrap_or_default();
    assert!(
        committed == expected,
        "THIRD-PARTY-SYNTAXES is stale; run `task third-party`"
    );
}
