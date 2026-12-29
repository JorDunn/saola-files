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
        marked("a\u{200E}\u{200F}\u{2066}b.txt", "a\u{FFFD}b.txt"),
        marked("in\u{200B}voice.pdf", "invoice.pdf"),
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

#[test]
fn the_rename_field_keeps_the_real_name() {
    for view in ["list", "grid"] {
        let name = OsString::from("c \u{202E}gnp.exe");
        let mut screen = listing(view, "paper", std::slice::from_ref(&name));
        in_view(&mut screen.app, dirview::Message::Action(Action::SelectAll));
        in_view(&mut screen.app, dirview::Message::Action(Action::Rename));
        let view = screen.app.focused_view().expect("a view");
        let rename = view.rename_state().expect("a field");
        assert_eq!(rename.original, name);
        assert_eq!(OsStr::new(&rename.buffer), name);
        assert_eq!(view.selected_entries()[0].name, name);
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
