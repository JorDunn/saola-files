//! What happens to the rows when the view leaves a folder.
//!
//! The view names the new folder at once, but its listing takes a while (a
//! slow server: seconds). Every action builds its targets as "this folder
//! plus the row's name", so a row of the folder just left would reach the
//! file of that name in the *new* folder.
//!
//! So `entries` and `visible` only ever hold rows of `location`: they are
//! emptied the moment the view leaves ([`DirectoryView::set_rows_aside`]).
//! No action has to check anything, because there is nothing to act on.
//!
//! What was on screen moves to [`OldRows`], which only the drawing code can
//! read ([`DirectoryView::drawn`]). It stays for [`SHOWN_FOR`], so a folder
//! that lists quickly takes its place without a flash. After that the view
//! says it is loading.

use std::time::{Duration, Instant};

use iced::Task;

use crate::core::fs::entry::FileEntry;
use crate::core::vfs::Location;
use crate::tr;

use super::{DirectoryView, Message, menu};

/// How long the old rows stay on screen while the new folder is loading.
/// Long enough for a local folder to list, short enough not to look stuck.
const SHOWN_FOR: Duration = Duration::from_millis(200);

/// The rows of the folder just left: a picture, never a target.
pub(super) struct OldRows {
    /// When they were set aside, which also tells one set from another.
    since: Instant,
    location: Location,
    entries: Vec<FileEntry>,
    visible: Vec<usize>,
}

/// The rows to draw, and the folder their icons and thumbnails belong to.
#[derive(Clone, Copy)]
pub(super) struct Drawn<'a> {
    pub location: &'a Location,
    pub entries: &'a [FileEntry],
    pub visible: &'a [usize],
}

/// A folder the view was asked to show once it has been listed
/// (`Message::TargetResolved`): the start target, or a D-Bus "show this
/// item". The person can go elsewhere before it arrives.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum AwaitedTarget {
    #[default]
    None,
    Awaited,
    /// The person went elsewhere: ignore it when it comes.
    Overtaken,
}

impl DirectoryView {
    /// Called on the way out of a folder, while `location` still names it.
    /// The task takes the old rows off the screen when the new listing is
    /// slow.
    pub(super) fn set_rows_aside(&mut self) -> Task<Message> {
        if self.awaited_target == AwaitedTarget::Awaited {
            self.awaited_target = AwaitedTarget::Overtaken;
        }
        self.end_reveal(tr!("show-reason-left"));
        self.revealed = None;
        self.rows_ready = false;
        self.sent_renames.reports_lost();
        self.own_creates.reports_lost();
        self.rows_revision = self.rows_revision.wrapping_add(1);
        // A new watch has no late reports about a batch that is done.
        self.batches
            .values_mut()
            .for_each(|batch| batch.reports_lost());
        self.batches.retain(|_, batch| batch.is_active());
        self.summary.forget_listing();
        self.target_deferred = false;
        self.details.leave();
        let entries = std::mem::take(&mut self.entries);
        let visible = std::mem::take(&mut self.visible);
        if entries.is_empty() {
            // Left again before the listing came: the rows already set
            // aside, if still shown, keep their own time limit.
            return Task::none();
        }
        let since = Instant::now();
        self.old_rows = Some(OldRows {
            since,
            location: self.location.clone(),
            entries,
            visible,
        });
        // One wake-up per folder change, not a tick. The `sleep` is made
        // inside the `async` block because it needs the running runtime,
        // which `update` does not have.
        Task::perform(
            async move { tokio::time::sleep(SHOWN_FOR).await },
            move |()| Message::OldRowsExpired(since),
        )
    }

    /// `update`'s `Message::OldRowsExpired` arm. A wake-up for rows that
    /// have been replaced since does nothing.
    pub(super) fn on_old_rows_expired(&mut self, since: Instant) {
        if self.old_rows.as_ref().is_some_and(|old| old.since == since) {
            self.old_rows = None;
        }
    }

