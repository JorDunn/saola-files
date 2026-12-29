//! What a slow inline rename leaves behind: the row, the rename field, the
//! undo entry and the notice, whatever the person does while it runs.

use std::ffi::OsString;

use iced::keyboard;
use skidbladnir::tr;
use skidbladnir::ui::explorer;

use super::*;

/// The bench's rename field holds "typed" for the file `a`.
fn sent(bench: &Bench) -> undo::UndoEntry {
    undo::UndoEntry::Rename {
        from: bench.dir.join("a"),
        to: bench.dir.join("typed"),
    }
}

/// The newest undo entry that is not one of the bench's own.
fn new_undo(bench: &mut Bench) -> Option<undo::UndoEntry> {
    let entry = bench.app.undo_stack.pop();
    entry.filter(|entry| {
        !matches!(entry, undo::UndoEntry::Rename { from, .. }
            if *from == bench.dir.join("newer") || *from == bench.dir.join("older"))
    })
}

/// Lets the server answer and hands the app the result.
async fn finish(bench: &mut Bench, work: Task<Message>) {
    let mut work = Box::pin(result(work));
    assert!((&mut work).now_or_never().is_none(), "held back");
    bench.gate.add_permits(1);
    let message = work.await.expect("a result");
    let _ = bench.app.update(message);
    assert!(!bench.app.file_work_busy());
}

fn type_name(bench: &mut Bench, name: &str) {
    let _ = bench.view(dirview::Message::RenameChanged(name.to_owned()));
}

/// The item the rename field belongs to, what is typed in it, and whether it
/// shows an error.
fn field(bench: &Bench) -> Option<(OsString, String, bool)> {
    let state = bench.app.focused_view().expect("a view").rename_state()?;
    Some((
        state.original.clone(),
        state.buffer.clone(),
        state.error.is_some(),
    ))
}

fn open_field(item: &str, text: &str) -> Option<(OsString, String, bool)> {
    Some((item.into(), text.to_owned(), false))
}

fn selected(bench: &Bench) -> Vec<OsString> {
    let view = bench.app.focused_view().expect("a view");
    let entries = view.selected_entries();
    entries.iter().map(|entry| entry.name.clone()).collect()
}

fn headline(bench: &Bench) -> Option<String> {
    let notice = bench.app.error_notice.notice()?;
    Some(notice.summary().headline.clone())
}

const FAILED: &str = "Couldn't rename “a” to “typed”: permission denied.";
const FAILED_ELSEWHERE: &str = "Couldn't rename “a” to “typed” in “srv”: permission denied.";

/// Escape and F2: a field on the same item again, which takes text while the
/// rename runs.
fn open_again(bench: &mut Bench) {
    let _ = bench.view(dirview::Message::RenameCancelled);
    let _ = bench.view(dirview::Message::Action(Action::Rename));
}

#[tokio::test]
async fn a_new_name_typed_after_a_rename_is_sent_for_the_item_as_it_is_then() {
    let mut bench = Bench::new(Ending::Success);
    let work = RENAME(&mut bench);
    open_again(&mut bench);
    type_name(&mut bench, "later");
    finish(&mut bench, work).await;

    assert_eq!(selected(&bench), ["typed"]);
    assert_eq!(new_undo(&mut bench), Some(sent(&bench)));
    // The text stays in the field, which is on the renamed row now.
    assert_eq!(field(&bench), open_field("typed", "later"));

    // It is sent when the person says so, for the item under its new name.
    let work = RENAME(&mut bench);
    finish(&mut bench, work).await;
    assert_eq!(selected(&bench), ["later"]);
    assert_eq!(field(&bench), None);
    let second = undo::UndoEntry::Rename {
        from: bench.dir.join("typed"),
        to: bench.dir.join("later"),
    };
    assert_eq!(new_undo(&mut bench), Some(second));
}

const RUNNING_WORDS: &str = "Nothing opens while a rename is running";

fn status(bench: &Bench) -> String {
    let view = bench.app.focused_view().expect("a view");
    skidbladnir::ui::statusbar::start_text(&view.summary())
}

/// A key that no widget used, as the list hears it.
fn key(key: keyboard::Key, text: Option<&str>) -> dirview::Message {
    dirview::Message::Keyboard(keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: text.map(Into::into),
        repeat: false,
    })
}

