//! `App::view`: the window's composition — explorer body or Trash
//! browser, the ops/undo footer strip, any feature layers, and the modal
//! dialogs layered over it (properties, connect, conflict, bulk
//! rename, permanent-delete question, in that stacking order).
//!
//! A feature that draws over the window body adds a `fn <feature>_layer(
//! &self) -> Option<Element<'_, Message>>` in its own `src/app/<feature>.rs`
//! and one `layers.extend(self.<feature>_layer());` line under the marker
//! below. Layers stack above the body and footer, below the modal dialogs.
//!
//! Every layer goes through `ui::layers`, and a layer function returns only
//! what it draws, never what is under it, so opening it cannot reset the
//! widget state below. A dialog goes through `ui::layers::modal`, which also
//! keeps the keyboard from that state.

use iced::{Element, Fill};

use skidbladnir::{core, tr_static, ui};

use super::{App, Message};

/// Every dialog, lowest first, which is the order they are drawn in. The
/// permanent-delete question is above the others: it also gets the keys
/// first (`App::keyboard_target`).
///
/// A new dialog is a new variant, so that the pointer test
/// (`app::pointer_tests`) opens it too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Modal {
    Properties,
    Connect,
    Conflict,
    LinkConflict,
    BulkRename,
    ConfirmDelete,
    /// "Empty the trash?", inline above the Trash list.
    EmptyTrash,
}

impl Modal {
    pub(super) fn all() -> impl Iterator<Item = Modal> {
        std::iter::successors(Some(Modal::Properties), |modal| modal.next())
    }

    /// The dialog above this one. Written as a `match` so that a new variant
    /// does not compile until it has a place here.
    fn next(self) -> Option<Modal> {
        match self {
            Modal::Properties => Some(Modal::Connect),
            Modal::Connect => Some(Modal::Conflict),
            Modal::Conflict => Some(Modal::LinkConflict),
            Modal::LinkConflict => Some(Modal::BulkRename),
            Modal::BulkRename => Some(Modal::ConfirmDelete),
            Modal::ConfirmDelete => Some(Modal::EmptyTrash),
            Modal::EmptyTrash => None,
        }
    }
}

impl App {
    pub(crate) fn view(&self) -> Element<'_, Message> {
        let t = &self.theme;

