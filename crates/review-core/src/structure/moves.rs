//! Pairs a value removed at one path with the same value added at another as a move, only on
//! exact evidence.
//!
//! The path comparison reports such a value as a removal and an addition.
//! This pass runs after it, while both read documents are at hand, and pairs the two only when:
//!
//! - one of them is a whole removal or addition, and the other is that or lies anywhere inside
//!   a removed or an added value on its side;
//! - their tokens are equal, confirmed token by token, never by hash alone;
//! - those tokens occur as a value exactly once in each whole version, unchanged values
//!   counted too, so no other copy could be the one that moved;
//! - their typed paths differ: a value removed and added at one path changed its place only
//!   among its neighbors, which its removal and addition show and a move to its own path
//!   would not;
//! - and neither is a member whose key is spelled with escapes the other's is not: a path names
//!   a key decoded, so that spelling shows only with the removed or added value that holds it.
//!
//! Two values that each lie inside a larger removed or added value never pair: that would pair
//! the values around them by what they still share, a guess at which edited value became which,
//! so an entry edited while it moved stays a removal and an addition.
//! A replacement stays opaque: nothing moves out of or into one.
//!
//! When a move takes a value out of a removed value or puts it into an added one, that value is
//! split along the branches that hold moved values only: each split point is a
//! [`DataEdit::Container`], and its other members stay whole removals or additions, so every
//! changed byte still shows once and no moved value shows twice.
//!
//! The pass has one allowance for all its work; past it, the comparison's edits stand
//! unchanged, since a partial count cannot prove a value unique.
//! The edits it makes are charged to the comparison's output budget before they are made, as
//! the comparison's own are, and past that budget the comparison's edits stand too.

use std::collections::HashMap;
use std::ops::Range;

use super::align::Budget;
use super::compare::{fragment_bytes, path_bytes};
use super::tree::{Document, Shape, Value};
use super::{DataEdit, DataPath, Holder, Key, Location, PathPart, spanned};
use crate::view::Side;

/// Pairs the moves among `edits`, the path comparison of `old` with `new`, spending at most
/// `allowance` on visits, index entries, compared tokens and path steps, and charging the edits
/// it makes to `budget`'s output.
///
/// Returns `edits` unchanged when nothing moved, or the allowance or the output budget runs out.
pub(super) fn pair(
    old: &Document<'_>,
    new: &Document<'_>,
    edits: Vec<DataEdit>,
    allowance: usize,
    budget: &Budget,
) -> Vec<DataEdit> {
    let mut pass = Pass {
        old,
        new,
        left: allowance,
        budget,
    };
    match pass.run(&edits) {
        Ok(Some(paired)) => paired,
        Ok(None) | Err(Stopped) => edits,
    }
}

/// The pass stopped, its allowance or the output budget spent, so the comparison's edits stand.
struct Stopped;

/// The state of one pass.
struct Pass<'p, 'd> {
    old: &'p Document<'d>,
    new: &'p Document<'d>,
    /// What the pass may still spend.
    left: usize,
    /// The comparison's budget, whose output the edits made here are charged to.
    budget: &'p Budget,
}

/// A value an edit removed or added whole.
struct Root<'p, 'e> {
    /// Where the edit says it is.
    location: &'e Location,
    value: &'p Value,
    /// The object or array that holds it.
    container: Holder,
}

/// Where a value is in its version, as far as moves go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// It is a whole removal or addition: the value of the root at this index.
    Root(usize),
    /// It lies inside the value of the root at this index.
    Inside(usize),
    /// It is unchanged, compared in place, or part of a replacement: it never moves.
    Elsewhere,
}

/// One value of a version, and where it is.
#[derive(Debug, Clone, Copy)]
struct Occurrence<'p> {
    value: &'p Value,
    place: Place,
}

/// How often a hash occurs among one version's values, at most twice, and its first value.
#[derive(Debug, Default)]
struct Tally<'p> {
    count: u8,
    first: Option<Occurrence<'p>>,
}

impl<'p> Tally<'p> {
    fn count(&mut self, occurrence: Occurrence<'p>) {
        if self.count == 0 {
            self.first = Some(occurrence);
        }
        self.count = self.count.saturating_add(1).min(2);
    }

    /// The value, when it is the only one with its hash.
    fn only(&self) -> Option<Occurrence<'p>> {
        (self.count == 1).then_some(self.first).flatten()
    }
}

/// The values of both versions that share one hash.
///
/// A bucket crowded by a collision only costs a match: a pair needs exactly one value on each
/// side, and those are confirmed equal token by token.
#[derive(Debug, Default)]
struct Bucket<'p> {
    old: Tally<'p>,
    new: Tally<'p>,
}

/// A value that moved, by where it starts in each version.
struct Moved {
    old: usize,
    new: usize,
    arrival: Arrival,
}

/// What a move's edit holds beyond where it went, which the new version's edits locate.
struct Arrival {
    /// Where the value was.
    from: Location,
    /// The object or array it was in.
    old_container: Holder,
    /// The object or array it is in.
    new_container: Holder,
}

/// One version's side of the pass: its document and its removed or added values.
struct Version<'p, 'd, 'e> {
    side: Side,
    document: &'p Document<'d>,
    /// The values its edits removed or added whole, in source order.
    roots: Vec<Root<'p, 'e>>,
}

impl Version<'_, '_, '_> {
    /// The root whose value starts at `start`.
    fn root_at(&self, start: usize) -> Option<usize> {
        let at = self
            .roots
            .partition_point(|root| root.value.bytes.start < start);
        self.roots
            .get(at)
            .is_some_and(|root| root.value.bytes.start == start)
            .then_some(at)
    }
}

/// The way to a value from the root it lies in: that root's location, the steps below it, the
/// value's key, when it is a member, and the object or array that holds it.
struct Walk<'w, 'p> {
    root: &'w Location,
    steps: Vec<Step<'p>>,
    key: Option<Range<usize>>,
    container: Holder,
}

impl Walk<'_, '_> {
    /// How many steps its path has.
    fn len(&self) -> usize {
        self.root
            .path
            .parts()
            .len()
            .saturating_add(self.steps.len())
    }

