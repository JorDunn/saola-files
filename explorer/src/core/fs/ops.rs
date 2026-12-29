//! The async copy/move op engine (Stage 8) and the in-app clipboard it
//! serves — both live in one file because a paste is exactly "read the
//! clipboard, submit an op", and the two have no other consumers to
//! justify a second module boundary yet.
//!
//! **Engine shape.** [`run`] is the whole entry point: synchronous, like
//! [`crate::core::vfs::Backend::watch`] — it spawns a detached tokio task
//! (`execute`) and returns the event side of a bounded
//! `futures::channel::mpsc` immediately. `core/` stays iced-free (CLAUDE.md),
//! so this returns a plain `BoxStream<'static, OpEvent>`, the same shape
//! `Backend::watch`/`core::udisks::MountsSource::watch` already established;
//! wrapping that into an `iced::Subscription` is `ui::dialogs::progress`'s
//! job, one layer up (mirrors `ui::dirview::watch`/`ui::sidebar`'s
//! `mounts_stream`).
//!
//! **Cancel.** [`OpRequest`] carries an `Arc<AtomicBool>` the caller flips
//! via [`OpRequest::cancel`]; `execute`'s copy loop checks it on every raw
//! chunk read from the source (not just every re-chunked write), so a
//! cancel lands within one source-backend chunk of being requested, not
//! one whole file. `OpRequest` implements `Hash` by `id` alone (see its
//! doc comment) so it can serve as a `Subscription::run_with` identity —
//! the `Arc<AtomicBool>` has no meaningful hash and the `id` alone is
//! already a stronger identity than the rest of the fields combined.
//!
//! **What a cancelled op reports** is worked out from what was done, never
//! from the flag alone: [`OpEvent::Cancelled`] only when something was left
//! undone. A Cancel that arrives when the last item is already being finished
//! changes nothing, and the op ends in [`OpEvent::Finished`]. So the flag is
//! looked at only where there is work still to do.
//!
//! One phase finishes whatever the flag says. A folder moved by copying (to
//! another disk, say) loses its originals once all of it is copied
//! (`ExecContext::remove_moved`); stopping half-way would leave two partial
//! trees. Other sources after it are still cancelled.
//!
//! **Conflict prompts** use the capacity-1 reply-channel pattern CLAUDE.md
//! names (capture's `DaemonEvent::BeginRegion`/`RegionOutcome` — see that
//! file's doc comment): `execute` builds a fresh one-shot-shaped
//! `mpsc::channel(1)` per conflict, sends the receiving half's `Sender` out
//! on the *same* bounded event channel as an `OpEvent::Conflict { reply,
//! .. }`, then `.await`s the reply. The UI (`ui::dialogs::conflict`) stores
//! that `Sender` in app state the moment the event arrives and
//! `try_send`s the human's choice back down it once they click a button —
//! exactly the shape `main.rs::App::handle_directory_event`'s sibling
//! `overlay_reply` field takes in capture, just renamed for this domain.
//!
//! **Same-backend rename fast path.** A `Move` whose source and
//! destination share a backend (`scheme` + `authority`) and whose backend
//! claims `Caps::RENAME_IN_PLACE` tries `Backend::rename_noreplace`
//! directly, no streaming at all. Failure (a taken name, or the classic
//! cross-filesystem `EXDEV`, surfaced by the backend as an ordinary
//! [`VfsError`] like any other I/O failure) falls through to the generic
//! path uniformly — this *is* "replaces EXDEV special-casing" (PLAN.md's own
//! wording): nothing here inspects an `io::ErrorKind` to decide, the
//! engine just tries the fast path and accepts whatever the generic path
//! would have done anyway if it doesn't work out.
//!
//! **A Move never replaces anything without an Overwrite answer.** The fast
//! path can't (it is a no-replace rename), so a taken name always reaches
//! the generic path, which raises the same conflicts as a Copy and merges a
//! folder into an existing folder by the same rules. That path still
//! prefers a rename over copying for each item it settles
//! (`ExecContext::rename_moves`): an Overwrite then renames the source over
//! the old file in one step. If that can't be done because the two are on
//! different filesystems, or the backend's rename doesn't replace, it is the
//! same safe copy as a Copy's Overwrite ([`replace_file`]); any other
//! failure is reported with both files untouched.
//!
//! **A Move removes only what it copied.** Each file is looked at just before
//! it is read and again just before it is removed
//! (`ExecContext::remove_original`). One that changed or was replaced in
//! between stays, and is reported. The look and the removal are two calls, so a
//! change in between them is not seen. The copy reads by path, so right after
//! it the path has to still lead to the file that was looked at; a folder on
//! the way that is swapped for a link and back again within that time is not
//! seen.
//!
//! **What is made private stays.** An original that lost access for group or
//! others after it was copied is not removed, and its copy is closed as far
//! (`ExecContext::close_copy`; not a folder that was merged into, and not
//! where modes can't be set, which the notice says). That holds for a folder
//! and all that is still in it, which is looked at before anything is removed
//! from it (`ExecContext::made_private_around`). On a disk it is looked at
//! again for each item; on a server only that once. A folder above the picked
//! items is not looked at.
//!
//! **Removing from open folders.** Which folder each picked item is in is noted
//! before a delete, a Move or a move to the trash changes anything, and the one
//! of the current item is held open ([`chain`]). A delete and the removal of a
//! Move's originals are made from it. An item whose path leads to another folder
//! by its turn is refused.
//!
//! A Move reads and renames by path, so it first checks that the path of each
//! item and the held folder show the same one (`ExecContext::check_held`), and
//! again after a question was open. A swap between that check and the act is
//! not seen. If a folder is swapped and swapped back while a file is copied,
//! the original can be removed while the copy holds the other file's contents.
//! The destination is written by path: a folder swapped for a link there is
//! followed, by Overwrite too. A move to the trash checks the folder of each
//! item and then goes by path. On a server there are no open folders, and
//! everything goes by path.
//!
//! **A folder is never copied or moved into itself**, or into a folder inside
//! it: the copy would keep finding, and copying, what it had just written.
//! Two checks, both asking [`Backend::is_inside`] so that a symlink leading
//! back is seen. `execute` drops such a source, with a worded failure, before
//! anything is written; the other sources go on. `ExecContext::copy_dir`
//! checks again before it merges into something that already exists, the one
//! other way back into the source. (A fast-path Move needs no check: a rename
//! into itself is an error that changes nothing, and lands in the first.)
//!
//! **Copying a folder into the folder it is already in** makes a copy beside
//! it, `name (copy)`, without asking (`ExecContext::make_folder_beside`).
//!
//! **Links.** A symlink that leads to a folder, or nowhere, is copied as a
//! link with the same target; one that leads to a file is copied as that
//! file. An op built with [`OpRequest::contents_only`] never makes links.
//!
//! **Nothing is ever written through a link at the destination.** A source
//! decides where the links it holds lead, so one copied earlier could send a
//! later copy anywhere. When a folder meets a link the person decides, for
//! that link, between Merge, Overwrite and Cancel (see [`links`]). An "apply
//! to all" for ordinary conflicts never answers that. A file replaces a link,
//! never what it leads to.
//!
//! **Trees that are too deep.** The scan before a copy, move or delete refuses
//! a source nested deeper than [`MAX_WALK_DEPTH`], or with paths too long for
//! the system, before anything changes. Meeting the depth limit later (the
//! tree grew, or a server lies) ends that source with the same error. (A
//! server's own limit on paths is not known here, so a delete there can meet
//! it part way: that item is reported and the rest is deleted.) A Move
//! that copies a folder removes nothing from it until all of it is copied,
//! so its source is still whole then. (On one disk, items it could rename
//! have already moved, each in one piece.) No walk here calls itself: depth
//! costs memory, not stack.
//!
//! **What a Move moved** is written down as it happens
//! (`ExecContext::record`) and sent in [`OpEvent::Moved`] just before the
//! last event, whatever that is: after a Cancel or a failure too, the undo
//! has to know which items are at their new place.
//!
//! **Deletes and trashing** ([`OpKind::Trash`], [`OpKind::Delete`]) run
//! through the same engine, so they get the same progress strip, Cancel and
//! failure reporting as copy and move. They have no destination: the
//! request is built with [`OpRequest::removal`]. See `execute_removal`.
//!
//! - *Trash* moves each top-level source into the freedesktop trash with one
//!   `rename`, announces it with [`OpEvent::Trashed`] (the app turns that
//!   into the same undo entry the old fire-and-forget path pushed), and
//!   counts one item per source.
//! - *Delete* walks the tree depth-first, removing children before their
//!   directory, one `Backend::remove` per item. That is what makes a
//!   non-empty remote folder deletable (SFTP `rmdir` refuses a directory
//!   with contents), and it is why progress can count items. A symlink is
//!   an item: it is unlinked, never followed, so a link to a directory
//!   deletes the link and leaves the directory alone.
//!   Where the backend can hold folders open, each of those removals is made
//!   in an open folder and not by a full path (see `remove_tree` for what that
//!   does and doesn't stop).
//! - A failing item is recorded and the walk carries on; a directory whose
//!   contents did not all go is left alone (its error is already recorded).
//!   Cancel stops before the next removal and reports nothing as failed.
//!
//! **What this stage does not build.** No queue of multiple concurrent
//! ops — `ui::dialogs::progress`'s "ops strip" shows at most one running
//! op, and `App` tracks `active_op: Option<OpRequest>`. No undo — Stage 10
//! (see the Stage 8 handoff's notes for what it needs to hook here). No
//! foreign-clipboard interop (reading/writing
//! `x-special/gnome-copied-files`-style data another app put on the
//! desktop clipboard) — also Stage 10, per PLAN.md's own wording; `Clipboard`
//! here is the internal `{op, locations}` model CLAUDE.md calls
//! authoritative.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use futures::channel::mpsc;
use futures::sink::SinkExt;
use futures::stream::{BoxStream, StreamExt};

use self::modes::{NewMode, Unset, UnsetModes, is_more_open, narrowed, new_mode, set_mode};
use crate::core::fs::entry::{EntryKind, FileEntry};
use crate::core::fs::move_record::{MoveRecord, MoveStep, RemovedFolder};
use crate::core::fs::trash::{self, TrashId};
use crate::core::fs::{MAX_WALK_DEPTH, PATH_MAX};
use crate::core::vfs::{Backend, Caps, FileId, LinkTarget, Location, VfsError, WriteOptions};

mod chain;
mod links;
pub(in crate::core::fs) mod modes;
mod picked;
mod times;

use chain::{Chain, Holders, folder_moved};
pub use links::{LinkChoice, LinkConflict, LinkDecision, MergeOffer};
use picked::Picked;

/// Chunk size the engine re-batches a backend's own read-stream chunks
/// into before handing them to the destination's write sink — PLAN.md's
/// explicit "1 MiB chunks", independent of whatever chunk size the source
/// backend's `read()` happens to produce (`modules::local`'s is 64 KiB).
const COPY_CHUNK_BYTES: usize = 1024 * 1024;

/// Bound on the engine's own progress/conflict event bridge — CLAUDE.md's
/// bounded-channel rule, same posture as `modules::local`'s
/// `WATCH_CHANNEL_CAPACITY`.
const EVENT_CHANNEL_CAPACITY: usize = 64;

/// Identifies one submitted op. Newtype over `u64` rather than a bare
/// integer purely so `OpRequest`'s `Hash` impl (and any future map keyed by
/// this) reads as "an op id", not "some number".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpId(u64);

/// Monotonic [`OpId`] allocator — `App` owns exactly one, the same "one
/// shared counter, never per-view" posture as `mime_db`/`apps_db`.
#[derive(Debug, Default)]
pub struct OpIdSource(u64);

impl OpIdSource {
    /// Named `alloc`, not `next` — clippy (rightly) flags `next` on a type
    /// that isn't an `Iterator` as easy to confuse with one.
    pub fn alloc(&mut self) -> OpId {
        self.0 += 1;
        OpId(self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Copy,
    Move,
    /// Move each source into the trash. Local items only (`Caps::TRASH`).
    Trash,
    /// Remove each source and everything under it, for good.
    Delete,
}

/// One submitted copy/move job: `sources` (top-level items only — trees are
/// walked internally) into `dest_dir`. `Clone` so the UI can hand a
/// `&OpRequest` to both `ui::dialogs::progress::subscription` (which needs
/// an owned copy for `Subscription::run_with`'s `Data`) and keep its own
/// copy in `App` state to expose `Self::cancel` from a Cancel button.
#[derive(Clone)]
pub struct OpRequest {
    pub id: OpId,
    pub kind: OpKind,
    pub sources: Vec<Location>,
    /// Where copies and moves land. For [`OpKind::Trash`] and
    /// [`OpKind::Delete`] there is no destination; [`OpRequest::removal`]
    /// puts the folder the first source lives in here, and nothing reads it.
    pub dest_dir: Location,
    cancel: Arc<AtomicBool>,
    /// Which trash [`OpKind::Trash`] moves into. `None` means the user's
    /// real trash, resolved from the environment by `core::fs::trash`;
    /// tests pass a temp directory so they never touch it.
    trash_root: Option<PathBuf>,
    /// See [`OpRequest::contents_only`].
    contents_only: bool,
}

impl OpRequest {
    pub fn new(id: OpId, kind: OpKind, sources: Vec<Location>, dest_dir: Location) -> Self {
        OpRequest {
            id,
            kind,
            sources,
            dest_dir,
            cancel: Arc::new(AtomicBool::new(false)),
            trash_root: None,
            contents_only: false,
        }
    }

    /// Never create a link: one that doesn't lead to a file is an error. For
    /// a download that is about to be opened, where a link made from a
    /// server's answer would lead to a file on this computer instead.
    pub fn contents_only(mut self) -> Self {
        self.contents_only = true;
        self
    }

    /// A [`OpKind::Trash`] or [`OpKind::Delete`] request: no destination.
    pub fn removal(id: OpId, kind: OpKind, sources: Vec<Location>) -> Self {
        let dest_dir = sources
            .first()
            .and_then(Location::parent)
            .or_else(|| sources.first().cloned())
            .unwrap_or_else(|| Location::local("/"));
        OpRequest::new(id, kind, sources, dest_dir)
    }

    /// Trash into `root` (a freedesktop trash directory) instead of the
    /// user's own. Argument-taking so tests never read the environment.
    pub fn with_trash_root(mut self, root: PathBuf) -> Self {
        self.trash_root = Some(root);
        self
    }

    /// True for the kinds that remove their sources rather than write a
    /// destination.
    pub fn is_removal(&self) -> bool {
        matches!(self.kind, OpKind::Trash | OpKind::Delete)
    }

    /// Requests cancellation. Fire-and-forget: the engine notices on its
    /// next chunk-boundary check and says so on its own event stream (see
    /// [`OpEvent::Cancelled`]) — there is nothing to await here.
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Whether [`Self::request_cancel`] was called. The op may still have
    /// reached its end before it noticed.
    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// Manual `Hash`, by `id` alone. `Subscription::run_with` requires `Data:
/// Hash` to tell subscriptions apart across re-renders (see
/// `ui::dialogs::progress::subscription`'s doc comment) — `id` is already a
/// stronger identity than `sources`/`dest_dir`/`kind` combined (two
/// identical-looking copies started back to back must still count as two
/// different subscriptions), and `Arc<AtomicBool>` has no meaningful hash
/// to contribute anyway.
impl std::hash::Hash for OpRequest {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

/// A file/dir a copy or move is about to overwrite. `dest` already exists;
/// `source` is what's trying to land there.
#[derive(Debug, Clone)]
pub struct Conflict {
    pub source: Location,
    pub dest: Location,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictChoice {
    Overwrite,
    Skip,
    /// Keep both: copy to a uniquified name instead of `dest`
    /// (`unique_rename_dest`).
    RenameCopy,
}

/// What comes back down a [`OpEvent::Conflict`]'s `reply` channel.
#[derive(Debug, Clone, Copy)]
pub struct ConflictDecision {
    pub choice: ConflictChoice,
    /// Apply `choice` to every remaining conflict in this op without
    /// prompting again.
    pub apply_to_all: bool,
}

/// One thing the engine tells the UI about a running op. `Clone` so
/// [`send_event`]'s full-channel retry loop can re-offer the same value.
#[derive(Debug, Clone)]
pub enum OpEvent {
    /// The totals a progress bar needs — from a best-effort pre-scan (see
    /// `count_tree`'s doc comment on why it's allowed to undercount).
    Started {
        files_total: usize,
        bytes_total: u64,
    },
    /// A file's stream copy is about to start.
    FileStarted { name: OsString },
    /// Cumulative totals so far — the UI replaces its whole progress
    /// readout with this, never accumulates deltas itself.
    Progress { files_done: usize, bytes_done: u64 },
    /// A Move has copied a folder and is removing the originals, `done` of
    /// `total` so far. The next [`OpEvent::Progress`] ends this phase.
    /// `more` says whether other sources wait behind this one, which is all
    /// a Cancel can still stop.
    Removing {
        done: usize,
        total: usize,
        more: bool,
    },
    /// A trash op moved `original` into the trash; `id` is what restores it.
    /// The app turns this into an undo entry.
    Trashed { original: Location, id: TrashId },
    /// What a Move did, for undo. Sent once, just before the last event, and
    /// only when something was moved.
    Moved(MoveRecord),
    /// `dest` already exists; the UI must answer via `reply` before the
    /// engine proceeds past this item. `reply` is a fresh capacity-1
    /// channel per conflict (CLAUDE.md's blocking-prompt pattern) — see the
    /// module doc comment.
    Conflict {
        conflict: Conflict,
        reply: mpsc::Sender<ConflictDecision>,
    },
    /// The same for a folder that meets a link, which has its own answers.
    LinkConflict {
        conflict: LinkConflict,
        reply: mpsc::Sender<LinkDecision>,
    },
    /// The op is over: it ran to completion (possibly with per-item errors,
    /// e.g. one unreadable file in a large tree), or it was cancelled after
    /// something had already failed. With `errors` and
    /// [`OpRequest::cancel_requested`], the items not in `errors` may
    /// therefore not have been reached.
    Finished {
        errors: Vec<(Location, VfsError)>,
        /// Failures beyond `errors` (a removal keeps only the first few
        /// in full); counted so the notice headline stays right.
        omitted: usize,
    },
    /// The op stopped early because `OpRequest::request_cancel` was called,
    /// or because nobody was listening on a *must-deliver* event anymore
    /// (the progress UI was torn down mid-conflict-prompt — see
    /// `send_event`'s doc comment) and continuing unattended would be
    /// worse than stopping. Only when nothing had failed by then; otherwise
    /// it ends in `Finished`, so the errors are not lost.
    Cancelled,
    /// Sent just before `Finished` when the cancel did leave something
    /// undone, so the app can say so beside the errors.
    CancelledWithErrors,
}

/// Runs `request` and returns its event stream. Spawns a detached tokio
/// task immediately (like `Backend::watch`, this function itself never
/// `.await`s) — the returned stream is what governs how long the caller
/// cares to keep listening; dropping it doesn't stop the underlying copy
/// (there is no way to un-write bytes already in flight), only the
/// `request.cancel` flag does that, checked at the next chunk boundary.
pub fn run(request: &OpRequest) -> BoxStream<'static, OpEvent> {
    let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    let resolve = Arc::new(crate::modules::resolve);
    tokio::spawn(execute(request.clone(), tx, resolve));
    always_ending(rx.boxed(), request.sources.clone())
}

/// [`run`] with the backends handed in, for a backend module's tests.
#[cfg(all(test, feature = "sftp"))]
pub(crate) fn run_with(
    request: &OpRequest,
    resolve: impl Fn(&Location) -> Option<Box<dyn Backend>> + Send + Sync + 'static,
) -> BoxStream<'static, OpEvent> {
    let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    tokio::spawn(execute(request.clone(), tx, Arc::new(resolve)));
    always_ending(rx.boxed(), request.sources.clone())
}

/// `events`, with a last event added if they stop without one. That happens
/// only when the task sending them panicked; without this the app would wait
/// for the operation for ever and refuse all other file work.
fn always_ending(
    events: BoxStream<'static, OpEvent>,
    sources: Vec<Location>,
) -> BoxStream<'static, OpEvent> {
    // `unfold` hands its state from one step to the next; returning `None`
    // ends the stream.
    futures::stream::unfold(
        (events, sources, false),
        |(mut events, sources, ended)| async move {
            if ended {
                return None;
            }
            if let Some(event) = events.next().await {
                let ended = matches!(event, OpEvent::Finished { .. } | OpEvent::Cancelled);
                return Some((event, (events, sources, ended)));
            }
            // Every source is reported: which ones were done is not known,
            // so none may be offered for undo.
            let stopped = VfsError::Other {
                message: crate::tr!("op-stopped"),
            };
            let errors = sources
                .into_iter()
                .map(|source| (source, stopped.clone()))
                .collect();
            let last = OpEvent::Finished { errors, omitted: 0 };
            Some((last, (events, Vec::new(), true)))
        },
    )
    .boxed()
}

// ── The in-app clipboard ────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardOp {
    Copy,
    Cut,
}

/// The file manager's own internal clipboard — CLAUDE.md: "internal `{op:
/// Copy|Cut, locations}` is authoritative". This is *not* the desktop
/// clipboard (no `wl-clipboard`/MIME-type interop): reading/writing a
/// foreign app's `x-special/gnome-copied-files`-shaped clipboard data is
/// Stage 10's job, deliberately deferred — see the Stage 8 handoff.
#[derive(Debug, Clone, Default)]
pub struct Clipboard {
    op: Option<ClipboardOp>,
    locations: Vec<Location>,
    /// Moves on with every new content, so that work which looked at older
    /// content can tell.
    serial: u64,
}

impl Clipboard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_copy(&mut self, locations: Vec<Location>) {
        self.renew();
        self.op = Some(ClipboardOp::Copy);
        self.locations = locations;
    }

    pub fn set_cut(&mut self, locations: Vec<Location>) {
        self.renew();
        self.op = Some(ClipboardOp::Cut);
        self.locations = locations;
    }

    pub fn op(&self) -> Option<ClipboardOp> {
        self.op
    }

    pub fn locations(&self) -> &[Location] {
        &self.locations
    }

    pub fn is_empty(&self) -> bool {
        self.locations.is_empty()
    }

    /// After a Cut's contents are handed off to a submitted move op — a
    /// second, later paste of the same "cut" selection would be pasting
    /// files that (once the move finishes) no longer exist at their old
    /// location, which is confusing, not useful. A Copy's clipboard is
    /// deliberately *not* cleared anywhere (there is no call to this after
    /// a copy paste): pasting the same copied selection repeatedly is
    /// ordinary, expected behavior every mainstream file manager supports.
    pub fn clear(&mut self) {
        self.renew();
        self.op = None;
        self.locations.clear();
    }

    pub fn serial(&self) -> u64 {
        self.serial
    }

    fn renew(&mut self) {
        self.serial += 1;
    }
}

// ── Engine internals ────────────────────────────────────────────────────

fn same_backend(a: &Location, b: &Location) -> bool {
    a.scheme == b.scheme && a.authority == b.authority
}

/// Finds the backend for a location. `run` passes `modules::resolve`; a test
/// passes one that hands back its own backend.
type Resolve = Arc<dyn Fn(&Location) -> Option<Box<dyn Backend>> + Send + Sync>;

/// Whether a rename with this result may have put something at its new name:
/// it did, or its answer may have been lost. The errors named here are answers
/// that say nothing was done.
fn may_have_arrived(renamed: &Result<(), VfsError>) -> bool {
    !matches!(
        renamed,
        Err(VfsError::AlreadyExists { .. }
            | VfsError::CrossDevice { .. }
            | VfsError::NotFound { .. }
            | VfsError::NotADirectory { .. }
            | VfsError::IsADirectory { .. }
            | VfsError::PermissionDenied { .. })
    )
}

/// [`Picked::real`], with the folder noted for `source` known under that
/// spelling too.
fn where_picked(
    picked: &Picked,
    holders: &mut Holders,
    source: &Location,
) -> Result<Location, VfsError> {
    let real = picked.real(source)?;
    if real != *source
        && let (Some(spelled), Some(folder)) = (source.parent(), real.parent())
    {
        holders.respell(&spelled, &folder);
    }
    Ok(real)
}

async fn execute(request: OpRequest, mut tx: mpsc::Sender<OpEvent>, resolve: Resolve) {
    if request.is_removal() {
        execute_removal(request, tx, &|location: &Location| resolve(location)).await;
        return;
    }
    let is_move = request.kind == OpKind::Move;

    // ── Fast path: same-backend rename, tried per top-level source ──────
    let mut remaining: Vec<Location> = Vec::with_capacity(request.sources.len());
    let mut record = MoveRecord::default();
    let mut real_names = links::RealNames::default();
    let mut errors = Vec::new();
    // For a Move: which folder each picked item is in, before anything is
    // changed ([`Holders`]).
    let mut holders = Holders::default();
    if is_move {
        for source in &request.sources {
            if let Some(backend) = resolve(source)
                && let Ok((parent, _)) = parent_and_name(source)
            {
                // A failure is kept and told when the item's turn comes.
                let _ = holders.note(backend.as_ref(), &parent).await;
            }
        }
    }
    // Where each picked item really is, before anything is changed.
    let names = links::RealNames::of(&request.sources, &request.dest_dir, &resolve).await;
    let picked = Picked::new(&request.sources, &request.dest_dir, &names);
    if is_move {
        real_names = names;
        record.set_destination(request.dest_dir.clone());
        for source in request.sources {
            // Cut and pasted into the folder it is already in: it is where
            // it was asked to go, so there is nothing to move or to ask.
            if source.parent().as_ref() == Some(&request.dest_dir) {
                continue;
            }
            let fast = same_backend(&source, &request.dest_dir)
                .then(|| resolve(&request.dest_dir))
                .flatten()
                .filter(|backend| backend.caps().contains(Caps::RENAME_IN_PLACE));
            let Some(backend) = fast else {
                remaining.push(source);
                continue;
            };
            let Some(name) = source.path.file_name().map(OsString::from) else {
                continue;
            };
            let dest = request.dest_dir.join(&name);
            // Not what arrived at its place since it was picked.
            let picked_as = source;
            let source = match where_picked(&picked, &mut holders, &picked_as) {
                Ok(real) => real,
                Err(err) => {
                    errors.push((picked_as, err));
                    continue;
                }
            };
            // The rename goes by path: not from a folder that was swapped
            // for another since the start.
            if let Some(parent) = source.parent()
                && let Err(err) = holders.still_there(backend.as_ref(), &parent).await
            {
                errors.push((picked_as, err));
                continue;
            }
            // Any failure — a taken name and cross-device EXDEV included —
            // falls through to the generic path below, which prompts for a
            // taken name; see the module doc comment.
            if backend.rename_noreplace(&source, &dest).await.is_err() {
                remaining.push(picked_as);
            } else {
                let from = source.clone();
                let id = backend.identity(&dest).await.ok().flatten();
                record.push(MoveStep::Renamed { from, to: dest, id });
                record.end_item(picked_as);
            }
        }
    } else {
        remaining = request.sources;
    }

    if remaining.is_empty() {
        real_names.settle(&mut record, &resolve, false).await;
        send_record(&mut tx, record).await;
        send_event(&mut tx, OpEvent::Finished { errors, omitted: 0 }).await;
        return;
    }

    let dest_dir = request.dest_dir;
    let Some(dest_backend) = resolve(&dest_dir) else {
        let err = VfsError::Other {
            message: crate::tr!("error-no-backend", scheme = dest_dir.scheme.as_str()),
        };
        real_names.settle(&mut record, &resolve, false).await;
        send_record(&mut tx, record).await;
        errors.push((dest_dir.clone(), err));
        send_event(&mut tx, OpEvent::Finished { errors, omitted: 0 }).await;
        return;
    };

    // Before the first write: folders going into themselves, and trees
    // beyond what can be walked.
    let (mut files_total, mut bytes_total) = (0, 0);
    let mut accepted = Vec::with_capacity(remaining.len());
    for source in remaining {
        // Looked at where it will be walked: the first renames may have taken
        // a name that its path goes through.
        let real = match picked.real(&source) {
            Ok(real) => real,
            Err(err) => {
                errors.push((source, err));
                continue;
            }
        };
        match refuse_into_itself(dest_backend.as_ref(), is_move, &real, &dest_dir).await {
            Some(err) => errors.push((source, err)),
            None => {
                let dest = real.path.file_name().map(|name| dest_dir.join(name));
                match count_tree(&resolve, &real, dest.as_ref(), &request.cancel).await {
                    Ok(size) => {
                        files_total += size.files;
                        bytes_total += size.bytes;
                        accepted.push(source);
                    }
                    Err(err) => errors.push((source, err)),
                }
            }
        }
    }

    if !send_event(
        &mut tx,
        OpEvent::Started {
            files_total,
            bytes_total,
        },
    )
    .await
    {
        return; // nobody's listening — see send_event's doc comment
    }

    let mut ctx = ExecContext {
        resolve,
        cancel: request.cancel,
        tx,
        dest_backend,
        files_done: 0,
        bytes_done: 0,
        remembered: None,
        remembered_link: None,
        is_move,
        root: dest_dir.clone(), // set per source below
        rename_moves: false,    // set per source below
        open: Vec::new(),
        moved: Vec::new(),
        record,
        landing: None,
        more_sources: false,
        before: None,
        holders,
        contents_only: request.contents_only,
        errors,
        cancelled: false,
        dest_dir,
        waiting: accepted.into(),
        settled: false,
        kept: HashSet::new(),
        real_names,
        picked,
        spelled: None,
        umask: modes::umask(),
        unset_modes: UnsetModes::default(),
        deferred_modes: Vec::new(),
    };

    while !ctx.cancelled
        && let Some(source) = ctx.waiting.pop_front()
    {
        ctx.more_sources = !ctx.waiting.is_empty();
        ctx.rename_moves = is_move
            && same_backend(&source, &ctx.dest_dir)
            && ctx.dest_backend.caps().contains(Caps::RENAME_IN_PLACE);
        let Some(name) = source.path.file_name().map(OsString::from) else {
            continue;
        };
        let dest = ctx.dest_dir.join(&name);
        ctx.copy_picked(source.clone(), dest).await;
        ctx.record.end_item(source);
    }
    ctx.real_names
        .settle(&mut ctx.record, &ctx.resolve, ctx.settled)
        .await;
    send_record(&mut ctx.tx, std::mem::take(&mut ctx.record)).await;
    ctx.errors
        .extend(std::mem::take(&mut ctx.unset_modes).into_errors(is_move));

    if ctx.cancelled && ctx.errors.is_empty() {
        send_event(&mut ctx.tx, OpEvent::Cancelled).await;
    } else {
        if ctx.cancelled {
            send_event(&mut ctx.tx, OpEvent::CancelledWithErrors).await;
        }
        send_event(
            &mut ctx.tx,
            OpEvent::Finished {
                errors: ctx.errors,
                omitted: 0,
            },
        )
        .await;
    }
}

/// Tells the app what a Move did, if it moved anything.
async fn send_record(tx: &mut mpsc::Sender<OpEvent>, record: MoveRecord) {
    if !record.is_empty() {
        send_event(tx, OpEvent::Moved(record)).await;
    }
}

// ── Trash and delete ────────────────────────────────────────────────────

/// How many failures one removal keeps in full. The notice shows fewer
/// (`ui::dialogs::error_notice::MAX_DETAIL_LINES`); the surplus over that
/// is for stderr, which logs each kept one. Failures past this are only
/// counted ([`OpEvent::Finished`]'s `omitted`), so a directory of a million
/// undeletable files cannot grow memory, event clones or log lines without
/// bound.
const MAX_KEPT_FAILURES: usize = 32;

/// True for a directory-entry name that must never be joined onto a path:
/// empty (re-enters the same directory forever), `.` / `..` (escape or
/// loop), or containing a `/` (an absolute name makes `Path::join` replace
/// the whole path; `a/../..` climbs out of the tree). A well-behaved
/// backend never produces these; a hostile or buggy server can. Compared as
/// bytes, never as lossy text.
pub(crate) fn is_unsafe_entry_name(name: &std::ffi::OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let bytes = name.as_bytes();
    bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/')
}

/// Mutable state of one trash/delete op. Separate from [`ExecContext`]
/// because a removal has no destination backend or conflicts.
struct RemovalState {
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<OpEvent>,
    items_done: usize,
    /// The first [`MAX_KEPT_FAILURES`] failures.
    errors: Vec<(Location, VfsError)>,
    /// Failures beyond those kept.
    omitted: usize,
    /// Set the moment cancel is seen (or nobody listens any more).
    cancelled: bool,
}

impl RemovalState {
    fn is_cancelled(&mut self) -> bool {
        if !self.cancelled && self.cancel.load(Ordering::Relaxed) {
            self.cancelled = true;
        }
        self.cancelled
    }

    /// Records one failed item, keeping only the first few in full.
    fn fail(&mut self, location: Location, err: VfsError) {
        if self.errors.len() < MAX_KEPT_FAILURES {
            self.errors.push((location, err));
        } else {
            self.omitted += 1;
        }
    }

    /// How many failures so far, kept or not. A directory compares this
    /// before and after its children to learn whether any of them survived.
    fn failure_count(&self) -> usize {
        self.errors.len() + self.omitted
    }

    /// Records an entry name [`is_unsafe_entry_name`] refused, against the
    /// directory that listed it (the name itself is not trustworthy as a
    /// path).
    fn fail_unsafe_name(&mut self, directory: &Location) {
        self.fail(
            directory.clone(),
            VfsError::Other {
                message: crate::tr!("error-unsafe-entry-name"),
            },
        );
    }

    /// One more item is gone: report cumulative progress. Items, not bytes:
    /// removing is not proportional to size.
    fn item_done(&mut self) {
        self.items_done += 1;
        try_send_event(
            &mut self.tx,
            OpEvent::Progress {
                files_done: self.items_done,
                bytes_done: 0,
            },
        );
    }

