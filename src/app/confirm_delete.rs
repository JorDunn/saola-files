//! Asking before files are deleted for good: `App`'s side of
//! `ui::dialogs::confirm_delete`.
//!
//! `App::start_delete` (`file_ops.rs`) decides between the trash and a
//! permanent delete. The trash starts at once; a permanent delete comes here
//! first, unless `files.toml` has `confirm-permanent-delete = false`.
//!
//! What the question asked is what happens: the dialog holds the items from
//! the moment it opens, and confirming it can only start a permanent delete
//! of exactly those. Neither the items nor the trash-or-delete choice is
//! worked out again, so a changed selection, another folder or a second
//! request can't alter the answer. The one thing checked again is whether
//! other file work has started meanwhile, which refuses the delete, even if
//! it has also ended: the names may now stand for other files.
//!
//! The dialog is a modal: it is listed in `App::keyboard_target`, above
//! every other one because it is drawn above them.

use iced::Task;

use skidbladnir::core::failure::{Failure, Operation};
use skidbladnir::core::fs::ops::OpKind;
use skidbladnir::core::vfs::{Location, VfsError};
use skidbladnir::tr;
use skidbladnir::ui::dialogs::confirm_delete as dialog;

use super::{App, Message};

impl App {
    /// Opens the question for `locations`. Nothing is deleted here.
    pub(super) fn ask_to_delete(&mut self, locations: Vec<Location>) -> Task<Message> {
        self.pending_delete = Some(dialog::ConfirmDelete::new(locations));
        self.file_work.delete_asked_at = self.file_work.started();
        // A path editor left open behind the dialog would still hold the
        // widget focus and take Enter and Escape before the question sees
        // them. Focusing an id no widget has takes the focus from all.
        iced::widget::operation::focus(iced::widget::Id::new("confirm-delete"))
    }

    /// `Message::ConfirmDelete`: a button, or a key routed to the question.
    /// With no question open (a late second click) it does nothing.
    pub(super) fn handle_confirm_delete(&mut self, message: dialog::Message) -> Task<Message> {
        let outcome = self
            .pending_delete
            .as_mut()
            .and_then(|pending| pending.update(message));
        let Some(outcome) = outcome else {
            return Task::none();
        };
        // Answered either way: `take` closes the dialog and hands over the
        // items it was holding.
        let Some(pending) = self.pending_delete.take() else {
            return Task::none();
        };
        if outcome == dialog::Outcome::Delete {
            let locations = pending.into_locations();
            // Something can have started since the question opened (a paste
            // from another app that was still being read, say).
            if self.file_work_busy() {
                self.refuse_busy(Operation::Delete, &locations);
            } else if self.file_work.started() != self.file_work.delete_asked_at {
                let changed = VfsError::Other {
                    message: tr!("confirm-delete-files-changed"),
                };
                let failures = locations
                    .iter()
                    .map(|location| Failure::at(location, changed.clone()))
                    .collect();
                self.report_refusal(Operation::Delete, failures);
            } else {
                self.submit_removal(OpKind::Delete, locations);
            }
        }
        Task::none()
    }

    /// The question, stacked over `below` when it is open. The scrim doesn't
    /// close it on a click.
    pub(super) fn with_confirm_delete<'a>(
        &'a self,
        below: iced::Element<'a, Message>,
    ) -> iced::Element<'a, Message> {
        // Still a stack when closed. iced matches widget state to the tree by
        // shape, so going from a bare `below` to a stack would throw away
        // everything the window remembers, such as how far the list is
        // scrolled.
        let Some(pending) = &self.pending_delete else {
            return iced::widget::stack![below].into();
        };
        let t = &self.theme;
        let scrim = skidbladnir::ui::shield::scrim(t, None);
        let card = iced::widget::container(dialog::view(t, pending).map(Message::ConfirmDelete))
            .width(iced::Fill)
            .height(iced::Fill)
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Center);
        iced::widget::stack![below, scrim, card].into()
    }
}

#[cfg(test)]
mod tests {
    use crate::test_dir::TestDir;
    use std::path::{Path, PathBuf};

    use iced::futures::StreamExt;
    use iced::keyboard::{self, Modifiers, key::Named};

    use super::*;
    use crate::app::failures::refusal_checks;
    use crate::app::{KeyRoute, KeyboardTarget, directory_message};
    use skidbladnir::core::failure::Operation;
    use skidbladnir::core::fs::{ops, undo};
    use skidbladnir::core::vfs::Location;
    use skidbladnir::keymap::Action;
    use skidbladnir::ui::dirview::{self, DeleteMode, menu};
    use skidbladnir::{cli, config, core, ui};

