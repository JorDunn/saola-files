//! Showing failures in the window: `App`'s side of
//! `ui::dialogs::error_notice`.
//!
//! # Reporting a failure (the API other features call)
//!
//! Build one [`Failure`] per thing that failed, pick the [`Operation`]
//! (both in `core::failure`), and attach the **incident**: one user action,
//! or one engine operation, with everything that failed inside it.
//!
//! - Mint the incident when the action *starts*: `self.new_incident()`
//!   (needs `&mut self`), and carry the `Incident` (it is `Copy`) into the
//!   tasks the action spawns.
//! - From a `Task::perform` completion closure, which has no `self`: return
//!   `failed(incident, operation, failures)` as the `Message`.
//! - From `&mut self` code that is its own whole action (an `Event`
//!   handler that fails synchronously): `self.report_new(operation,
//!   failures)` mints and reports in one step.
//! - From `&mut self` code that already holds an incident:
//!   `self.report_failures(incident, operation, failures)`.
//! - To turn a request down because another operation is running:
//!   `self.report_refusal(operation, failures)`, never `report_new`: a
//!   refusal is replaced by the next one, a failure never is.
//!
//! Failures sharing an incident and an operation aggregate into one notice;
//! any other failure gets its own, so none hides another (see
//! `ui::dialogs::error_notice`).
//! The sentence, the grouping and the Details list are all derived; nothing
//! here words anything. stderr logging stays at the call site, next to the
//! code that knows the raw error.
//!
//! # How each path identifies its incident
//!
//! - copy/move/trash/delete: one per engine op, minted in
//!   `submit_paste_op` / `start_delete` and kept per op id (`Incidents`);
//! - undo, clipboard write, open, open with, open terminal, custom action:
//!   one per user action, minted where the action is handled;
//! - trash-browser restore/empty: minted by the browser when the request is
//!   made and carried in its result message;
//! - New Folder/File: minted by the view when the create starts and carried
//!   in `CreateResult` and `Event::Failed`.
//!
//! # Escape
//!
//! The routing lives in `App::key_route` (`mod.rs`), the one place that
//! decides where a key goes; this file only supplies [`is_bare_escape`].

use std::collections::HashMap;
use std::ffi::OsString;

use iced::keyboard;
use iced::widget::column;
use iced::{Element, Fill, Task};

use skidbladnir::core::failure::{Failure, Incident, Operation};
use skidbladnir::core::fs::ops::{self, OpKind};
use skidbladnir::core::vfs::{Location, VfsError};
use skidbladnir::ui;
use skidbladnir::ui::dialogs::error_notice;

use super::{App, KeyRoute, Message};

/// The `Message` that reports `failures` of `operation`. For `Task::perform`
/// completion closures; see the module docs.
pub(super) fn failed(incident: Incident, operation: Operation, failures: Vec<Failure>) -> Message {
    Message::ErrorNotice(error_notice::Message::Report(incident, operation, failures))
}

/// Incidents of the copy/move ops in flight, keyed by [`ops::OpId`].
///
/// Today `submit_paste_op` refuses a second op while one runs, so at most
/// one entry exists; it is a map keyed by op id anyway, so the incident
/// travels with *its* op and a future queue of ops cannot make one op's
/// failures merge into another's notice. (Every other path carries its
/// incident in the task or message itself: no shared slot.)
#[derive(Debug, Default)]
pub(super) struct Incidents {
    ops: HashMap<ops::OpId, Incident>,
}

impl Incidents {
    /// Starts the incident for op `id`.
    pub(super) fn begin_op(&mut self, id: ops::OpId) {
        self.ops.insert(id, Incident::mint());
    }

    /// Op `id` is over: hands back its incident (minting one if somehow
    /// absent) and forgets it.
    pub(super) fn end_op(&mut self, id: Option<ops::OpId>) -> Incident {
        id.and_then(|id| self.ops.remove(&id))
            .unwrap_or_else(Incident::mint)
    }
}

/// True for an unmodified Escape key press: the only key that does anything
/// while only the notices can take input.
pub(super) fn is_bare_escape(event: &keyboard::Event) -> bool {
    matches!(
        event,
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            modifiers,
            ..
        } if modifiers.is_empty()
    )
}

