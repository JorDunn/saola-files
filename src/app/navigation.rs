//! Where the active view goes and what opening something does:
//! `navigate_active` (the one navigation funnel, including the Trash
//! sentinel and the remote auto-connect detour), the directory view's
//! `Event` dispatch, and launching default apps.

use std::path::PathBuf;

use iced::Task;

use core::failure::{Cause, Failure, Operation};
use core::fs::{ops, undo};
use core::vfs::{Location, VfsError};
use skidbladnir::{core, tr, ui};
use ui::explorer::ViewId;

use super::file_ops::write_foreign_clipboard;
use super::remote_open::Launch;
use super::sniff::has_local_path;
use super::{App, Message, directory_task, trash_task};

impl App {
    /// Navigates the focused `DirectoryView` to `location` — what a
    /// places-row click (`ui::sidebar::Event::OpenDirectory`) and a D-Bus
    /// "show this folder" mean. See [`Self::navigate_view`].
    pub(super) fn navigate_active(&mut self, location: Location) -> Task<Message> {
        self.navigate_view(self.focused, location)
    }

    /// Navigates the view with id `id` to `location` — the shared tail end
    /// of both [`Self::navigate_active`] and `ui::dirview::Event::
    /// OpenDirectory` (ascend/breadcrumb/descend, which navigates the view
    /// that asked), since both ultimately mean the same thing: "show this
    /// location in that view."
    ///
    /// **Stage 9's one exception:** the sidebar's Trash place navigates to
    /// `core::places::trash_location()`, a sentinel no backend actually
    /// serves (see that function's doc comment) — caught here, before it
    /// ever reaches a `DirectoryView`, and swapped for switching
    /// `trash_active` on and loading `trash_view` instead. `ui::dirview`'s
    /// own `Event::OpenDirectory` (breadcrumbs/ascend/descend) can never
    /// actually produce this sentinel — a directory view only ever joins
    /// child names onto its *own* location, which is never the trash
    /// scheme — so this check is cheap and never fires from that path in
    /// practice; it's here because both callers share this one function,
    /// not because both need it.
    pub(super) fn navigate_view(&mut self, id: ViewId, location: Location) -> Task<Message> {
        if location == core::places::trash_location() {
            self.trash_active = true;
            let listing = self.cover_view(id);
            return Task::batch([listing, trash_task(self.trash_view.load())]);
        }
        self.leave_trash();

        // Stage 14: a remote location this session hasn't connected to
        // yet (a sidebar server row, or a manually-typed `sftp://…`
        // breadcrumb) has no live session for `modules::resolve` to hand
        // back — opening the connect dialog (auto-started, no "enter a
        // URI" step needed since we already have one) is what a plain
        // `view.navigate(location)` would otherwise fail against with a
        // bare "no backend" error. An *already*-pooled remote location
        // (this session already connected to this exact server) skips
        // straight through to the ordinary navigate below, same as local.
        if !location.is_local() && self.remote.pooled(&location).is_none() {
            return self.open_connect_dialog(Some(location.to_string()), true);
        }

        let Some(view) = ui::explorer::find_mut(&mut self.views, id) else {
            return Task::none();
        };
        let task = view.navigate(location);
        let session_task = self.session_view_updated(id);
        Task::batch([directory_task(id, task), session_task])
    }

    /// The Trash view is about to cover view `id`: a request it still waits
    /// for ends here, with a notice, instead of being selected unseen.
    pub(super) fn cover_view(&mut self, id: ViewId) -> Task<Message> {
        match ui::explorer::find_mut(&mut self.views, id) {
            Some(view) => directory_task(id, view.give_up_reveal()),
            None => Task::none(),
        }
    }

    /// Puts the folder view back in place of the Trash view. A question to
    /// empty the trash is closed unanswered, so it isn't waiting there the
    /// next time.
    pub(super) fn leave_trash(&mut self) {
        self.trash_active = false;
        let cancel = ui::trashview::Message::EmptyCancelClicked;
        let _ = self.trash_view.update(cancel);
    }

