//! An open rename field or path editor keeps the keyboard when something
//! beside it is clicked: Undo, a notice, a menu row.

use iced::keyboard::{Modifiers, key::Named};
use iced::mouse::Button;
use iced::{Event, Point, window};

use skidbladnir::core::failure::{Failure, Operation};
use skidbladnir::core::fs::create::NewKind;
use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
use skidbladnir::core::fs::undo;
use skidbladnir::core::vfs::{Location, VfsError};
use skidbladnir::ui::dirview;
use skidbladnir::{cli, config, core, tr, ui};

use super::test_support::Screen;
use super::toolbar_tests::open_menu;
use super::{App, Message, directory_message};
use skidbladnir::keymap::Action;

const FOLDER: &str = "/nonexistent/srv";

fn entry(name: &str, kind: EntryKind) -> FileEntry {
    FileEntry {
        name: name.into(),
        kind,
        size: 1,
        modified: None,
        is_symlink: false,
        mode: None,
    }
}

fn listing() -> Vec<FileEntry> {
    vec![
        entry("a.txt", EntryKind::File),
        entry("b.txt", EntryKind::File),
    ]
}

/// A window on a folder that is never read, with `a.txt` and `b.txt`, and an
/// Undo to click that fails, so that nothing changes what is listed.
fn window_with_undo(view: &str) -> Screen {
    let contents = format!("view = \"{view}\"");
    let mut app = App::new(
        config::Config::parse(&contents).expect("valid TOML"),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0;
    let id = app.focused;
    let _ = app.update(directory_message((
        id,
        dirview::Message::TargetResolved(Location::local(FOLDER), None, Ok(listing())),
    )));
    let _ = app.push_undo(undo::UndoEntry::Rename {
        from: Location::local(FOLDER).join("old"),
        to: Location::local(FOLDER).join("new"),
    });
    Screen::new(app, 1100.0, 720.0)
}

fn in_view(screen: &mut Screen, message: dirview::Message) {
    let id = screen.app.focused;
    screen.update(directory_message((id, message)));
    screen.event(Event::Window(window::Event::Focused));
}

fn view(screen: &Screen) -> &dirview::DirectoryView {
    screen.app.focused_view().expect("a view")
}

/// What is in the rename field or the path editor.
fn field_text(screen: &Screen) -> Option<String> {
    let path = view(screen).path_edit().map(str::to_owned);
    view(screen)
        .rename_state()
        .map(|state| state.buffer.clone())
        .or(path)
}

/// The three fields the issue names.
#[derive(Debug, Clone, Copy)]
enum Field {
    Rename,
    RenameOther,
    Path,
}

fn open(screen: &mut Screen, field: Field) {
    let (row, action) = match field {
        Field::Rename => (0, Action::Rename),
        Field::RenameOther => (1, Action::Rename),
        Field::Path => (0, Action::EditPath),
    };
    in_view(screen, dirview::Message::RowClicked(row));
    in_view(screen, dirview::Message::Action(action));
    assert!(screen.focused_field().is_some(), "{field:?} has the focus");
}

fn hold(screen: &mut Screen, modifiers: Modifiers) {
    screen.event(Event::Keyboard(iced::keyboard::Event::ModifiersChanged(
        modifiers,
    )));
}

fn click_undo(screen: &mut Screen) {
    screen.click(&tr!("undo-button"));
}

#[test]
fn typing_goes_on_after_undo_is_clicked() {
    for layout in ["list", "grid"] {
        for field in [Field::Rename, Field::RenameOther, Field::Path] {
            let when = format!("{layout}, {field:?}");
            let mut screen = window_with_undo(layout);
            open(&mut screen, field);
            screen.type_text("nm");
            let id = screen.focused_field();
            click_undo(&mut screen);
            assert_eq!(screen.focused_field(), id, "{when}");
            let typed = field_text(&screen).expect("the field stays open");
            screen.type_text("2");
            assert_eq!(field_text(&screen), Some(format!("{typed}2")), "{when}");
        }
    }
}

#[test]
fn the_cursor_stays_where_it_was() {
    for field in [Field::Rename, Field::Path] {
        let mut screen = window_with_undo("list");
        open(&mut screen, field);
        screen.type_text("nm");
        screen.press(Named::ArrowLeft, Modifiers::empty());
        let typed = field_text(&screen).expect("open");
        click_undo(&mut screen);
        screen.type_text("x");
        let expected = format!("{}xm", typed.strip_suffix('m').expect("typed"));
        assert_eq!(field_text(&screen), Some(expected), "{field:?}");
    }
}

#[test]
fn the_selection_stays_as_it_was() {
    for field in [Field::Rename, Field::Path] {
        let mut screen = window_with_undo("list");
        open(&mut screen, field);
        screen.type_text("abc");
        hold(&mut screen, Modifiers::SHIFT);
        screen.press(Named::ArrowLeft, Modifiers::SHIFT);
        screen.press(Named::ArrowLeft, Modifiers::SHIFT);
        hold(&mut screen, Modifiers::empty());
        let typed = field_text(&screen).expect("open");
        click_undo(&mut screen);
        screen.type_text("x");
        let expected = format!("{}x", typed.strip_suffix("bc").expect("typed"));
        assert_eq!(field_text(&screen), Some(expected), "{field:?}");
    }
}

#[test]
fn typing_goes_on_after_a_notice_or_the_sidebar_is_clicked() {
    for field in [Field::Rename, Field::Path] {
        let mut screen = window_with_undo("list");
        let failure = Failure::new(
            "x",
            VfsError::Other {
                message: "no".into(),
            },
        );
        screen
            .app
            .report_new(Operation::Open, vec![failure.clone(), failure]);
        open(&mut screen, field);
        screen.type_text("n");
        let id = screen.focused_field();
        screen.click(&tr!("error-notice-details"));
        assert_eq!(screen.focused_field(), id, "{field:?}: Details");
        // The empty part of the listing.
        press_beside(&mut screen);
        release(&mut screen);
        assert_eq!(screen.focused_field(), id, "{field:?}: sidebar");
    }
}

/// Opens the menu with its button and clicks `row`.
fn click_menu_row(screen: &mut Screen, row: &str) {
    open_menu(screen);
    assert!(view(screen).menu_open(), "{row}");
    screen.click(row);
    assert!(!view(screen).menu_open(), "{row}");
}

/// Presses the left button beside the field, on an empty part of the sidebar.
fn press_beside(screen: &mut Screen) {
    screen.move_to(Point::new(100.0, 650.0));
    screen.event(Event::Mouse(iced::mouse::Event::ButtonPressed(
        Button::Left,
    )));
}

fn release(screen: &mut Screen) {
    screen.event(Event::Mouse(iced::mouse::Event::ButtonReleased(
        Button::Left,
    )));
}

#[test]
fn a_field_takes_no_keys_while_the_menu_is_open() {
    for field in [Field::Rename, Field::Path] {
        let mut screen = window_with_undo("list");
        open(&mut screen, field);
        screen.type_text("nm");
        let typed = field_text(&screen);
        open_menu(&mut screen);
        assert_eq!(screen.focused_field(), None, "{field:?}");
        screen.type_text("x");
        assert_eq!(field_text(&screen), typed, "{field:?}");
    }
}

#[test]
fn a_field_keeps_what_was_typed_and_the_focus_after_new_folder_is_chosen() {
    for field in [Field::Rename, Field::Path] {
        for kind in [NewKind::Folder, NewKind::File] {
            let when = format!("{field:?}, {kind:?}");
            let mut screen = window_with_undo("list");
            open(&mut screen, field);
            screen.type_text("nm");
            let id = screen.focused_field();
            let typed = field_text(&screen);
            press_beside(&mut screen);
            screen.event(Event::Mouse(iced::mouse::Event::ButtonReleased(
                Button::Left,
            )));
            let row = match kind {
                NewKind::Folder => tr!("menu-new-folder"),
                NewKind::File => tr!("menu-new-file"),
            };
            click_menu_row(&mut screen, &row);
            // The new item is made and listed.
            in_view(
                &mut screen,
                dirview::Message::CreateResult(
                    core::failure::Incident::mint(),
                    Location::local(FOLDER),
                    kind,
                    "new".into(),
                    Ok(()),
                ),
            );
            let mut entries = listing();
            entries.push(entry("new", EntryKind::File));
            in_view(
                &mut screen,
                dirview::Message::Listed(Location::local(FOLDER), Ok(entries)),
            );
            assert_eq!(field_text(&screen), typed, "{when}");
            assert_eq!(screen.focused_field(), id, "{when}");
        }
    }
}

#[test]
fn rename_in_the_menu_leaves_a_path_that_was_typed() {
    let mut screen = window_with_undo("list");
    open(&mut screen, Field::Path);
    screen.type_text("/tmp");
    let id = screen.focused_field();
    click_menu_row(&mut screen, &tr!("menu-rename"));
    assert_eq!(field_text(&screen).as_deref(), Some("/tmp"));
    assert_eq!(view(&screen).rename_state().map(|_| ()), None);
    assert_eq!(screen.focused_field(), id);
}

#[test]
fn rename_in_the_menu_replaces_a_path_nobody_touched() {
    let mut screen = window_with_undo("list");
    open(&mut screen, Field::Path);
    click_menu_row(&mut screen, &tr!("menu-rename"));
    assert_eq!(view(&screen).path_edit(), None);
    assert_eq!(
        screen.focused_field(),
        Some(dirview::RENAME_INPUT_ID.into())
    );
}

#[test]
fn a_dialog_from_the_menu_has_the_keys_and_the_field_has_them_after() {
    let mut screen = window_with_undo("list");
    open(&mut screen, Field::Rename);
    screen.type_text("nm");
    screen.press(Named::ArrowLeft, Modifiers::empty());
    let id = screen.focused_field();
    let typed = field_text(&screen).expect("open");
    press_beside(&mut screen);
    screen.event(Event::Mouse(iced::mouse::Event::ButtonReleased(
        Button::Left,
    )));
    click_menu_row(&mut screen, &tr!("menu-properties"));
    assert!(
        screen.app.pending_properties.is_some(),
        "the dialog is open"
    );
    screen.draw_again();
    assert_ne!(screen.focused_field(), id, "the dialog is in front");
    screen.update(Message::Properties(
        ui::dialogs::properties::Message::CloseRequested,
    ));
    screen.draw_again();
    assert_eq!(screen.focused_field(), id);
    screen.type_text("x");
    let expected = format!("{}xm", typed.strip_suffix('m').expect("typed"));
    assert_eq!(field_text(&screen), Some(expected));
}

#[test]
fn a_field_has_the_focus_after_the_view_is_switched() {
    let mut screen = window_with_undo("list");
    open(&mut screen, Field::Rename);
    screen.type_text("nm");
    let typed = field_text(&screen).expect("open");
    press_beside(&mut screen);
    screen.event(Event::Mouse(iced::mouse::Event::ButtonReleased(
        Button::Left,
    )));
    in_view(&mut screen, dirview::Message::Action(Action::SetViewGrid));
    screen.draw_again();
    screen.type_text("x");
    assert_eq!(field_text(&screen), Some(format!("{typed}x")));
}

#[test]
fn a_field_that_was_closed_stays_closed() {
    let mut screen = window_with_undo("list");
    open(&mut screen, Field::Rename);
    screen.press(Named::Escape, Modifiers::empty());
    click_undo(&mut screen);
    assert_eq!(field_text(&screen), None);
    assert_eq!(screen.focused_field(), None);
}
