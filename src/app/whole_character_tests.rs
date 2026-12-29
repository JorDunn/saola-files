//! A long name that is shortened in the file list or the Trash is cut between
//! what a person sees as characters, never inside one.

use std::ffi::OsString;

use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
use skidbladnir::core::fs::trash;
use skidbladnir::core::vfs::Location;
use skidbladnir::ui::{dirview, trashview};
use skidbladnir::{cli, config, core};

use super::test_support::Screen;
use super::{App, Message, directory_message};

/// Tall enough that every row is on screen.
const HEIGHT: f32 = 3000.0;
const WIDTHS: [f32; 4] = [700.0, 850.0, 1000.0, 1300.0];
/// How many times a name repeats its piece.
const REPEATS: usize = 200;

/// One whole character each, of several code points.
const PIECES: [&str; 6] = [
    "👩\u{200D}👩\u{200D}👧",
    "🇸🇪",
    "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}",
    "e\u{301}\u{302}\u{323}",
    "क\u{94D}षि",
    "ש\u{5C1}\u{5BC}\u{5B8}",
];

/// Names whose cut falls at different places within a piece: each with the
/// plain letters in front of its repeated piece, and the piece.
fn names() -> Vec<(String, &'static str)> {
    let mut names = Vec::new();
    for (n, piece) in PIECES.into_iter().enumerate() {
        for shift in 0..6 {
            names.push((format!("q{n}{shift}{}", "x".repeat(shift)), piece));
        }
    }
    names
}

fn app() -> App {
    App::new(
        config::Config::parse("view = \"list\"\n").expect("valid TOML"),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0
}

/// Fails unless `shown` is `start`, then whole pieces, up to its "…".
#[track_caller]
fn assert_whole(shown: &str, start: &str, piece: &str, when: &str) {
    let Some(head) = shown.strip_suffix('…') else {
        panic!("{when}: {shown:?} is not shortened");
    };
    match head.strip_prefix(start) {
        Some(rest) => {
            let whole = piece.repeat(rest.len() / piece.len());
            assert_eq!(rest, whole, "{when}: {shown:?}");
        }
        // Cut within the plain letters.
        None => assert!(start.starts_with(head), "{when}: {shown:?}"),
    }
}

/// The one text that starts as `start` does, up to the two digits that tell
/// its name from the others.
#[track_caller]
fn row(texts: &[String], start: &str, when: &str) -> String {
    let digits = start.find(|c: char| c.is_ascii_digit()).unwrap_or_default();
    let mark: String = start.chars().take(digits + 2).collect();
    let found = texts.iter().find(|text| text.starts_with(&mark));
    found
        .unwrap_or_else(|| panic!("{when}: no {mark:?} in {texts:?}"))
        .clone()
}

fn texts(screen: &mut Screen, prefix: &str) -> Vec<String> {
    let found = screen.texts_starting(prefix);
    found.into_iter().map(|(_, text)| text).collect()
}

#[test]
fn the_list_shortens_names_between_whole_characters() {
    let entries = names()
        .into_iter()
        .map(|(start, piece)| FileEntry {
            name: OsString::from(format!("{start}{}", piece.repeat(REPEATS))),
            kind: EntryKind::File,
            size: 1,
            modified: None,
            is_symlink: false,
            mode: None,
        })
        .collect();
    let mut app = app();
    let id = app.focused;
    let folder = Location::local("/nonexistent-289");
    let listed = dirview::Message::TargetResolved(folder, None, Ok(entries));
    let _ = app.update(directory_message((id, listed)));
    let mut screen = Screen::new(app, WIDTHS[0], HEIGHT);
    for width in WIDTHS {
        screen.resize(width, HEIGHT);
        let texts = texts(&mut screen, "q");
        for (start, piece) in names() {
            let when = format!("{width} px");
            assert_whole(&row(&texts, &start, &when), &start, piece, &when);
        }
    }
}

#[test]
fn the_trash_shortens_names_and_paths_between_whole_characters() {
    // Items of a trash of the test's own lend their ids, one each.
    let folder = crate::test_dir::TestDir::new("whole-characters");
    let home = folder.join("Trash");
    for dir in ["files", "info"] {
        std::fs::create_dir_all(home.join(dir)).expect("a trash folder");
    }
    for n in 0..names().len() {
        std::fs::write(home.join(format!("files/{n:02}")), b"x").expect("a file");
        std::fs::write(
            home.join(format!("info/{n:02}.trashinfo")),
            "[Trash Info]\nPath=/a\nDeletionDate=2026-12-28T10:30:00\n",
        )
        .expect("its record");
    }
    let mut items = trash::list_from(&home).expect("listed");
    assert_eq!(items.len(), names().len());
    for (item, (start, piece)) in items.iter_mut().zip(names()) {
        item.original_path = format!("/{start}{}", piece.repeat(REPEATS)).into();
    }
    let mut app = app();
    app.trash_active = true;
    let _ = app.update(Message::Trash(trashview::Message::Loaded(Ok(items))));
    let mut screen = Screen::new(app, WIDTHS[0], HEIGHT);
    // Only the widths that show the rows in columns shorten anything.
    let mut in_columns = 0;
    for width in WIDTHS {
        screen.resize(width, HEIGHT);
        let names_shown = texts(&mut screen, "q");
        if names_shown.iter().all(|name| !name.ends_with('…')) {
            continue;
        }
        in_columns += 1;
        let paths_shown = texts(&mut screen, "/q");
        for (start, piece) in names() {
            let when = format!("{width} px");
            assert_whole(&row(&names_shown, &start, &when), &start, piece, &when);
            let start = format!("/{start}");
            assert_whole(&row(&paths_shown, &start, &when), &start, piece, &when);
        }
    }
    assert!(in_columns > 1, "no width had the rows in columns");
}