    fn app_with(contents: &str) -> App {
        App::new(
            config::Config::parse(contents).expect("valid TOML"),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0
    }

    fn app() -> App {
        app_with("")
    }

    fn remote(path: &str) -> Location {
        Location::parse(&format!("sftp://nobody@nowhere.invalid{path}"))
    }

    fn view_message(app: &mut App, message: dirview::Message) {
        let id = app.focused;
        let _ = app.update(directory_message((id, message)));
    }

    /// Shows `dir` holding `names`, all of them selected.
    fn show_selected(app: &mut App, dir: &Location, names: &[&str]) {
        let entries = names
            .iter()
            .map(|name| core::fs::entry::FileEntry {
                name: (*name).into(),
                kind: core::fs::entry::EntryKind::File,
                size: 1,
                modified: None,
                is_symlink: false,
                mode: None,
            })
            .collect();
        view_message(
            app,
            dirview::Message::TargetResolved(dir.clone(), None, Ok(entries)),
        );
        view_message(app, dirview::Message::Action(Action::SelectAll));
        assert_eq!(selected(app).len(), names.len());
    }

    fn selected(app: &App) -> Vec<String> {
        let mut names: Vec<String> = app
            .focused_view()
            .expect("a view")
            .selected_entries()
            .iter()
            .map(|entry| entry.name.to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn key_event(key: keyboard::Key, modifiers: Modifiers, repeat: bool) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat,
        }
    }

    /// One press through `App::update`, the way iced delivers it.
    fn press(app: &mut App, named: Named, modifiers: Modifiers) {
        let event = key_event(keyboard::Key::Named(named), modifiers, false);
        let _ = app.update(Message::Keyboard(event));
    }

    fn press_char(app: &mut App, c: &str, modifiers: Modifiers) {
        let event = key_event(keyboard::Key::Character(c.into()), modifiers, false);
        let _ = app.update(Message::Keyboard(event));
    }

    fn answer(app: &mut App, message: dialog::Message) {
        let _ = app.update(Message::ConfirmDelete(message));
    }

    const NONE: Modifiers = Modifiers::empty();

    fn asked_about(app: &App) -> Vec<Location> {
        let mut locations = app
            .pending_delete
            .as_ref()
            .expect("the question is showing")
            .locations()
            .to_vec();
        locations.sort_by(|a, b| a.path.cmp(&b.path));
        locations
    }

    /// Asks about `/nonexistent/a` the shortest way.
    fn ask(app: &mut App) {
        let _ = app.start_delete(
            vec![Location::local("/nonexistent/a")],
            DeleteMode::Permanent,
        );
        assert!(app.pending_delete.is_some(), "the question is showing");
    }

    type Route = fn(&mut App);
    const SHIFT_DELETE: Route = |app| press(app, Named::Delete, Modifiers::SHIFT);
    const DELETE: Route = |app| press(app, Named::Delete, NONE);
    const MENU: Route = |app| {
        view_message(app, dirview::Message::Menu(menu::Message::Open));
        view_message(app, dirview::Message::Menu(menu::Message::DeleteRequested));
    };

    #[test]
    fn every_permanent_delete_asks_before_anything_starts() {
        let local = Location::local("/nonexistent");
        let routes: [(&str, Location, Route); 4] = [
            ("Shift+Delete, local", local, SHIFT_DELETE),
            ("Shift+Delete, no trash", remote("/srv"), SHIFT_DELETE),
            ("Delete, no trash", remote("/srv"), DELETE),
            ("menu, no trash", remote("/srv"), MENU),
        ];
        for (name, dir, route) in routes {
            let mut app = app();
            show_selected(&mut app, &dir, &["a", "b"]);
            route(&mut app);
            assert!(app.active_op.is_none(), "{name}: nothing may start");
            assert_eq!(asked_about(&app), [dir.join("a"), dir.join("b")], "{name}");
        }
    }

    #[test]
    fn moving_to_the_trash_does_not_ask() {
        for (name, route) in [("Delete", DELETE), ("menu", MENU)] {
            let mut app = app();
            show_selected(&mut app, &Location::local("/nonexistent"), &["a"]);
            route(&mut app);
            assert!(app.pending_delete.is_none(), "{name}");
            let request = app.active_op.as_ref().expect("the trash op started");
            assert_eq!(request.kind, ops::OpKind::Trash, "{name}");
        }
    }

    #[test]
    fn cancel_escape_and_a_stray_enter_all_start_nothing() {
        let refusals: [(&str, Route); 4] = [
            ("Cancel", |app| {
                answer(app, dialog::Message::CancelRequested)
            }),
            ("Escape", |app| press(app, Named::Escape, NONE)),
            ("Escape, Shift still down", |app| {
                press(app, Named::Escape, Modifiers::SHIFT)
            }),
            ("Enter", |app| press(app, Named::Enter, NONE)),
        ];
        for (name, refuse) in refusals {
            let mut app = app();
            show_selected(&mut app, &Location::local("/nonexistent"), &["a", "b"]);
            SHIFT_DELETE(&mut app);
            assert!(app.pending_delete.is_some(), "{name}: asked");
            refuse(&mut app);
            assert!(app.pending_delete.is_none(), "{name}: closed");
            assert!(app.active_op.is_none(), "{name}: nothing started");
            assert_eq!(selected(&app), ["a", "b"], "{name}: selection kept");
            assert_eq!(app.keyboard_target(), KeyboardTarget::FocusedView);
            // A late second click on the closed dialog finds no question.
            answer(&mut app, dialog::Message::DeleteRequested);
            assert!(app.active_op.is_none(), "{name}: a late click");
        }
    }

    #[test]
    fn the_items_are_fixed_when_the_question_appears() {
        let mut app = app();
        let dir = Location::local("/nonexistent");
        show_selected(&mut app, &dir, &["a", "b"]);
        SHIFT_DELETE(&mut app);
        // The view moves elsewhere behind the question (a D-Bus call can),
        // with other things selected there.
        show_selected(&mut app, &Location::local("/elsewhere"), &["x", "y", "z"]);
        let asked = asked_about(&app);
        assert_eq!(asked, [dir.join("a"), dir.join("b")]);
        answer(&mut app, dialog::Message::DeleteRequested);
        let request = app.active_op.as_ref().expect("the delete started");
        assert_eq!(request.kind, ops::OpKind::Delete);
        let mut sources = request.sources.clone();
        sources.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(sources, asked);
        assert!(app.pending_delete.is_none());
    }

    /// Trash or delete is settled when the question appears. These items
    /// could be trashed, and a trash request arrives meanwhile; the answer
    /// must still be the permanent delete that was asked about.
    #[test]
    fn a_request_behind_the_question_changes_neither_its_items_nor_its_kind() {
        for mode in [DeleteMode::ToTrash, DeleteMode::Permanent] {
            let mut app = app();
            ask(&mut app);
            let _ = app.start_delete(vec![Location::local("/nonexistent/other")], mode);
            assert!(
                app.active_op.is_none(),
                "{mode:?}: nothing starts behind it"
            );
            assert_eq!(asked_about(&app), [Location::local("/nonexistent/a")]);
            answer(&mut app, dialog::Message::DeleteRequested);
            let request = app.active_op.as_ref().expect("the delete started");
            assert_eq!(request.kind, ops::OpKind::Delete, "{mode:?}");
            assert_eq!(request.sources, [Location::local("/nonexistent/a")]);
        }
    }

    #[test]
    fn the_setting_turns_only_the_question_off() {
        let mut app = app_with("confirm-permanent-delete = false");
        show_selected(&mut app, &Location::local("/nonexistent"), &["a"]);
        SHIFT_DELETE(&mut app);
        assert!(app.pending_delete.is_none());
        let request = app.active_op.as_ref().expect("the delete started");
        assert_eq!(request.kind, ops::OpKind::Delete);

        let mut app = app_with("confirm-permanent-delete = false");
        show_selected(&mut app, &Location::local("/nonexistent"), &["a"]);
        DELETE(&mut app);
        let request = app.active_op.as_ref().expect("the trash op started");
        assert_eq!(request.kind, ops::OpKind::Trash);

        // The other confirmation's knob has no say here.
        let mut app = app_with("confirm-empty-trash = false");
        show_selected(&mut app, &Location::local("/nonexistent"), &["a"]);
        SHIFT_DELETE(&mut app);
        assert!(app.active_op.is_none());
        assert!(app.pending_delete.is_some());
    }

    #[test]
    fn a_delete_confirmed_while_something_else_runs_is_refused() {
        type Start = fn(&mut App) -> Task<Message>;
        let starts: [(&str, Start); 2] = [
            ("a paste", |app| {
                app.submit_paste_op(
                    ops::OpKind::Copy,
                    vec![Location::local("/nonexistent/other")],
                    Location::local("/nonexistent"),
                )
            }),
            ("a bulk rename", crate::app::test_support::other_work),
        ];
        for (name, start) in starts {
            let mut app = app();
            ask(&mut app);
            let _work = start(&mut app);
            let running = app.active_op.as_ref().map(|request| request.id);
            answer(&mut app, dialog::Message::DeleteRequested);
            assert_eq!(
                app.active_op.as_ref().map(|request| request.id),
                running,
                "{name}: left alone"
            );
            let notice = app.error_notice.notice().expect("a busy notice");
            assert_eq!(notice.operation(), Operation::Delete, "{name}");
            assert!(app.pending_delete.is_none(), "{name}: not asked again");
        }
    }

    #[test]
    fn a_delete_refused_after_the_question_never_hides_a_failure() {
        refusal_checks::assert_refusal_never_hides_a_failure(ask, |app| {
            answer(app, dialog::Message::DeleteRequested)
        });
    }

    #[test]
    fn no_shortcut_acts_behind_the_question() {
        let mut app = app();
        let dir = Location::local("/nonexistent/deep");
        show_selected(&mut app, &dir, &["a", "b"]);
        app.clipboard
            .set_copy(vec![Location::local("/nonexistent/c")]);
        app.undo_stack.push(undo::UndoEntry::New {
            created: Location::local("/nonexistent/made"),
        });
        SHIFT_DELETE(&mut app);
        let asked = asked_about(&app);

        press_char(&mut app, "z", Modifiers::CTRL);
        press_char(&mut app, "v", Modifiers::CTRL);
        press_char(&mut app, "x", Modifiers::CTRL);
        press_char(&mut app, "l", Modifiers::CTRL);
        press(&mut app, Named::Backspace, NONE);
        press(&mut app, Named::ArrowUp, Modifiers::ALT);
        press(&mut app, Named::F2, NONE);
        press(&mut app, Named::Home, NONE);
        press(&mut app, Named::Delete, NONE);
        press(&mut app, Named::Delete, Modifiers::SHIFT);

        assert!(app.active_op.is_none());
        assert_eq!(asked_about(&app), asked);
        assert!(!app.undo_stack.is_empty(), "nothing was undone");
        assert!(app.pending_bulk_rename.is_none());
        let view = app.focused_view().expect("a view");
        assert_eq!(*view.location(), dir);
        assert_eq!(view.path_edit(), None);
        assert_eq!(selected(&app), ["a", "b"]);
    }

    #[test]
    fn holding_the_key_down_asks_once_and_never_confirms() {
        // Enter as the shortcut is the worst case: the same key both opens
        // the question and presses its buttons.
        for (named, modifiers, config) in [
            (Named::Delete, Modifiers::SHIFT, ""),
            (
                Named::Enter,
                NONE,
                "[keys]\npermanent_delete = \"enter\"\ndescend = []",
            ),
        ] {
            let mut app = app_with(config);
            show_selected(&mut app, &Location::local("/nonexistent"), &["a"]);
            press(&mut app, named, modifiers);
            // Even with the focus already on the delete button.
            answer(&mut app, dialog::Message::FocusMoved);
            for _ in 0..20 {
                let held = key_event(keyboard::Key::Named(named), modifiers, true);
                let _ = app.update(Message::Keyboard(held));
            }
            assert!(app.active_op.is_none(), "{named:?}: nothing was confirmed");
            assert!(app.pending_delete.is_some(), "{named:?}: still asking");
        }
    }

    #[test]
    fn the_keyboard_can_confirm_deliberately() {
        let mut app = app();
        ask(&mut app);
        // What the drawn dialog reports.
        answer(&mut app, dialog::Message::Offered(true));
        press(&mut app, Named::Tab, NONE);
        assert!(app.active_op.is_none());
        press(&mut app, Named::Enter, NONE);
        let request = app.active_op.as_ref().expect("the delete started");
        assert_eq!(request.kind, ops::OpKind::Delete);
    }

    /// The Shift of Shift+Delete is let go while the question is up. If the
    /// view missed that, the next plain click would extend the selection,
    /// and the next Delete would take more than was clicked.
    #[test]
    fn letting_go_of_shift_behind_the_question_reaches_the_view() {
        let mut app = app();
        show_selected(&mut app, &Location::local("/nonexistent"), &["a", "b", "c"]);
        view_message(&mut app, dirview::Message::RowClicked(0));
        let shift = keyboard::Event::ModifiersChanged(Modifiers::SHIFT);
        let _ = app.update(Message::Keyboard(shift));
        SHIFT_DELETE(&mut app);
        let released = keyboard::Event::ModifiersChanged(NONE);
        let _ = app.update(Message::Keyboard(released));
        press(&mut app, Named::Escape, NONE);
        view_message(&mut app, dirview::Message::RowClicked(2));
        assert_eq!(selected(&app), ["c"]);
    }

    #[test]
    fn the_question_gets_the_keys_whatever_else_is_showing() {
        let escape = key_event(keyboard::Key::Named(Named::Escape), NONE, false);
        let mut app = app();
        ask(&mut app);
        // A notice, a conflict prompt and the Trash view at once.
        app.report_new(
            Operation::Open,
            vec![core::failure::Failure::new(
                "a",
                core::vfs::VfsError::Other {
                    message: "x".to_owned(),
                },
            )],
        );
        let (reply, _rx) = futures::channel::mpsc::channel(1);
        let _ = app.handle_op_event(ops::OpEvent::Conflict {
            conflict: ops::Conflict {
                source: Location::local("/nonexistent/s"),
                dest: Location::local("/nonexistent/d"),
            },
            reply,
        });
        app.trash_active = true;
        assert_eq!(app.keyboard_target(), KeyboardTarget::ConfirmDelete);
        assert_eq!(
            app.key_route(&escape),
            KeyRoute::ConfirmDelete(dialog::Message::CancelRequested)
        );
        let _ = app.update(Message::Keyboard(escape));
        assert!(app.pending_delete.is_none());
        assert!(app.error_notice.is_showing(), "the notice is untouched");
        assert_eq!(app.keyboard_target(), KeyboardTarget::Nobody);
    }

    /// Runs whatever op the app started, as its subscription would.
    async fn run_started_op(app: &mut App) {
        if let Some(request) = app.active_op.clone() {
            let mut events = ops::run(&request);
            while let Some(event) = events.next().await {
                let _ = app.handle_op_event(event);
            }
        }
    }

    /// The whole path on real files: nothing goes before the answer, Escape
    /// keeps everything, and confirming takes the named items and no others.
    #[tokio::test]
    async fn real_files_go_only_after_the_answer_and_only_the_named_ones() {
        let scratch = TestDir::new("confirm-delete");
        let path = |name: &str| -> PathBuf { Path::new(&scratch).join(name) };
        std::fs::write(path("keep.txt"), b"k").unwrap();
        std::fs::write(path("a.txt"), b"a").unwrap();
        std::fs::create_dir(path("tree")).unwrap();
        std::fs::write(path("tree/inner.txt"), b"i").unwrap();
        let dir = Location::local(&scratch);

        let mut app = app();
        show_selected(&mut app, &dir, &["a.txt", "tree"]);
        SHIFT_DELETE(&mut app);
        run_started_op(&mut app).await;
        assert!(path("a.txt").exists() && path("tree/inner.txt").exists());
        press(&mut app, Named::Escape, NONE);
        run_started_op(&mut app).await;
        assert!(path("a.txt").exists() && path("tree/inner.txt").exists());

        SHIFT_DELETE(&mut app);
        show_selected(&mut app, &dir, &["keep.txt"]);
        answer(&mut app, dialog::Message::DeleteRequested);
        run_started_op(&mut app).await;
        assert!(!path("a.txt").exists() && !path("tree").exists());
        assert!(path("keep.txt").exists());
        assert!(app.undo_stack.is_empty(), "a permanent delete has no undo");
        assert!(!app.error_notice.is_showing());
    }

    #[test]
    fn the_question_draws_over_the_window() {
        let mut app = app();
        ask(&mut app);
        let _ = app.view();
        let _ = ui::dialogs::confirm_delete::view(
            &app.theme,
            app.pending_delete.as_ref().expect("the question"),
        );
    }

    // --- the real window, clicked and typed into ---

    use iced::{Point, Rectangle, mouse};

    use crate::app::test_support::Screen;

    /// A folder without a trash, its rows selected, in a window.
    fn screen(names: &[&str]) -> Screen {
        let mut app = app();
        show_selected(&mut app, &remote("/srv"), names);
        Screen::new(app, 1100.0, 720.0)
    }

    const DELETE_BUTTON: &str = "Delete permanently";

    #[test]
    fn the_buttons_on_screen_do_what_they_say() {
        let mut screen = screen(&["a"]);
        assert_eq!(screen.find(DELETE_BUTTON), None);
        screen.press(Named::Delete, NONE);
        assert!(screen.find("Delete “a” permanently?").is_some(), "drawn");
        screen.click("Cancel");
        assert!(screen.app.pending_delete.is_none());
        assert!(screen.app.active_op.is_none(), "Cancel deletes nothing");

        screen.press(Named::Delete, NONE);
        // Off both buttons first, as `FreshPointer` asks: with a wide font
        // they are one under the other, and Cancel is right beside Delete.
        screen.move_to(Point::ORIGIN);
        screen.click(DELETE_BUTTON);
        assert!(screen.app.pending_delete.is_none());
        let request = screen.app.active_op.as_ref().expect("the delete started");
        assert_eq!(request.kind, ops::OpKind::Delete);
    }

    #[test]
    fn a_double_click_on_the_menus_delete_row_only_asks() {
        // Places to open the menu so that some put its Delete row under the
        // dialog's delete button. The count proves the test still has teeth
        // if the layout moves.
        let mut landed_on_delete = 0;
        for y in (165..=305).step_by(10) {
            let mut screen = screen(&["a", "b", "c", "d", "e", "f", "g", "h"]);
            screen.move_to(Point::new(560.0, y as f32));
            screen.click_here(mouse::Button::Right);
            let row = screen
                .find("Delete")
                .expect("the menu's Delete row")
                .center();
            screen.move_to(row);
            screen.click_here(mouse::Button::Left);
            assert!(screen.app.pending_delete.is_some(), "y {y}: asked");
            let button = screen.find(DELETE_BUTTON).expect("the button");
            if button.contains(row) {
                landed_on_delete += 1;
            }
            screen.click_here(mouse::Button::Left);
            screen.click_here(mouse::Button::Left);
            assert!(screen.app.active_op.is_none(), "y {y}: nothing deleted");
        }
        assert!(landed_on_delete > 0, "no position tested the case");
    }

    #[test]
    fn a_click_counts_once_the_pointer_has_been_off_the_button() {
        let mut screen = screen(&["a"]);
        screen.press(Named::Delete, NONE);
        let button = screen.find(DELETE_BUTTON).expect("the button").center();
        screen.press(Named::Escape, NONE);

        // The question appears under a pointer that is already there.
        screen.move_to(button);
        screen.press(Named::Delete, NONE);
        screen.click_here(mouse::Button::Left);
        // A shaky hand on the button is still the same click.
        screen.move_to(button + iced::Vector::new(2.0, 1.0));
        screen.click_here(mouse::Button::Left);
        assert!(screen.app.pending_delete.is_some(), "still asking");
        assert!(screen.app.active_op.is_none());

        screen.move_to(Point::new(5.0, 5.0));
        screen.move_to(button);
        screen.click_here(mouse::Button::Left);
        assert!(screen.app.active_op.is_some(), "a deliberate click");

        // The keyboard is never held back by where the pointer is.
        let mut screen = self::screen(&["a"]);
        screen.move_to(button);
        screen.press(Named::Delete, NONE);
        screen.press(Named::Tab, NONE);
        screen.press(Named::Enter, NONE);
        assert!(screen.app.active_op.is_some());
    }

    #[test]
    fn the_backdrop_lets_no_click_through() {
        let mut screen = screen(&["a", "b"]);
        let row = screen.find("b").expect("a row").center();
        screen.press(Named::Delete, NONE);
        screen.move_to(row);
        for button in [
            mouse::Button::Left,
            mouse::Button::Right,
            mouse::Button::Middle,
        ] {
            screen.click_here(button);
        }
        assert!(screen.app.pending_delete.is_some());
        assert_eq!(selected(&screen.app), ["a", "b"]);
        assert!(!screen.app.focused_view().expect("a view").menu_open());
    }

    #[test]
    fn asking_and_cancelling_leaves_the_list_where_it_was() {
        let names: Vec<String> = (0..80).map(|n| format!("file-{n:02}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut screen = screen(&names);
        screen.move_to(Point::new(600.0, 400.0));
        screen.event(iced::Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -600.0 },
        }));
        let before = screen.scroll_offsets();
        assert!(before.iter().any(|y| *y > 0.0), "scrolled: {before:?}");
        screen.press(Named::Delete, NONE);
        assert!(screen.app.pending_delete.is_some());
        assert_eq!(screen.scroll_offsets(), before, "while asking");
        screen.press(Named::Escape, NONE);
        assert_eq!(screen.scroll_offsets(), before, "after Cancel");
    }

