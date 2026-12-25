//! The review snapshot on screen and the marks waiting for the engine.
//!
//! A snapshot pins one revision of one history; everything shown is derived from it and from
//! caches keyed by blob identity, so replacing the history can never pair new changes with old
//! file text. A mark captures its exact units and the revision they were shown in when the
//! reviewer acts, so a later revision can never widen it.

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;
use std::sync::Arc;

use review_core::{
    Counts, FileStatus, History, MarkVerdict, ObjectId, Review, ReviewPolicy, RevisionNumber,
    RevisionView, ShownRun, Standing, Subject, UnitId, Verdict,
};

use review_core::tree::{NodeKind, TreeNode};

use crate::rows::Badge;

/// One revision of a review's history, as shown.
#[derive(Clone)]
pub struct Snapshot {
    /// The history, as last read from the store.
    pub history: Arc<History>,
    /// The revision shown; switching to a newer one is the reviewer's decision.
    pub revision: RevisionNumber,
    /// Which units still need the reviewer in every view of it.
    ///
    /// The engine decides by it, and `cr` reads the same `[review]` settings from the
    /// configuration file, so the window and `cr` agree.
    pub policy: ReviewPolicy,
}

impl Snapshot {
    /// The shown revision's view, deciding under [`Self::policy`].
    #[must_use]
    pub fn view(&self) -> Option<RevisionView<'_>> {
        self.history.view_under(self.revision, self.policy).ok()
    }

    /// The newest revision in the history, when it is newer than the one shown.
    #[must_use]
    pub fn newer(&self) -> Option<RevisionNumber> {
        self.history
            .current()
            .filter(|&newest| newest > self.revision)
    }
}

/// A mark the reviewer asked for: what it marks, the revision that was shown in, and the
/// history that showed it.
#[derive(Clone)]
pub struct MarkJob {
    /// What it marks, resolved when the reviewer acted.
    pub mark: Mark,
    /// The revision the units were shown in.
    pub revision: RevisionNumber,
    /// The history the units were resolved in, which the engine checks the mark against.
    pub history: Arc<History>,
}

/// What a [`MarkJob`] records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mark {
    /// `verdict` on each of `units`.
    Units {
        /// The units.
        units: Vec<UnitId>,
        /// The verdict.
        verdict: MarkVerdict,
    },
    /// The approval of one change of a unit that shows what changed since it was reviewed, as
    /// the job's history shows it.
    Run(ShownRun),
    /// No mark, but the revision itself, for the copied ID of this unit of it to name.
    Copied(UnitId),
    /// The approval of every unit the checkout's commits hold in the capture the job's
    /// revision is; see [`Review::approve_committed`].
    Committed {
        /// What the capture was taken of.
        subject: Box<Subject>,
        /// The paths the capture kept at their staged version.
        filtered: Arc<[String]>,
    },
}

impl MarkJob {
    /// Records the job with `review`, against the view it was resolved in; for
    /// [`Mark::Committed`], returns how many units it found committed and not marked yet.
    ///
    /// # Errors
    ///
    /// Returns the engine's refusal, such as for a revision no longer current or, for a
    /// change, one the review no longer shows.
    pub fn save(&self, review: &Review) -> Result<Option<usize>, review_core::Error> {
        let view = self.history.view(self.revision)?;
        match &self.mark {
            Mark::Units { units, verdict } => review.mark(&view, units, *verdict).map(|()| None),
            Mark::Run(run) => review.approve_run(&view, run).map(|()| None),
            Mark::Copied(_) => review.record_shown(&view).map(|()| None),
            Mark::Committed { subject, filtered } => Ok(Some(
                review.approve_committed(&view, subject, filtered)?.len(),
            )),
        }
    }
}

/// One version of a file: its blob under its path, which together decide its syntax, since the
/// same blob may be a script under one name and Markdown under another.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SideKey {
    /// The blob.
    pub oid: ObjectId,
    /// Its repository-relative path in that version.
    pub path: String,
}

/// The highlights of one blob as one syntax.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SyntaxKey {
    /// The blob.
    pub oid: ObjectId,
    /// The syntax its text and path resolved to.
    pub resolved: crate::syntax::Resolved,
}

