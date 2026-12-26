//! File units, renames, noise and working-tree snapshots.

use color_eyre::eyre;
use googletest::prelude::*;
use indoc::indoc;
use review_core::analysis::{FileUnit, NoiseCategory, UnitKind};
use review_core::{
    ChangeKind, FileTone, MarkVerdict, Repo, Review, ReviewTarget, RevisionNumber, UnitState,
};

use crate::common::{TestRepo, latest_analysis, mark_all, refresh, rust_functions, summaries};

fn file_units(analysis: &review_core::analysis::Analysis) -> Vec<FileUnit> {
    analysis
        .units
        .iter()
        .filter_map(|unit| match unit.kind {
            UnitKind::File(kind) => Some(kind),
            UnitKind::Chunk(_) => None,
        })
        .collect()
}

fn chunk_count(analysis: &review_core::analysis::Analysis) -> usize {
    analysis
        .units
        .iter()
        .filter(|unit| unit.chunk().is_some())
        .count()
}

/// Stages `path` as executable through git, which works on every platform.
fn stage_executable(repo: &TestRepo, path: &str) -> eyre::Result<()> {
    repo.git(&["add", "--chmod=+x", path])?;
    Ok(())
}

/// A mode-only change, an empty-file addition and a pure rename each produce a file unit.
#[test]
fn non_line_changes_produce_file_units() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("run.sh", "echo hi\n")?;
    repo.write("old_name.txt", "content\n")?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    stage_executable(&repo, "run.sh")?;
    repo.write("empty.txt", "")?;
    repo.git(&["add", "empty.txt"])?;
    repo.git(&["mv", "old_name.txt", "new_name.txt"])?;
    repo.commit_staged("change")?;
    let review = repo.review()?;
    refresh(&review)?;
    let analysis = latest_analysis(&review)?;
    assert_that!(
        file_units(&analysis),
        unordered_elements_are![
            eq(&FileUnit::Mode),
            eq(&FileUnit::EmptyAdded),
            eq(&FileUnit::Rename)
        ]
    );
    assert_that!(chunk_count(&analysis), eq(0));
    Ok(())
}

/// A mode change on a file with text changes adds a file unit next to its chunks.
#[test]
fn mode_and_text_change_has_both_units() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("run.sh", "echo hi\n")?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("run.sh", "echo hello\n")?;
    stage_executable(&repo, "run.sh")?;
    repo.commit_staged("change")?;
    let review = repo.review()?;
    refresh(&review)?;
    let analysis = latest_analysis(&review)?;
    assert_that!(file_units(&analysis), elements_are![eq(&FileUnit::Mode)]);
    assert_that!(chunk_count(&analysis), eq(1));
    Ok(())
}

/// A renamed file keeps its reviewed chunks; only the rename itself is new.
#[test]
fn renamed_file_keeps_reviewed_chunks() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(20);
    repo.write("src/old.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let edited = base
        .replace("let value = 3;", "let value = 30;")
        .replace("let value = 12;", "let value = 120;");
    repo.write("src/old.rs", &edited)?;
    repo.commit("edit")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    repo.git(&["mv", "src/old.rs", "src/new.rs"])?;
    repo.commit("rename")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    let chunks: Vec<_> = units
        .iter()
        .filter(|unit| unit.unit.chunk().is_some())
        .collect();
    assert_that!(chunks, len(eq(2)));
    assert!(
        chunks
            .iter()
            .all(|unit| unit.state.is_reviewed() && unit.path == "src/new.rs")
    );
    let rename = units
        .iter()
        .find(|unit| unit.unit.kind == UnitKind::File(FileUnit::Rename))
        .ok_or_else(|| eyre::eyre!("no rename unit"))?;
    assert_that!(rename.state, eq(UnitState::New));
    Ok(())
}

/// A chunk reviewed in a renamed file does not carry to a revision that makes the same edit
/// without the rename: that revision has no rename unit to review the path change with, so
/// the edit at its other path is new.
#[test]
fn a_chunk_reviewed_in_a_rename_reopens_without_it() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(20);
    repo.write("internal/policy.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let edited = base.replace("let value = 3;", "let value = 30;");
    std::fs::remove_file(repo.path().join("internal/policy.rs"))?;
    repo.write("public/policy.rs", &edited)?;
    repo.commit("rename and edit")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    // The same edit, at the path the file had.
    std::fs::remove_file(repo.path().join("public/policy.rs"))?;
    repo.write("internal/policy.rs", &edited)?;
    repo.commit("no rename")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    let chunks: Vec<_> = units
        .iter()
        .filter(|unit| unit.unit.chunk().is_some())
        .collect();
    assert_that!(chunks, len(eq(1)));
    assert!(
        chunks
            .iter()
            .all(|unit| !unit.state.is_reviewed() && unit.path == "internal/policy.rs"),
        "{chunks:?}"
    );
    Ok(())
}