fn named(named: keyboard::key::Named) -> dirview::Message {
    key(keyboard::Key::Named(named), None)
}

/// Sends the rename, then does `between`, then presses Enter again, as the
/// field and the list would hear it. Nothing more may be asked of the server
/// or said, and the one rename ends as ever.
async fn second_enter_does_nothing(between: &[dirview::Message], enter: dirview::Message) -> Bench {
    let mut bench = Bench::new(Ending::Success);
    let work = RENAME(&mut bench);
    for message in between {
        let _ = bench.view(message.clone());
    }
    let _ = bench.view(enter);
    assert_eq!(headline(&bench), None);
    finish(&mut bench, work).await;
    assert_eq!(headline(&bench), None);
    assert_eq!(new_undo(&mut bench), Some(sent(&bench)));
    bench
}

#[tokio::test]
async fn enter_twice_renames_once_and_reports_nothing() {
    use keyboard::key::Named;
    // From the field, and from a key that the list hears.
    for enter in [dirview::Message::RenameSubmitted, named(Named::Enter)] {
        let bench = second_enter_does_nothing(&[], enter).await;
        assert_eq!(field(&bench), None);
        assert_eq!(selected(&bench), ["typed"]);
    }
}

#[tokio::test]
async fn enter_after_f5_says_why_nothing_opens() {
    use keyboard::key::Named;
    let mut bench = Bench::new(Ending::Success);
    let work = RENAME(&mut bench);
    let refresh = bench.view(named(Named::F5));
    assert!(refresh.units() > 0, "F5 reads the folder again");
    assert_ne!(status(&bench), RUNNING_WORDS, "nothing asked for yet");
    let enter = bench.view(named(Named::Enter));
    assert_eq!(enter.units(), 0);
    assert_eq!(status(&bench), RUNNING_WORDS);
    assert_eq!(headline(&bench), None);
    finish(&mut bench, work).await;
    assert_ne!(status(&bench), RUNNING_WORDS);
    assert_eq!(headline(&bench), None);
}

#[tokio::test]
async fn enter_after_escape_or_a_click_elsewhere_reports_no_failed_rename() {
    use keyboard::key::Named;
    let escape = named(Named::Escape);
    for between in [escape, dirview::Message::RowClicked(2)] {
        let mut bench = Bench::new(Ending::Success);
        let work = RENAME(&mut bench);
        let _ = bench.view(between);
        let _ = bench.view(dirview::Message::RenameSubmitted);
        assert_eq!(headline(&bench), None);
        finish(&mut bench, work).await;
        assert_eq!(headline(&bench), None);
        assert_eq!(new_undo(&mut bench), Some(sent(&bench)));
    }
}

#[tokio::test]
async fn enter_after_f2_on_another_item_reports_no_failed_rename() {
    use keyboard::key::Named;
    let f2 = key(keyboard::Key::Named(Named::F2), None);
    let between = [dirview::Message::RowClicked(2), f2];
    let bench = second_enter_does_nothing(&between, named(Named::Enter)).await;
    assert_eq!(field(&bench), None);
}

#[tokio::test]
async fn a_rename_of_another_item_during_a_rename_is_refused_once_by_name() {
    let mut bench = Bench::new(Ending::Success);
    let work = RENAME(&mut bench);
    let _ = bench.view(dirview::Message::RenameCancelled);
    let _ = bench.view(dirview::Message::RowClicked(2));
    let _ = bench.view(dirview::Message::Action(Action::Rename));
    type_name(&mut bench, "c2");
    assert_eq!(RENAME(&mut bench).units(), 0);
    let refused = "Couldn't rename “c”: another file operation is still running.";
    assert_eq!(headline(&bench).as_deref(), Some(refused));
    finish(&mut bench, work).await;
    assert_eq!(field(&bench), open_field("c", "c2"));
}

#[tokio::test]
async fn what_is_typed_during_a_rename_is_turned_down_in_words_and_never_sent() {
    use keyboard::key::Named;
    let character = key(keyboard::Key::Character("x".into()), Some("x"));
    for typed in [character, named(Named::Backspace), named(Named::Delete)] {
        let mut bench = Bench::new(Ending::Success);
        let work = RENAME(&mut bench);
        type_name(&mut bench, "later");
        assert_eq!(field(&bench), open_field("a", "typed"));
        let _ = bench.view(typed);
        assert_eq!(status(&bench), RUNNING_WORDS);
        finish(&mut bench, work).await;
        assert_eq!(field(&bench), None);
        assert_eq!(selected(&bench), ["typed"]);
    }
}

