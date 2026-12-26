//! Names, history and configuration.

use std::path::{Path, PathBuf};

use git2::{ObjectType, Repository};

use super::objects::names_nothing;
use super::{Libgit2, failed, found, object_id, oid, open, open_history, present, trimmed};
use crate::error::Error;
use crate::git::RefEntry;
use crate::git::operations::{ConfigEntry, Place};
use crate::ids::ObjectId;
use crate::review::Commit;

impl Libgit2 {
    pub(super) fn prefix_at(place: &Place, directory: &Path) -> Result<Option<String>, Error> {
        let Some(repo) = found(Repository::discover(directory), "open the repository")? else {
            return Ok(None);
        };
        if trimmed(repo.commondir()) != place.paths.common_dir {
            return Ok(None);
        }
        let canonical = |path: &Path| {
            std::fs::canonicalize(path).map_err(|err| Error::io("resolve", path, err))
        };
        let Some(work_tree) = repo.workdir() else {
            return Ok(Some(String::new()));
        };
        let directory = canonical(directory)?;
        let Ok(below) = directory.strip_prefix(canonical(work_tree)?) else {
            return Ok(Some(String::new()));
        };
        let mut prefix = String::new();
        for name in below {
            let name = name.to_str().ok_or_else(|| Error::UnexpectedOutput {
                program: "libgit2",
                command: "find the directory in its checkout".to_owned(),
                detail: format!("{} is not UTF-8", directory.display()),
            })?;
            prefix.push_str(name);
            prefix.push('/');
        }
        Ok(Some(prefix))
    }

    pub(super) fn common_dir_at(place: &Place) -> Result<PathBuf, Error> {
        let paths = &place.paths;
        let at = paths.work_tree.as_ref().unwrap_or(&paths.git_dir);
        let repo = Repository::discover(at).map_err(failed("open the repository"))?;
        Ok(trimmed(repo.commondir()))
    }

    pub(super) fn shared_config_at(place: &Place) -> Result<Vec<ConfigEntry>, Error> {
        let mut entries = Vec::new();
        each_setting(place, None, |entry| {
            let value = if entry.has_value() {
                entry.value_bytes().to_vec()
            } else {
                b"true".to_vec()
            };
            entries.push(ConfigEntry {
                key: entry.name_bytes().to_vec(),
                value,
            });
        })?;
        Ok(entries)
    }

    pub(super) fn config_matching_at(
        place: &Place,
        pattern: &str,
    ) -> Result<Vec<(String, String)>, Error> {
        let mut entries = Vec::new();
        each_setting(place, Some(pattern), |entry| {
            if entry.has_value()
                && let (Ok(key), Ok(value)) = (entry.name(), entry.value())
            {
                entries.push((key.to_owned(), value.to_owned()));
            }
        })?;
        Ok(entries)
    }

    pub(super) fn config_value_at(place: &Place, key: &str) -> Result<Option<String>, Error> {
        let what = "read the configuration";
        let config = open(place)?.config().map_err(failed(what))?;
        match config.get_string(key) {
            Ok(value) => Ok(Some(value)),
            Err(err) if names_nothing(&err) => Ok(None),
            Err(err) => Err(failed(what)(err)),
        }
    }

    pub(super) fn object_named(place: &Place, rev: &str) -> Result<Option<ObjectId>, Error> {
        named(&open(place)?, rev, None)
    }

    pub(super) fn commit_named(place: &Place, rev: &str) -> Result<Option<ObjectId>, Error> {
        named(&open(place)?, rev, Some(ObjectType::Commit))
    }

    pub(super) fn symbolic_ref_at(place: &Place, name: &str) -> Result<Option<String>, Error> {
        let what = "read a symbolic ref";
        let repo = open(place)?;
        let mut target = None;
        let mut next = name.to_owned();
        // Each one may name another, which git allows five times.
        for _ in 0..5 {
            let Some(reference) = found(repo.find_reference(&next), what)? else {
                break;
            };
            match reference.symbolic_target() {
                Ok(Some(named)) => next = named.to_owned(),
                Ok(None) => break,
                Err(err) => return Err(failed(what)(err)),
            }
            target = Some(next.clone());
        }
        Ok(target)
    }

