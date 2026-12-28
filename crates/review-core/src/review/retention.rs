//! What cr keeps, and for how long: every revision a review recorded until the review is
//! dropped or expires, and of everything else only what something still needs.
//!
//! Only a holder of the review's lease alone removes anything: nothing else has the
//! review open then, so nothing reads or writes what it removes (see [`store::InUse`]).
//! It removes what captures, probes, fetches, older versions and drops left, compacts the
//! review's archive when it is due, and only then lets others in; one that finds the review open
//! elsewhere leaves all of that for a later one.
//! An open maintains its own review, and [`Review::clean_up_others`] those nobody opens any more,
//! which it removes once nobody opened them for as long as the reviewer wants them kept.
//! What would grow what the data directory retains, a capture, a new revision or a walkthrough,
//! is refused while it retains more than its limit.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use super::archive::CUTOVER;
use super::{Review, ReviewMeta, cache, revision_events};
use crate::error::Error;
use crate::git::{PrivateRepo, SharedPacks};
use crate::ids::{ObjectId, ReviewKey};
use crate::store::log::LogTail;
use crate::store::{self, Lease, ReviewDir};

/// How many bytes a data directory retains, its analysis caches and transient directories
/// aside, before an addition is refused.
pub(super) const RETAINED_LIMIT: u64 = 10 << 30;

/// How long nobody has a review open before its archive is compacted whatever git's thresholds
/// say: one in daily use keeps what its windows showed, which its next capture needs again.
const SETTLED: Duration = Duration::from_hours(24);

impl Review {
    /// Opens the review in `dir` with `open`, holding its lease shared: when nothing else has
    /// the review open, `open` runs first under the lease held alone, to maintain the review,
    /// and then, the lease let go, the open starts over as one that maintained nothing.
    /// `between` runs where the lease is let go, where a test drops the review meanwhile.
    ///
    /// The analysis caches are kept within their budget either way, and what maintenance
    /// cannot do is left for a later open.
    /// Returns `None` when a drop took the review's directory.
    pub(super) fn under_lease(
        dir: &ReviewDir,
        between: &mut dyn FnMut(),
        open: &dyn Fn() -> Result<Self, Error>,
    ) -> Result<Option<Self>, Error> {
        let evicted = tracing::info_span!("evict_caches")
            .in_scope(|| cache::evict(dir.data_dir(), cache::BUDGET));
        if let Err(err) = evicted {
            // What eviction cannot remove now, a later open does.
            // ast-grep-ignore: no-explicit-drop
            drop(err);
        }
        let Some(mut lease) = Lease::open(dir)? else {
            return Ok(None);
        };
        if lease.try_exclusive()? {
            let maintained = open().and_then(|review| {
                let pressed = retained(dir.data_dir())? > review.limit;
                // The review waits for this, so it looks at no other's packs.
                maintain(dir, &review.archive, pressed, &mut SharedPacks::default())
            });
            if let Err(err) = maintained {
                // What maintenance cannot do is left for a later open.
                // ast-grep-ignore: no-explicit-drop
                drop(err);
            }
            // The lease is let go before it is taken again, shared.
            // ast-grep-ignore: no-explicit-drop
            drop(lease);
            between();
            let Some(reopened) = Lease::open(dir)? else {
                return Ok(None);
            };
            lease = reopened;
        }
        let in_use = tracing::info_span!("lease").in_scope(|| lease.shared())?;
        // A drop that held the lease took the directory with it.
        if !dir.root().exists() {
            return Ok(None);
        }
        let review = open()?;
        Ok(Some(Self {
            archive: review.archive.leased(in_use),
            ..review
        }))
    }
}

/// Maintains the review in `dir`, whose archive is `archive`, while its lease is held alone:
/// removes what nothing can use any more, and compacts the archive when it is due, or when it
/// has anything to compact while `pressed`, linking packs among `shared` rather than its own copy.
///
/// It removes nothing a symbolic link leads it to, and runs no git where one leads.
#[tracing::instrument(skip_all)]
fn maintain(
    dir: &ReviewDir,
    archive: &PrivateRepo,
    pressed: bool,
    shared: &mut SharedPacks,
) -> Result<(), Error> {
    let data_dir = dir.data_dir();
    let contained = |path: &Path| store::contained(data_dir, path);
    let left = [
        // The read-only copies of reviewed files that older versions ran language servers in.
        dir.root().join("worktrees"),
        // What captures, probes, fetches and compactions cut short left.
        archive.scratch(),
        // The lock files of the sessions of older versions.
        archive.path().join("sessions"),
    ];
    for path in left.iter().filter(|path| contained(path)) {
        store::remove_read_only(path)?;
    }
    let dropped = data_dir.join("dropped");
    if contained(&dropped) {
        for review in store::entries(&dropped)? {
            // A drop removing its review meanwhile may remove the same files.
            if let Err(err) = store::remove_read_only(&review) {
                // ast-grep-ignore: no-explicit-drop
                drop(err);
            }
        }
    }
    // Compaction writes its pack under `scratch/` before it installs it in `objects/pack`.
    let pack_dir = archive.objects().join("pack");
    if !contained(&pack_dir) || !contained(&archive.scratch()) {
        return Ok(());
    }
    for file in store::entries(&pack_dir)? {
        let half_written = file
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(".tmp-") || name.starts_with("tmp_"));
        if half_written {
            store::remove_read_only(&file)?;
        }
    }
    // The pins of the captures windows of older versions showed.
    let live: Vec<String> = archive
        .repo()
        .refs_under("refs/live/")?
        .into_iter()
        .map(|pin| pin.name)
        .collect();
    archive.delete_refs(&live)?;
    if archive.compaction_due(pressed)? {
        // What the log records and what is pinned both stay, since either may have been lost: a pin
        // that cannot be read is left out of the list without a word, and a log restored from a
        // backup may be older than the archive.
        // A snapshot that cannot be read ends the compaction before it removes anything.
        let mut roots = recorded(dir)?;
        let pins = archive.repo().refs_under("refs/")?;
        roots.extend(pins.into_iter().map(|pin| pin.target));
        roots.sort();
        roots.dedup();
        archive.compact(&roots, shared, &mut |_| Ok(()))?;
    }
    Ok(())
}

/// The snapshots that the log of the review in `dir` records.
fn recorded(dir: &ReviewDir) -> Result<Vec<ObjectId>, Error> {
    let events = LogTail::new(dir).poll()?;
    let revisions = revision_events(&dir.events(), &events, 0)?.into_iter();
    Ok(revisions
        .flat_map(|revision| [revision.base, revision.head])
        .collect())
}

/// How many bytes the files under `data_dir` hold, the reviews' analysis caches aside, which
/// keep to a budget of their own, and so are their archives' scratch directories, which hold
/// what captures, probes and fetches use only while they run.
fn retained(data_dir: &Path) -> Result<u64, Error> {
    let transient: HashSet<PathBuf> = store::entries(&data_dir.join("reviews"))?
        .into_iter()
        .flat_map(|review| {
            [
                review.join("analysis"),
                review.join("archive").join("scratch"),
            ]
        })
        .collect();
    bytes_under(data_dir, &transient, &mut HashSet::new())
}

/// How many bytes the files at or under `path` hold but those under `skipped`, symbolic links
/// counted as themselves, and a file that several reviews share only where it is first met, as
/// `met` says.
fn bytes_under(
    path: &Path,
    skipped: &HashSet<PathBuf>,
    met: &mut HashSet<(u64, u64)>,
) -> Result<u64, Error> {
    if skipped.contains(path) {
        return Ok(0);
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        // Removed since it was listed.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(source) => return Err(Error::io("read", path, source)),
    };
    if !metadata.is_dir() {
        let counted = first_met(&metadata, met);
        return Ok(if counted { metadata.len() } else { 0 });
    }
    let mut total = 0;
    for entry in store::entries(path)? {
        total += bytes_under(&entry, skipped, met)?;
    }
    Ok(total)
}