    fn started(&mut self, location: &Location) {
        try_send_event(
            &mut self.tx,
            OpEvent::FileStarted {
                name: location
                    .path
                    .file_name()
                    .map(OsString::from)
                    .unwrap_or_default(),
            },
        );
    }
}

/// Runs a trash or delete request. `resolve` finds the backend for a
/// location: production passes `modules::resolve`; tests pass a closure
/// that hands back an in-memory backend (the seam that lets the walk be
/// tested without a real remote).
///
/// Teaching note: `R: Fn(..) + Sync` lets us borrow the closure across
/// `.await` points inside a task tokio may move between threads; sharing a
/// borrow across threads needs `Sync`.
///
/// Event order: `Started` is sent first with a total of 0 ("not known
/// yet", so the strip appears at once); for a delete, a second `Started`
/// follows when the pre-scan finishes (the app just replaces its progress
/// snapshot, and nothing has been removed yet). The scan honours cancel.
/// Cancelling with failures already recorded ends in `Finished` carrying
/// them (so they are not lost); cancelling with none ends in `Cancelled`.
async fn execute_removal<R>(request: OpRequest, tx: mpsc::Sender<OpEvent>, resolve: &R)
where
    R: Fn(&Location) -> Option<Box<dyn Backend>> + Sync,
{
    let mut state = RemovalState {
        cancel: request.cancel.clone(),
        tx,
        items_done: 0,
        errors: Vec::new(),
        omitted: 0,
        cancelled: false,
    };

    let first_total = if request.kind == OpKind::Trash {
        request.sources.len()
    } else {
        0
    };
    if !send_event(
        &mut state.tx,
        OpEvent::Started {
            files_total: first_total,
            bytes_total: 0,
        },
    )
    .await
    {
        return; // nobody is listening
    }

    // Delete pre-scans so the strip can say "N of M" (it may undercount,
    // which only makes the bar read optimistic), and to refuse a tree beyond
    // the limits while it is still whole.
    let mut sources = request.sources;
    // Which folder each picked item is in, noted before anything else is
    // done, so that what happens to those paths meanwhile is seen.
    let mut holders = Holders::default();
    for source in &sources {
        if let Some(backend) = resolve(source)
            && let Ok((parent, _)) = parent_and_name(source)
        {
            // A failure is kept and told when the item's turn comes.
            let _ = holders.note(backend.as_ref(), &parent).await;
        }
    }
    if request.kind == OpKind::Delete {
        let mut total = 0usize;
        let mut accepted = Vec::with_capacity(sources.len());
        for source in sources {
            if let Some(backend) = resolve(&source) {
                match count_removal_items(backend.as_ref(), source.clone(), &request.cancel).await {
                    Ok(items) => total += items,
                    Err(err) => {
                        state.fail(source, err);
                        continue;
                    }
                }
            }
            accepted.push(source);
        }
        sources = accepted;
        // Only a look: nothing is left undone yet.
        if !state.cancel.load(Ordering::Relaxed)
            && !send_event(
                &mut state.tx,
                OpEvent::Started {
                    files_total: total,
                    bytes_total: 0,
                },
            )
            .await
        {
            return;
        }
    }

    for source in sources {
        if state.is_cancelled() {
            break;
        }
        let Some(backend) = resolve(&source) else {
            let message = crate::tr!("error-no-backend", scheme = source.scheme.as_str());
            state.fail(source, VfsError::Other { message });
            continue;
        };
        match request.kind {
            OpKind::Trash => {
                trash_source(
                    &mut state,
                    &mut holders,
                    backend.as_ref(),
                    source,
                    request.trash_root.as_deref(),
                )
                .await
            }
            _ => {
                let held = match parent_and_name(&source) {
                    Ok((parent, name)) => holders
                        .hold(backend.as_ref(), &parent)
                        .await
                        .map(|chain| (chain, name)),
                    Err(err) => Err(err),
                };
                match held {
                    Ok((chain, name)) => {
                        remove_tree(&mut state, backend.as_ref(), chain, name).await
                    }
                    Err(err) => state.fail(source, err),
                }
            }
        }
    }

    if state.cancelled && state.failure_count() == 0 {
        send_event(&mut state.tx, OpEvent::Cancelled).await;
    } else {
        if state.cancelled {
            send_event(&mut state.tx, OpEvent::CancelledWithErrors).await;
        }
        let (errors, omitted) = (state.errors, state.omitted);
        send_event(&mut state.tx, OpEvent::Finished { errors, omitted }).await;
    }
}

/// Moves one source into the trash. Honest about capabilities: a backend
/// that cannot trash gets an error rather than a silent permanent delete,
/// and a trash that fails stays a failure: nothing here ever falls back to
/// deleting.
async fn trash_source(
    state: &mut RemovalState,
    holders: &mut Holders,
    backend: &dyn Backend,
    source: Location,
    trash_root: Option<&Path>,
) {
    state.started(&source);
    if !(source.is_local() && backend.caps().contains(Caps::TRASH)) {
        state.fail(
            source,
            VfsError::Unsupported {
                operation: crate::tr!("error-unsupported-trash"),
            },
        );
        return;
    }
    // The trash code goes by path: not from a folder that was swapped for
    // another since the start.
    if let Ok((parent, _)) = parent_and_name(&source)
        && let Err(err) = holders.still_there(backend, &parent).await
    {
        state.fail(source, err);
        return;
    }
    // The trash code is plain blocking filesystem work, so it runs on
    // tokio's blocking pool instead of stalling the async executor. The
    // closure must own its data (`'static`), hence the clones.
    let (path, root) = (source.path.clone(), trash_root.map(Path::to_path_buf));
    let outcome = tokio::task::spawn_blocking(move || match root {
        Some(root) => trash::trash_into(&path, &root),
        None => trash::trash(&path),
    })
    .await;
    match outcome {
        Ok(Ok(id)) => {
            state.item_done();
            let event = OpEvent::Trashed {
                original: source,
                id,
            };
            // Must-deliver: a missed event is a trashed item with no undo.
            if !send_event(&mut state.tx, event).await {
                state.cancelled = true;
            }
        }
        Ok(Err(err)) => state.fail(source, err),
        Err(join_err) => state.fail(
            source,
            VfsError::Other {
                message: crate::tr!("error-trash-internal", detail = join_err.to_string()),
            },
        ),
    }
}

/// True only for a real directory: `Backend::metadata` is `lstat`-like on
/// both backends (`modules::local` uses `symlink_metadata`, `modules::sftp`
/// the protocol's lstat), so a symlink reports `is_symlink` and is never
/// mistaken for the directory it points at.
fn is_real_directory(entry: &crate::core::fs::entry::FileEntry) -> bool {
    entry.kind == EntryKind::Directory && !entry.is_symlink
}

/// The folder `source` is in and its name there. The top of a filesystem has
/// neither, and is never removed.
fn parent_and_name(source: &Location) -> Result<(Location, OsString), VfsError> {
    match (source.parent(), source.path.file_name()) {
        (Some(parent), Some(name)) => Ok((parent, name.to_os_string())),
        _ => Err(VfsError::PermissionDenied {
            location: source.to_string(),
        }),
    }
}

/// Removes the item `top` in the first folder of `chain`, and everything under
/// it, depth first. What a parent's listing says about a child is only a hint.
/// It is never trusted to descend, because a listing can be stale (the entry
/// was swapped for a symlink since) or come from a server that reports
/// followed attributes. Immediately before listing a directory, the walk asks
/// for its metadata (lstat) and descends **only if that says real directory,
/// not symlink**; otherwise the entry is removed as a single item (unlinked,
/// if it is a link). That check is the whole defence against following a link
/// out of the tree.
///
/// **What another program can do meanwhile** depends on the backend ([`Chain`]).
///
/// With open folders (this computer), a folder is opened from the one that
/// holds it and never through a link, and each removal is in an open folder.
/// Swapping any part of the path for a link removes nothing behind the link.
/// What remains: a swap made before the operation noted which folder `top` is
/// in ([`Holders`]) is a different path from the start and is followed, as any
/// path is. A folder that is moved elsewhere while it is being emptied is still
/// emptied, being the folder that was picked; nothing else where it went is
/// touched. The count before a delete reads by path, and removes nothing.
///
/// By path (a server, which has no calls for open folders), the check above
/// protects only the instant it runs. If another process swaps *any* directory
/// on the way for a symlink while the walk is still working below it, every
/// later lstat and unlink under that path resolves through the link, and files
/// outside the tree can be removed.
async fn remove_tree(
    state: &mut RemovalState,
    backend: &dyn Backend,
    chain: &mut Chain,
    top: OsString,
) {
    chain.reset();
    let source = chain.location().join(&top);
    // The folders the walk is inside, outermost first, in step with the
    // chain's. A list instead of a function that calls itself, so depth costs
    // memory and not stack.
    let mut open: Vec<OpenRemoval> = Vec::new();
    let mut next = Some((top, None));
    // Cancel is looked at only where something is about to be done, so one
    // that arrives after the last removal changes nothing.
    loop {
        if let Some((name, listed_as_dir)) = next.take() {
            if state.is_cancelled() {
                return;
            }
            let location = chain.location().join(&name);
            // A parent that listed this as a non-directory needs no lookup:
            // it is removed as one item, and a backend's `remove` itself
            // refuses a non-empty directory rather than recursing.
            let descend = if listed_as_dir == Some(false) {
                false
            } else {
                match chain.metadata(backend, &name).await {
                    Ok(entry) => is_real_directory(&entry),
                    Err(err) => {
                        state.fail(location, err);
                        continue;
                    }
                }
            };
            if !descend {
                remove_item(state, backend, chain, &name).await;
                continue;
            }
            if open.len() >= MAX_WALK_DEPTH {
                // The scan saw a shallower tree. Every folder on the way
                // here has a surviving child now, and the rest may be as
                // endless, so this source ends here.
                state.fail(source, VfsError::TooDeep);
                return;
            }
            let failures_before = state.failure_count();
            if let Err(err) = chain.enter(&name).await {
                state.fail(location, err);
                continue;
            }
            match chain.list(backend).await {
                Ok((children, false)) => open.push(OpenRemoval {
                    children: children.into_iter(),
                    failures_before,
                }),
                listed => {
                    if let Err(err) = chain.leave().await {
                        state.fail(location, err);
                        return;
                    }
                    match listed {
                        Err(err) => state.fail(location, err),
                        // Nothing in a folder that wasn't read completely is
                        // removed. With nothing listed there may also be
                        // nothing in it: the folder alone is tried, and
                        // `remove` takes only an empty one.
                        Ok((children, _)) => {
                            if state.is_cancelled() {
                                return;
                            }
                            if children.is_empty() && chain.remove(backend, &name).await.is_ok() {
                                state.item_done();
                            } else {
                                state.fail(location, items_left_out(OpKind::Delete));
                            }
                        }
                    }
                }
            }
            continue;
        }

        let Some(folder) = open.last_mut() else {
            return; // the source itself is dealt with
        };
        if let Some(child) = folder.children.next() {
            if is_unsafe_entry_name(&child.name) {
                state.fail_unsafe_name(chain.location());
            } else {
                let as_dir = child.kind == EntryKind::Directory;
                next = Some((child.name, Some(as_dir)));
            }
        } else if let Some(done) = open.pop() {
            let location = chain.location().clone();
            let name = match chain.leave().await {
                Ok(name) => name,
                Err(err) => {
                    state.fail(location, err);
                    return;
                }
            };
            // If something inside could not go, removing the directory
            // would only fail again with a misleading "not empty".
            if state.failure_count() == done.failures_before && !state.is_cancelled() {
                remove_item(state, backend, chain, &name).await;
            }
        }
    }
}

/// A folder [`remove_tree`] is inside.
struct OpenRemoval {
    /// What is still to be removed from it.
    children: std::vec::IntoIter<FileEntry>,
    failures_before: usize,
}

/// Removes one file, link or empty folder from the folder `chain` is in.
async fn remove_item(state: &mut RemovalState, backend: &dyn Backend, chain: &Chain, name: &OsStr) {
    let location = chain.location().join(name);
    state.started(&location);
    match chain.remove(backend, name).await {
        Ok(()) => state.item_done(),
        Err(err) => state.fail(location, err),
    }
}

/// Counts what [`remove_tree`] would remove (directories included), for the
/// progress total. Follows the same rules: descends only after an lstat
/// says real directory, skips unsafe names (the walk reports them), stops
/// at cancel, and ignores errors like [`count_tree`]. The two it does not
/// ignore are the limits ([`is_limit`]), found here before anything is gone.
/// A local path that is too long is seen from its length, so a file with one
/// is found without looking at the file.
async fn count_removal_items(
    backend: &dyn Backend,
    source: Location,
    cancel: &AtomicBool,
) -> Result<usize, VfsError> {
    let mut total = 0;
    // Still to be looked at: where, what the parent's listing said, and how
    // many folders it is inside.
    let mut pending = vec![(source, None, 0)];
    while let Some((location, listed_as_dir, depth)) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if location.is_local() && location.path.as_os_str().len() >= PATH_MAX {
            return Err(VfsError::PathTooLong);
        }
        let descend = if listed_as_dir == Some(false) {
            false
        } else {
            match backend.metadata(&location).await {
                Ok(entry) => is_real_directory(&entry),
                Err(err) if is_limit(&err) => return Err(err),
                Err(_) => continue,
            }
        };
        total += 1;
        if !descend {
            continue;
        }
        if depth >= MAX_WALK_DEPTH {
            return Err(VfsError::TooDeep);
        }
        match backend.list(&location).await {
            Ok(children) => pending.extend(
                children
                    .into_iter()
                    .filter(|child| !is_unsafe_entry_name(&child.name))
                    .map(|child| {
                        let as_dir = child.kind == EntryKind::Directory;
                        (location.join(&child.name), Some(as_dir), depth + 1)
                    }),
            ),
            Err(err) if is_limit(&err) => return Err(err),
            Err(_) => {}
        }
    }
    Ok(total)
}

/// Whether `err` says that a tree is beyond what any walk here handles, as
/// opposed to one item in it that can't be read.
fn is_limit(err: &VfsError) -> bool {
    matches!(err, VfsError::TooDeep | VfsError::PathTooLong)
}

/// Mutable state threaded through one op's walk —
/// `ExecContext::copy_item` bundles what would otherwise be seven-plus
/// parameters into one `&mut self`.
struct ExecContext {
    resolve: Resolve,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<OpEvent>,
    dest_backend: Box<dyn Backend>,
    files_done: usize,
    bytes_done: u64,
    /// Set once a conflict's `apply_to_all` is chosen — every later
    /// conflict in this op reuses it without prompting again.
    remembered: Option<ConflictChoice>,
    /// The same for folders that meet a link. Neither answers for the other.
    remembered_link: Option<LinkChoice>,
    is_move: bool,
    /// The top-level source being copied or moved right now.
    root: Location,
    /// A Move whose source lives on `dest_backend`, which can rename: each
    /// item is renamed where possible and copied only if that fails (across
    /// filesystems, say). Always `false` for a Copy.
    rename_moves: bool,
    /// The folders being copied right now, outermost first.
    open: Vec<OpenFolder>,
    /// What a Move has copied out of the folder it is working through, to be
    /// removed when all of it is done ([`Self::remove_moved`]).
    moved: Vec<Moved>,
    /// What a Move has done so far ([`OpEvent::Moved`]). Every step that
    /// takes something away from its old place has to be in it: undo goes by
    /// it, and so does [`Self::copy_item`] to tell what stayed behind.
    record: MoveRecord,
    /// The step that the file being copied will be, once it is copied and its
    /// source removed.
    landing: Option<MoveStep>,
    /// Whether sources wait behind the current one.
    more_sources: bool,
    /// The file being copied, as it was before it was read.
    before: Option<Seen>,
    /// For a Move: the folders that the picked items are in. The one of the
    /// current item is held, and its originals are removed from it.
    holders: Holders,
    /// [`OpRequest::contents_only`].
    contents_only: bool,
    errors: Vec<(Location, VfsError)>,
    /// Set when something is left undone because `cancel` was seen (or a
    /// must-deliver event found nobody listening). Nothing more is done after
    /// that, and the op ends in [`OpEvent::Cancelled`], or, when something
    /// had failed, in [`OpEvent::CancelledWithErrors`] and then
    /// [`OpEvent::Finished`].
    cancelled: bool,
    /// [`OpRequest::dest_dir`].
    dest_dir: Location,
    /// The top-level sources still to come.
    waiting: VecDeque<Location>,
    /// Whether every path here is a real one ([`Self::settle_paths`]).
    settled: bool,
    /// Folders of the source with something left in them that nothing went
    /// wrong with: it was skipped, most often.
    kept: HashSet<Location>,
    /// For a Move: where its paths really led before it changed anything.
    real_names: links::RealNames,
    /// What was picked, and what has been put in place since.
    picked: Picked,
    /// Where the item being walked really is, and the path it was picked by.
    spelled: Option<(Location, Location)>,
    /// This process's umask, which cuts the modes of what is copied.
    umask: u32,
    /// What could not be given its mode, told once when the operation ends.
    unset_modes: UnsetModes,
    /// Folders in one that is being built to replace a link. They get their
    /// modes once it has: until then it may have to be removed again, which
    /// takes write permission all the way down.
    deferred_modes: Vec<DeferredMode>,
}

/// A folder that is filled and still to be given its mode.
struct DeferredMode {
    source: Location,
    dest: Location,
    mode: NewMode,
}

/// A folder a copy or move is inside.
struct OpenFolder {
    source: Location,
    dest: Location,
    /// `source` as it was before anything was taken out of it.
    before: FileEntry,
    /// What is still to be copied from it.
    children: std::vec::IntoIter<FileEntry>,
    /// Set when `dest` is a temporary folder that will replace a link.
    swap: Option<links::Swap>,
    /// Not everything in `source` could be read, so a Move takes nothing out
    /// of it, or out of the folders inside it.
    partly_read: bool,
    /// Whether this operation made `dest`, which then gets a mode once it is
    /// filled. One that was there keeps its own.
    made: bool,
}

/// What the copy of a file takes from its original besides the contents.
struct Original {
    /// `None` where it can't be told.
    mode: Option<NewMode>,
    modified: Option<SystemTime>,
}

/// What a file was when a Move read it.
struct Seen {
    entry: FileEntry,
    /// Tells a replacement of the same size and time apart. `None` where the
    /// backend can't say (a server).
    id: Option<FileId>,
}

impl Seen {
    async fn new(backend: &dyn Backend, at: &Location, entry: FileEntry) -> Self {
        let id = backend.identity(at).await.ok().flatten();
        Seen { entry, id }
    }
}

/// A file that was just written, for [`ExecContext::finish_file`].
struct Written {
    at: Location,
    /// The time it gets; `None` for a link.
    modified: Option<SystemTime>,
    /// Whether it took the place of something, which can have been the
    /// original under another name.
    replaced: bool,
}

/// Why a Move keeps an original that it has copied.
enum Kept {
    /// Access for group or others was taken from it since the copy was made.
    /// What tells of this depends on whether the copy could be closed too
    /// ([`ExecContext::kept_error`]).
    MadePrivate,
    Other(VfsError),
}

impl From<VfsError> for Kept {
    fn from(err: VfsError) -> Self {
        Kept::Other(err)
    }
}

/// A folder that a Move made, or merged into, for one it is moving.
struct FolderCopy {
    at: Location,
    /// Whether this operation made it, and may therefore change its mode.
    made: bool,
}

/// A folder of the source that was copied, while the originals are removed.
struct MovedFolder {
    /// [`Moved::copied_mode`].
    copied_mode: u32,
    copy: Location,
    made: bool,
    /// Whether it has been looked at since the copy.
    seen: bool,
}

/// Something a Move has copied and still has to remove.
struct Moved {
    source: Location,
    /// A file as it was before it was copied; `None` for a folder.
    before: Option<Seen>,
    /// Why it is not to be removed, if that was plain right after the copy.
    stays: Option<Kept>,
    /// For a folder: the mode its copy was made from. For one that was
    /// merged into, the mode the original had then.
    copied_mode: Option<u32>,
    /// For a folder: where its contents went.
    folder: Option<FolderCopy>,
    /// What to write down once it is removed.
    step: Option<MoveStep>,
    /// For a file: its copy, which gets its time after this is dealt with.
    dating: Option<times::Dating>,
}

impl ExecContext {
    fn is_cancelled(&mut self) -> bool {
        if self.cancelled {
            return true;
        }
        if self.cancel.load(Ordering::Relaxed) {
            self.cancelled = true;
        }
        self.cancelled
    }

    /// [`Self::copy_item`] for a picked item, from where it really is.
    async fn copy_picked(&mut self, source: Location, dest: Location) {
        let real = match where_picked(&self.picked, &mut self.holders, &source) {
            Ok(real) => real,
            Err(err) => {
                // By where it was, once its path may lead elsewhere.
                let at = match self.settled {
                    true => self.picked.noted_place(&source),
                    false => source,
                };
                self.errors.push((at, err));
                return;
            }
        };
        self.root = real.clone();
        self.spelled = (real != source).then(|| (real.clone(), source));
        let errors_before = self.errors.len();
        self.copy_item(real, dest).await;
        let mut errors = self.errors.split_off(errors_before);
        for (at, _) in &mut errors {
            *at = self.as_picked(at);
        }
        self.errors.append(&mut errors);
    }

    /// `at` as the person knows it, for errors and questions: by the path that
    /// was picked. Not once a link was replaced, which that path may go
    /// through: it can lead elsewhere now.
    fn as_picked(&self, at: &Location) -> Location {
        if let Some((real, picked)) = &self.spelled
            && !self.settled
            && same_backend(at, real)
            && let Ok(rest) = at.path.strip_prefix(&real.path)
        {
            return match rest.as_os_str().is_empty() {
                true => picked.clone(),
                false => picked.join(rest),
            };
        }
        at.clone()
    }

    /// Copies `source` to `dest`; a folder with everything in it.
    ///
    /// [`Self::copy_one`] does one item, and puts a folder it entered on
    /// `self.open`. The loop here takes the next child from the innermost
    /// one. A list instead of a function that calls itself, so depth costs
    /// memory and not stack.
    async fn copy_item(&mut self, source: Location, dest: Location) {
        let errors_before = self.errors.len();
        // Held before anything is read, or the item is left alone.
        if self.is_move
            && let Err(err) = self.hold_folder_of(&source).await
        {
            self.errors.push((source, err));
            return;
        }
        self.copy_one(source, dest).await;
        // `copy_one` looks at `cancel`, so it is seen only if something is
        // still to be copied.
        while !self.cancelled
            && let Some(folder) = self.open.last_mut()
        {
            if let Some(child) = folder.children.next() {
                let source = folder.source.join(&child.name);
                let dest = folder.dest.join(&child.name);
                let before = self.dealt_with();
                self.copy_one(source, dest).await;
                if self.is_move
                    && self.dealt_with() == before
                    && let Some(holder) = self.open.last()
                {
                    self.kept.insert(holder.source.clone());
                }
            } else if let Some(mut done) = self.open.pop()
                && self.finish_swap(&done).await
            {
                self.finish_folder(&mut done).await;
                if !self.is_move {
                    continue;
                }
                if done.partly_read || self.in_partly_read() {
                    // It stays, and so does the folder around it, without
                    // a word: the reason was given when it was listed.
                    self.kept.extend(done.source.parent());
                    continue;
                }
                let id = match (self.resolve)(&done.source) {
                    Some(backend) => backend.identity(&done.source).await.ok().flatten(),
                    None => None,
                };
                let step = done.replaced_link().unwrap_or_else(|| {
                    MoveStep::FolderRemoved(RemovedFolder {
                        at: done.source.clone(),
                        mode: done.before.mode,
                        modified: done.before.modified,
                        id,
                    })
                });
                let folder = FolderCopy {
                    at: done.landed_at().clone(),
                    made: done.made,
                };
                self.moved.push(Moved {
                    source: done.source,
                    before: None,
                    stays: None,
                    copied_mode: done.before.mode,
                    folder: Some(folder),
                    step: Some(step),
                    dating: None,
                });
            }
        }
        self.leave_open_folders().await;
        self.remove_moved(errors_before).await;
    }

    /// Gives a folder that this operation made and has now filled its mode.
    /// Last, so that one without write permission can be filled. In a folder
    /// that is being built to replace a link, only when that is in place
    /// ([`Self::deferred_modes`]).
    async fn finish_folder(&mut self, folder: &mut OpenFolder) {
        // Looked at again: it may have been made more private during the
        // walk. This look only takes access away ([`narrowed`]): what is at
        // the path may be another folder by now.
        if folder.made
            && let Some(backend) = (self.resolve)(&folder.source)
            && let Ok(now) = backend.metadata(&folder.source).await
            && is_real_directory(&now)
            && let (Some(first), Some(now)) = (folder.before.mode, now.mode)
        {
            folder.before.mode = Some(narrowed(first, now));
        }
        let dest = folder.landed_at().clone();
        // Those that were waiting for this folder to take a link's place.
        let mut ready = match &folder.swap {
            Some(swap) => self.deferred_modes.split_off(swap.deferred_before),
            None => Vec::new(),
        };
        for waiting in &mut ready {
            if let Ok(rest) = waiting.dest.path.strip_prefix(&folder.dest.path) {
                waiting.dest = dest.join(rest);
            }
        }
        // Now: nothing more is put into it. A mode set later, and a rename of
        // a folder around it, leave the time as it is.
        if folder.made {
            let backend = self.dest_backend.as_ref();
            times::set_modified(backend, &dest, folder.before.modified).await;
        }
        if folder.made
            && let Some(mode) = new_mode(folder.before.mode, self.is_move, self.umask)
        {
            ready.push(DeferredMode {
                source: folder.source.clone(),
                dest,
                mode,
            });
        }
        if self.open.iter().any(|outer| outer.swap.is_some()) {
            self.deferred_modes.append(&mut ready);
            return;
        }
        // Innermost first: one without search permission shuts off the rest.
        for DeferredMode {
            source,
            dest,
            mut mode,
        } in ready
        {
            let backend = self.dest_backend.as_ref();
            // A folder made in a set-group-ID folder has the bit from there;
            // it is not the original's to take away.
            if let Ok(made) = backend.metadata(&dest).await {
                mode.set |= made.mode.unwrap_or(0) & 0o2000;
            }
            self.unset_modes
                .set(backend, &source, &dest, Some(mode))
                .await;
        }
    }

    /// Holds the folder that the picked item `source` is in ([`Holders`]).
    async fn hold_folder_of(&mut self, source: &Location) -> Result<(), VfsError> {
        let backend = (self.resolve)(source).ok_or_else(|| no_backend(source))?;
        let (parent, _) = parent_and_name(source)?;
        self.holders.hold(backend.as_ref(), &parent).await?;
        Ok(())
    }

    /// For a Move, fails unless the path of `source` and the folder held for
    /// it show the same item. Everything that reads or renames goes by path, so
    /// this is asked before that: a folder on the way that was swapped for
    /// another, or for a link, would send it somewhere else. The two are still
    /// two steps, and a swap in between is not seen here.
    async fn check_held(&mut self, source: &Location) -> Result<(), VfsError> {
        if !self.is_move {
            return Ok(());
        }
        let backend = (self.resolve)(source).ok_or_else(|| no_backend(source))?;
        let (parent, name) = parent_and_name(source)?;
        // `copy_item` holds it; a test may call a step below that directly.
        if self.holders.current().is_none() {
            self.hold_folder_of(source).await?;
        }
        let chain = self.holders.current().ok_or_else(folder_moved)?;
        if !chain.is_held() {
            return Ok(()); // a server: there is only the path
        }
        chain.go_to(&parent).await?;
        let held = chain.identity(backend.as_ref(), &name).await.ok().flatten();
        if backend.identity(source).await.ok().flatten() != held {
            return Err(folder_moved());
        }
        Ok(())
    }

    /// Removes the original `source` of a Move, unless it is no longer what
    /// was copied ([`compare`]). It is looked at and removed in the folder
    /// held since before the copy, and the folders below that are entered one
    /// by one, never through a link. The removal follows the last look at
    /// once.
    async fn remove_original(
        &mut self,
        source: &Location,
        before: Option<Seen>,
        copied_mode: Option<u32>,
    ) -> Result<(), Kept> {
        let backend = (self.resolve)(source).ok_or_else(|| no_backend(source))?;
        let (parent, name) = parent_and_name(source)?;
        if self.holders.current().is_none() {
            self.hold_folder_of(source).await?;
        }
        let chain = self.holders.current().ok_or_else(folder_moved)?;
        chain.go_to(&parent).await?;
        let id = match before {
            Some(_) => chain.identity(backend.as_ref(), &name).await.ok().flatten(),
            None => None,
        };
        let now = chain.metadata(backend.as_ref(), &name).await?;
        compare(before.as_ref(), id, &now)?;
        check_not_made_private(copied_mode, &now)?;
        Ok(chain.remove(backend.as_ref(), &name).await?)
    }

    /// The folder `source` as it is now. The first look goes through the
    /// folder held open, which also reaches paths too long to name.
    async fn folder_now(&mut self, source: &Location) -> Result<FileEntry, VfsError> {
        let backend = (self.resolve)(source).ok_or_else(|| no_backend(source))?;
        let (parent, name) = parent_and_name(source)?;
        if self.holders.current().is_none() {
            self.hold_folder_of(source).await?;
        }
        let chain = self.holders.current().ok_or_else(folder_moved)?;
        chain.go_to(&parent).await?;
        chain.metadata(backend.as_ref(), &name).await
    }

    /// Whether a folder that the Move copied, and that `source` is in, has
    /// been made more private since, so that `source` stays. The folder is
    /// told of when that is first seen, and put into `held`.
    ///
    /// Each folder is looked at before anything is removed from it. On a disk
    /// it is looked at again for every item, which costs little there; on a
    /// server it would cost a round trip for each.
    async fn made_private_around(
        &mut self,
        source: &Location,
        folders: &mut HashMap<Location, MovedFolder>,
        held: &mut HashSet<Location>,
    ) -> bool {
        let mut around: Vec<Location> = Vec::new();
        let mut next = source.parent();
        while let Some(at) = next {
            next = at.parent();
            if folders.contains_key(&at) {
                around.push(at);
            }
        }
        // Outermost first: it covers all that is in it.
        for at in around.into_iter().rev() {
            if held.contains(&at) {
                return true;
            }
            let Some(folder) = folders.get_mut(&at) else {
                continue;
            };
            let (copied, seen) = (folder.copied_mode, folder.seen);
            folder.seen = true;
            let now = if seen {
                // What fails here is left to the removal to report.
                match (self.resolve)(&at) {
                    Some(backend) if backend.caps().contains(Caps::LOCAL_PATH) => {
                        backend.metadata(&at).await.ok()
                    }
                    _ => None,
                }
            } else {
                match self.folder_now(&at).await {
                    Ok(now) => Some(now),
                    // Not knowing, it keeps what is in it.
                    Err(err) => {
                        self.errors.push((at.clone(), err));
                        held.insert(at);
                        return true;
                    }
                }
            };
            let Some(now) = now.filter(is_real_directory) else {
                continue;
            };
            if check_not_made_private(Some(copied), &now).is_ok() {
                continue;
            }
            let Some(folder) = folders.get(&at) else {
                continue;
            };
            let (copy, made) = (folder.copy.clone(), folder.made);
            let err = self
                .kept_error(Kept::MadePrivate, &at, Some(&copy), made)
                .await;
            self.errors.push((at.clone(), err));
            held.insert(at);
            return true;
        }
        false
    }

    /// Takes from the copy at `copy` the access for group and others that the
    /// original `source` no longer gives, where `may_change` it. `true` if the
    /// copy is known to give no more than the original does now.
    async fn close_copy(&self, source: &Location, copy: &Location, may_change: bool) -> bool {
        let Some(backend) = (self.resolve)(source) else {
            return false;
        };
        let Ok(now) = backend.metadata(source).await else {
            return false;
        };
        let Some(now) = now.mode else {
            return false;
        };
        let dest = self.dest_backend.as_ref();
        let mode_there = async || match dest.metadata(copy).await {
            Ok(there) if !there.is_symlink => there.mode,
            _ => None,
        };
        let Some(there) = mode_there().await else {
            return false;
        };
        if !is_more_open(there, now) {
            return true;
        }
        if may_change {
            let closed = there & 0o7777 & (!0o077 | now);
            if let Err(Unset { err, .. }) = set_mode(dest, copy, closed).await {
                eprintln!("skidbladnir: couldn't set the permissions of {copy}: {err}");
            }
        }
        mode_there()
            .await
            .is_some_and(|there| !is_more_open(there, now))
    }

    /// What tells of an original that stays, after closing its copy as far
    /// as the original was closed.
    async fn kept_error(
        &self,
        kept: Kept,
        source: &Location,
        copy: Option<&Location>,
        may_change: bool,
    ) -> VfsError {
        let closed = match copy {
            Some(copy) => self.close_copy(source, copy, may_change).await,
            None => false,
        };
        match kept {
            Kept::Other(err) => err,
            Kept::MadePrivate => VfsError::Other {
                message: match closed {
                    true => crate::tr!("move-made-private"),
                    false => crate::tr!("move-made-private-open"),
                },
            },
        }
    }

    /// Whether the walk is inside a folder that wasn't read completely.
    fn in_partly_read(&self) -> bool {
        self.open.iter().any(|folder| folder.partly_read)
    }

    /// Records that `source` wasn't read completely.
    fn fail_partly_read(&mut self, source: &Location) {
        let kind = if self.is_move {
            OpKind::Move
        } else {
            OpKind::Copy
        };
        self.errors.push((source.clone(), items_left_out(kind)));
    }

    /// Changes with every item that was moved, was copied and is to be
    /// removed, is a folder that was entered, or failed. An item that doesn't
    /// change it was left where it is on purpose.
    fn dealt_with(&self) -> [usize; 4] {
        [
            self.record.taken(),
            self.moved.len(),
            self.open.len(),
            self.errors.len(),
        ]
    }

