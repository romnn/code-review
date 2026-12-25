//! GitHub pull request metadata through the `gh` CLI, and fetching a pull request into a
//! transient repository.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::git::fetch::FetchRepo;
use crate::git::{BranchIdentity, Repo};
use crate::ids::ObjectId;

/// How long a `gh` command that the caller gave no time limit may take.
const GH_TIMEOUT: Duration = Duration::from_secs(60);

/// `gh pr view --json url` output.
#[derive(Deserialize)]
struct GhUrl {
    url: String,
}

/// What GitHub's REST API reports about a pull request.
#[derive(Deserialize)]
struct RestPullRequest {
    html_url: String,
    state: String,
    base: RestBase,
}

/// The branch a pull request merges into, and the commit GitHub keeps as its base.
#[derive(Deserialize)]
struct RestBase {
    #[serde(rename = "ref")]
    branch: String,
    sha: ObjectId,
}

/// What a pull request's head is compared with.
pub(crate) enum PullRequestBase {
    /// The branch it merges into, as `refs/heads/<name>`, at its current tip.
    Branch(String),
    /// The commit GitHub keeps as its base once it is merged or closed: by then the branch may
    /// contain the head, or be gone.
    Commit(ObjectId),
}

/// A pull request's repository coordinates, parsed from its URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PullRequestUrl {
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub number: u64,
}

/// Parses `https://<host>/<owner>/<repo>/pull/<number>[/...]`.
pub(crate) fn parse_url(url: &str) -> Option<PullRequestUrl> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let mut parts = rest.split('/');
    let host = parts.next()?;
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next()? != "pull" {
        return None;
    }
    let number = parts.next()?.split(['#', '?']).next()?.parse().ok()?;
    let valid = |part: &str| !part.is_empty() && !part.contains(['#', ' ']);
    (valid(host) && valid(owner) && valid(repo)).then(|| PullRequestUrl {
        host: host.to_owned(),
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        number,
    })
}

/// Runs `gh pr view <spec>` in the repository and returns the pull request's web page.
pub(crate) fn url_of(repo: &Repo, spec: &str) -> Result<String, Error> {
    let GhUrl { url } = pr_view(repo, Some(spec), "url", GH_TIMEOUT)?;
    Ok(url)
}

/// Returns where the pull request `asked` is now, its repository perhaps renamed since, and what
/// its head is compared with.
///
/// It asks GitHub's REST API, since `gh pr view` has the base commit only in versions that Linux
/// distributions do not ship yet.
pub(crate) fn look_up(
    repo: &Repo,
    asked: &PullRequestUrl,
) -> Result<(PullRequestUrl, PullRequestBase), Error> {
    let path = format!(
        "repos/{}/{}/pulls/{}",
        asked.owner, asked.repo, asked.number
    );
    let stdout = run_gh(repo, &["api", "--hostname", &asked.host, &path], GH_TIMEOUT)?;
    let unexpected = |detail: String| Error::UnexpectedOutput {
        program: "gh",
        command: "api".to_owned(),
        detail,
    };
    let found: RestPullRequest =
        serde_json::from_slice(&stdout).map_err(|err| unexpected(err.to_string()))?;
    let url = parse_url(&found.html_url)
        .ok_or_else(|| unexpected(format!("unrecognized pull request URL {}", found.html_url)))?;
    let base = match found.state.as_str() {
        "open" => PullRequestBase::Branch(format!("refs/heads/{}", found.base.branch)),
        "closed" => PullRequestBase::Commit(found.base.sha),
        other => return Err(unexpected(format!("unknown pull request state {other}"))),
    };
    Ok((url, base))
}

/// Runs `gh pr view <spec>` for the pull request's title, description, author, labels and
/// dates.
pub(crate) fn details(repo: &Repo, spec: &str) -> Result<super::info::GhPullRequest, Error> {
    pr_view(repo, Some(spec), super::info::GH_FIELDS, GH_TIMEOUT)
}

/// A repository on a forge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Repository {
    /// The forge host, such as `github.com`.
    pub host: String,
    /// The owner's login.
    pub owner: String,
    /// The repository's name.
    pub name: String,
}

