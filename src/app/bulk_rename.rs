//! The bulk-rename dialog on `App`: opening it for a selection, running the
//! batch, reporting what went wrong, and pushing the single undo entry.
//!
//! Flow:
//!
//! 1. A view bubbles `Event::BulkRenameRequested`; [`App::open_bulk_rename`]
//!    checks the backend can rename in place (`Caps::RENAME_IN_PLACE`) and
//!    opens the dialog, or words a failure if it can't.
//! 2. The dialog is pure state (`ui::dialogs::bulk_rename`); Apply hands back
//!    the `(old, new)` pairs. [`App::start_bulk_rename`] tells every view,
//!    wherever it is, which names of the folder are about to change
//!    (`dirview::Message::BulkRenameStarted`), and spawns [`run`] as a task.
//!    One incident is minted here, when the action starts, so everything
//!    that fails in the batch is one notice.
//! 3. [`App::handle_bulk_rename_done`] reports failures, pushes ONE
//!    `UndoEntry::BulkRename` for whatever changed, tells every view that
//!    the batch is over and which renames it made (`BulkRenameEnded`), and
//!    has those on the folder list
//!    it again. Views on a backend without `Caps::WATCH` also follow the
//!    renames at once (`reread.rs`).
//!
//! The undo of a batch tells the views the same two things (`file_ops.rs`).
//! A batch or an undo whose task ends without a result (a panic) is ended by
//! [`App::end_lost_batch`]: the views keep its names unpickable until they
//! hear that it is over.
//!
//! The dialog is a modal: it is listed in `App::keyboard_target`, so keys
//! don't reach the directory behind it.

use std::ffi::OsString;

use iced::Task;

use skidbladnir::core::failure::{Failure, Incident, Operation};
use skidbladnir::core::fs::bulk_rename::{self, ApplyReport};
use skidbladnir::core::fs::undo;
use skidbladnir::core::vfs::{Caps, Location, VfsError};
use skidbladnir::keymap::Action;
use skidbladnir::ui::dialogs::bulk_rename as dialog;
use skidbladnir::ui::dirview::BulkRenameRequest;
use skidbladnir::{modules, tr, ui};

use super::reread::Changed;
use super::{App, Message};

/// The open dialog. A wrapper rather than the bare dialog state so a later
/// field (say, a "running" flag) has somewhere to go without touching `App`.
pub(super) struct PendingBulkRename {
    pub(super) dialog: dialog::BulkRename,
    /// `FileWork::started` when the dialog opened: the names it lists are
    /// only sure to be the same files while that has not moved.
    opened_at: u64,
    /// The last Apply was refused and nothing in the dialog has been changed
    /// since. Why is worked out when it is drawn ([`App::apply_refusal`]), so
    /// the dialog never gives a reason that has passed.
    refused: bool,
}

impl App {
    /// `Event::BulkRenameRequested`: open the dialog, unless the folder's
    /// backend can't rename in place, in which case say so in words.
    pub(super) fn open_bulk_rename(&mut self, request: BulkRenameRequest) -> Task<Message> {
        if self.file_work_busy() {
            self.report_busy(&request);
            return Task::none();
        }
        let can_rename = modules::resolve(&request.dir)
            .map(|backend| backend.caps().contains(Caps::RENAME_IN_PLACE))
            .unwrap_or(false);
        if !can_rename {
            let name = request.selected.first().cloned().unwrap_or_default();
            let failure = Failure::new(
                name,
                VfsError::Unsupported {
                    operation: tr!("bulk-rename-operation"),
                },
            );
            self.report_new(Operation::Rename, vec![failure]);
            return Task::none();
        }
        let pending = PendingBulkRename {
            dialog: dialog::BulkRename::new(request),
            opened_at: self.file_work.started(),
            refused: false,
        };
        let focus = focus_task(&pending.dialog);
        self.pending_bulk_rename = Some(pending);
        focus
    }

