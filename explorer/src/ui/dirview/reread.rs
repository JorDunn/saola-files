//! Readings of the shown folder: their numbers, and reading the folder again
//! after file work, for a folder that is not watched. Who is read again is
//! the app's rule (`src/app/reread.rs`); this is what the view does about it.
//!
//! Every reading has a number. An answer from before the last file work or
//! rename that changed the folder is ignored, and so is one older than an
//! answer already applied, so older rows don't replace newer ones. The view
//! also knows by the numbers which readings are still on the way.
//!
//! The second rule does not hold while an inline rename runs:
//! `sent_rename.rs` has rules of its own for rows that are out of date then,
//! and reads again when the rename ends.

use std::ffi::{OsStr, OsString};
use std::sync::Arc;

use iced::Task;

use crate::core::fs::entry::FileEntry;
use crate::core::vfs::{Location, VfsError};
use crate::tr;

use super::listing::is_hidden_name;
use super::old_rows::AwaitedTarget;
use super::sent_rename::Marks;
use super::show::Add;
use super::{DirectoryView, Event, Message};

/// The names that file work may have given to another item.
pub enum Replaced {
    /// Every name in the folder.
    All,
    Names(Vec<OsString>),
}

impl DirectoryView {
    /// The number of the last reading started.
    pub fn readings(&self) -> u64 {
        self.readings
    }

    /// The number of a reading that is about to start. It is on the way
    /// until the number is dropped.
    pub(super) fn number_listing(&mut self) -> Arc<u64> {
        // Readings stopped before this one can no longer bring anything back.
        if !self.listing_awaited() {
            self.details.forget_removed();
        }
        self.details.overtake();
        self.listings
            .retain(|(_, number)| number.strong_count() > 0);
        self.readings = self.readings.wrapping_add(1);
        let number = Arc::new(self.readings);
        self.listings
            .push((self.location.clone(), Arc::downgrade(&number)));
        number
    }

    /// Whether a reading of the shown folder is on the way whose answer can
    /// still be applied.
    pub(super) fn reading_unanswered(&self) -> bool {
        let renaming = self.sent_renames.any_running();
        self.listings.iter().any(|(folder, number)| {
            *folder == self.location
                && number.upgrade().is_some_and(|number| {
                    *number >= self.oldest_wanted && (renaming || *number > self.newest_landed)
                })
        })
    }

    /// Lists the folder again, keeping the rows on screen until the new ones
    /// are there.
    pub fn read_again(&mut self) -> Task<Message> {
        self.load()
    }

    /// Answers of readings up to number `last` are from before a change.
    pub(super) fn ignore_readings(&mut self, last: u64) {
        self.oldest_wanted = self.oldest_wanted.max(last.wrapping_add(1));
    }

    /// Files changed: the answers of readings up to number `last` are from
    /// before that.
    pub fn outdate(&mut self, last: u64) {
        self.ignore_readings(last);
        self.prune_next = true;
        if self.target_reading <= last {
            self.outdate_target();
        }
    }

    /// The same for the listing of a request alone.
    pub fn outdate_target(&mut self) {
        self.target_outdated = true;
    }

    /// File work is starting.
    pub fn note_work_start(&mut self) {
        self.landed_before_work = self.landed;
    }

