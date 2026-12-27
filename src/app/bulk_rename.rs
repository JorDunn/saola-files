//! The bulk-rename dialog on `App`: opening it for a selection, running the
//! batch, reporting what went wrong, and pushing the single undo entry.
//!
//! Flow:
//!
//! 1. A view bubbles `Event::BulkRenameRequested`; [`App::open_bulk_rename`]
//!    checks the backend can rename in place (`Caps::RENAME_IN_PLACE`) and
//!    opens the dialog, or words a failure if it can't.
//! 2. The dialog is pure state (`ui::dialogs::bulk_rename`); Apply hands back
//!    the `(old, new)` pairs and [`App::handle_bulk_rename_message`] spawns
//!    [`run`] as a task. One incident is minted here, when the action starts,
//!    so everything that fails in the batch is one notice.
//! 3. [`App::handle_bulk_rename_done`] reports failures, pushes ONE
//!    `UndoEntry::BulkRename` for whatever changed, and, on a backend
//!    without `Caps::WATCH` (which won't say so itself), tells the views of
//!    the folder what was renamed and re-lists them.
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
use skidbladnir::ui::dirview::{BulkRenameRequest, Message as ViewMessage};
use skidbladnir::{modules, tr};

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
                // One incident for the whole batch, minted as it starts.
                let incident = self.new_incident();
                let batch = Task::perform(run(dir.clone(), moves), move |report| {
                    Message::BulkRenameDone(incident, dir.clone(), report)
                });
                self.hold(batch)
            }
        }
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

        // Views of a watched folder follow the renames through their
        // watcher, in the order they happened. Re-listing them too would
        // land first, with the old names gone, and lose the selection and
        // cursor. A backend without `Caps::WATCH` won't say anything: give
        // those views the renames, then re-list.
        let ids: Vec<_> = self
            .views
            .iter()
            .filter(|(_, view)| *view.location() == dir && !view.caps().contains(Caps::WATCH))
            .map(|(id, _)| *id)
            .collect();
        // `moved` holds `(current name, original name)`.
        let renames: Vec<(OsString, OsString)> = report
            .moved
            .iter()
            .map(|(to, from)| (from.clone(), to.clone()))
            .collect();
        let mut refreshes: Vec<Task<Message>> = Vec::new();
        for id in ids {
            refreshes.push(self.update_view(id, ViewMessage::RowsRenamed(renames.clone())));
            refreshes.push(self.update_view(id, ViewMessage::Action(Action::Refresh)));
        }
        Task::batch(refreshes.into_iter().chain([identify]))
    }

    /// The modal layer for the bulk-rename dialog, stacked over `below`
    /// when it is open. A press on its scrim does nothing, where it might
    /// close: a half-typed pattern shouldn't vanish on a stray click.
    pub(super) fn with_bulk_rename<'a>(
        &'a self,
        below: iced::Element<'a, Message>,
    ) -> iced::Element<'a, Message> {
        let Some(pending) = &self.pending_bulk_rename else {
            return below;
        };
        let t = &self.theme;
        let scrim = skidbladnir::ui::shield::scrim(t, None);
        let refusal = pending
            .refused
            .then(|| self.apply_refusal(pending.opened_at))
            .flatten();
        let card = iced::widget::container(
            dialog::view(t, &pending.dialog, refusal).map(Message::BulkRename),
        )
        .width(iced::Fill)
        .height(iced::Fill)
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Center);
        iced::widget::stack![below, scrim, card].into()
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
    use skidbladnir::core::fs::bulk_rename::StepFailure;
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::core::vfs::DirEvent;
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

    // ── what the views of the folder do when a batch ends ───────────────

    fn app() -> App {
        App::new(
            skidbladnir::config::Config::default(),
            skidbladnir::cli::Cli::default(),
            skidbladnir::core::state::Store::default(),
        )
        .0
    }

    fn entries(names: &[&str]) -> Vec<FileEntry> {
        names
            .iter()
            .map(|name| FileEntry {
                name: (*name).into(),
                kind: EntryKind::File,
                size: 1,
                modified: None,
                is_symlink: false,
                mode: None,
            })
            .collect()
    }

    fn send(app: &mut App, message: dirview::Message) {
        let id = app.focused;
        let _ = app.update(crate::app::directory_message((id, message)));
    }

    /// Shows `dir` holding `a`, `b`, `c`, with `a` under the cursor.
    fn show(app: &mut App, dir: &Location) {
        let listing = entries(&["a", "b", "c"]);
        send(
            app,
            dirview::Message::TargetResolved(dir.clone(), None, Ok(listing)),
        );
        send(app, dirview::Message::Action(Action::MoveCursorDown));
    }

    /// The batch ends having renamed each `(from, to)` pair.
    fn finish(app: &mut App, dir: &Location, renames: &[(&str, &str)]) {
        let report = ApplyReport {
            moved: renames
                .iter()
                .map(|(from, to)| (OsString::from(to), OsString::from(from)))
                .collect(),
            ..ApplyReport::default()
        };
        let incident = app.new_incident();
        let _ = app.update(Message::BulkRenameDone(incident, dir.clone(), report));
    }

    fn selected(app: &App) -> Vec<String> {
        let mut names: Vec<String> = app
            .focused_view()
            .expect("a view")
            .selected_entries()
            .iter()
            .map(|entry| entry.name.to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_watched_folder_is_left_to_its_watcher() {
        let mut app = app();
        let dir = Location::local("/nowhere-bulk-rename");
        show(&mut app, &dir);

        finish(&mut app, &dir, &[("a", "z")]);

        // A listing landing before the watch events would drop the
        // selection and move the cursor to another file.
        assert!(!app.focused_view().expect("a view").is_loading());
        send(
            &mut app,
            dirview::Message::Watch(vec![DirEvent::Renamed {
                from: "a".into(),
                to: "z".into(),
            }]),
        );
        assert_eq!(selected(&app), ["z"]);
        send(
            &mut app,
            dirview::Message::Action(Action::ExtendSelectionUp),
        );
        assert_eq!(selected(&app), ["c", "z"]);
    }

    #[cfg(feature = "sftp")]
    #[test]
    fn an_unwatched_folder_keeps_the_cursor_on_the_renamed_file() {
        let mut app = app();
        let dir = Location::parse("sftp://nobody@nowhere.invalid/d");
        show(&mut app, &dir);

        finish(&mut app, &dir, &[("a", "z")]);
        assert!(app.focused_view().expect("a view").is_loading());
        let listing = entries(&["z", "b", "c"]);
        send(&mut app, dirview::Message::Listed(dir, Ok(listing)));

        assert_eq!(selected(&app), ["z"]);
        send(
            &mut app,
            dirview::Message::Action(Action::ExtendSelectionUp),
        );
        assert_eq!(selected(&app), ["c", "z"]);
    }

    #[cfg(feature = "sftp")]
    #[test]
    fn an_unwatched_swap_moves_the_cursor_with_its_file() {
        let mut app = app();
        let dir = Location::parse("sftp://nobody@nowhere.invalid/d");
        show(&mut app, &dir);

        finish(&mut app, &dir, &[("a", "b"), ("b", "a")]);
        let listing = entries(&["a", "b", "c"]);
        send(&mut app, dirview::Message::Listed(dir, Ok(listing)));

        assert_eq!(selected(&app), ["b"]);
        send(
            &mut app,
            dirview::Message::Action(Action::ExtendSelectionDown),
        );
        assert_eq!(selected(&app), ["b", "c"]);
    }
}