    /// Opens the path editor, with the keyboard focus in it.
    fn edit_path(screen: &mut Screen) {
        let id = screen.app.focused;
        screen.update(directory_message((
            id,
            dirview::Message::Action(Action::EditPath),
        )));
        assert!(screen.focused_field().is_some(), "the editor has the focus");
    }

    #[test]
    fn an_open_path_editor_does_not_keep_the_keys() {
        let mut screen = screen(&["a"]);
        edit_path(&mut screen);
        // The header's menu can open over the editor.
        let id = screen.app.focused;
        for message in [menu::Message::Open, menu::Message::DeleteRequested] {
            screen.update(directory_message((id, dirview::Message::Menu(message))));
        }
        assert!(screen.app.pending_delete.is_some());
        assert_eq!(screen.focused_field(), None);
        screen.press(Named::Escape, NONE);
        assert!(screen.app.pending_delete.is_none(), "one Escape closes it");
    }

    /// New Folder on a slow server, then Shift+Delete: the reply would start
    /// renaming the new folder behind the question.
    #[test]
    fn no_rename_starts_behind_the_question() {
        let entry = |name: &str| core::fs::entry::FileEntry {
            name: name.into(),
            kind: core::fs::entry::EntryKind::File,
            size: 1,
            modified: None,
            is_symlink: false,
            mode: None,
        };
        let dir = remote("/srv");
        let created = dirview::Message::CreateResult(
            core::failure::Incident::mint(),
            dir.clone(),
            core::fs::create::NewKind::File,
            "made".into(),
            Ok(()),
        );
        let listed = dirview::Message::Listed(dir, Ok(vec![entry("a"), entry("made")]));
        // Both replies late, or only the second one.
        for create_first in [false, true] {
            let mut screen = screen(&["a"]);
            let id = screen.app.focused;
            let mut late = vec![created.clone(), listed.clone()];
            if create_first {
                screen.update(directory_message((id, late.remove(0))));
            }
            screen.press(Named::Delete, Modifiers::SHIFT);
            assert!(screen.app.pending_delete.is_some());
            for message in late {
                screen.update(directory_message((id, message)));
            }
            assert_eq!(screen.focused_field(), None);
            let view = screen.app.focused_view().expect("a view");
            assert!(view.rename_state().is_none());
            screen.press(Named::Escape, NONE);
            assert!(screen.app.pending_delete.is_none(), "one Escape closes it");
        }
    }

