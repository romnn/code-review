//! Approving in one step what the checkout's commits hold: whole units the commits made and
//! the working tree left as they are, never a line that is not committed.

use color_eyre::eyre::{self, OptionExt as _};
use googletest::prelude::*;
use indoc::{formatdoc, indoc};
use review_core::{
    BaseRef, Capture, Error, LiveCapture, MarkVerdict, Repo, Review, ReviewTarget, UnitId,
    UnitState, Verdict,
};

use crate::common::{TestRepo, UnitSummary, find, summaries};

/// A function long enough to be found moved.
const FUNCTION: &str = indoc! {"
    fn moved_function(input: u32) -> u32 {
        let doubled = input * 2;
        let shifted = doubled + 7;
        let masked = shifted & 0xff;
        let scaled = masked * 3;
        scaled - 1
    }
"};

/// Forty lines `<name> line <n>`, numbered from 1, with those `edits` names replaced.
fn lines(name: &str, edits: &[(usize, &str)]) -> String {
    (1..=40)
        .map(
            |number| match edits.iter().find(|(line, _)| *line == number) {
                Some((_, text)) => format!("{text}\n"),
                None => format!("{name} line {number}\n"),
            },
        )
        .collect()
}

/// A checkout on `feat`, branched from `main`, which holds `files`.
fn on_feature(files: &[(&str, &str)]) -> eyre::Result<TestRepo> {
    let test = TestRepo::new()?;
    for (path, text) in files {
        test.write(path, text)?;
    }
    test.commit("base")?;
    test.git(&["checkout", "--quiet", "-b", "feat"])?;
    Ok(test)
}

/// Opens the review of `test`'s checkout.
fn open(test: &TestRepo) -> eyre::Result<Review> {
    Ok(Review::open_checkout(
        test.data_dir(),
        Repo::discover(test.path())?,
    )?)
}

/// Captures the checkout, as a window does.
fn capture(review: &Review) -> eyre::Result<LiveCapture> {
    match review.live_history(&[])? {
        Capture::Captured(captured) => Ok(*captured),
        Capture::Busy(busy) => eyre::bail!("git is busy: {busy}"),
        Capture::Moved => eyre::bail!("the checkout moved during the capture"),
        Capture::Replaced => eyre::bail!("the clone was replaced"),
    }
}

/// Approves what the commits hold of the capture's current revision.
fn approve(review: &Review, captured: &LiveCapture) -> Result<Vec<UnitId>, Error> {
    let view = captured.history.current_view()?;
    review.approve_committed(&view, &captured.subject, &captured.left_out)
}

/// The units of a new capture of the checkout, with their states.
fn units(review: &Review) -> eyre::Result<Vec<UnitSummary>> {
    let captured = capture(review)?;
    let history = &captured.history;
    summaries(history, history.current().ok_or_eyre("no revision")?)
}

/// Whether the one unit of `units` that adds `needle`, or else removes it, is accepted.
fn accepted(units: &[UnitSummary], needle: &str) -> eyre::Result<bool> {
    Ok(is_accepted(&find(units, needle)?.state))
}

/// Whether `state` is an accepted mark, made on the unit or carried to it.
fn is_accepted(state: &UnitState) -> bool {
    matches!(
        state,
        UnitState::Reviewed {
            verdict: Verdict::Accepted,
            ..
        }
    )
}

/// The states of the units of the file at `path`.
fn states_of(units: &[UnitSummary], path: &str) -> Vec<UnitState> {
    units
        .iter()
        .filter(|unit| unit.path == path)
        .map(|unit| unit.state)
        .collect()
}

/// Several commits, an unstaged and a staged edit, a new file, a rename and a binary file: the
/// commits' units are approved, and every unit the working tree adds stays open.
#[gtest]
fn the_commits_are_approved_and_the_working_tree_stays_open() -> eyre::Result<()> {
    let test = on_feature(&[
        ("a.txt", &lines("a", &[])),
        ("b.txt", &lines("b", &[])),
        ("old.txt", &lines("old", &[])),
    ])?;
    test.write("a.txt", &lines("a", &[(3, "committed top")]))?;
    test.write("c.rs", "fn added() {}\n")?;
    std::fs::write(
        test.path().join("logo.png"),
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR",
    )?;
    test.commit("first")?;
    test.write(
        "a.txt",
        &lines("a", &[(3, "committed top"), (20, "committed middle")]),
    )?;
    test.git(&["mv", "old.txt", "new.txt"])?;
    test.commit("second")?;
    test.write(
        "a.txt",
        &lines(
            "a",
            &[
                (3, "committed top"),
                (20, "committed middle"),
                (35, "local bottom"),
            ],
        ),
    )?;
    test.write("b.txt", &lines("b", &[(5, "staged edit")]))?;
    test.git(&["add", "b.txt"])?;
    test.write("d.rs", "fn local() {}\n")?;
    let review = open(&test)?;

    let approved = approve(&review, &capture(&review)?)?;
    // Two chunks of `a.txt`, the new file, the image and the rename.
    expect_that!(approved.len(), eq(5));
    let units = units(&review)?;
    expect_that!(accepted(&units, "committed top")?, eq(true));
    expect_that!(accepted(&units, "committed middle")?, eq(true));
    expect_that!(accepted(&units, "fn added")?, eq(true));
    expect_that!(
        states_of(&units, "logo.png"),
        elements_are![predicate(is_accepted)]
    );
    expect_that!(
        states_of(&units, "new.txt"),
        elements_are![predicate(is_accepted)]
    );
    // What the commits do not hold, staged or not, is still to review.
    expect_that!(find(&units, "local bottom")?.state, eq(UnitState::New));
    expect_that!(find(&units, "staged edit")?.state, eq(UnitState::New));
    expect_that!(find(&units, "fn local")?.state, eq(UnitState::New));
    Ok(())
}

/// A committed unit that an uncommitted edit next to it merges with, or that the working tree
/// splits in two, stays open; a committed unit apart from them is approved.
#[gtest]
fn a_unit_the_working_tree_merged_or_split_stays_open() -> eyre::Result<()> {
    let test = on_feature(&[("notes.txt", &lines("n", &[]))])?;
    let committed = [
        (3, "committed three"),
        (10, "committed ten"),
        (20, "twenty A"),
        (21, "twenty B"),
        (22, "twenty C"),
    ];
    test.write("notes.txt", &lines("n", &committed))?;
    test.commit("edit")?;
    // Line 11 joins the unit of line 10; line 21 back as it was splits lines 20 to 22.
    test.write(
        "notes.txt",
        &lines(
            "n",
            &[
                (3, "committed three"),
                (10, "committed ten"),
                (11, "local eleven"),
                (20, "twenty A"),
                (22, "twenty C"),
            ],
        ),
    )?;
    let review = open(&test)?;

    expect_that!(approve(&review, &capture(&review)?)?.len(), eq(1));
    let units = units(&review)?;
    expect_that!(accepted(&units, "committed three")?, eq(true));
    expect_that!(find(&units, "local eleven")?.state, eq(UnitState::New));
    expect_that!(find(&units, "twenty A")?.state, eq(UnitState::New));
    expect_that!(find(&units, "twenty C")?.state, eq(UnitState::New));
    Ok(())
}

/// A file the commits edit and the working tree renames stays open; a rename the commits make
/// is approved with their edits, while an edit the working tree makes after it stays open.
#[gtest]
fn only_the_commits_renames_are_approved() -> eyre::Result<()> {
    let test = on_feature(&[("a.txt", &lines("a", &[])), ("b.txt", &lines("b", &[]))])?;
    test.write("a.txt", &lines("a", &[(5, "committed in a")]))?;
    test.git(&["mv", "b.txt", "renamed.txt"])?;
    test.write("renamed.txt", &lines("b", &[(5, "committed in b")]))?;
    test.commit("edit and rename")?;
    std::fs::rename(test.path().join("a.txt"), test.path().join("moved.txt"))?;
    test.write(
        "renamed.txt",
        &lines("b", &[(5, "committed in b"), (30, "local in b")]),
    )?;
    let review = open(&test)?;

    approve(&review, &capture(&review)?)?;
    let units = units(&review)?;
    // The working tree's rename takes the committed edit of `a.txt` along, so neither is the
    // commits'.
    expect_that!(rename_of(&units, "moved.txt")?.state, eq(UnitState::New));
    expect_that!(find(&units, "committed in a")?.state, eq(UnitState::New));
    expect_that!(accepted(&units, "committed in b")?, eq(true));
    expect_that!(find(&units, "local in b")?.state, eq(UnitState::New));
    expect_that!(
        is_accepted(&rename_of(&units, "renamed.txt")?.state),
        eq(true)
    );
    Ok(())
}

/// The unit of `units` that renames a file to `path`.
fn rename_of<'a>(units: &'a [UnitSummary], path: &str) -> eyre::Result<&'a UnitSummary> {
    units
        .iter()
        .find(|unit| unit.path == path && unit.unit.chunk().is_none())
        .ok_or_eyre("no rename unit")
}