/// Whether a pull request is open, merged or closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestState {
    /// Open for review.
    Open,
    /// Merged into its base branch.
    Merged,
    /// Closed without merging.
    Closed,
}

/// The pull request of a branch, as [`for_checkout`] finds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BranchPullRequest {
    /// Its number.
    pub number: u64,
    /// Its web page.
    pub url: String,
    /// Whether it is open, merged or closed.
    pub state: PullRequestState,
    /// The branch it merges into, in [`Self::base_repository`].
    pub base_branch: String,
    /// The repository it merges into.
    pub base_repository: Repository,
    /// The branch it merges from, in [`Self::head_repository`].
    pub head_branch: String,
    /// The repository it merges from, or `None` when the forge no longer knows it, as after a
    /// fork was deleted.
    pub head_repository: Option<Repository>,
    /// The author's login, when the forge reports one.
    pub author: Option<String>,
}

/// `gh pr view --json` output for [`for_checkout`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhBranchPullRequest {
    number: u64,
    url: String,
    state: String,
    base_ref_name: String,
    head_ref_name: String,
    head_repository: Option<GhName>,
    head_repository_owner: Option<GhLogin>,
    author: Option<GhLogin>,
}

#[derive(Deserialize)]
struct GhName {
    name: String,
}

#[derive(Deserialize)]
struct GhLogin {
    login: String,
}

/// What `gh` found for the branch checked out: its pull request, if it has one, and the branch
/// as it was while `gh` looked, which decides which pull request it has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckoutPullRequest {
    /// The branch, where it pulls from and pushes to, and its upstream's commit.
    pub branch: BranchIdentity,
    /// Its pull request, or `None` when `gh` found none.
    pub pull_request: Option<BranchPullRequest>,
}

/// Looks up the checked-out branch's pull request with one `gh pr view` in the working tree,
/// without naming the branch, so `gh` resolves it as it does for the reviewer: from where the
/// branch pushes and pulls, whatever its local name, from a fork, or from a pull request's own
/// ref as `gh pr checkout` sets it up.
///
/// Returns `None` while `HEAD` is detached, which has no pull request to look up.
/// The answer is for the branch as it was before and after `gh` ran, which must be the same.
///
/// # Errors
///
/// Returns [`Error::Raced`] when the branch, where it pulls from or pushes to, or its upstream's
/// commit changed while `gh` ran, so the answer may be for another; [`Error::UnexpectedOutput`]
/// when the pull request is not the one the branch pulls, which a branch switched away and back
/// while `gh` ran and one that `gh` resolves elsewhere, as by where it pushes, both give;
/// [`Error::TimedOut`] when `gh` takes longer than `timeout`, which kills it; and an error when
/// `gh` cannot run, fails other than by finding nothing, or reports something else.
pub fn for_checkout(repo: &Repo, timeout: Duration) -> Result<Option<CheckoutPullRequest>, Error> {
    let identity = |repo: &Repo| -> Result<Option<BranchIdentity>, Error> {
        match repo.head()?.branch {
            Some(branch) => Ok(Some(repo.branch_identity(&branch)?)),
            None => Ok(None),
        }
    };
    let Some(before) = identity(repo)? else {
        return Ok(None);
    };
    let found = pull_request_of_checkout(repo, timeout)?;
    if identity(repo)?.as_ref() != Some(&before) {
        return Err(Error::Raced("branch"));
    }
    if let Some(found) = found.as_ref().filter(|found| !belongs_to(found, &before)) {
        return Err(Error::UnexpectedOutput {
            program: "gh",
            command: "pr view".to_owned(),
            detail: format!(
                "pull request #{} is of {}, not of the branch {} pulls",
                found.number, found.head_branch, before.branch
            ),
        });
    }
    Ok(Some(CheckoutPullRequest {
        branch: before,
        pull_request: found,
    }))
}

/// Whether `pull_request` is the one `branch` pulls: the one whose head is the branch its merge
/// ref names, the one whose own ref it pulls, or, without a merge ref, the one whose head has the
/// branch's local name.
///
/// The branch read before and after `gh` ran may be the same while `gh` read another one in
/// between, as when the checkout switched away and back, so the answer itself is checked.
fn belongs_to(pull_request: &BranchPullRequest, branch: &BranchIdentity) -> bool {
    let merge = branch.merge.as_deref();
    if let Some(head) = merge.and_then(|merge| merge.strip_prefix("refs/heads/")) {
        return pull_request.head_branch == head;
    }
    if let Some(number) = merge
        .and_then(|merge| merge.strip_prefix("refs/pull/"))
        .and_then(|rest| rest.strip_suffix("/head"))
    {
        return number.parse() == Ok(pull_request.number);
    }
    pull_request.head_branch == branch.branch
}

