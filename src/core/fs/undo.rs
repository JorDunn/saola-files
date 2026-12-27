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
//! every `Move`/`Rename` push goes through before landing on the stack:
//! `from`/`to` must share a backend (scheme + authority) *and* that
//! backend must claim [`Caps::RENAME_IN_PLACE`]. This mirrors
//! `core::fs::ops`'s own same-backend-rename fast path exactly (see that
//! module's doc comment) — undo's no-replace rename *is* that fast
//! path, run in reverse, so a backend that can't do it forward (falling
//! back to a streamed copy+delete instead) can't be trusted to do it
//! backward either. Only the local backend claims `RENAME_IN_PLACE` as of
//! this stage, so today this gate is equivalent to "local only" — but it's
//! written as a capability check, not an `is_local()` check, so a future
//! backend that *does* support real in-place rename gets undo for free
//! without this module changing at all.
//!
//! **Known, stated gap: a Move that hit even one conflict prompt is never
//! pushed.** `main.rs::handle_op_event`'s `Finished` arm only builds a
//! `Move` entry when the just-finished op saw zero `OpEvent::Conflict`s.
//! An `Overwrite` conflict destructively replaces whatever was already at
//! the destination — undoing by renaming back would silently discard that
//! fact, the same non-invertibility problem Copy has; `Skip`/`RenameCopy`
//! change which items actually moved and to what final names, which this
//! module has no way to learn after the fact (the ops engine's event
//! stream reports byte-progress, not a `(source, final_dest)` map — see
//! `core::fs::ops`'s own module doc comment on what it deliberately
//! doesn't build). Excluding the whole op the moment *any* item in it hit
//! a conflict is the simple, honest choice over trying to partially
//! reconstruct which items are safe.

use std::ffi::OsString;
use std::path::Path;

use futures::StreamExt;

use crate::core::failure::{name_in_a_reason, naming_only_the_file};
use crate::core::fs::bulk_rename;
use crate::core::fs::create::NewKind;
use crate::core::fs::entry::EntryKind;
use crate::core::fs::trash::{self, TrashId};
use crate::core::vfs::{Backend, Caps, Location, VfsError};
use crate::tr;

/// One undo-able action, pushed by `main.rs` the moment the corresponding
/// operation completes successfully (see each push call site: `Move` in
/// `App::handle_op_event`'s `Finished` arm, the rest in
/// `App::handle_directory_event`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoEntry {
    /// A completed Cut→Paste (`ops::OpKind::Move`): `(original, moved_to)`
    /// pairs for every top-level source the op actually moved. Only ever
    /// built when the whole op hit zero conflicts and every pair passed
    /// [`can_undo_rename`] — see the module doc comment. Undoing renames
    /// every pair back, `to -> from`, via `Backend::rename_noreplace` — the
    /// exact reverse of the same-backend fast path `core::fs::ops` itself
    /// would have taken forming this op in the first place.
    Move { pairs: Vec<(Location, Location)> },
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

    /// Short, human-facing wording for the undo toast — built from the
    /// entry's own data rather than anything re-derived at render time, so
    /// `ui::dialogs::undo_toast` never needs to pattern-match the variant
    /// itself (the same "translate once, render the translation" split
    /// `ui::dialogs::progress`'s own module doc comment describes for
    /// `OpEvent` vs. `Progress`).
    pub fn label(&self) -> String {
        match self {
            UndoEntry::Move { pairs } => match pairs.as_slice() {
                [] => tr!("undo-label-nothing"), // defensive — never pushed empty
                [(from, _)] => tr!("undo-label-moved", name = display_name(from)),
                many => tr!("undo-label-moved-many", count = many.len()),
            },
            UndoEntry::Rename { from, .. } => tr!("undo-label-renamed", name = display_name(from)),
            UndoEntry::BulkRename { moves, .. } => tr!("undo-bulk-rename", count = moves.len()),
            UndoEntry::Trash { original, .. } => {
                tr!("undo-label-deleted", name = display_name(original))
            }
            UndoEntry::New { created } | UndoEntry::NewFile { created } => {
                tr!("undo-label-created", name = display_name(created))
            }
        }
    }
}

/// The file/dir name a [`UndoEntry::label`] shows — `to_string_lossy` is
/// fine here (CLAUDE.md's OsString discipline: "`to_string_lossy` only at
/// view time", and a toast label is exactly view time), falling back to
/// the full `Location`'s own `Display` for the vanishingly unlikely case
/// of a path with no final component at all.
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

/// The session undo stack itself: `App` owns exactly one (CLAUDE.md:
/// "Shared caches … live on the App, never per-view"), the same
/// one-per-`App` posture `ops::OpIdSource`/`ops::Clipboard` already take.
#[derive(Debug, Default)]
pub struct UndoStack {
    entries: Vec<UndoEntry>,
}