    /// Ends the Move of a folder: removes what was copied from the source,
    /// each folder after what was in it. Only now, because a walk that hit
    /// the depth limit half-way must leave the source whole. One cancelled
    /// while copying leaves it whole too. A Cancel from here on is not looked
    /// at: the copy is complete, and stopping would leave half of each.
    ///
    /// Each is removed from an open folder where the backend has that
    /// ([`Self::remove_original`]).
    ///
    /// The copies get their times at the end ([`times`]).
    ///
    /// Only what was copied is removed. What is no longer that stays, and is
    /// reported. A folder in [`Self::kept`] stays without a word, because something in
    /// it was skipped, and so does the folder around it. `Backend::remove` on
    /// any other folder that isn't empty (something in it failed or is new)
    /// fails, which is reported and harms nothing.
    async fn remove_moved(&mut self, errors_before: usize) {
        let moved = std::mem::take(&mut self.moved);
        let mut kept = std::mem::take(&mut self.kept);
        let too_deep = self
            .errors
            .iter()
            .skip(errors_before)
            .any(|(_, err)| *err == VfsError::TooDeep);
        if self.cancelled || too_deep || moved.is_empty() {
            // Nothing is removed now, and what was copied is complete.
            for dating in moved.into_iter().filter_map(|moved| moved.dating) {
                dating.give(self.dest_backend.as_ref()).await;
            }
            return;
        }
        let total = moved.len();
        let mut folders: HashMap<Location, MovedFolder> = moved
            .iter()
            .filter_map(|moved| {
                let folder = moved.folder.as_ref()?;
                let looked = MovedFolder {
                    copied_mode: moved.copied_mode?,
                    copy: folder.at.clone(),
                    made: folder.made,
                    seen: false,
                };
                Some((moved.source.clone(), looked))
            })
            .collect();
        // Those that stay with all that is left in them.
        let mut held = HashSet::new();
        // Given when every original has been looked at.
        let mut datings = Vec::new();
        for (done, moved) in moved.into_iter().enumerate() {
            let Moved {
                source,
                before,
                stays,
                copied_mode,
                folder,
                step,
                dating,
            } = moved;
            // Where the copy is, and whether its mode may be changed.
            let copy = match (folder, &dating) {
                (Some(folder), _) => Some((folder.at, folder.made)),
                (None, Some(dating)) => Some((dating.at.clone(), true)),
                (None, None) => None,
            };
            datings.extend(dating);
            let more = self.more_sources;
            try_send_event(&mut self.tx, OpEvent::Removing { done, total, more });
            if kept.contains(&source) || self.unset_modes.holds_back(&source) {
                kept.extend(source.parent());
                continue;
            }
            if self
                .made_private_around(&source, &mut folders, &mut held)
                .await
            {
                // That folder was told of. Only another reason adds to it.
                if let Some(Kept::Other(err)) = stays {
                    self.errors.push((source.clone(), err));
                }
                kept.extend(source.parent());
                continue;
            }
            let removed = match stays {
                Some(why) => Err(why),
                None => self.remove_original(&source, before, copied_mode).await,
            };
            match removed {
                Ok(()) => step.into_iter().for_each(|step| self.record.push(step)),
                Err(why) => {
                    let (copy, may_change) = match &copy {
                        Some((copy, may_change)) => (Some(copy), *may_change),
                        None => (None, false),
                    };
                    // What was made private stays on purpose, and so does
                    // the folder around it, without a second word.
                    if matches!(why, Kept::MadePrivate) {
                        kept.extend(source.parent());
                    }
                    let err = self.kept_error(why, &source, copy, may_change).await;
                    self.errors.push((source, err));
                }
            }
        }
        for dating in datings {
            dating.give(self.dest_backend.as_ref()).await;
        }
        self.emit_progress();
    }

    /// Copies one file, or prepares one folder and enters it.
    async fn copy_one(&mut self, source: Location, dest: Location) {
        if self.is_cancelled() {
            return;
        }

        let Some(source_backend) = (self.resolve)(&source) else {
            let err = no_backend(&source);
            self.errors.push((source, err));
            return;
        };

        let meta = match source_backend.metadata(&source).await {
            Ok(meta) => meta,
            Err(err) => {
                self.errors.push((source, err));
                return;
            }
        };

        if let Err(err) = self.check_held(&source).await {
            self.errors.push((source, err));
            return;
        }

        // Succeeds only when nothing holds the name; anything else is
        // for the conflict rules below.
        if self.move_by_rename(&source, &dest).await {
            return;
        }

        if meta.kind != EntryKind::Directory {
            let link = if meta.is_symlink && !self.contents_only {
                match link_to_copy(source_backend.as_ref(), &source).await {
                    Ok(link) => link,
                    Err(err) => {
                        self.errors.push((source, err));
                        return;
                    }
                }
            } else {
                None
            };
            if link.is_some() && !self.dest_backend.caps().contains(Caps::SYMLINK) {
                self.errors.push((source, link_unsupported()));
                return;
            }
            let size = meta.size;
            if self.is_move {
                self.before = Some(Seen::new(source_backend.as_ref(), &source, meta).await);
            }
            self.copy_file(source_backend.as_ref(), source, dest, size, link)
                .await;
        } else if self.open.len() < MAX_WALK_DEPTH {
            self.copy_dir(source, dest, meta, source_backend.as_ref())
                .await;
        } else {
            // The scan saw a shallower tree. What is left may be endless, so
            // this source ends here, reported as a whole: it is not complete.
            self.errors.push((self.root.clone(), VfsError::TooDeep));
            self.leave_open_folders().await;
        }
    }

    /// Finds or makes the folder that `source` goes into and enters it: puts
    /// it on `self.open`.
    async fn copy_dir(
        &mut self,
        source: Location,
        dest: Location,
        before: FileEntry,
        source_backend: &dyn Backend,
    ) {
        // An existing directory of the same name is a merge, never a
        // conflict — pasting a folder into a destination that already has
        // one by that name is ordinary, expected file-manager behavior.
        // Anything else already there (a file blocking a directory name)
        // is a genuine conflict.
        let existing = self.dest_backend.metadata(&dest).await.ok();
        let is_link = existing.as_ref().is_some_and(|entry| entry.is_symlink);
        let existing_kind = existing.map(|entry| entry.kind);
        let mut made_beside = false;
        let final_dest = match existing_kind {
            Some(EntryKind::Directory) if self.is_copy_onto_itself(&source, &dest).await => {
                match self.make_folder_beside(&dest).await {
                    Ok(made) => {
                        made_beside = true;
                        made
                    }
                    Err(err) => {
                        self.errors.push((source, err));
                        return;
                    }
                }
            }
            Some(EntryKind::Directory) => dest.clone(),
            Some(_) if is_link => {
                self.folder_meets_link(source, dest, before, source_backend)
                    .await;
                return;
            }
            Some(_) => match self.resolve_conflict(&source, &dest).await {
                Some(resolved) => resolved,
                None => return, // skipped, or the reply channel was dropped (cancelled)
            },
            None => dest.clone(),
        };

        if final_dest != dest {
            // Keep both: the fresh name is free, so a Move can take it whole.
            if self.move_by_rename(&source, &final_dest).await {
                return;
            }
        } else if existing_kind == Some(EntryKind::Directory) {
            // What is there may lead back into the folder being copied (a
            // bind mount, say).
            if let Err(err) = self.check_merge(&source, &dest).await {
                self.errors.push((source, err));
                return;
            }
            // About to merge into what is there. A Move removes its source
            // folder at the end, so first make sure that is not the very
            // folder it is merging into (reached through a symlink): that
            // would delete it.
            if self.is_move && same_backend(&source, &dest) {
                match self.dest_backend.same_file(&source, &dest).await {
                    Ok(false) => {}
                    Ok(true) => {
                        self.count_tree_done(&source).await;
                        return;
                    }
                    Err(err) => {
                        self.errors.push((source, identity_unknown(&err)));
                        return;
                    }
                }
            }
        }

        let mut made = made_beside;
        match self.real_folder_at(&final_dest).await {
            Ok(false) => {}
            Ok(true) => {
                made = true;
                self.picked.arrive(&final_dest);
                let id = self.identity_there(&final_dest).await;
                self.record.push(MoveStep::FolderMade {
                    from: source.clone(),
                    to: final_dest.clone(),
                    id,
                });
            }
            Err(err) => {
                // Where the name was free, the answer may be all that was
                // lost.
                if existing_kind.is_none() || final_dest != dest {
                    self.arrive_if_changed(&final_dest, None).await;
                }
                self.errors.push((source, err));
                return;
            }
        }

        let (children, partly_read) = match source_backend.list_reporting_gaps(&source).await {
            Ok(listed) => listed,
            Err(err) => {
                self.errors.push((source, err));
                return;
            }
        };
        if partly_read {
            self.fail_partly_read(&source);
        }
        self.open.push(OpenFolder {
            source,
            dest: final_dest,
            before,
            children: children.into_iter(),
            swap: None,
            partly_read,
            made,
        });
    }

    /// Whether this is a Copy of a top-level folder into the folder it is
    /// already in, however that is spelled (through a symlink, say). When it
    /// can't be told the answer is `false`, and [`Self::check_merge`] then
    /// refuses with the reason.
    async fn is_copy_onto_itself(&self, source: &Location, dest: &Location) -> bool {
        !self.is_move
            && *source == self.root
            && same_backend(source, dest)
            && matches!(self.dest_backend.same_file(source, dest).await, Ok(true))
    }

    /// Creates an empty folder beside `folder` under the first free
    /// "keep both" name. `mkdir` never takes over an existing folder, so if
    /// another program takes the name first, the next free one is tried.
    async fn make_folder_beside(&self, folder: &Location) -> Result<Location, VfsError> {
        let backend = self.dest_backend.as_ref();
        for _ in 0..FREE_NAME_ATTEMPTS {
            let candidate = unique_rename_dest(backend, folder, true).await?;
            match backend.mkdir_private(&candidate).await {
                Ok(()) => return Ok(candidate),
                Err(VfsError::AlreadyExists { .. }) => {}
                Err(err) => return Err(err),
            }
        }
        Err(VfsError::AlreadyExists {
            location: folder.to_string(),
        })
    }

    /// Makes sure `dest` is a real folder, creating it if nothing is there
    /// (`true`). Looked at without following a link, right before it is filled. So this
    /// is also what refuses to put a folder in the place of a link or a file.
    async fn real_folder_at(&self, dest: &Location) -> Result<bool, VfsError> {
        match self.dest_backend.metadata(dest).await {
            Ok(entry) if entry.kind == EntryKind::Directory => Ok(false),
            Ok(entry) if entry.is_symlink => Err(link_in_the_way(dest)),
            Ok(_) => Err(VfsError::NotADirectory {
                location: dest.to_string(),
            }),
            Err(_) => self.dest_backend.mkdir_private(dest).await.map(|()| true),
        }
    }

    /// Refuses to merge the folder `source` into the existing `dest` when
    /// that is inside the top-level folder being copied ([`Self::root`]).
    /// The whole of it, not just `source`: writing into a part that is still
    /// to be read would copy those files again.
    ///
    /// Merging a folder with itself is let through: it adds no folders, so
    /// it ends. (A Move onto itself, which then changes nothing. A Copy got
    /// a new folder instead; see [`Self::is_copy_onto_itself`].)
    async fn check_merge(&self, source: &Location, dest: &Location) -> Result<(), VfsError> {
        if !same_backend(&self.root, dest) {
            return Ok(());
        }
        let backend = self.dest_backend.as_ref();
        let refused = match backend.is_inside(dest, &self.root).await {
            Ok(true) => backend.same_file(source, dest).await.map(|same| !same),
            other => other,
        };
        match refused {
            Ok(false) => Ok(()),
            Ok(true) => Err(into_itself(self.is_move)),
            Err(err) => Err(into_itself_unknown(&err)),
        }
    }

    /// Copies one file, or with `link` the symlink `source` itself: a new
    /// link with that target. Conflicts are settled the same way for both.
    async fn copy_file(
        &mut self,
        source_backend: &dyn Backend,
        source: Location,
        dest: Location,
        size: u64,
        link: Option<LinkTarget>,
    ) {
        try_send_event(
            &mut self.tx,
            OpEvent::FileStarted {
                name: source
                    .path
                    .file_name()
                    .map(OsString::from)
                    .unwrap_or_default(),
            },
        );

        self.landing = Some(MoveStep::Copied {
            from: source.clone(),
            to: dest.clone(),
        });

        // Nothing at `dest`: write straight to it. Created exclusively, so a
        // file that appears there in the meantime is refused ("already
        // exists") instead of truncated. Synced for a Move, whose source is
        // removed next.
        let Ok(existing) = self.dest_backend.metadata(&dest).await else {
            let options = WriteOptions {
                create_new: true,
                sync: self.is_move,
                owner_only: true,
            };
            let mut time = None;
            let outcome = match &link {
                Some(link) => self.make_link(&link.path, &dest, size).await,
                None => match self.look_before_reading(source_backend, &source).await {
                    Ok(Original { mode, modified }) => {
                        time = modified;
                        copy_bytes(
                            source_backend,
                            self.dest_backend.as_ref(),
                            &source,
                            &dest,
                            options,
                            &mut Transfer {
                                cancel: &self.cancel,
                                bytes_done: &mut self.bytes_done,
                                tx: &mut self.tx,
                                mode,
                                unset_modes: &mut self.unset_modes,
                            },
                        )
                        .await
                    }
                    Err(err) => Err(err),
                },
            };
            self.note_written(&dest, None, &outcome).await;
            let written = Written {
                at: dest,
                modified: time,
                replaced: false,
            };
            self.finish_file(source_backend, source, outcome, true, Some(written))
                .await;
            return;
        };

        // Identity is settled before the prompt (which is still raised, as
        // for any taken name) so that no answer can copy a file onto itself:
        // reading and writing one file at once is how an Overwrite used to
        // empty it, and a Move would then remove the only copy.
        let identity = if !same_backend(&source, &dest) {
            Ok(false)
        } else if link.is_some() {
            same_entry(self.dest_backend.as_ref(), &source, &dest).await
        } else {
            self.dest_backend.same_file(&source, &dest).await
        };
        let same = matches!(identity, Ok(true));
        let Some(choice) = self.ask_conflict(&source, &dest).await else {
            return; // cancelled (`ask_conflict` set `self.cancelled`)
        };
        match choice {
            ConflictChoice::Skip => self.count_unwritten(size),
            // Identity unknown (the backend couldn't examine one side): a
            // Copy may go on, because it never removes its source and a file
            // replaced by a copy of itself through a rename keeps its
            // content. A Move could be about to remove the only copy, so it
            // stops here for this item, with the reason.
            ConflictChoice::Overwrite | ConflictChoice::RenameCopy
                if self.is_move && identity.is_err() =>
            {
                if let Err(err) = identity {
                    self.errors.push((source, identity_unknown(&err)));
                }
            }
            // The file already is its own destination: nothing to write,
            // and for a Move nothing to remove.
            ConflictChoice::Overwrite if same => self.count_unwritten(size),
            ConflictChoice::Overwrite => {
                // From here on by paths that don't lead through `dest`.
                let (source, dest) = match self.before_replacing(&source, &dest).await {
                    Ok(real) => real,
                    Err(err) => {
                        self.errors.push((source, err));
                        return;
                    }
                };
                let replaced = MoveStep::Replaced {
                    from: source.clone(),
                    to: dest.clone(),
                };
                // To tell after a failure whether anything was done.
                let was = Seen::new(self.dest_backend.as_ref(), &dest, existing.clone()).await;
                // A Move on one backend: the source itself takes the old
                // file's place in one rename, keeping its own permissions
                // and times. That rename replaces `dest` or changes nothing.
                if self.may_rename() {
                    // Looked at now: a rename that happened but says it failed
                    // leaves nothing at `source`, and size and time, which it
                    // keeps, may be all that could tell.
                    let incoming = source_backend.metadata(&source).await.ok();
                    match self.dest_backend.rename(&source, &dest).await {
                        Ok(()) => {
                            self.picked.arrive(&dest);
                            self.bytes_done += size;
                            self.record.push(replaced);
                            let done = Ok(CopyOutcome::Done);
                            self.finish_file(source_backend, source, done, false, None)
                                .await;
                            return;
                        }
                        // The two answers a copy can do something about: the
                        // source is on another filesystem, or this backend's
                        // rename doesn't replace (SFTP).
                        Err(VfsError::CrossDevice { .. } | VfsError::AlreadyExists { .. }) => {}
                        // A folder is never replaced by a file; the plain
                        // error would name the source as the folder.
                        Err(VfsError::IsADirectory { .. }) => {
                            let location = dest.to_string();
                            self.errors
                                .push((source, VfsError::IsADirectory { location }));
                            return;
                        }
                        // Anything else (on one disk, no permission to take
                        // the source out of its folder, say) is the answer:
                        // both files stay. Copying would replace `dest` and
                        // then fail to remove the source, half a move. The
                        // two answers above do risk that: there the rename
                        // never got as far as the source folder's
                        // permissions, so `dest` is replaced as asked, the
                        // source stays and the failed removal is reported.
                        Err(err) => {
                            let alike = times::looks_the_same(&was, incoming.as_ref());
                            let was = (!alike).then_some(&was);
                            self.arrive_if_changed(&dest, was).await;
                            self.errors.push((source, err));
                            return;
                        }
                    }
                }
                self.landing = Some(replaced);
                let mut time = None;
                let outcome = match &link {
                    Some(LinkTarget { path: target, .. }) => {
                        let placed =
                            replace_with_link(self.dest_backend.as_ref(), target, &dest, &existing)
                                .await;
                        if placed.is_ok() {
                            self.bytes_done += size;
                        }
                        placed
                    }
                    None => match self.look_before_reading(source_backend, &source).await {
                        Ok(Original { mode, modified }) => {
                            time = modified;
                            // A Copy onto a file leaves that file's mode, as
                            // `cp` does; a Move brings its own, as a rename
                            // does. Set-ID bits are dropped: the kernel clears
                            // them when a file is written in place, so keeping
                            // them on new content would grant more than before.
                            let keeps_old = !self.is_move
                                && existing.kind == EntryKind::File
                                && !existing.is_symlink;
                            let mode = match keeps_old {
                                true => existing.mode.map(|old| NewMode {
                                    set: old & 0o777,
                                    original: mode.map_or(old, |new| new.original),
                                }),
                                false => mode,
                            };
                            replace_file(
                                source_backend,
                                self.dest_backend.as_ref(),
                                &source,
                                &dest,
                                &existing,
                                &mut Transfer {
                                    cancel: &self.cancel,
                                    bytes_done: &mut self.bytes_done,
                                    tx: &mut self.tx,
                                    mode,
                                    unset_modes: &mut self.unset_modes,
                                },
                            )
                            .await
                        }
                        Err(err) => Err(err),
                    },
                };
                self.note_written(&dest, Some(&was), &outcome).await;
                let written = Written {
                    at: dest,
                    modified: time,
                    replaced: true,
                };
                self.finish_file(source_backend, source, outcome, true, Some(written))
                    .await;
            }
            ConflictChoice::RenameCopy => {
                let to_folder = link
                    .as_ref()
                    .is_some_and(|link| link.leads_to == Some(EntryKind::Directory));
                let free = unique_rename_dest(self.dest_backend.as_ref(), &dest, to_folder).await;
                let target = match free {
                    Ok(target) => target,
                    Err(err) => {
                        self.errors.push((source, err));
                        return;
                    }
                };
                if !same && self.move_by_rename(&source, &target).await {
                    return;
                }
                self.landing = Some(MoveStep::Copied {
                    from: source.clone(),
                    to: target.clone(),
                });
                // Exclusive, so the fresh name can never truncate a file
                // that took it after `unique_rename_dest` looked.
                let options = WriteOptions {
                    create_new: true,
                    sync: self.is_move && !same,
                    owner_only: true,
                };
                let mut time = None;
                let outcome = match &link {
                    Some(link) => self.make_link(&link.path, &target, size).await,
                    None => match self.look_before_reading(source_backend, &source).await {
                        Ok(Original { mode, modified }) => {
                            time = modified;
                            copy_bytes(
                                source_backend,
                                self.dest_backend.as_ref(),
                                &source,
                                &target,
                                options,
                                &mut Transfer {
                                    cancel: &self.cancel,
                                    bytes_done: &mut self.bytes_done,
                                    tx: &mut self.tx,
                                    mode,
                                    unset_modes: &mut self.unset_modes,
                                },
                            )
                            .await
                        }
                        Err(err) => Err(err),
                    },
                };
                self.note_written(&target, None, &outcome).await;
                // Keep both onto itself keeps both, even for a Move: the
                // source is the original the copy sits beside.
                let written = Written {
                    at: target,
                    modified: time,
                    replaced: false,
                };
                self.finish_file(source_backend, source, outcome, !same, Some(written))
                    .await;
            }
        }
    }

    /// Looks at `source` right before the file is read: it may have waited
    /// for an answer since it was first looked at. Returns the mode and the
    /// time that the copy gets.
    ///
    /// For a Move this is also the look that the removal is checked against,
    /// so that what changed by then is in the copy. (A link copied as a link
    /// keeps the first look, from before its target was read.)
    async fn look_before_reading(
        &mut self,
        backend: &dyn Backend,
        source: &Location,
    ) -> Result<Original, VfsError> {
        let entry = match backend.metadata(source).await {
            Ok(entry) => Some(entry),
            Err(err) if self.is_move => return Err(err),
            // The read says what is wrong.
            Err(_) => None,
        };
        // A link to a file is copied as that file.
        let (mode, modified) = match &entry {
            Some(entry) if entry.is_symlink => match behind_link(backend, source).await {
                Some(file) => (file.mode, file.modified),
                None => (None, None),
            },
            Some(entry) => (entry.mode, entry.modified),
            None => (None, None),
        };
        if self.is_move
            && let Some(entry) = entry
        {
            self.before = Some(Seen::new(backend, source, entry).await);
        }
        Ok(Original {
            mode: new_mode(mode, self.is_move, self.umask),
            modified,
        })
    }

    /// Creates a link to `target` at `dest`, which must be free: anything
    /// there is "already exists", never replaced.
    async fn make_link(
        &mut self,
        target: &Path,
        dest: &Location,
        size: u64,
    ) -> Result<CopyOutcome, VfsError> {
        create_link(self.dest_backend.as_ref(), target, dest).await?;
        self.bytes_done += size;
        Ok(CopyOutcome::Done)
    }

    /// What tells the item at the destination `at` from others. Nothing for a
    /// Copy, which needs no undo.
    async fn identity_there(&self, at: &Location) -> Option<FileId> {
        if !self.is_move {
            return None;
        }
        self.dest_backend.identity(at).await.ok().flatten()
    }

    /// Moves `source` to `dest` with one no-replace rename, if this op may
    /// ([`Self::may_rename`]), and counts it as done. `false` means nothing
    /// happened and the caller carries on: the name is taken, or the rename
    /// failed in a way copying may not (another filesystem). The error is
    /// dropped on purpose; whatever is really wrong stops the copy too.
    async fn move_by_rename(&mut self, source: &Location, dest: &Location) -> bool {
        if !self.may_rename() {
            return false;
        }
        let renamed = self.dest_backend.rename_noreplace(source, dest).await;
        if renamed.is_err() {
            if may_have_arrived(&renamed) {
                self.arrive_if_changed(dest, None).await;
            }
            return false;
        }
        self.picked.arrive(dest);
        let id = self.identity_there(dest).await;
        self.record.push(MoveStep::Renamed {
            from: source.clone(),
            to: dest.clone(),
            id,
        });
        self.count_tree_done(dest).await;
        true
    }

    /// Tells [`Picked`] of a write to `at` that ended with `outcome`. `was`
    /// is what had the name before, or `None` for a free one.
    async fn note_written(
        &mut self,
        at: &Location,
        was: Option<&Seen>,
        outcome: &Result<CopyOutcome, VfsError>,
    ) {
        match outcome {
            Ok(CopyOutcome::Done | CopyOutcome::DoneLeavingOldFile(_)) => self.picked.arrive(at),
            _ => self.arrive_if_changed(at, was).await,
        }
    }

    /// A write to `at` failed. Something new counts as there, unless the name
    /// is as it was: free, or holding what `was`.
    async fn arrive_if_changed(&mut self, at: &Location, was: Option<&Seen>) {
        let now = self.dest_backend.metadata(at).await;
        let unchanged = match (was, now) {
            (None, Err(VfsError::NotFound { .. })) => true,
            (Some(was), Ok(now)) => {
                let id = self.dest_backend.identity(at).await.ok().flatten();
                now.is_symlink == was.entry.is_symlink && compare(Some(was), id, &now).is_ok()
            }
            _ => false,
        };
        if !unchanged {
            self.picked.arrive(at);
        }
    }

    /// Counts everything under `location` as done, for a folder settled in
    /// one step (the total from the pre-scan counted its files one by one).
    async fn count_tree_done(&mut self, location: &Location) {
        // Past a limit nothing was counted, and the bar just stays behind.
        if let Ok(size) = count_tree(&self.resolve, location, None, &self.cancel).await {
            self.files_done += size.files;
            self.bytes_done += size.bytes;
        }
        self.emit_progress();
    }

    /// A file that was skipped (or was already its own destination) still
    /// counts as done for progress, so a skip-heavy op reaches 100%.
    fn count_unwritten(&mut self, size: u64) {
        self.files_done += 1;
        self.bytes_done += size;
        self.emit_progress();
    }

    /// Books the result of one file's copy. Only a finished copy (written,
    /// closed, synced where asked, and in place) lets a Move remove its
    /// source, and only when `remove_source` says the source is not the
    /// copy's own original. Inside a folder that waits until the whole folder
    /// is done ([`Self::remove_moved`]).
    ///
    /// `written` is the file to date, `None` where nothing was written. A Copy
    /// dates it at once, a Move once the original is dealt with ([`times`]).
    async fn finish_file(
        &mut self,
        source_backend: &dyn Backend,
        source: Location,
        outcome: Result<CopyOutcome, VfsError>,
        remove_source: bool,
        written: Option<Written>,
    ) {
        let leftover = match outcome {
            Ok(CopyOutcome::Done) => None,
            Ok(CopyOutcome::DoneLeavingOldFile(err)) => Some(err),
            Ok(CopyOutcome::Cancelled(leftover)) => {
                self.cancelled = true;
                if let Some(err) = leftover {
                    self.errors.push((source, err));
                }
                return;
            }
            Err(err) => {
                self.errors.push((source, err));
                return;
            }
        };
        self.files_done += 1;
        self.emit_progress();
        if let Some(err) = leftover {
            self.errors.push((source.clone(), err));
        }
        if !self.is_move || !remove_source {
            if let Some(written) = written {
                let backend = self.dest_backend.as_ref();
                times::set_modified(backend, &written.at, written.modified).await;
            }
            return;
        }
        let replaced = written.as_ref().is_some_and(|written| written.replaced);
        let mut dating = match written {
            Some(written) => {
                let backend = self.dest_backend.as_ref();
                Some(times::Dating::new(backend, written.at, written.modified).await)
            }
            None => None,
        };
        let step = self.landing.take();
        let before = self.before.take();
        // Looked at by path, as the copy read it: if the path leads to another
        // file by now (a folder on the way was swapped for a link, say), the
        // copy may be of that one. The removal looks in the folder held open,
        // where nothing shows this.
        let mut by_path = check_unchanged(source_backend, &source, before.as_ref()).await;
        // What was replaced may have been the original, under another name,
        // and the new file looks like it.
        if by_path.is_ok()
            && replaced
            && let (Some(before), Some(dating)) = (&before, &mut dating)
            && dating.is_dated()
            && dating.may_be(before)
        {
            let apart = dating.mark(self.dest_backend.as_ref(), before).await
                && check_unchanged(source_backend, &source, Some(before))
                    .await
                    .is_ok();
            if !apart {
                by_path = Err(Kept::Other(VfsError::Other {
                    message: crate::tr!("move-file-maybe-same"),
                }));
            }
        }
        let copy = dating.as_ref().map(|dating| dating.at.clone());
        // Closed as soon as it is seen: a Cancel may end the Move before the
        // originals are looked at again.
        if by_path.is_err()
            && let Some(copy) = &copy
        {
            self.close_copy(&source, copy, true).await;
        }
        if self.in_partly_read() {
            // The original stays anyway, but a copy that is older than it
            // has to be said: not where the copy is about to be given up.
            if self.open.iter().all(|folder| folder.swap.is_none())
                && let Err(why) = by_path
            {
                let err = self.kept_error(why, &source, copy.as_ref(), true).await;
                self.errors.push((source, err));
            }
            if let Some(dating) = dating {
                dating.give(self.dest_backend.as_ref()).await;
            }
            return;
        }
        if !self.open.is_empty() {
            self.moved.push(Moved {
                source,
                before,
                stays: by_path.err(),
                copied_mode: None,
                folder: None,
                step,
                dating,
            });
            return;
        }
        // Its copy is open to more people; that is told at the end.
        if self.unset_modes.holds_back(&source) {
            if let Some(dating) = dating {
                dating.give(self.dest_backend.as_ref()).await;
            }
            return;
        }
        let removed = match by_path {
            Ok(()) => self.remove_original(&source, before, None).await,
            Err(why) => Err(why),
        };
        match removed {
            Ok(()) => step.into_iter().for_each(|step| self.record.push(step)),
            Err(why) => {
                let err = self.kept_error(why, &source, copy.as_ref(), true).await;
                self.errors.push((source, err));
            }
        }
        if let Some(dating) = dating {
            dating.give(self.dest_backend.as_ref()).await;
        }
    }

    /// Resolves a conflict to the destination to write to, for
    /// `copy_dir` (a folder meeting a non-folder): `Some(dest)` for
    /// Overwrite, a fresh name for Keep both, `None` for Skip or cancel, and
    /// for Keep both without a free name, which is reported here.
    async fn resolve_conflict(&mut self, source: &Location, dest: &Location) -> Option<Location> {
        match self.ask_conflict(source, dest).await? {
            ConflictChoice::Overwrite => Some(dest.clone()),
            ConflictChoice::Skip => None,
            ConflictChoice::RenameCopy => {
                match unique_rename_dest(self.dest_backend.as_ref(), dest, true).await {
                    Ok(free) => Some(free),
                    Err(err) => {
                        self.errors.push((source.clone(), err));
                        None
                    }
                }
            }
        }
    }

    /// Gets the answer to one conflict: reuses a remembered `apply_to_all`
    /// choice if there is one, otherwise prompts (must-deliver — see
    /// `send_event`) and awaits the answer. `None` means cancelled: a
    /// dropped reply channel (the progress UI was torn down mid-prompt) is
    /// treated as a cancel, because there is no sane default to fall back
    /// to for "should this overwrite", so this sets `self.cancelled` rather
    /// than guessing.
    async fn ask_conflict(&mut self, source: &Location, dest: &Location) -> Option<ConflictChoice> {
        let choice = match self.remembered {
            Some(choice) => choice,
            None => {
                let (reply_tx, mut reply_rx) = mpsc::channel(1);
                let asked_about = self.as_picked(source);
                let delivered = send_event(
                    &mut self.tx,
                    OpEvent::Conflict {
                        conflict: Conflict {
                            source: asked_about,
                            dest: dest.clone(),
                        },
                        reply: reply_tx,
                    },
                )
                .await;
                if !delivered {
                    self.cancelled = true;
                    return None;
                }
                match reply_rx.next().await {
                    Some(decision) => {
                        if decision.apply_to_all {
                            self.remembered = Some(decision.choice);
                        }
                        self.confirm_paths().await;
                        decision.choice
                    }
                    None => {
                        self.cancelled = true;
                        return None;
                    }
                }
            }
        };
        // The question may have been open for a long time.
        if let Err(err) = self.check_held(source).await {
            self.errors.push((source.clone(), err));
            return None;
        }
        Some(choice)
    }

    fn emit_progress(&mut self) {
        try_send_event(
            &mut self.tx,
            OpEvent::Progress {
                files_done: self.files_done,
                bytes_done: self.bytes_done,
            },
        );
    }
}

/// Fails if `source` is no longer what was copied ([`compare`]).
async fn check_unchanged(
    backend: &dyn Backend,
    source: &Location,
    before: Option<&Seen>,
) -> Result<(), Kept> {
    let id = match before {
        Some(_) => backend.identity(source).await.ok().flatten(),
        None => None,
    };
    compare(before, id, &backend.metadata(source).await?)
}

/// Fails if what is there now (`id` and `now`) is no longer what was copied: a
/// file that changed or was replaced since `before` was taken, or (with no
/// `before`) a folder that something else has taken the place of. A file is
/// told apart by kind, size, modification time and, where the backend has one,
/// identity.
fn compare(before: Option<&Seen>, id: Option<FileId>, now: &FileEntry) -> Result<(), Kept> {
    let changed = match before {
        Some(Seen { entry, id: then }) => {
            let same = id == *then
                && (now.kind, now.size, now.modified) == (entry.kind, entry.size, entry.modified);
            if same {
                check_not_made_private(entry.mode, now)?;
            }
            (!same).then(|| crate::tr!("move-file-changed"))
        }
        // `remove` takes a file or link as readily as an empty folder.
        None => (!is_real_directory(now)).then(|| crate::tr!("move-source-changed")),
    };
    match changed {
        Some(message) => Err(Kept::Other(VfsError::Other { message })),
        None => Ok(()),
    }
}

/// Fails if access for group or others was taken from the original `now` since
/// its copy was made with the mode `copied`: the original stays then.
fn check_not_made_private(copied: Option<u32>, now: &FileEntry) -> Result<(), Kept> {
    match (copied, now.mode) {
        (Some(copied), Some(mode)) if is_more_open(copied, mode) => Err(Kept::MadePrivate),
        _ => Ok(()),
    }
}

/// The error for a folder that wasn't read completely, worded for what
/// became of it in an operation of `kind`.
fn items_left_out(kind: OpKind) -> VfsError {
    let message = match kind {
        OpKind::Copy => crate::tr!("items-left-out-copy"),
        OpKind::Move => crate::tr!("items-left-out-move"),
        OpKind::Trash | OpKind::Delete => crate::tr!("items-left-out-delete"),
    };
    VfsError::Other { message }
}

