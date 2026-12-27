//! Reaching remotes.
//!
//! Credentials come from ssh and from the credential helpers the configuration names.
//! Nothing else asks for any, on a terminal least of all.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use git2::{
    AutotagOption, Direction, FetchOptions, ObjectType, Oid, ProxyOptions, Remote, RemoteCallbacks,
    Repository,
};

use super::import::{closure, write_pack};
use super::{
    Libgit2, failed, found, login, object_id, oid, open, open_history, open_path, refused,
    settings, ssh,
};
use crate::error::Error;
use crate::git::RefEntry;
use crate::git::operations::Place;
use crate::ids::ObjectId;

/// The depth that fetches everything a shallow history lacks.
///
/// libgit2 counts a depth from the commits it asks for, and not from where a history stops, so a
/// smaller one would cut off again what an earlier fetch connected.
const WHOLE_HISTORY: i32 = i32::MAX;

impl Libgit2 {
    pub(super) fn fetch_url_at(place: &Place, remote: &str) -> Result<String, Error> {
        rewritten(&open(place)?, remote).map(|(_, url)| url)
    }

    pub(super) fn advertised_refs_at(
        place: &Place,
        remote: &str,
        refs: &[&str],
    ) -> Result<Vec<RefEntry>, Error> {
        let what = "list the refs of a remote";
        let repo = open(place)?;
        let mut advertised = Vec::new();
        let mut advertise = |name: &str, target: Oid| -> Result<(), Error> {
            advertised.push(RefEntry {
                name: name.to_owned(),
                target: object_id(target)?,
            });
            Ok(())
        };
        match Target::of(&repo, place, remote)? {
            Target::Folder(folder) => {
                let from = open_path(&folder).map_err(failed(what))?;
                for name in refs {
                    if let Some(target) = found(from.refname_to_id(name), what)? {
                        advertise(name, target)?;
                    }
                }
            }
            Target::Network(mut connection) => {
                let callbacks = callbacks(&repo, place)?;
                let proxy = proxy(&repo, remote)?;
                let connection = connection
                    .connect_auth(Direction::Fetch, Some(callbacks), Some(proxy))
                    .map_err(unreachable)?;
                for head in connection.list().map_err(failed(what))? {
                    if refs.contains(&head.name()) {
                        advertise(head.name(), head.oid())?;
                    }
                }
            }
        }
        Ok(advertised)
    }

    pub(super) fn fetch_into(
        place: &Place,
        remote: &str,
        refspecs: &[String],
        borrow: Option<&Place>,
        deepen: Option<u32>,
    ) -> Result<(), Error> {
        let what = "fetch";
        if let Some(source) = borrow {
            let alternates = place.paths.git_dir.join("objects/info/alternates");
            let line = format!("{}\n", source.paths.common_dir.join("objects").display());
            std::fs::write(&alternates, line)
                .map_err(|err| Error::io("write", &alternates, err))?;
        }
        let repo = open(place)?;
        // The clone's configuration says how to reach the remote.
        if let Some(clone) = &place.clone {
            let clone = Repository::discover(&clone.dir).map_err(failed("open the repository"))?;
            let config = clone.config().map_err(failed(what))?;
            repo.set_config(&config).map_err(failed(what))?;
        }
        if let Some(source) = borrow {
            know_commits_of(&repo, &open(source)?)?;
        }
        let mut connection = match Target::of(&repo, place, remote)? {
            Target::Folder(folder) => return copy_from_folder(&repo, &folder, refspecs),
            Target::Network(connection) => connection,
        };
        let mut options = FetchOptions::new();
        options
            .remote_callbacks(callbacks(&repo, place)?)
            .proxy_options(proxy(&repo, remote)?)
            .download_tags(AutotagOption::None)
            .update_fetchhead(false);
        if deepen.is_some() {
            options.depth(WHOLE_HISTORY);
        }
        // Without a message of its own, a reflog would get the URL, with any password in it.
        connection
            .fetch(refspecs, Some(&mut options), Some("fetch"))
            .map_err(unreachable)
    }

    pub(super) fn seed_into(place: &Place, source: &Place, tips: &[ObjectId]) -> Result<(), Error> {
        let what = "copy a history";
        let (to, from) = (open(place)?, open_history(source)?);
        let mut walk = from.revwalk().map_err(failed(what))?;
        for tip in tips {
            walk.push(oid(tip)?).map_err(failed(what))?;
        }
        let mut pack = from.packbuilder().map_err(failed(what))?;
        pack.insert_walk(&mut walk).map_err(failed(what))?;
        write_pack(&to, &mut pack)?;
        let shallow = source.paths.common_dir.join("shallow");
        let target = place.paths.git_dir.join("shallow");
        std::fs::copy(&shallow, &target).map_err(|err| Error::io("copy", &shallow, err))?;
        // Refs make the tips known to the remote as commits this repository has.
        let refs: Vec<(String, ObjectId)> = tips
            .iter()
            .enumerate()
            .map(|(index, tip)| (format!("refs/code-review/tip-{index}"), tip.clone()))
            .collect();
        Self::update_refs_at(place, &refs)
    }
}

