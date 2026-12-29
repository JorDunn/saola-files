//! "Empty the trash?" in small windows: the question reads in ordinary lines,
//! both buttons are whole and can be pressed, and the click that asked it
//! can't answer it.

use std::path::Path;

use iced::{Event, Rectangle, mouse};

use skidbladnir::core::fs::trash;
use skidbladnir::core::udisks::Mount;
use skidbladnir::ui::trashview::{self, Message as Trash, TrashView};
use skidbladnir::{cli, config, core, tr};

use crate::test_dir::TestDir;

use super::test_support::Screen;
use super::{App, MIN_WINDOW_SIZE, Message};

/// The narrow width of the report.
const NARROW: f32 = 420.0;

/// The height of one line of body text, with room to spare.
const ONE_LINE: f32 = 24.0;

/// The narrowest a question reads in ordinary lines in these tests: a dozen
/// letters or more on each.
const READABLE: f32 = 100.0;

const LONG_NAMES: [&str; 3] = [
    "Backup disk of the whole family photographs",
    "Videos from the summer holiday in the mountains",
    "Quarterly reports and their final revisions",
];

/// The Trash with one item on each of `disks`, not yet asked to be emptied.
/// The disks are folders of the test's own, and nothing is ever emptied.
fn trash_screen(root: &TestDir, surface: &str, disks: &[&str], size: (f32, f32)) -> Screen {
    let contents = format!("surface = \"{surface}\"\nconfirm-empty-trash = true\n");
    let mut app = App::new(
        config::Config::parse(&contents).expect("valid TOML"),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0;
    app.trash_view = TrashView::new(true).with_home_trash(root.join("Trash"));
    app.trash_active = true;
    let _ = app.update(Message::Trash(Trash::Loaded(Ok(Vec::new()))));
    let topdirs: Vec<_> = (0..disks.len())
        .map(|n| root.join(format!("disk-{n}")))
        .collect();
    let mounts: Vec<Mount> = disks
        .iter()
        .zip(&topdirs)
        .map(|(label, topdir)| Mount {
            label: (*label).to_owned(),
            mount_point: topdir.clone(),
            removable: true,
        })
        .collect();
    // The reads it starts are answered below; this is the first read.
    let _ = app.trash_view.set_disks(&mounts, true);
    for topdir in topdirs {
        let found = one_item_on(&topdir);
        let _ = app.update(Message::Trash(Trash::DiskLoaded(topdir, 1, Ok(found))));
    }
    assert_eq!(app.trash_view.item_count(), disks.len());
    Screen::new(app, size.0, size.1)
}

fn one_item_on(topdir: &Path) -> trash::DiskTrash {
    let uid = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata("/proc/self").expect("us"));
    let dir = topdir.join(format!(".Trash-{uid}"));
    for folder in ["files", "info"] {
        std::fs::create_dir_all(dir.join(folder)).expect("a trash folder");
    }
    std::fs::write(dir.join("files/a"), b"x").expect("a file");
    std::fs::write(
        dir.join("info/a.trashinfo"),
        "[Trash Info]\nPath=a\nDeletionDate=2026-01-01T00:00:00\n",
    )
    .expect("its record");
    trash::list_disk(topdir).expect("listed")
}

fn ask(screen: &mut Screen) {
    screen.update(Message::Trash(Trash::EmptyRequested));
    screen.draw_again();
}

fn cancel(screen: &mut Screen) {
    screen.update(Message::Trash(Trash::EmptyCancelClicked));
    screen.draw_again();
}

/// The question as laid out, and what it says.
fn question(screen: &mut Screen) -> (Rectangle, String) {
    screen
        .first_text("Permanently delete")
        .expect("the question")
}

/// The only text that reads `label`, as laid out.
fn label(screen: &mut Screen, label: &str) -> Rectangle {
    let found: Vec<_> = screen
        .texts_starting(label)
        .into_iter()
        .filter(|(_, text)| text == label)
        .collect();
    assert_eq!(found.len(), 1, "{label:?}: {found:?}");
    found[0].0
}