/// What a bare Escape does when it is the notices' to use: a press dismisses
/// the newest one. The repeats of a key held down do nothing, so they can't
/// clear away notices nobody has read yet.
pub(super) fn escape_route(event: &keyboard::Event) -> KeyRoute {
    match event {
        keyboard::Event::KeyPressed { repeat: false, .. } => KeyRoute::DismissNotice,
        _ => KeyRoute::Drop,
    }
}

/// The failures of a copy/move op, as the notice wants them: each error
/// names the item it hit, going to `dest_dir` (omitted when the error is
/// about the destination folder itself, where "move X to X" would read as
/// nonsense).
pub(super) fn op_failures(
    kind: OpKind,
    dest_dir: &Location,
    errors: &[(Location, VfsError)],
) -> (Operation, Vec<Failure>) {
    let operation = match kind {
        OpKind::Copy => Operation::Copy,
        OpKind::Move => Operation::Move,
        OpKind::Trash => Operation::Trash,
        OpKind::Delete => Operation::Delete,
    };
    // Trash and delete have no destination: "to <folder>" would be wrong.
    let has_destination = matches!(kind, OpKind::Copy | OpKind::Move);
    let failures = errors
        .iter()
        .map(|(location, err)| {
            let failure = Failure::at(location, err.clone());
            if !has_destination || location == dest_dir {
                failure
            } else {
                failure.into_folder(dest_dir)
            }
        })
        .collect();
    (operation, failures)
}

impl App {
    /// A fresh incident for an action that is starting.
    pub(super) fn new_incident(&mut self) -> Incident {
        Incident::mint()
    }

    /// Shows `failures` of `incident` in the window; see the module docs.
    pub(super) fn report_failures(
        &mut self,
        incident: Incident,
        operation: Operation,
        failures: Vec<Failure>,
    ) {
        self.error_notice.report(incident, operation, failures);
    }

    /// [`Self::report_failures`] when the engine kept only the first few
    /// failures and `omitted` more were only counted.
    pub(super) fn report_failures_omitting(
        &mut self,
        incident: Incident,
        operation: Operation,
        failures: Vec<Failure>,
        omitted: usize,
    ) {
        self.error_notice
            .report_omitting(incident, operation, failures, omitted);
    }

    /// [`Self::report_failures`] for an action that is complete in itself:
    /// mints its incident first.
    pub(super) fn report_new(&mut self, operation: Operation, failures: Vec<Failure>) {
        self.report_failures(Incident::mint(), operation, failures);
    }

    /// Says that a request was turned down because another operation is
    /// running. The next refusal replaces it; it never replaces a failure.
    pub(super) fn report_refusal(&mut self, operation: Operation, failures: Vec<Failure>) {
        self.error_notice.report_refusal(operation, failures);
    }

    /// Called with a trash-browser message *before* the browser handles it:
    /// a failed restore or empty becomes a notice under the incident the
    /// request carried (minted when it was made). The browser's own stderr
    /// line stays.
    pub(super) fn report_trash_failure(&mut self, message: &ui::trashview::Message) {
        use ui::trashview::Message as Trash;
        match message {
            Trash::RestoreResult(incident, name, Err(err)) => {
                self.report_failures(
                    *incident,
                    Operation::Restore,
                    vec![Failure::new(name.clone(), err.clone())],
                );
            }
            Trash::EmptyResult(incident, Err(err)) => {
                self.report_failures(
                    *incident,
                    Operation::EmptyTrash,
                    vec![Failure::new(OsString::new(), err.clone())],
                );
            }
            // The trash was emptied except for these items: each is named,
            // as for any other permanent delete.
            Trash::EmptyResult(incident, Ok(undeleted)) if !undeleted.is_empty() => {
                let failures = undeleted
                    .iter()
                    .map(|item| Failure::new(item.name.clone(), item.error.clone()))
                    .collect();
                self.report_failures(*incident, Operation::Delete, failures);
            }
            _ => {}
        }
    }

    /// `Message::ErrorNotice`'s handling.
    pub(super) fn handle_error_notice(&mut self, message: error_notice::Message) -> Task<Message> {
        error_notice::update(&mut self.error_notice, message);
        Task::none()
    }