/// Blobs whose text is being read: each is claimed once while its read runs, and is free again
/// once it finishes, so a blob that comes back after its text was pruned is read again.
#[derive(Debug, Default)]
pub struct Outstanding(HashSet<ObjectId>);

impl Outstanding {
    /// Claims `oid`'s text for a new read; `false` when that read is already running.
    pub fn claim(&mut self, oid: &ObjectId) -> bool {
        self.0.insert(oid.clone())
    }

    /// Frees the claims of finished reads, whatever their outcome.
    pub fn finish(&mut self, claims: &[ObjectId]) {
        for claim in claims {
            self.0.remove(claim);
        }
    }

    /// The blobs whose text is being read.
    pub fn claims(&self) -> impl Iterator<Item = &ObjectId> {
        self.0.iter()
    }
}

/// The files a folder node shows below it: the file nodes after it, deeper than it, up to the
/// next node at its depth or above. A folder acts on exactly these, the files its counts sum,
/// never on a file that only shares the folder's name, such as a deleted `foo` beside `foo/`.
#[must_use]
pub fn folder_files(tree: &[TreeNode], folder: usize) -> Vec<&str> {
    let Some(depth) = tree.get(folder).map(|node| node.depth) else {
        return Vec::new();
    };
    tree.iter()
        .skip(folder + 1)
        .take_while(|node| node.depth > depth)
        .filter(|node| node.kind == NodeKind::File)
        .map(|node| node.path.as_str())
        .collect()
}

/// Whether a file at `path` matches the tree's filter `needle`, the query in ASCII lowercase:
/// its path contains it, ignoring ASCII case.
#[must_use]
pub fn matches_filter(path: &str, needle: &str) -> bool {
    path.to_ascii_lowercase().contains(needle)
}

/// The nodes of `tree` that the tree's filters keep, as indices: the files `keep` keeps and
/// the folders that hold them.
/// It applies no folds.
#[must_use]
pub fn filtered(tree: &[TreeNode], mut keep: impl FnMut(&TreeNode) -> bool) -> Vec<usize> {
    let mut kept = Vec::new();
    // Walking backwards, the first node shallower than the last kept one is its folder.
    let mut wanted_above = 0;
    for (index, node) in tree.iter().enumerate().rev() {
        let keep = if node.kind == NodeKind::File {
            keep(node)
        } else {
            node.depth < wanted_above
        };
        if keep {
            kept.push(index);
            wanted_above = node.depth;
        }
    }
    kept.reverse();
    kept
}

/// Where in `visible` (indices into `tree`) the node `path` of `kind` is, or, when a fold
/// hides it, the innermost visible folder that holds it. Only a node of the same kind counts as
/// the node itself, and only a folder as its holder.
#[must_use]
pub fn cursor_position(
    tree: &[TreeNode],
    visible: &[usize],
    path: &str,
    kind: NodeKind,
) -> Option<usize> {
    let node = |position: usize| visible.get(position).and_then(|&index| tree.get(index));
    // A folder is itself also as one of the folders of a chain.
    let is_it = |node: &TreeNode| {
        node.kind == kind
            && (node.path == path
                || (kind == NodeKind::Directory && node.directories().any(|folder| folder == path)))
    };
    (0..visible.len())
        .find(|&position| node(position).is_some_and(is_it))
        .or_else(|| {
            (0..visible.len()).rev().find(|&position| {
                node(position).is_some_and(|node| {
                    node.kind == NodeKind::Directory
                        && node.path != path
                        && review_core::tree::is_under(path, &node.path)
                })
            })
        })
}

/// Where in `visible` (indices into `tree`) the file nearest the node `path` of `kind` is, in
/// tree order, the following one on a tie: where the cursor goes when a filter hides its node.
/// `None` when the tree has no such node or `visible` no file.
#[must_use]
pub fn nearest_file(
    tree: &[TreeNode],
    visible: &[usize],
    path: &str,
    kind: NodeKind,
) -> Option<usize> {
    let at = tree
        .iter()
        .position(|node| node.kind == kind && node.path == path)?;
    visible
        .iter()
        .enumerate()
        .filter(|&(_, &index)| {
            tree.get(index)
                .is_some_and(|node| node.kind == NodeKind::File)
        })
        .min_by_key(|&(_, &index)| (index.abs_diff(at), index < at))
        .map(|(position, _)| position)
}

