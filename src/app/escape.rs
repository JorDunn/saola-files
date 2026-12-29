//! One Escape closes one thing: a rename field, the path editor or a dialog.
//!
//! A focused iced `text_input` takes Escape for itself: it drops its focus
//! and marks the key as used, so `iced::keyboard::listen` never passes it
//! on. The field stayed open and typed keys went nowhere until a second
//! press. So the app listens for a bare Escape whether a widget used it or
//! not, and `App::key_route` decides what it closes.

use iced::{Event, Subscription, Task, event, keyboard, window};

use skidbladnir::ui::dialogs::{bulk_rename, connect, properties};

use super::{App, Message, failures};

/// The dialogs that Escape cancels, as their Cancel or Close button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dialog {
    BulkRename,
    Connect,
    Properties,
}

/// `keyboard::listen`, plus the Escape a widget has used.
pub(super) fn keyboard_subscription() -> Subscription<Message> {
    event::listen_with(heard)
}

/// What the app is told of one event a widget saw. A plain function because
/// `listen_with` takes no closure, and so that the test window can call it.
pub(super) fn heard(event: Event, status: event::Status, _: window::Id) -> Option<Message> {
    match event {
        Event::Keyboard(key)
            if status == event::Status::Ignored || failures::is_bare_escape(&key) =>
        {
            Some(Message::Keyboard(key))
        }
        _ => None,
    }
}

/// True for the presses a held key repeats.
pub(super) fn is_repeat(event: &keyboard::Event) -> bool {
    matches!(event, keyboard::Event::KeyPressed { repeat: true, .. })
}