/// Runs `gh pr view` for the checked-out branch and reads its answer, `None` when it finds no
/// pull request.
fn pull_request_of_checkout(
    repo: &Repo,
    timeout: Duration,
) -> Result<Option<BranchPullRequest>, Error> {
    let found: GhBranchPullRequest = match pr_view(
        repo,
        None,
        "number,url,state,baseRefName,headRefName,headRepository,headRepositoryOwner,author",
        timeout,
    ) {
        Ok(found) => found,
        Err(Error::CommandFailed { stderr, .. })
            if stderr.to_lowercase().contains("no pull requests found") =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let unexpected = |detail: String| Error::UnexpectedOutput {
        program: "gh",
        command: "pr view".to_owned(),
        detail,
    };
    let url = parse_url(&found.url)
        .filter(|url| url.number == found.number)
        .ok_or_else(|| unexpected(format!("unrecognized pull request URL {}", found.url)))?;
    let state = match found.state.as_str() {
        "OPEN" => PullRequestState::Open,
        "MERGED" => PullRequestState::Merged,
        "CLOSED" => PullRequestState::Closed,
        other => return Err(unexpected(format!("unknown pull request state {other}"))),
    };
    let head_repository = match (found.head_repository, found.head_repository_owner) {
        (Some(repository), Some(owner)) => Some(Repository {
            host: url.host.clone(),
            owner: owner.login,
            name: repository.name,
        }),
        _ => None,
    };
    Ok(Some(BranchPullRequest {
        number: found.number,
        url: found.url,
        state,
        base_branch: found.base_ref_name,
        base_repository: Repository {
            host: url.host,
            owner: url.owner,
            name: url.repo,
        },
        head_branch: found.head_ref_name,
        head_repository,
        author: found.author.map(|author| author.login),
    }))
}

/// Runs `gh pr view [<spec>] --json <fields>` in the repository's working tree, or in its git
/// directory when it is bare, and kills it once it has run for `timeout`; without `spec`, `gh`
/// looks at the branch checked out there.
///
/// `gh` finds the repository from where it runs, so running it anywhere else would ask about
/// whatever repository the process happens to be in.
fn pr_view<T: DeserializeOwned>(
    repo: &Repo,
    spec: Option<&str>,
    fields: &str,
    timeout: Duration,
) -> Result<T, Error> {
    let args: Vec<&str> = ["pr", "view"]
        .into_iter()
        .chain(spec)
        .chain(["--json", fields])
        .collect();
    let stdout = run_gh(repo, &args, timeout)?;
    serde_json::from_slice(&stdout).map_err(|err| Error::UnexpectedOutput {
        program: "gh",
        command: "pr view".to_owned(),
        detail: err.to_string(),
    })
}

/// Runs `gh` with `args` in the repository, as [`pr_view`] does, and returns its standard
/// output; kills it once it has run for `timeout`.
fn run_gh(repo: &Repo, args: &[&str], timeout: Duration) -> Result<Vec<u8>, Error> {
    let shown = args.join(" ");
    let mut command = Command::new("gh");
    command.current_dir(repo.work_tree().unwrap_or_else(|| repo.git_dir()));
    repo.apply_env(&mut command);
    repo.prepare_remote(&mut command);
    // Detached from the console, gh would start the git it runs on a console window of its own
    // each time; on a console without a window, they share that one, and gh asks nothing on it.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;

        /// The process creation flag that starts a console program on a console of its own
        /// that shows no window, replacing the detachment `prepare_remote` asks for.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| Error::Spawn {
            program: "gh",
            args: shown.clone(),
            source,
        })?;
    // Both pipes drain on threads of their own, so a full pipe never stalls `gh`.
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let spawn_error = |source| Error::Spawn {
        program: "gh",
        args: shown.clone(),
        source,
    };
    let status = loop {
        if let Some(status) = child.try_wait().map_err(spawn_error)? {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            return Err(Error::TimedOut {
                program: "gh",
                args: shown,
                after: timeout,
            });
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    if !status.success() {
        return Err(Error::CommandFailed {
            program: "gh",
            args: shown,
            stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
        });
    }
    Ok(stdout)
}

/// Reads `pipe` to its end on a thread of its own.
fn drain<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            pipe.read_to_end(&mut bytes).ok();
        }
        bytes
    })
}