    /// The steps of its path, outermost first.
    fn parts(&self) -> impl Iterator<Item = Step<'_>> {
        self.root
            .path
            .parts()
            .iter()
            .map(Step::of)
            .chain(self.steps.iter().copied())
    }
}

impl<'p, 'd> Pass<'p, 'd> {
    fn spend(&mut self, amount: usize) -> Result<(), Stopped> {
        self.left = self.left.checked_sub(amount).ok_or(Stopped)?;
        Ok(())
    }

    /// Charges the output budget `bytes` before they are allocated.
    fn charge(&self, bytes: usize) -> Result<(), Stopped> {
        self.budget.spend_output(bytes).then_some(()).ok_or(Stopped)
    }

    /// Charges one more edit's slot and the `bytes` it copies, before it is made.
    fn charge_edit(&self, bytes: usize) -> Result<(), Stopped> {
        self.charge(size_of::<DataEdit>().saturating_add(bytes))
    }

    /// `edit`, copied once its copy is charged.
    fn copy(&self, edit: &DataEdit) -> Result<DataEdit, Stopped> {
        self.charge_edit(held(edit))?;
        Ok(edit.clone())
    }

    /// `location`, copied once its path and fragments are charged; the edit that holds it
    /// charges its slot.
    fn copy_location(&self, location: &Location) -> Result<Location, Stopped> {
        self.charge(location_bytes(location))?;
        Ok(location.clone())
    }

    /// The edits with their moves paired, or `None` when nothing moved.
    fn run(&mut self, edits: &[DataEdit]) -> Result<Option<Vec<DataEdit>>, Stopped> {
        let mut old = Version {
            side: Side::Base,
            document: self.old,
            roots: Vec::new(),
        };
        let mut new = Version {
            side: Side::Head,
            document: self.new,
            roots: Vec::new(),
        };
        for edit in edits {
            let (version, location) = match edit {
                DataEdit::Remove { old: location } => (&mut old, location),
                DataEdit::Add { new: location } => (&mut new, location),
                _ => continue,
            };
            let (value, container) = self.find(&version.document.root, location.bytes.start)?;
            let container = container.ok_or(Stopped)?;
            version.roots.push(Root {
                location,
                value,
                container,
            });
        }
        if old.roots.is_empty() || new.roots.is_empty() {
            return Ok(None);
        }
        old.roots.sort_by_key(|root| root.value.bytes.start);
        new.roots.sort_by_key(|root| root.value.bytes.start);

        let moves = self.moves(&old, &new)?;
        if moves.is_empty() {
            return Ok(None);
        }
        self.edits(edits, &old, &new, moves).map(Some)
    }

    /// The value under `root`, a document's root, that starts at byte `start`, and the object
    /// or array that holds it there, if any.
    fn find(
        &mut self,
        root: &'p Value,
        start: usize,
    ) -> Result<(&'p Value, Option<Holder>), Stopped> {
        let (mut value, mut key) = (root, None);
        let mut container = None;
        while value.bytes.start != start {
            self.spend(1)?;
            let (_, child, child_key) = towards(value, start).ok_or(Stopped)?;
            container = Some(Holder {
                bytes: value.bytes.clone(),
                key: std::mem::replace(&mut key, child_key),
            });
            value = child;
        }
        Ok((value, container))
    }

    /// The moves between the removed values of `old` and the added values of `new`.
    ///
    /// A move always has a whole removal or addition at one end, whose roots never nest, and
    /// its value is the only one of its kind on each side, so no two moves overlap: a move
    /// inside another would need a second copy of its value, or a root inside a root.
    fn moves(
        &mut self,
        old: &Version<'p, 'd, '_>,
        new: &Version<'p, 'd, '_>,
    ) -> Result<Vec<Moved>, Stopped> {
        // Only a hash that a whole removal or addition has can pair, since every move has one at
        // an end; every value of both versions counts towards those.
        let mut buckets: HashMap<u64, Bucket<'p>> = HashMap::new();
        for root in old.roots.iter().chain(&new.roots) {
            self.spend(1)?;
            buckets.entry(root.value.hash).or_default();
        }
        self.tally(old, &old.document.root, None, &mut buckets)?;
        self.tally(new, &new.document.root, None, &mut buckets)?;

        // The pass ends with every move or none, so the order the buckets come in is moot.
        let mut moves = Vec::new();
        for bucket in buckets.values() {
            let (Some(before), Some(after)) = (bucket.old.only(), bucket.new.only()) else {
                continue;
            };
            let whole_at_an_end =
                matches!(before.place, Place::Root(_)) || matches!(after.place, Place::Root(_));
            let movable = |place: Place| !matches!(place, Place::Elsewhere);
            if !(whole_at_an_end
                && movable(before.place)
                && movable(after.place)
                && self.same(before.value, after.value)?)
            {
                continue;
            }
            let (from, to) = (self.walk(old, before)?, self.walk(new, after)?);
            self.spend(from.len().saturating_add(to.len()))?;
            // A value removed and added at one path changed its place only among its neighbors,
            // which its removal and addition show. A member whose key took or lost escapes did
            // not move token for token: its key shows with the value that holds it.
            if from.parts().eq(to.parts()) || self.escaped(&from, &to) {
                continue;
            }
            moves.push(Moved {
                old: before.value.bytes.start,
                new: after.value.bytes.start,
                arrival: Arrival {
                    from: self.locate(&from, before.value)?,
                    old_container: from.container.clone(),
                    new_container: to.container.clone(),
                },
            });
        }
        Ok(moves)
    }

