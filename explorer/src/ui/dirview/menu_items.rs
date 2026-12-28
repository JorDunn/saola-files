//! The items an open popover (the context menu, Open with) was opened for.
//!
//! The rows of the menu act on the selection, and a lot can change that
//! while the menu is open: another program asks to show an item, a listing
//! lands, a file is renamed or removed. One rule covers all of it: **the
//! popover closes as soon as it would act on anything but the items it was
//! opened for**. `update` checks this after every message, so no place that
//! changes rows or the selection has to know about menus.
//!
//! What does not touch those items leaves the popover open: other files
//! coming and going, the same rows listed again, a new sort order, a file
//! that grows.
//!
//! A click can already be on its way when the popover closes. It is ignored
//! ([`DirectoryView::menu_is_outdated`]), so what was opened for is
//! remembered until the next popover opens.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};

use iced::Task;

use crate::core::fs::entry::{EntryKind, FileEntry};
use crate::core::vfs::{DirEvent, Location};

use super::{DirectoryView, Message};

/// What an item must keep for the popover to stay: its kind, and whether it
/// is a link. Not its size or date, which change while a file is being
/// written. Nor whether its row is shown: a hidden one is not selected.
type Traits = (EntryKind, bool);

/// What the last popover was opened for.
pub(super) struct MenuItems {
    folder: Location,
    /// Empty for a menu on the folder itself.
    items: HashMap<OsString, Traits>,
    /// The watcher said that another file has taken the name of one of them.
    replaced: bool,
}

impl DirectoryView {
    /// A popover opens: it is for what is selected now.
    pub(super) fn remember_menu_items(&mut self) {
        let items = self
            .selected_rows()
            .map(|entry| (entry.name.clone(), traits(entry)))
            .collect();
        self.menu_items = Some(MenuItems {
            folder: self.location.clone(),
            items,
            replaced: false,
        });
    }

    /// Looks at the watcher's reports for a file that takes the name of an
    /// item: the row may look the same as before. Called before `message` is
    /// handled.
    pub(super) fn note_replaced_menu_items(&mut self, message: &Message) {
        let events = match message {
            Message::Watch(events) => events,
            Message::WatchedIn(folder, events) if *folder == self.location => events,
            _ => return,
        };
        let Some(menu) = self.menu_items.as_mut() else {
            return;
        };
        let taken = |name: &OsStr| menu.items.contains_key(name);
        let replaced = events.iter().any(|event| match event {
            DirEvent::Created(name) | DirEvent::Renamed { to: name, .. } => taken(name),
            _ => false,
        });
        menu.replaced |= replaced;
    }

    /// Closes the open popover if it is outdated.
    pub(super) fn close_outdated_menu(&mut self) -> Task<Message> {
        if !self.menu_is_outdated() {
            return Task::none();
        }
        self.close_popover()
    }

    /// Closes the open popover, if any, and gives a name or path field that
    /// was open below it the focus back, as Escape does.
    pub(super) fn close_popover(&mut self) -> Task<Message> {
        if !(self.menu_open || self.open_with_open) {
            return Task::none();
        }
        self.menu_open = false;
        self.open_with_open = false;
        if self.covered {
            Task::none()
        } else {
            self.refocus_field()
        }
    }

    /// Whether the rows of the last popover would now act on something else
    /// than it was opened for.
    pub(super) fn menu_is_outdated(&self) -> bool {
        let Some(menu) = &self.menu_items else {
            return false;
        };
        if menu.replaced || menu.folder != self.location {
            return true;
        }
        // Names are unique in a folder, so the same number of rows, each of
        // them known, are the same items.
        let mut count = 0;
        for entry in self.selected_rows() {
            if menu.items.get(&entry.name) != Some(&traits(entry)) {
                return true;
            }
            count += 1;
        }
        count != menu.items.len()
    }

    /// The rows every action on the selection works on.
    fn selected_rows(&self) -> impl Iterator<Item = &FileEntry> {
        self.entries
            .iter()
            .filter(|entry| self.selection.is_selected(&entry.name))
    }
}