#[tokio::test]
async fn a_rename_that_fails_after_a_second_enter_is_told_once_and_can_be_retried() {
    let mut bench = Bench::new(Ending::Failure);
    let work = RENAME(&mut bench);
    let _ = bench.view(dirview::Message::RenameSubmitted);
    finish(&mut bench, work).await;
    assert_eq!(field(&bench), Some(("a".into(), "typed".to_owned(), true)));
    assert_eq!(headline(&bench), None);
    assert_ne!(status(&bench), RUNNING_WORDS);
    type_name(&mut bench, "later");
    assert_eq!(field(&bench), open_field("a", "later"));
    assert!(RENAME(&mut bench).units() > 0, "sent again");
}

#[tokio::test]
async fn a_rename_that_is_never_answered_leaves_the_field_to_escape() {
    use keyboard::key::Named;
    let mut bench = Bench::new(Ending::Success);
    let _work = RENAME(&mut bench);
    let _ = bench.view(dirview::Message::RenameSubmitted);
    assert_eq!(status(&bench), RUNNING_WORDS);
    let _ = bench.view(named(Named::Escape));
    assert_eq!(field(&bench), None);
    assert_ne!(status(&bench), RUNNING_WORDS);
    assert_eq!(headline(&bench), None);
}

#[tokio::test]
async fn a_view_that_leaves_during_a_rename_keeps_no_words_about_it() {
    let mut bench = Bench::new(Ending::Success);
    let work = RENAME(&mut bench);
    let _ = bench.view(dirview::Message::RenameSubmitted);
    let elsewhere = Location::parse("sftp://elsewhere.invalid/");
    let id = bench.app.focused;
    let view = explorer::find_mut(&mut bench.app.views, id).expect("a view");
    let _ = view.navigate(elsewhere.clone());
    let _ = bench.view(dirview::Message::Listed(elsewhere, Ok(files())));
    assert_ne!(status(&bench), RUNNING_WORDS);
    let _ = bench.view(dirview::Message::RenameSubmitted);
    finish(&mut bench, work).await;
    assert_eq!(headline(&bench), None);
}

#[tokio::test]
async fn escape_during_a_rename_hides_neither_its_undo_entry_nor_its_failure() {
    for ending in [Ending::Success, Ending::Failure] {
        let mut bench = Bench::new(ending);
        let work = RENAME(&mut bench);
        let _ = bench.view(dirview::Message::RenameCancelled);
        finish(&mut bench, work).await;
        assert_eq!(field(&bench), None);
        if ending == Ending::Success {
            assert_eq!(selected(&bench), ["typed"]);
            assert_eq!(new_undo(&mut bench), Some(sent(&bench)));
            assert_eq!(headline(&bench), None);
        } else {
            assert_eq!(selected(&bench), ["a"]);
            assert_eq!(new_undo(&mut bench), None);
            assert_eq!(headline(&bench).as_deref(), Some(FAILED));
        }
    }
}

#[tokio::test]
async fn a_rename_that_ends_after_leaving_can_be_undone_or_is_reported() {
    for close in [false, true] {
        let mut bench = finish_after_leaving(Ending::Success, RENAME, close).await;
        assert_eq!(new_undo(&mut bench), Some(sent(&bench)), "closed: {close}");
        assert_eq!(headline(&bench), None);

        let mut bench = finish_after_leaving(Ending::Failure, RENAME, close).await;
        assert_eq!(new_undo(&mut bench), None, "closed: {close}");
        assert_eq!(headline(&bench).as_deref(), Some(FAILED_ELSEWHERE));
    }
}

#[tokio::test]
async fn a_late_result_leaves_the_rename_of_another_item_alone() {
    for ending in [Ending::Success, Ending::Failure] {
        let mut bench = Bench::new(ending);
        let work = RENAME(&mut bench);
        // Out of the folder, back, and F2 on `c`.
        for place in [
            Location::parse("sftp://elsewhere.invalid/"),
            bench.dir.clone(),
        ] {
            let id = bench.app.focused;
            let view = skidbladnir::ui::explorer::find_mut(&mut bench.app.views, id);
            let _ = view.expect("a view").navigate(place);
        }
        let _ = bench.view(dirview::Message::Listed(bench.dir.clone(), Ok(files())));
        let _ = bench.view(dirview::Message::RowClicked(2));
        let _ = bench.view(dirview::Message::Action(Action::Rename));
        type_name(&mut bench, "c2");

        finish(&mut bench, work).await;
        assert_eq!(field(&bench), open_field("c", "c2"));
        assert_eq!(selected(&bench), ["c"]);
        if ending == Ending::Success {
            assert_eq!(new_undo(&mut bench), Some(sent(&bench)));
        } else {
            assert_eq!(new_undo(&mut bench), None);
            assert_eq!(headline(&bench).as_deref(), Some(FAILED));
        }
    }
}