    /// What `list.rs` and `grid.rs` draw. Nothing else may use this: the
    /// rows can be the old folder's.
    pub(super) fn drawn(&self) -> Drawn<'_> {
        match &self.old_rows {
            Some(old) => Drawn {
                location: &old.location,
                entries: &old.entries,
                visible: &old.visible,
            },
            None => Drawn {
                location: &self.location,
                entries: &self.entries,
                visible: &self.visible,
            },
        }
    }

    /// The message a press on a drawn row sends. Old rows swallow it: the
    /// message can be handled just after the new listing landed, and would
    /// then mean the new row at that position.
    pub(super) fn row_press(&self, message: Message) -> Message {
        if self.old_rows.is_some() {
            Message::Menu(menu::Message::Swallow)
        } else {
            message
        }
    }

    /// Tells the view that a `Message::TargetResolved` is on its way, so
    /// that going elsewhere first cancels it.
    pub fn expect_target(&mut self) {
        self.awaited_target = AwaitedTarget::Awaited;
        // Its listing is a reading too, and can be overtaken like one.
        self.readings = self.readings.wrapping_add(1);
        self.target_reading = self.readings;
        self.target_outdated = false;
        self.target_deferred = false;
    }

    /// Drops a target still on its way, because a newer request decides
    /// where to go. The listing it may have stopped is asked for again.
    pub fn overtake_target(&mut self) -> Task<Message> {
        self.forget_reveal();
        if self.awaited_target != AwaitedTarget::Awaited {
            return Task::none();
        }
        self.awaited_target = AwaitedTarget::Overtaken;
        self.list_if_stopped()
    }
}

#[cfg(test)]
mod tests {
    use iced::keyboard;

    use super::super::test_support::*;
    use super::super::{Event, Message, context, menu};
    use super::*;
    use crate::action::Action;
    use crate::core::fs::create::NewKind;
    use crate::core::vfs::{DirEvent, VfsError};

    fn other() -> Location {
        Location::local("/other")
    }

    /// Both folders hold a folder and two files of the same names, so an
    /// old row could reach an item in the new folder.
    fn rows() -> Vec<FileEntry> {
        vec![dir("sub"), thumbnailable_file("a"), thumbnailable_file("b")]
    }

    fn land(view: &mut DirectoryView, location: Location) -> Option<Event> {
        view.update(Message::Listed(location, Ok(rows()))).1
    }

    /// `/home`, listed, with all its rows selected.
    fn home() -> DirectoryView {
        let mut view = DirectoryView::new(Location::local("/home"), &config());
        let _ = land(&mut view, Location::local("/home"));
        let _ = view.update(Message::Action(Action::MoveCursorDown));
        let _ = view.update(Message::Action(Action::SelectAll));
        assert_eq!(view.selected_count(), 3);
        view
    }

    /// Every way to be in `/other` with its listing still on the way.
    fn on_the_way() -> Vec<(&'static str, DirectoryView)> {
        let mut opened = home();
        let _ = opened.navigate(other());

        let mut back = DirectoryView::new(other(), &config());
        let _ = land(&mut back, other());
        let _ = back.navigate(Location::local("/home"));
        let _ = land(&mut back, Location::local("/home"));
        let _ = back.update(Message::Action(Action::SelectAll));
        let _ = back.update(Message::Action(Action::HistoryBack));

        let mut forward = home();
        let _ = forward.navigate(other());
        let _ = land(&mut forward, other());
        let _ = forward.update(Message::Action(Action::HistoryBack));
        let _ = land(&mut forward, Location::local("/home"));
        let _ = forward.update(Message::Action(Action::SelectAll));
        let _ = forward.update(Message::Action(Action::HistoryForward));

        let mut second = home();
        let _ = second.navigate(Location::local("/between"));
        let _ = second.navigate(other());

        // The listing of a folder left in between arrives late.
        let mut late = home();
        let _ = late.navigate(Location::local("/between"));
        let _ = late.navigate(other());
        let _ = land(&mut late, Location::local("/between"));

        let views = vec![
            ("open", opened),
            ("back", back),
            ("forward", forward),
            ("second change", second),
            ("late listing", late),
        ];
        for (how, view) in &views {
            assert_eq!(view.location(), &other(), "{how}");
            assert!(view.is_loading(), "{how}");
        }
        views
    }

    fn key(key: &str) -> Message {
        let key = keyboard::Key::Character(key.into());
        Message::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    }