/// Whether `path` is a file of `tree`; a selection survives a new revision only as the same
/// file, never as a folder that took its name.
#[must_use]
pub fn is_file(tree: &[TreeNode], path: &str) -> bool {
    tree.iter()
        .any(|node| node.kind == NodeKind::File && node.path == path)
}

/// Where a unit stands once a pending verdict is recorded: a mark always decides, so an
/// `unseen` one leaves it open even when it would be approved automatically.
#[must_use]
pub fn pending_standing(verdict: MarkVerdict) -> Standing {
    match verdict {
        MarkVerdict::Seen => Standing::Reviewed(Verdict::Seen),
        MarkVerdict::Accepted => Standing::Reviewed(Verdict::Accepted),
        MarkVerdict::Flagged => Standing::Reviewed(Verdict::Flagged),
        MarkVerdict::Unseen => Standing::Open,
    }
}

/// The badges of `units`, with the latest pending verdict of each in place of where the engine
/// says it stands.
#[must_use]
pub fn badges<S: BuildHasher>(
    view: &RevisionView<'_>,
    units: &[UnitId],
    pending: &HashMap<UnitId, MarkVerdict, S>,
) -> Vec<Badge> {
    units
        .iter()
        .map(|&unit| badge(view, unit, pending))
        .collect()
}

/// The badge of `unit`, its pending verdict in place of where the engine says it stands.
#[must_use]
pub fn badge<S: BuildHasher>(
    view: &RevisionView<'_>,
    unit: UnitId,
    pending: &HashMap<UnitId, MarkVerdict, S>,
) -> Badge {
    match pending.get(&unit) {
        Some(&verdict) => Badge::of(pending_standing(verdict)),
        None => view.standing(unit).map_or(Badge::Unreviewed, Badge::of),
    }
}

/// Whether a badge counts as approved: seen, accepted or approved automatically, and not
/// changed since.
#[must_use]
pub fn is_approved(badge: Badge) -> bool {
    matches!(badge, Badge::Seen | Badge::Accepted | Badge::Auto)
}

/// The verdict that toggles `badges` towards `toward`: back to unreviewed when every unit
/// already has it, `toward` otherwise. Approval counts seen units as approved.
#[must_use]
pub fn toggled(badges: &[Badge], toward: MarkVerdict) -> MarkVerdict {
    let all = !badges.is_empty()
        && badges.iter().all(|&badge| match toward {
            MarkVerdict::Accepted | MarkVerdict::Seen => is_approved(badge),
            MarkVerdict::Flagged => badge == Badge::Flagged,
            MarkVerdict::Unseen => badge == Badge::Unreviewed,
        });
    if all { MarkVerdict::Unseen } else { toward }
}

/// The engine's file statuses with `pending` verdicts applied, so the tree reacts to a mark at
/// once.
#[must_use]
pub fn statuses<S: BuildHasher>(
    view: &RevisionView<'_>,
    pending: &HashMap<UnitId, MarkVerdict, S>,
) -> Vec<FileStatus> {
    let mut files = view.status().files;
    if pending.is_empty() {
        return files;
    }
    let index: HashMap<String, usize> = files
        .iter()
        .enumerate()
        .map(|(position, file)| (file.path.clone(), position))
        .collect();
    for (&unit, &verdict) in pending {
        let (Ok(standing), Ok(file)) = (view.standing(unit), view.file(unit)) else {
            continue;
        };
        let Some(counts) = index
            .get(file.display_path())
            .and_then(|&position| files.get_mut(position))
            .map(|file| &mut file.counts)
        else {
            continue;
        };
        let before = counts.slot(standing);
        *before = before.saturating_sub(1);
        *counts.slot(pending_standing(verdict)) += 1;
    }
    files
}

/// How much of a file or folder still needs the reviewer, for coloring its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// Nothing reviewed yet.
    Open,
    /// Some units reviewed.
    Partial,
    /// Every unit approved.
    Done,
    /// Some unit flagged.
    Flagged,
    /// Some unit changed since it was reviewed.
    Changed,
}

impl Progress {
    /// The progress that `counts` describe; units approved automatically count as approved.
    #[must_use]
    pub fn of(counts: &Counts) -> Self {
        let reviewed = counts.approved();
        if counts.flagged > 0 {
            Self::Flagged
        } else if counts.changed > 0 {
            Self::Changed
        } else if counts.units > 0 && reviewed == counts.units {
            Self::Done
        } else if reviewed > 0 {
            Self::Partial
        } else {
            Self::Open
        }
    }

