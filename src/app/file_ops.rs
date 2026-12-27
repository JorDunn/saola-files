//! Copy/move/paste, delete/trash and undo: the active op's event
//! handling and conflict prompt, the internal and foreign clipboards,
//! and the session undo stack. Named `file_ops` rather than `ops` so it
//! doesn't collide with the `core::fs::ops` import `app/mod.rs` uses.

use std::ffi::OsString;

use iced::Task;

use core::clipboard_interop;
use core::failure::{Failure, Incident, Operation};
use core::fs::{ops, undo};
use core::vfs::{Caps, Location, VfsError};
use skidbladnir::{core, modules, tr, ui};

use super::failures::{self, failed};
use super::{App, Message};

/// See `App::pending_conflict`'s doc comment.
pub(super) struct PendingConflict {
    pub(super) conflict: ops::Conflict,
    reply: futures::channel::mpsc::Sender<ops::ConflictDecision>,
    /// The dialog's "Apply to all conflicts" checkbox — round-tripped
    /// through `ui::dialogs::conflict::view` each frame, since that module
    /// holds no state of its own (CLAUDE.md's "ui:: is free of app-window
    /// concerns" posture extended to this dialog too).
    pub(super) apply_to_all: bool,
}

impl App {
    /// Translates one [`ops::OpEvent`] off the active op's stream into
    /// `App` state — `ui::dialogs::progress`/`conflict` never see a raw
    /// event themselves, only what this builds from it (see
    /// `ui::dialogs::progress`'s module doc comment).
    pub(super) fn handle_op_event(&mut self, event: ops::OpEvent) -> Task<Message> {
        // A download for opening a remote file is an ordinary copy op, but
        // its end launches an app instead of finishing a paste.
        if let Some(task) = self.remote_open_event(&event) {
            return task;
        }
        match event {
            ops::OpEvent::Started {
                files_total,
                bytes_total,
            } => {
                let kind = self
                    .active_op
                    .as_ref()
                    .map(|request| request.kind)
                    .unwrap_or(ops::OpKind::Copy);
                self.active_op_progress = Some(ui::dialogs::progress::Progress::started(
                    kind,
                    files_total,
                    bytes_total,
                ));
            }
            ops::OpEvent::FileStarted { name } => {
                if let Some(progress) = self.active_op_progress.as_mut() {
                    progress.current_name = Some(name);
                }
            }
            ops::OpEvent::Progress {
                files_done,
                bytes_done,
            } => {
                if let Some(progress) = self.active_op_progress.as_mut() {
                    progress.files_done = files_done;
                    progress.bytes_done = bytes_done;
                }
            }
            ops::OpEvent::Trashed { original, id } => {
                // The same entry (and toast) the pre-engine trash path
                // pushed per item; see `core::fs::undo`.
                return self.push_undo(undo::UndoEntry::Trash { id, original });
            }
            ops::OpEvent::Conflict { conflict, reply } => {
                self.active_op_had_conflict = true;
                self.pending_conflict = Some(PendingConflict {
                    conflict,
                    reply,
                    apply_to_all: false,
                });
            }
            ops::OpEvent::Finished { errors, omitted } => {
                // stderr keeps the raw line; the window gets the worded
                // notice (`app::failures`).
                for (location, err) in &errors {
                    eprintln!("skidbladnir: {location}: {err}");
                }
                // Built first so the borrow of `self.active_op` ends before
                // `report_failures` borrows `self` mutably.
                let reported = self
                    .active_op
                    .as_ref()
                    .map(|request| failures::op_failures(request.kind, &request.dest_dir, &errors));
                let incident = self
                    .incidents
                    .end_op(self.active_op.as_ref().map(|request| request.id));
                if let Some((operation, failures)) = reported {
                    self.report_failures_omitting(incident, operation, failures, omitted);
                }

                // Stage 10: a clean (zero-conflict) Move is undo-able —
                // see `core::fs::undo`'s module doc comment for exactly
                // why a conflict-touched op is excluded wholesale rather
                // than partially reconstructed. `had_conflict` is read
                // into a local first so this closure doesn't need to
                // borrow `self` a second way while `self.active_op` is
                // already borrowed below.
                let had_conflict = self.active_op_had_conflict;
                let move_undo = self.active_op.as_ref().and_then(|request| {
                    if request.kind != ops::OpKind::Move || had_conflict {
                        return None;
                    }
                    // Cancelled after a failure: nothing says which of the
                    // others were moved before that.
                    if request.cancel_requested() && !errors.is_empty() {
                        return None;
                    }
                    let pairs: Vec<(Location, Location)> = request
                        .sources
                        .iter()
                        .filter(|source| !errors.iter().any(|(loc, _)| loc == *source))
                        .filter_map(|source| {
                            let name = source.path.file_name()?;
                            let to = request.dest_dir.join(name);
                            undo::can_undo_rename(source, &to).then(|| (source.clone(), to))
                        })
                        .collect();
                    (!pairs.is_empty()).then_some(undo::UndoEntry::Move { pairs })
                });

                self.active_op = None;
                self.active_op_progress = None;
                self.pending_conflict = None;
                if let Some(entry) = move_undo {
                    return self.push_undo(entry);
                }
            }
            ops::OpEvent::Cancelled => {
                self.incidents
                    .end_op(self.active_op.as_ref().map(|request| request.id));
                self.active_op = None;
                self.active_op_progress = None;
                self.pending_conflict = None;
            }
        }
        Task::none()
    }

