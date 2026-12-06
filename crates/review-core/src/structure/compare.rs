//! Compares two read documents value by value into [`DataEdit`]s.

use std::collections::HashMap;

use super::align::{Budget, Element, align};
use super::tree::{Document, Member, Shape, Spelled, Value};
use super::{DataEdit, DataFormat, DataPath, Fallback, Key, Location, PathPart};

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
    /// Compares `old` with `new` within `budget`, which keeps what the edits spent.
    pub fn run(
        old: &'d Document<'d>,
        new: &'d Document<'d>,
        budget: &'d Budget,
    ) -> Result<Vec<DataEdit>, Fallback> {
        let mut comparison = Comparison::new(old, new, budget);
        match (&old.root.shape, &new.root.shape) {
            (Shape::Array(old_documents), Shape::Array(new_documents))
                if old.format == DataFormat::Yaml =>
            {
                comparison.documents(&old.root, &new.root, old_documents, new_documents);
            }
            _ => comparison.value(&old.root, &new.root, None, None),
        }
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

    /// Charges the output budget for the fragments of `locations`, once they are found;
    /// returns whether they fit.
    fn holds(&self, locations: &[&Location]) -> bool {
        let fragments = locations
            .iter()
            .map(|location| location.fragments.len())
            .fold(0, usize::saturating_add);
        self.budget.spend_output(fragment_bytes(fragments))
    }

    /// Lists `value`, at the current new path, as added; returns whether it fit the output
    /// budget.
    fn add(&mut self, value: &Value, member: Option<&Member>) -> bool {
        if !self.fits(path_bytes(&self.new_path)) {
            return false;
        }
        let new = self.locate(Version::New, value, member);
        if !self.holds(&[&new]) {
            return false;
        }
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
        if !self.holds(&[&old]) {
            return false;
        }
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
        if !self.holds(&[&old, &new]) {
            return false;
        }
        self.edits.push(DataEdit::Replace { old, new });
        true
    }

    /// Where `value` is, at the current path of `version`, with `member`'s key if it is one,
    /// and the stretches that declare it.
    fn locate(&self, version: Version, value: &Value, member: Option<&Member>) -> Location {
        Location {
            path: DataPath::from(self.path(version).clone()),
            bytes: value.bytes.clone(),
            key: member.map(|member| member.declared.clone()),
            fragments: self.document(version).fragments(value, member),
        }
    }

    fn path(&self, version: Version) -> &Vec<PathPart> {
        match version {
            Version::Old => &self.old_path,
            Version::New => &self.new_path,
        }
    }

    fn document(&self, version: Version) -> &'d Document<'d> {
        match version {
            Version::Old => self.old,
            Version::New => self.new,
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
            let (old_keys, new_keys) = (keys(self.old, &old_kept), keys(self.new, &new_kept));
            let fragments = old_keys
                .iter()
                .chain(&new_keys)
                .map(|key| key.fragments.len())
                .fold(0, usize::saturating_add);
            if !self.budget.spend_output(fragment_bytes(fragments)) {
                return;
            }
            self.edits.push(DataEdit::KeyOrder {
                path: DataPath::from(self.new_path.clone()),
                old: old_keys,
                new: new_keys,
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
            if same_spelling(self.old, old_member, self.new, new_member) {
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

    /// Compares two YAML streams, `old_stream` holding the documents `old` and `new_stream`
    /// the documents `new`, as a PDF's pages pair.
    ///
    /// Documents with equal data anchor each other in order, through the sequence diff over
    /// equal documents.
    /// Between two anchors, or before the first or after the last, the documents left pair by
    /// position where both versions have as many, each pair compared in place by path, so a
    /// value changed in one document of several shows at its path; where the counts differ,
    /// they are removed and added whole.
    /// A pair by position compares its documents by path as any two values at one path are
    /// compared, even where they describe unrelated things; which hunks approve still depends
    /// on coverage.
    /// Matching documents by identity, such as a Kubernetes `kind` and `metadata.name`, would
    /// be a guess.
    fn documents(
        &mut self,
        old_stream: &'d Value,
        new_stream: &'d Value,
        old: &'d [Value],
        new: &'d [Value],
    ) {
        if self.spent() || self.same(old_stream, new_stream) {
            return;
        }
        self.elements(old, new, |old_gap, new_gap| old_gap == new_gap);
    }

    /// Aligns the elements of two arrays by a sequence diff over equal elements.
    ///
    /// A gap of one old and one new element compares the two in place: two objects or two
    /// arrays inside, anything else as a replacement.
    /// Any other gap is removals and additions, since pairing its elements by similarity would
    /// be a guess.
    fn array(&mut self, old: &'d [Value], new: &'d [Value]) {
        self.elements(old, new, |old_gap, new_gap| old_gap == 1 && new_gap == 1);
    }

    /// Aligns `old` with `new` by a sequence diff over equal elements, comparing the elements
    /// of a gap in place by position when `in_place` accepts its numbers of old and new
    /// elements, and listing every element of any other gap as removed or added.
    fn elements(&mut self, old: &'d [Value], new: &'d [Value], in_place: fn(usize, usize) -> bool) {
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
            if in_place(old_gap.len(), new_gap.len()) {
                let pairs = hunk.before.clone().zip(hunk.after.clone());
                for ((old_at, new_at), (old_value, new_value)) in
                    pairs.zip(old_gap.iter().zip(new_gap))
                {
                    if self.spent() {
                        return;
                    }
                    self.old_path.push(PathPart::Index(old_at));
                    self.new_path.push(PathPart::Index(new_at));
                    self.value(old_value, new_value, None, None);
                    self.old_path.pop();
                    self.new_path.pop();
                }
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

/// Whether `old`'s key, in `old_document`, and `new`'s, in `new_document`, are spelled alike
/// where it matters: a key and value spelled whole, a JSON member or a TOML key-value pair,
/// spells its key once, and a respelling of it shows only if its member is replaced; a TOML
/// table may name its key in several places, or in another's header, and stays compared by
/// its members, so a respelling there is left to the text.
fn same_spelling(
    old_document: &Document<'_>,
    old: &Member,
    new_document: &Document<'_>,
    new: &Member,
) -> bool {
    let whole = |member: &Member| member.value.spelled == Spelled::Whole;
    !(whole(old) && whole(new))
        || old_document.source.get(old.key_bytes.clone())
            == new_document.source.get(new.key_bytes.clone())
}

/// The keys of `members`, of `document`, in their order.
fn keys(document: &Document<'_>, members: &[&Member]) -> Vec<Key> {
    members
        .iter()
        .map(|member| Key {
            name: member.key.clone(),
            bytes: member.key_bytes.clone(),
            value: member.value.bytes.clone(),
            fragments: document.fragments(&member.value, Some(member)),
        })
        .collect()
}

/// The bytes a copy of `path` holds: its steps and their keys' text.
pub(super) fn path_bytes(path: &[PathPart]) -> usize {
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

/// The bytes the `count` fragments of a location or a key hold.
pub(super) fn fragment_bytes(count: usize) -> usize {
    count.saturating_mul(size_of::<std::ops::Range<usize>>())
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
