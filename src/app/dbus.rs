//! D-Bus activation (Stage 15): handling decoded
//! `org.freedesktop.FileManager1`/`io.nodetwo.Midgard.Files1` calls — raise,
//! browse, reveal-and-select, and properties.

use std::ffi::OsString;

use iced::{Task, window};

use core::failure::{Failure, Operation};
use core::vfs::{Location, VfsError};
use skidbladnir::{core, integration, modules, tr, ui};

use super::properties::resolve_dbus_properties;
use super::{App, Arrival, Message, directory_task};

impl App {
    /// `Message::Dbus`'s handling (Stage 15): every `integration::dbus::
    /// Event` implies "bring the window to front" (see that module's own
    /// doc comment), so every arm batches `raise_window_task` alongside
    /// whatever else it does.
    pub(super) fn handle_dbus_event(&mut self, event: integration::dbus::Event) -> Task<Message> {
        use integration::dbus::Event;
        let raise = raise_window_task();
        match event {
            Event::Raise => raise,
            Event::Browse(location) if !location.is_local() => {
                Task::batch([raise, self.open_address(location, Arrival::Open)])
            }
            Event::Reveal(location) if !location.is_local() => {
                Task::batch([raise, self.open_address(location, Arrival::Reveal)])
            }
            Event::Browse(location) => {
                if self.turned_down(&location) {
                    return raise;
                }
                self.supersede_listing(&location);
                Task::batch([raise, self.navigate_active(location)])
            }
            Event::Reveal(location) => {
                if self.turned_down(&location) {
                    return raise;
                }
                self.supersede_listing(&location);
                Task::batch([raise, self.reveal_active(location)])
            }
            Event::Properties(locations) => Task::batch([
                raise,
                Task::perform(resolve_dbus_properties(locations), |(items, failures)| {
                    Message::DbusPropertiesResolved(items, failures)
                }),
            ]),
            Event::AlsoAsked(locations) => Task::batch([raise, self.also_show(locations)]),
            Event::Unreadable(uris) => {
                let failures = uris
                    .into_iter()
                    .map(|uri| unshown(uri, tr!("show-reason-unreadable")))
                    .collect();
                self.report_new(Operation::Show, failures);
                raise
            }
        }
    }

    /// Lists the folder the view was built on, so that one that can't be
    /// read says so instead of giving way to the home folder.
    pub(super) fn list_start_folder(&mut self) -> Task<Message> {
        let Some(view) = ui::explorer::find_mut(&mut self.views, self.focused) else {
            return Task::none();
        };
        directory_task(self.focused, view.list_again())
    }

    /// Leaves the Trash view for a request to show `location`, and says why
    /// when it still can't be shown: going there would throw away what is
    /// being typed, here or in the connect dialog. Nothing is held back for
    /// later; the person asks again.
    pub(super) fn turned_down(&mut self, location: &Location) -> bool {
        self.leave_trash();
        let needs_dialog = !location.is_local() && self.remote.pooled(location).is_none();
        let reason = if self.is_typing() {
            tr!("show-reason-typing")
        } else if needs_dialog && self.pending_connect.is_some() {
            tr!("show-reason-connecting")
        } else {
            return false;
        };
        let failure = unshown(core::failure::display_name(location), reason);
        self.report_new(Operation::Show, vec![failure]);
        true
    }

    /// Something typed in the view would be lost by going elsewhere.
    fn is_typing(&self) -> bool {
        self.focused_view().is_some_and(|view| view.is_typing())
    }

    /// The further items of one request. Those in the folder of the first
    /// are selected with it, whether or not it has listed yet; the window
    /// can't show another folder.
    fn also_show(&mut self, locations: Vec<Location>) -> Task<Message> {
        let typing = self.is_typing();
        let mut failures = Vec::new();
        // Items of a folder that listed before they arrived.
        let mut late = Vec::new();
        for location in locations {
            let view = ui::explorer::find_mut(&mut self.views, self.focused);
            if view.is_some_and(|view| view.also_reveal(&location)) {
                continue;
            }
            let listed = self
                .focused_view()
                .and_then(|view| view.revealed_name(&location));
            let reason = if typing {
                tr!("show-reason-typing")
            } else if let Some(name) = listed {
                if !self.trash_active {
                    late.push(name);
                    continue;
                }
                // Not selected unseen.
                tr!("show-reason-left")
            } else if !location.is_local() && self.remote.pooled(&location).is_none() {
                tr!("show-reason-not-connected")
            } else {
                tr!("show-reason-one-folder")
            };
            failures.push(unshown(core::failure::display_name(&location), reason));
        }
        self.report_new(Operation::Show, failures);
        if late.is_empty() {
            return Task::none();
        }
        self.update_view(self.focused, ui::dirview::Message::AlsoShow(late))
    }