    #[test]
    fn the_keyboard_is_listened_to_while_asking() {
        use iced_test::futures::subscription::{Hasher, into_recipes};
        use std::hash::Hasher as _;

        // iced tells subscriptions apart by this hash, so an equal one means
        // the same stream mapped to the same message.
        fn hashes(subscription: iced::Subscription<Message>) -> Vec<u64> {
            into_recipes(subscription)
                .iter()
                .map(|recipe| {
                    let mut state = Hasher::default();
                    recipe.hash(&mut state);
                    state.finish()
                })
                .collect()
        }
        let keyboard = hashes(crate::app::escape::keyboard_subscription());
        let listens = |app: &App| hashes(app.subscription()).contains(&keyboard[0]);

        let mut app = app();
        ask(&mut app);
        assert!(listens(&app));
        // The check can tell: the Trash view does turn the keyboard off.
        app.pending_delete = None;
        app.trash_active = true;
        assert!(!listens(&app));
    }

    const BODY: &str = "This cannot be undone. A folder is deleted with everything in it.";

    /// Asks about `names` in a small window and checks that the buttons and
    /// the warning are drawn at the height they have in a roomy one, so no
    /// part of them is cut off. Returns the height left to the title.
    fn check_small_window(names: &[&str], change_theme: impl Fn(&mut App)) -> f32 {
        let ask_in = |names: &[&str], height: f32| {
            let mut app = app();
            change_theme(&mut app);
            show_selected(&mut app, &remote("/srv"), names);
            let mut screen = Screen::new(app, 500.0, height);
            screen.press(Named::Delete, NONE);
            screen
        };
        let mut roomy = ask_in(&["a"], 4000.0);
        let mut small = ask_in(names, 320.0);
        for text in ["Cancel", DELETE_BUTTON, BODY] {
            let whole = roomy.find(text).expect("a roomy window shows it");
            let bounds = small
                .find(text)
                .unwrap_or_else(|| panic!("{text:?} is out of view for {names:?}"));
            assert!(
                (bounds.height - whole.height).abs() < 0.1,
                "{text:?} is cut: {bounds:?}, whole {whole:?}"
            );
            assert!(bounds.y + bounds.height <= 320.0, "{text:?}: {bounds:?}");
        }
        let title = small.find_starting("Delete ").expect("the title");
        title.height
    }