/// Lockfiles and `@generated` files are noise, but still need a mark.
#[test]
fn lockfiles_and_generated_files_are_noise() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("Cargo.lock", "version = 3\n")?;
    repo.write(
        "src/schema.rs",
        indoc! {"
            // @generated by a tool
            pub struct A;
        "},
    )?;
    repo.write("vendor.js", "a();\n")?;
    repo.write(".gitattributes", "vendor.js linguist-generated\n")?;
    repo.write("src/lib.rs", "fn a() {}\n")?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("Cargo.lock", "version = 4\n")?;
    repo.write(
        "src/schema.rs",
        indoc! {"
            // @generated by a tool
            pub struct B;
        "},
    )?;
    repo.write("vendor.js", "b();\n")?;
    repo.write("src/lib.rs", "fn b() {}\n")?;
    repo.commit("change")?;
    let review = repo.review()?;
    let revision = refresh(&review)?;
    let history = review.history()?;
    let view = history.view(revision)?;
    let analysis = view
        .analysis()
        .ok_or_else(|| eyre::eyre!("missing sealed analysis"))?;
    let noise: Vec<(&str, Option<NoiseCategory>)> = analysis
        .files
        .iter()
        .map(|file| (file.display_path(), file.noise))
        .collect();
    assert_that!(
        noise,
        unordered_elements_are![
            eq(&("Cargo.lock", Some(NoiseCategory::Lockfile))),
            eq(&("src/schema.rs", Some(NoiseCategory::Generated))),
            eq(&("vendor.js", Some(NoiseCategory::Generated))),
            eq(&("src/lib.rs", None)),
        ]
    );
    // Noise is collapsed but never counts as reviewed.
    let status = view.status();
    assert_that!(status.total.noise, eq(3));
    assert_that!(status.total.unreviewed(), eq(4));
    Ok(())
}

/// Two different captures of the working tree are two revisions, an identical capture
/// deduplicates, and the user's index is untouched.
#[test]
fn uncommitted_work_snapshots() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("a.txt", "one\n")?;
    repo.commit("base")?;
    repo.write("a.txt", "two\n")?;
    repo.git(&["add", "a.txt"])?;
    repo.write("a.txt", "three\n")?;
    repo.write("untracked.txt", "new\n")?;
    let index = repo.path().join(".git/index");
    let index_before = std::fs::read(&index)?;
    let staged_before = repo.git(&["diff", "--cached", "--name-only"])?;

    let review = Review::open(
        repo.data_dir(),
        Repo::discover(repo.path())?,
        ReviewTarget::Worktree {
            base: "HEAD".to_owned(),
        },
    )?;
    let first = review.refresh()?;
    assert!(first.created);
    let again = review.refresh()?;
    assert!(!again.created);
    assert_that!(again.number, eq(first.number));
    repo.write("a.txt", "four\n")?;
    let second = review.refresh()?;
    assert!(second.created);
    assert_that!(second.number.get(), eq(2));

    assert_that!(std::fs::read(&index)?, eq(&index_before));
    assert_that!(
        repo.git(&["diff", "--cached", "--name-only"])?,
        eq(&staged_before)
    );
    let history = review.history()?;
    let units = summaries(&history, first.number)?;
    assert!(units.iter().any(|unit| unit.added.contains("three")));
    assert!(units.iter().any(|unit| unit.path == "untracked.txt"));
    Ok(())
}

/// A capture sees an edit that kept the file's size and date, which git's stat cache cannot tell
/// apart from no edit when the file is as new as the index ("racily clean"); git then rereads the
/// file, and so must a capture working on a copy of the index.
#[test]
fn capture_sees_racily_clean_edits() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    // Without ctime, which an edit always moves, the stat cache judges by date and size alone.
    repo.git(&["config", "core.trustctime", "false"])?;
    repo.write("a.txt", "aaaa\n")?;
    repo.commit("base")?;
    let file = repo.path().join("a.txt");
    let index = repo.path().join(".git/index");
    let past = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let set_modified = |path: &std::path::Path| -> eyre::Result<()> {
        std::fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(past)?;
        Ok(())
    };

    // Cache the file's stat at the past date, then date the index in that same second.
    set_modified(&file)?;
    repo.git(&["update-index", "--refresh"])?;
    set_modified(&index)?;

    // Edit the file in place without changing its size or date.
    std::fs::write(&file, "bbbb\n")?;
    set_modified(&file)?;

    let review = Review::open(
        repo.data_dir(),
        review_core::Repo::discover(repo.path())?,
        ReviewTarget::Worktree {
            base: "HEAD".to_owned(),
        },
    )?;
    let recorded = review.refresh()?;
    let units = summaries(&review.history()?, recorded.number)?;
    assert!(units.iter().any(|unit| unit.added.contains("bbbb")));
    Ok(())
}

