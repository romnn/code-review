//! Repositories cr owns in its data directory: the archive of a review's snapshots, and the
//! transient repositories fetches land in.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use super::Repo;
use crate::error::Error;
use crate::ids::ObjectId;
use crate::store::InUse;

/// A bare repository cr owns in its data directory, the only kind of repository a git command
/// that writes runs against.
///
/// It takes objects from the reviewed repository only by an explicit list of objects in a pack
/// of their own: as an alternate, git would date the reviewed repository's objects anew whenever
/// it writes one it finds there, so only a repository that writes nothing but packs has it as
/// one ([`FetchRepo::borrow`](super::FetchRepo::borrow)).
/// Its commands run in the reviewed clone's directory with the clone's configuration as the
/// clone read it when the repository was opened (see [`Repo::clone_context`]), and its
/// `info/attributes`, so they see files and run git's diff as the clone does.
#[derive(Debug, Clone)]
pub(crate) struct PrivateRepo {
    repo: Repo,
    /// The hash algorithm of its objects, the reviewed repository's: `sha1` or `sha256`.
    format: String,
}

impl PrivateRepo {
    /// Opens the private repository at `path`, an absolute path, for the reviewed repository
    /// `source`, creating it as a bare repository with `source`'s object format on first use;
    /// its commands get the variables and prompting `source`'s get.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InsideRepository`] for a `path` inside `source`'s working tree or git
    /// directories, and an error when the repository cannot be created or `source`'s
    /// configuration cannot be read.
    pub(crate) fn open(path: &Path, source: &Repo) -> Result<Self, Error> {
        refuse_inside(path, source)?;
        let private = Self {
            repo: Repo {
                version: source.version,
                work_tree: None,
                git_dir: path.to_path_buf(),
                common_dir: path.to_path_buf(),
                env: source.env.clone(),
                no_prompts: source.no_prompts,
                clone: Some(source.clone_context()?),
                lease: None,
            },
            format: source.object_format()?,
        };
        if !path.join("HEAD").exists() {
            // No template, which could name hooks or alternates of its own.
            let format = format!("--object-format={}", private.format);
            let mut init = private.repo.unbound();
            private.repo.durable(&mut init);
            init.args(["init", "--quiet", "--bare", "--template=", &format])
                .arg(path);
            Repo::run_command(init, [] as [&str; 0])?;
        }
        // Replaced whole, since a window may be reading the archive meanwhile.
        let attributes = source.common_dir().join("info/attributes");
        let copy = path.join("info/attributes");
        match std::fs::read(&attributes) {
            Ok(bytes) if std::fs::read(&copy).ok().as_ref() != Some(&bytes) => {
                crate::store::create_dir(&path.join("info"))?;
                crate::store::write_atomic(&copy, &bytes)?;
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::remove_file(&copy) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(Error::io("remove", copy, err)),
                }
            }
            Err(err) => return Err(Error::io("read", attributes, err)),
        }
        Ok(private)
    }

    /// The repository, holding the review it is the archive of open with `lease`, which every
    /// clone of it and every reader of its objects holds too.
    pub(crate) fn leased(mut self, lease: InUse) -> Self {
        self.repo.lease = Some(lease);
        self
    }

    /// Returns the repository for reading: its objects, refs and snapshots.
    pub(crate) fn repo(&self) -> &Repo {
        &self.repo
    }

    /// Returns the hash algorithm of the repository's objects, `sha1` or `sha256`.
    pub(crate) fn format(&self) -> &str {
        &self.format
    }

    /// Returns the repository's directory.
    pub(crate) fn path(&self) -> &Path {
        self.repo.git_dir()
    }

    /// The repository's object database.
    pub(crate) fn objects(&self) -> PathBuf {
        self.path().join("objects")
    }

    /// The directory of the stand-ins for the reviewed repository's git directory that
    /// commands reading its index run in, and of transient repositories.
    pub(crate) fn scratch(&self) -> PathBuf {
        self.path().join("scratch")
    }

    /// Makes `roots` and everything they reach but a commit's parents present, copying what
    /// is missing from `from` in one pack.
    ///
    /// A pack becomes visible as a whole, so a commit or a tree here always has everything it
    /// reaches, and a root already here is taken as whole: an import cut short leaves only a
    /// pack that never shows.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingObject`] when `from` lacks an object, as after a garbage
    /// collection or in a partial clone, and an error when git fails.
    pub(crate) fn import(&self, from: &Repo, roots: &[ObjectId]) -> Result<(), Error> {
        import(&self.repo, from, roots)
    }

    /// Makes everything `roots` reach but a commit's parents present, as [`Self::import`] does,
    /// whether the roots are here or not: for an archive that lost objects a root it still has
    /// reaches.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::import`].
    pub(crate) fn restore(&self, from: &Repo, roots: &[ObjectId]) -> Result<(), Error> {
        restore(&self.repo, from, roots)
    }

    /// Checks that `roots` and everything they reach but a commit's parents are here.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingObject`] naming an object that is not, and an error when git
    /// fails.
    pub(crate) fn verify(&self, roots: &[ObjectId]) -> Result<(), Error> {
        self.repo.closure(roots).map(drop)
    }
}

