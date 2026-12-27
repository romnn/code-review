//! Copying objects from one repository into another.

use std::collections::HashSet;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use super::Cli;
use super::check::{BatchCheck, ObjectKind};
use super::read::object_lines;
use crate::error::Error;
use crate::ids::ObjectId;

/// Makes `roots` and everything they reach but a commit's parents present in `to`, copying what
/// is missing from `from` in one pack; see [`PrivateRepo::import`](crate::git::PrivateRepo::import).
///
/// Any commit, tree or blob already present in `to` is complete by the archive's atomic-pack
/// invariant, so incremental imports prune subtrees already in `to` instead of walking every
/// unchanged directory in `from`.
#[tracing::instrument(name = "archive_import", skip_all, fields(roots = roots.len()))]
pub(super) fn import(to: Cli<'_>, from: Cli<'_>, roots: &[ObjectId]) -> Result<(), Error> {
    if roots.is_empty() {
        return Ok(());
    }
    let from = to.beside(from);
    let unique = deduplicate(roots);
    if is_empty_object_db(to) {
        let objects = from.closure(&unique)?;
        if objects.is_empty() {
            return Ok(());
        }
        return copy_pack(from, to, &[], object_lines(&objects));
    }
    let missing_roots = to.missing(&unique)?;
    if missing_roots.is_empty() {
        return Ok(());
    }
    let objects = missing_closure(to, from, &missing_roots)?;
    if objects.is_empty() {
        return Ok(());
    }
    copy_pack(from, to, &[], object_lines(&objects))
}

/// Makes everything `roots` reach but a commit's parents present in `to`, whether the roots are
/// there or not; see [`PrivateRepo::restore`](crate::git::PrivateRepo::restore).
#[tracing::instrument(name = "archive_restore", skip_all, fields(roots = roots.len()))]
pub(super) fn restore(to: Cli<'_>, from: Cli<'_>, roots: &[ObjectId]) -> Result<(), Error> {
    if roots.is_empty() {
        return Ok(());
    }
    let objects = to.missing(&from.closure(roots)?)?;
    if objects.is_empty() {
        return Ok(());
    }
    copy_pack(from, to, &[], object_lines(&objects))
}

/// Returns `oids` without duplicates, preserving first-seen order.
fn deduplicate(oids: &[ObjectId]) -> Vec<ObjectId> {
    let mut seen = HashSet::with_capacity(oids.len());
    let mut unique = Vec::with_capacity(oids.len());
    for oid in oids {
        if seen.insert(oid) {
            unique.push(oid.clone());
        }
    }
    unique
}

/// Whether the object database of `cli`'s repository has no packs, no loose objects and no alternates yet.
///
/// Only checks the bare directory layout; any uncertainty returns `false` so callers fall back to
/// querying `git cat-file`.
fn is_empty_object_db(cli: Cli<'_>) -> bool {
    let objects = cli.place.paths.git_dir.join("objects");
    if objects.join("info/alternates").exists() {
        return false;
    }
    let Ok(packs) = std::fs::read_dir(objects.join("pack")) else {
        return false;
    };
    for entry in packs {
        let Ok(entry) = entry else {
            return false;
        };
        if entry
            .path()
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pack"))
        {
            return false;
        }
    }
    let Ok(entries) = std::fs::read_dir(&objects) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        if name.len() == 2 && name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            let Ok(mut fanout) = std::fs::read_dir(entry.path()) else {
                return false;
            };
            if fanout.next().is_some() {
                return false;
            }
        }
    }
    true
}