    #[test]
    fn both_buttons_stay_on_screen_whatever_the_name() {
        // iced's line height is a multiple of the font size, not a property
        // of the font.
        let line = iced::widget::text::LineHeight::default()
            .to_absolute(app().theme.typography.size.dialog_title.into())
            .0;
        // The longest names a disk allows, wide and narrow, with and
        // without anywhere to break the line.
        for name in ["W".repeat(255), "設".repeat(85), "ab ".repeat(85)] {
            let title = check_small_window(&[&name], |_| {});
            assert!(title + 0.1 >= 2.0 * line, "the name can be read: {title}");
        }
    }

    /// Which fonts are installed decides how many lines the title takes, so
    /// this makes it far too tall for the window with any of them: the
    /// shortest wording takes over.
    #[test]
    fn a_title_too_tall_for_the_window_gives_way_to_the_rest() {
        let title = check_small_window(&["some name.txt"], |app| {
            app.theme.typography.size.dialog_title *= 4.0;
        });
        assert!(title > 0.0, "the name still shows");
    }

    /// The title and warning drawn in a window of `size`, each with whether
    /// it lies in a region that is clipped to whole lines.
    fn words_in(names: &[&str], size: (f32, f32)) -> (Vec<(String, Rectangle, bool)>, Screen) {
        let mut app = app();
        show_selected(&mut app, &remote("/srv"), names);
        let mut screen = Screen::new(app, size.0, size.1);
        screen.press(Named::Delete, NONE);
        let title = screen.find_starting("Delete “").expect("the title");
        let body = screen
            .find(BODY)
            .or_else(|| screen.find(SHORT_BODY))
            .expect("the warning");
        let clips = screen.clips();
        let words = [("title", title), ("body", body)]
            .map(|(what, bounds)| {
                (
                    what.to_owned(),
                    bounds,
                    clips.iter().any(|clip| {
                        (clip.y - bounds.y).abs() < 0.1 && (clip.height - bounds.height).abs() < 0.1
                    }),
                )
            })
            .into();
        (words, screen)
    }