    /// The owner's response to an `Event` from the view with id `id` — the view only
    /// ever requests a navigation or an open/spawn, never performs one
    /// itself (see `ui::dirview`'s module docs). Every branch here is a
    /// synchronous `Command::spawn` (a detached process launch returns
    /// immediately — there's nothing to `.await`), so none of these need
    /// an `iced::Task`; a spawn failure is worded to stderr rather than
    /// surfaced in the UI (no error-dialog surface exists yet, and a
    /// failed launch is exactly the kind of thing CLAUDE.md's no-panic
    /// posture says should degrade quietly, not take the app down).
    pub(super) fn handle_directory_event(
        &mut self,
        id: ViewId,
        event: ui::dirview::Event,
    ) -> Task<Message> {
        match event {
            ui::dirview::Event::OpenDirectory(location) => self.navigate_view(id, location),
            ui::dirview::Event::Activated(locations) => {
                // Files with no local path (SFTP) are downloaded first
                // (`remote_open`); the rest open in place, as ever.
                let (locations, remote) = self.divert_remote(locations, Launch::Default);
                self.open_with_default_app(id, &locations);
                remote
            }
            ui::dirview::Event::OpenWith(locations, desktop_id) => {
                let Some(entry) = self.apps_db.entry(&desktop_id).cloned() else {
                    eprintln!("skidbladnir: {desktop_id} is no longer installed");
                    // The app's name is gone with its launcher entry, so the
                    // desktop id stands in for it.
                    let failures = locations
                        .iter()
                        .map(|l| Failure::at(l, Cause::AppUninstalled).to(desktop_id.as_str()))
                        .collect();
                    self.report_new(Operation::OpenWith, failures);
                    return Task::none();
                };
                let (locations, remote) =
                    self.divert_remote(locations, Launch::With(desktop_id.clone()));
                if locations.is_empty() {
                    return remote;
                }
                let terminal = core::apps::resolve_terminal_from_env(self.terminal.as_deref());
                let paths: Vec<PathBuf> = locations.iter().map(|l| l.path.clone()).collect();
                if let Err(err) = core::apps::open(&entry, &paths, &terminal) {
                    eprintln!("skidbladnir: could not open with {}: {err}", entry.name);
                    let failures = locations
                        .iter()
                        .map(|l| Failure::at(l, Cause::launch(&err)).to(entry.name.as_str()))
                        .collect();
                    self.report_new(Operation::OpenWith, failures);
                }
                remote
            }
            ui::dirview::Event::OpenTerminal(location, is_dir) => {
                // A terminal needs a real directory: not available on a
                // backend without a local path.
                if !has_local_path(&location) {
                    let folder = if is_dir {
                        location.clone()
                    } else {
                        location.parent().unwrap_or_else(|| location.clone())
                    };
                    let err = VfsError::Unsupported {
                        operation: tr!("open-terminal-operation"),
                    };
                    self.report_new(Operation::OpenTerminal, vec![Failure::at(&folder, err)]);
                    return Task::none();
                }
                let terminal = core::apps::resolve_terminal_from_env(self.terminal.as_deref());
                if let Err(err) = core::apps::open_terminal_here(&terminal, is_dir, &location.path)
                {
                    eprintln!("skidbladnir: could not open a terminal at {location}: {err}");
                    // The terminal opens *in* a folder: name the folder, not
                    // a file inside it.
                    let folder = if is_dir {
                        location.clone()
                    } else {
                        location.parent().unwrap_or_else(|| location.clone())
                    };
                    let failure = Failure::at(&folder, Cause::launch(&err));
                    self.report_new(Operation::OpenTerminal, vec![failure]);
                }
                Task::none()
            }
            ui::dirview::Event::RunCustomAction(exec, locations) => {
                let (locations, remote) =
                    self.divert_remote(locations, Launch::Custom(exec.clone()));
                if locations.is_empty() {
                    return remote;
                }
                let paths: Vec<PathBuf> = locations.iter().map(|l| l.path.clone()).collect();
                let mut failures = Vec::new();
                for argv in core::apps::build_argv(&exec, &paths) {
                    let Some((program, args)) = argv.split_first() else {
                        continue;
                    };
                    if let Err(err) = core::apps::spawn_argv(program, args) {
                        eprintln!("skidbladnir: custom action \"{exec}\" failed: {err}");
                        failures.push(Failure::new(program.clone(), Cause::launch(&err)));
                    }
                }
                self.report_new(Operation::RunAction, failures);
                remote
            }
            ui::dirview::Event::CopyRequested(locations) => {
                self.clipboard.set_copy(locations.clone());
                let incident = self.new_incident();
                write_foreign_clipboard(
                    &self.system_clipboard,
                    incident,
                    ops::ClipboardOp::Copy,
                    locations,
                )
            }
            ui::dirview::Event::CutRequested(locations) => {
                self.clipboard.set_cut(locations.clone());
                let incident = self.new_incident();
                write_foreign_clipboard(
                    &self.system_clipboard,
                    incident,
                    ops::ClipboardOp::Cut,
                    locations,
                )
            }
            ui::dirview::Event::PasteRequested(dest_dir) => self.start_paste(dest_dir),
            ui::dirview::Event::DeleteRequested(locations, mode) => {
                self.start_delete(locations, mode)
            }
            ui::dirview::Event::Renamed(from, to) => {
                if undo::can_undo_rename(&from, &to) {
                    self.push_undo(undo::UndoEntry::Rename { from, to });
                }
                Task::none()
            }
            ui::dirview::Event::Created(created, kind) => {
                self.push_undo(undo::UndoEntry::created(kind, created));
                Task::none()
            }
            ui::dirview::Event::UndoRequested => self.start_undo(),
            ui::dirview::Event::ThumbnailsNeeded(candidates) => {
                // The same visible-range candidates drive content sniffing
                // (`app::sniff`); it only borrows them, so it goes first.
                let sniffs = self.request_sniffs(&candidates);
                Task::batch([sniffs, self.request_thumbnails(candidates)])
            }
            ui::dirview::Event::PropertiesRequested(items) => self.open_properties(items),
            ui::dirview::Event::App(action) => self.handle_app_action(action),
            // --- features (alphabetical) ---
            ui::dirview::Event::BulkRenameRequested(request) => self.open_bulk_rename(request),
            ui::dirview::Event::CreateRequested(kind) => self.start_create(id, kind),
            ui::dirview::Event::Failed(incident, operation, failures) => {
                self.report_failures(incident, operation, failures);
                Task::none()
            }
            ui::dirview::Event::FolderPropertiesRequested(location) => {
                // Same async metadata fetch (through the backend) and same
                // dialog path as the D-Bus `ShowItemProperties` call.
                Task::perform(
                    super::properties::resolve_dbus_properties(vec![location]),
                    |(items, failures)| Message::DbusPropertiesResolved(items, failures),
                )
            }
            ui::dirview::Event::RenameRequested => self.start_rename(id),
        }
    }

