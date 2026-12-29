//! A name that could pass for another one is marked wherever it is drawn, and
//! the real name stays what the app works with.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;

use iced::Rectangle;
use midgard::overflow;

use skidbladnir::core::failure::{Failure, Operation};
use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
use skidbladnir::core::fs::ops;
use skidbladnir::core::places::{Place, PlaceKind};
use skidbladnir::core::vfs::{Location, VfsError};
use skidbladnir::keymap::Action;
use skidbladnir::ui::{dialogs::error_notice, dirview, sidebar};
use skidbladnir::{cli, config, core, tr};

use super::test_support::Screen;
use super::{App, Message, directory_message};

const WIDTH: f32 = 1200.0;
const HEIGHT: f32 = 720.0;
const FOLDER: &str = "/nonexistent-291";

/// Characters that no drawn text may hold.
const NEVER_DRAWN: [char; 8] = [
    '\n', '\t', '\u{7}', '\u{200B}', '\u{200E}', '\u{200F}', '\u{202E}', '\u{2066}',
];

/// Each name with what is to be read for it.
fn names() -> Vec<(OsString, String)> {
    let same = |name: &str| (OsString::from(name), name.to_owned());
    let marked = |name: &str, shown: &str| (OsString::from(name), shown.to_owned());
    vec![
        marked("c \u{202E}gnp.exe", "c \u{FFFD}gnp.exe"),
        marked(
            "a\u{200E}\u{200F}\u{2066}b.txt",
            "a\u{FFFD}\u{FFFD}\u{FFFD}b.txt",
        ),
        marked("in\u{200B}voice.pdf", "in\u{FFFD}voice.pdf"),
        marked("דוח\u{200F} 7.pdf", "דוח 7.pdf"),
        marked("line\nbreak.txt", "line\u{FFFD}break.txt"),
        marked("tab\there.txt", "tab\u{FFFD}here.txt"),
        marked("bell\u{7}.txt", "bell\u{FFFD}.txt"),
        (
            OsString::from_vec(b"bad\xff.txt".to_vec()),
            "bad\u{FFFD}.txt".to_owned(),
        ),
        same("تقرير 2026.pdf"),
        same("דוח 2026.docx"),
        same("👩\u{200D}💻 2.png"),
        same(&format!("{}.txt", "n".repeat(251))),
    ]
}