    /// Counts `value` of `version` and every value in it into `buckets`, as inside root
    /// `within` when it is in one.
    fn tally(
        &mut self,
        version: &Version<'p, 'd, '_>,
        value: &'p Value,
        within: Option<usize>,
        buckets: &mut HashMap<u64, Bucket<'p>>,
    ) -> Result<(), Stopped> {
        self.spend(1)?;
        let place = match within {
            Some(root) => Place::Inside(root),
            None => version
                .root_at(value.bytes.start)
                .map_or(Place::Elsewhere, Place::Root),
        };
        if let Some(bucket) = buckets.get_mut(&value.hash) {
            let tally = match version.side {
                Side::Base => &mut bucket.old,
                Side::Head => &mut bucket.new,
            };
            tally.count(Occurrence { value, place });
        }
        let within = match place {
            Place::Root(root) | Place::Inside(root) => Some(root),
            Place::Elsewhere => None,
        };
        match &value.shape {
            Shape::Object(members) => {
                for member in members {
                    self.tally(version, &member.value, within, buckets)?;
                }
            }
            Shape::Array(elements) => {
                for element in elements {
                    self.tally(version, element, within, buckets)?;
                }
            }
            Shape::Scalar => {}
        }
        Ok(())
    }

    /// Whether `old` and `new` have the same tokens, compared one by one.
    fn same(&mut self, old: &Value, new: &Value) -> Result<bool, Stopped> {
        if old.tokens.len() != new.tokens.len() {
            return Ok(false);
        }
        self.spend(old.tokens.len())?;
        Ok(old
            .tokens
            .clone()
            .zip(new.tokens.clone())
            .all(|(before, after)| self.old.token(before) == self.new.token(after)))
    }

    /// Whether the key of `from`, in the old version, or of `to`, in the new one, is spelled
    /// with escapes the other's is not: a path names a key decoded, so a move would show that
    /// spelling nowhere.
    fn escaped(&self, from: &Walk<'_, '_>, to: &Walk<'_, '_>) -> bool {
        let spelling = |source: &'d str, key: &Option<Range<usize>>| {
            key.clone().and_then(|key| source.get(key))
        };
        let (before, after) = (
            spelling(self.old.source, &from.key),
            spelling(self.new.source, &to.key),
        );
        before != after
            && before
                .into_iter()
                .chain(after)
                .any(|key| key.contains('\\'))
    }

    /// The way to `occurrence` of `version` from the root it lies in.
    fn walk<'v>(
        &mut self,
        version: &'v Version<'p, 'd, '_>,
        occurrence: Occurrence<'p>,
    ) -> Result<Walk<'v, 'p>, Stopped> {
        let root = match occurrence.place {
            Place::Root(root) | Place::Inside(root) => version.roots.get(root).ok_or(Stopped)?,
            Place::Elsewhere => return Err(Stopped),
        };
        let start = occurrence.value.bytes.start;
        let mut walk = Walk {
            root: root.location,
            steps: Vec::new(),
            key: root.location.key.clone(),
            container: root.container.clone(),
        };
        let mut value = root.value;
        while value.bytes.start != start {
            self.spend(1)?;
            let (step, child, key) = towards(value, start).ok_or(Stopped)?;
            walk.steps.push(step);
            walk.container = Holder {
                bytes: value.bytes.clone(),
                key: std::mem::replace(&mut walk.key, key),
            };
            value = child;
        }
        Ok(walk)
    }

    /// The location of `value` at the end of `walk`, once its path is charged.
    fn locate(&mut self, walk: &Walk<'_, '_>, value: &Value) -> Result<Location, Stopped> {
        let root_parts = walk.root.path.parts();
        let bytes = walk
            .steps
            .iter()
            .map(Step::bytes)
            .fold(path_bytes(root_parts), usize::saturating_add);
        self.charge(bytes.saturating_add(fragment_bytes(1)))?;
        let parts = root_parts
            .iter()
            .cloned()
            .chain(walk.steps.iter().map(Step::part))
            .collect::<Vec<_>>();
        Ok(Location {
            path: DataPath::from(parts),
            bytes: value.bytes.clone(),
            key: walk.key.clone(),
            fragments: vec![spanned(&value.bytes, walk.key.as_ref())],
        })
    }

    /// `edits` with each moved value's removal and addition replaced by its move, and each
    /// removed or added value that a move took from or brought into split.
    fn edits(
        &mut self,
        edits: &[DataEdit],
        old: &Version<'p, 'd, '_>,
        new: &Version<'p, 'd, '_>,
        moves: Vec<Moved>,
    ) -> Result<Vec<DataEdit>, Stopped> {
        let mut split = Split {
            departures: Ends::new(moves.iter().map(|moved| (moved.old, ())).collect()),
            arrivals: Ends::new(
                moves
                    .into_iter()
                    .map(|moved| (moved.new, Some(moved.arrival)))
                    .collect(),
            ),
            // Each edit is charged before it is pushed, as the comparison's own are.
            edits: Vec::new(),
        };
        for edit in edits {
            match edit {
                DataEdit::Add { new: location } => {
                    let root = new
                        .root_at(location.bytes.start)
                        .and_then(|root| new.roots.get(root))
                        .ok_or(Stopped)?;
                    let location = self.copy_location(location)?;
                    self.added(&mut split, root.value, location)?;
                }
                DataEdit::Remove { old: location } => {
                    let root = old
                        .root_at(location.bytes.start)
                        .and_then(|root| old.roots.get(root))
                        .ok_or(Stopped)?;
                    let location = self.copy_location(location)?;
                    self.removed(&mut split, root.value, location)?;
                }
                other => split.edits.push(self.copy(other)?),
            }
        }
        Ok(split.edits)
    }

    /// Lists `value`, added at `location`: as the move that brought it, as a container split
    /// around the moves inside it, or as an addition.
    fn added(
        &mut self,
        split: &mut Split,
        value: &Value,
        location: Location,
    ) -> Result<(), Stopped> {
        if let Some(arrival) = split.arrivals.at(value).and_then(Option::take) {
            self.charge_edit(0)?;
            split.edits.push(DataEdit::Move {
                old: arrival.from,
                new: location,
                old_container: arrival.old_container,
                new_container: arrival.new_container,
            });
            return Ok(());
        }
        if !split.arrivals.inside(value) {
            self.charge_edit(0)?;
            split.edits.push(DataEdit::Add { new: location });
            return Ok(());
        }
        self.charge_edit(path_bytes(location.path.parts()))?;
        split.edits.push(container(Side::Head, value, &location));
        for child in self.children(value, &location)? {
            self.added(split, child.value, child.location)?;
        }
        Ok(())
    }

    /// Lists `value`, removed at `location`: nothing when it moved, since its move shows where
    /// it went, a container split around the moves inside it, or a removal.
    fn removed(
        &mut self,
        split: &mut Split,
        value: &Value,
        location: Location,
    ) -> Result<(), Stopped> {
        if split.departures.at(value).is_some() {
            return Ok(());
        }
        if !split.departures.inside(value) {
            self.charge_edit(0)?;
            split.edits.push(DataEdit::Remove { old: location });
            return Ok(());
        }
        self.charge_edit(path_bytes(location.path.parts()))?;
        split.edits.push(container(Side::Base, value, &location));
        for child in self.children(value, &location)? {
            self.removed(split, child.value, child.location)?;
        }
        Ok(())
    }

    /// The members or elements of `value`, at `location`, each with its location.
    fn children<'v>(
        &mut self,
        value: &'v Value,
        location: &Location,
    ) -> Result<Vec<Child<'v>>, Stopped> {
        let child = |pass: &mut Self, step: Step<'v>, value: &'v Value, key: Option<Range<usize>>| {
            let parts = location.path.parts();
            pass.spend(parts.len().saturating_add(1))?;
            pass.charge(
                path_bytes(parts)
                    .saturating_add(step.bytes())
                    .saturating_add(fragment_bytes(1)),
            )?;
            let mut parts = parts.to_vec();
            parts.push(step.part());
            Ok(Child {
                value,
                location: Location {
                    path: DataPath::from(parts),
                    bytes: value.bytes.clone(),
                    fragments: vec![spanned(&value.bytes, key.as_ref())],
                    key,
                },
            })
        };
        match &value.shape {
            Shape::Object(members) => members
                .iter()
                .map(|member| {
                    child(
                        self,
                        Step::Key(&member.key),
                        &member.value,
                        Some(member.key_bytes.clone()),
                    )
                })
                .collect(),
            Shape::Array(elements) => elements
                .iter()
                .enumerate()
                .map(|(index, element)| child(self, Step::Index(index), element, None))
                .collect(),
            Shape::Scalar => Ok(Vec::new()),
        }
    }
}

