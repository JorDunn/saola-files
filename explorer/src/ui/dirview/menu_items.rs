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
//! The type of an item can change while the popover stays: a late look at its
//! content, or a rewrite in place. The host's rows and the Open-with list
//! follow it. No row ever takes another's place, as a click may be on its
//! way: a row that no longer applies is kept, switched off, and a new one is
//! added at the end. `ui::anchored` keeps the popover where it opened.
//!
//! Another file under an item's name looks the same in the rows, so the
//! watcher's reports of a name being taken close the popover too. The view's
//! own rename, New File and New Folder are reported the same way, sometimes
//! seconds later. Those reports are told apart by what the view did, never
//! by how long ago: each is expected once (`sent_rename.rs`, [`OwnCreates`]),
//! and only a report that is expected is let through.
//!
//! A click can already be on its way when the popover closes. It is ignored
//! ([`DirectoryView::menu_is_outdated`]), so what was opened for is
//! remembered until the next popover opens.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::time::SystemTime;

use iced::Task;

use crate::core::failure::Incident;
use crate::core::fs::entry::{EntryKind, FileEntry};
use crate::core::vfs::Location;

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
    /// The selection and rows revisions the items were last found unchanged
    /// at. While both stand, there is nothing to look at again.
    seen: (u64, u64),
    /// The host's menu rows, found when the menu is first drawn. In a
    /// `RefCell` because `view` fills it and only has `&self`.
    actions: RefCell<Option<ActionRows>>,
    /// The applications the Open-with list has shown, by desktop-id and in
    /// the order of its rows.
    apps: RefCell<Vec<String>>,
}

/// The host's rows of one menu, and what is needed to bring them up to date.
struct ActionRows {
    /// Indexes into the host's actions, in the order of the rows.
    shown: Vec<usize>,
    /// Which of those apply now.
    fit: HashSet<usize>,
    /// Which apply to all the items whose type cannot change; `None` when
    /// there is no such item.
    fixed: Option<HashSet<usize>>,
    /// The items whose type can change, with the modification time each had
    /// when last looked at.
    open: HashMap<OsString, Option<SystemTime>>,
    /// The rows and type revisions last looked at.
    seen: (u64, u64),
}

/// New File and New Folder, as far as the watcher still has to report them.
///
/// Reports come in the order of the changes, so the first one that a new name
/// is created is the view's own, whenever it arrives.
#[derive(Debug, Default)]
pub(super) struct OwnCreates {
    /// Asked for, not answered, and watched all along.
    asked: Vec<Incident>,
    /// Names reported as created while one of those was unanswered. Its
    /// report can come before its result.
    early: HashSet<OsString>,
    /// Made, and the report is still to come. A name is here twice when it
    /// was made twice.
    awaited: Vec<OsString>,
}

impl OwnCreates {
    pub(super) fn asked(&mut self, incident: Incident) {
        self.asked.push(incident);
    }

    /// The result of `incident` has come; `made` is the name it made.
    pub(super) fn ended(&mut self, incident: Incident, made: Option<&OsStr>) {
        let asked = self.asked.len();
        self.asked.retain(|known| *known != incident);
        // Not found: reports have been lost since, so none may be awaited.
        let watched = self.asked.len() != asked;
        if let Some(name) = made.filter(|name| watched && !self.early.contains(*name)) {
            self.awaited.push(name.to_owned());
        }
        if self.asked.is_empty() {
            self.early.clear();
        }
    }

    /// The watcher reports that `name` was created. Whether that is the
    /// report awaited for one of the view's own.
    pub(super) fn reported(&mut self, name: &OsStr) -> bool {
        if let Some(at) = self.awaited.iter().position(|known| known == name) {
            self.awaited.swap_remove(at);
            return true;
        }
        if !self.asked.is_empty() {
            self.early.insert(name.to_owned());
        }
        false
    }

    /// The watcher was off or lost reports: what has not come may never
    /// come, and a later report under the same name is another file's.
    pub(super) fn reports_lost(&mut self) {
        *self = OwnCreates::default();
    }

