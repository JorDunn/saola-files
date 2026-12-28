//! While a dialog is open, nothing behind it reacts to the pointer.
//!
//! The tests walk [`Modal::all`], and `open` and `close` match every variant,
//! so a new dialog cannot be left out.

use std::path::PathBuf;

use iced::{Event, Point, Rectangle, Vector, mouse, touch};
use midgard::Theme;
use midgard::theme::Mode as ThemeMode;

use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
use skidbladnir::core::fs::undo_told::Told;
use skidbladnir::core::fs::{ops, trash};
use skidbladnir::core::vfs::Location;
use skidbladnir::keymap::Action;
use skidbladnir::ui::dialogs::bulk_rename::Mode;
use skidbladnir::ui::dialogs::undo_toast::Toast;
use skidbladnir::ui::dirview::{self, BulkRenameRequest};
use skidbladnir::ui::trashview::Message as Trash;
use skidbladnir::{cli, config, core, ui};

use super::test_support::Screen;
use super::view::Modal;
use super::{App, Message, directory_message};

/// Removed when the test ends. Holds the injected trash of the Trash rows.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("skidbladnir-pointer-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch folder");
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn file(name: String) -> (Location, FileEntry) {
    (
        Location::parse(&format!("sftp://nobody@nowhere.invalid/srv/{name}")),
        FileEntry {
            name: name.into(),
            kind: EntryKind::File,
            size: 1,
            modified: None,
            is_symlink: false,
            mode: None,
        },
    )
}

/// A window on a long folder, with many saved servers for the connect dialog.
fn screen() -> Screen {
    screen_with("")
}

