//! The performance budget: a 50,000-line diff is analyzed in under a second in release mode, and
//! a diff that moves many repeated blocks across files stays within its bounds.

use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use color_eyre::eyre;
use indoc::{formatdoc, indoc, writedoc};
use review_core::analysis::analyze;
use review_core::{Capture, ObjectId, Repo, Review, ReviewTarget};

use crate::common::TestRepo;

/// Generates a Rust file of `lines` lines; `variant` changes three of every six lines.
fn generated_file(file: usize, lines: usize, variant: bool) -> String {
    let mut text = String::new();
    let mut line = 0;
    let mut function = 0;
    let (label, extra) = if variant {
        ("changed", " + 1")
    } else {
        ("original", "")
    };
    while line + 6 <= lines {
        // Writing to a `String` cannot fail.
        writedoc!(
            text,
            "
                pub fn file{file}_function{function}(input: u64) -> u64 {{
                    let scaled = input * {function}{extra};
                    let label = \"{label} {file} {function}\";
                    let offset = scaled + {line}{extra};
                    offset ^ label.len() as u64
                }}
            "
        )
        .ok();
        line += 6;
        function += 1;
    }
    text
}

/// Clones the fixture to `target` with branches `perf-base` and `perf-head`, so front ends can
/// open the same diff with the range `origin/perf-base..origin/perf-head`.
fn export_fixture(repo: &TestRepo, base: &str, head: &str, target: &Path) -> eyre::Result<()> {
    repo.git(&["branch", "--force", "perf-base", base])?;
    repo.git(&["branch", "--force", "perf-head", head])?;
    if target.exists() {
        std::fs::remove_dir_all(target)?;
    }
    let target = target
        .to_str()
        .ok_or_else(|| eyre::eyre!("the fixture path is not UTF-8"))?;
    let source = repo
        .path()
        .to_str()
        .ok_or_else(|| eyre::eyre!("the repository path is not UTF-8"))?;
    repo.git(&["clone", "--quiet", source, target])?;
    Ok(())
}

/// Analyzes a diff with 25 files of 2,400 lines each where half of all lines change, for
/// 60,000 changed lines in total (30,000 removed and 30,000 added), and reports the time.
///
/// Run in release mode with `cargo nextest run --release --run-ignored only -E 'test(perf)'`.
/// With `REVIEW_PERF_FIXTURE_DIR` set, the repository is also cloned there for front-end
/// benchmarks.
#[test]
#[ignore = "performance budget; run in release mode"]
fn analyzes_fifty_thousand_line_diff_quickly() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    for file in 0..25 {
        repo.write(
            &format!("src/file{file}.rs"),
            &generated_file(file, 2400, false),
        )?;
    }
    let base = repo.commit("base")?;
    for file in 0..25 {
        repo.write(
            &format!("src/file{file}.rs"),
            &generated_file(file, 2400, true),
        )?;
    }
    let head = repo.commit("head")?;
    if let Some(fixture) = std::env::var_os("REVIEW_PERF_FIXTURE_DIR") {
        export_fixture(&repo, &base, &head, Path::new(&fixture))?;
    }
    let git = Repo::discover(repo.path())?;
    let (base, head) = (ObjectId::parse(&base)?, ObjectId::parse(&head)?);

    let started = Instant::now();
    let analysis = analyze(&git, &base, &head)?;
    let elapsed = started.elapsed();

    let changed_lines: usize = analysis
        .units
        .iter()
        .filter_map(|unit| unit.chunk())
        .map(|chunk| chunk.old.len + chunk.new.len)
        .sum();
    println!(
        "analyzed {changed_lines} changed lines in {} units in {elapsed:?}",
        analysis.units.len()
    );
    eyre::ensure!(
        changed_lines >= 50_000,
        "only {changed_lines} changed lines"
    );
    if cfg!(not(debug_assertions)) {
        eyre::ensure!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
    }
    Ok(())
}

/// How many bodies the functions of the repeated-blocks fixture share.
const TEMPLATES: usize = 20;