    /// Sends the human's choice back down the pending conflict's reply
    /// channel — `try_send` (CLAUDE.md's bounded-bridging rule), and a
    /// failure (the engine gave up waiting — see `core::fs::ops::
    /// send_event`'s doc comment) is silently dropped rather than
    /// retried: the op has already moved on by the time that could happen.
    pub(super) fn answer_conflict(&mut self, choice: ops::ConflictChoice) {
        let Some(mut pending) = self.pending_conflict.take() else {
            return;
        };
        let _ = pending.reply.try_send(ops::ConflictDecision {
            choice,
            apply_to_all: pending.apply_to_all,
        });
    }

    /// `Event::PasteRequested`'s handling: the internal clipboard
    /// (`core::fs::ops::Clipboard`, "authoritative" per CLAUDE.md) wins
    /// when it has contents; an *empty* internal clipboard falls back to a
    /// best-effort read of the foreign (Wayland) clipboard (Stage 10) —
    /// `core::clipboard_interop::read`, which never blocks this call (it's
    /// dispatched as its own `Task::perform`, landing later as
    /// `Message::ForeignPasteReady`) and never fails loudly (a foreign
    /// read that finds nothing, or can't reach a compositor at all, just
    /// resolves to `Message::Noop` — the same silent no-op an empty
    /// internal clipboard already was before this stage). While another op
    /// is already running, both paths are a no-op — Stage 8 deliberately
    /// doesn't queue a second op (see the Stage 8 handoff for what a real
    /// queue would need).
    pub(super) fn start_paste(&mut self, dest_dir: Location) -> Task<Message> {
        if self.active_op.is_some() {
            return Task::none();
        }
        if let Some(clipboard_op) = self.clipboard.op() {
            let sources = self.clipboard.locations().to_vec();
            if !sources.is_empty() {
                let kind = match clipboard_op {
                    ops::ClipboardOp::Copy => ops::OpKind::Copy,
                    ops::ClipboardOp::Cut => ops::OpKind::Move,
                };
                if clipboard_op == ops::ClipboardOp::Cut {
                    self.clipboard.clear();
                }
                return self.submit_paste_op(kind, sources, dest_dir);
            }
        }

        Task::perform(clipboard_interop::read(), move |foreign| match foreign {
            Some(clipboard_interop::ForeignClipboard { op, locations })
                if !locations.is_empty() =>
            {
                Message::ForeignPasteReady(op, locations, dest_dir)
            }
            _ => Message::Noop,
        })
    }