/// Whether the file of `metadata` was not met under another of its names, by those in `met`. Only
/// on Unix do reviews share files.
fn first_met(metadata: &std::fs::Metadata, met: &mut HashSet<(u64, u64)>) -> bool {
    cfg_select! {
        unix => {
            use std::os::unix::fs::MetadataExt as _;
            met.insert((metadata.dev(), metadata.ino()))
        }
        _ => {
            let _ = (metadata, met);
            true
        }
    }
}

impl Review {
    /// Cleans up the other reviews of this one's data directory that nobody has open, and
    /// returns which it removed and what kept any from being cleaned.
    ///
    /// Each is maintained as an open that has it to itself does, and compacted once nobody had it
    /// open for a day, whatever became of its checkout.
    /// One that nobody had open for `keep` is removed as [`Self::remove`] does, its marks and
    /// notes included; `None` keeps every review.
    /// It waits for no review; an open of the one it is cleaning waits until it is done.
    #[tracing::instrument(skip_all)]
    pub fn clean_up_others(&self, keep: Option<Duration>) -> CleanedUp {
        let mut cleaned = CleanedUp::default();
        let data_dir = self.dir.data_dir();
        let reviews = store::entries(&data_dir.join("reviews")).unwrap_or_else(|err| {
            cleaned.problems.push(err);
            Vec::new()
        });
        let reviews: Vec<ReviewDir> = reviews
            .into_iter()
            .map(|root| ReviewDir::listed(data_dir, root))
            .filter(|dir| store::contained(data_dir, &dir.archive()))
            .collect();
        let mut shared = SharedPacks::of(data_dir, reviews.iter().map(ReviewDir::archive));
        for dir in reviews {
            match self.clean_up(&dir, keep, store::now_seconds(), &mut shared) {
                Ok(expired) => cleaned.expired.extend(expired),
                Err(err) => cleaned.problems.push(err),
            }
        }
        cleaned
    }

    /// Cleans up the review in `dir` at the time `now`, in seconds since the Unix epoch, unless
    /// anything has it open, as this review has its own directory; returns its key when it
    /// expired.
    fn clean_up(
        &self,
        dir: &ReviewDir,
        keep: Option<Duration>,
        now: u64,
        shared: &mut SharedPacks,
    ) -> Result<Option<ReviewKey>, Error> {
        let Some(lease) = Lease::open(dir)? else {
            return Ok(None);
        };
        if !lease.try_exclusive()? {
            return Ok(None);
        }
        // Read under the lease, which a drop may have had before.
        let Some(meta) = store::read_json::<ReviewMeta>(&dir.meta())? else {
            return Ok(None);
        };
        // A copy of a review under another name is not cr's.
        if ReviewDir::new(dir.data_dir(), &meta.key).root() != dir.root() {
            return Ok(None);
        }
        // Every version creates the log's lock file as it opens a review, so one that is there says
        // that the review was open since a cleanup last removed it.
        let opened = dir.lock().exists();
        let Some(since) = store::read_json::<u64>(&dir.idle())?.filter(|_| !opened) else {
            store::write_json_atomic(&dir.idle(), &now, "when a review was left")?;
            forget_opens(dir)?;
            return Ok(None);
        };
        if let Some(keep) = keep {
            // The log is newer than `since` when the clock was behind as the review was found closed.
            let last = since.max(modified(&dir.events())?);
            if now.saturating_sub(last) >= keep.as_secs() {
                discard(dir)?;
                return Ok(Some(meta.key));
            }
        }
        // A review an earlier version kept moves into its archive as it opens, which needs its
        // clone.
        if now.saturating_sub(since) >= SETTLED.as_secs() && dir.archive().join(CUTOVER).exists() {
            let maintained = maintain(dir, &self.archive.sibling(&dir.archive())?, true, shared);
            // Maintenance read the log, which is no open.
            forget_opens(dir)?;
            maintained?;
        }
        Ok(None)
    }

    /// Lets an addition to what the data directory retains through while it retains no more
    /// than its limit.
    ///
    /// The check is soft: what is added after it, by this addition or several at once, can take
    /// the data directory past the limit, and the next addition is refused.
    /// Space comes back as an open that has a review to itself compacts its archive, or as
    /// reviews are dropped.
    ///
    /// # Errors
    ///
    /// Returns [`Error::StorageFull`] when the data directory retains more than the limit, and
    /// an error when its files cannot be read.
    pub(super) fn admit(&self) -> Result<(), Error> {
        let used = retained(self.dir.data_dir())?;
        if used <= self.limit {
            Ok(())
        } else {
            Err(Error::StorageFull {
                used,
                limit: self.limit,
            })
        }
    }

    /// Drops the review stored under `key` in `data_dir`: its log, archive, caches and view
    /// state, whatever became of its checkout.
    ///
    /// The review's directory is moved aside and then removed, read-only copies older
    /// versions made included, under the review's lease held alone, so nothing has it open
    /// meanwhile; a removal cut short is finished by a later open.
    /// It touches nothing a symbolic link leads to, from `reviews/` on.
    /// Opening it by its key fails from then on, and opening its target makes a new review.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnknownReview`] when no review is stored under `key`,
    /// [`Error::ReviewInUse`] while anything has it open, such as a window, a command or a
    /// job, and an error when a symbolic link leads it out of the data directory or it cannot
    /// be moved aside.
    pub fn remove(data_dir: &Path, key: &ReviewKey) -> Result<(), Error> {
        let data_dir =
            std::path::absolute(data_dir).map_err(|err| Error::io("resolve", data_dir, err))?;
        let dir = ReviewDir::new(&data_dir, key);
        refuse_leading_out(&dir)?;
        let unknown = || Error::UnknownReview(key.as_str().to_owned());
        if !dir.meta().exists() {
            return Err(unknown());
        }
        let lease = Lease::open(&dir)?.ok_or_else(unknown)?;
        if !lease.try_exclusive()? {
            return Err(Error::ReviewInUse(key.as_str().to_owned()));
        }
        // Another drop may have finished before this one took the lease.
        if !dir.meta().exists() {
            return Err(unknown());
        }
        discard(&dir)
    }
}

/// What [`Review::clean_up_others`] did.
#[derive(Debug, Default)]
pub struct CleanedUp {
    /// The reviews it removed, which nobody had open for as long as they are kept.
    pub expired: Vec<ReviewKey>,
    /// What kept reviews from being cleaned up, which the next cleanup tries again.
    pub problems: Vec<Error>,
}

/// Removes the review in `dir`, whose lease the caller holds alone: moves its directory aside at
/// once and then deletes it, which a later open's maintenance finishes if it is cut short.
fn discard(dir: &ReviewDir) -> Result<(), Error> {
    refuse_leading_out(dir)?;
    let dropped = dir.data_dir().join("dropped");
    store::create_dir(&dropped)?;
    let aside = dropped.join(crate::random::hex(12));
    std::fs::rename(dir.root(), &aside).map_err(|err| Error::io("move", dir.root(), err))?;
    if let Err(err) = store::remove_read_only(&aside) {
        // A later open's maintenance removes what is left in `dropped/`.
        // ast-grep-ignore: no-explicit-drop
        drop(err);
    }
    Ok(())
}

/// Refuses to remove the review in `dir` where a symbolic link leads it, or where it is moved
/// to, out of the data directory.
fn refuse_leading_out(dir: &ReviewDir) -> Result<(), Error> {
    for path in [dir.root(), &dir.data_dir().join("dropped")] {
        if !store::contained(dir.data_dir(), path) {
            let leads_out =
                std::io::Error::other("a symbolic link leads out of the data directory");
            return Err(Error::io("drop", path, leads_out));
        }
    }
    Ok(())
}

