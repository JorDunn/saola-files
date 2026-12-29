//! Session undo stack (Stage 10) — Ctrl+Z reverses the most recent
//! invertible op. **Session-scoped, in-memory, no persistence across
//! restarts** (PLAN.md never asked for that), and **no redo**: `UndoStack`
//! is a plain `Vec` that only ever grows (on a successful invertible op)
//! or shrinks by one from the top (on undo) — there is nowhere a redone
//! entry would go back to.
//!
//! **What's invertible, and why "Copy is not undoable" (Jordan's decision,
//! PLAN.md verbatim).** A Copy leaves the source untouched and only ever
//! *adds* bytes at the destination; "undoing" it would mean deleting
//! whatever landed there, but a conflict-resolved Copy (`Overwrite`) may
//! have destructively replaced something that was already at the
//! destination, which a plain delete can never restore — there is no
//! single correct definition of "undo a copy" once conflicts are in play,
//! so this crate doesn't try. `Move`/`Rename`/`Trash`/`New` don't have
//! that problem the same way (see each variant's own doc comment for the
//! precise invertibility argument; an undone New File goes to the trash
//! rather than being deleted), which is why they get pushed here and
//! Copy never does — `main.rs` simply never constructs an `UndoEntry` for
//! an `ops::OpKind::Copy` paste.
//!
//! **Remote-ops capability gating.** [`can_undo_rename`] is the one gate
//! every rename goes through before landing on the stack (of a Move, only
//! what the engine itself did by rename is ever taken back):
//! `from`/`to` must share a backend (scheme + authority) *and* that
//! backend must claim [`Caps::RENAME_IN_PLACE`]. This mirrors
//! `core::fs::ops`'s own same-backend-rename fast path exactly (see that
//! module's doc comment) — undo's no-replace rename *is* that fast
//! path, run in reverse, so a backend that can't do it forward (falling
//! back to a streamed copy+delete instead) can't be trusted to do it
//! backward either. The local and SFTP backends claim it. It's a capability
//! check, not an `is_local()` check.
//!
//! **A Move is undone step by step.** The engine says what it really did
//! (`core::fs::move_record`), so a merge into an existing folder takes back
//! only what came with the Move, and a skipped item is not touched. What
//! replaced another item, or was copied to another disk, can't be taken back:
//! it stays, and the undo says so. A Move with any of those, or of which
//! nothing can be taken back, is on the stack without a toast, so that Ctrl+Z
//! says what stays instead of quietly undoing something older.
//!
//! **After a refused undo, older entries are checked harder.** An entry
//! records names, and by the time it is undone something else can have one of
//! them. That is most likely right after a refused undo: "New File" was
//! renamed, another "New File" appeared, the rename can't be undone, and the
//! entry below it (the creation) would now take the other file. So:
//!
//! - Once an entry is pushed, [`identify`] looks up what tells its items
//!   from any other ([`Backend::identity`]). The look comes after the push,
//!   so an undo asked for within that moment goes by names alone.
//! - A refused undo puts every name it could not settle in doubt, for the
//!   entries below it ([`UndoStack::distrust`]). With a folder's name, so is
//!   everything in it, and so are the folders above it. An entry leaves an
//!   item under a doubted name alone unless it is known to be its own; where
//!   the backend can't tell (SFTP), or the look failed, that is always.
//! - Without a doubt, a different file refuses nothing for a rename, a move
//!   or New File: most editors save by writing a new file over the old one.
//!   It is safe to go ahead, because these never replace or delete anything
//!   with contents. That holds only while the file is in the same folder as
//!   before.
//! - Folders are always checked, and so is everything for New Folder and the
//!   trash ([`Check`]): no editor replaces those.
//!
//! Whoever is refused is told. The check and the rename or remove after it
//! are two steps, so a swap exactly between them is not seen.
//!
//! **A disk that was mounted again** can have another device number, and on
//! some filesystems (FAT, exFAT) its items get other inode numbers. Its old
//! numbers can by then be another disk's. So only the same device, inode and
//! creation time make an item certainly the same one; anything else is left
//! alone, and the sentence says that the disk may have been mounted again
//! rather than claiming that the item was replaced.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::Path;

use futures::StreamExt;

use crate::core::failure::{UndoError, name_in_a_reason, naming_only_the_file};
use crate::core::fs::bulk_rename;
use crate::core::fs::create::NewKind;
use crate::core::fs::entry::EntryKind;
use crate::core::fs::move_record::{MoveRecord, RemovedFolder, UndoMoveStep};
use crate::core::fs::ops::modes::{Unset, set_mode};
use crate::core::fs::trash::{self, TrashId};
use crate::core::fs::undo_told::Told;
use crate::core::vfs::{Backend, Caps, FileId, Location, VfsError};
use crate::tr;

/// One undo-able action, pushed by `main.rs` the moment the corresponding
/// operation completes successfully (see each push call site: `Move` in
/// `App::handle_op_event`'s `Finished` arm, the rest in
/// `App::handle_directory_event`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoEntry {
    /// A Cut→Paste (`ops::OpKind::Move`) that moved something, cancelled or
    /// partly failed ones included: exactly what it did. See the module doc
    /// comment.
    Move(MoveRecord),
    /// A completed inline rename (F2 / "Rename…"): `from` is the entry's
    /// location before, `to` is where it landed. Always invertible in the
    /// same sense a `Move` pair is — a rename is a same-directory
    /// `Backend::rename`, nothing else touched.
    Rename { from: Location, to: Location },
    /// A completed bulk rename: ONE entry for the whole batch, so a single
    /// Ctrl+Z reverts every item. `moves` holds `(current name, original
    /// name)` for each item that is not under its original name, all inside
    /// `dir`. After a fully successful batch that is every renamed item;
    /// after a failed one whose rollback also partly failed it is exactly
    /// the items left changed (see `core::fs::bulk_rename`'s "Partial
    /// failure"). Undoing re-plans against the folder as it is then
    /// (`bulk_rename::plan_undo`), so a swap is undone through a temporary
    /// name rather than by overwriting, and an item that has since been
    /// deleted or renamed again is left alone and reported. Only built when
    /// `dir`'s backend passes the same capability check as a single rename
    /// (`Caps::RENAME_IN_PLACE`).
    BulkRename {
        dir: Location,
        moves: Vec<(OsString, OsString)>,
    },
    /// A trash-delete (Delete key / the context menu's row, where
    /// `Caps::TRASH`): `id` is everything `core::fs::trash::restore` needs
    /// — see that function's own doc comment ("undoing a trash-delete is
    /// exactly `restore(&id)` — nothing else to build", carried over
    /// verbatim from the Stage 9 handoff). `original` is kept only for
    /// [`UndoEntry::label`]'s wording; `restore` itself re-derives the
    /// real original path from the `.trashinfo` sidecar `id` points at,
    /// so `original` here is display-only and never fed back into the
    /// actual restore call. Like the renames above, it never replaces: if
    /// something has taken the old name since, the undo fails with "already
    /// exists" and the item stays in the trash.
    Trash { id: TrashId, original: Location },
    /// A folder made with New Folder. Undoing removes it only while it is
    /// empty; see [`remove_new_folder`].
    New { created: Location },
    /// A file made with New File. It may have been written to since, so
    /// undoing never deletes contents; see [`take_back_new_file`].
    NewFile { created: Location },
}

/// What a successful undo did, where the person has to be told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Undone {
    /// Everything is back as it was; there is nothing to add.
    Reverted,
    /// The file New File made was no longer empty, so it is in the trash.
    /// Carries its name.
    KeptInTrash(OsString),
}

impl UndoEntry {
    /// The entry for a new, empty `kind` at `location`.
    pub fn created(kind: NewKind, location: Location) -> Self {
        match kind {
            NewKind::Folder => UndoEntry::New { created: location },
            NewKind::File => UndoEntry::NewFile { created: location },
        }
    }

    /// Where the items this would act on are now.
    fn held_at(&self) -> Vec<Location> {
        match self {
            UndoEntry::Move(record) => record.held_at().cloned().collect(),
            UndoEntry::Rename { to, .. } => vec![to.clone()],
            UndoEntry::BulkRename { dir, moves } => {
                moves.iter().map(|(current, _)| dir.join(current)).collect()
            }
            UndoEntry::Trash { id, .. } => vec![Location::local(id.files_path())],
            UndoEntry::New { created } | UndoEntry::NewFile { created } => vec![created.clone()],
        }
    }

    /// Every name this involves: where its items are and where they would
    /// go. A Move settles its names one by one instead ([`undo_move`]).
    fn names(&self) -> Vec<Location> {
        let mut names = self.held_at();
        match self {
            UndoEntry::Rename { from, .. } => names.push(from.clone()),
            UndoEntry::BulkRename { dir, moves } => {
                names.extend(moves.iter().map(|(_, original)| dir.join(original)));
            }
            UndoEntry::Trash { original, .. } => names.push(original.clone()),
            UndoEntry::Move(_) | UndoEntry::New { .. } | UndoEntry::NewFile { .. } => {}
        }
        names
    }

    /// `location`, one of [`Self::held_at`], and any other path it is known by.
    fn spellings(&self, location: &Location) -> Vec<Location> {
        let mut found = match self {
            UndoEntry::Move(record) => record.other_names(location),
            _ => Vec::new(),
        };
        found.push(location.clone());
        found
    }

    /// Whether to offer an undo. Not for a Move that an undo can't take back
    /// all of, because something was copied or replaced another item: Ctrl+Z
    /// then puts back what it can and says why the rest stays.
    pub fn can_be_undone(&self) -> bool {
        match self {
            UndoEntry::Move(record) => record.can_be_undone(),
            _ => true,
        }
    }

    /// Short, human-facing wording of what an undo would take back, without
    /// the folder: [`Told`] words it, and the notice adds the folder.
    pub fn label(&self) -> String {
        Told::offered(self).what(&str::to_owned)
    }
}

/// A file or folder name for a reason (`to_string_lossy` only at view time),
/// or the whole location for a path with no last part.
fn display_name(location: &Location) -> String {
    location
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| location.to_string())
}

/// True when a `Backend::rename_noreplace(to, from)` call is a trustworthy way to
/// invert a `from -> to` move/rename: same backend (scheme + authority —
/// `core::fs::ops::same_backend`'s own check, not duplicated as a `pub`
/// item there purely because this module has no other reason to depend on
/// `core::fs::ops`) and that backend claims [`Caps::RENAME_IN_PLACE`]. See
/// the module doc comment's "Remote-ops capability gating" section for the
/// full reasoning.
pub fn can_undo_rename(from: &Location, to: &Location) -> bool {
    if from.scheme != to.scheme || from.authority != to.authority {
        return false;
    }
    crate::modules::resolve(from)
        .map(|backend| backend.caps().contains(Caps::RENAME_IN_PLACE))
        .unwrap_or(false)
}

/// What is known about the item an entry left under a name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Known {
    /// Which item it is, where that could be told.
    id: Option<FileId>,
    /// An undo that involved the name, or a folder it is in, was refused, so
    /// another item may be there now.
    doubted: bool,
    /// The same for something in it, if it is a folder. That says little
    /// about the folder itself, so it counts only where nothing better is
    /// known.
    doubted_inside: bool,
}

/// When an item that is known to be a different one is left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    Always,
    /// Only under a doubted name, or if it is a folder; anywhere else it may
    /// be the same file, saved as a new one (module docs).
    IfDoubted,
}

/// What [`identify`] found out about an entry's items and the folders they
/// are in, by where they are.
pub type Identities = HashMap<Location, FileId>;

/// An entry together with what is known about its items. One made straight
/// from an entry knows only what a Move wrote down; where that is nothing,
/// its undo goes by names alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoStep {
    entry: UndoEntry,
    known: HashMap<Location, Known>,
}

impl From<UndoEntry> for UndoStep {
    fn from(entry: UndoEntry) -> Self {
        let known = match &entry {
            UndoEntry::Move(record) => record
                .identities()
                .map(|(at, id)| {
                    let id = Some(id);
                    (
                        at.clone(),
                        Known {
                            id,
                            ..Known::default()
                        },
                    )
                })
                .collect(),
            _ => HashMap::new(),
        };
        UndoStep { entry, known }
    }
}

impl UndoStep {
    /// The folder and `(current, original)` names of a bulk rename, which
    /// the views of the folder are told of before it is undone.
    pub fn bulk_rename(&self) -> Option<(&Location, &[(OsString, OsString)])> {
        match &self.entry {
            UndoEntry::BulkRename { dir, moves } => Some((dir, moves)),
            _ => None,
        }
    }

    /// What this step would undo.
    pub fn entry(&self) -> &UndoEntry {
        &self.entry
    }

    pub fn label(&self) -> String {
        self.entry.label()
    }

    /// [`UndoEntry::can_be_undone`].
    pub fn can_be_undone(&self) -> bool {
        self.entry.can_be_undone()
    }
}

