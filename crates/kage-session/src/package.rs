//! What packages keep in a session: fields of its turns, and values of
//! their own. Both are [`Custom`] entries, so a rewind drops the ones
//! after its target and a fork copies the ones before.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use kage_core::MessageId;
use kage_core::protocol::{RunStopped, TurnField};
use serde::{Deserialize, Serialize};

use crate::{Custom, EntryId, SessionEntry, SessionTree};

const TURN_FIELD_KIND: &str = "kage:turn_field";
const RUN_STOPPED_KIND: &str = "kage:run_stopped";
const VALUE_KIND: &str = "kage:package_value";

/// The values packages keep in a session, by package and name.
pub type PackageValues = BTreeMap<String, BTreeMap<String, String>>;

/// A field a package set on a turn, or removed with an empty text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldChange {
    /// The last message of the turn.
    pub turn: MessageId,
    /// When the turn ended. A turn without a reply has no message that
    /// tells.
    pub at: DateTime<Utc>,
    /// The field.
    #[serde(flatten)]
    pub field: TurnField,
}

/// A value a package set, or removed with `None`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageValue {
    /// The package it belongs to.
    pub package: String,
    /// What the package calls it.
    pub name: String,
    /// The value, or `None` to remove it.
    pub value: Option<String>,
}

impl PackageValue {
    /// The entry that records this change.
    #[must_use]
    pub fn entry(&self) -> SessionEntry {
        custom(VALUE_KIND, self)
    }

    /// The change `entry` records, if it is one.
    #[must_use]
    pub fn of(entry: &SessionEntry) -> Option<Self> {
        match entry {
            SessionEntry::Custom(custom) => read(custom, VALUE_KIND),
            _ => None,
        }
    }

    /// Make this change to `values`.
    pub fn apply(self, values: &mut PackageValues) {
        let of_package = values.entry(self.package).or_default();
        match self.value {
            Some(value) => {
                of_package.insert(self.name, value);
            }
            None => {
                of_package.remove(&self.name);
            }
        }
    }
}

impl FieldChange {
    /// The entry that records this change.
    #[must_use]
    pub fn entry(&self) -> SessionEntry {
        custom(TURN_FIELD_KIND, self)
    }

    /// The change `entry` records, if it is one.
    #[must_use]
    pub fn of(entry: &SessionEntry) -> Option<Self> {
        match entry {
            SessionEntry::Custom(custom) => Self::of_custom(custom),
            _ => None,
        }
    }

    pub(crate) fn of_custom(custom: &Custom) -> Option<Self> {
        read(custom, TURN_FIELD_KIND)
    }
}

/// The entry that records `stopped`.
#[must_use]
pub fn run_stopped_entry(stopped: &RunStopped) -> SessionEntry {
    custom(RUN_STOPPED_KIND, stopped)
}

pub(crate) fn run_stopped(custom: &Custom) -> Option<RunStopped> {
    read(custom, RUN_STOPPED_KIND)
}

/// The fields of the turn whose last message is `turn`, at the head of
/// `tree`.
#[must_use]
pub fn turn_fields(tree: &SessionTree, turn: MessageId) -> Vec<TurnField> {
    let mut fields = Vec::new();
    for entry in tree.ancestry(tree.head()) {
        if let Some(change) = FieldChange::of(entry)
            && change.turn == turn
        {
            change.field.put(&mut fields);
        }
    }
    fields
}

/// The values packages keep at the head of `tree`.
#[must_use]
pub fn package_values(tree: &SessionTree) -> PackageValues {
    let mut values = PackageValues::new();
    for entry in tree.ancestry(tree.head()) {
        if let Some(value) = PackageValue::of(entry) {
            value.apply(&mut values);
        }
    }
    values
}

fn custom(kind: &str, data: &impl Serialize) -> SessionEntry {
    SessionEntry::Custom(Custom {
        id: EntryId::new(),
        ts: Utc::now(),
        kind: kind.to_owned(),
        data: serde_json::to_value(data).expect("names and texts are JSON"),
    })
}

fn read<T: for<'de> Deserialize<'de>>(custom: &Custom, kind: &str) -> Option<T> {
    let data = (custom.kind == kind).then_some(&custom.data)?;
    T::deserialize(data).ok()
}