    /// Every way to pick rows.
    fn picks() -> Vec<(&'static str, Vec<Message>)> {
        let click = || Message::RowClicked(1);
        let right = Message::Context(context::Message::RowPressed(1));
        vec![
            ("nothing", vec![]),
            ("select all", vec![Message::Action(Action::SelectAll)]),
            ("down", vec![Message::Action(Action::MoveCursorDown)]),
            (
                "shift+down",
                vec![Message::Action(Action::ExtendSelectionDown); 2],
            ),
            ("space", vec![Message::Action(Action::ToggleCursorSelected)]),
            ("type-ahead", vec![key("a")]),
            ("click", vec![click()]),
            ("double click", vec![click(), click()]),
            ("right click", vec![right]),
            ("menu key", vec![Message::Action(Action::OpenContextMenu)]),
        ]
    }

    /// Every action on the picked rows.
    fn uses() -> Vec<Message> {
        let mut uses: Vec<Message> = [
            Action::Delete,
            Action::PermanentDelete,
            Action::Copy,
            Action::Cut,
            Action::Rename,
            Action::Descend,
            Action::Properties,
        ]
        .map(Message::Action)
        .into();
        uses.extend(
            [
                menu::Message::OpenSelected,
                menu::Message::OpenWithChosen("app.desktop".to_owned()),
                menu::Message::CopyRequested,
                menu::Message::CutRequested,
                menu::Message::DeleteRequested,
                menu::Message::RenameRequested,
                menu::Message::BulkRenameRequested,
                menu::Message::PropertiesRequested,
            ]
            .map(Message::Menu),
        );
        uses
    }