/// Names one push onto the stack, for an [`identify`] that ends later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepId(u64);

/// Looks up what tells `entry`'s items, and the folders they are in, from any
/// others (module docs). One that can't be looked at, or whose backend can't
/// tell, is left out.
pub async fn identify(entry: UndoEntry) -> Identities {
    let mut found = Identities::new();
    let held = entry.held_at();
    let folders: HashSet<Location> = held.iter().filter_map(Location::parent).collect();
    for location in held.into_iter().chain(folders) {
        if let Some(backend) = crate::modules::resolve(&location)
            && let Ok(Some(id)) = backend.identity(&location).await
        {
            found.insert(location, id);
        }
    }
    found
}

/// The session undo stack itself: `App` owns exactly one (CLAUDE.md:
/// "Shared caches … live on the App, never per-view"), the same
/// one-per-`App` posture `ops::OpIdSource`/`ops::Clipboard` already take.
#[derive(Debug, Default)]
pub struct UndoStack {
    steps: Vec<(StepId, UndoStep)>,
    last_id: u64,
}

impl UndoStack {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, step: impl Into<UndoStep>) -> StepId {
        self.last_id = self.last_id.wrapping_add(1);
        let id = StepId(self.last_id);
        self.steps.push((id, step.into()));
        id
    }

    /// Stores what [`identify`] found for the entry pushed as `id`. Does
    /// nothing if that has been popped, and never clears a doubt that
    /// [`Self::distrust`] raised in the meantime.
    pub fn record(&mut self, id: StepId, identities: Identities) {
        if let Some((_, step)) = self.steps.iter_mut().find(|(other, _)| *other == id) {
            for (location, found) in identities {
                let known = step.known.entry(location).or_insert(Known {
                    id: Some(found),
                    ..Known::default()
                });
                // Another item was there when the Move had just ended.
                known.doubted |= known.id.is_some_and(|id| id != found);
            }
        }
    }

    /// An undo involving `names` was refused, so something unexpected may be
    /// under them, in them if they are folders, or in place of a folder they
    /// are in. Every entry that would
    /// act on an item there, and can't tell that it is its own, is refused
    /// when its turn comes.
    pub fn distrust(&mut self, names: &[Location]) {
        let names: HashSet<_> = names
            .iter()
            .map(|name| (&name.scheme, &name.authority, name.path.as_path()))
            .collect();
        let folders: HashSet<_> = names
            .iter()
            .flat_map(|(scheme, authority, path)| {
                path.ancestors()
                    .skip(1)
                    .map(move |folder| (*scheme, *authority, folder))
            })
            .collect();
        for (_, step) in &mut self.steps {
            for location in step.entry.held_at() {
                // `ancestors` starts with the path itself. It goes by whole
                // names, so `project2` is not in `project`.
                let spellings = step.entry.spellings(&location);
                let doubted = spellings.iter().any(|at| {
                    at.path
                        .ancestors()
                        .any(|path| names.contains(&(&at.scheme, &at.authority, path)))
                });
                let inside = spellings
                    .iter()
                    .any(|at| folders.contains(&(&at.scheme, &at.authority, at.path.as_path())));
                if doubted || inside {
                    let known = step.known.entry(location).or_default();
                    known.doubted |= doubted;
                    known.doubted_inside |= inside;
                }
            }
        }
    }

    /// An undo made folders again. They are new ones to the backend, but the
    /// same to the entries that know them.
    pub fn recognise(&mut self, made_again: &[(FileId, FileId)]) {
        if made_again.is_empty() {
            return;
        }
        // A map, because a large Move has many folders and many items, and
        // this runs on the thread that draws the window.
        let mut now_of = HashMap::with_capacity(made_again.len());
        for (was, now) in made_again {
            now_of.entry(*was).or_insert(*now);
        }
        for (_, step) in &mut self.steps {
            for known in step.known.values_mut() {
                if let Some(now) = known.id.and_then(|was| now_of.get(&was)) {
                    known.id = Some(*now);
                }
            }
        }
    }

    /// Pops the most recent step — `main.rs::App::start_undo`'s first
    /// step. Popped *before* the async [`apply_step`] call even starts
    /// (there is no redo to put it back for, and re-attempting a failed undo
    /// isn't this stage's job — see [`apply`]'s doc comment).
    pub fn pop_step(&mut self) -> Option<UndoStep> {
        self.steps.pop().map(|(_, step)| step)
    }

    /// [`Self::pop_step`] without what is known about the items.
    pub fn pop(&mut self) -> Option<UndoEntry> {
        self.pop_step().map(|step| step.entry)
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// The label the undo toast would show for the current top of the
    /// stack, without consuming it — `main.rs` calls this once right after
    /// a push to seed `App::undo_toast`; it never re-derives a label from
    /// a live stack afterward (the toast holds its own frozen copy so it
    /// keeps reading correctly even after a later push replaces the top).
    pub fn peek_label(&self) -> Option<String> {
        self.steps.last().map(|(_, step)| step.label())
    }
}

/// Performs one [`UndoEntry`]'s inversion. Consuming (`self`, not `&self`)
/// because an entry is popped off the stack before this is ever called —
/// there is nothing left to put back on a failure (no redo, and retrying a
/// failed undo automatically would risk repeating whatever made it fail
/// the first time, e.g. a permission error). This returns the sentence only
/// and logs nothing; the app uses [`apply_step`], which also gives the log
/// its wording.
pub async fn apply(step: impl Into<UndoStep>) -> Result<Undone, String> {
    apply_in(step, None).await
}

/// [`apply`] with the trash directory as a parameter: `None` is the real
/// one, a test passes its own.
pub async fn apply_in(
    step: impl Into<UndoStep>,
    trash_root: Option<&Path>,
) -> Result<Undone, String> {
    apply_step_in(step.into(), trash_root).await.result
}

/// What [`apply_step`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub result: Result<Undone, String>,
    /// With an error: its wording for the log, with full paths. The engine
    /// does not log a failed undo itself; the caller does, once.
    pub log: Option<String>,
    /// A step to push onto the stack again when an undo of a bulk rename
    /// could not finish, covering exactly the items still away from their
    /// original names, so a later Ctrl+Z can retry. `None` for every other
    /// kind of entry.
    pub retry: Option<UndoStep>,
    /// The names of what was not put back and is not in `retry` either; for
    /// [`UndoStack::distrust`].
    pub unsettled: Vec<Location>,
    /// With an error: some items or folders came back all the same.
    pub partly: bool,
    /// Folders that were made again, which one each was and which it is now;
    /// for [`UndoStack::recognise`].
    pub made_again: Vec<(FileId, FileId)>,
    /// The folder of a bulk rename that was undone, whose views have to hear
    /// that it is over.
    pub bulk_rename: Option<Location>,
    /// What the undo moved to the trash, so that the Trash view lists the disk
    /// it is on.
    pub trashed: Option<TrashId>,
    /// `(where it was, where it is now)` of the items known to have been
    /// renamed, also by an undo that failed part way. Moves between folders
    /// are not listed.
    pub renamed: Vec<(Location, Location)>,
    /// Every rename an undone bulk rename made, as names in
    /// [`Self::bulk_rename`], see `bulk_rename::ApplyReport::steps`.
    pub steps: Vec<(OsString, OsString)>,
}

/// [`apply`], but also says what the stack has to be told afterwards.
pub async fn apply_step(step: UndoStep) -> Applied {
    apply_step_in(step, None).await
}

/// [`apply_step`] with the trash directory as a parameter: `None` is the real
/// one.
pub async fn apply_step_in(step: UndoStep, trash_root: Option<&Path>) -> Applied {
    let names = step.entry.names();
    let known = &step.known;
    let mut trashed = None;
    // The `async` blocks give `?` something to return from: one arm, not
    // the whole function.
    let mut renamed = Vec::new();
    let result: Result<Undone, UndoError> = match step.entry {
        UndoEntry::Move(record) => return undo_move(&record, known).await,
        UndoEntry::BulkRename { dir, moves } => {
            let applied = undo_bulk_rename(&dir, &moves, known).await;
            return Applied {
                bulk_rename: Some(dir),
                ..applied
            };
        }
        UndoEntry::Rename { from, to } => {
            let done = rename_back(&to, &from, known).await;
            if done.is_ok() {
                renamed.push((to, from));
            }
            done.map(|()| Undone::Reverted)
        }
        UndoEntry::New { created } => {
            async {
                let backend = resolve(&created)?;
                let backend = backend.as_ref();
                check_same(backend, &created, &created, known, Check::Always).await?;
                remove_new_folder(backend, &created).await?;
                Ok(Undone::Reverted)
            }
            .await
        }
        UndoEntry::NewFile { created } => {
            async {
                let backend = resolve(&created)?;
                let backend = backend.as_ref();
                check_same(backend, &created, &created, known, Check::IfDoubted).await?;
                take_back_new_file(backend, &created, trash_root, &mut trashed).await
            }
            .await
        }
        // No identity check here: `restore_or_reason` has its own, which
        // also knows the item after its disk was mounted again.
        UndoEntry::Trash { id, original } => restore(id)
            .await
            .map(|()| Undone::Reverted)
            .map_err(|why| why.at(original)),
    };
    let unsettled = if result.is_err() { names } else { Vec::new() };
    let (result, log) = match result {
        Ok(undone) => (Ok(undone), None),
        Err(why) => (Err(why.said), Some(why.log)),
    };
    Applied {
        result,
        log,
        retry: None,
        unsettled,
        partly: false,
        made_again: Vec::new(),
        bulk_rename: None,
        trashed,
        renamed,
        steps: Vec::new(),
    }
}

/// Carries out [`MoveRecord::plan`]. An item that can't be put back (a
/// permission change, or something else has the original name) stops the
/// others only if the steps build on each other: going on could put an item
/// into a folder it was never in. The first error is what's reported, with how
/// many were left, followed by what the Move did for good.
async fn undo_move(record: &MoveRecord, known: &HashMap<Location, Known>) -> Applied {
    let plan = record.plan();
    let all_or_none = record.builds_on_itself();
    let mut failed: Option<UndoError> = None;
    // Every failure goes to the log; only the first is said.
    let mut also_failed = Vec::new();
    let mut fail = |why: UndoError, failed: &mut Option<UndoError>| match failed {
        Some(_) => also_failed.push(why.log),
        None => *failed = Some(why),
    };
    let (mut back, mut left) = (0, 0);
    let mut unsettled = Vec::new();
    let mut made = Vec::new();
    // Where the Move put things, to be asked for each folder it made.
    let held: HashSet<&Location> = record.held_at().collect();
    // Folders that could not be made again or put back. Nothing goes to their
    // names: a link may be there now, and lead anywhere.
    let mut missing: HashSet<Location> = HashSet::new();
    for step in plan.steps {
        let (place, names) = match &step {
            UndoMoveStep::MakeFolder(folder) => (Some(&folder.at), vec![folder.at.clone()]),
            UndoMoveStep::PutBack { from, to } => (Some(from), vec![from.clone(), to.clone()]),
            UndoMoveStep::RemoveFolder(folder) => (None, vec![folder.clone()]),
        };
        let is_lost = (all_or_none && failed.is_some())
            || place.is_some_and(|place| is_in_any(place, &missing));
        let done = if is_lost {
            None
        } else {
            Some(undo_move_step(&step, record, &held, known, &mut made).await)
        };
        let is_done = matches!(done, Some(Ok(())));
        if let UndoMoveStep::PutBack { .. } = &step {
            *(if is_done { &mut back } else { &mut left }) += 1;
        }
        if !is_done {
            missing.extend(place.cloned());
            unsettled.extend(names);
        }
        if let Some(Err(err)) = done {
            fail(err, &mut failed);
        }
    }
    if all_or_none && failed.is_some() {
        remove_what_stayed_empty(&mut made).await;
    }
    // Inner folders first: finishing one would change the time of the folder
    // around it, if that were finished already.
    for (folder, _) in made.iter().rev() {
        if let Err(err) = finish_folder(folder).await {
            fail(err, &mut failed);
        }
    }
    let went_partly = back > 0 || !made.is_empty();
    let made_again = made
        .into_iter()
        .filter_map(|(folder, now)| Some((folder.id?, now?)))
        .collect();
    let failed = failed.map(|mut first| {
        // Appended to the one string: a new one for each would copy all the
        // earlier lines again.
        for log in also_failed {
            first.log.push_str("; ");
            first.log.push_str(&log);
        }
        match left {
            0 | 1 => first,
            _ => first.then(tr!("undo-move-left", count = left).into()),
        }
    });

    // What the Move did for good. Older entries can be about the same names.
    let replaced = (!plan.replaced.is_empty()).then(|| {
        let said = tr!(
            "undo-move-replaced",
            count = plan.replaced.len(),
            name = first_name(plan.replaced.iter().map(|(_, to)| to))
        );
        // One whole path, for the name that is said; all could be 100k.
        let first = plan.replaced.first().map(|(_, to)| to);
        first.into_iter().fold(UndoError::from(said), UndoError::at)
    });
    let copied = (!plan.copied.is_empty()).then(|| {
        let said = tr!(
            "undo-move-copied",
            count = plan.copied.len(),
            // What was picked, because a folder that went through a link is in
            // one with another name.
            name = first_name(plan.copied.iter().map(|(from, _)| from))
        );
        let first = plan.copied.first().map(|(from, _)| from);
        first.into_iter().fold(UndoError::from(said), UndoError::at)
    });
    let nothing = (plan.tangled || plan.unsure).then(|| {
        unsettled.extend(
            record
                .moved()
                .flat_map(|(from, to)| [from.clone(), to.clone()]),
        );
        let said = if plan.unsure {
            tr!("undo-move-unsure")
        } else {
            tr!("undo-move-tangled")
        };
        let first = record.moved().next().map(|(_, to)| to);
        first.into_iter().fold(UndoError::from(said), UndoError::at)
    });
    for (from, to) in plan.replaced.into_iter().chain(plan.copied) {
        unsettled.extend([from, to]);
    }
    let others: Vec<_> = unsettled
        .iter()
        .flat_map(|name| record.other_names(name))
        .collect();
    unsettled.extend(others);
    let problem = [failed, replaced, copied, nothing]
        .into_iter()
        .flatten()
        .reduce(UndoError::then);
    let (result, log) = match problem {
        None => (Ok(Undone::Reverted), None),
        Some(why) => (Err(why.said), Some(why.log)),
    };
    Applied {
        partly: result.is_err() && went_partly,
        made_again,
        result,
        log,
        retry: None,
        unsettled,
        bulk_rename: None,
        trashed: None,
        renamed: Vec::new(),
        steps: Vec::new(),
    }
}

