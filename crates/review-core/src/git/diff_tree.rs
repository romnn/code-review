//! The changed entries between two trees.

use serde::{Deserialize, Serialize};

use crate::ids::ObjectId;

/// A git tree entry mode, such as `100644`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FileMode(u32);

/// What kind of object a tree entry holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryType {
    /// A regular file, executable or not.
    File,
    /// A symbolic link; its blob is the link target.
    Symlink,
    /// A submodule commit.
    Submodule,
    /// Anything else git may report.
    Other,
}

impl FileMode {
    /// The mode `bits` stand for.
    pub(super) fn new(bits: u32) -> Self {
        Self(bits)
    }

    /// Returns the kind of object this mode describes.
    #[must_use]
    pub fn entry_type(self) -> EntryType {
        match self.0 & 0o170_000 {
            0o100_000 => EntryType::File,
            0o120_000 => EntryType::Symlink,
            0o160_000 => EntryType::Submodule,
            _ => EntryType::Other,
        }
    }

    /// Returns the raw octal value.
    #[must_use]
    pub fn bits(self) -> u32 {
        self.0
    }
}

impl std::fmt::Display for FileMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{:06o}", self.0)
    }
}

/// How git classified a changed entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ChangeStatus {
    /// The entry is new.
    Added,
    /// The entry was removed.
    Deleted,
    /// Content or mode changed in place.
    Modified,
    /// The entry changed type, for example from a file to a symlink.
    TypeChanged,
    /// The entry moved to a new path, with git's similarity score in percent.
    Renamed {
        /// Git's similarity score, 0 to 100.
        similarity: u8,
    },
}

/// One side of a changed entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RawSide {
    /// The repository-relative path, escaped when it is not UTF-8, as in `men\xfc.txt`.
    pub path: String,
    /// The tree entry mode.
    pub mode: FileMode,
    /// The object ID.
    pub oid: ObjectId,
}

/// One changed entry between two trees.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct RawChange {
    /// The entry before, absent for an addition.
    pub old: Option<RawSide>,
    /// The entry after, absent for a deletion.
    pub new: Option<RawSide>,
    /// Git's classification.
    pub status: ChangeStatus,
}