    /// Stacks the notices (when there are any) directly under `body`. The
    /// caller then adds the progress strip / undo toast *below the result*,
    /// which is the whole ordering rule: the notices are rows in the footer
    /// column, never an overlay, so they cannot cover the progress strip.
    pub(super) fn with_error_notice<'a>(
        &'a self,
        body: Element<'a, Message>,
    ) -> Element<'a, Message> {
        // A column with or without a notice: iced keeps what it knows about
        // a widget (a text field's focus) only while the tree above it keeps
        // its shape, and a notice can arrive while a name is being typed.
        let notice = self
            .error_notice
            .is_showing()
            .then(|| error_notice::view(&self.theme, &self.error_notice).map(Message::ErrorNotice));
        column![body].extend(notice).width(Fill).height(Fill).into()
    }
}

/// Shared by the tests of every "another operation is running" refusal,
/// here and in the features' own files.
#[cfg(test)]
pub(super) mod refusal_checks {
    use super::*;

    pub(in crate::app) fn app() -> App {
        App::new(
            skidbladnir::config::Config::default(),
            skidbladnir::cli::Cli::default(),
            skidbladnir::core::state::Store::default(),
        )
        .0
    }

    /// A permanent delete of `busy.txt`, already confirmed and submitted the
    /// real way so it has its own incident. Nothing executes it here.
    pub(in crate::app) fn start_op(app: &mut App) {
        app.submit_removal(
            OpKind::Delete,
            vec![Location::local("/nonexistent/busy.txt")],
        );
        assert!(app.active_op.is_some(), "the op was accepted");
    }

    /// The running op ends, unable to delete `busy.txt`.
    pub(in crate::app) fn fail_op(app: &mut App) {
        let location = Location::local("/nonexistent/busy.txt");
        let err = VfsError::PermissionDenied {
            location: location.to_string(),
        };
        let _ = app.handle_op_event(ops::OpEvent::Finished {
            errors: vec![(location, err)],
            omitted: 0,
        });
    }

    pub(in crate::app) fn assert_shows_op_failure(app: &App, when: &str) {
        let shown = app.error_notice.notices().any(|notice| {
            notice.operation() == Operation::Delete
                && notice.total() == 1
                && notice.summary().headline.contains("busy.txt")
        });
        assert!(shown, "{when}: the op's failure is not shown at all");
    }

    /// `refuse` asks for something while an op runs. However the person
    /// deals with that refusal, the op's own failure must still be shown,
    /// and a refusal and a failure already on screen are shown together.
    pub(in crate::app) fn assert_refusal_never_hides_a_failure(
        prepare: impl Fn(&mut App),
        refuse: impl Fn(&mut App),
    ) {
        for dismissed in [false, true] {
            let mut app = app();
            prepare(&mut app);
            start_op(&mut app);
            refuse(&mut app);
            assert!(app.error_notice.is_showing(), "the refusal is worded");
            if dismissed {
                app.error_notice.dismiss_newest();
            }
            fail_op(&mut app);
            assert_shows_op_failure(&app, &format!("refusal dismissed: {dismissed}"));
        }

        // An earlier op's failure is on screen while a second op runs.
        let mut app = app();
        prepare(&mut app);
        start_op(&mut app);
        fail_op(&mut app);
        let _ = app.submit_paste_op(
            OpKind::Copy,
            vec![Location::local("/nonexistent/other")],
            Location::local("/nonexistent"),
        );
        refuse(&mut app);
        assert_shows_op_failure(&app, "refusal over a showing failure");
        let count = app.error_notice.notices().count();
        assert_eq!(count, 2, "the refusal is shown too");
    }
}

#[cfg(test)]
mod tests {
    use super::refusal_checks::{
        app, assert_refusal_never_hides_a_failure, assert_shows_op_failure, fail_op, start_op,
    };
    use super::*;
    use skidbladnir::core::fs::{bulk_rename, undo};
    use ui::dirview::DeleteMode;

    #[test]
    fn a_refused_undo_never_hides_a_failure() {
        assert_refusal_never_hides_a_failure(
            |app| {
                app.push_undo(undo::UndoEntry::New {
                    created: Location::local("/nonexistent/x"),
                });
            },
            |app| {
                let _ = app.start_undo();
            },
        );
    }

    #[test]
    fn a_refused_trash_never_hides_a_failure() {
        assert_refusal_never_hides_a_failure(
            |_| {},
            |app| {
                let _ =
                    app.start_delete(vec![Location::local("/nonexistent/y")], DeleteMode::ToTrash);
            },
        );
    }

    #[test]
    fn a_refused_delete_never_hides_a_failure() {
        assert_refusal_never_hides_a_failure(
            |_| {},
            |app| {
                let _ = app.start_delete(
                    vec![Location::local("/nonexistent/y")],
                    DeleteMode::Permanent,
                );
            },
        );
    }

