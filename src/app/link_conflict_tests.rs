//! The question about a folder that meets a link, in the app's window: its
//! buttons and keys, its layout, and what can be undone afterwards.

use std::path::{Path, PathBuf};

use iced::futures::StreamExt;
use iced::futures::channel::mpsc;
use iced::keyboard::{Modifiers, key::Named};
use iced::{Rectangle, Size};
use midgard::overflow;
use skidbladnir::core::fs::ops::{self, LinkChoice, LinkConflict, LinkDecision, MergeOffer};
use skidbladnir::core::fs::undo;
use skidbladnir::core::vfs::Location;
use skidbladnir::{cli, config, core};

use super::test_support::Screen;
use super::tests::settle;
use super::{App, Message};

fn app() -> App {
    App::new(
        config::Config::default(),
        cli::Cli::default(),
        core::state::Store::default(),
    )
    .0
}

/// A window asking about `conflict`, and where the answer arrives.
fn asking(conflict: LinkConflict, size: (f32, f32)) -> (Screen, mpsc::Receiver<LinkDecision>) {
    let (reply, answers) = mpsc::channel(1);
    let mut screen = Screen::new(app(), size.0, size.1);
    screen.update(Message::OpEvent(ops::OpEvent::LinkConflict {
        conflict,
        reply,
    }));
    screen.resize(size.0, size.1);
    (screen, answers)
}

fn conflict(merge: MergeOffer) -> LinkConflict {
    LinkConflict {
        source: Location::local("/src/photos"),
        dest: Location::local("/dst/photos"),
        leads_to: Some("/disk/pictures".into()),
        merge,
    }
}

/// How the title begins, before the name.
const TITLE: &str = "A link has this name";
const FOR_ALL: &str = "Do this for every folder that meets a link";

#[test]
fn each_button_sends_its_own_answer() {
    for (button, choice) in [
        ("Merge", LinkChoice::Merge),
        ("Overwrite", LinkChoice::Overwrite),
        ("Cancel", LinkChoice::Cancel),
    ] {
        for for_all in [false, true] {
            let (mut screen, mut answers) = asking(conflict(MergeOffer::Possible), (1100.0, 720.0));
            if for_all {
                screen.click(FOR_ALL);
            }
            assert!(answers.try_recv().is_err(), "not answered yet");
            screen.click(button);
            let answer = answers.try_recv().expect("an answer");
            assert_eq!((answer.choice, answer.apply_to_all), (choice, for_all));
            assert!(screen.app.pending_link_conflict.is_none(), "{button}");
        }
    }
}

#[test]
fn no_key_answers_the_question_or_reaches_what_is_behind_it() {
    let (mut screen, mut answers) = asking(conflict(MergeOffer::Possible), (1100.0, 720.0));
    for key in [
        Named::Escape,
        Named::Enter,
        Named::Tab,
        Named::Space,
        Named::Delete,
        Named::F5,
    ] {
        screen.press(key, Modifiers::empty());
        assert!(answers.try_recv().is_err(), "{key:?}");
        assert!(screen.app.pending_link_conflict.is_some(), "{key:?}");
    }
    assert!(screen.app.pending_delete.is_none());
}

#[test]
fn merge_is_offered_only_where_it_is_possible() {
    for merge in [
        MergeOffer::Possible,
        MergeOffer::Refused,
        MergeOffer::NoFolder,
    ] {
        let (mut screen, _answers) = asking(conflict(merge), (1100.0, 720.0));
        let offered = merge == MergeOffer::Possible;
        assert_eq!(screen.find("Merge").is_some(), offered, "{merge:?}");
        for button in ["Overwrite", "Cancel"] {
            assert!(screen.find(button).is_some(), "{merge:?} {button}");
        }
        for ordinary in ["Skip", "Keep both"] {
            assert_eq!(screen.find(ordinary), None, "{merge:?} {ordinary}");
        }
    }
}

