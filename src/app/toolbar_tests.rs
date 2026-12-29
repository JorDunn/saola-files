//! The explorer toolbar in narrow windows: the open folder's name stays
//! readable, and every button is drawn whole and can be reached.

use std::path::PathBuf;

use iced::Rectangle;

use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
use skidbladnir::core::vfs::Location;
use skidbladnir::keymap::Action as Key;
use skidbladnir::ui::fitted_line::natural_width;
use skidbladnir::ui::{breadcrumbs, dirview};
use skidbladnir::{cli, config, core, tr};
use skidbladnir_explorer::options::View;

use crate::test_dir::TestDir;

use super::test_support::Screen;
use super::{App, MIN_WINDOW_SIZE, directory_message};

const WIDTHS: [f32; 9] = [
    MIN_WINDOW_SIZE.width,
    420.0,
    560.0,
    610.0,
    620.0,
    640.0,
    700.0,
    900.0,
    1100.0,
];
const NAME: &str = "holiday-photos";
const LONG: &str = "quarterly-reports-and-meeting-notes-of-the-whole-department-2026";

#[derive(Clone, Copy, Debug)]
enum Place {
    Folder,
    Server,
}

/// A window `width` wide on a folder called `name`.
fn screen(
    root: &TestDir,
    name: &str,
    view: &str,
    surface: &str,
    place: Place,
    width: f32,
) -> Screen {
    let contents = format!("view = \"{view}\"\nsurface = \"{surface}\"\n");
    let mut app = App::new(
        config::Config::parse(&contents).expect("valid TOML"),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0;
    let location = match place {
        Place::Folder => {
            let folder = root.join(name);
            std::fs::create_dir_all(&folder).expect("a folder");
            Location::local(folder)
        }
        Place::Server => Location {
            scheme: "sftp".to_owned(),
            authority: Some("host".to_owned()),
            path: PathBuf::from("/srv").join(name),
        },
    };
    let id = app.focused;
    let _ = app.update(directory_message((
        id,
        // One file, so that there is a listing to tell the toolbar from.
        dirview::Message::TargetResolved(
            location,
            None,
            Ok(vec![FileEntry {
                name: "a.txt".into(),
                kind: EntryKind::File,
                size: 1,
                modified: None,
                is_symlink: false,
                mode: None,
            }]),
        ),
    )));
    Screen::new(app, width, 720.0)
}

/// Every width, view and place.
fn each(mut check: impl FnMut(&mut Screen, f32, Place, &str)) {
    for width in WIDTHS {
        for (view, surface) in [("list", "paper"), ("grid", "ink")] {
            for place in [Place::Folder, Place::Server] {
                let root = TestDir::new("toolbar");
                let mut screen = screen(&root, NAME, view, surface, place, width);
                let when = format!("{width} {view} {surface} {place:?}");
                check(&mut screen, width, place, &when);
            }
        }
    }
}

/// The boxes around the glyphs of the toolbar's buttons: `height` tall, right
/// of the sidebar, under the title bar and above the listing.
fn glyphs(screen: &mut Screen, height: f32) -> Vec<Rectangle> {
    let sizes = screen.app.theme.sizes;
    // The last scrollable: the path field takes the place of the crumbs' one.
    let listing = *screen.scroll_bounds().last().expect("the listing");
    screen
        .containers()
        .into_iter()
        .filter(|b| {
            b.x > sizes.window_sidebar
                && b.y >= sizes.window_header
                && b.y + b.height <= listing.y
                && b.width <= sizes.icon_row
                && (b.height - height).abs() < 0.5
        })
        .collect()
}

fn overlap(a: Rectangle, b: Rectangle) -> bool {
    a.intersection(&b)
        .is_some_and(|both| both.width > 0.5 && both.height > 0.5)
}

/// Where the current folder's crumb says `name`, seen whole.
fn crumb(screen: &mut Screen, start: &str, when: &str) -> (Rectangle, String) {
    let t = screen.app.theme.clone();
    let sidebar = t.sizes.window_sidebar;
    let (bounds, text) = screen
        .texts_starting(start)
        .into_iter()
        .find(|(b, _)| b.x > sidebar && b.y >= t.sizes.window_header)
        .unwrap_or_else(|| panic!("{when}: no crumb starting {start:?}"));
    let seen = screen
        .find(&text)
        .unwrap_or_else(|| panic!("{when}: {text:?} is not seen"));
    let drawn = natural_width(
        &text,
        t.typography.roles.secondary.size,
        midgard::convert::ui_font(&t),
    );
    assert!(
        seen.width + 0.5 >= drawn && bounds.width + 0.5 >= drawn,
        "{when}: {text:?} is {drawn} px, seen in {seen:?} of {bounds:?}"
    );
    (seen, text)
}

#[test]
fn the_name_of_the_open_folder_is_seen_at_every_width() {
    each(|screen, width, place, when| {
        let (_, text) = crumb(screen, "ho", when);
        // A wide font may leave no room for all of this name up to 420 px,
        // and on a server, whose address takes a part of the path.
        if width > 420.0 && matches!(place, Place::Folder) {
            assert_eq!(text, NAME, "{when}");
        } else if text != NAME {
            assert!(
                text.contains('…') && text.ends_with("os"),
                "{when}: {text:?}"
            );
        }
    });
}

/// Whether this toolbar has the view switcher, the hidden files toggle and
/// (on a server) refresh, or the menu offers them. Where they come in depends
/// on how wide the fonts draw the toggle, so only widths clear of that are
/// held to one answer.
fn has_controls(screen: &mut Screen, width: f32, when: &str) -> bool {
    let shown = screen.find(&tr!("header-hidden")).is_some();
    if width <= 560.0 {
        assert!(!shown, "{when}: the controls squeeze in");
    }
    if width >= 700.0 {
        assert!(shown, "{when}: the controls are gone");
    }
    shown
}

#[test]
fn every_toolbar_button_is_whole_and_apart() {
    each(|screen, width, place, when| {
        let sizes = screen.app.theme.sizes;
        let server = matches!(place, Place::Server);
        // Back, forward, up, edit the path, the menu; refresh on a server.
        let buttons = glyphs(screen, sizes.hit_target_bar);
        let controls = has_controls(screen, width, when);
        let mut expected = 5 + usize::from(server && controls);
        // The smallest window has no room for forward beside the menu.
        expected -= usize::from(width <= MIN_WINDOW_SIZE.width);
        assert_eq!(buttons.len(), expected, "{when}: {buttons:?}");
        let segments = glyphs(screen, sizes.hit_target_bar - 2.0 * sizes.track_inset);
        let expected = if controls { 2 } else { 0 };
        assert_eq!(segments.len(), expected, "{when}: {segments:?}");
        let label = tr!("header-hidden");
        let hidden = screen.find(&label);
        if let Some(hidden) = hidden {
            let t = &screen.app.theme;
            let drawn = natural_width(
                &label,
                t.typography.roles.label.size,
                midgard::convert::ui_font(t),
            );
            assert!(hidden.width + 0.5 >= drawn, "{when}: {hidden:?}");
        }

        for one in &buttons {
            assert!((one.width - sizes.icon_row).abs() < 0.5, "{when}: {one:?}");
        }
        let all: Vec<_> = buttons.into_iter().chain(segments).chain(hidden).collect();
        for (n, one) in all.iter().enumerate() {
            assert!(
                one.x + one.width <= width,
                "{when}: {one:?} leaves the window"
            );
            for other in &all[n + 1..] {
                assert!(!overlap(*one, *other), "{when}: {one:?} on {other:?}");
            }
        }
    });
}

/// Clicks the menu button: the rightmost button of the toolbar's first line.
fn open_menu(screen: &mut Screen) -> Rectangle {
    let height = screen.app.theme.sizes.hit_target_bar;
    let button = glyphs(screen, height)
        .into_iter()
        .min_by(|a, b| a.y.total_cmp(&b.y).then(b.x.total_cmp(&a.x)))
        .expect("buttons");
    screen.move_to(button.center());
    screen.click_here(iced::mouse::Button::Left);
    button
}

fn view_of(screen: &Screen) -> &dirview::DirectoryView {
    screen.app.focused_view().expect("a view")
}

#[test]
fn the_menu_offers_what_the_toolbar_has_no_room_for() {
    each(|screen, width, place, when| {
        let shown = has_controls(screen, width, when);
        open_menu(screen);
        let server = matches!(place, Place::Server);
        let mut absent = Vec::new();
        if width <= MIN_WINDOW_SIZE.width {
            absent.push(tr!("menu-forward"));
        }
        let other_view = match view_of(screen).view_mode() {
            View::List => tr!("menu-grid-view"),
            View::Grid => tr!("menu-list-view"),
        };
        let mut controls = vec![other_view, tr!("menu-show-hidden")];
        if server {
            controls.push(tr!("menu-refresh"));
        }
        // Seen before the menu opened over the toolbar.
        if !shown {
            absent.append(&mut controls);
        }
        for row in &absent {
            assert!(screen.find(row).is_some(), "{when}: no {row:?}");
        }
        for row in controls {
            assert!(screen.find(&row).is_none(), "{when}: {row:?} twice");
        }
    });
}

#[test]
fn a_row_for_a_missing_button_does_what_the_button_does() {
    let root = TestDir::new("toolbar");
    let mut screen = screen(&root, NAME, "list", "paper", Place::Folder, 420.0);
    open_menu(&mut screen);
    screen.click(&tr!("menu-grid-view"));
    assert_eq!(view_of(&screen).view_mode(), View::Grid);
    assert!(!view_of(&screen).menu_open());

    screen.resize(420.0, 720.0);
    open_menu(&mut screen);
    screen.click(&tr!("menu-show-hidden"));
    assert!(view_of(&screen).show_hidden());
    assert!(!view_of(&screen).menu_open());
}

#[test]
fn a_field_has_the_focus_back_after_a_missing_button_was_chosen() {
    for (action, field) in [
        (Key::EditPath, breadcrumbs::PATH_INPUT_ID),
        (Key::Rename, dirview::RENAME_INPUT_ID),
    ] {
        let root = TestDir::new("toolbar");
        let mut screen = screen(&root, NAME, "list", "paper", Place::Folder, 420.0);
        let id = screen.app.focused;
        for message in [
            dirview::Message::RowClicked(0),
            dirview::Message::Action(action),
        ] {
            screen.update(directory_message((id, message)));
            screen.resize(420.0, 720.0);
        }
        assert_eq!(screen.focused_field(), Some(field.into()), "{action:?}");

        open_menu(&mut screen);
        screen.click(&tr!("menu-show-hidden"));
        screen.resize(420.0, 720.0);
        assert!(view_of(&screen).show_hidden(), "{action:?}");
        assert_eq!(screen.focused_field(), Some(field.into()), "{action:?}");
    }
}

#[test]
fn a_short_narrow_window_keeps_the_toolbar_to_two_lines_and_a_whole_menu() {
    for width in [MIN_WINDOW_SIZE.width, 420.0] {
        for place in [Place::Folder, Place::Server] {
            let root = TestDir::new("toolbar");
            let mut screen = screen(&root, NAME, "list", "paper", place, width);
            screen.resize(width, MIN_WINDOW_SIZE.height);
            let t = screen.app.theme.clone();
            let listing = screen.scroll_bounds()[2];
            // Title bar, gap, two lines of buttons, gap, column header.
            let most = t.sizes.window_header
                + 2.0 * t.sizes.island_gap
                + 2.0 * t.sizes.hit_target_bar
                + t.sizes.list_row;
            assert!(listing.y <= most, "{width} {place:?}: {listing:?}");
            open_menu(&mut screen);
            let refresh = screen.find(&tr!("menu-show-hidden"));
            assert!(refresh.is_some(), "{width} {place:?}");
        }
    }
}

#[test]
fn a_long_name_is_shortened_with_a_sign() {
    for width in WIDTHS {
        let root = TestDir::new("toolbar");
        let mut screen = screen(&root, LONG, "list", "paper", Place::Folder, width);
        let (_, text) = crumb(&mut screen, "qu", &format!("{width}"));
        assert!(text == LONG || text.contains('…'), "{width}: {text:?}");
        assert!(text.ends_with("2026"), "{width}: {text:?}");
    }
}

#[test]
fn the_menu_opens_under_its_button_inside_the_window() {
    each(|screen, width, _, when| {
        let sizes = screen.app.theme.sizes;
        let button = open_menu(screen);
        assert!(view_of(screen).menu_open(), "{when}: {button:?}");
        for row in [tr!("menu-new-folder"), tr!("menu-folder-properties")] {
            let (bounds, seen) = screen
                .texts_starting(&row)
                .first()
                .cloned()
                .map(|(bounds, text)| (bounds, screen.find(&text)))
                .unwrap_or_else(|| panic!("{when}: no {row:?}"));
            let seen = seen.unwrap_or_else(|| panic!("{when}: {row:?} is not seen"));
            assert!(seen.x + seen.width <= width, "{when}: {seen:?}");
            assert!((seen.width - bounds.width).abs() < 0.5, "{when}: {row:?}");
            // Under the first line of the toolbar, so next to the button.
            assert!(bounds.y >= button.y + button.height, "{when}: {bounds:?}");
            assert!(bounds.y < button.y + button.height + 12.0 * sizes.list_row);
        }
    });
}

#[test]
fn the_path_editor_has_room_at_every_width() {
    each(|screen, width, _, when| {
        let id = screen.app.focused;
        screen.update(directory_message((
            id,
            dirview::Message::Action(Key::EditPath),
        )));
        screen.resize(width, 720.0);
        let field = screen
            .field_bounds(breadcrumbs::PATH_INPUT_ID)
            .expect("the path field");
        // The window less the sidebar, the gaps and the toolbar's own edges.
        let sizes = screen.app.theme.sizes;
        let least = (width - sizes.window_sidebar - 8.0 * sizes.island_gap).min(200.0);
        assert!(field.width >= least, "{when}: {field:?}");
        assert!(field.x + field.width <= width, "{when}: {field:?}");
    });
}