    /// Called when file work has ended, before the new listing is there.
    /// The selection, the cursor, the Shift anchor, an open rename field and
    /// the rows go with each item in `renamed` (`(name before, name after)`).
    /// What may be another item now is let go. The task keeps the keyboard
    /// in an open rename field whose row moved.
    pub fn follow_work(
        &mut self,
        renamed: &[(OsString, OsString)],
        replaced: &Replaced,
    ) -> Task<Message> {
        let mut unknown: Vec<OsString> = match replaced {
            Replaced::All => self
                .entries
                .iter()
                .map(|entry| entry.name.clone())
                .collect(),
            Replaced::Names(names) => names.clone(),
        };
        let mut renamed = renamed.to_vec();
        // A listing that landed while the work ran may show some of it
        // already, so the rows no longer say which item has which name.
        if self.landed != self.landed_before_work {
            unknown.extend(renamed.drain(..).flat_map(|(from, to)| [from, to]));
        }
        if renamed.is_empty() && unknown.is_empty() {
            return Task::none();
        }
        let field_row = self.field_row();
        let mut marks = self.marks();
        let marked = marks.present();
        self.selection.rename_all(&renamed);
        marks.rename_all(&renamed);
        for name in &unknown {
            self.selection.forget(name);
        }
        marks.retain(|name| !unknown.iter().any(|gone| gone == name));
        self.follow_field(&renamed, &unknown);
        self.rename_rows(&renamed);
        self.recompute_visible();
        self.follow(&marks);
        self.drop_lost_marks(marked, &marks);
        self.keep_field_focus(field_row)
    }

    fn follow_field(&mut self, renamed: &[(OsString, OsString)], unknown: &[OsString]) {
        let Some(state) = self.rename.as_mut() else {
            return;
        };
        let name = &state.original;
        if let Some((_, to)) = renamed.iter().find(|(from, _)| from == name) {
            // Without a row, the field would take the keys unseen.
            if !self.show_hidden && is_hidden_name(to) {
                self.rename = None;
                return;
            }
            // Text the person has typed stays.
            if state.is_untouched() {
                state.buffer = to.to_string_lossy().into_owned();
            }
            state.original = to.clone();
            state.unsure = false;
        } else if unknown.contains(name) || renamed.iter().any(|(_, to)| to == name) {
            self.rename = None;
        }
    }

    /// The row the open rename field is on.
    pub(super) fn field_row(&self) -> Option<usize> {
        self.row_of(&self.rename.as_ref()?.original)
    }

    /// iced keeps the focus by place in the list, so a field whose row has
    /// moved from `before` has lost it.
    pub(super) fn keep_field_focus(&mut self, before: Option<usize>) -> Task<Message> {
        let Some(row) = self.field_row() else {
            return Task::none();
        };
        if before.is_none_or(|before| before == row) || !self.field_has_keyboard() {
            return Task::none();
        }
        // If this scrolls, the field is drawn only after the scroll is
        // reported, too late for the focus asked for here.
        self.refocus_on_scroll = true;
        Task::batch([self.reveal_row(row), self.refocus_field()])
    }

    fn rename_rows(&mut self, renamed: &[(OsString, OsString)]) {
        let new_name = |name: &OsStr| renamed.iter().find(|(from, _)| from == name);
        // A row that holds a name about to be taken is out of date.
        self.entries.retain(|entry| {
            new_name(&entry.name).is_some() || !renamed.iter().any(|(_, to)| *to == entry.name)
        });
        for entry in &mut self.entries {
            if let Some((_, to)) = new_name(&entry.name) {
                entry.name.clone_from(to);
            }
        }
    }

    /// The first listing after file work closes a rename field whose item it
    /// no longer holds, so that a later item under the same name is not taken
    /// for the old one. The selection goes by the rows (`listing.rs`).
    pub(super) fn prune_after_work(&mut self) {
        if !std::mem::take(&mut self.prune_next) {
            return;
        }
        let entries = &self.entries;
        let listed = |name: &OsStr| entries.iter().any(|entry| entry.name == name);
        if self.rename.as_ref().is_some_and(|state| {
            state.sent.is_none() && state.follows.is_none() && !listed(&state.original)
        }) {
            self.rename = None;
        }
    }

    /// A cursor or anchor whose item can't be known would be on another one.
    fn drop_lost_marks(&mut self, marked: (bool, bool), marks: &Marks) {
        let kept = marks.present();
        if marked.0 && !kept.0 {
            self.selection.set_cursor(None);
        }
        if marked.1 && !kept.1 {
            self.selection.set_anchor(None);
        }
    }