#[test]
fn all_of_the_question_can_be_read_in_a_small_window() {
    let long = "a-very-long-name-".repeat(14);
    let long_path = format!("/{long}/{long}/{long}");
    for size in [(1100.0, 720.0), (480.0, 360.0), (420.0, 360.0)] {
        for merge in [
            MergeOffer::Possible,
            MergeOffer::Refused,
            MergeOffer::NoFolder,
        ] {
            for is_long in [false, true] {
                let mut conflict = conflict(merge);
                if is_long {
                    conflict.source = Location::local(format!("{long_path}/{long}"));
                    conflict.dest = conflict.source.clone();
                    conflict.leads_to = Some(PathBuf::from(&long_path));
                }
                let when = format!("{size:?} {merge:?}, long: {is_long}");
                let (mut screen, _answers) = asking(conflict, size);
                let window = Rectangle::with_size(Size::new(size.0, size.1));
                for text in ["Overwrite", "Cancel", FOR_ALL] {
                    let bounds = screen.text_bounds(text).expect("there");
                    assert!(bounds.is_within(&window), "{when}: {text} {bounds:?}");
                }
                let ground = midgard::ColorExt::into_iced(
                    screen
                        .app
                        .theme
                        .ground(midgard::Chrome::Window)
                        .surface
                        .raised,
                );
                let about = match merge {
                    MergeOffer::Possible => Some(
                        "Merge puts the files into the folder the link leads to and keeps the \
                         link.",
                    ),
                    MergeOffer::Refused => Some(
                        "Merge isn't possible: that folder can't be read, or it is, holds or is \
                         inside the one you are pasting.",
                    ),
                    MergeOffer::NoFolder => None,
                };
                let about_overwrite = "Overwrite replaces the link with your folder. What it \
                                       leads to stays unchanged.";
                for text in about.into_iter().chain([about_overwrite]) {
                    screen.assert_readable(text, ground, &when);
                }
                // How much of the name is seen depends on the fonts. What
                // the title says about it is seen with any of them.
                assert_title_says_it(&mut screen, size, &when);
                let start = "You are pasting";
                let shown = screen.find_starting(start).expect("there");
                screen.resize(size.0, 2000.0);
                let whole = screen.find_starting(start).expect("there");
                screen.resize(size.0, size.1);
                let missing = whole.height - shown.height;
                assert!(missing < 0.1, "{when}: {start} is cut off");
            }
        }
    }
}

/// Fails unless all of the title up to the name can be seen. How many lines
/// that takes depends on the fonts, so it is measured: by the same title
/// without a name. Where no text is drawn there is nothing to see.
fn assert_title_says_it(screen: &mut Screen, size: (f32, f32), when: &str) {
    if !screen.draws_text() {
        return;
    }
    let mut unnamed = conflict(MergeOffer::Possible);
    unnamed.dest = Location::local("/");
    let (mut without, _answers) = asking(unnamed, (size.0, 2000.0));
    let needed = without.find_starting(TITLE).expect("there").height;
    let title = screen.find_starting(TITLE).expect("there");
    let window = Rectangle::with_size(Size::new(size.0, size.1));
    assert!(title.is_within(&window), "{when}: {title:?}");
    assert!(
        title.height > needed - 0.1,
        "{when}: {title:?}, needs {needed}"
    );
    assert_name_is_cut(screen, when);
}

/// Fails unless the name in the title was cut to about a line of the dialog.
/// A name left long runs over more lines than a small window has.
fn assert_name_is_cut(screen: &mut Screen, when: &str) {
    let sizes = &screen.app.theme.sizes;
    let size = screen.app.theme.typography.roles.dialog_title.size;
    let units = overflow::unit_budget(sizes.dialog_width, size);
    let whole = skidbladnir::tr!("link-conflict-title", name = "\0");
    let (before, after) = whole.split_once('\0').expect("the name is in it");
    let title = screen.content_starting(TITLE).expect("there");
    let name = title
        .strip_prefix(before)
        .and_then(|rest| rest.strip_suffix(after))
        .expect("the title around the name");
    assert_eq!(overflow::truncate(name, units), name, "{when}");
}

/// The name may be cut off when its letters are wide, but not what it is.
#[test]
fn the_widest_name_leaves_the_title_readable() {
    let name = "W".repeat(255);
    let path = format!("/{name}/{name}");
    for size in [(480.0, 360.0), (420.0, 360.0)] {
        for merge in [
            MergeOffer::Possible,
            MergeOffer::Refused,
            MergeOffer::NoFolder,
        ] {
            let mut conflict = conflict(merge);
            conflict.source = Location::local(&path);
            conflict.dest = conflict.source.clone();
            conflict.leads_to = Some(PathBuf::from(&path));
            let (mut screen, _answers) = asking(conflict, size);
            let when = format!("{size:?} {merge:?}");
            let window = Rectangle::with_size(Size::new(size.0, size.1));
            assert_title_says_it(&mut screen, size, &when);
            for button in ["Overwrite", "Cancel"] {
                let bounds = screen.text_bounds(button).expect("there");
                assert!(bounds.is_within(&window), "{when}: {button} {bounds:?}");
            }
        }
    }
}

