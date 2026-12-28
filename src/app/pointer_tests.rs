//! While a dialog is open, nothing behind it reacts to the pointer.
//!
//! The tests walk [`Modal::all`], and `open` and `close` match every variant,
//! so a new dialog cannot be left out.

use std::path::PathBuf;

use iced::{Event, Point, Vector, mouse, touch};

use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
use skidbladnir::core::fs::{ops, trash};
use skidbladnir::core::vfs::Location;
use skidbladnir::ui::dialogs::bulk_rename::Mode;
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
    let servers: String = (0..30)
        .map(|n| format!("[[server]]\nname = \"server-{n:02}\"\nuri = \"sftp://h{n}/\"\n"))
        .collect();
    let contents = format!("confirm-empty-trash = true\n{servers}");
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
            events.extend([wheel(-600.0), wheel(-600.0)]);
            events.push(Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0.0, y: -9.0 },
            }));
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
        }
    }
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

/// A scrollbar or a finger already holding the list when a dialog appears
/// moves it no further, and the release still gets through.
#[test]
fn a_drag_behind_ends_cleanly_when_a_dialog_opens() {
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
            assert_eq!(
                screen.scroll_offsets(),
                held,
                "{modal:?}, finger {by_finger}: still dragging behind"
            );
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
            assert_eq!(
                screen.scroll_offsets(),
                released,
                "{modal:?}, finger {by_finger}: the release was lost"
            );
        }
    }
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

/// A dialog with its own scrim would be outside all of the above.
#[test]
fn every_modal_scrim_is_the_shared_one() {
    fn walk(dir: &std::path::Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("the sources").flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, found);
            } else if std::fs::read_to_string(&path)
                .is_ok_and(|source| source.contains(concat!("ScrimKind", "::Modal")))
            {
                found.push(path);
            }
        }
    }
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Vec::new();
    walk(&src, &mut found);
    assert_eq!(found, [src.join("ui/shield.rs")]);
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