/// A persistent `git cat-file --batch` process reading raw commit, tree and tag payloads.
struct ObjectReader {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl ObjectReader {
    fn spawn(cli: Cli<'_>) -> Result<Self, Error> {
        let mut child = cli
            .command()
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|source| Error::Spawn {
                program: "git",
                args: "cat-file --batch".to_owned(),
                source,
            })?;
        let stdin = child.stdin.take();
        let stdout =
            child
                .stdout
                .take()
                .map(BufReader::new)
                .ok_or_else(|| Error::UnexpectedOutput {
                    program: "git",
                    command: "cat-file --batch".to_owned(),
                    detail: "no stdout pipe".to_owned(),
                })?;
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    fn read(&mut self, oid: &ObjectId) -> Result<(ObjectKind, Vec<u8>), Error> {
        let io_error = |source| Error::io("talk to git cat-file --batch", oid.as_str(), source);
        let stdin = self.stdin.as_mut().ok_or_else(|| Error::UnexpectedOutput {
            program: "git",
            command: "cat-file --batch".to_owned(),
            detail: "stdin closed".to_owned(),
        })?;
        writeln!(stdin, "{oid}").map_err(io_error)?;
        stdin.flush().map_err(io_error)?;

        let mut header = String::new();
        self.stdout.read_line(&mut header).map_err(io_error)?;
        let header = header.trim_end();
        if header.ends_with(" missing") || header.is_empty() {
            return Err(Error::MissingObjects(vec![oid.clone()]));
        }
        let unexpected = || Error::UnexpectedOutput {
            program: "git",
            command: "cat-file --batch".to_owned(),
            detail: header.to_owned(),
        };
        let mut fields = header.split(' ');
        let (Some(_), Some(kind), Some(size)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(unexpected());
        };
        let kind = ObjectKind::parse(kind).ok_or_else(unexpected)?;
        let size: usize = size.parse().map_err(|_| unexpected())?;
        let mut content = vec![0; size + 1];
        self.stdout.read_exact(&mut content).map_err(io_error)?;
        content.pop();
        Ok((kind, content))
    }
}

impl Drop for ObjectReader {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Err(err) = self.child.wait() {
            // Nothing can be done about a failed reap during drop.
            // ast-grep-ignore: no-explicit-drop
            drop(err);
        }
    }
}

/// Walks the closure of `missing_roots` in `from` (excluding commit parents and gitlinks),
/// pruning every subtree or object already present in `to`.
#[tracing::instrument(name = "missing_closure", skip_all, fields(roots = missing_roots.len()))]
fn missing_closure(
    to: Cli<'_>,
    from: Cli<'_>,
    missing_roots: &[ObjectId],
) -> Result<Vec<ObjectId>, Error> {
    let Some(first) = missing_roots.first() else {
        return Ok(Vec::new());
    };
    let hash_bytes = first.as_str().len() / 2;
    let mut from_check = BatchCheck::spawn(from)?;
    let mut from_reader: Option<ObjectReader> = None;
    let mut to_check: Option<BatchCheck> = None;

    let mut seen: HashSet<ObjectId> = missing_roots.iter().cloned().collect();
    let mut frontier: Vec<ObjectId> = missing_roots.to_vec();
    let mut needed: Vec<ObjectId> = Vec::new();
    let mut missing: Vec<ObjectId> = Vec::new();

    while !frontier.is_empty() {
        let kinds = from_check.types(&frontier)?;
        let mut candidates: Vec<ObjectId> = Vec::new();
        for (oid, kind) in frontier.into_iter().zip(kinds) {
            let Some(kind) = kind else {
                missing.push(oid);
                continue;
            };
            needed.push(oid.clone());
            if kind == ObjectKind::Blob {
                continue;
            }
            let reader = match &mut from_reader {
                Some(reader) => reader,
                None => from_reader.insert(ObjectReader::spawn(from)?),
            };
            let (read_kind, payload) = reader.read(&oid)?;
            match read_kind {
                ObjectKind::Commit => candidates.push(parse_commit_tree(&payload)?),
                ObjectKind::Tag => candidates.push(parse_tag_target(&payload)?),
                ObjectKind::Tree => {
                    candidates.extend(parse_tree_entries(&payload, hash_bytes)?);
                }
                ObjectKind::Blob => {}
            }
        }
        candidates.retain(|oid| seen.insert(oid.clone()));
        if candidates.is_empty() {
            frontier = Vec::new();
            continue;
        }
        let checker = match &mut to_check {
            Some(checker) => checker,
            None => to_check.insert(BatchCheck::spawn(to)?),
        };
        let present = checker.types(&candidates)?;
        frontier = candidates
            .into_iter()
            .zip(present)
            .filter_map(|(oid, kind)| kind.is_none().then_some(oid))
            .collect();
    }
    if missing.is_empty() {
        Ok(needed)
    } else {
        Err(Error::MissingObjects(missing))
    }
}