    fn bulk_request() -> ui::dirview::BulkRenameRequest {
        ui::dirview::BulkRenameRequest {
            dir: Location::local("/nonexistent"),
            selected: vec!["a".into(), "b".into()],
            others: Vec::new(),
        }
    }

    #[test]
    fn a_refused_bulk_rename_dialog_never_hides_a_failure() {
        assert_refusal_never_hides_a_failure(
            |_| {},
            |app| {
                let _ = app.open_bulk_rename(bulk_request());
                assert!(app.pending_bulk_rename.is_none());
            },
        );
    }

    #[test]
    fn a_refused_bulk_rename_apply_never_hides_a_failure() {
        use ui::dialogs::bulk_rename::{Message as Dialog, Mode};
        // The dialog says why it refused, so the refusal is no notice.
        let refuse = |app: &mut App| {
            let before = app.error_notice.notices().count();
            let _ = app.handle_bulk_rename_message(Dialog::ApplyRequested);
            assert!(
                app.pending_bulk_rename.is_some(),
                "refused, so the typed pattern is kept"
            );
            assert_eq!(app.error_notice.notices().count(), before);
        };
        let mut app = app();
        // The dialog is already open when the op starts.
        let _ = app.open_bulk_rename(bulk_request());
        for message in [
            Dialog::ModeSelected(Mode::Numbering),
            Dialog::PatternChanged("new {n}".to_owned()),
        ] {
            let _ = app.handle_bulk_rename_message(message);
        }
        start_op(&mut app);
        refuse(&mut app);
        fail_op(&mut app);
        assert_shows_op_failure(&app, "refused before the failure");
        refuse(&mut app);
        assert_shows_op_failure(&app, "refused after the failure");
    }

    #[test]
    fn a_delete_refused_by_a_bulk_rename_does_not_hide_the_renames_failure() {
        let mut app = app();
        let _running = crate::app::test_support::other_work(&mut app);
        let batch = app.new_incident();
        let _ = app.start_delete(vec![Location::local("/nonexistent/y")], DeleteMode::ToTrash);
        assert!(app.error_notice.is_showing());
        let _ = app.handle_bulk_rename_done(
            batch,
            Location::local("/nonexistent"),
            bulk_rename::ApplyReport {
                failure: Some(bulk_rename::StepFailure {
                    name: "c".into(),
                    target: "C".into(),
                    error: denied("/nonexistent/c").1,
                }),
                ..Default::default()
            },
        );
        let notice = app.error_notice.notice().expect("a notice");
        assert_eq!(notice.operation(), Operation::Rename);
    }

    fn denied(path: &str) -> (Location, VfsError) {
        (
            Location::local(path),
            VfsError::PermissionDenied {
                location: path.to_owned(),
            },
        )
    }

    #[test]
    fn op_failures_name_the_item_and_the_destination_folder() {
        let dest = Location::local("/home/me/Docs");
        let (op, failures) = op_failures(OpKind::Move, &dest, &[denied("/home/me/a.txt")]);
        assert_eq!(op, Operation::Move);
        assert_eq!(failures.len(), 1);
        let sentence = skidbladnir::core::failure::describe(op, &failures[0]);
        assert_eq!(
            sentence,
            "Couldn't move “a.txt” to “Docs”: permission denied."
        );
    }

    #[test]
    fn an_error_about_the_destination_itself_has_no_to_clause() {
        let dest = Location::local("/home/me/Docs");
        let (op, failures) = op_failures(OpKind::Copy, &dest, &[denied("/home/me/Docs")]);
        assert_eq!(op, Operation::Copy);
        assert_eq!(failures[0].destination, None);
    }

    #[test]
    fn trash_and_delete_failures_have_no_destination() {
        let folder = Location::local("/home/me");
        let (op, failures) = op_failures(OpKind::Delete, &folder, &[denied("/home/me/a.txt")]);
        assert_eq!(op, Operation::Delete);
        assert_eq!(failures[0].destination, None);
        assert_eq!(op_failures(OpKind::Trash, &folder, &[]).0, Operation::Trash);
    }

    #[test]
    fn copy_and_move_map_to_their_operations() {
        let dest = Location::local("/d");
        assert_eq!(op_failures(OpKind::Copy, &dest, &[]).0, Operation::Copy);
        assert_eq!(op_failures(OpKind::Move, &dest, &[]).0, Operation::Move);
    }