    /// Why the renames of the open dialog can't start now, if they can't.
    fn apply_refusal(&self, opened_at: u64) -> Option<dialog::Refusal> {
        if self.file_work_busy() {
            Some(dialog::Refusal::Busy)
        } else if self.file_work.started() != opened_at {
            Some(dialog::Refusal::FilesChanged)
        } else {
            None
        }
    }

    fn report_busy(&mut self, request: &BulkRenameRequest) {
        let name = request.selected.first().cloned().unwrap_or_default();
        self.report_refusal(Operation::Rename, vec![busy_failure(name)]);
    }

    /// `Message::BulkRename`: one control changed, or Apply/Cancel.
    pub(super) fn handle_bulk_rename_message(&mut self, message: dialog::Message) -> Task<Message> {
        let Some(pending) = self.pending_bulk_rename.as_mut() else {
            return Task::none();
        };
        let mode_changed = matches!(message, dialog::Message::ModeSelected(_));
        // Any change to the dialog takes the reason of a refused Apply away.
        pending.refused &= matches!(message, dialog::Message::ApplyRequested);
        match pending.dialog.update(message) {
            None if mode_changed => focus_task(&pending.dialog),
            None => Task::none(),
            Some(dialog::Outcome::Cancel) => {
                self.pending_bulk_rename = None;
                Task::none()
            }
            Some(dialog::Outcome::Apply(moves)) => {
                let dir = pending.dialog.dir().clone();
                let opened_at = pending.opened_at;
                // Checked again here: other file work can start while the
                // dialog is open (a paste from another app that was still
                // being read, say). Refused, the dialog stays open, so the
                // pattern typed into it is not lost, and gives the reason
                // itself: it would cover a notice.
                if self.apply_refusal(opened_at).is_some() {
                    if let Some(pending) = self.pending_bulk_rename.as_mut() {
                        pending.refused = true;
                    }
                    return Task::none();
                }
                self.pending_bulk_rename = None;
                self.start_bulk_rename(dir, moves)
            }
        }
    }

    /// Runs `moves` in `dir`; the caller has checked that nothing else is
    /// changing files.
    pub(super) fn start_bulk_rename(
        &mut self,
        dir: Location,
        moves: Vec<(OsString, OsString)>,
    ) -> Task<Message> {
        // One incident for the whole batch, minted as it starts.
        let incident = self.new_incident();
        let names = moves.iter().flat_map(|(old, new)| [old, new]);
        let changed = Changed::items(names.map(|name| dir.join(name)));
        // Views of the folder stop trusting the names until it has ended.
        let started = ui::dirview::Message::BulkRenameStarted(dir.clone(), moves.clone());
        let told = self.tell_all_views(started);
        self.unfinished_batch = Some(dir.clone());
        let batch = Task::perform(run(dir.clone(), moves), move |report| {
            Message::BulkRenameDone(incident, dir.clone(), report)
        });
        Task::batch([told, self.hold_changing(changed, batch)])
    }

    /// `Message::BulkRenameDone`: the batch finished (or stopped).
    pub(super) fn handle_bulk_rename_done(
        &mut self,
        incident: Incident,
        dir: Location,
        report: ApplyReport,
    ) -> Task<Message> {
        // What changed, if anything, is ONE undo step. After a clean
        // rollback `moved` is empty, so a failed batch leaves no entry.
        let identify = if report.moved.is_empty() {
            Task::none()
        } else {
            self.push_undo(undo::UndoEntry::BulkRename {
                dir: dir.clone(),
                moves: report.moved.clone(),
            })
        };

        let failures = failures_of(&report);
        if !failures.is_empty() {
            eprintln!(
                "skidbladnir: bulk rename stopped: {:?}",
                report.failure.as_ref().map(|f| &f.error)
            );
            self.report_failures(incident, Operation::Rename, failures);
        }

        // Re-list every view of this folder: names changed, and a backend
        // without `Caps::WATCH` won't say so itself. (Local watching also
        // reports it, but its watch may be off; a second look is harmless.)
        let ended = self.bulk_rename_ended(dir, report.steps);
        Task::batch([ended, identify])
    }

