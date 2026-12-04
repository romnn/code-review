//! Compares two read documents value by value into [`DataEdit`]s.

use std::collections::HashMap;

use super::align::{Anchor, Budget, Element, align, longest_increasing};
use super::json::{Document, Member, Shape, Value};
use super::{DataEdit, DataPath, Fallback, Key, Limits, Location, PathPart};

/// The state of one comparison.
pub(super) struct Comparison<'d> {
    old: &'d Document<'d>,
    new: &'d Document<'d>,
    budget: &'d Budget,
    old_path: Vec<PathPart>,
    new_path: Vec<PathPart>,
    edits: Vec<DataEdit>,
}

impl<'d> Comparison<'d> {
    /// Compares `old` with `new` within `limits`.
    pub fn run(
        old: &'d Document<'d>,
        new: &'d Document<'d>,
        limits: &Limits,
    ) -> Result<Vec<DataEdit>, Fallback> {
        let budget = Budget::new(limits);
        let mut comparison = Comparison::new(old, new, &budget);
        comparison.value(&old.root, &new.root, None, None);
        let edits = comparison.edits;
        if budget.exceeded() {
            return Err(Fallback::TooComplex);
        }
        Ok(edits)
    }

    fn new(old: &'d Document<'d>, new: &'d Document<'d>, budget: &'d Budget) -> Self {
        Comparison {
            old,
            new,
            budget,
            old_path: Vec::new(),
            new_path: Vec::new(),
            edits: Vec::new(),
        }
    }

