//! Capturing a working tree: staging what changed in it on a copy of its index.

use std::collections::BTreeSet;
use std::process::Command;

use super::Cli;
use super::attributes::check_at;
use super::scratch::{Objects, Scratch};
use crate::error::Error;
use crate::git::Busy;
use crate::ids::ObjectId;

/// The tree a capture of a working tree records, and the `HEAD` it was taken on.
pub(in crate::git) struct CapturedTree {
    pub tree: ObjectId,
    /// `None` when `HEAD` is unborn.
    pub head: Option<ObjectId>,
    /// The changed paths under a filter driver, which keep their staged entry; see
    /// [`LeftOut::filtered`](crate::git::LeftOut::filtered).
    pub filtered: BTreeSet<Vec<u8>>,
    /// The paths git cannot read; see
    /// [`LeftOut::unreadable`](crate::git::LeftOut::unreadable).
    pub unreadable: BTreeSet<Vec<u8>>,
}

/// Writes the tree a capture of `source` records, from a copy of its index updated with every
/// change in the working tree but those it leaves out, with every filter driver off, keeping
/// what it imports and writes where `objects` says; `extra_roots` are imported along.
///
/// `scanned` runs once the changed paths are known and before they are staged, where a test
/// changes the working tree meanwhile.
pub(in crate::git) fn capture(
    archive: &Cli,
    source: &Cli,
    objects: Objects,
    extra_roots: &[ObjectId],
    scanned: &mut dyn FnMut() -> Result<(), Error>,
) -> Result<CapturedTree, Error> {
    let scratch = Scratch::new_with_roots(archive, source, objects, extra_roots)?;
    if scratch.unmerged() {
        return Err(Error::GitBusy(Busy::Unmerged));
    }
    let head = scratch.head().cloned();
    // Every command below reads the working tree or the copied index, and refreshing a
    // cached stat could run a clean filter on any tracked file; none can, since the
    // scratch's commands know no filter driver.
    let Changed {
        paths,
        deleted,
        mut unreadable,
    } = changed_paths(&scratch)?;
    let filtered = filtered_paths(&scratch, head.as_ref(), &paths)?;
    scanned()?;
    // Only the paths the scan found changed and unfiltered are staged, by name: a path that
    // changed since, maybe one under a filter driver, waits for the next capture rather
    // than going in as bytes no one classified.
    let unfiltered = |path: &&Vec<u8>| !filtered.contains(*path);
    // Deletions go first, by name alone: git reads nothing of a path it removes, so one
    // beyond a symbolic link that replaced its directory goes too, which `--remove` refuses.
    let removed: Vec<&[u8]> = deleted
        .iter()
        .filter(unfiltered)
        .map(Vec::as_slice)
        .collect();
    if !removed.is_empty() {
        tracing::info_span!("update_index_remove", count = removed.len()).in_scope(|| {
            Cli::run_command_with_paths(
                scratch.command(),
                &["update-index", "--force-remove", "-z", "--stdin"],
                removed,
                &[0],
            )
        })?;
    }
    // A path gone since the scan is removed, and one that turned from a file into a
    // directory, or back, replaces what was there.
    let added: Vec<&[u8]> = paths
        .iter()
        .filter(unfiltered)
        .filter(|path| !deleted.contains(*path))
        // An untracked nested repository is listed as a directory, `nested/`, and staged
        // as its commit.
        .map(|path| path.strip_suffix(b"/").unwrap_or(path))
        .collect();
    let refused = add(&scratch, &added)?;
    unreadable.extend(refused.into_iter().map(<[u8]>::to_vec));

    // Every object the index names is here, so writing the tree checks that the tree has
    // all it reaches.
    let tree = tracing::info_span!("write_tree")
        .in_scope(|| Cli::run_command(scratch.command(), ["write-tree"]))?;
    let tree = ObjectId::parse(String::from_utf8_lossy(&tree.stdout).trim())?;
    Ok(CapturedTree {
        tree,
        head,
        filtered,
        unreadable,
    })
}

