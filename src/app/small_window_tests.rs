//! Words read whole in small windows: a refused name's reason, in both views
//! (with the field in sight and nothing else moved), and the undo notice.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use iced::futures::StreamExt;
use iced::{Event, Rectangle, Task, mouse};
use iced_test::runtime::{Action, task};

use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
use skidbladnir::core::vfs::{Location, VfsError};
use skidbladnir::keymap::Action as Key;
use skidbladnir::ui::dialogs::undo_toast::Toast;
use skidbladnir::ui::dirview;
use skidbladnir::ui::explorer;
use skidbladnir::{cli, config, core, tr};

use super::test_support::Screen;
use super::{App, Message, directory_message, directory_task};

/// Small windows and the usual one.
const SIZES: [(f32, f32); 4] = [
    (420.0, 360.0),
    (520.0, 480.0),
    (640.0, 700.0),
    (1100.0, 720.0),
];

/// The listing's place among the scrollables: after the sidebar's and the
/// breadcrumbs'.
const LISTING: usize = 2;

/// A folder of the test's own, removed when it ends.
struct Folder {
    root: PathBuf,
    /// The folder shown: `root`, or a deep one inside it.
    shown: PathBuf,
}

impl Folder {
    fn new(deep: usize) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("skidbladnir-reason-{}-{n}", std::process::id()));
        let shown = (0..deep).fold(root.clone(), |path, n| path.join(format!("folder-{n:02}")));
        std::fs::create_dir_all(&shown).expect("scratch folder");
        Folder { root, shown }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.shown, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn name(n: usize) -> String {
    format!("file-{n:02}")
}

fn screen(view: &str, folder: &Path, files: usize, (width, height): (f32, f32)) -> Screen {
    let contents = format!("view = \"{view}\"\n");
    let mut app = App::new(
        config::Config::parse(&contents).expect("valid TOML"),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0;
    let entries = (0..files)
        .map(|n| {
            std::fs::write(folder.join(name(n)), b"x").expect("a file");
            FileEntry {
                name: name(n).into(),
                kind: EntryKind::File,
                size: 1,
                modified: None,
                is_symlink: false,
                mode: None,
            }
        })
        .collect();
    let id = app.focused;
    let _ = app.update(directory_message((
        id,
        dirview::Message::TargetResolved(Location::local(folder), None, Ok(entries)),
    )));
    Screen::new(app, width, height)
}

fn send(screen: &mut Screen, message: dirview::Message) {
    let id = screen.app.focused;
    screen.update(directory_message((id, message)));
}

/// Opens the name field on file `n`.
fn rename(screen: &mut Screen, n: usize) {
    send(screen, dirview::Message::RowClicked(n));
    // The field of a row that isn't drawn could not take the focus.
    let view = screen.app.focused_view().expect("a view");
    let show = view.show_cursor();
    screen.run(directory_task(screen.app.focused, show));
    screen.draw_again();
    send(screen, dirview::Message::Action(Key::Rename));
    screen.draw_again();
}

/// Scrolls until the open field ends where the listing does: the place where
/// a line that takes height from the listing would cut it off.
fn to_bottom_edge(screen: &mut Screen) {
    let listing = screen.scroll_bounds()[LISTING];
    let field = screen.focused_bounds().expect("a field");
    let offset = screen.scroll_offsets()[LISTING];
    let by = field.y + field.height - offset - (listing.y + listing.height);
    screen.move_to(listing.center());
    screen.event(Event::Mouse(mouse::Event::WheelScrolled {
        delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -by },
    }));
    screen.leave();
    let moved = screen.scroll_offsets()[LISTING] - offset;
    assert!((moved - by).abs() < 1.0, "scrolled {moved}, not {by}");
}

/// Types `typed` and presses Enter. A rename that is sent runs to its end;
/// `answer` may replace what the backend said.
fn enter(screen: &mut Screen, typed: &str, answer: Option<VfsError>) {
    send(screen, dirview::Message::RenameChanged(typed.to_owned()));
    let id = screen.app.focused;
    let task = screen
        .app
        .update(directory_message((id, dirview::Message::RenameSubmitted)));
    for mut message in finish(task) {
        if let Some(answer) = &answer
            && let Message::FileWorkEnded(_, ended) = &mut message
            && let Message::Explorer(explorer::Message::Directory(
                _,
                dirview::Message::RenameResult(_, result),
            )) = &mut **ended
        {
            *result = Err(answer.clone());
        }
        screen.update(message);
    }
    screen.draw_again();
}