fn app(view: &str, surface: &str) -> App {
    let knobs = format!("view = \"{view}\"\nsurface = \"{surface}\"\n");
    App::new(
        config::Config::parse(&knobs).expect("valid TOML"),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0
}

fn entry(name: impl Into<OsString>) -> FileEntry {
    FileEntry {
        name: name.into(),
        kind: EntryKind::File,
        size: 1,
        modified: None,
        is_symlink: false,
        mode: None,
    }
}

fn show(app: &mut App, folder: &Location, names: &[OsString]) {
    let entries = names.iter().cloned().map(entry).collect();
    in_view(
        app,
        dirview::Message::TargetResolved(folder.clone(), None, Ok(entries)),
    );
}

fn in_view(app: &mut App, message: dirview::Message) {
    let id = app.focused;
    let _ = app.update(directory_message((id, message)));
}

fn listing(view: &str, surface: &str, names: &[OsString]) -> Screen {
    let mut app = app(view, surface);
    show(&mut app, &Location::local(FOLDER), names);
    Screen::new(app, WIDTH, HEIGHT)
}

fn texts(screen: &mut Screen) -> Vec<(Rectangle, String)> {
    screen.texts_starting("")
}

/// The one text that reads `wanted`.
#[track_caller]
fn read(screen: &mut Screen, wanted: &str) -> Rectangle {
    let texts = texts(screen);
    let found = texts.iter().find(|(_, text)| text == wanted);
    found
        .unwrap_or_else(|| panic!("{wanted:?} is not in {texts:?}"))
        .0
}

#[track_caller]
fn assert_clean(screen: &mut Screen) {
    for (_, text) in texts(screen) {
        assert!(!text.contains(NEVER_DRAWN), "{text:?}");
    }
}

#[test]
fn the_list_and_the_grid_draw_the_marked_name_on_one_line() {
    for view in ["list", "grid"] {
        for surface in ["paper", "ink"] {
            for (name, expected) in names() {
                let case = format!("{view} {surface} {name:?}");
                let mut screen = listing(view, surface, &[name]);
                assert_clean(&mut screen);
                let t = &screen.app.theme;
                // The grid always shortens a label; the list only the long one.
                let shown = match view {
                    "grid" => {
                        let size = t.typography.roles.secondary.size;
                        let units = overflow::unit_budget(t.sizes.grid_tile, size);
                        overflow::truncate(&expected, units)
                    }
                    _ => expected.clone(),
                };
                let line = t.typography.roles.body.size * 2.0;
                let start: String = shown.chars().take(3).collect();
                let texts = texts(&mut screen);
                let (bounds, text) = texts
                    .iter()
                    .find(|(_, text)| text.starts_with(&start))
                    .unwrap_or_else(|| panic!("{case}: no {start:?} in {texts:?}"));
                if expected.len() < 100 {
                    assert_eq!(*text, shown, "{case}");
                }
                assert!(bounds.height < line, "{case}: {bounds:?}");
                // Drawn, it is what a file really called that would be.
                let mut literal = listing(view, surface, &[OsString::from(&expected)]);
                assert!(screen.drawn() == literal.drawn(), "{case}: the picture");
            }
        }
    }
}

#[test]
fn a_line_break_leaves_the_next_row_where_it_was() {
    let rows = |first: &str| {
        let mut screen = listing("list", "paper", &[first.into(), "zz.txt".into()]);
        read(&mut screen, "zz.txt").y
    };
    assert_eq!(rows("a\nb\nc.txt"), rows("abc.txt"));
}

#[test]
fn the_path_bar_marks_every_part() {
    let folder = Location::local("/nonexistent-291/c \u{202E}gnp/line\nbreak");
    let mut app = app("list", "paper");
    show(&mut app, &folder, &[]);
    let mut screen = Screen::new(app, WIDTH, HEIGHT);
    read(&mut screen, "c \u{FFFD}gnp");
    read(&mut screen, "line\u{FFFD}break");
    assert_clean(&mut screen);
    let view = screen.app.focused_view().expect("a view");
    assert_eq!(*view.location(), folder);
}

/// A listing of one file with the rename field open on it.
fn renaming(view: &str, name: &str) -> Screen {
    let mut screen = listing(view, "paper", &[name.into()]);
    in_view(&mut screen.app, dirview::Message::Action(Action::SelectAll));
    in_view(&mut screen.app, dirview::Message::Action(Action::Rename));
    screen
}

fn field_text(screen: &Screen) -> String {
    let view = screen.app.focused_view().expect("a view");
    view.rename_state().expect("a field").buffer.clone()
}

/// The words of the card beside the field.
fn note(screen: &mut Screen) -> Option<String> {
    screen.drawn_text("rename-note").map(|(_, text)| text)
}

#[test]
fn the_rename_field_shows_marks_on_one_line_and_keeps_the_real_name() {
    let warning = tr!("dirview-rename-hidden");
    for view in ["list", "grid"] {
        for (name, shown) in [
            ("c \u{202E}gnp.exe", "c \u{FFFD}gnp.exe"),
            ("line\nbreak.txt", "line\u{FFFD}break.txt"),
            ("in\u{200B}voice.pdf", "in\u{FFFD}voice.pdf"),
        ] {
            let case = format!("{view} {name:?}");
            let mut screen = renaming(view, name);
            assert_eq!(field_text(&screen), shown, "{case}");
            assert_eq!(note(&mut screen), Some(warning.clone()), "{case}");
            // Drawn, it is one line, whatever the name holds.
            let id = dirview::RENAME_INPUT_ID;
            let bounds = screen.field_bounds(id).expect("the field");
            // Another hidden character in the same place is drawn the same.
            let mut other = renaming(view, &shown.replace('\u{FFFD}', "\u{AD}"));
            assert_eq!(other.field_bounds(id), Some(bounds), "{case}");
            assert!(screen.drawn() == other.drawn(), "{case}: the picture");
            let selected = screen
                .app
                .focused_view()
                .expect("a view")
                .selected_entries();
            assert_eq!(selected[0].name, OsString::from(name), "{case}");
        }
    }
}

#[test]
fn a_name_with_nothing_hidden_gets_no_warning() {
    for name in ["a.txt", "דוח\u{200F}.pdf", "👩\u{200D}💻.png"] {
        let mut screen = renaming("list", name);
        assert_eq!(field_text(&screen), name);
        assert_eq!(note(&mut screen), None, "{name:?}");
    }
}

#[test]
fn properties_marks_the_name_and_the_folder() {
    let folder = Location::local("/nonexistent-291/in \u{202E}here");
    let file = entry("c \u{202E}gnp.exe");
    for surface in ["paper", "ink"] {
        let mut app = app("list", surface);
        let _ = app.open_properties(vec![(folder.join(&file.name), file.clone())]);
        let mut screen = Screen::new(app, WIDTH, HEIGHT);
        read(&mut screen, "c \u{FFFD}gnp.exe");
        read(&mut screen, "/nonexistent-291/in \u{FFFD}here");
    }
}

#[test]
fn the_conflict_question_marks_the_name_and_both_places() {
    let mut app = app("list", "paper");
    let (reply, _answer) = iced::futures::channel::mpsc::channel(1);
    let _ = app.handle_op_event(ops::OpEvent::Conflict {
        conflict: ops::Conflict {
            source: Location::local("/from\u{202E}/a\nb"),
            dest: Location::local("/to/a\nb"),
        },
        reply,
    });
    let mut screen = Screen::new(app, WIDTH, HEIGHT);
    read(&mut screen, &tr!("conflict-title", name = "a\u{FFFD}b"));
    let body = tr!(
        "conflict-body",
        dest = "/to/a\u{FFFD}b",
        source = "/from\u{FFFD}/a\u{FFFD}b"
    );
    read(&mut screen, &body);
}

#[test]
fn a_place_and_a_saved_server_are_marked() {
    let mut app = app("list", "paper");
    app.sidebar = sidebar::Sidebar::new(vec![
        Place {
            label: "mu\u{202E}sic\n".to_owned(),
            location: Location::local("/music"),
            kind: PlaceKind::Bookmark,
        },
        Place {
            label: "ser\u{202E}ver".to_owned(),
            location: Location::parse("sftp://host/a\u{202E}b"),
            kind: PlaceKind::Server,
        },
    ]);
    let task = app.open_connect_dialog(None, false);
    let mut screen = Screen::new(app, WIDTH, HEIGHT);
    screen.run(task);
    read(&mut screen, "mu\u{FFFD}sic\u{FFFD}");
    read(&mut screen, "sftp://host/a\u{FFFD}b");
    assert_clean(&mut screen);
}

#[test]
fn the_connect_dialog_marks_its_status_and_the_path_of_the_key() {
    use skidbladnir::core::remote::AuthStage;
    use skidbladnir::ui::dialogs::connect::Phase;

    let key_path = "/keys\u{202E}/id\u{200B}_ed25519\nold";
    let marked = "/keys\u{FFFD}/id\u{FFFD}_ed25519\u{FFFD}old";
    let passphrase = || {
        let stage = AuthStage::KeyPassphrase {
            key_path: key_path.into(),
        };
        Phase::Auth(stage, String::new())
    };
    let failed = || Phase::Failed("no route to ho\u{202E}st\n".to_owned());
    let cases: [(&dyn Fn() -> Phase, String); 2] = [
        (&passphrase, tr!("connect-passphrase-for", path = marked)),
        (&failed, "no route to ho\u{FFFD}st\u{FFFD}".to_owned()),
    ];
    for (phase, expected) in cases {
        for surface in ["paper", "ink"] {
            let mut app = app("list", surface);
            let task = app.open_connect_dialog(None, false);
            let pending = app.pending_connect.as_mut().expect("a dialog");
            pending.connect.phase = phase();
            let mut screen = Screen::new(app, WIDTH, HEIGHT);
            screen.run(task);
            read(&mut screen, &expected);
            assert_clean(&mut screen);
        }
    }
}

#[test]
fn an_address_failure_marks_its_server() {
    let mut app = app("list", "paper");
    let failure = Failure::new(
        "ho\u{202E}st",
        VfsError::Other {
            message: "no".to_owned(),
        },
    )
    .to("us\u{202E}er");
    app.report_new(Operation::OpenAddress, vec![failure]);
    let id = app.error_notice.notice().expect("a notice").id();
    let _ = app.update(Message::ErrorNotice(error_notice::Message::ShowDetails(id)));
    let mut screen = Screen::new(app, WIDTH, HEIGHT);
    read(&mut screen, "ho\u{FFFD}st");
    read(&mut screen, "us\u{FFFD}er");
    assert_clean(&mut screen);
}

#[test]
fn a_folder_that_cannot_be_read_is_named_with_marks() {
    for view in ["list", "grid"] {
        let mut app = app(view, "paper");
        let folder = Location::local("/nonexistent-291/a\u{202E}b");
        let error = VfsError::NotFound {
            location: folder.to_string(),
        };
        let marked = VfsError::NotFound {
            location: "/nonexistent-291/a\u{FFFD}b".to_owned(),
        };
        in_view(
            &mut app,
            dirview::Message::TargetResolved(folder, None, Err(error)),
        );
        let mut screen = Screen::new(app, WIDTH, HEIGHT);
        read(&mut screen, &marked.to_string());
        assert_clean(&mut screen);
    }
}

#[test]
fn open_with_marks_the_name_of_an_app() {
    let data = crate::test_dir::TestDir::new("apps");
    std::fs::create_dir(data.join("applications")).expect("a folder");
    std::fs::write(
        data.join("applications/odd.desktop"),
        "[Desktop Entry]\nType=Application\nName=Ed\u{202E}itor\nExec=true %f\nMimeType=text/plain;\n",
    )
    .expect("a desktop entry");
    for surface in ["paper", "ink"] {
        let mut app = app("list", surface);
        app.apps_db = core::apps::AppsDb::build(&[], &[data.to_path_buf()]);
        show(&mut app, &Location::local(FOLDER), &["a.txt".into()]);
        in_view(&mut app, dirview::Message::Action(Action::SelectAll));
        in_view(
            &mut app,
            dirview::Message::Menu(dirview::menu::Message::OpenWithRequested),
        );
        let mut screen = Screen::new(app, WIDTH, HEIGHT);
        read(&mut screen, "Ed\u{FFFD}itor");
        assert_clean(&mut screen);
    }
}

#[test]
fn the_bulk_rename_preview_marks_the_names() {
    let names = ["a\u{202E}b.txt".into(), "c\nd.txt".into()];
    let mut screen = listing("list", "paper", &names);
    for action in [Action::SelectAll, Action::Rename] {
        let id = screen.app.focused;
        screen.update(directory_message((id, dirview::Message::Action(action))));
    }
    assert!(screen.app.pending_bulk_rename.is_some());
    // Once in the listing behind, once in the preview.
    let texts = texts(&mut screen);
    for name in ["a\u{FFFD}b.txt", "c\u{FFFD}d.txt"] {
        let drawn = texts.iter().filter(|(_, text)| text == name).count();
        assert_eq!(drawn, 2, "{name:?} in {texts:?}");
    }
    assert_clean(&mut screen);
}

/// Panics unless the words that start as `name` does are drawn where their
/// layout puts them: something inside it, and nothing just outside.
#[track_caller]
fn assert_drawn_in_place(screen: &mut Screen, name: &str, when: &str) {
    const MARGIN: f32 = 4.0;
    let start: String = name.chars().take(2).collect();
    let (bounds, _) = screen.first_text(&start).expect("the name");
    let area = Rectangle {
        x: (bounds.x - MARGIN).floor(),
        y: bounds.y.ceil(),
        width: (bounds.width + 2.0 * MARGIN).ceil(),
        height: bounds.height.floor() - 1.0,
    };
    let pixels = screen.pixels(area);
    let rows = (area.y + area.height) as usize - area.y as usize;
    let width = pixels.len() / 4 / rows;
    // The corner is the ground: text does not reach it.
    let ground = pixels[..4].to_vec();
    let inked = |x: usize| {
        pixels
            .chunks(width * 4)
            .any(|row| row[x * 4..x * 4 + 4] != ground[..])
    };
    let edge = (MARGIN - 2.0) as usize;
    assert!(
        (0..width).any(inked),
        "{when} {name}: nothing in {bounds:?}"
    );
    assert!(
        !(0..edge).chain(width - edge..width).any(inked),
        "{when} {name}: words outside {bounds:?}"
    );
}

#[test]
fn a_right_to_left_name_is_drawn_where_its_text_is() {
    let names = ["abc.txt", "אב", "דוח.txt", "تقرير.pdf", "דוח 2026.docx"];
    for view in ["list", "grid"] {
        for name in names {
            let mut screen = listing(view, "paper", &[name.into()]);
            assert_drawn_in_place(&mut screen, name, view);
        }
    }
    for name in names {
        // The path bar.
        let mut app = app("list", "paper");
        show(
            &mut app,
            &Location::local(FOLDER).join(OsStr::new(name)),
            &[],
        );
        let mut screen = Screen::new(app, WIDTH, HEIGHT);
        assert_drawn_in_place(&mut screen, name, "path bar");
        // A dialog.
        let mut app = self::app("list", "paper");
        let file = entry(name);
        let _ = app.open_properties(vec![(
            Location::local(FOLDER).join(&file.name),
            file.clone(),
        )]);
        let mut screen = Screen::new(app, WIDTH, HEIGHT);
        assert_drawn_in_place(&mut screen, name, "properties");
    }
}

/// Wider than a tile even when cut to the count of letters, each its own way.
const WIDE: [&str; 6] = [
    "MMMMMMMMMMMMMMMMMMMM.txt",
    "WWWWWWWWWWWWWWWWWWWW.txt",
    "SCREENSHOT_FINAL_COPY.png",
    "abc.txt",
    "דוח ממממממממממממממממממממ.docx",
    "תקرير WWWWWWWWWWWWWWWW.pdf",
];

#[test]
fn every_grid_label_stays_in_its_tile_and_under_its_icon() {
    // Short names show where the middles of the tiles are.
    let short: Vec<OsString> = ["a", "b", "c", "d", "e", "f"].map(Into::into).into();
    let mut screen = listing("grid", "paper", &short);
    let tile = screen.app.theme.sizes.grid_tile;
    let labels: Vec<Rectangle> = ["a", "b", "c", "d", "e", "f"]
        .iter()
        .map(|name| read(&mut screen, name))
        .collect();
    let middles: Vec<f32> = labels.iter().map(|label| label.center_x()).collect();
    let (top, height) = (labels[0].y.ceil(), labels[0].height.floor() - 1.0);

    let wide: Vec<OsString> = WIDE.map(Into::into).into();
    let mut screen = listing("grid", "paper", &wide);
    // Far enough out to see words leave a tile, short of the sidebar.
    let beside = tile / 2.0 + 6.0;
    let left = (middles[0] - beside).floor();
    let area = Rectangle {
        x: left,
        y: top,
        width: (middles[5] + beside - left).ceil(),
        height,
    };
    let pixels = screen.pixels(area);
    let width = pixels.len() / 4 / ((area.y + area.height) as usize - area.y as usize);
    let ground = pixels[..4].to_vec();
    let inked: Vec<f32> = (0..width)
        .filter(|x| {
            pixels
                .chunks(width * 4)
                .any(|row| row[x * 4..x * 4 + 4] != ground[..])
        })
        .map(|x| left + x as f32)
        .collect();
    let mut seen = 0;
    for middle in middles {
        let of_tile: Vec<f32> = inked
            .iter()
            .copied()
            .filter(|x| (x - middle).abs() <= tile / 2.0)
            .collect();
        let (Some(first), Some(last)) = (of_tile.first(), of_tile.last()) else {
            panic!("no label at {middle}");
        };
        let off = (first + last + 1.0) / 2.0 - middle;
        assert!(off.abs() <= 2.5, "the label at {middle} is {off} off");
        seen += of_tile.len();
    }
    assert_eq!(seen, inked.len(), "words outside the tiles: {inked:?}");
    // Each one that was cut says so.
    let cut = texts(&mut screen)
        .iter()
        .filter(|(at, text)| at.y.ceil() == top && text.contains('…'))
        .count();
    assert_eq!(cut, 5);
}

#[test]
fn a_paste_into_the_rename_field_is_told_apart_from_typing() {
    use iced::keyboard;
    for view in ["list", "grid"] {
        let mut screen = renaming(view, "a\nb");
        screen.focus_first_field();
        screen.event(iced::Event::Keyboard(keyboard::Event::ModifiersChanged(
            keyboard::Modifiers::CTRL,
        )));
        let sent = screen.send(iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Character("v".into()),
            modified_key: keyboard::Key::Character("v".into()),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyV),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL,
            text: None,
            repeat: false,
        }));
        let pasted = format!("{sent:?}").contains("RenamePasted");
        assert!(pasted, "{view}: {sent:?}");
    }
}
