//! What the theme crate's surfaces and disabled fields look like and do in
//! this app.

use iced::keyboard::{self, Modifiers, key::Named};
use iced::{Color, Event, Point, Rectangle, mouse, touch, window};
use midgard::ColorExt;
use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
use skidbladnir::core::vfs::Location;
use skidbladnir::keymap::Action;
use skidbladnir::ui::dirview::{self, context, menu};
use skidbladnir::ui::explorer;
use skidbladnir::{cli, config, core};

use super::test_support::Screen;
use super::{App, Message, directory_message};

const SIZE: (f32, f32) = (900.0, 600.0);
/// A colour no theme has, so that a see-through pixel cannot pass for a fill.
const BEHIND: Color = Color::from_rgb(1.0, 0.0, 1.0);

/// A window on a server folder (never read) with `a.txt` and `b.txt`.
fn app(contents: &str) -> App {
    let mut app = App::new(
        config::Config::parse(contents).expect("valid TOML"),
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
            Location::parse("sftp://nobody@nowhere.invalid/srv"),
            None,
            Ok(entries.into()),
        ),
    )));
    app
}

/// The pixels along the four sides of `surface` that are not `fill`, as
/// `(side, pixel found)`. Each is the outermost pixel at the middle of a side,
/// well clear of the rounded corners.
fn edges_unlike(screen: &mut Screen, surface: Rectangle, fill: Color) -> Vec<String> {
    let pixels = screen.screenshot_over(BEHIND);
    let at = |x: f32, y: f32| {
        let start = (y as usize * SIZE.0 as usize + x as usize) * 4;
        [pixels[start], pixels[start + 1], pixels[start + 2]]
    };
    let [r, g, b, _] = fill.into_rgba8();
    let (middle, left, top) = (surface.center(), surface.x.round(), surface.y.round());
    let right = (surface.x + surface.width).round() - 1.0;
    let bottom = (surface.y + surface.height).round() - 1.0;
    [
        ("left", at(left, middle.y)),
        ("right", at(right, middle.y)),
        ("top", at(middle.x, top)),
        ("bottom", at(middle.x, bottom)),
    ]
    .into_iter()
    .filter(|(_, got)| got.iter().zip([r, g, b]).any(|(a, b)| a.abs_diff(b) > 1))
    .map(|(side, got)| format!("{side} is {got:?}, the fill {:?}", [r, g, b]))
    .collect()
}

/// The card of a menu or a dialog: the smallest box holding `inner` that is
/// wider than the `width` of what a card holds. `inner` is taller than a row
/// of the listing, so that no row passes for the card.
fn card_around(screen: &mut Screen, inner: Rectangle, width: f32) -> Rectangle {
    screen
        .containers()
        .into_iter()
        .filter(|b| b.width > width && inner.is_within(b))
        .min_by(|a, b| (a.width * a.height).total_cmp(&(b.width * b.height)))
        .expect("a card")
}

/// Fills the listing with selected rows, so that what lies behind a menu or a
/// dialog is nothing like its fill, on paper or ink.
fn cover_in_selection(screen: &mut Screen) {
    let entries = ('a'..='p').map(|c| FileEntry {
        name: format!("{c}.txt").into(),
        kind: EntryKind::File,
        size: 1,
        modified: None,
        is_symlink: false,
        mode: None,
    });
    let id = screen.app.focused;
    let dir = Location::parse("sftp://nobody@nowhere.invalid/srv");
    for message in [
        dirview::Message::TargetResolved(dir, None, Ok(entries.collect())),
        dirview::Message::Action(Action::SelectAll),
    ] {
        screen.update(directory_message((id, message)));
    }
}