/// A directory of tracked files replaced by a symbolic link is captured as the link, its files
/// removed, though git reaches them only through the link now.
#[cfg(unix)]
#[test]
fn a_directory_replaced_by_a_link_is_captured() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("dir/file", "one\n")?;
    repo.write("other/file", "two\n")?;
    repo.commit("base")?;
    std::fs::remove_dir_all(repo.path().join("dir"))?;
    std::os::unix::fs::symlink("other", repo.path().join("dir"))?;

    let (review, recorded) = repo.capture()?;
    let entries = crate::common::git_in(
        review.snapshots().git_dir(),
        &["ls-tree", "-r", recorded.head.as_str()],
    )?;
    let entries: Vec<&str> = entries.lines().collect();
    assert_that!(
        entries,
        elements_are![
            starts_with("120000 blob"),
            all!(starts_with("100644 blob"), ends_with("\tother/file"))
        ]
    );
    assert_that!(entries[0], ends_with("\tdir"));
    Ok(())
}

/// A read-only index, which git can still read and replace, does not stop a capture.
#[cfg(unix)]
#[test]
fn capture_reads_a_read_only_index() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let repo = TestRepo::new()?;
    repo.write("a.txt", "one\n")?;
    repo.commit("base")?;
    repo.write("a.txt", "two\n")?;
    let index = repo.path().join(".git/index");
    std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o444))?;

    assert_that!(repo.uncommitted()?, eq(true));
    Ok(())
}

/// A configured filter driver never runs while a capture reads the working tree, nor does the
/// hook git runs whenever it writes an index, which a capture does, and a file the driver would
/// filter keeps its staged entry.
///
/// While the working tree is captured, the `.gitattributes` that selects the driver is deleted
/// on disk, so only the index's and `HEAD`'s attributes still name it.
#[cfg(unix)]
#[test]
fn filters_never_run_and_filtered_files_keep_their_staged_entry() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let repo = TestRepo::new()?;
    repo.write(".gitattributes", "*.dat filter=marker\n")?;
    repo.write("data.dat", "staged\n")?;
    repo.write("plain.txt", "one\n")?;
    repo.commit("base")?;

    // Configured only now, so committing the base ran nothing; any run leaves the marker.
    let marker = repo.data_dir().join("filter-ran");
    let command = format!("touch '{}'; cat", marker.display());
    repo.git(&["config", "filter.marker.clean", &command])?;
    repo.git(&["config", "filter.marker.smudge", &command])?;
    repo.git(&["config", "filter.marker.required", "true"])?;

    let hook_marker = repo.data_dir().join("hook-ran");
    let hook = repo.path().join(".git/hooks/post-index-change");
    std::fs::create_dir_all(repo.path().join(".git/hooks"))?;
    std::fs::write(
        &hook,
        indoc::formatdoc! {"
            #!/bin/sh
            touch '{}'
        ", hook_marker.display()},
    )?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;

    std::fs::remove_file(repo.path().join(".gitattributes"))?;
    repo.write("data.dat", "edited\n")?;
    repo.write("new.dat", "untracked\n")?;
    repo.write("plain.txt", "two\n")?;

    let (review, recorded) = repo.capture()?;
    assert_that!(
        recorded.left_out.filtered,
        elements_are![eq("data.dat"), eq("new.dat")]
    );
    let commit = recorded.head.as_str();
    // The filtered file keeps its staged bytes and the untracked one stays out, while the
    // other changes are captured.
    let snapshot = |args: &[&str]| crate::common::git_in(review.snapshots().git_dir(), args);
    assert_that!(
        snapshot(&["cat-file", "-p", &format!("{commit}:data.dat")])?,
        eq("staged")
    );
    let captured = snapshot(&["ls-tree", "--name-only", commit])?;
    assert_that!(
        captured.lines().collect::<Vec<_>>(),
        elements_are![eq(&"data.dat"), eq(&"plain.txt")]
    );
    assert_that!(
        snapshot(&["cat-file", "-p", &format!("{commit}:plain.txt")])?,
        eq("two")
    );
    assert!(!marker.exists(), "a capture ran the filter");
    assert!(!hook_marker.exists(), "a capture ran a hook");
    Ok(())
}