/// Finds the remote `remote` of `repo`, by its name or its URL, and its URL after any `insteadOf`
/// rewrite.
fn rewritten<'repo>(
    repo: &'repo Repository,
    remote: &str,
) -> Result<(Remote<'repo>, String), Error> {
    let what = "find a remote";
    let config = repo.config().map_err(failed(what))?;
    let mut configured = None;
    // Git fetches from a remote's first URL, and an empty one takes back those before it.
    if let Ok(mut urls) = config.multivar(&format!("remote.{remote}.url"), None) {
        while let Some(url) = urls.next() {
            let url = url.map_err(failed(what))?;
            if !url.has_value() {
                return Err(refused(what, format!("remote.{remote}.url has no value")));
            }
            let url = url.value().map_err(failed(what))?;
            if url.is_empty() {
                configured = None;
            } else {
                configured.get_or_insert_with(|| url.to_owned());
            }
        }
    }
    // libgit2 rewrites the URL of each remote it makes, so there is only this one.
    let remote = repo.remote_anonymous(configured.as_deref().unwrap_or(remote));
    let remote = remote.map_err(failed(what))?;
    let url = remote.url().map_err(failed(what))?.to_owned();
    Ok((remote, url))
}

/// Where a remote is, over a transport the user allows.
enum Target<'repo> {
    /// In a folder of this machine.
    Folder(PathBuf),
    /// Where this connects to.
    Network(Remote<'repo>),
}

impl<'repo> Target<'repo> {
    /// Finds `remote`, the name of one or a URL, as `repo` at `place` is configured.
    fn of(repo: &'repo Repository, place: &Place, remote: &str) -> Result<Self, Error> {
        let (remote, url) = rewritten(repo, remote)?;
        let path = match url.strip_prefix("file://") {
            // `host:path` is ssh's notation, unless a folder is there.
            None if url.contains("://") => None,
            path => Some(path.unwrap_or(&url)),
        };
        if let Some(folder) = path
            .map(|path| settings::directory(place).join(path))
            .filter(|path| path.is_dir())
        {
            settings::allow_transport(repo, &place.policy, "file")?;
            return Ok(Self::Folder(folder));
        }
        let transport = match url.split_once("://") {
            Some(("git+ssh" | "ssh+git", _)) | None => "ssh",
            Some((scheme, _)) => scheme,
        };
        settings::allow_transport(repo, &place.policy, transport)?;
        let config = repo.config().map_err(failed("reach a remote"))?;
        if let Some(over_ssh) = ssh::remote(repo, &config, place, &url)? {
            return Ok(Self::Network(over_ssh));
        }
        if !url.contains("://") {
            // libgit2 would look for a bundle there, whatever the user allows.
            let why = "the address is a path, and no folder is there";
            return Err(refused("reach a remote", why.to_owned()));
        }
        Ok(Self::Network(remote))
    }
}

/// Copies the whole history of what `refspecs` name from the repository in the folder `from`
/// into `to`, which libgit2 itself cannot do for an object or a shallow history.
fn copy_from_folder(to: &Repository, from: &Path, refspecs: &[String]) -> Result<(), Error> {
    let what = "copy from another repository";
    let from = open_path(from).map_err(failed(what))?;
    let odb = to.odb().map_err(failed(what))?;
    let theirs = from.odb().map_err(failed(what))?;
    let mut walk = from.revwalk().map_err(failed(what))?;
    let mut moved = Vec::new();
    let mut parts = Vec::new();
    for refspec in refspecs {
        let refspec = refspec.strip_prefix('+').unwrap_or(refspec);
        let (source, target) = match refspec.split_once(':') {
            Some((source, target)) => (source, Some(target)),
            None => (refspec, None),
        };
        let id = match Oid::from_str(source) {
            Ok(id) => id,
            Err(_) => from.refname_to_id(source).map_err(failed(what))?,
        };
        // A partial clone asks for trees and files by themselves.
        let (_, kind) = theirs.read_header(id).map_err(failed(what))?;
        if matches!(kind, ObjectType::Tree | ObjectType::Blob) {
            parts.push(object_id(id)?);
            continue;
        }
        walk.push(id).map_err(failed(what))?;
        moved.extend(target.map(|target| (target.to_owned(), id)));
    }
    let mut pack = from.packbuilder().map_err(failed(what))?;
    let mut missing = false;
    for id in walk {
        let id = id.map_err(failed(what))?;
        if !odb.exists(id) {
            pack.insert_commit(id).map_err(failed(what))?;
            missing = true;
        }
    }
    for part in closure(&from, &parts, &|id| odb.exists(id))? {
        pack.insert_object(part.id, None).map_err(failed(what))?;
        missing = true;
    }
    if missing {
        write_pack(to, &mut pack)?;
        odb.refresh().map_err(failed(what))?;
    }
    go_on(to, &from)?;
    for (name, id) in moved {
        to.reference(&name, id, true, "").map_err(failed(what))?;
    }
    Ok(())
}