/// Stages what is on disk at `paths` in the index `scratch` holds, and returns those git refuses,
/// such as a file the user may not read.
///
/// Git adds every path it is given or none, so a batch it refuses is halved until each path it
/// refuses stands alone.
///
/// # Errors
///
/// Returns an error when git fails for another reason than a path, such as an archive it cannot
/// write to, since the capture would then lack every change.
#[tracing::instrument(name = "update_index_add", skip_all, fields(count = paths.len()))]
fn add<'a>(scratch: &Scratch, paths: &[&'a [u8]]) -> Result<Vec<&'a [u8]>, Error> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let args = [
        "update-index",
        "--add",
        "--remove",
        "--replace",
        "-z",
        "--stdin",
    ];
    let given = paths.iter().copied();
    match Cli::run_command_with_paths(scratch.command(), &args, given, &[0]) {
        Ok(_) => Ok(Vec::new()),
        Err(Error::CommandFailed { stderr, .. })
            if stderr.contains("Unable to process path")
                && !stderr.contains("failed to insert into database") =>
        {
            if paths.len() == 1 {
                return Ok(paths.to_vec());
            }
            let (first, second) = paths.split_at(paths.len() / 2);
            let mut refused = add(scratch, first)?;
            refused.extend(add(scratch, second)?);
            Ok(refused)
        }
        Err(err) => Err(err),
    }
}

/// Lists the paths that differ in the working tree from the index `scratch` holds: modified,
/// deleted and untracked paths that are not ignored.
///
/// A submodule counts only when its commit moved, which is all a capture records of it; git
/// never runs in its checkout to see whether it is dirty, since a filter driver configured
/// only there would run.
#[tracing::instrument(skip_all)]
fn changed_paths(scratch: &Scratch) -> Result<Changed, Error> {
    let modified = Cli::run_command(
        scratch.command(),
        [
            "diff-files",
            "-z",
            "--name-status",
            "--ignore-submodules=dirty",
        ],
    )?;
    let untracked = Cli::run_command(
        scratch.command(),
        [
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--full-name",
            ":/",
        ],
    )?;
    // `diff-files -z --name-status` prints a status, then its path, each ending in NUL.
    let fields: Vec<&[u8]> = modified
        .stdout
        .split(|&byte| byte == 0)
        .filter(|field| !field.is_empty())
        .collect();
    let (records, _) = fields.as_chunks::<2>();
    let mut deleted = BTreeSet::new();
    let mut paths: Vec<Vec<u8>> = Vec::new();
    for [status, path] in records {
        if status.starts_with(b"D") {
            deleted.insert(path.to_vec());
        }
        paths.push(path.to_vec());
    }
    paths.extend(
        untracked
            .stdout
            .split(|&byte| byte == 0)
            .filter(|path| !path.is_empty())
            .map(<[u8]>::to_vec),
    );
    paths.sort();
    paths.dedup();
    let mut unreadable = BTreeSet::new();
    // Git also warns there about other things, such as a line of `.gitattributes`.
    let files = skipped(&modified.stderr, b"", b": ");
    unreadable.extend(files.into_iter().filter(|path| scratch.hides(path)));
    let folder = b"warning: could not open directory '";
    unreadable.extend(skipped(&untracked.stderr, folder, b"': "));
    Ok(Changed {
        paths,
        deleted,
        unreadable,
    })
}

/// The paths that git skipped, as it `said` on standard error: on each line `before`, the path,
/// `after` and the reason.
fn skipped(said: &[u8], before: &[u8], after: &[u8]) -> Vec<Vec<u8>> {
    said.split(|&byte| byte == b'\n')
        .filter_map(|line| {
            let line = line.strip_prefix(before)?;
            let end = line
                .windows(after.len())
                .rposition(|found| found == after)?;
            Some(line.get(..end)?.to_vec())
        })
        .collect()
}

/// The paths that differ in the working tree from the index.
struct Changed {
    /// Every one, sorted.
    paths: Vec<Vec<u8>>,
    /// Those git finds gone from the working tree, deleted or beyond a symbolic link.
    deleted: BTreeSet<Vec<u8>>,
    /// The folders git cannot look into, and the tracked files in them: it skips both, says so
    /// only on standard error, and exits with 0.
    unreadable: BTreeSet<Vec<u8>>,
}