/// The two sides of an explicit pull request review, as its base repository has them.
pub(crate) struct PullRequestRefs {
    remote: String,
    head: String,
    base: PullRequestBase,
}

impl PullRequestRefs {
    pub(crate) fn new(
        repo: &Repo,
        url: &PullRequestUrl,
        base: PullRequestBase,
    ) -> Result<Self, Error> {
        Ok(Self {
            remote: remote_for(repo, url)?,
            head: format!("refs/pull/{}/head", url.number),
            base,
        })
    }

    /// Reads both current tips without transferring their objects.
    pub(crate) fn advertised(&self, repo: &Repo) -> Result<Option<PullRequestTips>, Error> {
        let mut names = vec![self.head.as_str()];
        if let PullRequestBase::Branch(branch) = &self.base {
            names.push(branch);
        }
        let refs = repo.advertised_refs(&self.remote, &names)?;
        let tip = |name: &str| {
            let entry = refs.iter().find(|entry| entry.name == name);
            entry.map(|entry| entry.target.clone())
        };
        let target = match &self.base {
            PullRequestBase::Branch(branch) => tip(branch),
            PullRequestBase::Commit(commit) => Some(commit.clone()),
        };
        Ok(tip(&self.head)
            .zip(target)
            .map(|(head, target)| PullRequestTips { head, target }))
    }

    /// Fetches both sides into a transient repository under `root`, which borrows what `repo`
    /// has if `borrow`, so that the remote sends only the rest.
    ///
    /// The returned tips come from the fetch, which may have seen refs move since discovery.
    pub(crate) fn fetch(
        &self,
        repo: &Repo,
        root: &Path,
        borrow: bool,
    ) -> Result<FetchedPullRequest, Error> {
        let fetched = FetchRepo::new(root, repo)?;
        if borrow {
            fetched.borrow(repo)?;
        }
        let target = match &self.base {
            PullRequestBase::Branch(branch) => branch.as_str(),
            PullRequestBase::Commit(commit) => commit.as_str(),
        };
        fetched.fetch(
            &self.remote,
            &[
                format!("+{}:refs/code-review/head", self.head),
                format!("+{target}:refs/code-review/target"),
            ],
            &[],
        )?;
        Ok(FetchedPullRequest {
            tips: PullRequestTips {
                head: fetched.repo().resolve_commit("refs/code-review/head")?,
                target: fetched.repo().resolve_commit("refs/code-review/target")?,
            },
            repo: fetched,
        })
    }
}

/// The commits of a pull request's pushed head and of what it is compared with.
pub(crate) struct PullRequestTips {
    pub head: ObjectId,
    pub target: ObjectId,
}

/// The commits fetched for a pull request, and the transient repository that holds them with
/// their history.
pub(crate) struct FetchedPullRequest {
    pub tips: PullRequestTips,
    pub repo: FetchRepo,
}

/// Finds a configured remote for the pull request's repository, or falls back to its URL.
fn remote_for(repo: &Repo, url: &PullRequestUrl) -> Result<String, Error> {
    Ok(matching_remote(repo, &url.host, &url.owner, &url.repo)?
        .unwrap_or_else(|| format!("https://{}/{}/{}.git", url.host, url.owner, url.repo)))
}