/// [`screen`] with more lines at the top of `files.toml`.
fn screen_with(knobs: &str) -> Screen {
    let servers: String = (0..30)
        .map(|n| format!("[[server]]\nname = \"server-{n:02}\"\nuri = \"sftp://h{n}/\"\n"))
        .collect();
    let contents = format!("confirm-empty-trash = true\n{knobs}\n{servers}");
    let mut app = App::new(
        config::Config::parse(&contents).expect("valid TOML"),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0;
    let entries = (0..80).map(|n| file(format!("file-{n:02}")).1).collect();
    let id = app.focused;
    let _ = app.update(directory_message((
        id,
        dirview::Message::TargetResolved(file(String::new()).0, None, Ok(entries)),
    )));
    Screen::new(app, 1400.0, 800.0)
}

/// Shows the Trash with many rows, all standing for one file that was moved
/// into a trash of the test's own.
fn show_trash(screen: &mut Screen, scratch: &Scratch) {
    let thrown_away = scratch.0.join("thrown away");
    std::fs::write(&thrown_away, b"kept").expect("a file");
    let request = ops::OpRequest::removal(
        ops::OpIdSource::default().alloc(),
        ops::OpKind::Trash,
        vec![Location::local(&thrown_away)],
    )
    .with_trash_root(scratch.0.join("Trash"));
    let events: Vec<ops::OpEvent> = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(async { iced::futures::StreamExt::collect(ops::run(&request)).await });
    let id = events
        .into_iter()
        .find_map(|event| match event {
            ops::OpEvent::Trashed { id, .. } => Some(id),
            _ => None,
        })
        .expect("moved to the test's trash");
    let items = (0..40)
        .map(|n| trash::TrashedItem {
            id: id.clone(),
            original_path: scratch.0.join(format!("trashed-{n:02}")),
            deletion_date: "2026-01-01T00:00:00".to_owned(),
            kind: EntryKind::File,
            size: 4,
            is_symlink: false,
        })
        .collect();
    screen.app.trash_active = true;
    screen.update(Message::Trash(Trash::Loaded(Ok(items))));
}

fn open(screen: &mut Screen, modal: Modal) {
    match modal {
        Modal::Properties => screen.update(Message::DbusPropertiesResolved(
            vec![file("a".into())],
            Vec::new(),
        )),
        Modal::Connect => {
            let task = screen.app.open_connect_dialog(None, false);
            screen.run(task);
        }
        Modal::Conflict => screen.update(Message::OpEvent(ops::OpEvent::Conflict {
            conflict: ops::Conflict {
                source: file("a".into()).0,
                dest: file("b".into()).0,
            },
            reply: iced::futures::channel::mpsc::channel(1).0,
        })),
        Modal::LinkConflict => screen.update(Message::OpEvent(ops::OpEvent::LinkConflict {
            conflict: ops::LinkConflict {
                source: file("a".into()).0,
                dest: file("b".into()).0,
                leads_to: Some("/srv/elsewhere".into()),
                merge: ops::MergeOffer::Possible,
            },
            reply: iced::futures::channel::mpsc::channel(1).0,
        })),
        Modal::BulkRename => {
            let task = screen.app.open_bulk_rename(BulkRenameRequest {
                dir: Location::local("/nowhere-at-all"),
                selected: (0..30).map(|n| format!("old-{n:02}").into()).collect(),
                others: Vec::new(),
            });
            screen.run(task);
            screen.update(Message::BulkRename(
                ui::dialogs::bulk_rename::Message::ModeSelected(Mode::Numbering),
            ));
        }
        Modal::ConfirmDelete => {
            let task = screen.app.ask_to_delete(vec![file("a".into()).0]);
            screen.run(task);
        }
        Modal::EmptyTrash => screen.update(Message::Trash(Trash::EmptyRequested)),
    }
    // Draw it.
    screen.resize(1400.0, 800.0);
}

fn close(screen: &mut Screen, modal: Modal) {
    match modal {
        Modal::Properties => screen.app.pending_properties = None,
        Modal::Connect => screen.app.pending_connect = None,
        Modal::Conflict => screen.app.pending_conflict = None,
        Modal::LinkConflict => screen.app.pending_link_conflict = None,
        Modal::BulkRename => screen.app.pending_bulk_rename = None,
        Modal::ConfirmDelete => screen.app.pending_delete = None,
        Modal::EmptyTrash => screen.update(Message::Trash(Trash::EmptyCancelClicked)),
    }
    screen.resize(1400.0, 800.0);
}

/// A window ready for `modal`, and places behind where it will be that react
/// to the pointer while it is closed.
fn ready(modal: Modal, scratch: &Scratch) -> (Screen, Vec<Point>) {
    let mut screen = screen();
    let texts: &[&str] = if modal == Modal::EmptyTrash {
        show_trash(&mut screen, scratch);
        // The question takes the toolbar's place; the sidebar beside it is
        // not behind it.
        &["trashed-05", "Restore"]
    } else {
        &["file-05", "Home"]
    };
    let points = texts
        .iter()
        .map(|text| screen.find(text).expect("behind").center())
        .collect();
    (screen, points)
}

/// The message a press outside the dialog's card is meant to send.
fn dismissal(modal: Modal) -> Option<&'static str> {
    match modal {
        Modal::Properties => Some("Properties(CloseRequested)"),
        Modal::Connect => Some("Connect(CancelRequested)"),
        Modal::Conflict
        | Modal::LinkConflict
        | Modal::BulkRename
        | Modal::ConfirmDelete
        | Modal::EmptyTrash => None,
    }
}

fn wheel(y: f32) -> Event {
    Event::Mouse(mouse::Event::WheelScrolled {
        delta: mouse::ScrollDelta::Pixels { x: 0.0, y },
    })
}

fn finger(position: Point) -> [Event; 3] {
    let id = touch::Finger(1);
    let moved = position - Vector::new(0.0, 200.0);
    [
        Event::Touch(touch::Event::FingerPressed { id, position }),
        Event::Touch(touch::Event::FingerMoved {
            id,
            position: moved,
        }),
        Event::Touch(touch::Event::FingerLifted {
            id,
            position: moved,
        }),
    ]
}

fn sent(screen: &mut Screen, event: Event) -> Vec<String> {
    screen
        .send(event)
        .iter()
        .map(|message| format!("{message:?}"))
        .collect()
}

