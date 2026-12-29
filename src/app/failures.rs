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
use iced::{Element, Task};

use skidbladnir::core::failure::{Failure, Incident, Operation};
use skidbladnir::core::fs::ops::{self, OpKind};
use skidbladnir::core::vfs::{Location, VfsError};
use skidbladnir::tr;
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

    /// The incident of op `id`, while it runs.
    pub(super) fn of(&self, id: ops::OpId) -> Option<Incident> {
        self.ops.get(&id).copied()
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

/// The [`Operation`] an op of `kind` is to the person.
pub(super) fn op_operation(kind: OpKind) -> Operation {
    match kind {
        OpKind::Copy => Operation::Copy,
        OpKind::Move => Operation::Move,
        OpKind::Trash => Operation::Trash,
        OpKind::Delete => Operation::Delete,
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
    let operation = op_operation(kind);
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
                    .map(|item| {
                        // Restoring is one rename, however deep the item is.
                        let error = match &item.error {
                            VfsError::TooDeep => VfsError::Other {
                                message: tr!("trash-item-too-deep"),
                            },
                            other => other.clone(),
                        };
                        Failure::new(item.name.clone(), error)
                    })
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
        let notice = self
            .error_notice
            .is_showing()
            .then(|| error_notice::view(&self.theme, &self.error_notice).map(Message::ErrorNotice));
        ui::layers::under(body, notice)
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
    use midgard::theme::PADDINGS;
    use skidbladnir::core::fs::{bulk_rename, undo};
    use ui::dirview::DeleteMode;

    #[test]
    fn a_refused_undo_never_hides_a_failure() {
        assert_refusal_never_hides_a_failure(
            |app| {
                let _ = app.push_undo(undo::UndoEntry::New {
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
        let button = t.sizes.icon_row + 2.0 * PADDINGS.strip[1];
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
                    .to_absolute(screen.app.theme.typography.roles.secondary.size.into())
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

    use iced::{Event, window as iced_window};
    use skidbladnir::core::failure::{describe, naming_only_the_file};
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    /// Names that have broken a notice, or could.
    fn nasty_names() -> Vec<(&'static str, OsString)> {
        let page = "“We were not ready”: how a small town rebuilt its library after \
                    the flood, one shelf at a time - The Daily Herald.html";
        let mut not_utf8 = vec![0xCF; 60];
        not_utf8.extend_from_slice(b".txt");
        vec![
            ("short", "a.txt".into()),
            ("saved web page", page.into()),
            (
                "longer saved web page",
                format!("“{page}” — {page}")
                    .chars()
                    .take(200)
                    .collect::<String>()
                    .into(),
            ),
            (
                "unbalanced quotes",
                format!("”{}“", "x”y“".repeat(30)).into(),
            ),
            (
                "a message",
                "permission denied: something with that name already exists (os error 28).txt"
                    .into(),
            ),
            ("not UTF-8", OsStr::from_bytes(&not_utf8).to_owned()),
            ("wide letters", format!("{}.txt", "設".repeat(80)).into()),
            (
                "wide Latin letters",
                format!("{}.txt", "W".repeat(200)).into(),
            ),
            ("Hebrew", format!("{}.txt", "שלום עולם ".repeat(10)).into()),
            (
                "Arabic",
                format!("{}.txt", "مرحبا بالعالم ".repeat(8)).into(),
            ),
            ("255 bytes", format!("{}.tar.gz", "n".repeat(248)).into()),
        ]
    }

    /// One notice to show: what failed, and how its sentence ends.
    struct Told {
        operation: Operation,
        failure: Failure,
        /// The words that must be there whole.
        reason: &'static str,
        /// Whether every name in it can be shortened when it is drawn, or
        /// was short already, so that it keeps to three lines.
        keeps_to_three_lines: bool,
    }

    /// Every way a name gets into a notice.
    fn notices_naming(name: &OsStr) -> Vec<Told> {
        let shown = name.to_string_lossy();
        let folder = "/home/someone/My Documents/Old work from last year/Drafts to sort";
        let path = format!("{folder}/{shown}");
        let denied = || VfsError::PermissionDenied {
            location: path.clone(),
        };
        let other = |message: String| VfsError::Other { message };
        let told = |operation, failure, reason, keeps_to_three_lines| Told {
            operation,
            failure,
            reason,
            keeps_to_three_lines,
        };
        let undo = |err: VfsError| Failure::new("", naming_only_the_file(err));
        vec![
            told(
                Operation::Trash,
                Failure::new(name, denied()),
                "” to the trash: permission denied.",
                true,
            ),
            told(
                Operation::Delete,
                Failure::new(name, denied()),
                "”: permission denied.",
                true,
            ),
            told(
                Operation::Copy,
                Failure::new(name, denied()).to(name),
                "”: permission denied.",
                true,
            ),
            told(
                Operation::Delete,
                Failure::new(
                    name,
                    other(format!("{path}: Directory not empty (os error 39)")),
                ),
                "”: Directory not empty (os error 39).",
                true,
            ),
            told(
                Operation::Undo,
                undo(VfsError::AlreadyExists {
                    location: path.clone(),
                }),
                "” already exists.",
                true,
            ),
            // Worded further down with the whole path in it, spaces and all:
            // nothing is cut, and the strip grows.
            told(
                Operation::Undo,
                Failure::new(
                    "",
                    other(format!("internal error working on {path}: task panicked")),
                ),
                ": task panicked.",
                false,
            ),
            told(
                Operation::Undo,
                Failure::new(
                    "",
                    other(format!(
                        "“a” couldn't be moved to the trash, so it was left where it is \
                         (couldn't create a trash directory on {folder} (no space left))"
                    )),
                ),
                "(no space left)).",
                false,
            ),
        ]
    }

    /// How tall `text` really is when wrapped to `width`: a widget squeezed
    /// by its parent is laid out in less, and draws over what is below.
    fn needed_height(screen: &Screen, text: &str, width: f32) -> f32 {
        use iced::advanced::text::{self as core_text, Paragraph as _};
        type Paragraph = <iced::Renderer as core_text::Renderer>::Paragraph;
        let theme = &screen.app.theme;
        Paragraph::with_text(core_text::Text {
            content: text,
            bounds: iced::Size::new(width, f32::INFINITY),
            size: iced::Pixels(theme.typography.roles.secondary.size),
            line_height: Default::default(),
            font: midgard::convert::ui_font(theme),
            align_x: core_text::Alignment::Default,
            align_y: iced::alignment::Vertical::Top,
            shaping: iced::widget::text::Shaping::Advanced,
            wrapping: iced::widget::text::Wrapping::WordOrGlyph,
        })
        .min_bounds()
        .height
    }

    /// The drawn headlines, newest first, each whole and inside a strip of
    /// its own that nothing else overlaps.
    fn assert_whole_and_apart(screen: &mut Screen, told: &[&Told], when: &str) {
        screen.event(Event::Window(iced_window::Event::Focused));
        let drawn = screen.texts_starting("Couldn't ");
        assert!(!drawn.is_empty(), "{when}: no notice");
        let line = screen.app.theme.typography.roles.secondary.size * 1.3;
        let mut strips: Vec<iced::Rectangle> = Vec::new();
        // The last reported is drawn on top.
        for ((bounds, text), told) in drawn.iter().zip(told.iter().rev()) {
            assert!(
                text.ends_with(told.reason),
                "{when}: {text:?} lost its reason"
            );
            let needed = needed_height(screen, text, bounds.width);
            assert!(
                bounds.height >= needed - 0.5,
                "{when}: needs {needed}, has {bounds:?}: {text:?}"
            );
            if told.keeps_to_three_lines {
                assert!(bounds.height <= line * 3.5, "{when}: {bounds:?} {text:?}");
            }
            let least = screen.app.theme.sizes.ops_strip;
            let strip = screen
                .strip_around(*bounds, least)
                .unwrap_or_else(|| panic!("{when}: {bounds:?} leaves its strip: {text:?}"));
            for other in &strips {
                assert!(
                    strip
                        .intersection(other)
                        .is_none_or(|over| over.height < 0.5),
                    "{when}: {strip:?} is over {other:?}"
                );
            }
            strips.push(strip);
        }
    }

    fn show(screen: &mut Screen, told: &[&Told]) {
        screen.app.error_notice = Default::default();
        for told in told {
            screen
                .app
                .report_new(told.operation, vec![told.failure.clone()]);
        }
    }

    /// The narrowest widths, where most lines are needed, a middling one and
    /// a roomy one. Each layout fault these sweeps have found shows at one of
    /// them.
    const WIDTHS: [f32; 4] = [420.0, 480.0, 700.0, 1100.0];

    #[test]
    fn a_notice_keeps_its_reason_whole_at_every_width() {
        let mut screen = Screen::new(app(), 420.0, 720.0);
        for (what, name) in nasty_names() {
            for told in notices_naming(&name) {
                show(&mut screen, &[&told]);
                for width in WIDTHS {
                    screen.resize(width, 720.0);
                    let when = format!("{what}, {:?}, {width}", told.operation);
                    assert_whole_and_apart(&mut screen, &[&told], &when);
                }
            }
        }
    }

    #[test]
    fn several_long_notices_never_overlap() {
        let mut screen = Screen::new(app(), 420.0, 720.0);
        for (what, name) in nasty_names() {
            let all = notices_naming(&name);
            for three in [[0, 1, 2], [3, 4, 5], [6, 2, 0]] {
                let told: Vec<&Told> = three.iter().filter_map(|&at| all.get(at)).collect();
                show(&mut screen, &told);
                for width in WIDTHS {
                    for height in [360.0, 720.0] {
                        screen.resize(width, height);
                        let when = format!("{what}, {three:?}, {width}x{height}");
                        assert_whole_and_apart(&mut screen, &told, &when);
                    }
                }
            }
        }
    }

    #[test]
    fn the_newest_long_notice_can_be_read_in_a_small_window() {
        for (what, name) in nasty_names() {
            for (width, height) in [
                (1100.0, 720.0),
                (700.0, 420.0),
                (480.0, 360.0),
                (420.0, 360.0),
            ] {
                let told = notices_naming(&name).swap_remove(1);
                let mut screen = Screen::new(app(), width, height);
                show(&mut screen, &[&told]);
                screen.event(Event::Window(iced_window::Event::Focused));
                let drawn = screen.texts_starting("Couldn't ");
                let (_, text) = drawn.first().expect("a notice");
                let ground = midgard::ColorExt::into_iced(
                    screen
                        .app
                        .theme
                        .ground(midgard::Chrome::Window)
                        .surface
                        .raised,
                );
                screen.assert_readable(text, ground, &format!("{what}, {width}x{height}"));
            }
        }
    }

    /// The button of a strip taller than the window's room for notices is in
    /// the part of it that shows, so it can be clicked without scrolling.
    #[test]
    fn a_very_tall_notice_opens_with_its_close_button_in_view() {
        // About the longest path the system allows, with spaces, so that the
        // reason wraps into a very tall strip.
        let path = format!("/{}", "a folder name/".repeat(292));
        let failure = Failure::new(
            "",
            VfsError::Other {
                message: format!("internal error working on {path}: task panicked"),
            },
        );
        for (width, height) in [(360.0, 300.0), (480.0, 360.0), (1100.0, 720.0)] {
            let mut screen = Screen::new(app(), width, height);
            screen
                .app
                .report_new(Operation::Undo, vec![failure.clone()]);
            screen.event(Event::Window(iced_window::Event::Focused));
            let (headline, _) = screen.texts_starting("Couldn't ").remove(0);
            let least = screen.app.theme.sizes.ops_strip;
            // The list of strips, which starts where the newest one does.
            let list = screen
                .scroll_bounds()
                .into_iter()
                .filter(|list| (list.y..list.y + list.height).contains(&headline.y))
                .min_by(|a, b| a.height.total_cmp(&b.height))
                .expect("the list of strips");
            // A roomy window has space for all of it; a small one does not.
            assert_eq!(headline.height > list.height, width < 1000.0, "{width}");
            let mut button = close_button_beside(&screen, headline);
            button.y = list.y + least / 2.0;
            aim(&mut screen, button);
            click_left(&mut screen);
            assert!(!screen.app.error_notice.is_showing(), "{width}x{height}");
        }
    }

    #[test]
    fn details_lines_are_whole_and_clear_of_the_scrollbar() {
        for (width, height) in [(1100.0, 720.0), (480.0, 360.0), (420.0, 360.0)] {
            let mut screen = Screen::new(app(), width, height);
            let failures: Vec<Failure> = nasty_names()
                .into_iter()
                .map(|(_, name)| {
                    Failure::new(
                        name.clone(),
                        VfsError::PermissionDenied {
                            location: name.to_string_lossy().into_owned(),
                        },
                    )
                })
                .collect();
            screen.app.report_new(Operation::Delete, failures);
            let id = screen.app.error_notice.notice().expect("a notice").id();
            screen.update(Message::ErrorNotice(error_notice::Message::ToggleDetails(
                id,
            )));
            screen.event(Event::Window(iced_window::Event::Focused));
            let lines = screen.texts_starting("Couldn't delete ");
            assert_eq!(lines.len(), error_notice::MAX_DETAIL_LINES, "{width}");
            let scrollables = screen.scroll_bounds();
            let mut above = 0.0;
            let end = lines.last().map_or(0.0, |(line, _)| line.y + line.height);
            let mut scrolls = false;
            for (line, text) in lines {
                assert!(text.ends_with("”: permission denied."), "{width}: {text}");
                assert!(line.y >= above, "{width}: {text} is over the line above");
                above = line.y + line.height;
                // The list the line is in: the narrowest that spans it.
                let list = scrollables
                    .iter()
                    .filter(|list| list.x <= line.x && line.x < list.x + list.width)
                    .filter(|list| list.y <= line.y)
                    .min_by(|a, b| a.width.total_cmp(&b.width))
                    .expect("a list");
                // A list that does not overflow draws no scrollbar.
                if end > list.y + list.height {
                    scrolls = true;
                    assert!(
                        line.x + line.width < list.x + list.width - 1.0,
                        "{width}: {line:?} runs under the scrollbar of {list:?}"
                    );
                }
            }
            assert_eq!(scrolls, width < 1000.0, "{width}");
        }
    }

    #[test]
    fn a_name_is_shortened_only_as_far_as_the_width_needs() {
        let name = format!("{}.tar.gz", "quarterly-report-".repeat(6));
        let failure = Failure::new(
            &name,
            VfsError::PermissionDenied {
                location: name.clone(),
            },
        );
        let whole = describe(Operation::Delete, &failure);
        let mut screen = Screen::new(app(), 1100.0, 720.0);
        screen.app.report_new(Operation::Delete, vec![failure]);
        let mut kept = Vec::new();
        for width in [1100.0, 420.0, 300.0] {
            screen.resize(width, 720.0);
            screen.event(Event::Window(iced_window::Event::Focused));
            let drawn = screen.texts_starting("Couldn't ").remove(0).1;
            assert!(drawn.contains(".tar.gz”: permission denied."), "{drawn}");
            kept.push(drawn);
        }
        assert_eq!(kept[0], whole, "there is room for all of it");
        assert!(kept[2].len() < whole.len(), "{}", kept[2]);
    }
}