/// The member or element of `value` that holds byte `start`: the step to it, its value, and
/// its key when it is a member.
fn towards(value: &Value, start: usize) -> Option<(Step<'_>, &Value, Option<Range<usize>>)> {
    match &value.shape {
        Shape::Object(members) => {
            let at = members
                .partition_point(|member| member.value.bytes.start <= start)
                .checked_sub(1)?;
            let member = members.get(at)?;
            Some((
                Step::Key(&member.key),
                &member.value,
                Some(member.key_bytes.clone()),
            ))
        }
        Shape::Array(elements) => {
            let at = elements
                .partition_point(|element| element.bytes.start <= start)
                .checked_sub(1)?;
            Some((Step::Index(at), elements.get(at)?, None))
        }
        Shape::Scalar => None,
    }
}

/// One step of a path not yet copied: a member's key or an element's index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step<'v> {
    Key(&'v str),
    Index(usize),
}

impl<'v> Step<'v> {
    fn of(part: &'v PathPart) -> Self {
        match part {
            PathPart::Key(key) => Step::Key(key),
            PathPart::Index(index) => Step::Index(*index),
        }
    }

    /// The bytes its copy holds, as [`path_bytes`] counts them.
    fn bytes(&self) -> usize {
        let key = match self {
            Step::Key(key) => key.len(),
            Step::Index(_) => 0,
        };
        size_of::<PathPart>().saturating_add(key)
    }

    fn part(&self) -> PathPart {
        match *self {
            Step::Key(key) => PathPart::Key(key.to_owned()),
            Step::Index(index) => PathPart::Index(index),
        }
    }
}

/// A member or element of a split value.
struct Child<'v> {
    value: &'v Value,
    location: Location,
}

/// The edits made so far, and the moves' ends in each version.
struct Split {
    /// Where each moved value starts in the old version.
    departures: Ends<()>,
    /// Where each moved value starts in the new version, with what its move takes until it is
    /// made.
    arrivals: Ends<Option<Arrival>>,
    edits: Vec<DataEdit>,
}

/// The moved values' ends in one version, ordered by where each starts, with what each holds.
struct Ends<T>(Vec<(usize, T)>);

impl<T> Ends<T> {
    fn new(mut ends: Vec<(usize, T)>) -> Self {
        ends.sort_unstable_by_key(|&(start, _)| start);
        Self(ends)
    }

    /// What the end whose value starts where `value` does holds.
    fn at(&mut self, value: &Value) -> Option<&mut T> {
        let at = self
            .0
            .binary_search_by_key(&value.bytes.start, |&(start, _)| start)
            .ok()?;
        self.0.get_mut(at).map(|(_, end)| end)
    }

    /// Whether an end's value lies inside `value`.
    fn inside(&self, value: &Value) -> bool {
        let after = self
            .0
            .partition_point(|&(start, _)| start <= value.bytes.start);
        self.0
            .get(after)
            .is_some_and(|&(start, _)| start < value.bytes.end)
    }
}

/// The bytes a copy of `edit` holds beyond its slot: its paths, their keys' text, its keys'
/// names and the fragments of its locations and keys.
fn held(edit: &DataEdit) -> usize {
    match edit {
        DataEdit::Add { new: location } | DataEdit::Remove { old: location } => {
            location_bytes(location)
        }
        DataEdit::Replace { old, new } | DataEdit::Move { old, new, .. } => {
            location_bytes(old).saturating_add(location_bytes(new))
        }
        DataEdit::KeyOrder { path, old, new } => old
            .iter()
            .chain(new)
            .map(|key| {
                size_of::<Key>()
                    .saturating_add(key.name.len())
                    .saturating_add(fragment_bytes(key.fragments.len()))
            })
            .fold(path_bytes(path.parts()), usize::saturating_add),
        DataEdit::Container { path, .. } => path_bytes(path.parts()),
    }
}