impl UndoStack {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, entry: UndoEntry) {
        self.entries.push(entry);
    }

    /// Pops the most recent entry — `main.rs::App::start_undo`'s first
    /// step. Popped *before* the async `apply` call even starts (there is
    /// no redo to put it back for, and re-attempting a failed undo isn't
    /// this stage's job — see [`apply`]'s doc comment).
    pub fn pop(&mut self) -> Option<UndoEntry> {
        self.entries.pop()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The label the undo toast would show for the current top of the
    /// stack, without consuming it — `main.rs` calls this once right after
    /// a push to seed `App::undo_toast`; it never re-derives a label from
    /// a live stack afterward (the toast holds its own frozen copy so it
    /// keeps reading correctly even after a later push replaces the top).
    pub fn peek_label(&self) -> Option<String> {
        self.entries.last().map(UndoEntry::label)
    }
}

/// Performs one [`UndoEntry`]'s inversion. Consuming (`self`, not `&self`)
/// because an entry is popped off the stack before this is ever called —
/// there is nothing left to put back on a failure (no redo, and retrying a
/// failed undo automatically would risk repeating whatever made it fail
/// the first time, e.g. a permission error). `main.rs::App::start_undo`
/// runs this via `Task::perform` and words a failure to stderr, the same
/// "no error-dialog surface yet" posture every other backend failure in
/// that file already takes.
pub async fn apply(entry: UndoEntry) -> Result<Undone, String> {
    apply_in(entry, None).await
}

/// [`apply`] with the trash directory as a parameter: `None` is the real
/// one, a test passes its own.
pub async fn apply_in(entry: UndoEntry, trash_root: Option<&Path>) -> Result<Undone, String> {
    match entry {
        UndoEntry::NewFile { created } => {
            let backend = resolve(&created)?;
            return take_back_new_file(backend.as_ref(), &created, trash_root).await;
        }
        UndoEntry::Move { pairs } => {
            // Best-effort per pair: one failed rename-back (a permission
            // change, or something else claimed the original name in the
            // meantime) doesn't stop the rest from being restored. The
            // first error is what's reported; every pair is still
            // attempted regardless.
            let mut first_err = None;
            for (from, to) in pairs {
                if let Err(err) = rename_back(&to, &from).await {
                    first_err.get_or_insert(err);
                }
            }
            match first_err {
                Some(err) => Err(err),
                None => Ok(()),
            }
        }
        UndoEntry::New { created } => {
            let backend = resolve(&created)?;
            remove_new_folder(backend.as_ref(), &created).await
        }
        UndoEntry::Rename { from, to } => rename_back(&to, &from).await,
        UndoEntry::BulkRename { dir, moves } => undo_bulk_rename(&dir, &moves).await.0,
        UndoEntry::Trash { id, .. } => {
            // `restore` is blocking `std::fs` I/O (see `core::fs::trash`'s
            // own module doc comment on why it's allowed to be) — run on a
            // blocking-pool thread rather than the async task calling this,
            // the same `spawn_blocking` + `JoinError`-mapping shape
            // `ui::trashview`'s own `run_blocking` helper uses.
            match tokio::task::spawn_blocking(move || {
                crate::core::fs::trash::restore_or_explain(&id)
            })
            .await
            {
                Ok(Ok(_path)) => Ok(()),
                Ok(Err(err)) => Err(naming_only_the_file(err)),
                Err(join_err) => Err(tr!("undo-delete-internal", detail = join_err.to_string())),
            }
        }
    }
    .map(|()| Undone::Reverted)
}

/// [`apply`], but also hands back an entry to push onto the stack again
/// when an undo of a bulk rename could not finish, covering exactly the
/// items still away from their original names, so a later Ctrl+Z can retry.
/// Every other kind of entry returns `None`.
pub async fn apply_with_retry(entry: UndoEntry) -> (Result<Undone, String>, Option<UndoEntry>) {
    match entry {
        UndoEntry::BulkRename { dir, moves } => {
            let (result, retry) = undo_bulk_rename(&dir, &moves).await;
            (result.map(|()| Undone::Reverted), retry)
        }
        other => (apply(other).await, None),
    }
}