    #[test]
    fn the_name_and_the_warning_show_in_any_window_and_stay_clipped() {
        let t = app().theme;
        let line = |size: f32| {
            iced::widget::text::LineHeight::default()
                .to_absolute(size.into())
                .0
        };
        let long = "a long file name ".repeat(15);
        let wide = "W".repeat(255);
        for name in ["a.txt", long.as_str(), wide.as_str()] {
            for size in [
                (500.0, 170.0),
                (360.0, 300.0),
                (500.0, 320.0),
                (1100.0, 720.0),
            ] {
                let (words, mut screen) = words_in(&[name], size);
                for (what, bounds, clipped) in &words {
                    assert!(clipped, "{what} is not clipped at {size:?}: {bounds:?}");
                }
                let (title, body) = (words[0].1, words[1].1);
                // Whole lines only, and at least one of each.
                let lines = [t.typography.size.dialog_title, t.typography.size.body]
                    .map(|size| title.height / line(size));
                assert!(
                    lines
                        .iter()
                        .any(|n| *n > 0.9 && (n - n.round()).abs() < 0.01),
                    "{size:?}: {title:?}"
                );
                assert!(
                    body.height + 0.1 >= line(t.typography.size.secondary),
                    "{size:?}: {body:?}"
                );
                assert!(title.y + title.height <= body.y, "{size:?}");
                for button in ["Cancel", DELETE_BUTTON] {
                    let bounds = screen.find(button).expect("a button");
                    assert!(body.y + body.height <= bounds.y, "{size:?}: {button}");
                    assert!(bounds.y + bounds.height <= size.1, "{size:?}: {button}");
                }
            }
        }
    }

    #[test]
    fn a_very_short_window_puts_the_name_on_one_line() {
        let name = format!("start-{}-end.txt", "x".repeat(200));
        let (words, mut screen) = words_in(&[&name], (500.0, 170.0));
        let title = screen.find_starting("Delete “start").expect("the name");
        assert_eq!(words[0].1, title);
        let size = screen.app.theme.typography.size.body;
        let one = iced::widget::text::LineHeight::default()
            .to_absolute(size.into())
            .0;
        assert!((title.height - one).abs() < 0.1, "{title:?}");
    }

    /// The delete button itself, worked out from where its label is.
    fn button_bounds(screen: &mut Screen) -> Rectangle {
        let label = screen.find(DELETE_BUTTON).expect("the button");
        let [vertical, side] = screen.app.theme.paddings.dialog_button;
        let glyph = screen.app.theme.sizes.icon_row + screen.app.theme.sizes.pill_gap;
        Rectangle {
            x: label.x - glyph - side,
            y: label.y - vertical,
            width: label.width + glyph + 2.0 * side,
            height: label.height + 2.0 * vertical,
        }
    }

    /// The double tap that opened the question, a hair off.
    #[test]
    fn a_tap_just_beside_the_button_does_not_arm_it() {
        let mut screen = screen(&["a"]);
        screen.press(Named::Delete, NONE);
        let button = button_bounds(&mut screen);
        screen.press(Named::Escape, NONE);

        let y = button.center_y();
        let x = button.center_x();
        let bottom = button.y + button.height;
        for (beside, on) in [
            (Point::new(button.x - 3.0, y), Point::new(button.x + 3.0, y)),
            (Point::new(x, button.y - 3.0), Point::new(x, button.y + 3.0)),
            (Point::new(x, bottom + 3.0), Point::new(x, bottom - 3.0)),
        ] {
            // The first tap is where the question appears from.
            screen.move_to(beside);
            screen.press(Named::Delete, NONE);
            screen.click_here(mouse::Button::Left);
            screen.move_to(on);
            screen.click_here(mouse::Button::Left);
            assert!(screen.app.active_op.is_none(), "{beside:?}");
            assert!(screen.app.pending_delete.is_some(), "{beside:?}: asking");
            screen.press(Named::Escape, NONE);
        }

        // From well away it is a deliberate click, right up to the edge.
        screen.press(Named::Delete, NONE);
        screen.move_to(Point::new(5.0, 5.0));
        screen.move_to(Point::new(button.x + 3.0, y));
        screen.click_here(mouse::Button::Left);
        assert!(screen.app.active_op.is_some(), "that is the button");
    }

