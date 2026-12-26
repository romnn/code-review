//! Reaching remotes.
//!
//! Credentials come from ssh and from the credential helpers the configuration names.
//! Nothing else asks for any, on a terminal least of all.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use git2::{
    AutotagOption, Cred, Direction, FetchOptions, Oid, ProxyOptions, Remote, RemoteCallbacks,
    Repository,
};

use super::import::write_pack;
use super::{Libgit2, failed, object_id, oid, open, settings, ssh};
use crate::error::Error;
use crate::git::RefEntry;
use crate::git::operations::Place;
use crate::git::policy::CommandPolicy;
use crate::ids::ObjectId;

/// The depth that fetches everything a shallow history lacks.
const WHOLE_HISTORY: i32 = i32::MAX;

impl Libgit2 {
    pub(super) fn fetch_url_at(place: &Place, remote: &str) -> Result<String, Error> {
        url_of(&open(place)?, remote)
    }

    pub(super) fn advertised_refs_at(
        place: &Place,
        remote: &str,
        refs: &[&str],
    ) -> Result<Vec<RefEntry>, Error> {
        let what = "list the refs of a remote";
        let repo = open(place)?;
        let url = url_of(&repo, remote)?;
        settings::allow_transport(&repo, &place.policy, scheme(&url))?;
        let mut remote = reach(&repo, &repo, &place.policy, &url)?;
        let connection = remote
            .connect_auth(Direction::Fetch, Some(callbacks(&repo)?), Some(proxy()))
            .map_err(failed(what))?;
        let mut advertised = Vec::new();
        for head in connection.list().map_err(failed(what))? {
            let name = head.name();
            if refs.contains(&name) {
                advertised.push(RefEntry {
                    name: name.to_owned(),
                    target: object_id(head.oid())?,
                });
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
        let clone = match &place.clone {
            Some(clone) => {
                Some(Repository::discover(&clone.dir).map_err(failed("open the repository"))?)
            }
            None => None,
        };
        let reaching = clone.as_ref().unwrap_or(&repo);
        let url = url_of(reaching, remote)?;
        settings::allow_transport(reaching, &place.policy, scheme(&url))?;
        if let Some(source) = borrow {
            know_commits_of(&repo, &open(source)?)?;
        }
        if let Some(folder) = local(&url) {
            return copy_from_folder(&repo, &folder, refspecs);
        }
        let callbacks = callbacks(reaching)?;
        let config = reaching.config().map_err(failed(what))?;
        repo.set_config(&config).map_err(failed(what))?;
        let mut options = FetchOptions::new();
        options
            .remote_callbacks(callbacks)
            .proxy_options(proxy())
            .download_tags(AutotagOption::None)
            .update_fetchhead(false);
        if deepen.is_some() {
            // libgit2 counts a depth from the tips and cannot go on from where a history stops.
            options.depth(WHOLE_HISTORY);
        }
        let mut remote = reach(&repo, reaching, &place.policy, &url)?;
        remote
            .fetch(refspecs, Some(&mut options), None)
            .map_err(failed(what))
    }

    pub(super) fn seed_into(place: &Place, source: &Place, tips: &[ObjectId]) -> Result<(), Error> {
        let what = "copy a history";
        let (to, from) = (open(place)?, open(source)?);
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

/// The URL of `remote`, the name of one in `repo` or a URL, after any `insteadOf` rewrite.
fn url_of(repo: &Repository, remote: &str) -> Result<String, Error> {
    let what = "find a remote";
    let config = repo.config().map_err(failed(what))?;
    let mut configured = None;
    // Git fetches from a remote's first URL, and an empty one takes back those before it.
    if let Ok(mut urls) = config.multivar(&format!("remote.{remote}.url"), None) {
        while let Some(url) = urls.next() {
            let url = url.map_err(failed(what))?;
            let url = url.value().map_err(failed(what))?;
            if url.is_empty() {
                configured = None;
            } else {
                configured.get_or_insert_with(|| url.to_owned());
            }
        }
    }
    let url = configured.as_deref().unwrap_or(remote);
    let remote = repo.remote_anonymous(url).map_err(failed(what))?;
    Ok(remote.url().map_err(failed(what))?.to_owned())
}

/// The folder `url` names, or `None` for a remote reached over a network.
fn local(url: &str) -> Option<PathBuf> {
    let path = match url.strip_prefix("file://") {
        Some(path) => path,
        None if url.contains("://") => return None,
        // `host:path` is ssh's notation, unless a folder is there.
        None => url,
    };
    Path::new(path).is_dir().then(|| path.into())
}

/// The transport `url` is reached over, by the name git's settings have for it.
fn scheme(url: &str) -> &str {
    if local(url).is_some() {
        return "file";
    }
    match url.split_once("://") {
        Some(("git+ssh" | "ssh+git", _)) | None => "ssh",
        Some((scheme, _)) => scheme,
    }
}

/// Copies the whole history of what `refspecs` name from the repository in the folder `from`
/// into `to`, which libgit2 itself cannot do for a commit or a shallow history.
fn copy_from_folder(to: &Repository, from: &Path, refspecs: &[String]) -> Result<(), Error> {
    let what = "copy from another repository";
    let from = Repository::open(from).map_err(failed(what))?;
    let odb = to.odb().map_err(failed(what))?;
    let mut walk = from.revwalk().map_err(failed(what))?;
    let mut moved = Vec::new();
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
        walk.push(id).map_err(failed(what))?;
        moved.extend(target.map(|target| (target.to_owned(), id)));
    }
    let shallow = to.is_shallow();
    let mut pack = from.packbuilder().map_err(failed(what))?;
    let mut missing = false;
    for id in walk {
        let id = id.map_err(failed(what))?;
        if !odb.exists(id) {
            pack.insert_commit(id).map_err(failed(what))?;
            missing = true;
        }
    }
    if missing {
        write_pack(to, &mut pack)?;
    }
    if shallow && !from.is_shallow() {
        let boundary = to.path().join("shallow");
        std::fs::remove_file(&boundary).map_err(|err| Error::io("remove", &boundary, err))?;
    }
    for (name, id) in moved {
        to.reference(&name, id, true, "").map_err(failed(what))?;
    }
    Ok(())
}

/// Tells `repo`, which is empty, the commits of `source`, whose objects it borrows, so that a
/// remote is asked only for the rest.
fn know_commits_of(repo: &Repository, source: &Repository) -> Result<(), Error> {
    let what = "read the refs";
    let mut tips = BTreeSet::new();
    for reference in source.references().map_err(failed(what))? {
        let commit = reference.and_then(|reference| reference.peel_to_commit());
        tips.extend(commit.ok().map(|commit| commit.id()));
    }
    let mut packed = "# pack-refs with: peeled fully-peeled sorted \n".to_owned();
    for tip in tips {
        for part in [
            &tip.to_string(),
            " refs/code-review/borrowed/",
            &tip.to_string(),
            "\n",
        ] {
            packed.push_str(part);
        }
    }
    let path = repo.path().join("packed-refs");
    std::fs::write(&path, packed).map_err(|err| Error::io("write", &path, err))
}

/// The remote at `url` of `repo`, reached as the configuration of `reaching` says.
fn reach<'repo>(
    repo: &'repo Repository,
    reaching: &Repository,
    policy: &CommandPolicy,
    url: &str,
) -> Result<Remote<'repo>, Error> {
    let what = "reach a remote";
    let config = reaching.config().map_err(failed(what))?;
    match ssh::remote(repo, &config, policy, url)? {
        Some(remote) => Ok(remote),
        None => repo.remote_anonymous(url).map_err(failed(what)),
    }
}

fn proxy() -> ProxyOptions<'static> {
    let mut proxy = ProxyOptions::new();
    proxy.auto();
    proxy
}

/// Answers a remote that asks for credentials once, so that ones it refuses end the connection.
fn callbacks(repo: &Repository) -> Result<RemoteCallbacks<'static>, Error> {
    let config = repo.config().map_err(failed("read the configuration"))?;
    let mut asked = false;
    let mut callbacks = RemoteCallbacks::new();
    callbacks.credentials(move |url, user, _| {
        if std::mem::replace(&mut asked, true) {
            return Err(git2::Error::from_str(
                "the remote takes no credentials we have",
            ));
        }
        Cred::credential_helper(&config, url, user)
    });
    Ok(callbacks)
}