    /// Builds and submits the actual [`ops::OpRequest`] — the tail end
    /// both `Self::start_paste`'s internal-clipboard path and
    /// `Message::ForeignPasteReady`'s foreign-clipboard path funnel
    /// through, so there is exactly one place an op is ever actually
    /// started from a paste (Stage 10). Re-checks `active_op.is_some()`
    /// (already checked once in `start_paste`, before the foreign-read
    /// `Task` was even dispatched) because a foreign read is asynchronous:
    /// another paste — or any other op — could have started in the
    /// meantime.
    pub(super) fn submit_paste_op(
        &mut self,
        kind: ops::OpKind,
        sources: Vec<Location>,
        dest_dir: Location,
    ) -> Task<Message> {
        // A running bulk rename is busy too (same folder, same names).
        if self.active_op.is_some() || self.bulk_rename_running || sources.is_empty() {
            return Task::none();
        }
        let id = self.op_ids.alloc();
        self.incidents.begin_op(id);
        self.active_op_had_conflict = false;
        self.active_op = Some(ops::OpRequest::new(id, kind, sources, dest_dir));
        Task::none()
    }

    /// Pushes `entry` onto the undo stack and (re)seeds the undo toast
    /// from its label — every push call site in `src/app/` goes through
    /// this one method rather than touching `undo_stack`/`undo_toast`
    /// separately, keeping `undo_toast`'s "always reflects the current
    /// top of the stack" invariant (see `App::undo_toast`'s own doc
    /// comment) in exactly one place.
    ///
    /// The returned task looks up which items the entry is about, so that
    /// undoing it later can't act on others that took their names.
    pub(super) fn push_undo(&mut self, entry: undo::UndoEntry) -> Task<Message> {
        let id = self.push_undo_step(entry.clone().into());
        Task::perform(undo::identify(entry), move |identities| {
            Message::UndoIdentified(id, identities)
        })
    }

    /// [`Self::push_undo`] for a step whose items were looked up before.
    fn push_undo_step(&mut self, step: undo::UndoStep) -> undo::StepId {
        self.undo_toast = Some(ui::dialogs::undo_toast::Toast::new(
            step.label(),
            std::time::Instant::now(),
        ));
        self.undo_stack.push(step)
    }

    /// Ctrl+Z / the undo toast's own "Undo" button: pops the most recent
    /// invertible entry and inverts it. Pops *before* the async `apply`
    /// call starts (see `undo::UndoStack::pop`'s doc comment — there is no
    /// redo to put a failed entry back for) and clears `undo_toast`
    /// unconditionally, since whatever it was showing is necessarily the
    /// entry just popped (`Self::push_undo`'s invariant). A failure is
    /// worded to stderr, the same posture every other backend failure in
    /// this file already takes.
    pub(super) fn start_undo(&mut self) -> Task<Message> {
        // Undo moves files, so it waits for whatever else is moving or
        // removing them. An undo during a delete could put a file into the
        // folder being deleted, or swap names so the wrong file goes; one
        // during a bulk rename could pick the same temporary names. Checked
        // before popping, so the entry stays on the stack for a later try.
        // Every undo request (shortcut, toast button) comes through here.
        let busy = self.removal_busy();
        if busy && !self.undo_stack.is_empty() {
            let busy = VfsError::Other {
                message: tr!("error-op-busy"),
            };
            self.report_refusal(Operation::Undo, vec![Failure::new(OsString::new(), busy)]);
            return Task::none();
        }
        let Some(step) = self.undo_stack.pop_step() else {
            return Task::none();
        };
        self.undo_toast = None;
        let incident = self.new_incident();
        Task::perform(undo::apply_step(step), move |applied| {
            Message::UndoFinished(incident, applied)
        })
    }

    /// `Message::UndoFinished`: word a failure, say when a new file was kept
    /// in the trash because something had been written to it, and put back the entry for
    /// whatever a stuck bulk-rename undo left away from its original names.
    /// After a refused undo, older entries that would act on the same names
    /// are no longer trusted blindly (`UndoStack::distrust`).
    pub(super) fn handle_undo_finished(
        &mut self,
        incident: Incident,
        applied: undo::Applied,
    ) -> Task<Message> {
        let undo::Applied {
            result,
            retry,
            unsettled,
        } = applied;
        match result {
            Ok(undo::Undone::Reverted) => {}
            Ok(undo::Undone::KeptInTrash(name)) => {
                // Shown in the failure band, like the "read-only copy"
                // notice; it words itself, so the cause is unused.
                let notice = Failure::new(name, String::new());
                self.report_failures(incident, Operation::UndoKeptInTrash, vec![notice]);
            }
            Err(err) => {
                eprintln!("skidbladnir: couldn't undo: {err}");
                self.report_failures(
                    incident,
                    Operation::Undo,
                    vec![Failure::new(OsString::new(), err)],
                );
            }
        }
        self.undo_stack.distrust(&unsettled);
        if let Some(step) = retry {
            self.push_undo_step(step);
        }
        Task::none()
    }