/// What git cannot read stays out of a capture, which names it and takes everything else: a file
/// the user may not read, which keeps its staged version if it has one, and a repository that has
/// no commit yet.
#[cfg(unix)]
#[test]
fn a_capture_names_what_git_cannot_read() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let repo = TestRepo::new()?;
    repo.write("plain.txt", "one\n")?;
    repo.write("tracked.txt", "staged\n")?;
    repo.commit("base")?;
    repo.write("plain.txt", "two\n")?;
    repo.write("tracked.txt", "on disk\n")?;
    repo.write("key.pem", "secret\n")?;
    for path in ["tracked.txt", "key.pem"] {
        let locked = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(repo.path().join(path), locked)?;
    }
    if std::fs::File::open(repo.path().join("key.pem")).is_ok() {
        eprintln!("skipped: permissions do not apply to this user");
        return Ok(());
    }
    repo.git(&["init", "--quiet", "empty"])?;
    repo.git(&["init", "--quiet", "nested"])?;
    let nested = repo.path().join("nested");
    crate::common::git_in(
        &nested,
        &["commit", "--quiet", "--allow-empty", "-m", "one"],
    )?;

    let (review, recorded) = repo.capture()?;
    assert_that!(
        recorded.left_out.unreadable,
        elements_are![eq("empty"), eq("key.pem"), eq("tracked.txt")]
    );
    let commit = recorded.head.as_str();
    let snapshot = |args: &[&str]| crate::common::git_in(review.snapshots().git_dir(), args);
    let captured = snapshot(&["ls-tree", "--name-only", commit])?;
    assert_that!(
        captured.lines().collect::<Vec<_>>(),
        elements_are![eq(&"nested"), eq(&"plain.txt"), eq(&"tracked.txt")]
    );
    let text = |path: &str| snapshot(&["cat-file", "-p", &format!("{commit}:{path}")]);
    assert_that!(text("plain.txt")?, eq("two"));
    assert_that!(text("tracked.txt")?, eq("staged"));
    Ok(())
}

/// A capture takes what git shows of the untracked files: a folder's `.gitignore` takes back what
/// the root's ignores, a file that became a folder shows what is in it, a file marked to be left
/// alone is as staged, whatever is on disk, and one left out for its filter that `git add -N`
/// announced is not there at all.
#[test]
fn a_capture_takes_the_untracked_files_git_shows() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write(".gitignore", "*.log\n")?;
    repo.write("out/.gitignore", "*\n")?;
    repo.write("was_a_file", "file\n")?;
    repo.write("left_alone", "staged\n")?;
    repo.write(".gitattributes", "*.big filter=lfs\n")?;
    repo.commit("base")?;
    repo.write("announced.big", "big\n")?;
    repo.git(&["add", "--intent-to-add", "announced.big"])?;
    repo.git(&["update-index", "--skip-worktree", "left_alone"])?;
    std::fs::remove_file(repo.path().join("left_alone"))?;
    std::fs::remove_file(repo.path().join("was_a_file"))?;
    repo.write("was_a_file/inside.txt", "new\n")?;
    repo.write("ignored.log", "log\n")?;
    repo.write("out/kept.log", "log\n")?;
    repo.write("kept/.gitignore", "!*.log\n")?;
    repo.write("kept/shown.log", "log\n")?;

    let (review, recorded) = repo.capture()?;
    let captured = crate::common::git_in(
        review.snapshots().git_dir(),
        &["ls-tree", "-r", "--name-only", recorded.head.as_str()],
    )?;
    assert_that!(
        captured.lines().collect::<Vec<_>>(),
        elements_are![
            eq(&".gitattributes"),
            eq(&".gitignore"),
            eq(&"kept/.gitignore"),
            eq(&"kept/shown.log"),
            eq(&"left_alone"),
            eq(&"was_a_file/inside.txt")
        ]
    );
    Ok(())
}

/// Git goes on without a folder it may not look into, so a capture names the folder and the
/// tracked files in it, whose staged version it shows.
#[cfg(unix)]
#[test]
fn a_capture_names_the_folders_git_may_not_look_into() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let repo = TestRepo::new()?;
    repo.write("plain.txt", "one\n")?;
    repo.write("config/app.toml", "port = 1\n")?;
    repo.commit("base")?;
    repo.write("plain.txt", "two\n")?;
    repo.write("config/app.toml", "port = 2\n")?;
    repo.write("data/new.txt", "untracked\n")?;
    // Git warns about this line while it looks for changes, which hides no file.
    repo.write(".gitattributes", "!plain.txt text\n")?;
    let set_mode = |path: &str, mode| {
        let permissions = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(repo.path().join(path), permissions)
    };
    set_mode("config", 0o000)?;
    set_mode("data", 0o000)?;
    if std::fs::read_dir(repo.path().join("data")).is_ok() {
        eprintln!("skipped: permissions do not apply to this user");
        return Ok(());
    }

    let captured = repo.capture();
    set_mode("config", 0o755)?;
    set_mode("data", 0o755)?;
    let (review, recorded) = captured?;
    assert_that!(
        recorded.left_out.unreadable,
        elements_are![eq("config/"), eq("config/app.toml"), eq("data/")]
    );
    // Whatever else the folder holds was not seen either.
    assert_that!(recorded.left_out.contains("config/removed.txt"), eq(true));
    assert_that!(recorded.left_out.contains("configuration.txt"), eq(false));
    let commit = recorded.head.as_str();
    let text = |path: &str| {
        let object = format!("{commit}:{path}");
        crate::common::git_in(review.snapshots().git_dir(), &["cat-file", "-p", &object])
    };
    assert_that!(text("plain.txt")?, eq("two"));
    assert_that!(text("config/app.toml")?, eq("port = 1"));
    Ok(())
}