    /// Ends the app by closing its window, once a D-Bus request can no
    /// longer be accepted and lost (`integration::dbus::Gate`).
    pub(super) fn leave(&mut self, window: Option<window::Id>) -> Task<Message> {
        match self.dbus_gate.retire() {
            Some(retired) => Task::perform(retired, move |end| Message::Retired(window, end)),
            None => close_window(window),
        }
    }

    /// Puts what a request could not show in a notice. Looked at after
    /// every message, since going elsewhere also ends a request. The task
    /// scrolls to what was selected, after the folder's saved view settings
    /// have moved the items.
    pub(super) fn report_unshown(&mut self) -> Option<Task<Message>> {
        let mut scroll = None;
        let mut failures = Vec::new();
        for (id, view) in &mut self.views {
            let Some(report) = view.take_show_report() else {
                continue;
            };
            failures.extend(report.failures);
            if report.listed {
                scroll = Some(directory_task(*id, view.show_cursor()));
            }
        }
        self.report_new(Operation::Show, failures);
        scroll
    }

    /// Several calls can arrive close together, above all when D-Bus started
    /// the app and hands over everything it kept waiting. The last one wins,
    /// so the listing an earlier one still waits for is stopped, and an
    /// address still being connected to no longer moves the view. Not for a
    /// server that still has to be connected to: that opens the connect
    /// dialog, and the view behind it keeps what it is loading.
    pub(super) fn supersede_listing(&mut self, location: &Location) {
        if !location.is_local() && self.remote.pooled(location).is_none() {
            return;
        }
        self.dbus_listing.abort();
        // The older request gives way without a word.
        if let Some(view) = ui::explorer::find_mut(&mut self.views, self.focused) {
            view.forget_reveal();
        }
        // Nor is an address still being looked at.
        self.address_seq += 1;
        // The dialog stays: an answer meant for one server must not be lost
        // or land on another.
        if let Some(pending) = self.pending_connect.as_mut() {
            pending.overtake();
        }
    }

    /// `Event::Reveal`'s handling: lists `location`'s parent and selects
    /// `location` itself once the listing lands, replaying the exact
    /// `dirview::Message::TargetResolved` pathway `DirectoryView::
    /// open_select` already sends through at startup (see that
    /// constructor's own doc comment) — just built from an *already-
    /// running* view's location instead of a fresh one, so this reuses
    /// `DirectoryView::update`'s existing handling rather than adding a
    /// second way to apply a pending selection.
    ///
    /// Degrades to an ordinary browse (`Self::navigate_active`) — no
    /// selection highlight, just landing in the right place — when there's
    /// nothing to select (`location` names a bare root, with no filename
    /// component). A server address from outside goes through
    /// `Self::open_address`, which comes here once the server is connected.
    pub(super) fn reveal_active(&mut self, location: Location) -> Task<Message> {
        let (Some(parent), Some(name)) = (
            location.parent(),
            location.path.file_name().map(|n| n.to_os_string()),
        ) else {
            return self.navigate_active(location);
        };
        if !parent.is_local() && self.remote.pooled(&parent).is_none() {
            return self.navigate_active(parent);
        }
        if let Some(view) = ui::explorer::find_mut(&mut self.views, self.focused) {
            view.expect_reveal(parent.clone(), name.clone());
        }
        // The listing before this one, if still under way, would be taken
        // for this request's. That includes one that was left running while
        // this server was being connected to.
        self.dbus_listing.abort();
        let listing = Task::perform(list_for_reveal(parent, name), |message| message);
        let (listing, handle) = directory_task(self.focused, listing).abortable();
        self.dbus_listing = handle;
        listing
    }
}

fn unshown(name: impl Into<OsString>, message: String) -> Failure {
    Failure::new(name, VfsError::Other { message })
}

/// Closes `window`, or the app's one window.
pub(super) fn close_window(window: Option<window::Id>) -> Task<Message> {
    match window {
        Some(id) => window::close(id),
        None => ui::window::update(ui::window::Event::Close),
    }
}

/// Brings the app's one window to front — every `integration::dbus::
/// Event` implies "look at me" (Stage 15: D-Bus activation). `window::
/// latest()` is the iced 0.14 idiom for "the window this single-window
/// app happens to have" (CLAUDE.md's "Single-window Tasks" gotcha);
/// `and_then` only chains into `window::gain_focus` if a window actually
/// exists, degrading to doing nothing rather than assuming one always
/// does.
fn raise_window_task() -> Task<Message> {
    window::latest().and_then(window::gain_focus)
}

