//! A "show in folder" request from another program: the items it names are
//! selected once their folder is listed, and each one that can't be is
//! reported, never passed over.

use std::ffi::{OsStr, OsString};

use iced::Task;

use crate::core::failure::Failure;
use crate::core::vfs::{Location, VfsError};
use crate::tr;

use super::listing::is_hidden;
use super::old_rows::AwaitedTarget;
use super::{DirectoryView, Event, Message};

/// A request whose folder has not listed yet.
pub(super) struct Reveal {
    folder: Location,
    /// The item of `folder` asked for.
    first: OsString,
    /// Further items of `folder` to select with it.
    also: Vec<OsString>,
}

/// How a request ended, for the app to act on.
pub struct Report {
    /// The items that could not be shown (usually none).
    pub failures: Vec<Failure>,
    /// The folder listed, so there may be a selection to scroll to.
    pub listed: bool,
}

impl DirectoryView {
    /// Tells the view that `folder`'s listing is coming
    /// (`Message::TargetResolved`), to show the item `first` in it.
    pub fn expect_reveal(&mut self, folder: Location, first: OsString) {
        self.expect_target();
        self.reveal = Some(Reveal {
            folder,
            first,
            also: Vec::new(),
        });
    }

    /// Drops the request being waited for without a word: a newer one takes
    /// its place.
    pub fn forget_reveal(&mut self) {
        self.reveal = None;
    }

    /// Ends the request being waited for, saying `reason` about each item.
    pub(super) fn end_reveal(&mut self, reason: String) {
        let Some(reveal) = self.reveal.take() else {
            return;
        };
        let failures = std::iter::once(&reveal.first)
            .chain(&reveal.also)
            .map(|name| unshown(name, reason.clone()))
            .collect();
        self.show_report = Some(Report {
            failures,
            listed: false,
        });
    }

    /// The person covers the folder with another view before the listing
    /// came: the request ends, and its listing is not applied.
    pub fn give_up_reveal(&mut self) -> Task<Message> {
        if self.reveal.is_none() {
            return Task::none();
        }
        self.end_reveal(tr!("show-reason-left"));
        self.awaited_target = AwaitedTarget::Overtaken;
        self.list_if_stopped()
    }

    /// A request stops the listing before it, which may have been the
    /// folder's own first one. Ended without its listing, it has to be
    /// asked for again.
    pub(super) fn list_if_stopped(&mut self) -> Task<Message> {
        if self.loading && !self.listed {
            self.load()
        } else {
            Task::none()
        }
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

    /// Once after a request has ended: how.
    pub fn take_show_report(&mut self) -> Option<Report> {
        self.show_report.take()
    }

    /// Scrolls the listing to the cursor.
    pub fn show_cursor(&self) -> Task<Message> {
        self.reveal_cursor()
    }

    /// Selects the requested items in the listing that just arrived, showing
    /// hidden files if one of them is hidden. The cursor ends on `first`.
    pub(super) fn select_revealed(&mut self, reveal: Reveal) -> Option<Event> {
        let mut report = Report {
            failures: Vec::new(),
            listed: true,
        };
        // A folder that did not list says why itself.
        if self.error.is_some() || self.location != reveal.folder {
            self.show_report = Some(report);
            return None;
        }
        let mut names = reveal.also;
        names.push(reveal.first);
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
                None => report
                    .failures
                    .push(unshown(&name, tr!("show-reason-missing"))),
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