fn traits(entry: &FileEntry) -> Traits {
    (entry.kind, entry.is_symlink)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::super::{Event, context, menu};
    use super::*;
    use crate::config::{CustomAction, SortKey, View};
    use crate::core::fs::entry::FileEntry;
    use crate::core::vfs::VfsError;
    use crate::keymap::Action;

    type Step = fn(&mut DirectoryView);

    fn here() -> Location {
        Location::local("/home")
    }

    fn rows() -> Vec<FileEntry> {
        vec![file("a"), file("b"), file("c"), file(".h")]
    }

    fn list(view: &mut DirectoryView, rows: Vec<FileEntry>) {
        let _ = view.update(Message::Listed(here(), Ok(rows)));
    }

    fn watch(view: &mut DirectoryView, event: DirEvent) {
        let _ = view.update(Message::WatchedIn(here(), vec![event]));
    }

    fn renamed(from: &str, to: &str) -> DirEvent {
        DirEvent::Renamed {
            from: from.into(),
            to: to.into(),
        }
    }

    /// "Show in folder" from another program, up to its listing.
    fn show(view: &mut DirectoryView, folder: Location, name: &str) {
        view.expect_reveal(folder.clone(), name.into());
        let _ = view.update(Message::TargetResolved(folder, None, Ok(rows())));
    }

    /// Every way to open the menu for the item in row 0 (`a`).
    const ON_AN_ITEM: [(&str, Step); 3] = [
        ("right-click", |view| {
            let _ = view.update(Message::Context(context::Message::RowPressed(0)));
        }),
        ("Menu key", |view| {
            view.selection.set_cursor(Some(0));
            let _ = view.update(Message::Action(Action::OpenContextMenu));
        }),
        ("header button", |view| {
            let _ = view.update(Message::RowClicked(0));
            let _ = view.update(Message::Menu(menu::Message::Open));
        }),
    ];

    const ON_THE_FOLDER: [(&str, Step); 3] = [
        ("right-click", |view| {
            let _ = view.update(Message::Context(context::Message::EmptyPressed));
        }),
        ("Menu key", |view| {
            let _ = view.update(Message::Action(Action::OpenContextMenu));
        }),
        ("header button", |view| {
            let _ = view.update(Message::Menu(menu::Message::Open));
        }),
    ];

    /// Something else than `a` is selected, or `a` is gone.
    const OTHER_ITEMS: [(&str, Step); 14] = [
        ("show another item", |view| show(view, here(), "b")),
        ("show an item elsewhere", |view| {
            show(view, Location::local("/other"), "a");
        }),
        ("a listing selects a new file", |view| {
            view.pending_select = Some("b".into());
            list(view, rows());
        }),
        ("a listing without it", |view| list(view, vec![file("b")])),
        ("a listing where it is a folder", |view| {
            list(view, vec![dir("a"), file("b")]);
        }),
        ("a failed listing", |view| {
            let _ = view.update(Message::Listed(
                here(),
                Err(VfsError::PermissionDenied {
                    location: here().to_string(),
                }),
            ));
        }),
        ("it is removed", |view| {
            watch(view, DirEvent::Removed("a".into()));
        }),
        ("it is removed and made again", |view| {
            let events = vec![DirEvent::Removed("a".into()), DirEvent::Created("a".into())];
            let _ = view.update(Message::Watch(events));
        }),
        ("it is renamed", |view| watch(view, renamed("a", "z"))),
        ("another file takes its name", |view| {
            watch(view, renamed("b", "a"));
        }),
        ("a file from elsewhere takes its name", |view| {
            watch(view, DirEvent::Created("a".into()));
        }),
        ("its details are gone", |view| {
            let gone = vec![("a".into(), None)];
            let _ = view.update(Message::WatchRefreshed(here(), gone));
        }),
        ("a late click on another row", |view| {
            let _ = view.update(Message::RowClicked(1));
        }),
        ("everything is selected", |view| {
            let _ = view.update(Message::Action(Action::SelectAll));
        }),
    ];

    /// Nothing about the selection changes.
    const SAME_ITEMS: [(&str, Step); 9] = [
        ("the same rows again, in another order", |view| {
            list(view, rows().into_iter().rev().collect());
        }),
        ("another file is removed", |view| {
            watch(view, DirEvent::Removed("b".into()));
        }),
        ("another file is renamed", |view| {
            watch(view, renamed("b", "z"));
        }),
        ("another file is made", |view| {
            watch(view, DirEvent::Created("z".into()));
        }),
        ("a file is written to", |view| {
            watch(view, DirEvent::Changed("a".into()));
            let mut grown = file("a");
            grown.size += 1;
            let _ = view.update(Message::WatchRefreshed(
                here(),
                vec![("a".into(), Some(grown))],
            ));
        }),
        ("reports were lost", |view| watch(view, DirEvent::Overflow)),
        ("hidden files are shown", |view| {
            let _ = view.update(Message::Action(Action::ToggleHidden));
        }),
        ("another sort order", |view| {
            let _ = view.update(Message::HeaderClicked(SortKey::Size));
        }),
        ("the other presentation", |view| {
            let mut prefs = view.prefs();
            prefs.view = match prefs.view {
                View::List => View::Grid,
                View::Grid => View::List,
            };
            view.set_prefs(prefs);
        }),
    ];

    /// The menu rows that act on the selection.
    fn item_rows() -> Vec<menu::Message> {
        use menu::Message::*;
        vec![
            OpenSelected,
            OpenWithChosen("app.desktop".to_owned()),
            OpenTerminalRequested,
            CustomActionRequested(0),
            CopyRequested,
            CutRequested,
            RenameRequested,
            BulkRenameRequested,
            DeleteRequested,
            PropertiesRequested,
        ]
    }

    /// A new view in list and in grid presentation, with a menu opened by
    /// each of `openers`.
    fn opened(openers: [(&'static str, Step); 3]) -> Vec<(String, DirectoryView)> {
        let mut views = Vec::new();
        for mode in [View::List, View::Grid] {
            for (how, open) in openers {
                let mut view = listed_view(rows());
                view.view_mode = mode;
                view.actions = vec![CustomAction {
                    name: "Act".to_owned(),
                    exec: "act %F".to_owned(),
                    mimetypes: Vec::new(),
                    schemes: Vec::new(),
                }];
                open(&mut view);
                assert!(view.menu_open(), "{how}, {mode:?}");
                views.push((format!("{how}, {mode:?}"), view));
            }
        }
        views
    }

    fn popover_open(view: &DirectoryView) -> bool {
        view.menu_open() || view.open_with_open()
    }

    #[test]
    fn the_menu_closes_when_its_item_is_no_longer_what_is_selected() {
        let mut wrong = Vec::new();
        for (change, apply) in OTHER_ITEMS {
            for open_with in [false, true] {
                for (how, mut view) in opened(ON_AN_ITEM) {
                    if open_with {
                        let _ = view.update(Message::Menu(menu::Message::OpenWithRequested));
                    }
                    apply(&mut view);
                    if popover_open(&view) {
                        wrong.push(format!("{change}, {how}, Open with: {open_with}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "still open:\n{}", wrong.join("\n"));
    }

    /// The click was made on the menu before it was seen to close.
    #[test]
    fn a_late_click_on_a_closed_menu_does_nothing() {
        let mut wrong = Vec::new();
        for (change, apply) in OTHER_ITEMS {
            for row in item_rows() {
                for (how, mut view) in opened(ON_AN_ITEM) {
                    apply(&mut view);
                    let (_, event) = view.update(Message::Menu(row.clone()));
                    if event.is_some() || view.rename_state().is_some() || popover_open(&view) {
                        wrong.push(format!("{change}, {how}, {row:?}: {event:?}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn the_menu_stays_open_for_its_item_when_other_things_change() {
        for (change, apply) in SAME_ITEMS {
            for (how, mut view) in opened(ON_AN_ITEM) {
                apply(&mut view);
                assert!(view.menu_open(), "{change}, {how}");
                let (_, event) = view.update(Message::Menu(menu::Message::DeleteRequested));
                let Some(Event::DeleteRequested(targets, _)) = event else {
                    panic!("{change}, {how}: {event:?}");
                };
                assert_eq!(targets, [here().join("a")], "{change}, {how}");
            }
        }
    }

    #[test]
    fn showing_the_item_the_menu_is_for_leaves_it_open() {
        for (how, mut view) in opened(ON_AN_ITEM) {
            show(&mut view, here(), "a");
            assert!(view.menu_open(), "{how}");
        }
    }

    #[test]
    fn a_menu_for_several_items_closes_when_one_of_them_goes() {
        let open = || {
            let mut view = listed_view(rows());
            let _ = view.update(Message::Action(Action::SelectAll));
            let _ = view.update(Message::Context(context::Message::RowPressed(1)));
            assert!(view.menu_open());
            view
        };
        let mut view = open();
        watch(&mut view, DirEvent::Removed("c".into()));
        assert!(!view.menu_open());

        let (_, event) = open().update(Message::Menu(menu::Message::BulkRenameRequested));
        let Some(Event::BulkRenameRequested(request)) = event else {
            panic!("expected BulkRenameRequested, got {event:?}");
        };
        assert_eq!(request.selected, ["a", "b", "c"]);
    }

    #[test]
    fn hiding_the_item_closes_its_menu() {
        let mut view = listed_view(rows());
        let _ = view.update(Message::Action(Action::ToggleHidden));
        view.selection.click(0, ".h".into());
        let _ = view.update(Message::Menu(menu::Message::Open));
        let _ = view.update(Message::Action(Action::ToggleHidden));
        assert!(!view.menu_open());
    }

    #[test]
    fn a_folder_menu_closes_when_something_is_selected_and_not_before() {
        let selecting: [(&str, Step); 3] = [
            ("show an item", |view| show(view, here(), "b")),
            ("a listing selects a new file", |view| {
                view.pending_select = Some("b".into());
                list(view, rows());
            }),
            ("a late click on a row", |view| {
                let _ = view.update(Message::RowClicked(1));
            }),
        ];
        for (change, apply) in selecting {
            for (how, mut view) in opened(ON_THE_FOLDER) {
                apply(&mut view);
                assert!(!view.menu_open(), "{change}, {how}");
            }
        }
        for (change, apply) in SAME_ITEMS {
            for (how, mut view) in opened(ON_THE_FOLDER) {
                apply(&mut view);
                assert!(view.menu_open(), "{change}, {how}");
            }
        }
    }

    /// Paste and New Folder name no item, but they were chosen for the
    /// folder that was on screen.
    #[test]
    fn a_late_click_on_a_folder_menu_does_not_reach_another_folder() {
        for row in [
            menu::Message::PasteRequested,
            menu::Message::NewFolderRequested,
            menu::Message::NewFileRequested,
            menu::Message::OpenTerminalRequested,
            menu::Message::FolderPropertiesRequested,
        ] {
            for (how, mut view) in opened(ON_THE_FOLDER) {
                show(&mut view, Location::local("/other"), "a");
                let (_, event) = view.update(Message::Menu(row.clone()));
                assert!(event.is_none(), "{how}, {row:?}: {event:?}");
            }
        }
    }

    #[test]
    fn a_rename_that_ends_closes_the_menu_opened_meanwhile() {
        let mut view = listed_view(rows());
        let _ = view.update(Message::RowClicked(0));
        let _ = view.update(Message::Action(Action::Rename));
        let sent = send_rename(&mut view, "z");
        let _ = view.update(Message::Menu(menu::Message::Open));
        assert!(view.menu_open());
        let _ = view.update(Message::RenameResult(sent, Ok(())));
        assert!(!view.menu_open());
        let (_, event) = view.update(Message::Menu(menu::Message::DeleteRequested));
        assert!(event.is_none(), "{event:?}");
    }

    /// The two files `a` and `b` swap their names: a bulk rename, or its
    /// undo, which a view hears of in the same way.
    fn swap_starts(view: &mut DirectoryView) {
        let moves = vec![("a".into(), "b".into()), ("b".into(), "a".into())];
        let _ = view.update(Message::BulkRenameStarted(here(), moves));
    }

    #[test]
    fn a_bulk_rename_closes_the_menu_of_its_files_only() {
        for (how, mut view) in opened(ON_AN_ITEM) {
            swap_starts(&mut view);
            assert!(!view.menu_open(), "{how}");
            let (_, event) = view.update(Message::Menu(menu::Message::DeleteRequested));
            assert!(event.is_none(), "{how}: {event:?}");
        }
        let mut view = listed_view(rows());
        let _ = view.update(Message::Context(context::Message::RowPressed(2)));
        swap_starts(&mut view);
        let _ = view.update(Message::BulkRenameEnded(here()));
        assert!(view.menu_open(), "`c` keeps its name");
    }

    /// The pick is dropped in the same message that opened the menu, so the
    /// menu has to be looked at after that.
    #[test]
    fn no_menu_opens_on_a_file_whose_name_is_unsure() {
        for ended in [false, true] {
            let mut view = listed_view(rows());
            swap_starts(&mut view);
            if ended {
                let _ = view.update(Message::BulkRenameEnded(here()));
            }
            let _ = view.update(Message::Context(context::Message::RowPressed(0)));
            assert_eq!(view.selected_count(), 0, "ended: {ended}");
            assert!(!view.menu_open(), "ended: {ended}");
        }
    }

    /// The next menu is for the next items.
    #[test]
    fn a_menu_opened_again_works() {
        let mut view = listed_view(rows());
        let _ = view.update(Message::Context(context::Message::RowPressed(0)));
        show(&mut view, here(), "b");
        let _ = view.update(Message::Context(context::Message::RowPressed(1)));
        let (_, event) = view.update(Message::Menu(menu::Message::CutRequested));
        let Some(Event::CutRequested(targets)) = event else {
            panic!("expected CutRequested, got {event:?}");
        };
        assert_eq!(targets, [here().join("b")]);
    }
}
