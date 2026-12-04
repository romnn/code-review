//! Compares two read documents value by value into [`DataEdit`]s.

use std::collections::HashMap;

use super::align::{Budget, Element, align};
use super::json::{Document, Member, Shape, Value};
use super::{DataEdit, DataPath, Fallback, Limits, Location, PathPart};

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
        let mut comparison = Comparison {
            old,
            new,
            budget: &budget,
            old_path: Vec::new(),
            new_path: Vec::new(),
            edits: Vec::new(),
        };
        comparison.value(&old.root, &new.root, None, None);
        let edits = comparison.edits;
        if budget.exceeded() {
            return Err(Fallback::TooComplex);
        }
        Ok(edits)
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

    /// Where `value` is, at the current path of `version`, with `member`'s key if it is one.
    fn locate(&self, version: Version, value: &Value, member: Option<&Member>) -> Location {
        let path = match version {
            Version::Old => &self.old_path,
            Version::New => &self.new_path,
        };
        self.budget.spend_steps(path.len());
        Location {
            path: DataPath::from(path.clone()),
            bytes: value.bytes.clone(),
            key: member.map(|member| member.key_bytes.clone()),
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
                self.edits.push(DataEdit::Replace {
                    old: self.locate(Version::Old, old, old_member),
                    new: self.locate(Version::New, new, new_member),
                });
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
            let old_order = self.member_locations(Version::Old, &old_kept);
            let new_order = self.member_locations(Version::New, &new_kept);
            self.edits.push(DataEdit::KeyOrder {
                path: DataPath::from(self.new_path.clone()),
                old: old_order,
                new: new_order,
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
                self.edits.push(DataEdit::Add {
                    new: self.locate(Version::New, &new_member.value, Some(new_member)),
                });
                self.new_path.pop();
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
                self.edits.push(DataEdit::Replace {
                    old: self.locate(Version::Old, &old_member.value, Some(old_member)),
                    new: self.locate(Version::New, &new_member.value, Some(new_member)),
                });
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
            self.edits.push(DataEdit::Remove {
                old: self.locate(Version::Old, &member.value, Some(member)),
            });
            self.old_path.pop();
        }
    }

    /// Where each of `members` of the object at the current path of `version` is.
    fn member_locations(&mut self, version: Version, members: &[&Member]) -> Vec<Location> {
        members
            .iter()
            .map(|member| {
                self.path_mut(version)
                    .push(PathPart::Key(member.key.clone()));
                let location = self.locate(version, &member.value, Some(member));
                self.path_mut(version).pop();
                location
            })
            .collect()
    }

    fn path_mut(&mut self, version: Version) -> &mut Vec<PathPart> {
        match version {
            Version::Old => &mut self.old_path,
            Version::New => &mut self.new_path,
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
                self.edits.push(DataEdit::Remove {
                    old: self.locate(Version::Old, value, None),
                });
                self.old_path.pop();
            }
            for (index, value) in hunk.after.clone().zip(new_gap) {
                self.new_path.push(PathPart::Index(index));
                self.edits.push(DataEdit::Add {
                    new: self.locate(Version::New, value, None),
                });
                self.new_path.pop();
            }
        }
    }
}

/// Which version a path or a location belongs to.
#[derive(Debug, Clone, Copy)]
enum Version {
    Old,
    New,
}