/// The error for a location no backend serves.
fn no_backend(location: &Location) -> VfsError {
    VfsError::Other {
        message: crate::tr!("error-no-backend", scheme = location.scheme.as_str()),
    }
}

/// The error for a Move that can't tell whether source and destination are
/// one and the same, and so might remove the only copy.
fn identity_unknown(err: &VfsError) -> VfsError {
    VfsError::Other {
        message: crate::tr!("copy-identity-unknown", reason = err.to_string()),
    }
}

/// The mode of the file that the link `source` is copied as. The link's own
/// says nothing.
async fn behind_link(backend: &dyn Backend, source: &Location) -> Option<FileEntry> {
    let real = backend.real_path(source).await.ok()?;
    backend.metadata(&real).await.ok()
}

/// The link to make as a copy of the symlink `source`, or `None` to copy what
/// it leads to instead: a link to a file is copied as the file, and so is one
/// on a backend that can't read links at all. A link that couldn't be read or
/// followed is an error, never taken for a broken one.
async fn link_to_copy(
    source_backend: &dyn Backend,
    source: &Location,
) -> Result<Option<LinkTarget>, VfsError> {
    match source_backend.read_link(source).await {
        Ok(link) if matches!(link.leads_to, Some(EntryKind::Directory) | None) => Ok(Some(link)),
        Ok(_) | Err(VfsError::Unsupported { .. }) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Makes a link to `target` at `link`, and looks that it is really there: a
/// server may read the two in the other order, make a link somewhere else and
/// answer "OK", and a Move removes its source next.
async fn create_link(
    backend: &dyn Backend,
    target: &Path,
    link: &Location,
) -> Result<(), VfsError> {
    backend.symlink(target, link).await.map_err(link_error)?;
    match link_arrived(backend, link).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(link_missing()),
        Err(err) => Err(link_unchecked(link, &err)),
    }
}

/// Whether the link just made at `link` is there. An error means it can't be
/// told.
async fn link_arrived(backend: &dyn Backend, link: &Location) -> Result<bool, VfsError> {
    match backend.metadata(link).await {
        Ok(made) => Ok(made.is_symlink),
        Err(VfsError::NotFound { .. }) => Ok(false),
        Err(err) => Err(err),
    }
}

/// The error for a link that was made and then isn't there.
fn link_missing() -> VfsError {
    VfsError::Other {
        message: crate::tr!("copy-link-missing"),
    }
}

/// The error for a link that was made, stays at `link`, and could not be
/// looked at: it names the link, so nothing is left without a word.
fn link_unchecked(link: &Location, err: &VfsError) -> VfsError {
    VfsError::Other {
        message: crate::tr!(
            "copy-link-unchecked",
            name = file_name_of(link),
            reason = err.to_string()
        ),
    }
}

/// The error for a folder that finds a link at `dest`, put there after the
/// name was looked at. It is never filled through it.
fn link_in_the_way(dest: &Location) -> VfsError {
    VfsError::Other {
        message: crate::tr!("link-in-the-way", name = file_name_of(dest)),
    }
}

/// The error for a link going to a place that can't hold one.
fn link_unsupported() -> VfsError {
    VfsError::Other {
        message: crate::tr!("copy-link-unsupported"),
    }
}

/// Words a failure to create a link. A server can only say that it has no
/// links when asked to make one.
fn link_error(err: VfsError) -> VfsError {
    match err {
        VfsError::Unsupported { .. } => link_unsupported(),
        other => other,
    }
}

/// Whether two locations on `backend` are one and the same directory entry:
/// the same name in the same folder. For a symlink, where
/// [`Backend::same_file`] would compare what the two links lead to.
async fn same_entry(backend: &dyn Backend, a: &Location, b: &Location) -> Result<bool, VfsError> {
    match (a.parent(), b.parent()) {
        (Some(in_a), Some(in_b)) if a.path.file_name() == b.path.file_name() => {
            backend.same_file(&in_a, &in_b).await
        }
        _ => Ok(false),
    }
}

/// Why `source` can't go into `dest_dir`, if it is a folder and `dest_dir` is
/// that folder or lies inside it, or if that can't be told. A symlink to a
/// folder is not a folder here: the engine never walks into one.
async fn refuse_into_itself(
    dest_backend: &dyn Backend,
    is_move: bool,
    source: &Location,
    dest_dir: &Location,
) -> Option<VfsError> {
    if !same_backend(source, dest_dir) {
        return None;
    }
    // A source that can't be examined is reported by the copy itself.
    let entry = dest_backend.metadata(source).await.ok()?;
    if entry.kind != EntryKind::Directory {
        return None;
    }
    match dest_backend.is_inside(dest_dir, source).await {
        Ok(false) => None,
        Ok(true) => Some(into_itself(is_move)),
        Err(err) => Some(into_itself_unknown(&err)),
    }
}

/// The error for a folder that would be copied or moved into itself.
fn into_itself(is_move: bool) -> VfsError {
    VfsError::Other {
        message: if is_move {
            crate::tr!("move-into-itself")
        } else {
            crate::tr!("copy-into-itself")
        },
    }
}

/// The error for a folder that might be going into itself: it can't be told.
fn into_itself_unknown(err: &VfsError) -> VfsError {
    VfsError::Other {
        message: crate::tr!("copy-into-itself-unknown", reason = err.to_string()),
    }
}

enum CopyOutcome {
    Done,
    /// The copy is complete and in place, but the file it replaced could
    /// not be removed afterwards and is still there under a temporary
    /// name (only on a backend whose rename refuses to replace; see
    /// [`place_over`]). Reported, never silent.
    DoneLeavingOldFile(VfsError),
    /// Stopped with nothing put in place. Holds what to report if the
    /// partial file could not be removed.
    Cancelled(Option<VfsError>),
}

/// The running op's progress plumbing a byte copy updates: the cancel
/// flag, the byte count and the event channel. One struct (borrowing the
/// matching `ExecContext` fields) rather than three more parameters.
struct Transfer<'a> {
    cancel: &'a AtomicBool,
    bytes_done: &'a mut u64,
    tx: &'a mut mpsc::Sender<OpEvent>,
    /// The mode the new file gets when it is complete; `None` leaves it as
    /// it was created, for its owner only.
    mode: Option<NewMode>,
    unset_modes: &'a mut UnsetModes,
}

/// Copies `source` to a new file at `dest`, opened with `options`.
async fn copy_bytes(
    source_backend: &dyn Backend,
    dest_backend: &dyn Backend,
    source: &Location,
    dest: &Location,
    options: WriteOptions,
    transfer: &mut Transfer<'_>,
) -> Result<CopyOutcome, VfsError> {
    let read = source_backend.read(source).await?;
    // Returns before anything is written if `dest` can't be opened — in
    // particular, an exclusive create that finds the name taken leaves the
    // file there alone (nothing below runs, so nothing removes it).
    let write = dest_backend.write_with(dest, options).await?;
    let outcome = stream_into(read, write, dest_backend, dest, transfer).await?;
    if let CopyOutcome::Done = outcome {
        transfer
            .unset_modes
            .set(dest_backend, source, dest, transfer.mode)
            .await;
    }
    Ok(outcome)
}

/// Streams `read` into `write` (which is `dest`, already opened by the
/// caller), re-chunking whatever size the source backend's `read()`
/// produces into [`COPY_CHUNK_BYTES`]-sized writes. Checked for
/// cancellation on every chunk the *source* stream yields (finer-grained
/// than the output re-chunking), so a cancel lands well within one output
/// chunk of being requested rather than one whole re-chunked write.
///
/// On any failure or cancel `dest` is removed: the caller only ever passes
/// a file this op created, never one that held user data.
async fn stream_into(
    mut read: crate::core::vfs::ReadStream,
    mut write: crate::core::vfs::WriteSink,
    dest_backend: &dyn Backend,
    dest: &Location,
    transfer: &mut Transfer<'_>,
) -> Result<CopyOutcome, VfsError> {
    let write_err = |dest: &Location| VfsError::Other {
        message: crate::tr!("vfs-write-failed", location = dest.to_string()),
    };

    let mut buffer: Vec<u8> = Vec::with_capacity(COPY_CHUNK_BYTES);
    loop {
        if transfer.cancel.load(Ordering::Relaxed) {
            let _ = write.close().await;
            let leftover = dest_backend.remove(dest).await.err().map(|err| {
                eprintln!("skidbladnir: couldn't remove {dest} after a cancel: {err}");
                VfsError::Other {
                    message: crate::tr!("cancel-partial-left", name = file_name_of(dest)),
                }
            });
            return Ok(CopyOutcome::Cancelled(leftover));
        }
        match read.next().await {
            Some(Ok(chunk)) => {
                buffer.extend_from_slice(&chunk);
                if buffer.len() >= COPY_CHUNK_BYTES {
                    let flushed =
                        std::mem::replace(&mut buffer, Vec::with_capacity(COPY_CHUNK_BYTES));
                    let len = flushed.len() as u64;
                    if write.send(flushed).await.is_err() {
                        return Err(
                            abort_write(&mut write, dest_backend, dest, write_err(dest)).await
                        );
                    }
                    *transfer.bytes_done += len;
                    try_send_event(
                        transfer.tx,
                        OpEvent::Progress {
                            files_done: 0, // the caller (`copy_file`) overwrites this with the real count
                            bytes_done: *transfer.bytes_done,
                        },
                    );
                }
            }
            Some(Err(err)) => {
                let _ = write.close().await;
                let _ = dest_backend.remove(dest).await;
                return Err(err);
            }
            None => break,
        }
    }
    if !buffer.is_empty() {
        let len = buffer.len() as u64;
        if write.send(buffer).await.is_err() {
            return Err(abort_write(&mut write, dest_backend, dest, write_err(dest)).await);
        }
        *transfer.bytes_done += len;
    }
    // Closing is where a backend reports a write that failed on the way to
    // disk (ENOSPC on the final chunks, a failed fsync, a server refusing
    // the close): never treat a failed close as a finished copy.
    if let Err(err) = write.close().await {
        let _ = dest_backend.remove(dest).await;
        return Err(err);
    }
    Ok(CopyOutcome::Done)
}

/// Every temporary file the engine creates beside a destination starts
/// with one of these, so a leftover (the app was killed mid-copy) is
/// recognisable and never mistaken for user data. Hidden (leading dot) so
/// an in-flight copy doesn't flash through the folder view. The rest of
/// the name is the process id, the time and a counter (see [`temp_name`]),
/// never the destination's own name, so it always fits in `NAME_MAX`.
///
/// `PARTIAL_PREFIX`: the new content of an Overwrite, before it is renamed
/// over the old file. `REPLACED_PREFIX`: the old file, moved aside only on
/// a backend whose rename refuses to replace (see [`place_over`]).
pub const PARTIAL_PREFIX: &str = ".midgard-files-partial-";
pub const REPLACED_PREFIX: &str = ".midgard-files-replaced-";

/// How many fresh temporary names [`open_temp_sibling`] tries before
/// giving up. A clash needs another file to hold this exact pid-time-
/// counter name, so a second attempt is already belt and braces.
const TEMP_NAME_ATTEMPTS: usize = 8;

/// A fresh temporary file name: `prefix`, then pid, nanoseconds and a
/// per-process counter in hex. Unique within this process by the counter,
/// and across processes by the pid; uniqueness is still *checked* by the
/// exclusive create, never assumed.
fn temp_name(prefix: &str) -> OsString {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    OsString::from(format!("{prefix}{:x}-{nanos:x}-{n:x}", std::process::id()))
}

/// Creates a temporary file beside `dest` (same folder, so on a local
/// disk the final rename is atomic: same filesystem), exclusively and
/// with `sync` and `owner_only` set (nobody else can read the new content
/// while it is written; `replace_file` sets the final mode), trying a
/// fresh name from `names` whenever one is taken. Returns the temporary
/// location and its open sink.
///
/// "Taken" is either `AlreadyExists` or any failure after which the name
/// turns out to exist. SFTP's backend turns OpenSSH's generic failure for an
/// `EXCLUDE` clash into `AlreadyExists` itself, but a server that answers a
/// clash with another status would still slip through, so the name is looked
/// at too.
///
/// Any other failure is returned as is. In particular a folder that isn't
/// writable fails here even when the file itself is: replacing a file
/// safely needs a second name in its folder, and truncating it in place
/// instead is exactly what lost data before, so there is no fallback.
async fn open_temp_sibling(
    dest_backend: &dyn Backend,
    dest: &Location,
    names: &mut (dyn FnMut() -> OsString + Send),
) -> Result<(Location, crate::core::vfs::WriteSink), VfsError> {
    let Some(parent) = dest.parent() else {
        return Err(VfsError::IsADirectory {
            location: dest.to_string(),
        });
    };
    let options = WriteOptions {
        create_new: true,
        sync: true,
        owner_only: true,
    };
    for _ in 0..TEMP_NAME_ATTEMPTS {
        let temp = parent.join(names());
        match dest_backend.write_with(&temp, options).await {
            Ok(sink) => return Ok((temp, sink)),
            Err(VfsError::AlreadyExists { .. }) => continue,
            // Not ours (the create failed), so nothing to remove: just a
            // name somebody else holds.
            Err(_) if dest_backend.metadata(&temp).await.is_ok() => continue,
            Err(err) => return Err(err),
        }
    }
    Err(VfsError::AlreadyExists {
        location: dest.to_string(),
    })
}

/// Overwrite, safely: copies `source` into a temporary sibling of `dest`
/// ([`open_temp_sibling`]), closes it (synced), and only then puts it in
/// `dest`'s place ([`place_over`]). Until that last step `dest` is never
/// opened, so a failed read, a failed write, a failed sync or a cancel
/// leaves it byte for byte as it was, and the temporary file is removed
/// (by [`stream_into`]).
///
/// Because `dest` is replaced by a rename and never written through, a
/// symlink at `dest` is replaced by the new file; its target is untouched.
///
/// `existing` is what `dest` held (from `metadata`, which does not follow
/// symlinks): a folder is refused, as the old in-place write refused it.
///
/// Permissions never widen early: the temporary file is created owner-only
/// (`0o600`), and gets its mode (`transfer.mode`) when it is complete, before
/// it is put in place. Where that can't be set, the new file stays owner-only,
/// which is reported ([`UnsetModes`]).
async fn replace_file(
    source_backend: &dyn Backend,
    dest_backend: &dyn Backend,
    source: &Location,
    dest: &Location,
    existing: &crate::core::fs::entry::FileEntry,
    transfer: &mut Transfer<'_>,
) -> Result<CopyOutcome, VfsError> {
    if existing.kind == EntryKind::Directory {
        return Err(VfsError::IsADirectory {
            location: dest.to_string(),
        });
    }
    let read = source_backend.read(source).await?;
    let (temp, write) =
        open_temp_sibling(dest_backend, dest, &mut || temp_name(PARTIAL_PREFIX)).await?;
    let streamed = stream_into(read, write, dest_backend, &temp, transfer).await?;
    if let CopyOutcome::Cancelled(_) = streamed {
        return Ok(streamed);
    }
    let told = transfer.unset_modes.count();
    transfer
        .unset_modes
        .set(dest_backend, source, &temp, transfer.mode)
        .await;
    let placed = place_over(dest_backend, &temp, dest).await;
    // The new file is not there, so nothing is to be said of its mode.
    if placed.is_err() {
        transfer.unset_modes.forget_since(told);
    }
    placed
}

/// Overwrite with a link, as safely as [`replace_file`]: makes the link to
/// `target` under a temporary name and then puts it in `dest`'s place.
async fn replace_with_link(
    dest_backend: &dyn Backend,
    target: &Path,
    dest: &Location,
    existing: &crate::core::fs::entry::FileEntry,
) -> Result<CopyOutcome, VfsError> {
    let is_folder = VfsError::IsADirectory {
        location: dest.to_string(),
    };
    if existing.kind == EntryKind::Directory {
        return Err(is_folder);
    }
    let parent = dest.parent().ok_or(is_folder)?;
    for _ in 0..TEMP_NAME_ATTEMPTS {
        let temp = parent.join(temp_name(PARTIAL_PREFIX));
        match dest_backend.symlink(target, &temp).await {
            Ok(()) => {}
            Err(VfsError::AlreadyExists { .. }) => continue,
            Err(err) => return Err(link_error(err)),
        }
        return match link_arrived(dest_backend, &temp).await {
            Ok(true) => place_over(dest_backend, &temp, dest).await,
            Ok(false) => Err(link_missing()),
            // Made here under a name nobody else uses, so it may go again.
            Err(err) => match dest_backend.remove(&temp).await {
                Ok(()) | Err(VfsError::NotFound { .. }) => Err(err),
                Err(_) => Err(link_unchecked(&temp, &err)),
            },
        };
    }
    Err(VfsError::AlreadyExists {
        location: dest.to_string(),
    })
}

/// Puts the finished temporary file `temp` in `dest`'s place. Both are in
/// one folder. In every failure `temp` is removed (the source still has the
/// data), except the stranded case below.
///
/// **Local:** `rename(2)` replaces `dest` atomically: every reader sees
/// either the old file or the new one, complete. If it fails, `dest` is
/// untouched and the error is returned. Nothing else is ever tried there.
///
/// **A backend whose rename refuses an existing target**, and says so with
/// [`VfsError::AlreadyExists`] (SFTP: the `SSH_FXP_RENAME` russh-sftp sends
/// is plain v3 rename, which OpenSSH's server answers with a failure when
/// the target exists; the atomic `posix-rename@openssh.com` extension isn't
/// reachable through russh-sftp's high-level session): `dest` is first
/// renamed aside to a [`REPLACED_PREFIX`] name, `temp` renamed into place,
/// and the old file removed. Not atomic: between the two renames `dest` is
/// briefly absent, but both versions exist at every moment:
/// - the second rename fails: the old file is renamed back and `temp`
///   removed; the copy fails with the original untouched;
/// - renaming back fails too (connection lost, or something else took the
///   name): nothing is removed, and the error names where the new copy and
///   the old file both are;
/// - only removing the old file fails: the copy is done, and the leftover
///   is reported ([`CopyOutcome::DoneLeavingOldFile`]).
///
/// All renames after the first are no-replace: `dest` is free then, so a
/// file that appears there meanwhile is not the one the person agreed to
/// replace.
///
/// A folder at `dest` (it can have been swapped in while the conflict prompt
/// was open) is refused with the usual "is a folder" wording and never moved
/// aside. Any other failure of the first rename is returned as it is.
async fn place_over(
    dest_backend: &dyn Backend,
    temp: &Location,
    dest: &Location,
) -> Result<CopyOutcome, VfsError> {
    let Err(first) = dest_backend.rename(temp, dest).await else {
        return Ok(CopyOutcome::Done);
    };
    // Looked at again now, without following a symlink (a symlink is fine:
    // it is replaced, never followed).
    let refused = match dest_backend.metadata(dest).await {
        Ok(entry) if entry.kind == EntryKind::Directory => Some(VfsError::IsADirectory {
            location: dest.to_string(),
        }),
        Ok(_) if matches!(first, VfsError::AlreadyExists { .. }) => None,
        _ => Some(first.clone()),
    };
    let backup = dest
        .parent()
        .map(|parent| parent.join(temp_name(REPLACED_PREFIX)));
    let (None, Some(backup)) = (refused.clone(), backup) else {
        let _ = dest_backend.remove(temp).await;
        return Err(refused.unwrap_or(first));
    };
    if dest_backend.rename_noreplace(dest, &backup).await.is_err() {
        // The answer may be all that was lost, with the old file moved.
        let never_moved = matches!(
            dest_backend.metadata(&backup).await,
            Err(VfsError::NotFound { .. })
        );
        // Twice, so that one lost request doesn't cost it its name.
        let back = never_moved
            || dest_backend.rename_noreplace(&backup, dest).await.is_ok()
            || dest_backend.rename_noreplace(&backup, dest).await.is_ok();
        let _ = dest_backend.remove(temp).await;
        return Err(if back {
            first
        } else {
            VfsError::Other {
                message: crate::tr!(
                    "copy-replace-moved-aside",
                    name = file_name_of(dest),
                    old = file_name_of(&backup)
                ),
            }
        });
    }
    match dest_backend.rename_noreplace(temp, dest).await {
        Ok(()) => match dest_backend.remove(&backup).await {
            Ok(()) => Ok(CopyOutcome::Done),
            Err(_) => Ok(CopyOutcome::DoneLeavingOldFile(VfsError::Other {
                message: crate::tr!("copy-replaced-file-kept", old = file_name_of(&backup)),
            })),
        },
        Err(second) => {
            if dest_backend.rename_noreplace(&backup, dest).await.is_ok() {
                let _ = dest_backend.remove(temp).await;
                Err(second)
            } else {
                Err(VfsError::Other {
                    message: crate::tr!(
                        "copy-replace-stranded",
                        new = file_name_of(temp),
                        old = file_name_of(&backup)
                    ),
                })
            }
        }
    }
}

/// A location's last component for wording (the catalogue's filename rule:
/// lossy only at display time).
fn file_name_of(location: &Location) -> String {
    location
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A write failed mid-copy: closes the sink to learn the backend's real
/// error (falling back to `fallback` when close succeeds), removes the
/// partial `dest`, and returns the error to report. A truncated file must
/// never be left looking like a finished copy.
async fn abort_write(
    write: &mut crate::core::vfs::WriteSink,
    dest_backend: &dyn Backend,
    dest: &Location,
    fallback: VfsError,
) -> VfsError {
    let err = write.close().await.err().unwrap_or(fallback);
    let _ = dest_backend.remove(dest).await;
    err
}

/// How many times [`ExecContext::make_folder_beside`] looks for a free name
/// again after losing one to another program.
const FREE_NAME_ATTEMPTS: usize = 8;

/// Computes a "keep both" destination for [`ConflictChoice::RenameCopy`]:
/// `name (copy).ext`, then `name (copy 2).ext`, `name (copy 3).ext`, … —
/// the first that doesn't already exist at the destination. An error when
/// all 999 are taken; never `dest` itself, which a caller would take for
/// Overwrite.
///
/// A folder has no extension: `v1.2` becomes `v1.2 (copy)`.
async fn unique_rename_dest(
    dest_backend: &dyn Backend,
    dest: &Location,
    is_folder: bool,
) -> Result<Location, VfsError> {
    let (stem, extension) = if is_folder {
        (
            dest.path.file_name().unwrap_or_default().to_owned(),
            OsString::new(),
        )
    } else {
        split_extension(&dest.path)
    };
    for n in 1..1000u32 {
        // The catalogue holds the wording and its order, but takes text
        // only, so markers stand in for the name's bytes.
        let pattern = if n == 1 {
            crate::tr!("copy-name", stem = STEM_MARK, extension = EXTENSION_MARK)
        } else {
            crate::tr!(
                "copy-name-numbered",
                stem = STEM_MARK,
                n = n.to_string(),
                extension = EXTENSION_MARK
            )
        };
        let candidate_name = fill_name(&pattern, &stem, &extension);
        let Some(parent) = dest.parent() else {
            break;
        };
        let candidate = parent.join(candidate_name);
        if dest_backend.metadata(&candidate).await.is_err() {
            return Ok(candidate);
        }
    }
    Err(VfsError::Other {
        message: crate::tr!("copy-names-taken", name = file_name_of(dest)),
    })
}

/// Stand-ins for the stem and the extension in a "copy" name pattern:
/// control characters, which no catalogue wording holds.
const STEM_MARK: &str = "\x01";
const EXTENSION_MARK: &str = "\x02";

/// Builds a file name from `pattern`, putting the exact bytes of `stem` and
/// `extension` where their marks are. A name need not be valid UTF-8, so it
/// must never pass through a `String` on its way to disk.
fn fill_name(pattern: &str, stem: &OsStr, extension: &OsStr) -> OsString {
    let mut name = OsString::new();
    for piece in pattern.split_inclusive(['\u{1}', '\u{2}']) {
        if let Some(text) = piece.strip_suffix(STEM_MARK) {
            name.push(text);
            name.push(stem);
        } else if let Some(text) = piece.strip_suffix(EXTENSION_MARK) {
            name.push(text);
            name.push(extension);
        } else {
            name.push(piece);
        }
    }
    name
}

/// Splits a file name's stem from its extension (including the leading
/// `.`), the way a human expects "report.tar.gz" ->
/// ("report.tar", ".gz") — only the *last* dot counts, so a dotfile with
/// no other dot (".bashrc") is treated as having no extension (stem
/// ".bashrc", extension "") rather than an empty stem, matching every
/// mainstream file manager's "keep both" naming. Splits the raw bytes, so a
/// name that is not valid UTF-8 comes through unchanged.
fn split_extension(path: &std::path::Path) -> (OsString, OsString) {
    use std::os::unix::ffi::OsStrExt;
    let name = path.file_name().unwrap_or_default().as_bytes();
    let dot = match name.iter().rposition(|&byte| byte == b'.') {
        Some(0) | None => name.len(),
        Some(dot) => dot,
    };
    let (stem, extension) = name.split_at(dot);
    let owned = |bytes| OsStr::from_bytes(bytes).to_owned();
    (owned(stem), owned(extension))
}

/// The scan before a copy or move: how many files and bytes `source` holds.
///
/// `Err` when it can't be walked to the end, found here while nothing has
/// changed yet: folders nested deeper than [`MAX_WALK_DEPTH`], or a path too
/// long for the system, here or (when that is local) at `dest`. Anything
/// else that can't be read is left out, which only makes the progress bar
/// read slightly optimistic; the copy itself reports it.
async fn count_tree(
    resolve: &Resolve,
    source: &Location,
    dest: Option<&Location>,
    cancel: &AtomicBool,
) -> Result<TreeSize, VfsError> {
    let mut size = TreeSize::default();
    let Some(backend) = resolve(source) else {
        return Ok(size);
    };
    let length = |location: &Location| location.path.as_os_str().len();
    let grows_by = dest
        .filter(|dest| dest.is_local())
        .map(|dest| (length(source), length(dest)));
    // Still to be looked at, and how many folders it is inside.
    let mut pending = vec![(source.clone(), 0)];
    while let Some((location, depth)) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Some((from, to)) = grows_by
            && length(&location).saturating_sub(from) + to >= PATH_MAX
        {
            return Err(VfsError::PathTooLong);
        }
        let meta = match backend.metadata(&location).await {
            Ok(meta) => meta,
            Err(err) if is_limit(&err) => return Err(err),
            Err(_) => continue,
        };
        if meta.kind != EntryKind::Directory {
            size.files += 1;
            size.bytes += meta.size;
            continue;
        }
        if depth >= MAX_WALK_DEPTH {
            return Err(VfsError::TooDeep);
        }
        match backend.list(&location).await {
            Ok(children) => pending.extend(
                children
                    .iter()
                    .map(|child| (location.join(&child.name), depth + 1)),
            ),
            Err(err) if is_limit(&err) => return Err(err),
            Err(_) => {}
        }
    }
    Ok(size)
}

/// What [`count_tree`] counted.
#[derive(Default)]
struct TreeSize {
    files: usize,
    bytes: u64,
}

/// Delivers `event`, retrying through a full channel rather than dropping
/// it — for events a consumer must never miss (`Started`, `Conflict`,
/// `Finished`, `Cancelled`, `CancelledWithErrors`). Unlike `DirEvent`'s progress-style events
/// (`modules::local`'s `send_or_mark_overflow`, where a later event
/// supersedes an earlier dropped one), missing a `Conflict` would strand
/// the op waiting on an answer nobody was ever asked for, and missing
/// `Finished`/`Cancelled` would leave the UI thinking an op is still
/// running forever. Still never a hard block on the worker thread
/// (CLAUDE.md's bounded/`try_send` bridging rule): a full channel yields
/// via `tokio::task::yield_now` rather than blocking, and a *closed*
/// channel (the UI tore down the progress subscription — e.g. the app is
/// shutting down) ends the retry loop and returns `false` so the caller
/// can stop the op instead of retrying forever into the void.
async fn send_event(tx: &mut mpsc::Sender<OpEvent>, event: OpEvent) -> bool {
    loop {
        match tx.try_send(event.clone()) {
            Ok(()) => return true,
            Err(err) if err.is_full() => {
                tokio::task::yield_now().await;
                continue;
            }
            Err(_) => return false,
        }
    }
}

/// Best-effort delivery for high-frequency events (`FileStarted`,
/// `Progress`) where a full channel just drops this one — the next such
/// event supersedes it, same reasoning as `modules::local`'s watch bridge.
fn try_send_event(tx: &mut mpsc::Sender<OpEvent>, event: OpEvent) {
    let _ = tx.try_send(event);
}

#[cfg(test)]
mod cancel_tests;
#[cfg(test)]
mod changed_tests;
#[cfg(test)]
mod date_tests;
#[cfg(test)]
pub(in crate::core::fs) mod depth_tests;
#[cfg(test)]
mod mode_tests;
#[cfg(test)]
mod private_tests;
#[cfg(test)]
mod undo_tests;

/// Data-safety tests for Overwrite, same-file copies, failed and cancelled
/// writes and Move's source removal (issue #119). Every assertion is on
/// file *content*, with distinct bytes on each side. Kept apart from
/// `tests` (with its own temp-dir helper) so other work appending to that
/// module merges cleanly.
#[cfg(test)]
mod safety_tests {
    mod link_tests;
    mod swap_tests;
    mod unread_tests;