/// A file whose name is not UTF-8 is reviewed under its escaped name, which a mark of it and a
/// search go by, and which no other file shares.
#[cfg(target_os = "linux")]
#[test]
fn a_file_name_that_is_not_utf_8_is_escaped() -> eyre::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;

    use color_eyre::eyre::OptionExt as _;

    let repo = TestRepo::new()?;
    repo.write("a.txt", "one\n")?;
    repo.commit("base")?;
    let name = std::ffi::OsStr::from_bytes(b"men\xfc.txt");
    std::fs::write(repo.path().join(name), "new\n")?;

    repo.write(r"men\xfc.txt", "another\n")?;

    let (review, recorded) = repo.capture()?;
    let paths: Vec<String> = (review.snapshots().tree_files(&recorded.head)?.into_iter())
        .map(|file| file.path)
        .collect();
    assert_that!(
        paths,
        unordered_elements_are![eq("a.txt"), eq(r"men\xfc.txt"), eq(r"men\\xfc.txt")]
    );
    let history = review.history()?;
    let view = history.current_view()?;
    let unit = *view
        .units_of_file(r"men\xfc.txt")
        .first()
        .ok_or_eyre("the file has a unit")?;
    review.mark(&view, &[unit], MarkVerdict::Accepted)?;
    repo.write("a.txt", "two\n")?;
    review.refresh()?;
    let history = review.history()?;
    let view = history.current_view()?;
    let unit = *view
        .units_of_file(r"men\xfc.txt")
        .first()
        .ok_or_eyre("the file has a unit")?;
    assert_that!(
        view.state(unit)?,
        matches_pattern!(UnitState::Reviewed { .. })
    );
    Ok(())
}

/// Stages `path` as an entry of `mode` holding `content`, through git so it works everywhere.
fn stage_entry(repo: &TestRepo, mode: &str, content: &str, path: &str) -> eyre::Result<()> {
    let blob_file = repo.path().join(".git/staged-blob");
    std::fs::write(&blob_file, content)?;
    let blob = repo.git(&["hash-object", "-w", &blob_file.display().to_string()])?;
    std::fs::remove_file(&blob_file)?;
    repo.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("{mode},{blob},{path}"),
    ])?;
    Ok(())
}

/// Stages a submodule entry at `commit` without a submodule checkout.
fn stage_gitlink(repo: &TestRepo, commit: &str, path: &str) -> eyre::Result<()> {
    repo.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{commit},{path}"),
    ])?;
    Ok(())
}

/// Commits `before` entries on `main`, then `after` entries on `feature`, both staged through
/// `stage`, and returns the latest analysis with the review.
fn staged_change(
    before: impl Fn(&TestRepo) -> eyre::Result<()>,
    after: impl Fn(&TestRepo) -> eyre::Result<()>,
) -> eyre::Result<(TestRepo, Review)> {
    let repo = TestRepo::new()?;
    repo.write("keep.txt", "keep\n")?;
    repo.git(&["add", "keep.txt"])?;
    before(&repo)?;
    repo.commit_staged("base")?;
    repo.git(&["branch", "feature"])?;
    repo.git(&["symbolic-ref", "HEAD", "refs/heads/feature"])?;
    after(&repo)?;
    repo.commit_staged("change")?;
    let review = repo.review()?;
    refresh(&review)?;
    Ok((repo, review))
}