    /// Whether the reviewer still needs to look at it.
    #[must_use]
    pub fn needs_attention(self) -> bool {
        self != Self::Done
    }
}

#[cfg(test)]
mod tests {
    use review_core::demo::{DemoPaths, DemoRequest, fixture_dir, prepare};

    use super::*;

    /// Approving toggles: a hunk that is all approved goes back to unreviewed, anything else
    /// becomes approved; flagging works the same way.
    #[test]
    fn toggles_go_back_only_when_everything_has_the_verdict() {
        let approved = [Badge::Accepted, Badge::Seen];
        assert_eq!(
            toggled(&approved, MarkVerdict::Accepted),
            MarkVerdict::Unseen
        );
        let mixed = [Badge::Accepted, Badge::Unreviewed];
        assert_eq!(
            toggled(&mixed, MarkVerdict::Accepted),
            MarkVerdict::Accepted
        );
        assert_eq!(
            toggled(&[Badge::Changed], MarkVerdict::Accepted),
            MarkVerdict::Accepted
        );
        assert_eq!(
            toggled(&[Badge::Flagged], MarkVerdict::Flagged),
            MarkVerdict::Unseen
        );
        assert_eq!(toggled(&[], MarkVerdict::Accepted), MarkVerdict::Accepted);
    }

    /// A mark keeps the exact units and revision the reviewer saw: once a newer revision is
    /// recorded, the engine refuses it instead of applying it to the new revision's units, and
    /// the snapshot announces the newer revision rather than switching to it.
    #[test]
    fn marks_never_move_to_a_newer_revision() {
        let dir = tempfile::tempdir().unwrap();
        let paths = DemoPaths::under(dir.path());
        let review = prepare(&paths, &fixture_dir(), DemoRequest::Fresh).unwrap();
        let history = Arc::new(review.history().unwrap());
        let revision = history.current().unwrap();
        let view = history.view(revision).unwrap();
        let units = view.units_under(&["src/engine.rs".to_owned()]).unwrap();
        let job = MarkJob {
            mark: Mark::Units {
                units: units.clone(),
                verdict: MarkVerdict::Accepted,
            },
            revision,
            history: Arc::clone(&history),
        };
        // Another process records revision 2 while the mark waits.
        let second = review_core::RevisionNumber::new(2).unwrap();
        let review = prepare(&paths, &fixture_dir(), DemoRequest::UpTo(second)).unwrap();
        let saved = job.save(&review);
        assert!(
            saved.is_err(),
            "a mark against revision 1 must not land on revision 2"
        );
        let newer = Snapshot {
            history: Arc::new(review.history().unwrap()),
            revision,
            policy: ReviewPolicy {
                auto_approve_formatting: true,
                auto_approve_comment_rewraps: false,
            },
        };
        assert_eq!(newer.newer(), Some(second));
        assert_eq!(
            newer.revision, revision,
            "the shown revision does not change by itself"
        );
    }

    /// A blob's text is claimed once while its read runs and again after it finished, as when
    /// it returns in a later revision (A, then B, then A) after it was pruned.
    #[test]
    fn finished_work_frees_its_claims() {
        let a = ObjectId::parse(&"a".repeat(40)).unwrap();
        let b = ObjectId::parse(&"b".repeat(40)).unwrap();
        let mut outstanding = Outstanding::default();
        assert!(outstanding.claim(&a));
        assert!(!outstanding.claim(&a), "running work is not started twice");
        outstanding.finish(std::slice::from_ref(&a));
        assert!(outstanding.claim(&b));
        outstanding.finish(&[b]);
        assert!(outstanding.claim(&a), "A is read again when it returns");
    }

    /// A folder covers the files its counts sum, never a deleted file of the same name.
    #[test]
    fn a_folder_covers_exactly_its_displayed_files() {
        let file = |path: &str| FileStatus {
            path: path.to_owned(),
            counts: Counts {
                units: 1,
                new: 1,
                ..Counts::default()
            },
            renamed_from: None,
            change: review_core::FileChangeSummary::modified(),
        };
        let tree = review_core::tree::file_tree(&[file("foo"), file("foo/bar.rs"), file("zed.rs")]);
        let folder = tree
            .iter()
            .position(|node| node.kind == NodeKind::Directory && node.path == "foo")
            .unwrap();
        assert_eq!(folder_files(&tree, folder), ["foo/bar.rs"]);
        assert_eq!(tree[folder].counts.units, 1, "the counts agree");
        assert!(is_file(&tree, "foo"), "the deleted file is its own node");
    }