    // --- several failures at once, in the real window ---

    use crate::app::test_support::Screen;
    use skidbladnir::core::failure::Cause;

    const NO_APP: &str = "Couldn't open “x.zzz”: no app is set up to open this kind of file.";
    const OP_FAILED: &str = "Couldn't delete “busy.txt”: permission denied.";
    const OP_REFUSED: &str = "Couldn't delete “y”: another file operation is still running.";

    fn window() -> Screen {
        Screen::new(app(), 1100.0, 720.0)
    }

    /// Something unrelated fails: a file that no app opens.
    fn fail_open(app: &mut App) {
        app.report_new(
            Operation::Open,
            vec![Failure::new("x.zzz", Cause::NoDefaultApp)],
        );
    }

    fn refuse_delete(app: &mut App) {
        let _ = app.start_delete(
            vec![Location::local("/nonexistent/y")],
            DeleteMode::Permanent,
        );
    }

    #[test]
    fn a_failure_while_an_op_runs_does_not_hide_the_ops_errors() {
        let mut screen = window();
        start_op(&mut screen.app);
        fail_open(&mut screen.app);
        fail_op(&mut screen.app);
        assert!(screen.find(OP_FAILED).is_some(), "the op's error");
        assert!(screen.find(NO_APP).is_some(), "the other failure");
    }

    #[test]
    fn a_failure_after_an_ops_errors_does_not_hide_them() {
        let mut screen = window();
        start_op(&mut screen.app);
        fail_op(&mut screen.app);
        fail_open(&mut screen.app);
        assert!(screen.find(OP_FAILED).is_some(), "the op's error");
        assert!(screen.find(NO_APP).is_some(), "the other failure");
    }

    #[test]
    fn a_refusal_is_shown_beside_a_notice_that_is_already_up() {
        let mut screen = window();
        screen.app.report_new(
            Operation::OpenedCopy,
            vec![Failure::new("n.txt", Cause::from(String::new()))],
        );
        start_op(&mut screen.app);
        refuse_delete(&mut screen.app);
        assert!(screen.find(OP_REFUSED).is_some(), "the refusal");
        assert!(
            screen
                .find_starting("Opened a read-only copy of “n.txt”")
                .is_some()
        );
    }

    #[test]
    fn an_op_that_succeeds_leaves_an_earlier_failure_up() {
        let mut screen = window();
        fail_open(&mut screen.app);
        start_op(&mut screen.app);
        let _ = screen.app.handle_op_event(ops::OpEvent::Finished {
            errors: Vec::new(),
            omitted: 0,
        });
        assert!(screen.app.active_op.is_none());
        assert!(screen.find(NO_APP).is_some());
    }

    /// The middle of the close button on the strip whose headline is `text`.
    fn close_button(screen: &mut Screen, text: &str) -> iced::Point {
        let headline = screen.find(text).expect("the headline");
        close_button_beside(screen, headline)
    }

    fn close_button_beside(screen: &Screen, headline: iced::Rectangle) -> iced::Point {
        let t = &screen.app.theme;
        // The headline ends where the gap before the button starts.
        let button = t.sizes.icon_row + 2.0 * t.paddings.strip[1];
        iced::Point::new(
            headline.x + headline.width + t.sizes.pill_gap + button / 2.0,
            headline.center_y(),
        )
    }

    /// Moves the pointer onto `button` from somewhere else.
    fn aim(screen: &mut Screen, button: iced::Point) {
        screen.move_to(iced::Point::new(5.0, 5.0));
        screen.move_to(button);
    }

    fn click_left(screen: &mut Screen) {
        screen.click_here(iced::mouse::Button::Left);
    }

    #[test]
    fn each_close_button_dismisses_its_own_notice() {
        for (dismissed, kept) in [(OP_FAILED, NO_APP), (NO_APP, OP_FAILED)] {
            let mut screen = window();
            start_op(&mut screen.app);
            fail_open(&mut screen.app);
            fail_op(&mut screen.app);
            let button = close_button(&mut screen, dismissed);
            aim(&mut screen, button);
            click_left(&mut screen);
            assert_eq!(screen.find(dismissed), None);
            assert!(screen.find(kept).is_some());
        }
    }

