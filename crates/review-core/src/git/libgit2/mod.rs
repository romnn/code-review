//! libgit2, built in, which answers the engine's questions about a repository in place of the
//! installed git.
//!
//! What it cannot read as git does it refuses rather than answer otherwise: a review must never
//! show something else than the change.

#[cfg(test)]
mod alike;
mod attributes;
mod capture;
mod diff;
mod endings;
mod excludes;
mod fetch;
mod files;
mod grep;
mod history;
mod import;
mod login;
mod objects;
mod operations;
mod pack;
mod pattern;
mod refs;
mod scan;
mod settings;
mod ssh;

use std::ffi::c_int;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};

use git2::{ErrorCode, ObjectFormat, Oid, Repository, RepositoryOpenFlags};

use super::operations::{Git, Place, RepoPaths};
use super::policy::CommandPolicy;
use crate::error::Error;
use crate::ids::ObjectId;

/// libgit2, as the engine's [`Git`].
///
/// It opens a repository anew for each question, so that it sees what changed meanwhile as a new
/// git command does.
#[derive(Debug)]
struct Libgit2;

/// libgit2, and the place of the repository containing `path`.
pub(super) fn discover(path: &Path) -> Result<(Arc<dyn Git>, Place), Error> {
    let nowhere: [&std::ffi::OsStr; 0] = [];
    let repo = Repository::open_ext(path, RepositoryOpenFlags::empty(), nowhere)
        .and_then(with_sha1)
        .map_err(failed("open the repository"))?;
    set_up();
    refuse_conditional_includes(&repo)?;
    let place = Place {
        paths: RepoPaths {
            work_tree: repo.workdir().map(trimmed),
            git_dir: trimmed(repo.path()),
            common_dir: trimmed(repo.commondir()),
        },
        policy: CommandPolicy::default(),
        clone: None,
    };
    Ok((Arc::new(Libgit2), place))
}

/// Sets libgit2 up once for the process: how it reaches a remote over ssh, and that it writes
/// durably.
///
/// What it writes reaches the disk before it counts as written, so a revision the log records
/// never names an object or a pin that a crash lost.
/// The process writes only to repositories of cr's own.
fn set_up() {
    static DONE: Once = Once::new();
    DONE.call_once(|| {
        // SAFETY: the engine connects to a remote only through a repository, and this one is the
        // first it opens.
        #[expect(unsafe_code, reason = "git2 has no safe way to add a transport")]
        let registered = unsafe { git2::transport::register(ssh::SCHEME, ssh::transport) };
        if let Err(err) = registered {
            tracing::warn!(%err, "libgit2 cannot use ssh");
        }
        #[allow(
            clippy::cast_possible_wrap,
            clippy::unnecessary_cast,
            reason = "the constant is signed for Microsoft's compiler and unsigned for any other"
        )]
        let option = libgit2_sys::GIT_OPT_ENABLE_FSYNC_GITDIR as c_int;
        // SAFETY: a repository is open, so the library is initialized, and this option takes
        // one integer.
        #[expect(unsafe_code, reason = "git2 has no safe way to turn this option on")]
        let status = unsafe { libgit2_sys::git_libgit2_opts(option, 1 as c_int) };
        if status != 0 {
            tracing::warn!(status, "libgit2 does not write durably");
        }
    });
}

/// Refuses a configuration that includes a file depending on a remote's URL, which libgit2
/// leaves out without a word.
fn refuse_conditional_includes(repo: &Repository) -> Result<(), Error> {
    let what = "read the configuration";
    let config = repo.config().map_err(failed(what))?;
    let mut entries = config.entries(None).map_err(failed(what))?;
    while let Some(entry) = entries.next() {
        let entry = entry.map_err(failed(what))?;
        if entry
            .name_bytes()
            .to_ascii_lowercase()
            .starts_with(b"includeif.hasconfig:")
        {
            // The rest of the name may hold a URL with a password.
            let why = r#"libgit2 does not know `includeIf "hasconfig:…"`"#;
            return Err(refused(what, why.to_owned()));
        }
    }
    Ok(())
}

/// Opens the repository at `path`, whose objects are to be read.
fn open_path(path: &Path) -> Result<Repository, git2::Error> {
    Repository::open(path).and_then(with_sha1)
}

/// Refuses `repo` if its objects have SHA-256 IDs, which the engine's code for libgit2 would cut
/// short: it takes each for a SHA-1 one.
fn with_sha1(repo: Repository) -> Result<Repository, git2::Error> {
    if repo.object_format() == ObjectFormat::Sha1 {
        Ok(repo)
    } else {
        let why = "the build with libgit2 reads no sha256 repositories";
        Err(git2::Error::from_str(why))
    }
}

/// Opens the repository at `place`.
///
/// # Errors
///
/// Returns an error when its checkout is gone, as git does, though a linked worktree's git
/// directory outlives it.
fn open(place: &Place) -> Result<Repository, Error> {
    let what = "open the repository";
    if let Some(work_tree) = &place.paths.work_tree
        && !work_tree.is_dir()
    {
        return Err(refused(what, format!("{} is gone", work_tree.display())));
    }
    settings::refuse_other_settings(&place.policy)?;
    open_path(&place.paths.git_dir).map_err(failed(what))
}

/// Opens the repository at `place` to follow its history.
///
/// libgit2 looks for where a shallow history stops in the directory it opens, while git keeps
/// that in the common one, which a linked worktree's is not.
fn open_history(place: &Place) -> Result<Repository, Error> {
    let what = "open the repository";
    settings::refuse_other_settings(&place.policy)?;
    open_path(&place.paths.common_dir).map_err(failed(what))
}

/// Has a failure of libgit2 at doing `what` reported like one of the installed git.
fn failed(what: &'static str) -> impl Fn(git2::Error) -> Error + Copy {
    move |err| refused(what, err.message().to_owned())
}

/// The error for something libgit2 cannot do, for the reason `why`.
fn refused(what: &str, why: String) -> Error {
    Error::CommandFailed {
        program: "libgit2",
        args: format!("({what})"),
        stderr: why,
    }
}

/// `None` where libgit2 found nothing, `what` it was doing where it failed.
fn found<T>(result: Result<T, git2::Error>, what: &'static str) -> Result<Option<T>, Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.code() == ErrorCode::NotFound => Ok(None),
        Err(err) => Err(failed(what)(err)),
    }
}

/// Reads an object, naming the one that is missing.
fn present<T>(
    result: Result<T, git2::Error>,
    oid: &ObjectId,
    what: &'static str,
) -> Result<T, Error> {
    found(result, what)?.ok_or_else(|| Error::MissingObjects(vec![oid.clone()]))
}

fn oid(id: &ObjectId) -> Result<Oid, Error> {
    Oid::from_str(id.as_str()).map_err(failed("read an object ID"))
}

fn object_id(oid: Oid) -> Result<ObjectId, Error> {
    Ok(ObjectId::parse(&oid.to_string())?)
}

/// `path` as git prints it: without the slash libgit2 ends a directory with, and with slashes on
/// Windows too.
///
/// The spelling counts, since the key of a review has the path in it.
fn trimmed(path: &Path) -> PathBuf {
    let path: PathBuf = path.components().collect();
    cfg_select! {
        windows => path.to_string_lossy().replace('\\', "/").into(),
        _ => path,
    }
}