    /// A bulk rename or its undo is over: tells every view, then lists the
    /// folder again where it is shown. `steps` are the renames it made, so
    /// that the views know which of the watcher's reports are its own.
    pub(super) fn bulk_rename_ended(
        &mut self,
        dir: Location,
        steps: Vec<(OsString, OsString)>,
    ) -> Task<Message> {
        self.unfinished_batch = None;
        let ended = ui::dirview::Message::BulkRenameEnded(dir.clone(), steps);
        let ended = self.tell_all_views(ended);
        let listed = self.tell_views_of(&dir, ui::dirview::Message::Action(Action::Refresh));
        Task::batch([ended, listed])
    }

    /// Ends the batch whose task is gone without a result (it panicked), so
    /// that the views let its names go. Nothing reports such an end, so the
    /// app looks before it acts on the next message: the batch counted as
    /// file work for as long as its task lived.
    pub(super) fn end_lost_batch(&mut self) -> Task<Message> {
        if self.file_work_busy() {
            return Task::none();
        }
        match self.unfinished_batch.take() {
            // What it did is not known, so no report of it is expected.
            Some(dir) => self.bulk_rename_ended(dir, Vec::new()),
            None => Task::none(),
        }
    }

    /// Sends `message` to every view.
    pub(super) fn tell_all_views(&mut self, message: ui::dirview::Message) -> Task<Message> {
        let ids: Vec<_> = self.views.iter().map(|(id, _)| *id).collect();
        let tasks: Vec<Task<Message>> = ids
            .into_iter()
            .map(|id| self.update_view(id, message.clone()))
            .collect();
        Task::batch(tasks)
    }

    /// Sends `message` to every view that shows `dir`.
    fn tell_views_of(&mut self, dir: &Location, message: ui::dirview::Message) -> Task<Message> {
        let ids: Vec<_> = self
            .views
            .iter()
            .filter(|(_, view)| view.location() == dir)
            .map(|(id, _)| *id)
            .collect();
        let tasks: Vec<Task<Message>> = ids
            .into_iter()
            .map(|id| self.update_view(id, message.clone()))
            .collect();
        Task::batch(tasks)
    }

    /// The modal layer for the bulk-rename dialog, empty while closed. A
    /// press on its scrim does nothing, where it might close: a half-typed
    /// pattern shouldn't vanish on a stray click.
    pub(super) fn bulk_rename_layer(&self) -> Vec<iced::Element<'_, Message>> {
        let Some(pending) = &self.pending_bulk_rename else {
            return Vec::new();
        };
        let t = &self.theme;
        let refusal = pending
            .refused
            .then(|| self.apply_refusal(pending.opened_at))
            .flatten();
        let card = dialog::view(t, &pending.dialog, refusal).map(Message::BulkRename);
        skidbladnir::ui::shield::dialog(t, None, card)
    }
}

/// "Couldn't rename “x”: another operation is still running…".
fn busy_failure(name: OsString) -> Failure {
    Failure::new(
        name,
        VfsError::Other {
            message: tr!("bulk-rename-busy"),
        },
    )
}

/// Focus the dialog's first field for its current mode (none for Case).
fn focus_task(dialog: &dialog::BulkRename) -> Task<Message> {
    match dialog.focus_target() {
        Some(id) => iced::widget::operation::focus(id),
        None => Task::none(),
    }
}

/// The failures to show for a report: the step that stopped the batch, then
/// any rollback step that also failed. Each names the item and the name it
/// was going to get, never a temporary name.
fn failures_of(report: &ApplyReport) -> Vec<Failure> {
    let steps = report
        .failure
        .iter()
        .chain(report.stuck.iter())
        .map(|step| Failure::new(step.name.clone(), step.error.clone()).to(step.target.clone()));
    // An item stranded under a hidden temporary name can't be found by the
    // person: say where it is. (The name is an argument, never part of the
    // message text.)
    let parked = report.parked.iter().map(|(temp, original)| {
        Failure::new(
            original.clone(),
            VfsError::Other {
                message: tr!(
                    "bulk-rename-parked",
                    temp = temp.to_string_lossy().into_owned()
                ),
            },
        )
    });
    steps.chain(parked).collect()
}