fn sends(screen: &mut Screen) -> Vec<Trash> {
    screen
        .messages_of_a_click()
        .into_iter()
        .filter_map(|message| match message {
            Message::Trash(message) => Some(message),
            _ => None,
        })
        .collect()
}

/// Everything the acceptance asks of the open question.
fn assert_readable(screen: &mut Screen, (width, height): (f32, f32), when: &str) {
    let (words, said) = question(screen);
    assert!(said.ends_with('.') || said.ends_with('?'), "{when}: {said}");
    assert!(words.width >= READABLE, "{when}: {words:?}");

    let buttons = [tr!("action-cancel"), tr!("trash-empty-button")];
    let pill = midgard::theme::PADDINGS.pill_button[1];
    let [cancel, confirm] = buttons.each_ref().map(|text| {
        let bounds = label(screen, text);
        assert!(bounds.height <= ONE_LINE, "{when}: {text:?} {bounds:?}");
        // All of the button, not only its label, is in the window.
        let visible = screen.find(text).expect("on screen");
        assert!(
            (visible.width - bounds.width).abs() < 0.1
                && (visible.height - bounds.height).abs() < 0.1,
            "{when}: {text:?} {bounds:?} shows as {visible:?}"
        );
        assert!(
            bounds.x >= pill && bounds.x + bounds.width + pill <= width,
            "{when}: {text:?} {bounds:?}"
        );
        assert!(bounds.y + bounds.height <= height, "{when}: {bounds:?}");
        bounds
    });

    // The question starts on screen and clear of both buttons.
    let shown = screen.find(&said).expect("the question is on screen");
    assert_eq!((shown.x, shown.y), (words.x, words.y), "{when}");
    // Three lines of it or all of it, and drawn, not the bare strip.
    assert!(
        shown.height + 0.5 >= words.height.min(50.0),
        "{when}: {shown:?}"
    );
    let pixels = screen.pixels(shown);
    let (first, rest) = pixels.as_chunks::<4>().0.split_first().expect("pixels");
    assert!(rest.iter().any(|p| p != first), "{when}: nothing drawn");
    for button in [cancel, confirm] {
        assert!(
            shown.intersection(&button).is_none(),
            "{when}: {shown:?} under {button:?}"
        );
    }

    // What does not fit can be scrolled to, to its end.
    if shown.height + 0.5 < words.height {
        screen.move_to(shown.center());
        screen.event(Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels {
                x: 0.0,
                y: -10_000.0,
            },
        }));
        let end = screen.find(&said).expect("still on screen");
        let offsets = screen.scroll_offsets();
        let scrolled = offsets.iter().copied().fold(0.0, f32::max);
        assert!(
            (end.y + end.height - (words.y + words.height - scrolled)).abs() < 1.0,
            "{when}: the end of {words:?} shows as {end:?}, scrolled {scrolled}"
        );
    }

    // Both can be pressed, coming from elsewhere.
    for (button, wanted) in [
        (cancel, "EmptyCancelClicked"),
        (confirm, "EmptyConfirmClicked"),
    ] {
        screen.leave();
        screen.move_to(button.center());
        let sent = format!("{:?}", sends(screen));
        assert_eq!(sent, format!("[{wanted}]"), "{when}");
    }
}

fn both_disk_counts() -> [&'static [&'static str]; 2] {
    [&LONG_NAMES[..1], &LONG_NAMES]
}

#[test]
fn the_question_reads_in_ordinary_lines_at_420() {
    for surface in ["paper", "ink"] {
        for disks in both_disk_counts() {
            let root = TestDir::new("empty-420");
            let size = (NARROW, 720.0);
            let mut screen = trash_screen(&root, surface, disks, size);
            ask(&mut screen);
            let when = format!("{surface}, {} disks", disks.len());
            assert_readable(&mut screen, size, &when);
        }
    }
}

