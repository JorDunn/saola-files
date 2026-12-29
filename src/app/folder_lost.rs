//! A view's folder has gone from its place: deleted, renamed, unmounted or
//! replaced (`dirview::Event::FolderLost`). The view has let go of its own
//! state; this lets go of what `App` holds about the items that were there,
//! so that none of it acts on whatever has the same path now.
//!
//! What is dropped or stopped is reported as a failure, not as a refusal:
//! several come at once, and a later refusal would replace a refusal.
//!
//! A running operation that is stopped has one notice, under its own
//! incident, so that the items that then fail join it. It may also have
//! failed by itself before the loss was known: then the notice it already has
//! is reworded, if it failed as work on a lost disk does and only just ended.

use std::ffi::OsString;
use std::time::{Duration, Instant};

use iced::Task;

use skidbladnir::core::failure::{self, Failure, Incident, Operation, Stopped};
use skidbladnir::core::fs::ops::{OpId, OpKind, OpRequest};
use skidbladnir::core::vfs::{Location, VfsError};
use skidbladnir::tr;
use skidbladnir::ui::display_name;

use super::failures::op_operation;
use super::reread::is_within;
use super::{App, Message};

/// How long after an operation failed the loss of its folder still explains
/// it. A disk that is pulled out fails the work first, and is unmounted
/// within a moment. Later, the person may well be ejecting it.
const LOSS_EXPLAINS_FOR: Duration = Duration::from_secs(10);

/// What is remembered about operations and lost folders.
#[derive(Default)]
pub(super) struct LostOps {
    /// The last operation stopped for a lost folder, and that folder. Ids are
    /// never reused, so this need not be cleared.
    stopped: Option<(OpId, Location)>,
    /// The last operation that failed by itself in a way a later loss could
    /// explain.
    ended: Option<Ended>,
}

impl LostOps {
    /// Whether `request` was stopped by the app.
    pub(super) fn stopped(&self, request: &OpRequest) -> bool {
        self.stopped
            .as_ref()
            .is_some_and(|(id, _)| *id == request.id)
    }
}

struct Ended {
    request: OpRequest,
    incident: Incident,
    at: Instant,
}

impl App {
    /// `unsent` is a new name that was being typed: `(old name, typed)`.
    pub(super) fn on_folder_lost(
        &mut self,
        folder: Location,
        unsent: Option<(OsString, String)>,
    ) -> Task<Message> {
        // The entry of an item that is now under another folder of this name
        // must know it for its own before it acts (`core::fs::undo`).
        self.undo_stack.distrust(std::slice::from_ref(&folder));

        let reason = || VfsError::Other {
            message: tr!("folder-lost-reason"),
        };

        let asked_about = |location: &Location| is_within(location, &folder);
        if self
            .pending_delete
            .as_ref()
            .is_some_and(|pending| pending.locations().iter().any(asked_about))
            && let Some(pending) = self.pending_delete.take()
        {
            let failures = pending
                .into_locations()
                .iter()
                .map(|location| Failure::at(location, reason()))
                .collect();
            self.report_new(Operation::Delete, failures);
        }

        if self
            .pending_bulk_rename
            .as_ref()
            .is_some_and(|pending| is_within(pending.dialog.dir(), &folder))
        {
            self.pending_bulk_rename = None;
            self.report_new(Operation::Rename, vec![Failure::at(&folder, reason())]);
        }

        let shown_in_properties = self.pending_properties.as_ref().is_some_and(|pending| {
            pending
                .properties
                .items
                .iter()
                .any(|(location, _)| is_within(location, &folder))
        });
        if shown_in_properties {
            self.close_properties();
        }

        self.stop_work_in(&folder);
        self.explain_failed_work(&folder);

        if let Some((old, typed)) = unsent {
            let message = tr!(
                "folder-lost-rename",
                name = display_name::readable_words(&typed)
            );
            let failure = Failure::at(&folder.join(&old), VfsError::Other { message });
            self.report_new(Operation::Rename, vec![failure]);
        }
        Task::none()
    }

