//! A "show in folder" request from another program: the items it names are
//! selected once their folder is listed, and each one that can't be is
//! reported, never passed over.

use std::ffi::{OsStr, OsString};

use iced::Task;

use crate::core::failure::Failure;
use crate::core::vfs::{Location, VfsError};
use crate::tr;

use super::listing::is_hidden;
use super::{DirectoryView, Event, Message};

/// A request whose folder has not listed yet.
pub(super) struct Reveal {
    folder: Location,
    /// Items of `folder` to select besides the first.
    also: Vec<OsString>,
}

impl DirectoryView {
    /// Tells the view that `folder`'s listing is coming
    /// (`Message::TargetResolved`), to show an item in it.
    pub fn expect_reveal(&mut self, folder: Location) {
        self.expect_target();
        self.reveal = Some(Reveal {
            folder,
            also: Vec::new(),
        });
    }

    /// Adds `item` to the request being waited for. `false` when there is
    /// none, or `item` is in another folder.
    pub fn also_reveal(&mut self, item: &Location) -> bool {
        let Some(reveal) = self.reveal.as_mut() else {
            return false;
        };
        let (Some(folder), Some(name)) = (item.parent(), item.path.file_name()) else {
            return false;
        };
        if folder != reveal.folder {
            return false;
        }
        reveal.also.push(name.to_owned());
        true
    }

    /// Once after a request's listing has been dealt with: the items that
    /// could not be shown (usually none).
    pub fn take_show_report(&mut self) -> Option<Vec<Failure>> {
        self.show_report.take()
    }

    /// Scrolls the listing to the cursor.
    pub fn show_cursor(&self) -> Task<Message> {
        self.reveal_cursor()
    }

    /// Something may have been opened for typing while the folder was being
    /// listed. Leaving now would throw it away, so the request is reported
    /// instead.
    pub(super) fn turn_down_reveal(&mut self, reveal: &Reveal, first: &OsStr) -> bool {
        if self.rename.is_none() && self.path_edit.is_none() {
            return false;
        }
        let names = std::iter::once(first).chain(reveal.also.iter().map(OsString::as_os_str));
        self.show_report = Some(
            names
                .map(|name| unshown(name, tr!("show-reason-typing")))
                .collect(),
        );
        true
    }

    /// Selects the requested items in the listing that just arrived, showing
    /// hidden files if one of them is hidden. The cursor ends on `first`.
    pub(super) fn select_revealed(
        &mut self,
        reveal: Reveal,
        first: Option<OsString>,
    ) -> Option<Event> {
        let mut report = Vec::new();
        // A folder that did not list says why itself.
        if self.error.is_some() || self.location != reveal.folder {
            self.show_report = Some(report);
            return None;
        }
        let mut names = reveal.also;
        names.extend(first);
        let mut found: Vec<OsString> = Vec::new();
        let mut unhide = false;
        for name in names {
            match self.entries.iter().find(|entry| entry.name == name) {
                // Asked for twice: toggling it again would deselect it.
                Some(_) if found.contains(&name) => {}
                Some(entry) => {
                    unhide |= !self.show_hidden && is_hidden(entry);
                    found.push(name);
                }
                None => report.push(unshown(&name, tr!("show-reason-missing"))),
            }
        }
        self.show_report = Some(report);
        if unhide {
            self.show_hidden = true;
            self.recompute_visible();
        }
        for (count, name) in found.into_iter().enumerate() {
            let at = self
                .visible
                .iter()
                .position(|&i| self.entries.get(i).is_some_and(|entry| entry.name == name));
            match at {
                Some(index) if count == 0 => self.selection.click(index, name),
                Some(index) => self.selection.toggle_click(index, name),
                None => {}
            }
        }
        // Rows that were hidden may want thumbnails now.
        if unhide { self.thumbnail_event() } else { None }
    }
}

fn unshown(name: &OsStr, message: String) -> Failure {
    Failure::new(name, VfsError::Other { message })
}