    /// Closing a notice drops the ones above it by one place, the next one's
    /// button under the pointer. A double-click must close only the notice
    /// it was aimed at, whichever that is and however many are held.
    #[test]
    fn a_double_click_on_a_close_button_dismisses_one_notice() {
        // The operation of each notice, oldest first, and its sentence.
        let all = [
            (Operation::Copy, "Couldn't copy “f”: "),
            (Operation::Move, "Couldn't move “f”: "),
            (Operation::Delete, "Couldn't delete “f”: "),
            (Operation::Create, "Couldn't create “f”: "),
            (Operation::Restore, "Couldn't restore “f” "),
        ];
        for held in 2..=all.len() {
            for (_, target) in &all[held.saturating_sub(3)..held] {
                let mut screen = window();
                for (operation, _) in &all[..held] {
                    let failure = Failure::new("f", Cause::NoDefaultApp);
                    screen.app.report_new(*operation, vec![failure]);
                }
                let headline = screen.find_starting(target).expect("a headline");
                let button = close_button_beside(&screen, headline);
                aim(&mut screen, button);
                click_left(&mut screen);
                let case = format!("{held} held, {target:?}");
                assert_eq!(
                    screen.find_starting(target),
                    None,
                    "{case}: the first click"
                );
                click_left(&mut screen);
                let left = screen.app.error_notice.notices().count();
                assert_eq!(left, held - 1, "{case}: the second click");
            }
        }
    }

    /// Fails to open a file called `name`.
    fn fail_named(app: &mut App, name: &str) {
        app.report_new(
            Operation::Open,
            vec![Failure::new(name, Cause::NoDefaultApp)],
        );
    }

    fn no_app(name: &str) -> String {
        NO_APP.replace("x.zzz", name)
    }

    /// However many notices are up already, a click aimed at the top one's
    /// button must not dismiss a notice that takes its place under the
    /// pointer, not even when it arrives between press and release.
    #[test]
    fn a_click_never_dismisses_a_notice_that_just_arrived_under_the_pointer() {
        use iced::{Event, mouse};
        let left = mouse::Button::Left;
        for pressed_before in [false, true] {
            let mut screen = window();
            // One more than fits: from here on each new notice takes the
            // exact place of the one before.
            for operation in [
                Operation::Copy,
                Operation::Move,
                Operation::Delete,
                Operation::Trash,
            ] {
                let denied = denied("/nonexistent/f").1;
                screen
                    .app
                    .report_new(operation, vec![Failure::new("f", denied)]);
            }
            let top = "Couldn't move “f” to the trash: permission denied.";
            let button = close_button(&mut screen, top);
            aim(&mut screen, button);
            if pressed_before {
                screen.event(Event::Mouse(mouse::Event::ButtonPressed(left)));
            }
            fail_open(&mut screen.app);
            assert_eq!(
                close_button(&mut screen, NO_APP),
                button,
                "the case needs the new notice exactly here"
            );
            if pressed_before {
                screen.event(Event::Mouse(mouse::Event::ButtonReleased(left)));
            }
            click_left(&mut screen);
            click_left(&mut screen);
            assert_eq!(screen.app.error_notice.notices().count(), 5);

            // Nor does the press carry over when the pointer is dragged off
            // the button and back.
            aim(&mut screen, button);
            screen.event(Event::Mouse(mouse::Event::ButtonPressed(left)));
            let arrived = vec![Failure::new("y", Cause::NoDefaultApp)];
            screen.app.report_new(Operation::Create, arrived);
            aim(&mut screen, button);
            screen.event(Event::Mouse(mouse::Event::ButtonReleased(left)));
            assert!(screen.find_starting("Couldn't create “y”").is_some());
            screen.app.error_notice.dismiss_newest();

            // Aimed at on purpose, it goes.
            aim(&mut screen, button);
            click_left(&mut screen);
            assert_eq!(screen.find(NO_APP), None);
            assert_eq!(screen.app.error_notice.notices().count(), 4);
        }
    }

    #[test]
    fn a_new_notice_does_not_get_in_the_way_of_closing_an_older_one() {
        let mut screen = window();
        fail_named(&mut screen.app, "old");
        let button = close_button(&mut screen, &no_app("old"));
        aim(&mut screen, button);
        fail_named(&mut screen.app, "new");
        assert_eq!(close_button(&mut screen, &no_app("old")), button);
        click_left(&mut screen);
        assert_eq!(screen.find(&no_app("old")), None);
        assert!(screen.find(&no_app("new")).is_some());
    }