#[tokio::test]
async fn a_field_opened_again_on_the_same_item_follows_its_new_name() {
    for (typed, kept) in [(None, "typed"), (Some("third"), "third")] {
        let mut bench = Bench::new(Ending::Success);
        let work = RENAME(&mut bench);
        let _ = bench.view(dirview::Message::RenameCancelled);
        let _ = bench.view(dirview::Message::Action(Action::Rename));
        if let Some(name) = typed {
            type_name(&mut bench, name);
        }
        finish(&mut bench, work).await;
        assert_eq!(field(&bench), open_field("typed", kept));
    }
}

#[tokio::test]
async fn a_failure_is_not_shown_as_if_it_were_about_newer_text() {
    let mut bench = Bench::new(Ending::Failure);
    let work = RENAME(&mut bench);
    open_again(&mut bench);
    type_name(&mut bench, "later");
    finish(&mut bench, work).await;
    assert_eq!(field(&bench), open_field("a", "later"));
    assert_eq!(headline(&bench).as_deref(), Some(FAILED));
}

#[tokio::test]
async fn a_failure_with_nothing_else_going_on_is_said_in_the_field_only() {
    let mut bench = Bench::new(Ending::Failure);
    let work = RENAME(&mut bench);
    finish(&mut bench, work).await;
    assert_eq!(field(&bench), Some(("a".into(), "typed".to_owned(), true)));
    assert_eq!(headline(&bench), None);
}

#[tokio::test]
async fn a_failure_behind_the_trash_is_reported_where_it_can_be_seen() {
    let mut bench = Bench::new(Ending::Failure);
    let work = RENAME(&mut bench);
    // Not run: it lists the real trash.
    let _ = bench.app.navigate_active(core::places::trash_location());
    finish(&mut bench, work).await;
    assert_eq!(headline(&bench).as_deref(), Some(FAILED_ELSEWHERE));
}

#[tokio::test]
async fn a_failure_on_an_item_that_is_gone_is_reported_and_closes_the_field() {
    let mut bench = Bench::new(Ending::Failure);
    let work = RENAME(&mut bench);
    let _ = bench.view(dirview::Message::Watch(vec![DirEvent::Removed("a".into())]));
    finish(&mut bench, work).await;
    // Open, it would take the keys without being on screen.
    assert_eq!(field(&bench), None);
    assert_eq!(headline(&bench).as_deref(), Some(FAILED));
}

/// A listing asked for before the rename can still hold the old name.
#[tokio::test]
async fn a_folder_that_is_loading_when_a_rename_ends_is_listed_again() {
    let mut bench = Bench::new(Ending::Success);
    let work = RENAME(&mut bench);
    let refresh = bench.view(dirview::Message::Action(Action::Refresh));
    let mut work = Box::pin(result(work));
    assert!((&mut work).now_or_never().is_none(), "held back");
    bench.gate.add_permits(1);
    let ended = work.await.expect("a result");
    let again = bench.app.update(ended);
    let old = result(refresh).await.expect("a listing");
    let _ = bench.app.update(old);
    // The look at the renamed item, for its undo entry, comes back as well.
    let mut again = task::into_stream(again).expect("work");
    let mut listed = false;
    while let Some(action) = again.next().await {
        if let Work::Output(Message::Explorer(explorer::Message::Directory(_, message))) = action {
            listed |= matches!(message, dirview::Message::Read(_, dir, _) if dir == bench.dir);
        }
    }
    assert!(listed, "not listed again");
}