/// Returns the name of the configured remote whose URL is the repository `owner/name` on
/// `host`, if one is: a network URL whose host is exactly `host`, and whose path ends in
/// `owner/name`, with or without `.git`.
pub(crate) fn matching_remote(
    repo: &Repo,
    host: &str,
    owner: &str,
    name: &str,
) -> Result<Option<String>, Error> {
    let wanted = format!("{owner}/{name}").to_lowercase();
    let matches = |url: &str| {
        RemoteLocation::of(url).is_some_and(|location| {
            let path = location.path.trim_end_matches('/');
            let path = path.strip_suffix(".git").unwrap_or(path).to_lowercase();
            let named = path == wanted || path.ends_with(&format!("/{wanted}"));
            named && canonical_host(location.host) == canonical_host(host)
        })
    };
    // A URL as configured counts as well as as rewritten, so a remote whose `insteadOf`
    // shorthand names the forge matches, and so does one rewritten to a mirror of it.
    let remotes = repo.remotes()?;
    for remote in &remotes {
        if matches(&repo.fetch_url(&remote.name)?) {
            return Ok(Some(remote.name.clone()));
        }
    }
    let configured = remotes.into_iter().find(|remote| matches(&remote.url));
    Ok(configured.map(|remote| remote.name))
}

/// Where a remote's URL points: its host and the path on it.
#[derive(Debug, PartialEq, Eq)]
struct RemoteLocation<'a> {
    host: &'a str,
    path: &'a str,
}

/// `host` as a forge is known by: `ssh.github.com`, GitHub's SSH over port 443, is
/// `github.com`; any other host is itself, in lowercase.
fn canonical_host(host: &str) -> String {
    let host = host.to_lowercase();
    if host == "ssh.github.com" {
        "github.com".to_owned()
    } else {
        host
    }
}