    #[test]
    fn notices_with_no_room_are_counted_and_come_back() {
        let mut screen = window();
        for operation in [
            Operation::Copy,
            Operation::Move,
            Operation::Delete,
            Operation::Create,
            Operation::Restore,
        ] {
            let denied = denied("/nonexistent/f").1;
            screen
                .app
                .report_new(operation, vec![Failure::new("f", denied)]);
        }
        let oldest = "Couldn't copy “f”: permission denied.";
        assert!(screen.find("…and 2 earlier notices").is_some());
        assert_eq!(screen.find(oldest), None);
        for _ in 0..2 {
            screen.press(keyboard::key::Named::Escape, keyboard::Modifiers::empty());
        }
        assert!(screen.find(oldest).is_some());
        assert_eq!(screen.find_starting("…and"), None);
    }

    /// Whatever the window's size and however much there is to say, the
    /// newest notice, its buttons and the running operation's strip are
    /// whole, and nothing is silently missing.
    #[test]
    fn a_small_window_keeps_the_newest_notice_and_the_progress_strip_whole() {
        for height in [260.0, 320.0, 400.0, 720.0] {
            for details in [false, true] {
                let mut screen = Screen::new(app(), 500.0, height);
                for operation in [Operation::Copy, Operation::Move, Operation::Trash] {
                    let failure = Failure::new("f", Cause::NoDefaultApp);
                    screen.app.report_new(operation, vec![failure]);
                }
                let failures = (0..50)
                    .map(|i| Failure::new(format!("f{i}"), Cause::NoDefaultApp))
                    .collect();
                screen.app.report_new(Operation::Delete, failures);
                start_op(&mut screen.app);
                screen.update(Message::OpEvent(ops::OpEvent::Started {
                    files_total: 1,
                    bytes_total: 1,
                }));
                if details {
                    screen.click("Details");
                }
                let case = format!("height {height}, details {details}");
                let line = iced::widget::text::LineHeight::default()
                    .to_absolute(screen.app.theme.typography.size.secondary.into())
                    .0;
                let button = if details { "Hide details" } else { "Details" };
                let mut last_bottom = 0.0;
                for text in ["50 items couldn't be deleted", button, "Deleting"] {
                    let bounds = screen
                        .find_starting(text)
                        .unwrap_or_else(|| panic!("{case}: no {text:?}"));
                    assert!(bounds.height + 0.1 >= line, "{case}: {text:?} is cut");
                    last_bottom = bounds.y + bounds.height;
                }
                assert!(last_bottom <= height, "{case}");
                let older = [
                    "Couldn't copy",
                    "Couldn't move “f”:",
                    "Couldn't move “f” to",
                ];
                let hidden = older
                    .iter()
                    .filter(|headline| screen.find_starting(headline).is_none())
                    .count();
                let line = match hidden {
                    1 => "…and 1 earlier notice".to_owned(),
                    n => format!("…and {n} earlier notices"),
                };
                assert_eq!(screen.find(&line).is_some(), hidden > 0, "{case}: {line}");
            }
        }
    }

    /// Notices in a short window leave some of the file list in view: one
    /// row at least, as tall as it is in a roomy window.
    #[test]
    fn a_short_window_still_shows_a_file_row() {
        let show = |height: f32, notices: usize| {
            let mut screen = Screen::new(app(), 900.0, height);
            let entry = skidbladnir::core::fs::entry::FileEntry {
                name: "first-row.txt".into(),
                kind: skidbladnir::core::fs::entry::EntryKind::File,
                size: 1,
                modified: None,
                is_symlink: false,
                mode: None,
            };
            let id = screen.app.focused;
            screen.update(crate::app::directory_message((
                id,
                ui::dirview::Message::TargetResolved(
                    Location::local("/nonexistent"),
                    None,
                    Ok(vec![entry]),
                ),
            )));
            for operation in [Operation::Copy, Operation::Move, Operation::Delete]
                .into_iter()
                .cycle()
                .take(notices)
            {
                let failure = Failure::new("f", Cause::NoDefaultApp);
                screen.app.report_new(operation, vec![failure]);
            }
            let newest = screen.find_starting("Couldn't").is_some();
            assert_eq!(newest, notices > 0, "{height}: a notice is drawn");
            screen.find("first-row.txt").map(|bounds| bounds.height)
        };
        let whole = show(4000.0, 0).expect("a roomy window shows the row");
        for height in [320.0, 360.0, 400.0, 480.0, 720.0] {
            for notices in 1..=4 {
                let row = show(height, notices)
                    .unwrap_or_else(|| panic!("height {height}, {notices} notices: no row"));
                assert!(
                    row + 0.1 >= whole,
                    "height {height}, {notices} notices: the row is cut to {row} of {whole}"
                );
            }
        }
    }