    /// `Event::Activated`'s handling: resolve each location's default app
    /// from its name-guessed mimetype and open it — the "files open in
    /// the right app" done criterion. A location with no name, no
    /// resolvable mimetype association, or an association naming an app
    /// this database never found all degrade to a worded `eprintln!`
    /// rather than silently doing nothing or panicking.
    fn open_with_default_app(&mut self, id: ViewId, locations: &[Location]) {
        let mut failures = Vec::new();
        for location in locations {
            let Some(name) = location.path.file_name() else {
                continue;
            };
            // Uses the content-sniff verdict when the background sniff
            // (`app::sniff`) has already produced one for this mtime.
            let mimetype = match location.parent() {
                Some(dir) => {
                    let modified = self.entry_mtime(id, location);
                    self.mime_db.guess_entry(&dir, name, modified)
                }
                None => self.mime_db.guess(name, None),
            };
            let Some(entry) = self.apps_db.default_for(&mimetype) else {
                eprintln!("skidbladnir: no app is associated with {mimetype} for {location}");
                failures.push(Failure::at(location, Cause::NoDefaultApp));
                continue;
            };
            let terminal = core::apps::resolve_terminal_from_env(self.terminal.as_deref());
            if let Err(err) =
                core::apps::open(entry, std::slice::from_ref(&location.path), &terminal)
            {
                eprintln!("skidbladnir: could not open {location}: {err}");
                failures.push(Failure::at(location, Cause::launch(&err)));
            }
        }
        self.report_new(Operation::Open, failures);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use iced::keyboard::{self, Modifiers, key::Named};
    use iced::{Event, Point, Rectangle, mouse};
    use saola_theme::tokens::Sizes;
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::core::vfs::Location;
    use skidbladnir::keymap::Action;
    use skidbladnir::ui::dirview;
    use skidbladnir::{cli, config, core, ui};

    use crate::app::test_support::Screen;
    use crate::app::{App, Message, directory_message};

    const NONE: Modifiers = Modifiers::empty();

    /// A window on a remote folder of `count` files, `file-000` onwards, so
    /// nothing touches the disk or the network.
    fn screen(count: usize, grid: bool) -> Screen {
        let names = (0..count).map(|n| format!("file-{n:03}")).collect();
        screen_of(names, grid)
    }

    fn screen_of(names: Vec<String>, grid: bool) -> Screen {
        Screen::new(app_of(names, grid), 1100.0, 720.0)
    }

    fn screen_in(count: usize, grid: bool, width: f32, height: f32) -> Screen {
        let names = (0..count).map(|n| format!("file-{n:03}")).collect();
        Screen::new(app_of(names, grid), width, height)
    }

    fn app_of(names: Vec<String>, grid: bool) -> App {
        let contents = if grid { "view = \"grid\"" } else { "" };
        let mut app = App::new(
            config::Config::parse(contents).expect("valid TOML"),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0;
        let entries = names
            .into_iter()
            .map(|name| FileEntry {
                name: name.into(),
                kind: EntryKind::File,
                size: 1,
                modified: None,
                is_symlink: false,
                mode: None,
            })
            .collect();
        let dir = Location::parse("sftp://nobody@nowhere.invalid/srv");
        let id = app.focused;
        let _ = app.update(directory_message((
            id,
            dirview::Message::TargetResolved(dir, None, Ok(entries)),
        )));
        app
    }

    /// The offset of the folder listing (the sidebar is drawn first).
    fn offset(screen: &mut Screen) -> f32 {
        *screen.scroll_offsets().last().expect("a listing")
    }

    /// Whether the whole of `name` is inside the listing, not only part.
    fn shown(screen: &mut Screen, name: &str) -> bool {
        let height = |bounds: Rectangle| bounds.height;
        screen.find(name).map(height).is_some_and(|h| h > 14.0)
    }

    fn selected(screen: &Screen) -> Vec<String> {
        let view = screen.app.focused_view().expect("a view");
        view.selected_entries()
            .iter()
            .map(|entry| entry.name.to_string_lossy().into_owned())
            .collect()
    }

    fn type_char(screen: &mut Screen, c: &str) {
        let key = keyboard::Key::Character(c.into());
        screen.event(Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: NONE,
            text: None,
            repeat: false,
        }));
    }

