//! Repositories cr owns in its data directory: the archive of a review's snapshots, and the
//! transient repositories fetches land in.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use super::Repo;
#[cfg(doc)]
use super::operations::CloneContext;
use super::operations::{Place, RepoPaths, SCRATCH};
use crate::error::Error;
use crate::ids::ObjectId;
use crate::store::InUse;

/// A bare repository cr owns in its data directory, the only kind of repository a git command
/// that writes runs against.
///
/// It takes objects from the reviewed repository only by an explicit list of objects in a pack
/// of their own: as an alternate, git would date the reviewed repository's objects anew whenever
/// it writes one it finds there, so only a repository that writes none has it as one
/// ([`FetchRepo::fetch`](super::fetch::FetchRepo::fetch)).
/// Its commands run in the reviewed clone's directory with the clone's configuration as the
/// clone read it when the repository was opened (see [`CloneContext`]), and its
/// `info/attributes`, so they see files and run git's diff as the clone does.
#[derive(Debug, Clone)]
pub(crate) struct PrivateRepo {
    repo: Repo,
}

/// The [`Place`] of a private repository, which only a [`PrivateRepo`] can make: what
/// [`Git`](super::operations::Git) writes to.
#[derive(Debug, Clone, Copy)]
pub(super) struct PrivatePlace<'a>(&'a Place);

impl<'a> PrivatePlace<'a> {
    pub(super) fn get(self) -> &'a Place {
        self.0
    }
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
        let config = source.git.shared_config(&source.place)?;
        let format = source.git.object_format(&source.place)?;
        let private = Self {
            repo: Repo {
                git: Arc::clone(&source.git),
                place: Arc::new(source.place.private(path, config, format)),
                lease: None,
            },
        };
        if !path.join("HEAD").exists() {
            private.repo.git.init(private.place())?;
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

    /// Opens the private repository at `path`, an absolute path, that serves another clone, to
    /// maintain it, whatever became of that clone: its commands run in the repository itself and
    /// read its own configuration alone.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no repository at `path`.
    pub(crate) fn sibling(&self, path: &Path) -> Result<Self, Error> {
        let git = Arc::clone(&self.repo.git);
        let place = Place {
            paths: RepoPaths {
                work_tree: None,
                git_dir: path.to_path_buf(),
                common_dir: path.to_path_buf(),
            },
            policy: self.repo.place.policy.clone(),
            clone: None,
        };
        let format = git.object_format(&place)?;
        Ok(Self {
            repo: Repo {
                git,
                place: Arc::new(place.private(path, Vec::new(), format)),
                lease: None,
            },
        })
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

    /// Returns the repository as an operation that writes takes it.
    pub(super) fn place(&self) -> PrivatePlace<'_> {
        PrivatePlace(&self.repo.place)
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
        self.path().join(SCRATCH)
    }

    /// Makes `roots` and everything they reach but a commit's parents present, copying what
    /// is missing from `from` in one pack, and what `from` lacks as a partial clone from its
    /// remote.
    ///
    /// A pack becomes visible as a whole, so a commit or a tree here always has everything it
    /// reaches, and a root already here is taken as whole: an import cut short leaves only a
    /// pack that never shows.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingObjects`] when `from` lacks an object, as after a garbage
    /// collection, [`Error::PartialClone`] when its remote does not give what it lacks as a
    /// partial clone, and an error when git fails.
    pub(crate) fn import(&self, from: &Repo, roots: &[ObjectId]) -> Result<(), Error> {
        self.retry_after_fetch(from, || {
            self.repo.git.import(self.place(), &from.place, roots)
        })
    }

    /// Does `copy`, which copies objects from `from`, and does it again once it found some missing
    /// that `from` lacks as a partial clone and its remote has.
    pub(super) fn retry_after_fetch<T>(
        &self,
        from: &Repo,
        copy: impl Fn() -> Result<T, Error>,
    ) -> Result<T, Error> {
        match copy() {
            Err(Error::MissingObjects(missing)) => match from.promisor()? {
                Some(remote) => {
                    self.fetch_missing(from, remote, &missing)?;
                    copy()
                }
                None => Err(Error::MissingObjects(missing)),
            },
            done => done,
        }
    }

    /// Makes everything `roots` reach but a commit's parents present, as [`Self::import`] does,
    /// whether the roots are here or not: for an archive that lost objects a root it still has
    /// reaches.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::import`].
    pub(crate) fn restore(&self, from: &Repo, roots: &[ObjectId]) -> Result<(), Error> {
        self.repo.git.restore(self.place(), &from.place, roots)
    }

    /// Checks that `roots` and everything they reach but a commit's parents are here.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingObjects`] naming an object that is not, and an error when git
    /// fails.
    pub(crate) fn verify(&self, roots: &[ObjectId]) -> Result<(), Error> {
        self.repo.git.verify(self.place(), roots)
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