/// Whether `at` is inside one of `folders`.
fn is_in_any(at: &Location, folders: &HashSet<Location>) -> bool {
    let mut above = at.parent();
    while let Some(folder) = above {
        if folders.contains(&folder) {
            return true;
        }
        above = folder.parent();
    }
    false
}

/// One step of [`undo_move`]. A folder that it makes goes into `made`, with
/// what tells that one from others.
async fn undo_move_step(
    step: &UndoMoveStep,
    record: &MoveRecord,
    held: &HashSet<&Location>,
    known: &HashMap<Location, Known>,
    made: &mut Vec<(RemovedFolder, Option<FileId>)>,
) -> Result<(), UndoError> {
    match step {
        UndoMoveStep::MakeFolder(folder) => {
            check_leads_there(record, &folder.at).await?;
            if make_folder_again(folder).await? {
                let id = resolve(&folder.at)?.identity(&folder.at).await;
                made.push((folder.clone(), id.ok().flatten()));
            }
            Ok(())
        }
        UndoMoveStep::PutBack { from, to } => {
            check_leads_there(record, from).await?;
            rename_back(to, from, known).await
        }
        UndoMoveStep::RemoveFolder(folder) => {
            let opened = open_made_parent(held, folder, known).await;
            let removed = remove_made_folder(folder, known).await;
            if removed.is_err()
                && let Some((parent, mode)) = opened
            {
                shut_again(&parent, mode).await;
            }
            removed
        }
    }
}

/// Lets the owner take the folder `folder` out of the folder around it, if
/// the Move made that one too and gave it a mode without write permission, and
/// it is still the one the Move made. Returns it with that mode, to be given
/// back if the removal fails.
async fn open_made_parent(
    held: &HashSet<&Location>,
    folder: &Location,
    known: &HashMap<Location, Known>,
) -> Option<(Location, u32)> {
    let parent = folder.parent()?;
    if !held.contains(&parent) {
        return None;
    }
    let backend = resolve(&parent).ok()?;
    check_same(backend.as_ref(), &parent, &parent, known, Check::Always)
        .await
        .ok()?;
    let mode = backend.metadata(&parent).await.ok()?.mode?;
    if mode & 0o200 != 0 {
        return None;
    }
    if let Err(Unset { err, .. }) = set_mode(backend.as_ref(), &parent, mode | 0o700).await {
        // The removal fails next, and says so.
        eprintln!("skidbladnir: couldn't open {parent} for the undo: {err}");
    }
    Some((parent, mode))
}

/// Gives a folder that [`open_made_parent`] opened its mode again.
async fn shut_again(folder: &Location, mode: u32) {
    let Ok(backend) = resolve(folder) else {
        return;
    };
    if let Err(Unset { err, .. }) = set_mode(backend.as_ref(), folder, mode).await {
        eprintln!("skidbladnir: couldn't give {folder} its mode again: {err}");
    }
}

/// Refuses to put anything at `place` if a link has taken the place of a
/// folder above it since the Move. Such a link can lead anywhere.
async fn check_leads_there(record: &MoveRecord, place: &Location) -> Result<(), UndoError> {
    let Some(folder) = place.parent().filter(|_| record.is_real()) else {
        return Ok(());
    };
    match resolve(place)?.real_path(&folder).await {
        Ok(real) if real != folder => Err(about(&folder, |name| {
            tr!("undo-folder-elsewhere", name = name)
        })),
        // One that is gone fails with a reason of its own.
        Ok(_) | Err(VfsError::NotFound { .. } | VfsError::Unsupported { .. }) => Ok(()),
        Err(err) => Err(naming_only_the_file(err).at(&folder)),
    }
}

/// Takes away the folders of `made` that nothing came back to, after an undo
/// that stopped. `remove` takes only an empty folder.
async fn remove_what_stayed_empty(made: &mut Vec<(RemovedFolder, Option<FileId>)>) {
    let mut kept = Vec::new();
    for (folder, id) in made.drain(..).rev() {
        let is_gone = match resolve(&folder.at) {
            Ok(backend) => backend.remove(&folder.at).await.is_ok(),
            Err(_) => false,
        };
        if !is_gone {
            kept.push((folder, id));
        }
    }
    kept.reverse();
    *made = kept;
}

/// The name of the first of `items`.
fn first_name<'a>(mut items: impl Iterator<Item = &'a Location>) -> String {
    items
        .next()
        .map(|item| name_in_a_reason(&display_name(item)))
        .unwrap_or_default()
}

/// Makes a folder again that a Move removed because nothing was left in it.
/// `Ok(false)` if there is a folder there again already, which is then left
/// as it is.
///
/// It is made closed to others and gets its permissions before anything is put
/// into it, so a private folder is never open to others with something in it.
/// Until [`finish_folder`] its owner can always write to it. One whose mode
/// wasn't known stays closed.
async fn make_folder_again(folder: &RemovedFolder) -> Result<bool, UndoError> {
    let backend = resolve(&folder.at)?;
    match backend.metadata(&folder.at).await {
        Ok(entry) if entry.kind == EntryKind::Directory => return Ok(false),
        Ok(_) => {
            let location = folder.at.to_string();
            return Err(naming_only_the_file(VfsError::AlreadyExists { location }));
        }
        Err(VfsError::NotFound { .. }) => {}
        Err(err) => return Err(naming_only_the_file(err).at(&folder.at)),
    }
    let words = |err| naming_only_the_file(err).at(&folder.at);
    backend.mkdir_private(&folder.at).await.map_err(words)?;
    if let Some(mode) = folder.mode
        && let Err(Unset { err, .. }) = set_mode(backend.as_ref(), &folder.at, mode | 0o700).await
    {
        let mut why = words(err);
        // Still empty, and `remove` takes only an empty folder.
        if let Err(left) = backend.remove(&folder.at).await {
            why.log = format!("{}; {left}", why.log);
        }
        return Err(why);
    }
    Ok(true)
}

/// Gives a folder made by [`make_folder_again`] the rest of what it had, now
/// that it is filled: the time, which filling it changed, and permissions
/// that keep even its owner from writing.
///
/// A time that can't be set is no failure of the undo, and is only written to
/// the log, here.
async fn finish_folder(folder: &RemovedFolder) -> Result<(), UndoError> {
    let backend = resolve(&folder.at)?;
    if folder.modified.is_some()
        && let Err(err) = backend.set_times(&folder.at, None, folder.modified).await
    {
        // Everything is back where it was; the time alone is not worth a
        // notice.
        eprintln!(
            "skidbladnir: couldn't set the time of {} again: {err}",
            folder.at
        );
    }
    match folder.mode {
        Some(mode) if mode & 0o700 != 0o700 => {
            let done = set_mode(backend.as_ref(), &folder.at, mode).await;
            done.map_err(|unset| naming_only_the_file(unset.err).at(&folder.at))
        }
        _ => Ok(()),
    }
}

/// Removes a folder that a Move made at the destination, if it is still that
/// one and empty. One that is gone already is fine.
async fn remove_made_folder(
    folder: &Location,
    known: &HashMap<Location, Known>,
) -> Result<(), UndoError> {
    let backend = resolve(folder)?;
    let backend = backend.as_ref();
    if let Err(VfsError::NotFound { .. }) = backend.metadata(folder).await {
        return Ok(());
    }
    check_same(backend, folder, folder, known, Check::Always).await?;
    remove_new_folder(backend, folder).await
}

/// `core::fs::trash::restore_or_reason` is blocking `std::fs` I/O (see that module's
/// doc comment on why it's allowed to be), so it runs on a blocking-pool
/// thread rather than the async task calling this, the same `spawn_blocking`
/// + `JoinError`-mapping shape `ui::trashview`'s `run_blocking` helper uses.
async fn restore(id: TrashId) -> Result<(), UndoError> {
    match tokio::task::spawn_blocking(move || trash::restore_or_reason(&id)).await {
        Ok(Ok(_path)) => Ok(()),
        Ok(Err(why)) => Err(why),
        Err(join_err) => Err(tr!("undo-delete-internal", detail = join_err.to_string()).into()),
    }
}

/// Whether there is certainly no folder at `location`: nothing, a file, or a
/// link that doesn't lead to one. Not if it only can't be read now.
async fn is_no_folder(backend: &dyn Backend, location: &Location) -> bool {
    match backend.metadata(location).await {
        Ok(entry) if entry.is_symlink => backend
            .read_link(location)
            .await
            .is_ok_and(|link| link.leads_to != Some(EntryKind::Directory)),
        Ok(entry) => entry.kind != EntryKind::Directory,
        Err(err) => matches!(
            err,
            VfsError::NotFound { .. } | VfsError::NotADirectory { .. }
        ),
    }
}

/// Inverts a [`UndoEntry::BulkRename`] through `bulk_rename::undo` (planner,
/// checked renames, stop-at-stuck rollback), turning what it left behind
/// into the result and an optional retry step.
async fn undo_bulk_rename(
    dir: &Location,
    moves: &[(OsString, OsString)],
    known: &HashMap<Location, Known>,
) -> Applied {
    let names_of = |pairs: &[(OsString, OsString)]| {
        pairs
            .iter()
            .flat_map(|(current, original)| [dir.join(current), dir.join(original)])
            .collect()
    };
    let Some(backend) = crate::modules::resolve(dir) else {
        let none = UndoError::from(tr!("error-no-backend", scheme = dir.scheme.as_str())).at(dir);
        return Applied {
            result: Err(none.said),
            log: Some(none.log),
            retry: None,
            unsettled: names_of(moves),
            partly: false,
            made_again: Vec::new(),
            bulk_rename: None,
            trashed: None,
            renamed: Vec::new(),
            steps: Vec::new(),
        };
    };
    // Without the folder there is nothing to undo, now or later. Keeping the
    // step would block every older one.
    if is_no_folder(backend.as_ref(), dir).await {
        let gone = about(dir, |name| tr!("undo-folder-gone", name = name));
        return Applied {
            result: Err(gone.said),
            log: Some(gone.log),
            retry: None,
            unsettled: names_of(moves),
            partly: false,
            made_again: Vec::new(),
            bulk_rename: None,
            trashed: None,
            renamed: Vec::new(),
            steps: Vec::new(),
        };
    }
    // The step for `left`, `(name now, original name)`, keeping what is
    // known about each item. Looking again instead could take whatever has
    // the name now for the item that was renamed.
    let retry_of = |left: Vec<(OsString, OsString)>| {
        let was_at: HashMap<&OsString, &OsString> = moves
            .iter()
            .map(|(current, original)| (original, current))
            .collect();
        let known = left
            .iter()
            .filter_map(|(now, original)| {
                let known = known.get(&dir.join(was_at.get(original)?))?;
                Some((dir.join(now), *known))
            })
            .chain(known.get(dir).map(|folder| (dir.clone(), *folder)))
            .collect();
        UndoStep {
            entry: UndoEntry::BulkRename {
                dir: dir.clone(),
                moves: left,
            },
            known,
        }
    };

    let mut replaced = HashSet::new();
    for (current, _) in moves {
        match look(
            backend.as_ref(),
            &dir.join(current),
            known,
            Check::IfDoubted,
        )
        .await
        {
            // One that is gone is the planner's to report.
            Ok(Found::Same) | Err(VfsError::NotFound { .. }) => {}
            Ok(Found::Another | Found::Unsure) => {
                replaced.insert(current.clone());
            }
            Err(err) => {
                let why = naming_only_the_file(err).at(dir.join(current));
                return Applied {
                    result: Err(why.said),
                    log: Some(why.log),
                    retry: Some(retry_of(moves.to_vec())),
                    unsettled: Vec::new(),
                    partly: false,
                    made_again: Vec::new(),
                    bulk_rename: None,
                    trashed: None,
                    renamed: Vec::new(),
                    steps: Vec::new(),
                };
            }
        }
    }

    let outcome = bulk_rename::undo(backend.as_ref(), dir, moves, &replaced).await;
    let renamed = outcome
        .renamed
        .iter()
        .map(|(before, now)| (dir.join(before), dir.join(now)))
        .collect();
    let retry = (!outcome.remaining.is_empty()).then(|| retry_of(outcome.remaining));
    let (result, log) = match outcome.error {
        None => (Ok(Undone::Reverted), None),
        Some(why) => (Err(why.said), Some(why.log)),
    };
    Applied {
        result,
        log,
        retry,
        unsettled: names_of(&outcome.skipped),
        partly: false,
        made_again: Vec::new(),
        bulk_rename: None,
        trashed: None,
        renamed,
        steps: outcome.steps,
    }
}