    // --- every window size ---

    const SHORT_BODY: &str = "This cannot be undone.";

    /// How much room `content` takes, `width` wide, the way the dialog's
    /// text widgets lay it out.
    fn measure(
        content: &str,
        size: f32,
        font: iced::Font,
        wrapping: iced::widget::text::Wrapping,
        width: f32,
    ) -> iced::Size {
        use iced::advanced::text::{self, Paragraph as _};
        // The one-line title shapes in full; wrapped text does what the text
        // widget does by default.
        let (width, shaping) = match wrapping {
            iced::widget::text::Wrapping::None => (f32::INFINITY, text::Shaping::Advanced),
            _ => (width, text::Shaping::default()),
        };
        <iced::Renderer as text::Renderer>::Paragraph::with_text(text::Text {
            content,
            bounds: iced::Size::new(width, f32::INFINITY),
            size: size.into(),
            line_height: Default::default(),
            font,
            align_x: text::Alignment::Default,
            align_y: iced::alignment::Vertical::Top,
            shaping,
            wrapping,
        })
        .min_bounds()
    }

    /// The delete button is on screen only with the whole question: fails
    /// with what is missing otherwise. Returns whether it is offered.
    fn check_offered(screen: &mut Screen, size: (f32, f32), ending: &str) -> bool {
        use iced::widget::text::Wrapping;
        use saola_theme::convert;

        let Some(delete) = screen.find(DELETE_BUTTON) else {
            return false;
        };
        let t = screen.app.theme.clone();
        let at = format!("at {size:?}, name ending {ending:?}");
        let inside = |b: Rectangle| {
            b.x >= 0.0 && b.y >= 0.0 && b.x + b.width <= size.0 && b.y + b.height <= size.1
        };
        let cancel = screen
            .find("Cancel")
            .unwrap_or_else(|| panic!("Cancel {at}"));
        for (label, bounds) in [(DELETE_BUTTON, delete), ("Cancel", cancel)] {
            let whole = measure(
                label,
                t.typography.size.body,
                convert::ui_font(&t),
                Wrapping::None,
                size.0,
            );
            assert!(inside(bounds), "{label} {at}: {bounds:?}");
            assert!(
                bounds.width + 0.5 >= whole.width && bounds.height + 0.5 >= whole.height,
                "{label} is squeezed {at}: {bounds:?}, whole {whole:?}"
            );
        }
        // Side by side, or one under the other where the font is too wide.
        assert!(
            cancel.x + cancel.width < delete.x || cancel.y + cancel.height < delete.y,
            "{at}"
        );

        let find =
            |screen: &mut Screen, text: &str| screen.find(text).map(|b| (text.to_owned(), b));
        let (body, bounds) = find(screen, BODY)
            .or_else(|| find(screen, SHORT_BODY))
            .unwrap_or_else(|| panic!("no warning {at}"));
        let whole = measure(
            &body,
            t.typography.size.secondary,
            convert::ui_font_regular(&t),
            Wrapping::WordOrGlyph,
            bounds.width,
        );
        assert!(inside(bounds), "warning {at}: {bounds:?}");
        assert!(
            (bounds.height - whole.height).abs() < 0.5,
            "the warning is cut {at}: {bounds:?}, whole {whole:?}"
        );
        assert!(bounds.y + bounds.height <= delete.y, "{at}");

        let (title, shown) = screen
            .first_text("Delete “")
            .or_else(|| screen.first_text("Delete 3"))
            .unwrap_or_else(|| panic!("no title {at}"));
        let visible = screen
            .find(&shown)
            .unwrap_or_else(|| panic!("title hidden {at}"));
        assert!(
            inside(visible) && (visible.height - title.height).abs() < 0.1,
            "title {at}: {visible:?} of {title:?}"
        );
        assert!(
            shown.ends_with(&format!("{ending} permanently?")),
            "{at}: {shown:?}"
        );
        // It is drawn either wrapped in the large size or as one line in the
        // small one, and must be whole that way.
        let font = convert::display_font(&t);
        let wrapped = measure(
            &shown,
            t.typography.size.dialog_title,
            font,
            Wrapping::WordOrGlyph,
            title.width,
        );
        let line = measure(
            &shown,
            t.typography.size.body,
            font,
            Wrapping::None,
            title.width,
        );
        let whole = [wrapped, line].into_iter().any(|natural| {
            (natural.height - title.height).abs() < 0.5 && natural.width <= title.width + 0.5
        });
        assert!(
            whole,
            "the title is cut {at}: {shown:?} in {title:?}, wrapped {wrapped:?}, one line {line:?}"
        );
        assert!(title.y + title.height <= bounds.y, "{at}");
        true
    }

    /// Asks about `names` once and resizes the window through `sizes`: at
    /// each one the question is whole or there is no delete button, and the
    /// keyboard can reach the button exactly when it is there.
    fn sweep(names: &[&str], ending: &str, sizes: impl Iterator<Item = (u16, u16)>) {
        let mut app = app();
        show_selected(&mut app, &remote("/srv"), names);
        let mut screen = Screen::new(app, 1100.0, 720.0);
        screen.press(Named::Delete, NONE);
        for (width, height) in sizes {
            // With the widest fallback font the buttons go one under the
            // other, which takes a little more height.
            let needed = width >= 360 && height >= 170;
            let size = (f32::from(width), f32::from(height));
            screen.resize(size.0, size.1);
            let offered = check_offered(&mut screen, size, ending);
            screen.press(Named::Tab, NONE);
            let focus = screen.app.pending_delete.as_ref().expect("asking").focus();
            assert_eq!(
                focus == dialog::Focus::Delete,
                offered,
                "{size:?} {names:?}"
            );
            if offered {
                screen.press(Named::Tab, NONE);
            }
            assert!(offered || !needed, "not offered at {size:?} {names:?}");
        }
    }