/// Makes `roots` and everything they reach but a commit's parents present in `to`, copying what
/// is missing from `from` in one pack; see [`PrivateRepo::import`].
///
/// Any commit, tree or blob already present in `to` is complete by the archive's atomic-pack
/// invariant, so incremental imports prune subtrees already in `to` instead of walking every
/// unchanged directory in `from`.
#[tracing::instrument(name = "archive_import", skip_all, fields(roots = roots.len()))]
pub(super) fn import(to: &Repo, from: &Repo, roots: &[ObjectId]) -> Result<(), Error> {
    if roots.is_empty() {
        return Ok(());
    }
    let unique = deduplicate(roots);
    if is_empty_object_db(to) {
        let objects = from.closure(&unique)?;
        if objects.is_empty() {
            return Ok(());
        }
        return copy_pack(from, to, &[], super::object_lines(&objects));
    }
    let missing_roots = to.missing(&unique)?;
    if missing_roots.is_empty() {
        return Ok(());
    }
    let objects = missing_closure(to, from, &missing_roots)?;
    if objects.is_empty() {
        return Ok(());
    }
    copy_pack(from, to, &[], super::object_lines(&objects))
}

/// Makes everything `roots` reach but a commit's parents present in `to`, whether the roots are
/// there or not; see [`PrivateRepo::restore`].
#[tracing::instrument(name = "archive_restore", skip_all, fields(roots = roots.len()))]
fn restore(to: &Repo, from: &Repo, roots: &[ObjectId]) -> Result<(), Error> {
    if roots.is_empty() {
        return Ok(());
    }
    let objects = to.missing(&from.closure(roots)?)?;
    if objects.is_empty() {
        return Ok(());
    }
    copy_pack(from, to, &[], super::object_lines(&objects))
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

/// Whether `repo`'s object database has no packs, no loose objects and no alternates yet.
///
/// Only checks the bare directory layout; any uncertainty returns `false` so callers fall back to
/// querying `git cat-file`.
fn is_empty_object_db(repo: &Repo) -> bool {
    let objects = repo.git_dir().join("objects");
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

/// How many OIDs [`BatchCheck`] sends before flushing and reading responses, keeping stdin and
/// stdout well below every platform's pipe buffer size.
const CHECK_CHUNK: usize = 64;

/// A persistent `git cat-file --batch-check` process answering object existence, type, and size
/// queries.
pub(crate) struct BatchCheck {
    process: CheckProcess,
}

enum CheckProcess {
    Alive {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
        #[cfg(test)]
        permit: Option<super::ChildPermit>,
    },
    Closed,
}

impl BatchCheck {
    pub(crate) fn spawn(repo: &Repo) -> Result<Self, Error> {
        let mut child = repo
            .command()
            .args(["cat-file", "--batch-check"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|source| Error::Spawn {
                program: "git",
                args: "cat-file --batch-check".to_owned(),
                source,
            })?;
        #[cfg(test)]
        let permit = repo.acquire_child_permit();
        if let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) {
            return Ok(Self {
                process: CheckProcess::Alive {
                    child,
                    stdin,
                    stdout: BufReader::new(stdout),
                    #[cfg(test)]
                    permit,
                },
            });
        }
        drop(child.kill());
        drop(child.wait());
        #[cfg(test)]
        if let Some(permit) = permit {
            permit.reaped();
        }
        Err(Error::UnexpectedOutput {
            program: "git",
            command: "cat-file --batch-check".to_owned(),
            detail: "missing stdio pipe".to_owned(),
        })
    }

    /// Queries the type (`Some("blob" | "tree" | "commit" | "tag")`) of each OID in `oids`, or
    /// `None` when the object is missing.
    fn types(&mut self, oids: &[ObjectId]) -> Result<Vec<Option<ObjectKind>>, Error> {
        let mut results = Vec::with_capacity(oids.len());
        self.query_chunks(oids.iter(), |_, line| {
            if line.ends_with(" missing") || line.is_empty() {
                results.push(None);
                return Ok(());
            }
            let kind = line
                .split(' ')
                .nth(1)
                .and_then(ObjectKind::parse)
                .ok_or_else(|| Error::UnexpectedOutput {
                    program: "git",
                    command: "cat-file --batch-check".to_owned(),
                    detail: line.to_owned(),
                })?;
            results.push(Some(kind));
            Ok(())
        })?;
        Ok(results)
    }

    /// Queries the byte size of each blob OID in `oids`, omitting missing or non-blob entries.
    pub(crate) fn blob_sizes(
        &mut self,
        oids: &[&ObjectId],
    ) -> Result<HashMap<ObjectId, u64>, Error> {
        let mut sizes = HashMap::with_capacity(oids.len());
        self.query_chunks(oids.iter().copied(), |oid, line| {
            if line.ends_with(" missing") || line.is_empty() {
                return Ok(());
            }
            let mut fields = line.split(' ');
            if let (Some(_), Some("blob"), Some(size)) =
                (fields.next(), fields.next(), fields.next())
                && let Ok(bytes) = size.parse::<u64>()
            {
                sizes.insert(oid.clone(), bytes);
            }
            Ok(())
        })?;
        Ok(sizes)
    }

    fn query_chunks<'a>(
        &mut self,
        oids: impl Iterator<Item = &'a ObjectId>,
        mut on_line: impl FnMut(&ObjectId, &str) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let outcome = (|| {
            let io_error = |source| Error::io("talk to git cat-file --batch-check", "", source);
            let CheckProcess::Alive { stdin, stdout, .. } = &mut self.process else {
                return Err(Error::UnexpectedOutput {
                    program: "git",
                    command: "cat-file --batch-check".to_owned(),
                    detail: "stdin closed".to_owned(),
                });
            };
            let oids: Vec<&ObjectId> = oids.collect();
            for chunk in oids.chunks(CHECK_CHUNK) {
                for oid in chunk {
                    writeln!(stdin, "{oid}").map_err(io_error)?;
                }
                stdin.flush().map_err(io_error)?;
                for &oid in chunk {
                    let mut line = String::new();
                    let read = stdout.read_line(&mut line).map_err(io_error)?;
                    if read == 0 {
                        return Err(Error::UnexpectedOutput {
                            program: "git",
                            command: "cat-file --batch-check".to_owned(),
                            detail: "unexpected EOF".to_owned(),
                        });
                    }
                    on_line(oid, line.trim_end())?;
                }
            }
            Ok(())
        })();
        if outcome.is_err() {
            self.close(true);
        }
        outcome
    }

    fn close(&mut self, kill: bool) {
        if let CheckProcess::Alive {
            mut child,
            stdin,
            stdout,
            #[cfg(test)]
            permit,
        } = std::mem::replace(&mut self.process, CheckProcess::Closed)
        {
            // Both pipes close before the reap, so git cannot block on them.
            // ast-grep-ignore: no-explicit-drop
            drop(stdin);
            // ast-grep-ignore: no-explicit-drop
            drop(stdout);
            if kill {
                drop(child.kill());
            }
            drop(child.wait());
            #[cfg(test)]
            if let Some(permit) = permit {
                permit.reaped();
            }
        }
    }
}

impl Drop for BatchCheck {
    fn drop(&mut self) {
        self.close(false);
    }
}

/// Lazily started [`BatchCheck`] reused across blob-size queries in a replay.
pub(crate) struct LazyBatchCheck {
    repo: Repo,
    check: Option<BatchCheck>,
}

impl LazyBatchCheck {
    pub(crate) fn new(repo: &Repo) -> Self {
        Self {
            repo: repo.clone(),
            check: None,
        }
    }

    /// Queries blob byte sizes for `oids`, returning an empty map on spawn or protocol failure so
    /// callers fall back to conservative ceilings.
    pub(crate) fn blob_sizes(&mut self, oids: &[&ObjectId]) -> HashMap<ObjectId, u64> {
        if oids.is_empty() {
            return HashMap::new();
        }
        let check = if let Some(check) = self.check.as_mut() {
            check
        } else {
            let Ok(spawned) = BatchCheck::spawn(&self.repo) else {
                return HashMap::new();
            };
            self.check.insert(spawned)
        };
        if let Ok(sizes) = check.blob_sizes(oids) {
            sizes
        } else {
            self.check = None;
            HashMap::new()
        }
    }
}

/// The type of a git object reported by `cat-file --batch-check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObjectKind {
    Blob,
    Tree,
    Commit,
    Tag,
}

