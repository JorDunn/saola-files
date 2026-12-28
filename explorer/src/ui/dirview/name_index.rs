//! Rows looked up by name, so that a long batch of renames and removals is
//! one pass over the rows instead of one for each of them.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};

use super::DirectoryView;

/// Where each name is, until the rows next change by another route.
pub(super) struct NameIndex {
    /// Place in `entries`.
    entry: HashMap<OsString, usize>,
    /// Places in `shown`.
    shown: HashMap<OsString, Vec<usize>>,
    /// Places in `entries` to take out.
    gone: HashSet<usize>,
}

impl NameIndex {
    pub(super) fn has(&self, name: &OsStr) -> bool {
        self.entry.contains_key(name)
    }
}

impl DirectoryView {
    pub(super) fn name_index(&self) -> NameIndex {
        super::watch::visited(self.entries.len() + self.shown.len());
        let mut shown: HashMap<OsString, Vec<usize>> = HashMap::new();
        for (row, name) in self.shown.iter().enumerate() {
            shown.entry(name.clone()).or_default().push(row);
        }
        NameIndex {
            entry: self
                .entries
                .iter()
                .enumerate()
                .map(|(at, entry)| (entry.name.clone(), at))
                .collect(),
            shown,
            gone: HashSet::new(),
        }
    }

    /// Takes the row of `name` out, at the next [`Self::apply_removals`].
    pub(super) fn remove_row(&mut self, index: &mut NameIndex, name: &OsStr) {
        if let Some(at) = index.entry.remove(name) {
            index.gone.insert(at);
        }
    }

    /// Renames the row of `from`, in place of a row called `to` if there is
    /// one. No row called `from` means the rename is already applied.
    ///
    /// This is the only code that changes an entry's name. The same name in
    /// `shown` and in the selection changes with it, so that the resort
    /// (`follow_rows`) finds the file again instead of treating it as gone.
    pub(super) fn rename_row(&mut self, index: &mut NameIndex, from: &OsStr, to: &OsStr) -> bool {
        if !index.has(from) {
            return false;
        }
        self.remove_row(index, to);
        let Some(at) = index.entry.remove(from) else {
            return false;
        };
        if let Some(entry) = self.entries.get_mut(at) {
            entry.name = to.to_os_string();
        }
        index.entry.insert(to.to_os_string(), at);
        let rows = index.shown.remove(from).unwrap_or_default();
        for &row in &rows {
            if let Some(name) = self.shown.get_mut(row) {
                *name = to.to_os_string();
            }
        }
        index
            .shown
            .entry(to.to_os_string())
            .or_default()
            .extend(rows);
        self.selection.rename(from, to.to_os_string());
        true
    }

    pub(super) fn apply_removals(&mut self, index: NameIndex) {
        if index.gone.is_empty() {
            return;
        }
        super::watch::visited(self.entries.len());
        let mut at = 0;
        self.entries.retain(|_| {
            let keep = !index.gone.contains(&at);
            at += 1;
            keep
        });
    }
}