    /// Every height from 40 to 400, at a few widths, then every second width
    /// at a short and a tall height. One test per name, so that they run side
    /// by side.
    fn sweep_every_size(names: &[&str], ending: &str) {
        let heights = [200, 360, 500]
            .into_iter()
            .flat_map(|width| (40..=400).map(move |height| (width, height)));
        let widths = [150, 400]
            .into_iter()
            .flat_map(|height| (150..=600).step_by(5).map(move |width| (width, height)));
        sweep(names, ending, heights.chain(widths));
    }

    #[test]
    fn a_short_name_is_whole_or_cannot_be_deleted_at_any_size() {
        sweep_every_size(&["a.txt"], "a.txt”");
    }

    #[test]
    fn very_wide_letters_are_whole_or_cannot_be_deleted_at_any_size() {
        sweep_every_size(&["\u{FDFD}\u{FDFD}\u{FDFD}\u{FDFD}.exe"], ".exe”");
    }

    #[test]
    fn a_double_extension_is_whole_or_cannot_be_deleted_at_any_size() {
        let name = format!("{}.pdf.exe", "W".repeat(24));
        sweep_every_size(&[&name], ".pdf.exe”");
    }

    #[test]
    fn the_longest_name_is_whole_or_cannot_be_deleted_at_any_size() {
        let name = format!("{}.exe", "W".repeat(251));
        sweep_every_size(&[&name], ".exe”");
    }

    #[test]
    fn an_ordinary_long_name_is_whole_or_cannot_be_deleted_at_any_size() {
        sweep_every_size(&["WHATSAPP_BACKUP_MARCH_2026.PDF"], ".PDF”");
    }

    /// A line that holds both directions of writing can be laid out wider
    /// than its box. Which lengths do that depends on the font, so this
    /// takes names of one to seven words, at the widths the card can have.
    fn sweep_mixed_directions(words: &str) {
        let words: Vec<&str> = words.split(' ').collect();
        for count in 1..=words.len() {
            for ending in [".docx", ".pdf", ".pdf.exe", ".jpg"] {
                let name = format!("{} 2026{ending}", words[..count].join(" "));
                let sizes = [(1100, 720), (500, 320), (360, 400), (240, 400)];
                sweep(&[&name], &format!("{ending}”"), sizes.into_iter());
            }
        }
    }

    #[test]
    fn a_hebrew_name_is_whole_or_cannot_be_deleted() {
        sweep_mixed_directions("משפחה שלום עולם דוח שנתי סיכום הנהלה");
    }

    #[test]
    fn an_arabic_name_is_whole_or_cannot_be_deleted() {
        sweep_mixed_directions("تقرير المبيعات السنوي فاتورة العملاء الشهرية النهائية");
    }

    #[test]
    fn a_persian_name_is_whole_or_cannot_be_deleted() {
        sweep_mixed_directions("گزارش فروش سالانه شرکت خانواده پرونده نهایی");
    }

    /// One letter wider than a narrow card.
    #[test]
    fn one_very_wide_letter_is_whole_or_cannot_be_deleted() {
        let sizes = (220..=280)
            .step_by(5)
            .flat_map(|width| [(width, 400), (width, 500)]);
        sweep(&["\u{FDFD}"], "\u{FDFD}”", sizes);
    }

    #[test]
    fn a_count_is_whole_or_cannot_be_deleted_at_any_size() {
        sweep_every_size(&["a", "b", "c"], "3 items");
    }

    #[test]
    fn in_a_window_too_small_for_the_question_enter_only_cancels() {
        // Too small from the start, and shrunk under a focused delete button.
        for shrink in [false, true] {
            let mut app = app();
            show_selected(&mut app, &remote("/srv"), &["a.txt"]);
            let height = if shrink { 720.0 } else { 100.0 };
            let mut screen = Screen::new(app, 500.0, height);
            screen.press(Named::Delete, NONE);
            screen.press(Named::Tab, NONE);
            screen.resize(500.0, 100.0);
            assert_eq!(screen.find(DELETE_BUTTON), None);
            screen.press(Named::Enter, NONE);
            assert!(screen.app.pending_delete.is_none(), "{shrink}: closed");
            assert!(screen.app.active_op.is_none(), "{shrink}: nothing deleted");
        }
    }

    #[test]
    fn a_window_too_small_for_the_question_says_so_and_can_cancel() {
        let mut app = app();
        show_selected(&mut app, &remote("/srv"), &["a.txt"]);
        let mut screen = Screen::new(app, 500.0, 720.0);
        screen.press(Named::Delete, NONE);
        let why = "The window is too small to ask this.";
        assert_eq!(screen.find(why), None);
        screen.resize(200.0, 400.0);
        assert!(screen.find(why).is_some());
        assert_eq!(screen.find(DELETE_BUTTON), None);
        screen.click("Cancel");
        assert!(screen.app.pending_delete.is_none());
        assert!(screen.app.active_op.is_none());
    }

    #[test]
    fn the_pointer_is_a_hand_over_the_buttons() {
        let mut screen = screen(&["a"]);
        screen.press(Named::Delete, NONE);
        for label in ["Cancel", DELETE_BUTTON] {
            let button = screen.find(label).expect("a button").center();
            screen.move_to(button);
            assert_eq!(screen.pointer(), mouse::Interaction::Pointer, "{label}");
        }
    }

    /// Marks piled under a letter reach far below its line. Nothing under the
    /// title may change with them. (With no fonts installed there is no text
    /// to compare, and `WholeLines`'s own test holds the clip.)
    #[test]
    fn marks_under_a_letter_are_not_drawn_over_the_warning() {
        for height in [170_u16, 400] {
            let below_title = |name: &str| {
                let mut app = app();
                show_selected(&mut app, &remote("/srv"), &[name]);
                let mut screen = Screen::new(app, 500.0, f32::from(height));
                screen.press(Named::Delete, NONE);
                let (title, _) = screen.first_text("Delete “").expect("the title");
                let from = (title.y + title.height).ceil() as usize;
                let pixels = screen.screenshot();
                (from, pixels[from * 500 * 4..].to_vec())
            };
            let plain = below_title("a.txt");
            let piled = below_title(&format!("a{}.txt", "\u{316}".repeat(120)));
            assert_eq!(plain.0, piled.0, "{height}: the same layout");
            assert!(plain.1 == piled.1, "{height}: something was drawn below");
        }
    }
}