    /// A filter keeps the matching files and exactly the folders above them.
    #[test]
    fn a_filter_keeps_matches_and_their_folders() {
        let file = |path: &str| FileStatus {
            path: path.to_owned(),
            counts: Counts {
                units: 1,
                new: 1,
                ..Counts::default()
            },
            renamed_from: None,
            change: review_core::FileChangeSummary::modified(),
        };
        let tree = review_core::tree::file_tree(&[
            file("a/b/needle.rs"),
            file("a/b/other.rs"),
            file("a/c/x.rs"),
            file("d/Needle.md"),
            file("top.rs"),
        ]);
        let shown = |query: &str| -> Vec<String> {
            let needle = query.to_ascii_lowercase();
            filtered(&tree, |node| matches_filter(&node.path, &needle))
                .into_iter()
                .map(|index| tree[index].path.clone())
                .collect()
        };
        assert_eq!(
            shown("needle"),
            ["a", "a/b", "a/b/needle.rs", "d", "d/Needle.md"]
        );
        assert_eq!(shown("top"), ["top.rs"]);
        assert_eq!(shown("a/c"), ["a", "a/c", "a/c/x.rs"]);
        assert_eq!(shown("absent"), Vec::<String>::new());
    }

    /// A folder's cursor follows it into the chain that took it in, while a file's never lands
    /// on a chain whose folder has the file's old path.
    #[test]
    fn a_folder_cursor_follows_its_folder_into_a_chain() {
        let file = |path: &str| FileStatus {
            path: path.to_owned(),
            counts: Counts {
                units: 1,
                new: 1,
                ..Counts::default()
            },
            renamed_from: None,
            change: review_core::FileChangeSummary::modified(),
        };
        let tree = review_core::tree::file_tree(&[file("a/b/one.rs"), file("a/b/two.rs")]);
        let all: Vec<usize> = (0..tree.len()).collect();
        let folder = cursor_position(&tree, &all, "a", NodeKind::Directory).unwrap();
        assert_eq!(tree[all[folder]].path, "a/b");
        assert_eq!(cursor_position(&tree, &all, "a", NodeKind::File), None);
    }

    /// The cursor keeps a node's kind: with a deleted file `foo` beside a folder `foo/`, the
    /// folder stays the folder when folds hide or show its files, and the file stays the file.
    #[test]
    fn the_cursor_keeps_file_and_folder_apart() {
        let file = |path: &str| FileStatus {
            path: path.to_owned(),
            counts: Counts {
                units: 1,
                new: 1,
                ..Counts::default()
            },
            renamed_from: None,
            change: review_core::FileChangeSummary::modified(),
        };
        let tree = review_core::tree::file_tree(&[file("foo"), file("foo/bar.rs")]);
        let all: Vec<usize> = (0..tree.len()).collect();
        let folder = cursor_position(&tree, &all, "foo", NodeKind::Directory).unwrap();
        let deleted = cursor_position(&tree, &all, "foo", NodeKind::File).unwrap();
        assert_ne!(folder, deleted);
        assert_eq!(tree[all[folder]].kind, NodeKind::Directory);
        assert_eq!(tree[all[deleted]].kind, NodeKind::File);
        // Folded: `foo/bar.rs` is hidden, and its cursor goes to the folder, not the file.
        let hidden: Vec<usize> = all
            .iter()
            .copied()
            .filter(|&index| tree[index].path != "foo/bar.rs")
            .collect();
        let holder = cursor_position(&tree, &hidden, "foo/bar.rs", NodeKind::File).unwrap();
        assert_eq!(tree[hidden[holder]].kind, NodeKind::Directory);
        assert_eq!(tree[hidden[holder]].path, "foo");
    }