    /// `update`'s `Message::Read` arm.
    pub(super) fn on_read(
        &mut self,
        number: Arc<u64>,
        location: Location,
        result: Result<Vec<FileEntry>, VfsError>,
    ) -> (Task<Message>, Option<Event>) {
        // Dropping the number says this reading has answered.
        let answered = *number;
        drop(number);
        let older = answered < self.newest_landed;
        let overtaken = older && !self.sent_renames.any_running();
        if answered < self.oldest_wanted || overtaken || location != self.location {
            // It may have been the last one on the way.
            return (self.read_details(), None);
        }
        self.newest_landed = self.newest_landed.max(answered);
        self.older_rows = older;
        // Before the rows are applied, so that what is selected on them, for a
        // request that waited for this reading, stays selected.
        if result.is_ok() {
            self.finish_bulk_rename(answered);
        }
        let (task, event) = self.on_listed(location, result);
        (Task::batch([task, self.read_details()]), event)
    }

    /// A `Message::TargetResolved` whose rows are out of date: the request
    /// is met from newer ones, those already here or those on the way.
    pub(super) fn on_target_outdated(
        &mut self,
        location: Location,
        select: Option<OsString>,
    ) -> (Task<Message>, Option<Event>) {
        let task = if location != self.location {
            // Set aside, or leaving the old folder would end the request.
            let reveal = self.reveal.take();
            let task = self.enter(location);
            self.reveal = reveal;
            // A new folder starts at the top, as for any request.
            self.start_at_top = true;
            task
        } else if !self.loading
            && (self.target_outdated || self.predates_a_batch_end(&location, self.target_reading))
        {
            // Files changed, and the rows here may be from before that: a
            // watcher may not have reported it yet.
            self.load()
        } else {
            Task::none()
        };
        self.pending_select = select.filter(|_| self.reveal.is_none());
        self.awaited_target = AwaitedTarget::Awaited;
        self.target_deferred = true;
        if self.loading {
            return (Task::batch([task, self.read_details()]), None);
        }
        let selected = self.apply_pending_select();
        let event = self.finish_deferred_target();
        // The request no longer holds up the reads of details.
        (Task::batch([task, selected, self.read_details()]), event)
    }

    /// Meets a deferred request from the rows that have just landed.
    pub(super) fn finish_deferred_target(&mut self) -> Option<Event> {
        if !std::mem::take(&mut self.target_deferred)
            || std::mem::take(&mut self.awaited_target) != AwaitedTarget::Awaited
        {
            return None;
        }
        if self.reveal.is_some() && self.is_typing() {
            self.end_reveal(tr!("show-reason-typing"));
        }
        let reveal = self.reveal.take()?;
        self.select_revealed(reveal, Add::Replacing)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    fn rows(names: &[&str]) -> Vec<FileEntry> {
        names.iter().map(|name| file(name)).collect()
    }

    /// A "show in folder" request for `name` in `folder`, whose listing is
    /// overtaken by file work and is answered without the item.
    fn overtaken(view: &mut DirectoryView, folder: &Location, name: &str) {
        view.expect_reveal(folder.clone(), name.into());
        view.outdate_target();
        let listed = Message::TargetResolved(folder.clone(), Some(name.into()), Ok(rows(&["a"])));
        let _ = view.update(listed);
    }

    /// A watched folder's rows can be behind its files: the watcher may not
    /// have reported the item yet.
    #[test]
    fn an_outdated_request_for_the_shown_folder_is_listed_again() {
        let home = Location::local("/home");
        let mut view = listed_view(rows(&["a"]));
        overtaken(&mut view, &home, "new");
        assert!(view.take_show_report().is_none(), "not judged by old rows");
        assert!(view.is_loading());
        let _ = view.update(Message::Listed(home, Ok(rows(&["a", "new"]))));
        let report = view.take_show_report().expect("ended");
        assert!(report.failures.is_empty());
        assert_eq!(view.selected_entries().len(), 1);
    }

    #[test]
    fn an_outdated_request_for_another_folder_starts_at_the_top() {
        let other = Location::local("/other");
        let mut view = listed_view(rows(&["a"]));
        overtaken(&mut view, &other, "a");
        assert_eq!(view.location(), &other);
        assert!(view.start_at_top);
    }
}
