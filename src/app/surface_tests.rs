//! What the theme crate's surfaces look like in this app.

use iced::keyboard::{Modifiers, key::Named};
use iced::{Color, Rectangle, mouse};
use midgard::ColorExt;
use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
use skidbladnir::core::vfs::Location;
use skidbladnir::ui::dirview;
use skidbladnir::{cli, config, core};

use super::test_support::Screen;
use super::{App, directory_message};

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
/// wider than the `width` of what a card holds.
fn card_around(screen: &mut Screen, inner: Rectangle, width: f32) -> Rectangle {
    screen
        .containers()
        .into_iter()
        .filter(|b| b.width > width && inner.is_within(b))
        .min_by(|a, b| (a.width * a.height).total_cmp(&(b.width * b.height)))
        .expect("a card")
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

        let row = screen.find("b.txt").expect("a row");
        screen.move_to(row.center());
        screen.click_here(mouse::Button::Right);
        let item = screen.find("Rename…").expect("the menu");
        let menu = card_around(&mut screen, item, t.sizes.menu_width);
        // The pointer off the menu: a row under it would be lit.
        screen.leave();
        for edge in edges_unlike(&mut screen, menu, raised) {
            wrong.push(format!("{surface} menu: {edge}"));
        }

        let mut screen = open().expect("the adapter is still there");
        let row = screen.find("a.txt").expect("a row");
        screen.move_to(row.center());
        screen.click_here(mouse::Button::Left);
        screen.press(Named::Delete, Modifiers::empty());
        let button = screen.find("Delete permanently").expect("the dialog");
        let dialog = card_around(&mut screen, button, t.sizes.dialog_width);
        screen.leave();
        for edge in edges_unlike(&mut screen, dialog, raised) {
            wrong.push(format!("{surface} dialog: {edge}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