/// The functions `functions` of a file of the repeated-blocks fixture, in that order: each a
/// header naming it and one of [`TEMPLATES`] bodies of six lines that every file shares, so
/// each body line occurs about fifty times across the diff, and with `edited` every fifth
/// function changes one line of its body.
fn repeated_blocks(file: usize, functions: impl Iterator<Item = usize>, edited: bool) -> String {
    let mut text = String::new();
    for function in functions {
        let template = (file * 40 + function) % TEMPLATES;
        let factor = if edited && function % 5 == 0 { 7 } else { 3 };
        // Writing to a `String` cannot fail.
        writedoc!(
            text,
            "
                pub fn file{file}_block{function}(input: u64, state: &mut State) -> u64 {{
                    let first = input.wrapping_mul({template}).rotate_left(3);
                    let second = first ^ state.seed_{template}.wrapping_add({factor});
                    state.counter_{template} += second.count_ones() as u64;
                    let third = second.wrapping_sub(state.counter_{template}) >> 2;
                    state.history_{template}.push(third);
                    third.max(first) / {template}.max(1)
                }}
            "
        )
        .ok();
    }
    text
}

/// Moves the 1,000 functions of 25 files, each one of twenty bodies, into 25 new files in
/// another order, every fifth function edited, for about 16,000 changed lines whose bodies each
/// match about fifty places: the candidate blocks of move detection stay within their bounds.
///
/// Run in release mode with `cargo nextest run --release --run-ignored only -E 'test(perf)'`.
#[test]
#[ignore = "performance budget; run in release mode"]
fn analyzes_many_repeated_moved_blocks_quickly() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    for file in 0..25 {
        repo.write(
            &format!("src/old{file}.rs"),
            &repeated_blocks(file, 0..40, false),
        )?;
    }
    let base = repo.commit("base")?;
    for file in 0..25 {
        // The old files keep a line, so the new ones are additions rather than renames.
        repo.write(&format!("src/old{file}.rs"), "pub struct State;\n")?;
        let source = (file + 7) % 25;
        repo.write(
            &format!("src/new{file}.rs"),
            &repeated_blocks(source, (0..40).rev(), true),
        )?;
    }
    let head = repo.commit("head")?;
    let git = Repo::discover(repo.path())?;
    let (base, head) = (ObjectId::parse(&base)?, ObjectId::parse(&head)?);

    let started = Instant::now();
    let analysis = analyze(&git, &base, &head)?;
    let elapsed = started.elapsed();

    let changed_lines: usize = analysis
        .units
        .iter()
        .filter_map(|unit| unit.chunk())
        .map(|chunk| chunk.old.len + chunk.new.len)
        .sum();
    println!(
        "analyzed {changed_lines} changed lines in {} units with {} moves in {elapsed:?}",
        analysis.units.len(),
        analysis.moves.len()
    );
    eyre::ensure!(
        changed_lines >= 15_000,
        "only {changed_lines} changed lines"
    );
    // Every function is found as a move, so detection stayed within its bounds rather than
    // giving up on the revision.
    eyre::ensure!(
        analysis.moves.len() == 1_000,
        "{} moves",
        analysis.moves.len()
    );
    if cfg!(not(debug_assertions)) {
        eyre::ensure!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
    }
    Ok(())
}