/// The whole way on real files, from the paste to the end.
#[tokio::test]
async fn an_answered_question_is_carried_out_and_a_merge_can_be_undone() {
    for kind in [ops::OpKind::Copy, ops::OpKind::Move] {
        for button in ["Merge", "Overwrite", "Cancel"] {
            let root = std::env::temp_dir().join(format!(
                "skidbladnir-app-link-{}-{kind:?}-{button}",
                std::process::id()
            ));
            let at = |path: &str| root.join(path);
            for folder in ["src/x", "dst", "home"] {
                std::fs::create_dir_all(at(folder)).unwrap();
            }
            std::fs::write(at("src/x/new"), b"new").unwrap();
            std::fs::write(at("home/old"), b"old").unwrap();
            std::os::unix::fs::symlink(at("home"), at("dst/x")).unwrap();

            let mut screen = Screen::new(app(), 1100.0, 720.0);
            let sources = vec![Location::local(at("src/x"))];
            let _ = screen
                .app
                .submit_paste_op(kind, sources, Location::local(at("dst")));
            let mut events = ops::run(screen.app.active_op.as_ref().expect("it started"));
            while let Some(event) = events.next().await {
                let asks = matches!(event, ops::OpEvent::LinkConflict { .. });
                screen.update(Message::OpEvent(event));
                if asks {
                    screen.resize(1100.0, 720.0);
                    screen.click(button);
                }
            }

            let is =
                |path: &str, holds: &[u8]| std::fs::read(at(path)).is_ok_and(|data| data == holds);
            let is_link =
                |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink());
            let when = format!("{kind:?} {button}");
            assert!(screen.app.active_op.is_none(), "{when}: it ended");
            assert!(!screen.app.error_notice.is_showing(), "{when}");
            assert_eq!(is("home/new", b"new"), button == "Merge", "{when}");
            assert_eq!(is_link(&at("dst/x")), button != "Overwrite", "{when}");
            assert_eq!(is("dst/x/new", b"new"), button != "Cancel", "{when}");
            let stays = kind == ops::OpKind::Copy || button == "Cancel";
            assert_eq!(is("src/x/new", b"new"), stays, "{when}");
            assert!(is("home/old", b"old"), "{when}");
            let offered = kind == ops::OpKind::Move && button == "Merge";
            assert_eq!(screen.app.undo_toast.is_some(), offered, "{when}");
            let moved = kind == ops::OpKind::Move && button != "Cancel";
            assert_eq!(!screen.app.undo_stack.is_empty(), moved, "{when}");

            let task = screen.app.start_undo();
            settle(&mut screen.app, task).await;
            assert!(is("home/old", b"old"), "{when}");
            assert_eq!(is("src/x/new", b"new"), stays || offered, "{when}");
            let notice = screen.app.error_notice.notice();
            let told = notice.map(|notice| notice.summary().headline.clone());
            if offered {
                assert_eq!(told, None, "{when}");
                assert!(is_link(&at("dst/x")) && !at("home/new").exists(), "{when}");
            } else if moved {
                let told = told.expect("a notice");
                assert!(told.contains("“x” replaced another item"), "{told}");
                assert!(is("dst/x/new", b"new"), "{when}");
            }
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}

/// The link was renamed before it was replaced. Without what tells items
/// apart, as on a server, the undo of that rename must not take the folder.
#[tokio::test]
async fn an_older_undo_step_leaves_the_folder_that_replaced_its_link() {
    for for_all in [false, true] {
        let root = std::env::temp_dir().join(format!(
            "skidbladnir-app-link-older-{}-{for_all}",
            std::process::id()
        ));
        let at = |path: &str| root.join(path);
        for folder in ["src/w", "src/x", "dst", "home"] {
            std::fs::create_dir_all(at(folder)).unwrap();
        }
        for link in ["dst/w", "dst/x"] {
            std::os::unix::fs::symlink(at("home"), at(link)).unwrap();
        }
        // With an answer for all, `x` is replaced without a question.
        let names: &[&str] = if for_all {
            &["src/w", "src/x"]
        } else {
            &["src/x"]
        };
        let mut screen = Screen::new(app(), 1100.0, 720.0);
        screen.app.undo_stack.push(undo::UndoEntry::Rename {
            from: Location::local(at("dst/before")),
            to: Location::local(at("dst/x")),
        });
        let _ = screen.app.submit_paste_op(
            ops::OpKind::Copy,
            names.iter().map(|name| Location::local(at(name))).collect(),
            Location::local(at("dst")),
        );
        let mut events = ops::run(screen.app.active_op.as_ref().expect("it started"));
        while let Some(event) = events.next().await {
            let asks = matches!(event, ops::OpEvent::LinkConflict { .. });
            screen.update(Message::OpEvent(event));
            if asks {
                screen.resize(1100.0, 720.0);
                if for_all {
                    screen.click(FOR_ALL);
                }
                screen.click("Overwrite");
            }
        }
        let is_folder =
            || std::fs::symlink_metadata(at("dst/x")).is_ok_and(|meta| meta.file_type().is_dir());
        assert!(is_folder(), "it was replaced");
        let task = screen.app.start_undo();
        settle(&mut screen.app, task).await;
        assert!(is_folder() && !at("dst/before").exists(), "{for_all}");
        assert!(screen.app.error_notice.is_showing(), "it says why");
        let _ = std::fs::remove_dir_all(&root);
    }
}
