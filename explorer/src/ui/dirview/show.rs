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
use super::rename::RenameState;
use super::{DirectoryView, Event, Message};

/// A request whose folder has not listed yet.
pub(super) struct Reveal {
    folder: Location,
    /// The item of `folder` asked for.
    first: OsString,
    /// Further items of `folder` to select with it.
    also: Vec<OsString>,
}

/// What a request's items do to what is selected already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Add {
    /// The first items of a request: they become the selection.
    Replacing,
    /// Further items: they join it, and the cursor stays where it is.
    ToSelection,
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
        self.revealed = None;
        self.reveal = Some(Reveal {
            folder,
            first,
            also: Vec::new(),
        });
    }

    /// The folder of the request being waited for.
    pub fn awaited_folder(&self) -> Option<&Location> {
        self.reveal.as_ref().map(|reveal| &reveal.folder)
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
        let list = self.list_if_stopped();
        Task::batch([list, self.read_details()])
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

    /// The name of `item` when it is in the folder where a request was last
    /// met, so that [`Message::AlsoShow`] can still add it.
    pub fn revealed_name(&self, item: &Location) -> Option<OsString> {
        if item.parent() != self.revealed {
            return None;
        }
        item.path.file_name().map(OsStr::to_owned)
    }

    /// `update`'s `Message::AlsoShow` arm: further items that arrived after
    /// their folder had listed join what is selected.
    pub(super) fn on_also_show(&mut self, mut names: Vec<OsString>) -> Option<Event> {
        let folder = self.revealed.clone()?;
        let first = names.pop()?;
        let reveal = Reveal {
            folder,
            first,
            also: names,
        };
        self.select_revealed(reveal, Add::ToSelection)
    }

    /// Whether something is open that holds text nothing else does: the path
    /// editor, or a rename field whose text has not been sent. A field whose
    /// rename runs has nothing to lose; that rename finishes, or reports its
    /// failure, without it.
    pub fn is_typing(&self) -> bool {
        let unsent = |state: &RenameState| state.sent.is_none();
        self.path_edit.is_some() || self.rename.as_ref().is_some_and(unsent)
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
    pub(super) fn select_revealed(&mut self, reveal: Reveal, add: Add) -> Option<Event> {
        let mut report = Report {
            failures: Vec::new(),
            listed: true,
        };
        if self.location == reveal.folder {
            self.revealed = Some(reveal.folder.clone());
        }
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
        let (cursor, anchor) = (self.selection.cursor(), self.selection.anchor());
        for (count, name) in found.into_iter().enumerate() {
            let at = self
                .visible
                .iter()
                .position(|&i| self.entries.get(i).is_some_and(|entry| entry.name == name));
            match at {
                Some(index) if count == 0 && add == Add::Replacing => {
                    self.selection.click(index, name);
                }
                // Toggling what is selected would deselect it.
                Some(index) if !self.selection.is_selected(&name) => {
                    self.selection.toggle_click(index, name);
                }
                _ => {}
            }
        }
        if add == Add::ToSelection && cursor.is_some() {
            self.selection.set_cursor(cursor);
            self.selection.set_anchor(anchor);
        }
        // Rows that were hidden may want thumbnails now.
        if unhide { self.thumbnail_event() } else { None }
    }
}

fn unshown(name: &OsStr, message: String) -> Failure {
    Failure::new(name, VfsError::Other { message })
}

#[cfg(test)]
mod tests {
    use super::super::SentRename;
    use super::super::test_support::*;
    use super::*;
    use crate::action::Action;
    use crate::core::fs::entry::FileEntry;

    fn home() -> Location {
        Location::local("/home")
    }

    fn rows(names: &[&str]) -> Vec<FileEntry> {
        names.iter().map(|name| file(name)).collect()
    }

    /// `a` and `c`, with a rename of `a` to `b` sent and still running.
    fn renaming() -> (DirectoryView, SentRename) {
        let mut view = listed_view(rows(&["a", "c"]));
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        let _ = view.apply_action_for_test(Action::Rename);
        let sent = send_rename(&mut view, "b");
        (view, sent)
    }

    /// A request for `name` arrives, and its folder lists as `listing`.
    fn request(view: &mut DirectoryView, name: &str, listing: &[&str]) {
        view.expect_reveal(home(), name.into());
        let listed = Message::TargetResolved(home(), Some(name.into()), Ok(rows(listing)));
        let _ = view.update(listed);
    }

    fn end(view: &mut DirectoryView, sent: SentRename) {
        let _ = view.update(Message::RenameResult(sent, Ok(())));
    }

    /// Sorted: the selection is a set, with no order of its own.
    fn selected(view: &DirectoryView) -> Vec<OsString> {
        let mut names: Vec<_> = view
            .selected_entries()
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        names.sort();
        names
    }

    fn cursor(view: &DirectoryView) -> Option<OsString> {
        let row = view.selection.cursor()?;
        Some(view.entry_at(row)?.name.clone())
    }

    /// The listing can show the rename before its result comes, so the
    /// renamed item is held out of the selection; that can happen before the
    /// request or with its own listing.
    #[test]
    fn the_item_asked_for_stays_selected_while_a_renamed_one_is_held() {
        for listed_first in [false, true] {
            // Another item, and the renamed one under its new name.
            for name in ["c", "b"] {
                let (mut view, sent) = renaming();
                let _ = view.update(Message::RenameCancelled);
                if listed_first {
                    let _ = view.update(Message::Listed(home(), Ok(rows(&["b", "c"]))));
                    assert!(selected(&view).is_empty(), "held");
                }
                request(&mut view, name, &["b", "c"]);
                assert_eq!(selected(&view), [name]);
                end(&mut view, sent);
                assert_eq!(selected(&view), [name], "listed first: {listed_first}");
                assert_eq!(cursor(&view), Some(name.into()));
            }
        }
    }

    #[test]
    fn a_late_item_joins_the_selection_and_leaves_the_cursor() {
        let mut view = listed_view(rows(&["a", "b", "c"]));
        request(&mut view, "c", &["a", "b", "c"]);
        let _ = view.update(Message::AlsoShow(vec!["a".into(), "c".into()]));
        assert_eq!(selected(&view), ["a", "c"]);
        assert_eq!(cursor(&view), Some("c".into()));
    }

    #[test]
    fn an_item_asked_for_by_its_old_name_is_followed_to_the_new_one() {
        let (mut view, sent) = renaming();
        let _ = view.update(Message::RenameCancelled);
        request(&mut view, "a", &["a", "c"]);
        assert_eq!(selected(&view), ["a"]);
        end(&mut view, sent);
        assert_eq!(selected(&view), ["b"]);
    }

    #[test]
    fn a_field_that_only_shows_the_name_it_sent_does_not_turn_a_request_down() {
        let (mut view, sent) = renaming();
        assert!(!view.is_typing());
        request(&mut view, "c", &["b", "c"]);
        assert_eq!(selected(&view), ["c"]);
        end(&mut view, sent);
        assert_eq!(selected(&view), ["c"]);
        assert!(view.rename_state().is_none());
    }

    #[test]
    fn text_typed_after_a_rename_was_sent_turns_a_request_down() {
        let (mut view, _sent) = renaming();
        // The field that sent it takes no text; one opened again does.
        let _ = view.update(Message::RenameCancelled);
        let _ = view.update(Message::Action(Action::Rename));
        let _ = view.update(Message::RenameChanged("b2".to_owned()));
        assert!(view.is_typing());
        request(&mut view, "c", &["a", "c"]);
        let field = view.rename_state().map(|state| state.buffer.as_str());
        assert_eq!(field, Some("b2"));
        let report = view.take_show_report().expect("ended");
        assert_eq!(report.failures.len(), 1);
        assert_eq!(selected(&view), ["a"]);
    }
}