impl<'a> RemoteLocation<'a> {
    /// Parses a network URL, `https://`, `http://`, `ssh://` or `git://` with
    /// `[user@]host[:port]/path`, or git's scp-like `[user@]host:path`; `None` for a local path
    /// or a `file://` URL, which no forge serves.
    fn of(url: &'a str) -> Option<Self> {
        let (authority, path) = match url.split_once("://") {
            Some((scheme, rest)) => {
                let network = ["https", "http", "ssh", "git", "git+ssh", "ssh+git"]
                    .iter()
                    .any(|known| scheme.eq_ignore_ascii_case(known));
                if !network {
                    return None;
                }
                rest.split_once('/')?
            }
            // A colon before any slash makes it scp-like; a path may hold one after a slash.
            None => url
                .split_once(':')
                .filter(|(host, _)| !host.contains('/'))?,
        };
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let host = match host.strip_prefix('[') {
            // An IPv6 address, which holds colons of its own.
            Some(bracketed) => bracketed.split_once(']').map(|(address, _)| address)?,
            None => host.split_once(':').map_or(host, |(host, _)| host),
        };
        (!host.is_empty()).then_some(Self { host, path })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pull request is fetched into a transient repository that reads the clone's
    /// configuration, here its remote and the rewrite of the remote's URL to a local forge;
    /// nothing is written to the clone, and nothing of the fetch is left once it is dropped.
    #[test]
    fn a_pull_request_is_fetched_beside_the_clone() -> color_eyre::eyre::Result<()> {
        use crate::testing::git;

        let forge = crate::testing::committed(&[("a.txt", "a\n")])?;
        let target = git(forge.path(), &["rev-parse", "HEAD"])?;
        std::fs::write(forge.path().join("a.txt"), "b\n")?;
        git(
            forge.path(),
            &["commit", "--quiet", "--all", "--no-verify", "-m", "head"],
        )?;
        let head = git(forge.path(), &["rev-parse", "HEAD"])?;
        git(forge.path(), &["update-ref", "refs/pull/7/head", &head])?;
        git(forge.path(), &["reset", "--quiet", "--hard", &target])?;

        let clone = crate::testing::committed(&[("b.txt", "b\n")])?;
        let url = "https://example.com/owner/repo.git";
        git(clone.path(), &["remote", "add", "origin", url])?;
        let forge_url = format!("file://{}", forge.path().display());
        git(
            clone.path(),
            &["config", &format!("url.{forge_url}.insteadOf"), url],
        )?;
        let state = || -> color_eyre::eyre::Result<[String; 2]> {
            Ok([
                git(clone.path(), &["for-each-ref"])?,
                git(clone.path(), &["count-objects", "-v"])?,
            ])
        };
        let before = state()?;

        let repo = Repo::discover(clone.path())?;
        let scratch = tempfile::tempdir()?;
        let pull_request = PullRequestUrl {
            host: "example.com".to_owned(),
            owner: "owner".to_owned(),
            repo: "repo".to_owned(),
            number: 7,
        };
        let base = PullRequestBase::Branch("refs/heads/main".to_owned());
        let refs = PullRequestRefs::new(&repo, &pull_request, base)?;
        let listed = refs
            .advertised(&repo)?
            .ok_or_else(|| color_eyre::eyre::eyre!("missing PR refs"))?;
        assert_eq!(listed.head.as_str(), head);
        assert_eq!(listed.target.as_str(), target);
        {
            let fetched = refs.fetch(&repo, scratch.path(), true)?;
            assert_eq!(fetched.tips.head.as_str(), head);
            assert_eq!(fetched.tips.target.as_str(), target);
            assert_eq!(state()?, before);
            assert!(!clone.path().join(".git/FETCH_HEAD").exists());
        }
        assert_eq!(std::fs::read_dir(scratch.path())?.count(), 0);
        Ok(())
    }

    /// A fetch that borrows what the clone has takes only the rest, runs none of the clone's
    /// commands and dates none of its files anew, not even the one object it has already of what
    /// the pull request adds, whatever the clone sets for its own fetches.
    #[test]
    fn a_borrowing_fetch_takes_only_what_the_clone_lacks() -> color_eyre::eyre::Result<()> {
        use crate::testing::git;

        let forge = crate::testing::committed(&[("a.txt", "a\n")])?;
        let clone = tempfile::tempdir()?;
        let url = format!("file://{}", forge.path().display());
        git(clone.path(), &["clone", "--quiet", &url, "."])?;
        std::fs::write(forge.path().join("a.txt"), "b\n")?;
        let commit = ["commit", "--quiet", "--all", "--no-verify", "-m", "head"];
        git(forge.path(), &commit)?;
        git(forge.path(), &["update-ref", "refs/pull/7/head", "HEAD"])?;
        git(forge.path(), &["reset", "--quiet", "--hard", "HEAD~1"])?;

        std::fs::copy(forge.path().join("a.txt"), clone.path().join("a.txt"))?;
        std::fs::write(clone.path().join("b.txt"), "b\n")?;
        git(clone.path(), &["hash-object", "-w", "b.txt"])?;
        git(clone.path(), &["config", "transfer.unpackLimit", "1000"])?;
        git(clone.path(), &["config", "fetch.unpackLimit", "1000"])?;
        let ran = clone.path().join("ran");
        let command = format!("touch '{}'; echo", ran.display());
        git(
            clone.path(),
            &["config", "core.alternateRefsCommand", &command],
        )?;
        let long_ago =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        let mut files = vec![clone.path().join(".git")];
        let mut index = 0;
        while let Some(path) = files.get(index).cloned() {
            if path.is_dir() {
                files.extend(crate::store::entries(&path)?);
            }
            index += 1;
        }
        files.retain(|path| path.is_file());
        for path in &files {
            let mut permissions = path.metadata()?.permissions();
            #[expect(clippy::permissions_set_readonly_false, reason = "a test's own files")]
            permissions.set_readonly(false);
            std::fs::set_permissions(path, permissions)?;
            std::fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(long_ago)?;
        }

        let repo = Repo::discover(clone.path())?;
        let refs = PullRequestRefs {
            remote: "origin".to_owned(),
            head: "refs/pull/7/head".to_owned(),
            base: PullRequestBase::Branch("refs/heads/main".to_owned()),
        };
        let scratch = tempfile::tempdir()?;
        let fetched = refs.fetch(&repo, scratch.path(), true)?;
        let PullRequestTips { head, target } = &fetched.tips;
        let fetched = fetched.repo.repo();
        assert_eq!(
            fetched.merge_bases(target, head)?,
            std::slice::from_ref(target)
        );
        let count = git(fetched.git_dir(), &["count-objects", "-v"])?;
        assert!(count.contains("in-pack: 3\n"), "{count}");
        assert!(!ran.exists());
        for path in &files {
            assert_eq!(path.metadata()?.modified()?, long_ago, "{}", path.display());
        }
        Ok(())
    }

    /// A remote matches a pull request's repository only on its exact host, not on one that
    /// merely contains it.
    #[test]
    fn a_remote_matches_only_on_its_exact_host() -> color_eyre::eyre::Result<()> {
        let repo = crate::testing::committed(&[("a.txt", "a\n")])?;
        crate::testing::git(
            repo.path(),
            &[
                "remote",
                "add",
                "lookalike",
                "https://github.com.evil.example/owner/repo.git",
            ],
        )?;
        let git = Repo::discover(repo.path())?;
        assert_eq!(matching_remote(&git, "github.com", "owner", "repo")?, None);
        crate::testing::git(
            repo.path(),
            &["remote", "add", "origin", "git@github.com:Owner/Repo.git"],
        )?;
        assert_eq!(
            matching_remote(&git, "github.com", "owner", "repo")?.as_deref(),
            Some("origin")
        );

        // GitHub's SSH over port 443 is GitHub.
        let other = crate::testing::committed(&[("a.txt", "a\n")])?;
        crate::testing::git(
            other.path(),
            &[
                "remote",
                "add",
                "origin",
                "ssh://git@ssh.github.com:443/owner/repo.git",
            ],
        )?;
        let other_git = Repo::discover(other.path())?;
        assert_eq!(
            matching_remote(&other_git, "github.com", "owner", "repo")?.as_deref(),
            Some("origin")
        );

        // So is a shorthand that the configuration has git rewrite to GitHub.
        let short = crate::testing::committed(&[("a.txt", "a\n")])?;
        for (key, value) in [
            ("url.git@github.com:.insteadOf", "gh:"),
            ("remote.origin.url", "gh:owner/repo"),
        ] {
            crate::testing::git(short.path(), &["config", key, value])?;
        }
        let short_git = Repo::discover(short.path())?;
        assert_eq!(
            matching_remote(&short_git, "github.com", "owner", "repo")?.as_deref(),
            Some("origin")
        );
        Ok(())
    }

    /// The remote that fetches from the repository matches, not one that only pushes there or
    /// whose URL is another remote's name, and one without a URL is in nobody's way.
    #[test]
    fn a_remote_matches_by_the_url_it_fetches_from() -> color_eyre::eyre::Result<()> {
        let repo = crate::testing::committed(&[("a.txt", "a\n")])?;
        for (name, url) in [
            ("a-backup", "upstream"),
            ("a-fork", "https://github.com/me/repo.git"),
            ("a-fork", "https://github.com/owner/repo.git"),
            ("a-off", ""),
            ("upstream", "https://github.com/owner/repo.git"),
        ] {
            let key = format!("remote.{name}.url");
            crate::testing::git(repo.path(), &["config", "--add", &key, url])?;
        }
        let git = Repo::discover(repo.path())?;
        assert_eq!(
            matching_remote(&git, "github.com", "owner", "repo")?.as_deref(),
            Some("upstream")
        );
        Ok(())
    }

    /// A remote's host is read exactly, whatever the URL's form, and a local path has none.
    #[test]
    fn remote_urls_name_their_host() {
        let location = |host, path| Some(RemoteLocation { host, path });
        assert_eq!(
            RemoteLocation::of("https://github.com/owner/repo.git"),
            location("github.com", "owner/repo.git")
        );
        assert_eq!(
            RemoteLocation::of("ssh://git@github.com:22/owner/repo"),
            location("github.com", "owner/repo")
        );
        assert_eq!(
            RemoteLocation::of("git@github.com:owner/repo.git"),
            location("github.com", "owner/repo.git")
        );
        assert_eq!(
            RemoteLocation::of("https://user@github.com.evil.example/owner/repo"),
            location("github.com.evil.example", "owner/repo")
        );
        assert_eq!(
            RemoteLocation::of("/srv/git/github.com/owner/repo.git"),
            None
        );
        assert_eq!(RemoteLocation::of("file:///srv/git/owner/repo.git"), None);
        assert_eq!(
            RemoteLocation::of("file://localhost/srv/git/owner/repo.git"),
            None
        );
    }

    #[test]
    fn parses_pull_request_urls() {
        let url = parse_url("https://github.com/owner/repo/pull/123/files").unwrap();
        assert_eq!(url.owner, "owner");
        assert_eq!(url.repo, "repo");
        assert_eq!(url.number, 123);
        assert!(parse_url("https://github.com/owner/repo/issues/1").is_none());
    }
}