/// Four distinct lines of record `index`.
fn record(index: usize) -> String {
    let mut text = String::new();
    // Writing to a `String` cannot fail.
    writedoc!(
        text,
        "
            let record{index}_name = lookup(table, {index}, \"name\").unwrap_or_default();
            let record{index}_size = lookup(table, {index}, \"size\").unwrap_or_default();
            let record{index}_kind = lookup(table, {index}, \"kind\").unwrap_or_default();
            entries.push(Record::new(record{index}_name, record{index}_size, record{index}_kind));
        "
    )
    .ok();
    text
}

/// Moves 4,100 distinct records of four lines into another file in reverse order: no record
/// bridges to another, so each is a move of its own, and finding the bridges visits only the
/// runs they reach rather than every later run of the file pair for every run.
///
/// Run in release mode with `cargo nextest run --release --run-ignored only -E 'test(perf)'`.
#[test]
#[ignore = "performance budget; run in release mode"]
fn analyzes_many_records_moved_in_reverse_quickly() -> eyre::Result<()> {
    const RECORDS: usize = 4_100;
    let records: Vec<String> = (0..RECORDS).map(record).collect();
    let repo = TestRepo::new()?;
    repo.write("src/old.rs", &records.concat())?;
    repo.write(
        "src/new.rs",
        indoc! {"
            fn first() {}
            fn last() {}
        "},
    )?;
    let base = repo.commit("base")?;
    repo.write("src/old.rs", "")?;
    let reversed: String = records.iter().rev().map(String::as_str).collect();
    repo.write(
        "src/new.rs",
        &["fn first() {}\n", &reversed, "fn last() {}\n"].concat(),
    )?;
    let head = repo.commit("head")?;
    let git = Repo::discover(repo.path())?;
    let (base, head) = (ObjectId::parse(&base)?, ObjectId::parse(&head)?);

    let started = Instant::now();
    let analysis = analyze(&git, &base, &head)?;
    let elapsed = started.elapsed();

    println!(
        "analyzed {RECORDS} records moved in reverse with {} moves in {elapsed:?}",
        analysis.moves.len()
    );
    eyre::ensure!(
        analysis.moves.len() == RECORDS,
        "{} moves",
        analysis.moves.len()
    );
    if cfg!(not(debug_assertions)) {
        eyre::ensure!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
    }
    Ok(())
}

/// Two lines of record `index` of the duplicated-records fixture.
fn duplicated_record(index: usize) -> String {
    let mut text = String::new();
    // Writing to a `String` cannot fail.
    writedoc!(
        text,
        "
            let entry{index}_key = registry.lookup({index}, \"key\").unwrap_or_default();
            let entry{index}_value = registry.lookup({index}, \"value\").unwrap_or_default();
        "
    )
    .ok();
    text
}

/// Moves a block of 20 records, each followed by a line it loses, and a long exact tail into
/// another file, where each record arrives twice with a new line after each copy: each record
/// can pair with either copy, so a million chains pair as much, and generation must weigh them
/// without walking them, within its bounds and time, so a record moved alone into a third file
/// still shows.
///
/// Run in release mode with `cargo nextest run --release --run-ignored only -E 'test(perf)'`.
#[test]
#[ignore = "performance budget; run in release mode"]
fn analyzes_a_move_with_many_duplicated_records_quickly() -> eyre::Result<()> {
    let records: Vec<String> = (0..20).map(duplicated_record).collect();
    let tail: String = (0..50).map(record).collect::<Vec<_>>().concat();
    let removed: String = records
        .iter()
        .enumerate()
        .map(|(index, record)| format!("{record}dropped({index});\n"))
        .collect::<Vec<_>>()
        .concat();
    let added: String = records
        .iter()
        .enumerate()
        .map(|(index, record)| {
            formatdoc! {"
                {record}inserted({index});
                {record}"}
        })
        .collect::<Vec<_>>()
        .concat();
    let repo = TestRepo::new()?;
    repo.write("src/old.rs", &[removed.as_str(), &tail].concat())?;
    repo.write("src/new.rs", "fn first() {}\n")?;
    repo.write("src/alone.rs", &record(1_000))?;
    repo.write("src/other.rs", "fn other() {}\n")?;
    let base = repo.commit("base")?;
    repo.write("src/old.rs", "")?;
    repo.write("src/new.rs", &["fn first() {}\n", &added, &tail].concat())?;
    repo.write("src/alone.rs", "")?;
    repo.write(
        "src/other.rs",
        &["fn other() {}\n", &record(1_000)].concat(),
    )?;
    let head = repo.commit("head")?;
    let git = Repo::discover(repo.path())?;
    let (base, head) = (ObjectId::parse(&base)?, ObjectId::parse(&head)?);

    let started = Instant::now();
    let analysis = analyze(&git, &base, &head)?;
    let elapsed = started.elapsed();

    println!(
        "analyzed 20 duplicated records with {} moves in {elapsed:?}",
        analysis.moves.len()
    );
    eyre::ensure!(analysis.moves.len() == 1, "{} moves", analysis.moves.len());
    if cfg!(not(debug_assertions)) {
        eyre::ensure!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
    }
    Ok(())
}

/// Lines `lines` of record `index` of the edited-records fixtures, all distinct, and a last line
/// that ends it as `ending` says.
fn edited_record(index: usize, lines: usize, ending: &str) -> String {
    let mut text = String::new();
    for line in 0..lines {
        // Writing to a `String` cannot fail.
        writeln!(text, "let r{index}_{line} = t({index}, {line});").ok();
    }
    writeln!(text, "end({index}, {ending});").ok();
    text
}

/// Moves `records` records of `lines` lines into another file after `blank` blank lines, the
/// last line of each record edited, and returns how many moves the analysis found and how long
/// it took.
fn analyze_edited_records(
    records: usize,
    lines: usize,
    blank: usize,
) -> eyre::Result<(usize, Duration)> {
    let blanks = "\n".repeat(blank);
    let (old, new): (String, String) = (0..records)
        .map(|index| {
            (
                edited_record(index, lines, "old"),
                edited_record(index, lines, "new"),
            )
        })
        .unzip();
    let repo = TestRepo::new()?;
    repo.write("src/old.rs", &[blanks.as_str(), &old].concat())?;
    repo.write("src/new.rs", "fn first() {}\n")?;
    let base = repo.commit("base")?;
    repo.write("src/old.rs", "")?;
    repo.write("src/new.rs", &["fn first() {}\n", &blanks, &new].concat())?;
    let head = repo.commit("head")?;
    let git = Repo::discover(repo.path())?;
    let (base, head) = (ObjectId::parse(&base)?, ObjectId::parse(&head)?);
    let started = Instant::now();
    let analysis = analyze(&git, &base, &head)?;
    Ok((analysis.moves.len(), started.elapsed()))
}

/// Moves 8,000 records of twenty lines into another file, the last line of each edited, so
/// every record bridges to the next: the endpoints a start reaches cost no search each, and
/// generation gives up within its bounds, as so long a chain outgrows them, rather than late.
///
/// Run in release mode with `cargo nextest run --release --run-ignored only -E 'test(perf)'`.
#[test]
#[ignore = "performance budget; run in release mode"]
fn analyzes_eight_thousand_edited_records_quickly() -> eyre::Result<()> {
    let (control, _) = analyze_edited_records(2, 19, 0)?;
    eyre::ensure!(
        control == 1,
        "expected one move in the smaller fixture, found {control}"
    );
    let (moves, elapsed) = analyze_edited_records(8_000, 19, 0)?;
    println!("analyzed 8000 edited records with {moves} moves in {elapsed:?}");
    eyre::ensure!(
        moves == 0,
        "generation should exhaust its budget, found {moves} moves"
    );
    // Most of the time goes to diffing 160,000 lines, which move detection does not own.
    if cfg!(not(debug_assertions)) {
        eyre::ensure!(elapsed < Duration::from_secs(6), "took {elapsed:?}");
    }
    Ok(())
}

/// Copies 50,000 disjoint three-line records from one unchanged file. Different separators
/// keep each record a run of its own.
#[test]
#[ignore = "performance budget; run in release mode"]
fn selects_fifty_thousand_disjoint_copies_quickly() -> eyre::Result<()> {
    const RECORDS: usize = 50_000;
    let (mut original, mut added) = (String::new(), String::new());
    for index in 0..RECORDS {
        let record = formatdoc! {"
            let key = record({index});
            let value = lookup(key);
            store(key, value);
        "};
        original.push_str(&record);
        added.push_str(&record);
        original.push_str("old_separator();\n");
        added.push_str("new_separator();\n");
    }
    let repo = TestRepo::new()?;
    repo.write("original.txt", &original)?;
    let base = repo.commit("base")?;
    repo.write("added.txt", &added)?;
    let head = repo.commit("head")?;
    let git = Repo::discover(repo.path())?;
    let (base, head) = (ObjectId::parse(&base)?, ObjectId::parse(&head)?);

    let started = Instant::now();
    let analysis = analyze(&git, &base, &head)?;
    let elapsed = started.elapsed();
    let copies = analysis.copies.len();
    println!("analyzed {copies} disjoint copies in {elapsed:?}");
    eyre::ensure!(
        copies == RECORDS,
        "found {copies} copies, expected {RECORDS}"
    );
    if cfg!(not(debug_assertions)) {
        eyre::ensure!(elapsed < Duration::from_millis(500), "took {elapsed:?}");
    }
    Ok(())
}

/// Moves 1,000 edited records after a million blank lines, which the first run takes too: the
/// edges of each block's code are found without rescanning those lines for every endpoint.
///
/// Run in release mode with `cargo nextest run --release --run-ignored only -E 'test(perf)'`.
#[test]
#[ignore = "performance budget; run in release mode"]
fn analyzes_records_after_a_million_blank_lines_quickly() -> eyre::Result<()> {
    let (moves, elapsed) = analyze_edited_records(1_000, 3, 1_000_000)?;
    println!("analyzed 1000 records after a million blank lines with {moves} moves in {elapsed:?}");
    if cfg!(not(debug_assertions)) {
        eyre::ensure!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    }
    Ok(())
}

#[derive(Clone, Default)]
struct IndexCharges(std::sync::Arc<std::sync::Mutex<Vec<u64>>>);

impl IndexCharges {
    fn take(&self) -> Vec<u64> {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

impl tracing::Subscriber for IndexCharges {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.is_event() && metadata.fields().field("base_index_bytes").is_some()
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::Id {
        tracing::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::Id, _: &tracing::Id) {}

    fn enter(&self, _: &tracing::Id) {}

    fn exit(&self, _: &tracing::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Charge(Option<u64>);
        impl tracing::field::Visit for Charge {
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}

            fn record_u64(&mut self, name: &tracing::field::Field, value: u64) {
                if name.name() == "base_index_bytes" {
                    self.0 = Some(value);
                }
            }
        }
        let mut charge = Charge(None);
        event.record(&mut charge);
        if let Some(bytes) = charge.0 {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(bytes);
        }
    }
}

/// Re-captures a working tree against a large, unchanged base with a warm and a cold index.
///
/// Each pair of paths holds the same blob, and most lines recur across distinct blobs.
///
/// Run in release mode with `cargo nextest run --release --run-ignored only -E 'test(perf)'`.
#[test]
#[ignore = "performance measurement; run in release mode"]
fn recaptures_a_large_base_with_and_without_a_warm_index() -> eyre::Result<()> {
    const BLOBS: usize = 18_000;
    const FILES: usize = BLOBS * 2;
    let repo = TestRepo::new()?;
    let mut shared = String::new();
    for line in 0..100 {
        writeln!(
            shared,
            "    report.add(sharedField{line}, lookupDefaultValue(schema, {line}));"
        )?;
    }
    for blob in 0..BLOBS {
        let mut content = shared.clone();
        for line in 0..20 {
            writeln!(
                content,
                "    report.add(field{blob}_{line}, lookupValue(schema, {blob}, {line}));"
            )?;
        }
        repo.write(&format!("base/first/{blob}.txt"), &content)?;
        repo.write(&format!("base/second/{blob}.txt"), &content)?;
    }
    repo.write("origin.txt", &[record(0), record(1)].concat())?;
    repo.commit("base")?;
    let git = Repo::discover(repo.path())?;
    let open = |name| {
        Review::open(
            &repo.data_dir().join(name),
            git.clone(),
            ReviewTarget::Worktree {
                base: "HEAD".to_owned(),
            },
        )
    };
    let charges = IndexCharges::default();
    let capture = |review: &Review| {
        let result =
            tracing::subscriber::with_default(charges.clone(), || review.live_history(&[]));
        let Capture::Captured(captured) = result? else {
            eyre::bail!("fixture could not be captured");
        };
        Ok(captured)
    };
    let warm = open("warm")?;
    let cold = open("cold")?;
    repo.write("added.txt", &record(0))?;
    assert_eq!(
        capture(&warm)?
            .history
            .current_view()?
            .analysis()
            .copies
            .len(),
        1
    );
    assert_eq!(
        capture(&cold)?
            .history
            .current_view()?
            .analysis()
            .copies
            .len(),
        1
    );
    let initial = charges.take();
    drop(cold);

    let cold = open("cold")?;
    repo.write("added.txt", &record(1))?;
    let started = Instant::now();
    let warm_capture = capture(&warm)?;
    let warm_elapsed = started.elapsed();
    assert_eq!(charges.take(), [] as [u64; 0]);
    let started = Instant::now();
    let cold_capture = capture(&cold)?;
    let cold_elapsed = started.elapsed();
    let warm_view = warm_capture.history.current_view()?;
    let cold_view = cold_capture.history.current_view()?;
    assert_eq!(warm_view.analysis(), cold_view.analysis());
    assert_eq!(warm_view.analysis().copies.len(), 1);
    let cold_charge = charges.take();
    let [bytes] = cold_charge.as_slice() else {
        eyre::bail!("expected one cold index build, got {cold_charge:?}");
    };
    assert_eq!(initial, [*bytes, *bytes]);
    eyre::ensure!(*bytes < 256 << 20, "index charged {bytes} bytes");
    println!(
        "re-captured {FILES} base paths across {BLOBS} fixture blobs: {bytes} bytes charged, {warm_elapsed:?} warm, {cold_elapsed:?} cold"
    );
    Ok(())
}