    use super::*;
    use crate::core::fs::entry::FileEntry;
    use crate::core::vfs::{DirEvent, FsStats, ReadStream, WriteSink};
    use crate::modules::local::LocalBackend;
    use crate::test_dir::TestDir;
    use async_trait::async_trait;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll};
    use std::time::SystemTime;

    /// A fresh directory (pid + time + per-process counter: see
    /// `tests::tempdir` for why the counter matters).
    fn tempdir() -> TestDir {
        TestDir::new("ops")
    }

    /// Every engine temporary (`PARTIAL_PREFIX`/`REPLACED_PREFIX`) in `dir`.
    fn temporaries(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".midgard-files-"))
            .collect()
    }

    /// 3.5 MiB of a repeating pattern: four engine writes (1 + 1 + 1 +
    /// 0.5 MiB), so "first", "middle" and "last" chunk are distinct sends.
    fn new_bytes() -> Vec<u8> {
        (0..(3 * COPY_CHUNK_BYTES + COPY_CHUNK_BYTES / 2))
            .map(|i| (i % 251) as u8)
            .collect()
    }

    const OLD: &[u8] = b"the original destination, which must survive";

    // ── a destination backend with injected failures ─────────────────────

    /// What goes wrong in [`FaultyBackend`]'s write sink.
    #[derive(Clone)]
    enum Fault {
        None,
        /// The n-th `send` (1-based) fails, like a disk filling up or a
        /// server refusing a write.
        FailSend(usize),
        /// Every send succeeds; `close` fails, like a failed fsync.
        FailClose,
        /// Raise the op's cancel flag during the n-th send.
        CancelAtSend(usize, Arc<AtomicBool>),
        /// At `close`, record whether this source path still exists.
        WatchSource(PathBuf, Arc<Mutex<Option<bool>>>),
        /// At the first `send`, record the permission bits of the file
        /// being written (what others could read while it is written).
        RecordMode(Arc<Mutex<Option<u32>>>),
    }

    /// How [`FaultyBackend::rename`] behaves.
    #[derive(Clone, Copy, PartialEq)]
    enum Renames {
        /// The local backend's: replaces an existing target.
        Replace,
        /// Refuses an existing target, like SFTP v3 on OpenSSH.
        NoReplace,
        /// `NoReplace`, and also refuses to rename a `PARTIAL_PREFIX`
        /// temporary at all, so the new file can never be put in place.
        NoReplaceNoTemp,
        /// `NoReplaceNoTemp`, and a `REPLACED_PREFIX` file can't be renamed
        /// back either: the connection "dropped" mid-replace.
        Stranded,
        /// `NoReplace`, and moving anything aside to a `REPLACED_PREFIX`
        /// name fails.
        NoAside,
        /// Refuses an existing target the first time it is asked, then
        /// replaces: a backend no later step can lean on.
        NoReplaceOnce,
        /// Source and destination are on different filesystems.
        CrossDevice,
        /// Every rename fails.
        RefuseAll,
    }

    /// What [`FaultyBackend`] says about creating links.
    #[derive(Clone, Copy, PartialEq)]
    enum Links {
        Work,
        /// No `Caps::SYMLINK`.
        Unclaimed,
        /// Claimed, then refused when asked: an SFTP server without them.
        Refused,
        /// Answers "OK", but the link is not where it was asked for.
        Lost,
        /// Made, but the connection drops before it can be looked at.
        /// `stuck`: and it can't be removed either.
        Unseen {
            stuck: bool,
        },
    }

    /// The local backend with injected faults and a choice of rename
    /// semantics: a stand-in for a remote (or failing) backend, since
    /// there is no fake SFTP session.
    struct FaultyBackend {
        inner: LocalBackend,
        fault: Fault,
        renames: Renames,
        /// Every rename asked for, `(from, to)`, refused ones included.
        renamed: Arc<Mutex<Vec<(PathBuf, PathBuf)>>>,
        /// Removing a `REPLACED_PREFIX` file fails.
        keep_replaced: bool,
        /// `read` streams this many chunks, then fails.
        read_fails_after: Option<usize>,
        /// `same_file` can't examine its arguments.
        identity_fails: bool,
        /// An exclusive create onto a taken name fails the way OpenSSH
        /// answers it: a generic failure, not `AlreadyExists`.
        generic_exclusive_clash: bool,
        /// When a `PARTIAL_PREFIX` temporary is renamed, record whether
        /// this source path still exists.
        source_at_place: Option<(PathBuf, Arc<Mutex<Option<bool>>>)>,
        /// Another program takes the name first for this many `mkdir`s.
        mkdir_races: Mutex<usize>,
        links: Links,
        /// The links made while `links` is [`Links::Unseen`].
        unseen: Mutex<Vec<PathBuf>>,
        /// Create this file as soon as something is renamed to a
        /// `REPLACED_PREFIX` name.
        plant_after_aside: Option<PathBuf>,
    }

    impl FaultyBackend {
        fn new(fault: Fault) -> Self {
            FaultyBackend {
                inner: LocalBackend::new(),
                fault,
                renames: Renames::Replace,
                renamed: Arc::new(Mutex::new(Vec::new())),
                keep_replaced: false,
                read_fails_after: None,
                identity_fails: false,
                generic_exclusive_clash: false,
                source_at_place: None,
                mkdir_races: Mutex::new(0),
                links: Links::Work,
                unseen: Mutex::new(Vec::new()),
                plant_after_aside: None,
            }
        }

        fn renames(mut self, renames: Renames) -> Self {
            self.renames = renames;
            self
        }
    }

    fn name_starts(path: &Path, prefix: &str) -> bool {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(prefix))
    }

    struct FaultySink {
        inner: WriteSink,
        path: PathBuf,
        sent: usize,
        fault: Fault,
    }

    fn injected(what: &str) -> VfsError {
        VfsError::Other {
            message: format!("injected {what} failure"),
        }
    }

    impl futures::sink::Sink<Vec<u8>> for FaultySink {
        type Error = VfsError;

        fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), VfsError>> {
            self.get_mut().inner.as_mut().poll_ready(cx)
        }

        fn start_send(self: Pin<&mut Self>, item: Vec<u8>) -> Result<(), VfsError> {
            let this = self.get_mut();
            this.sent += 1;
            match &this.fault {
                Fault::FailSend(n) if *n == this.sent => return Err(injected("write")),
                Fault::CancelAtSend(n, flag) if *n == this.sent => {
                    flag.store(true, Ordering::Relaxed);
                }
                Fault::RecordMode(seen) if this.sent == 1 => {
                    let mode = std::fs::symlink_metadata(&this.path)
                        .map(|meta| meta.permissions().mode() & 0o777)
                        .ok();
                    *seen.lock().unwrap() = mode;
                }
                _ => {}
            }
            this.inner.as_mut().start_send(item)
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), VfsError>> {
            self.get_mut().inner.as_mut().poll_flush(cx)
        }

        fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), VfsError>> {
            let this = self.get_mut();
            let closed = futures::ready!(this.inner.as_mut().poll_close(cx));
            match &this.fault {
                Fault::FailClose => Poll::Ready(Err(injected("sync"))),
                Fault::WatchSource(path, seen) => {
                    *seen.lock().unwrap() = Some(path.exists());
                    Poll::Ready(closed)
                }
                _ => Poll::Ready(closed),
            }
        }
    }

    #[async_trait]
    impl Backend for FaultyBackend {
        fn scheme(&self) -> &'static str {
            "file"
        }
        fn caps(&self) -> Caps {
            let mut caps = self.inner.caps();
            caps.set(Caps::SYMLINK, self.links != Links::Unclaimed);
            caps
        }
        async fn list(&self, l: &Location) -> Result<Vec<FileEntry>, VfsError> {
            self.inner.list(l).await
        }
        async fn metadata(&self, l: &Location) -> Result<FileEntry, VfsError> {
            if self.unseen.lock().unwrap().contains(&l.path) {
                return Err(VfsError::Unavailable {
                    message: "the connection to the server was lost".to_owned(),
                });
            }
            self.inner.metadata(l).await
        }
        async fn read(&self, l: &Location) -> Result<ReadStream, VfsError> {
            let stream = self.inner.read(l).await?;
            let Some(good) = self.read_fails_after else {
                return Ok(stream);
            };
            // `good` real chunks, then one error: a source that fails
            // part-way (a disk error, a dropped connection).
            let failure = futures::stream::once(async { Err(injected("read")) });
            Ok(stream.take(good).chain(failure).boxed())
        }
        async fn write(&self, l: &Location) -> Result<WriteSink, VfsError> {
            self.write_with(l, WriteOptions::default()).await
        }
        async fn write_with(
            &self,
            l: &Location,
            options: WriteOptions,
        ) -> Result<WriteSink, VfsError> {
            let inner = match self.inner.write_with(l, options).await {
                Err(VfsError::AlreadyExists { .. }) if self.generic_exclusive_clash => {
                    return Err(VfsError::Other {
                        message: "Failure".to_owned(),
                    });
                }
                other => other?,
            };
            Ok(Box::pin(FaultySink {
                inner,
                path: l.path.clone(),
                sent: 0,
                fault: self.fault.clone(),
            }))
        }
        async fn same_file(&self, a: &Location, b: &Location) -> Result<bool, VfsError> {
            if self.identity_fails {
                return Err(VfsError::Unavailable {
                    message: "the connection to the server was lost".to_owned(),
                });
            }
            self.inner.same_file(a, b).await
        }
        async fn is_inside(&self, l: &Location, folder: &Location) -> Result<bool, VfsError> {
            if self.identity_fails {
                return Err(VfsError::Unavailable {
                    message: "the connection to the server was lost".to_owned(),
                });
            }
            self.inner.is_inside(l, folder).await
        }
        async fn real_path(&self, l: &Location) -> Result<Location, VfsError> {
            self.inner.real_path(l).await
        }
        async fn mkdir(&self, l: &Location) -> Result<(), VfsError> {
            {
                let mut races = self.mkdir_races.lock().unwrap();
                if *races > 0 {
                    *races -= 1;
                    std::fs::create_dir(&l.path).unwrap();
                }
            }
            self.inner.mkdir(l).await
        }
        async fn symlink(&self, target: &Path, link: &Location) -> Result<(), VfsError> {
            if self.links == Links::Lost {
                return Ok(());
            }
            if let Links::Unseen { .. } = self.links {
                self.unseen.lock().unwrap().push(link.path.clone());
            } else if self.links != Links::Work {
                return Err(VfsError::Unsupported {
                    operation: "that operation".to_owned(),
                });
            }
            self.inner.symlink(target, link).await
        }
        async fn rename(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
            self.renamed
                .lock()
                .unwrap()
                .push((from.path.clone(), to.path.clone()));
            let from_temp = name_starts(&from.path, PARTIAL_PREFIX);
            let from_replaced = name_starts(&from.path, REPLACED_PREFIX);
            let to_replaced = name_starts(&to.path, REPLACED_PREFIX);
            let target_taken = std::fs::symlink_metadata(&to.path).is_ok();
            let refused = match self.renames {
                Renames::Replace => false,
                Renames::NoReplace => target_taken,
                Renames::NoReplaceNoTemp => target_taken || from_temp,
                Renames::Stranded => target_taken || from_temp || from_replaced,
                Renames::NoAside => target_taken || to_replaced,
                Renames::NoReplaceOnce => target_taken && self.renamed.lock().unwrap().len() == 1,
                // Within the destination folder a rename still works.
                Renames::CrossDevice if from.path.parent() != to.path.parent() => {
                    return Err(VfsError::CrossDevice {
                        message: "Invalid cross-device link".to_owned(),
                    });
                }
                Renames::CrossDevice => false,
                Renames::RefuseAll => true,
            };
            if refused && target_taken && self.renames != Renames::RefuseAll {
                // What the `Backend::rename` contract asks of such a backend.
                return Err(VfsError::AlreadyExists {
                    location: to.to_string(),
                });
            }
            if refused {
                return Err(VfsError::Other {
                    message: "Failure".to_owned(),
                });
            }
            if from_temp && let Some((source, seen)) = &self.source_at_place {
                *seen.lock().unwrap() = Some(source.exists());
            }
            self.inner.rename(from, to).await?;
            if to_replaced && let Some(path) = &self.plant_after_aside {
                std::fs::write(path, b"planted").unwrap();
            }
            Ok(())
        }
        async fn remove(&self, l: &Location) -> Result<(), VfsError> {
            if self.keep_replaced && name_starts(&l.path, REPLACED_PREFIX) {
                return Err(injected("remove"));
            }
            if self.links == (Links::Unseen { stuck: true }) {
                return Err(injected("remove"));
            }
            self.inner.remove(l).await
        }
        async fn set_times(
            &self,
            l: &Location,
            a: Option<SystemTime>,
            m: Option<SystemTime>,
        ) -> Result<(), VfsError> {
            self.inner.set_times(l, a, m).await
        }
        async fn set_permissions(&self, l: &Location, mode: u32) -> Result<(), VfsError> {
            self.inner.set_permissions(l, mode).await
        }
        async fn statfs(&self, l: &Location) -> Result<FsStats, VfsError> {
            self.inner.statfs(l).await
        }
        fn watch(&self, _: &Location) -> Option<futures::stream::BoxStream<'static, DirEvent>> {
            None
        }
    }

    // ── driving one file through the engine ──────────────────────────────

    /// The engine's per-op state with every conflict answered `choice`
    /// (as if "apply to all" had been chosen), so `copy_file` runs without
    /// a UI. Returns the receiver too: it must stay alive for the events.
    fn context(
        dest_backend: Box<dyn Backend>,
        is_move: bool,
        choice: ConflictChoice,
        cancel: Arc<AtomicBool>,
    ) -> (ExecContext, mpsc::Receiver<OpEvent>) {
        let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let ctx = ExecContext {
            resolve: Arc::new(crate::modules::resolve),
            cancel,
            tx,
            dest_backend,
            files_done: 0,
            bytes_done: 0,
            remembered: Some(choice),
            remembered_link: None,
            is_move,
            root: Location::local("/nowhere"), // the merge tests set it
            rename_moves: false,               // the copy path; the rename tests set it
            open: Vec::new(),
            moved: Vec::new(),
            record: MoveRecord::default(),
            landing: None,
            more_sources: false,
            before: None,
            holders: Holders::default(),
            contents_only: false,
            errors: Vec::new(),
            cancelled: false,
            dest_dir: Location::local("/"),
            waiting: VecDeque::new(),
            settled: false,
            kept: HashSet::new(),
            real_names: links::RealNames::default(),
            picked: Default::default(),
            spelled: None,
            umask: 0o022,
            unset_modes: UnsetModes::default(),
            deferred_modes: Vec::new(),
        };
        (ctx, rx)
    }

    /// Copies (or moves) the file `source` to `dest` through
    /// `ExecContext::copy_file` with `dest_backend`, every conflict
    /// answered `choice`. Returns the finished context.
    async fn copy_one(
        dest_backend: impl Backend + 'static,
        is_move: bool,
        choice: ConflictChoice,
        cancel: Arc<AtomicBool>,
        source: &Path,
        dest: &Path,
    ) -> ExecContext {
        copy_one_from(
            &LocalBackend::new(),
            dest_backend,
            is_move,
            choice,
            cancel,
            source,
            dest,
        )
        .await
    }

    /// [`copy_one`] reading through `source_backend`.
    async fn copy_one_from(
        source_backend: &dyn Backend,
        dest_backend: impl Backend + 'static,
        is_move: bool,
        choice: ConflictChoice,
        cancel: Arc<AtomicBool>,
        source: &Path,
        dest: &Path,
    ) -> ExecContext {
        let (mut ctx, _rx) = context(Box::new(dest_backend), is_move, choice, cancel);
        let size = std::fs::metadata(source).map(|m| m.len()).unwrap_or(0);
        ctx.copy_file(
            source_backend,
            Location::local(source),
            Location::local(dest),
            size,
            None,
        )
        .await;
        ctx
    }

    fn no_cancel() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    /// Source with [`new_bytes`] in `src/f.bin`, destination `dst/f.bin`
    /// holding [`OLD`]. Returns `(root, source, dest)`.
    fn overwrite_fixture() -> (TestDir, PathBuf, PathBuf) {
        let root = tempdir();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::create_dir(root.join("dst")).unwrap();
        let (source, dest) = (root.join("src/f.bin"), root.join("dst/f.bin"));
        std::fs::write(&source, new_bytes()).unwrap();
        std::fs::write(&dest, OLD).unwrap();
        (root, source, dest)
    }

    // ── failed or cancelled Overwrite leaves the original intact ─────────

    async fn assert_failed_overwrite_keeps_original(fault: Fault, is_move: bool) {
        let (root, source, dest) = overwrite_fixture();
        let ctx = copy_one(
            FaultyBackend::new(fault),
            is_move,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert_eq!(ctx.errors.len(), 1, "the failure is reported");
        assert_eq!(std::fs::read(&dest).unwrap(), OLD, "original untouched");
        assert_eq!(std::fs::read(&source).unwrap(), new_bytes(), "source kept");
        assert!(temporaries(&root.join("dst")).is_empty(), "no temp left");
    }

    #[tokio::test]
    async fn overwrite_failing_on_the_first_chunk_keeps_the_original() {
        assert_failed_overwrite_keeps_original(Fault::FailSend(1), false).await;
    }

    #[tokio::test]
    async fn overwrite_failing_on_a_middle_chunk_keeps_the_original() {
        assert_failed_overwrite_keeps_original(Fault::FailSend(2), false).await;
    }

    #[tokio::test]
    async fn overwrite_failing_on_the_last_chunk_keeps_the_original() {
        assert_failed_overwrite_keeps_original(Fault::FailSend(4), false).await;
    }

    #[tokio::test]
    async fn overwrite_whose_sync_fails_keeps_the_original() {
        assert_failed_overwrite_keeps_original(Fault::FailClose, false).await;
    }

    #[tokio::test]
    async fn failed_move_overwrite_keeps_the_original_and_the_source() {
        assert_failed_overwrite_keeps_original(Fault::FailSend(2), true).await;
        assert_failed_overwrite_keeps_original(Fault::FailClose, true).await;
    }

    #[tokio::test]
    async fn overwrite_cancelled_mid_copy_keeps_the_original() {
        let (root, source, dest) = overwrite_fixture();
        let cancel = no_cancel();
        let ctx = copy_one(
            FaultyBackend::new(Fault::CancelAtSend(2, cancel.clone())),
            true,
            ConflictChoice::Overwrite,
            cancel,
            &source,
            &dest,
        )
        .await;
        assert!(ctx.cancelled);
        assert_eq!(std::fs::read(&dest).unwrap(), OLD);
        assert_eq!(std::fs::read(&source).unwrap(), new_bytes());
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    #[tokio::test]
    async fn successful_overwrite_replaces_content_and_keeps_permissions() {
        let (root, source, dest) = overwrite_fixture();
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o640)).unwrap();
        let ctx = copy_one(
            LocalBackend::new(),
            false,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        assert_eq!(std::fs::read(&dest).unwrap(), new_bytes());
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    #[tokio::test]
    async fn overwrite_onto_a_folder_is_refused_and_the_folder_kept() {
        let (root, source, dest) = overwrite_fixture();
        std::fs::remove_file(&dest).unwrap();
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("inside"), OLD).unwrap();
        let ctx = copy_one(
            LocalBackend::new(),
            true,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert!(matches!(
            ctx.errors.as_slice(),
            [(_, VfsError::IsADirectory { .. })]
        ));
        assert_eq!(std::fs::read(dest.join("inside")).unwrap(), OLD);
        assert!(source.exists());
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    #[tokio::test]
    async fn overwrite_in_a_read_only_folder_fails_without_truncating() {
        if running_as_root() {
            return; // root ignores the folder's mode bits
        }
        let (root, source, dest) = overwrite_fixture();
        let dst = root.join("dst");
        // The file is writable, its folder is not: an in-place write
        // would work, a safe replacement can't, and must not fall back.
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o555)).unwrap();
        let ctx = copy_one(
            LocalBackend::new(),
            false,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            ctx.errors.as_slice(),
            [(_, VfsError::PermissionDenied { .. })]
        ));
        assert_eq!(std::fs::read(&dest).unwrap(), OLD);
    }

    fn running_as_root() -> bool {
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .is_some_and(|uid| uid.trim() == "0")
    }

    // ── Overwrite onto a symlink replaces the link ──────────────────────

    #[tokio::test]
    async fn overwrite_onto_a_symlink_replaces_the_link_not_its_target() {
        let (root, source, dest) = overwrite_fixture();
        let target = root.join("target.txt");
        std::fs::rename(&dest, &target).unwrap(); // `target` now holds OLD
        std::os::unix::fs::symlink(&target, &dest).unwrap();
        let ctx = copy_one(
            LocalBackend::new(),
            false,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        assert!(!std::fs::symlink_metadata(&dest).unwrap().is_symlink());
        assert_eq!(std::fs::read(&dest).unwrap(), new_bytes());
        assert_eq!(std::fs::read(&target).unwrap(), OLD, "target untouched");
    }

    // ── a file onto itself ──────────────────────────────────────────────

    /// `dir/f.txt` holding `OLD`, copied or moved onto `dest` (another
    /// spelling of, or a link to, the same file) with `choice`.
    async fn onto_itself(
        is_move: bool,
        choice: ConflictChoice,
        link: impl Fn(&Path) -> PathBuf,
    ) -> (TestDir, ExecContext) {
        let dir = tempdir();
        let file = dir.join("f.txt");
        std::fs::write(&file, OLD).unwrap();
        let dest = link(&dir);
        let ctx = copy_one(
            LocalBackend::new(),
            is_move,
            choice,
            no_cancel(),
            &file,
            &dest,
        )
        .await;
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        assert!(!ctx.cancelled);
        assert_eq!(std::fs::read(&file).unwrap(), OLD, "the file is intact");
        assert_eq!(std::fs::read(&dest).unwrap(), OLD);
        assert!(temporaries(&dir).is_empty());
        (dir, ctx)
    }

    fn same_path(dir: &Path) -> PathBuf {
        dir.join("f.txt")
    }

    fn dot_path(dir: &Path) -> PathBuf {
        dir.join(".").join("f.txt")
    }

    fn hard_link(dir: &Path) -> PathBuf {
        let link = dir.join("hard.txt");
        std::fs::hard_link(dir.join("f.txt"), &link).unwrap();
        link
    }

    fn symlink_to_it(dir: &Path) -> PathBuf {
        let link = dir.join("soft.txt");
        std::os::unix::fs::symlink(dir.join("f.txt"), &link).unwrap();
        link
    }

    fn through_symlinked_folder(dir: &Path) -> PathBuf {
        std::os::unix::fs::symlink(dir, dir.join("via")).unwrap();
        dir.join("via").join("f.txt")
    }

    #[tokio::test]
    async fn overwrite_and_skip_leave_a_file_copied_onto_itself_untouched() {
        let spellings: [fn(&Path) -> PathBuf; 5] = [
            same_path,
            dot_path,
            hard_link,
            symlink_to_it,
            through_symlinked_folder,
        ];
        for is_move in [false, true] {
            for choice in [ConflictChoice::Overwrite, ConflictChoice::Skip] {
                for spelling in spellings {
                    let (dir, ctx) = onto_itself(is_move, choice, spelling).await;
                    assert_eq!(ctx.files_done, 1, "counted as done");
                    // Still exactly what was there: a symlink stays a link.
                    if let Ok(meta) = std::fs::symlink_metadata(dir.join("soft.txt")) {
                        assert!(meta.is_symlink());
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn keep_both_onto_itself_makes_an_identical_copy_and_keeps_the_original() {
        for is_move in [false, true] {
            for spelling in [same_path as fn(&Path) -> PathBuf, dot_path, hard_link] {
                let (dir, _ctx) = onto_itself(is_move, ConflictChoice::RenameCopy, spelling).await;
                let copy = std::fs::read_dir(&*dir)
                    .unwrap()
                    .filter_map(Result::ok)
                    .find(|entry| entry.file_name().to_string_lossy().contains("(copy)"))
                    .expect("a fresh name was written");
                assert_eq!(std::fs::read(copy.path()).unwrap(), OLD);
            }
        }
    }

    #[tokio::test]
    async fn pasting_into_the_same_folder_through_the_engine_keeps_the_file() {
        // End to end through `run`, as the paste in the issue does it.
        for choice in [
            ConflictChoice::Overwrite,
            ConflictChoice::Skip,
            ConflictChoice::RenameCopy,
        ] {
            let dir = tempdir();
            std::fs::write(dir.join("f.txt"), OLD).unwrap();
            let request = OpRequest::new(
                OpIdSource::default().alloc(),
                OpKind::Copy,
                vec![Location::local(dir.join("f.txt"))],
                Location::local(&dir),
            );
            let mut stream = run(&request);
            let mut conflicts = 0;
            let mut errors = None;
            while let Some(event) = stream.next().await {
                match event {
                    OpEvent::Conflict { reply, .. } => {
                        conflicts += 1;
                        let mut reply = reply;
                        reply
                            .try_send(ConflictDecision {
                                choice,
                                apply_to_all: false,
                            })
                            .unwrap();
                    }
                    OpEvent::Finished { errors: e, .. } => {
                        errors = Some(e);
                        break;
                    }
                    OpEvent::Cancelled => break,
                    _ => {}
                }
            }
            assert_eq!(conflicts, 1, "the prompt is still raised");
            assert_eq!(errors.map(|e| e.len()), Some(0));
            assert_eq!(std::fs::read(dir.join("f.txt")).unwrap(), OLD);
            if choice == ConflictChoice::RenameCopy {
                assert_eq!(std::fs::read(dir.join("f (copy).txt")).unwrap(), OLD);
            }
            assert!(temporaries(&dir).is_empty());
        }
    }

    // ── Move removes its source only after a complete destination ───────

    #[tokio::test]
    async fn move_removes_the_source_only_after_the_destination_is_closed() {
        let root = tempdir();
        let (source, dest) = (root.join("from.bin"), root.join("to.bin"));
        std::fs::write(&source, new_bytes()).unwrap();
        let seen = Arc::new(Mutex::new(None));
        let ctx = copy_one(
            FaultyBackend::new(Fault::WatchSource(source.clone(), seen.clone())),
            true,
            ConflictChoice::Skip,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        assert_eq!(*seen.lock().unwrap(), Some(true), "source there at close");
        assert!(!source.exists(), "and removed after");
        assert_eq!(std::fs::read(&dest).unwrap(), new_bytes());
    }

    #[tokio::test]
    async fn a_failed_remote_write_fails_the_copy_and_a_move_keeps_its_source() {
        // A writer that refuses a chunk (as the SFTP writer now reports a
        // server's refusal), or whose close fails: never "done", never a
        // removed source, never a partial file at the destination.
        for fault in [Fault::FailSend(1), Fault::FailSend(3), Fault::FailClose] {
            let root = tempdir();
            let (source, dest) = (root.join("from.bin"), root.join("to.bin"));
            std::fs::write(&source, new_bytes()).unwrap();
            let ctx = copy_one(
                FaultyBackend::new(fault),
                true,
                ConflictChoice::Skip,
                no_cancel(),
                &source,
                &dest,
            )
            .await;
            assert_eq!(ctx.errors.len(), 1);
            assert_eq!(ctx.files_done, 0);
            assert_eq!(std::fs::read(&source).unwrap(), new_bytes());
            assert!(!dest.exists(), "no partial file");
        }
    }

    // ── leftovers and temporary names ───────────────────────────────────

    #[tokio::test]
    async fn crash_leftovers_do_not_break_a_later_overwrite() {
        let (root, source, dest) = overwrite_fixture();
        let dst = root.join("dst");
        // What a killed earlier run (or another instance mid-copy) leaves.
        let leftover = dst.join(format!("{PARTIAL_PREFIX}1-2-0"));
        std::fs::write(&leftover, b"half a file").unwrap();
        let ctx = copy_one(
            LocalBackend::new(),
            false,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        assert_eq!(std::fs::read(&dest).unwrap(), new_bytes());
        // Not ours to delete: it may belong to a copy still running.
        assert_eq!(std::fs::read(&leftover).unwrap(), b"half a file");
        assert_eq!(temporaries(&dst).len(), 1);
    }

    #[tokio::test]
    async fn a_taken_temporary_name_is_skipped_never_written_through() {
        let dir = tempdir();
        let precious = dir.join("precious");
        std::fs::write(&precious, OLD).unwrap();
        // The first two candidate names are taken: a plain file, and a
        // symlink planted at a predicted name pointing at a precious file.
        std::fs::write(dir.join("taken-1"), b"leftover").unwrap();
        std::os::unix::fs::symlink(&precious, dir.join("taken-2")).unwrap();
        let mut candidates = ["taken-1", "taken-2", "free"].into_iter();
        let mut names = || OsString::from(candidates.next().unwrap_or("exhausted"));
        let (temp, mut sink) = open_temp_sibling(
            &LocalBackend::new(),
            &Location::local(dir.join("dest")),
            &mut names,
        )
        .await
        .unwrap();
        assert_eq!(temp, Location::local(dir.join("free")));
        sink.send(b"new".to_vec()).await.unwrap();
        sink.close().await.unwrap();
        assert_eq!(std::fs::read(dir.join("free")).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.join("taken-1")).unwrap(), b"leftover");
        assert_eq!(std::fs::read(&precious).unwrap(), OLD);
    }

    #[test]
    fn temporary_names_are_hidden_recognisable_short_and_unique() {
        let a = temp_name(PARTIAL_PREFIX);
        let b = temp_name(PARTIAL_PREFIX);
        assert_ne!(a, b);
        let a = a.to_string_lossy();
        assert!(a.starts_with(".midgard-files-partial-"));
        assert!(a.len() < 80, "fits any NAME_MAX: {a}");
    }

    // ── a backend whose rename refuses an existing target (SFTP) ────────

    #[tokio::test]
    async fn overwrite_on_a_no_replace_backend_moves_the_old_file_aside_then_removes_it() {
        let (root, source, dest) = overwrite_fixture();
        let ctx = copy_one(
            FaultyBackend::new(Fault::None).renames(Renames::NoReplace),
            true,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        assert_eq!(std::fs::read(&dest).unwrap(), new_bytes());
        assert!(!source.exists(), "a successful Move removes its source");
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    #[tokio::test]
    async fn a_no_replace_backend_that_cannot_place_the_copy_restores_the_original() {
        let (root, source, dest) = overwrite_fixture();
        let ctx = copy_one(
            FaultyBackend::new(Fault::None).renames(Renames::NoReplaceNoTemp),
            true,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert_eq!(ctx.errors.len(), 1);
        assert_eq!(std::fs::read(&dest).unwrap(), OLD, "renamed back");
        assert_eq!(std::fs::read(&source).unwrap(), new_bytes());
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    // ── review round: the fallback, identity, permissions, clashes ──────

    fn transfer_parts() -> (
        AtomicBool,
        u64,
        mpsc::Sender<OpEvent>,
        mpsc::Receiver<OpEvent>,
    ) {
        let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        (AtomicBool::new(false), 0, tx, rx)
    }

    /// The names of the engine temporaries in `dir` with `prefix`, and
    /// their contents.
    fn temporaries_with(dir: &Path, prefix: &str) -> Vec<(String, Vec<u8>)> {
        temporaries(dir)
            .into_iter()
            .filter(|name| name.starts_with(prefix))
            .map(|name| {
                let bytes = std::fs::read(dir.join(&name)).unwrap();
                (name, bytes)
            })
            .collect()
    }

    #[tokio::test]
    async fn a_folder_swapped_in_during_the_prompt_is_never_moved_aside() {
        // `existing` says "a file" (what the conflict was raised for); by
        // the time the copy is placed, a folder holds the name.
        let (root, source, dest) = overwrite_fixture();
        let stale = LocalBackend::new()
            .metadata(&Location::local(&dest))
            .await
            .unwrap();
        std::fs::remove_file(&dest).unwrap();
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("inside"), OLD).unwrap();
        let backend = FaultyBackend::new(Fault::None);
        let renamed = backend.renamed.clone();
        let (cancel, mut bytes_done, mut tx, _rx) = transfer_parts();
        let result = replace_file(
            &LocalBackend::new(),
            &backend,
            &Location::local(&source),
            &Location::local(&dest),
            &stale,
            &mut Transfer {
                cancel: &cancel,
                bytes_done: &mut bytes_done,
                tx: &mut tx,
                mode: None,
                unset_modes: &mut UnsetModes::default(),
            },
        )
        .await;
        assert!(matches!(result, Err(VfsError::IsADirectory { .. })));
        assert_eq!(std::fs::read(dest.join("inside")).unwrap(), OLD);
        assert_eq!(renamed.lock().unwrap().len(), 1, "only the plain rename");
        assert!(temporaries(&root.join("dst")).is_empty(), "temp removed");
    }

    #[tokio::test]
    async fn a_folder_is_never_moved_aside_on_a_backend_that_refuses_to_replace() {
        // Such a backend answers "already exists" for a folder too. Moving
        // an empty one aside would end in deleting it and reporting success.
        for inside in [None, Some("inside")] {
            let dir = tempdir();
            let temp = dir.join(format!("{PARTIAL_PREFIX}x"));
            std::fs::write(&temp, b"new").unwrap();
            let dest = dir.join("dest");
            std::fs::create_dir(&dest).unwrap();
            if let Some(name) = inside {
                std::fs::write(dest.join(name), OLD).unwrap();
            }
            let backend = FaultyBackend::new(Fault::None).renames(Renames::NoReplace);
            let renamed = backend.renamed.clone();
            let result =
                place_over(&backend, &Location::local(&temp), &Location::local(&dest)).await;
            assert!(
                matches!(result, Err(VfsError::IsADirectory { .. })),
                "folder holding {inside:?} is refused"
            );
            assert!(dest.is_dir(), "folder holding {inside:?} stays");
            if let Some(name) = inside {
                assert_eq!(std::fs::read(dest.join(name)).unwrap(), OLD);
            }
            assert_eq!(renamed.lock().unwrap().len(), 1, "no aside attempt");
            assert!(temporaries(&dir).is_empty(), "temp removed");
        }
    }

    #[tokio::test]
    async fn a_rename_failing_with_no_destination_tries_nothing_else() {
        let dir = tempdir();
        let temp = dir.join(format!("{PARTIAL_PREFIX}x"));
        std::fs::write(&temp, b"new").unwrap();
        let backend = FaultyBackend::new(Fault::None).renames(Renames::RefuseAll);
        let renamed = backend.renamed.clone();
        let result = place_over(
            &backend,
            &Location::local(&temp),
            &Location::local(dir.join("absent")),
        )
        .await;
        assert!(matches!(result, Err(VfsError::Other { message }) if message == "Failure"));
        assert_eq!(renamed.lock().unwrap().len(), 1, "no aside attempt");
        assert!(temporaries(&dir).is_empty());
    }

    #[tokio::test]
    async fn a_stranded_replace_keeps_both_files_under_the_names_it_reports() {
        let (root, source, dest) = overwrite_fixture();
        let dst = root.join("dst");
        let ctx = copy_one(
            FaultyBackend::new(Fault::None).renames(Renames::Stranded),
            true,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        let [(_, VfsError::Other { message })] = ctx.errors.as_slice() else {
            panic!("one worded error expected: {:?}", ctx.errors);
        };
        let partial = temporaries_with(&dst, PARTIAL_PREFIX);
        let replaced = temporaries_with(&dst, REPLACED_PREFIX);
        assert_eq!(partial.len(), 1);
        assert_eq!(replaced.len(), 1);
        assert_eq!(partial[0].1, new_bytes(), "the new copy is kept");
        assert_eq!(replaced[0].1, OLD, "the old file is kept");
        assert!(message.contains(&partial[0].0), "{message}");
        assert!(message.contains(&replaced[0].0), "{message}");
        assert!(!dest.exists());
        assert_eq!(std::fs::read(&source).unwrap(), new_bytes(), "Move kept it");
    }

    #[tokio::test]
    async fn an_old_file_that_cannot_be_removed_is_reported_and_the_move_finishes() {
        let (root, source, dest) = overwrite_fixture();
        let dst = root.join("dst");
        let mut backend = FaultyBackend::new(Fault::None).renames(Renames::NoReplace);
        backend.keep_replaced = true;
        let ctx = copy_one(
            backend,
            true,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert_eq!(ctx.files_done, 1, "the copy itself is done");
        assert_eq!(std::fs::read(&dest).unwrap(), new_bytes());
        let replaced = temporaries_with(&dst, REPLACED_PREFIX);
        assert_eq!(replaced.len(), 1);
        assert_eq!(replaced[0].1, OLD);
        let [(_, VfsError::Other { message })] = ctx.errors.as_slice() else {
            panic!("the leftover is reported: {:?}", ctx.errors);
        };
        assert!(message.contains(&replaced[0].0), "{message}");
        assert!(!source.exists(), "the destination is complete, so it went");
    }

    #[tokio::test]
    async fn an_old_file_that_cannot_be_moved_aside_stays_and_the_move_keeps_its_source() {
        let (root, source, dest) = overwrite_fixture();
        let ctx = copy_one(
            FaultyBackend::new(Fault::None).renames(Renames::NoAside),
            true,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert_eq!(ctx.errors.len(), 1);
        assert_eq!(std::fs::read(&dest).unwrap(), OLD);
        assert_eq!(std::fs::read(&source).unwrap(), new_bytes());
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    #[tokio::test]
    async fn a_source_read_failing_part_way_through_an_overwrite_keeps_everything() {
        let (root, source, dest) = overwrite_fixture();
        let mut reader = FaultyBackend::new(Fault::None);
        reader.read_fails_after = Some(20); // past the first 1 MiB write
        let ctx = copy_one_from(
            &reader,
            LocalBackend::new(),
            true,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert!(
            matches!(ctx.errors.as_slice(), [(_, VfsError::Other { message })] if message.contains("read"))
        );
        assert_eq!(std::fs::read(&dest).unwrap(), OLD);
        assert_eq!(std::fs::read(&source).unwrap(), new_bytes());
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    #[tokio::test]
    async fn a_move_overwrite_removes_its_source_only_after_the_copy_is_in_place() {
        // The failure half (placement fails, source kept) is
        // `a_no_replace_backend_that_cannot_place_the_copy_restores_the_original`.
        let (_root, source, dest) = overwrite_fixture();
        let seen = Arc::new(Mutex::new(None));
        let mut backend = FaultyBackend::new(Fault::None);
        backend.source_at_place = Some((source.clone(), seen.clone()));
        let ctx = copy_one(
            backend,
            true,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        assert_eq!(*seen.lock().unwrap(), Some(true), "there while placing");
        assert!(!source.exists(), "removed after");
        assert_eq!(std::fs::read(&dest).unwrap(), new_bytes());
    }

    #[tokio::test]
    async fn overwriting_a_private_file_keeps_it_private_throughout() {
        let (_root, source, dest) = overwrite_fixture();
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600)).unwrap();
        let during = Arc::new(Mutex::new(None));
        let ctx = copy_one(
            FaultyBackend::new(Fault::RecordMode(during.clone())),
            false,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        let while_written = during.lock().unwrap().expect("the temp was examined");
        assert_eq!(while_written & 0o077, 0, "owner-only while written");
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read(&dest).unwrap(), new_bytes());
    }

    #[tokio::test]
    async fn a_move_overwrite_that_cannot_check_identity_is_refused_with_a_reason() {
        let (root, source, dest) = overwrite_fixture();
        let mut backend = FaultyBackend::new(Fault::None);
        backend.identity_fails = true;
        let ctx = copy_one(
            backend,
            true,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        let [(_, VfsError::Other { message })] = ctx.errors.as_slice() else {
            panic!("one worded error expected: {:?}", ctx.errors);
        };
        assert!(message.contains("same file"), "{message}");
        assert!(
            message.contains("connection"),
            "the reason is kept: {message}"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), OLD);
        assert_eq!(std::fs::read(&source).unwrap(), new_bytes());
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    #[tokio::test]
    async fn a_copy_overwrite_goes_on_when_identity_cannot_be_checked() {
        // A Copy never removes its source, so replacing by rename is safe
        // even if the two turn out to be one file.
        let (_root, source, dest) = overwrite_fixture();
        let mut backend = FaultyBackend::new(Fault::None);
        backend.identity_fails = true;
        let ctx = copy_one(
            backend,
            false,
            ConflictChoice::Overwrite,
            no_cancel(),
            &source,
            &dest,
        )
        .await;
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        assert_eq!(std::fs::read(&dest).unwrap(), new_bytes());
        assert_eq!(std::fs::read(&source).unwrap(), new_bytes());
    }

    #[tokio::test]
    async fn a_generic_failure_on_a_taken_temporary_name_retries_with_a_fresh_one() {
        // OpenSSH answers an `EXCLUDE` clash with a plain failure.
        let dir = tempdir();
        std::fs::write(dir.join("taken"), b"leftover").unwrap();
        let mut backend = FaultyBackend::new(Fault::None);
        backend.generic_exclusive_clash = true;
        let mut candidates = ["taken", "free"].into_iter();
        let mut names = || OsString::from(candidates.next().unwrap_or("exhausted"));
        let (temp, mut sink) =
            open_temp_sibling(&backend, &Location::local(dir.join("dest")), &mut names)
                .await
                .unwrap();
        assert_eq!(temp, Location::local(dir.join("free")));
        sink.close().await.unwrap();
        assert_eq!(std::fs::read(dir.join("taken")).unwrap(), b"leftover");
    }

    #[tokio::test]
    async fn a_failed_temporary_create_with_the_name_still_free_is_returned_at_once() {
        let dir = tempdir();
        let mut tries = 0;
        let mut names = || {
            tries += 1;
            OsString::from(format!("n{tries}"))
        };
        // The folder doesn't exist: no name can be created, and none is
        // taken, so retrying would only hide the real error.
        let result = open_temp_sibling(
            &FaultyBackend::new(Fault::None),
            &Location::local(dir.join("missing/dest")),
            &mut names,
        )
        .await;
        assert!(matches!(result, Err(VfsError::NotFound { .. })));
        assert_eq!(tries, 1);
    }

    // ── a same-backend Move never replaces without an Overwrite (#122) ───

    const NEW: &[u8] = b"the file being moved in";

    /// `src/f.txt` holding [`NEW`] and `dst/f.txt` holding [`OLD`].
    /// Returns `(root, source, dest)`.
    fn move_fixture() -> (TestDir, PathBuf, PathBuf) {
        let root = tempdir();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::create_dir(root.join("dst")).unwrap();
        let (source, dest) = (root.join("src/f.txt"), root.join("dst/f.txt"));
        std::fs::write(&source, NEW).unwrap();
        std::fs::write(&dest, OLD).unwrap();
        (root, source, dest)
    }

    /// The answer for a folder that meets a link, in a test that is about
    /// something else and answers everything with `choice`.
    fn overwrite_link_if(choice: ConflictChoice) -> LinkDecision {
        assert_eq!(choice, ConflictChoice::Overwrite, "no such answer");
        LinkDecision {
            choice: LinkChoice::Overwrite,
            apply_to_all: false,
        }
    }

    /// Cuts `source` and pastes it into `dest_dir` through [`run`], like the
    /// app does. `at_prompt` runs while each conflict prompt is open, before
    /// it is answered with `choice`. Returns the number of prompts and the
    /// errors reported.
    async fn cut_and_paste(
        source: &Path,
        dest_dir: &Path,
        choice: ConflictChoice,
        at_prompt: impl Fn(),
    ) -> (usize, Vec<(Location, VfsError)>) {
        let request = OpRequest::new(
            OpIdSource::default().alloc(),
            OpKind::Move,
            vec![Location::local(source)],
            Location::local(dest_dir),
        );
        let mut stream = run(&request);
        let mut prompts = 0;
        while let Some(event) = stream.next().await {
            match event {
                OpEvent::Conflict { mut reply, .. } => {
                    prompts += 1;
                    at_prompt();
                    reply
                        .try_send(ConflictDecision {
                            choice,
                            apply_to_all: false,
                        })
                        .unwrap();
                }
                OpEvent::LinkConflict { mut reply, .. } => {
                    prompts += 1;
                    reply.try_send(overwrite_link_if(choice)).unwrap();
                }
                OpEvent::Finished { errors, .. } => return (prompts, errors),
                OpEvent::Cancelled => panic!("nobody cancelled"),
                _ => {}
            }
        }
        panic!("the op never finished");
    }

    fn read(path: impl AsRef<Path>) -> Vec<u8> {
        std::fs::read(path).unwrap()
    }

    fn present(path: impl AsRef<Path>) -> bool {
        std::fs::symlink_metadata(path).is_ok()
    }

    #[tokio::test]
    async fn moving_onto_an_existing_name_prompts_and_obeys_the_answer() {
        for choice in [
            ConflictChoice::Skip,
            ConflictChoice::Overwrite,
            ConflictChoice::RenameCopy,
        ] {
            let (root, source, dest) = move_fixture();
            let (prompts, errors) = cut_and_paste(&source, &root.join("dst"), choice, || {
                assert_eq!(read(&dest), OLD, "intact until the answer");
                assert_eq!(read(&source), NEW, "intact until the answer");
            })
            .await;
            assert_eq!(prompts, 1, "{choice:?}: the prompt is raised, as for Copy");
            assert!(errors.is_empty(), "{errors:?}");
            match choice {
                ConflictChoice::Skip => {
                    assert_eq!(read(&dest), OLD);
                    assert_eq!(read(&source), NEW);
                }
                ConflictChoice::Overwrite => {
                    assert_eq!(read(&dest), NEW);
                    assert!(!present(&source));
                }
                ConflictChoice::RenameCopy => {
                    assert_eq!(read(&dest), OLD);
                    assert_eq!(read(root.join("dst/f (copy).txt")), NEW);
                    assert!(!present(&source));
                }
            }
            assert!(temporaries(&root.join("dst")).is_empty());
        }
    }

    #[tokio::test]
    async fn moving_onto_a_symlink_prompts_and_never_touches_its_target() {
        for dangling in [false, true] {
            for choice in [ConflictChoice::Skip, ConflictChoice::Overwrite] {
                let (root, source, dest) = move_fixture();
                let target = root.join("target.txt");
                std::fs::rename(&dest, &target).unwrap(); // holds OLD
                if dangling {
                    std::fs::remove_file(&target).unwrap();
                }
                std::os::unix::fs::symlink(&target, &dest).unwrap();
                let (prompts, errors) =
                    cut_and_paste(&source, &root.join("dst"), choice, || {}).await;
                assert_eq!(prompts, 1, "a symlink takes the name, dangling or not");
                assert!(errors.is_empty(), "{errors:?}");
                if choice == ConflictChoice::Skip {
                    assert_eq!(std::fs::read_link(&dest).unwrap(), target);
                    assert_eq!(read(&source), NEW);
                } else {
                    assert!(!std::fs::symlink_metadata(&dest).unwrap().is_symlink());
                    assert_eq!(read(&dest), NEW);
                }
                if dangling {
                    assert!(!present(&target), "never written through");
                } else {
                    assert_eq!(read(&target), OLD);
                }
            }
        }
    }

    #[tokio::test]
    async fn an_overwriting_move_is_a_rename_that_keeps_the_moved_file_itself() {
        use std::os::unix::fs::MetadataExt;
        let (root, source, dest) = move_fixture();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
        let before = std::fs::metadata(&source).unwrap();
        let choice = ConflictChoice::Overwrite;
        let (_, errors) = cut_and_paste(&source, &root.join("dst"), choice, || {}).await;
        assert!(errors.is_empty(), "{errors:?}");
        let after = std::fs::metadata(&dest).unwrap();
        assert_eq!(before.ino(), after.ino(), "moved, not copied");
        assert_eq!(before.mtime_nsec(), after.mtime_nsec());
        assert_eq!(after.permissions().mode() & 0o777, 0o600);
    }

    /// `src/d` = `{same: NEW, only-src: NEW, sub/deep: NEW}` and `dst/d` =
    /// `{same: OLD, only-dst: OLD, sub/deep: OLD}`.
    fn folder_fixture() -> TestDir {
        let root = tempdir();
        for (side, own, bytes) in [("src", "only-src", NEW), ("dst", "only-dst", OLD)] {
            let d = root.join(side).join("d");
            std::fs::create_dir_all(d.join("sub")).unwrap();
            for name in ["same", own, "sub/deep"] {
                std::fs::write(d.join(name), bytes).unwrap();
            }
        }
        root
    }

    #[tokio::test]
    async fn moving_a_folder_onto_a_folder_merges_and_prompts_for_each_clash() {
        for choice in [
            ConflictChoice::Skip,
            ConflictChoice::Overwrite,
            ConflictChoice::RenameCopy,
        ] {
            let root = folder_fixture();
            let (src, dst) = (root.join("src/d"), root.join("dst/d"));
            let (prompts, errors) = cut_and_paste(&src, &root.join("dst"), choice, || {}).await;
            assert_eq!(
                prompts, 2,
                "{choice:?}: `same` and `sub/deep`, not the folders"
            );
            assert_eq!(read(dst.join("only-dst")), OLD, "never touched");
            assert_eq!(read(dst.join("only-src")), NEW, "moved in");
            for (name, copy) in [("same", "same (copy)"), ("sub/deep", "sub/deep (copy)")] {
                match choice {
                    ConflictChoice::Skip => {
                        assert_eq!(read(dst.join(name)), OLD);
                        assert_eq!(read(src.join(name)), NEW, "a skipped file stays");
                    }
                    ConflictChoice::Overwrite => assert_eq!(read(dst.join(name)), NEW),
                    ConflictChoice::RenameCopy => {
                        assert_eq!(read(dst.join(name)), OLD);
                        assert_eq!(read(dst.join(copy)), NEW);
                    }
                }
            }
            if choice == ConflictChoice::Skip {
                assert!(src.is_dir(), "still holds what was skipped");
            } else {
                assert!(errors.is_empty(), "{errors:?}");
                assert!(!present(&src), "nothing left to keep it for");
            }
        }
    }

    #[tokio::test]
    async fn a_folder_and_a_file_of_one_name_never_replace_each_other() {
        // `true`: the folder moves onto the file. An empty folder is the
        // interesting one, since nothing inside it can fail to move.
        for folder_moves in [true, false] {
            for choice in [ConflictChoice::Skip, ConflictChoice::Overwrite] {
                let root = tempdir();
                let (folder, file) = if folder_moves {
                    (root.join("src/x"), root.join("dst/x"))
                } else {
                    (root.join("dst/x"), root.join("src/x"))
                };
                std::fs::create_dir_all(&folder).unwrap();
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(&file, OLD).unwrap();
                let (prompts, errors) =
                    cut_and_paste(&root.join("src/x"), &root.join("dst"), choice, || {}).await;
                assert_eq!(prompts, 1);
                assert!(folder.is_dir(), "folder_moves={folder_moves} {choice:?}");
                assert_eq!(read(&file), OLD);
                let refused = usize::from(choice == ConflictChoice::Overwrite);
                assert_eq!(errors.len(), refused, "{errors:?}");
                if let Some((_, err)) = errors.first() {
                    let taken_name = root.join("dst/x").display().to_string();
                    assert!(err.to_string().contains(&taken_name), "{err}");
                }
            }
        }
    }

    #[tokio::test]
    async fn moving_something_into_the_folder_it_is_in_changes_nothing() {
        // Directly, and through a symlink to that folder (which the engine
        // can only recognise by asking the backend).
        for through_link in [false, true] {
            let root = tempdir();
            let dir = root.join("dir");
            std::fs::create_dir_all(dir.join("empty")).unwrap();
            std::fs::create_dir(dir.join("full")).unwrap();
            std::fs::write(dir.join("full/inside"), OLD).unwrap();
            std::fs::write(dir.join("f.txt"), OLD).unwrap();
            std::os::unix::fs::symlink(&dir, root.join("link")).unwrap();
            let into = root.join(if through_link { "link" } else { "dir" });
            for name in ["f.txt", "empty", "full"] {
                let choice = ConflictChoice::Overwrite;
                let (prompts, errors) = cut_and_paste(&dir.join(name), &into, choice, || {}).await;
                if !through_link {
                    assert_eq!(prompts, 0, "{name}: nothing to ask");
                }
                assert!(errors.is_empty(), "{name}: {errors:?}");
                assert!(present(dir.join(name)), "{name} is still there");
            }
            assert_eq!(read(dir.join("f.txt")), OLD);
            assert_eq!(read(dir.join("full/inside")), OLD);
        }
    }

    #[tokio::test]
    async fn keeping_both_of_a_file_and_itself_leaves_the_original_where_it_is() {
        // Through a symlink to its own folder, and onto a hard link to it:
        // the copy goes beside the original, which must not be renamed away.
        for hard in [false, true] {
            let (root, source, dest) = move_fixture();
            let into = root.join(if hard { "dst" } else { "link" });
            std::fs::remove_file(&dest).unwrap();
            if hard {
                std::fs::hard_link(&source, &dest).unwrap();
            } else {
                std::os::unix::fs::symlink(root.join("src"), &into).unwrap();
            }
            let choice = ConflictChoice::RenameCopy;
            let (prompts, errors) = cut_and_paste(&source, &into, choice, || {}).await;
            assert_eq!(prompts, 1);
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(read(&source), NEW, "hard={hard}: the original stays");
            assert_eq!(read(into.join("f (copy).txt")), NEW);
            assert_eq!(read(into.join("f.txt")), NEW);
        }
    }

    #[tokio::test]
    async fn overwriting_a_file_with_a_link_to_it_keeps_the_only_copy() {
        for hard in [false, true] {
            let (root, source, dest) = move_fixture();
            std::fs::remove_file(&source).unwrap();
            if hard {
                std::fs::hard_link(&dest, &source).unwrap();
            } else {
                std::os::unix::fs::symlink(&dest, &source).unwrap();
            }
            let choice = ConflictChoice::Overwrite;
            let (prompts, _) = cut_and_paste(&source, &root.join("dst"), choice, || {}).await;
            assert_eq!(prompts, 1);
            assert!(!std::fs::symlink_metadata(&dest).unwrap().is_symlink());
            assert_eq!(read(&dest), OLD);
        }
    }

    #[tokio::test]
    async fn moving_a_folder_onto_a_link_to_itself_puts_the_folder_there() {
        let root = tempdir();
        std::fs::create_dir_all(root.join("src/d")).unwrap();
        std::fs::create_dir(root.join("dst")).unwrap();
        std::os::unix::fs::symlink(root.join("src/d"), root.join("dst/d")).unwrap();
        let choice = ConflictChoice::Overwrite;
        std::fs::write(root.join("src/d/f"), OLD).unwrap();
        let (_, errors) =
            cut_and_paste(&root.join("src/d"), &root.join("dst"), choice, || {}).await;
        assert!(errors.is_empty(), "{errors:?}");
        let moved = std::fs::symlink_metadata(root.join("dst/d")).unwrap();
        assert!(moved.is_dir(), "the only real folder");
        assert_eq!(read(root.join("dst/d/f")), OLD);
        assert!(!present(root.join("src/d")));
    }

    /// Moves `source` onto `dest` with Overwrite through `backend`, renames
    /// allowed. Returns the finished context.
    async fn overwrite_by_rename(
        backend: FaultyBackend,
        source: &Path,
        dest: &Path,
    ) -> ExecContext {
        let choice = ConflictChoice::Overwrite;
        let (mut ctx, _rx) = context(Box::new(backend), true, choice, no_cancel());
        ctx.rename_moves = true;
        ctx.copy_item(Location::local(source), Location::local(dest))
            .await;
        ctx
    }

    #[tokio::test]
    async fn an_overwriting_move_that_fails_keeps_both_files() {
        // The copy it falls back to fails, or the rename fails outright (in
        // a way that says nothing about replacing, so nothing else is tried).
        for (fault, renames) in [
            (Fault::FailSend(1), Renames::CrossDevice),
            (Fault::FailClose, Renames::CrossDevice),
            (Fault::None, Renames::RefuseAll),
        ] {
            let (root, source, dest) = move_fixture();
            let backend = FaultyBackend::new(fault).renames(renames);
            let renamed = backend.renamed.clone();
            let ctx = overwrite_by_rename(backend, &source, &dest).await;
            assert_eq!(ctx.errors.len(), 1);
            assert!(!moved_aside(&renamed, &dest), "{renamed:?}");
            assert_eq!(read(&dest), OLD);
            assert_eq!(read(&source), NEW);
            assert!(temporaries(&root.join("dst")).is_empty());
        }
    }

    #[tokio::test]
    async fn an_overwriting_move_works_where_rename_refuses_to_replace() {
        let (root, source, dest) = move_fixture();
        let backend = FaultyBackend::new(Fault::None).renames(Renames::NoReplace);
        let ctx = overwrite_by_rename(backend, &source, &dest).await;
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        assert_eq!((ctx.files_done, ctx.bytes_done), (1, NEW.len() as u64));
        assert_eq!(read(&dest), NEW);
        assert!(!present(&source));
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    #[tokio::test]
    async fn a_file_that_takes_the_name_mid_replace_is_not_replaced() {
        // The old file is moved aside, and something new appears under its
        // name before the copy gets there. Nobody agreed to replace that.
        // This backend replaces by then, so only the engine's own no-replace
        // renames (into place, and back again) protect it.
        let (root, source, dest) = move_fixture();
        let dst = root.join("dst");
        let mut backend = FaultyBackend::new(Fault::None).renames(Renames::NoReplaceOnce);
        backend.plant_after_aside = Some(dest.clone());
        let choice = ConflictChoice::Overwrite;
        let ctx = copy_one(backend, true, choice, no_cancel(), &source, &dest).await;
        assert_eq!(read(&dest), b"planted");
        assert_eq!(read(&source), NEW);
        let partial = temporaries_with(&dst, PARTIAL_PREFIX);
        let replaced = temporaries_with(&dst, REPLACED_PREFIX);
        let ([(new, new_bytes)], [(old, old_bytes)]) = (partial.as_slice(), replaced.as_slice())
        else {
            panic!("both files are kept: {partial:?} {replaced:?}");
        };
        assert_eq!((new_bytes.as_slice(), old_bytes.as_slice()), (NEW, OLD));
        assert_eq!(ctx.errors.len(), 1);
        let message = ctx.errors[0].1.to_string();
        assert!(message.contains(new) && message.contains(old), "{message}");
    }

    #[tokio::test]
    async fn an_overwriting_move_across_filesystems_never_moves_the_old_file_aside() {
        let (root, source, dest) = move_fixture();
        let backend = FaultyBackend::new(Fault::None).renames(Renames::CrossDevice);
        let renamed = backend.renamed.clone();
        let ctx = overwrite_by_rename(backend, &source, &dest).await;
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        assert!(!moved_aside(&renamed, &dest), "{renamed:?}");
        assert_eq!(read(&dest), NEW);
        assert!(!present(&source));
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    #[tokio::test]
    async fn a_copy_that_cannot_be_placed_for_another_reason_moves_nothing_aside() {
        let (root, source, dest) = move_fixture();
        let backend = FaultyBackend::new(Fault::None).renames(Renames::RefuseAll);
        let renamed = backend.renamed.clone();
        let choice = ConflictChoice::Overwrite;
        let ctx = copy_one(backend, false, choice, no_cancel(), &source, &dest).await;
        assert_eq!(ctx.errors.len(), 1);
        assert!(!moved_aside(&renamed, &dest), "{renamed:?}");
        assert_eq!(read(&dest), OLD);
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    /// Whether a rename was asked for that takes `dest` away or puts
    /// anything under a [`REPLACED_PREFIX`] name.
    fn moved_aside(renamed: &Mutex<Vec<(PathBuf, PathBuf)>>, dest: &Path) -> bool {
        renamed
            .lock()
            .unwrap()
            .iter()
            .any(|(from, to)| from == dest || name_starts(to, REPLACED_PREFIX))
    }

    #[tokio::test]
    async fn an_overwriting_move_between_real_disks_never_moves_the_old_file_aside() {
        // Needs a second filesystem. Where there is none, the injected
        // version below still runs.
        let (root, _, dest) = move_fixture();
        let Some(away) = TestDir::on_another_disk(&root, "ops-away") else {
            eprintln!("skipped: no second filesystem at /dev/shm");
            return;
        };
        let source = away.join("f.txt");
        std::fs::write(&source, NEW).unwrap();
        let backend = FaultyBackend::new(Fault::None);
        let renamed = backend.renamed.clone();
        let ctx = overwrite_by_rename(backend, &source, &dest).await;
        let source_left = present(&source);
        assert!(!moved_aside(&renamed, &dest), "{renamed:?}");
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        assert_eq!(read(&dest), NEW);
        assert!(!source_left);
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    #[tokio::test]
    async fn an_overwriting_move_out_of_a_read_only_folder_is_reported_and_changes_nothing() {
        if running_as_root() {
            return; // root ignores the folder's mode bits
        }
        let (root, source, dest) = move_fixture();
        let src = root.join("src");
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o555)).unwrap();
        let backend = FaultyBackend::new(Fault::None);
        let renamed = backend.renamed.clone();
        let ctx = overwrite_by_rename(backend, &source, &dest).await;
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!moved_aside(&renamed, &dest), "{renamed:?}");
        assert!(
            matches!(
                ctx.errors.as_slice(),
                [(_, VfsError::PermissionDenied { .. })]
            ),
            "{:?}",
            ctx.errors
        );
        assert_eq!(read(&dest), OLD, "not half a move");
        assert_eq!(read(&source), NEW);
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    #[tokio::test]
    async fn across_disks_a_read_only_source_folder_leaves_the_source_and_reports_it() {
        if running_as_root() {
            return; // root ignores the folder's mode bits
        }
        let (root, source, dest) = move_fixture();
        let src = root.join("src");
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o555)).unwrap();
        let backend = FaultyBackend::new(Fault::None).renames(Renames::CrossDevice);
        let ctx = overwrite_by_rename(backend, &source, &dest).await;
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(ctx.errors.len(), 1, "{:?}", ctx.errors);
        assert_eq!(read(&dest), NEW, "replaced, as asked");
        assert_eq!(read(&source), NEW, "the source stays");
        assert!(temporaries(&root.join("dst")).is_empty());
    }

    // ── a folder is never copied or moved into itself ────────────────────

    /// Levels of 200-byte folder names above [`nest_fixture`]'s root.
    const PADDING_LEVELS: usize = 17;

    /// `kind` of `sources` into `dest_dir` through [`run`], every conflict
    /// answered `choice`. Returns the number of prompts and the errors.
    async fn paste(
        kind: OpKind,
        sources: &[&Path],
        dest_dir: &Path,
        choice: ConflictChoice,
    ) -> (usize, Vec<(Location, VfsError)>) {
        paste_answering(kind, sources, dest_dir, choice, false).await
    }

    /// [`paste`], with "apply to all" ticked or not.
    async fn paste_answering(
        kind: OpKind,
        sources: &[&Path],
        dest_dir: &Path,
        choice: ConflictChoice,
        apply_to_all: bool,
    ) -> (usize, Vec<(Location, VfsError)>) {
        let request = OpRequest::new(
            OpIdSource::default().alloc(),
            kind,
            sources.iter().map(|path| Location::local(*path)).collect(),
            Location::local(dest_dir),
        );
        let mut stream = run(&request);
        let mut prompts = 0;
        while let Some(event) = stream.next().await {
            match event {
                OpEvent::Conflict { mut reply, .. } => {
                    prompts += 1;
                    let decision = ConflictDecision {
                        choice,
                        apply_to_all,
                    };
                    reply.try_send(decision).unwrap();
                }
                OpEvent::LinkConflict { mut reply, .. } => {
                    prompts += 1;
                    reply.try_send(overwrite_link_if(choice)).unwrap();
                }
                OpEvent::Finished { errors, .. } => return (prompts, errors),
                OpEvent::Cancelled => panic!("nobody cancelled"),
                _ => {}
            }
        }
        panic!("the op never finished");
    }

    /// Every path under `root` with its file content, links not followed.
    fn snapshot(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let mut found = Vec::new();
        let mut folders = vec![root.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                let kind = std::fs::symlink_metadata(&path).unwrap().file_type();
                found.push((path.clone(), kind.is_file().then(|| read(&path))));
                if kind.is_dir() {
                    folders.push(path);
                }
            }
        }
        found.sort();
        found
    }

    /// `src/the-folder/{f, sub/deep/g}` and an empty `dst`. Returns the root
    /// and the folder; the first of the three keeps the temporary folder.
    ///
    /// The root's own path is long, so that a copy running away into itself
    /// hits the path length limit within a hundred levels. From a short path
    /// it would go on to the depth limit.
    fn nest_fixture() -> (TestDir, PathBuf, PathBuf) {
        let top = tempdir();
        let mut root = top.to_path_buf();
        root.extend(std::iter::repeat_n("p".repeat(200), PADDING_LEVELS));
        let folder = root.join("src/the-folder");
        std::fs::create_dir_all(folder.join("sub/deep")).unwrap();
        std::fs::create_dir(root.join("dst")).unwrap();
        std::fs::write(folder.join("f"), OLD).unwrap();
        std::fs::write(folder.join("sub/deep/g"), OLD).unwrap();
        (top, root, folder)
    }

    /// The one error is `source` refused as going into itself.
    fn assert_refused(errors: &[(Location, VfsError)], source: &Path, what: &str) {
        assert_eq!(errors.len(), 1, "{what}: {errors:?}");
        assert_eq!(errors[0].0, Location::local(source), "{what}");
        let reason = errors[0].1.to_string();
        assert!(reason.contains("into itself"), "{what}: {reason}");
    }

    #[tokio::test]
    async fn a_folder_is_never_copied_or_moved_into_itself() {
        for kind in [OpKind::Copy, OpKind::Move] {
            for into in ["", "sub", "sub/deep", "link", "link/deep", "sub/../sub"] {
                let (_top, root, folder) = nest_fixture();
                // A link outside the folder that leads into it: no part of
                // the destination's own spelling names the folder.
                std::os::unix::fs::symlink(folder.join("sub"), root.join("link")).unwrap();
                let dest_dir = if into.starts_with("link") {
                    root.join(into)
                } else {
                    folder.join(into)
                };
                let before = snapshot(&root);
                let choice = ConflictChoice::Overwrite;
                let (prompts, errors) = paste(kind, &[&folder], &dest_dir, choice).await;
                let what = format!("{kind:?} into {into:?}");
                assert_refused(&errors, &folder, &what);
                assert_eq!(prompts, 0, "{what}: nothing to ask");
                assert_eq!(snapshot(&root), before, "{what}: nothing written");
            }
        }
    }

    #[tokio::test]
    async fn only_the_folder_going_into_itself_is_refused_and_the_rest_proceed() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let (_top, root, folder) = nest_fixture();
            let (file, other) = (root.join("src/file"), root.join("src/other"));
            std::fs::write(&file, NEW).unwrap();
            std::fs::create_dir(&other).unwrap();
            std::fs::write(other.join("inside"), NEW).unwrap();
            let dest_dir = folder.join("sub");
            let sources = [file.as_path(), &folder, &other];
            let (_, errors) = paste(kind, &sources, &dest_dir, ConflictChoice::Skip).await;
            assert_refused(&errors, &folder, &format!("{kind:?}"));
            assert_eq!(read(dest_dir.join("file")), NEW);
            assert_eq!(read(dest_dir.join("other/inside")), NEW);
            assert!(!present(dest_dir.join("the-folder")));
            assert_eq!(present(&file), kind == OpKind::Copy);
            assert_eq!(present(&other), kind == OpKind::Copy);
            assert_eq!(read(folder.join("f")), OLD);
        }
    }

    #[tokio::test]
    async fn a_destination_that_only_looks_inside_the_folder_is_allowed() {
        for kind in [OpKind::Copy, OpKind::Move] {
            for through_link in [false, true] {
                let root = tempdir();
                let foo = root.join("foo");
                std::fs::create_dir(&foo).unwrap();
                std::fs::write(foo.join("f"), NEW).unwrap();
                // `foobar` shares a prefix with `foo`. `foo/out` is spelled
                // inside `foo`, but leads out of it.
                let real = root.join("foobar");
                std::fs::create_dir(&real).unwrap();
                let dest_dir = if through_link {
                    std::os::unix::fs::symlink(&real, foo.join("out")).unwrap();
                    foo.join("out")
                } else {
                    real.clone()
                };
                let (_, errors) = paste(kind, &[&foo], &dest_dir, ConflictChoice::Skip).await;
                let refused = errors
                    .iter()
                    .any(|(_, err)| err.to_string().contains("itself"));
                assert!(!refused, "{kind:?} {through_link}: {errors:?}");
                assert_eq!(read(real.join("foo/f")), NEW);
            }
        }
    }

    #[tokio::test]
    async fn pasting_a_folder_where_it_already_is_makes_a_copy_beside_it() {
        // Directly, and through a link to its parent.
        for through_link in [false, true] {
            let (_top, root, folder) = nest_fixture();
            std::os::unix::fs::symlink(root.join("src"), root.join("link")).unwrap();
            let into = root.join(if through_link { "link" } else { "src" });
            let before = snapshot(&folder);
            for copy in ["the-folder (copy)", "the-folder (copy 2)"] {
                // The answer must not matter: nothing may ask.
                let choice = ConflictChoice::Overwrite;
                let (prompts, errors) = paste(OpKind::Copy, &[&folder], &into, choice).await;
                assert!(errors.is_empty(), "{errors:?}");
                assert_eq!(prompts, 0);
                let copy = root.join("src").join(copy);
                assert_eq!(read(copy.join("f")), OLD);
                assert_eq!(read(copy.join("sub/deep/g")), OLD);
                assert_eq!(snapshot(&copy).len(), before.len());
                assert_eq!(snapshot(&folder), before, "the original is untouched");
            }
        }
    }

    #[tokio::test]
    async fn a_copy_beside_works_for_an_empty_folder_and_keeps_dots_in_the_name() {
        let root = tempdir();
        let folder = root.join("v1.2");
        std::fs::create_dir(&folder).unwrap();
        let choice = ConflictChoice::Skip;
        let (prompts, errors) = paste(OpKind::Copy, &[&folder], &root, choice).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(prompts, 0);
        let expected = [(folder, None), (root.join("v1.2 (copy)"), None)];
        assert_eq!(snapshot(&root), expected);
    }

    #[tokio::test]
    async fn a_copy_beside_never_uses_a_folder_another_program_just_made() {
        let root = tempdir();
        let folder = root.join("d");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("f"), NEW).unwrap();
        let mut backend = FaultyBackend::new(Fault::None);
        backend.mkdir_races = Mutex::new(1);
        let choice = ConflictChoice::Overwrite;
        let (mut ctx, _rx) = context(Box::new(backend), false, choice, no_cancel());
        ctx.root = Location::local(&folder);
        ctx.copy_item(Location::local(&folder), Location::local(&folder))
            .await;
        assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
        assert_eq!(snapshot(&root.join("d (copy)")), [], "theirs stays theirs");
        assert_eq!(read(root.join("d (copy 2)/f")), NEW);
    }

    // ── links ────────────────────────────────────────────────────────────

    /// `src/real/f`, an empty `dst`, and `src/l` linking to `target`.
    fn link_fixture(target: &str) -> (TestDir, PathBuf) {
        let root = tempdir();
        std::fs::create_dir_all(root.join("src/real")).unwrap();
        std::fs::create_dir(root.join("dst")).unwrap();
        std::fs::write(root.join("src/real/f"), OLD).unwrap();
        let link = root.join("src/l");
        std::os::unix::fs::symlink(target, &link).unwrap();
        (root, link)
    }

    fn target_of(link: impl AsRef<Path>) -> PathBuf {
        std::fs::read_link(link).unwrap()
    }

    #[tokio::test]
    async fn copying_a_link_to_a_folder_or_to_nothing_copies_the_link() {
        for target in ["real", "../src/real", "again", "gone", "l"] {
            let (root, link) = link_fixture(target);
            std::os::unix::fs::symlink("real", root.join("src/again")).unwrap();
            let (dst, choice) = (root.join("dst"), ConflictChoice::Skip);
            let before = snapshot(&root.join("src"));
            let (prompts, errors) = paste(OpKind::Copy, &[&link], &dst, choice).await;
            assert!(errors.is_empty(), "{target}: {errors:?}");
            assert_eq!(prompts, 0);
            assert_eq!(target_of(dst.join("l")), Path::new(target));
            assert_eq!(snapshot(&root.join("src")), before);
            // The same inside a folder that is copied.
            let src = root.join("src");
            let (_, errors) = paste(OpKind::Copy, &[&src], &dst, choice).await;
            assert!(errors.is_empty(), "{target}: {errors:?}");
            assert_eq!(target_of(dst.join("src/l")), Path::new(target));
        }
    }

    #[tokio::test]
    async fn copying_a_link_to_a_file_still_copies_the_file() {
        let (root, link) = link_fixture("real/f");
        let dst = root.join("dst");
        let (_, errors) = paste(OpKind::Copy, &[&link], &dst, ConflictChoice::Skip).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            !std::fs::symlink_metadata(dst.join("l"))
                .unwrap()
                .is_symlink()
        );
        assert_eq!(read(dst.join("l")), OLD);
    }

    #[tokio::test]
    async fn a_link_going_to_a_taken_name_asks_and_obeys_the_answer() {
        use ConflictChoice::{Overwrite, RenameCopy, Skip};
        for holder in ["file", "link", "folder"] {
            for choice in [Skip, Overwrite, RenameCopy] {
                let (root, link) = link_fixture("real");
                let (dst, taken) = (root.join("dst"), root.join("dst/l"));
                let kept = root.join("kept");
                std::fs::write(&kept, NEW).unwrap();
                match holder {
                    "file" => std::fs::write(&taken, NEW).unwrap(),
                    "link" => std::os::unix::fs::symlink(&kept, &taken).unwrap(),
                    _ => std::fs::create_dir(&taken).unwrap(),
                }
                let before = snapshot(&dst);
                let (prompts, errors) = paste(OpKind::Copy, &[&link], &dst, choice).await;
                let what = format!("{holder}, {choice:?}");
                assert_eq!(prompts, 1, "{what}");
                assert_eq!(read(&kept), NEW, "{what}: never written through");
                assert_eq!(target_of(&link), Path::new("real"), "{what}");
                assert!(temporaries(&dst).is_empty(), "{what}");
                match choice {
                    Overwrite if holder == "folder" => {
                        assert_eq!(errors.len(), 1, "{what}");
                        assert!(errors[0].1.to_string().contains("is a folder"));
                        assert_eq!(snapshot(&dst), before, "{what}");
                    }
                    Overwrite => assert_eq!(target_of(&taken), Path::new("real"), "{what}"),
                    Skip => assert_eq!(snapshot(&dst), before, "{what}"),
                    RenameCopy => {
                        assert_eq!(target_of(dst.join("l (copy)")), Path::new("real"));
                        assert_eq!(snapshot(&dst).len(), 2, "{what}");
                    }
                }
                assert_eq!(errors.is_empty(), choice != Overwrite || holder != "folder");
            }
        }
    }

    #[tokio::test]
    async fn a_link_pasted_where_it_already_is_is_never_lost() {
        for kind in [OpKind::Copy, OpKind::Move] {
            for target in ["real", "gone"] {
                for choice in [ConflictChoice::Overwrite, ConflictChoice::RenameCopy] {
                    let (root, link) = link_fixture(target);
                    // Through a link to the folder, so a Move can't tell by
                    // the path alone.
                    let via = root.join("via");
                    std::os::unix::fs::symlink(root.join("src"), &via).unwrap();
                    let (_, errors) = paste(kind, &[&link], &via, choice).await;
                    assert!(errors.is_empty(), "{errors:?}");
                    let copy = root.join("src/l (copy)");
                    if choice == ConflictChoice::RenameCopy {
                        assert_eq!(target_of(copy), Path::new(target));
                    } else {
                        assert!(!present(copy));
                    }
                    assert_eq!(target_of(&link), Path::new(target), "{kind:?} {choice:?}");
                }
            }
        }
    }

    /// `pack/x` was a link to `home` when it was copied, and is a folder now.
    /// Copying it again must not write into `home`.
    #[tokio::test]
    async fn a_link_planted_by_a_copy_never_leads_a_later_one_outside() {
        for kind in [OpKind::Copy, OpKind::Move] {
            for apply_to_all in [false, true] {
                for level in ["x", "in/x", "in/deeper/x"] {
                    let what = format!("{kind:?}, all: {apply_to_all}, {level}");
                    let root = tempdir();
                    let (home, pack, dst) =
                        (root.join("home"), root.join("src/pack"), root.join("dst"));
                    let x = pack.join(level);
                    std::fs::create_dir_all(x.parent().unwrap()).unwrap();
                    std::fs::create_dir(&home).unwrap();
                    std::fs::create_dir(&dst).unwrap();
                    std::fs::write(home.join("authorized_keys"), OLD).unwrap();
                    // Clashes too, so a remembered answer comes from here
                    // or from the link, whichever is met first.
                    std::fs::write(pack.join("a"), OLD).unwrap();
                    std::os::unix::fs::symlink(&home, &x).unwrap();
                    let choice = ConflictChoice::Overwrite;
                    let (_, errors) = paste(OpKind::Copy, &[&pack], &dst, choice).await;
                    assert!(errors.is_empty(), "{what}: {errors:?}");
                    let copied = dst.join("pack").join(level);
                    assert_eq!(target_of(&copied), home, "{what}: planted");

                    std::fs::remove_file(&x).unwrap();
                    std::fs::create_dir(&x).unwrap();
                    std::fs::write(x.join("authorized_keys"), NEW).unwrap();
                    std::fs::write(x.join("planted"), NEW).unwrap();
                    let (prompts, errors) =
                        paste_answering(kind, &[&pack], &dst, choice, apply_to_all).await;
                    assert!(errors.is_empty(), "{what}: {errors:?}");
                    // "Apply to all" for the file says nothing about the link.
                    assert_eq!(prompts, 2, "{what}");
                    assert_eq!(
                        snapshot(&home),
                        [(home.join("authorized_keys"), Some(OLD.to_vec()))],
                        "{what}: nothing written outside"
                    );
                    assert!(std::fs::symlink_metadata(&copied).unwrap().is_dir());
                    assert_eq!(read(copied.join("authorized_keys")), NEW, "{what}");
                    assert_eq!(read(copied.join("planted")), NEW, "{what}");
                    assert_eq!(temporaries(copied.parent().unwrap()), [""; 0], "{what}");
                    assert_eq!(present(&pack), kind == OpKind::Copy, "{what}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_file_replaces_a_link_and_never_writes_through_it() {
        for kind in [OpKind::Copy, OpKind::Move] {
            for leads_to in ["kept", "folder", "gone"] {
                let (root, source, dest) = overwrite_fixture();
                std::fs::write(root.join("kept"), OLD).unwrap();
                std::fs::create_dir(root.join("folder")).unwrap();
                std::fs::remove_file(&dest).unwrap();
                std::os::unix::fs::symlink(root.join(leads_to), &dest).unwrap();
                let choice = ConflictChoice::Overwrite;
                let (_, errors) = paste(kind, &[&source], &root.join("dst"), choice).await;
                assert!(errors.is_empty(), "{errors:?}");
                assert!(std::fs::symlink_metadata(&dest).unwrap().is_file());
                assert_eq!(read(&dest), new_bytes());
                assert_eq!(read(root.join("kept")), OLD);
                assert_eq!(snapshot(&root.join("folder")), []);
                assert!(!present(root.join("gone")));
            }
        }
    }

    #[tokio::test]
    async fn keep_both_without_a_free_name_is_an_error_never_an_overwrite() {
        for kind in [OpKind::Copy, OpKind::Move] {
            for source_is in ["folder", "file", "link"] {
                for taken_by in ["link", "file"] {
                    if (source_is, taken_by) == ("folder", "link") {
                        continue; // has its own question, without Keep both
                    }
                    let root = tempdir();
                    let (source, dst) = (root.join("src/x"), root.join("dst"));
                    for folder in ["src", "dst", "home"] {
                        std::fs::create_dir(root.join(folder)).unwrap();
                    }
                    match source_is {
                        "folder" => std::fs::create_dir(&source).unwrap(),
                        "file" => std::fs::write(&source, NEW).unwrap(),
                        _ => std::os::unix::fs::symlink("../home", &source).unwrap(),
                    }
                    match taken_by {
                        "link" => {
                            std::os::unix::fs::symlink(root.join("home"), dst.join("x")).unwrap()
                        }
                        _ => std::fs::write(dst.join("x"), OLD).unwrap(),
                    }
                    std::fs::write(dst.join("x (copy)"), OLD).unwrap();
                    for n in 2..1000 {
                        std::fs::write(dst.join(format!("x (copy {n})")), OLD).unwrap();
                    }
                    let before = snapshot(&root);
                    let choice = ConflictChoice::RenameCopy;
                    let (prompts, errors) = paste(kind, &[&source], &dst, choice).await;
                    let what = format!("{kind:?} {source_is} onto {taken_by}");
                    assert_eq!(prompts, 1, "{what}");
                    assert_eq!(errors.len(), 1, "{what}: {errors:?}");
                    let reason = errors[0].1.to_string();
                    assert_eq!(reason, crate::tr!("copy-names-taken", name = "x"), "{what}");
                    assert_eq!(snapshot(&root), before, "{what}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_link_that_cannot_be_checked_is_named_or_removed() {
        for is_move in [false, true] {
            for taken in [false, true] {
                for stuck in [false, true] {
                    let (root, link) = link_fixture("real");
                    let dest = root.join("dst/l");
                    if taken {
                        std::fs::write(&dest, OLD).unwrap();
                    }
                    let mut backend = FaultyBackend::new(Fault::None);
                    backend.links = Links::Unseen { stuck };
                    let choice = ConflictChoice::Overwrite;
                    let (mut ctx, _rx) = context(Box::new(backend), is_move, choice, no_cancel());
                    ctx.copy_item(Location::local(&link), Location::local(&dest))
                        .await;
                    let what = format!("move {is_move}, taken {taken}, stuck {stuck}");
                    assert_eq!(ctx.errors.len(), 1, "{what}");
                    let reason = ctx.errors[0].1.to_string();
                    assert!(reason.contains("connection"), "{what}: {reason}");
                    assert_eq!(target_of(&link), Path::new("real"), "{what}: still there");
                    // Whatever is new in `dst` is named in the error.
                    let new: Vec<_> = snapshot(&root.join("dst"))
                        .into_iter()
                        .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
                        .filter(|name| !taken || name != "l")
                        .collect();
                    assert_eq!(new.len(), usize::from(!taken || stuck), "{what}: {new:?}");
                    assert!(
                        new.iter().all(|name| reason.contains(&format!("“{name}”"))),
                        "{what}: {reason}"
                    );
                    if taken {
                        assert_eq!(read(&dest), OLD, "{what}");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn a_moved_link_that_never_arrived_keeps_its_source() {
        for taken in [false, true] {
            let (root, link) = link_fixture("real");
            let dest = root.join("dst/l");
            if taken {
                std::fs::write(&dest, OLD).unwrap();
            }
            let mut backend = FaultyBackend::new(Fault::None);
            backend.links = Links::Lost;
            let choice = ConflictChoice::Overwrite;
            let (mut ctx, _rx) = context(Box::new(backend), true, choice, no_cancel());
            ctx.copy_item(Location::local(&link), Location::local(&dest))
                .await;
            assert_eq!(ctx.errors.len(), 1);
            let reason = ctx.errors[0].1.to_string();
            assert_eq!(reason, crate::tr!("copy-link-missing"));
            assert_eq!(target_of(&link), Path::new("real"), "still there");
            assert_eq!(present(&dest), taken);
        }
    }

    #[tokio::test]
    async fn a_link_that_cannot_be_followed_is_reported_and_stays() {
        let (root, link) = link_fixture("real/f");
        let real = root.join("src/real");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root can follow it anyway.
        if std::fs::metadata(&link).is_err() {
            let backend = FaultyBackend::new(Fault::None);
            let choice = ConflictChoice::Overwrite;
            let (mut ctx, _rx) = context(Box::new(backend), true, choice, no_cancel());
            let dest = Location::local(root.join("dst/l"));
            ctx.copy_item(Location::local(&link), dest).await;
            assert_eq!(ctx.errors.len(), 1, "{:?}", ctx.errors);
            assert!(matches!(ctx.errors[0].1, VfsError::PermissionDenied { .. }));
            assert_eq!(target_of(&link), Path::new("real/f"));
            assert_eq!(snapshot(&root.join("dst")), []);
        }
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[tokio::test]
    async fn keeping_both_of_a_link_names_it_after_what_it_leads_to() {
        for (target, expected) in [("real", "v1.2 (copy)"), ("gone", "v1 (copy).2")] {
            let (root, _) = link_fixture("real");
            let link = root.join("src/v1.2");
            std::os::unix::fs::symlink(target, &link).unwrap();
            let src = root.join("src");
            let choice = ConflictChoice::RenameCopy;
            let (_, errors) = paste(OpKind::Copy, &[&link], &src, choice).await;
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(target_of(src.join(expected)), Path::new(target));
        }
    }

    #[tokio::test]
    async fn moving_a_link_across_disks_moves_the_link() {
        for taken in [false, true] {
            let (root, link) = link_fixture("real");
            let dest = root.join("dst/l");
            if taken {
                std::fs::write(&dest, NEW).unwrap();
            }
            let backend = FaultyBackend::new(Fault::None).renames(Renames::CrossDevice);
            let choice = ConflictChoice::Overwrite;
            let (mut ctx, _rx) = context(Box::new(backend), true, choice, no_cancel());
            ctx.rename_moves = true;
            ctx.copy_item(Location::local(&link), Location::local(&dest))
                .await;
            assert!(ctx.errors.is_empty(), "{:?}", ctx.errors);
            assert_eq!(target_of(&dest), Path::new("real"));
            assert!(!present(&link));
            assert_eq!(read(root.join("src/real/f")), OLD);
        }
    }

    #[tokio::test]
    async fn a_link_going_where_links_are_not_supported_is_reported_and_kept() {
        for is_move in [false, true] {
            for claims_links in [false, true] {
                let (root, link) = link_fixture("real");
                let mut backend = FaultyBackend::new(Fault::None);
                backend.links = if claims_links {
                    Links::Refused
                } else {
                    Links::Unclaimed
                };
                let choice = ConflictChoice::Overwrite;
                let (mut ctx, _rx) = context(Box::new(backend), is_move, choice, no_cancel());
                let dest = Location::local(root.join("dst/l"));
                ctx.copy_item(Location::local(&link), dest).await;
                assert_eq!(ctx.errors.len(), 1);
                assert_eq!(ctx.errors[0].1, link_unsupported());
                assert_eq!(snapshot(&root.join("dst")), []);
                assert_eq!(target_of(&link), Path::new("real"));
            }
        }
    }

    #[tokio::test]
    async fn a_link_to_a_folder_above_is_not_a_folder_going_into_itself() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let (_top, root, folder) = nest_fixture();
            let link = root.join("up");
            std::os::unix::fs::symlink(&folder, &link).unwrap();
            let dest_dir = folder.join("sub");
            let (_, errors) = paste(kind, &[&link], &dest_dir, ConflictChoice::Skip).await;
            let refused = errors
                .iter()
                .any(|(_, err)| err.to_string().contains("itself"));
            assert!(!refused, "{errors:?}");
            if kind == OpKind::Move {
                assert!(errors.is_empty(), "{errors:?}");
                assert_eq!(std::fs::read_link(dest_dir.join("up")).unwrap(), folder);
            }
        }
    }

    #[tokio::test]
    async fn a_folder_whose_destination_cannot_be_checked_is_refused() {
        // End to end: a symlink loop can't be examined.
        for kind in [OpKind::Copy, OpKind::Move] {
            let (_top, root, folder) = nest_fixture();
            let looped = root.join("loop");
            std::os::unix::fs::symlink(&looped, &looped).unwrap();
            let before = snapshot(&root);
            let (_, errors) = paste(kind, &[&folder], &looped, ConflictChoice::Overwrite).await;
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(errors[0].1.to_string().contains("couldn't be checked"));
            assert_eq!(snapshot(&root), before);
        }
    }

    #[tokio::test]
    async fn a_merge_that_cannot_be_checked_writes_nothing() {
        for is_move in [false, true] {
            let root = folder_fixture();
            let before = snapshot(&root);
            let mut backend = FaultyBackend::new(Fault::None);
            backend.identity_fails = true;
            let choice = ConflictChoice::Overwrite;
            let (mut ctx, _rx) = context(Box::new(backend), is_move, choice, no_cancel());
            let (source, dest) = (root.join("src/d"), root.join("dst/d"));
            ctx.root = Location::local(&source);
            ctx.copy_item(Location::local(&source), Location::local(&dest))
                .await;
            assert_eq!(ctx.errors.len(), 1, "{:?}", ctx.errors);
            let reason = ctx.errors[0].1.to_string();
            assert!(reason.contains("couldn't be checked"), "{reason}");
            assert!(reason.contains("connection"), "says why: {reason}");
            assert_eq!(snapshot(&root), before);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::vfs::Location;
    use crate::test_dir::TestDir;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    // ── Clipboard: pure logic, no I/O ───────────────────────────────────

    #[test]
    fn clipboard_starts_empty() {
        let clipboard = Clipboard::new();
        assert!(clipboard.is_empty());
        assert_eq!(clipboard.op(), None);
    }

    #[test]
    fn set_copy_and_set_cut_replace_op_and_contents() {
        let mut clipboard = Clipboard::new();
        clipboard.set_copy(vec![Location::local("/a")]);
        assert_eq!(clipboard.op(), Some(ClipboardOp::Copy));
        assert_eq!(clipboard.locations(), &[Location::local("/a")]);

        clipboard.set_cut(vec![Location::local("/b"), Location::local("/c")]);
        assert_eq!(clipboard.op(), Some(ClipboardOp::Cut));
        assert_eq!(clipboard.locations().len(), 2);
    }

    #[test]
    fn clear_empties_the_clipboard() {
        let mut clipboard = Clipboard::new();
        clipboard.set_copy(vec![Location::local("/a")]);
        clipboard.clear();
        assert!(clipboard.is_empty());
        assert_eq!(clipboard.op(), None);
    }

    // ── OpId / OpIdSource ────────────────────────────────────────────────

    #[test]
    fn op_id_source_hands_out_increasing_distinct_ids() {
        let mut ids = OpIdSource::default();
        let a = ids.alloc();
        let b = ids.alloc();
        assert_ne!(a, b);
    }

    #[test]
    fn op_request_hash_depends_only_on_id() {
        use std::hash::{Hash, Hasher};
        let mut ids = OpIdSource::default();
        let id = ids.alloc();
        let a = OpRequest::new(
            id,
            OpKind::Copy,
            vec![Location::local("/a")],
            Location::local("/dest"),
        );
        // A different `sources`/`dest_dir` with the *same* id still hashes
        // identically — id alone is the identity `Subscription::run_with`
        // relies on (see the type's doc comment).
        let b = OpRequest::new(id, OpKind::Move, vec![], Location::local("/other"));
        let hash_of = |r: &OpRequest| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            r.hash(&mut hasher);
            hasher.finish()
        };
        assert_eq!(hash_of(&a), hash_of(&b));
    }

    // ── split_extension / unique_rename_dest ────────────────────────────

    #[test]
    fn split_extension_finds_the_last_dot() {
        assert_eq!(
            split_extension(std::path::Path::new("report.tar.gz")),
            ("report.tar".into(), ".gz".into())
        );
        assert_eq!(
            split_extension(std::path::Path::new("readme")),
            ("readme".into(), OsString::new())
        );
    }

    #[test]
    fn split_extension_treats_a_leading_dot_as_no_extension() {
        assert_eq!(
            split_extension(std::path::Path::new(".bashrc")),
            (".bashrc".into(), OsString::new())
        );
    }

    /// The stem and extension every valid UTF-8 name had before the split
    /// moved from text to bytes (issue #151). These must not change.
    #[test]
    fn split_extension_keeps_its_results_for_utf8_names() {
        for (path, stem, extension) in [
            ("/d/report.pdf", "report", ".pdf"),
            ("/d/readme", "readme", ""),
            ("/d/.bashrc", ".bashrc", ""),
            ("/d/.config.toml", ".config", ".toml"),
            ("/d/..hidden", ".", ".hidden"),
            ("/d/a.b.c.d", "a.b.c", ".d"),
            ("/d/trailing.", "trailing", "."),
            ("/d/report (copy).pdf", "report (copy)", ".pdf"),
            ("/d/report (copy 2)", "report (copy 2)", ""),
            ("/d/a.tar.gz", "a.tar", ".gz"),
            ("/d/folder", "folder", ""),
            ("/d/v1.2", "v1", ".2"),
            ("/d/folder/", "folder", ""),
            ("/d/😀.🎉", "😀", ".🎉"),
            ("/d/café 😀", "café 😀", ""),
            ("/", "", ""),
        ] {
            let (got_stem, got_extension) = split_extension(std::path::Path::new(path));
            assert_eq!(got_stem, *stem, "stem of {path}");
            assert_eq!(got_extension, *extension, "extension of {path}");
        }
    }

    /// Runs `kind` on `source` into `into`, answering "Keep both".
    async fn keep_both(kind: OpKind, source: &Path, into: &Path) -> Vec<OpEvent> {
        let request = OpRequest::new(
            OpIdSource::default().alloc(),
            kind,
            vec![Location::local(source)],
            Location::local(into),
        );
        drain_answering_conflicts_with(
            run(&request),
            ConflictDecision {
                choice: ConflictChoice::RenameCopy,
                apply_to_all: false,
            },
        )
        .await
    }

    /// Every file in `dir` as (name bytes, contents), sorted by name.
    fn files_by_name_bytes(dir: &Path) -> Vec<(Vec<u8>, Vec<u8>)> {
        use std::os::unix::ffi::OsStringExt;
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let contents = std::fs::read(entry.path()).unwrap();
                (entry.file_name().into_vec(), contents)
            })
            .collect();
        files.sort();
        files
    }

    #[tokio::test]
    async fn keep_both_keeps_the_bytes_of_a_name_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        // (name, first copy, second copy): the odd byte in the stem, then
        // in the extension.
        let cases: [[&[u8]; 3]; 2] = [
            [b"x\xFF.txt", b"x\xFF (copy).txt", b"x\xFF (copy 2).txt"],
            [b"x.t\xFF", b"x (copy).t\xFF", b"x (copy 2).t\xFF"],
        ];
        for kind in [OpKind::Copy, OpKind::Move] {
            for [name, first, second] in cases {
                let src = tempdir();
                let dst = tempdir();
                let file = std::ffi::OsStr::from_bytes(name);
                let source = src.join(file);
                std::fs::write(dst.join(file), b"already there").unwrap();

                for contents in [b"one", b"two"] {
                    std::fs::write(&source, contents).unwrap();
                    let events = keep_both(kind, &source, &dst).await;
                    assert!(
                        matches!(events.last(), Some(OpEvent::Finished { errors, .. }) if errors.is_empty())
                    );
                    assert_eq!(source.exists(), kind == OpKind::Copy, "{kind:?}");
                }

                let mut expected = vec![
                    (name.to_vec(), b"already there".to_vec()),
                    (first.to_vec(), b"one".to_vec()),
                    (second.to_vec(), b"two".to_vec()),
                ];
                expected.sort();
                assert_eq!(files_by_name_bytes(&dst), expected, "{kind:?}");
            }
        }
    }

    /// The suffix can push a name past the 255 bytes a file name may have.
    /// Nothing is shortened: the file is refused and both sides stay.
    #[tokio::test]
    async fn keep_both_refuses_a_name_the_suffix_would_make_too_long() {
        use std::os::unix::ffi::OsStrExt;
        for odd_byte in [b'x', 0xFF] {
            for kind in [OpKind::Copy, OpKind::Move] {
                let src = tempdir();
                let dst = tempdir();
                let mut name = vec![b'n'; 250];
                name[0] = odd_byte;
                let file = std::ffi::OsStr::from_bytes(&name);
                std::fs::write(src.join(file), b"new").unwrap();
                std::fs::write(dst.join(file), b"already there").unwrap();

                let events = keep_both(kind, &src.join(file), &dst).await;

                assert!(
                    matches!(events.last(), Some(OpEvent::Finished { errors, .. }) if errors.len() == 1),
                    "{kind:?}"
                );
                assert_eq!(files_by_name_bytes(&src), [(name.clone(), b"new".to_vec())]);
                assert_eq!(
                    files_by_name_bytes(&dst),
                    [(name.clone(), b"already there".to_vec())]
                );
            }
        }
    }

    // ── Integration tests: real LocalBackend I/O over temp dirs ─────────
    //
    // Every test below drives `run()` end to end: a real spawned tokio
    // task, a real bounded event channel, real disk I/O through
    // `LocalBackend`. `#[tokio::test]` provides the runtime `tokio::spawn`/
    // `tokio::task::spawn_blocking` need, the same posture
    // `modules::local`'s own integration tests already take.

    /// A fresh, empty directory for one test.
    ///
    /// The name carries a per-process counter as well as the pid and the
    /// time: tests run on parallel threads, and two threads can read the
    /// same nanosecond (measured: about one name in ten repeated with 16
    /// threads asking at once). Without the counter two tests could share a
    /// directory and delete or overwrite each other's files (issue #106).
    /// `create_dir` (not `create_dir_all`) also refuses a name that somehow
    /// exists already instead of silently sharing it.
    fn tempdir() -> TestDir {
        TestDir::new("ops")
    }

    /// Drains `stream` to completion, auto-answering every `Conflict` with
    /// `answer` — the shared driver every "conflict resolves one way" test
    /// below reuses. Returns every event seen, in order, so a test can
    /// assert on the whole shape (e.g. "no `Conflict` before the second
    /// file" or "exactly one `Conflict`").
    async fn drain_answering_conflicts_with(
        mut stream: BoxStream<'static, OpEvent>,
        answer: ConflictDecision,
    ) -> Vec<OpEvent> {
        let mut seen = Vec::new();
        while let Some(event) = stream.next().await {
            if let OpEvent::Conflict { ref reply, .. } = event {
                let mut reply = reply.clone();
                reply.try_send(answer).unwrap();
            }
            let is_terminal = matches!(event, OpEvent::Finished { .. } | OpEvent::Cancelled);
            seen.push(event);
            if is_terminal {
                break;
            }
        }
        seen
    }

    #[tokio::test]
    async fn copy_streams_a_file_tree_between_two_local_roots() {
        // "Cross-'backend' copy via two local roots" (PLAN.md): there is
        // only one real backend to test against until SFTP lands, so a
        // plain `OpKind::Copy` between two independent temp roots is what
        // exercises the exact same read-stream/write-sink code path a
        // genuine cross-backend copy would (Copy never takes the
        // same-backend rename fast path Move does, regardless of how
        // similar the two roots are).
        let src_root = tempdir();
        let dst_root = tempdir();
        std::fs::write(src_root.join("a.txt"), b"hello").unwrap();
        std::fs::create_dir(src_root.join("sub")).unwrap();
        std::fs::write(src_root.join("sub/b.txt"), b"world").unwrap();

        let mut ids = OpIdSource::default();
        let request = OpRequest::new(
            ids.alloc(),
            OpKind::Copy,
            vec![Location::local(&src_root)],
            Location::local(&dst_root),
        );
        let events = drain_answering_conflicts_with(
            run(&request),
            ConflictDecision {
                choice: ConflictChoice::Skip,
                apply_to_all: false,
            },
        )
        .await;

        assert!(
            matches!(events.last(), Some(OpEvent::Finished { errors, .. }) if errors.is_empty())
        );

        let dst_name = src_root.file_name().unwrap();
        let copied_root = dst_root.join(dst_name);
        assert_eq!(std::fs::read(copied_root.join("a.txt")).unwrap(), b"hello");
        assert_eq!(
            std::fs::read(copied_root.join("sub/b.txt")).unwrap(),
            b"world"
        );
        // The source tree is untouched — this was a copy, not a move.
        assert!(src_root.join("a.txt").exists());
    }

    #[tokio::test]
    async fn copy_preserves_non_utf8_names() {
        let src_root = tempdir();
        let dst_root = tempdir();
        let raw_name = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
        std::fs::write(src_root.join(raw_name), b"x").unwrap();

        let mut ids = OpIdSource::default();
        let request = OpRequest::new(
            ids.alloc(),
            OpKind::Copy,
            vec![Location::local(src_root.join(raw_name))],
            Location::local(&dst_root),
        );
        let events = drain_answering_conflicts_with(
            run(&request),
            ConflictDecision {
                choice: ConflictChoice::Skip,
                apply_to_all: false,
            },
        )
        .await;
        assert!(
            matches!(events.last(), Some(OpEvent::Finished { errors, .. }) if errors.is_empty())
        );

        let copied = dst_root.join(raw_name);
        assert_eq!(std::fs::read(&copied).unwrap(), b"x");
    }

    #[tokio::test]
    async fn move_within_one_root_takes_the_rename_fast_path_and_deletes_the_source() {
        let root = tempdir();
        std::fs::create_dir(root.join("from")).unwrap();
        std::fs::create_dir(root.join("to")).unwrap();
        std::fs::write(root.join("from/f.txt"), b"data").unwrap();

        let mut ids = OpIdSource::default();
        let request = OpRequest::new(
            ids.alloc(),
            OpKind::Move,
            vec![Location::local(root.join("from/f.txt"))],
            Location::local(root.join("to")),
        );
        let events = drain_answering_conflicts_with(
            run(&request),
            ConflictDecision {
                choice: ConflictChoice::Skip,
                apply_to_all: false,
            },
        )
        .await;
        assert!(
            matches!(events.last(), Some(OpEvent::Finished { errors, .. }) if errors.is_empty())
        );

        assert!(!root.join("from/f.txt").exists());
        assert_eq!(std::fs::read(root.join("to/f.txt")).unwrap(), b"data");
    }

    #[tokio::test]
    async fn move_deletes_the_source_tree_after_a_streamed_copy() {
        let src_root = tempdir();
        let dst_root = tempdir();
        std::fs::create_dir(src_root.join("dir")).unwrap();
        std::fs::write(src_root.join("dir/f.txt"), b"data").unwrap();

        let mut ids = OpIdSource::default();
        let request = OpRequest::new(
            ids.alloc(),
            OpKind::Move,
            vec![Location::local(src_root.join("dir"))],
            Location::local(&dst_root),
        );
        let events = drain_answering_conflicts_with(
            run(&request),
            ConflictDecision {
                choice: ConflictChoice::Skip,
                apply_to_all: false,
            },
        )
        .await;
        assert!(
            matches!(events.last(), Some(OpEvent::Finished { errors, .. }) if errors.is_empty())
        );

        assert!(!src_root.join("dir").exists());
        assert_eq!(std::fs::read(dst_root.join("dir/f.txt")).unwrap(), b"data");
    }

    #[tokio::test]
    async fn conflict_overwrite_replaces_the_existing_destination() {
        let src_root = tempdir();
        let dst_root = tempdir();
        std::fs::write(src_root.join("f.txt"), b"new").unwrap();
        std::fs::write(dst_root.join("f.txt"), b"old-longer-content").unwrap();

        let mut ids = OpIdSource::default();
        let request = OpRequest::new(
            ids.alloc(),
            OpKind::Copy,
            vec![Location::local(src_root.join("f.txt"))],
            Location::local(&dst_root),
        );
        let events = drain_answering_conflicts_with(
            run(&request),
            ConflictDecision {
                choice: ConflictChoice::Overwrite,
                apply_to_all: false,
            },
        )
        .await;

        assert!(events.iter().any(|e| matches!(e, OpEvent::Conflict { .. })));
        assert!(
            matches!(events.last(), Some(OpEvent::Finished { errors, .. }) if errors.is_empty())
        );
        assert_eq!(std::fs::read(dst_root.join("f.txt")).unwrap(), b"new");
    }

    #[tokio::test]
    async fn conflict_skip_leaves_the_existing_destination_untouched() {
        let src_root = tempdir();
        let dst_root = tempdir();
        std::fs::write(src_root.join("f.txt"), b"new").unwrap();
        std::fs::write(dst_root.join("f.txt"), b"old").unwrap();

        let mut ids = OpIdSource::default();
        let request = OpRequest::new(
            ids.alloc(),
            OpKind::Copy,
            vec![Location::local(src_root.join("f.txt"))],
            Location::local(&dst_root),
        );
        let events = drain_answering_conflicts_with(
            run(&request),
            ConflictDecision {
                choice: ConflictChoice::Skip,
                apply_to_all: false,
            },
        )
        .await;

        assert!(
            matches!(events.last(), Some(OpEvent::Finished { errors, .. }) if errors.is_empty())
        );
        assert_eq!(std::fs::read(dst_root.join("f.txt")).unwrap(), b"old");
    }

    #[tokio::test]
    async fn conflict_rename_copy_keeps_both_files() {
        let src_root = tempdir();
        let dst_root = tempdir();
        std::fs::write(src_root.join("f.txt"), b"new").unwrap();
        std::fs::write(dst_root.join("f.txt"), b"old").unwrap();

        let mut ids = OpIdSource::default();
        let request = OpRequest::new(
            ids.alloc(),
            OpKind::Copy,
            vec![Location::local(src_root.join("f.txt"))],
            Location::local(&dst_root),
        );
        let events = drain_answering_conflicts_with(
            run(&request),
            ConflictDecision {
                choice: ConflictChoice::RenameCopy,
                apply_to_all: false,
            },
        )
        .await;

        assert!(
            matches!(events.last(), Some(OpEvent::Finished { errors, .. }) if errors.is_empty())
        );
        assert_eq!(std::fs::read(dst_root.join("f.txt")).unwrap(), b"old");
        assert_eq!(
            std::fs::read(dst_root.join("f (copy).txt")).unwrap(),
            b"new"
        );
    }

    #[tokio::test]
    async fn conflict_apply_to_all_answers_every_later_conflict_without_prompting() {
        let src_root = tempdir();
        let dst_root = tempdir();
        std::fs::write(src_root.join("a.txt"), b"a-new").unwrap();
        std::fs::write(src_root.join("b.txt"), b"b-new").unwrap();
        std::fs::write(dst_root.join("a.txt"), b"a-old").unwrap();
        std::fs::write(dst_root.join("b.txt"), b"b-old").unwrap();

        let mut ids = OpIdSource::default();
        let request = OpRequest::new(
            ids.alloc(),
            OpKind::Copy,
            vec![
                Location::local(src_root.join("a.txt")),
                Location::local(src_root.join("b.txt")),
            ],
            Location::local(&dst_root),
        );
        let events = drain_answering_conflicts_with(
            run(&request),
            ConflictDecision {
                choice: ConflictChoice::Overwrite,
                apply_to_all: true,
            },
        )
        .await;

        let conflict_count = events
            .iter()
            .filter(|e| matches!(e, OpEvent::Conflict { .. }))
            .count();
        assert_eq!(conflict_count, 1, "only the first conflict should prompt");
        assert!(
            matches!(events.last(), Some(OpEvent::Finished { errors, .. }) if errors.is_empty())
        );
        assert_eq!(std::fs::read(dst_root.join("a.txt")).unwrap(), b"a-new");
        assert_eq!(std::fs::read(dst_root.join("b.txt")).unwrap(), b"b-new");
    }

    #[tokio::test]
    async fn cancelling_a_copy_or_move_after_a_failure_still_reports_that_failure() {
        for kind in [OpKind::Copy, OpKind::Move] {
            let (src_root, dst_root) = (tempdir(), tempdir());
            std::fs::write(src_root.join("a.txt"), b"new").unwrap();
            std::fs::write(dst_root.join("a.txt"), b"old").unwrap();
            let gone = Location::local(src_root.join("gone.txt"));
            let request = OpRequest::new(
                OpIdSource::default().alloc(),
                kind,
                vec![gone.clone(), Location::local(src_root.join("a.txt"))],
                Location::local(&dst_root),
            );
            let mut stream = run(&request);
            let mut last = None;
            while let Some(event) = stream.next().await {
                // Dropping the question's reply channel cancels the op.
                if !matches!(event, OpEvent::Conflict { .. }) {
                    last = Some(event);
                }
            }
            let Some(OpEvent::Finished { errors, omitted: 0 }) = last else {
                panic!("{kind:?}: the failure is lost: {last:?}");
            };
            assert_eq!(errors.len(), 1, "{kind:?}: {errors:?}");
            assert_eq!(errors[0].0, gone);
            assert_eq!(std::fs::read(src_root.join("a.txt")).unwrap(), b"new");
            assert_eq!(std::fs::read(dst_root.join("a.txt")).unwrap(), b"old");
        }
    }

    #[tokio::test]
    async fn cancel_mid_copy_stops_early_and_removes_the_partial_destination() {
        let src_root = tempdir();
        let dst_root = tempdir();
        // Big enough that the bounded write-sink channel (4 x 64 KiB =
        // 256 KiB of slack, `modules::local::CHANNEL_CAPACITY`/
        // `CHUNK_SIZE`) forces this copy through many `.await` points —
        // plenty of room for a cancel issued after the first progress
        // event to land well before the file finishes.
        let payload = vec![7u8; 32 * 1024 * 1024];
        std::fs::write(src_root.join("big.bin"), &payload).unwrap();

        let mut ids = OpIdSource::default();
        let request = OpRequest::new(
            ids.alloc(),
            OpKind::Copy,
            vec![Location::local(src_root.join("big.bin"))],
            Location::local(&dst_root),
        );
        let mut stream = run(&request);

        // Cancel as soon as the first progress-bearing event arrives.
        loop {
            match stream.next().await {
                Some(OpEvent::Started { .. }) => continue,
                Some(OpEvent::Progress { .. }) | Some(OpEvent::FileStarted { .. }) => {
                    request.request_cancel();
                    break;
                }
                other => panic!("expected Started/Progress before Finished, got {other:?}"),
            }
        }

        let mut saw_cancelled = false;
        while let Some(event) = stream.next().await {
            if matches!(event, OpEvent::Cancelled) {
                saw_cancelled = true;
            }
            if matches!(event, OpEvent::Cancelled | OpEvent::Finished { .. }) {
                break;
            }
        }
        assert!(saw_cancelled, "expected the op to report Cancelled");
        assert!(
            !dst_root.join("big.bin").exists(),
            "a cancelled copy must not leave a partial file behind"
        );
        // The source is untouched — this was a Copy, and cancel must not
        // ever touch the source side regardless of op kind.
        assert_eq!(
            std::fs::read(src_root.join("big.bin")).unwrap().len(),
            payload.len()
        );
    }

    // ── a failed destination write is a failed copy, with no partial file ─

    #[tokio::test]
    async fn copying_to_a_full_device_is_an_error_not_a_done_copy() {
        let dir = tempdir();
        let source = dir.join("src.bin");
        std::fs::write(&source, vec![7u8; 3 * 1024 * 1024]).unwrap();
        let backend = crate::modules::local::LocalBackend::new();
        let mut bytes_done = 0;
        let (mut tx, _rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let cancel = AtomicBool::new(false);
        let result = copy_bytes(
            &backend,
            &backend,
            &Location::local(&source),
            &Location::local("/dev/full"),
            // Plain create-or-truncate: `/dev/full` exists, and the point
            // here is the ENOSPC on write, not the exclusive create.
            WriteOptions::default(),
            &mut Transfer {
                cancel: &cancel,
                bytes_done: &mut bytes_done,
                tx: &mut tx,
                mode: None,
                unset_modes: &mut UnsetModes::default(),
            },
        )
        .await;
        assert!(result.is_err(), "ENOSPC must not look like success");
    }

    #[tokio::test]
    async fn an_aborted_write_removes_the_partial_destination() {
        let dir = tempdir();
        let dest_path = dir.join("partial.bin");
        std::fs::write(&dest_path, b"half").unwrap();
        let backend = crate::modules::local::LocalBackend::new();
        // A sink whose every send fails, standing in for a dead writer.
        let mut sink: crate::core::vfs::WriteSink =
            Box::pin(futures::sink::unfold((), |(), _chunk: Vec<u8>| async {
                Err(VfsError::Other {
                    message: "disk full".to_owned(),
                })
            }));
        let _ = sink.send(vec![1]).await;
        let err = abort_write(
            &mut sink,
            &backend,
            &Location::local(&dest_path),
            VfsError::Other {
                message: "fallback".to_owned(),
            },
        )
        .await;
        assert!(matches!(err, VfsError::Other { .. }));
        assert!(!dest_path.exists(), "the partial file is removed");
    }

    // ── Trash and delete ────────────────────────────────────────────────
    //
    // None of these depend on timing. Cancel is triggered by the backend
    // itself after a fixed number of removals (not by a clock or by racing
    // the event stream), and progress events are never asserted on because
    // they are best-effort by design (`try_send_event` may drop them).

    use crate::core::fs::entry::FileEntry;
    use crate::core::vfs::{DirEvent, ReadStream, WriteSink};
    use std::collections::{BTreeMap, HashSet};
    use std::sync::Mutex;

    /// One node of the in-memory tree.
    struct Node {
        kind: EntryKind,
        is_symlink: bool,
    }

    #[derive(Default)]
    struct TreeState {
        nodes: BTreeMap<PathBuf, Node>,
        /// Paths whose `remove` fails with permission denied.
        refuse: HashSet<PathBuf>,
        removed: Vec<PathBuf>,
        /// Every `remove` call, successful or not.
        attempted: Vec<PathBuf>,
        listed: Vec<PathBuf>,
        /// What `list` claims about a child, when different from the node
        /// (a server that reports followed attributes).
        claimed: BTreeMap<PathBuf, (EntryKind, bool)>,
        /// Extra names `list` returns for a directory (hostile server).
        phantoms: BTreeMap<PathBuf, Vec<OsString>>,
        /// `(parent, child)`: after `list(parent)` answers, `child` becomes
        /// a symlink (a swap racing the walk).
        swap_after_list: Vec<(PathBuf, PathBuf, usize)>,
        /// Every directory has one child directory `a`, forever.
        endless: bool,
        /// After this many successful removals, flip the flag.
        cancel_after: Option<(usize, Arc<AtomicBool>)>,
    }

    /// An in-memory remote-like backend. Like SFTP, `remove` on a directory
    /// that still has children fails; the engine has to go depth first.
    #[derive(Clone, Default)]
    struct TreeBackend {
        state: Arc<Mutex<TreeState>>,
    }

    fn fake(path: &str) -> Location {
        Location {
            scheme: "fake".to_owned(),
            authority: None,
            path: PathBuf::from(path),
        }
    }

    impl TreeBackend {
        fn with(self, path: &str, kind: EntryKind, is_symlink: bool) -> Self {
            self.state
                .lock()
                .unwrap()
                .nodes
                .insert(PathBuf::from(path), Node { kind, is_symlink });
            self
        }
        fn dir(self, path: &str) -> Self {
            self.with(path, EntryKind::Directory, false)
        }
        fn file(self, path: &str) -> Self {
            self.with(path, EntryKind::File, false)
        }
        fn claiming(self, path: &str, kind: EntryKind, is_symlink: bool) -> Self {
            self.state
                .lock()
                .unwrap()
                .claimed
                .insert(PathBuf::from(path), (kind, is_symlink));
            self
        }
        fn phantom(self, dir: &str, name: &[u8]) -> Self {
            use std::os::unix::ffi::OsStrExt;
            self.state
                .lock()
                .unwrap()
                .phantoms
                .entry(PathBuf::from(dir))
                .or_default()
                .push(OsString::from(std::ffi::OsStr::from_bytes(name)));
            self
        }
        /// After the `nth` (1-based) `list` of `parent` answers, `child`
        /// becomes a symlink.
        fn swapping(self, parent: &str, child: &str, nth: usize) -> Self {
            self.state.lock().unwrap().swap_after_list.push((
                PathBuf::from(parent),
                PathBuf::from(child),
                nth,
            ));
            self
        }
        fn listed(&self) -> Vec<PathBuf> {
            self.state.lock().unwrap().listed.clone()
        }
        fn attempted(&self) -> Vec<PathBuf> {
            self.state.lock().unwrap().attempted.clone()
        }
        fn refusing(self, path: &str) -> Self {
            self.state
                .lock()
                .unwrap()
                .refuse
                .insert(PathBuf::from(path));
            self
        }
        fn exists(&self, path: &str) -> bool {
            self.state
                .lock()
                .unwrap()
                .nodes
                .contains_key(Path::new(path))
        }
        fn removed(&self) -> Vec<PathBuf> {
            self.state.lock().unwrap().removed.clone()
        }
    }

    #[async_trait::async_trait]
    impl Backend for TreeBackend {
        fn scheme(&self) -> &'static str {
            "fake"
        }
        fn caps(&self) -> Caps {
            Caps::empty()
        }
        async fn list(&self, location: &Location) -> Result<Vec<FileEntry>, VfsError> {
            let mut state = self.state.lock().unwrap();
            state.listed.push(location.path.clone());
            if state.endless {
                return Ok(vec![FileEntry {
                    name: OsString::from("a"),
                    kind: EntryKind::Directory,
                    size: 0,
                    modified: None,
                    is_symlink: false,
                    mode: None,
                }]);
            }
            let mut entries: Vec<FileEntry> = state
                .nodes
                .iter()
                .filter(|(path, _)| path.parent() == Some(location.path.as_path()))
                .map(|(path, node)| {
                    let (kind, is_symlink) = state
                        .claimed
                        .get(path)
                        .copied()
                        .unwrap_or((node.kind, node.is_symlink));
                    FileEntry {
                        name: path.file_name().map(OsString::from).unwrap_or_default(),
                        kind,
                        size: 0,
                        modified: None,
                        is_symlink,
                        mode: None,
                    }
                })
                .collect();
            for name in state
                .phantoms
                .get(&location.path)
                .cloned()
                .unwrap_or_default()
            {
                entries.push(FileEntry {
                    name,
                    kind: EntryKind::File,
                    size: 0,
                    modified: None,
                    is_symlink: false,
                    mode: None,
                });
            }
            let times_listed = state
                .listed
                .iter()
                .filter(|path| **path == location.path)
                .count();
            let swaps: Vec<PathBuf> = state
                .swap_after_list
                .iter()
                .filter(|(parent, _, nth)| *parent == location.path && *nth == times_listed)
                .map(|(_, child, _)| child.clone())
                .collect();
            for child in swaps {
                if let Some(node) = state.nodes.get_mut(&child) {
                    node.is_symlink = true;
                }
            }
            Ok(entries)
        }
        async fn metadata(&self, location: &Location) -> Result<FileEntry, VfsError> {
            let state = self.state.lock().unwrap();
            if state.endless {
                return Ok(FileEntry {
                    name: OsString::from("a"),
                    kind: EntryKind::Directory,
                    size: 0,
                    modified: None,
                    is_symlink: false,
                    mode: None,
                });
            }
            state
                .nodes
                .get(&location.path)
                .map(|node| FileEntry {
                    name: location
                        .path
                        .file_name()
                        .map(OsString::from)
                        .unwrap_or_default(),
                    kind: node.kind,
                    size: 0,
                    modified: None,
                    is_symlink: node.is_symlink,
                    mode: None,
                })
                .ok_or_else(|| VfsError::NotFound {
                    location: location.to_string(),
                })
        }
        async fn read(&self, _location: &Location) -> Result<ReadStream, VfsError> {
            Err(VfsError::Other {
                message: "unused".to_owned(),
            })
        }
        async fn write(&self, _location: &Location) -> Result<WriteSink, VfsError> {
            Err(VfsError::Other {
                message: "unused".to_owned(),
            })
        }
        async fn mkdir(&self, _location: &Location) -> Result<(), VfsError> {
            Err(VfsError::Other {
                message: "unused".to_owned(),
            })
        }
        async fn rename(&self, _from: &Location, _to: &Location) -> Result<(), VfsError> {
            Err(VfsError::Other {
                message: "unused".to_owned(),
            })
        }
        async fn remove(&self, location: &Location) -> Result<(), VfsError> {
            let mut state = self.state.lock().unwrap();
            state.attempted.push(location.path.clone());
            if state.endless {
                return Ok(());
            }
            if state.refuse.contains(&location.path) {
                return Err(VfsError::PermissionDenied {
                    location: location.to_string(),
                });
            }
            let has_children = state
                .nodes
                .keys()
                .any(|path| path.parent() == Some(location.path.as_path()));
            let is_real_dir = state
                .nodes
                .get(&location.path)
                .is_some_and(|n| n.kind == EntryKind::Directory && !n.is_symlink);
            if is_real_dir && has_children {
                return Err(VfsError::Other {
                    message: "directory not empty".to_owned(),
                });
            }
            if state.nodes.remove(&location.path).is_none() {
                return Err(VfsError::NotFound {
                    location: location.to_string(),
                });
            }
            state.removed.push(location.path.clone());
            if let Some((limit, flag)) = &state.cancel_after
                && state.removed.len() >= *limit
            {
                flag.store(true, Ordering::Relaxed);
            }
            Ok(())
        }
        async fn set_times(
            &self,
            _location: &Location,
            _accessed: Option<std::time::SystemTime>,
            _modified: Option<std::time::SystemTime>,
        ) -> Result<(), VfsError> {
            Ok(())
        }
        fn watch(&self, _location: &Location) -> Option<BoxStream<'static, DirEvent>> {
            None
        }
    }

    /// `run`, but resolving every location to `tree` instead of the global
    /// backend registry.
    fn run_on_tree(request: &OpRequest, tree: &TreeBackend) -> BoxStream<'static, OpEvent> {
        let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let (request, tree) = (request.clone(), tree.clone());
        tokio::spawn(async move {
            let resolve = move |_: &Location| Some(Box::new(tree.clone()) as Box<dyn Backend>);
            execute_removal(request, tx, &resolve).await;
        });
        rx.boxed()
    }

    async fn collect(mut stream: BoxStream<'static, OpEvent>) -> Vec<OpEvent> {
        let mut seen = Vec::new();
        while let Some(event) = stream.next().await {
            let terminal = matches!(event, OpEvent::Finished { .. } | OpEvent::Cancelled);
            seen.push(event);
            if terminal {
                break;
            }
        }
        seen
    }

    fn errors_of(events: &[OpEvent]) -> &[(Location, VfsError)] {
        match events.last() {
            Some(OpEvent::Finished { errors, .. }) => errors,
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    fn delete_request(sources: Vec<Location>) -> OpRequest {
        OpRequest::removal(OpIdSource::default().alloc(), OpKind::Delete, sources)
    }

    /// Written first: a symlink to a directory must be deleted as a link.
    /// Real filesystem, real `LocalBackend`.
    #[tokio::test]
    async fn deleting_a_tree_unlinks_a_symlink_to_a_directory_without_following_it() {
        let root = tempdir();
        let precious = root.join("precious");
        std::fs::create_dir(&precious).unwrap();
        std::fs::write(precious.join("keep.txt"), b"keep").unwrap();
        let tree = root.join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("a.txt"), b"a").unwrap();
        std::os::unix::fs::symlink(&precious, tree.join("link")).unwrap();

        let request = delete_request(vec![Location::local(&tree)]);
        let events = collect(run(&request)).await;

        assert!(errors_of(&events).is_empty());
        assert!(!tree.exists(), "the tree is gone, link included");
        assert_eq!(
            std::fs::read(precious.join("keep.txt")).unwrap(),
            b"keep",
            "the link's target must be untouched"
        );
    }

    #[tokio::test]
    async fn a_symlink_to_a_directory_is_never_listed_on_any_backend() {
        // The link is *reported* as a directory (as a sloppy backend might)
        // with children beneath its path: only `is_symlink` keeps the
        // engine from walking into it.
        let tree = TreeBackend::default()
            .dir("/t")
            .with("/t/link", EntryKind::Directory, true)
            .file("/t/link/inside.txt");
        let request = delete_request(vec![fake("/t")]);
        let events = collect(run_on_tree(&request, &tree)).await;

        // `/t/link/inside.txt` still exists, so removing `/t` fails: that
        // is the proof the link was not entered.
        let listed = tree.state.lock().unwrap().listed.clone();
        assert!(!listed.contains(&PathBuf::from("/t/link")));
        assert!(tree.removed().contains(&PathBuf::from("/t/link")));
        assert!(tree.exists("/t/link/inside.txt"));
        assert!(matches!(events.last(), Some(OpEvent::Finished { .. })));
    }

    #[tokio::test]
    async fn deleting_a_non_empty_folder_removes_children_before_their_directory() {
        let tree = TreeBackend::default()
            .dir("/srv")
            .dir("/srv/d")
            .file("/srv/d/a")
            .dir("/srv/d/sub")
            .file("/srv/d/sub/b");
        let request = delete_request(vec![fake("/srv/d")]);
        let events = collect(run_on_tree(&request, &tree)).await;

        assert!(errors_of(&events).is_empty());
        assert!(!tree.exists("/srv/d"));
        assert!(tree.exists("/srv"), "the parent is not touched");
        let removed = tree.removed();
        let at = |p: &str| removed.iter().position(|r| r == Path::new(p)).unwrap();
        assert!(at("/srv/d/sub/b") < at("/srv/d/sub"));
        assert!(at("/srv/d/sub") < at("/srv/d"));
        assert!(at("/srv/d/a") < at("/srv/d"));
        // The progress total is every item: d, a, sub, b.
        assert!(
            events
                .iter()
                .any(|e| matches!(e, OpEvent::Started { files_total: 4, .. })),
            "the scan's total is announced"
        );
    }

    #[tokio::test]
    async fn one_failing_child_is_one_error_and_the_rest_are_still_removed() {
        let tree = TreeBackend::default()
            .dir("/d")
            .file("/d/a")
            .file("/d/b")
            .file("/d/c")
            .file("/other")
            .refusing("/d/b");
        let request = delete_request(vec![fake("/d"), fake("/other")]);
        let events = collect(run_on_tree(&request, &tree)).await;

        let errors = errors_of(&events);
        assert_eq!(errors.len(), 1, "only the refused item is reported");
        assert_eq!(errors[0].0, fake("/d/b"));
        assert!(!tree.exists("/d/a") && !tree.exists("/d/c"));
        assert!(!tree.exists("/other"), "later sources still go");
        assert!(tree.exists("/d/b"));
        assert!(tree.exists("/d"), "a folder with a survivor stays");
    }

    #[tokio::test]
    async fn cancel_stops_cleanly_and_reports_nothing_as_failed() {
        let request = delete_request(vec![fake("/d")]);
        let tree = TreeBackend::default()
            .dir("/d")
            .file("/d/1")
            .file("/d/2")
            .file("/d/3")
            .file("/d/4")
            .file("/d/5");
        tree.state.lock().unwrap().cancel_after = Some((2, request.cancel.clone()));
        let events = collect(run_on_tree(&request, &tree)).await;

        assert!(matches!(events.last(), Some(OpEvent::Cancelled)));
        assert!(
            !events.iter().any(|e| matches!(e, OpEvent::Finished { .. })),
            "a cancelled op reports no failures"
        );
        assert_eq!(
            tree.removed().len(),
            2,
            "already-removed items stay removed"
        );
        assert!(tree.exists("/d"), "the rest remain");
    }

    #[tokio::test]
    async fn deleting_a_real_local_tree_removes_everything() {
        let root = tempdir();
        std::fs::create_dir_all(root.join("t/sub/deeper")).unwrap();
        std::fs::write(root.join("t/a"), b"a").unwrap();
        std::fs::write(root.join("t/sub/deeper/b"), b"b").unwrap();
        let request = delete_request(vec![Location::local(root.join("t"))]);
        let events = collect(run(&request)).await;
        assert!(errors_of(&events).is_empty());
        assert!(!root.join("t").exists());
    }

    #[tokio::test]
    async fn trash_moves_each_source_and_announces_it_for_undo() {
        let root = tempdir();
        let trash_parent = tempdir();
        let trash_root = trash_parent.join("Trash");
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        std::fs::create_dir(root.join("d")).unwrap();
        std::fs::write(root.join("d/inner"), b"i").unwrap();
        let sources = vec![
            Location::local(root.join("a.txt")),
            Location::local(root.join("missing")),
            Location::local(root.join("d")),
        ];
        let request = OpRequest::removal(OpIdSource::default().alloc(), OpKind::Trash, sources)
            .with_trash_root(trash_root.clone());
        let events = collect(run(&request)).await;

        // One failure, reported once; the items after it still went.
        let errors = errors_of(&events);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, Location::local(root.join("missing")));
        assert!(!root.join("a.txt").exists() && !root.join("d").exists());

        // Exactly the trashed items are announced, in order, and each id
        // restores its item: this is what the undo entry is built from.
        let trashed: Vec<(&Location, &TrashId)> = events
            .iter()
            .filter_map(|e| match e {
                OpEvent::Trashed { original, id } => Some((original, id)),
                _ => None,
            })
            .collect();
        assert_eq!(trashed.len(), 2);
        assert_eq!(trashed[0].0, &Location::local(root.join("a.txt")));
        assert_eq!(trashed[1].0, &Location::local(root.join("d")));
        for (original, id) in trashed {
            assert_eq!(trash::restore(id).unwrap(), original.path);
        }
        assert_eq!(std::fs::read(root.join("d/inner")).unwrap(), b"i");
    }

    #[tokio::test]
    async fn trash_on_a_backend_without_trash_fails_instead_of_deleting() {
        let tree = TreeBackend::default().file("/x");
        let request = OpRequest::removal(
            OpIdSource::default().alloc(),
            OpKind::Trash,
            vec![fake("/x")],
        );
        let events = collect(run_on_tree(&request, &tree)).await;
        assert_eq!(errors_of(&events).len(), 1);
        assert!(tree.exists("/x"), "never a silent permanent delete");
    }

    #[tokio::test]
    async fn only_trash_ops_produce_trashed_events() {
        let root = tempdir();
        std::fs::write(root.join("f"), b"f").unwrap();
        let request = delete_request(vec![Location::local(root.join("f"))]);
        let events = collect(run(&request)).await;
        assert!(!events.iter().any(|e| matches!(e, OpEvent::Trashed { .. })));
    }

    // ── Descent safety, hostile names, bounds, cancel ───────────────────

    /// A tree with a directory-symlink `link` whose target holds `secret`.
    fn assert_link_removed_target_kept(tree: &TreeBackend, link: &str, secret: &str) {
        assert!(tree.attempted().contains(&PathBuf::from(link)));
        assert!(
            !tree.listed().contains(&PathBuf::from(link)),
            "never entered"
        );
        assert!(tree.exists(secret), "the link's target is untouched");
        assert!(!tree.exists(link), "the link itself is gone");
    }

    #[tokio::test]
    async fn an_entry_listed_as_a_directory_but_lstat_says_symlink_is_one_item() {
        // The server reports followed attributes: the listing says "real
        // directory"; only `metadata` (lstat) tells the truth.
        let tree = TreeBackend::default()
            .dir("/t")
            .with("/t/link", EntryKind::Directory, true)
            .claiming("/t/link", EntryKind::Directory, false)
            .file("/t/link/secret");
        let events = collect(run_on_tree(&delete_request(vec![fake("/t")]), &tree)).await;
        assert!(errors_of(&events).is_empty());
        assert_link_removed_target_kept(&tree, "/t/link", "/t/link/secret");
    }

    #[tokio::test]
    async fn an_entry_that_became_a_symlink_after_the_parent_listing_is_not_entered() {
        let tree = TreeBackend::default()
            .dir("/t")
            .dir("/t/d")
            .file("/t/d/secret")
            // The 2nd list of `/t` is the walk's (the 1st is the pre-scan's),
            // so only the walk's own lstat-before-descent can save `secret`.
            .swapping("/t", "/t/d", 2);
        let _ = collect(run_on_tree(&delete_request(vec![fake("/t")]), &tree)).await;
        // `/t/d` was listed once, by the scan (before the swap); the walk
        // must not have listed it again, nor touched what is inside.
        let d_lists = tree
            .listed()
            .iter()
            .filter(|path| **path == Path::new("/t/d"))
            .count();
        assert_eq!(d_lists, 1, "the walk must not enter the swapped entry");
        assert!(tree.exists("/t/d/secret"));
        assert!(!tree.attempted().contains(&PathBuf::from("/t/d/secret")));
    }

    #[tokio::test]
    async fn an_entry_that_becomes_a_symlink_during_the_pre_scan_is_not_counted_into() {
        // The 1st list of `/t` is the pre-scan's.
        let tree = TreeBackend::default()
            .dir("/t")
            .dir("/t/d")
            .file("/t/d/secret")
            .swapping("/t", "/t/d", 1);
        let events = collect(run_on_tree(&delete_request(vec![fake("/t")]), &tree)).await;
        // /t and d only: `secret` was never counted (nor listed).
        assert!(
            events
                .iter()
                .any(|e| matches!(e, OpEvent::Started { files_total: 2, .. }))
        );
        assert!(!tree.listed().contains(&PathBuf::from("/t/d")));
    }

    #[tokio::test]
    async fn an_endless_chain_of_directories_stops_at_the_depth_limit() {
        let tree = TreeBackend::default();
        tree.state.lock().unwrap().endless = true;
        let events = collect(run_on_tree(&delete_request(vec![fake("/t")]), &tree)).await;

        // One failure for the directory at the limit; nothing was removed
        // because every directory above it still has a child.
        assert_eq!(errors_of(&events).len(), 1);
        assert!(tree.attempted().is_empty());
        assert!(
            tree.listed().len() <= MAX_WALK_DEPTH * 2 + 2,
            "bounded work"
        );
    }

    #[tokio::test]
    async fn a_symlink_to_a_directory_three_levels_deep_is_not_entered() {
        let tree = TreeBackend::default()
            .dir("/t")
            .dir("/t/a")
            .dir("/t/a/b")
            .with("/t/a/b/link", EntryKind::Directory, true)
            .claiming("/t/a/b/link", EntryKind::Directory, false)
            .file("/t/a/b/link/secret");
        let _ = collect(run_on_tree(&delete_request(vec![fake("/t")]), &tree)).await;
        assert!(!tree.listed().contains(&PathBuf::from("/t/a/b/link")));
        assert!(tree.exists("/t/a/b/link/secret"));
    }

    #[tokio::test]
    async fn a_symlink_loop_terminates_and_unlinks_the_link() {
        let tree = TreeBackend::default()
            .dir("/t")
            .with("/t/loop", EntryKind::Directory, true)
            .claiming("/t/loop", EntryKind::Directory, false);
        let events = collect(run_on_tree(&delete_request(vec![fake("/t")]), &tree)).await;
        assert!(errors_of(&events).is_empty());
        assert!(!tree.exists("/t/loop") && !tree.exists("/t"));
        assert!(!tree.listed().contains(&PathBuf::from("/t/loop")));
    }

    #[tokio::test]
    async fn a_dangling_link_is_removed_as_one_item() {
        let tree = TreeBackend::default()
            .dir("/t")
            .with("/t/dangling", EntryKind::Other, true);
        let events = collect(run_on_tree(&delete_request(vec![fake("/t")]), &tree)).await;
        assert!(errors_of(&events).is_empty());
        assert!(!tree.exists("/t"));
    }

    #[tokio::test]
    async fn a_top_level_symlink_source_is_unlinked_not_followed() {
        let tree = TreeBackend::default()
            .with("/link", EntryKind::Directory, true)
            .file("/link/secret");
        let _ = collect(run_on_tree(&delete_request(vec![fake("/link")]), &tree)).await;
        assert!(!tree.listed().contains(&PathBuf::from("/link")));
        assert!(tree.exists("/link/secret"));
    }

    #[tokio::test]
    async fn hostile_entry_names_are_reported_and_never_joined() {
        let tree = TreeBackend::default()
            .dir("/t")
            .file("/t/ok")
            .file("/victim")
            .file("/home/u")
            .phantom("/t", b"")
            .phantom("/t", b".")
            .phantom("/t", b"..")
            .phantom("/t", b"a/../../victim")
            .phantom("/t", b"/home/u");
        let events = collect(run_on_tree(&delete_request(vec![fake("/t")]), &tree)).await;

        let errors = errors_of(&events);
        assert_eq!(errors.len(), 5, "one failure per hostile name");
        assert!(errors.iter().all(|(location, _)| *location == fake("/t")));
        assert!(tree.exists("/victim") && tree.exists("/home/u"));
        for attempted in tree.attempted() {
            assert!(attempted.starts_with("/t"), "touched {attempted:?}");
        }
        assert!(!tree.exists("/t/ok"), "the safe sibling still goes");
        assert!(tree.exists("/t"), "a folder with a skipped entry stays");
    }

    #[test]
    fn unsafe_names_are_judged_by_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let unsafe_name = |b: &[u8]| is_unsafe_entry_name(std::ffi::OsStr::from_bytes(b));
        assert!(unsafe_name(b"") && unsafe_name(b".") && unsafe_name(b".."));
        assert!(unsafe_name(b"a/b") && unsafe_name(b"/abs"));
        assert!(unsafe_name(b"x\xff/y"));
        assert!(!unsafe_name(b"caf\xe9.txt") && !unsafe_name(b"...") && !unsafe_name(b".hidden"));
    }

    #[tokio::test]
    async fn the_pre_scan_counts_only_safe_entries_and_never_follows_links() {
        let tree = TreeBackend::default()
            .dir("/t")
            .file("/t/a")
            .with("/t/link", EntryKind::Directory, true)
            .claiming("/t/link", EntryKind::Directory, false)
            .file("/t/link/secret")
            .phantom("/t", b"..")
            .phantom("/t", b"x/y");
        let events = collect(run_on_tree(&delete_request(vec![fake("/t")]), &tree)).await;
        // /t, a, link
        assert!(
            events
                .iter()
                .any(|e| matches!(e, OpEvent::Started { files_total: 3, .. }))
        );
    }

    #[tokio::test]
    async fn a_huge_number_of_failures_is_bounded_and_still_counted() {
        let mut tree = TreeBackend::default().dir("/d");
        for n in 0..500 {
            let path = format!("/d/f{n:04}");
            tree = tree.file(&path).refusing(&path);
        }
        let events = collect(run_on_tree(&delete_request(vec![fake("/d")]), &tree)).await;
        match events.last() {
            Some(OpEvent::Finished { errors, omitted }) => {
                assert_eq!(errors.len(), MAX_KEPT_FAILURES);
                assert_eq!(errors.len() + omitted, 500);
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn started_arrives_before_the_scan_and_cancel_stops_the_scan() {
        let request = delete_request(vec![fake("/d")]);
        let tree = TreeBackend::default().dir("/d").file("/d/1").file("/d/2");
        request.request_cancel(); // cancelled before anything runs
        let events = collect(run_on_tree(&request, &tree)).await;

        assert!(matches!(
            events.first(),
            Some(OpEvent::Started { files_total: 0, .. })
        ));
        assert!(matches!(events.last(), Some(OpEvent::Cancelled)));
        assert!(tree.listed().is_empty(), "the scan did not walk the tree");
        assert!(tree.attempted().is_empty(), "nothing was removed");
    }

    #[tokio::test]
    async fn cancelling_after_a_failure_still_reports_that_failure() {
        let request = delete_request(vec![fake("/d")]);
        let tree = TreeBackend::default()
            .dir("/d")
            .file("/d/a")
            .file("/d/b")
            .file("/d/c")
            .refusing("/d/a");
        // `a` fails, `b` is the first success: cancel lands right after it.
        tree.state.lock().unwrap().cancel_after = Some((1, request.cancel.clone()));
        let events = collect(run_on_tree(&request, &tree)).await;

        let errors = errors_of(&events);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, fake("/d/a"));
        assert!(tree.exists("/d/c"), "the rest remain");
    }

    #[tokio::test]
    async fn a_trash_that_fails_never_falls_back_to_deleting() {
        let root = tempdir();
        std::fs::write(root.join("keep.txt"), b"keep").unwrap();
        // A trash "directory" that cannot be created: its parent is a file.
        std::fs::write(root.join("blocker"), b"x").unwrap();
        let request = OpRequest::removal(
            OpIdSource::default().alloc(),
            OpKind::Trash,
            vec![Location::local(root.join("keep.txt"))],
        )
        .with_trash_root(root.join("blocker/Trash"));
        let events = collect(run(&request)).await;

        assert_eq!(errors_of(&events).len(), 1);
        assert_eq!(std::fs::read(root.join("keep.txt")).unwrap(), b"keep");
    }
}