    /// A node a filter hides sends the cursor to the nearest file left in tree order, the
    /// following one when two are as near, never to a folder.
    #[test]
    fn a_hidden_node_sends_the_cursor_to_the_nearest_file() {
        let file = |path: &str| FileStatus {
            path: path.to_owned(),
            counts: Counts {
                units: 1,
                new: 1,
                ..Counts::default()
            },
            renamed_from: None,
            change: review_core::FileChangeSummary::modified(),
        };
        // `a`, `a/x.rs`, `a/y.rs`, `a/z.rs`, `b`, `b/four.rs`, `top.rs`.
        let tree = review_core::tree::file_tree(&[
            file("a/x.rs"),
            file("a/y.rs"),
            file("a/z.rs"),
            file("b/four.rs"),
            file("top.rs"),
        ]);
        let shown = |paths: &[&str]| -> Vec<usize> {
            (0..tree.len())
                .filter(|&index| paths.contains(&tree[index].path.as_str()))
                .collect()
        };
        let nearest = |visible: &[usize], path: &str, kind| {
            nearest_file(&tree, visible, path, kind)
                .map(|position| tree[visible[position]].path.clone())
        };
        // `a/y.rs` hidden between `a/x.rs` and `a/z.rs`, each one node away: the
        // following file wins.
        let visible = shown(&["a", "a/x.rs", "a/z.rs", "b", "b/four.rs", "top.rs"]);
        assert_eq!(
            nearest(&visible, "a/y.rs", NodeKind::File).as_deref(),
            Some("a/z.rs")
        );
        // The folder `a` hidden with its files goes to the nearest file after it, past the
        // folder `b`.
        let visible = shown(&["b", "b/four.rs", "top.rs"]);
        assert_eq!(
            nearest(&visible, "a", NodeKind::Directory).as_deref(),
            Some("b/four.rs")
        );
    }

    /// A selected file resolves to exactly its own units, and only a file keeps a selection;
    /// a folder of the same name, as when a file becomes a directory, does not.
    #[test]
    fn selections_resolve_to_exactly_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let review = prepare(
            &DemoPaths::under(dir.path()),
            &fixture_dir(),
            DemoRequest::Fresh,
        )
        .unwrap();
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let tree = review_core::tree::file_tree(&view.status().files);
        assert!(is_file(&tree, "src/engine.rs"));
        assert!(!is_file(&tree, "src"), "a folder is never a file selection");
        assert_eq!(view.units_of_file("src"), Vec::new());
        assert!(view.units_under(&["src".to_owned()]).is_ok());
        let engine = view.units_of_file("src/engine.rs");
        assert_ne!(engine.len(), 0);
        assert!(
            engine
                .iter()
                .all(|&unit| { view.file(unit).unwrap().display_path() == "src/engine.rs" })
        );
    }

    /// A pending verdict moves its unit between the counts of its file before the engine has
    /// recorded it, and the snapshot reports a newer revision only when there is one.
    #[test]
    fn pending_verdicts_show_in_file_statuses() {
        let dir = tempfile::tempdir().unwrap();
        let review = prepare(
            &DemoPaths::under(dir.path()),
            &fixture_dir(),
            DemoRequest::Fresh,
        )
        .unwrap();
        let history = Arc::new(review.history().unwrap());
        let snapshot = Snapshot {
            revision: history.current().unwrap(),
            history: Arc::clone(&history),
            policy: ReviewPolicy {
                auto_approve_formatting: true,
                auto_approve_comment_rewraps: false,
            },
        };
        assert!(snapshot.newer().is_none());
        let view = snapshot.view().unwrap();
        let unit = view
            .unit_ids()
            .into_iter()
            .find(|&unit| matches!(view.standing(unit), Ok(Standing::Open)))
            .unwrap();
        let path = view.file(unit).unwrap().display_path().to_owned();
        let counts = |files: &[FileStatus]| {
            files
                .iter()
                .find(|file| file.path == path)
                .unwrap()
                .counts
                .clone()
        };
        let before = counts(&statuses(&view, &HashMap::new()));
        let pending = HashMap::from([(unit, MarkVerdict::Accepted)]);
        let after = counts(&statuses(&view, &pending));
        assert_eq!(after.new + 1, before.new);
        assert_eq!(after.accepted, before.accepted + 1);
        assert_eq!(
            badges(&view, &[unit], &pending),
            [Badge::Accepted],
            "the pending verdict shows as the unit's badge"
        );
    }
}