    /// `Event::DeleteRequested`'s handling: submits a trash or delete op to
    /// the ops engine, so it gets the progress strip, Cancel and failure
    /// reporting copy and move already have.
    ///
    /// Capability-honest: items are trashed only when `mode` allows it and
    /// every item's backend claims `Caps::TRASH` (and is local, since the
    /// freedesktop trash is a local-filesystem concept); otherwise the op is
    /// a permanent delete, which asks first (`confirm_delete.rs`) unless
    /// `confirm-permanent-delete` is off. Like paste, a second op is refused
    /// while one is running, or while a bulk rename is (the queue is a later
    /// task) — here with a worded notice, because a silently ignored Delete
    /// press looks like a bug.
    ///
    /// Every delete request comes through here. One that arrives while the
    /// question is up is dropped: nothing acts behind it, and the items it
    /// asks about must not change under the person reading it.
    ///
    /// The view is not edited optimistically: the local backend's
    /// `Caps::WATCH` stream reports the removals and the rows follow (see
    /// `DirectoryView::apply_watch_events`); a backend without `WATCH`
    /// refreshes on navigate or F5.
    ///
    /// One incident covers the whole op: five failures are one notice, "5
    /// items couldn't be ...".
    pub(super) fn start_delete(
        &mut self,
        locations: Vec<Location>,
        mode: ui::dirview::DeleteMode,
    ) -> Task<Message> {
        if self.pending_delete.is_some() {
            return Task::none();
        }
        let facts: Vec<ItemFacts> = locations
            .iter()
            .map(|location| ItemFacts {
                is_local: location.is_local(),
                has_trash: modules::resolve(location)
                    .is_some_and(|backend| backend.caps().contains(Caps::TRASH)),
            })
            .collect();
        // A running bulk rename is busy too: a delete could take files out from
        // under the batch.
        let busy = self.removal_busy();
        let kind = match plan_removal(mode, &facts, busy) {
            RemovalPlan::Trash => ops::OpKind::Trash,
            RemovalPlan::Delete if self.confirm_permanent_delete => {
                return self.ask_to_delete(locations);
            }
            RemovalPlan::Delete => ops::OpKind::Delete,
            RemovalPlan::Refuse => {
                if busy && !locations.is_empty() {
                    let operation = match plan_removal(mode, &facts, false) {
                        RemovalPlan::Trash => Operation::Trash,
                        _ => Operation::Delete,
                    };
                    self.refuse_removal(operation, &locations);
                }
                return Task::none();
            }
        };
        self.submit_removal(kind, locations);
        Task::none()
    }

    /// Whether something that moves or removes files is already running, so
    /// a removal or an undo has to be turned down.
    pub(super) fn removal_busy(&self) -> bool {
        self.active_op.is_some() || self.bulk_rename_running
    }

    /// The worded notice for a removal turned down by [`Self::removal_busy`].
    pub(super) fn refuse_removal(&mut self, operation: Operation, locations: &[Location]) {
        let busy = VfsError::Other {
            message: tr!("error-op-busy"),
        };
        let failures = locations
            .iter()
            .map(|location| Failure::at(location, busy.clone()))
            .collect();
        self.report_refusal(operation, failures);
    }

    /// Hands a trash or delete to the ops engine. The caller has already
    /// checked [`Self::removal_busy`] and, for a delete, has its answer.
    pub(super) fn submit_removal(&mut self, kind: ops::OpKind, locations: Vec<Location>) {
        let id = self.op_ids.alloc();
        self.incidents.begin_op(id);
        self.active_op_had_conflict = false;
        self.active_op = Some(ops::OpRequest::removal(id, kind, locations));
    }
}