/// Has the shallow history of `repo` go on wherever the parents of a commit, which `from` knows,
/// are here now.
fn go_on(repo: &Repository, from: &Repository) -> Result<(), Error> {
    let what = "read where a history stops";
    let path = repo.path().join("shallow");
    let boundary = match std::fs::read_to_string(&path) {
        Ok(boundary) => boundary,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(Error::io("read", path, err)),
    };
    let odb = repo.odb().map_err(failed(what))?;
    let mut stops = String::new();
    for line in boundary.lines() {
        let commit = from.find_commit(Oid::from_str(line).map_err(failed(what))?);
        // One without parents is where the history of `from` stops, too.
        let goes_on = commit.is_ok_and(|commit| {
            commit.parent_count() > 0 && commit.parent_ids().all(|parent| odb.exists(parent))
        });
        if !goes_on {
            stops.extend([line, "\n"]);
        }
    }
    if stops.is_empty() {
        std::fs::remove_file(&path).map_err(|err| Error::io("remove", &path, err))
    } else {
        std::fs::write(&path, stops).map_err(|err| Error::io("write", &path, err))
    }
}

/// Tells `repo`, which is empty, the commits of `source`, whose objects it borrows, so that a
/// remote is asked only for the rest.
fn know_commits_of(repo: &Repository, source: &Repository) -> Result<(), Error> {
    let what = "read the refs";
    let mut tips = BTreeSet::new();
    for reference in source.references().map_err(failed(what))? {
        let commit = reference.and_then(|reference| reference.peel_to_commit());
        tips.extend(commit.ok().map(|commit| commit.id().to_string()));
    }
    let mut packed = "# pack-refs with: peeled fully-peeled sorted \n".to_owned();
    for tip in &tips {
        packed.extend([tip, " refs/code-review/borrowed/", tip, "\n"]);
    }
    let path = repo.path().join("packed-refs");
    std::fs::write(&path, packed).map_err(|err| Error::io("write", &path, err))
}

/// Reports why a remote cannot be reached, but without the URL of a proxy that libgit2 cannot use,
/// which may hold a password.
fn unreachable(err: git2::Error) -> Error {
    if err.message().starts_with("invalid URL") {
        let why = "libgit2 cannot use the proxy: it knows only http and https ones";
        return refused("reach a remote", why.to_owned());
    }
    failed("reach a remote")(err)
}

/// The proxy for `remote`, the name of one or a URL: its own if it has one, where an empty one
/// stands for none, or else the one for every remote.
fn proxy(repo: &Repository, remote: &str) -> Result<ProxyOptions<'static>, Error> {
    let what = "find a proxy";
    let config = repo.config().map_err(failed(what))?;
    let own = found(config.get_string(&format!("remote.{remote}.proxy")), what)?;
    let mut proxy = ProxyOptions::new();
    match own.as_deref() {
        Some("") => {}
        Some(url) => {
            proxy.url(url).map_err(failed(what))?;
        }
        None => {
            proxy.auto();
        }
    }
    Ok(proxy)
}

/// Answers a remote that asks for credentials once, so that ones it refuses end the connection.
fn callbacks<'place>(
    repo: &Repository,
    place: &'place Place,
) -> Result<RemoteCallbacks<'place>, Error> {
    let config = repo.config().map_err(failed("read the configuration"))?;
    let mut asked = false;
    let mut callbacks = RemoteCallbacks::new();
    callbacks.credentials(move |url, user, _| {
        if std::mem::replace(&mut asked, true) {
            return Err(git2::Error::from_str("the remote refuses the login"));
        }
        login::ask(&config, place, url, user)
    });
    Ok(callbacks)
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;
    use crate::testing::git;

    /// A proxy that libgit2 cannot use is named without its URL, which may hold a password.
    #[test]
    fn a_password_of_a_proxy_is_in_no_message() -> eyre::Result<()> {
        let folder = tempfile::tempdir()?;
        let set = |key: &str, value: &str| git(folder.path(), &["config", key, value]);
        git(folder.path(), &["init", "-q"])?;
        set("remote.origin.url", "https://example.invalid/a.git")?;
        let (_, place) = crate::git::libgit2::discover(folder.path())?;
        for key in ["http.proxy", "remote.origin.proxy"] {
            set(key, "socks5h://me:secret@localhost")?;
            let refused = Libgit2::advertised_refs_at(&place, "origin", &["HEAD"]);
            let why = refused.map(|_| ()).map_err(|err| format!("{err} {err:?}"));
            let why = why.err().unwrap_or_default();
            assert!(why.contains("proxy") && !why.contains("secret"), "{why}");
            git(folder.path(), &["config", "--unset", key])?;
        }
        Ok(())
    }
}