/// `Self::reveal_active`'s async half (Stage 15): lists `parent` and
/// answers with the `dirview::Message::TargetResolved` that selects `name` in
/// it — see that variant's own doc comment — marked if the listing left
/// items out.
/// A `parent` with no backend (an unresolvable scheme, or a remote
/// authority that raced ahead and dropped its pooled connection between
/// `reveal_active`'s own check and this call actually running) surfaces as
/// an ordinary worded `VfsError` the directory view already knows how to
/// render as its empty state, not a panic or a silently dropped call.
async fn list_for_reveal(parent: Location, name: OsString) -> ui::dirview::Message {
    let (listing, left_out) = match modules::resolve(&parent) {
        Some(backend) => ui::dirview::list_marking(backend.as_ref(), &parent).await,
        None => {
            let message = tr!("error-no-backend", scheme = parent.scheme.as_str());
            (Err(core::vfs::VfsError::Unavailable { message }), false)
        }
    };
    let resolved = ui::dirview::Message::TargetResolved(parent, Some(name), listing);
    ui::dirview::marked(resolved, left_out)
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use iced_test::runtime::{Action, task};
    use integration::dbus::Event;
    use skidbladnir::core::fs::entry::FileEntry;
    use skidbladnir::keymap::Action as Action_;
    use skidbladnir::ui::dirview::menu;

    use super::*;
    use crate::app::Folders;
    use crate::app::test_support::Screen;

    /// The directory messages `task` ends up sending.
    async fn listings(task: Task<Message>) -> usize {
        let Some(stream) = task::into_stream(task) else {
            return 0;
        };
        stream
            .filter(|action| {
                let listing = matches!(action, Action::Output(Message::Explorer(_)));
                std::future::ready(listing)
            })
            .count()
            .await
    }

    #[tokio::test]
    async fn a_newer_request_stops_the_listing_an_older_one_waits_for() {
        let dir = std::env::temp_dir().join(format!("skid-dbus-listing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let file = Location::local(dir.join("a.txt"));
        std::fs::write(&file.path, "a").expect("a scratch file");
        let folder = Location::local(dir.clone());
        let args = skidbladnir::cli::Cli {
            target: Some(dir.as_os_str().to_owned()),
            ..Default::default()
        };

        let (mut app, start) = App::new_in(
            Default::default(),
            args,
            Default::default(),
            Folders::nowhere(),
        );
        let reveal = app.handle_dbus_event(Event::Reveal(file.clone()));
        let browse = app.handle_dbus_event(Event::Browse(folder));
        assert_eq!(listings(start).await, 0, "the start's own listing");
        assert_eq!(listings(reveal).await, 0, "the older request's");
        assert_eq!(listings(browse).await, 1, "the newest request's");

        let last = app.handle_dbus_event(Event::Reveal(file));
        assert_eq!(listings(last).await, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A scratch folder holding `names`, removed on drop.
    struct Folder(std::path::PathBuf);

    impl Folder {
        fn new(test: &str, names: &[&str]) -> Self {
            let dir = std::env::temp_dir().join(format!("skid-show-{test}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("a scratch directory");
            for name in names {
                std::fs::write(dir.join(name), "x").expect("a scratch file");
            }
            Folder(dir)
        }

        fn here(&self) -> Location {
            Location::local(self.0.clone())
        }

        fn item(&self, name: impl AsRef<std::path::Path>) -> Location {
            self.here().join(name)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// An app whose start listing is never run.
    fn app() -> App {
        App::new_in(
            Default::default(),
            Default::default(),
            Default::default(),
            Folders::nowhere(),
        )
        .0
    }

    /// Sends a request and runs everything it causes.
    async fn request(app: &mut App, event: Event) {
        let task = app.update(Message::Dbus(event));
        settle(app, task).await;
    }

    async fn settle(app: &mut App, task: Task<Message>) {
        let mut tasks = vec![task];
        while let Some(task) = tasks.pop() {
            let Some(mut stream) = task::into_stream(task) else {
                continue;
            };
            while let Some(action) = stream.next().await {
                if let Action::Output(message) = action {
                    tasks.push(app.update(message));
                }
            }
        }
    }

    fn selected(app: &App) -> Vec<OsString> {
        let view = app.focused_view().expect("a view");
        let mut names: Vec<_> = view
            .selected_entries()
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        names.sort();
        names
    }

    fn here(app: &App) -> Location {
        app.focused_view().expect("a view").location().clone()
    }

    /// Every notice's sentences.
    fn notices(app: &App) -> Vec<String> {
        app.error_notice
            .notices()
            .flat_map(|notice| {
                let summary = notice.summary();
                std::iter::once(summary.headline.clone()).chain(summary.details.clone())
            })
            .collect()
    }

    fn told(app: &App, parts: &[&str]) -> bool {
        notices(app)
            .iter()
            .any(|line| parts.iter().all(|part| line.contains(part)))
    }

    /// The Trash view with its "really empty it?" question open. The trash
    /// itself is never read.
    fn ask_to_empty(app: &mut App) {
        app.trash_active = true;
        let _ = app
            .trash_view
            .update(ui::trashview::Message::EmptyRequested);
    }

    fn asking(app: &mut App) -> bool {
        app.trash_active = true;
        let mut screen = Screen::new(std::mem::replace(app, self::app()), 1100.0, 720.0);
        let asking = screen.find(&tr!("trash-confirm-empty")).is_some();
        *app = screen.app;
        asking
    }

    #[tokio::test]
    async fn a_request_leaves_the_trash_view_and_closes_its_question() {
        let folder = Folder::new("trash", &["a"]);
        for event in [
            Event::Reveal(folder.item("a")),
            Event::Browse(folder.here()),
        ] {
            let mut app = app();
            ask_to_empty(&mut app);
            assert!(asking(&mut app), "the question is up to begin with");
            let reveal = matches!(event, Event::Reveal(_));
            request(&mut app, event).await;
            assert!(!app.trash_active);
            assert_eq!(here(&app), folder.here());
            assert_eq!(selected(&app).len(), usize::from(reveal));
            assert!(!asking(&mut app), "not waiting for the next visit");
        }
    }

    #[tokio::test]
    async fn an_item_that_is_not_there_is_reported() {
        let folder = Folder::new("missing", &["a"]);
        let mut app = app();
        request(&mut app, Event::Reveal(folder.item("gone"))).await;
        assert_eq!(here(&app), folder.here());
        assert!(told(&app, &["gone", "no item with that name"]));
    }

    #[tokio::test]
    async fn hidden_and_non_utf8_items_are_selected() {
        use std::os::unix::ffi::OsStringExt;
        let folder = Folder::new("hidden", &[".secret"]);
        let odd = OsString::from_vec(vec![b'a', 0xFF]);
        std::fs::write(folder.0.join(&odd), "x").expect("a scratch file");
        let mut app = app();
        request(&mut app, Event::Reveal(folder.item(".secret"))).await;
        assert_eq!(selected(&app), [".secret"]);
        request(&mut app, Event::Reveal(folder.item(&odd))).await;
        assert_eq!(selected(&app), [odd]);
        assert!(notices(&app).is_empty());
    }

    #[tokio::test]
    async fn further_items_are_selected_or_reported() {
        let folder = Folder::new("several", &["a", "b"]);
        let mut app = app();
        // As the two arrive: the second before the first has listed.
        let first = app.update(Message::Dbus(Event::Reveal(folder.item("a"))));
        let rest = vec![
            folder.item("b"),
            folder.item("a"),
            folder.item("gone"),
            Location::local("/elsewhere/c"),
        ];
        request(&mut app, Event::AlsoAsked(rest)).await;
        settle(&mut app, first).await;
        assert_eq!(selected(&app), ["a", "b"]);
        assert!(told(&app, &["gone", "no item with that name"]));
        assert!(told(&app, &["“c”", "only one folder"]));
    }

    /// Opens the header's menu for the selection and, with `row`, clicks
    /// that row of it.
    fn menu(app: &mut App, row: Option<menu::Message>) {
        for message in std::iter::once(menu::Message::Open).chain(row) {
            let message = ui::dirview::Message::Menu(message);
            let _ = app.update(crate::app::directory_message((app.focused, message)));
        }
    }

    /// The names of `locations`, in order.
    fn names<'a>(locations: impl IntoIterator<Item = &'a Location>) -> Vec<OsString> {
        let mut names: Vec<_> = locations
            .into_iter()
            .filter_map(|location| Some(location.path.file_name()?.to_owned()))
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn an_open_menu_closes_when_another_item_is_shown() {
        let folder = Folder::new("menu", &["a", "b"]);
        let mut app = app();
        request(&mut app, Event::Reveal(folder.item("a"))).await;
        menu(&mut app, None);
        assert!(app.focused_view().expect("a view").menu_open());

        request(&mut app, Event::Reveal(folder.item("b"))).await;
        assert_eq!(selected(&app), ["b"]);
        assert!(!app.focused_view().expect("a view").menu_open());
        // A click that was on its way to the menu.
        let late = ui::dirview::Message::Menu(menu::Message::DeleteRequested);
        let _ = app.update(crate::app::directory_message((app.focused, late)));
        assert!(app.active_op.is_none(), "nothing goes to the trash");
    }

    /// What the menu started is about the items it was opened for, also when
    /// others are selected behind it.
    #[tokio::test]
    async fn what_a_menu_opened_keeps_its_items() {
        let folder = Folder::new("menu-dialogs", &["a", "b", "c"]);
        for row in [
            menu::Message::DeleteRequested,
            menu::Message::PropertiesRequested,
            menu::Message::BulkRenameRequested,
        ] {
            let mut app = app();
            let first = app.update(Message::Dbus(Event::Reveal(folder.item("a"))));
            request(&mut app, Event::AlsoAsked(vec![folder.item("b")])).await;
            settle(&mut app, first).await;
            menu(&mut app, Some(row.clone()));

            request(&mut app, Event::Reveal(folder.item("c"))).await;
            assert_eq!(selected(&app), ["c"], "{row:?}");
            let kept = match row {
                menu::Message::DeleteRequested => {
                    names(&app.active_op.as_ref().expect("a trash operation").sources)
                }
                menu::Message::PropertiesRequested => {
                    let pending = app.pending_properties.as_ref().expect("the dialog");
                    names(
                        pending
                            .properties
                            .items
                            .iter()
                            .map(|(location, _)| location),
                    )
                }
                _ => {
                    let pending = app.pending_bulk_rename.as_ref().expect("the dialog");
                    let rows = &pending.dialog.plan().rows;
                    rows.iter().map(|row| row.old.clone()).collect()
                }
            };
            assert_eq!(kept, ["a", "b"], "{row:?}");
        }
    }

    /// The same for the question before a delete for good, which a server
    /// folder's menu asks.
    #[test]
    fn the_delete_question_of_a_menu_keeps_its_item() {
        let dir = Location::parse("sftp://nobody@nowhere.invalid/srv");
        let show = |app: &mut App, name: &str| {
            let id = app.focused;
            let view = ui::explorer::find_mut(&mut app.views, id).expect("the view");
            view.expect_reveal(dir.clone(), name.into());
            let entries = ["a", "b"].map(|name| core::fs::entry::FileEntry {
                name: name.into(),
                kind: core::fs::entry::EntryKind::File,
                size: 1,
                modified: None,
                is_symlink: false,
                mode: None,
            });
            let listed =
                ui::dirview::Message::TargetResolved(dir.clone(), None, Ok(entries.to_vec()));
            let _ = app.update(crate::app::directory_message((id, listed)));
        };
        let mut app = app();
        show(&mut app, "a");
        menu(&mut app, Some(menu::Message::DeleteRequested));
        show(&mut app, "b");
        assert_eq!(selected(&app), ["b"]);
        let asked = app.pending_delete.as_ref().expect("the question");
        assert_eq!(asked.locations(), [dir.join("a")]);
    }

    #[tokio::test]
    async fn revealing_in_a_folder_that_cannot_be_entered_says_items_were_left_out() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = Folder::new("shut", &["a"]);
        let mode = |bits| {
            std::fs::set_permissions(&folder.0, std::fs::Permissions::from_mode(bits))
                .expect("a mode");
        };
        mode(0o444);
        // Root may enter it all the same.
        let may_enter = std::fs::metadata(folder.0.join("a")).is_ok();

        let mut app = app();
        let reveal = app.reveal_active(folder.item("a"));
        settle(&mut app, reveal).await;
        // Before any assertion, so that a failure leaves nothing behind.
        mode(0o755);

        assert_eq!(here(&app), folder.here());
        let theme = midgard::Theme::classic(midgard::theme::Mode::Light);
        let mime = core::mime::MimeDb::default();
        let thumbs = core::thumbs::ThumbCache::new(1);
        let apps = core::apps::AppsDb::build(&[], &[]);
        let view = app.focused_view().expect("a view");
        let drawn = view.view(&theme, &mime, &thumbs, &apps, false);
        let said = iced_test::simulator(drawn)
            .find(skidbladnir::tr!("dirview-left-out").as_str())
            .is_ok();
        assert_eq!(said, !may_enter);
    }

    #[tokio::test]
    async fn an_unreadable_address_is_reported() {
        let mut app = app();
        request(&mut app, Event::Unreadable(vec!["file://".to_owned()])).await;
        assert!(told(&app, &["file://", "can't be read"]));
    }

    #[tokio::test]
    async fn properties_of_something_that_cannot_be_read_are_reported() {
        let folder = Folder::new("properties", &["a"]);
        let mut app = app();
        let items = vec![folder.item("a"), folder.item("gone")];
        request(&mut app, Event::Properties(items)).await;
        assert!(app.pending_properties.is_some());
        assert!(told(&app, &["gone"]));
    }

    #[tokio::test]
    async fn a_name_being_typed_is_kept_and_the_request_reported() {
        let folder = Folder::new("typing", &["a"]);
        let other = Folder::new("typing-other", &["b"]);
        for action in [Action_::Rename, Action_::EditPath] {
            let mut app = app();
            request(&mut app, Event::Reveal(folder.item("a"))).await;
            let start = app.update_view(app.focused, ui::dirview::Message::Action(action));
            drop(start);
            assert!(app.is_typing());
            for event in [Event::Reveal(other.item("b")), Event::Browse(other.here())] {
                request(&mut app, event).await;
                assert!(app.is_typing());
                assert_eq!(here(&app), folder.here());
            }
            assert!(told(&app, &["“b”", "being typed"]));
            let more = vec![folder.item("more")];
            request(&mut app, Event::AlsoAsked(more)).await;
            assert!(told(&app, &["“more”", "being typed"]));
        }
    }

    #[tokio::test]
    async fn a_name_opened_while_the_folder_is_listed_is_kept() {
        let folder = Folder::new("late", &["a"]);
        let other = Folder::new("late-other", &["b"]);
        let mut app = app();
        request(&mut app, Event::Reveal(folder.item("a"))).await;
        let waiting = app.update(Message::Dbus(Event::Reveal(other.item("b"))));
        let rename = ui::dirview::Message::Action(Action_::Rename);
        drop(app.update_view(app.focused, rename));
        settle(&mut app, waiting).await;
        assert!(app.is_typing());
        assert_eq!(here(&app), folder.here());
        assert!(told(&app, &["“b”", "being typed"]));
    }

    #[tokio::test]
    async fn a_server_request_does_not_replace_the_connect_dialog() {
        let mut app = app();
        drop(app.open_connect_dialog(Some("sftp://me@one.invalid/".to_owned()), false));
        let server = Location::parse("sftp://me@two.invalid/srv");
        request(&mut app, Event::Browse(server)).await;
        let dialog = app.pending_connect.as_ref().expect("still open");
        assert_eq!(dialog.connect.uri, "sftp://me@one.invalid/");
        assert!(told(&app, &["srv", "connection dialog"]));
    }

    #[test]
    fn a_revealed_item_far_down_is_scrolled_to() {
        let mut app = app();
        let dir = Location::parse("sftp://nobody@nowhere.invalid/srv");
        let entries = (0..120)
            .map(|n| FileEntry {
                name: format!("file-{n:03}").into(),
                kind: core::fs::entry::EntryKind::File,
                size: 1,
                modified: None,
                is_symlink: false,
                mode: None,
            })
            .collect();
        let id = app.focused;
        let view = ui::explorer::find_mut(&mut app.views, id).expect("a view");
        view.expect_reveal(dir.clone(), "file-100".into());
        let mut screen = Screen::new(app, 1100.0, 720.0);
        screen.update(crate::app::directory_message((
            id,
            ui::dirview::Message::TargetResolved(dir, Some("file-100".into()), Ok(entries)),
        )));
        let offset = screen.scroll_offsets().pop().expect("a listing");
        assert!(offset > 0.0);
    }

    /// Sends a `ShowItems` whose listing has not arrived yet.
    fn pending(app: &mut App, item: Location) -> Task<Message> {
        app.update(Message::Dbus(Event::Reveal(item)))
    }

    #[tokio::test]
    async fn going_elsewhere_while_a_request_is_listed_says_so() {
        let folder = Folder::new("left", &["a", "b"]);
        let elsewhere = Folder::new("left-elsewhere", &[]);
        let mut app = app();
        let waiting = pending(&mut app, folder.item("a"));
        drop(app.update(Message::Dbus(Event::AlsoAsked(vec![folder.item("b")]))));
        let task = app.navigate_active(elsewhere.here());
        assert!(notices(&app).is_empty(), "looked at after a message");
        let next = app.update(Message::Noop);
        settle(&mut app, Task::batch([task, next, waiting])).await;
        assert_eq!(here(&app), elsewhere.here());
        assert!(told(&app, &["“a”", "went elsewhere"]));
        assert!(told(&app, &["“b”", "went elsewhere"]));
    }

    #[tokio::test]
    async fn opening_the_trash_while_a_request_is_listed_says_so() {
        let start = Folder::new("covered-start", &["s"]);
        let folder = Folder::new("covered", &["a"]);
        let mut app = app();
        // The view's own first listing, which the request stops.
        drop(app.navigate_active(start.here()));
        let waiting = pending(&mut app, folder.item("a"));
        // As the sidebar's Trash place does, without listing the real trash.
        let id = app.focused;
        app.trash_active = true;
        let relist = app.cover_view(id);
        let next = app.update(Message::Noop);
        settle(&mut app, Task::batch([relist, next, waiting])).await;
        assert!(told(&app, &["“a”", "went elsewhere"]));
        assert_eq!(here(&app), start.here());
        assert!(selected(&app).is_empty(), "nothing selected unseen");
        assert!(app.focused_view().is_some_and(|view| view.has_listed()));
    }

    #[tokio::test]
    async fn a_newer_request_replaces_an_older_one_without_a_word() {
        let folder = Folder::new("newer", &["a"]);
        let other = Folder::new("newer-other", &["b"]);
        for newer in [Event::Reveal(other.item("b")), Event::Browse(other.here())] {
            let mut app = app();
            let waiting = pending(&mut app, folder.item("a"));
            request(&mut app, newer).await;
            settle(&mut app, waiting).await;
            assert_eq!(here(&app), other.here());
            assert!(notices(&app).is_empty());
        }
    }

    #[tokio::test]
    async fn a_request_turned_down_leaves_the_start_folder_listed() {
        let start = Folder::new("relist-start", &["s"]);
        let folder = Folder::new("relist", &["a"]);
        let args = skidbladnir::cli::Cli {
            target: Some(start.0.as_os_str().to_owned()),
            ..Default::default()
        };
        let (mut app, first) = App::new_in(
            Default::default(),
            args,
            Default::default(),
            Folders::nowhere(),
        );
        let waiting = pending(&mut app, folder.item("a"));
        let edit = ui::dirview::Message::Action(Action_::EditPath);
        drop(app.update_view(app.focused, edit));
        settle(&mut app, Task::batch([first, waiting])).await;
        assert!(told(&app, &["“a”", "being typed"]));
        assert_eq!(here(&app), start.here());
        assert!(app.focused_view().is_some_and(|view| view.has_listed()));
        assert!(app.is_typing());
    }

    #[tokio::test]
    async fn two_items_on_a_server_that_is_not_connected_say_why() {
        let mut app = app();
        let item = |name| Location::parse("sftp://me@nowhere.invalid/srv").join(name);
        request(&mut app, Event::Reveal(item("a"))).await;
        request(&mut app, Event::AlsoAsked(vec![item("b")])).await;
        assert!(told(&app, &["“b”", "isn't connected"]));
        assert!(!told(&app, &["only one folder"]));
    }

    /// A server holding `/srv/a`, already connected. Each test names its own
    /// host, since the pool is shared.
    fn server(app: &App, host: &str) -> Location {
        let dir = Location::parse(&format!("sftp://me@{host}.invalid/srv"));
        let entry = FileEntry {
            name: "a".into(),
            kind: core::fs::entry::EntryKind::File,
            size: 1,
            modified: None,
            is_symlink: false,
            mode: None,
        };
        let backend = core::vfs::FakeBackend::new().with_dir(dir.path.clone(), vec![entry]);
        app.remote.register(&dir, std::sync::Arc::new(backend));
        dir
    }

    /// A missing item of the newer request must still be reported when the
    /// older listing is answered first.
    #[cfg(feature = "sftp")]
    #[tokio::test]
    async fn a_server_request_stops_the_listing_an_older_one_waits_for() {
        let folder = Folder::new("older-local", &["a"]);
        let mut app = app();
        let dir = server(&app, "newer");
        let older = pending(&mut app, folder.item("a"));
        let newer = pending(&mut app, dir.join("gone"));
        settle(&mut app, older).await;
        settle(&mut app, newer).await;
        assert_eq!(here(&app), dir);
        assert!(told(&app, &["gone", "no item with that name"]));
        assert!(!told(&app, &["went elsewhere"]));
    }

    /// Without a word, also for a request that only browses.
    #[cfg(feature = "sftp")]
    #[tokio::test]
    async fn browsing_a_server_replaces_an_older_request_without_a_word() {
        let folder = Folder::new("older-browse", &["a"]);
        let mut app = app();
        let dir = server(&app, "browsed");
        let root = Location {
            path: "/".into(),
            ..dir.clone()
        };
        let older = pending(&mut app, folder.item("a"));
        let newer = app.update(Message::Dbus(Event::Browse(root.clone())));
        assert_eq!(listings(older).await, 0);
        settle(&mut app, newer).await;
        assert_eq!(here(&app), root);
        assert!(notices(&app).is_empty());
    }

    /// The same when the server is connected only after the older request
    /// arrived, so nothing was stopped when the address came in.
    #[cfg(feature = "sftp")]
    #[tokio::test]
    async fn a_reveal_stops_the_listing_of_the_one_before_it() {
        let folder = Folder::new("before-reveal", &["a"]);
        let mut app = app();
        let dir = server(&app, "later");
        let older = pending(&mut app, folder.item("a"));
        let newer = app.reveal_active(dir.join("a"));
        assert_eq!(listings(older).await, 0);
        settle(&mut app, newer).await;
        assert_eq!(here(&app), dir);
        assert_eq!(selected(&app), ["a"]);
    }

    /// Ends the connection attempt in flight successfully.
    #[cfg(feature = "sftp")]
    async fn connects(app: &mut App) {
        let request = app
            .pending_connect
            .as_ref()
            .and_then(|pending| pending.request.as_ref())
            .expect("an attempt");
        let (id, location) = (request.id, request.location.clone());
        let backend = core::vfs::FakeBackend::new();
        app.remote.register(&location, std::sync::Arc::new(backend));
        let event = core::remote::ConnectEvent::Connected;
        let task = app.update(Message::ConnectEvent(id, event));
        settle(app, task).await;
    }

    /// The server connects after a newer request has arrived, before or
    /// after that one's folder has listed.
    #[cfg(feature = "sftp")]
    #[tokio::test]
    async fn a_server_that_connects_late_does_not_take_over_a_newer_request() {
        for listed_first in [false, true] {
            let folder = Folder::new(&format!("late-server-{listed_first}"), &["a"]);
            let mut app = app();
            let server = format!("sftp://me@slow-{listed_first}.invalid/srv/b");
            request(&mut app, Event::Reveal(Location::parse(&server))).await;
            let mut newer = Some(pending(&mut app, folder.item("gone")));
            if listed_first && let Some(task) = newer.take() {
                settle(&mut app, task).await;
            }
            connects(&mut app).await;
            if let Some(task) = newer {
                settle(&mut app, task).await;
            }
            assert!(app.pending_connect.is_none());
            assert_eq!(here(&app), folder.here(), "listed first: {listed_first}");
            assert!(told(&app, &["gone", "no item with that name"]));
            assert!(told(&app, &["a newer request"]));
        }
    }

    /// Asked for again after the newer request, the server's is the newest.
    #[cfg(feature = "sftp")]
    #[tokio::test]
    async fn a_server_asked_for_again_while_it_connects_is_gone_to() {
        let folder = Folder::new("asked-again", &["a"]);
        let mut app = app();
        let server = Location::parse("sftp://me@again.invalid/");
        request(&mut app, Event::Browse(server.clone())).await;
        request(&mut app, Event::Reveal(folder.item("a"))).await;
        request(&mut app, Event::Browse(server.clone())).await;
        connects(&mut app).await;
        assert_eq!(here(&app), server);
        assert!(notices(&app).is_empty());
    }

    #[tokio::test]
    async fn further_items_that_come_after_the_listing_are_selected_or_reported() {
        let folder = Folder::new("after", &["a", "b", ".hidden"]);
        let mut app = app();
        request(&mut app, Event::Reveal(folder.item("a"))).await;
        let rest = vec![
            folder.item("b"),
            folder.item("a"),
            folder.item(".hidden"),
            folder.item("gone"),
            Location::local("/elsewhere/c"),
        ];
        request(&mut app, Event::AlsoAsked(rest)).await;
        assert_eq!(selected(&app), [".hidden", "a", "b"]);
        assert!(told(&app, &["gone", "no item with that name"]));
        assert!(told(&app, &["“c”", "only one folder"]));
        assert!(!told(&app, &["“b”"]));
    }

    #[tokio::test]
    async fn a_further_item_of_a_folder_left_by_hand_is_reported() {
        let folder = Folder::new("left-by-hand", &["a", "b"]);
        let elsewhere = Folder::new("left-by-hand-other", &[]);
        let mut app = app();
        request(&mut app, Event::Reveal(folder.item("a"))).await;
        let task = app.navigate_active(elsewhere.here());
        settle(&mut app, task).await;
        request(&mut app, Event::AlsoAsked(vec![folder.item("b")])).await;
        assert!(selected(&app).is_empty());
        assert!(told(&app, &["“b”", "only one folder"]));
    }

    #[tokio::test]
    async fn a_further_item_does_not_count_for_a_folder_gone_to_by_hand() {
        let folder = Folder::new("by-hand", &["a"]);
        let elsewhere = Folder::new("by-hand-other", &["b"]);
        let mut app = app();
        request(&mut app, Event::Reveal(folder.item("a"))).await;
        let task = app.navigate_active(elsewhere.here());
        settle(&mut app, task).await;
        request(&mut app, Event::AlsoAsked(vec![elsewhere.item("b")])).await;
        assert!(selected(&app).is_empty());
        assert!(told(&app, &["“b”", "only one folder"]));
    }

    #[tokio::test]
    async fn a_further_item_is_not_selected_under_the_trash_view() {
        let folder = Folder::new("under-trash", &["a", "b"]);
        let mut app = app();
        request(&mut app, Event::Reveal(folder.item("a"))).await;
        app.trash_active = true;
        request(&mut app, Event::AlsoAsked(vec![folder.item("b")])).await;
        assert_eq!(selected(&app), ["a"]);
        assert!(told(&app, &["“b”", "went elsewhere"]));
    }

    /// Ending the app waits for the requests the D-Bus handlers took, so the
    /// subscription must be given the app's own gate.
    #[test]
    fn the_dbus_subscription_is_given_the_apps_gate() {
        let app = app();
        // With the gate shared, the app's now counts one delivery that was
        // never accepted, and so does not end at once.
        app.dbus_activation().gate.delivered();
        assert!(app.dbus_gate.retire().is_some());
    }
}
