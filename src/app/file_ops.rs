//! Copy/move/paste, delete/trash and undo: the active op's event
//! handling and conflict prompt, the internal and foreign clipboards,
//! and the session undo stack. Named `file_ops` rather than `ops` so it
//! doesn't collide with the `core::fs::ops` import `app/mod.rs` uses.

use std::ffi::OsString;

use iced::Task;

use core::clipboard_interop::{self, Held, SystemClipboard};
use core::failure::{Failure, Incident, Operation};
use core::fs::undo_told::Told;
use core::fs::{ops, undo};
use core::vfs::{Caps, Location, VfsError};
use skidbladnir::{core, modules, tr, ui};

use super::failures::{self, failed};
use super::reread::Changed;
use super::{App, Message, file_work};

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

/// The question about a folder that meets a link, and where its answer goes.
pub(super) struct PendingLinkConflict {
    pub(super) conflict: ops::LinkConflict,
    reply: futures::channel::mpsc::Sender<ops::LinkDecision>,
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
                    progress.removing = None;
                    progress.current_name = Some(name);
                }
            }
            ops::OpEvent::Progress {
                files_done,
                bytes_done,
            } => {
                if let Some(progress) = self.active_op_progress.as_mut() {
                    progress.removing = None;
                    progress.files_done = files_done;
                    progress.bytes_done = bytes_done;
                }
            }
            ops::OpEvent::CancelledWithErrors => {
                // Its own notice, reported first so the errors lie on top.
                // Not when the app cancelled: that has been said.
                if let Some(request) = &self.active_op
                    && !self.lost_ops.stopped(request)
                {
                    let operation = Operation::Cancelled(request.kind);
                    let folder = Failure::at(&request.dest_dir, String::new());
                    self.report_new(operation, vec![folder]);
                }
            }
            ops::OpEvent::Removing { done, total, more } => {
                if let Some(progress) = self.active_op_progress.as_mut() {
                    progress.removing = Some((done, total, more));
                }
            }
            ops::OpEvent::Trashed { original, id } => {
                // The same entry (and toast) the pre-engine trash path
                // pushed per item; see `core::fs::undo`.
                self.trash_view.note_trashed(&id);
                let undo = self.push_undo(undo::UndoEntry::Trash { id, original });
                self.distrust_lost_folder();
                return undo;
            }
            ops::OpEvent::Moved(record) => {
                // Before the last event, however the Move ends: what a
                // cancelled or partly failed one did move can be undone too.
                let undo = self.push_undo(undo::UndoEntry::Move(record));
                self.distrust_lost_folder();
                return undo;
            }
            ops::OpEvent::Conflict { conflict, reply } => {
                // The item at the destination may be replaced (`reread.rs`).
                self.active_op_had_conflict = true;
                self.pending_conflict = Some(PendingConflict {
                    conflict,
                    reply,
                    apply_to_all: false,
                });
            }
            ops::OpEvent::LinkConflict { conflict, reply } => {
                // The item at the destination may be replaced (`reread.rs`).
                self.active_op_had_conflict = true;
                self.pending_link_conflict = Some(PendingLinkConflict {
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
                self.note_op_end(incident, &errors);

                self.active_op = None;
                self.active_op_progress = None;
                self.pending_conflict = None;
                self.pending_link_conflict = None;
                return self.reload_shown_trash();
            }
            ops::OpEvent::Cancelled => {
                self.incidents
                    .end_op(self.active_op.as_ref().map(|request| request.id));
                self.active_op = None;
                self.active_op_progress = None;
                self.pending_conflict = None;
                self.pending_link_conflict = None;
                return self.reload_shown_trash();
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

    /// [`Self::answer_conflict`] for a folder that meets a link.
    pub(super) fn handle_link_conflict(&mut self, message: ui::dialogs::link_conflict::Message) {
        match message {
            ui::dialogs::link_conflict::Message::ApplyToAllToggled(value) => {
                if let Some(pending) = self.pending_link_conflict.as_mut() {
                    pending.apply_to_all = value;
                }
            }
            ui::dialogs::link_conflict::Message::ChoiceSelected(choice) => {
                if let Some(mut pending) = self.pending_link_conflict.take() {
                    if choice == ops::LinkChoice::Overwrite {
                        self.doubt_what_replaces_links(&pending);
                    }
                    let _ = pending.reply.try_send(ops::LinkDecision {
                        choice,
                        apply_to_all: pending.apply_to_all,
                    });
                }
            }
        }
    }

    /// An older undo step may be about the link that is being replaced, or
    /// about something it reached through the link. Where the backend can't
    /// tell items apart, it would act on the new folder instead.
    fn doubt_what_replaces_links(&mut self, pending: &PendingLinkConflict) {
        // An answer for all covers links nobody will ask about.
        let dest = match &self.active_op {
            Some(request) if pending.apply_to_all => &request.dest_dir,
            _ => &pending.conflict.dest,
        };
        self.undo_stack.distrust(std::slice::from_ref(dest));
    }

    /// `Event::PasteRequested`'s handling: the internal clipboard
    /// (`core::fs::ops::Clipboard`, "authoritative" per CLAUDE.md) wins
    /// when it has contents; an *empty* internal clipboard falls back to a
    /// best-effort read of the foreign (Wayland) clipboard (Stage 10) —
    /// `SystemClipboard::read`, which never blocks this call (it's
    /// dispatched as its own `Task::perform`, landing later as
    /// `Message::ForeignPasteReady`) and never fails loudly (a foreign
    /// read that finds nothing, or can't reach a compositor at all, just
    /// resolves to `Message::Noop` — the same silent no-op an empty
    /// internal clipboard already was before this stage). While other file
    /// work is running the paste is refused with a notice, not queued. The
    /// foreign clipboard is still read then, because only what is on it says
    /// whether there is anything to refuse.
    ///
    /// Cut files that were also offered to others are first checked: another
    /// window or program may have taken them since (`Self::check_cut`).
    pub(super) fn start_paste(&mut self, dest_dir: Location) -> Task<Message> {
        if self.clipboard.op().is_some() && !self.clipboard.locations().is_empty() {
            if self.clipboard.op() == Some(ops::ClipboardOp::Cut)
                && let Some(entry) = self.system_clipboard.shared_entry()
            {
                return self.check_cut(entry, dest_dir);
            }
            return self.paste_own(dest_dir);
        }

        Task::perform(self.system_clipboard.read(), move |foreign| match foreign {
            Some(foreign) if !foreign.locations.is_empty() || foreign.others > 0 => {
                Message::ForeignPasteReady(foreign, dest_dir)
            }
            _ => Message::Noop,
        })
    }

    /// Asks whether the internal cut's system clipboard entry, `entry`, is
    /// still there, and reports it as [`Message::CutChecked`].
    fn check_cut(&self, entry: u64, dest_dir: Location) -> Task<Message> {
        let serial = self.clipboard.serial();
        Task::perform(self.system_clipboard.holds(entry), move |held| {
            Message::CutChecked(serial, held, dest_dir)
        })
    }

    /// [`Self::check_cut`]'s answer. Nothing is moved unless our entry is
    /// still there, which says that no one else has taken the Cut
    /// (`core::clipboard_interop`'s module doc comment).
    pub(super) fn handle_cut_checked(
        &mut self,
        serial: u64,
        held: Held,
        dest_dir: Location,
    ) -> Task<Message> {
        // Pasted, cut or copied again while the check ran.
        if serial != self.clipboard.serial() {
            return Task::none();
        }
        match held {
            Held::Yes => self.paste_own(dest_dir),
            // The Cut stays, for a paste that can be checked.
            Held::Unknown => {
                self.report_cut(Operation::CutUnchecked);
                Task::none()
            }
            // The paste is then of whatever is on the clipboard now.
            Held::Gone => {
                self.report_cut(Operation::CutDropped);
                self.clipboard.clear();
                self.start_paste(dest_dir)
            }
        }
    }

    /// Says why the internal cut was not moved.
    fn report_cut(&mut self, operation: Operation) {
        let told = self
            .clipboard
            .locations()
            .iter()
            .map(|location| Failure::at(location, String::new()))
            .collect();
        self.report_new(operation, told);
    }

    /// Pastes the internal clipboard.
    fn paste_own(&mut self, dest_dir: Location) -> Task<Message> {
        let Some(clipboard_op) = self.clipboard.op() else {
            return Task::none();
        };
        let sources = self.clipboard.locations().to_vec();
        // A refused paste leaves the cut files on the clipboard.
        let retired = if clipboard_op == ops::ClipboardOp::Cut && !self.file_work_busy() {
            self.clipboard.clear();
            self.retire_system_entry()
        } else {
            Task::none()
        };
        let pasted = self.submit_paste_op(op_kind(clipboard_op), sources, dest_dir);
        Task::batch([pasted, retired])
    }

    /// Pastes what was read from the system clipboard. A Cut is taken off it,
    /// so that neither this window nor another one moves it again.
    pub(super) fn paste_foreign(
        &mut self,
        foreign: clipboard_interop::ForeignClipboard,
        dest_dir: Location,
    ) -> Task<Message> {
        let clipboard_interop::ForeignClipboard {
            op,
            locations,
            others,
            seen,
        } = foreign;
        // Nothing to take: the entry stays for a program that can use it.
        if locations.is_empty() {
            self.report_not_pasted(others);
            return Task::none();
        }
        let mut retired = Task::none();
        if op == ops::ClipboardOp::Cut {
            if self.system_clipboard.pasted_since(&seen) {
                return Task::none();
            }
            if !self.file_work_busy() {
                retired = log_clipboard_error(self.system_clipboard.retire_pasted(seen));
            }
        }
        if !self.file_work_busy() {
            self.report_not_pasted(others);
        }
        let pasted = self.submit_paste_op(op_kind(op), locations, dest_dir);
        Task::batch([pasted, retired])
    }

    /// Says that `count` addresses on the clipboard were left out of a paste
    /// because they are not local files. They have no name to show.
    fn report_not_pasted(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let one = Failure::new(OsString::new(), String::new());
        let incident = self.new_incident();
        self.report_failures_omitting(incident, Operation::NotPasted, vec![one], count - 1);
    }

    /// Cut files are pasted once: takes them off the system clipboard too,
    /// so no other program pastes them again. A failure is only logged; this
    /// app never reads its own entry back.
    fn retire_system_entry(&self) -> Task<Message> {
        log_clipboard_error(self.system_clipboard.retire())
    }

    /// `Event::CopyRequested`/`CutRequested`: offers `locations` to other
    /// programs. Items on a server can't be offered, which a paste elsewhere
    /// would not explain, so say it now.
    pub(super) fn share_clipboard(
        &mut self,
        op: ops::ClipboardOp,
        locations: Vec<Location>,
    ) -> Task<Message> {
        let on_server: Vec<Failure> = locations
            .iter()
            .filter(|location| !location.is_local())
            .map(|location| Failure::at(location, String::new()))
            .collect();
        if !on_server.is_empty() {
            self.report_new(Operation::PastesHereOnly, on_server);
        }
        let incident = self.new_incident();
        write_foreign_clipboard(&self.system_clipboard, incident, op, locations)
    }

    /// Builds and submits the actual [`ops::OpRequest`] — the tail end
    /// both `Self::start_paste`'s internal-clipboard path and
    /// `Message::ForeignPasteReady`'s foreign-clipboard path funnel
    /// through, so there is exactly one place an op is ever actually
    /// started from a paste (Stage 10), and one place it is refused while
    /// other file work runs: a foreign read is asynchronous, so work can
    /// have started since the person asked.
    pub(super) fn submit_paste_op(
        &mut self,
        kind: ops::OpKind,
        sources: Vec<Location>,
        dest_dir: Location,
    ) -> Task<Message> {
        if sources.is_empty() {
            return Task::none();
        }
        if self.file_work_busy() {
            let refused: Vec<(Location, VfsError)> = sources
                .into_iter()
                .map(|source| (source, file_work::busy()))
                .collect();
            let (operation, failures) = failures::op_failures(kind, &dest_dir, &refused);
            self.report_refusal(operation, failures);
            return Task::none();
        }
        self.note_work_start();
        let id = self.op_ids.alloc();
        self.incidents.begin_op(id);
        self.active_op = Some(ops::OpRequest::new(id, kind, sources, dest_dir));
        Task::none()
    }

    /// Pushes `entry` onto the undo stack and (re)seeds the undo toast
    /// from its label — every push call site in `src/app/` goes through
    /// this one method rather than touching `undo_stack`/`undo_toast`
    /// separately. An offer in the toast is for the top of the stack, and
    /// is replaced or taken away by the next push (see `App::undo_toast`).
    ///
    /// The returned task looks up which items the entry is about, so that
    /// undoing it later can't act on others that took their names.
    pub(super) fn push_undo(&mut self, entry: undo::UndoEntry) -> Task<Message> {
        let id = self.push_undo_step(entry.clone().into());
        Task::perform(undo::identify(entry), move |identities| {
            Message::UndoIdentified(id, identities)
        })
    }

    /// [`Self::push_undo`] for a step whose items were looked up before. One
    /// that no undo is offered for ([`undo::UndoEntry::can_be_undone`]) gets
    /// no toast; asked for with Ctrl+Z, it says why.
    fn push_undo_step(&mut self, step: undo::UndoStep) -> undo::StepId {
        self.undo_toast = step.can_be_undone().then(|| {
            let told = Told::offered(step.entry());
            ui::dialogs::undo_toast::Toast::new(told, std::time::Instant::now())
        });
        self.undo_stack.push(step)
    }

    /// Every undo request (shortcut, toast button) comes through here. The
    /// undo counts as file work until [`Self::handle_undo_finished`] is done.
    pub(super) fn start_undo(&mut self) -> Task<Message> {
        let (changed, told, undo) = self.undo_newest();
        Task::batch([told, self.hold_changing(changed, undo)])
    }

    /// Ctrl+Z / the undo toast's own "Undo" button: pops the most recent
    /// invertible entry and inverts it. Pops *before* the async `apply`
    /// call starts (see `undo::UndoStack::pop`'s doc comment — there is no
    /// redo to put a failed entry back for) and clears `undo_toast`
    /// unconditionally, since whatever it was showing is necessarily the
    /// entry just popped (`Self::push_undo`'s invariant).
    fn undo_newest(&mut self) -> (Changed, Task<Message>, Task<Message>) {
        // Undo moves files, so it waits for whatever else is moving or
        // removing them. An undo during a delete could put a file into the
        // folder being deleted, or swap names so the wrong file goes; one
        // during a bulk rename could pick the same temporary names. Checked
        // before popping, so the entry stays on the stack for a later try.
        let busy = self.file_work_busy();
        if busy && !self.undo_stack.is_empty() {
            let busy = VfsError::Other {
                message: tr!("error-op-busy"),
            };
            self.report_refusal(Operation::Undo, vec![Failure::new(OsString::new(), busy)]);
            return (Changed::default(), Task::none(), Task::none());
        }
        let Some(step) = self.undo_stack.pop_step() else {
            return (Changed::default(), Task::none(), Task::none());
        };
        self.undo_toast = None;
        // Taken now: the step is moved into the task.
        self.undoing = Some(Told::undone(step.entry()));
        let incident = self.new_incident();
        let changed = Changed::by_undo(step.entry());
        // The views stop trusting the names, as for the rename itself.
        let told = match step.bulk_rename() {
            Some((dir, moves)) => {
                self.unfinished_batch = Some(dir.clone());
                let started = skidbladnir::ui::dirview::Message::BulkRenameStarted(
                    dir.clone(),
                    moves.to_vec(),
                );
                self.tell_all_views(started)
            }
            None => Task::none(),
        };
        // Owned, because the future outlives this call.
        let trash = self.home_trash.clone();
        let undo = Task::perform(
            async move { undo::apply_step_in(step, trash.as_deref()).await },
            move |applied| Message::UndoFinished(incident, Box::new(applied)),
        );
        // `told` is apart: what is held must be the undo's own result.
        (changed, told, undo)
    }

    /// `Message::UndoFinished`: word a failure and write it to the log (the
    /// one place a failed undo is logged), say when a new file was kept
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
            partly,
            made_again,
            bulk_rename,
            trashed,
            renamed: _,
            log,
        } = applied;
        // Before the trash is read again: its disk may be known by this only.
        if let Some(id) = trashed {
            self.trash_view.note_trashed(&id);
        }
        self.undo_stack.recognise(&made_again);
        // Only a whole undo is said to be done: one that failed, or did a
        // part, has a notice of its own. An offer made since the undo started
        // is newer and stays.
        if let Some(told) = self.undoing.take()
            && result.is_ok()
            && self.undo_toast.is_none()
        {
            let now = std::time::Instant::now();
            self.undo_toast = Some(ui::dialogs::undo_toast::Toast::new(told, now));
        }
        match result {
            Ok(undo::Undone::Reverted) => {}
            Ok(undo::Undone::KeptInTrash(name)) => {
                // Shown in the failure band, like the "read-only copy"
                // notice; it words itself, so the cause is unused.
                let notice = Failure::new(name, String::new());
                self.report_failures(incident, Operation::UndoKeptInTrash, vec![notice]);
            }
            Err(err) => {
                eprintln!(
                    "skidbladnir: couldn't undo: {}",
                    log.as_deref().unwrap_or(&err)
                );
                let operation = if partly {
                    Operation::UndoPartly
                } else {
                    Operation::Undo
                };
                self.report_failures(
                    incident,
                    operation,
                    vec![Failure::new(OsString::new(), err)],
                );
            }
        }
        self.undo_stack.distrust(&unsettled);
        if let Some(step) = retry {
            self.push_undo_step(step);
        }
        let renamed = match bulk_rename {
            Some(dir) => self.bulk_rename_ended(dir),
            None => Task::none(),
        };
        Task::batch([renamed, self.reload_shown_trash()])
    }

    /// `Event::DeleteRequested`'s handling: submits a trash or delete op to
    /// the ops engine, so it gets the progress strip, Cancel and failure
    /// reporting copy and move already have.
    ///
    /// Capability-honest: items are trashed only when `mode` allows it and
    /// every item's backend claims `Caps::TRASH` (and is local, since the
    /// freedesktop trash is a local-filesystem concept); otherwise the op is
    /// a permanent delete, which asks first (`confirm_delete.rs`) unless
    /// `confirm-permanent-delete` is off. Refused with a worded notice while
    /// other file work runs, because a silently ignored Delete press looks
    /// like a bug.
    ///
    /// Every delete request comes through here. One that arrives while the
    /// question is up is dropped: nothing acts behind it, and the items it
    /// asks about must not change under the person reading it.
    ///
    /// The view is not edited optimistically: the local backend's
    /// `Caps::WATCH` stream reports the removals and the rows follow (see
    /// `DirectoryView::apply_watch_events`); a folder on a backend without
    /// `WATCH` is read again when the op ends (`reread.rs`).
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
        let busy = self.file_work_busy();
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
                    self.refuse_busy(operation, &locations);
                }
                return Task::none();
            }
        };
        self.submit_removal(kind, locations);
        Task::none()
    }

    /// Hands a trash or delete to the ops engine. The caller has already
    /// checked [`Self::file_work_busy`] and, for a delete, has its answer.
    pub(super) fn submit_removal(&mut self, kind: ops::OpKind, locations: Vec<Location>) {
        self.note_work_start();
        let id = self.op_ids.alloc();
        self.incidents.begin_op(id);
        let mut request = ops::OpRequest::removal(id, kind, locations);
        // `None` leaves the choice to the engine, which then finds that
        // there is no home folder and says so.
        if let Some(dir) = &self.home_trash {
            request = request.with_trash_root(dir.clone());
        }
        self.active_op = Some(request);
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
    /// Nothing to do, or other file work is running.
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

fn op_kind(op: ops::ClipboardOp) -> ops::OpKind {
    match op {
        ops::ClipboardOp::Copy => ops::OpKind::Copy,
        ops::ClipboardOp::Cut => ops::OpKind::Move,
    }
}

/// Runs a clearing of the system clipboard; a failure is only logged.
fn log_clipboard_error(
    clearing: impl Future<Output = Result<(), String>> + Send + 'static,
) -> Task<Message> {
    Task::perform(clearing, |result| {
        if let Err(err) = result {
            eprintln!("skidbladnir: couldn't clear the system clipboard: {err}");
        }
        Message::Noop
    })
}

/// `Event::CopyRequested`/`CutRequested`'s foreign-clipboard half (Stage
/// 10): writes `locations` to the Wayland clipboard alongside the
/// existing `self.clipboard.set_copy`/`set_cut` call that already updates
/// this app's *internal* clipboard. A failure
/// (most commonly: no Wayland compositor) is worded to stderr; this app's
/// own internal clipboard/paste already worked before this stage existed
/// and keeps working regardless of whether this succeeds.
fn write_foreign_clipboard(
    system_clipboard: &SystemClipboard,
    incident: Incident,
    op: ops::ClipboardOp,
    locations: Vec<Location>,
) -> Task<Message> {
    Task::perform(
        system_clipboard.write(op, locations),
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

/// The clipboard a new `App` uses. A test build gets one in memory: the real
/// one belongs to the person at the screen.
pub(super) fn system_clipboard() -> SystemClipboard {
    #[cfg(not(test))]
    let desktop = clipboard_interop::WaylandDesktop;
    #[cfg(test)]
    let desktop = clipboard_interop::MemoryDesktop::default();
    SystemClipboard::new(desktop)
}

#[cfg(test)]
mod tests {
    use clipboard_interop::{Desktop, MemoryDesktop, URI_LIST_MIME};
    use futures::StreamExt;
    use iced_test::runtime::{Action, task};
    use ui::dirview::{DeleteMode, Event};

    use super::*;
    use skidbladnir::{cli, config};

    /// An app on a clipboard the test can look at.
    struct Bench {
        app: App,
        desktop: MemoryDesktop,
    }

    impl Bench {
        fn new() -> Bench {
            Bench::on(MemoryDesktop::default())
        }

        /// A window on a clipboard that other windows may be on too.
        fn on(desktop: MemoryDesktop) -> Bench {
            let config = config::Config::default();
            let (mut app, _) = App::new(config, cli::Cli::default(), Default::default());
            app.system_clipboard = SystemClipboard::new(desktop.clone());
            Bench { app, desktop }
        }

        /// Handles `event` and everything that follows from it.
        async fn event(&mut self, event: Event) {
            let id = self.app.focused;
            let task = self.app.handle_directory_event(id, event);
            self.follow(task).await;
        }

        async fn follow(&mut self, task: Task<Message>) {
            let mut tasks = vec![task];
            while let Some(task) = tasks.pop() {
                let Some(mut actions) = task::into_stream(task) else {
                    continue;
                };
                while let Some(action) = actions.next().await {
                    if let Action::Output(message) = action {
                        tasks.push(self.app.update(message));
                    }
                }
            }
        }

        /// The newest notice, if any.
        fn told(&self) -> String {
            let notice = self.app.error_notice.notice();
            notice.map_or_else(String::new, |notice| notice.summary().headline.clone())
        }

        /// Pastes and returns the sources of the op that started, if any,
        /// as if it had finished.
        async fn paste(&mut self) -> Option<Vec<Location>> {
            let dest = Location::local("/nonexistent/dest");
            self.event(Event::PasteRequested(dest)).await;
            let request = self.app.active_op.take()?;
            Some(request.sources)
        }
    }

    #[tokio::test]
    async fn cut_items_are_pasted_once_here_and_nowhere_else() {
        for item in [
            Location::parse("sftp://me@host/nonexistent/x"),
            Location::local("/nonexistent/x"),
        ] {
            let mut bench = Bench::new();
            let items = vec![item.clone()];
            bench.event(Event::CutRequested(items.clone())).await;
            let offered = bench.desktop.contents(URI_LIST_MIME).is_some();
            assert_eq!(offered, item.is_local(), "{item}");
            assert_eq!(bench.paste().await, Some(items), "{item}");
            assert!(bench.desktop.types().unwrap().is_empty(), "{item}");
            assert_eq!(bench.paste().await, None, "{item}");
        }
    }

    #[tokio::test]
    async fn a_cut_replaced_on_the_clipboard_is_dropped_and_theirs_is_pasted() {
        let mut bench = Bench::new();
        let items = vec![Location::local("/nonexistent/x")];
        bench.event(Event::CutRequested(items)).await;
        copy_elsewhere(&bench.desktop);
        let theirs = vec![Location::local("/theirs")];
        assert_eq!(bench.paste().await, Some(theirs.clone()));
        assert!(bench.told().contains("wasn’t moved"), "{}", bench.told());
        assert_eq!(bench.paste().await, Some(theirs));
    }

    #[tokio::test]
    async fn copied_server_items_are_pasted_here_again_and_never_offered() {
        let mut bench = Bench::new();
        let items = vec![Location::parse("sftp://me@host/nonexistent/x")];
        bench.event(Event::CopyRequested(items.clone())).await;
        assert_eq!(bench.desktop.contents(URI_LIST_MIME), None);
        assert_eq!(bench.paste().await, Some(items.clone()));
        assert_eq!(bench.paste().await, Some(items));
    }

    /// A real file that a test may cut, move away and replace; the folder
    /// goes when this is dropped.
    struct Source(std::path::PathBuf);

    impl Source {
        fn new(test: &str) -> Source {
            let dir =
                std::env::temp_dir().join(format!("skidbladnir-cut-{test}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("a"), b"old").unwrap();
            Source(dir)
        }

        fn items(&self) -> Vec<Location> {
            vec![Location::local(self.0.join("a"))]
        }

        /// What a paste does to the source.
        fn moved_away(&self) {
            std::fs::rename(self.0.join("a"), self.0.join("moved")).unwrap();
        }

        fn new_file_under_the_old_name(&self) {
            std::fs::write(self.0.join("a"), b"new").unwrap();
        }
    }

    impl Drop for Source {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Two windows on one clipboard; the first has cut `source`'s file.
    async fn cut_in_one_of_two_windows(source: &Source) -> (Bench, Bench) {
        let mut a = Bench::new();
        let b = Bench::on(a.desktop.clone());
        a.event(Event::CutRequested(source.items())).await;
        (a, b)
    }

    fn copy_elsewhere(desktop: &MemoryDesktop) {
        let theirs = (URI_LIST_MIME.to_owned(), b"file:///theirs".to_vec());
        desktop.offer(vec![theirs]).unwrap();
    }

    #[tokio::test]
    async fn a_cut_pasted_in_another_window_is_moved_once() {
        let source = Source::new("other-window");
        let (mut a, mut b) = cut_in_one_of_two_windows(&source).await;
        assert_eq!(b.paste().await, Some(source.items()));
        source.moved_away();
        source.new_file_under_the_old_name();
        assert_eq!(b.paste().await, None);
        assert_eq!(a.paste().await, None);
        assert_eq!(a.paste().await, None);
    }

    #[tokio::test]
    async fn a_pasted_cut_stays_pasted_when_something_else_is_copied_after() {
        let source = Source::new("copied-after");
        let (mut a, mut b) = cut_in_one_of_two_windows(&source).await;
        assert_eq!(b.paste().await, Some(source.items()));
        source.moved_away();
        source.new_file_under_the_old_name();
        copy_elsewhere(&a.desktop);
        let theirs = vec![Location::local("/theirs")];
        assert_eq!(a.paste().await, Some(theirs));
    }

    #[tokio::test]
    async fn a_cut_another_program_pasted_and_cleared_is_not_moved_again() {
        let source = Source::new("cleared");
        let mut a = Bench::new();
        a.event(Event::CutRequested(source.items())).await;
        source.moved_away();
        source.new_file_under_the_old_name();
        a.desktop.clear().unwrap();
        assert_eq!(a.paste().await, None);
    }

    /// The other window's move may still be running, or waiting at a
    /// question, so the files being in place proves nothing.
    #[tokio::test]
    async fn a_cut_another_window_is_still_moving_is_not_moved_too() {
        let source = Source::new("still-moving");
        let (mut a, mut b) = cut_in_one_of_two_windows(&source).await;
        assert_eq!(b.paste().await, Some(source.items()));
        copy_elsewhere(&a.desktop);
        let theirs = vec![Location::local("/theirs")];
        assert_eq!(a.paste().await, Some(theirs));
    }

    /// An undo puts the very same file back.
    #[tokio::test]
    async fn a_cut_whose_move_was_undone_is_not_moved_again() {
        let source = Source::new("undone");
        let (mut a, mut b) = cut_in_one_of_two_windows(&source).await;
        assert_eq!(b.paste().await, Some(source.items()));
        source.moved_away();
        std::fs::rename(source.0.join("moved"), source.0.join("a")).unwrap();
        a.desktop.clear().unwrap();
        assert_eq!(a.paste().await, None);
        assert!(a.told().contains("wasn’t moved"), "{}", a.told());
    }

    /// A clipboard that can be made unreadable.
    #[derive(Clone, Default)]
    struct Flaky(MemoryDesktop, std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl Desktop for Flaky {
        fn types(&self) -> Result<Vec<String>, String> {
            if self.1.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("no answer".to_owned());
            }
            self.0.types()
        }

        fn contents(&self, mime: &str) -> Option<Vec<u8>> {
            self.0.contents(mime)
        }

        fn offer(&self, sources: clipboard_interop::Entry) -> Result<(), String> {
            self.0.offer(sources)
        }

        fn clear(&self) -> Result<(), String> {
            self.0.clear()
        }
    }

    #[tokio::test]
    async fn an_unreadable_clipboard_moves_nothing_and_keeps_the_cut() {
        let desktop = Flaky::default();
        let mut bench = Bench::new();
        bench.app.system_clipboard = SystemClipboard::new(desktop.clone());
        let items = vec![Location::local("/nonexistent/x")];
        bench.event(Event::CutRequested(items.clone())).await;

        desktop.1.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(bench.paste().await, None);
        assert!(bench.told().contains("can’t be read"), "{}", bench.told());

        desktop.1.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(bench.paste().await, Some(items));
    }

    #[tokio::test]
    async fn an_answer_about_an_older_cut_is_dropped() {
        let mut bench = Bench::new();
        let dest = Location::local("/nonexistent/dest");
        bench
            .event(Event::CutRequested(vec![Location::local("/nonexistent/x")]))
            .await;
        let checking = bench.app.start_paste(dest);
        let mut actions = task::into_stream(checking).expect("a check");
        let Some(Action::Output(answer)) = actions.next().await else {
            panic!("no answer");
        };
        let newer = vec![Location::local("/nonexistent/y")];
        bench.event(Event::CutRequested(newer.clone())).await;

        let task = bench.app.update(answer);

        assert!(bench.app.active_op.is_none());
        bench.follow(task).await;
        assert!(bench.app.active_op.is_none());
        assert_eq!(bench.app.clipboard.locations(), newer);
    }

    fn cut_elsewhere(desktop: &MemoryDesktop, uris: &str) {
        let body = format!("cut\n{uris}").into_bytes();
        let mime = clipboard_interop::GNOME_COPIED_FILES_MIME.to_owned();
        desktop.offer(vec![(mime, body)]).unwrap();
    }

    #[tokio::test]
    async fn addresses_that_are_not_local_files_are_reported_not_dropped() {
        let mut bench = Bench::new();
        cut_elsewhere(&bench.desktop, "file:///a\nsftp://h/b\nsftp://h/c");
        assert_eq!(bench.paste().await, Some(vec![Location::local("/a")]));
        assert!(bench.told().contains("2 items"), "{}", bench.told());

        let mut bench = Bench::new();
        cut_elsewhere(&bench.desktop, "sftp://h/b");
        assert_eq!(bench.paste().await, None);
        assert!(bench.told().contains("wasn’t pasted"), "{}", bench.told());
        assert!(!bench.desktop.types().unwrap().is_empty(), "nothing taken");
    }

    #[tokio::test]
    async fn another_programs_cut_is_taken_off_the_clipboard_and_its_copy_is_not() {
        for (verb, stays) in [("cut", false), ("copy", true)] {
            let mut bench = Bench::new();
            let body = format!("{verb}\nfile:///theirs").into_bytes();
            let mime = clipboard_interop::GNOME_COPIED_FILES_MIME.to_owned();
            bench.desktop.offer(vec![(mime, body)]).unwrap();
            let theirs = Some(vec![Location::local("/theirs")]);
            assert_eq!(bench.paste().await, theirs, "{verb}");
            assert_eq!(bench.paste().await, theirs.filter(|_| stays), "{verb}");
        }
    }

    #[tokio::test]
    async fn a_refused_paste_leaves_another_windows_cut_to_paste() {
        let source = Source::new("refused");
        let (_a, mut b) = cut_in_one_of_two_windows(&source).await;
        let work = super::super::test_support::other_work(&mut b.app);
        assert_eq!(b.paste().await, None);
        drop(work);
        assert_eq!(b.paste().await, Some(source.items()));
    }

    #[tokio::test]
    async fn two_quick_pastes_of_another_windows_cut_move_it_once() {
        let source = Source::new("quick");
        let (_a, mut b) = cut_in_one_of_two_windows(&source).await;
        let dest = Location::local("/nonexistent/dest");
        // Both reads are done before either is acted on.
        let first = b.app.start_paste(dest.clone());
        let second = b.app.start_paste(dest);
        let mut read = Vec::new();
        for task in [first, second] {
            let mut actions = task::into_stream(task).expect("a read");
            while let Some(action) = actions.next().await {
                if let Action::Output(message) = action {
                    read.push(message);
                }
            }
        }
        let mut moves = 0;
        for message in read {
            let task = b.app.update(message);
            moves += usize::from(b.app.active_op.take().is_some());
            b.follow(task).await;
        }
        assert_eq!(moves, 1);
    }

    #[tokio::test]
    async fn copying_or_cutting_server_items_says_they_paste_only_here() {
        let server = Location::parse("sftp://me@host/nonexistent/x");
        let local = Location::local("/nonexistent/y");
        for (items, told) in [
            (vec![server.clone()], true),
            (vec![local.clone(), server], true),
            (vec![local], false),
        ] {
            for cut in [false, true] {
                let mut bench = Bench::new();
                let event = if cut {
                    Event::CutRequested(items.clone())
                } else {
                    Event::CopyRequested(items.clone())
                };
                bench.event(event).await;
                let notice = bench.app.error_notice.notice();
                assert_eq!(notice.is_some(), told, "{items:?}");
                if let Some(notice) = notice {
                    let headline = &notice.summary().headline;
                    assert!(
                        headline.contains("only be pasted in this window"),
                        "{headline}"
                    );
                }
            }
        }
    }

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