    fn element(&self, document: &'d Document<'d>, value: &'d Value) -> Element<'d> {
        Element {
            document,
            value,
            budget: self.budget,
        }
    }

    /// Whether `old` and `new` have the same tokens, so they differ at most in whitespace.
    fn same(&self, old: &'d Value, new: &'d Value) -> bool {
        self.element(self.old, old) == self.element(self.new, new)
    }

    /// Charges the output budget for one more edit, its slot and the `bytes` it copies, before
    /// it is made; returns whether it fits.
    ///
    /// Past the budget the comparison falls back, so it makes no more edits.
    fn fits(&self, bytes: usize) -> bool {
        self.budget
            .spend_output(size_of::<DataEdit>().saturating_add(bytes))
    }

    /// Lists `value`, at the current new path, as added; returns whether it fit the output
    /// budget.
    fn add(&mut self, value: &Value, member: Option<&Member>) -> bool {
        if !self.fits(path_bytes(&self.new_path)) {
            return false;
        }
        let new = self.locate(Version::New, value, member);
        self.edits.push(DataEdit::Add { new });
        true
    }

    /// Lists `value`, at the current old path, as removed; returns whether it fit the output
    /// budget.
    fn remove(&mut self, value: &Value, member: Option<&Member>) -> bool {
        if !self.fits(path_bytes(&self.old_path)) {
            return false;
        }
        let old = self.locate(Version::Old, value, member);
        self.edits.push(DataEdit::Remove { old });
        true
    }

    /// Lists `old`, at the current old path, as replaced by `new`, at the current new path;
    /// returns whether it fit the output budget.
    fn replace(
        &mut self,
        (old, old_member): (&Value, Option<&Member>),
        (new, new_member): (&Value, Option<&Member>),
    ) -> bool {
        let bytes = path_bytes(&self.old_path).saturating_add(path_bytes(&self.new_path));
        if !self.fits(bytes) {
            return false;
        }
        let old = self.locate(Version::Old, old, old_member);
        let new = self.locate(Version::New, new, new_member);
        self.edits.push(DataEdit::Replace { old, new });
        true
    }

    /// Where `value` is, at the current path of `version`, with `member`'s key if it is one.
    fn locate(&self, version: Version, value: &Value, member: Option<&Member>) -> Location {
        Location {
            path: DataPath::from(self.path(version).clone()),
            bytes: value.bytes.clone(),
            key: member.map(|member| member.key_bytes.clone()),
        }
    }

    fn path(&self, version: Version) -> &Vec<PathPart> {
        match version {
            Version::Old => &self.old_path,
            Version::New => &self.new_path,
        }
    }

    /// Whether the comparison spent its budget, so it stops and falls back.
    fn spent(&self) -> bool {
        self.budget.exceeded()
    }

    /// Compares the value at the current old path with the one at the current new path, the
    /// values of `old_member` and `new_member` when they are object members.
    fn value(
        &mut self,
        old: &'d Value,
        new: &'d Value,
        old_member: Option<&'d Member>,
        new_member: Option<&'d Member>,
    ) {
        if self.spent() || self.same(old, new) {
            return;
        }
        match (&old.shape, &new.shape) {
            (Shape::Object(old_members), Shape::Object(new_members)) => {
                self.object(old_members, new_members);
            }
            (Shape::Array(old_elements), Shape::Array(new_elements)) => {
                self.array(old_elements, new_elements);
            }
            _ => {
                self.replace((old, old_member), (new, new_member));
            }
        }
    }

    /// Matches members by their decoded key and lists them in the new order, each removed
    /// member after the old member before it.
    fn object(&mut self, old: &'d [Member], new: &'d [Member]) {
        let old_index: HashMap<&str, usize> = old
            .iter()
            .enumerate()
            .map(|(index, member)| (member.key.as_str(), index))
            .collect();
        let new_index: HashMap<&str, usize> = new
            .iter()
            .enumerate()
            .map(|(index, member)| (member.key.as_str(), index))
            .collect();
        let old_kept: Vec<&Member> = old
            .iter()
            .filter(|member| new_index.contains_key(member.key.as_str()))
            .collect();
        let new_kept: Vec<&Member> = new
            .iter()
            .filter(|member| old_index.contains_key(member.key.as_str()))
            .collect();
        let reordered = old_kept
            .iter()
            .zip(&new_kept)
            .any(|(old_member, new_member)| old_member.key != new_member.key);
        if reordered {
            let keys_bytes = |members: &[&Member]| {
                members
                    .iter()
                    .map(|member| size_of::<Key>().saturating_add(member.key.len()))
                    .fold(0, usize::saturating_add)
            };
            let bytes = path_bytes(&self.new_path)
                .saturating_add(keys_bytes(&old_kept))
                .saturating_add(keys_bytes(&new_kept));
            if !self.fits(bytes) {
                return;
            }
            let (old_stays, new_stays) = in_order(&old_kept, &new_kept);
            self.edits.push(DataEdit::KeyOrder {
                path: DataPath::from(self.new_path.clone()),
                old: keys(&old_kept, &old_stays),
                new: keys(&new_kept, &new_stays),
            });
        }

        let mut removed_up_to = 0;
        for new_member in new {
            if self.spent() {
                return;
            }
            let key = PathPart::Key(new_member.key.clone());
            let Some(&old_at) = old_index.get(new_member.key.as_str()) else {
                self.new_path.push(key);
                let fits = self.add(&new_member.value, Some(new_member));
                self.new_path.pop();
                if !fits {
                    return;
                }
                continue;
            };
            self.removals(old, &new_index, removed_up_to..old_at);
            removed_up_to = removed_up_to.max(old_at + 1);
            let Some(old_member) = old.get(old_at) else {
                continue;
            };
            self.old_path.push(key.clone());
            self.new_path.push(key);
            let old_spelling = self.old.source.get(old_member.key_bytes.clone());
            let new_spelling = self.new.source.get(new_member.key_bytes.clone());
            if old_spelling == new_spelling {
                self.value(
                    &old_member.value,
                    &new_member.value,
                    Some(old_member),
                    Some(new_member),
                );
            } else {
                // The same key spelled with other escapes replaces its member, so the respelling
                // shows although the data is equal.
                self.replace(
                    (&old_member.value, Some(old_member)),
                    (&new_member.value, Some(new_member)),
                );
            }
            self.old_path.pop();
            self.new_path.pop();
        }
        self.removals(old, &new_index, removed_up_to..old.len());
    }

    /// Lists the old members in `range` whose keys the new object lacks as removed.
    fn removals(
        &mut self,
        old: &[Member],
        new_index: &HashMap<&str, usize>,
        range: std::ops::Range<usize>,
    ) {
        for member in old.get(range).unwrap_or_default() {
            if self.spent() {
                return;
            }
            if new_index.contains_key(member.key.as_str()) {
                continue;
            }
            self.old_path.push(PathPart::Key(member.key.clone()));
            let fits = self.remove(&member.value, Some(member));
            self.old_path.pop();
            if !fits {
                return;
            }
        }
    }

    /// Aligns the elements of two arrays by a sequence diff over equal elements.
    ///
    /// A gap of one old and one new element compares the two in place: two objects or two
    /// arrays inside, anything else as a replacement.
    /// Any other gap is removals and additions, since pairing its elements by similarity would
    /// be a guess.
    fn array(&mut self, old: &'d [Value], new: &'d [Value]) {
        let old_elements: Vec<Element<'d>> = old
            .iter()
            .map(|value| self.element(self.old, value))
            .collect();
        let new_elements: Vec<Element<'d>> = new
            .iter()
            .map(|value| self.element(self.new, value))
            .collect();
        let hunks = align(&old_elements, &new_elements, self.budget);
        for hunk in hunks {
            if self.spent() {
                return;
            }
            let (old_gap, new_gap) = (
                old.get(hunk.before.clone()).unwrap_or_default(),
                new.get(hunk.after.clone()).unwrap_or_default(),
            );
            if let ([old_value], [new_value]) = (old_gap, new_gap) {
                self.old_path.push(PathPart::Index(hunk.before.start));
                self.new_path.push(PathPart::Index(hunk.after.start));
                self.value(old_value, new_value, None, None);
                self.old_path.pop();
                self.new_path.pop();
                continue;
            }
            for (index, value) in hunk.before.clone().zip(old_gap) {
                self.old_path.push(PathPart::Index(index));
                let fits = self.remove(value, None);
                self.old_path.pop();
                if !fits {
                    return;
                }
            }
            for (index, value) in hunk.after.clone().zip(new_gap) {
                self.new_path.push(PathPart::Index(index));
                let fits = self.add(value, None);
                self.new_path.pop();
                if !fits {
                    return;
                }
            }
        }
    }
}

/// Which of the kept members `old` and `new`, the same keys in each version's order, keep their
/// place: those of a longest run of keys in the same order in both, so the others are the
/// fewest that moved.
///
/// Returns a flag per member of each, in its order.
fn in_order(old: &[&Member], new: &[&Member]) -> (Vec<bool>, Vec<bool>) {
    let old_at: HashMap<&str, usize> = old
        .iter()
        .enumerate()
        .map(|(at, member)| (member.key.as_str(), at))
        .collect();
    let anchors: Vec<Anchor> = new
        .iter()
        .enumerate()
        .filter_map(|(new_at, member)| {
            Some(Anchor {
                old: *old_at.get(member.key.as_str())?,
                new: new_at,
            })
        })
        .collect();
    let (mut old_stays, mut new_stays) = (vec![false; old.len()], vec![false; new.len()]);
    for anchor in longest_increasing(&anchors) {
        if let Some(stays) = old_stays.get_mut(anchor.old) {
            *stays = true;
        }
        if let Some(stays) = new_stays.get_mut(anchor.new) {
            *stays = true;
        }
    }
    (old_stays, new_stays)
}

/// The keys of `members`, in their order, each moved unless `stays` says it kept its place.
fn keys(members: &[&Member], stays: &[bool]) -> Vec<Key> {
    members
        .iter()
        .zip(stays)
        .map(|(member, &stays)| Key {
            name: member.key.clone(),
            bytes: member.key_bytes.clone(),
            moved: !stays,
        })
        .collect()
}

/// The bytes a copy of `path` holds: its steps and their keys' text.
fn path_bytes(path: &[PathPart]) -> usize {
    path.iter()
        .map(|part| {
            let key = match part {
                PathPart::Key(key) => key.len(),
                PathPart::Index(_) => 0,
            };
            size_of::<PathPart>().saturating_add(key)
        })
        .fold(0, usize::saturating_add)
}

/// Which version a path or a location belongs to.
#[derive(Debug, Clone, Copy)]
enum Version {
    Old,
    New,
}

#[cfg(test)]
mod tests {
    use super::super::json::read;
    use super::super::{DataEdit, Fallback, Limits};
    use super::{Budget, Comparison};
    use crate::view::Side;

    /// Once an edit no longer fits the output budget, the comparison makes no more: a long
    /// run of changes under a long key holds no more edits than the budget pays for, however
    /// many more there are.
    #[test]
    fn edits_stop_at_the_output_budget() -> Result<(), Fallback> {
        let limits = Limits {
            output: 1 << 12,
            ..Limits::default()
        };
        let key = "k".repeat(1 << 10);
        let document =
            |digit: &str| format!(r#"{{"{key}": [{}]}}"#, vec![digit; 100_000].join(","));
        let (old, new) = (document("0"), document("1"));
        let (old, new) = (
            read(&old, Side::Base, &limits)?,
            read(&new, Side::Head, &limits)?,
        );
        let budget = Budget::new(&limits);
        let mut comparison = Comparison::new(&old, &new, &budget);
        comparison.value(&old.root, &new.root, None, None);
        assert!(budget.exceeded(), "the comparison falls back");
        let held = comparison.edits.len() * size_of::<DataEdit>();
        assert!(held <= limits.output, "{} edits", comparison.edits.len());
        Ok(())
    }
}