/// The bytes a copy of `location` holds beyond its own size: its path and its fragments.
fn location_bytes(location: &Location) -> usize {
    path_bytes(location.path.parts()).saturating_add(fragment_bytes(location.fragments.len()))
}

/// The edit that marks `value`, at `location` in the `side` version, as split.
fn container(side: Side, value: &Value, location: &Location) -> DataEdit {
    DataEdit::Container {
        side,
        path: location.path.clone(),
        bytes: value.bytes.clone(),
        key: location.key.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;
    use std::time::{Duration, Instant};

    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};

    use super::super::align::Budget;
    use super::super::json;
    use super::super::tree::{Document, Shape, Value};
    use super::super::tests::{describe, described};
    use super::super::{
        DataEdit, Holder, Limits, Location, StructuralDiff, compare, compare_read, diff_json,
        diff_json_within,
    };
    use crate::view::Side;

    /// A changelog with five unreleased entries.
    const UNRELEASED: &str = indoc! {r#"
        {
          "unreleased": [
            {"title": "first"},
            {"title": "second"},
            {"title": "third"},
            {"title": "fourth"},
            {"title": "fifth"}
          ]
        }
    "#};

    /// The changelog released: its entries moved into a new release, the second reworded on the
    /// way and a sixth added among them.
    const RELEASED: &str = indoc! {r#"
        {
          "unreleased": [],
          "releases": [
            {
              "version": "v0.1.0",
              "date": "2026-12-04",
              "entries": [
                {"title": "first"},
                {"title": "second, reworded"},
                {"title": "third"},
                {"title": "sixth"},
                {"title": "fourth"},
                {"title": "fifth"}
              ]
            }
          ]
        }
    "#};

    /// Both versions, read.
    fn read<'a>(old: &'a str, new: &'a str) -> eyre::Result<(Document<'a>, Document<'a>)> {
        let limits = Limits::default();
        Ok((
            json::read(old, Side::Base, &limits)?,
            json::read(new, Side::Head, &limits)?,
        ))
    }

    /// The path comparison of `old` with `new` alone, without moves.
    fn by_path(old: &str, new: &str) -> eyre::Result<Vec<DataEdit>> {
        let (old, new) = read(old, new)?;
        let budget = Budget::new(&Limits::default());
        Ok(compare::Comparison::run(&old, &new, &budget)?)
    }

    /// The value of `document` that starts at byte `start`.
    fn value_at<'d>(document: &'d Document<'_>, start: usize) -> eyre::Result<&'d Value> {
        let mut value = &document.root;
        while value.bytes.start != start {
            let children: Vec<&Value> = match &value.shape {
                Shape::Object(members) => members.iter().map(|member| &member.value).collect(),
                Shape::Array(elements) => elements.iter().collect(),
                Shape::Scalar => eyre::bail!("no value starts at {start}"),
            };
            value = children
                .into_iter()
                .rfind(|child| child.bytes.start <= start)
                .ok_or_else(|| eyre::eyre!("no value starts at {start}"))?;
        }
        Ok(value)
    }

    /// Where `edit` shows values in the `side` version: their bytes and their keys.
    fn shown(edit: &DataEdit, side: Side) -> Vec<&Location> {
        match (edit, side) {
            (DataEdit::Add { new }, Side::Head) | (DataEdit::Remove { old: new }, Side::Base) => {
                vec![new]
            }
            (DataEdit::Replace { old, .. } | DataEdit::Move { old, .. }, Side::Base) => vec![old],
            (DataEdit::Replace { new, .. } | DataEdit::Move { new, .. }, Side::Head) => vec![new],
            _ => Vec::new(),
        }
    }

    /// Checks that `diff` shows each token of every value the path comparison alone finds
    /// changed between `old` and `new`: inside a removed, added, replaced or moved value or its
    /// key, or as a split container's own brackets and commas; and that no value shows twice.
    fn check_coverage(old: &str, new: &str, diff: &StructuralDiff) -> eyre::Result<()> {
        let (old_document, new_document) = read(old, new)?;
        let baseline = by_path(old, new)?;
        for (side, document) in [(Side::Base, &old_document), (Side::Head, &new_document)] {
            let spans = |edits: &[DataEdit]| -> Vec<Range<usize>> {
                edits
                    .iter()
                    .flat_map(|edit| shown(edit, side))
                    .flat_map(|location| [Some(location.bytes.clone()), location.key.clone()])
                    .flatten()
                    .collect()
            };
            let changed = spans(&baseline);
            let mut covered = spans(&diff.edits);
            let mut values: Vec<Range<usize>> = diff
                .edits
                .iter()
                .flat_map(|edit| shown(edit, side))
                .map(|location| location.bytes.clone())
                .collect();
            values.sort_by_key(|bytes| bytes.start);
            for pair in values.windows(2) {
                if let [before, after] = pair {
                    eyre::ensure!(before.end <= after.start, "{before:?} shows twice");
                }
            }
            for edit in &diff.edits {
                let DataEdit::Container {
                    side: container_side,
                    bytes,
                    key,
                    ..
                } = edit
                else {
                    continue;
                };
                if *container_side != side {
                    continue;
                }
                covered.extend(key.clone());
                // The container's own tokens: everything in it but its values and their keys.
                let container = value_at(document, bytes.start)?;
                let inner: Vec<Range<usize>> = match &container.shape {
                    Shape::Object(members) => members
                        .iter()
                        .flat_map(|member| [member.key_bytes.clone(), member.value.bytes.clone()])
                        .collect(),
                    Shape::Array(elements) => elements
                        .iter()
                        .map(|element| element.bytes.clone())
                        .collect(),
                    Shape::Scalar => eyre::bail!("a scalar is no container"),
                };
                covered.extend(
                    container
                        .tokens
                        .clone()
                        .filter_map(|token| document.tokens.get(token).cloned())
                        .filter(|token| !inner.iter().any(|bytes| contains(bytes, token))),
                );
            }
            for token in &document.tokens {
                if changed.iter().any(|bytes| contains(bytes, token)) {
                    eyre::ensure!(
                        covered.iter().any(|bytes| contains(bytes, token)),
                        "the changed token {:?} at {token:?} shows nowhere",
                        document.source.get(token.clone())
                    );
                }
            }
        }
        Ok(())
    }

    fn contains(outer: &Range<usize>, inner: &Range<usize>) -> bool {
        outer.start <= inner.start && inner.end <= outer.end
    }

    /// Entries released unchanged move into the release; the reworded one is removed and its
    /// new wording added, the new one is added, and the release's own members show once, under
    /// the containers the moves split; every changed token still shows.
    #[test]
    fn entries_moved_into_a_release_pair_exactly() -> eyre::Result<()> {
        let diff = diff_json(UNRELEASED, RELEASED)?;
        assert_eq!(
            describe(UNRELEASED, RELEASED, &diff),
            [
                "remove /unreleased/1 {\"title\": \"second\"}",
                "container new /releases",
                "container new /releases/0",
                "add /releases/0/version \"v0.1.0\"",
                "add /releases/0/date \"2026-12-04\"",
                "container new /releases/0/entries",
                "move /unreleased/0 -> /releases/0/entries/0",
                "add /releases/0/entries/1 {\"title\": \"second, reworded\"}",
                "move /unreleased/2 -> /releases/0/entries/2",
                "add /releases/0/entries/3 {\"title\": \"sixth\"}",
                "move /unreleased/3 -> /releases/0/entries/4",
                "move /unreleased/4 -> /releases/0/entries/5",
            ]
        );
        check_coverage(UNRELEASED, RELEASED, &diff)?;
        let key = diff.edits.iter().find_map(|edit| match edit {
            DataEdit::Container { path, key, .. } if path.to_string() == "/releases" => key.clone(),
            _ => None,
        });
        assert_eq!(key.and_then(|key| RELEASED.get(key)), Some("\"releases\""));
        Ok(())
    }

    /// Entries moved back out of a release pair the same way, the removed release split.
    #[test]
    fn entries_moved_out_of_a_release_pair_exactly() -> eyre::Result<()> {
        let diff = diff_json(RELEASED, UNRELEASED)?;
        assert_eq!(
            describe(RELEASED, UNRELEASED, &diff),
            [
                "move /releases/0/entries/0 -> /unreleased/0",
                "add /unreleased/1 {\"title\": \"second\"}",
                "move /releases/0/entries/2 -> /unreleased/2",
                "move /releases/0/entries/4 -> /unreleased/3",
                "move /releases/0/entries/5 -> /unreleased/4",
                "container old /releases",
                "container old /releases/0",
                "remove /releases/0/version \"v0.1.0\"",
                "remove /releases/0/date \"2026-12-04\"",
                "container old /releases/0/entries",
                "remove /releases/0/entries/1 {\"title\": \"second, reworded\"}",
                "remove /releases/0/entries/3 {\"title\": \"sixth\"}",
            ]
        );
        check_coverage(RELEASED, UNRELEASED, &diff)
    }

    /// Two identical entries removed and one added, or one removed and two added, are no move:
    /// either could be the one that moved.
    #[test]
    fn a_value_with_two_copies_on_a_side_never_moves() -> eyre::Result<()> {
        assert_eq!(
            described(
                r#"{"a": [{"t": "x"}, {"t": "x"}], "b": []}"#,
                r#"{"a": [], "b": [{"t": "x"}]}"#
            )?,
            [
                r#"remove /a/0 {"t": "x"}"#,
                r#"remove /a/1 {"t": "x"}"#,
                r#"add /b/0 {"t": "x"}"#,
            ]
        );
        assert_eq!(
            described(
                r#"{"a": [{"t": "x"}], "b": []}"#,
                r#"{"a": [], "b": [{"t": "x"}, {"t": "x"}]}"#
            )?,
            [
                r#"remove /a/0 {"t": "x"}"#,
                r#"add /b/0 {"t": "x"}"#,
                r#"add /b/1 {"t": "x"}"#,
            ]
        );
        Ok(())
    }

    /// A copy kept unchanged elsewhere, as in an older release, counts: the entry that leaves
    /// the unreleased list could be either.
    #[test]
    fn a_copy_kept_elsewhere_prevents_a_move() -> eyre::Result<()> {
        let old = indoc! {r#"
            {
              "unreleased": [{"title": "Fix"}],
              "releases": [{"entries": [{"title": "Fix"}]}]
            }
        "#};
        let new = indoc! {r#"
            {
              "unreleased": [],
              "releases": [
                {"entries": [{"title": "Fix"}]},
                {"entries": [{"title": "Fix"}]}
              ]
            }
        "#};
        assert_eq!(
            described(old, new)?,
            [
                r#"remove /unreleased/0 {"title": "Fix"}"#,
                r#"add /releases/1 {"entries": [{"title": "Fix"}]}"#,
            ]
        );
        Ok(())
    }

    /// Values compare by their tokens: `1` and `1.0`, or a letter and its escape, are not the
    /// same value, so neither moves.
    #[test]
    fn a_respelled_value_never_moves() -> eyre::Result<()> {
        assert_eq!(
            described(r#"{"a": [1], "b": 0}"#, r#"{"b": 0, "c": [1.0]}"#)?,
            ["remove /a [1]", "add /c [1.0]"]
        );
        // The escape is written out here, so the source holds the six characters it is.
        let escaped = format!(r#"{{"c": {{"t": "{}u0061"}}}}"#, '\\');
        let lines = described(r#"{"a": {"t": "a"}}"#, &escaped)?;
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].starts_with("add /c ") && lines[1].starts_with("remove /a "),
            "{lines:?}"
        );
        Ok(())
    }

    /// A value whose hash collides with another's is confirmed token by token, so a collision
    /// never makes a move; and a bucket crowded by one only costs the move it would have been.
    #[test]
    fn a_hash_collision_never_makes_a_move() -> eyre::Result<()> {
        let (old, new) = (r#"{"gone": {"x": 1}}"#, r#"{"came": {"y": 2}}"#);
        let (old_document, mut new_document) = read(old, new)?;
        let forged = value_at(&old_document, 9)?.hash;
        if let Shape::Object(members) = &mut new_document.root.shape
            && let Some(member) = members.first_mut()
        {
            member.value.hash = forged;
        }
        let diff = compare_read(&old_document, &new_document, &Limits::default())?;
        assert_eq!(
            describe(old, new, &diff),
            [r#"add /came {"y": 2}"#, r#"remove /gone {"x": 1}"#]
        );

        let (old, new) = (
            r#"{"gone": {"x": 1}, "kept": true}"#,
            r#"{"came": {"x": 1}, "kept": true}"#,
        );
        assert_eq!(described(old, new)?, ["move /gone -> /came"]);
        // Both copies of the kept value take the moved value's hash, so they still compare
        // equal in place but crowd its bucket in the old version.
        let (mut old_document, mut new_document) = read(old, new)?;
        let crowded = value_at(&old_document, 9)?.hash;
        for document in [&mut old_document, &mut new_document] {
            if let Shape::Object(members) = &mut document.root.shape
                && let Some(member) = members.last_mut()
            {
                member.value.hash = crowded;
            }
        }
        let diff = compare_read(&old_document, &new_document, &Limits::default())?;
        assert_eq!(
            describe(old, new, &diff),
            [r#"add /came {"x": 1}"#, r#"remove /gone {"x": 1}"#]
        );
        Ok(())
    }

    /// A whole value that moved is one move, not one for each value inside it; the added
    /// array it moved into shows as split, with nothing else in it.
    #[test]
    fn a_moved_parent_is_one_move() -> eyre::Result<()> {
        let old = r#"{"draft": {"entries": [{"t": "a"}, {"t": "b"}], "note": "n"}, "keep": 1}"#;
        let new = r#"{"keep": 1, "done": [{"entries": [{"t": "a"}, {"t": "b"}], "note": "n"}]}"#;
        assert_eq!(
            described(old, new)?,
            ["container new /done", "move /draft -> /done/0"]
        );
        Ok(())
    }

    /// A value removed and added at one path did not move, however unique it is: the values
    /// around it did. The alignment keeps `30, 40` here, so `99` is removed before them and
    /// added after them at the same index, and it shows as removed and added, the way it moved
    /// among them; dropping both would read as `[99, 30, 40, 10, 20]`.
    #[test]
    fn a_value_removed_and_added_at_one_path_never_moves() -> eyre::Result<()> {
        assert_eq!(
            described("[10, 20, 99, 30, 40]", "[30, 40, 99, 10, 20]")?,
            [
                "remove /2 99",
                "add /2 99",
                "move /0 -> /3",
                "move /1 -> /4"
            ]
        );
        Ok(())
    }

    /// A member whose key is respelled at its destination, or renamed to a key with escapes,
    /// did not move token for token, so it stays inside the addition that shows its new key;
    /// spelled alike, it moves. Beside a member that does move, it stays an addition of its
    /// own, under the container the move splits.
    #[test]
    fn a_member_with_a_respelled_key_never_moves() -> eyre::Result<()> {
        let old = r#"{"draft": {"title": {"id": 17}}, "done": []}"#;
        // The escape is written out here, so the source holds the six characters it is.
        let respelled = format!(r#"{{"t{}u0069tle": {{"id": 17}}}}"#, '\\');
        let new = format!(r#"{{"draft": {{}}, "done": [{respelled}]}}"#);
        assert_eq!(
            described(old, &new)?,
            [
                r#"remove /draft/title {"id": 17}"#.to_owned(),
                format!("add /done/0 {respelled}"),
            ]
        );
        let renamed = r#"{"draft": {"name": {"id": 17}}, "done": []}"#;
        assert_eq!(
            described(renamed, &new)?,
            [
                r#"remove /draft/name {"id": 17}"#.to_owned(),
                format!("add /done/0 {respelled}"),
            ]
        );
        let plain = r#"{"draft": {}, "done": [{"title": {"id": 17}}]}"#;
        assert_eq!(
            described(old, plain)?,
            [
                "container new /done/0",
                "move /draft/title -> /done/0/title"
            ]
        );

        let old = r#"{"draft": {"title": 17, "keep": 42}, "done": []}"#;
        let new = format!(
            r#"{{"draft": {{}}, "done": [{{"t{}u0069tle": 17, "keep": 42}}]}}"#,
            '\\'
        );
        assert_eq!(
            described(old, &new)?,
            [
                "remove /draft/title 17",
                "container new /done/0",
                "add /done/0/title 17",
                "move /draft/keep -> /done/0/keep",
            ]
        );
        Ok(())
    }

    /// A move compares tokens, not text: a value laid out anew where it went still moves, and
    /// the move names the containers it went between.
    #[test]
    fn a_move_laid_out_anew_is_a_move() -> eyre::Result<()> {
        let old = r#"{"draft": [{"t": "a", "tags": [1, 2]}], "done": []}"#;
        let new = indoc! {r#"
            {
              "draft": [],
              "done": [
                {
                  "t": "a",
                  "tags": [
                    1,
                    2
                  ]
                }
              ]
            }
        "#};
        let diff = diff_json(old, new)?;
        assert_eq!(describe(old, new, &diff), ["move /draft/0 -> /done/0"]);
        let [
            DataEdit::Move {
                old_container,
                new_container,
                ..
            },
        ] = diff.edits.as_slice()
        else {
            eyre::bail!("expected one move, got {:?}", diff.edits);
        };
        assert_eq!(
            &old[old_container.bytes.clone()],
            r#"[{"t": "a", "tags": [1, 2]}]"#
        );
        let open = new.find(r#""done": ["#).map(|at| at + r#""done": "#.len());
        let close = new.rfind(']').map(|at| at + 1);
        assert_eq!(Some(new_container.bytes.start), open);
        assert_eq!(Some(new_container.bytes.end), close);
        let key = |holder: &Holder| holder.key.clone().unwrap_or_default();
        assert_eq!(&old[key(old_container)], r#""draft""#);
        assert_eq!(&new[key(new_container)], r#""done""#);
        Ok(())
    }

    /// A move names the key of each container it went between, found from the whole removal
    /// or addition at its end or from the value it lies inside.
    #[test]
    fn a_move_names_its_containers_keys() -> eyre::Result<()> {
        let old = r#"{"draft": {"entries": [42]}, "done": []}"#;
        let new = r#"{"draft": {"entries": []}, "done": [{"items": [42, 43]}]}"#;
        let diff = diff_json(old, new)?;
        let keys = diff.edits.iter().find_map(|edit| match edit {
            DataEdit::Move {
                old_container,
                new_container,
                ..
            } => Some((old_container.key.clone()?, new_container.key.clone()?)),
            _ => None,
        });
        let Some((before, after)) = keys else {
            eyre::bail!(
                "expected a move with keyed containers, got {:?}",
                diff.edits
            );
        };
        assert_eq!((&old[before], &new[after]), (r#""entries""#, r#""items""#));
        Ok(())
    }

    /// Where the alignment compares two releases in place, an entry copied into an inserted
    /// release does not move out of the reordered one, and nothing moves between arrays; a
    /// value compared in place keeps its edits though a copy of its old version is added.
    #[test]
    fn the_alignment_stays_authoritative() -> eyre::Result<()> {
        let old = indoc! {r#"
            {"releases": [
              {"version": "v2", "entries": [{"t": "a"}, {"t": "b"}, {"t": "c"}]},
              {"version": "v1", "entries": [{"t": "z"}]},
              {"version": "v0", "entries": []}
            ]}
        "#};
        let new = indoc! {r#"
            {"releases": [
              {"version": "v2", "entries": [{"t": "c"}, {"t": "b"}, {"t": "a"}]},
              {"version": "v1", "entries": [{"t": "z"}]},
              {"version": "v0.5", "entries": [{"t": "a"}]},
              {"version": "v0", "entries": []}
            ]}
        "#};
        let lines = described(old, new)?;
        for line in &lines {
            if let Some(paths) = line.strip_prefix("move ") {
                let (from, to) = paths.split_once(" -> ").unwrap_or_default();
                let parent =
                    |path: &str| path.rsplit_once('/').map(|(parent, _)| parent.to_owned());
                assert_eq!(parent(from), parent(to), "a move within its array: {line}");
                assert!(
                    !line.contains("/releases/0/entries/0 ->"),
                    "a has a copy: {line}"
                );
            }
        }
        assert!(
            lines.contains(
                &r#"add /releases/2 {"version": "v0.5", "entries": [{"t": "a"}]}"#.to_owned()
            ),
            "{lines:#?}"
        );

        assert_eq!(
            described(
                r#"{"items": [{"id": 1, "v": "x"}]}"#,
                r#"{"items": [{"id": 1, "v": "y"}], "copy": {"id": 1, "v": "x"}}"#
            )?,
            [
                r#"replace /items/0/v "x" -> /items/0/v "y""#,
                r#"add /copy {"id": 1, "v": "x"}"#,
            ]
        );
        Ok(())
    }

    /// Past its allowance the pass leaves the path comparison's edits as they are, and with
    /// enough it gives the same edits every time.
    #[test]
    fn past_the_allowance_the_edits_stand() -> eyre::Result<()> {
        let baseline = by_path(UNRELEASED, RELEASED)?;
        for moves in [0, 1, 10, 40] {
            let limits = Limits {
                moves,
                ..Limits::default()
            };
            let diff = diff_json_within(UNRELEASED, RELEASED, &limits)?;
            assert_eq!(diff.edits, baseline, "an allowance of {moves}");
        }
        let first = diff_json(UNRELEASED, RELEASED)?;
        assert_ne!(first.edits, baseline);
        for _ in 0..3 {
            assert_eq!(diff_json(UNRELEASED, RELEASED)?, first);
        }
        Ok(())
    }

    /// The edits the pass makes count towards the comparison's output budget: with only enough
    /// for the comparison's own edits, the pass stops and they stand, without moves.
    #[test]
    fn past_the_output_budget_the_edits_stand() -> eyre::Result<()> {
        let within = |output| {
            let limits = Limits {
                output,
                ..Limits::default()
            };
            diff_json_within(UNRELEASED, RELEASED, &limits)
        };
        // The least output the comparison's own edits fit in.
        let (mut least, mut ample) = (0, 1 << 20);
        while least < ample {
            let middle = least + (ample - least) / 2;
            if within(middle).is_ok() {
                ample = middle;
            } else {
                least = middle + 1;
            }
        }
        assert_eq!(within(least)?.edits, by_path(UNRELEASED, RELEASED)?);
        assert_eq!(within(1 << 20)?, diff_json(UNRELEASED, RELEASED)?);
        Ok(())
    }

    /// A wide array of one repeated entry, and one of distinct entries, released whole, pair
    /// quickly: the repeated entries never move, and each distinct one does.
    #[test]
    fn wide_releases_pair_quickly() -> eyre::Result<()> {
        let release = |entries: &[String]| {
            let entries = entries.join(", ");
            (
                format!(r#"{{"unreleased": [{entries}]}}"#),
                formatdoc! {r#"
                    {{"unreleased": [], "releases": [{{"version": "v1", "entries": [{entries}]}}]}}
                "#},
            )
        };
        let started = Instant::now();
        let (old, new) = release(&vec![r#"{"t": 1}"#.to_owned(); 100_000]);
        let diff = diff_json(&old, &new)?;
        assert!(
            !diff
                .edits
                .iter()
                .any(|edit| matches!(edit, DataEdit::Move { .. })),
            "a repeated entry never moves"
        );
        let distinct: Vec<String> = (0..50_000).map(|at| format!(r#"{{"t": {at}}}"#)).collect();
        let (old, new) = release(&distinct);
        let diff = diff_json(&old, &new)?;
        let moves = diff
            .edits
            .iter()
            .filter(|edit| matches!(edit, DataEdit::Move { .. }))
            .count();
        assert_eq!(moves, 50_000);
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "took {:?}",
            started.elapsed()
        );
        Ok(())
    }
}