    fn wheel(screen: &mut Screen, y: f32) {
        screen.move_to(Point::new(600.0, 400.0));
        screen.event(Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y },
        }));
    }

    #[test]
    fn end_and_home_show_the_last_and_first_item() {
        for grid in [false, true] {
            let mut screen = screen(120, grid);
            screen.press(Named::End, NONE);
            assert!(offset(&mut screen) > 0.0, "grid {grid}");
            assert!(shown(&mut screen, "file-119"), "grid {grid}");
            screen.press(Named::Home, NONE);
            assert!(shown(&mut screen, "file-000"), "grid {grid}");
        }
    }

    #[test]
    fn arrows_scroll_only_once_the_item_leaves_the_window() {
        for grid in [false, true] {
            let mut screen = screen(120, grid);
            screen.press(Named::ArrowDown, NONE);
            screen.press(Named::ArrowDown, NONE);
            assert_eq!(offset(&mut screen), 0.0, "still in view, grid {grid}");
            for _ in 0..30 {
                screen.press(Named::ArrowDown, NONE);
                let name = selected(&screen).pop().expect("a selection");
                assert!(shown(&mut screen, &name), "{name}, grid {grid}");
            }
            let down = offset(&mut screen);
            assert!(down > 0.0, "grid {grid}");
            // One step back up is already on screen.
            screen.press(Named::ArrowUp, NONE);
            assert_eq!(offset(&mut screen), down, "grid {grid}");
            for _ in 0..30 {
                screen.press(Named::ArrowUp, NONE);
                let name = selected(&screen).pop().expect("a selection");
                assert!(shown(&mut screen, &name), "{name}, grid {grid}");
            }
        }
    }

    #[test]
    fn extending_and_paging_keep_the_cursor_in_view() {
        for grid in [false, true] {
            let mut screen = screen(120, grid);
            // The first press lands on the first item, so four go three
            // pages down: past the window in both views.
            for key in [Named::PageDown; 4] {
                screen.press(key, Modifiers::SHIFT);
            }
            assert!(offset(&mut screen) > 0.0, "grid {grid}");
            for key in [Named::PageUp; 4] {
                screen.press(key, NONE);
            }
            assert!(shown(&mut screen, "file-000"), "grid {grid}");
            screen.press(Named::End, Modifiers::SHIFT);
            assert!(shown(&mut screen, "file-119"), "grid {grid}");
            screen.press(Named::Home, Modifiers::SHIFT);
            assert!(shown(&mut screen, "file-000"), "grid {grid}");
        }
    }

    #[test]
    fn type_ahead_scrolls_to_its_match() {
        for grid in [false, true] {
            let mut names: Vec<String> = (0..119).map(|n| format!("file-{n:03}")).collect();
            names.push("zebra".to_owned());
            let mut screen = screen_of(names, grid);
            type_char(&mut screen, "z");
            assert_eq!(selected(&screen), ["zebra"]);
            assert!(shown(&mut screen, "zebra"), "grid {grid}");
        }
    }

    #[test]
    fn a_key_brings_back_a_selection_the_wheel_left_behind() {
        let mut screen = screen(120, false);
        screen.press(Named::Home, NONE);
        wheel(&mut screen, -600.0);
        assert!(offset(&mut screen) > 0.0);
        screen.press(Named::Home, NONE);
        assert_eq!(offset(&mut screen), 0.0);
    }

    #[test]
    fn clicking_a_partly_hidden_item_does_not_move_the_list() {
        let sizes = Sizes::default();
        let tile = sizes.grid_tile + sizes.grid_tile_label;
        let gap = sizes.grid_tile_gap;
        // How far to scroll so that only 8 px of one item show at the top.
        let cases = [
            (false, 6.0 * sizes.list_row - 8.0),
            (true, gap + 2.0 * (tile + gap) + tile - 8.0),
        ];
        for (grid, by) in cases {
            let mut screen = screen(120, grid);
            wheel(&mut screen, -by);
            assert_eq!(offset(&mut screen), by, "grid {grid}");
            let listing = *screen.scroll_bounds().last().expect("a listing");
            screen.move_to(Point::new(listing.x + gap + 10.0, listing.y + 3.0));
            screen.click_here(mouse::Button::Left);
            assert_eq!(selected(&screen).len(), 1, "grid {grid}");
            assert_eq!(offset(&mut screen), by, "grid {grid}");
            screen.event(Event::Keyboard(keyboard::Event::ModifiersChanged(
                Modifiers::SHIFT,
            )));
            screen.move_to(Point::new(listing.x + gap + 10.0, listing.y + 80.0));
            screen.click_here(mouse::Button::Left);
            assert!(selected(&screen).len() > 1, "shift, grid {grid}");
            assert_eq!(offset(&mut screen), by, "shift, grid {grid}");
        }
    }

    /// Presses `key` and checks the whole box of the item it selects: in
    /// view, with the list moved no further than needed, and at the same
    /// place in the content as every time before.
    fn press_and_check(
        screen: &mut Screen,
        key: Named,
        height: f32,
        tops: &mut HashMap<String, f32>,
        context: &str,
    ) -> String {
        let before = offset(screen);
        screen.press(key, NONE);
        let after = offset(screen);
        let name = selected(screen).pop().expect("a selection");
        let context = format!("{key:?} to {name}, {context}");
        let listing = *screen.scroll_bounds().last().expect("a listing");
        let item = screen
            .item_bounds(&name, height)
            .unwrap_or_else(|| panic!("not drawn: {context}"));
        let top = item.y - listing.y;
        let first_seen = *tops.entry(name.clone()).or_insert(top);
        assert_eq!(top, first_seen, "the item moved in the list: {context}");

        let bottom = top + height - listing.height;
        let expected = if top >= before && bottom <= before {
            before
        } else if top < before {
            top
        } else {
            bottom.min(top)
        };
        assert!(
            (after - expected).abs() < 0.01,
            "{after} != {expected}: {context}"
        );
        // What that means on screen.
        assert!(top - after >= -0.01, "cut off at the top: {context}");
        if height <= listing.height {
            assert!(bottom - after <= 0.01, "cut off below: {context}");
        }
        name
    }

    /// End, Home, then Arrow Down to the last item and Arrow Up to the first.
    fn walk(grid: bool, width: f32, window_height: f32) {
        // A prime count, so the last grid row is partly filled.
        const COUNT: usize = 97;
        let sizes = Sizes::default();
        let height = if grid {
            sizes.grid_tile + sizes.grid_tile_label
        } else {
            sizes.list_row
        };
        let mut screen = screen_in(COUNT, grid, width, window_height);
        let context = format!("grid {grid}, {width}x{window_height}");
        let tops = &mut HashMap::new();
        let last = format!("file-{:03}", COUNT - 1);

        let end = press_and_check(&mut screen, Named::End, height, tops, &context);
        assert_eq!(end, last);
        let home = press_and_check(&mut screen, Named::Home, height, tops, &context);
        assert_eq!(home, "file-000");
        for (key, goal) in [
            (Named::ArrowDown, last.as_str()),
            (Named::ArrowUp, "file-000"),
        ] {
            // Up stops in the first row, in whichever column it started.
            let mut previous = String::new();
            for _ in 0..=COUNT {
                let name = press_and_check(&mut screen, key, height, tops, &context);
                if name == previous {
                    break;
                }
                previous = name;
            }
            if key == Named::ArrowDown {
                assert_eq!(previous, goal, "{context}");
            }
        }
        press_and_check(&mut screen, Named::Home, height, tops, &context);
    }

    #[test]
    fn every_grid_row_is_shown_whole_at_several_widths() {
        for width in [520.0, 700.0, 1100.0, 1500.0] {
            walk(true, width, 720.0);
        }
    }

    #[test]
    fn every_list_row_is_shown_whole() {
        walk(false, 1100.0, 720.0);
        walk(false, 700.0, 431.0);
    }

    #[test]
    fn a_window_shorter_than_one_item_shows_its_top() {
        let sizes = Sizes::default();
        let tile = sizes.grid_tile + sizes.grid_tile_label;
        for (grid, item) in [(true, tile), (false, sizes.list_row)] {
            // What the window spends around the listing.
            let mut screen = screen_in(97, grid, 700.0, 720.0);
            let chrome = 720.0 - screen.scroll_bounds().last().expect("a listing").height;
            let window_height = chrome + item / 2.0;
            let mut screen = screen_in(97, grid, 700.0, window_height);
            let listing = *screen.scroll_bounds().last().expect("a listing");
            assert!(
                listing.height > 0.0 && listing.height < item,
                "{}",
                listing.height
            );
            walk(grid, 700.0, window_height);
        }
    }

    #[test]
    fn keys_in_an_empty_folder_do_nothing() {
        let mut screen = screen(0, false);
        screen.press(Named::End, NONE);
        screen.press(Named::ArrowDown, NONE);
        assert!(selected(&screen).is_empty());
    }

    #[test]
    fn selecting_everything_does_not_scroll() {
        let mut screen = screen(120, false);
        screen.press(Named::End, NONE);
        wheel(&mut screen, 600.0);
        let before = offset(&mut screen);
        let id = screen.app.focused;
        screen.update(directory_message((
            id,
            dirview::Message::Action(Action::SelectAll),
        )));
        assert_eq!(offset(&mut screen), before);
    }

    // ── while the next folder is still loading ──────────────────────────

    const NEXT: &str = "/nowhere-178/next";

    /// The view's own message, as the widgets and tasks send it.
    fn to_view(app: &App, message: dirview::Message) -> Message {
        directory_message((app.focused, message))
    }

    /// A window on a local folder whose rows are all selected. Local, so
    /// that every way to change folder works without a connection; it does
    /// not exist, and no listing ever arrives unless a test sends it.
    fn local_app() -> App {
        let mut app = app_of(vec!["a".to_owned(), "b".to_owned()], false);
        let rows = ["a", "b"].map(|name| FileEntry {
            name: name.into(),
            kind: EntryKind::File,
            size: 1,
            modified: None,
            is_symlink: false,
            mode: None,
        });
        let start = Location::local("/nowhere-178/start");
        for message in [
            dirview::Message::TargetResolved(start, None, Ok(rows.into())),
            dirview::Message::Action(Action::SelectAll),
        ] {
            let message = to_view(&app, message);
            let _ = app.update(message);
        }
        app
    }

    #[test]
    fn no_way_to_change_folder_lets_the_old_rows_be_deleted() {
        let next = || Location::local(NEXT);
        let place = |message| Message::Explorer(ui::explorer::Message::Sidebar(message));
        type Go = Box<dyn Fn(&mut App)>;
        let ways: Vec<(&str, Go)> = vec![
            (
                "a place",
                Box::new(move |app| {
                    let _ = app.update(place(ui::sidebar::Message::PlaceClicked(next())));
                }),
            ),
            (
                "a mount",
                Box::new(move |app| {
                    let _ = app.update(place(ui::sidebar::Message::MountClicked(next())));
                }),
            ),
            (
                "a breadcrumb",
                Box::new(move |app| {
                    let message = to_view(app, dirview::Message::BreadcrumbClicked(next()));
                    let _ = app.update(message);
                }),
            ),
            (
                "a typed path",
                Box::new(|app| {
                    for message in [
                        dirview::Message::Action(Action::EditPath),
                        dirview::Message::PathInputChanged(NEXT.to_owned()),
                        dirview::Message::PathSubmitted,
                    ] {
                        let message = to_view(app, message);
                        let _ = app.update(message);
                    }
                }),
            ),
            (
                "up",
                Box::new(|app| {
                    let message = to_view(app, dirview::Message::Action(Action::Ascend));
                    let _ = app.update(message);
                }),
            ),
            (
                "a D-Bus request",
                Box::new(move |app| {
                    let event = skidbladnir::integration::dbus::Event::Browse(next());
                    let _ = app.update(Message::Dbus(event));
                }),
            ),
        ];
        for (way, go) in ways {
            let mut app = local_app();
            go(&mut app);
            let view = app.focused_view().expect("a view");
            assert_ne!(view.location(), &Location::local("/nowhere-178/start"));
            assert!(view.is_loading(), "{way}");
            for action in [Action::SelectAll, Action::PermanentDelete] {
                let message = to_view(&app, dirview::Message::Action(action));
                let _ = app.update(message);
            }
            assert!(app.pending_delete.is_none(), "{way}: asked to delete");
        }
    }

    #[test]
    fn a_late_dbus_item_does_not_take_the_person_out_of_a_newer_folder() {
        let mut app = local_app();
        let item = Location::local("/nowhere-178/shown/item");
        let event = skidbladnir::integration::dbus::Event::Reveal(item);
        let _ = app.update(Message::Dbus(event));
        let message = to_view(
            &app,
            dirview::Message::BreadcrumbClicked(Location::local(NEXT)),
        );
        let _ = app.update(message);
        let shown = Location::local("/nowhere-178/shown");
        let late = dirview::Message::TargetResolved(shown, Some("item".into()), Ok(vec![]));
        let message = to_view(&app, late);
        let _ = app.update(message);
        let view = app.focused_view().expect("a view");
        assert_eq!(view.location(), &Location::local(NEXT));
    }

    /// Runs `task` until its message that takes the old rows off the screen.
    async fn time_limit(task: iced::Task<Message>) -> Message {
        use futures::StreamExt;
        use iced_test::runtime::{Action, task};
        let mut stream = task::into_stream(task).expect("a task");
        while let Some(action) = stream.next().await {
            if let Action::Output(message) = action
                && let Message::Explorer(ui::explorer::Message::Directory(
                    _,
                    dirview::Message::OldRowsExpired(_),
                )) = message
            {
                return message;
            }
        }
        panic!("the old rows have no time limit");
    }

    // A real runtime: leaving a folder starts a listing and a timer.
    #[tokio::test]
    async fn a_slow_folder_says_it_is_loading_and_its_old_rows_are_only_a_picture() {
        for grid in [false, true] {
            let mut screen = screen(3, grid);
            let message = to_view(
                &screen.app,
                dirview::Message::BreadcrumbClicked(Location::local(NEXT)),
            );
            let task = screen.app.update(message);
            // Still drawn, but neither button does anything to them.
            for button in [
                mouse::Button::Left,
                mouse::Button::Left,
                mouse::Button::Right,
            ] {
                let row = screen.find("file-001").expect("the old row");
                screen.move_to(row.center());
                screen.click_here(button);
                let view = screen.app.focused_view().expect("a view");
                assert_eq!(view.selected_count(), 0, "grid {grid}");
                assert!(!view.menu_open(), "grid {grid}");
                assert_eq!(view.location(), &Location::local(NEXT), "grid {grid}");
            }

            let expired = time_limit(task).await;
            screen.update(expired);
            screen.event(Event::Window(iced::window::Event::Focused));
            assert!(screen.find("file-001").is_none(), "grid {grid}");
            // Said in the middle of the listing (and in the status bar).
            let said = screen.find("Loading…").expect("the loading text");
            assert!(said.center_y() < 600.0, "grid {grid}: {said:?}");
        }
    }
}