/// What is under a name an entry is about to act on.
enum Found {
    /// The entry's own item, as far as can be told.
    Same,
    Another,
    Unsure,
}

/// Compares what is at `location` now with what is `known` about the item
/// the entry left there.
async fn look(
    backend: &dyn Backend,
    location: &Location,
    known: &HashMap<Location, Known>,
    check: Check,
) -> Result<Found, VfsError> {
    let item = known.get(location).copied().unwrap_or_default();
    let Some(id) = item.id else {
        let doubted = item.doubted || item.doubted_inside;
        return Ok(if doubted { Found::Unsure } else { Found::Same });
    };
    let now = backend.identity(location).await?;
    if now == Some(id) {
        return Ok(Found::Same);
    }
    // Another item, but it can be the same file, saved as a new one. That one
    // is on the same device; on another, the disk was mounted again or it is
    // another disk.
    let may_be_saved = !item.doubted
        && check == Check::IfDoubted
        && !id.is_folder
        && !id.is_link
        && now.is_none_or(|now| now.device == id.device && !now.is_folder && !now.is_link);
    if may_be_saved && is_same_folder(backend, location, known).await? {
        return Ok(Found::Same);
    }
    Ok(Found::Another)
}

/// Whether the folder `location` is in is still the one it was in, as far as
/// is `known`.
async fn is_same_folder(
    backend: &dyn Backend,
    location: &Location,
    known: &HashMap<Location, Known>,
) -> Result<bool, VfsError> {
    let Some(folder) = location.parent() else {
        return Ok(true);
    };
    match known.get(&folder).and_then(|folder| folder.id) {
        Some(id) => Ok(backend.identity(&folder).await? == Some(id)),
        None => Ok(true),
    }
}

/// Refuses the undo, in words, unless [`look`] finds the entry's own item at
/// `location`. `called` is the name the person knows it by.
async fn check_same(
    backend: &dyn Backend,
    location: &Location,
    called: &Location,
    known: &HashMap<Location, Known>,
    check: Check,
) -> Result<(), UndoError> {
    match look(backend, location, known, check).await {
        Ok(Found::Same) => Ok(()),
        Ok(Found::Another) => Err(about(called, |name| tr!("undo-item-replaced", name = name))),
        Ok(Found::Unsure) => Err(about(called, |name| tr!("undo-item-unsure", name = name))),
        Err(err) => Err(naming_only_the_file(err).at(location)),
    }
}

/// Puts `from` back at `to`, worded as a plain `String` error. Resolves a
/// fresh backend per call (backends are cheap to construct —
/// `modules::resolve`'s own doc comment) rather than threading one through
/// from the push site.
///
/// Never replaces: if something has taken the old name since, the undo
/// fails with "already exists" and both files stay where they are. Equal
/// locations (a Move pasted back into its own folder) are already done.
/// Something else under `from` stays where it is too, if that name is in
/// doubt ([`check_same`]).
async fn rename_back(
    from: &Location,
    to: &Location,
    known: &HashMap<Location, Known>,
) -> Result<(), UndoError> {
    if from == to {
        return Ok(());
    }
    let Some(backend) = crate::modules::resolve(from) else {
        let none = UndoError::from(tr!("error-no-backend", scheme = from.scheme.as_str()));
        return Err(none.at(from));
    };
    check_same(backend.as_ref(), from, from, known, Check::IfDoubted).await?;
    backend
        .rename_noreplace(from, to)
        .await
        .map_err(|err| naming_only_the_file(err).at(from))
}

fn resolve(location: &Location) -> Result<Box<dyn Backend>, UndoError> {
    crate::modules::resolve(location).ok_or_else(|| {
        let none = tr!("error-no-backend", scheme = location.scheme.as_str());
        UndoError::from(none).at(location)
    })
}

/// The sentence that `said` builds around the name of `location`; the log's
/// wording also has its whole path.
fn about(location: &Location, said: impl FnOnce(String) -> String) -> UndoError {
    UndoError::from(said(name_in_a_reason(&display_name(location)))).at(location)
}

/// Undoes New File: takes the file at `created` away without ever deleting
/// something written into it.
///
/// Where there is a trash the file always goes there, even when it looks
/// empty. Looking first and deleting an empty one would leave a gap: another
/// program can write between the two, or later through a handle it already
/// has open. Moving the file loses nothing whenever that happens. The cost
/// is an empty file in the trash. A trash that fails is reported and the
/// file stays; nothing falls back to deleting.
///
/// Without a trash an empty file is removed and any other is left alone.
/// **That is not atomic**: something written between the last look and the
/// remove (two round trips on SFTP, which has no "remove if empty") is lost.
///
/// If the name now holds something other than a regular file (a symlink
/// isn't followed), or can't be looked at, nothing is touched. Another
/// regular file is treated the same careful way as the one New File made: it
/// may be that file, saved as a new one. After a refused undo the caller has
/// turned it away already ([`check_same`]).
async fn take_back_new_file(
    backend: &dyn Backend,
    created: &Location,
    trash_root: Option<&Path>,
    trashed: &mut Option<TrashId>,
) -> Result<Undone, UndoError> {
    let words = |err| naming_only_the_file(err).at(created);
    let entry = backend.metadata(created).await.map_err(words)?;
    if entry.kind != EntryKind::File {
        return Err(about(created, |name| tr!("undo-new-replaced", name = name)));
    }

    if created.is_local() && backend.caps().contains(Caps::TRASH) {
        let id = move_to_trash(created, trash_root).await.map_err(|err| {
            let why = naming_only_the_file(err);
            let mut all = about(created, |name| {
                tr!("undo-new-file-not-trashed", name = name, reason = why.said)
            });
            all.log = format!("{}: {}", all.log, why.log);
            all
        })?;
        // Only the wording depends on this look, so it can't lose anything.
        let in_trash = Location::local(id.files_path());
        *trashed = Some(id);
        return Ok(match backend.metadata(&in_trash).await {
            Ok(entry) if entry.size == 0 => Undone::Reverted,
            _ => Undone::KeptInTrash(created.path.file_name().unwrap_or_default().to_owned()),
        });
    }

    if !reads_as_empty(backend, created).await.map_err(words)? {
        return Err(about(created, |name| {
            tr!("undo-new-file-changed", name = name)
        }));
    }
    backend.remove(created).await.map_err(words)?;
    Ok(Undone::Reverted)
}

/// Whether reading `location` finds no contents. The size isn't enough: a
/// server may leave it out, and that arrives here as 0.
pub(super) async fn reads_as_empty(
    backend: &dyn Backend,
    location: &Location,
) -> Result<bool, VfsError> {
    match backend.read(location).await?.next().await {
        None => Ok(true),
        Some(Ok(_)) => Ok(false),
        Some(Err(err)) => Err(err),
    }
}

/// `core::fs::trash` on tokio's blocking pool, because it is plain blocking
/// filesystem work. The closure must own its data (`'static`), hence the
/// clones.
async fn move_to_trash(
    location: &Location,
    trash_root: Option<&Path>,
) -> Result<TrashId, VfsError> {
    let (path, root) = (location.path.clone(), trash_root.map(Path::to_path_buf));
    tokio::task::spawn_blocking(move || match root {
        Some(root) => trash::trash_into(&path, &root),
        None => trash::trash(&path),
    })
    .await
    .unwrap_or_else(|join_err| {
        Err(VfsError::Other {
            message: tr!("error-trash-internal", detail = join_err.to_string()),
        })
    })
}