/// What a delete request needs to know about one item to pick trash or delete.
#[derive(Debug, Clone, Copy)]
pub(super) struct ItemFacts {
    pub(super) is_local: bool,
    /// The item's backend claims `Caps::TRASH`.
    pub(super) has_trash: bool,
}

/// What `App::start_delete` will do (a `Delete` may ask first).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemovalPlan {
    Trash,
    Delete,
    /// Nothing to do, or another op (or a bulk rename) is running.
    Refuse,
}

/// The trash-or-delete decision as a pure function. Trash only when the
/// mode allows it and *every* item is local and on a backend with trash;
/// otherwise permanent delete (Shift+Delete, or no trash available). The
/// engine never turns a failed trash into a delete: a Trash op that cannot
/// trash an item reports a failure and leaves it alone.
pub(super) fn plan_removal(
    mode: ui::dirview::DeleteMode,
    items: &[ItemFacts],
    busy: bool,
) -> RemovalPlan {
    if busy || items.is_empty() {
        return RemovalPlan::Refuse;
    }
    let trashable = mode != ui::dirview::DeleteMode::Permanent
        && items.iter().all(|item| item.is_local && item.has_trash);
    if trashable {
        RemovalPlan::Trash
    } else {
        RemovalPlan::Delete
    }
}

/// `Event::CopyRequested`/`CutRequested`'s foreign-clipboard half (Stage
/// 10): writes `locations` to the Wayland clipboard alongside the
/// existing `self.clipboard.set_copy`/`set_cut` call that already updates
/// this app's *internal* clipboard. A free function (not an `App` method)
/// since it touches no `App` state — plain `Task::perform` composition,
/// the same shape `directory_task`/`trash_task` already use. A failure
/// (most commonly: no Wayland compositor) is worded to stderr; this app's
/// own internal clipboard/paste already worked before this stage existed
/// and keeps working regardless of whether this succeeds.
pub(super) fn write_foreign_clipboard(
    incident: Incident,
    op: ops::ClipboardOp,
    locations: Vec<Location>,
) -> Task<Message> {
    Task::perform(
        clipboard_interop::write(op, locations),
        move |result| match result {
            Ok(()) => Message::Noop,
            Err(err) => {
                eprintln!("skidbladnir: couldn't update the system clipboard: {err}");
                failed(
                    incident,
                    Operation::Clipboard,
                    vec![Failure::new(OsString::new(), err)],
                )
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ui::dirview::DeleteMode;

    const LOCAL_TRASH: ItemFacts = ItemFacts {
        is_local: true,
        has_trash: true,
    };
    const REMOTE: ItemFacts = ItemFacts {
        is_local: false,
        has_trash: false,
    };

    #[test]
    fn delete_key_trashes_when_every_item_can_be_trashed() {
        let plan = plan_removal(DeleteMode::ToTrash, &[LOCAL_TRASH, LOCAL_TRASH], false);
        assert_eq!(plan, RemovalPlan::Trash);
    }

    #[test]
    fn shift_delete_is_always_permanent() {
        assert_eq!(
            plan_removal(DeleteMode::Permanent, &[LOCAL_TRASH], false),
            RemovalPlan::Delete
        );
    }

    #[test]
    fn items_without_trash_are_deleted_permanently_not_trashed() {
        assert_eq!(
            plan_removal(DeleteMode::ToTrash, &[REMOTE], false),
            RemovalPlan::Delete
        );
        // A claimed-trash backend that is not local is still not trashable.
        let odd = ItemFacts {
            is_local: false,
            has_trash: true,
        };
        assert_eq!(
            plan_removal(DeleteMode::ToTrash, &[odd], false),
            RemovalPlan::Delete
        );
        // One item that cannot be trashed makes the whole request a delete.
        assert_eq!(
            plan_removal(DeleteMode::ToTrash, &[LOCAL_TRASH, REMOTE], false),
            RemovalPlan::Delete
        );
    }

    #[test]
    fn a_busy_engine_or_an_empty_selection_refuses() {
        assert_eq!(
            plan_removal(DeleteMode::ToTrash, &[LOCAL_TRASH], true),
            RemovalPlan::Refuse
        );
        assert_eq!(
            plan_removal(DeleteMode::ToTrash, &[], false),
            RemovalPlan::Refuse
        );
    }
}
