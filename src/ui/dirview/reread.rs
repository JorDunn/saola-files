//! Reading the shown folder again after file work, for a folder that is not
//! watched. Who is read again is the app's rule (`src/app/reread.rs`); this
//! is what the view does about it.
//!
//! Every reading has a number. An answer from before the last file work that
//! changed the folder is ignored, and so is one older than an answer already
//! applied, so older rows don't replace newer ones. The second rule is off
//! while an inline rename runs: `sent_rename.rs` has rules of its own for
//! rows that are out of date then, and reads again when the rename ends.

use std::ffi::{OsStr, OsString};

use iced::Task;

use crate::core::fs::entry::FileEntry;
use crate::core::vfs::{Location, VfsError};
use crate::tr;

use super::old_rows::AwaitedTarget;
use super::sent_rename::Marks;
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

    /// Lists the folder again, keeping the rows on screen until the new ones
    /// are there.
    pub fn read_again(&mut self) -> Task<Message> {
        self.load()
    }

    /// Files changed: the answers of readings up to number `last` are from
    /// before that.
    pub fn outdate(&mut self, last: u64) {
        self.oldest_wanted = self.oldest_wanted.max(last.wrapping_add(1));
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
    /// What may be another item now is let go.
    pub fn follow_work(&mut self, renamed: &[(OsString, OsString)], replaced: &Replaced) {
        let listed: std::collections::HashSet<&OsStr> = self
            .entries
            .iter()
            .map(|entry| entry.name.as_os_str())
            .collect();
        // A name that is not listed is left over from an item that went.
        self.selection.retain(|name| listed.contains(name));
        let mut unknown: Vec<OsString> = match replaced {
            Replaced::All => listed.iter().map(|&name| name.to_owned()).collect(),
            Replaced::Names(names) => names.clone(),
        };
        let mut renamed = renamed.to_vec();
        // A listing that landed while the work ran may show some of it
        // already, so the rows no longer say which item has which name.
        if self.landed != self.landed_before_work {
            unknown.extend(renamed.drain(..).flat_map(|(from, to)| [from, to]));
        }
        if renamed.is_empty() && unknown.is_empty() {
            return;
        }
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
    }

    fn follow_field(&mut self, renamed: &[(OsString, OsString)], unknown: &[OsString]) {
        let Some(state) = self.rename.as_mut() else {
            return;
        };
        let name = &state.original;
        if let Some((_, to)) = renamed.iter().find(|(from, _)| from == name) {
            // Text the person has typed stays.
            if state.is_untouched() {
                state.buffer = to.to_string_lossy().into_owned();
            }
            state.original = to.clone();
        } else if unknown.contains(name) || renamed.iter().any(|(_, to)| to == name) {
            self.rename = None;
        }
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

    /// The first listing after file work drops what it no longer holds, so
    /// that a later item under the same name is not taken for the old one.
    pub(super) fn prune_after_work(&mut self, marks: &mut Marks) {
        if !std::mem::take(&mut self.prune_next) {
            return;
        }
        let entries = &self.entries;
        let listed = |name: &OsStr| entries.iter().any(|entry| entry.name == name);
        self.selection.retain(listed);
        marks.retain(listed);
        if self.rename.as_ref().is_some_and(|state| {
            state.sent.is_none() && state.follows.is_none() && !listed(&state.original)
        }) {
            self.rename = None;
        }
    }

    /// A cursor or anchor whose item is gone would be on another one.
    pub(super) fn drop_lost_marks(&mut self, marked: (bool, bool), marks: &Marks) {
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
        number: u64,
        location: Location,
        result: Result<Vec<FileEntry>, VfsError>,
    ) -> (Task<Message>, Option<Event>) {
        let overtaken = number < self.newest_landed && !self.sent_renames.any_running();
        if number < self.oldest_wanted || overtaken || location != self.location {
            return (Task::none(), None);
        }
        self.newest_landed = self.newest_landed.max(number);
        self.on_listed(location, result)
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
            task
        } else {
            Task::none()
        };
        self.pending_select = select.filter(|_| self.reveal.is_none());
        self.awaited_target = AwaitedTarget::Awaited;
        self.target_deferred = true;
        if self.loading {
            return (task, None);
        }
        let selected = self.apply_pending_select();
        let event = self.finish_deferred_target();
        (Task::batch([task, selected]), event)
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
        self.select_revealed(reveal)
    }
}