/// Undoes New Folder. `Backend::remove` refuses a folder with anything in
/// it, in one step, so nothing has to be checked beforehand; but its reason
/// is the system's raw text (and just "Failure" on SFTP), so a refusal
/// without a clear reason of its own is explained by looking inside.
async fn remove_new_folder(backend: &dyn Backend, created: &Location) -> Result<(), UndoError> {
    let entry = backend
        .metadata(created)
        .await
        .map_err(|err| naming_only_the_file(err).at(created))?;
    // `remove` would delete a file or a symlink that took the name.
    if entry.kind != EntryKind::Directory {
        return Err(about(created, |name| tr!("undo-new-replaced", name = name)));
    }
    let Err(err) = backend.remove(created).await else {
        return Ok(());
    };
    // "Already exists" is how some filesystems say "not empty".
    let unclear = matches!(err, VfsError::Other { .. } | VfsError::AlreadyExists { .. });
    if unclear
        && backend
            .list(created)
            .await
            .is_ok_and(|items| !items.is_empty())
    {
        return Err(about(created, |name| {
            tr!("undo-new-folder-not-empty", name = name)
        }));
    }
    Err(naming_only_the_file(err).at(created))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fs::entry::FileEntry;
    use crate::core::vfs::{DirEvent, ReadStream, WriteSink};
    use crate::modules::local::LocalBackend;
    use crate::test_dir::TestDir;
    use futures::stream::BoxStream;
    use std::path::PathBuf;
    use std::time::SystemTime;

    // ── tiny temp-dir helpers, matching every other `core::fs::` test
    // module's own copies (see e.g. `core::fs::ops`'s tests for why each
    // file keeps its own rather than sharing one) ───────────────────────

    fn tempdir() -> TestDir {
        TestDir::new("undo")
    }
    // ── UndoStack: pure logic, no I/O ───────────────────────────────────

    #[test]
    fn stack_starts_empty() {
        let stack = UndoStack::new();
        assert!(stack.is_empty());
        assert_eq!(stack.peek_label(), None);
    }

    #[test]
    fn push_then_pop_round_trips_the_same_entry() {
        let mut stack = UndoStack::new();
        let entry = UndoEntry::New {
            created: Location::local("/tmp/New Folder"),
        };
        stack.push(entry.clone());
        assert!(!stack.is_empty());
        assert_eq!(stack.pop(), Some(entry));
        assert!(stack.is_empty());
    }

    #[test]
    fn pop_on_an_empty_stack_is_none() {
        let mut stack = UndoStack::new();
        assert_eq!(stack.pop(), None);
    }

    #[test]
    fn peek_label_reflects_the_most_recently_pushed_entry() {
        let mut stack = UndoStack::new();
        stack.push(UndoEntry::New {
            created: Location::local("/tmp/a"),
        });
        stack.push(UndoEntry::New {
            created: Location::local("/tmp/b"),
        });
        assert_eq!(stack.peek_label(), Some("Created “b”".to_owned()));
    }

    // ── UndoEntry::label ─────────────────────────────────────────────────

    #[test]
    fn move_label_names_a_lone_item_but_counts_a_multi_move() {
        let one = UndoEntry::Move(MoveRecord::of_renames([(
            Location::local("/a/x.txt"),
            Location::local("/b/x.txt"),
        )]));
        assert_eq!(one.label(), "Moved “x.txt”");

        let many = UndoEntry::Move(MoveRecord::of_renames([
            (Location::local("/a/x.txt"), Location::local("/b/x.txt")),
            (Location::local("/a/y.txt"), Location::local("/b/y.txt")),
        ]));
        assert_eq!(many.label(), "Moved 2 items");
    }

    #[test]
    fn rename_trash_new_labels_name_the_original() {
        let rename = UndoEntry::Rename {
            from: Location::local("/a/old.txt"),
            to: Location::local("/a/new.txt"),
        };
        assert_eq!(rename.label(), "Renamed “old.txt”");

        let created = UndoEntry::New {
            created: Location::local("/a/New Folder"),
        };
        assert_eq!(created.label(), "Created “New Folder”");
    }

    // ── can_undo_rename ──────────────────────────────────────────────────

    #[test]
    fn can_undo_rename_is_true_for_two_local_locations() {
        assert!(can_undo_rename(
            &Location::local("/a/old.txt"),
            &Location::local("/a/new.txt")
        ));
    }

    #[test]
    fn can_undo_rename_is_false_across_schemes() {
        let local = Location::local("/a/x.txt");
        let remote = Location {
            scheme: "sftp".to_owned(),
            authority: Some("host".to_owned()),
            path: PathBuf::from("/a/x.txt"),
        };
        assert!(!can_undo_rename(&local, &remote));
    }

    #[test]
    fn can_undo_rename_is_false_for_an_unregistered_scheme() {
        let a = Location {
            scheme: "gopher".to_owned(),
            authority: None,
            path: PathBuf::from("/a"),
        };
        let b = Location {
            scheme: "gopher".to_owned(),
            authority: None,
            path: PathBuf::from("/b"),
        };
        assert!(!can_undo_rename(&a, &b));
    }

    // ── apply: real temp-dir I/O round trips, one per invertible kind ───

    #[tokio::test]
    async fn apply_rename_moves_the_entry_back_to_its_original_name() {
        let dir = tempdir();
        let original = dir.join("old.txt");
        let renamed = dir.join("new.txt");
        std::fs::write(&renamed, b"hello").unwrap();

        let entry = UndoEntry::Rename {
            from: Location::local(&original),
            to: Location::local(&renamed),
        };
        apply(entry).await.unwrap();

        assert!(original.exists(), "back at its original name");
        assert!(!renamed.exists());
        assert_eq!(std::fs::read(&original).unwrap(), b"hello");
    }

    #[tokio::test]
    async fn apply_move_reverses_every_pair_even_if_paired_with_others() {
        let src_root = tempdir();
        let dst_root = tempdir();
        std::fs::write(src_root.join("a.txt"), b"aaa").unwrap();
        std::fs::write(src_root.join("b.txt"), b"bbb").unwrap();
        // Simulate the paste having already happened: `a`/`b` now live
        // under `dst_root`.
        std::fs::rename(src_root.join("a.txt"), dst_root.join("a.txt")).unwrap();
        std::fs::rename(src_root.join("b.txt"), dst_root.join("b.txt")).unwrap();

        let entry = UndoEntry::Move(MoveRecord::of_renames([
            (
                Location::local(src_root.join("a.txt")),
                Location::local(dst_root.join("a.txt")),
            ),
            (
                Location::local(src_root.join("b.txt")),
                Location::local(dst_root.join("b.txt")),
            ),
        ]));
        apply(entry).await.unwrap();

        assert_eq!(std::fs::read(src_root.join("a.txt")).unwrap(), b"aaa");
        assert_eq!(std::fs::read(src_root.join("b.txt")).unwrap(), b"bbb");
        assert!(!dst_root.join("a.txt").exists());
        assert!(!dst_root.join("b.txt").exists());
    }

    #[tokio::test]
    async fn apply_new_removes_the_freshly_created_entry() {
        let dir = tempdir();
        let created = dir.join("New Folder");
        std::fs::create_dir(&created).unwrap();

        let entry = UndoEntry::New {
            created: Location::local(&created),
        };
        apply(entry).await.unwrap();

        assert!(!created.exists());
    }

    #[tokio::test]
    async fn apply_trash_restores_via_the_real_trash_id() {
        let source_dir = tempdir();
        let trash_parent = tempdir();
        let home_trash = trash_parent.join("Trash");
        let path = source_dir.join("doc.txt");
        std::fs::write(&path, b"contents").unwrap();

        // `trash::trash_into` is the same env-free testable core
        // `core::fs::trash`'s own tests exercise directly — reusing it
        // here avoids either touching the real `$HOME` trash (what the
        // public `trash()` wrapper would do) or duplicating trash-target
        // setup, and CLAUDE.md bans `std::env::set_var` in tests, which is
        // the only other way to redirect `trash()` itself.
        let id = crate::core::fs::trash::trash_into(&path, &home_trash).unwrap();
        assert!(!path.exists(), "moved into the trash by trash_into");

        let entry = UndoEntry::Trash {
            id,
            original: Location::local(&path),
        };
        apply(entry).await.unwrap();

        assert!(path.exists(), "restored to its original location");
        assert_eq!(std::fs::read(&path).unwrap(), b"contents");
    }

    #[tokio::test]
    async fn an_old_undo_of_a_delete_never_restores_a_newer_item() {
        let dir = tempdir();
        let path = dir.join("name");
        let throw_away = |contents: &str| {
            std::fs::write(&path, contents).unwrap();
            UndoEntry::Trash {
                id: trash::trash_into(&path, &dir.join("Trash")).unwrap(),
                original: Location::local(&path),
            }
        };
        let old = throw_away("old");
        let listed = trash::list_from(&dir.join("Trash")).unwrap();
        // Keeps the old inode from being used again at once.
        std::fs::hard_link(listed[0].id.files_path(), dir.join("other link")).unwrap();
        trash::empty(None, listed);
        let new = throw_away("newer");

        // Which of the two is said depends on whether the clock moved on to
        // the next second in between.
        let refused = apply(old).await.expect_err("the old item is gone");
        assert!(
            refused.contains("another item") || refused.contains("could not be confirmed"),
            "{refused}"
        );
        assert!(!path.exists());
        assert_eq!(apply(new).await, Ok(Undone::Reverted));
        assert_eq!(std::fs::read(&path).unwrap(), b"newer");
    }

    #[tokio::test]
    async fn a_delete_is_undone_after_its_disk_was_unplugged_and_plugged_in_again() {
        let dir = tempdir();
        let path = dir.join("name");
        std::fs::write(&path, b"contents").unwrap();
        let id = trash::trash_into(&path, &dir.join("Trash")).unwrap();
        let held = id.files_path().to_path_buf();
        let original = Location::local(&path);
        let mut stack = UndoStack::new();
        stack.push(identified(UndoEntry::Trash { id, original }).await);

        // FAT and exFAT hand out new inode numbers when a disk is mounted
        // again. A copy with the same time, put in the item's place, is that.
        let modified = std::fs::metadata(&held).unwrap().modified().unwrap();
        let copy = dir.join("copy");
        std::fs::write(&copy, b"contents").unwrap();
        let file = std::fs::File::open(&copy).unwrap();
        file.set_modified(modified).unwrap();
        std::fs::rename(&copy, &held).unwrap();

        let undone = undo_top(&mut stack, &dir.join("Trash")).await;
        assert_eq!(undone, Ok(Undone::Reverted));
        assert_eq!(std::fs::read(&path).unwrap(), b"contents");
    }

    #[tokio::test]
    async fn apply_rename_reports_an_error_without_panicking_when_the_source_is_gone() {
        let dir = tempdir();
        // `to` doesn't exist — the rename-back has nothing to move.
        let entry = UndoEntry::Rename {
            from: Location::local(dir.join("old.txt")),
            to: Location::local(dir.join("never-existed.txt")),
        };
        let result = apply(entry).await;
        assert!(result.is_err());
    }

    // ── an undo never replaces what took the old name since (#122) ─────

    #[tokio::test]
    async fn undoing_a_rename_or_move_keeps_a_file_that_took_the_old_name() {
        let dir = tempdir();
        let (old, new) = (dir.join("old.txt"), dir.join("new.txt"));
        let (from, to) = (Location::local(&old), Location::local(&new));
        for entry in [
            UndoEntry::Rename {
                from: from.clone(),
                to: to.clone(),
            },
            UndoEntry::Move(MoveRecord::of_renames([(from, to)])),
        ] {
            std::fs::write(&new, b"the renamed file").unwrap();
            std::fs::write(&old, b"a newer file").unwrap();
            let result = apply(entry).await;
            assert_eq!(std::fs::read(&old).unwrap(), b"a newer file");
            assert_eq!(std::fs::read(&new).unwrap(), b"the renamed file");
            let error = result.expect_err("the problem is reported");
            assert!(error.contains("already exists"), "{error}");
        }
    }

    #[tokio::test]
    async fn undoing_a_move_into_the_same_folder_is_already_done() {
        let dir = tempdir();
        let file = dir.join("f.txt");
        std::fs::write(&file, b"contents").unwrap();
        let here = Location::local(&file);
        let entry = UndoEntry::Move(MoveRecord::of_renames([(here.clone(), here)]));
        assert_eq!(apply(entry).await, Ok(Undone::Reverted));
        assert_eq!(std::fs::read(&file).unwrap(), b"contents");
    }

    #[tokio::test]
    async fn undoing_a_delete_keeps_whatever_took_the_old_name() {
        use std::os::unix::fs::symlink;
        // (what was deleted, what took its name since)
        type Make = fn(&std::path::Path);
        let cases: [(&str, Make, Make); 4] = [
            (
                "file",
                |p| std::fs::write(p, "old").unwrap(),
                |p| std::fs::write(p, "new").unwrap(),
            ),
            (
                "folder",
                |p| std::fs::create_dir_all(p.join("old")).unwrap(),
                |p| std::fs::create_dir(p).unwrap(),
            ),
            (
                "symlink",
                |p| symlink("/", p).unwrap(),
                |p| std::fs::write(p, "new").unwrap(),
            ),
            (
                "dangling symlink",
                |p| symlink("old", p).unwrap(),
                |p| symlink("new", p).unwrap(),
            ),
        ];
        // The inode number: the same entry is still there, not a lookalike.
        let entry_at = |path: &std::path::Path| {
            use std::os::unix::fs::MetadataExt;
            std::fs::symlink_metadata(path).map(|meta| meta.ino()).ok()
        };
        for (what, make_old, make_new) in cases {
            let dir = tempdir();
            let path = dir.join("name");
            make_old(&path);
            let id = crate::core::fs::trash::trash_into(&path, &dir.join("Trash")).unwrap();
            let in_trash = id.files_path().to_path_buf();
            make_new(&path);
            let (old, new) = (entry_at(&in_trash), entry_at(&path));

            let result = apply(UndoEntry::Trash {
                id: id.clone(),
                original: Location::local(&path),
            })
            .await;
            assert_eq!(entry_at(&path), new, "{what}");
            assert_eq!(entry_at(&in_trash), old, "{what}");
            let taken = "the item is still in the trash, because another “name” \
                         is in its old folder now"
                .to_owned();
            assert_eq!(result, Err(taken), "{what}");
            let refused = apply_step(UndoStep::from(UndoEntry::Trash {
                id: id.clone(),
                original: Location::local(&path),
            }))
            .await;
            let log = refused.log.expect("a failure to log");
            assert!(log.contains(&path.display().to_string()), "{what}: {log}");
            // Its record is intact too: it restores once the name is free.
            std::fs::rename(&path, dir.join("moved away")).unwrap();
            assert_eq!(
                crate::core::fs::trash::restore(&id).as_ref(),
                Ok(&path),
                "{what}"
            );
            assert_eq!(entry_at(&path), old, "{what}");
        }
    }

    // ── undoing New File and New Folder never loses contents (#141) ─────

    /// The local disk, with the ways a remote server differs from it.
    #[derive(Default)]
    struct Disk {
        no_trash: bool,
        metadata_fails: Option<VfsError>,
        /// Every size is reported as 0: a server may leave it out.
        hides_sizes: bool,
        read_fails: Option<VfsError>,
        remove_fails: Option<VfsError>,
    }

    #[async_trait::async_trait]
    impl Backend for Disk {
        fn scheme(&self) -> &'static str {
            "file"
        }
        fn caps(&self) -> Caps {
            if self.no_trash {
                Caps::RENAME_IN_PLACE
            } else {
                LocalBackend::new().caps()
            }
        }
        async fn list(&self, at: &Location) -> Result<Vec<FileEntry>, VfsError> {
            LocalBackend::new().list(at).await
        }
        async fn metadata(&self, at: &Location) -> Result<FileEntry, VfsError> {
            if let Some(err) = &self.metadata_fails {
                return Err(err.clone());
            }
            let mut entry = LocalBackend::new().metadata(at).await?;
            if self.hides_sizes {
                entry.size = 0;
            }
            Ok(entry)
        }
        async fn read(&self, at: &Location) -> Result<ReadStream, VfsError> {
            match self.read_fails.clone() {
                Some(err) => Ok(futures::stream::iter([Err(err)]).boxed()),
                None => LocalBackend::new().read(at).await,
            }
        }
        async fn write(&self, at: &Location) -> Result<WriteSink, VfsError> {
            LocalBackend::new().write(at).await
        }
        async fn mkdir(&self, at: &Location) -> Result<(), VfsError> {
            LocalBackend::new().mkdir(at).await
        }
        async fn rename(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
            LocalBackend::new().rename(from, to).await
        }
        async fn remove(&self, at: &Location) -> Result<(), VfsError> {
            match &self.remove_fails {
                Some(err) => Err(err.clone()),
                None => LocalBackend::new().remove(at).await,
            }
        }
        async fn set_times(
            &self,
            at: &Location,
            accessed: Option<SystemTime>,
            modified: Option<SystemTime>,
        ) -> Result<(), VfsError> {
            LocalBackend::new().set_times(at, accessed, modified).await
        }
        fn watch(&self, _: &Location) -> Option<BoxStream<'static, DirEvent>> {
            None
        }
    }

    fn without_trash() -> Disk {
        Disk {
            no_trash: true,
            ..Disk::default()
        }
    }

    /// Takes back the new file at `path`, with the trash in `dir/Trash`.
    async fn take_back(backend: &dyn Backend, path: &Path, dir: &Path) -> Result<Undone, String> {
        let trash = dir.join("Trash");
        take_back_new_file(backend, &Location::local(path), Some(&trash), &mut None)
            .await
            .map_err(|why| why.said)
    }

    fn trashed(dir: &Path) -> PathBuf {
        dir.join("Trash/files")
    }

    #[tokio::test]
    async fn undoing_an_untouched_new_file_takes_it_away() {
        let dir = tempdir();
        let path = dir.join("New File");

        // With a trash it goes there even when empty, so nothing is lost if
        // a program that still has it open writes to it afterwards.
        let mut still_open = std::fs::File::create(&path).unwrap();
        let undone = take_back(&LocalBackend::new(), &path, &dir).await;
        assert_eq!(undone, Ok(Undone::Reverted));
        assert!(!path.exists());
        std::io::Write::write_all(&mut still_open, b"late").unwrap();
        assert_eq!(
            std::fs::read(trashed(&dir).join("New File")).unwrap(),
            b"late"
        );

        // Without one it is removed.
        std::fs::write(&path, b"").unwrap();
        let undone = take_back(&without_trash(), &path, &dir).await;
        assert_eq!(undone, Ok(Undone::Reverted));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn an_undo_that_moves_a_new_file_to_the_trash_says_where_it_went() {
        for contents in [&b""[..], b"precious"] {
            let dir = tempdir();
            let path = dir.join("New File");
            std::fs::write(&path, contents).unwrap();
            let entry = UndoEntry::created(NewKind::File, Location::local(&path));
            let applied = apply_step_in(entry.into(), Some(&dir.join("Trash"))).await;
            let id = applied.trashed.expect("what was moved to the trash");
            assert_eq!(id.files_path(), trashed(&dir).join("New File"));
        }
    }

    #[tokio::test]
    async fn undoing_a_new_file_that_was_written_to_keeps_it_in_the_trash() {
        use std::os::unix::ffi::OsStringExt;
        let dir = tempdir();
        // Not UTF-8: the name must survive byte for byte.
        let name = OsString::from_vec(b"notes-\xff".to_vec());
        let path = dir.join(&name);
        std::fs::write(&path, b"precious").unwrap();

        let entry = UndoEntry::created(NewKind::File, Location::local(&path));
        let undone = apply_in(entry, Some(&dir.join("Trash"))).await;

        assert_eq!(
            std::fs::read(trashed(&dir).join(&name)).ok().as_deref(),
            Some(&b"precious"[..])
        );
        assert_eq!(undone, Ok(Undone::KeptInTrash(name)));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn without_a_trash_a_new_file_that_was_written_to_is_left_alone() {
        let dir = tempdir();
        let path = dir.join("New File");
        for hides_sizes in [false, true] {
            std::fs::write(&path, b"precious").unwrap();
            let backend = Disk {
                hides_sizes,
                ..without_trash()
            };
            let undone = take_back(&backend, &path, &dir).await;
            assert_eq!(
                std::fs::read(&path).ok().as_deref(),
                Some(&b"precious"[..]),
                "hides_sizes: {hides_sizes}"
            );
            assert_eq!(
                undone,
                Err("“New File” is no longer empty and there is no trash here, \
                     so it was left alone"
                    .to_owned())
            );
        }
    }

    #[tokio::test]
    async fn a_new_file_that_cannot_be_checked_is_left_alone() {
        let dir = tempdir();
        let path = dir.join("New File");
        std::fs::write(&path, b"").unwrap();
        let denied = VfsError::PermissionDenied {
            location: path.display().to_string(),
        };
        for no_trash in [false, true] {
            let backend = Disk {
                no_trash,
                metadata_fails: Some(denied.clone()),
                ..Disk::default()
            };
            let undone = take_back(&backend, &path, &dir).await;
            assert_eq!(undone, Err(naming_only_the_file(denied.clone()).said));
            assert!(path.exists(), "no_trash: {no_trash}");
        }
        let backend = Disk {
            read_fails: Some(denied.clone()),
            ..without_trash()
        };
        let undone = take_back(&backend, &path, &dir).await;
        assert_eq!(undone, Err(naming_only_the_file(denied.clone()).said));
        assert!(path.exists());
    }

    #[tokio::test]
    async fn something_else_under_the_new_files_name_is_left_alone() {
        use std::os::unix::fs::symlink;
        type Make = fn(&Path);
        let makes: [(&str, Make); 4] = [
            ("empty folder", |p| std::fs::create_dir(p).unwrap()),
            ("folder", |p| std::fs::create_dir_all(p.join("in")).unwrap()),
            ("symlink", |p| symlink("/", p).unwrap()),
            ("dangling symlink", |p| symlink("nowhere", p).unwrap()),
        ];
        for (what, make) in makes {
            for no_trash in [false, true] {
                let dir = tempdir();
                let path = dir.join("New File");
                make(&path);
                let backend = Disk {
                    no_trash,
                    ..Disk::default()
                };
                let undone = take_back(&backend, &path, &dir).await;
                assert!(
                    std::fs::symlink_metadata(&path).is_ok(),
                    "{what}, no_trash: {no_trash}"
                );
                assert_eq!(
                    undone,
                    Err(
                        "“New File” is no longer what was created, so it was left alone".to_owned()
                    )
                );
            }
        }
    }

    // ── an undo acts on its own item, not on whatever has the name ──────

    /// `entry` as the stack holds it once its items were looked up.
    async fn identified(entry: UndoEntry) -> UndoStep {
        let mut stack = UndoStack::new();
        let id = stack.push(entry.clone());
        stack.record(id, identify(entry).await);
        stack.pop_step().unwrap()
    }

    /// `step` after a refused undo that involved the same names.
    fn doubted(step: UndoStep) -> UndoStep {
        let names = step.entry.names();
        let mut stack = UndoStack::new();
        stack.push(step);
        stack.distrust(&names);
        stack.pop_step().unwrap()
    }

    fn inode(path: &Path) -> Option<u64> {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(path).map(|meta| meta.ino()).ok()
    }

    // ── after its disk was mounted again ─────────────────────────────────

    /// `step` as it would be had its disk been mounted again since: the
    /// system can give it another device number then.
    fn from_before_a_remount(mut step: UndoStep) -> UndoStep {
        for known in step.known.values_mut() {
            if let Some(id) = &mut known.id {
                id.device = id.device.wrapping_add(1);
            }
        }
        step
    }

    #[tokio::test]
    async fn after_a_remount_nothing_is_touched_and_the_reason_allows_for_it() {
        for kind in ["file", "folder", "rename", "move", "bulk"] {
            let dir = tempdir();
            let at = Location::local;
            let (old, new) = (dir.join("old"), dir.join("new"));
            match kind {
                "folder" => std::fs::create_dir(&new).unwrap(),
                _ => std::fs::write(&new, b"").unwrap(),
            }
            let entry = match kind {
                "file" => UndoEntry::created(NewKind::File, at(&new)),
                "folder" => UndoEntry::created(NewKind::Folder, at(&new)),
                "rename" => UndoEntry::Rename {
                    from: at(&old),
                    to: at(&new),
                },
                "move" => UndoEntry::Move(MoveRecord::of_renames([(at(&old), at(&new))])),
                _ => UndoEntry::BulkRename {
                    dir: at(&dir.to_path_buf()),
                    moves: vec![("new".into(), "old".into())],
                },
            };
            let step = from_before_a_remount(identified(entry).await);
            let before = inode(&new);

            let undone = apply_in(step, Some(&dir.join("Trash"))).await;
            assert_eq!(inode(&new), before, "{kind}: it was touched");
            assert!(!old.exists(), "{kind}");
            let error = undone.expect_err(kind);
            assert!(
                error.contains("its disk was mounted again"),
                "{kind}: {error}"
            );
        }
    }

    /// A file saved as a new one stays in its folder, and so on its disk.
    #[tokio::test]
    async fn a_file_on_another_device_is_not_taken_for_a_saved_one() {
        let dir = tempdir();
        let (old, new) = (dir.join("old"), dir.join("new"));
        std::fs::write(&new, b"").unwrap();
        let entry = UndoEntry::Rename {
            from: Location::local(&old),
            to: Location::local(&new),
        };
        let mut step = from_before_a_remount(identified(entry).await);
        // As when the folder could not be looked at.
        step.known.remove(&Location::local(&*dir));

        let undone = apply(step).await;
        assert!(new.exists() && !old.exists(), "{undone:?}");
        assert!(undone.is_err());
    }

    // ── what the log says of a failed undo ──────────────────────────────

    #[tokio::test]
    async fn the_log_has_the_path_of_an_error_that_names_none() {
        let denied = VfsError::Other {
            message: "Failure".to_owned(),
        };
        let dir = tempdir();
        let path = dir.join("New File");
        std::fs::write(&path, b"").unwrap();
        let at = Location::local(&path);
        let shown = path.display().to_string();
        let failing = |disk: Disk| Disk {
            no_trash: true,
            ..disk
        };
        for disk in [
            failing(Disk {
                metadata_fails: Some(denied.clone()),
                ..Disk::default()
            }),
            failing(Disk {
                read_fails: Some(denied.clone()),
                ..Disk::default()
            }),
            failing(Disk {
                remove_fails: Some(denied.clone()),
                ..Disk::default()
            }),
        ] {
            let why = take_back_new_file(&disk, &at, None, &mut None)
                .await
                .unwrap_err();
            assert!(why.log.contains(&shown), "{}", why.log);
        }
        let disk = Disk {
            metadata_fails: Some(denied.clone()),
            ..Disk::default()
        };
        let why = remove_new_folder(&disk, &at).await.unwrap_err();
        assert!(why.log.contains(&shown), "{}", why.log);

        // A backend that isn't there.
        let gone = |name: &str| Location {
            scheme: "gopher".to_owned(),
            authority: None,
            path: PathBuf::from("/srv").join(name),
        };
        for entry in [
            UndoEntry::Rename {
                from: gone("old"),
                to: gone("new"),
            },
            UndoEntry::created(NewKind::Folder, gone("new")),
            UndoEntry::created(NewKind::File, gone("new")),
        ] {
            let log = apply_step(entry.into()).await.log.expect("a failure");
            assert!(log.contains("/srv/new"), "{log}");
        }
    }

    #[tokio::test]
    async fn after_a_refused_undo_another_item_is_left_alone_by_every_kind_of_undo() {
        for (replaced, refused_before) in [(false, true), (true, true), (true, false)] {
            for kind in ["file", "folder", "rename", "move", "bulk", "trash"] {
                // Without a refused undo only these two look at all; the
                // others may have been saved as a new file.
                let checked = refused_before || matches!(kind, "folder" | "trash");
                let dir = tempdir();
                let trash = dir.join("Trash");
                let (old, new) = (dir.join("old"), dir.join("new"));
                let at = Location::local;
                match kind {
                    "folder" => std::fs::create_dir(&new).unwrap(),
                    _ => std::fs::write(&new, b"").unwrap(),
                }
                let mut held = new.clone();
                let entry = match kind {
                    "file" => UndoEntry::created(NewKind::File, at(&new)),
                    "folder" => UndoEntry::created(NewKind::Folder, at(&new)),
                    "rename" => UndoEntry::Rename {
                        from: at(&old),
                        to: at(&new),
                    },
                    "move" => UndoEntry::Move(MoveRecord::of_renames([(at(&old), at(&new))])),
                    "bulk" => UndoEntry::BulkRename {
                        dir: at(&dir.to_path_buf()),
                        moves: vec![("new".into(), "old".into())],
                    },
                    _ => {
                        let id = trash::trash_into(&new, &trash).unwrap();
                        held = id.files_path().to_path_buf();
                        let original = at(&new);
                        UndoEntry::Trash { id, original }
                    }
                };
                let mut step = identified(entry).await;
                if refused_before {
                    step = doubted(step);
                }
                if replaced {
                    // Kept elsewhere, so its inode number isn't used again.
                    std::fs::rename(&held, dir.join("aside")).unwrap();
                    match kind {
                        "folder" => std::fs::create_dir(&held).unwrap(),
                        _ => std::fs::write(&held, b"").unwrap(),
                    }
                }
                let before = inode(&held);

                let undone = apply_in(step, Some(&trash)).await;
                if replaced && checked {
                    assert_eq!(inode(&held), before, "{kind}: it was touched");
                    let error = undone.expect_err(kind);
                    // A delete's undo leaves the check to the trash, which
                    // has its own words.
                    let words = if kind == "trash" {
                        "in the trash"
                    } else {
                        "“new” has"
                    };
                    assert!(error.contains(words), "{kind}: {error}");
                } else {
                    assert_eq!(undone, Ok(Undone::Reverted), "{kind}");
                    assert_eq!(inode(&held), None, "{kind}: nothing was undone");
                }
            }
        }
    }

    /// Saves `contents` the way many editors do: a new file, renamed over
    /// the old one.
    fn save_over(path: &Path, contents: &[u8]) {
        let before = inode(path);
        let temp = path.with_extension("saving");
        std::fs::write(&temp, contents).unwrap();
        std::fs::rename(&temp, path).unwrap();
        assert_ne!(inode(path), before, "saved as another file");
    }

    #[tokio::test]
    async fn a_rename_or_move_is_undone_after_the_file_was_saved_as_a_new_one() {
        for kind in ["rename", "move", "bulk rename"] {
            let dir = tempdir();
            let at = |name: &str| Location::local(dir.join(name));
            // In a bulk rename only the first of the two is saved.
            std::fs::write(dir.join("a2"), b"first draft").unwrap();
            std::fs::write(dir.join("b2"), b"untouched").unwrap();
            let step = identified(match kind {
                "rename" => UndoEntry::Rename {
                    from: at("a"),
                    to: at("a2"),
                },
                "move" => UndoEntry::Move(MoveRecord::of_renames([
                    (at("a"), at("a2")),
                    (at("b"), at("b2")),
                ])),
                _ => UndoEntry::BulkRename {
                    dir: Location::local(&dir),
                    moves: vec![("a2".into(), "a".into()), ("b2".into(), "b".into())],
                },
            })
            .await;
            save_over(&dir.join("a2"), b"saved");

            let applied = apply_step(step).await;
            assert_eq!(applied.result, Ok(Undone::Reverted), "{kind}");
            assert_eq!(applied.retry, None, "{kind}");
            // The views of a bulk rename hear that it is over by this.
            let bulk = !["rename", "move"].contains(&kind);
            let told = bulk.then(|| Location::local(&dir));
            assert_eq!(applied.bulk_rename, told, "{kind}");
            assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"saved", "{kind}");
            assert!(!dir.join("a2").exists(), "{kind}");
            let other = if kind == "rename" { "b2" } else { "b" };
            assert_eq!(std::fs::read(dir.join(other)).unwrap(), b"untouched");
        }
    }

    /// New File, the inline rename, a save: both undos still work.
    #[tokio::test]
    async fn a_new_file_that_was_saved_as_a_new_one_goes_to_the_trash_with_a_notice() {
        let dir = tempdir();
        let trash = dir.join("Trash");
        let (first, renamed) = (dir.join("New File"), dir.join("notes.txt"));
        std::fs::write(&first, b"").unwrap();
        let create = identified(UndoEntry::created(NewKind::File, Location::local(&first))).await;
        std::fs::rename(&first, &renamed).unwrap();
        let rename = identified(UndoEntry::Rename {
            from: Location::local(&first),
            to: Location::local(&renamed),
        })
        .await;
        save_over(&renamed, b"precious");

        assert_eq!(apply_in(rename, Some(&trash)).await, Ok(Undone::Reverted));
        assert_eq!(
            apply_in(create, Some(&trash)).await,
            Ok(Undone::KeptInTrash("New File".into()))
        );
        assert_eq!(
            std::fs::read(trashed(&dir).join("New File")).unwrap(),
            b"precious"
        );
    }

    #[tokio::test]
    async fn a_bulk_undo_leaves_only_the_replaced_item_and_a_retry_still_knows_it() {
        let dir = tempdir();
        for name in ["a2", "b2"] {
            std::fs::write(dir.join(name), name).unwrap();
        }
        let step = identified(UndoEntry::BulkRename {
            dir: Location::local(&dir),
            moves: vec![("a2".into(), "a".into()), ("b2".into(), "b".into())],
        })
        .await;
        let step = doubted(step);
        std::fs::rename(dir.join("a2"), dir.join("aside")).unwrap();
        std::fs::write(dir.join("a2"), b"other").unwrap();

        // The folder can't be read for a moment: everything is retried.
        use std::os::unix::fs::PermissionsExt;
        let allow = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&*dir, allow(0o000)).unwrap();
        if std::fs::read_dir(&*dir).is_ok() {
            return; // root is not held back by permissions
        }
        let applied = apply_step(step.clone()).await;
        assert!(applied.result.is_err());
        assert_eq!(applied.retry.as_ref(), Some(&step), "nothing is forgotten");
        assert_eq!(applied.bulk_rename, Some(Location::local(&dir)));
        assert_eq!(applied.unsettled, []);
        std::fs::set_permissions(&*dir, allow(0o755)).unwrap();

        let applied = apply_step(applied.retry.unwrap()).await;
        assert_eq!(std::fs::read(dir.join("a2")).unwrap(), b"other");
        assert!(!dir.join("a").exists());
        assert_eq!(std::fs::read(dir.join("b")).unwrap(), b"b2");
        assert!(applied.result.unwrap_err().contains("“a2”"));
        assert_eq!(applied.retry, None);
        let left = ["a2", "a"].map(|name| Location::local(dir.join(name)));
        assert_eq!(applied.unsettled, left, "b was put back");
    }

    /// The folder of a bulk rename is gone, whatever has its name now: the
    /// step is dropped with a reason, and the older one is reached.
    #[tokio::test]
    async fn a_bulk_rename_in_a_deleted_folder_does_not_block_older_undos() {
        use std::os::unix::fs::symlink;
        for now in [
            "nothing",
            "file",
            "dangling",
            "circle",
            "to a file",
            "file above",
        ] {
            for is_known in [true, false] {
                let what = format!("{now}, known: {is_known}");
                let dir = tempdir();
                let at = |name: &str| Location::local(dir.join(name));
                std::fs::create_dir_all(dir.join("up/gone")).unwrap();
                std::fs::write(dir.join("up/gone/a2"), b"").unwrap();
                std::fs::write(dir.join("new"), b"older").unwrap();
                let mut stack = UndoStack::new();
                let (from, to) = (at("old"), at("new"));
                let bulk = UndoEntry::BulkRename {
                    dir: at("up/gone"),
                    moves: vec![("a2".into(), "a".into())],
                };
                for entry in [UndoEntry::Rename { from, to }, bulk] {
                    if is_known {
                        stack.push(identified(entry).await);
                    } else {
                        stack.push(entry);
                    }
                }
                std::fs::remove_dir_all(dir.join("up/gone")).unwrap();
                let gone = dir.join("up/gone");
                match now {
                    "nothing" => {}
                    "file" => std::fs::write(&gone, b"theirs").unwrap(),
                    "dangling" => symlink(dir.join("nowhere"), &gone).unwrap(),
                    "circle" => symlink(&gone, &gone).unwrap(),
                    "to a file" => symlink(dir.join("new"), &gone).unwrap(),
                    _ => {
                        std::fs::remove_dir(dir.join("up")).unwrap();
                        std::fs::write(dir.join("up"), b"theirs").unwrap();
                    }
                }

                let applied = apply_step(stack.pop_step().unwrap()).await;
                let gone = "the folder “gone” isn't there any more";
                assert_eq!(applied.result, Err(gone.to_owned()), "{what}");
                assert_eq!(applied.retry, None, "{what}");
                assert_eq!(applied.bulk_rename, Some(at("up/gone")), "{what}");
                stack.distrust(&applied.unsettled);
                let trash = dir.join("Trash");
                assert_eq!(undo_top(&mut stack, &trash).await, Ok(Undone::Reverted));
                assert_eq!(std::fs::read(dir.join("old")).unwrap(), b"older");
            }
        }
    }

    /// Editors save a file by putting a new one in its place, never a link.
    #[tokio::test]
    async fn a_link_that_took_a_files_name_is_not_that_file_saved_again() {
        let dir = tempdir();
        std::fs::write(dir.join("new"), b"mine").unwrap();
        let (from, to) = (dir.join("old"), dir.join("new"));
        let step = identified(UndoEntry::Rename {
            from: Location::local(&from),
            to: Location::local(&to),
        })
        .await;
        std::fs::rename(&to, dir.join("aside")).unwrap();
        std::os::unix::fs::symlink(dir.join("aside"), &to).unwrap();
        assert!(apply_step(step).await.result.is_err());
        assert!(std::fs::symlink_metadata(&to).unwrap().is_symlink());
        assert!(std::fs::symlink_metadata(&from).is_err());
    }

    /// `project` was renamed, moved or bulk renamed, and then something in it
    /// was renamed. That undo is refused, because another `project` is there.
    #[tokio::test]
    async fn an_older_undo_of_a_folder_leaves_another_folder_of_that_name_alone() {
        for kind in ["rename", "move", "bulk"] {
            for refused_before in [true, false] {
                let what = format!("{kind}, refused before: {refused_before}");
                let dir = tempdir();
                let at = |name: &str| Location::local(dir.join(name));
                std::fs::create_dir(dir.join("project")).unwrap();
                std::fs::write(dir.join("project/new"), b"").unwrap();
                let (from, to) = (at("p"), at("project"));
                let folder = match kind {
                    "rename" => UndoEntry::Rename { from, to },
                    "move" => UndoEntry::Move(MoveRecord::of_renames([(from, to)])),
                    _ => UndoEntry::BulkRename {
                        dir: Location::local(&dir),
                        moves: vec![("project".into(), "p".into())],
                    },
                };
                let mut stack = UndoStack::new();
                stack.push(identified(folder).await);
                let (from, to) = (at("project/old"), at("project/new"));
                let inside = identified(UndoEntry::Rename { from, to }).await;
                std::fs::rename(dir.join("project"), dir.join("aside")).unwrap();
                std::fs::create_dir(dir.join("project")).unwrap();
                std::fs::write(dir.join("project/theirs"), b"").unwrap();

                let trash = dir.join("Trash");
                if refused_before {
                    stack.push(inside);
                    assert!(undo_top(&mut stack, &trash).await.is_err(), "{what}");
                }
                let undone = undo_top(&mut stack, &trash).await;
                assert!(dir.join("project/theirs").exists(), "{what}");
                assert!(!dir.join("p").exists(), "{what}");
                assert!(undone.unwrap_err().contains("“project” has"), "{what}");
            }
        }
    }

    /// Where items can't be told apart, that goes for the folder too.
    #[tokio::test]
    async fn doubt_about_an_item_reaches_the_folder_it_is_in_on_a_server() {
        let project = Location::parse("sftp://me@host/srv/project");
        let entry = UndoEntry::Rename {
            from: Location::parse("sftp://me@host/srv/p"),
            to: project.clone(),
        };
        for (doubted, refused) in [
            ("sftp://me@host/srv/project/sub/new", true),
            ("sftp://me@host/srv/project2/new", false),
        ] {
            let mut stack = UndoStack::new();
            stack.push(entry.clone());
            stack.distrust(&[Location::parse(doubted)]);
            let known = stack.pop_step().unwrap().known;
            let disk = Disk::default();
            let checked = check_same(&disk, &project, &project, &known, Check::IfDoubted).await;
            assert_eq!(checked.is_err(), refused, "{doubted}");
        }
    }

    /// A file with the same name in another folder is not the file saved as
    /// a new one.
    #[tokio::test]
    async fn a_file_in_another_folder_of_that_name_is_left_alone() {
        let dir = tempdir();
        let at = |name: &str| Location::local(dir.join(name));
        std::fs::create_dir(dir.join("project")).unwrap();
        std::fs::write(dir.join("project/new"), b"mine").unwrap();
        let (from, to) = (at("project/old"), at("project/new"));
        let step = identified(UndoEntry::Rename { from, to }).await;
        std::fs::rename(dir.join("project"), dir.join("aside")).unwrap();
        std::fs::create_dir(dir.join("project")).unwrap();
        std::fs::write(dir.join("project/new"), b"theirs").unwrap();

        let error = apply(step).await.expect_err("refused");
        assert!(error.contains("“new” has been replaced"), "{error}");
        assert_eq!(std::fs::read(dir.join("project/new")).unwrap(), b"theirs");
    }

    #[tokio::test]
    async fn a_partly_refused_move_doubts_only_what_was_not_put_back() {
        let dir = tempdir();
        let at = |name: &str| Location::local(dir.join(name));
        for name in ["a", "a2", "b2"] {
            std::fs::write(dir.join(name), name).unwrap();
        }
        let applied = apply_step(
            UndoEntry::Move(MoveRecord::of_renames([
                (at("a"), at("a2")),
                (at("b"), at("b2")),
            ]))
            .into(),
        )
        .await;
        assert!(applied.result.unwrap_err().contains("already exists"));
        assert_eq!(applied.unsettled, [at("a"), at("a2")]);
        assert_eq!(std::fs::read(dir.join("b")).unwrap(), b"b2");
    }

    #[tokio::test]
    async fn doubt_reaches_only_entries_on_that_name_that_know_no_better() {
        let dir = tempdir();
        let at = |name: &str| Location::local(dir.join(name));
        for name in ["known", "unknown", "elsewhere"] {
            std::fs::create_dir(dir.join(name)).unwrap();
        }
        let mut stack = UndoStack::new();
        for name in ["known", "unknown", "elsewhere"] {
            let entry = UndoEntry::New { created: at(name) };
            let id = stack.push(entry.clone());
            if name == "known" {
                stack.record(id, identify(entry).await);
            }
        }
        stack.distrust(&[at("known"), at("unknown")]);

        assert_eq!(apply(stack.pop_step().unwrap()).await, Ok(Undone::Reverted));
        assert_eq!(
            apply(stack.pop_step().unwrap()).await,
            Err("“unknown” may be a different item by now, so it was left alone".to_owned())
        );
        assert!(dir.join("unknown").is_dir());
        assert_eq!(apply(stack.pop_step().unwrap()).await, Ok(Undone::Reverted));
    }

    /// Undoes the newest step as the app does: what it could not settle is put in
    /// doubt for the rest of `stack`.
    async fn undo_top(stack: &mut UndoStack, trash: &Path) -> Result<Undone, String> {
        let applied = apply_step_in(stack.pop_step().unwrap(), Some(trash)).await;
        stack.distrust(&applied.unsettled);
        applied.result
    }

    /// Something is done in `project`, then `project` itself is renamed,
    /// moved or trashed.
    #[tokio::test]
    async fn after_a_refused_undo_of_a_folder_the_items_in_another_one_are_left_alone() {
        let inside = ["rename", "file", "bulk", "move"];
        for folder in ["rename", "move", "trash"] {
            for (kind, now) in inside
                .iter()
                .flat_map(|kind| ["as it was", "another", "back"].map(|now| (*kind, now)))
            {
                let what = format!("{kind} inside, then {folder}; the name is {now}");
                let dir = tempdir();
                let trash = dir.join("Trash");
                let (project, new) = (dir.join("project"), dir.join("project/new"));
                std::fs::create_dir_all(dir.join("else")).unwrap();
                std::fs::create_dir(&project).unwrap();
                std::fs::write(&new, b"").unwrap();
                let at = |name: &str| Location::local(dir.join(name));
                let mut stack = UndoStack::new();
                stack.push(
                    identified(match kind {
                        "rename" => UndoEntry::Rename {
                            from: at("project/old"),
                            to: at("project/new"),
                        },
                        "file" => UndoEntry::created(NewKind::File, at("project/new")),
                        "bulk" => UndoEntry::BulkRename {
                            dir: at("project"),
                            moves: vec![("new".into(), "old".into())],
                        },
                        _ => UndoEntry::Move(MoveRecord::of_renames([(
                            at("else/new"),
                            at("project/new"),
                        )])),
                    })
                    .await,
                );
                let (held, entry) = match folder {
                    "trash" => {
                        let id = trash::trash_into(&project, &trash).unwrap();
                        let original = at("project");
                        let held = id.files_path().to_path_buf();
                        (held, UndoEntry::Trash { id, original })
                    }
                    _ => {
                        let to = if folder == "rename" { "p" } else { "else/p" };
                        std::fs::rename(&project, dir.join(to)).unwrap();
                        let (from, to) = (at("project"), at(to));
                        let held = to.path.clone();
                        let entry = match folder {
                            "rename" => UndoEntry::Rename { from, to },
                            _ => UndoEntry::Move(MoveRecord::of_renames([(from, to)])),
                        };
                        (held, entry)
                    }
                };
                stack.push(identified(entry).await);

                if now != "as it was" {
                    std::fs::create_dir(&project).unwrap();
                    std::fs::write(&new, b"").unwrap();
                }
                let before = inode(&new);
                let undone = undo_top(&mut stack, &trash).await;
                assert_eq!(undone.is_err(), now != "as it was", "{what}: {undone:?}");
                if now == "back" {
                    std::fs::remove_dir_all(&project).unwrap();
                    std::fs::rename(&held, &project).unwrap();
                }

                let undone = undo_top(&mut stack, &trash).await;
                if now == "another" {
                    assert_eq!(inode(&new), before, "{what}: it was touched");
                    let error = undone.expect_err(&what);
                    assert!(error.contains("“new” has"), "{what}: {error}");
                } else {
                    assert_eq!(undone, Ok(Undone::Reverted), "{what}");
                    assert!(!new.exists(), "{what}: nothing was undone");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_doubted_folder_puts_only_what_is_inside_it_in_doubt() {
        let server = "sftp://me@host/srv/project";
        let inside = Location::parse(&format!("{server}/sub/new"));
        let rename = |to: &Location| UndoEntry::Rename {
            from: to.parent().unwrap().join("old"),
            to: to.clone(),
        };
        let is_doubted = |entry: UndoEntry| {
            let held = entry.held_at();
            let mut stack = UndoStack::new();
            stack.push(entry);
            stack.distrust(&[Location::parse(server)]);
            let step = stack.pop_step().unwrap();
            held.iter()
                .map(|at| step.known.get(at).is_some_and(|known| known.doubted))
                .collect::<Vec<_>>()
        };
        assert_eq!(is_doubted(rename(&inside)), [true]);
        assert_eq!(is_doubted(rename(&Location::parse(server))), [true]);
        for other in [
            "sftp://me@host/srv/project2/new",
            "sftp://me@host/srv/project2",
            "sftp://me@host/srv",
            "sftp://me@other/srv/project/new",
            "/srv/project/new",
        ] {
            assert_eq!(
                is_doubted(rename(&Location::parse(other))),
                [false],
                "{other}"
            );
        }
        // Moved into the folder, it is inside. Moved out of it, it is not:
        // what is held is still the entry's own item.
        let outside = Location::parse("sftp://me@host/srv/new");
        let pairs = vec![
            (outside.clone(), inside.clone()),
            (inside.clone(), outside.clone()),
        ];
        assert_eq!(
            is_doubted(UndoEntry::Move(MoveRecord::of_renames(pairs))),
            [true, false]
        );

        // A server can't say which item it is, so it is left alone.
        let mut stack = UndoStack::new();
        stack.push(rename(&inside));
        stack.distrust(&[Location::parse(server)]);
        let known = stack.pop_step().unwrap().known;
        let disk = Disk::default();
        let checked = check_same(&disk, &inside, &inside, &known, Check::IfDoubted);
        let unsure = "“new” may be a different item by now, so it was left alone";
        assert_eq!(
            checked.await.map_err(|why| why.said),
            Err(unsure.to_owned())
        );
    }

    /// Its own item goes back under its old name, whichever folder that is
    /// in by now, and never over anything.
    #[tokio::test]
    async fn an_item_moved_out_of_a_doubted_folder_is_still_put_back() {
        let dir = tempdir();
        let at = |name: &str| Location::local(dir.join(name));
        for name in ["project", "p"] {
            std::fs::create_dir(dir.join(name)).unwrap();
        }
        std::fs::write(dir.join("new"), b"mine").unwrap();
        let mut stack = UndoStack::new();
        let pairs = vec![(at("project/new"), at("new"))];
        stack.push(identified(UndoEntry::Move(MoveRecord::of_renames(pairs))).await);
        let (from, to) = (at("project"), at("p"));
        stack.push(identified(UndoEntry::Rename { from, to }).await);

        let trash = dir.join("Trash");
        assert!(undo_top(&mut stack, &trash).await.is_err());
        assert_eq!(undo_top(&mut stack, &trash).await, Ok(Undone::Reverted));
        assert_eq!(std::fs::read(dir.join("project/new")).unwrap(), b"mine");
    }

    #[test]
    fn a_new_folder_and_a_new_file_get_their_own_entries() {
        let created = Location::local("/a/New");
        assert_eq!(
            UndoEntry::created(NewKind::Folder, created.clone()),
            UndoEntry::New {
                created: created.clone()
            }
        );
        assert_eq!(
            UndoEntry::created(NewKind::File, created.clone()),
            UndoEntry::NewFile { created }
        );
    }

    #[tokio::test]
    async fn a_new_item_that_is_already_gone_is_reported() {
        let dir = tempdir();
        let path = dir.join("gone");
        for kind in [NewKind::File, NewKind::Folder] {
            let entry = UndoEntry::created(kind, Location::local(&path));
            let undone = apply_in(entry, Some(&dir.join("Trash"))).await;
            assert_eq!(undone, Err("“gone” doesn't exist".to_owned()));
        }
    }

    #[tokio::test]
    async fn a_new_file_that_cannot_be_trashed_is_never_deleted_instead() {
        let dir = tempdir();
        let path = dir.join("New File");
        // A file where the trash folder should be.
        std::fs::write(dir.join("Trash"), b"").unwrap();
        for contents in ["", "precious"] {
            std::fs::write(&path, contents).unwrap();
            let undone = take_back(&LocalBackend::new(), &path, &dir).await;
            assert_eq!(
                std::fs::read_to_string(&path).ok().as_deref(),
                Some(contents)
            );
            let error = undone.expect_err("the problem is reported");
            assert!(
                error.starts_with("“New File” couldn't be moved to the trash, so it was left"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn undoing_a_new_folder_says_when_it_is_not_empty() {
        let dir = tempdir();
        let path = dir.join("New Folder");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join(".hidden"), b"precious").unwrap();
        // The local wording, and SFTP's catch-all.
        let failure = VfsError::Other {
            message: "sftp://host/New Folder: Failure".to_owned(),
        };
        for remove_fails in [None, Some(failure)] {
            let backend = Disk {
                remove_fails,
                ..Disk::default()
            };
            assert_eq!(
                remove_new_folder(&backend, &Location::local(&path))
                    .await
                    .map_err(|why| why.said),
                Err("the folder “New Folder” isn't empty, so it was left alone".to_owned())
            );
            assert_eq!(std::fs::read(path.join(".hidden")).unwrap(), b"precious");
        }
    }

    #[tokio::test]
    async fn another_reason_a_new_folder_stays_is_reported_as_it_is() {
        let dir = tempdir();
        let path = dir.join("New Folder");
        std::fs::create_dir(&path).unwrap();
        let other = VfsError::Other {
            message: "busy".to_owned(),
        };
        let denied = VfsError::PermissionDenied {
            location: "here".to_owned(),
        };
        // Empty and refused; then not empty, but refused for a clear reason.
        for (error, fill) in [(other, false), (denied, true)] {
            if fill {
                std::fs::write(path.join("kept"), b"precious").unwrap();
            }
            let backend = Disk {
                remove_fails: Some(error.clone()),
                ..Disk::default()
            };
            assert_eq!(
                remove_new_folder(&backend, &Location::local(&path))
                    .await
                    .map_err(|why| why.said),
                Err(naming_only_the_file(error).said)
            );
        }
    }

    #[tokio::test]
    async fn a_file_under_the_new_folders_name_is_left_alone() {
        let dir = tempdir();
        let path = dir.join("New Folder");
        std::fs::write(&path, b"precious").unwrap();
        let undone = remove_new_folder(&LocalBackend::new(), &Location::local(&path)).await;
        assert_eq!(std::fs::read(&path).ok().as_deref(), Some(&b"precious"[..]));
        assert_eq!(
            undone.map_err(|why| why.said),
            Err("“New Folder” is no longer what was created, so it was left alone".to_owned())
        );
    }

    /// New File, the inline rename that follows it, then some writing.
    #[tokio::test]
    async fn undoing_the_rename_and_then_the_new_file_keeps_what_was_written() {
        let dir = tempdir();
        let (first, renamed) = (dir.join("New File"), dir.join("notes.txt"));
        std::fs::write(&renamed, b"precious").unwrap();
        let mut stack = UndoStack::new();
        stack.push(UndoEntry::created(NewKind::File, Location::local(&first)));
        stack.push(UndoEntry::Rename {
            from: Location::local(&first),
            to: Location::local(&renamed),
        });
        let trash = dir.join("Trash");

        let undone = apply_in(stack.pop().unwrap(), Some(&trash)).await;
        assert_eq!(undone, Ok(Undone::Reverted));
        assert_eq!(std::fs::read(&first).unwrap(), b"precious");

        let undone = apply_in(stack.pop().unwrap(), Some(&trash)).await;
        assert_eq!(undone, Ok(Undone::KeptInTrash("New File".into())));
        assert_eq!(
            std::fs::read(trashed(&dir).join("New File")).unwrap(),
            b"precious"
        );
    }
}