    pub(super) fn upstream_of(place: &Place, branch: &str) -> Result<Option<ObjectId>, Error> {
        let what = "find the branch a branch follows";
        let repo = open(place)?;
        let name = repo.branch_upstream_name(&format!("refs/heads/{branch}"));
        let Some(name) = found(name, what)? else {
            return Ok(None);
        };
        let name = String::from_utf8_lossy(&name).into_owned();
        found(repo.refname_to_id(&name), what)?
            .map(object_id)
            .transpose()
    }

    pub(super) fn refs_below(place: &Place, prefix: &str) -> Result<Vec<RefEntry>, Error> {
        let what = "list the refs";
        let repo = open(place)?;
        let below = |name: &str| {
            name.strip_prefix(prefix).is_some_and(|rest| {
                rest.is_empty() || prefix.ends_with('/') || rest.starts_with('/')
            })
        };
        let mut refs = Vec::new();
        for reference in repo.references().map_err(failed(what))? {
            let reference = reference.map_err(failed(what))?;
            let name = String::from_utf8_lossy(reference.name_bytes()).into_owned();
            if below(&name) {
                // Git passes over a symbolic ref that leads nowhere, such as `origin/HEAD` after
                // the remote's default branch was renamed.
                let resolved = found(reference.resolve(), what)?;
                if let Some(target) = resolved.and_then(|reference| reference.target()) {
                    refs.push(RefEntry {
                        name,
                        target: object_id(target)?,
                    });
                }
            }
        }
        refs.sort_by(|one, other| one.name.cmp(&other.name));
        Ok(refs)
    }

    pub(super) fn merge_bases_at(
        place: &Place,
        target: &ObjectId,
        head: &ObjectId,
    ) -> Result<Vec<ObjectId>, Error> {
        let repo = open_history(place)?;
        match repo.merge_bases(oid(target)?, oid(head)?) {
            Ok(bases) => bases.iter().map(|&base| object_id(base)).collect(),
            // Git counts a history it cannot read as one without a merge base, too.
            Err(_) => Ok(Vec::new()),
        }
    }

    pub(super) fn is_ancestor_at(
        place: &Place,
        ancestor: &ObjectId,
        descendant: &str,
    ) -> Result<bool, Error> {
        let Some(descendant) = Self::commit_named(place, descendant)? else {
            return Ok(false);
        };
        if descendant == *ancestor {
            return Ok(true);
        }
        let repo = open_history(place)?;
        Ok(repo
            .graph_descendant_of(oid(&descendant)?, oid(ancestor)?)
            .unwrap_or(false))
    }

    pub(super) fn parents_of(place: &Place, commit: &ObjectId) -> Result<Vec<ObjectId>, Error> {
        let repo = open(place)?;
        let object = present(
            repo.find_object(oid(commit)?, None),
            commit,
            "read a commit",
        )?;
        let commit = object.peel_to_commit().map_err(failed("read a commit"))?;
        commit.parent_ids().map(object_id).collect()
    }

    pub(super) fn commits_of(
        place: &Place,
        base: Option<&str>,
        head: &str,
        limit: usize,
    ) -> Result<Vec<Commit>, Error> {
        let what = "list the commits";
        let commit = |rev: &str| {
            Self::commit_named(place, rev)?.ok_or_else(|| Error::InvalidTarget(rev.to_owned()))
        };
        let repo = open_history(place)?;
        let mut walk = repo.revwalk().map_err(failed(what))?;
        walk.push(oid(&commit(head)?)?).map_err(failed(what))?;
        if let Some(base) = base {
            walk.hide(oid(&commit(base)?)?).map_err(failed(what))?;
        }
        let mut commits = Vec::new();
        for id in walk.take(limit) {
            let commit = id
                .and_then(|id| repo.find_commit(id))
                .map_err(failed(what))?;
            let message = String::from_utf8_lossy(commit.message_bytes()).into_owned();
            let (subject, body) = subject_and_body(&message);
            let author = commit.author();
            commits.push(Commit {
                id: commit.id().to_string(),
                subject,
                body,
                author: String::from_utf8_lossy(author.name_bytes()).into_owned(),
                date: rfc_3339(author.when()),
            });
        }
        Ok(commits)
    }
}