        // Stage 9: the Trash browser swaps in for the ordinary
        // sidebar+directory-view composition wholesale, but still shows
        // the same sidebar beside it (`ui::trashview` isn't part of
        // `ui::explorer`'s portal seam — see that module's doc comment —
        // so this is composed directly here rather than by threading a
        // "what's on the right" enum through `ui::explorer::view`).
        let body: Element<'_, Message> = if self.trash_active {
            let sidebar_view: Element<'_, Message> = self
                .sidebar
                .view(t, self.surface, &core::places::trash_location())
                .map(|m| Message::Explorer(ui::explorer::Message::Sidebar(m)));
            let trash_column: Element<'_, Message> =
                self.trash_view.view(t, self.surface).map(Message::Trash);
            // Same region geometry `ui::explorer::view` applies to the
            // ordinary composition (see its comment on `sizes.island_gap`):
            // the sidebar is an inset chrome island either way, so the
            // trash browser must not shift it by a pixel when it swaps in.
            iced::widget::row![sidebar_view, trash_column]
                .spacing(t.sizes.island_gap)
                .padding(t.sizes.island_gap)
                .width(Fill)
                .height(Fill)
                .into()
        } else {
            match self.focused_view() {
                Some(view) => ui::explorer::view(
                    t,
                    self.surface,
                    &self.sidebar,
                    self.focused,
                    view,
                    &self.mime_db,
                    &self.thumb_cache,
                    &self.apps_db,
                    !self.clipboard.is_empty(),
                    Message::Explorer,
                ),
                // Degrades to a blank window ground rather than panicking —
                // `focused` should always name an open view, but the
                // no-panic rule means "should" isn't good enough.
                None => iced::widget::Space::new().into(),
            }
        };

        // The error notice sits directly under the body, so everything the
        // footer adds below (progress strip, undo toast) stays below it and
        // is never covered: see `ui::dialogs::error_notice`'s ordering rule.
        let body = self.with_error_notice(body);

        // Stage 8: the ops strip, stacked below the explorer body (a
        // persistent bar, not a popover) whenever a copy/move is running.
        // Stage 10: the undo toast takes the exact same footer position
        // whenever *no* op is running but an undo-able one just finished —
        // the two are mutually exclusive (an op finishing is what clears
        // `active_op_progress` and, in the same `handle_op_event` call,
        // sets `undo_toast`), so at most one of these two strips is ever
        // showing at once, never both stacked.
        let with_progress: Element<'_, Message> = match (&self.active_op_progress, &self.undo_toast)
        {
            (Some(progress), _) => ui::layers::under(
                body,
                Some(ui::dialogs::progress::view(t, progress).map(Message::Progress)),
            ),
            (None, Some(toast)) => ui::layers::under(
                body,
                Some(
                    ui::dialogs::undo_toast::view(t, toast, std::time::Instant::now())
                        .map(Message::UndoToast),
                ),
            ),
            (None, None) => self.with_status_bar(body),
        };

        // Feature layers, one line each.
        #[allow(unused_mut)] // Mutated only once a feature adds a line.
        let mut layers: Vec<Element<'_, Message>> = Vec::new();
        // --- features (alphabetical) ---
        let with_layers = ui::layers::over(with_progress, layers);

        // The dialogs, lowest first: [`Modal`] is the list of them. Each
        // goes through `ui::layers::modal`, open or closed, which keeps
        // typing from what is under an open one.
        let with_dialogs = Modal::all().fold(with_layers, |below, modal| {
            ui::layers::modal(below, self.modal_layer(modal))
        });

        ui::window::view(
            t,
            self.surface,
            tr_static!("window-title"),
            with_dialogs,
            Message::Window,
        )
    }

    /// What the dialog `modal` draws: nothing while it is closed.
    fn modal_layer(&self, modal: Modal) -> Vec<Element<'_, Message>> {
        match modal {
            Modal::Properties => self.properties_layer(),
            Modal::Connect => self.connect_layer(),
            Modal::Conflict => self.conflict_layer(),
            Modal::LinkConflict => self.link_conflict_layer(),
            Modal::BulkRename => self.bulk_rename_layer(),
            Modal::ConfirmDelete => self.confirm_delete_layer(),
            // Asked inline by the Trash view, which draws it itself.
            Modal::EmptyTrash => Vec::new(),
        }
    }

    /// The properties dialog (Stage 13) is a modal too, but — unlike the
    /// conflict dialog — has a sane dismiss default (there's no decision
    /// to force), so a press on its scrim closes it.
    fn properties_layer(&self) -> Vec<Element<'_, Message>> {
        let t = &self.theme;
        match &self.pending_properties {
            Some(pending) => {
                let scrim = ui::shield::scrim(
                    t,
                    Some(Message::Properties(
                        ui::dialogs::properties::Message::CloseRequested,
                    )),
                );
                let dialog = iced::widget::container(
                    ui::dialogs::properties::view(t, &self.mime_db, &pending.properties)
                        .map(Message::Properties),
                )
                .width(Fill)
                .height(Fill)
                .align_x(iced::alignment::Horizontal::Center)
                .align_y(iced::alignment::Vertical::Center);
                vec![scrim, dialog.into()]
            }
            None => Vec::new(),
        }
    }

    /// The connect dialog (Stage 14) is a modal with the same "sane
    /// dismiss default" posture as properties: its scrim closes it
    /// (`Self::close_connect_dialog`'s cancel-and-clear) — there's always a reasonable "never mind" for a
    /// connect attempt, unlike the conflict dialog's forced decision.
    fn connect_layer(&self) -> Vec<Element<'_, Message>> {
        let t = &self.theme;
        match &self.pending_connect {
            Some(pending) => {
                let scrim = ui::shield::scrim(
                    t,
                    Some(Message::Connect(
                        ui::dialogs::connect::Message::CancelRequested,
                    )),
                );
                let dialog = iced::widget::container(
                    ui::dialogs::connect::view(t, &pending.connect).map(Message::Connect),
                )
                .width(Fill)
                .height(Fill)
                .align_x(iced::alignment::Horizontal::Center)
                .align_y(iced::alignment::Vertical::Center);
                vec![scrim, dialog.into()]
            }
            None => Vec::new(),
        }
    }

    /// The question about a folder that meets a link. A press on its scrim
    /// does nothing, like the conflict dialog's.
    fn link_conflict_layer(&self) -> Vec<Element<'_, Message>> {
        let t = &self.theme;
        match &self.pending_link_conflict {
            Some(pending) => {
                let scrim = ui::shield::scrim(t, None);
                let dialog = iced::widget::container(
                    ui::dialogs::link_conflict::view(t, &pending.conflict, pending.apply_to_all)
                        .map(Message::LinkConflict),
                )
                .width(Fill)
                .height(Fill)
                .align_x(iced::alignment::Horizontal::Center)
                .align_y(iced::alignment::Vertical::Center);
                vec![scrim, dialog.into()]
            }
            None => Vec::new(),
        }
    }

    /// The conflict dialog is a true modal: a press on its scrim does
    /// nothing, rather than closing it, since there is no sane default
    /// resolution to fall back to.
    fn conflict_layer(&self) -> Vec<Element<'_, Message>> {
        let t = &self.theme;
        match &self.pending_conflict {
            Some(pending) => {
                let scrim = ui::shield::scrim(t, None);
                let dialog = iced::widget::container(
                    ui::dialogs::conflict::view(t, &pending.conflict, pending.apply_to_all)
                        .map(Message::Conflict),
                )
                .width(Fill)
                .height(Fill)
                .align_x(iced::alignment::Horizontal::Center)
                .align_y(iced::alignment::Vertical::Center);
                vec![scrim, dialog.into()]
            }
            None => Vec::new(),
        }
    }
}