    /// Cancels the running operation if it works in `folder`, and says why.
    fn stop_work_in(&mut self, folder: &Location) {
        let Some(request) = &self.active_op else {
            return;
        };
        if !works_in(request, folder) {
            return;
        }
        // Cancelled by the person, or stopped and said already.
        let told = request.cancel_requested();
        request.request_cancel();
        // A question it is waiting on closes too: with its sender gone the
        // engine stops instead of acting on an answer.
        self.pending_conflict = None;
        self.pending_link_conflict = None;
        if told {
            return;
        }
        let incident = self.incidents.of(request.id).unwrap_or_else(Incident::mint);
        let operation = op_operation(request.kind);
        let stopped = stopped_by(request, folder);
        self.lost_ops.stopped = Some((request.id, folder.clone()));
        self.error_notice
            .report_stopped(incident, operation, stopped);
    }

    /// Rewords the notice of an operation that failed just before the loss of
    /// `folder` was known.
    fn explain_failed_work(&mut self, folder: &Location) {
        let Some(ended) = self
            .lost_ops
            .ended
            .take_if(|ended| works_in(&ended.request, folder))
        else {
            return;
        };
        let operation = op_operation(ended.request.kind);
        // A notice that was dismissed does not come back.
        if ended.at.elapsed() < LOSS_EXPLAINS_FOR
            && self.error_notice.shows(ended.incident, operation)
        {
            let stopped = stopped_by(&ended.request, folder);
            self.error_notice
                .report_stopped(ended.incident, operation, stopped);
        }
    }

    /// The running operation has ended with `errors`, told under `incident`.
    pub(super) fn note_op_end(&mut self, incident: Incident, errors: &[(Location, VfsError)]) {
        let Some(request) = &self.active_op else {
            return;
        };
        if self.lost_ops.stopped(request) {
            // The Cancel came too late: all of it was done.
            if errors.is_empty() {
                self.error_notice.withdraw_stopped(incident);
            }
        } else if !request.cancel_requested()
            && errors.iter().any(|(_, err)| failure::may_be_lost_disk(err))
        {
            self.lost_ops.ended = Some(Ended {
                request: request.clone(),
                incident,
                at: Instant::now(),
            });
        }
    }

    /// Called when an undo step was just recorded. What a stopped operation
    /// did is recorded after the folder was doubted, so it is doubted again.
    pub(super) fn distrust_lost_folder(&mut self) {
        if let Some(request) = &self.active_op
            && let Some((id, folder)) = &self.lost_ops.stopped
            && *id == request.id
        {
            self.undo_stack.distrust(std::slice::from_ref(folder));
        }
    }
}

/// What the notice of `request` says, stopped for the loss of `folder`.
fn stopped_by(request: &OpRequest, folder: &Location) -> Stopped {
    let originals_stay = request.kind == OpKind::Move
        && !request
            .sources
            .iter()
            .any(|source| is_within(source, folder));
    Stopped {
        folder: failure::display_name(folder),
        originals_stay,
    }
}