impl ObjectKind {
    fn parse(kind: &str) -> Option<Self> {
        match kind {
            "blob" => Some(Self::Blob),
            "tree" => Some(Self::Tree),
            "commit" => Some(Self::Commit),
            "tag" => Some(Self::Tag),
            _ => None,
        }
    }
}

/// A persistent `git cat-file --batch` process reading raw commit, tree and tag payloads.
struct ObjectReader {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl ObjectReader {
    fn spawn(repo: &Repo) -> Result<Self, Error> {
        let mut child = repo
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
            return Err(Error::MissingObject(oid.clone()));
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
    to: &Repo,
    from: &Repo,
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

    while !frontier.is_empty() {
        let kinds = from_check.types(&frontier)?;
        let mut candidates: Vec<ObjectId> = Vec::new();
        for (oid, kind) in frontier.into_iter().zip(kinds) {
            let Some(kind) = kind else {
                return Err(Error::MissingObject(oid));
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
    Ok(needed)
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
    from: &Repo,
    to: &Repo,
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

/// Refuses `path`, which need not exist yet, when it is inside `source`'s working tree or git
/// directories, which cr never writes to.
pub(crate) fn refuse_inside(path: &Path, source: &Repo) -> Result<(), Error> {
    let private = resolve(path)?;
    let source_dirs = source
        .work_tree()
        .into_iter()
        .chain([source.git_dir(), source.common_dir()]);
    for dir in source_dirs {
        if private.starts_with(resolve(dir)?) {
            return Err(Error::InsideRepository {
                path: path.to_path_buf(),
                repo: dir.to_path_buf(),
            });
        }
    }
    Ok(())
}

/// Resolves `path` as the filesystem does, symbolic links and all, as far as it exists.
///
/// # Errors
///
/// Returns an error for a `..` after the part of `path` that exists: the directory it climbs out
/// of does not exist yet, so where it leads cannot be checked before the path is made.
fn resolve(path: &Path) -> Result<PathBuf, Error> {
    let absolute = std::path::absolute(path).map_err(|err| Error::io("resolve", path, err))?;
    for existing in absolute.ancestors() {
        if let Ok(resolved) = std::fs::canonicalize(existing) {
            let rest = absolute.strip_prefix(existing).unwrap_or(Path::new(""));
            if rest.components().any(|part| part == Component::ParentDir) {
                let climbs = std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "`..` after a directory that does not exist yet",
                );
                return Err(Error::io("resolve", path, climbs));
            }
            return Ok(resolved.join(rest));
        }
    }
    Ok(absolute)
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;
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
        let (_, payload) = ObjectReader::spawn(&source)?.read(&second)?;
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
        assert!(is_empty_object_db(private.repo()));

        // Cold import takes commit 1 completely.
        private.import(&source, std::slice::from_ref(&first))?;
        assert!(!is_empty_object_db(private.repo()));
        private.verify(std::slice::from_ref(&first))?;

        // Incremental import of commit 2 must prune `keep/` and its blobs completely.
        let delta = missing_closure(private.repo(), &source, std::slice::from_ref(&second))?;
        assert!(delta.contains(&second));
        assert!(
            !delta.contains(&keep_tree),
            "unchanged subtree must be pruned"
        );
        assert!(!delta.contains(&keep_blob), "unchanged blob must be pruned");

        private.import(&source, std::slice::from_ref(&second))?;
        private.verify(&[first, second])?;

        // A missing object in the source fails loudly with `Error::MissingObject`.
        let ghost = ObjectId::parse(&"ab".repeat(20))?;
        let err = private.import(&source, std::slice::from_ref(&ghost));
        assert!(matches!(err, Err(Error::MissingObject(oid)) if oid == ghost));
        Ok(())
    }

    /// Incremental tree parsing handles SHA-256 repositories (32-byte raw hashes in trees).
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
        let delta = missing_closure(private.repo(), &source, std::slice::from_ref(&second))?;
        assert!(delta.contains(&second));
        assert!(!delta.contains(&nested_tree));

        private.import(&source, std::slice::from_ref(&second))?;
        private.verify(&[first, second])?;
        Ok(())
    }
}