/// Replacing a symlink with a regular file keeps the type unit and also shows the introduced
/// code as a chunk, so it cannot be marked reviewed unseen.
#[test]
fn type_change_shows_introduced_content() -> eyre::Result<()> {
    let (_repo, review) = staged_change(
        |repo| stage_entry(repo, "120000", "target.rs", "link"),
        |repo| stage_entry(repo, "100644", "fn injected() {}\n", "link"),
    )?;
    let analysis = latest_analysis(&review)?;
    assert_that!(file_units(&analysis), elements_are![eq(&FileUnit::Type)]);
    let chunk = analysis
        .units
        .iter()
        .find_map(|unit| unit.chunk())
        .ok_or_else(|| eyre::eyre!("no content chunk"))?;
    assert_that!(chunk.added.as_str(), eq("fn injected() {}\n"));
    let history = review.history()?;
    let view = history.current_view()?;
    let description = view.describe(view.unit_ids()[0])?.unwrap_or_default();
    assert!(
        description.contains(r#"symlink (120000) to "target.rs""#),
        "{description}"
    );
    // The entries carry every value, for front ends to show in full.
    let (old, new) = view
        .entries(view.unit_ids()[0])?
        .ok_or_else(|| eyre::eyre!("a file unit has entries"))?;
    assert_eq!(old, r#"link symlink (120000) to "target.rs""#);
    assert!(new.starts_with("link file (100644, blob "), "{new}");
    Ok(())
}

/// A file that becomes a directory: its own units resolve exactly, apart from the files that
/// now live below a directory of its name.
#[test]
fn a_file_resolves_apart_from_a_directory_of_its_name() -> eyre::Result<()> {
    let (_repo, review) = staged_change(
        |repo| stage_entry(repo, "100644", "fn old() {}\n", "foo"),
        |repo| {
            repo.git(&["rm", "--cached", "-q", "foo"])?;
            stage_entry(repo, "100644", "fn a() {}\n", "foo/a.rs")?;
            stage_entry(repo, "100644", "fn b() {}\n", "foo/b.rs")
        },
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let own = view.units_of_file("foo");
    assert_ne!(own.len(), 0);
    for &unit in &own {
        assert_eq!(view.file(unit)?.display_path(), "foo");
    }
    let below = view.units_under(&["foo".to_owned()])?;
    assert!(
        below.len() > own.len(),
        "the folder operation still takes every file"
    );
    assert_eq!(view.units_of_file("foo/a.rs").len(), 1);
    Ok(())
}

/// Replacing a regular file with a submodule shows the removed code and the submodule commit.
#[test]
fn file_to_submodule_shows_removed_content() -> eyre::Result<()> {
    let commit = "1".repeat(40);
    let (_repo, review) = staged_change(
        |repo| stage_entry(repo, "100644", "fn removed() {}\n", "vendor"),
        |repo| stage_gitlink(repo, &"1".repeat(40), "vendor"),
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let analysis = view
        .analysis()
        .ok_or_else(|| eyre::eyre!("missing sealed analysis"))?;
    assert!(
        analysis
            .units
            .iter()
            .filter_map(|unit| unit.chunk())
            .any(|chunk| chunk.removed == "fn removed() {}\n")
    );
    let described: Vec<String> = view
        .unit_ids()
        .into_iter()
        .filter_map(|id| view.describe(id).ok().flatten())
        .collect();
    assert!(
        described.iter().any(|text| text.contains(&commit)),
        "{described:?}"
    );
    Ok(())
}

/// A symlink retarget and a submodule update show both old and new values.
#[test]
fn symlink_and_submodule_updates_show_both_values() -> eyre::Result<()> {
    let (old_commit, new_commit) = ("1".repeat(40), "2".repeat(40));
    let (_repo, review) = staged_change(
        |repo| {
            stage_entry(repo, "120000", "old-target", "link")?;
            stage_gitlink(repo, &"1".repeat(40), "sub")
        },
        |repo| {
            stage_entry(repo, "120000", "new-target", "link")?;
            stage_gitlink(repo, &"2".repeat(40), "sub")
        },
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let described: Vec<String> = view
        .unit_ids()
        .into_iter()
        .filter_map(|id| view.describe(id).ok().flatten())
        .collect();
    assert_that!(
        described,
        unordered_elements_are![
            eq(&r#"symlink target changed: "old-target" -> "new-target""#.to_owned()),
            eq(&format!(
                "submodule commit changed: {old_commit} -> {new_commit}"
            )),
        ]
    );
    let analysis = view
        .analysis()
        .ok_or_else(|| eyre::eyre!("missing sealed analysis"))?;
    let link = analysis
        .files
        .iter()
        .find(|file| file.display_path() == "link")
        .ok_or_else(|| eyre::eyre!("no link"))?;
    assert_that!(
        link.new
            .as_ref()
            .and_then(|side| side.link_target.as_deref()),
        some(eq("new-target"))
    );
    Ok(())
}

/// Symlink targets that differ only in bytes that are not UTF-8 stay distinguishable: they are
/// stored and shown escaped, never decoded lossily.
#[test]
fn undecodable_symlink_targets_stay_distinct() -> eyre::Result<()> {
    let stage_link = |repo: &TestRepo, target: &[u8]| -> eyre::Result<()> {
        let blob_file = repo.path().join(".git/staged-blob");
        std::fs::write(&blob_file, target)?;
        let blob = repo.git(&["hash-object", "-w", &blob_file.display().to_string()])?;
        std::fs::remove_file(&blob_file)?;
        repo.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{blob},link"),
        ])?;
        Ok(())
    };
    let (_repo, review) = staged_change(
        |repo| stage_link(repo, b"dir/\x80"),
        |repo| stage_link(repo, b"dir/\x81"),
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let described: Vec<String> = view
        .unit_ids()
        .into_iter()
        .filter_map(|id| view.describe(id).ok().flatten())
        .collect();
    assert_that!(
        described,
        elements_are![eq(
            &r#"symlink target changed: "dir/\x80" -> "dir/\x81""#.to_owned()
        )]
    );
    Ok(())
}

/// Every file carries its change kind and tone: the demo covers additions, renames, moves,
/// formatting-only, generated, lockfile, binary and mode changes.
#[test]
fn files_carry_their_change_kind() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let review = review_core::demo::prepare(
        &review_core::demo::DemoPaths::under(dir.path()),
        &review_core::demo::fixture_dir(),
        review_core::demo::DemoRequest::Fresh,
    )?;
    let history = review.history()?;
    let status = history.current_view()?.status();
    let tone = |path: &str| {
        status
            .files
            .iter()
            .find(|file| file.path == path)
            .map(|file| (file.change.kind, file.change.tone()))
    };
    assert_that!(
        tone("src/format.rs"),
        some(eq((ChangeKind::Added, FileTone::Added)))
    );
    // An added file that only holds moved code reads as a move.
    assert_that!(
        tone("src/hash.rs"),
        some(eq((ChangeKind::Added, FileTone::Moved)))
    );
    assert_that!(
        tone("src/compat.rs"),
        some(eq((ChangeKind::Renamed, FileTone::Renamed)))
    );
    assert_that!(
        tone("src/engine.rs"),
        some(eq((ChangeKind::Modified, FileTone::Modified)))
    );
    assert_that!(
        tone("src/parser.rs"),
        some(eq((ChangeKind::Modified, FileTone::FormattingOnly)))
    );
    assert_that!(
        tone("Cargo.lock"),
        some(eq((ChangeKind::Modified, FileTone::Generated)))
    );
    let entry_changes = |path: &str| {
        status
            .files
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.change.entry_changes.clone())
    };
    assert_that!(
        entry_changes("assets/logo.bin"),
        some(eq(&vec![FileUnit::Binary]))
    );
    assert_that!(
        entry_changes("scripts/release.sh"),
        some(eq(&vec![FileUnit::Mode]))
    );
    let moves: Vec<&str> = status
        .files
        .iter()
        .filter(|file| file.change.moves)
        .map(|file| file.path.as_str())
        .collect();
    assert_that!(
        moves,
        eq(&vec![
            "src/format.rs",
            "src/hash.rs",
            "src/report.rs",
            "src/util.rs"
        ])
    );
    Ok(())
}

/// A PDF is one binary unit even when its bytes are all ASCII, and a mark made while an
/// analysis of the format before read it as lines of text reopens once it is analyzed again.
#[test]
fn an_ascii_pdf_is_one_unit_and_a_mark_on_its_text_reopens() -> eyre::Result<()> {
    let old = indoc! {"
        %PDF-1.4
        % one
    "};
    let new = indoc! {"
        %PDF-1.4
        % two
    "};
    let repo = TestRepo::new()?;
    repo.write("doc.pdf", old)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("doc.pdf", new)?;
    repo.commit("change")?;
    let review = repo.review()?;
    let revision = refresh(&review)?;
    assert_that!(
        file_units(&latest_analysis(&review)?),
        elements_are![eq(&FileUnit::Binary)]
    );

    // The cached analysis as the format before wrote it: the PDF's lines, one chunk.
    let cached = cached_analyses(&review)?
        .pop()
        .ok_or_else(|| eyre::eyre!("no cached analysis"))?;
    let mut analysis: serde_json::Value = serde_json::from_slice(&std::fs::read(&cached)?)?;
    let chunk = review_core::analysis::Chunk::between(old, new)
        .pop()
        .ok_or_else(|| eyre::eyre!("no chunk"))?;
    analysis["units"][0]["kind"] = serde_json::to_value(UnitKind::Chunk(chunk))?;
    std::fs::write(&cached, serde_json::to_vec(&analysis)?)?;
    let review = repo.review()?;
    mark_all(&review, revision, MarkVerdict::Seen)?;
    assert!(
        summaries(&review.history()?, revision)?[0]
            .state
            .is_reviewed()
    );

    // An older format's analysis is computed again, and the mark on its text has no unit.
    analysis["format"] = (review_core::analysis::ANALYSIS_FORMAT - 1).into();
    std::fs::write(&cached, serde_json::to_vec(&analysis)?)?;
    let units = summaries(&repo.review()?.history()?, revision)?;
    assert_that!(units, len(eq(1)));
    assert_that!(units[0].unit.kind, eq(&UnitKind::File(FileUnit::Binary)));
    assert_that!(units[0].state, eq(UnitState::New));
    Ok(())
}

/// Every analysis and correspondence the review caches.
fn cached_analyses(review: &Review) -> eyre::Result<Vec<std::path::PathBuf>> {
    let mut cached = Vec::new();
    for entry in std::fs::read_dir(review.dir().root().join("analysis"))? {
        cached.push(entry?.path());
    }
    Ok(cached)
}

/// Every mark, partial approval and note recorded while analyses had the format before carries
/// exactly once they are computed again: a format bump analyzes again and changes no review
/// state, a binary PDF's, a PDF's that is not UTF-8 and an image's included, each PDF keeping
/// the unit the format before gave it, also where only one version would have been text.
#[test]
fn review_state_survives_an_analysis_format_bump() -> eyre::Result<()> {
    // A PDF whose header comment is not UTF-8, with no NUL: not UTF-8 to every format.
    let latin = |version: &str| {
        let comment: &[u8] = &[b'%', 0xe2, 0xe3, 0xcf, 0xd3];
        [b"%PDF-1.4 ".as_slice(), comment, version.as_bytes()].concat()
    };
    let repo = TestRepo::new()?;
    let base = rust_functions(20);
    repo.write("src/lib.rs", &base)?;
    repo.write("image.bin", "\0PNG one")?;
    repo.write("scan.pdf", &["%PDF-1.4", "\0one"].join("\n"))?;
    std::fs::write(repo.path().join("latin.pdf"), latin("one"))?;
    // PDFs whose base is text and whose head is not UTF-8, or too large to read: opaque to
    // every format, as the head makes them.
    let ascii = |version: &str| ["%PDF-1.4", version].join(" ");
    repo.write("mixed.pdf", &ascii("one"))?;
    repo.write("grown.pdf", &ascii("one"))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let edited = base
        .replace("let value = 3;", "let value = 30;")
        .replace("let value = 12;", "let value = 120;");
    repo.write("src/lib.rs", &edited)?;
    repo.write("image.bin", "\0PNG two")?;
    repo.write("scan.pdf", &["%PDF-1.4", "\0two"].join("\n"))?;
    std::fs::write(repo.path().join("latin.pdf"), latin("two"))?;
    std::fs::write(repo.path().join("mixed.pdf"), latin("two"))?;
    let mut grown = ascii("two").into_bytes();
    grown.resize(
        usize::try_from(review_core::git::MAX_TEXT_BLOB_BYTES)? + 1,
        b' ',
    );
    std::fs::write(repo.path().join("grown.pdf"), grown)?;
    repo.commit("edit")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    assert_that!(
        file_units(&latest_analysis(&review)?),
        unordered_elements_are![
            eq(&FileUnit::Binary),
            eq(&FileUnit::Binary),
            eq(&FileUnit::NotUtf8),
            eq(&FileUnit::NotUtf8),
            eq(&FileUnit::Oversized)
        ]
    );
    let history = review.history()?;
    let units = summaries(&history, first)?;
    let view = history.view(first)?;
    // One of the file's two chunks, the image and the PDF approved, the other chunk noted.
    let chunks: Vec<_> = units
        .iter()
        .filter(|unit| unit.unit.chunk().is_some())
        .collect();
    assert_that!(chunks, len(eq(2)));
    let marked: Vec<_> = units
        .iter()
        .filter(|unit| unit.unit.chunk().is_none() || unit.id == chunks[0].id)
        .map(|unit| unit.id)
        .collect();
    review.mark(&view, &marked, MarkVerdict::Seen)?;
    review.note(&view, chunks[1].id, "why 120?")?;
    for path in ["latin.pdf", "mixed.pdf", "grown.pdf"] {
        let unit = units
            .iter()
            .find(|unit| unit.path == path)
            .ok_or_else(|| eyre::eyre!("no unit of {path}"))?;
        review.note(&view, unit.id, &format!("a note on {path}"))?;
    }
    // A second revision the marks carry into.
    repo.write(
        "src/lib.rs",
        &edited.replace("let value = 17;", "let value = 170;"),
    )?;
    repo.commit("more")?;
    let second = refresh(&review)?;

    let state = |review: &Review| review_state(review, &[first, second]);
    let before = state(&review)?;
    assert!(before.iter().any(|line| line.contains("why 120?")));
    for path in ["latin.pdf", "mixed.pdf", "grown.pdf"] {
        assert!(
            before
                .iter()
                .any(|line| line.contains(&format!("a note on {path}")))
        );
    }

    format_before(&review)?;
    assert_that!(state(&repo.review()?)?, eq(&before));
    Ok(())
}

/// Every unit's state and every note of `revisions`, and the warnings, a line each.
fn review_state(review: &Review, revisions: &[RevisionNumber]) -> eyre::Result<Vec<String>> {
    let history = review.history()?;
    let mut state = Vec::new();
    for &revision in revisions {
        for unit in summaries(&history, revision)? {
            state.push(format!("{} {} {:?}", unit.id, unit.path, unit.state));
        }
        for note in history.view(revision)?.notes() {
            state.push(format!("{note:?}"));
        }
    }
    state.extend(history.warnings().iter().cloned());
    Ok(state)
}

/// Rewrites every analysis `review` caches as the format before wrote it, and every
/// correspondence as one of another format, which a correspondence of the analyses before is.
fn format_before(review: &Review) -> eyre::Result<()> {
    let older = review_core::analysis::ANALYSIS_FORMAT - 1;
    for cached in cached_analyses(review)? {
        let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&cached)?)?;
        *json
            .get_mut("format")
            .ok_or_else(|| eyre::eyre!("no format in {}", cached.display()))? = older.into();
        std::fs::write(&cached, serde_json::to_vec(&json)?)?;
    }
    Ok(())
}