/// Code the commits delete and the working tree puts elsewhere is one move, whose deletion is
/// approved while the insertion stays open.
#[gtest]
fn a_move_approves_nothing_at_its_uncommitted_end() -> eyre::Result<()> {
    let test = on_feature(&[
        (
            "a.rs",
            &formatdoc!(
                "
                    fn keep() {{}}
                    {FUNCTION}fn tail() {{}}
                "
            ),
        ),
        ("b.rs", "fn other() {}\n"),
    ])?;
    test.write(
        "a.rs",
        indoc! {"
            fn keep() {}
            fn tail() {}
        "},
    )?;
    test.commit("delete")?;
    test.write(
        "b.rs",
        &formatdoc!(
            "
                fn other() {{}}
                {FUNCTION}"
        ),
    )?;
    let review = open(&test)?;
    let captured = capture(&review)?;
    expect_that!(captured.history.current_view()?.moves().len(), eq(1));

    expect_that!(approve(&review, &captured)?.len(), eq(1));
    let units = units(&review)?;
    expect_that!(
        states_of(&units, "a.rs"),
        elements_are![predicate(is_accepted)]
    );
    expect_that!(
        states_of(&units, "b.rs"),
        elements_are![eq(&UnitState::New)]
    );
    Ok(())
}

/// A deleted file is approved only while the working tree has no file there, and a deletion
/// inside a file only while nothing is inserted where its lines were.
#[gtest]
fn a_deletion_needs_the_same_gap() -> eyre::Result<()> {
    let test = on_feature(&[
        ("gone.rs", "fn gone() {}\n"),
        ("back.rs", "fn back() {}\n"),
        ("c.txt", &lines("c", &[])),
    ])?;
    test.git(&["rm", "--quiet", "gone.rs", "back.rs"])?;
    // Lines 10 and 30 go, and an uncommitted line takes the place of line 10.
    let committed: Vec<String> = (1..=40)
        .filter(|number| ![10, 30].contains(number))
        .map(|number| format!("c line {number}\n"))
        .collect();
    test.write("c.txt", &committed.concat())?;
    test.commit("delete")?;
    test.write("back.rs", "fn returned() {}\n")?;
    let mut local = committed;
    local.insert(9, "local ten\n".to_owned());
    test.write("c.txt", &local.concat())?;
    let review = open(&test)?;

    expect_that!(approve(&review, &capture(&review)?)?.len(), eq(2));
    let units = units(&review)?;
    expect_that!(accepted(&units, "fn gone")?, eq(true));
    expect_that!(accepted(&units, "c line 30")?, eq(true));
    expect_that!(find(&units, "fn returned")?.state, eq(UnitState::New));
    expect_that!(find(&units, "local ten")?.state, eq(UnitState::New));
    Ok(())
}

/// A binary file, an image or a PDF is approved only while the working tree leaves its bytes
/// as committed.
#[gtest]
fn an_opaque_file_needs_the_same_bytes() -> eyre::Result<()> {
    let test = on_feature(&[("README", "readme\n")])?;
    std::fs::write(
        test.path().join("logo.png"),
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR",
    )?;
    std::fs::write(test.path().join("doc.pdf"), b"%PDF-1.4\n\0\x01binary")?;
    std::fs::write(test.path().join("data.bin"), b"\0\x01\x02 committed")?;
    test.commit("binaries")?;
    std::fs::write(test.path().join("data.bin"), b"\0\x01\x02 local")?;
    let review = open(&test)?;

    expect_that!(approve(&review, &capture(&review)?)?.len(), eq(2));
    let units = units(&review)?;
    expect_that!(
        states_of(&units, "logo.png"),
        elements_are![predicate(is_accepted)]
    );
    expect_that!(
        states_of(&units, "doc.pdf"),
        elements_are![predicate(is_accepted)]
    );
    expect_that!(
        states_of(&units, "data.bin"),
        elements_are![eq(&UnitState::New)]
    );
    Ok(())
}

/// A committed file under a filter driver, such as LFS, whose bytes on disk changed is kept at
/// its staged version, which is `HEAD`'s, so the capture is `HEAD` itself; its unit stays open,
/// since the disk holds something else.
#[gtest]
fn a_filtered_file_stays_open_even_when_the_capture_is_head() -> eyre::Result<()> {
    let test = on_feature(&[
        (".gitattributes", "secret filter=crypt\n"),
        ("secret", "ciphertext\n"),
        ("a.rs", &lines("a", &[])),
    ])?;
    test.git(&["config", "filter.crypt.clean", "cat"])?;
    test.write("secret", "committed ciphertext\n")?;
    test.write("a.rs", &lines("a", &[(5, "committed five")]))?;
    let head = test.commit("edit")?;
    test.write("secret", "plaintext on disk\n")?;
    let review = open(&test)?;
    let captured = capture(&review)?;
    expect_that!(captured.left_out.filtered, elements_are![eq("secret")]);
    let view = captured.history.current_view()?;
    expect_that!(
        view.record().map(|record| record.head.as_str()),
        some(eq(&head))
    );

    expect_that!(approve(&review, &captured)?.len(), eq(1));
    let units = units(&review)?;
    expect_that!(accepted(&units, "committed five")?, eq(true));
    expect_that!(
        states_of(&units, "secret"),
        elements_are![eq(&UnitState::New)]
    );
    Ok(())
}

/// Where nothing is committed beyond the base, as before the first commit, nothing is approved
/// and nothing recorded, not even the capture.
#[gtest]
fn nothing_committed_records_nothing() -> eyre::Result<()> {
    let unborn = TestRepo::new()?;
    unborn.write("a.rs", "fn a() {}\n")?;
    let on_main = on_feature(&[("a.rs", "fn a() {}\n")])?;
    on_main.write("a.rs", "fn a() { local(); }\n")?;
    for test in [unborn, on_main] {
        let review = open(&test)?;
        let captured = capture(&review)?;
        expect_that!(approve(&review, &captured)?, is_empty());
        expect_that!(review.history()?.current(), none());
    }
    Ok(())
}

/// A capture compared with the empty tree because the clone is shallow, a `HEAD` the revision
/// shown was not captured on, and a review that is not the checkout's are refused, recording
/// nothing.
#[gtest]
fn what_cannot_be_told_committed_is_refused() -> eyre::Result<()> {
    let test = on_feature(&[("a.rs", &lines("a", &[]))])?;
    test.write("a.rs", &lines("a", &[(5, "committed five")]))?;
    test.commit("edit")?;
    test.write("a.rs", &lines("a", &[(5, "committed five"), (30, "local")]))?;
    let review = open(&test)?;
    let captured = capture(&review)?;
    let view = captured.history.current_view()?;
    let refused = |subject: &review_core::Subject| {
        review.approve_committed(&view, subject, &captured.left_out)
    };

    let mut shallow = captured.subject.clone();
    shallow.base = BaseRef::Shallow {
        name: "origin/main".to_owned(),
    };
    expect_that!(
        refused(&shallow),
        err(matches_pattern!(Error::CommittedUnknown(_)))
    );
    let mut elsewhere = captured.subject.clone();
    elsewhere.head = Some(review.repo().resolve_commit("main")?);
    expect_that!(
        refused(&elsewhere),
        err(matches_pattern!(Error::CommittedUnknown(_)))
    );

    let worktree = Review::open(
        test.data_dir(),
        Repo::discover(test.path())?,
        ReviewTarget::Worktree {
            base: "main".to_owned(),
        },
    )?;
    let of_worktree = capture(&worktree)?;
    expect_that!(
        worktree.approve_committed(
            &of_worktree.history.current_view()?,
            &of_worktree.subject,
            &of_worktree.left_out
        ),
        err(matches_pattern!(Error::CommittedUnknown(_)))
    );
    expect_that!(review.history()?.current(), none());
    expect_that!(worktree.history()?.current(), none());
    Ok(())
}

/// Marks already made stay as they are, inherited ones and resets included, and so do an
/// approval of a changed unit and a flag another window saves after the view was read: only
/// the committed unit nothing marked is approved.
#[gtest]
fn marks_made_before_the_batch_stay() -> eyre::Result<()> {
    let test = on_feature(&[("n.txt", &lines("n", &[]))])?;
    let first = [
        (3, "flagged three"),
        (8, "new eight"),
        (13, "reset thirteen"),
        (23, "accepted twenty-three"),
        (28, "changed twenty-eight"),
        (33, "flagged elsewhere"),
    ];
    test.write("n.txt", &lines("n", &first))?;
    test.commit("first")?;
    let review = open(&test)?;
    review.refresh()?;
    let history = review.history()?;
    let view = history.current_view()?;
    let recorded = summaries(&history, view.number())?;
    for (needle, verdict) in [
        ("flagged three", MarkVerdict::Flagged),
        ("reset thirteen", MarkVerdict::Unseen),
        ("accepted twenty-three", MarkVerdict::Accepted),
        ("changed twenty-eight", MarkVerdict::Accepted),
    ] {
        review.mark(&view, &[find(&recorded, needle)?.id], verdict)?;
    }
    // A second commit changes the accepted unit, which shows what changed since.
    let mut second = first;
    second[4] = (28, "changed twenty-eight again");
    test.write("n.txt", &lines("n", &second))?;
    test.commit("second")?;
    let captured = capture(&review)?;
    // Another window flags a committed unit after this view was read.
    let other = open(&test)?;
    let theirs = capture(&other)?;
    let their_view = theirs.history.current_view()?;
    let flagged = find(
        &summaries(&theirs.history, their_view.number())?,
        "flagged elsewhere",
    )?
    .id;
    other.mark(&their_view, &[flagged], MarkVerdict::Flagged)?;

    let approved = approve(&review, &captured)?;
    let units = units(&review)?;
    expect_that!(approved, elements_are![eq(&find(&units, "new eight")?.id)]);
    let verdict_of = |needle| match find(&units, needle)?.state {
        UnitState::Reviewed { verdict, .. } => Ok(Some(verdict)),
        _ => eyre::Ok(None),
    };
    expect_that!(verdict_of("flagged three")?, some(eq(Verdict::Flagged)));
    expect_that!(
        verdict_of("accepted twenty-three")?,
        some(eq(Verdict::Accepted))
    );
    expect_that!(verdict_of("flagged elsewhere")?, some(eq(Verdict::Flagged)));
    expect_that!(
        find(&units, "reset thirteen")?.state,
        matches_pattern!(UnitState::Unseen { .. })
    );
    expect_that!(
        find(&units, "changed twenty-eight again")?.state,
        matches_pattern!(UnitState::ChangedSinceReviewed { .. })
    );
    Ok(())
}

/// The batch marks the capture its view showed, whatever was captured since, and an edit made
/// meanwhile shows as new in the next capture, beside the approvals it carries; once another
/// window recorded a revision, a view read before it is refused.
#[gtest]
fn the_batch_marks_what_its_view_showed() -> eyre::Result<()> {
    let test = on_feature(&[("a.txt", &lines("a", &[]))])?;
    test.write("a.txt", &lines("a", &[(3, "committed three")]))?;
    test.commit("edit")?;
    test.write(
        "a.txt",
        &lines("a", &[(3, "committed three"), (20, "local twenty")]),
    )?;
    let review = open(&test)?;
    let shown = capture(&review)?;
    let shown_head = shown
        .history
        .current_view()?
        .record()
        .map(|record| record.head.clone());
    // The working tree changes, and its capture lands after the view showed.
    let later = [(3, "committed three"), (20, "local twenty"), (35, "later")];
    test.write("a.txt", &lines("a", &later))?;
    capture(&review)?;

    expect_that!(approve(&review, &shown)?.len(), eq(1));
    let history = review.history()?;
    let recorded = history.current_view()?;
    expect_that!(
        recorded.record().map(|record| record.head.clone()),
        eq(&shown_head)
    );
    let units = units(&review)?;
    expect_that!(accepted(&units, "committed three")?, eq(true));
    expect_that!(find(&units, "local twenty")?.state, eq(UnitState::New));
    expect_that!(find(&units, "later")?.state, eq(UnitState::New));

    // Another window records the working tree as it is now, past the view read before.
    let stale = capture(&review)?;
    test.write(
        "a.txt",
        &lines("a", &[(3, "committed three"), (36, "newest")]),
    )?;
    open(&test)?.refresh()?;
    expect_that!(
        approve(&review, &stale),
        err(matches_pattern!(Error::NotCurrentRevision { .. }))
    );
    Ok(())
}