impl App {
    pub(super) fn close_dialog(&mut self, dialog: Dialog) -> Task<Message> {
        match dialog {
            Dialog::BulkRename => {
                self.handle_bulk_rename_message(bulk_rename::Message::CancelRequested)
            }
            Dialog::Connect => self.handle_connect_message(connect::Message::CancelRequested),
            Dialog::Properties => {
                self.update(Message::Properties(properties::Message::CloseRequested))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use iced::keyboard::{Modifiers, key::Named};
    use skidbladnir::core::failure::{Failure, Incident, Operation};
    use skidbladnir::core::fs::create::NewKind;
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::core::vfs::{Location, VfsError};
    use skidbladnir::keymap::Action;
    use skidbladnir::ui::dirview::{self, menu};
    use skidbladnir::{cli, config, core, ui};

    use super::*;
    use crate::app::directory_message;
    use crate::app::test_support::{Screen, other_work};

    /// A window on a folder that is never read, with `a.txt` and `b.txt`.
    fn window(view: &str) -> Screen {
        let contents = format!("view = \"{view}\"");
        let mut app = App::new(
            config::Config::parse(&contents).expect("valid TOML"),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0;
        let entries = ["a.txt", "b.txt"].map(|name| FileEntry {
            name: name.into(),
            kind: EntryKind::File,
            size: 1,
            modified: None,
            is_symlink: false,
            mode: None,
        });
        let id = app.focused;
        let _ = app.update(directory_message((
            id,
            dirview::Message::TargetResolved(
                Location::local("/nonexistent/srv"),
                None,
                Ok(entries.into()),
            ),
        )));
        Screen::new(app, 1100.0, 720.0)
    }

    fn in_view(screen: &mut Screen, message: dirview::Message) {
        let id = screen.app.focused;
        screen.update(directory_message((id, message)));
        screen.event(Event::Window(window::Event::Focused));
    }

    fn key(screen: &mut Screen, key: keyboard::Key, text: Option<&str>, repeat: bool) {
        screen.event(Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
            text: text.map(Into::into),
            repeat,
        }));
    }

    fn type_key(screen: &mut Screen, c: &str) {
        key(screen, keyboard::Key::Character(c.into()), Some(c), false);
    }

    fn escape(screen: &mut Screen) {
        screen.press(Named::Escape, Modifiers::empty());
    }

    fn view(screen: &Screen) -> &dirview::DirectoryView {
        screen.app.focused_view().expect("a view")
    }

    fn name_in_field(screen: &Screen) -> Option<String> {
        view(screen)
            .rename_state()
            .map(|state| state.buffer.clone())
    }

    /// What is in the rename field or the path editor.
    fn field_text(screen: &Screen) -> Option<String> {
        let path = view(screen).path_edit().map(str::to_owned);
        name_in_field(screen).or(path)
    }

    /// Selects `a.txt` and opens its rename field.
    fn start_rename(screen: &mut Screen) {
        type_key(screen, "a");
        in_view(screen, dirview::Message::Action(Action::Rename));
        assert!(screen.focused_field().is_some(), "the field has the focus");
    }

    /// No field is left, and a typed letter selects in the list.
    fn assert_keys_reach_the_list(screen: &mut Screen) {
        assert!(!view(screen).owns_escape());
        assert_eq!(screen.focused_field(), None);
        type_key(screen, "b");
        let selected = view(screen).selected_entries();
        let names: Vec<_> = selected
            .iter()
            .map(|entry| entry.name.as_os_str())
            .collect();
        assert_eq!(names, ["b.txt"]);
    }

    #[test]
    fn one_escape_closes_the_rename_field() {
        for layout in ["list", "grid"] {
            let mut screen = window(layout);
            start_rename(&mut screen);
            escape(&mut screen);
            assert_eq!(name_in_field(&screen), None, "{layout}");
            assert_keys_reach_the_list(&mut screen);
        }
    }

    #[test]
    fn typing_goes_on_after_a_taken_name_and_one_escape_closes_the_field() {
        for layout in ["list", "grid"] {
            let mut screen = window(layout);
            start_rename(&mut screen);
            type_key(&mut screen, "n");
            screen.press(Named::Enter, Modifiers::empty());
            let taken = VfsError::AlreadyExists {
                location: "/nonexistent/srv/n".to_owned(),
            };
            let field = view(&screen).rename_state().expect("the field is open");
            let sent = field.sent.clone().expect("a rename was sent");
            in_view(
                &mut screen,
                dirview::Message::RenameResult(sent, Err(taken)),
            );
            type_key(&mut screen, "2");
            assert_eq!(name_in_field(&screen).as_deref(), Some("n2"), "{layout}");
            escape(&mut screen);
            assert_eq!(name_in_field(&screen), None, "{layout}");
            assert_keys_reach_the_list(&mut screen);
        }
    }

    #[test]
    fn enter_twice_in_the_field_of_a_new_item_reports_nothing() {
        for kind in [NewKind::Folder, NewKind::File] {
            let mut screen = window("list");
            let location = view(&screen).location().clone();
            in_view(
                &mut screen,
                dirview::Message::CreateResult(
                    Incident::mint(),
                    location.clone(),
                    kind,
                    "new".into(),
                    Ok(()),
                ),
            );
            let entries = vec![FileEntry {
                name: "new".into(),
                kind: EntryKind::File,
                size: 0,
                modified: None,
                is_symlink: false,
                mode: None,
            }];
            in_view(&mut screen, dirview::Message::Listed(location, Ok(entries)));
            assert!(screen.focused_field().is_some(), "{kind:?}");
            type_key(&mut screen, "n");
            screen.press(Named::Enter, Modifiers::empty());
            screen.press(Named::Enter, Modifiers::empty());
            assert!(!screen.app.error_notice.is_showing(), "{kind:?}");
            assert_eq!(name_in_field(&screen).as_deref(), Some("n"), "{kind:?}");
        }
    }

    #[test]
    fn typing_goes_on_after_a_rename_refused_for_other_work() {
        let mut screen = window("list");
        start_rename(&mut screen);
        type_key(&mut screen, "n");
        let _running = other_work(&mut screen.app);
        screen.press(Named::Enter, Modifiers::empty());
        assert!(screen.app.error_notice.is_showing(), "refused in words");
        type_key(&mut screen, "2");
        assert_eq!(name_in_field(&screen).as_deref(), Some("n2"));
        // The field first, then the notice.
        escape(&mut screen);
        assert_eq!(name_in_field(&screen), None);
        assert!(screen.app.error_notice.is_showing());
        escape(&mut screen);
        assert!(!screen.app.error_notice.is_showing());
    }

    #[test]
    fn a_sent_rename_takes_no_text_and_says_why_nothing_opens() {
        const WORDS: &str = "Nothing opens while a rename is running";
        for layout in ["list", "grid"] {
            let mut screen = window(layout);
            start_rename(&mut screen);
            type_key(&mut screen, "n");
            screen.press(Named::Enter, Modifiers::empty());
            assert!(screen.find(WORDS).is_none(), "{layout}: once is not twice");
            // The answer never comes here.
            type_key(&mut screen, "2");
            assert_eq!(name_in_field(&screen).as_deref(), Some("n"), "{layout}");
            assert!(screen.find(WORDS).is_some(), "{layout}");
            screen.press(Named::Enter, Modifiers::empty());
            assert!(!screen.app.error_notice.is_showing(), "{layout}");
            escape(&mut screen);
            assert_eq!(name_in_field(&screen), None, "{layout}");
            assert!(screen.find(WORDS).is_none(), "{layout}");
            assert_keys_reach_the_list(&mut screen);
        }
    }

    #[test]
    fn one_escape_closes_the_path_editor() {
        let mut screen = window("list");
        in_view(&mut screen, dirview::Message::Action(Action::EditPath));
        assert!(screen.focused_field().is_some());
        escape(&mut screen);
        assert_eq!(view(&screen).path_edit(), None);
        assert_keys_reach_the_list(&mut screen);
    }

    #[test]
    fn a_rename_and_the_path_editor_are_never_both_open() {
        let mut screen = window("list");
        start_rename(&mut screen);
        in_view(&mut screen, dirview::Message::Action(Action::EditPath));
        assert_eq!(name_in_field(&screen), None);
        in_view(&mut screen, dirview::Message::Action(Action::Rename));
        assert_eq!(view(&screen).path_edit(), None);
    }

    #[test]
    fn holding_escape_closes_one_thing_only() {
        let mut screen = window("list");
        let failure = Failure::new(
            "x",
            VfsError::Other {
                message: "no".into(),
            },
        );
        screen.app.report_new(Operation::Open, vec![failure]);
        screen.event(Event::Window(window::Event::Focused));
        start_rename(&mut screen);
        escape(&mut screen);
        key(&mut screen, keyboard::Key::Named(Named::Escape), None, true);
        assert_eq!(name_in_field(&screen), None);
        assert!(screen.app.error_notice.is_showing());
    }

    #[test]
    fn holding_escape_on_a_dialog_leaves_the_field_under_it() {
        let mut screen = window("list");
        start_rename(&mut screen);
        let task = screen.app.open_connect_dialog(None, false);
        screen.run(task);
        escape(&mut screen);
        key(&mut screen, keyboard::Key::Named(Named::Escape), None, true);
        assert!(screen.app.pending_connect.is_none());
        assert_eq!(name_in_field(&screen).as_deref(), Some("a.txt"));
    }

    #[test]
    fn holding_escape_on_the_delete_question_leaves_the_field_under_it() {
        let mut screen = window("list");
        start_rename(&mut screen);
        let task = screen
            .app
            .ask_to_delete(vec![Location::local("/nonexistent/srv/b.txt")]);
        screen.run(task);
        escape(&mut screen);
        key(&mut screen, keyboard::Key::Named(Named::Escape), None, true);
        assert!(screen.app.pending_delete.is_none());
        assert_eq!(name_in_field(&screen).as_deref(), Some("a.txt"));
    }

    #[test]
    fn escape_on_the_header_menu_gives_the_field_its_focus_back() {
        for edit in [Action::Rename, Action::EditPath] {
            let mut screen = window("list");
            type_key(&mut screen, "a");
            in_view(&mut screen, dirview::Message::Action(edit));
            let field = screen.focused_field();
            type_key(&mut screen, "n");
            let typed = field_text(&screen);
            // A press beside the field, on the menu's button say, takes its
            // focus.
            screen.run(iced::widget::operation::focus(iced::widget::Id::new(
                "menu",
            )));
            assert_eq!(screen.focused_field(), None);
            in_view(&mut screen, dirview::Message::Menu(menu::Message::Open));
            escape(&mut screen);
            assert_eq!(screen.focused_field(), field, "{edit:?}");
            type_key(&mut screen, "2");
            let after = typed.map(|typed| format!("{typed}2"));
            assert_eq!(field_text(&screen), after, "{edit:?}");
            escape(&mut screen);
            assert!(!view(&screen).owns_escape(), "{edit:?}");
        }
    }

    #[test]
    fn a_click_beside_the_menu_gives_the_field_its_focus_back() {
        use iced::mouse::Button;

        let open = [menu::Message::Open, menu::Message::OpenWithRequested];
        for edit in [Action::Rename, Action::EditPath] {
            for button in [Button::Left, Button::Right] {
                for popover in open.clone() {
                    let case = format!("{edit:?}, {button:?}, {popover:?}");
                    let mut screen = window("list");
                    type_key(&mut screen, "a");
                    in_view(&mut screen, dirview::Message::Action(edit));
                    let field = screen.focused_field();
                    type_key(&mut screen, "n");
                    let typed = field_text(&screen);
                    screen.run(iced::widget::operation::focus(iced::widget::Id::new(
                        "menu",
                    )));
                    in_view(&mut screen, dirview::Message::Menu(menu::Message::Open));
                    in_view(&mut screen, dirview::Message::Menu(popover));
                    // Far from the popover, which hangs under the header's
                    // right end.
                    screen.move_to(iced::Point::new(400.0, 600.0));
                    screen.click_here(button);
                    assert!(!view(&screen).menu_open(), "{case}");
                    assert!(!view(&screen).open_with_open(), "{case}");
                    assert_eq!(screen.focused_field(), field, "{case}");
                    type_key(&mut screen, "2");
                    let after = typed.map(|typed| format!("{typed}2"));
                    assert_eq!(field_text(&screen), after, "{case}");
                }
            }
        }
    }

    #[test]
    fn a_menu_that_closes_by_itself_gives_the_field_its_focus_back() {
        for edit in [Action::Rename, Action::EditPath] {
            let mut screen = window("list");
            type_key(&mut screen, "a");
            in_view(&mut screen, dirview::Message::Action(edit));
            let field = screen.focused_field();
            screen.run(iced::widget::operation::focus(iced::widget::Id::new(
                "menu",
            )));
            in_view(&mut screen, dirview::Message::Menu(menu::Message::Open));
            assert_eq!(screen.focused_field(), None);
            // Another selection than the menu was opened for.
            in_view(&mut screen, dirview::Message::Action(Action::SelectAll));
            assert!(!view(&screen).menu_open(), "{edit:?}");
            assert!(field.is_some());
            assert_eq!(screen.focused_field(), field, "{edit:?}");
        }
    }

    #[test]
    fn one_escape_closes_the_bulk_rename_dialog() {
        let mut screen = window("list");
        screen.update(Message::Explorer(ui::explorer::Message::Directory(
            screen.app.focused,
            dirview::Message::Action(Action::SelectAll),
        )));
        let request = dirview::BulkRenameRequest {
            dir: Location::local("/nonexistent/srv"),
            selected: vec!["a.txt".into(), "b.txt".into()],
            others: Vec::new(),
        };
        let task = screen.app.open_bulk_rename(request);
        screen.run(task);
        screen.event(Event::Window(window::Event::Focused));
        assert!(screen.focused_field().is_some());
        escape(&mut screen);
        assert!(screen.app.pending_bulk_rename.is_none());
        assert_keys_reach_the_list(&mut screen);
    }

    #[test]
    fn one_escape_closes_the_connect_dialog() {
        let mut screen = window("list");
        let task = screen.app.open_connect_dialog(None, false);
        screen.run(task);
        screen.event(Event::Window(window::Event::Focused));
        screen.focus_first_field();
        type_key(&mut screen, "s");
        let pending = screen.app.pending_connect.as_ref().expect("open");
        assert_eq!(pending.connect.uri, "s", "the field has the focus");
        escape(&mut screen);
        assert!(screen.app.pending_connect.is_none());
        assert_keys_reach_the_list(&mut screen);
    }

    #[test]
    fn a_dialog_over_a_rename_field_takes_the_escape_and_only_closes_itself() {
        let mut screen = window("list");
        start_rename(&mut screen);
        let task = screen.app.open_connect_dialog(None, false);
        screen.run(task);
        escape(&mut screen);
        assert!(screen.app.pending_connect.is_none());
        assert_eq!(name_in_field(&screen).as_deref(), Some("a.txt"));
        escape(&mut screen);
        assert_eq!(name_in_field(&screen), None);
    }

    #[test]
    fn the_delete_question_over_a_rename_field_takes_the_escape() {
        let mut screen = window("list");
        start_rename(&mut screen);
        let task = screen
            .app
            .ask_to_delete(vec![Location::local("/nonexistent/srv/b.txt")]);
        screen.run(task);
        escape(&mut screen);
        assert!(screen.app.pending_delete.is_none());
        assert!(name_in_field(&screen).is_some());
    }
}