#[test]
fn a_dialog_keeps_the_pointer_from_what_is_behind_it() {
    let mut failures = Vec::new();
    for modal in Modal::all() {
        let scratch = Scratch::new();
        let (mut screen, points) = ready(modal, &scratch);
        open(&mut screen, modal);
        for point in points {
            let mut failed =
                |what: String| failures.push(format!("{modal:?} at {point:?}: {what}"));

            screen.leave();
            let at_rest = screen.drawn();
            screen.move_to(point);
            if screen.drawn() != at_rest {
                failed("lights up under the pointer".into());
            }
            let shape = screen.shape_under_pointer();
            if !matches!(shape, mouse::Interaction::None | mouse::Interaction::Idle) {
                failed(format!("the pointer is {shape:?}"));
            }

            let scrolled = screen.scroll_offsets();
            let mut events = Vec::new();
            for button in [
                mouse::Button::Right,
                mouse::Button::Middle,
                mouse::Button::Back,
                mouse::Button::Forward,
            ] {
                events.push(Event::Mouse(mouse::Event::ButtonPressed(button)));
                events.push(Event::Mouse(mouse::Event::ButtonReleased(button)));
            }
            // The wheel is left to the list that "Empty the trash?" is
            // about: see the test of that below.
            if modal != Modal::EmptyTrash {
                events.extend([wheel(-600.0), wheel(-600.0)]);
                events.push(Event::Mouse(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Lines { x: 0.0, y: -9.0 },
                }));
            }
            for event in events {
                let messages = sent(&mut screen, event.clone());
                if !messages.is_empty() {
                    failed(format!("{event:?} sent {messages:?}"));
                }
            }

            // A left press and a finger may only dismiss the dialog.
            let left = [
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ];
            for event in left.into_iter().chain(finger(point)) {
                let mut messages = sent(&mut screen, event.clone());
                messages.retain(|message| Some(message.as_str()) != dismissal(modal));
                if !messages.is_empty() {
                    failed(format!("{event:?} sent {messages:?}"));
                }
            }
            if screen.scroll_offsets() != scrolled {
                failed(format!(
                    "scrolled from {scrolled:?} to {:?}",
                    screen.scroll_offsets()
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Where the card of the open dialog is. The question about the Trash has no
/// card: its strip takes that place.
fn card(screen: &mut Screen, modal: Modal) -> Rectangle {
    if modal == Modal::EmptyTrash {
        let question = screen.find_starting("Permanently delete").expect("asked");
        return screen.strip_around(question, 1.0).expect("the strip");
    }
    // The largest box in the middle of the window that does not fill it.
    screen
        .containers()
        .into_iter()
        .filter(|b| (b.center_x() - 700.0).abs() < 2.0 && b.width < 1000.0 && b.height < 800.0)
        .max_by(|a, b| a.area().total_cmp(&b.area()))
        .expect("a card")
}

/// The places on `card` that no control of it uses.
fn blank_places(screen: &mut Screen, card: Rectangle) -> Vec<Point> {
    let mut places = Vec::new();
    let mut y = card.y + 2.0;
    while y < card.y + card.height - 1.0 {
        let mut x = card.x + 2.0;
        while x < card.x + card.width - 1.0 {
            let point = Point::new(x, y);
            screen.move_to(point);
            if matches!(
                screen.shape_under_pointer(),
                mouse::Interaction::None | mouse::Interaction::Idle
            ) {
                places.push(point);
            }
            x += 29.0;
        }
        y += 11.0;
    }
    places
}

fn left_click_and_tap(point: Point) -> impl Iterator<Item = Event> {
    let id = touch::Finger(1);
    [
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        Event::Touch(touch::Event::FingerPressed {
            id,
            position: point,
        }),
        Event::Touch(touch::Event::FingerLifted {
            id,
            position: point,
        }),
    ]
    .into_iter()
}

#[test]
fn a_press_on_a_blank_part_of_a_dialog_does_nothing() {
    let mut failures = Vec::new();
    for modal in Modal::all() {
        let scratch = Scratch::new();
        let (mut screen, _) = ready(modal, &scratch);
        open(&mut screen, modal);
        let card = card(&mut screen, modal);
        let places = blank_places(&mut screen, card);
        assert!(places.len() > 20, "{modal:?}: {} places", places.len());
        let mut failed = Vec::new();
        for point in places {
            screen.move_to(point);
            for event in left_click_and_tap(point) {
                let messages = sent(&mut screen, event);
                if !messages.is_empty() {
                    failed.push((point, messages));
                }
            }
        }
        if let Some((point, messages)) = failed.first() {
            failures.push(format!(
                "{modal:?}: {} presses, first at {point:?} sent {messages:?}",
                failed.len()
            ));
        }

        // A press outside the card still closes a dialog that closes so.
        let outside = Point::new(card.x - 8.0, card.center_y());
        if let Some(message) = dismissal(modal) {
            screen.move_to(outside);
            for event in left_click_and_tap(outside) {
                let messages = sent(&mut screen, event.clone());
                if matches!(
                    event,
                    Event::Mouse(mouse::Event::ButtonPressed(_))
                        | Event::Touch(touch::Event::FingerPressed { .. })
                ) {
                    assert_eq!(messages, [message], "{modal:?}: {event:?}");
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// One press beside the field being typed in: the text so far is still there,
/// and so is the dialog.
#[test]
fn a_press_beside_a_field_keeps_what_was_typed() {
    for modal in [Modal::Connect, Modal::BulkRename] {
        let mut screen = screen();
        open(&mut screen, modal);
        // Only Bulk rename focuses its field itself; else do what Tab would.
        if modal == Modal::Connect {
            screen.focus_first_field();
        }
        screen.type_text("typed");
        screen.resize(1400.0, 800.0);
        // What was typed, as the dialog has it: the address, or the new
        // names made from the pattern.
        let typed = |screen: &mut Screen| match &screen.app.pending_connect {
            Some(pending) => vec![pending.connect.uri.clone()],
            None => screen
                .texts_starting("")
                .into_iter()
                .map(|(_, text)| text)
                .filter(|text| text.contains("typed"))
                .collect(),
        };
        let before = typed(&mut screen);
        assert!(before.concat().contains("typed"), "{modal:?}: {before:?}");

        let field = screen.focused_field_bounds().expect("a focused field");
        let card = card(&mut screen, modal);
        let beside = Point::new(card.x + 4.0, field.center_y());
        screen.move_to(beside);
        screen.click_here(mouse::Button::Left);
        screen.resize(1400.0, 800.0);
        assert_eq!(typed(&mut screen), before, "{modal:?}");
    }
}

/// A press the shield let through would end the typing in a field behind,
/// even with the pointer hidden from it.
#[test]
fn a_press_over_a_dialog_leaves_a_field_behind_focused() {
    // The other dialogs take the focus for themselves.
    for modal in [
        Modal::Properties,
        Modal::Connect,
        Modal::Conflict,
        Modal::LinkConflict,
    ] {
        let mut screen = screen();
        let id = screen.app.focused;
        for action in [Action::SelectAll, Action::EditPath] {
            screen.update(directory_message((id, dirview::Message::Action(action))));
        }
        screen.resize(1400.0, 800.0);
        let field = screen.focused_field().expect("the path editor");
        open(&mut screen, modal);
        // Over the listing, outside every card.
        let point = Point::new(1350.0, 700.0);
        screen.move_to(point);
        for event in left_click_and_tap(point).chain([Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Right,
        ))]) {
            let _ = screen.send(event);
        }
        close(&mut screen, modal);
        assert_eq!(screen.focused_field(), Some(field), "{modal:?}");
    }
}

/// The test above means nothing unless those places react without a dialog.
#[test]
fn the_same_places_react_while_no_dialog_is_open() {
    for modal in [Modal::Properties, Modal::EmptyTrash] {
        let scratch = Scratch::new();
        let (mut screen, points) = ready(modal, &scratch);
        for point in points {
            screen.leave();
            let at_rest = screen.drawn();
            screen.move_to(point);
            let lit = screen.drawn() != at_rest;
            let hand = screen.shape_under_pointer() == mouse::Interaction::Pointer;
            let scrolled = screen.scroll_offsets();
            let right = sent(
                &mut screen,
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
            );
            screen.event(wheel(-600.0));
            let moved = screen.scroll_offsets() != scrolled;
            assert!(
                lit || hand || !right.is_empty() || moved,
                "{modal:?}: nothing to guard at {point:?}"
            );
            // Every place with the hand is a row or button that lights up, so
            // the pictures compared above must be able to show that.
            assert!(lit || !hand, "{modal:?}: {point:?} does not light up");
        }
    }
}

/// The caret of a field blinks every half second. Pictures are drawn at one
/// time, so that a slow machine sees the same as a fast one.
#[test]
fn two_pictures_of_a_field_are_alike_however_long_between_them() {
    let mut screen = screen();
    open(&mut screen, Modal::BulkRename);
    assert!(screen.focused_field().is_some(), "a caret to draw");
    let first = screen.drawn();
    std::thread::sleep(std::time::Duration::from_millis(500));
    screen.draw_again();
    assert!(screen.drawn() == first, "the picture changed by itself");
}

#[test]
fn the_wheel_over_a_dialog_scrolls_its_own_list_and_stops_there() {
    for (modal, inside) in [
        (Modal::Connect, "sftp://h1/"),
        (Modal::BulkRename, "old-01"),
    ] {
        let mut screen = screen();
        let behind = screen.scroll_offsets().len();
        open(&mut screen, modal);
        let point = screen.find(inside).expect("in the dialog").center();
        screen.move_to(point);
        let before = screen.scroll_offsets();
        screen.event(wheel(-100.0));
        assert_ne!(screen.scroll_offsets(), before, "{modal:?} scrolls");
        for _ in 0..30 {
            assert_eq!(sent(&mut screen, wheel(-600.0)), Vec::<String>::new());
        }
        // Scrollables are listed in drawing order: those behind come first.
        assert_eq!(
            screen.scroll_offsets()[..behind],
            before[..behind],
            "{modal:?}"
        );
    }
}

#[test]
fn the_trash_list_can_be_looked_through_while_emptying_is_asked() {
    let scratch = Scratch::new();
    let (mut screen, points) = ready(Modal::EmptyTrash, &scratch);
    open(&mut screen, Modal::EmptyTrash);
    screen.move_to(points[0]);
    let before = screen.scroll_offsets();
    screen.event(wheel(-100.0));
    assert_ne!(screen.scroll_offsets(), before);
    // Still nothing to press there.
    let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    assert_eq!(sent(&mut screen, press), Vec::<String>::new());
}

/// A scrollbar or a finger already holding the list when a dialog appears
/// moves it no further, and the release still gets through.
#[test]
fn a_drag_behind_ends_cleanly_when_a_dialog_opens() {
    // All of them are tried, so that a failure names every dialog it holds for.
    let mut failures = Vec::new();
    for modal in Modal::all() {
        // A row of a folder takes a finger for itself, so only the Trash
        // list can be dragged by one.
        let finger_drags = modal == Modal::EmptyTrash;
        for by_finger in [false, true]
            .into_iter()
            .take(1 + usize::from(finger_drags))
        {
            let scratch = Scratch::new();
            let (mut screen, points) = ready(modal, &scratch);
            let row = points[0];
            let listing = screen
                .scroll_bounds()
                .into_iter()
                .find(|bounds| bounds.contains(row))
                .expect("the listing");
            let bar = Point::new(listing.x + listing.width - 3.0, listing.y + 4.0);
            let drag_to = |screen: &mut Screen, down: f32| {
                if by_finger {
                    let position = row - Vector::new(0.0, down);
                    screen.touch(touch::Event::FingerMoved {
                        id: touch::Finger(1),
                        position,
                    });
                } else {
                    screen.move_to(bar + Vector::new(0.0, down));
                }
            };

            if by_finger {
                screen.touch(touch::Event::FingerPressed {
                    id: touch::Finger(1),
                    position: row,
                });
            } else {
                screen.move_to(bar);
                screen.event(Event::Mouse(mouse::Event::ButtonPressed(
                    mouse::Button::Left,
                )));
            }
            let start = screen.scroll_offsets();
            drag_to(&mut screen, 60.0);
            assert_ne!(screen.scroll_offsets(), start, "the drag works at all");

            open(&mut screen, modal);
            let held = screen.scroll_offsets();
            drag_to(&mut screen, 120.0);
            if screen.scroll_offsets() != held {
                failures.push(format!(
                    "{modal:?}, finger {by_finger}: still dragging behind"
                ));
            }
            if by_finger {
                screen.touch(touch::Event::FingerLifted {
                    id: touch::Finger(1),
                    position: row,
                });
            } else {
                screen.event(Event::Mouse(mouse::Event::ButtonReleased(
                    mouse::Button::Left,
                )));
            }
            close(&mut screen, modal);
            let released = screen.scroll_offsets();
            drag_to(&mut screen, 180.0);
            if screen.scroll_offsets() != released {
                failures.push(format!(
                    "{modal:?}, finger {by_finger}: the release was lost"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The header belongs to the window, not to what a dialog covers.
#[test]
fn the_header_still_moves_and_closes_the_window() {
    for modal in Modal::all() {
        let scratch = Scratch::new();
        let (mut screen, _) = ready(modal, &scratch);
        open(&mut screen, modal);
        let title = screen.find("Files").expect("the window's title").center();
        screen.move_to(title);
        let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        assert_eq!(sent(&mut screen, press.clone()), ["Window(Drag)"]);
        let _ = sent(&mut screen, release.clone());

        let mut closed = false;
        for inset in 10..60 {
            screen.move_to(Point::new(1400.0 - inset as f32, title.y));
            let mut messages = sent(&mut screen, press.clone());
            messages.extend(sent(&mut screen, release.clone()));
            if messages.iter().any(|message| message == "Window(Close)") {
                closed = true;
                break;
            }
        }
        assert!(closed, "{modal:?}: no close button");
    }
}

/// The source files under `src` in which `wanted` occurs.
fn sources_with(wanted: &str) -> Vec<PathBuf> {
    fn walk(dir: &std::path::Path, wanted: &str, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("the sources").flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, wanted, found);
            } else if std::fs::read_to_string(&path).is_ok_and(|source| source.contains(wanted)) {
                found.push(path);
            }
        }
    }
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Vec::new();
    walk(&src, wanted, &mut found);
    found.sort();
    found
}

/// A dialog with its own scrim would be outside all of the above.
#[test]
fn every_modal_scrim_is_the_shared_one() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    assert_eq!(
        sources_with(concat!("Scrim", "Kind")),
        [src.join("ui/shield.rs")]
    );
}

/// The same for a dialog with a home-made backdrop, or none: it would still
/// be drawn as a dialog's card, and a card nobody listed makes one too many.
/// It assumes one card to a file.
#[test]
fn every_dialog_card_belongs_to_a_listed_dialog() {
    let cards = sources_with(concat!("dialog::", "surface("));
    // "Empty the trash?" has a strip, not a card.
    let listed = Modal::all()
        .filter(|modal| *modal != Modal::EmptyTrash)
        .count();
    assert_eq!(cards.len(), listed, "{cards:#?}");
}

/// Three windows stacked on a 1080-pixel screen are about this tall each.
#[cfg(feature = "sftp")]
#[test]
fn the_conflict_question_can_be_scrolled_to_its_end_in_the_smallest_window() {
    let scratch = Scratch::new();
    let (mut screen, _) = ready(Modal::Conflict, &scratch);
    open(&mut screen, Modal::Conflict);
    let size = super::MIN_WINDOW_SIZE;
    screen.resize(size.width, size.height);
    screen.move_to(Point::new(size.width / 2.0, size.height / 2.0));
    screen.event(Event::Mouse(mouse::Event::WheelScrolled {
        delta: mouse::ScrollDelta::Lines { x: 0.0, y: -100.0 },
    }));
    let last = "Apply to all conflicts in this operation";
    let (bounds, visible) = screen.find_bounds(last).expect("drawn");
    let visible = visible.expect("in view after scrolling");
    assert!(
        visible.height + 0.5 >= bounds.height,
        "{bounds:?}: {visible:?}"
    );
}

#[test]
fn the_surface_setting_picks_classic_light_or_dark() {
    for (knobs, mode) in [
        ("", ThemeMode::Light),
        ("surface = \"paper\"", ThemeMode::Light),
        ("surface = \"ink\"", ThemeMode::Dark),
    ] {
        let screen = screen_with(knobs);
        assert!(screen.app.theme == Theme::classic(mode), "{knobs:?}");
    }
}

/// The library's themes differ in type, geometry and colors. The app draws
/// only Classic today, and is meant to work in any of them.
#[test]
fn the_main_views_draw_in_every_built_in_theme_and_mode() {
    for theme in [
        Theme::classic(ThemeMode::Light),
        Theme::classic(ThemeMode::Dark),
        Theme::index(ThemeMode::Light),
        Theme::index(ThemeMode::Dark),
    ] {
        let at = format!("{} {:?}", theme.name, theme.mode);

        // The list, then a menu, the toast and a dialog over it.
        let mut list = screen();
        list.app.theme = theme.clone();
        list.draw_again();
        list.drawn();
        assert!(list.find("file-05").is_some(), "{at}: list");

        let id = list.app.focused;
        list.update(directory_message((
            id,
            dirview::Message::Menu(dirview::menu::Message::Open),
        )));
        list.drawn();
        assert!(list.find("New Folder").is_some(), "{at}: menu");
        list.update(directory_message((
            id,
            dirview::Message::Menu(dirview::menu::Message::Close),
        )));

        list.app.undo_toast = Some(Toast::new(
            Told::offered(&skidbladnir::core::fs::undo::UndoEntry::New {
                created: skidbladnir::core::vfs::Location::local("/nonexistent/x"),
            }),
            std::time::Instant::now(),
        ));
        list.draw_again();
        list.drawn();
        assert!(list.find("Undo").is_some(), "{at}: toast");

        open(&mut list, Modal::ConfirmDelete);
        list.drawn();
        assert!(list.find("Cancel").is_some(), "{at}: dialog");

        let mut grid = screen_with("view = \"grid\"");
        grid.app.theme = theme.clone();
        grid.draw_again();
        grid.drawn();
        assert!(grid.find("file-05").is_some(), "{at}: grid");

        let scratch = Scratch::new();
        let mut trash = screen();
        trash.app.theme = theme;
        show_trash(&mut trash, &scratch);
        trash.draw_again();
        trash.drawn();
        assert!(trash.find("trashed-05").is_some(), "{at}: trash");
    }
}

/// Severity is carried by wording, never by a status color: a field that
/// can't be used looks like any other, and the status line says why.
#[test]
fn a_field_that_cannot_be_used_is_not_ringed_in_the_danger_color() {
    for knobs in ["", "surface = \"ink\""] {
        let mut screen = screen_with(knobs);
        open(&mut screen, Modal::BulkRename);
        screen.update(Message::BulkRename(
            ui::dialogs::bulk_rename::Message::StartChanged("x".to_owned()),
        ));
        screen.draw_again();
        let ground = screen.app.theme.ground(midgard::Chrome::Window);
        let danger = midgard::ColorExt::into_iced(ground.status.danger);
        assert!(!screen.draws_color(danger), "{knobs:?}");
        assert!(
            screen
                .find(skidbladnir::tr!("bulk-rename-error-start").as_str())
                .is_some(),
            "{knobs:?}: what is wrong is said"
        );
    }
}