/// The field moves with its row. Its focus has to come along, or what is
/// typed next goes nowhere.
#[tokio::test]
async fn typing_goes_on_when_the_renamed_row_moves() {
    for layout in ["list", "grid"] {
        let contents = format!("view = \"{layout}\"");
        let mut bench = Bench::with_config(Ending::Success, &contents);
        let work = RENAME(&mut bench);
        open_again(&mut bench);
        type_name(&mut bench, "later");
        let mut screen = screen(&mut bench, (1100.0, 720.0));
        let focus = iced::widget::operation::focus(dirview::RENAME_INPUT_ID);
        screen.run(focus);
        assert!(screen.focused_field().is_some(), "{layout}: before");
        bench.gate.add_permits(1);
        let message = result(work).await.expect("a result");
        // `a` was the first of three rows; `typed` is the last.
        screen.update(message);
        assert!(screen.focused_field().is_some(), "{layout}: after");
    }
}

/// The renamed row can end far outside the part of the list on screen, and
/// the cursor can be on another row by then.
#[tokio::test]
async fn typing_goes_on_when_the_renamed_row_moves_out_of_view() {
    for (layout, elsewhere) in [("list", false), ("list", true), ("grid", false)] {
        let when = format!("{layout}, cursor elsewhere: {elsewhere}");
        let contents = format!("view = \"{layout}\"");
        let mut bench = Bench::with_config(Ending::Success, &contents);
        let mut many = vec![file("a")];
        many.extend((0..400).map(|n| file(&format!("b{n:03}"))));
        let _ = bench.view(dirview::Message::Listed(bench.dir.clone(), Ok(many)));
        let work = RENAME(&mut bench);
        open_again(&mut bench);
        type_name(&mut bench, "later");
        if elsewhere {
            let _ = bench.view(dirview::Message::RowClicked(3));
        }
        let mut screen = screen(&mut bench, (1100.0, 720.0));
        screen.run(iced::widget::operation::focus(dirview::RENAME_INPUT_ID));
        assert!(screen.focused_field().is_some(), "{when}: before");

        bench.gate.add_permits(1);
        screen.update(result(work).await.expect("a result"));
        // The next event draws the list where it is now.
        screen.move_to(iced::Point::new(1.0, 1.0));
        let field = iced::widget::Id::new(dirview::RENAME_INPUT_ID);
        assert_eq!(screen.focused_field(), Some(field), "{when}: after");
        assert!(screen.find("b399").is_some(), "{when}: the end of the list");
    }
}

/// Rename on a server, open the field again, and click Undo in the notice.
#[tokio::test]
async fn typing_goes_on_after_undo_is_clicked_on_a_server() {
    for (layout, row) in [("list", 2), ("grid", 2), ("list", 0)] {
        let when = format!("{layout}, row {row}");
        let contents = format!("view = \"{layout}\"");
        let mut bench = Bench::with_config(Ending::Success, &contents);
        let work = RENAME(&mut bench);
        finish(&mut bench, work).await;
        let _ = bench.view(dirview::Message::RenameCancelled);
        let _ = bench.view(dirview::Message::RowClicked(row));
        let _ = bench.view(dirview::Message::Action(Action::Rename));
        type_name(&mut bench, "later");
        let mut screen = screen(&mut bench, (1100.0, 720.0));
        screen.run(iced::widget::operation::focus(dirview::RENAME_INPUT_ID));
        let field = screen.focused_field();
        assert!(field.is_some(), "{when}: before");

        screen.click(&tr!("undo-button"));
        assert!(screen.app.undo_toast.is_none(), "{when}: the click landed");
        assert_eq!(screen.focused_field(), field, "{when}: after");
        screen.type_text("2");
        let view = screen.app.focused_view().expect("a view");
        let typed = view.rename_state().map(|state| state.buffer.clone());
        assert_eq!(typed.as_deref(), Some("later2"), "{when}");
    }
}

/// The keyboard belongs to what is in front of the list.
#[tokio::test]
async fn a_renamed_row_that_moves_takes_no_focus_from_a_question() {
    let mut bench = Bench::new(Ending::Success);
    let work = RENAME(&mut bench);
    open_again(&mut bench);
    type_name(&mut bench, "later");
    let _ = bench.app.ask_to_delete(vec![bench.dir.join("b")]);
    let mut screen = screen(&mut bench, (1100.0, 720.0));
    bench.gate.add_permits(1);
    screen.update(result(work).await.expect("a result"));
    let field = iced::widget::Id::new(dirview::RENAME_INPUT_ID);
    assert_ne!(screen.focused_field(), Some(field));
}