/// Extracts the root tree OID from a raw git commit object, ignoring its parent commits.
fn parse_commit_tree(bytes: &[u8]) -> Result<ObjectId, Error> {
    parse_header_oid(bytes, "tree ", "commit")
}

/// Extracts the target object OID from a raw git annotated tag object.
fn parse_tag_target(bytes: &[u8]) -> Result<ObjectId, Error> {
    parse_header_oid(bytes, "object ", "tag")
}

fn parse_header_oid(bytes: &[u8], prefix: &str, kind: &str) -> Result<ObjectId, Error> {
    for line in bytes.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            break;
        }
        if let Some(oid) = line.strip_prefix(prefix.as_bytes()) {
            let oid = std::str::from_utf8(oid).map_err(|_| Error::UnexpectedOutput {
                program: "git",
                command: "cat-file --batch".to_owned(),
                detail: format!("non-UTF-8 object id in {kind} header"),
            })?;
            return Ok(ObjectId::parse(oid)?);
        }
    }
    Err(Error::UnexpectedOutput {
        program: "git",
        command: "cat-file --batch".to_owned(),
        detail: format!("{kind} missing {prefix}header"),
    })
}

/// Parses raw binary git tree entries, skipping gitlink submodule entries (`160000`).
fn parse_tree_entries(bytes: &[u8], hash_bytes: usize) -> Result<Vec<ObjectId>, Error> {
    let mut entries = Vec::new();
    let mut cursor = bytes;
    let unexpected = |detail: &str| Error::UnexpectedOutput {
        program: "git",
        command: "cat-file --batch".to_owned(),
        detail: detail.to_owned(),
    };
    while !cursor.is_empty() {
        let Some(space) = cursor.iter().position(|&byte| byte == b' ') else {
            return Err(unexpected("tree entry missing space"));
        };
        let Some((mode, after_space)) = cursor.split_at_checked(space) else {
            return Err(unexpected("tree entry missing space"));
        };
        let Some((_, rest)) = after_space.split_first() else {
            return Err(unexpected("tree entry missing name"));
        };
        let Some(nul) = rest.iter().position(|&byte| byte == 0) else {
            return Err(unexpected("tree entry missing NUL"));
        };
        let Some((_, after_nul)) = rest
            .split_at_checked(nul)
            .and_then(|(_, rest)| rest.split_first())
        else {
            return Err(unexpected("tree entry missing NUL"));
        };
        let Some((raw_oid, tail)) = after_nul.split_at_checked(hash_bytes) else {
            return Err(unexpected("truncated tree entry object id"));
        };
        if mode != b"160000" {
            entries.push(ObjectId::parse(&encode_hex(raw_oid))?);
        }
        cursor = tail;
    }
    Ok(entries)
}

fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        write!(out, "{byte:02x}").ok();
    }
    out
}