/// Removes the lock file of the log of the review in `dir`, whose lease the caller holds alone, so
/// that one that is there again says the review was opened.
fn forget_opens(dir: &ReviewDir) -> Result<(), Error> {
    let lock = dir.lock();
    match std::fs::remove_file(&lock) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(Error::io("remove", lock, err))
        }
        _ => Ok(()),
    }
}

/// When the file at `path` was last written, in seconds since the Unix epoch, or 0 when there is
/// none.
fn modified(path: &Path) -> Result<u64, Error> {
    let written = match std::fs::metadata(path).and_then(|metadata| metadata.modified()) {
        Ok(written) => written,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(source) => return Err(Error::io("read", path, source)),
    };
    Ok(written
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs())
}

#[cfg(test)]
impl Review {
    /// The review with `limit` in place of [`RETAINED_LIMIT`], so a test reaches it.
    pub(super) fn with_limit(self, limit: u64) -> Self {
        Self { limit, ..self }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::fmt::Write as _;

    use color_eyre::eyre;
    use indoc::writedoc;
    use strum::IntoEnumIterator as _;
    use tempfile::TempDir;

    use super::*;
    use crate::git::{Repo, Step};
    use crate::history::History;
    use crate::review::{Capture, ReviewTarget};
    use crate::store::events::MarkVerdict;
    use crate::store::log::LockGuard;
    use crate::testing::{self, git};

    /// `lib.rs` at revision `revision`: four functions, each returning a value of its own.
    fn library(revision: u32) -> eyre::Result<String> {
        let mut text = String::new();
        for function in 0..4 {
            let value = revision * 10 + function;
            writedoc!(
                text,
                "
                fn f{function}() -> u32 {{
                    {value}
                }}

                "
            )?;
        }
        Ok(text)
    }

    /// A repository whose `feature` is commits past `main`, the review of `main..feature`
    /// with each recorded and accepted, and the directories that hold them.
    pub(in crate::review) struct Recorded {
        pub repo: TempDir,
        pub data: TempDir,
        pub review: Review,
    }

    impl Recorded {
        /// The review with `revisions` revisions recorded.
        pub fn new(revisions: u32) -> eyre::Result<Self> {
            let repo = testing::committed(&[("lib.rs", &library(0)?)])?;
            git(repo.path(), &["checkout", "--quiet", "-b", "feature"])?;
            let data = tempfile::tempdir()?;
            let target = ReviewTarget::Range {
                base: "main".to_owned(),
                head: "feature".to_owned(),
            };
            let review = Review::open(data.path(), Repo::discover(repo.path())?, target)?;
            let recorded = Self { repo, data, review };
            for revision in 1..=revisions {
                recorded.record(revision)?;
            }
            Ok(recorded)
        }

        /// Commits `lib.rs` at `revision`, records it and accepts its units.
        pub fn record(&self, revision: u32) -> eyre::Result<()> {
            std::fs::write(self.repo.path().join("lib.rs"), library(revision)?)?;
            git(
                self.repo.path(),
                &["commit", "--quiet", "--no-verify", "-am", "edit"],
            )?;
            self.review.refresh()?;
            let history = self.review.history()?;
            let view = history.current_view()?;
            self.review
                .mark(&view, &view.unit_ids(), MarkVerdict::Accepted)?;
            Ok(())
        }

        /// The history a review opened anew derives from its archive alone: the repository
        /// lost every object and no analysis is cached.
        pub fn alone(&self) -> eyre::Result<History> {
            for entry in std::fs::read_dir(self.repo.path().join(".git/objects"))? {
                let path = entry?.path();
                if path.file_name().is_some_and(|name| name != "info") {
                    std::fs::remove_dir_all(path)?;
                }
            }
            store::remove_read_only(&self.review.dir.root().join("analysis"))?;
            Ok(Review::load(self.data.path(), self.review.key())?.history()?)
        }

        /// Imports into the archive a commit the log does not record, as a capture that a window
        /// showed, and returns it.
        fn unrecorded(&self) -> eyre::Result<ObjectId> {
            let tree = git(self.repo.path(), &["rev-parse", "main^{tree}"])?;
            let commit = git(
                self.repo.path(),
                &["commit-tree", &tree, "-m", "unrecorded"],
            )?;
            let commit = ObjectId::parse(&commit)?;
            let archive = &self.review.archive;
            archive.import(&self.review.repo, std::slice::from_ref(&commit))?;
            Ok(commit)
        }

        /// Lets go of the review, and opens it anew by its key, alone.
        fn reopened(self) -> eyre::Result<(TempDir, TempDir, Review)> {
            let Self { repo, data, review } = self;
            let key = review.key().clone();
            // ast-grep-ignore: no-explicit-drop
            drop(review);
            let review = Review::load(data.path(), &key)?;
            Ok((repo, data, review))
        }
    }

    /// The packs in the archive of `review`, by file name.
    fn packs(review: &Review) -> eyre::Result<Vec<String>> {
        packs_of(&review.dir)
    }

    /// The packs in the archive of the review in `dir`, by file name.
    fn packs_of(dir: &ReviewDir) -> eyre::Result<Vec<String>> {
        let mut packs: Vec<String> = store::entries(&dir.archive().join("objects/pack"))?
            .into_iter()
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "pack")
            })
            .filter_map(|path| Some(path.file_name()?.to_str()?.to_owned()))
            .collect();
        packs.sort();
        Ok(packs)
    }

    /// Whether the archive of `review` holds `oid`.
    fn holds(review: &Review, oid: &ObjectId) -> Result<bool, Error> {
        Ok(review
            .archive
            .repo()
            .missing(std::slice::from_ref(oid))?
            .is_empty())
    }

    /// The files under `root`, relative to it, with their sizes.
    fn files(root: &Path) -> eyre::Result<Vec<(PathBuf, u64)>> {
        let mut found = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(path) = pending.pop() {
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.is_dir() {
                pending.extend(store::entries(&path)?);
            } else {
                found.push((path.strip_prefix(root)?.to_path_buf(), metadata.len()));
            }
        }
        found.sort();
        Ok(found)
    }

    /// The snapshots the log of `review` records.
    fn snapshots(review: &Review) -> eyre::Result<Vec<ObjectId>> {
        let mut snapshots: Vec<ObjectId> = review
            .history()?
            .revisions()
            .iter()
            .flat_map(|revision| [revision.base.clone(), revision.head.clone()])
            .collect();
        snapshots.sort();
        snapshots.dedup();
        Ok(snapshots)
    }

    /// A compaction leaves one pack holding every recorded revision whole, from which alone
    /// the review derives the history it recorded, and drops what no pin reaches.
    #[test]
    fn a_compaction_keeps_what_the_log_records_and_drops_the_rest() -> eyre::Result<()> {
        let recorded = Recorded::new(3)?;
        let review = &recorded.review;
        let history = review.history()?;
        let unrecorded = recorded.unrecorded()?;
        assert!(packs(review)?.len() > 1);

        maintain(
            &review.dir,
            &review.archive,
            true,
            &mut SharedPacks::default(),
        )?;
        assert_eq!(packs(review)?.len(), 1);
        assert!(!holds(review, &unrecorded)?);
        assert_eq!(recorded.alone()?, history);
        Ok(())
    }

    /// A compaction keeps a snapshot the log records even when no pin names it.
    #[test]
    fn a_compaction_keeps_a_recorded_snapshot_without_its_pin() -> eyre::Result<()> {
        let recorded = Recorded::new(3)?;
        let review = &recorded.review;
        let history = review.history()?;
        let pins = review.archive.repo().refs_under("refs/snap/")?.into_iter();
        let pins: Vec<String> = pins.map(|pin| pin.name).collect();
        review.archive.delete_refs(&pins)?;

        maintain(
            &review.dir,
            &review.archive,
            true,
            &mut SharedPacks::default(),
        )?;
        assert_eq!(packs(review)?.len(), 1);
        for snapshot in snapshots(review)? {
            assert!(holds(review, &snapshot)?);
        }
        assert_eq!(review.history()?, history);
        Ok(())
    }

    /// A compaction cut short where git has written the new pack, where cr installed it, or
    /// where cr removed the packs it replaces but not yet the loose objects leaves an archive
    /// from which alone the review derives the history it recorded, and the next open that
    /// has the review to itself removes what it left.
    #[test]
    fn a_compaction_cut_short_anywhere_loses_nothing() -> eyre::Result<()> {
        for cut in Step::iter() {
            let recorded = Recorded::new(3)?;
            let review = &recorded.review;
            let history = review.history()?;
            recorded.unrecorded()?;
            let roots = snapshots(review)?;
            // Removing the packs it replaces is cut short once the last one goes.
            let mut left = if cut == Step::Removed {
                packs(review)?.len()
            } else {
                1
            };

            let compacted =
                review
                    .archive
                    .compact(&roots, &mut SharedPacks::default(), &mut |step| {
                        if step == cut {
                            left -= 1;
                        }
                        if left == 0 {
                            Err(Error::Raced("compaction"))
                        } else {
                            Ok(())
                        }
                    });
            assert!(compacted.is_err(), "{cut:?}");
            assert_eq!(recorded.alone()?, history, "{cut:?}");
            let (_repo, _data, review) = recorded.reopened()?;
            assert_eq!(
                store::entries(&review.archive.scratch())?,
                Vec::<PathBuf>::new()
            );
            assert_eq!(review.history()?, history, "{cut:?}");
        }
        Ok(())
    }

    /// A clone configured to split packs still gets one pack, from which alone the review
    /// derives the history it recorded: a compaction takes nothing of the clone's
    /// configuration, so it never installs part of what it checked and removes the rest.
    #[test]
    fn a_compaction_writes_one_pack_whatever_the_clone_says() -> eyre::Result<()> {
        let recorded = Recorded::new(1)?;
        // Three MiB that do not compress, past the smallest limit git takes.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut big = String::new();
        while big.len() < 3 << 20 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            write!(big, "{state:016x}")?;
        }
        std::fs::write(recorded.repo.path().join("big.txt"), big)?;
        git(recorded.repo.path(), &["add", "big.txt"])?;
        recorded.record(2)?;
        git(
            recorded.repo.path(),
            &["config", "pack.packSizeLimit", "1m"],
        )?;
        let review = Review::load(recorded.data.path(), recorded.review.key())?;
        let history = review.history()?;

        maintain(
            &review.dir,
            &review.archive,
            true,
            &mut SharedPacks::default(),
        )?;
        assert_eq!(packs(&review)?.len(), 1);
        assert_eq!(recorded.alone()?, history);
        Ok(())
    }

    /// A damaged index where the new pack's index goes, as an earlier compaction cut short
    /// could leave, is replaced by the one checked, so the archive alone still derives the
    /// history.
    #[test]
    fn a_damaged_file_where_the_new_pack_goes_is_replaced() -> eyre::Result<()> {
        let recorded = Recorded::new(3)?;
        let review = &recorded.review;
        let history = review.history()?;
        let roots = snapshots(review)?;
        let scratch = review.archive.scratch();
        let pack_dir = review.archive.objects().join("pack");

        review
            .archive
            .compact(&roots, &mut SharedPacks::default(), &mut |step| {
                if step != Step::Staged {
                    return Ok(());
                }
                for staged in store::entries(&scratch)? {
                    for file in store::entries(&staged.join("pack"))? {
                        if let Some(name) = file.file_name()
                            && file.extension().is_some_and(|extension| extension == "idx")
                        {
                            let damaged = pack_dir.join(name);
                            std::fs::write(&damaged, b"damaged")
                                .map_err(|source| Error::io("write", damaged, source))?;
                        }
                    }
                }
                Ok(())
            })?;
        assert_eq!(packs(review)?.len(), 1);
        assert_eq!(recorded.alone()?, history);
        Ok(())
    }

    /// An open while anything else has the review open, here a blob reader, removes nothing
    /// and compacts nothing; the next open that has the review to itself removes the pins of
    /// captures older versions showed, what captures, fetches and
    /// repacks cut short left, read-only copies older versions made and what a drop could not
    /// remove, and compacts the archive.
    #[test]
    fn only_an_open_that_has_the_review_to_itself_maintains_it() -> eyre::Result<()> {
        let recorded = Recorded::new(2)?;
        let review = &recorded.review;
        let history = review.history()?;
        let unrecorded = recorded.unrecorded()?;
        let head = history
            .revisions()
            .last()
            .map(|revision| revision.head.clone())
            .ok_or_else(|| eyre::eyre!("no revision"))?;
        review
            .archive
            .update_refs(&[("refs/live/over/capture/head".to_owned(), head)])?;
        let fetch = review.archive.scratch().join("fetch");
        std::fs::create_dir_all(fetch.join("objects"))?;
        let half = review.archive.objects().join("pack/.tmp-1-pack-half.pack");
        std::fs::write(&half, b"PACK")?;
        let sessions = review.archive.path().join("sessions");
        std::fs::create_dir_all(&sessions)?;
        std::fs::write(sessions.join("over.lock"), b"")?;
        let copy = review.dir.root().join("worktrees/tree");
        std::fs::create_dir_all(copy.join("src"))?;
        std::fs::write(copy.join("src/lib.rs"), "fn a() {}\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for path in [copy.join("src/lib.rs"), copy.join("src"), copy.clone()] {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o555))?;
            }
        }
        let left = review.dir.data_dir().join("dropped/left");
        std::fs::create_dir_all(&left)?;
        std::fs::remove_file(review.archive.path().join("compacted"))?;
        let before = packs(review)?;
        let left_behind = [
            fetch,
            half,
            sessions,
            review.dir.root().join("worktrees"),
            left,
        ];

        let reader = review.snapshots().blob_reader()?;
        let other = Review::load(recorded.data.path(), review.key())?;
        assert_eq!(packs(&other)?, before);
        assert!(holds(&other, &unrecorded)?);
        assert_eq!(other.archive.repo().refs_under("refs/live/")?.len(), 1);
        for path in &left_behind {
            assert!(path.exists(), "{} went", path.display());
        }
        drop((reader, other));

        let (_repo, _data, review) = recorded.reopened()?;
        assert_eq!(packs(&review)?.len(), 1);
        assert!(!holds(&review, &unrecorded)?);
        assert_eq!(review.archive.repo().refs_under("refs/live/")?, []);
        for path in &left_behind {
            assert!(!path.exists(), "{} stays", path.display());
        }
        assert_eq!(review.history()?, history);
        Ok(())
    }

    /// A review that is closed for good, its clone gone too, and another in the same data
    /// directory that cleans up.
    struct Left {
        #[expect(dead_code, reason = "the directory is removed once this is dropped")]
        data: TempDir,
        dir: ReviewDir,
        cleaner: Review,
        snapshots: Vec<ObjectId>,
        unrecorded: ObjectId,
    }

    impl Left {
        fn new() -> eyre::Result<Self> {
            let recorded = Recorded::new(3)?;
            let unrecorded = recorded.unrecorded()?;
            let snapshots = snapshots(&recorded.review)?;
            let other = testing::committed(&[("lib.rs", "fn other() {}\n")])?;
            let target = ReviewTarget::Range {
                base: "main".to_owned(),
                head: "main".to_owned(),
            };
            let cleaner =
                Review::open(recorded.data.path(), Repo::discover(other.path())?, target)?;
            // Nothing of a review that is open is touched.
            assert!(cleaner.clean_up_others(None).problems.is_empty());
            assert!(!recorded.review.dir.idle().exists());
            let Recorded { repo, data, review } = recorded;
            let dir = review.dir.clone();
            // ast-grep-ignore: no-explicit-drop
            drop(review);
            repo.close()?;
            Ok(Self {
                data,
                dir,
                cleaner,
                snapshots,
                unrecorded,
            })
        }

        /// Cleans up the closed review at the time `now`, with no other's packs to share.
        fn clean_up(&self, keep: Option<Duration>, now: u64) -> Result<Option<ReviewKey>, Error> {
            self.cleaner
                .clean_up(&self.dir, keep, now, &mut SharedPacks::default())
        }

        /// Whether the review's archive has `oid`, whole.
        fn has(&self, oid: &ObjectId) -> eyre::Result<bool> {
            let archive = self.cleaner.archive.sibling(&self.dir.archive())?;
            Ok(archive.verify(std::slice::from_ref(oid)).is_ok())
        }
    }

    /// A review nobody has open is compacted a day after a cleanup found it so, also once its
    /// clone is gone, and keeps every snapshot its log records.
    #[test]
    fn a_review_nobody_opens_again_is_compacted_after_a_day() -> eyre::Result<()> {
        let left = Left::new()?;
        let day = SETTLED.as_secs();
        for (now, kept) in [(1_000, true), (999 + day, true), (1_000 + day, false)] {
            left.clean_up(None, now)?;
            assert_eq!(left.has(&left.unrecorded)?, kept, "at {now}");
            for snapshot in &left.snapshots {
                assert!(left.has(snapshot)?, "{snapshot} at {now}");
            }
        }
        assert_eq!(packs_of(&left.dir)?.len(), 1);
        Ok(())
    }

    /// A review whose log was lost, or restored from before its last revisions, keeps every
    /// snapshot that is pinned.
    #[test]
    fn a_review_with_an_older_log_or_none_keeps_what_is_pinned() -> eyre::Result<()> {
        for lost in [false, true] {
            let left = Left::new()?;
            left.clean_up(None, 0)?;
            let log = std::fs::read_to_string(left.dir.events())?;
            let first = log.find('\n').map_or(0, |end| end + 1);
            if lost {
                std::fs::remove_file(left.dir.events())?;
            } else {
                std::fs::write(left.dir.events(), log.get(..first).unwrap_or_default())?;
            }
            left.clean_up(None, SETTLED.as_secs())?;
            assert!(!left.has(&left.unrecorded)?);
            for snapshot in &left.snapshots {
                assert!(left.has(snapshot)?, "{snapshot}");
            }
        }
        Ok(())
    }

    /// An archive whose only pack holds nothing a review recorded, as earlier versions left one
    /// nobody marked, is emptied.
    #[test]
    fn an_archive_that_nothing_needs_is_emptied() -> eyre::Result<()> {
        let left = Left::new()?;
        let archive = left.cleaner.archive.sibling(&left.dir.archive())?;
        left.clean_up(None, 0)?;
        left.clean_up(None, SETTLED.as_secs())?;
        assert_eq!(packs_of(&left.dir)?.len(), 1);

        let pins = archive.repo().refs_under("refs/snap/")?.into_iter();
        archive.delete_refs(&pins.map(|pin| pin.name).collect::<Vec<_>>())?;
        std::fs::remove_file(left.dir.events())?;
        std::fs::write(archive.path().join("compacted"), b"")?;
        left.clean_up(None, SETTLED.as_secs())?;
        assert_eq!(packs_of(&left.dir)?.len(), 0);
        Ok(())
    }

    /// A cleanup leaves the review it runs for alone.
    #[test]
    fn a_cleanup_leaves_its_own_review_alone() -> eyre::Result<()> {
        let recorded = Recorded::new(1)?;
        let review = &recorded.review;
        let cleaned = review.clean_up_others(Some(Duration::ZERO));
        assert!(cleaned.expired.is_empty() && cleaned.problems.is_empty());
        assert!(!review.dir.idle().exists());
        Ok(())
    }

    /// A review expires once nobody had it open for as long as reviews are kept, counted from
    /// when it was found closed, anew after every open, even one that only read it, or from its last
    /// mark when that is later, as with a clock that was behind; without a limit none does.
    #[test]
    fn a_review_expires_once_nobody_opened_it_for_as_long_as_reviews_are_kept() -> eyre::Result<()>
    {
        let left = Left::new()?;
        let keep = Duration::from_hours(24 * 60);
        let clean = |keep: Option<Duration>, now: u64| left.clean_up(keep, now);
        let marked = modified(&left.dir.events())?;
        assert!(marked > keep.as_secs());

        // Found closed while the clock was at its epoch.
        assert_eq!(clean(Some(keep), 0)?, None);
        assert_eq!(clean(None, marked + 10 * keep.as_secs())?, None);
        assert_eq!(clean(Some(keep), marked + keep.as_secs() - 1)?, None);

        // An open of any version takes this lock, here on the day before the review expires.
        let shown = marked + keep.as_secs() - 1_000;
        drop(LockGuard::acquire(&left.dir.lock())?);
        assert_eq!(clean(Some(keep), shown)?, None);
        assert_eq!(clean(Some(keep), shown + keep.as_secs() - 1)?, None);

        let key = store::read_json::<ReviewMeta>(&left.dir.meta())?.map(|meta| meta.key);
        assert!(key.is_some());
        assert_eq!(clean(Some(keep), shown + keep.as_secs())?, key);
        assert!(!left.dir.root().exists());
        assert_eq!(clean(Some(keep), shown + 2 * keep.as_secs())?, None);
        assert!(!left.dir.root().exists(), "a cleanup made it anew");
        Ok(())
    }

    /// A copy of a review that someone put beside it never expires.
    #[test]
    fn a_copy_of_a_review_is_left_alone() -> eyre::Result<()> {
        let left = Left::new()?;
        let copy = left.dir.data_dir().join("reviews/copy");
        std::fs::create_dir(&copy)?;
        std::fs::copy(left.dir.meta(), copy.join("review.json"))?;
        std::fs::write(copy.join("idle.json"), "0")?;
        let dir = ReviewDir::listed(left.dir.data_dir(), copy.clone());
        let expired = left.cleaner.clean_up(
            &dir,
            Some(Duration::ZERO),
            u64::MAX,
            &mut SharedPacks::default(),
        )?;
        assert_eq!(expired, None);
        assert!(copy.exists());
        Ok(())
    }

    /// Asking what git ignores and which tree is on disk adds nothing to the archive.
    #[test]
    fn probes_add_nothing_to_the_archive() -> eyre::Result<()> {
        let repo = testing::committed(&[("a.rs", "fn a() {}\n")])?;
        let data = tempfile::tempdir()?;
        let review = Review::open_checkout(data.path(), Repo::discover(repo.path())?)?;
        std::fs::write(repo.path().join("a.rs"), "fn a() { edited(); }\n")?;
        std::fs::write(repo.path().join("b.rs"), "fn b() {}\n")?;
        let objects = review.archive.objects();
        let before = files(&objects)?;
        review.tree_on_disk()?;
        review.ignore_rules().read()?.ignored(["b.rs"])?;
        assert_eq!(files(&objects)?, before);
        Ok(())
    }

    /// Maintenance follows no symbolic link out of the data directory: a `dropped/` that leads
    /// elsewhere keeps what is there, and a compaction due with `scratch/`, where it would
    /// write its pack, leading elsewhere does not run.
    #[cfg(unix)]
    #[test]
    fn maintenance_follows_no_link_out_of_the_data_directory() -> eyre::Result<()> {
        let recorded = Recorded::new(1)?;
        let outside = tempfile::tempdir()?;
        std::fs::write(outside.path().join("kept"), "kept")?;
        std::os::unix::fs::symlink(outside.path(), recorded.data.path().join("dropped"))?;
        let scratch = tempfile::tempdir()?;
        std::os::unix::fs::symlink(scratch.path(), recorded.review.archive.scratch())?;
        std::fs::remove_file(recorded.review.archive.path().join("compacted"))?;

        let (_repo, _data, review) = recorded.reopened()?;
        assert!(outside.path().join("kept").exists());
        assert!(!review.archive.path().join("compacted").exists());
        assert_eq!(files(scratch.path())?, []);
        Ok(())
    }

    /// A drop follows no symbolic link out of the data directory: with `reviews/` a link to
    /// elsewhere, it is refused and moves nothing.
    #[cfg(unix)]
    #[test]
    fn a_drop_follows_no_link_out_of_the_data_directory() -> eyre::Result<()> {
        let Recorded { repo, data, review } = Recorded::new(1)?;
        let key = review.key().clone();
        let root = review.dir.root().to_path_buf();
        // A review still open would refuse the drop for being in use.
        // ast-grep-ignore: no-explicit-drop
        drop(review);
        let outside = tempfile::tempdir()?;
        std::fs::rename(data.path().join("reviews"), outside.path().join("reviews"))?;
        std::os::unix::fs::symlink(outside.path().join("reviews"), data.path().join("reviews"))?;
        let before = files(outside.path())?;

        assert!(Review::remove(data.path(), &key).is_err());
        assert!(root.exists());
        assert_eq!(files(outside.path())?, before);
        repo.close()?;
        Ok(())
    }

    /// An archive that was never compacted, as one a move from an earlier version filled with
    /// a few packs without deltas, is compacted on its next open that has it to itself.
    #[test]
    fn an_archive_never_compacted_is_on_its_next_open() -> eyre::Result<()> {
        let recorded = Recorded::new(3)?;
        let marker = recorded.review.archive.path().join("compacted");
        std::fs::remove_file(&marker)?;
        assert!(packs(&recorded.review)?.len() > 1);

        let (_repo, _data, review) = recorded.reopened()?;
        assert_eq!(packs(&review)?.len(), 1);
        assert!(marker.exists());
        Ok(())
    }

    /// Over the limit, a refresh with a new revision and a walkthrough are refused, leaving the
    /// log as it was, while every recorded revision stays readable and takes marks and notes,
    /// and recording what is recorded already adds nothing to refuse.
    #[test]
    fn an_addition_over_the_limit_is_refused() -> eyre::Result<()> {
        let recorded = Recorded::new(1)?;
        let full = recorded.review.clone().with_limit(0);
        let log = std::fs::read(full.dir.events())?;
        std::fs::write(recorded.repo.path().join("lib.rs"), library(2)?)?;
        git(
            recorded.repo.path(),
            &["commit", "--quiet", "--no-verify", "-am", "edit"],
        )?;
        assert!(matches!(full.refresh(), Err(Error::StorageFull { .. })));
        let history = full.history()?;
        let tour = serde_json::json!({
            "version": 1,
            "review": full.key().clone(),
            "revision": 1,
            "title": "Tour",
            "steps": [{"title": "All", "why": "because", "units": []}],
        });
        assert!(matches!(
            full.import_walkthrough(&history, &tour.to_string()),
            Err(Error::StorageFull { .. })
        ));
        assert_eq!(std::fs::read(full.dir.events())?, log);

        git(
            recorded.repo.path(),
            &["reset", "--quiet", "--hard", "HEAD~1"],
        )?;
        assert!(!full.refresh()?.created);
        let view = history.current_view()?;
        full.mark(&view, &view.unit_ids(), MarkVerdict::Flagged)?;
        full.note(&view, view.unit_ids()[0], "still noted")?;
        let history = full.history()?;
        assert_eq!(
            Review::load(recorded.data.path(), full.key())?.history()?,
            history
        );
        Ok(())
    }

    /// Over the limit, a capture is refused, and so is a mark that would record the capture
    /// on screen, recording nothing, while the capture keeps showing as it did; a mark on a
    /// capture another window recorded meanwhile goes through.
    #[test]
    fn a_refused_live_update_keeps_the_last_view() -> eyre::Result<()> {
        let repo = testing::committed(&[("a.rs", "fn a() {}\n")])?;
        std::fs::write(repo.path().join("a.rs"), "fn a() { edited(); }\n")?;
        let data = tempfile::tempdir()?;
        let review = Review::open_checkout(data.path(), Repo::discover(repo.path())?)?;
        let capture = |review: &Review| match review.live_history(&[])? {
            Capture::Captured(captured) => Ok(captured.history),
            _ => eyre::bail!("nothing was captured"),
        };
        let shown = capture(&review)?;
        let view = shown.current_view()?;
        assert!(view.is_provisional());

        let full = review.clone().with_limit(0);
        assert!(matches!(
            full.live_history(&[]),
            Err(Error::StorageFull { .. })
        ));
        assert!(matches!(
            full.mark(&view, &view.unit_ids(), MarkVerdict::Accepted),
            Err(Error::StorageFull { .. })
        ));
        // Nothing but the alignment the review recorded when it was opened.
        let log = std::fs::read_to_string(review.dir.events()).unwrap_or_default();
        assert!(
            log.lines()
                .all(|record| record.contains(r#""event":"aligned""#))
        );
        assert_eq!(capture(&review)?, shown);

        // Another window records the capture; this one's mark then records nothing.
        let other = Review::open_checkout(data.path(), Repo::discover(repo.path())?)?;
        other.mark(&view, &view.unit_ids()[..1], MarkVerdict::Seen)?;
        full.mark(&view, &view.unit_ids(), MarkVerdict::Accepted)?;
        Ok(())
    }

    /// A review is dropped by its key once nothing has it open, an ignore query or a blob
    /// reader that outlived it included, and opening its target then makes a new one;
    /// a symbolic link in it is removed, never followed.
    #[test]
    fn a_review_is_dropped_once_nothing_has_it_open() -> eyre::Result<()> {
        let recorded = Recorded::new(1)?;
        let data = recorded.data.path().to_path_buf();
        let key = recorded.review.key().clone();
        let root = recorded.review.dir.root().to_path_buf();
        let outside = tempfile::tempdir()?;
        std::fs::write(outside.path().join("kept"), "kept")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), root.join("link"))?;
        let in_use = || matches!(Review::remove(&data, &key), Err(Error::ReviewInUse(_)));

        let rules = recorded.review.ignore_rules();
        let reader = recorded.review.snapshots().blob_reader()?;
        // Each holder in turn lets go of the review.
        assert!(in_use());
        drop(recorded.review);
        assert!(in_use());
        // ast-grep-ignore: no-explicit-drop
        drop(rules);
        assert!(in_use());
        // ast-grep-ignore: no-explicit-drop
        drop(reader);
        Review::remove(&data, &key)?;
        assert!(!root.exists());
        assert!(outside.path().join("kept").exists());
        assert_eq!(
            store::entries(&data.join("dropped"))?,
            Vec::<PathBuf>::new()
        );
        assert!(matches!(
            Review::load(&data, &key),
            Err(Error::UnknownReview(_))
        ));
        assert!(matches!(
            Review::remove(&data, &key),
            Err(Error::UnknownReview(_))
        ));
        let target = ReviewTarget::Range {
            base: "main".to_owned(),
            head: "feature".to_owned(),
        };
        let fresh = Review::open(&data, Repo::discover(recorded.repo.path())?, target)?;
        assert_eq!(fresh.history()?.revisions().len(), 0);
        Ok(())
    }

    /// Opens that wait on a drop under way find the review gone once it ends: loading it by its
    /// key fails, unless the open beside it made the review anew first, which it then loads, and
    /// opening its target makes a new one, which a drop that started before it was made finds
    /// in use rather than removing it.
    #[test]
    fn an_open_racing_a_drop_finds_the_review_gone() -> eyre::Result<()> {
        let recorded = Recorded::new(1)?;
        let data = recorded.data.path().to_path_buf();
        let key = recorded.review.key().clone();
        let dir = recorded.review.dir.clone();
        let repo = Repo::discover(recorded.repo.path())?;
        drop(recorded.review);
        let target = ReviewTarget::Range {
            base: "main".to_owned(),
            head: "feature".to_owned(),
        };

        // A drop that holds the lease and has not moved the review aside yet.
        let lease = Lease::open(&dir)?.ok_or_else(|| eyre::eyre!("no review"))?;
        assert!(lease.try_exclusive()?);
        let (loaded, opened) = std::thread::scope(|scope| {
            let loading = scope.spawn(|| {
                Review::load(&data, &key).and_then(|review| Ok(review.history()?.revisions().len()))
            });
            let opening = scope.spawn(|| Review::open(&data, repo.clone(), target.clone()));
            std::thread::sleep(std::time::Duration::from_millis(300));
            std::fs::create_dir_all(data.join("dropped"))?;
            std::fs::rename(dir.root(), data.join("dropped/aside"))?;
            store::remove_read_only(&data.join("dropped/aside"))?;
            // The drop finishes and lets the open and the load go on.
            // ast-grep-ignore: no-explicit-drop
            drop(lease);
            eyre::Ok((loading.join(), opening.join()))
        })?;
        assert!(matches!(loaded, Ok(Err(Error::UnknownReview(_)) | Ok(0))));
        let Ok(Ok(fresh)) = opened else {
            eyre::bail!("the open failed");
        };
        assert_eq!(fresh.history()?.revisions().len(), 0);
        assert!(matches!(
            Review::remove(&data, &key),
            Err(Error::ReviewInUse(_))
        ));
        assert!(dir.meta().exists());
        Ok(())
    }

    /// A drop between an open letting go of the lease it maintained the review under and
    /// taking it shared is caught as the open starts over: loading by the key fails, and with a
    /// review made anew meanwhile, loading opens that one, as it is.
    #[test]
    fn a_drop_while_an_open_hands_over_its_lease_is_caught() -> eyre::Result<()> {
        let Recorded { repo, data, review } = Recorded::new(1)?;
        let key = review.key().clone();
        // A review still open would refuse the drop for being in use.
        // ast-grep-ignore: no-explicit-drop
        drop(review);
        let drop_it = || Review::remove(data.path(), &key).expect("the drop runs");

        let loaded = Review::load_with(data.path(), &key, &mut || drop_it());
        assert!(matches!(loaded, Err(Error::UnknownReview(_))));

        let target = ReviewTarget::Range {
            base: "main".to_owned(),
            head: "feature".to_owned(),
        };
        let open = || Review::open(data.path(), Repo::discover(repo.path())?, target.clone());
        drop(open()?);
        let mut made = None;
        let loaded = Review::load_with(data.path(), &key, &mut || {
            drop_it();
            made = Some(open().expect("the review is made anew"));
        })?;
        assert_eq!(loaded.history()?.revisions().len(), 0);
        assert!(loaded.refresh()?.created);
        let made = made.ok_or_else(|| eyre::eyre!("nothing was made"))?;
        assert_eq!(made.history()?, loaded.history()?);
        Ok(())
    }

    /// A symbolic link to a review's directory takes that review's lease.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_review_shares_its_lease() -> eyre::Result<()> {
        let data = tempfile::tempdir()?;
        let original = data.path().join("reviews/original");
        let alias = data.path().join("reviews/alias");
        store::create_dir(&original)?;
        std::os::unix::fs::symlink(&original, &alias)?;
        let lease = |root: &Path| {
            Lease::open(&ReviewDir::listed(data.path(), root.to_path_buf()))?
                .ok_or_else(|| eyre::eyre!("no directory"))
        };
        let held = lease(&original)?;
        assert!(held.try_exclusive()?);
        assert!(!lease(&alias)?.try_exclusive()?);
        Ok(())
    }

    /// Two spellings of a review's directory that differ in case take one lease, whether the
    /// filesystem takes them for one directory or two.
    #[test]
    fn spellings_that_differ_in_case_share_a_lease() -> eyre::Result<()> {
        let data = tempfile::tempdir()?;
        let lower = data.path().join("reviews/review");
        let upper = data.path().join("reviews/REVIEW");
        store::create_dir(&lower)?;
        store::create_dir(&upper)?;
        let lease = |root: &Path| {
            Lease::open(&ReviewDir::listed(data.path(), root.to_path_buf()))?
                .ok_or_else(|| eyre::eyre!("no directory"))
        };
        let held = lease(&lower)?;
        assert!(held.try_exclusive()?);
        assert!(!lease(&upper)?.try_exclusive()?);
        Ok(())
    }

    /// Reviews that share packs, which they do on Unix alone.
    #[cfg(unix)]
    mod sharing {
        use std::collections::BTreeMap;
        use std::os::unix::fs::MetadataExt as _;

        use super::*;

        /// A closed review in `data` of a clone of its own, whose files are one of `text`, large enough
        /// to share, and a small one that `edit` changes.
        fn closed(data: &Path, text: &str, edit: &str) -> eyre::Result<ReviewDir> {
            let text = text.repeat((20 << 20) / text.len());
            let repo =
                testing::committed(&[("data.txt", text.as_str()), ("lib.rs", "fn a() {}\n")])?;
            git(repo.path(), &["checkout", "--quiet", "-b", "feature"])?;
            std::fs::write(repo.path().join("lib.rs"), edit)?;
            git(
                repo.path(),
                &["commit", "--quiet", "--no-verify", "-am", "edit"],
            )?;
            let target = ReviewTarget::Range {
                base: "main".to_owned(),
                head: "feature".to_owned(),
            };
            let review = Review::open(data, Repo::discover(repo.path())?, target)?;
            review.refresh()?;
            Ok(review.dir.clone())
        }

        /// Cleans up the reviews in `dirs` twice, as they are found closed and a day after.
        fn settle(cleaner: &Review, dirs: &[&ReviewDir]) -> eyre::Result<()> {
            for now in [0, SETTLED.as_secs()] {
                let archives = dirs.iter().map(|dir| dir.archive());
                let mut shared = SharedPacks::of(cleaner.dir.data_dir(), archives);
                for dir in dirs {
                    cleaner.clean_up(dir, None, now, &mut shared)?;
                }
            }
            Ok(())
        }

        /// Whether the archive of the review in `dir` holds every snapshot the log records, whole and
        /// with the content its IDs say.
        fn whole(cleaner: &Review, dir: &ReviewDir) -> eyre::Result<bool> {
            let archive = cleaner.archive.sibling(&dir.archive())?;
            let snapshots = recorded(dir)?;
            assert_ne!(snapshots, []);
            Ok(archive.verify(&snapshots).is_ok() && archive.sound())
        }

        /// The files of the packs of the review in `dir`, each with the number that names it on disk.
        fn pack_files(dir: &ReviewDir) -> eyre::Result<BTreeMap<String, (u64, u64)>> {
            let files = store::entries(&dir.archive().join("objects/pack"))?;
            let files = files.iter().map(|file| {
                let name = file.file_name().and_then(|name| name.to_str());
                let name = name.ok_or_else(|| eyre::eyre!("a name"))?;
                let file = std::fs::metadata(file)?;
                Ok((name.to_owned(), (file.dev(), file.ino())))
            });
            files.collect()
        }

        /// The names of the pack files, with their indexes, that the reviews in `one` and `two` share.
        fn shared_files(one: &ReviewDir, two: &ReviewDir) -> eyre::Result<Vec<String>> {
            let (one, two) = (pack_files(one)?, pack_files(two)?);
            let shared = one
                .into_iter()
                .filter(|(name, id)| two.get(name) == Some(id));
            Ok(shared.map(|(name, _)| name).collect())
        }

        /// Changes some bytes in the middle of `file`.
        fn damage(file: &Path) -> eyre::Result<()> {
            let mut bytes = std::fs::read(file)?;
            let middle = bytes.len() / 2;
            for byte in bytes.iter_mut().skip(middle).take(4) {
                *byte = !*byte;
            }
            // Another file, as a link to this one keeps its content.
            store::remove_read_only(file)?;
            std::fs::write(file, bytes)?;
            Ok(())
        }

        const TEXT: &str = "the same line\n";

        /// Reviews of separate clones with the same files share one pack of those and its index, which
        /// count once; a second cleanup leaves every file alone, and each review keeps all it recorded
        /// when the other goes.
        #[test]
        fn reviews_share_the_files_they_have_in_common() -> eyre::Result<()> {
            let left = Left::new()?;
            let data = left.dir.data_dir();
            let one = closed(data, TEXT, "fn one() {}\n")?;
            let two = closed(data, TEXT, "fn two() {}\n")?;
            let other = closed(data, "another line\n", "fn one() {}\n")?;
            let dirs = [&one, &two, &other];
            let apart = retained(data)?;
            settle(&left.cleaner, &dirs)?;

            let shared = shared_files(&one, &two)?;
            let [index, pack] = shared.as_slice() else {
                eyre::bail!("they share {shared:?}");
            };
            assert_eq!(Path::new(index).with_extension("pack"), Path::new(pack));
            assert_eq!(shared_files(&one, &other)?, Vec::<String>::new());
            assert!(retained(data)? < apart);
            let archive = one.archive().join("objects/pack");
            let file = std::fs::metadata(archive.join(pack))?;
            let twice = [&one, &two].map(|dir| dir.archive().join("objects/pack").join(pack));
            let mut met = HashSet::new();
            let counted = twice.map(|name| bytes_under(&name, &HashSet::new(), &mut met));
            let [first, again] = counted;
            assert_eq!([first?, again?], [file.len(), 0]);
            for dir in dirs {
                let left = std::fs::read_to_string(dir.archive().join("compacted"))?;
                let mut packs = pack_files(dir)?.into_keys().collect::<Vec<_>>();
                packs.retain(|name| Path::new(name).extension() == Some("pack".as_ref()));
                assert_eq!(left.lines().collect::<Vec<_>>(), packs, "named in order");
            }

            let before = [pack_files(&one)?, pack_files(&two)?, pack_files(&other)?];
            settle(&left.cleaner, &dirs)?;
            assert_eq!(
                [pack_files(&one)?, pack_files(&two)?, pack_files(&other)?],
                before
            );

            discard(&one)?;
            for dir in [&two, &other] {
                assert!(whole(&left.cleaner, dir)?);
            }
            Ok(())
        }

        /// A damaged pack is passed over, whether another review has it, which then shares nothing, or
        /// the review itself has it or its index, which the sound one then replaces; and so is a pack
        /// that is a symbolic link.
        #[test]
        fn only_a_sound_pack_is_taken_over() -> eyre::Result<()> {
            let left = Left::new()?;
            let data = left.dir.data_dir();
            let one = closed(data, TEXT, "fn one() {}\n")?;
            let two = closed(data, TEXT, "fn two() {}\n")?;
            settle(&left.cleaner, &[&one])?;
            settle(&left.cleaner, &[&one, &two])?;
            let shared = shared_files(&one, &two)?;
            assert_eq!(shared.len(), 2, "sound, it is shared");
            let common = |dir: &ReviewDir, extension: &str| {
                let name = shared.iter().find(|name| name.ends_with(extension));
                let name = name.map(String::as_str).unwrap_or_default();
                dir.archive().join("objects/pack").join(name)
            };

            // The review's own is damaged; it is due for its lost marker.
            damage(&common(&two, ".pack"))?;
            std::fs::remove_file(two.archive().join("compacted"))?;
            settle(&left.cleaner, &[&one, &two])?;
            assert!(whole(&left.cleaner, &two)?);
            assert_eq!(shared_files(&one, &two)?, shared);

            // Only a damaged index of that name is left.
            let index = closed(data, TEXT, "fn index() {}\n")?;
            std::fs::copy(common(&one, ".idx"), common(&index, ".idx"))?;
            damage(&common(&index, ".idx"))?;
            settle(&left.cleaner, &[&one, &index])?;
            assert!(whole(&left.cleaner, &index)?);
            assert_eq!(shared_files(&one, &index)?, shared);

            // Another's packs are elsewhere, where they stay as they are.
            let packs = one.archive().join("objects/pack");
            let elsewhere = tempfile::tempdir()?;
            let elsewhere = elsewhere.path().join("pack");
            let copied = std::process::Command::new("cp")
                .arg("-a")
                .args([&packs, &elsewhere])
                .status()?;
            assert!(copied.success());
            let aside = one.archive().join("aside");
            std::fs::rename(&packs, &aside)?;
            std::os::unix::fs::symlink(&elsewhere, &packs)?;
            let away = closed(data, TEXT, "fn away() {}\n")?;
            for now in [0, SETTLED.as_secs()] {
                let mut shared_packs = SharedPacks::of(data, [one.archive()]);
                left.cleaner.clean_up(&away, None, now, &mut shared_packs)?;
            }
            assert_eq!(shared_files(&one, &away)?, Vec::<String>::new());
            assert!(whole(&left.cleaner, &away)?);
            std::fs::remove_file(&packs)?;
            std::fs::rename(&aside, &packs)?;

            // Another's is a symbolic link, and then damaged.
            let moved = data.join("moved");
            let pack = common(&one, ".pack");
            std::fs::rename(&pack, &moved)?;
            std::os::unix::fs::symlink(&moved, &pack)?;
            let three = closed(data, TEXT, "fn three() {}\n")?;
            settle(&left.cleaner, &[&one, &three])?;
            assert_eq!(shared_files(&one, &three)?, Vec::<String>::new());
            assert!(whole(&left.cleaner, &three)?);
            std::fs::remove_file(&pack)?;
            std::fs::rename(&moved, &pack)?;
            damage(&pack)?;
            let four = closed(data, TEXT, "fn four() {}\n")?;
            settle(&left.cleaner, &[&one, &four])?;
            assert_eq!(shared_files(&one, &four)?, Vec::<String>::new());
            assert!(whole(&left.cleaner, &four)?);
            Ok(())
        }

        /// A compaction that takes over another review's pack and is cut short at a step leaves both
        /// reviews whole, and the next one finishes it.
        #[test]
        fn a_compaction_cut_short_while_sharing_loses_nothing() -> eyre::Result<()> {
            let left = Left::new()?;
            let data = left.dir.data_dir();
            let one = closed(data, TEXT, "fn one() {}\n")?;
            settle(&left.cleaner, &[&one])?;
            for cut in Step::iter() {
                let two = closed(data, TEXT, &format!("fn at() {{ \"{cut:?}\" }}\n"))?;
                let archive = left.cleaner.archive.sibling(&two.archive())?;
                let mut shared = SharedPacks::of(data, [one.archive()]);
                let ended = archive.compact(&recorded(&two)?, &mut shared, &mut |step| {
                    if step == cut {
                        Err(Error::Raced("compaction"))
                    } else {
                        Ok(())
                    }
                });
                assert!(ended.is_err(), "{cut:?}");
                assert!(whole(&left.cleaner, &two)?, "{cut:?}");
                settle(&left.cleaner, &[&one, &two])?;
                assert_eq!(shared_files(&one, &two)?.len(), 2, "{cut:?}");
                for dir in [&one, &two] {
                    assert!(whole(&left.cleaner, dir)?, "{cut:?}");
                }
            }
            Ok(())
        }
    }
}