/// Inverts a [`UndoEntry::BulkRename`] through `bulk_rename::undo` (planner,
/// checked renames, stop-at-stuck rollback), turning what it left behind
/// into the result and an optional retry entry.
async fn undo_bulk_rename(
    dir: &Location,
    moves: &[(OsString, OsString)],
) -> (Result<(), String>, Option<UndoEntry>) {
    let Some(backend) = crate::modules::resolve(dir) else {
        return (
            Err(tr!("error-no-backend", scheme = dir.scheme.as_str())),
            None,
        );
    };
    let outcome = bulk_rename::undo(backend.as_ref(), dir, moves).await;
    let retry = (!outcome.remaining.is_empty()).then(|| UndoEntry::BulkRename {
        dir: dir.clone(),
        moves: outcome.remaining,
    });
    match outcome.error {
        Some(error) => (Err(error), retry),
        None => (Ok(()), retry),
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
async fn rename_back(from: &Location, to: &Location) -> Result<(), String> {
    if from == to {
        return Ok(());
    }
    let Some(backend) = crate::modules::resolve(from) else {
        return Err(tr!("error-no-backend", scheme = from.scheme.as_str()));
    };
    backend
        .rename_noreplace(from, to)
        .await
        .map_err(naming_only_the_file)
}

fn resolve(location: &Location) -> Result<Box<dyn Backend>, String> {
    crate::modules::resolve(location)
        .ok_or_else(|| tr!("error-no-backend", scheme = location.scheme.as_str()))
}

/// The name of `location` for a reason; the log gets the whole path.
fn named(location: &Location) -> String {
    eprintln!("skidbladnir: couldn't undo: {location}");
    name_in_a_reason(&display_name(location))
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
/// regular file under the name can't be told apart, and is treated the same
/// careful way as the one New File made.
async fn take_back_new_file(
    backend: &dyn Backend,
    created: &Location,
    trash_root: Option<&Path>,
) -> Result<Undone, String> {
    let words = naming_only_the_file;
    let entry = backend.metadata(created).await.map_err(words)?;
    if entry.kind != EntryKind::File {
        return Err(tr!("undo-new-replaced", name = named(created)));
    }

    if created.is_local() && backend.caps().contains(Caps::TRASH) {
        let id = move_to_trash(created, trash_root).await.map_err(|err| {
            tr!(
                "undo-new-file-not-trashed",
                name = named(created),
                reason = naming_only_the_file(err)
            )
        })?;
        // Only the wording depends on this look, so it can't lose anything.
        let in_trash = Location::local(id.files_path());
        return Ok(match backend.metadata(&in_trash).await {
            Ok(entry) if entry.size == 0 => Undone::Reverted,
            _ => Undone::KeptInTrash(created.path.file_name().unwrap_or_default().to_owned()),
        });
    }

    if !reads_as_empty(backend, created).await.map_err(words)? {
        return Err(tr!("undo-new-file-changed", name = named(created)));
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
async fn remove_new_folder(backend: &dyn Backend, created: &Location) -> Result<(), String> {
    let entry = backend
        .metadata(created)
        .await
        .map_err(naming_only_the_file)?;
    // `remove` would delete a file or a symlink that took the name.
    if entry.kind != EntryKind::Directory {
        return Err(tr!("undo-new-replaced", name = named(created)));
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
        return Err(tr!("undo-new-folder-not-empty", name = named(created)));
    }
    Err(naming_only_the_file(err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fs::entry::FileEntry;
    use crate::core::vfs::{DirEvent, ReadStream, WriteSink};
    use crate::modules::local::LocalBackend;
    use futures::stream::BoxStream;
    use std::path::PathBuf;
    use std::time::SystemTime;

    // ── tiny temp-dir helpers, matching every other `core::fs::` test
    // module's own copies (see e.g. `core::fs::ops`'s tests for why each
    // file keeps its own rather than sharing one) ───────────────────────

    fn tempdir() -> PathBuf {
        let mut dir = std::env::temp_dir();
        let unique = format!(
            "skidbladnir-undo-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        dir.push(unique);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup(dir: PathBuf) {
        let _ = std::fs::remove_dir_all(dir);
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
        assert_eq!(stack.peek_label(), Some("Created \"b\"".to_owned()));
    }

    // ── UndoEntry::label ─────────────────────────────────────────────────

    #[test]
    fn move_label_names_a_lone_item_but_counts_a_multi_move() {
        let one = UndoEntry::Move {
            pairs: vec![(Location::local("/a/x.txt"), Location::local("/b/x.txt"))],
        };
        assert_eq!(one.label(), "Moved \"x.txt\"");

        let many = UndoEntry::Move {
            pairs: vec![
                (Location::local("/a/x.txt"), Location::local("/b/x.txt")),
                (Location::local("/a/y.txt"), Location::local("/b/y.txt")),
            ],
        };
        assert_eq!(many.label(), "Moved 2 items");
    }

    #[test]
    fn rename_trash_new_labels_name_the_original() {
        let rename = UndoEntry::Rename {
            from: Location::local("/a/old.txt"),
            to: Location::local("/a/new.txt"),
        };
        assert_eq!(rename.label(), "Renamed \"old.txt\"");

        let created = UndoEntry::New {
            created: Location::local("/a/New Folder"),
        };
        assert_eq!(created.label(), "Created \"New Folder\"");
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

        cleanup(dir);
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

        let entry = UndoEntry::Move {
            pairs: vec![
                (
                    Location::local(src_root.join("a.txt")),
                    Location::local(dst_root.join("a.txt")),
                ),
                (
                    Location::local(src_root.join("b.txt")),
                    Location::local(dst_root.join("b.txt")),
                ),
            ],
        };
        apply(entry).await.unwrap();

        assert_eq!(std::fs::read(src_root.join("a.txt")).unwrap(), b"aaa");
        assert_eq!(std::fs::read(src_root.join("b.txt")).unwrap(), b"bbb");
        assert!(!dst_root.join("a.txt").exists());
        assert!(!dst_root.join("b.txt").exists());

        cleanup(src_root);
        cleanup(dst_root);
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
        cleanup(dir);
    }

    #[tokio::test]
    async fn apply_trash_restores_via_the_real_trash_id() {
        let source_dir = tempdir();
        let home_trash = tempdir().join("Trash");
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

        cleanup(source_dir);
        cleanup(home_trash.parent().unwrap().to_path_buf());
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
        cleanup(dir);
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
        cleanup(dir);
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
            UndoEntry::Move {
                pairs: vec![(from, to)],
            },
        ] {
            std::fs::write(&new, b"the renamed file").unwrap();
            std::fs::write(&old, b"a newer file").unwrap();
            let result = apply(entry).await;
            assert_eq!(std::fs::read(&old).unwrap(), b"a newer file");
            assert_eq!(std::fs::read(&new).unwrap(), b"the renamed file");
            let error = result.expect_err("the problem is reported");
            assert!(error.contains("already exists"), "{error}");
        }
        cleanup(dir);
    }

    #[tokio::test]
    async fn undoing_a_move_into_the_same_folder_is_already_done() {
        let dir = tempdir();
        let file = dir.join("f.txt");
        std::fs::write(&file, b"contents").unwrap();
        let here = Location::local(&file);
        let entry = UndoEntry::Move {
            pairs: vec![(here.clone(), here)],
        };
        assert_eq!(apply(entry).await, Ok(Undone::Reverted));
        assert_eq!(std::fs::read(&file).unwrap(), b"contents");
        cleanup(dir);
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
            // Its record is intact too: it restores once the name is free.
            std::fs::rename(&path, dir.join("moved away")).unwrap();
            assert_eq!(
                crate::core::fs::trash::restore(&id).as_ref(),
                Ok(&path),
                "{what}"
            );
            assert_eq!(entry_at(&path), old, "{what}");
            cleanup(dir);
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
        take_back_new_file(backend, &Location::local(path), Some(&trash)).await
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
        cleanup(dir);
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
        cleanup(dir);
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
        cleanup(dir);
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
            assert_eq!(undone, Err(naming_only_the_file(denied.clone())));
            assert!(path.exists(), "no_trash: {no_trash}");
        }
        let backend = Disk {
            read_fails: Some(denied.clone()),
            ..without_trash()
        };
        let undone = take_back(&backend, &path, &dir).await;
        assert_eq!(undone, Err(naming_only_the_file(denied.clone())));
        assert!(path.exists());
        cleanup(dir);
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
                cleanup(dir);
            }
        }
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
        cleanup(dir);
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
        cleanup(dir);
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
                remove_new_folder(&backend, &Location::local(&path)).await,
                Err("the folder “New Folder” isn't empty, so it was left alone".to_owned())
            );
            assert_eq!(std::fs::read(path.join(".hidden")).unwrap(), b"precious");
        }
        cleanup(dir);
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
                remove_new_folder(&backend, &Location::local(&path)).await,
                Err(naming_only_the_file(error))
            );
        }
        cleanup(dir);
    }

    #[tokio::test]
    async fn a_file_under_the_new_folders_name_is_left_alone() {
        let dir = tempdir();
        let path = dir.join("New Folder");
        std::fs::write(&path, b"precious").unwrap();
        let undone = remove_new_folder(&LocalBackend::new(), &Location::local(&path)).await;
        assert_eq!(std::fs::read(&path).ok().as_deref(), Some(&b"precious"[..]));
        assert_eq!(
            undone,
            Err("“New Folder” is no longer what was created, so it was left alone".to_owned())
        );
        cleanup(dir);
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
        cleanup(dir);
    }
}