/// The software renderer draws a transparent border over the fill and so
/// shows no edge; only the GPU renderer's shader does. Without an adapter
/// there is nothing to look at.
#[test]
fn window_menu_and_dialog_are_filled_to_their_edges() {
    let mut wrong = Vec::new();
    for surface in ["paper", "ink"] {
        let contents = format!("surface = \"{surface}\"");
        let open = || Screen::on_gpu(app(&contents), SIZE.0, SIZE.1);
        let Some(mut screen) = open() else {
            eprintln!("no GPU adapter: the edges of the surfaces were not looked at");
            return;
        };
        let t = screen.app.theme.clone();
        let ground = t.ground(midgard::Chrome::Window);
        let base = ground.surface.base.into_iced();
        let raised = ground.surface.raised.into_iced();

        let window = Rectangle::with_size(SIZE.into());
        for edge in edges_unlike(&mut screen, window, base) {
            wrong.push(format!("{surface} window: {edge}"));
        }

        cover_in_selection(&mut screen);
        let row = screen.find("b.txt").expect("a row");
        screen.move_to(row.center());
        screen.click_here(mouse::Button::Right);
        let first = screen.find("Copy").expect("the menu");
        let last = screen.find("Properties").expect("the menu");
        let item = first.union(&last);
        let menu = card_around(&mut screen, item, t.sizes.menu_width);
        // The pointer off the menu: a row under it would be lit.
        screen.leave();
        for edge in edges_unlike(&mut screen, menu, raised) {
            wrong.push(format!("{surface} menu: {edge}"));
        }

        let mut screen = open().expect("the adapter is still there");
        cover_in_selection(&mut screen);
        screen.press(Named::Delete, Modifiers::empty());
        let title = screen.find_starting("Delete ").expect("the dialog");
        let button = screen.find("Delete permanently").expect("the dialog");
        let words = title.union(&button);
        let dialog = card_around(&mut screen, words, t.sizes.dialog_width);
        screen.leave();
        for edge in edges_unlike(&mut screen, dialog, raised) {
            wrong.push(format!("{surface} dialog: {edge}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Whether `message` only notes where the pointer is, or is the one that
/// does nothing.
fn acts_on_nothing(message: &Message) -> bool {
    matches!(
        message,
        Message::Explorer(explorer::Message::Directory(
            _,
            dirview::Message::Context(context::Message::PointerPressed(_))
                | dirview::Message::Menu(menu::Message::Swallow),
        ))
    )
}

/// Every press that could act on something under the pointer.
fn presses(at: Point) -> [Event; 4] {
    [
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Middle)),
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(0),
            position: at,
        }),
    ]
}

/// The one field of this app that can be disabled: the rename field while the
/// rename runs.
#[test]
fn a_press_on_the_rename_field_of_a_running_rename_does_nothing_under_it() {
    for view in ["list", "grid"] {
        let mut screen = Screen::new(app(&format!("view = \"{view}\"")), SIZE.0, SIZE.1);
        let name = screen.find("a.txt").expect("a.txt").center();
        screen.move_to(name);
        screen.click_here(mouse::Button::Left);
        let id = screen.app.focused;
        screen.update(directory_message((
            id,
            dirview::Message::Action(Action::Rename),
        )));
        screen.event(Event::Window(window::Event::Focused));
        screen.type_text("n");
        // The answer never comes: nothing carries the request out.
        screen.press(Named::Enter, keyboard::Modifiers::empty());
        let state = |screen: &Screen| {
            let view = screen.app.focused_view().expect("a view");
            let rename = view.rename_state().expect("the field is open");
            assert!(rename.sent.is_some(), "the rename runs");
            (rename.buffer.clone(), view.selected_entries().len())
        };
        let before = state(&screen);

        screen.move_to(name);
        for press in presses(name) {
            for message in screen.send(press.clone()) {
                assert!(acts_on_nothing(&message), "{view} {press:?}: {message:?}");
                screen.update(message);
            }
        }
        assert_eq!(state(&screen), before, "{view}");
        assert!(!screen.app.focused_view().expect("a view").menu_open());
    }
}
