//! Words read whole in small windows: a refused name's reason on its card
//! beside the field, in both views, and the undo notice.

use crate::test_dir::TestDir;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use iced::advanced::text::{Paragraph as _, Renderer};
use iced::futures::StreamExt;
use iced::widget::text::{LineHeight, Shaping, Wrapping};
use iced::{Event, Pixels, Rectangle, Size, Task, mouse};
use iced_test::runtime::{Action, task};
use midgard::{Theme, convert};

use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
use skidbladnir::core::fs::ops;
use skidbladnir::core::fs::undo::UndoEntry;
use skidbladnir::core::fs::undo_told::Told;
use skidbladnir::core::vfs::{Location, VfsError};
use skidbladnir::keymap::Action as Key;
use skidbladnir::ui::dialogs::undo_toast::Toast;
use skidbladnir::ui::dirview;
use skidbladnir::ui::explorer;
use skidbladnir::{cli, config, core, tr};

use super::test_support::Screen;
use super::{App, MIN_WINDOW_SIZE, Message, directory_message, directory_task};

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
    _root: TestDir,
    /// The folder shown: `root`, or a deep one inside it.
    shown: PathBuf,
}

impl Folder {
    fn new(deep: usize) -> Self {
        let root = TestDir::new("reason");
        let shown = (0..deep).fold(root.to_path_buf(), |path, n| {
            path.join(format!("folder-{n:02}"))
        });
        std::fs::create_dir_all(&shown).expect("scratch folder");
        Folder { _root: root, shown }
    }
}

fn name(n: usize) -> String {
    format!("file-{n:02}")
}

fn screen(view: &str, folder: &Path, files: usize, size: (f32, f32)) -> Screen {
    let names: Vec<_> = (0..files).map(|n| name(n).into()).collect();
    screen_of(view, folder, &names, size)
}