/// The object that `rev` names, or the one of the kind `kind` it leads to, or `None` when there is
/// none.
fn named(
    repo: &Repository,
    rev: &str,
    kind: Option<ObjectType>,
) -> Result<Option<ObjectId>, Error> {
    // To look into the reflog of a ref that has none, libgit2 makes one.
    for (at, selector) in rev.match_indices("@{") {
        let (name, entry) = rev.split_at(at);
        let entry = entry.strip_prefix(selector).unwrap_or(entry);
        if entry.starts_with("u}") || entry.starts_with("upstream}") {
            continue;
        }
        // `HEAD` has a log of its own, which also says what was checked out before, while no name
        // stands for the branch.
        let name = if name == "HEAD" || entry.trim_start().starts_with('-') {
            Some("HEAD".to_owned())
        } else {
            let name = if name.is_empty() { "HEAD" } else { name };
            let reference = repo
                .revparse_ext(name)
                .ok()
                .and_then(|(_, reference)| reference);
            reference.and_then(|reference| Some(reference.name().ok()?.to_owned()))
        };
        if !name.is_some_and(|name| repo.reference_has_log(&name).unwrap_or(false)) {
            return Ok(None);
        }
    }
    let object = repo.revparse_single(rev);
    let object = object.and_then(|object| match kind {
        Some(kind) => object.peel(kind),
        None => Ok(object),
    });
    match object {
        Ok(object) => Ok(Some(object_id(object.id())?)),
        Err(err) if names_nothing(&err) => Ok(None),
        Err(err) => Err(failed("resolve a name")(err)),
    }
}

/// Calls `each` with every setting of the repository at `place`, or those whose key matches the
/// regular expression `pattern`, in the order git reads them.
fn each_setting(
    place: &Place,
    pattern: Option<&str>,
    mut each: impl FnMut(&git2::ConfigEntry<'_>),
) -> Result<(), Error> {
    let what = "read the configuration";
    let config = open(place)?.config().map_err(failed(what))?;
    let mut entries = config.entries(pattern).map_err(failed(what))?;
    while let Some(entry) = entries.next() {
        each(entry.map_err(failed(what))?);
    }
    Ok(())
}

/// The first paragraph of a commit's `message` as one line, and the rest, as `git log` has them.
fn subject_and_body(message: &str) -> (String, String) {
    let (mut subject, mut body) = (Vec::new(), message);
    for line in message.split_inclusive('\n') {
        let text = line.trim_end();
        if text.is_empty() && !subject.is_empty() {
            break;
        }
        body = body.get(line.len()..).unwrap_or_default();
        if !text.is_empty() {
            subject.push(text);
        }
    }
    (subject.join(" "), body.trim().to_owned())
}

/// Whether the history of the repository at `place` stops before its first commit.
pub(super) fn is_shallow(place: &Place) -> Result<bool, Error> {
    let boundary = place.paths.common_dir.join("shallow");
    match boundary.metadata() {
        Ok(boundary) => Ok(boundary.len() > 0),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(Error::io("read", boundary, err)),
    }
}

/// `time` as git's `%aI` prints it, such as `2026-01-02T03:04:05+01:00`.
fn rfc_3339(time: git2::Time) -> String {
    let offset = i64::from(time.offset_minutes());
    let local = time.seconds() + offset * 60;
    let (days, second) = (local.div_euclid(86_400), local.rem_euclid(86_400));
    let (year, month, day) = civil(days);
    let (hour, minute, second) = (second / 3600, second / 60 % 60, second % 60);
    let date = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}");
    if offset == 0 {
        // Git's own notation for UTC.
        return format!("{date}Z");
    }
    let sign = if offset < 0 { '-' } else { '+' };
    let (hours, minutes) = (offset.abs() / 60, offset.abs() % 60);
    format!("{date}{sign}{hours:02}:{minutes:02}")
}

/// The year, month and day of the day `days` after 1970-01-01, in the Gregorian calendar.
///
/// Years are counted from March, so that a leap day is a year's last; 400 of them have 146,097
/// days.
fn civil(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let (era, day_of_era) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}