/// What a task says, waiting for the work in it.
fn finish(task: Task<Message>) -> Vec<Message> {
    let Some(stream) = task::into_stream(task) else {
        return Vec::new();
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(
            stream
                .filter_map(|action| async move {
                    match action {
                        Action::Output(message) => Some(message),
                        _ => None,
                    }
                })
                .collect(),
        )
}

fn overlap(a: Rectangle, b: Rectangle) -> bool {
    a.intersection(&b)
        .is_some_and(|both| both.width > 0.5 && both.height > 0.5)
}

/// The field is whole inside the listing, and the reason is clear of it.
fn assert_field_clear(screen: &mut Screen, reason: &str, when: &str) {
    let listing = screen.scroll_bounds()[LISTING];
    let offset = screen.scroll_offsets()[LISTING];
    let mut field = screen
        .focused_bounds()
        .unwrap_or_else(|| panic!("{when}: no field"));
    field.y -= offset;
    assert!(
        field.y >= listing.y - 0.5 && field.y + field.height <= listing.y + listing.height + 0.5,
        "{when}: the field {field:?} is cut off by {listing:?}"
    );
    let words = screen.text_bounds(reason).expect("the reason");
    assert!(
        !overlap(words, field),
        "{when}: the reason covers the field"
    );
    assert!(
        words.y >= listing.y + listing.height - 0.5,
        "{when}: the reason {words:?} covers the grid {listing:?}"
    );
}

/// Every reason the app words itself, and the longest ones a disk or a server
/// gives, also a third longer, as a translation can be.
fn reasons() -> Vec<String> {
    let at = || "sftp://somebody@files.example.invalid/srv/shared/projects/report".to_owned();
    let mut all: Vec<String> = [
        VfsError::NotFound { location: at() },
        VfsError::PermissionDenied { location: at() },
        VfsError::Unsupported {
            operation: tr!("vfs-operation-other"),
        },
        VfsError::PathTooLong,
        VfsError::Unavailable {
            message: tr!("sftp-connection-lost", location = at()),
        },
        VfsError::Other {
            message: tr!("sftp-name-not-exact"),
        },
        VfsError::Other {
            message: "Read-only file system (os error 30)".to_owned(),
        },
    ]
    .iter()
    .map(VfsError::to_string)
    .collect();
    all.push(tr!("dirview-rename-invalid"));
    all.push(tr!("dirview-rename-taken"));
    let longer: Vec<String> = all
        .iter()
        .map(|reason| {
            let third: String = reason.chars().take(reason.chars().count() / 3).collect();
            format!("{reason} {third}")
        })
        .collect();
    all.extend(longer);
    all
}

#[test]
fn a_long_name_leaves_the_undo_button_in_the_notice() {
    let folder = Folder::new(0);
    let label = tr!(
        "undo-label-renamed",
        name = "quarterly report of the northern region, final version ".repeat(4) + ".odt"
    );
    for size in SIZES {
        let mut screen = screen("list", &folder.shown, 3, size);
        let now = std::time::Instant::now();
        screen.app.undo_toast = Some(Toast::new(label.clone(), now));
        screen.draw_again();
        let alone = {
            screen.resize(2000.0, size.1);
            let width = screen.text_bounds(&tr!("undo-button")).expect("Undo").width;
            screen.resize(size.0, size.1);
            width
        };
        let undo = screen.text_bounds(&tr!("undo-button")).expect("Undo");
        assert_eq!(undo.width, alone, "{size:?}: the button is squeezed");
        let words = screen.find_starting("Renamed").expect("the notice");
        assert!(!overlap(words, undo), "{size:?}");
        // Two lines at most: the strip has room for no more.
        assert!(words.height < 40.0, "{size:?}: {words:?}");
    }
}

#[test]
fn grid_shows_every_reason_whole_under_the_grid() {
    let folder = Folder::new(0);
    for size in [(520.0, 480.0), (1100.0, 720.0)] {
        let mut screen = screen("grid", &folder.shown, 3, size);
        rename(&mut screen, 1);
        for (n, reason) in reasons().into_iter().enumerate() {
            let when = format!("{size:?}, {reason:?}");
            let typed = format!("new-{n}");
            let answer = VfsError::Other {
                message: reason.clone(),
            };
            enter(&mut screen, &typed, Some(answer));
            // The rename itself was run; put the name back.
            let _ = std::fs::rename(folder.shown.join(&typed), folder.shown.join(name(1)));
            let ground = screen.app.theme.palette.paper;
            screen.assert_readable(&reason, saola_theme::ColorExt::into_iced(ground), &when);
            assert_field_clear(&mut screen, &reason, &when);
        }
    }
}

#[test]
fn grid_says_the_name_is_taken_or_invalid_at_every_window_size() {
    let folder = Folder::new(0);
    for size in SIZES {
        let mut screen = screen("grid", &folder.shown, 30, size);
        rename(&mut screen, 0);
        for (typed, reason) in [
            (name(2), tr!("dirview-rename-taken")),
            ("a/b".to_owned(), tr!("dirview-rename-invalid")),
        ] {
            let when = format!("{size:?}, {reason:?}");
            enter(&mut screen, &typed, None);
            let ground = screen.app.theme.palette.paper;
            screen.assert_readable(&reason, saola_theme::ColorExt::into_iced(ground), &when);
            assert_field_clear(&mut screen, &reason, &when);
        }
    }
}

#[test]
fn list_shows_every_reason_whole_under_a_long_list() {
    let folder = Folder::new(0);
    // Forty files, so the list has its scrollbar.
    for size in [(420.0, 480.0), (1100.0, 720.0)] {
        let mut screen = screen("list", &folder.shown, 40, size);
        rename(&mut screen, 1);
        for (n, reason) in reasons().into_iter().enumerate() {
            let when = format!("{size:?}, {reason:?}");
            let typed = format!("new-{n}");
            let answer = VfsError::Other {
                message: reason.clone(),
            };
            enter(&mut screen, &typed, Some(answer));
            let _ = std::fs::rename(folder.shown.join(&typed), folder.shown.join(name(1)));
            let ground = screen.app.theme.palette.paper;
            screen.assert_readable(&reason, saola_theme::ColorExt::into_iced(ground), &when);
            let listing = screen.scroll_bounds()[LISTING];
            let words = screen.text_bounds(&reason).expect("the reason");
            assert!(
                words.y >= listing.y + listing.height - 0.5,
                "{when}: the reason {words:?} covers the list {listing:?}"
            );
        }
    }
}

/// Where the tiles other than the renamed one are drawn.
fn tiles(screen: &mut Screen) -> (Vec<Option<Rectangle>>, Vec<f32>) {
    let found = (1..6).map(|n| screen.text_bounds(&name(n))).collect();
    // Not the reason's own scrollable, which comes after the listing's.
    (found, screen.scroll_offsets()[..=LISTING].to_vec())
}

#[test]
fn the_reason_moves_no_tile_and_keeps_the_scroll_and_the_focus() {
    let folder = Folder::new(0);
    let mut screen = screen("grid", &folder.shown, 60, (640.0, 700.0));
    rename(&mut screen, 0);
    let before = tiles(&mut screen);

    enter(&mut screen, "a/b", None);
    assert!(screen.text_bounds(&tr!("dirview-rename-invalid")).is_some());
    assert_eq!(tiles(&mut screen), before);
    assert_eq!(
        screen.focused_field(),
        Some(iced::advanced::widget::Id::new(dirview::RENAME_INPUT_ID))
    );

    send(&mut screen, dirview::Message::RenameChanged("a".to_owned()));
    assert!(screen.text_bounds(&tr!("dirview-rename-invalid")).is_none());
    assert_eq!(tiles(&mut screen), before);
}

#[test]
fn a_field_at_the_bottom_edge_stays_whole_under_a_long_path() {
    // A path of some 300 characters, and a folder that may not be written.
    let folder = Folder::new(30);
    for size in SIZES {
        let mut screen = screen("grid", &folder.shown, 60, size);
        rename(&mut screen, 30);
        to_bottom_edge(&mut screen);
        std::fs::set_permissions(&folder.shown, std::fs::Permissions::from_mode(0o555))
            .expect("a locked folder");
        enter(&mut screen, "new", None);
        std::fs::set_permissions(&folder.shown, std::fs::Permissions::from_mode(0o755))
            .expect("unlocked again");
        let reason = VfsError::PermissionDenied {
            location: folder.shown.join(name(30)).display().to_string(),
        }
        .to_string();
        assert_field_clear(&mut screen, &reason, &format!("{size:?}"));
    }
}

#[test]
fn a_field_at_the_bottom_edge_stays_whole_when_no_rename_is_sent() {
    let folder = Folder::new(0);
    // At 420 px a list row has no room for the name field at all.
    let grid = SIZES.map(|size| ("grid", size));
    let list = [(640.0, 700.0), (1100.0, 720.0)].map(|size| ("list", size));
    for (view, size) in grid.into_iter().chain(list) {
        let mut screen = screen(view, &folder.shown, 60, size);
        rename(&mut screen, 30);
        to_bottom_edge(&mut screen);
        enter(&mut screen, "a/b", None);
        let reason = tr!("dirview-rename-invalid");
        assert_field_clear(&mut screen, &reason, &format!("{view}, {size:?}"));
    }
}
