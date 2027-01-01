//! The items of a transcript and the revision of each.

use std::ops::{Deref, Index, IndexMut};
use std::slice::SliceIndex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::state::TranscriptItem;

/// The transcript items of a session, oldest first. Reading works as on a
/// slice.
///
/// Each item has a revision: a number of its own in the whole process,
/// which is a new one after every change of the item. A view finds the rows
/// to draw again by it. To compare their text instead took most of each
/// frame in a session of 30 MB and kept a second copy of that text: a typed
/// letter took 2.9 ms instead of 0.35 ms, and 10.3 ms instead of 0.55 ms in
/// the static Linux build.
#[derive(Debug, Clone, Default)]
pub struct Items {
    list: Vec<TranscriptItem>,
    revisions: Vec<u64>,
}

fn new_revision() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

impl Items {
    /// The revision of the item at `index`.
    #[must_use]
    pub fn revision(&self, index: usize) -> Option<u64> {
        self.revisions.get(index).copied()
    }

    /// Adds `item` at the end.
    pub fn push(&mut self, item: TranscriptItem) {
        self.list.push(item);
        self.revisions.push(new_revision());
    }

    /// Puts the items of `older` before these.
    pub fn prepend(&mut self, older: Self) {
        self.list.splice(0..0, older.list);
        self.revisions.splice(0..0, older.revisions);
    }

    /// Takes out the item at `index`.
    ///
    /// # Panics
    ///
    /// When there is no such item, as [`Vec::remove`] does.
    pub fn remove(&mut self, index: usize) -> TranscriptItem {
        self.revisions.remove(index);
        self.list.remove(index)
    }

    /// Takes out all items whose index `keep` refuses.
    pub fn retain(&mut self, keep: impl Fn(usize) -> bool) {
        let mut index = 0;
        self.list.retain(|_| {
            index += 1;
            keep(index - 1)
        });
        index = 0;
        self.revisions.retain(|_| {
            index += 1;
            keep(index - 1)
        });
    }

    /// Takes out all items.
    pub fn clear(&mut self) {
        self.list.clear();
        self.revisions.clear();
    }

    /// The item at `index` to change, which gives it a new revision.
    pub fn get_mut(&mut self, index: usize) -> Option<&mut TranscriptItem> {
        let item = self.list.get_mut(index)?;
        self.revisions[index] = new_revision();
        Some(item)
    }

    /// The last item that is `wanted`, to change. It gets a new revision.
    pub fn last_mut_where(
        &mut self,
        wanted: impl Fn(&TranscriptItem) -> bool,
    ) -> Option<&mut TranscriptItem> {
        let index = self.list.iter().rposition(wanted)?;
        self.get_mut(index)
    }
}

impl Deref for Items {
    type Target = [TranscriptItem];

    fn deref(&self) -> &Self::Target {
        &self.list
    }
}

impl<I: SliceIndex<[TranscriptItem]>> Index<I> for Items {
    type Output = I::Output;

    fn index(&self, index: I) -> &Self::Output {
        &self.list[index]
    }
}

impl IndexMut<usize> for Items {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        self.revisions[index] = new_revision();
        &mut self.list[index]
    }
}

impl<'a> IntoIterator for &'a Items {
    type Item = &'a TranscriptItem;
    type IntoIter = std::slice::Iter<'a, TranscriptItem>;

    fn into_iter(self) -> Self::IntoIter {
        self.list.iter()
    }
}

impl Extend<TranscriptItem> for Items {
    fn extend<T: IntoIterator<Item = TranscriptItem>>(&mut self, items: T) {
        items.into_iter().for_each(|item| self.push(item));
    }
}

impl From<Vec<TranscriptItem>> for Items {
    fn from(list: Vec<TranscriptItem>) -> Self {
        let revisions = list.iter().map(|_| new_revision()).collect();
        Self { list, revisions }
    }
}

/// Two transcripts are equal when they say the same, whatever their
/// revisions.
impl PartialEq for Items {
    fn eq(&self, other: &Self) -> bool {
        self.list == other.list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(text: &str) -> TranscriptItem {
        TranscriptItem::Assistant {
            text: text.to_owned(),
        }
    }

    #[test]
    fn a_revision_moves_with_its_item_and_changes_only_with_it() {
        let mut items = Items::from(vec![said("one"), said("two"), said("three")]);
        let before: Vec<_> = (0..3).map(|index| items.revision(index)).collect();

        items.prepend(Items::from(vec![said("zero")]));
        assert_eq!(items.revision(1), before[0]);
        assert!(!before.contains(&items.revision(0)));

        items.retain(|index| index != 2);
        assert_eq!(items.len(), 3);
        assert_eq!(items.revision(2), before[2], "three took the place of two");

        *items.get_mut(1).unwrap() = said("one more");
        assert!(!before.contains(&items.revision(1)));
        assert_eq!(items.revision(2), before[2]);

        let other = Items::from(vec![said("zero")]);
        assert_ne!(other.revision(0), items.revision(0), "no number twice");
    }
}