    /// A copy with a full list of errors is up when another copy fails: the
    /// new error can be read, not only counted.
    #[test]
    fn the_newest_failure_is_named_however_many_are_up() {
        let mut screen = window();
        let many = (0..9)
            .map(|i| Failure::new(format!("f{i}"), Cause::NoDefaultApp))
            .collect();
        screen.app.report_new(Operation::Copy, many);
        for (operation, name) in [
            (Operation::Move, "m"),
            (Operation::Trash, "t"),
            (Operation::Copy, "precious"),
        ] {
            let failure = Failure::new(name, Cause::NoDefaultApp);
            screen.app.report_new(operation, vec![failure]);
        }
        assert!(screen.find_starting("Couldn't copy “precious”").is_some());
    }

    // --- what is wrong is never cut off ---

    use iced::{Event, window};
    use skidbladnir::core::failure::naming_only_the_file;

    /// The sizes the notices were seen cut off at, and a narrow one.
    const SIZES: [(f32, f32); 4] = [
        (1100.0, 720.0),
        (700.0, 420.0),
        (480.0, 360.0),
        (420.0, 360.0),
    ];

    fn long_name() -> String {
        format!("{}.tar.gz", "quarterly-report-".repeat(3))
    }

    /// The headline drawn for the newest notice, whole and inside its strip.
    fn headline(screen: &mut Screen, start: &str) -> String {
        screen.event(Event::Window(window::Event::Focused));
        let notice = screen.app.error_notice.notice().expect("a notice");
        let sentence = &notice.summary().headline;
        let end = sentence
            .rsplit(['”', ':'])
            .next()
            .unwrap_or_default()
            .to_owned();
        let drawn = screen.text_starting(start).expect("the notice's text");
        assert!(drawn.ends_with(&end), "{drawn:?} lost {end:?}");
        let bounds = screen.text_bounds(&drawn).expect("laid out");
        assert!(
            bounds.height <= screen.app.theme.sizes.ops_strip,
            "{bounds:?}"
        );
        screen.assert_readable(
            &drawn,
            saola_theme::ColorExt::into_iced(screen.app.theme.palette.paper),
            "notice",
        );
        drawn
    }

    #[test]
    fn a_notice_keeps_its_reason_whole_and_shortens_the_name() {
        let long_path = format!("/home/someone/{}{}", "a-folder/".repeat(12), long_name());
        for (width, height) in SIZES {
            for operation in [OpKind::Trash, OpKind::Delete] {
                let mut screen = Screen::new(app(), width, height);
                let error = VfsError::PermissionDenied {
                    location: long_path.clone(),
                };
                let (operation, failures) = op_failures(
                    operation,
                    &Location::local("/x"),
                    &[(Location::local(&long_path), error)],
                );
                screen.app.report_new(operation, failures);
                let drawn = headline(&mut screen, "Couldn't ");
                assert!(drawn.contains(".tar.gz”"), "{width}: {drawn}");
            }
        }
    }

    #[test]
    fn a_failed_undo_shows_why_however_long_the_path() {
        let folder = format!("/home/someone/{}", "a folder/".repeat(20));
        let path = |name: &str| format!("{folder}{name}");
        for name in ["a.txt".to_owned(), long_name(), "n".repeat(250)] {
            for err in [
                VfsError::AlreadyExists {
                    location: path(&name),
                },
                VfsError::Other {
                    message: format!("{}: Directory not empty (os error 39)", path(&name)),
                },
            ] {
                for (width, height) in SIZES {
                    let mut screen = Screen::new(app(), width, height);
                    let words = naming_only_the_file(err.clone());
                    assert!(!words.contains("a folder"), "{words}");
                    let task = screen
                        .app
                        .handle_undo_finished(Incident::mint(), Err(words), None);
                    screen.run(task);
                    headline(&mut screen, "Couldn't undo that: “");
                }
            }
        }
    }
}