/// The widest window where the buttons are not beside the question.
fn widest_stacked(disks: &[&str]) -> f32 {
    let root = TestDir::new("empty-threshold");
    let mut screen = trash_screen(&root, "paper", disks, (NARROW, 720.0));
    ask(&mut screen);
    let beside = |screen: &mut Screen, width: f32| {
        screen.resize(width, 720.0);
        let (words, _) = question(screen);
        let cancel = label(screen, &tr!("action-cancel"));
        words.x + words.width <= cancel.x
    };
    let mut width = MIN_WINDOW_SIZE.width;
    assert!(!beside(&mut screen, width), "beside at the smallest");
    while width < 1400.0 && !beside(&mut screen, width + 1.0) {
        width += 1.0;
    }
    assert!(width < 1399.0, "never beside");
    width
}

#[test]
fn the_question_is_whole_on_both_sides_of_the_change_of_layout() {
    let change = widest_stacked(&LONG_NAMES);
    let widths = [MIN_WINDOW_SIZE.width, NARROW, change, change + 1.0, 1100.0];
    for surface in ["paper", "ink"] {
        for disks in both_disk_counts() {
            for width in widths {
                for height in [MIN_WINDOW_SIZE.height, 720.0] {
                    let root = TestDir::new("empty-sizes");
                    let mut screen = trash_screen(&root, surface, disks, (width, height));
                    ask(&mut screen);
                    let when = format!("{surface}, {} disks, {width}x{height}", disks.len());
                    assert_readable(&mut screen, (width, height), &when);
                }
            }
        }
    }
}

/// The header's button, at the widths where it has room beside the title.
#[test]
fn empty_trash_stays_on_one_line_in_the_header() {
    for width in [NARROW, 640.0, 1100.0] {
        let root = TestDir::new("empty-header");
        let mut screen = trash_screen(&root, "paper", &LONG_NAMES, (width, 720.0));
        let bounds = label(&mut screen, &tr!("trash-empty-button"));
        assert!(bounds.height <= ONE_LINE, "{width}: {bounds:?}");
    }
}

/// A double-click on the header's button: the question it opens is not
/// answered by the second half.
#[test]
fn the_click_that_asks_does_not_answer() {
    for width in [MIN_WINDOW_SIZE.width, NARROW, 640.0, 1100.0] {
        for height in [MIN_WINDOW_SIZE.height, 720.0] {
            let root = TestDir::new("empty-double");
            let mut screen = trash_screen(&root, "paper", &LONG_NAMES, (width, height));
            let header = label(&mut screen, &tr!("trash-empty-button"));
            // Every corner and the middle of the header's button.
            let inner = header.shrink(1.0);
            for point in [
                inner.center(),
                inner.position(),
                iced::Point::new(inner.x + inner.width, inner.y),
                iced::Point::new(inner.x, inner.y + inner.height),
                iced::Point::new(inner.x + inner.width, inner.y + inner.height),
            ] {
                screen.move_to(point);
                ask(&mut screen);
                let sent = sends(&mut screen);
                assert!(
                    !sent
                        .iter()
                        .any(|m| matches!(m, trashview::Message::EmptyConfirmClicked)),
                    "{width}x{height} at {point:?}: {sent:?}"
                );
                cancel(&mut screen);
            }
        }
    }
}

/// Wherever the button that empties comes to be, a pointer already resting
/// there does not press it.
#[test]
fn a_pointer_resting_where_the_button_appears_does_not_press_it() {
    for width in [MIN_WINDOW_SIZE.width, NARROW, 1100.0] {
        let root = TestDir::new("empty-resting");
        let mut screen = trash_screen(&root, "paper", &LONG_NAMES, (width, 720.0));
        ask(&mut screen);
        let confirm = label(&mut screen, &tr!("trash-empty-button")).center();
        cancel(&mut screen);
        screen.move_to(confirm);
        ask(&mut screen);
        assert_eq!(format!("{:?}", sends(&mut screen)), "[]", "{width}");
    }
}