    #[cfg(test)]
    fn last_asked(&self) -> Option<Incident> {
        self.asked.last().copied()
    }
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
            seen: self.menu_stamp(),
            actions: RefCell::new(None),
            apps: RefCell::default(),
        });
    }

    fn menu_stamp(&self) -> (u64, u64) {
        (self.selection.revision(), self.rows_revision)
    }

    /// The watcher says that a file has taken `name`, and it is not the
    /// report of something the view did.
    pub(super) fn note_name_taken(&mut self, name: &OsStr) {
        if let Some(menu) = self.menu_items.as_mut() {
            menu.replaced |= menu.items.contains_key(name);
        }
    }

    /// Closes the open popover if it is outdated.
    pub(super) fn close_outdated_menu(&mut self) -> Task<Message> {
        if !(self.menu_open || self.open_with_open) {
            return Task::none();
        }
        if self.menu_is_outdated() {
            return self.close_popover();
        }
        let stamp = self.menu_stamp();
        if let Some(menu) = self.menu_items.as_mut() {
            menu.seen = stamp;
        }
        Task::none()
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
        // Neither the selection nor the rows have changed. A menu for many
        // items must not cost a walk of them at every message.
        if menu.seen == self.menu_stamp() {
            return false;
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

    /// How many items the open menu acts on. Known since it opened, so that
    /// drawing it does not count them again.
    pub(crate) fn menu_item_count(&self) -> usize {
        self.menu_items
            .as_ref()
            .map_or_else(|| self.selected_entries().len(), |menu| menu.items.len())
    }

    /// The host's menu rows for the items, in the order they are drawn: each
    /// action's index, and whether it applies now. `fits` names the actions
    /// that apply to all of the entries it is given. `can_change` says
    /// whether an item's type can change under an unchanged name, and
    /// `types` changes whenever such a type may have.
    pub(crate) fn menu_actions(
        &self,
        types: u64,
        can_change: impl Fn(&FileEntry) -> bool,
        fits: impl Fn(&[&FileEntry]) -> Vec<usize>,
    ) -> Vec<(usize, bool)> {
        let Some(menu) = &self.menu_items else {
            let found = fits(&self.selected_entries());
            return found.into_iter().map(|index| (index, true)).collect();
        };
        // Nothing borrows it twice; if something ever does, no rows are
        // better than a panic.
        let Ok(mut cache) = menu.actions.try_borrow_mut() else {
            return Vec::new();
        };
        let seen = (self.rows_revision, types);
        let rows = match cache.as_mut() {
            Some(rows) => {
                // Only the items that can change their type are looked at
                // again, and only when they or the known types have.
                if rows.seen != seen && !rows.open.is_empty() {
                    let open: Vec<&FileEntry> = self
                        .selected_rows()
                        .filter(|entry| rows.open.contains_key(&entry.name))
                        .collect();
                    let touched = rows.seen.1 != types
                        || open
                            .iter()
                            .any(|entry| rows.open.get(&entry.name) != Some(&entry.modified));
                    if touched {
                        rows.look(&open, &fits);
                    }
                }
                rows.seen = seen;
                rows
            }
            None => {
                let (open, fixed): (Vec<&FileEntry>, Vec<&FileEntry>) = self
                    .selected_entries()
                    .into_iter()
                    .partition(|entry| can_change(entry));
                let fixed = (!fixed.is_empty()).then(|| fits(&fixed).into_iter().collect());
                let mut rows = ActionRows {
                    shown: Vec::new(),
                    fit: HashSet::new(),
                    fixed,
                    open: HashMap::new(),
                    seen,
                };
                rows.look(&open, &fits);
                cache.insert(rows)
            }
        };
        rows.shown
            .iter()
            .map(|index| (*index, rows.fit.contains(index)))
            .collect()
    }

    /// Whether the Open-with list has had a row, as far as it has been drawn.
    pub(crate) fn menu_lists_apps(&self) -> bool {
        self.menu_items
            .as_ref()
            .is_some_and(|menu| menu.apps.try_borrow().is_ok_and(|shown| !shown.is_empty()))
    }

    /// The rows of the Open-with list, by desktop-id: the applications it has
    /// shown before, in their places, then the new ones of `now`.
    pub(crate) fn menu_apps(&self, now: &[&str]) -> Vec<String> {
        let listed = || now.iter().map(|id| (*id).to_owned()).collect();
        let Some(Ok(mut shown)) = self.menu_items.as_ref().map(|m| m.apps.try_borrow_mut()) else {
            return listed();
        };
        for id in now {
            if !shown.iter().any(|known| known == id) {
                shown.push((*id).to_owned());
            }
        }
        shown.clone()
    }

    /// The rows every action on the selection works on.
    fn selected_rows(&self) -> impl Iterator<Item = &FileEntry> {
        self.entries
            .iter()
            .inspect(|_| super::watch::visited(1))
            .filter(|entry| self.selection.is_selected(&entry.name))
    }
}

impl ActionRows {
    /// Works out which actions apply, `open` being the items whose type can
    /// change. A row for an action that did not apply before goes last.
    fn look(&mut self, open: &[&FileEntry], fits: impl Fn(&[&FileEntry]) -> Vec<usize>) {
        self.open = open
            .iter()
            .map(|entry| (entry.name.clone(), entry.modified))
            .collect();
        let fit: Vec<usize> = match &self.fixed {
            _ if !open.is_empty() => {
                let mut fit = fits(open);
                if let Some(fixed) = &self.fixed {
                    fit.retain(|index| fixed.contains(index));
                }
                fit
            }
            Some(fixed) => {
                let mut fit: Vec<usize> = fixed.iter().copied().collect();
                fit.sort_unstable();
                fit
            }
            None => Vec::new(),
        };
        for index in &fit {
            if !self.shown.contains(index) {
                self.shown.push(*index);
            }
        }
        self.fit = fit.into_iter().collect();
    }
}

fn traits(entry: &FileEntry) -> Traits {
    (entry.kind, entry.is_symlink)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::super::watch::ROWS_VISITED;
    use super::super::{Event, context, menu};
    use super::*;
    use crate::action::Action;
    use crate::core::apps::AppsDb;
    use crate::core::fs::bulk_rename::schedule;
    use crate::core::fs::create::NewKind;
    use crate::core::fs::entry::FileEntry;
    use crate::core::mime::MimeDb;
    use crate::core::thumbs::ThumbCache;
    use crate::core::vfs::{DirEvent, VfsError};
    use crate::options::{MenuAction, SortKey, View};
    use midgard::Theme;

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
                view.actions = vec![MenuAction {
                    name: "Act".to_owned(),
                    token: "act %F".to_owned(),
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
        let _ = view.update(Message::BulkRenameEnded(here(), Vec::new()));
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
                let _ = view.update(Message::BulkRenameEnded(here(), Vec::new()));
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

    // ── the view's own rename, New File and New Folder ──────────────────

    /// `a` renamed to `z` here, and the result is in the rows. The
    /// watcher's report has not come yet.
    fn renamed_here() -> DirectoryView {
        let mut view = listed_view(rows());
        let _ = view.update(Message::RowClicked(0));
        let _ = view.update(Message::Action(Action::Rename));
        let sent = send_rename(&mut view, "z");
        let _ = view.update(Message::RenameResult(sent, Ok(())));
        view
    }

    /// The listing after a New File or New Folder, which opens the name
    /// field on it; the field is left with Escape.
    fn list_the_new(view: &mut DirectoryView, new: FileEntry) {
        let mut with_new = rows();
        with_new.push(new);
        list(view, with_new);
        let _ = view.update(Message::RenameCancelled);
    }

    fn ask_for(view: &mut DirectoryView, kind: NewKind) -> Incident {
        let _ = view.create_new(kind);
        view.own_creates.last_asked().expect("a create was asked")
    }

    fn created(view: &mut DirectoryView, asked: Incident, kind: NewKind, name: &str) {
        let result = Message::CreateResult(asked, here(), kind, name.into(), Ok(()));
        let _ = view.update(result);
    }

    /// `n` made here and listed, with the watcher's report still to come.
    fn made_here(kind: NewKind) -> DirectoryView {
        let mut view = listed_view(rows());
        let asked = ask_for(&mut view, kind);
        created(&mut view, asked, kind, "n");
        list_the_new(&mut view, new_entry(kind));
        view
    }

    fn new_entry(kind: NewKind) -> FileEntry {
        match kind {
            NewKind::Folder => dir("n"),
            NewKind::File => file("n"),
        }
    }

    fn menu_on(view: &mut DirectoryView, name: &str) {
        let row = view.row_of(OsStr::new(name)).expect("a row");
        let _ = view.update(Message::Context(context::Message::RowPressed(row)));
        assert!(view.menu_open());
    }

    /// The menu is still open and its click reaches `name`.
    fn assert_menu_works(view: &mut DirectoryView, name: &str, case: &str) {
        assert!(view.menu_open(), "{case}: closed");
        let (_, event) = view.update(Message::Menu(menu::Message::DeleteRequested));
        let Some(Event::DeleteRequested(targets, _)) = event else {
            panic!("{case}: {event:?}");
        };
        assert_eq!(targets, [here().join(name)], "{case}");
    }

    fn watch_all(view: &mut DirectoryView, events: Vec<DirEvent>) {
        let _ = view.update(Message::WatchedIn(here(), events));
    }

    #[test]
    fn the_late_report_of_an_own_rename_leaves_the_menu_open() {
        let changed = || DirEvent::Changed("b".into());
        let other = || DirEvent::Created("q".into());
        let own = || renamed("a", "z");
        let cases: [(&str, Vec<Vec<DirEvent>>); 4] = [
            ("alone", vec![vec![own()]]),
            (
                "after other reports",
                vec![vec![changed(), other()], vec![own()]],
            ),
            (
                "before other reports",
                vec![vec![own(), changed(), other()]],
            ),
            (
                "between other reports",
                vec![vec![changed(), own(), other()]],
            ),
        ];
        for (case, batches) in cases {
            let mut view = renamed_here();
            menu_on(&mut view, "z");
            for events in batches {
                watch_all(&mut view, events);
            }
            assert_menu_works(&mut view, "z", case);
        }
    }

    #[test]
    fn two_own_renames_reported_late_leave_the_menu_open() {
        let mut view = renamed_here();
        menu_on(&mut view, "b");
        let _ = view.update(Message::Menu(menu::Message::RenameRequested));
        let sent = send_rename(&mut view, "a");
        let _ = view.update(Message::RenameResult(sent, Ok(())));
        menu_on(&mut view, "a");
        watch_all(&mut view, vec![renamed("a", "z")]);
        watch_all(&mut view, vec![renamed("b", "a")]);
        assert_menu_works(&mut view, "a", "two renames");
    }

    #[test]
    fn a_second_report_of_the_same_rename_closes_the_menu() {
        let mut view = renamed_here();
        menu_on(&mut view, "z");
        watch_all(&mut view, vec![renamed("a", "z")]);
        assert!(view.menu_open());
        watch_all(&mut view, vec![renamed("a", "z")]);
        assert!(!view.menu_open());
    }

    #[test]
    fn a_real_replacement_around_the_late_report_closes_the_menu() {
        let own = || renamed("a", "z");
        let theirs = || renamed("b", "z");
        let moved_in = || DirEvent::Created("z".into());
        let cases: [(&str, Vec<Vec<DirEvent>>); 5] = [
            ("renamed onto it after", vec![vec![own()], vec![theirs()]]),
            ("renamed onto it, one batch", vec![vec![own(), theirs()]]),
            ("moved in after", vec![vec![own()], vec![moved_in()]]),
            ("renamed onto it before", vec![vec![theirs()], vec![own()]]),
            ("moved in before", vec![vec![moved_in(), own()]]),
        ];
        for (case, batches) in cases {
            let mut view = renamed_here();
            menu_on(&mut view, "z");
            for events in batches {
                watch_all(&mut view, events);
            }
            assert!(!view.menu_open(), "{case}");
        }
    }

    #[test]
    fn the_late_report_of_an_own_new_item_leaves_the_menu_open() {
        for kind in [NewKind::Folder, NewKind::File] {
            let own = || DirEvent::Created("n".into());
            let other = || DirEvent::Created("q".into());
            for events in [
                vec![own()],
                vec![other(), own(), DirEvent::Changed("n".into())],
            ] {
                let mut view = made_here(kind);
                menu_on(&mut view, "n");
                watch_all(&mut view, events);
                assert_menu_works(&mut view, "n", &format!("{kind:?}"));
            }
        }
    }

    /// The old `n` was removed before the new one was made, and both reports
    /// are late.
    #[test]
    fn a_late_removal_before_the_report_of_a_new_item_is_not_a_replacement() {
        let mut view = listed_view(rows());
        for _ in 0..2 {
            let asked = ask_for(&mut view, NewKind::File);
            created(&mut view, asked, NewKind::File, "n");
        }
        list_the_new(&mut view, file("n"));
        menu_on(&mut view, "n");
        watch_all(&mut view, vec![DirEvent::Created("n".into())]);
        watch_all(&mut view, vec![DirEvent::Created("n".into())]);
        assert_menu_works(&mut view, "n", "made twice");
    }

    #[test]
    fn a_real_replacement_of_a_new_item_closes_the_menu() {
        let own = || DirEvent::Created("n".into());
        let cases: [(&str, Vec<DirEvent>); 3] = [
            ("moved in over it", vec![own(), own()]),
            ("renamed onto it", vec![own(), renamed("b", "n")]),
            ("renamed onto it first", vec![renamed("b", "n"), own()]),
        ];
        for (case, events) in cases {
            let mut view = made_here(NewKind::File);
            menu_on(&mut view, "n");
            watch_all(&mut view, events);
            assert!(!view.menu_open(), "{case}");
        }
    }

    /// Nothing is left to come that could be taken for a later file.
    #[test]
    fn no_report_is_awaited_for_an_item_that_was_reported_first_or_not_watched() {
        type Gap = fn(&mut DirectoryView);
        let gaps: [(&str, Gap); 3] = [
            ("reported before the result", |view| {
                watch(view, DirEvent::Created("n".into()));
            }),
            ("reports lost", |view| watch(view, DirEvent::Overflow)),
            ("the folder was left", |view| {
                show(view, Location::local("/other"), "a");
                show(view, here(), "a");
            }),
        ];
        for (case, gap) in gaps {
            let mut view = listed_view(rows());
            let asked = ask_for(&mut view, NewKind::File);
            gap(&mut view);
            created(&mut view, asked, NewKind::File, "n");
            list_the_new(&mut view, file("n"));
            menu_on(&mut view, "n");
            watch(&mut view, DirEvent::Created("n".into()));
            assert!(!view.menu_open(), "{case}");
        }
        for (case, gap) in &gaps[1..] {
            let mut view = made_here(NewKind::File);
            gap(&mut view);
            list_the_new(&mut view, file("n"));
            menu_on(&mut view, "n");
            watch(&mut view, DirEvent::Created("n".into()));
            assert!(!view.menu_open(), "after the result, {case}");
        }
    }

    /// A busy folder cuts the reports into batches anywhere (#287).
    #[test]
    fn an_own_rename_report_cut_into_two_batches_leaves_the_menu_open() {
        let events = [
            // About a file that had the name before this rename.
            DirEvent::Removed("z".into()),
            DirEvent::Changed("b".into()),
            renamed("a", "z"),
            DirEvent::Created("q".into()),
        ];
        for split in 1..events.len() {
            let mut view = renamed_here();
            menu_on(&mut view, "z");
            let (first, second) = events.split_at(split);
            watch_all(&mut view, first.to_vec());
            watch_all(&mut view, second.to_vec());
            assert_menu_works(&mut view, "z", &format!("cut at {split}"));
        }
    }

    // ── a menu that closes behind a dialog ──────────────────────────────

    #[test]
    fn a_menu_closing_behind_a_dialog_leaves_the_focus_alone() {
        for covered in [false, true] {
            let mut view = listed_view(rows());
            let _ = view.update(Message::RowClicked(0));
            view.path_edit = Some("/ho".to_owned());
            let _ = view.update(Message::Menu(menu::Message::Open));
            view.set_covered(covered);
            let gone = DirEvent::Removed("a".into());
            let (task, _) = view.update(Message::WatchedIn(here(), vec![gone]));
            assert!(!view.menu_open());
            assert_eq!(task.units() == 0, covered, "covered: {covered}");
        }
    }

    // ── where a Menu-key menu hangs ─────────────────────────────────────

    fn menu_key_on(mode: View, name: &str) -> DirectoryView {
        let mut view = listed_view(vec![file("b"), file("c"), file("d")]);
        view.view_mode = mode;
        let row = view.row_of(OsStr::new(name));
        view.selection.set_cursor(row);
        let _ = view.update(Message::Action(Action::OpenContextMenu));
        assert!(view.menu_open());
        view
    }

    fn anchor(view: &DirectoryView) -> Option<iced::Rectangle> {
        view.menu_anchor_rect(&midgard::theme::SIZES)
    }

    #[test]
    fn a_menu_key_menu_stays_in_place_while_the_rows_move() {
        let moves: [(&str, Step); 5] = [
            ("a file added above", |view| {
                let added = vec![("a".into(), Some(file("a")))];
                let _ = view.update(Message::WatchRefreshed(here(), added));
            }),
            ("a file removed above", |view| {
                watch(view, DirEvent::Removed("b".into()));
            }),
            ("another sort order", |view| {
                let _ = view.update(Message::HeaderClicked(SortKey::Name));
            }),
            ("Open with", |view| {
                let _ = view.update(Message::Menu(menu::Message::OpenWithRequested));
                watch(view, DirEvent::Removed("b".into()));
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
        for mode in [View::List, View::Grid] {
            for (change, apply) in moves {
                let mut view = menu_key_on(mode, "c");
                let before = anchor(&view);
                apply(&mut view);
                assert!(popover_open(&view), "{change}, {mode:?}");
                assert_eq!(anchor(&view), before, "{change}, {mode:?}");
            }
            let mut view = menu_key_on(mode, "c");
            watch(&mut view, DirEvent::Removed("c".into()));
            assert!(!view.menu_open(), "its item is removed, {mode:?}");
        }
    }

    #[test]
    fn a_menu_key_menu_opened_again_is_beside_its_row() {
        let mut view = menu_key_on(View::List, "c");
        let before = anchor(&view).expect("an anchor");
        let _ = view.update(Message::Menu(menu::Message::Close));
        watch(&mut view, DirEvent::Removed("b".into()));
        let _ = view.update(Message::Action(Action::OpenContextMenu));
        let after = anchor(&view).expect("an anchor");
        assert_eq!(after.y, before.y - midgard::theme::SIZES.list_row);
    }

    // ── what an open menu costs ─────────────────────────────────────────

    fn visits(work: impl FnOnce()) -> usize {
        ROWS_VISITED.with(|count| count.set(0));
        work();
        ROWS_VISITED.with(|count| count.get())
    }

    fn draw(view: &DirectoryView) {
        let theme = Theme::classic(midgard::theme::Mode::Light);
        let (mime, apps) = (MimeDb::default(), AppsDb::build(&[], &[]));
        let thumbs = ThumbCache::new(1);
        drop(view.view(&theme, &mime, &thumbs, &apps, false, iced::Padding::ZERO));
    }

    const MANY: usize = 500;

    fn menu_on_many() -> DirectoryView {
        let rows = (0..MANY).map(|i| file(&format!("f{i:04}"))).collect();
        let mut view = listed_view(rows);
        view.actions = vec![MenuAction {
            name: "Act".to_owned(),
            token: "act %F".to_owned(),
            mimetypes: Vec::new(),
            schemes: Vec::new(),
        }];
        let _ = view.update(Message::Action(Action::SelectAll));
        let _ = view.update(Message::Context(context::Message::RowPressed(0)));
        assert!(view.menu_open());
        view
    }

    #[test]
    fn a_message_that_changes_no_row_does_not_walk_the_selected_items() {
        let mut view = menu_on_many();
        let walked = visits(|| {
            for _ in 0..3 {
                let _ = view.update(Message::Menu(menu::Message::Swallow));
                let at = iced::Point::ORIGIN;
                let _ = view.update(Message::Context(context::Message::PointerPressed(at)));
            }
        });
        assert_eq!(walked, 0);
        assert!(view.menu_open());
    }

    #[test]
    fn drawing_an_open_menu_again_does_not_walk_the_selected_items() {
        let view = menu_on_many();
        let first = visits(|| draw(&view));
        assert!(first <= 2 * MANY, "{first} rows looked at");
        assert_eq!(visits(|| draw(&view)), 0);
        let mut view = view;
        let _ = view.update(Message::Menu(menu::Message::OpenWithRequested));
        let walked = visits(|| draw(&view));
        assert!(walked <= 1, "Open with: {walked} rows looked at");
    }

    #[test]
    fn a_menu_choice_looks_at_each_row_a_few_times() {
        let mut view = menu_on_many();
        let walked = visits(|| {
            let _ = view.update(Message::Menu(menu::Message::DeleteRequested));
        });
        assert!(walked <= 4 * MANY, "{walked} rows looked at");
    }

    /// The items are looked at again when the rows do change.
    #[test]
    fn a_menu_for_many_items_still_closes_when_one_of_them_goes() {
        let mut view = menu_on_many();
        let _ = view.update(Message::Menu(menu::Message::Swallow));
        watch(&mut view, DirEvent::Removed("f0007".into()));
        assert!(!view.menu_open());
    }

    // ── the reports of the view's own bulk renames (#284) ───────────────

    fn pairs(of: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        of.iter().map(|(a, b)| (a.into(), b.into())).collect()
    }

    fn files(names: &[&str]) -> Vec<FileEntry> {
        names.iter().map(|name| file(name)).collect()
    }

    fn start(view: &mut DirectoryView, moves: &[(&str, &str)]) {
        let _ = view.update(Message::BulkRenameStarted(here(), pairs(moves)));
    }

    /// The batch ends, having made `steps`, and the folder is listed.
    fn end(view: &mut DirectoryView, steps: &[(&str, &str)], then: &[&str]) {
        let _ = view.update(Message::BulkRenameEnded(here(), pairs(steps)));
        let _ = view.update(Message::Action(Action::Refresh));
        let number = std::sync::Arc::new(view.readings);
        let _ = view.update(Message::Read(number, here(), Ok(files(then))));
    }

    fn reports(steps: &[(&str, &str)]) -> Vec<DirEvent> {
        steps.iter().map(|(a, b)| renamed(a, b)).collect()
    }

    /// One batch of renames, what it did and what the folder then holds.
    struct Batched {
        case: &'static str,
        before: &'static [&'static str],
        moves: &'static [(&'static str, &'static str)],
        steps: &'static [(&'static str, &'static str)],
        after: &'static [&'static str],
    }

    const SWAP: Batched = Batched {
        case: "swap",
        before: &["a", "b", "c"],
        moves: &[("a", "b"), ("b", "a")],
        steps: &[("a", ".t"), ("b", "a"), (".t", "b")],
        after: &["a", "b", "c"],
    };

    const CHAIN: Batched = Batched {
        case: "chain",
        before: &["a", "b", "c"],
        moves: &[("a", "b"), ("b", "d")],
        steps: &[("b", "d"), ("a", "b")],
        after: &["b", "c", "d"],
    };

    /// `batch` run in a new view, with no report delivered yet.
    fn ran(mode: View, batch: &Batched) -> DirectoryView {
        let mut view = listed_view(files(batch.before));
        view.view_mode = mode;
        watching(&mut view);
        start(&mut view, batch.moves);
        end(&mut view, batch.steps, batch.after);
        view
    }

    /// The folder's watch says that it is in place.
    fn watching(view: &mut DirectoryView) {
        let started = Message::WatchStarted(view.location.clone(), view.watch_generation);
        let _ = view.update(started);
    }

    /// The ways to cut `events` into the batches they arrive in: all at
    /// once, one by one, and in two parts.
    fn cuts(events: &[DirEvent]) -> Vec<Vec<Vec<DirEvent>>> {
        let mut cuts = vec![
            vec![events.to_vec()],
            events.iter().map(|event| vec![event.clone()]).collect(),
        ];
        for at in 1..events.len() {
            let (first, second) = events.split_at(at);
            cuts.push(vec![first.to_vec(), second.to_vec()]);
        }
        cuts
    }

    /// The reverse of `batch`, as its undo does it.
    fn undone(steps: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
        steps.iter().rev().map(|(a, b)| (*b, *a)).collect()
    }

    #[test]
    fn late_reports_of_a_bulk_rename_leave_the_menu_open() {
        for mode in [View::List, View::Grid] {
            for batch in [&SWAP, &CHAIN] {
                for name in batch.after {
                    for cut in cuts(&reports(batch.steps)) {
                        let mut view = ran(mode, batch);
                        menu_on(&mut view, name);
                        for events in cut.clone() {
                            watch_all(&mut view, events);
                        }
                        let case = format!("{}, {name}, {mode:?}, {cut:?}", batch.case);
                        assert_menu_works(&mut view, name, &case);
                    }
                }
            }
        }
    }

    /// Some reports come while the batch runs, the others late.
    #[test]
    fn reports_that_come_during_the_batch_are_not_awaited_again() {
        let events = reports(SWAP.steps);
        for early in 0..=events.len() {
            let mut view = listed_view(files(SWAP.before));
            watching(&mut view);
            start(&mut view, SWAP.moves);
            watch_all(&mut view, events[..early].to_vec());
            end(&mut view, SWAP.steps, SWAP.after);
            menu_on(&mut view, "a");
            watch_all(&mut view, events[early..].to_vec());
            assert_menu_works(&mut view, "a", &format!("{early} early"));
            // Every report has come now: another is someone else's.
            for event in events.clone() {
                menu_on(&mut view, "a");
                watch_all(&mut view, vec![event.clone()]);
                // Only the last step leaves the name `a` alone.
                let other_name = event == renamed(".t", "b");
                assert_eq!(view.menu_open(), other_name, "{early} early, {event:?}");
                let _ = view.update(Message::Menu(menu::Message::Close));
            }
        }
    }

    #[test]
    fn late_reports_of_an_undone_bulk_rename_leave_the_menu_open() {
        for batch in [&SWAP, &CHAIN] {
            let back = undone(batch.steps);
            let back_moves = undone(batch.moves);
            // The rename's own reports: not one, or all of them, before the
            // undo starts.
            for first in [0, batch.steps.len()] {
                for name in batch.before {
                    let mut view = ran(View::List, batch);
                    watch_all(&mut view, reports(&batch.steps[..first]));
                    start(&mut view, &back_moves);
                    end(&mut view, &back, batch.before);
                    menu_on(&mut view, name);
                    watch_all(&mut view, reports(&batch.steps[first..]));
                    watch_all(&mut view, reports(&back));
                    let case = format!("{}, {name}, {first} first", batch.case);
                    assert_menu_works(&mut view, name, &case);
                }
            }
        }
    }

    #[test]
    fn late_reports_leave_a_menu_on_several_items_open() {
        let moves = [("a", "z")];
        for mode in [View::List, View::Grid] {
            let mut view = listed_view(files(&["a", "b", "c"]));
            view.view_mode = mode;
            watching(&mut view);
            start(&mut view, &moves);
            end(&mut view, &moves, &["b", "c", "z"]);
            let _ = view.update(Message::Action(Action::SelectAll));
            menu_on(&mut view, "z");
            watch_all(&mut view, reports(&moves));
            assert!(view.menu_open(), "{mode:?}");
            let (_, event) = view.update(Message::Menu(menu::Message::DeleteRequested));
            let Some(Event::DeleteRequested(targets, _)) = event else {
                panic!("{event:?}");
            };
            assert_eq!(targets, ["b", "c", "z"].map(|name| here().join(name)));
        }
    }

    /// Another program changes the files during the rename or around its
    /// reports.
    #[test]
    fn a_replacement_around_the_reports_of_a_batch_closes_the_menu() {
        let own = || reports(SWAP.steps);
        let with = |more: Vec<DirEvent>| [own(), more].concat();
        let cases: [(&str, Vec<DirEvent>); 6] = [
            ("renamed onto it", with(vec![renamed("c", "a")])),
            (
                "moved in over it",
                with(vec![DirEvent::Created("a".into())]),
            ),
            ("a step made twice", with(vec![renamed("b", "a")])),
            ("swapped by another", with(reports(SWAP.steps))),
            ("removed", with(vec![DirEvent::Removed("a".into())])),
            (
                "a step reported as two halves, then made by another",
                vec![
                    renamed("a", ".t"),
                    DirEvent::Removed("b".into()),
                    DirEvent::Created("c".into()),
                    renamed(".t", "b"),
                    renamed("b", "a"),
                ],
            ),
        ];
        for (case, events) in cases {
            for cut in cuts(&events) {
                let mut view = ran(View::List, &SWAP);
                menu_on(&mut view, "a");
                for events in cut.clone() {
                    watch_all(&mut view, events);
                }
                assert!(!view.menu_open(), "{case}, {cut:?}");
            }
        }
    }

    /// What has not come may never come, so nothing is awaited.
    #[test]
    fn no_report_of_a_batch_is_awaited_after_reports_are_lost_or_unwatched() {
        type Gap = fn(&mut DirectoryView);
        let gaps: [(&str, Gap); 2] = [
            ("reports lost", |view| watch(view, DirEvent::Overflow)),
            ("the folder was left", |view| {
                show(view, Location::local("/other"), "a");
                let _ = view.update(Message::TargetResolved(here(), None, Ok(files(SWAP.after))));
            }),
        ];
        for (case, gap) in gaps {
            for during in [false, true] {
                let mut view = listed_view(files(SWAP.before));
                watching(&mut view);
                start(&mut view, SWAP.moves);
                if during {
                    gap(&mut view);
                }
                end(&mut view, SWAP.steps, SWAP.after);
                if !during {
                    gap(&mut view);
                    // The listing that follows lost reports.
                    let _ = view.update(Message::Action(Action::Refresh));
                    let number = std::sync::Arc::new(view.readings);
                    let listing = Ok(files(SWAP.after));
                    let _ = view.update(Message::Read(number, here(), listing));
                }
                menu_on(&mut view, "a");
                watch_all(&mut view, vec![renamed("b", "a")]);
                assert!(!view.menu_open(), "{case}, during: {during}");
            }
        }
    }

    /// A server sends no reports: the menu opened on the new listing stays
    /// over the next one.
    #[cfg(feature = "sftp")]
    #[test]
    fn a_menu_on_a_server_stays_open_after_a_bulk_rename() {
        let server = Location::parse("sftp://host/dir");
        let listed = |view: &mut DirectoryView, names: &[&str]| {
            let _ = view.update(Message::Listed(server.clone(), Ok(files(names))));
        };
        let mut view = DirectoryView::new(server.clone(), &config());
        listed(&mut view, SWAP.before);
        let moves = pairs(SWAP.moves);
        let _ = view.update(Message::BulkRenameStarted(server.clone(), moves));
        let _ = view.update(Message::BulkRenameEnded(server.clone(), pairs(SWAP.steps)));
        let _ = view.update(Message::Action(Action::Refresh));
        let number = std::sync::Arc::new(view.readings);
        let _ = view.update(Message::Read(number, server.clone(), Ok(files(SWAP.after))));
        menu_on(&mut view, "a");
        let _ = view.update(Message::Action(Action::Refresh));
        let number = std::sync::Arc::new(view.readings);
        let _ = view.update(Message::Read(number, server.clone(), Ok(files(SWAP.after))));
        assert!(view.menu_open());
    }

    // ── what is awaited holds only while every report is heard ──────────

    fn refresh(view: &mut DirectoryView, listing: Result<Vec<FileEntry>, VfsError>) {
        let _ = view.update(Message::Action(Action::Refresh));
        let number = std::sync::Arc::new(view.readings);
        let _ = view.update(Message::Read(number, here(), listing));
    }

    fn denied() -> Result<Vec<FileEntry>, VfsError> {
        Err(VfsError::PermissionDenied {
            location: here().to_string(),
        })
    }

    /// Opens the menu on `a` after `SWAP` and `gap`, then lets another
    /// program move `b` onto it.
    fn assert_replaced_after(case: &str, mut view: DirectoryView) {
        menu_on(&mut view, "a");
        watch_all(&mut view, vec![renamed("b", "a")]);
        assert!(!view.menu_open(), "{case}");
    }

    #[test]
    fn a_failed_listing_ends_the_wait_for_reports() {
        // The listing after the batch fails.
        let mut view = listed_view(files(SWAP.before));
        watching(&mut view);
        start(&mut view, SWAP.moves);
        let _ = view.update(Message::BulkRenameEnded(here(), pairs(SWAP.steps)));
        refresh(&mut view, denied());
        refresh(&mut view, Ok(files(SWAP.after)));
        watching(&mut view);
        assert_replaced_after("after the batch", view);

        // A later one fails.
        let mut view = ran(View::List, &SWAP);
        refresh(&mut view, denied());
        refresh(&mut view, Ok(files(SWAP.after)));
        watching(&mut view);
        assert_replaced_after("later", view);
    }

    #[test]
    fn nothing_is_awaited_of_a_batch_that_starts_without_a_watch() {
        type Gap = fn(&mut DirectoryView);
        let gaps: [(&str, Gap); 3] = [
            ("the folder shows an error", |view| {
                refresh(view, denied());
            }),
            ("the watch never started", |_| {}),
            ("the watch was replaced", |view| {
                watching(view);
                refresh(view, denied());
                refresh(view, Ok(files(SWAP.before)));
            }),
        ];
        for (case, gap) in gaps {
            let mut view = listed_view(files(SWAP.before));
            gap(&mut view);
            start(&mut view, SWAP.moves);
            end(&mut view, SWAP.steps, SWAP.after);
            // A watch that starts now has not heard the batch.
            watching(&mut view);
            menu_on(&mut view, "a");
            watch_all(&mut view, vec![renamed("b", "a")]);
            assert!(!view.menu_open(), "{case}");
        }
    }

    /// An announcement that was still queued when its watch was replaced.
    #[test]
    fn a_late_announcement_of_a_replaced_watch_is_not_believed() {
        let mut view = listed_view(files(SWAP.before));
        let old = Message::WatchStarted(here(), view.watch_generation);
        refresh(&mut view, denied());
        refresh(&mut view, Ok(files(SWAP.before)));
        let _ = view.update(old);
        start(&mut view, SWAP.moves);
        end(&mut view, SWAP.steps, SWAP.after);
        assert_replaced_after("queued", view);
    }

    #[test]
    fn a_folder_that_went_or_was_left_ends_the_wait_for_reports() {
        type Gap = fn(&mut DirectoryView);
        let gaps: [(&str, Gap); 2] = [
            ("moved, removed or unmounted", |view| {
                let lost = Message::WatchLost(here(), view.watches);
                let _ = view.update(lost);
            }),
            ("another folder and back", |view| {
                let _ = view.navigate(Location::local("/other"));
                let _ = view.go_back();
            }),
        ];
        for (case, gap) in gaps {
            let mut view = ran(View::List, &SWAP);
            gap(&mut view);
            refresh(&mut view, Ok(files(SWAP.after)));
            watching(&mut view);
            menu_on(&mut view, "a");
            watch_all(&mut view, vec![renamed("b", "a")]);
            assert!(!view.menu_open(), "{case}");
        }
    }

    /// The reports that are missing may hide a change of an awaited name.
    #[test]
    fn a_menu_on_an_awaited_name_closes_when_reports_are_lost() {
        let mut view = ran(View::List, &SWAP);
        menu_on(&mut view, "a");
        watch(&mut view, DirEvent::Overflow);
        assert!(!view.menu_open());

        // Once every report has come, the menu is as sure as before.
        let mut view = ran(View::List, &SWAP);
        watch_all(&mut view, reports(SWAP.steps));
        menu_on(&mut view, "a");
        watch(&mut view, DirEvent::Overflow);
        assert!(view.menu_open());
    }

    /// The step is reported as two halves while the batch still runs.
    #[test]
    fn a_step_reported_in_halves_during_the_batch_is_not_awaited() {
        let mut view = listed_view(files(SWAP.before));
        watching(&mut view);
        start(&mut view, SWAP.moves);
        watch_all(&mut view, vec![renamed("a", ".t")]);
        let halves = vec![DirEvent::Removed("b".into()), DirEvent::Created("a".into())];
        watch_all(&mut view, halves);
        watch_all(&mut view, vec![renamed(".t", "b")]);
        end(&mut view, SWAP.steps, SWAP.after);
        assert_replaced_after("halves", view);
    }

    // ── random runs against a model ─────────────────────────────────────

    /// A folder, the watch of one view on it and what has not reached that
    /// view yet. Each file has a number, shown as its size, which stays with
    /// it through renames.
    struct Model {
        seed: u64,
        random: u64,
        disk: std::collections::BTreeMap<String, u64>,
        next: u64,
        view: DirectoryView,
        reports: std::collections::VecDeque<DirEvent>,
        /// The watcher's queue ran over and it has not said so yet.
        overflowed: bool,
        /// Every step made so far, which another program may repeat.
        steps: Vec<(String, String)>,
        /// The last batch, to undo.
        last: Vec<(String, String)>,
        /// The menu's item and its file's number, while a menu is open.
        menu: Option<(String, u64)>,
        /// A change by another program went unreported while it was open.
        unheard: bool,
    }

    impl Model {
        fn below(&mut self, limit: usize) -> usize {
            self.random ^= self.random << 13;
            self.random ^= self.random >> 7;
            self.random ^= self.random << 17;
            (self.random % limit.max(1) as u64) as usize
        }

        fn listing(&self) -> Vec<FileEntry> {
            let row = |(name, id): (&String, &u64)| FileEntry {
                size: *id,
                ..file(name)
            };
            self.disk.iter().map(row).collect()
        }

        fn list(&mut self) {
            let listing = self.listing();
            refresh(&mut self.view, Ok(listing));
        }

        /// Renames on disk unless the new name is taken.
        fn rename(&mut self, from: &str, to: &str) -> bool {
            if self.disk.contains_key(to) {
                return false;
            }
            let Some(id) = self.disk.remove(from) else {
                return false;
            };
            self.disk.insert(to.to_owned(), id);
            true
        }

        fn report(&mut self, event: DirEvent, outside: bool) {
            if self.overflowed {
                // What is sent in its place says only that reports are lost.
                self.overflowed = false;
                self.unheard |= outside;
                self.reports.push_back(DirEvent::Overflow);
            } else {
                self.reports.push_back(event);
            }
        }

        fn deliver(&mut self, count: usize) {
            let count = count.min(self.reports.len());
            if count == 0 {
                return;
            }
            let events: Vec<DirEvent> = self.reports.drain(..count).collect();
            watch_all(&mut self.view, events);
            // As the look at the reported names does, which a test does not
            // run: the rows show the folder as it is.
            self.list();
        }

        /// Renames some files among their names and free ones, through
        /// temporary names, perhaps stopping part way and rolling back.
        fn batch(&mut self, moves: Vec<(String, String)>) {
            if moves.is_empty() {
                return;
            }
            let strings = |moves: &[(String, String)]| {
                moves
                    .iter()
                    .map(|(a, b)| (a.into(), b.into()))
                    .collect::<Vec<(OsString, OsString)>>()
            };
            let _ = self
                .view
                .update(Message::BulkRenameStarted(here(), strings(&moves)));
            // Ordered as the app orders them: most steps go from one real
            // name to another, which another program can do as well.
            let taken = self.disk.keys().map(OsString::from).collect();
            let text = |name: OsString| name.to_string_lossy().into_owned();
            let mut steps: Vec<(String, String)> = schedule(&strings(&moves), &taken)
                .into_iter()
                .map(|step| (text(step.from), text(step.to)))
                .collect();
            if self.below(5) == 0 {
                steps.truncate(self.below(steps.len()));
                let back: Vec<_> = steps.iter().rev().cloned().map(|(a, b)| (b, a)).collect();
                steps.extend(back);
                self.last.clear();
            } else {
                self.last = moves.iter().cloned().map(|(a, b)| (b, a)).collect();
            }
            let mut made = Vec::new();
            for (from, to) in steps {
                if self.rename(&from, &to) {
                    self.report(renamed(&from, &to), false);
                    self.steps.push((from.clone(), to.clone()));
                    made.push((from, to));
                }
                // Reports can come while the batch runs.
                if self.below(4) == 0 {
                    let count = self.below(3);
                    self.deliver(count);
                }
            }
            let _ = self
                .view
                .update(Message::BulkRenameEnded(here(), strings(&made)));
            // The listing that follows can fail.
            if self.below(4) == 0 {
                self.failed_listing();
            } else {
                self.list();
            }
        }

        fn random_batch(&mut self) {
            let present: Vec<String> = self.disk.keys().cloned().collect();
            let mut targets = present.clone();
            targets.extend(["p", "q"].map(str::to_owned));
            targets.retain(|name| !name.starts_with('.'));
            targets.dedup();
            let mut moves = Vec::new();
            for from in present {
                if self.below(2) == 0 || targets.is_empty() {
                    continue;
                }
                let at = self.below(targets.len());
                let to = targets.swap_remove(at);
                moves.push((from, to));
            }
            // A target must be free or be given up by this batch.
            loop {
                let before = moves.len();
                let sources: Vec<String> = moves.iter().map(|(from, _)| from.clone()).collect();
                moves.retain(|(_, to)| !self.disk.contains_key(to) || sources.contains(to));
                if moves.len() == before {
                    break;
                }
            }
            moves.retain(|(from, to)| from != to);
            self.batch(moves);
        }

        fn undo(&mut self) {
            let mut moves = std::mem::take(&mut self.last);
            moves.retain(|(current, _)| self.disk.contains_key(current));
            loop {
                let before = moves.len();
                let sources: Vec<String> = moves.iter().map(|(from, _)| from.clone()).collect();
                moves.retain(|(_, to)| !self.disk.contains_key(to) || sources.contains(to));
                if moves.len() == before {
                    break;
                }
            }
            self.batch(moves);
        }

        /// Another program changes a file.
        fn outside(&mut self) {
            let present: Vec<String> = self.disk.keys().cloned().collect();
            if present.is_empty() {
                return;
            }
            // Often a rename that the app has made before, and onto the menu's
            // item if there is one: the change hardest to tell from its own.
            let mut again: Vec<(String, String)> = self
                .steps
                .iter()
                .filter(|(from, _)| self.disk.contains_key(from) && !from.starts_with('.'))
                .filter(|(_, to)| !to.starts_with('.'))
                .cloned()
                .collect();
            if let Some((name, _)) = &self.menu
                && again.iter().any(|(_, to)| to == name)
            {
                again.retain(|(_, to)| to == name);
            }
            if !again.is_empty() && self.below(4) != 0 {
                let (from, to) = again[self.below(again.len())].clone();
                let id = self.disk.remove(&from).unwrap_or_default();
                self.disk.insert(to.clone(), id);
                self.report(renamed(&from, &to), true);
                return;
            }
            let from = present[self.below(present.len())].clone();
            match self.below(3) {
                0 => {
                    let to = ["p", "q", "a", "b"][self.below(4)].to_owned();
                    if from != to {
                        let id = self.disk.remove(&from).unwrap_or_default();
                        self.disk.insert(to.clone(), id);
                        self.report(renamed(&from, &to), true);
                    }
                }
                1 => {
                    self.disk.remove(&from);
                    self.report(DirEvent::Removed(from.into()), true);
                }
                _ => {
                    self.next += 1;
                    self.disk.insert(from.clone(), self.next);
                    self.report(DirEvent::Created(from.into()), true);
                }
            }
        }

        /// The listing fails; what was still to be reported is lost with the
        /// watch, and another program may change things before the next one.
        fn failed_listing(&mut self) {
            refresh(&mut self.view, denied());
            self.reports.clear();
            self.overflowed = false;
            if self.below(2) == 0 {
                self.outside();
                self.reports.clear();
            }
            self.list();
            watching(&mut self.view);
        }

        fn open_menu(&mut self) {
            let rows = self.view.visible.len();
            if rows == 0 {
                return;
            }
            let _ = self.view.update(Message::Menu(menu::Message::Close));
            let row = self.below(rows);
            let _ = self
                .view
                .update(Message::Context(context::Message::RowPressed(row)));
            self.menu = None;
            // Opened while a loss is still to be told, its row can be of a
            // file that is gone, which no report will say.
            self.unheard = self.overflowed || self.reports.contains(&DirEvent::Overflow);
            if self.view.menu_open() {
                let entry = self.view.entry_at(row).expect("a row");
                let name = entry.name.to_string_lossy().into_owned();
                self.menu = Some((name, entry.size));
            }
        }

        /// Once every report is in, an open menu is on the file it was
        /// opened on.
        fn check(&mut self, after: &str) {
            if !self.view.menu_open() {
                self.menu = None;
            }
            if !self.reports.is_empty() || self.overflowed || self.unheard {
                return;
            }
            if let Some((name, id)) = &self.menu {
                assert_eq!(
                    self.disk.get(name),
                    Some(id),
                    "seed {}, after {after}: menu on {name}",
                    self.seed
                );
            }
        }
    }

    #[test]
    fn random_runs_leave_no_menu_on_a_changed_file() {
        let mut kept = 0;
        for seed in 1..=1500_u64 {
            let disk: std::collections::BTreeMap<String, u64> = ["a", "b", "c"]
                .into_iter()
                .map(str::to_owned)
                .zip(1..)
                .collect();
            let mut model = Model {
                seed,
                random: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
                disk,
                next: 3,
                view: listed_view(Vec::new()),
                reports: Default::default(),
                overflowed: false,
                steps: Vec::new(),
                last: Vec::new(),
                menu: None,
                unheard: false,
            };
            model.list();
            watching(&mut model.view);
            let mut done = Vec::new();
            for _ in 0..16 {
                let what = match model.below(12) {
                    0..=1 => {
                        model.random_batch();
                        "a batch"
                    }
                    2 => {
                        model.undo();
                        "an undo"
                    }
                    3 => {
                        model.failed_listing();
                        "a failed listing"
                    }
                    4 => {
                        // The queue runs over.
                        model.reports.clear();
                        model.overflowed = true;
                        "a full queue"
                    }
                    5 => {
                        model.outside();
                        "another program"
                    }
                    6..=8 => {
                        model.open_menu();
                        "a menu"
                    }
                    _ => {
                        let count = 1 + model.below(5);
                        let open = model.view.menu_open();
                        model.deliver(count);
                        kept += usize::from(open && model.view.menu_open());
                        "reports"
                    }
                };
                done.push(what);
                model.check(&done.join(", "));
            }
            model.deliver(usize::MAX);
            model.check(&done.join(", "));
        }
        assert!(kept > 100, "only {kept} menus outlived a report");
    }

    // ── a menu whose item changes its type (#284) ───────────────────────

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn at_time(seconds: u64) -> std::time::SystemTime {
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds)
    }

    fn picture(seconds: u64) -> FileEntry {
        FileEntry {
            modified: Some(at_time(seconds)),
            ..file("picture")
        }
    }

    fn typed_action(name: &str, mimetype: &str) -> MenuAction {
        MenuAction {
            name: name.to_owned(),
            token: format!("{name} %F"),
            mimetypes: vec![mimetype.to_owned()],
            schemes: Vec::new(),
        }
    }

    fn app(id: &str, mimetype: &str) -> String {
        let name = id.trim_end_matches(".desktop");
        format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec={name} %f\nMimeType={mimetype};\n"
        )
    }

    struct TypedMenu {
        view: DirectoryView,
        mime: MimeDb,
        apps: AppsDb,
    }

    impl TypedMenu {
        fn on(entries: Vec<FileEntry>) -> TypedMenu {
            let data = crate::test_dir::TestDir::new("menu-types");
            std::fs::create_dir(data.join("applications")).unwrap();
            for (id, mimetype) in [
                ("Reader.desktop", "application/octet-stream"),
                ("Viewer.desktop", "image/png"),
            ] {
                let path = data.join("applications").join(id);
                std::fs::write(path, app(id, mimetype)).unwrap();
            }
            let apps = AppsDb::build(&[], &[data.to_path_buf()]);
            // Listed without times, or thumbnails would be asked for.
            let bare = entries.iter().map(|entry| FileEntry {
                modified: None,
                ..entry.clone()
            });
            let mut view = listed_view(bare.collect());
            view.entries = entries;
            view.actions = vec![
                typed_action("Unknown-action", "application/octet-stream"),
                typed_action("Image-action", "image/png"),
            ];
            let _ = view.update(Message::Action(Action::SelectAll));
            let _ = view.update(Message::Context(context::Message::RowPressed(0)));
            assert!(view.menu_open());
            TypedMenu {
                view,
                mime: MimeDb::new(),
                apps,
            }
        }

        fn sniffed(&mut self, seconds: u64, bytes: &[u8]) {
            let dir = here();
            self.mime
                .record_sniff(&dir, OsStr::new("picture"), at_time(seconds), bytes);
        }

        /// Where the row `label` is drawn, and whether a click on it does
        /// something.
        fn row(&self, label: &str) -> Option<(f32, bool)> {
            let theme = Theme::classic(midgard::theme::Mode::Light);
            let thumbs = ThumbCache::new(1);
            let padding = iced::Padding::ZERO;
            let drawn = self
                .view
                .view(&theme, &self.mime, &thumbs, &self.apps, false, padding);
            let size = iced::Size::new(900.0, 900.0);
            let mut ui = iced_test::Simulator::with_size(iced::Settings::default(), size, drawn);
            let found = ui.click(label).ok()?;
            let y = iced_test::selector::Bounded::bounds(&found).y;
            let chosen = ui.into_messages().any(|message| {
                matches!(
                    message,
                    Message::Menu(
                        menu::Message::CustomActionRequested(_) | menu::Message::OpenWithChosen(_)
                    )
                )
            });
            Some((y, chosen))
        }
    }

    #[test]
    fn an_open_menu_offers_the_actions_of_the_type_its_item_has_now() {
        let mut menu = TypedMenu::on(vec![picture(1)]);
        let (unknown_at, works) = menu.row("Unknown-action").expect("offered");
        assert!(works);
        assert_eq!(menu.row("Image-action"), None);

        // A late look at the content.
        menu.sniffed(1, PNG);
        let (image_at, works) = menu.row("Image-action").expect("the new type's");
        assert!(works);
        // The old row keeps its place, so a click aimed at it meets no other.
        assert_eq!(menu.row("Unknown-action"), Some((unknown_at, false)));
        assert!(image_at > unknown_at);

        // Rewritten in place: nothing is known of the new content yet.
        let new = vec![("picture".into(), Some(picture(2)))];
        let _ = menu.view.update(Message::WatchRefreshed(here(), new));
        assert!(menu.view.menu_open());
        assert_eq!(menu.row("Unknown-action"), Some((unknown_at, true)));
        assert_eq!(menu.row("Image-action"), Some((image_at, false)));
    }

    #[test]
    fn an_action_stays_off_while_another_item_does_not_fit_it() {
        let mut menu = TypedMenu::on(vec![picture(1), file("notes.txt")]);
        assert_eq!(menu.row("Image-action"), None);
        menu.sniffed(1, PNG);
        assert_eq!(menu.row("Image-action"), None);
        assert_eq!(menu.row("Unknown-action"), None);
    }

    #[test]
    fn an_open_with_list_offers_the_apps_of_the_type_its_item_has_now() {
        let mut menu = TypedMenu::on(vec![picture(1)]);
        let _ = menu
            .view
            .update(Message::Menu(menu::Message::OpenWithRequested));
        let (reader_at, works) = menu.row("Reader").expect("offered");
        assert!(works);
        menu.sniffed(1, PNG);
        let (viewer_at, works) = menu.row("Viewer").expect("the new type's");
        assert!(works);
        assert!(viewer_at > reader_at);
        assert_eq!(menu.row("Reader"), Some((reader_at, false)));
    }

    /// The note that no application is known is small; the list that takes
    /// its place gets the room it needs, though the menu was near the edge.
    #[test]
    fn apps_that_appear_late_get_their_height_near_the_bottom_edge() {
        use iced_test::core::renderer::Headless;
        use iced_test::core::widget::operation;
        use iced_test::runtime::user_interface::{Cache, UserInterface};
        use iced_test::selector::Selector;

        let data = crate::test_dir::TestDir::new("menu-late-apps");
        std::fs::create_dir(data.join("applications")).unwrap();
        for n in 1..=5 {
            let id = format!("Viewer{n}.desktop");
            let path = data.join("applications").join(&id);
            std::fs::write(path, app(&id, "image/png")).unwrap();
        }
        let apps = AppsDb::build(&[], &[data.to_path_buf()]);
        let mut view = listed_view(vec![file("picture")]);
        view.entries = vec![picture(1)];
        let at = iced::Point::new(100.0, 880.0);
        let _ = view.update(Message::Context(context::Message::PointerPressed(at)));
        let _ = view.update(Message::Context(context::Message::RowPressed(0)));
        let _ = view.update(Message::Menu(menu::Message::OpenWithRequested));
        let mime = MimeDb::new();

        let theme = Theme::classic(midgard::theme::Mode::Light);
        let thumbs = ThumbCache::new(1);
        let size = iced::Size::new(900.0, 900.0);
        let mut renderer = iced_test::futures::futures::executor::block_on(
            <iced_test::renderer::Renderer as Headless>::new(
                iced::Font::DEFAULT,
                iced::Pixels(16.0),
                None,
            ),
        )
        .expect("a renderer");
        // One frame, keeping the widgets' state for the next.
        let mut frame = |cache: Cache, label: &str| {
            let padding = iced::Padding::ZERO;
            let drawn = view.view(&theme, &mime, &thumbs, &apps, false, padding);
            let mut ui = UserInterface::build(drawn, size, cache, &mut renderer);
            let mut find = Selector::find(label);
            ui.operate(&renderer, &mut operation::black_box(&mut find));
            let found = match operation::Operation::finish(&find) {
                operation::Outcome::Some(found) => found,
                _ => None,
            };
            let bounds = found.map(|text| (text.bounds(), text.visible_bounds()));
            (ui.into_cache(), bounds)
        };

        let note = crate::tr!("menu-no-known-app");
        let (cache, found) = frame(Cache::default(), &note);
        assert!(found.is_some(), "the note");
        let dir = here();
        mime.record_sniff(&dir, OsStr::new("picture"), at_time(1), PNG);
        let (_, found) = frame(cache, "Viewer5");
        let (bounds, visible) = found.expect("the last app");
        // The whole row is on screen.
        let shown = visible.map_or(0.0, |visible| visible.height);
        assert!(
            shown > bounds.height - 0.5,
            "cut off: {shown} of {bounds:?}"
        );
        assert!(bounds.y + bounds.height < at.y, "{bounds:?}");
    }
}