/// Opening or closing anything drawn over the window body must leave what is
/// under it alone: the scroll position, the focused field, a press in
/// progress. A new layer belongs in `LAYERS`.
#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use iced::advanced::input_method::{self, InputMethod};
    use iced::keyboard::{self, Modifiers, key::Named};
    use iced::{Event, Point, Rectangle, futures, mouse};
    use saola_theme::tokens::Sizes;
    use skidbladnir::core::failure::{Failure, Operation};
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::core::fs::ops;
    use skidbladnir::core::vfs::{Location, VfsError};
    use skidbladnir::keymap::Action;
    use skidbladnir::ui::dialogs::connect::Phase;
    use skidbladnir::ui::dialogs::{
        bulk_rename, confirm_delete, conflict, connect, link_conflict, progress, properties,
        undo_toast,
    };
    use skidbladnir::ui::dirview::{self, menu};
    use skidbladnir::{cli, config, core, tr};

    use super::Modal;
    use crate::app::test_support::Screen;
    use crate::app::{App, KeyboardTarget, Message, directory_message};

    fn entry(name: String) -> FileEntry {
        FileEntry {
            name: name.into(),
            kind: EntryKind::File,
            size: 1,
            modified: None,
            is_symlink: false,
            mode: None,
        }
    }

    /// A folder that is never read, on a server that does not exist.
    fn folder() -> Location {
        Location::parse("sftp://nobody@nowhere.invalid/srv")
    }

    /// A window on a long folder, `file-000` onwards, scrolled well down.
    fn scrolled(grid: bool) -> Screen {
        scrolled_to(grid, folder(), EntryKind::File)
    }

    /// The same, of folders, on this machine: opening a folder on a server
    /// would ask to connect first. Opening one starts a real listing of a
    /// path that does not exist, so the caller needs a runtime.
    fn scrolled_folders(grid: bool) -> Screen {
        scrolled_to(grid, local_folder(), EntryKind::Directory)
    }

    fn local_folder() -> Location {
        Location::local("/nonexistent/srv")
    }

    fn entries(kind: EntryKind) -> Vec<FileEntry> {
        (0..200)
            .map(|n| FileEntry {
                kind,
                ..entry(format!("file-{n:03}"))
            })
            .collect()
    }

    /// Delivers `location`'s listing, as the backend would.
    fn list(screen: &mut Screen, location: Location) {
        let listed = dirview::Message::Listed(location, Ok(entries(EntryKind::Directory)));
        in_view(screen, listed);
    }

    fn scrolled_to(grid: bool, location: Location, kind: EntryKind) -> Screen {
        let contents = if grid { "view = \"grid\"" } else { "" };
        let mut app = App::new(
            config::Config::parse(contents).expect("valid TOML"),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0;
        let id = app.focused;
        let _ = app.update(directory_message((
            id,
            dirview::Message::TargetResolved(location, None, Ok(entries(kind))),
        )));
        let mut screen = Screen::new(app, 1100.0, 720.0);
        screen.move_to(Point::new(600.0, 400.0));
        wheel(&mut screen, -900.0);
        assert!(offset(&mut screen) > 0.0, "scrolled");
        screen
    }

    fn wheel(screen: &mut Screen, y: f32) {
        screen.event(Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y },
        }));
    }

    /// The folder listing: the largest thing on screen that scrolls. Its
    /// place among the scrollables changes with the header and the layers.
    fn listing(screen: &mut Screen) -> (Rectangle, f32) {
        let offsets = screen.scroll_offsets();
        screen
            .scroll_bounds()
            .into_iter()
            .zip(offsets)
            .max_by(|(a, _), (b, _)| a.area().total_cmp(&b.area()))
            .expect("a listing")
    }

    fn offset(screen: &mut Screen) -> f32 {
        listing(screen).1
    }

    fn in_view(screen: &mut Screen, message: dirview::Message) {
        let id = screen.app.focused;
        screen.update(directory_message((id, message)));
    }

    fn view_of(screen: &Screen) -> &dirview::DirectoryView {
        screen.app.focused_view().expect("a view")
    }

    /// Draws a frame, so that the widget tree sees what has just changed.
    /// `Screen::update` alone does not.
    fn draw(screen: &mut Screen) {
        screen.resize(1100.0, 720.0);
    }

    fn show_notice(screen: &mut Screen) {
        let failure = Failure::new(
            "a.txt",
            VfsError::PermissionDenied {
                location: "a.txt".to_owned(),
            },
        );
        screen.app.report_new(Operation::Open, vec![failure]);
        draw(screen);
    }

    fn ask_about_a_conflict(screen: &mut Screen) {
        let (reply, _) = futures::channel::mpsc::channel(1);
        let location = Location::local(PathBuf::from("/nonexistent"));
        let _ = screen.app.handle_op_event(ops::OpEvent::Conflict {
            conflict: ops::Conflict {
                source: location.clone(),
                dest: location,
            },
            reply,
        });
        draw(screen);
    }

    fn answer_the_conflict(screen: &mut Screen) {
        screen.update(Message::Conflict(conflict::Message::ChoiceSelected(
            ops::ConflictChoice::Skip,
        )));
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        /// A dialog that takes the focus away (delete question) or to a
        /// field of its own (bulk rename).
        Modal,
        /// A dialog after which the field under it has the keys again.
        ModalKeepingFocus,
        /// Not a modal: what is under it can still be used.
        Other,
    }

    struct Layer {
        name: &'static str,
        kind: Kind,
        open: fn(&mut Screen),
        is_open: fn(&App) -> bool,
        close: fn(&mut Screen),
    }

    fn close_menu(screen: &mut Screen) {
        screen.press(Named::Escape, Modifiers::empty());
    }

    fn menu_is_open(app: &App) -> bool {
        app.focused_view().is_some_and(|view| view.menu_open())
    }

    const LAYERS: &[Layer] = &[
        Layer {
            name: "delete question",
            kind: Kind::Modal,
            open: |screen| {
                let task = screen.app.ask_to_delete(vec![folder()]);
                screen.run(task);
                draw(screen);
            },
            is_open: |app| app.pending_delete.is_some(),
            close: |screen| {
                screen.update(Message::ConfirmDelete(
                    confirm_delete::Message::CancelRequested,
                ))
            },
        },
        Layer {
            name: "properties",
            kind: Kind::ModalKeepingFocus,
            open: |screen| {
                let items = vec![(folder(), entry("file-000".to_owned()))];
                let _ = screen.app.open_properties(items);
                draw(screen);
            },
            is_open: |app| app.pending_properties.is_some(),
            close: |screen| screen.update(Message::Properties(properties::Message::CloseRequested)),
        },
        Layer {
            name: "connect",
            kind: Kind::ModalKeepingFocus,
            open: |screen| {
                let task = screen.app.open_connect_dialog(None, false);
                screen.run(task);
                draw(screen);
            },
            is_open: |app| app.pending_connect.is_some(),
            close: |screen| screen.update(Message::Connect(connect::Message::CancelRequested)),
        },
        Layer {
            name: "conflict",
            kind: Kind::ModalKeepingFocus,
            open: ask_about_a_conflict,
            is_open: |app| app.pending_conflict.is_some(),
            close: answer_the_conflict,
        },
        Layer {
            name: "link conflict",
            kind: Kind::ModalKeepingFocus,
            open: |screen| {
                let (reply, _) = futures::channel::mpsc::channel(1);
                let location = Location::local("/nonexistent");
                let _ = screen.app.handle_op_event(ops::OpEvent::LinkConflict {
                    conflict: ops::LinkConflict {
                        source: location.clone(),
                        dest: location,
                        leads_to: None,
                        merge: ops::MergeOffer::Possible,
                    },
                    reply,
                });
                draw(screen);
            },
            is_open: |app| app.pending_link_conflict.is_some(),
            close: |screen| {
                screen.update(Message::LinkConflict(
                    link_conflict::Message::ChoiceSelected(ops::LinkChoice::Cancel),
                ))
            },
        },
        Layer {
            name: "bulk rename",
            kind: Kind::Modal,
            open: |screen| {
                let task = screen.app.open_bulk_rename(dirview::BulkRenameRequest {
                    dir: Location::local("/nonexistent"),
                    selected: vec!["a".into(), "b".into()],
                    others: Vec::new(),
                });
                screen.run(task);
                draw(screen);
            },
            is_open: |app| app.pending_bulk_rename.is_some(),
            close: |screen| {
                screen.update(Message::BulkRename(bulk_rename::Message::CancelRequested))
            },
        },
        Layer {
            name: "context menu by right-click",
            kind: Kind::Other,
            open: |screen| screen.click_here(mouse::Button::Right),
            is_open: menu_is_open,
            close: close_menu,
        },
        Layer {
            name: "context menu by keyboard",
            kind: Kind::Other,
            open: |screen| in_view(screen, dirview::Message::Action(Action::OpenContextMenu)),
            is_open: menu_is_open,
            close: close_menu,
        },
        Layer {
            name: "header menu",
            kind: Kind::Other,
            open: |screen| in_view(screen, dirview::Message::Menu(menu::Message::Open)),
            is_open: menu_is_open,
            close: close_menu,
        },
        Layer {
            name: "open with",
            kind: Kind::Other,
            open: |screen| {
                screen.click_here(mouse::Button::Right);
                in_view(
                    screen,
                    dirview::Message::Menu(menu::Message::OpenWithRequested),
                );
            },
            is_open: |app| app.focused_view().is_some_and(|view| view.open_with_open()),
            close: close_menu,
        },
        Layer {
            name: "failure notice",
            kind: Kind::Other,
            open: show_notice,
            is_open: |app| app.error_notice.is_showing(),
            close: |screen| screen.press(Named::Escape, Modifiers::empty()),
        },
        Layer {
            name: "undo notice",
            kind: Kind::Other,
            open: |screen| {
                screen.app.undo_toast =
                    Some(undo_toast::Toast::new("Moved".to_owned(), Instant::now()));
                draw(screen);
            },
            is_open: |app| app.undo_toast.is_some(),
            close: |screen| {
                screen.app.undo_toast = None;
                draw(screen);
            },
        },
        Layer {
            name: "progress",
            kind: Kind::Other,
            open: |screen| {
                screen.app.active_op_progress = Some(progress::Progress {
                    kind: ops::OpKind::Copy,
                    current_name: None,
                    files_done: 0,
                    files_total: 1,
                    bytes_done: 0,
                    bytes_total: 1,
                    downloading: false,
                    removing: None,
                });
                draw(screen);
            },
            is_open: |app| app.active_op_progress.is_some(),
            close: |screen| {
                screen.app.active_op_progress = None;
                draw(screen);
            },
        },
    ];

    #[test]
    fn opening_and_closing_any_layer_leaves_the_list_where_it_was() {
        let mut moved = Vec::new();
        for grid in [false, true] {
            for layer in LAYERS {
                let name = format!("{} (grid: {grid})", layer.name);
                let mut screen = scrolled(grid);
                let before = offset(&mut screen);
                (layer.open)(&mut screen);
                assert!((layer.is_open)(&screen.app), "{name} opened");
                // A new dialog can't be listed as something milder.
                let modal = screen.app.keyboard_target() != KeyboardTarget::FocusedView;
                assert_eq!(modal, layer.kind != Kind::Other, "{name}");
                let open = offset(&mut screen);
                (layer.close)(&mut screen);
                assert!(!(layer.is_open)(&screen.app), "{name} closed");
                let closed = offset(&mut screen);
                if open != before || closed != before {
                    moved.push(format!("{name}: {before} -> {open} -> {closed}"));
                    continue;
                }
                // Nothing left behind takes the wheel or the click.
                screen.move_to(Point::new(600.0, 400.0));
                wheel(&mut screen, -40.0);
                assert!(offset(&mut screen) > before, "{name}: the wheel");
                in_view(&mut screen, dirview::Message::Action(Action::SelectAll));
                screen.click_here(mouse::Button::Left);
                assert_eq!(view_of(&screen).selected_count(), 1, "{name}: a click");
            }
        }
        assert!(moved.is_empty(), "{moved:#?}");
    }

    /// `LAYERS` is written by hand; this holds it to the list of dialogs.
    #[test]
    fn every_dialog_is_listed_as_a_layer() {
        // "Empty the trash?" is inline in the Trash view, whose own tests
        // cover it.
        for modal in Modal::all().filter(|modal| *modal != Modal::EmptyTrash) {
            let listed = LAYERS.iter().any(|layer| {
                let mut screen = scrolled(false);
                (layer.open)(&mut screen);
                !screen.app.modal_layer(modal).is_empty()
            });
            assert!(listed, "{modal:?}");
        }
    }

    #[test]
    fn a_field_being_typed_in_keeps_the_focus_when_a_notice_appears_and_goes() {
        for grid in [false, true] {
            for edit in [Action::Rename, Action::EditPath] {
                let mut screen = scrolled(grid);
                screen.click_here(mouse::Button::Left);
                in_view(&mut screen, dirview::Message::Action(edit));
                let field = screen.focused_field();
                assert!(field.is_some(), "{edit:?} focuses a field");
                let before = offset(&mut screen);

                show_notice(&mut screen);
                assert_eq!(screen.focused_field(), field, "{edit:?}: appeared");
                assert_eq!(offset(&mut screen), before, "{edit:?}: appeared");
                screen.app.error_notice.dismiss_newest();
                assert!(!screen.app.error_notice.is_showing());
                assert_eq!(screen.focused_field(), field, "{edit:?}: gone");
                assert_eq!(offset(&mut screen), before, "{edit:?}: gone");
            }
        }
    }

    /// The text of the rename field or path editor, whichever is open.
    fn field_text(screen: &Screen) -> Option<String> {
        let view = view_of(screen);
        view.rename_state()
            .map(|rename| rename.buffer.clone())
            .or_else(|| view.path_edit().map(str::to_owned))
    }

    /// Everything a person might type at a field: text, deletion, a chord,
    /// an input method's text, and Enter.
    fn type_at_the_field(screen: &mut Screen) {
        type_char(screen, "x");
        screen.press(Named::Backspace, Modifiers::empty());
        screen.press(Named::Delete, Modifiers::empty());
        for chord in ["a", "v", "x"] {
            screen.event(Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character(chord.into()),
                modified_key: keyboard::Key::Character(chord.into()),
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: Modifiers::CTRL,
                text: None,
                repeat: false,
            }));
        }
        screen.event(Event::InputMethod(input_method::Event::Opened));
        screen.event(Event::InputMethod(input_method::Event::Commit("y".into())));
        screen.press(Named::Enter, Modifiers::empty());
    }

    #[test]
    fn nothing_typed_reaches_a_field_behind_a_dialog() {
        for layer in LAYERS.iter().filter(|layer| layer.kind != Kind::Other) {
            for edit in [Action::Rename, Action::EditPath] {
                let name = format!("{} over {edit:?}", layer.name);
                let mut screen = scrolled(false);
                screen.click_here(mouse::Button::Left);
                in_view(&mut screen, dirview::Message::Action(edit));
                type_char(&mut screen, "q");
                let typed = field_text(&screen).expect("a field");
                assert!(typed.contains('q'), "{name}: the field has the keys");

                (layer.open)(&mut screen);
                draw(&mut screen);
                type_at_the_field(&mut screen);
                assert_eq!(field_text(&screen), Some(typed.clone()), "{name}");
                assert_eq!(view_of(&screen).location(), &folder(), "{name}");
                assert!(screen.app.active_op.is_none(), "{name}");
                // Enter may have answered the question (Cancel is the
                // default); Esc then belongs to the field again.
                if (layer.is_open)(&screen.app) {
                    screen.press(Named::Escape, Modifiers::empty());
                    assert_eq!(field_text(&screen), Some(typed.clone()), "{name}: Esc");
                }

                (layer.close)(&mut screen);
                draw(&mut screen);
                type_char(&mut screen, "z");
                let after = field_text(&screen).expect("still open");
                let has_the_keys = layer.kind == Kind::ModalKeepingFocus;
                assert_eq!(after != typed, has_the_keys, "{name}: {after:?}");
            }
        }
    }

    /// The composing text the window would draw, above any dialog.
    fn composing(screen: &mut Screen) -> Option<String> {
        match screen.input_method() {
            InputMethod::Enabled {
                preedit: Some(preedit),
                ..
            } if !preedit.content.is_empty() => Some(preedit.content),
            _ => None,
        }
    }

    fn input(screen: &mut Screen, event: input_method::Event) {
        screen.event(Event::InputMethod(event));
    }

    fn compose(screen: &mut Screen, text: &str) {
        input(screen, input_method::Event::Opened);
        input(screen, input_method::Event::Preedit(text.into(), None));
    }

    #[test]
    fn a_composition_running_when_a_dialog_opens_is_cleared() {
        for layer in LAYERS.iter().filter(|layer| layer.kind != Kind::Other) {
            for edit in [Action::Rename, Action::EditPath] {
                // The input method may or may not say that it has ended.
                for says_so in [false, true] {
                    let name = format!("{} over {edit:?}, says so: {says_so}", layer.name);
                    let mut screen = scrolled(false);
                    screen.click_here(mouse::Button::Left);
                    in_view(&mut screen, dirview::Message::Action(edit));
                    compose(&mut screen, "kana");
                    assert_eq!(composing(&mut screen).as_deref(), Some("kana"), "{name}");
                    let typed = field_text(&screen);

                    (layer.open)(&mut screen);
                    draw(&mut screen);
                    assert_eq!(composing(&mut screen), None, "{name}: over the dialog");
                    // Bulk rename has a field of its own to compose in.
                    if layer.name != "bulk rename" {
                        assert_eq!(screen.input_method(), InputMethod::Disabled, "{name}");
                    }
                    if says_so {
                        input(
                            &mut screen,
                            input_method::Event::Preedit(String::new(), None),
                        );
                        input(&mut screen, input_method::Event::Commit("kana".into()));
                        input(&mut screen, input_method::Event::Closed);
                    }

                    (layer.close)(&mut screen);
                    draw(&mut screen);
                    assert_eq!(composing(&mut screen), None, "{name}: afterwards");
                    assert_eq!(field_text(&screen), typed, "{name}");
                    if layer.kind == Kind::ModalKeepingFocus {
                        compose(&mut screen, "next");
                        let next = composing(&mut screen);
                        assert_eq!(next.as_deref(), Some("next"), "{name}");
                    }
                }
            }
        }
    }

    #[test]
    fn an_item_shown_in_another_folder_is_shown_from_the_top() {
        for grid in [false, true] {
            for (location, stays) in [
                (
                    Location::parse("sftp://nobody@nowhere.invalid/other"),
                    false,
                ),
                (folder(), true),
            ] {
                let name = format!("grid: {grid}, {location}");
                let mut screen = scrolled(grid);
                let before = offset(&mut screen);
                let listing = Ok(entries(EntryKind::File));
                let shown = dirview::Message::TargetResolved(location, None, listing);
                in_view(&mut screen, shown);
                draw(&mut screen);
                let expected = if stays { before } else { 0.0 };
                assert_eq!(offset(&mut screen), expected, "{name}");
            }
        }
    }

    fn go_to(screen: &mut Screen, location: Location) {
        let task = screen.app.navigate_active(location);
        screen.run(task);
        draw(screen);
    }

    #[tokio::test]
    async fn opening_a_folder_twice_before_it_lists_shows_it_from_the_top() {
        for grid in [false, true] {
            let mut screen = scrolled_folders(grid);
            let other = Location::local("/nonexistent/other");
            go_to(&mut screen, other.clone());
            go_to(&mut screen, other.clone());
            list(&mut screen, other);
            draw(&mut screen);
            assert_eq!(offset(&mut screen), 0.0, "grid: {grid}");
        }
    }

    #[tokio::test]
    async fn going_back_and_forward_does_not_ask_for_the_top() {
        for grid in [false, true] {
            let mut screen = scrolled_folders(grid);
            let other = Location::local("/nonexistent/other");
            go_to(&mut screen, other.clone());
            list(&mut screen, other.clone());
            draw(&mut screen);
            for (action, location) in [
                (Action::HistoryBack, local_folder()),
                (Action::HistoryForward, other),
            ] {
                let name = format!("grid: {grid}, {action:?}");
                wheel(&mut screen, -300.0);
                let before = offset(&mut screen);
                assert!(before > 0.0, "{name}: scrolled");
                in_view(&mut screen, dirview::Message::Action(action));
                draw(&mut screen);
                list(&mut screen, location.clone());
                draw(&mut screen);
                assert_eq!(view_of(&screen).location(), &location, "{name}");
                assert_eq!(offset(&mut screen), before, "{name}");
            }
        }
    }

    #[tokio::test]
    async fn opening_a_folder_shows_it_from_the_top() {
        for grid in [false, true] {
            for by_menu in [false, true] {
                let name = format!("grid: {grid}, by menu: {by_menu}");
                let mut screen = scrolled_folders(grid);
                // A folder that is on screen where the list is now.
                screen.click_here(mouse::Button::Left);
                if by_menu {
                    screen.click_here(mouse::Button::Right);
                    in_view(
                        &mut screen,
                        dirview::Message::Menu(menu::Message::OpenSelected),
                    );
                } else {
                    screen.press(Named::Enter, Modifiers::empty());
                }
                let target = view_of(&screen).location().clone();
                assert_ne!(target, local_folder(), "{name}: opened");
                // Listed while the old rows are still up.
                draw(&mut screen);
                list(&mut screen, target);
                draw(&mut screen);
                assert_eq!(offset(&mut screen), 0.0, "{name}");
            }
        }
    }

    #[test]
    fn listing_the_same_folder_again_keeps_the_place() {
        let mut screen = scrolled(false);
        let before = offset(&mut screen);
        list(&mut screen, folder());
        draw(&mut screen);
        assert_eq!(offset(&mut screen), before);
    }

    #[test]
    fn a_press_in_progress_survives_a_notice_appearing() {
        let mut screen = scrolled(false);
        // A button acts on the release, if it remembers the press.
        let button = screen.find(&tr!("sidebar-connect")).expect("the row");
        screen.move_to(button.center());
        screen.event(Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Left,
        )));
        show_notice(&mut screen);
        let button = screen.find(&tr!("sidebar-connect")).expect("the row");
        screen.move_to(button.center());
        screen.event(Event::Mouse(mouse::Event::ButtonReleased(
            mouse::Button::Left,
        )));
        assert!(screen.app.pending_connect.is_some());
    }

    fn type_char(screen: &mut Screen, c: &str) {
        screen.event(Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Character(c.into()),
            modified_key: keyboard::Key::Character(c.into()),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
            text: Some(c.into()),
            repeat: false,
        }));
    }

    #[test]
    fn a_dialogs_field_keeps_the_focus_when_another_dialog_comes_and_goes_above_it() {
        let mut screen = scrolled(false);
        let task = screen.app.open_connect_dialog(None, false);
        screen.run(task);
        // The dialog does not focus its field itself; do what Tab does.
        screen.run(iced::widget::operation::focus_next());
        let typed = |screen: &mut Screen| {
            type_char(screen, "x");
            let pending = screen.app.pending_connect.as_ref().expect("the dialog");
            pending.connect.uri.clone()
        };
        assert_eq!(typed(&mut screen), "x", "the address has the focus");
        ask_about_a_conflict(&mut screen);
        // Nothing reaches the address while the question is over it.
        assert_eq!(typed(&mut screen), "x", "under the question");
        screen.press(Named::Enter, Modifiers::empty());
        assert!(
            screen.app.pending_conflict.is_some(),
            "Enter answers nothing"
        );
        let pending = screen.app.pending_connect.as_ref().expect("the dialog");
        let entering = matches!(pending.connect.phase, Phase::Entering);
        assert!(entering, "nor connects");
        answer_the_conflict(&mut screen);
        draw(&mut screen);
        assert_eq!(typed(&mut screen), "xx", "still focused");
    }

    #[test]
    fn the_keyboard_menu_hangs_from_the_tile_in_grid_view() {
        let mut screen = scrolled(true);
        screen.click_here(mouse::Button::Left);
        in_view(
            &mut screen,
            dirview::Message::Action(Action::OpenContextMenu),
        );
        let sizes = Sizes::default();
        let name = view_of(&screen)
            .selected_entries()
            .first()
            .map(|entry| entry.display_name().to_string())
            .expect("a selected tile");
        let tile = screen
            .item_bounds(&name, sizes.grid_tile + sizes.grid_tile_label)
            .expect("the tile");
        let scrolled_by = offset(&mut screen);
        let listing = listing(&mut screen).0;
        let anchor = view_of(&screen)
            .menu_anchor_rect(&sizes)
            .expect("an anchor");
        assert_eq!(anchor.y, tile.y - scrolled_by - listing.y);
        assert_eq!(anchor.x, tile.x - listing.x);
        assert_eq!(anchor.height, tile.height);
    }

    /// Only `ui/layers.rs` may build a stack: its helpers give the tree the
    /// same shape whether a layer is open or closed, and a hand-built one
    /// would lose that.
    ///
    /// This finds stacks only. It does not find a `column!` footer strip that
    /// is added under a condition, or a `layers` helper that is itself called
    /// only while a layer is open: both change the shape too. `LAYERS` catches
    /// those for the layers listed in it, so list every new one there.
    #[test]
    fn every_stack_is_built_by_the_layers_helper() {
        fn visit(dir: &Path, found: &mut Vec<String>) {
            for item in std::fs::read_dir(dir).expect("a source folder") {
                let path = item.expect("a source file").path();
                if path.is_dir() {
                    visit(&path, found);
                } else if !path.ends_with("ui/layers.rs") {
                    let source = std::fs::read_to_string(&path).expect("readable source");
                    for (number, line) in source.lines().enumerate() {
                        if builds_a_stack(line) {
                            found.push(format!("{}:{}", path.display(), number + 1));
                        }
                    }
                }
            }
        }
        /// `stack!`, `stack(` or `Stack::` as a word of its own, in code.
        fn builds_a_stack(line: &str) -> bool {
            let code = line.split("//").next().unwrap_or_default();
            [("stack", "!"), ("stack", "("), ("Stack", "::")]
                .iter()
                .any(|(word, next)| {
                    let needle = format!("{word}{next}");
                    code.match_indices(&needle).any(|(at, _)| {
                        !code[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_')
                    })
                })
        }

        let mut found = Vec::new();
        visit(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert!(found.is_empty(), "use ui::layers instead: {found:#?}");
    }
}