/// Packs what `input` lists in `from`, as `git pack-objects` reads it with the options `options`,
/// and indexes the pack into `to`, streaming it from one to the other.
///
/// Skips delta search to keep imports fast. Packs keep Git's normal compression because the
/// archive can retain an imported pack indefinitely.
#[tracing::instrument(name = "copy_pack", skip_all, fields(bytes = input.len()))]
pub(super) fn copy_pack(
    from: Cli<'_>,
    to: Cli<'_>,
    options: &[&str],
    input: String,
) -> Result<(), Error> {
    let spawn_error = |args: &str, source| Error::Spawn {
        program: "git",
        args: args.to_owned(),
        source,
    };
    let mut pack = from
        .command()
        .args(["pack-objects", "--stdout", "--quiet", "--window=0"])
        .args(options)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| spawn_error("pack-objects", err))?;
    let packed = pack.stdout.take().map_or_else(Stdio::null, Stdio::from);
    let mut index = to.command();
    to.durable(&mut index);
    let index = index
        .args(["index-pack", "--stdin"])
        .stdin(packed)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| spawn_error("index-pack", err))?;
    let stdin = pack.stdin.take();
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        use std::io::Write as _;
        if let Some(mut stdin) = stdin {
            stdin.write_all(input.as_bytes())?;
        }
        Ok(())
    });
    let packed = pack
        .wait_with_output()
        .map_err(|err| spawn_error("pack-objects", err))?;
    let indexed = index
        .wait_with_output()
        .map_err(|err| spawn_error("index-pack", err))?;
    for (args, output) in [("pack-objects", packed), ("index-pack --stdin", indexed)] {
        if !output.status.success() {
            return Err(Error::CommandFailed {
                program: "git",
                args: args.to_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
    }
    match writer.join() {
        Ok(Err(err)) => Err(spawn_error("pack-objects", err)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;
    use crate::git::Repo;
    use crate::git::cli::of;
    use crate::testing;

    /// A commit whose message is not UTF-8, as `i18n.commitEncoding` allows, imports into a
    /// warm archive: only the object IDs in its headers are read as text.
    #[test]
    fn incremental_import_accepts_a_legacy_encoded_commit() -> eyre::Result<()> {
        let dir = testing::committed(&[("file", "before")])?;
        let first = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("file"), "after")?;
        let message = b"touch\xe9\n";
        std::fs::write(dir.path().join(".git/message"), message)?;
        testing::git(
            dir.path(),
            &[
                "-c",
                "i18n.commitEncoding=ISO-8859-1",
                "commit",
                "--quiet",
                "--no-verify",
                "-a",
                "-F",
                ".git/message",
            ],
        )?;
        let second = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;

        let source = Repo::discover(dir.path())?;
        let (_, payload) = ObjectReader::spawn(of(&source))?.read(&second)?;
        assert!(payload.ends_with(message));
        let (_data, private) = testing::private(&source)?;
        private.import(&source, std::slice::from_ref(&first))?;
        private.import(&source, std::slice::from_ref(&second))?;
        private.verify(&[first, second])?;
        Ok(())
    }

    /// An imported pack keeps Git's compression, since the archive may keep it for good.
    #[test]
    fn archive_import_compresses_loose_blobs() -> eyre::Result<()> {
        let contents = "a line of repeated text\n".repeat(8192);
        let dir = testing::committed(&[("file", &contents)])?;
        let commit = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let source = Repo::discover(dir.path())?;
        let (_data, private) = testing::private(&source)?;

        private.import(&source, std::slice::from_ref(&commit))?;
        private.verify(&[commit])?;
        let mut pack_bytes = 0;
        for entry in std::fs::read_dir(private.path().join("objects/pack"))? {
            let entry = entry?;
            if entry.path().extension().is_some_and(|ext| ext == "pack") {
                pack_bytes += entry.metadata()?.len();
            }
        }
        assert!(
            pack_bytes > 0 && pack_bytes < (contents.len() / 8) as u64,
            "{pack_bytes} pack bytes"
        );
        Ok(())
    }

    /// Incremental import prunes subtrees already present in the archive, imports only the
    /// changed commit, ancestor trees and blobs, and still leaves every root completely verified.
    #[test]
    fn incremental_import_prunes_archived_subtrees_and_verifies_complete() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        testing::git(dir.path(), &["init", "--quiet", "--initial-branch=main"])?;
        std::fs::create_dir_all(dir.path().join("keep/sub"))?;
        std::fs::create_dir_all(dir.path().join("edit"))?;
        std::fs::write(dir.path().join("keep/sub/a.rs"), "fn a() -> u32 { 1 }\n")?;
        std::fs::write(dir.path().join("keep/sub/b.rs"), "fn b() -> u32 { 2 }\n")?;
        std::fs::write(dir.path().join("edit/c.rs"), "fn c() -> u32 { 3 }\n")?;
        testing::git(dir.path(), &["add", "."])?;
        testing::git(
            dir.path(),
            &["commit", "--quiet", "--no-verify", "-m", "init"],
        )?;
        let first = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("edit/c.rs"), "fn c() -> u32 { 4 }\n")?;
        testing::git(
            dir.path(),
            &["commit", "--quiet", "--no-verify", "-am", "edit"],
        )?;
        let second = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let keep_tree = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD:keep"])?)?;
        let keep_blob = ObjectId::parse(&testing::git(
            dir.path(),
            &["rev-parse", "HEAD:keep/sub/a.rs"],
        )?)?;

        let source = Repo::discover(dir.path())?;
        let (_data, private) = testing::private(&source)?;
        assert!(is_empty_object_db(of(private.repo())));

        // Cold import takes commit 1 completely.
        private.import(&source, std::slice::from_ref(&first))?;
        assert!(!is_empty_object_db(of(private.repo())));
        private.verify(std::slice::from_ref(&first))?;

        // Incremental import of commit 2 must prune `keep/` and its blobs completely.
        let delta = missing_closure(
            of(private.repo()),
            of(&source),
            std::slice::from_ref(&second),
        )?;
        assert!(delta.contains(&second));
        assert!(
            !delta.contains(&keep_tree),
            "unchanged subtree must be pruned"
        );
        assert!(!delta.contains(&keep_blob), "unchanged blob must be pruned");

        private.import(&source, std::slice::from_ref(&second))?;
        private.verify(&[first, second])?;

        // A missing object in the source fails loudly with `Error::MissingObjects`.
        let ghost = ObjectId::parse(&"ab".repeat(20))?;
        let err = private.import(&source, std::slice::from_ref(&ghost));
        assert!(matches!(err, Err(Error::MissingObjects(missing)) if missing == [ghost]));
        Ok(())
    }

    /// Incremental tree parsing handles SHA-256 repositories (32-byte raw hashes in trees).
    #[cfg_attr(feature = "libgit2", ignore = "libgit2 reads no SHA-256 objects")]
    #[test]
    fn incremental_import_handles_sha256_repositories() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        testing::git(
            dir.path(),
            &[
                "init",
                "--quiet",
                "--initial-branch=main",
                "--object-format=sha256",
            ],
        )?;
        std::fs::create_dir_all(dir.path().join("nested"))?;
        std::fs::write(dir.path().join("nested/keep.rs"), "fn keep() {}\n")?;
        std::fs::write(dir.path().join("edit.rs"), "fn edit() -> u32 { 1 }\n")?;
        testing::git(dir.path(), &["add", "."])?;
        testing::git(
            dir.path(),
            &["commit", "--quiet", "--no-verify", "-m", "first"],
        )?;
        let first = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;

        std::fs::write(dir.path().join("edit.rs"), "fn edit() -> u32 { 2 }\n")?;
        testing::git(
            dir.path(),
            &["commit", "--quiet", "--no-verify", "-am", "second"],
        )?;
        let second = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let nested_tree =
            ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD:nested"])?)?;

        let source = Repo::discover(dir.path())?;
        let (_data, private) = testing::private(&source)?;
        private.import(&source, std::slice::from_ref(&first))?;
        let delta = missing_closure(
            of(private.repo()),
            of(&source),
            std::slice::from_ref(&second),
        )?;
        assert!(delta.contains(&second));
        assert!(!delta.contains(&nested_tree));

        private.import(&source, std::slice::from_ref(&second))?;
        private.verify(&[first, second])?;
        Ok(())
    }
}