    #[test]
    fn nothing_acts_on_the_old_rows_while_the_new_folder_loads() {
        let mut wrong = Vec::new();
        for action in uses() {
            for (picked, messages) in picks() {
                for (how, mut view) in on_the_way() {
                    let mut events = Vec::new();
                    for message in messages.iter().chain([&action]) {
                        events.extend(view.update(message.clone()).1);
                    }
                    if !events.is_empty()
                        || view.rename_state().is_some()
                        || view.selected_count() > 0
                    {
                        wrong.push(format!("{how}, {picked}, {action:?}: {events:?}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
    }

    #[test]
    fn the_new_rows_work_as_soon_as_they_are_listed() {
        for (how, mut view) in on_the_way() {
            let _ = view.update(Message::Action(Action::SelectAll));
            let _ = land(&mut view, other());
            assert_eq!(view.selected_count(), 0, "{how}");
            let _ = view.update(Message::Action(Action::SelectAll));
            let (_, event) = view.update(Message::Action(Action::Delete));
            let Some(Event::DeleteRequested(targets, _)) = event else {
                panic!("{how}: expected DeleteRequested, got {event:?}");
            };
            assert_eq!(targets.len(), 3, "{how}");
            let inside = |target: &Location| target.parent() == Some(other());
            assert!(targets.iter().all(inside), "{how}: {targets:?}");
        }
    }

    #[test]
    fn what_needs_no_row_goes_to_the_folder_named_on_screen() {
        for (how, mut view) in on_the_way() {
            for paste in [
                Message::Action(Action::Paste),
                Message::Menu(menu::Message::PasteRequested),
            ] {
                let (_, event) = view.update(paste);
                assert!(
                    matches!(&event, Some(Event::PasteRequested(dir)) if *dir == other()),
                    "{how}: {event:?}"
                );
            }
            let (_, event) = view.update(Message::Menu(menu::Message::OpenTerminalRequested));
            assert!(
                matches!(&event, Some(Event::OpenTerminal(dir, true)) if *dir == other()),
                "{how}: {event:?}"
            );
            let (_, event) = view.update(Message::Menu(menu::Message::FolderPropertiesRequested));
            assert!(
                matches!(&event, Some(Event::FolderPropertiesRequested(dir)) if *dir == other()),
                "{how}: {event:?}"
            );
        }
    }

    #[test]
    fn a_folder_made_before_the_listing_lands_is_the_one_renamed() {
        let mut view = home();
        let _ = view.navigate(other());
        let _ = view.update(Message::CreateResult(
            crate::core::failure::Incident::mint(),
            other(),
            NewKind::Folder,
            "New Folder".into(),
            Ok(()),
        ));
        assert!(view.rename_state().is_none());
        let mut listing = rows();
        listing.push(dir("New Folder"));
        let _ = view.update(Message::Listed(other(), Ok(listing)));
        let renaming = view.rename_state().map(|state| state.original.clone());
        assert_eq!(renaming, Some("New Folder".into()));
    }

    #[test]
    fn no_thumbnail_is_asked_for_before_the_listing_lands() {
        for (how, mut view) in on_the_way() {
            for message in [
                Message::ListingResized(iced::Size::new(800.0, 600.0)),
                Message::Action(Action::ToggleHidden),
                Message::HeaderClicked(crate::options::SortKey::Size),
                Message::Watch(vec![DirEvent::Removed("b".into())]),
            ] {
                let (_, event) = view.update(message.clone());
                assert!(event.is_none(), "{how}, {message:?}: {event:?}");
            }
            let event = land(&mut view, other());
            assert!(
                matches!(&event, Some(Event::ThumbnailsNeeded(wanted))
                    if wanted.iter().all(|w| w.location.parent() == Some(other()))),
                "{how}: {event:?}"
            );
        }
    }

    #[test]
    fn single_changes_do_not_pass_for_a_listing() {
        for (how, mut view) in on_the_way() {
            let _ = view.update(Message::Watch(vec![DirEvent::Created("a".into())]));
            let _ = view.update(Message::WatchRefreshed(
                other(),
                vec![("a".into(), Some(file("a")))],
            ));
            let _ = view.update(Message::Action(Action::SelectAll));
            assert_eq!(view.selected_count(), 0, "{how}");
        }
    }

    #[test]
    fn a_failed_listing_leaves_nothing_to_act_on() {
        let refused = || {
            Err(VfsError::PermissionDenied {
                location: "/other".to_owned(),
            })
        };
        let mut views = on_the_way();
        // A refresh that fails, with rows still selected.
        let mut refreshed = home();
        let _ = refreshed.navigate(other());
        let _ = land(&mut refreshed, other());
        let _ = refreshed.update(Message::Action(Action::SelectAll));
        let _ = refreshed.update(Message::Action(Action::Refresh));
        views.push(("refresh", refreshed));

        for (how, mut view) in views {
            let _ = view.update(Message::Listed(other(), refused()));
            // A change that was being looked up when the listing failed.
            let _ = view.update(Message::WatchRefreshed(
                other(),
                vec![("a".into(), Some(file("a")))],
            ));
            for action in uses() {
                let (_, event) = view.update(action.clone());
                assert!(event.is_none(), "{how}, {action:?}: {event:?}");
            }
            let _ = view.update(Message::Action(Action::SelectAll));
            let (_, event) = view.update(Message::Action(Action::Delete));
            assert!(event.is_none(), "{how}: {event:?}");

            // Refreshing once the folder can be read shows it again.
            let _ = view.update(Message::Action(Action::Refresh));
            let _ = land(&mut view, other());
            assert!(view.error.is_none(), "{how}");
        }
    }

    #[test]
    fn a_target_shown_by_another_program_takes_nothing_from_the_old_folder() {
        let shown = || Message::TargetResolved(other(), Some("gone".into()), Ok(rows()));
        let mut view = home();
        let _ = view.update(shown());
        assert_eq!(view.selected_count(), 0);
        for action in [Action::Delete, Action::Copy, Action::Rename] {
            let (_, event) = view.update(Message::Action(action));
            assert!(event.is_none(), "{action:?}: {event:?}");
        }

        let mut view = listed_view(vec![file("a")]);
        let _ = view.update(Message::Action(Action::MoveCursorDown));
        let _ = view.update(Message::Action(Action::Rename));
        assert!(view.rename_state().is_some());
        let _ = view.update(shown());
        assert!(view.rename_state().is_none());
    }

    #[test]
    fn a_start_folder_that_resolves_late_does_not_take_the_person_back() {
        let fallback = Location::local("/home");
        let (mut view, _task) = DirectoryView::open_target("/start".into(), fallback, &config());
        assert!(view.is_loading());
        let _ = view.navigate(other());
        let _ = land(&mut view, other());
        let start = Location::local("/start");
        let _ = view.update(Message::TargetResolved(start, None, Ok(vec![file("x")])));
        assert_eq!(view.location(), &other());
        assert!(view.entries.iter().any(|entry| entry.name == "a"));
    }

    #[test]
    fn the_status_bar_counts_nothing_until_the_listing_lands() {
        use super::super::summary::Phase;
        for (how, view) in on_the_way() {
            assert_eq!(view.summary().phase, Phase::Loading, "{how}");
            assert_eq!(view.summary().visible, 0, "{how}");
        }
        // Back in a folder left before its successor ever listed.
        let mut view = home();
        let _ = view.navigate(other());
        let _ = view.update(Message::Action(Action::HistoryBack));
        assert_eq!(view.summary().phase, Phase::Loading);
    }

    // ── the picture of the old rows ──────────────────────────────────

    fn drawn_names(view: &DirectoryView) -> Vec<String> {
        let drawn = view.drawn();
        let entries = drawn.visible.iter().filter_map(|&i| drawn.entries.get(i));
        entries.map(|e| e.display_name().into_owned()).collect()
    }

    #[test]
    fn the_old_rows_stay_drawn_until_the_listing_lands() {
        for (how, mut view) in on_the_way() {
            assert_eq!(drawn_names(&view), ["sub", "a", "b"], "{how}");
            assert_eq!(view.drawn().location, &Location::local("/home"), "{how}");
            let _ = view.update(Message::Listed(other(), Ok(vec![file("new")])));
            assert_eq!(drawn_names(&view), ["new"], "{how}");
            assert_eq!(view.drawn().location, &other(), "{how}");
        }
    }

    #[test]
    fn a_failed_listing_takes_the_old_rows_off_the_screen() {
        let mut view = home();
        let _ = view.navigate(other());
        let error = VfsError::Other {
            message: "no".to_owned(),
        };
        let _ = view.update(Message::Listed(other(), Err(error)));
        assert!(drawn_names(&view).is_empty());
    }

    #[test]
    fn only_their_own_time_limit_takes_the_old_rows_off_the_screen() {
        let mut view = home();
        let _ = view.navigate(other());
        let first = view.old_rows.as_ref().expect("old rows").since;
        let _ = land(&mut view, other());
        let _ = view.navigate(Location::local("/third"));
        let second = view.old_rows.as_ref().expect("old rows").since;

        let _ = view.update(Message::OldRowsExpired(first));
        assert_eq!(drawn_names(&view).len(), 3);
        let _ = view.update(Message::OldRowsExpired(second));
        assert!(drawn_names(&view).is_empty());
        assert!(view.is_loading());
    }

    #[test]
    fn a_press_on_an_old_row_never_means_a_new_one() {
        let mut view = home();
        let press = |view: &DirectoryView| view.row_press(Message::RowClicked(1));
        assert!(matches!(press(&view), Message::RowClicked(1)));
        let _ = view.navigate(other());
        let sent = press(&view);
        let _ = land(&mut view, other());
        let _ = view.update(sent);
        assert_eq!(view.selected_count(), 0);
        assert!(matches!(press(&view), Message::RowClicked(1)));
    }

    #[test]
    fn a_change_reported_for_the_old_folder_does_not_touch_the_new_one() {
        let mut view = home();
        let _ = view.navigate(other());
        let _ = land(&mut view, other());
        let _ = view.update(Message::Action(Action::SelectAll));
        let changes = || {
            vec![
                DirEvent::Renamed {
                    from: "a".into(),
                    to: "z".into(),
                },
                DirEvent::Removed("b".into()),
            ]
        };
        let late = Message::WatchedIn(Location::local("/home"), changes());
        let _ = view.update(late);
        assert_eq!(drawn_names(&view), ["sub", "a", "b"]);
        assert_eq!(view.selected_count(), 3);
        assert_eq!(view.selected_entries().len(), 3);

        let _ = view.update(Message::WatchedIn(other(), changes()));
        assert!(!drawn_names(&view).contains(&"b".to_owned()));
    }

    #[test]
    fn a_folder_with_other_settings_still_gets_a_cursor() {
        let mut view = home();
        let _ = view.navigate(other());
        let mut prefs = view.prefs();
        prefs.descending = !prefs.descending;
        view.set_prefs(prefs);
        let _ = land(&mut view, other());
        assert_eq!(view.selection.cursor(), Some(0));
    }
}