/// [`screen`] with the names of the files given.
fn screen_of(view: &str, folder: &Path, names: &[OsString], (width, height): (f32, f32)) -> Screen {
    let contents = format!("view = \"{view}\"\n");
    let mut app = App::new(
        config::Config::parse(&contents).expect("valid TOML"),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0;
    let entries = names
        .iter()
        .map(|name| {
            std::fs::write(folder.join(name), b"x").expect("a file");
            FileEntry {
                name: name.clone(),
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

/// Scrolls the listing down by `by`, with the wheel over it.
fn wheel(screen: &mut Screen, by: f32) {
    let listing = screen.scroll_bounds()[LISTING];
    screen.move_to(listing.center());
    screen.event(Event::Mouse(mouse::Event::WheelScrolled {
        delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -by },
    }));
    screen.leave();
}

/// Where the field is on screen, and where the listing is.
fn field_and_listing(screen: &mut Screen) -> (Rectangle, Rectangle) {
    let listing = screen.scroll_bounds()[LISTING];
    let mut field = screen
        .field_bounds(dirview::RENAME_INPUT_ID)
        .expect("a field");
    field.y -= screen.scroll_offsets()[LISTING];
    (field, listing)
}

/// Scrolls until the field ends where the listing does.
fn to_bottom_edge(screen: &mut Screen) {
    let (field, listing) = field_and_listing(screen);
    wheel(
        screen,
        field.y + field.height - (listing.y + listing.height),
    );
}

/// What a card may be drawn over: the scrolled listing, and in a list its
/// column header.
fn card_area(screen: &mut Screen, view: &str) -> Rectangle {
    let mut area = screen.scroll_bounds()[LISTING];
    if view == "list" {
        let header = screen.app.theme.sizes.list_row;
        area.y -= header;
        area.height += header;
    }
    area
}

/// The words on the card as drawn, and where they are on screen.
fn card(screen: &mut Screen) -> Option<(Rectangle, String)> {
    let (mut words, text) = screen.drawn_text(dirview::NOTE_ID)?;
    words.y -= screen.scroll_offsets()[LISTING];
    Some((words, text))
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

fn inside(inner: Rectangle, outer: Rectangle) -> bool {
    inner.x >= outer.x - 0.5
        && inner.y >= outer.y - 0.5
        && inner.x + inner.width <= outer.x + outer.width + 0.5
        && inner.y + inner.height <= outer.y + outer.height + 0.5
}

/// The card is whole, clear of the field and next to it: inside the listing,
/// unless no side of the field has room for it there.
fn assert_beside(screen: &mut Screen, view: &str, when: &str) {
    let (field, _) = field_and_listing(screen);
    let mut area = card_area(screen, view);
    let (words, text) = card(screen).unwrap_or_else(|| panic!("{when}: no card"));
    if !inside(words, area) {
        assert!(
            !room_in_listing(screen, view, &text),
            "{when}: {words:?} left {area:?} with room in it"
        );
        area = explorer_area(screen, view);
    }
    assert!(
        inside(words, area),
        "{when}: {text:?} at {words:?} is cut off by {area:?}"
    );
    assert!(!overlap(words, field), "{when}: the card covers the field");
    // In a list the card keeps off the whole row, which is some taller.
    let away = (words.y - (field.y + field.height)).max(field.y - (words.y + words.height));
    assert!(away <= 24.0, "{when}: {away} px from the field");
}

/// What an open field says about a name that is not text.
fn warning() -> String {
    tr!("dirview-rename-inexact")
}

/// Every reason the app words itself, the longest ones a disk or a server
/// gives about an item at `at`, and the warning about an unusual name.
fn reasons(at: &str) -> Vec<String> {
    let at = || at.to_owned();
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
    all.push(warning());
    all
}

/// The same, each a third longer, as a translation can be.
fn longer(reasons: &[String]) -> Vec<String> {
    reasons
        .iter()
        .map(|reason| {
            let third: String = reason.chars().take(reason.chars().count() / 3).collect();
            format!("{reason} {third}")
        })
        .collect()
}

/// Whether `shown` is `reason`, perhaps with the middle of its path left out.
fn says(shown: &str, reason: &str, folder: &Path) -> bool {
    let folder = folder.display().to_string();
    match reason.split_once(&folder) {
        Some((before, after)) => shown.starts_with(before) && shown.ends_with(after),
        None => shown == reason,
    }
}

/// Refuses a rename of file 1 with every reason and checks each card, with
/// the field in the first row or at the bottom edge.
fn assert_each_whole(view: &str, size: (f32, f32), at_edge: bool, third_longer: bool) {
    let folder = Folder::new(0);
    // Forty files, so the listing has its scrollbar.
    let file = if at_edge { 30 } else { 0 };
    let mut screen = screen(view, &folder.shown, 40, size);
    rename(&mut screen, file);
    if at_edge {
        to_bottom_edge(&mut screen);
    }
    let mut all = reasons(&folder.shown.join(name(file)).display().to_string());
    if third_longer {
        all.extend(longer(&all));
    }
    for (n, reason) in all.iter().enumerate() {
        let typed = format!("new-{n}");
        let answer = VfsError::Other {
            message: reason.clone(),
        };
        enter(&mut screen, &typed, Some(answer));
        // The rename itself was run; put the name back.
        let _ = std::fs::rename(folder.shown.join(&typed), folder.shown.join(name(file)));
        let (_, text) = card(&mut screen).expect("a card");
        assert!(
            says(&text, reason, &folder.shown),
            "{text:?} for {reason:?}"
        );
        let when = format!("{view}, {size:?}: {reason:?}");
        assert_as_whole_as_the_room_allows(&mut screen, view, &when);
    }
}

#[test]
fn every_reason_is_whole_on_its_card() {
    for view in ["grid", "list"] {
        for size in [(640.0, 480.0), (1100.0, 720.0)] {
            assert_each_whole(view, size, false, true);
        }
    }
}

#[test]
fn every_reason_is_whole_in_a_window_420_by_360() {
    for view in ["grid", "list"] {
        assert_each_whole(view, (420.0, 360.0), false, false);
    }
    // At the bottom edge the card goes above the field.
    for view in ["grid", "list"] {
        assert_each_whole(view, (420.0, 360.0), true, false);
    }
}

/// Where there is the least room: the field half way down a small window,
/// and a little above and below that. A long text can have more lines than
/// either side of the field holds, and how many depends on the fonts of the
/// machine. So what is checked is where the card goes: a text is whole if a
/// side has room for it, and otherwise loses only its end, on the larger side.
#[test]
fn a_field_in_the_middle_of_a_small_window_loses_only_what_has_no_room() {
    for view in ["grid", "list"] {
        for off_middle in [0.0, -18.0, 18.0] {
            let folder = Folder::new(0);
            let mut screen = screen(view, &folder.shown, 40, (420.0, 360.0));
            rename(&mut screen, 30);
            to_bottom_edge(&mut screen);
            let (field, listing) = field_and_listing(&mut screen);
            wheel(
                &mut screen,
                field.center_y() - listing.center_y() + off_middle,
            );
            let all = reasons(&folder.shown.join(name(30)).display().to_string());
            for (n, reason) in all.iter().enumerate() {
                let answer = VfsError::Other {
                    message: reason.clone(),
                };
                let typed = format!("new-{n}");
                enter(&mut screen, &typed, Some(answer));
                let _ = std::fs::rename(folder.shown.join(&typed), folder.shown.join(name(30)));
                let when = format!("{view}, {off_middle} off the middle: {reason:?}");
                assert_as_whole_as_the_room_allows(&mut screen, view, &when);
            }
        }
    }
}

/// The card is clear of what it is about and inside the listing from side to
/// side, its first line is in sight, and its end is cut off only if neither
/// side has room for all of it. It leaves the listing only when no side of
/// the field has room for it there.
fn assert_as_whole_as_the_room_allows(screen: &mut Screen, view: &str, when: &str) {
    let sizes = &screen.app.theme.sizes;
    // The card's padding above and below, and its distance from the field.
    let (pad, gap) = (sizes.pill_gap / 4.0, sizes.pill_gap / 4.0);
    let (row, side_pad, clear) = (sizes.list_row, sizes.pill_gap, sizes.grid_tile_gap);
    let (mut anchor, _) = field_and_listing(screen);
    // In a list the card keeps off the whole row, not only the field.
    if view == "list" {
        anchor.y = anchor.center_y() - row / 2.0;
        anchor.height = row;
    }
    let mut area = card_area(screen, view);
    let (words, text) = card(screen).unwrap_or_else(|| panic!("{when}: no card"));
    if !inside(words, area) {
        assert!(
            !room_in_listing(screen, view, &text),
            "{when}: {words:?} left {area:?} with room in it"
        );
        area = explorer_area(screen, view);
    }
    let at = format!("{when}: {words:?} by {anchor:?} in {area:?}");

    assert!(words.x >= area.x - 0.5, "{at}: cut at the left");
    let right = area.x + area.width;
    assert!(
        words.x + words.width <= right + 0.5,
        "{at}: cut at the right"
    );
    assert!(
        words.y >= area.y - 0.5,
        "{at}: the first line is out of sight"
    );

    let above = anchor.y - gap - area.y;
    let below = area.y + area.height - (anchor.y + anchor.height + gap);
    let is_below = words.y >= anchor.y + anchor.height;
    if inside(words, area) && !overlap(words, anchor) {
        let away = if is_below {
            words.y - (anchor.y + anchor.height)
        } else {
            anchor.y - (words.y + words.height)
        };
        assert!(away <= gap + pad + 1.0, "{at}: {away} px from the field");
        return;
    }
    // Cut off. What is past its side of the field is not painted.
    let needs = words.height + 2.0 * pad;
    assert!(needs > above.max(below) + 0.5, "{at}: a side had room");
    let (taken, other) = if is_below {
        (below, above)
    } else {
        (above, below)
    };
    assert!(taken >= other - 1.0, "{at}: not on the larger side");
    if !is_below {
        assert!(words.y <= area.y + pad + 1.0, "{at}: room left unused");
    }
    // The height the text needs is laid out here: a card that is too narrow
    // or has lines too tall can't show by its own size that it has no room.
    let widest = area.width - gap - clear - 2.0 * side_pad;
    let needed = height_at(&screen.app.theme, &text, widest);
    assert!(
        words.height <= needed + 0.5,
        "{at}: taller than the {needed} its text needs"
    );
}

/// Whether a side of the open field has room for a card saying `text` inside
/// the listing.
fn room_in_listing(screen: &mut Screen, view: &str, text: &str) -> bool {
    let (mut anchor, _) = field_and_listing(screen);
    let sizes = &screen.app.theme.sizes;
    // In a list the card keeps off the whole row, not only the field.
    if view == "list" {
        anchor.y = anchor.center_y() - sizes.list_row / 2.0;
        anchor.height = sizes.list_row;
    }
    let (pad, gap) = (sizes.pill_gap / 4.0, sizes.pill_gap / 4.0);
    let (side_pad, clear) = (sizes.pill_gap, sizes.grid_tile_gap);
    let area = card_area(screen, view);
    let above = anchor.y - gap - area.y;
    let below = area.y + area.height - (anchor.y + anchor.height + gap);
    let widest = area.width - gap - clear - 2.0 * side_pad;
    height_at(&screen.app.theme, text, widest) + 2.0 * pad <= above.max(below) + 0.5
}

/// How high `text` is when wrapped to `width` in the face of the card.
fn height_at(theme: &Theme, text: &str, width: f32) -> f32 {
    type Paragraph = <iced::Renderer as Renderer>::Paragraph;
    let words = iced::advanced::text::Text {
        content: text,
        bounds: Size::new(width, f32::INFINITY),
        size: Pixels(theme.typography.roles.secondary.size),
        line_height: LineHeight::default(),
        font: convert::ui_font_regular(theme),
        align_x: iced::advanced::text::Alignment::Default,
        align_y: iced::alignment::Vertical::Top,
        shaping: Shaping::Advanced,
        wrapping: Wrapping::WordOrGlyph,
    };
    Paragraph::with_text(words).min_height()
}

/// The warning about a name that is not text is on the card as soon as the
/// field opens, whole, and a refused name takes its place until the next
/// change.
#[test]
fn an_unusual_name_is_warned_about_on_the_card_in_both_views() {
    let odd = OsString::from_vec(b"caf\xe9.txt".to_vec());
    for view in ["grid", "list"] {
        for size in [(420.0, 360.0), (640.0, 480.0), (1100.0, 720.0)] {
            let when = format!("{view}, {size:?}");
            let folder = Folder::new(0);
            let mut screen = screen_of(view, &folder.shown, std::slice::from_ref(&odd), size);
            rename(&mut screen, 0);
            let (_, text) = card(&mut screen).unwrap_or_else(|| panic!("{when}: no card"));
            assert_eq!(text, warning(), "{when}");
            assert_beside(&mut screen, view, &when);

            enter(&mut screen, "a/b", None);
            let (_, text) = card(&mut screen).expect("a card");
            assert_eq!(text, tr!("dirview-rename-invalid"), "{when}");
            send(&mut screen, dirview::Message::RenameChanged("a".to_owned()));
            let (_, text) = card(&mut screen).expect("a card");
            assert_eq!(text, warning(), "{when}");
        }
    }
}

/// Where a card may be when the listing has no room for it: the explorer,
/// from under the window's title bar, over the toolbar and the sidebar.
fn explorer_area(screen: &mut Screen, view: &str) -> Rectangle {
    let area = card_area(screen, view);
    let sizes = &screen.app.theme.sizes;
    let (gap, toolbar) = (sizes.island_gap, sizes.window_header);
    Rectangle {
        x: gap,
        y: area.y - gap - toolbar,
        width: area.x + area.width - gap,
        height: area.y + area.height - (area.y - gap - toolbar),
    }
}

/// Which fonts a machine has decides how many lines a card takes, so a card
/// a line or more taller than the tallest the warning alone makes must be
/// whole in the lowest windows too.
#[test]
fn a_taller_card_is_whole_in_a_low_window() {
    let taller = longer(&[warning()]).pop().expect("a reason");
    for view in ["grid", "list"] {
        for size in [
            (420.0, 360.0),
            (MIN_WINDOW_SIZE.width, MIN_WINDOW_SIZE.height),
        ] {
            for row in ["first", "middle", "last"] {
                let when = format!("{view}, {size:?}, the {row} row");
                let folder = Folder::new(0);
                let mut screen = screen(view, &folder.shown, 40, size);
                let file = if row == "first" { 0 } else { 30 };
                rename(&mut screen, file);
                if row != "first" {
                    to_bottom_edge(&mut screen);
                }
                if row == "middle" {
                    let (field, listing) = field_and_listing(&mut screen);
                    wheel(&mut screen, field.center_y() - listing.center_y());
                }
                let answer = VfsError::Other {
                    message: taller.clone(),
                };
                enter(&mut screen, "new", Some(answer));
                let _ = std::fs::rename(folder.shown.join("new"), folder.shown.join(name(file)));

                let (field, _) = field_and_listing(&mut screen);
                let area = explorer_area(&mut screen, view);
                let (words, text) = card(&mut screen).expect("a card");
                assert_eq!(text, taller, "{when}");
                assert!(
                    inside(words, area),
                    "{when}: {words:?} is cut off by {area:?}"
                );
                assert!(!overlap(words, field), "{when}: the card covers the field");
                let away =
                    (words.y - (field.y + field.height)).max(field.y - (words.y + words.height));
                assert!(away <= 24.0, "{when}: {away} px from the field");
            }
        }
    }
}

#[test]
fn a_name_that_holds_the_replacement_character_has_no_card() {
    let real = OsString::from("caf\u{FFFD}.txt");
    for view in ["grid", "list"] {
        let folder = Folder::new(0);
        let names = std::slice::from_ref(&real);
        let mut screen = screen_of(view, &folder.shown, names, (640.0, 480.0));
        rename(&mut screen, 0);
        assert!(screen.focused_bounds().is_some(), "{view}");
        assert!(card(&mut screen).is_none(), "{view}");
    }
}

/// A card too tall for the room above the field is cut off there, and is
/// not painted on over the field's row.
#[test]
fn a_card_that_is_cut_off_does_not_paint_over_the_field_row() {
    for view in ["grid", "list"] {
        let folder = Folder::new(0);
        let mut screen = screen(view, &folder.shown, 40, (420.0, 360.0));
        rename(&mut screen, 30);
        to_bottom_edge(&mut screen);
        let answer = VfsError::Other {
            message: vec![warning(); 12].join(" "),
        };
        enter(&mut screen, "new", Some(answer));
        let _ = std::fs::rename(folder.shown.join("new"), folder.shown.join(name(30)));

        let (field, listing) = field_and_listing(&mut screen);
        let (words, _) = card(&mut screen).expect("a card");
        assert!(words.y < field.y, "{view}: the card is above");
        assert!(words.y + words.height > field.y, "{view}: and cut off");
        let row = if view == "list" {
            let height = screen.app.theme.sizes.list_row;
            Rectangle {
                y: field.center_y() - height / 2.0,
                height,
                ..field
            }
        } else {
            field
        };
        // What is beside the field in its row. The field itself changes
        // with its caret.
        let beside = [
            (listing.x, field.x - 1.0),
            (field.x + field.width + 1.0, listing.x + listing.width),
        ]
        .map(|(left, right)| Rectangle {
            x: left,
            width: (right - left).max(0.0),
            ..row
        });
        let drawn = |screen: &mut Screen| {
            beside
                .into_iter()
                .filter(|part| part.width >= 1.0)
                .flat_map(|part| screen.pixels(part))
                .collect::<Vec<_>>()
        };
        let under_the_card = drawn(&mut screen);
        // The same field without a reason, so without a card.
        send(
            &mut screen,
            dirview::Message::RenameChanged("new".to_owned()),
        );
        assert!(card(&mut screen).is_none(), "{view}");
        // The card's shadow may lie over the row: the software renderer of
        // the tests does not clip shadows. It only darkens a little, while
        // the card itself and its words change a pixel far more.
        let most = drawn(&mut screen)
            .iter()
            .zip(&under_the_card)
            .map(|(without, with)| without.abs_diff(*with))
            .max();
        assert!(most.is_some_and(|most| most <= 80), "{view}: {most:?}");
    }
}

#[test]
fn the_server_name_reason_is_short_enough_for_a_small_window() {
    let reason = tr!("sftp-name-not-exact");
    assert!(reason.chars().count() <= 115, "{reason}");
}

#[test]
fn the_card_is_drawn_over_the_files_below_it() {
    for view in ["grid", "list"] {
        // The same card with nothing under it, and with files under it.
        let drawn = [1, 40].map(|files| {
            let folder = Folder::new(0);
            let mut screen = screen(view, &folder.shown, files, (640.0, 480.0));
            rename(&mut screen, 0);
            enter(&mut screen, "a/b", None);
            let (words, _) = card(&mut screen).expect("a card");
            screen.pixels(words)
        });
        assert_eq!(drawn[0], drawn[1], "{view}");
    }
}

#[test]
fn the_card_is_beside_the_field_wherever_the_field_is() {
    let folder = Folder::new(0);
    let sizes = [(420.0, 360.0), (640.0, 480.0), (1600.0, 1000.0)];
    for (view, size) in ["grid", "list"]
        .into_iter()
        .flat_map(|v| sizes.map(|s| (v, s)))
    {
        // In the first row, at the bottom edge, and in the last row.
        for (file, to_edge) in [(0, false), (30, true), (59, false)] {
            let when = format!("{view}, {size:?}, file {file}");
            let mut screen = screen(view, &folder.shown, 60, size);
            rename(&mut screen, file);
            assert!(
                screen.focused_bounds().is_some(),
                "{when}: no field after F2"
            );
            if to_edge {
                to_bottom_edge(&mut screen);
            }
            enter(&mut screen, "a/b", None);
            assert_beside(&mut screen, view, &when);
        }
    }
}

#[test]
fn a_very_long_path_is_shortened_and_the_reason_stays_whole() {
    // A path of some 300 characters, and a folder that may not be written.
    let folder = Folder::new(30);
    for view in ["grid", "list"] {
        let mut screen = screen(view, &folder.shown, 3, (420.0, 360.0));
        rename(&mut screen, 1);
        std::fs::set_permissions(&folder.shown, std::fs::Permissions::from_mode(0o555))
            .expect("a locked folder");
        enter(&mut screen, "new", None);
        std::fs::set_permissions(&folder.shown, std::fs::Permissions::from_mode(0o755))
            .expect("unlocked again");
        let (words, text) = card(&mut screen).expect("a card");
        let area = card_area(&mut screen, view);
        assert!(inside(words, area), "{view}: {words:?}");
        assert!(
            text.starts_with("You don't have permission to open /"),
            "{text}"
        );
        assert!(text.contains('…') && text.ends_with("/file-01"), "{text}");
    }
}

/// Where the other files are drawn, and how far each scrollable is.
fn listed(screen: &mut Screen) -> (Vec<Option<Rectangle>>, Vec<f32>) {
    let found = (1..6).map(|n| screen.text_bounds(&name(n))).collect();
    (found, screen.scroll_offsets())
}

#[test]
fn the_card_moves_nothing_and_takes_no_events() {
    let folder = Folder::new(0);
    for view in ["grid", "list"] {
        let mut screen = screen(view, &folder.shown, 60, (640.0, 700.0));
        rename(&mut screen, 0);
        let before = listed(&mut screen);

        // A reason long enough to lie over other files.
        let long = VfsError::Other { message: warning() };
        enter(&mut screen, "new", Some(long));
        let _ = std::fs::rename(folder.shown.join("new"), folder.shown.join(name(0)));
        let (words, _) = card(&mut screen).expect("a card");
        assert_eq!(listed(&mut screen), before, "{view}");
        assert!(screen.focused_bounds().is_some(), "{view}");

        // A press and the wheel there do what they do without a card.
        let over_a_file = iced::Point::new(words.center_x(), words.y + words.height - 4.0);
        screen.move_to(over_a_file);
        let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        let mut with: Vec<String> = Vec::new();
        for event in [press.clone(), release.clone()] {
            with.extend(screen.send(event).iter().map(|m| format!("{m:?}")));
        }
        screen.draw_again();
        send(&mut screen, dirview::Message::RenameChanged("a".to_owned()));
        assert!(card(&mut screen).is_none(), "{view}");
        assert_eq!(listed(&mut screen), before, "{view}");
        screen.move_to(over_a_file);
        let mut without: Vec<String> = Vec::new();
        for event in [press, release] {
            without.extend(screen.send(event).iter().map(|m| format!("{m:?}")));
        }
        assert_eq!(with, without, "{view}");
        assert!(!with.is_empty(), "{view}: the press reached what is below");

        enter(&mut screen, "a/b", None);
        let at = screen.scroll_offsets()[LISTING];
        let over = card(&mut screen).expect("a card").0.center();
        screen.move_to(over);
        screen.event(Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -20.0 },
        }));
        assert_eq!(screen.scroll_offsets()[LISTING], at + 20.0, "{view}");
    }
}

#[test]
fn the_card_follows_the_field_and_hides_with_it() {
    let folder = Folder::new(0);
    for view in ["grid", "list"] {
        let mut screen = screen(view, &folder.shown, 200, (640.0, 480.0));
        rename(&mut screen, 0);
        enter(&mut screen, "a/b", None);
        let (words, _) = card(&mut screen).expect("a card");
        wheel(&mut screen, 10.0);
        let (moved, _) = card(&mut screen).expect("a card");
        assert_eq!(moved.y, words.y - 10.0, "{view}");
        wheel(&mut screen, 2000.0);
        assert!(card(&mut screen).is_none(), "{view}");
        wheel(&mut screen, -4000.0);
        assert!(card(&mut screen).is_some(), "{view}");
    }
}

#[test]
fn the_card_goes_with_the_file_it_is_about() {
    let folder = Folder::new(0);
    for view in ["grid", "list"] {
        let mut screen = screen(view, &folder.shown, 3, (640.0, 480.0));
        rename(&mut screen, 1);
        enter(&mut screen, "a/b", None);
        let others = [0, 2].map(|n| FileEntry {
            name: name(n).into(),
            kind: EntryKind::File,
            size: 1,
            modified: None,
            is_symlink: false,
            mode: None,
        });
        let listing = dirview::Message::Listed(Location::local(&folder.shown), Ok(others.into()));
        send(&mut screen, listing);
        assert!(card(&mut screen).is_none(), "{view}");
        send(&mut screen, dirview::Message::RowClicked(1));
        send(&mut screen, dirview::Message::Action(Key::Rename));
        screen.draw_again();
        assert!(card(&mut screen).is_none(), "{view}");
    }
}

#[test]
fn a_click_elsewhere_keeps_the_focus_off_the_field_through_a_scroll() {
    let folder = Folder::new(0);
    let mut screen = screen("grid", &folder.shown, 200, (640.0, 480.0));
    rename(&mut screen, 0);
    enter(&mut screen, "a/b", None);
    let listing = screen.scroll_bounds()[LISTING];
    screen.move_to(iced::Point::new(
        listing.x + 4.0,
        listing.y + listing.height - 4.0,
    ));
    screen.click_here(mouse::Button::Left);
    assert!(screen.focused_bounds().is_none());
    wheel(&mut screen, 10.0);
    assert!(screen.focused_bounds().is_none());
}

#[test]
fn f2_at_the_bottom_edge_leaves_the_name_selected() {
    let folder = Folder::new(0);
    for view in ["grid", "list"] {
        let mut screen = screen(view, &folder.shown, 60, (640.0, 480.0));
        rename(&mut screen, 30);
        to_bottom_edge(&mut screen);
        send(&mut screen, dirview::Message::RenameCancelled);
        send(&mut screen, dirview::Message::Action(Key::Rename));
        screen.draw_again();
        screen.type_text("x");
        let open = screen.app.focused_view().expect("a view").rename_state();
        assert_eq!(open.expect("a field").buffer, "x", "{view}");
    }
}

#[test]
fn a_dialog_is_drawn_over_the_card() {
    let folder = Folder::new(0);
    let mut screen = screen("grid", &folder.shown, 3, (640.0, 480.0));
    rename(&mut screen, 0);
    enter(&mut screen, "a/b", None);
    let (words, _) = card(&mut screen).expect("a card");
    let alone = screen.pixels(words);
    screen.update(Message::DbusPropertiesResolved(
        vec![(
            Location::local(folder.shown.join(name(2))),
            FileEntry {
                name: name(2).into(),
                kind: EntryKind::File,
                size: 1,
                modified: None,
                is_symlink: false,
                mode: None,
            },
        )],
        Vec::new(),
    ));
    // Drawn above the dialog and its scrim, the card would look the same.
    assert_ne!(screen.pixels(words), alone);
}

/// What the notice tells after a rename of `name` in `folder`.
fn renamed(folder: &std::path::Path, name: &str) -> Told {
    Told::offered(&UndoEntry::Rename {
        from: Location::local(folder.join(name)),
        to: Location::local(folder.join("other")),
    })
}

#[test]
fn a_name_with_line_breaks_takes_no_extra_line_in_the_undo_notice() {
    let folder = Folder::new(0);
    let mut screen = screen("list", &folder.shown, 3, (640.0, 480.0));
    let told = renamed(&folder.shown, "a\nb\nc\nd");
    screen.app.undo_toast = Some(Toast::new(told, std::time::Instant::now()));
    screen.draw_again();
    let words = screen.find_starting("Renamed").expect("the notice");
    assert!(words.height < 20.0, "{words:?}");
}

#[test]
fn a_long_name_leaves_the_undo_button_in_the_notice() {
    let folder = Folder::new(0);
    let name = "quarterly report of the northern region, final version ".repeat(4) + ".odt";
    let told = renamed(&folder.shown, &name);
    for size in SIZES {
        let mut screen = screen("list", &folder.shown, 3, size);
        let now = std::time::Instant::now();
        screen.app.undo_toast = Some(Toast::new(told.clone(), now));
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

/// The other tests go by the words as measured; this one by what is painted.
#[test]
fn the_words_are_painted_where_they_were_measured() {
    let folder = Folder::new(0);
    for view in ["grid", "list"] {
        let mut screen = screen(view, &folder.shown, 3, (640.0, 480.0));
        rename(&mut screen, 0);
        let long = VfsError::Other { message: warning() };
        enter(&mut screen, "new", Some(long));
        let _ = std::fs::rename(folder.shown.join("new"), folder.shown.join(name(0)));
        let (words, _) = card(&mut screen).expect("a card");
        // Ivory on ink: the far half of the first lines has letters in it.
        let far = Rectangle {
            x: words.center_x(),
            width: words.width / 2.0,
            height: words.height / 2.0,
            ..words
        };
        let painted = screen.pixels(far);
        assert!(
            painted.chunks(4).any(|p| p[..3].iter().all(|&c| c > 180)),
            "{view}: no letters in {far:?}"
        );
    }
}

#[test]
fn a_wide_card_in_the_last_column_stays_inside_the_listing() {
    let folder = Folder::new(0);
    for size in [(600.0, 480.0), (1032.0, 720.0)] {
        let mut screen = screen("grid", &folder.shown, 40, size);
        let listing = screen.scroll_bounds()[LISTING];
        // The file furthest to the right in the first row.
        let last = (0..12)
            .filter_map(|n| Some((n, screen.text_bounds(&name(n))?)))
            .filter(|(_, label)| label.y < listing.y + listing.height / 2.0)
            .max_by(|a, b| a.1.x.total_cmp(&b.1.x))
            .map(|(n, _)| n)
            .expect("a first row");
        rename(&mut screen, last);
        let long = VfsError::Other { message: warning() };
        enter(&mut screen, "new", Some(long));
        let _ = std::fs::rename(folder.shown.join("new"), folder.shown.join(name(last)));
        let (field, _) = field_and_listing(&mut screen);
        let (words, _) = card(&mut screen).expect("a card");
        assert!(
            field.center_x() + words.width / 2.0 > listing.x + listing.width,
            "{size:?}: a card centred here would fit, so this tests nothing"
        );
        assert_beside(&mut screen, "grid", &format!("{size:?}"));
    }
}

#[test]
fn a_list_card_starts_where_the_name_does() {
    let folder = Folder::new(0);
    for size in [(1100.0, 720.0), (1600.0, 1000.0)] {
        let mut screen = screen("list", &folder.shown, 3, size);
        rename(&mut screen, 0);
        enter(&mut screen, "a/b", None);
        let pad = screen.app.theme.sizes.pill_gap;
        let (field, _) = field_and_listing(&mut screen);
        let (words, _) = card(&mut screen).expect("a card");
        assert!(
            (words.x - pad - field.x).abs() < 1.0,
            "{size:?}: the card's words at {}, the field at {}",
            words.x,
            field.x
        );
    }
}

/// A name with no place to break, in letters wider than most.
#[test]
fn a_name_of_wide_letters_is_painted_inside_the_undo_notice() {
    let folder = Folder::new(0);
    for letter in ["m", "W"] {
        let mut screen = screen("list", &folder.shown, 3, (420.0, 360.0));
        let told = renamed(&folder.shown, &letter.repeat(200));
        // Shown a second ago: faded in.
        let shown = std::time::Instant::now() - std::time::Duration::from_secs(1);
        screen.app.undo_toast = Some(Toast::new(told, shown));
        screen.draw_again();
        let words = screen.find_starting("Renamed").expect("the notice");
        // Right of the words' own room, level with their last line: the
        // button is half way up, so nothing is painted here.
        let beside = Rectangle {
            x: words.x + words.width + 1.0,
            y: words.y + words.height - 12.0,
            // Short of the window's rounded edge.
            width: 404.0 - (words.x + words.width + 1.0),
            height: 10.0,
        };
        let painted = screen.pixels(beside);
        let ground = &painted[..4];
        assert!(
            painted.chunks(4).all(|p| p == ground),
            "{letter}: painted past its room, {words:?}"
        );
        // Two lines, the end of the name and its closing quote among them.
        assert!(words.height < 40.0, "{letter}: {words:?}");
        let shown = screen.texts_starting("Renamed");
        assert!(
            shown
                .iter()
                .any(|(_, text)| text.ends_with(&format!("{letter}”"))),
            "{shown:?}"
        );
    }
}

/// Names that are read right to left, one to six words long.
fn mixed_names() -> Vec<String> {
    [
        "משפחה שלום עולם דוח שנתי סיכום",
        "تقرير المبيعات السنوي فاتورة العملاء الشهرية",
    ]
    .iter()
    .flat_map(|words| {
        let words: Vec<&str> = words.split(' ').collect();
        (1..=words.len()).map(move |count| format!("{} 2026.docx", words[..count].join(" ")))
    })
    .collect()
}

/// Such a name can be laid out wider than its box, over the button beside it.
#[test]
fn a_right_to_left_name_is_painted_inside_the_undo_notice() {
    let folder = Folder::new(0);
    let mut screen = screen("list", &folder.shown, 3, (420.0, 360.0));
    for name in mixed_names() {
        for width in [420.0, 460.0, 500.0, 560.0, 640.0] {
            screen.resize(width, 360.0);
            let told = renamed(&folder.shown, &name);
            // Shown a second ago: faded in.
            let shown = std::time::Instant::now() - std::time::Duration::from_secs(1);
            screen.app.undo_toast = Some(Toast::new(told, shown));
            screen.draw_again();
            let words = screen.find_starting("Renamed").expect("the notice");
            // From the words' room to the button's label, level with every
            // line.
            let undo = screen.text_bounds(&tr!("undo-button")).expect("Undo");
            let beside = Rectangle {
                x: words.x + words.width + 1.0,
                width: undo.x - 1.0 - (words.x + words.width + 1.0),
                ..words
            };
            assert!(beside.width >= 2.0, "{width}: no room to look at");
            let painted = screen.pixels(beside);
            let ground = &painted[..4];
            assert!(
                painted.chunks(4).all(|p| p == ground),
                "{width}: {name:?} painted past {words:?}"
            );
        }
    }
}

#[test]
fn a_reason_with_a_right_to_left_path_keeps_its_card_inside_its_area() {
    let folder = Folder::new(0);
    let names: Vec<OsString> = mixed_names().into_iter().map(Into::into).collect();
    for view in ["grid", "list"] {
        for size in SIZES {
            let mut screen = screen_of(view, &folder.shown, &names, size);
            for n in [0, 3, 5, 9] {
                rename(&mut screen, n);
                let path = folder.shown.join(&names[n]).display().to_string();
                for reason in [
                    VfsError::NotFound {
                        location: path.clone(),
                    },
                    VfsError::PermissionDenied {
                        location: path.clone(),
                    },
                ] {
                    let message = reason.to_string();
                    enter(&mut screen, "new", Some(VfsError::Other { message }));
                    let _ = std::fs::rename(folder.shown.join("new"), folder.shown.join(&names[n]));
                    let mut area = card_area(&mut screen, view);
                    let (words, text) = card(&mut screen).expect("a card");
                    // In a low window the card may leave the listing.
                    if !inside(words, area) {
                        area = explorer_area(&mut screen, view);
                    }
                    assert!(
                        words.x >= area.x - 0.5
                            && words.x + words.width <= area.x + area.width + 0.5,
                        "{view} {size:?}: {text:?} at {words:?} in {area:?}"
                    );
                }
                send(&mut screen, dirview::Message::RenameCancelled);
                screen.draw_again();
            }
        }
    }
}

#[test]
fn the_conflict_question_scrolls_to_its_last_control() {
    let mut app = App::new(
        config::Config::default(),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0;
    // Long enough that the card is taller than the smallest window.
    let folder = Location::local(format!("/{}", "a-rather-long-folder-name/".repeat(8)));
    let _ = app.update(Message::OpEvent(ops::OpEvent::Conflict {
        conflict: ops::Conflict {
            source: folder.join("from.txt"),
            dest: folder.join("to.txt"),
        },
        reply: iced::futures::channel::mpsc::channel(1).0,
    }));
    let mut screen = Screen::new(app, MIN_WINDOW_SIZE.width, MIN_WINDOW_SIZE.height);
    let apply = tr!("conflict-apply-to-all");
    let in_view = |screen: &mut Screen| {
        let (bounds, visible) = screen.find_bounds(&apply).expect("the checkbox");
        visible.is_some_and(|shown| shown.height + 0.5 >= bounds.height)
    };
    assert!(!in_view(&mut screen), "the card is meant to be too tall");
    let middle = iced::Point::new(MIN_WINDOW_SIZE.width / 2.0, MIN_WINDOW_SIZE.height / 2.0);
    screen.move_to(middle);
    screen.event(Event::Mouse(mouse::Event::WheelScrolled {
        delta: mouse::ScrollDelta::Lines { x: 0.0, y: -100.0 },
    }));
    assert!(in_view(&mut screen), "the checkbox can't be reached");
}