/// Whether `request` writes into `folder`, or takes items from inside it. An
/// operation on the folder itself, such as the move that takes it away, goes
/// on.
fn works_in(request: &OpRequest, folder: &Location) -> bool {
    let writes =
        matches!(request.kind, OpKind::Copy | OpKind::Move) && is_within(&request.dest_dir, folder);
    writes
        || request
            .sources
            .iter()
            .any(|source| source != folder && is_within(source, folder))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use iced::futures::StreamExt;

    use skidbladnir::core::failure::Operation;
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::core::fs::ops::{self, OpEvent, OpKind};
    use skidbladnir::core::fs::undo;
    use skidbladnir::core::vfs::{Location, VfsError};
    use skidbladnir::ui::dirview::{self, BulkRenameRequest};
    use skidbladnir::{cli, config, core};

    use crate::app::App;
    use crate::test_dir::TestDir;

    fn app() -> App {
        App::new(
            config::Config::default(),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0
    }

    fn lose(app: &mut App, folder: &Location, unsent: Option<(OsString, String)>) {
        let id = app.focused;
        let event = dirview::Event::FolderLost(folder.clone(), unsent);
        let _ = app.handle_directory_event(id, event);
    }

    fn entry(name: &str) -> FileEntry {
        FileEntry {
            name: name.into(),
            kind: EntryKind::File,
            size: 1,
            modified: None,
            is_symlink: false,
            mode: None,
        }
    }

    fn gone() -> Location {
        Location::local("/nonexistent/disk")
    }

    #[test]
    fn a_question_about_items_of_the_folder_is_closed_and_said() {
        let mut app = app();
        let _ = app.ask_to_delete(vec![gone().join("a")]);
        lose(&mut app, &gone(), None);
        assert!(app.pending_delete.is_none());
        assert!(app.error_notice.is_showing());
        assert!(app.active_op.is_none());
    }

    #[test]
    fn a_question_about_items_elsewhere_stays() {
        let mut app = app();
        let _ = app.ask_to_delete(vec![Location::local("/nonexistent/other/a")]);
        lose(&mut app, &gone(), None);
        assert!(app.pending_delete.is_some());
        assert!(!app.error_notice.is_showing());
    }

    #[test]
    fn the_dialogs_for_items_of_the_folder_are_closed() {
        let mut app = app();
        let _ = app.open_bulk_rename(BulkRenameRequest {
            dir: gone(),
            selected: vec!["a".into(), "b".into()],
            others: Vec::new(),
        });
        let _ = app.open_properties(vec![(gone().join("a"), entry("a"))]);
        assert!(app.pending_bulk_rename.is_some() && app.pending_properties.is_some());
        lose(&mut app, &gone(), None);
        assert!(app.pending_bulk_rename.is_none());
        assert!(app.pending_properties.is_none());
        assert!(app.error_notice.is_showing());
    }

    #[test]
    fn a_name_that_was_being_typed_is_not_dropped_without_a_word() {
        let mut app = app();
        lose(&mut app, &gone(), Some(("a".into(), "new name".to_owned())));
        assert!(app.error_notice.is_showing());
    }

    /// What each notice is about, sorted by name, and how many items it has.
    fn notices(app: &App) -> Vec<String> {
        let mut notices: Vec<String> = app
            .error_notice
            .notices()
            .map(|notice| format!("{:?} {}", notice.operation(), notice.total()))
            .collect();
        notices.sort();
        notices
    }

    #[test]
    fn every_loss_is_said_and_stays_when_more_come_and_a_key_is_refused() {
        let root = TestDir::new("lost-all");
        std::fs::write(root.join("a"), b"x").unwrap();
        let mut app = app();
        let folder = Location::local(&root);
        app.submit_removal(OpKind::Trash, vec![folder.join("a")]);
        let _ = app.ask_to_delete(vec![folder.join("b")]);
        lose(&mut app, &folder, Some(("c".into(), "new name".to_owned())));
        // The cancelled operation has not ended, so this is turned down.
        app.refuse_busy(Operation::Copy, &[folder.join("d")]);

        assert_eq!(notices(&app), ["Copy 1", "Delete 1", "Rename 1", "Trash 0"]);
    }

    /// Whether the running operation was told to stop.
    async fn stopped(app: &App) -> bool {
        let request = app.active_op.clone().expect("an op");
        let events: Vec<OpEvent> = ops::run(&request).collect().await;
        events
            .iter()
            .any(|event| matches!(event, OpEvent::Cancelled))
    }

    #[tokio::test]
    async fn work_inside_the_folder_stops() {
        let root = TestDir::new("lost-op");
        std::fs::write(root.join("a"), b"x").unwrap();
        let mut app = app();
        let folder = Location::local(&root);
        app.submit_removal(OpKind::Delete, vec![folder.join("a")]);
        lose(&mut app, &folder, None);
        assert!(stopped(&app).await);
        assert!(root.join("a").exists());
    }

    #[tokio::test]
    async fn a_question_of_work_that_stops_is_closed_and_nothing_is_replaced() {
        let root = TestDir::new("lost-conflict");
        let into = root.join("into");
        std::fs::create_dir(&into).unwrap();
        std::fs::write(root.join("a"), b"new").unwrap();
        std::fs::write(into.join("a"), b"old").unwrap();
        let mut app = app();
        let id = app.focused;
        app.clipboard
            .set_copy(vec![Location::local(root.join("a"))]);
        let folder = Location::local(&into);
        let paste = dirview::Event::PasteRequested(folder.clone());
        let _ = app.handle_directory_event(id, paste);
        let request = app.active_op.clone().expect("an op");
        let mut events = ops::run(&request);
        while app.pending_conflict.is_none() {
            let _ = app.handle_op_event(events.next().await.expect("a question"));
        }

        lose(&mut app, &folder, None);
        assert!(app.pending_conflict.is_none());
        let rest: Vec<OpEvent> = events.collect().await;
        assert!(matches!(rest.last(), Some(OpEvent::Cancelled)), "{rest:?}");
        assert_eq!(std::fs::read(into.join("a")).unwrap(), b"old");
    }

    #[tokio::test]
    async fn work_on_the_folder_itself_goes_on() {
        let root = TestDir::new("kept-op");
        std::fs::create_dir(root.join("folder")).unwrap();
        let mut app = app();
        let folder = Location::local(root.join("folder"));
        app.submit_removal(OpKind::Delete, vec![folder.clone()]);
        lose(&mut app, &folder, None);
        assert!(!stopped(&app).await);
    }

    // --- one notice for one stopped operation ---

    /// A Copy or Move of `from` into `into`, submitted the real way. Nothing
    /// runs it: the tests send the events the engine would.
    fn start(app: &mut App, kind: OpKind, from: &Location, into: &Location) {
        let _ = app.submit_paste_op(kind, vec![from.clone()], into.clone());
        assert!(app.active_op.is_some(), "the op was accepted");
    }

    fn vanished(location: Location) -> (Location, VfsError) {
        let err = VfsError::NotFound {
            location: location.to_string(),
        };
        (location, err)
    }

    fn end(app: &mut App, errors: Vec<(Location, VfsError)>) {
        let _ = app.handle_op_event(OpEvent::Finished { errors, omitted: 0 });
    }

    fn two_vanished() -> Vec<(Location, VfsError)> {
        vec![vanished(source().join("a")), vanished(source().join("b"))]
    }

    fn source() -> Location {
        Location::local("/nonexistent/home/pictures")
    }

    fn into() -> Location {
        gone().join("into")
    }

    fn headlines(app: &App) -> Vec<String> {
        app.error_notice
            .notices()
            .map(|notice| notice.summary().headline.clone())
            .collect()
    }

    /// The one notice of the operation says that it stopped, and why, and has
    /// the two failed items behind Details.
    #[track_caller]
    fn assert_one_stopped_notice(app: &App, start: &str) {
        let shown = headlines(app);
        assert_eq!(shown.len(), 1, "{shown:?}");
        let notice = app.error_notice.notice().expect("a notice");
        assert_eq!(
            notice.summary().headline,
            format!(
                "{start} because the folder “disk” is gone: it was moved, removed or replaced."
            )
        );
        assert_eq!(notice.total(), 2);
        assert_eq!(notice.summary().details.len(), 2);
    }

    #[test]
    fn a_copy_stopped_by_the_loss_gives_one_notice() {
        let mut app = app();
        start(&mut app, OpKind::Copy, &source(), &into());
        lose(&mut app, &gone(), None);
        // Said at once, before the engine has noticed.
        assert_eq!(headlines(&app).len(), 1);
        let _ = app.handle_op_event(OpEvent::CancelledWithErrors);
        end(&mut app, two_vanished());
        assert_one_stopped_notice(&app, "The copy stopped");
    }

    #[test]
    fn a_copy_that_failed_before_the_loss_was_known_gives_one_notice() {
        let mut app = app();
        start(&mut app, OpKind::Copy, &source(), &into());
        end(&mut app, two_vanished());
        lose(&mut app, &gone(), None);
        assert_one_stopped_notice(&app, "The copy stopped");
    }

    #[test]
    fn a_typed_name_is_told_beside_the_stopped_copy_in_either_order() {
        for engine_first in [false, true] {
            let mut app = app();
            start(&mut app, OpKind::Copy, &source(), &into());
            if engine_first {
                end(&mut app, two_vanished());
            }
            lose(&mut app, &gone(), Some(("c".into(), "new name".to_owned())));
            if !engine_first {
                let _ = app.handle_op_event(OpEvent::CancelledWithErrors);
                end(&mut app, two_vanished());
            }
            assert_eq!(notices(&app), ["Copy 2", "Rename 1"], "{engine_first}");
        }
    }

    #[test]
    fn a_move_says_that_what_was_not_moved_is_still_there() {
        for engine_first in [false, true] {
            let mut app = app();
            start(&mut app, OpKind::Move, &source(), &into());
            if engine_first {
                end(&mut app, two_vanished());
            }
            lose(&mut app, &gone(), None);
            if !engine_first {
                let _ = app.handle_op_event(OpEvent::CancelledWithErrors);
                end(&mut app, two_vanished());
            }
            assert_eq!(
                headlines(&app),
                [
                    "The move stopped because the folder “disk” is gone: it was moved, removed \
                  or replaced. What had not been moved is still where it was."
                ]
            );
        }
    }

    #[test]
    fn a_move_from_the_lost_folder_claims_nothing_about_the_originals() {
        let mut app = app();
        start(&mut app, OpKind::Move, &gone().join("a"), &source());
        lose(&mut app, &gone(), None);
        let _ = app.handle_op_event(OpEvent::Cancelled);
        assert_eq!(
            headlines(&app),
            [
                "The move stopped because the folder “disk” is gone: it was moved, removed or \
              replaced."
            ]
        );
    }

    /// The Cancel came too late: everything was done, so nothing stopped.
    #[test]
    fn a_copy_that_ended_well_anyway_is_not_said_to_have_stopped() {
        let mut app = app();
        start(&mut app, OpKind::Copy, &source(), &into());
        lose(&mut app, &gone(), None);
        end(&mut app, Vec::new());
        assert!(headlines(&app).is_empty(), "{:?}", headlines(&app));
    }

    #[test]
    fn a_cancel_by_the_person_keeps_its_text() {
        let mut app = app();
        start(&mut app, OpKind::Copy, &source(), &into());
        app.active_op.as_ref().expect("an op").request_cancel();
        lose(&mut app, &gone(), None);
        let _ = app.handle_op_event(OpEvent::CancelledWithErrors);
        end(&mut app, two_vanished());
        // A later loss must not reword it either.
        lose(&mut app, &gone(), None);
        assert_eq!(notices(&app), ["Cancelled(Copy) 1", "Copy 2"]);
        assert!(headlines(&app).iter().all(|line| !line.contains("is gone")));
    }

    #[test]
    fn work_elsewhere_goes_on_and_keeps_its_own_notice() {
        let mut app = app();
        // One that failed on the lost drive, then one that has nothing to do
        // with it.
        start(&mut app, OpKind::Copy, &source(), &into());
        end(&mut app, two_vanished());
        let other = Location::local("/nonexistent/other");
        start(&mut app, OpKind::Move, &source(), &other);
        lose(&mut app, &gone(), None);
        assert!(!app.active_op.as_ref().expect("an op").cancel_requested());
        end(&mut app, vec![vanished(source().join("c"))]);
        let shown = headlines(&app);
        assert_eq!(shown.len(), 2, "{shown:?}");
        assert!(shown[0].starts_with("Couldn't move “c”"), "{shown:?}");
        assert!(shown[1].starts_with("The copy stopped"), "{shown:?}");
    }

    /// A refusal to write is not how a drive that was pulled out fails, so
    /// ejecting the disk afterwards changes nothing.
    #[test]
    fn failures_of_another_kind_are_not_reworded_by_a_later_loss() {
        let mut app = app();
        start(&mut app, OpKind::Copy, &source(), &into());
        let location = source().join("a");
        let denied = VfsError::PermissionDenied {
            location: location.to_string(),
        };
        end(&mut app, vec![(location, denied)]);
        let before = headlines(&app);
        lose(&mut app, &gone(), None);
        assert_eq!(headlines(&app), before);
    }

    #[test]
    fn a_dismissed_notice_does_not_come_back_with_the_loss() {
        let mut app = app();
        start(&mut app, OpKind::Copy, &source(), &into());
        end(&mut app, two_vanished());
        app.error_notice.dismiss_newest();
        lose(&mut app, &gone(), None);
        assert!(headlines(&app).is_empty(), "{:?}", headlines(&app));
    }

    #[test]
    fn a_delete_stopped_by_the_loss_is_not_called_the_persons_cancel() {
        let mut app = app();
        app.submit_removal(OpKind::Delete, vec![gone().join("a")]);
        lose(&mut app, &gone(), None);
        let _ = app.handle_op_event(OpEvent::CancelledWithErrors);
        end(&mut app, two_vanished());
        assert_eq!(notices(&app), ["Delete 2"]);
        assert!(headlines(&app)[0].starts_with("The delete stopped"));
    }

    /// What the Move did arrives after the folder was doubted. Another disk
    /// may have the same names by the time of the Undo.
    #[tokio::test]
    async fn undo_of_a_stopped_move_leaves_other_files_of_the_same_name() {
        let root = TestDir::new("lost-undo");
        let drive = root.join("drive");
        std::fs::create_dir(&drive).unwrap();
        std::fs::write(root.join("a"), b"mine").unwrap();
        let mut app = app();
        let folder = Location::local(&drive);
        start(
            &mut app,
            OpKind::Move,
            &Location::local(root.join("a")),
            &folder,
        );
        let request = app.active_op.clone().expect("an op");
        let events: Vec<OpEvent> = ops::run(&request).collect().await;
        lose(&mut app, &folder, None);
        for event in events {
            let _ = app.handle_op_event(event);
        }
        // Another disk, with a file of its own under that name.
        std::fs::remove_file(drive.join("a")).unwrap();
        std::fs::write(drive.join("a"), b"theirs").unwrap();

        let step = app.undo_stack.pop_step().expect("the move can be undone");
        let _ = undo::apply_step_in(step, None).await;
        assert_eq!(std::fs::read(drive.join("a")).unwrap(), b"theirs");
        assert!(!root.join("a").exists());
    }

    #[test]
    fn a_copy_with_a_question_open_gives_one_notice() {
        let mut app = app();
        start(&mut app, OpKind::Copy, &source(), &into());
        let (reply, _answers) = iced::futures::channel::mpsc::channel(1);
        let conflict = ops::Conflict {
            source: source().join("a"),
            dest: into().join("a"),
        };
        let _ = app.handle_op_event(OpEvent::Conflict { conflict, reply });
        lose(&mut app, &gone(), None);
        assert!(app.pending_conflict.is_none());
        let _ = app.handle_op_event(OpEvent::Cancelled);
        assert_eq!(
            headlines(&app),
            [
                "The copy stopped because the folder “disk” is gone: it was moved, removed or \
              replaced."
            ]
        );
    }

    #[test]
    fn a_copy_from_the_lost_folder_gives_one_notice_in_either_order() {
        for engine_first in [false, true] {
            let mut app = app();
            start(&mut app, OpKind::Copy, &gone().join("a"), &source());
            let errors = vec![vanished(gone().join("a/1")), vanished(gone().join("a/2"))];
            if engine_first {
                end(&mut app, errors.clone());
            }
            lose(&mut app, &gone(), None);
            if !engine_first {
                let _ = app.handle_op_event(OpEvent::CancelledWithErrors);
                end(&mut app, errors);
            }
            assert_one_stopped_notice(&app, "The copy stopped");
        }
    }

    /// Long after the failures, a loss is the person ejecting the disk.
    #[test]
    fn a_loss_long_after_the_failures_rewords_nothing() {
        let mut app = app();
        start(&mut app, OpKind::Copy, &source(), &into());
        end(&mut app, two_vanished());
        let ended = app.lost_ops.ended.as_mut().expect("remembered");
        ended.at = ended
            .at
            .checked_sub(super::LOSS_EXPLAINS_FOR)
            .expect("the clock has run that long");
        lose(&mut app, &gone(), None);
        assert_eq!(headlines(&app), ["2 items couldn't be copied"]);
    }
}