/// The batch itself, off the UI thread: resolves the backend and hands the
/// moves to `core::fs::bulk_rename::apply`.
async fn run(dir: Location, moves: Vec<(OsString, OsString)>) -> ApplyReport {
    let Some(backend) = modules::resolve(&dir) else {
        let (name, target) = moves.first().cloned().unwrap_or_default();
        return ApplyReport {
            failure: Some(bulk_rename::StepFailure {
                name,
                target,
                error: VfsError::Unavailable {
                    message: tr!("bulk-rename-no-backend", scheme = dir.scheme.as_str()),
                },
            }),
            ..ApplyReport::default()
        };
    };
    bulk_rename::apply(backend.as_ref(), &dir, &moves).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;
    use skidbladnir::core::fs::bulk_rename::StepFailure;
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::ui::dirview;

    #[test]
    fn failures_name_the_item_and_its_target_and_include_rollback_trouble() {
        let denied = |name: &str, target: &str| StepFailure {
            name: OsString::from(name),
            target: OsString::from(target),
            error: VfsError::PermissionDenied {
                location: format!("/x/{name}"),
            },
        };
        let report = ApplyReport {
            moved: vec![(OsString::from("B"), OsString::from("b"))],
            failure: Some(denied("c", "C")),
            stuck: vec![denied("b", "B")],
            ..ApplyReport::default()
        };
        let failures = failures_of(&report);
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].target, OsString::from("c"));
        assert_eq!(failures[0].destination, Some(OsString::from("C")));
        assert_eq!(failures[1].target, OsString::from("b"));
    }

    #[test]
    fn an_item_parked_under_a_temp_name_is_named_in_the_failure_text() {
        let report = ApplyReport {
            moved: vec![(OsString::from(".midgard-files-tmp-1"), OsString::from("a"))],
            parked: vec![(OsString::from(".midgard-files-tmp-1"), OsString::from("a"))],
            ..ApplyReport::default()
        };
        let failures = failures_of(&report);
        assert_eq!(failures.len(), 1);
        let sentence = skidbladnir::core::failure::describe(Operation::Rename, &failures[0]);
        assert!(sentence.contains("“a”"), "{sentence}");
        assert!(sentence.contains(".midgard-files-tmp-1"), "{sentence}");
    }

    #[test]
    fn a_clean_success_reports_nothing() {
        let report = ApplyReport {
            moved: vec![(OsString::from("b"), OsString::from("a"))],
            ..ApplyReport::default()
        };
        assert!(failures_of(&report).is_empty());
    }

    // ── what the views of the folder show after a batch ─────────────────

    /// The app with one view on `dir` holding `a`, `b`, `c`, each with its
    /// own size, which is how a test tells the files apart.
    struct Batch {
        app: App,
        dir: Location,
        readings: u64,
    }

    impl Batch {
        fn on(dir: &str) -> Batch {
            let app = App::new(
                skidbladnir::config::Config::default(),
                skidbladnir::cli::Cli::default(),
                skidbladnir::core::state::Store::default(),
            )
            .0;
            let dir = Location::parse(dir);
            let mut batch = Batch {
                app,
                dir: dir.clone(),
                readings: 1000,
            };
            let listing = entries(&[("a", 1), ("b", 2), ("c", 3)]);
            batch.send(dirview::Message::TargetResolved(dir, None, Ok(listing)));
            batch
        }

        fn send(&mut self, message: dirview::Message) {
            let id = self.app.focused;
            let _ = self
                .app
                .update(crate::app::directory_message((id, message)));
        }

        fn act(&mut self, action: Action) {
            self.send(dirview::Message::Action(action));
        }

        fn start(&mut self, moves: &[(&str, &str)]) {
            let moves = pairs(moves);
            let _ = self.app.start_bulk_rename(self.dir.clone(), moves);
        }

        fn done(&mut self, moves: &[(&str, &str)]) {
            let report = ApplyReport {
                moved: pairs(moves)
                    .into_iter()
                    .map(|(from, to)| (to, from))
                    .collect(),
                ..ApplyReport::default()
            };
            let incident = self.app.new_incident();
            let done = Message::BulkRenameDone(incident, self.dir.clone(), report);
            let _ = self.app.update(done);
        }

        /// A listing asked for after everything sent so far lands.
        fn list(&mut self, names: &[(&str, u64)]) {
            self.readings += 1;
            let number = std::sync::Arc::new(self.readings);
            let read = dirview::Message::Read(number, self.dir.clone(), Ok(entries(names)));
            self.send(read);
        }

        fn selected(&self) -> Vec<u64> {
            let view = self.app.focused_view().expect("a view");
            let mut sizes: Vec<u64> = view.selected_entries().iter().map(|e| e.size).collect();
            sizes.sort();
            sizes
        }
    }

    fn pairs(moves: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        moves
            .iter()
            .map(|(from, to)| (from.into(), to.into()))
            .collect()
    }

    fn entries(names: &[(&str, u64)]) -> Vec<FileEntry> {
        names
            .iter()
            .map(|(name, size)| FileEntry {
                name: (*name).into(),
                kind: EntryKind::File,
                size: *size,
                modified: None,
                is_symlink: false,
                mode: None,
            })
            .collect()
    }

    const SWAP: [(&str, &str); 2] = [("a", "b"), ("b", "a")];

    /// Watched, or not: the folder is listed again, and nothing that changed
    /// its name is picked, not even when that listing has landed.
    fn a_swap_picks_nothing(dir: &str) {
        let mut batch = Batch::on(dir);
        batch.act(Action::MoveCursorDown); // "a", file 1
        batch.start(&SWAP);
        assert!(batch.selected().is_empty(), "the names are changing");

        batch.done(&SWAP);
        assert!(batch.app.focused_view().expect("a view").is_loading());
        batch.list(&[("a", 2), ("b", 1), ("c", 3)]);

        assert!(batch.selected().is_empty());
        batch.act(Action::MoveCursorDown);
        assert_eq!(batch.selected(), [2], "picked afresh");
    }

    #[test]
    fn a_swap_in_a_local_folder_picks_nothing() {
        a_swap_picks_nothing("/nowhere-bulk-rename");
    }

    #[cfg(feature = "sftp")]
    #[test]
    fn a_swap_in_an_unwatched_folder_picks_nothing() {
        a_swap_picks_nothing("sftp://nobody@nowhere.invalid/d");
    }

    /// The undo tells the views too: a name picked after the rename stands
    /// for another file once it is undone.
    fn an_undo_drops_a_pick_on_a_name_it_takes_away(dir: &str) {
        let mut batch = Batch::on(dir);
        batch.start(&SWAP);
        batch.done(&SWAP);
        batch.list(&[("a", 2), ("b", 1), ("c", 3)]);
        batch.act(Action::MoveCursorDown); // "a", file 2

        let _ = batch.app.start_undo();
        assert!(batch.selected().is_empty(), "the names are changing");
        let applied = undo::Applied {
            log: None,
            result: Ok(undo::Undone::Reverted),
            retry: None,
            unsettled: Vec::new(),
            bulk_rename: Some(batch.dir.clone()),
            trashed: None,
            partly: false,
            made_again: Vec::new(),
            renamed: Vec::new(),
            steps: Vec::new(),
        };
        let incident = batch.app.new_incident();
        let _ = batch
            .app
            .update(Message::UndoFinished(incident, Box::new(applied)));
        assert!(batch.app.focused_view().expect("a view").is_loading());
        batch.list(&[("a", 1), ("b", 2), ("c", 3)]);

        assert!(batch.selected().is_empty());
    }

    #[test]
    fn an_undo_in_a_local_folder_drops_the_pick() {
        an_undo_drops_a_pick_on_a_name_it_takes_away("/nowhere-bulk-rename");
    }

    #[cfg(feature = "sftp")]
    #[test]
    fn an_undo_in_an_unwatched_folder_drops_the_pick() {
        an_undo_drops_a_pick_on_a_name_it_takes_away("sftp://nobody@nowhere.invalid/d");
    }

    /// An undo that is given up, because there is no such folder any more, is
    /// over too: the names of the folder can be picked again.
    #[tokio::test]
    async fn an_undo_in_a_folder_that_is_gone_lets_names_be_picked_again() {
        let scratch = TestDir::new("bulk-gone");
        let place = scratch.join("folder");
        let dir = place.to_str().expect("a plain path");
        for is_file in [false, true] {
            if is_file {
                std::fs::write(&place, b"").unwrap();
            }
            let mut batch = Batch::on(dir);
            batch.start(&SWAP);
            batch.done(&SWAP);
            batch.list(&[("a", 2), ("b", 1), ("c", 3)]);

            let undo = batch.app.start_undo();
            batch.act(Action::SelectAll);
            assert_eq!(batch.selected(), [3], "the names are changing");
            crate::app::tests::settle(&mut batch.app, undo).await;
            assert!(batch.app.undo_stack.is_empty(), "it was given up");
            let told = batch.app.error_notice.notice().expect("a notice");
            let told = told.summary().headline.clone();
            assert!(told.contains("isn't there any more"), "{told}");

            batch.list(&[("a", 2), ("b", 1), ("c", 3)]);
            batch.act(Action::SelectAll);
            assert_eq!(batch.selected(), [1, 2, 3], "a file there: {is_file}");
        }
        let _ = std::fs::remove_file(&place);
    }

    #[tokio::test]
    async fn a_real_undo_of_a_bulk_rename_lets_names_be_picked_again() {
        let place = std::env::temp_dir().join(format!(
            "skidbladnir-bulk-undone-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&place).unwrap();
        std::fs::write(place.join("b"), b"").unwrap();
        let mut batch = Batch::on(place.to_str().expect("a plain path"));
        batch.app.undo_stack.push(undo::UndoEntry::BulkRename {
            dir: batch.dir.clone(),
            moves: pairs(&[("b", "a")]),
        });

        let undo = batch.app.start_undo();
        crate::app::tests::settle(&mut batch.app, undo).await;
        assert!(place.join("a").exists(), "it was undone");

        batch.list(&[("a", 1), ("b", 2), ("c", 3)]);
        batch.act(Action::SelectAll);
        assert_eq!(batch.selected(), [1, 2, 3]);
        let _ = std::fs::remove_dir_all(&place);
    }

    #[test]
    fn a_menu_on_a_file_closes_when_a_bulk_rename_or_its_undo_starts() {
        for undone in [false, true] {
            let mut batch = Batch::on("/nowhere-bulk-rename");
            if undone {
                batch.start(&SWAP);
                batch.done(&SWAP);
                batch.list(&[("a", 2), ("b", 1), ("c", 3)]);
            }
            batch.act(Action::MoveCursorDown); // "a"
            batch.act(Action::OpenContextMenu);
            let open = |batch: &Batch| batch.app.focused_view().expect("a view").menu_open();
            assert!(open(&batch), "undone: {undone}");

            if undone {
                let _ = batch.app.start_undo();
            } else {
                batch.start(&SWAP);
            }
            assert!(!open(&batch), "undone: {undone}");
            // A click that was on its way to the menu.
            batch.send(dirview::Message::Menu(
                dirview::menu::Message::PropertiesRequested,
            ));
            assert!(batch.app.pending_properties.is_none(), "undone: {undone}");
        }
    }
}
