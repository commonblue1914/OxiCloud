//! Where an item ends up, and what it takes the place of.
//!
//! A move, a rename and a copy onto a taken name are one change: the item
//! that held the name is set aside and the other one takes the name. Split
//! into "delete, then move, then rename", any later step can fail after the
//! first one has already lost the user's data. These types carry the whole
//! change to the repository, which applies it in one transaction.

use uuid::Uuid;

use super::name_conflict::NameKind;
use super::path_service::normalize_storage_name;

/// The parent folder of an item after a relocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentChange {
    /// Stay in the current folder (a plain rename).
    Keep,
    /// Go to this folder. `None` is no folder at all: for a folder that is
    /// reserved to drive roots and the database refuses it, a file may have
    /// none.
    To(Option<String>),
}

/// A new folder, a new name, or both, applied as one change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relocation {
    pub parent: ParentChange,
    /// `None` keeps the current name.
    pub name: Option<String>,
}

impl Relocation {
    pub fn to_folder(parent_id: Option<String>) -> Self {
        Self {
            parent: ParentChange::To(parent_id),
            name: None,
        }
    }

    pub fn renamed(name: impl Into<String>) -> Self {
        Self {
            parent: ParentChange::Keep,
            name: Some(name.into()),
        }
    }

    /// An exact spot: this folder, under this name.
    pub fn at(parent_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            parent: ParentChange::To(Some(parent_id.into())),
            name: Some(name.into()),
        }
    }
}

/// What happens to an item that another one takes the place of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplacedFate {
    /// Kept in the trash, with its versions.
    Trash,
    /// Gone. Only for servers that run without a trash.
    Delete,
}

/// A stored item that gives up its spot to the item being moved or copied.
///
/// `parent_id` and `name` are the spot it was seen at. The repository
/// refuses to touch an item that is no longer there, so a rename that
/// happens in between cannot cost anybody a file. `parent_id` is not
/// optional: a drive's top folder has no parent, and nothing may take its
/// place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Displaced {
    pub kind: NameKind,
    pub id: Uuid,
    pub parent_id: Uuid,
    pub name: String,
    pub fate: DisplacedFate,
}

impl Displaced {
    /// Whether (`parent_id`, `name`) is the spot this item was seen at.
    /// Asked of the item before it goes, and of the one that took its
    /// place: anything else would empty one spot to fill another.
    pub fn sits_at(&self, parent_id: Option<Uuid>, name: &str) -> bool {
        // Old rows may still hold a decomposed name, while everything read
        // through an entity is NFC.
        parent_id == Some(self.parent_id)
            && normalize_storage_name(name) == normalize_storage_name(&self.name)
    }
}