/// Returns those of `paths` whose `filter` attribute is set in the working tree's, the
/// index's or `HEAD`'s attributes, sorted.
#[tracing::instrument(skip_all, fields(paths = paths.len()))]
fn filtered_paths(
    scratch: &Scratch,
    head: Option<&ObjectId>,
    paths: &[Vec<u8>],
) -> Result<BTreeSet<Vec<u8>>, Error> {
    let mut filtered = BTreeSet::new();
    if paths.is_empty() {
        return Ok(filtered);
    }
    let mut look_up = |command: Command, args: &[&str]| -> Result<(), Error> {
        let output =
            Cli::run_command_with_paths(command, args, paths.iter().map(Vec::as_slice), &[0])?;
        let fields: Vec<&[u8]> = output.stdout.split(|&byte| byte == 0).collect();
        let (records, _) = fields.as_chunks::<3>();
        for [path, _, value] in records {
            if !matches!(*value, b"unspecified" | b"unset") {
                filtered.insert(path.to_vec());
            }
        }
        Ok(())
    };
    look_up(
        scratch.command(),
        &["check-attr", "-z", "--stdin", "filter"],
    )?;
    look_up(
        scratch.command(),
        &["check-attr", "-z", "--stdin", "--cached", "filter"],
    )?;
    if let Some(head) = head {
        check_at(
            scratch.version(),
            || scratch.command(),
            head,
            &["filter"],
            look_up,
        )??;
    }
    Ok(filtered)
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;
    use crate::git::Repo;
    use crate::testing;

    /// A file under a filter driver that the scan found clean and that changes before the
    /// capture stages what changed keeps its staged entry: its bytes on disk, which no filter
    /// cleaned, never go in.
    #[test]
    fn a_filtered_file_changed_after_the_scan_is_not_captured() -> eyre::Result<()> {
        let repo = testing::committed(&[
            (".gitattributes", "secret filter=crypt\n"),
            ("secret", "ciphertext\n"),
            ("a.rs", "fn a() {}\n"),
        ])?;
        testing::git(repo.path(), &["config", "filter.crypt.clean", "cat"])?;
        std::fs::write(repo.path().join("a.rs"), "fn a() { edited(); }\n")?;
        let git = Repo::discover(repo.path())?;
        let (_data, private) = testing::private(&git)?;
        let staged = testing::git(repo.path(), &["rev-parse", "HEAD:secret"])?;

        let captured = capture(
            &private.repo().cli,
            &git.cli,
            Objects::Private,
            &[],
            &mut || {
                std::fs::write(repo.path().join("secret"), "plaintext\n")
                    .map_err(|source| Error::io("write", repo.path().join("secret"), source))
            },
        )?;
        let tree = captured.tree.as_str();
        let blob = |spec: &str| testing::git(private.path(), &["rev-parse", spec]);
        assert_eq!(blob(&format!("{tree}:secret"))?, staged);
        let committed = testing::git(repo.path(), &["rev-parse", "HEAD:a.rs"])?;
        assert_ne!(
            blob(&format!("{tree}:a.rs"))?,
            committed,
            "the edit the scan found is captured"
        );
        Ok(())
    }

    /// An archive that cannot take an object fails the capture, rather than have it name every
    /// changed file as one git cannot read.
    #[cfg(unix)]
    #[test]
    fn an_archive_that_cannot_be_written_fails_the_capture() -> eyre::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let repo = testing::committed(&[("a.rs", "fn a() {}\n")])?;
        let git = Repo::discover(repo.path())?;
        let (_data, private) = testing::private(&git)?;
        capture(
            &private.repo().cli,
            &git.cli,
            Objects::Private,
            &[],
            &mut || Ok(()),
        )?;
        std::fs::write(repo.path().join("a.rs"), "fn a() { edited(); }\n")?;
        let objects = private.objects();
        let set_mode = |mode| {
            let folders = std::fs::read_dir(&objects)?.map(|entry| Ok(entry?.path()));
            let folders: Vec<_> = folders.collect::<std::io::Result<_>>()?;
            for folder in folders.iter().chain([&objects]) {
                std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode))?;
            }
            std::io::Result::Ok(())
        };
        set_mode(0o555)?;
        if std::fs::write(objects.join("probe"), "").is_ok() {
            eprintln!("skipped: permissions do not apply to this user");
            return Ok(());
        }
        let captured = capture(
            &private.repo().cli,
            &git.cli,
            Objects::Private,
            &[],
            &mut || Ok(()),
        );
        set_mode(0o755)?;
        assert!(captured.is_err());
        Ok(())
    }
}
