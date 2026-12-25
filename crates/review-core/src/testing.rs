//! Temporary git repositories for the unit tests, and a check of how their time grows.

use std::path::Path;
use std::process::Command;

use color_eyre::eyre;
use cpu_time::ThreadTime;

use crate::git::{PrivateRepo, Repo};

/// Isolates the tests' git commands from the user's and the system's configuration, with the
/// workspace's `tests/gitconfig` in place of the user's, and pins the commit identity.
pub(crate) const GIT_ENV: [(&str, &str); 6] = [
    (
        "GIT_CONFIG_GLOBAL",
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/gitconfig"),
    ),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_AUTHOR_NAME", "Test"),
    ("GIT_AUTHOR_EMAIL", "test@example.com"),
    ("GIT_COMMITTER_NAME", "Test"),
    ("GIT_COMMITTER_EMAIL", "test@example.com"),
];

/// Checks that the time `work` takes grows with the size it is given, not with its square.
///
/// It compares two sizes by the CPU time of this thread, so neither a slow machine nor a busy one
/// changes the answer: four times the size takes four times as long, or sixteen times when the
/// time grows with the square.
pub(crate) fn grows_linearly(
    size: usize,
    mut work: impl FnMut(usize) -> eyre::Result<()>,
) -> eyre::Result<()> {
    let mut time = |size| {
        let started = ThreadTime::now();
        work(size)?;
        eyre::Ok(started.elapsed())
    };
    // The first run also fills caches.
    time(size)?;
    let (small, large) = (time(size)?, time(size * 4)?);
    assert!(
        large < small * 8,
        "{size} took {small:?} and four times as many {large:?}"
    );
    Ok(())
}

/// Runs git in `dir`, isolated as [`GIT_ENV`] says, and returns its trimmed standard output.
pub(crate) fn git(dir: &Path, args: &[&str]) -> eyre::Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .envs(GIT_ENV)
        .output()?;
    eyre::ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// Stages bytes at `mode` without writing any file to the working tree, including for empty blobs.
pub(crate) fn stage_mode_bytes(dir: &Path, files: &[(&str, &Path, &[u8])]) -> eyre::Result<()> {
    use std::io::Write as _;
    use std::process::Stdio;

    use color_eyre::eyre::OptionExt as _;

    let command = || {
        let mut git = Command::new("git");
        git.arg("-C").arg(dir).envs(GIT_ENV);
        git
    };
    for &(mode, path, bytes) in files {
        let mut hash = command()
            .args(["hash-object", "-w", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        hash.stdin
            .take()
            .ok_or_eyre("hash-object has no stdin")?
            .write_all(bytes)?;
        let output = hash.wait_with_output()?;
        eyre::ensure!(output.status.success(), "git hash-object failed");
        let oid = String::from_utf8(output.stdout)?;
        let status = command()
            .args(["update-index", "--add", "--cacheinfo", mode, oid.trim()])
            .arg(path)
            .status()?;
        eyre::ensure!(status.success(), "git update-index failed for {path:?}");
    }
    Ok(())
}

/// Stages regular-file bytes without writing any file to the working tree, including empty blobs.
#[cfg(unix)]
pub(crate) fn stage_bytes(dir: &Path, files: &[(&Path, &[u8])]) -> eyre::Result<()> {
    let entries: Vec<_> = files
        .iter()
        .map(|&(path, bytes)| ("100644", path, bytes))
        .collect();
    stage_mode_bytes(dir, &entries)
}

/// Removes an entry from the index, leaving the working tree alone.
#[cfg(unix)]
pub(crate) fn remove_from_index(dir: &Path, path: &Path) -> eyre::Result<()> {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .envs(GIT_ENV)
        .args(["update-index", "--force-remove", "--"])
        .arg(path)
        .status()?;
    eyre::ensure!(status.success(), "git update-index failed for {path:?}");
    Ok(())
}

/// A repository on `main` with `files` committed, written as given.
pub(crate) fn committed(files: &[(&str, &str)]) -> eyre::Result<tempfile::TempDir> {
    let repo = tempfile::tempdir()?;
    git(repo.path(), &["init", "--quiet", "--initial-branch=main"])?;
    for (path, text) in files {
        let path = repo.path().join(path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, text)?;
    }
    git(repo.path(), &["add", "--all"])?;
    git(
        repo.path(),
        &["commit", "--quiet", "--no-verify", "-m", "base"],
    )?;
    Ok(repo)
}

/// A private repository for `source` in a directory of its own, with the directory.
pub(crate) fn private(source: &Repo) -> eyre::Result<(tempfile::TempDir, PrivateRepo)> {
    let data = tempfile::tempdir()?;
    let private = PrivateRepo::open(&data.path().join("archive"), source)?;
    Ok((data, private))
}

#[cfg(unix)]
#[test]
fn staging_empty_bytes_keeps_the_entry_until_explicit_removal() -> eyre::Result<()> {
    let repo = tempfile::tempdir()?;
    let dir = repo.path();
    let path = Path::new("empty.txt");
    git(dir, &["init", "--quiet", "--initial-branch=main"])?;
    stage_bytes(dir, &[(path, b"")])?;
    assert_eq!(git(dir, &["ls-files"])?, "empty.txt");
    assert_eq!(git(dir, &["cat-file", "-s", ":empty.txt"])?, "0");
    assert!(!dir.join(path).exists());

    remove_from_index(dir, path)?;
    assert_eq!(git(dir, &["ls-files"])?, "");
    Ok(())
}
