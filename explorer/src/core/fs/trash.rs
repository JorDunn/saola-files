//! Freedesktop Trash spec (v1.0) implementation — hand-rolled, local-only.
//! [`trash`] moves a path into the appropriate trash directory (the home
//! trash, or a cross-device `$topdir/.Trash[-uid]` fallback) and writes its
//! `.trashinfo` sidecar; [`restore`] is its exact inverse — see
//! [`TrashId`]'s doc comment, which is also precisely what a future undo
//! stack's "undo a trash-delete" must call. [`list_from`], [`list_disk`]
//! and [`empty`] serve
//! `ui::trashview`; [`delete_permanently`] is the local-only
//! "skip the trash entirely" path Shift+Delete and TRASH-incapable
//! backends fall back to.
//!
//! **Layering note (binding decision, made this stage).** CLAUDE.md's rule
//! is "the app never calls `std::fs` directly outside `src/modules/`" —
//! this file is a second, deliberate exception, the `std::fs` counterpart
//! to `core/thumbs.rs`'s documented `iced` exception. The reasoning is the
//! same shape: the freedesktop Trash spec is inherently a *local
//! filesystem* concept (topdir/mount-point detection via `st_dev`,
//! `.Trash-$uid` sticky-bit validation, `rename(2)` semantics that must
//! never cross a device) that doesn't generalize across `Backend`
//! implementations the way list/read/write do — there is no sane
//! `Backend::trash()` to add to the trait (what would "the freedesktop
//! Trash spec" even mean for an SFTP server?). Rather than force this
//! through `modules/local.rs` (which would make that one file both "the
//! `Backend` impl" and "a spec-compliance module" at once) or invent a
//! fake multi-backend abstraction for a feature only one backend can ever
//! honor, this stays a standalone `core/fs/` module that only ever gets
//! *called* for local locations — checked at the UI call site
//! (`main.rs`'s delete handling, via `Location::is_local()`) before any
//! function here is ever reached. `Caps::TRASH` is what tells the UI a
//! given backend can use it (`modules::local::LocalBackend::caps` claims it
//! as of this stage); this module itself doesn't branch on capabilities at
//! all, because it only ever runs for the one backend that claims it.
//!
//! `DeletionDate=` is local time, as the spec requires. Records written by
//! versions up to 0.2.0 hold UTC and look the same, so they are shown as
//! written.
//!
//! [`list_from`] reads the home trash and [`list_disk`] the trash of one
//! other disk, so each can be read again by itself. This module doesn't know
//! which disks there are: `ui::trashview` is told, and asks for each.

mod disks;

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use jiff::Timestamp;
use jiff::tz::TimeZone;

pub use disks::{DiskTrash, list_disk};

use crate::core::failure::{self, UndoError};
use crate::core::fs::MAX_WALK_DEPTH;
use crate::core::fs::entry::EntryKind;
use crate::core::fs::format::local_zone;
use crate::core::places::{decode_percent, encode_percent};
use crate::core::vfs::{FileId, Location, VfsError};
use crate::modules::local::folder::LocalFolder;
use crate::modules::local::rename_noreplace_blocking;
use crate::tr;

/// Trash-dir subdirectory names, per spec.
const FILES: &str = "files";
const INFO: &str = "info";
const TRASHINFO_SUFFIX: &str = "trashinfo";

/// The folder in a disk's top folder that everybody's trash can be in.
const SHARED: &str = ".Trash";

/// The folder in a disk's top folder that is the trash of `uid` alone.
fn own_name(uid: u32) -> String {
    format!(".Trash-{uid}")
}

/// The sticky bit (`S_ISVTX`), hardcoded rather than pulling in `libc` for
/// one POSIX-standard octal constant — the same "the value is standard,
/// not platform-specific" posture `modules::local`'s own test fixtures
/// already take with raw `0o000`/`0o755` mode literals.
const STICKY_BIT: u32 = 0o1000;

/// Identifies one trashed item well enough to restore it — [`restore`]'s
/// only input, and everything a future undo stack needs to remember about
/// one trash-delete. **Undoing a trash-delete is exactly `restore(&id)` —
/// nothing else to build, no reversed op request, no re-derived path.**
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashId {
    info_path: PathBuf,
    files_path: PathBuf,
    /// `Some(topdir)` for a cross-device `$topdir/.Trash[-uid]` entry
    /// (whose `.trashinfo` `Path=` is topdir-relative, per spec); `None`
    /// for the home trash (whose `Path=` is always absolute).
    topdir: Option<PathBuf>,
    /// Which item it was, so that another one that has the same place by now
    /// is never taken for it. `None` if it couldn't be looked at.
    item: Option<Identity>,
    /// What is still the same after its disk was unplugged and plugged in
    /// again, when `item` need not be.
    lasting: Option<Lasting>,
    /// The `Path=` of its record; `None` without a usable record.
    record_path: Option<PathBuf>,
    /// The `DeletionDate=` of its record ([`date_of`]), for the same
    /// purpose: it differs even when the item is the same one, trashed again.
    deletion_date: Option<String>,
    /// Device and inode of the trash folder it is in; see [`Self::slot`].
    folder: Option<(u64, u64)>,
    /// Which folder `files` led to, through any link: only when that one can
    /// be read again is an item missing from it gone.
    /// Boxed to keep a `TrashId`, which undo entries hold, small.
    items_folder: Option<Box<Identity>>,
    halves: Halves,
}

/// Tells one item from any other. Inode numbers are used again after a
/// delete, often at once; the creation time, where the filesystem keeps one,
/// tells those apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Identity {
    device: u64,
    inode: u64,
    created: Option<SystemTime>,
}

impl Identity {
    /// Looks at `path` itself, never through a symlink.
    fn of(path: &Path) -> io::Result<Self> {
        fs::symlink_metadata(path).map(|meta| Identity::from(&meta))
    }
}

impl From<&fs::Metadata> for Identity {
    fn from(meta: &fs::Metadata) -> Self {
        Identity {
            device: meta.dev(),
            inode: meta.ino(),
            created: meta.created().ok(),
        }
    }
}

/// What an item keeps when its disk is mounted again. FAT and exFAT hand out
/// new inode numbers then, and any disk can get another device number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Lasting {
    kind: fs::FileType,
    size: u64,
    modified: Option<SystemTime>,
}

impl From<&fs::Metadata> for Lasting {
    fn from(meta: &fs::Metadata) -> Self {
        Lasting {
            kind: meta.file_type(),
            size: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

/// Which folder `path` leads to, through any link.
fn followed(path: &Path) -> Option<Identity> {
    fs::metadata(path).ok().map(|meta| Identity::from(&meta))
}

/// A folder of a trash whose changes change what is listed. Two are equal only
/// while they are the same folder, so a watch can be set up again when a
/// folder was removed and made anew.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WatchedFolder {
    pub path: PathBuf,
    identity: Identity,
}

/// The `files` and `info` folders of the trash at `trash` that exist now.
pub fn folders_to_watch(trash: &Path) -> Vec<WatchedFolder> {
    [FILES, INFO]
        .into_iter()
        .filter_map(|half| {
            let path = trash.join(half);
            let meta = fs::metadata(&path).ok().filter(fs::Metadata::is_dir)?;
            Some(WatchedFolder {
                identity: Identity::from(&meta),
                path,
            })
        })
        .collect()
}

/// Which folders `files` and `info` of a trash are; `None` for one that is a
/// link or missing. Records are only removed from the same real folders that
/// were listed, because a link can lead to files that are no trash at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Halves {
    files: Option<(u64, u64)>,
    info: Option<(u64, u64)>,
}

impl Halves {
    fn of(trash: &Path) -> Self {
        Halves {
            files: real_folder(&trash.join(FILES)),
            info: real_folder(&trash.join(INFO)),
        }
    }
}

impl TrashId {
    /// Where the trashed bytes actually live right now. `ui::trashview`
    /// doesn't need this itself (it only ever restores/empties by
    /// `TrashId`), but a future "preview before restoring" affordance
    /// would, so it's exposed rather than kept fully opaque.
    pub fn files_path(&self) -> &Path {
        &self.files_path
    }

    /// The top folder of the disk whose trash it is in; `None` for the home
    /// trash.
    pub fn topdir(&self) -> Option<&Path> {
        self.topdir.as_deref()
    }

    /// The same for one place in the trash however it was reached: a disk
    /// can be mounted at two points. `None` if that can't be told.
    pub fn slot(&self) -> Option<((u64, u64), &OsStr)> {
        Some((self.folder?, self.files_path.file_name()?))
    }

    /// Whether the folder the item was in can be read now. Another disk may
    /// be mounted at the same place, or the one it was on not at all.
    fn can_read_its_folder(&self) -> bool {
        let Some(folder) = self.files_path.parent() else {
            return false;
        };
        self.items_folder.is_some()
            && followed(folder).as_ref() == self.items_folder.as_deref()
            && fs::read_dir(folder).is_ok()
    }

    /// The folder that holds `files` and `info`.
    fn trash_folder(&self) -> &Path {
        let files_dir = self.files_path.parent().unwrap_or(&self.files_path);
        files_dir.parent().unwrap_or(files_dir)
    }
}

/// One row `ui::trashview` renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashedItem {
    pub id: TrashId,
    /// Where it came from — restoring puts it back exactly here. Only its
    /// name inside the trash when no usable record says; restoring that one
    /// is refused.
    pub original_path: PathBuf,
    /// The `.trashinfo`'s raw `DeletionDate=` value: local time,
    /// `YYYY-MM-DDThh:mm:ss`. Display it with
    /// [`format_record_date`](crate::core::fs::format::format_record_date).
    pub deletion_date: String,
    pub kind: EntryKind,
    pub size: u64,
    pub is_symlink: bool,
}

/// One item [`empty`] couldn't delete. It is still in the trash, with its
/// record, so it stays listed and can be restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undeleted {
    /// The name it had before it was trashed, or its name inside the trash
    /// when no record says.
    pub name: OsString,
    pub error: VfsError,
}

// ── Public API ───────────────────────────────────────────────────────────

/// Moves `path` into the trash, never following it if it's itself a
/// symlink — `fs::rename` operates on the link itself, not whatever it
/// points at, so no special-casing is needed to honor "never follow
/// symlinks when trashing". Writes the `.trashinfo` sidecar *before* the
/// move (the spec-recommended ordering): if that fails, nothing has moved
/// yet; if the move fails afterward, the sidecar is rolled back — either
/// way `path` is never left "trashed but untraceable" by a partial
/// failure.
pub fn trash(path: &Path) -> Result<TrashId, VfsError> {
    let home_trash = home_trash_dir().ok_or_else(|| VfsError::Other {
        message: tr!("trash-no-home"),
    })?;
    trash_into(path, &home_trash)
}

/// The exact inverse of [`trash`] — moves the item back to its original
/// location and removes the `.trashinfo` sidecar. Fails without touching
/// anything if:
///
/// - something has taken the old name since, whatever it is
///   ([`VfsError::AlreadyExists`], naming the original location);
/// - the original parent directory no longer exists (nothing to restore
///   into — this module never recreates directories on a caller's behalf,
///   the same "ask, don't assume" posture `core::fs::ops` takes for
///   conflicts);
/// - the original folder is now on another filesystem than the trash
///   ([`VfsError::CrossDevice`]);
/// - what is at its place in the trash is another item by now, or can't be
///   told from another one.
///
/// The sidecar goes last, so a failure between the two steps leaves a
/// restored item and a stale record, never an item without a record.
pub fn restore(id: &TrashId) -> Result<PathBuf, VfsError> {
    try_restore(id).map_err(|refusal| match refusal {
        Refusal::FolderGone(folder) => VfsError::NotFound {
            location: folder.display().to_string(),
        },
        Refusal::Failed(err) => err,
        refusal => VfsError::Other {
            message: refusal.words(id),
        },
    })
}

/// [`restore`] for a person: the error is a phrase that says whether the
/// item is still in the trash. The plain error goes to the log.
pub fn restore_or_explain(id: &TrashId) -> Result<PathBuf, VfsError> {
    restore_or_reason(id).map_err(|why| {
        eprintln!("skidbladnir: couldn't restore: {}", why.log);
        VfsError::Other { message: why.said }
    })
}

/// [`restore_or_explain`] that writes nothing to the log: the caller does,
/// with [`UndoError::log`].
pub(crate) fn restore_or_reason(id: &TrashId) -> Result<PathBuf, UndoError> {
    try_restore(id).map_err(|refusal| UndoError {
        log: format!("{}: {refusal:?}", id.files_path.display()),
        said: refusal.words(id),
    })
}

/// Why an item was not restored. Nothing has been touched.
#[derive(Debug)]
enum Refusal {
    /// The item is no longer in the trash.
    Gone,
    /// The trash folder itself is not there: its disk was unplugged.
    DiskAway,
    /// The folder it was in can't be read, or another one has its place, so
    /// it can't be told whether the item is gone.
    NotThere,
    /// Another item is certainly in its place.
    Replaced,
    /// Something is in its place, and nothing proves which item it is.
    Unsure,
    /// No usable record says where it came from.
    NoRecord,
    /// The folder it came from does not exist any more.
    FolderGone(PathBuf),
    Failed(VfsError),
}

impl Refusal {
    fn words(&self, id: &TrashId) -> String {
        let name = |path: &Path| match path.file_name() {
            Some(name) => failure::name_in_a_reason(&name.to_string_lossy()),
            None => path.display().to_string(),
        };
        let reason = match self {
            Refusal::Gone => return tr!("trash-item-gone"),
            Refusal::DiskAway => return tr!("trash-disk-away"),
            Refusal::NotThere => return tr!("trash-not-there"),
            Refusal::Replaced => return tr!("trash-item-replaced"),
            Refusal::Unsure => return tr!("trash-item-unsure"),
            Refusal::NoRecord => tr!("trash-kept-no-record"),
            Refusal::FolderGone(folder) => tr!("trash-kept-folder-gone", folder = name(folder)),
            Refusal::Failed(VfsError::AlreadyExists { location }) => {
                tr!("trash-kept-name-taken", name = name(Path::new(location)))
            }
            Refusal::Failed(err) => failure::reason_words(err),
        };
        // Only claimed when it is so.
        if look(id).is_ok_and(|found| found.is_the_item(id)) {
            tr!("trash-kept", reason = reason)
        } else {
            reason
        }
    }
}

/// What is at an item's place in the trash now.
struct Found {
    identity: Identity,
    lasting: Lasting,
    record: Result<TrashInfo, VfsError>,
}

fn look(id: &TrashId) -> Result<Found, Refusal> {
    let meta = match fs::symlink_metadata(&id.files_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(if is_absent(id.trash_folder()) {
                Refusal::DiskAway
            } else if id.can_read_its_folder() {
                Refusal::Gone
            } else {
                Refusal::NotThere
            });
        }
        Err(err) => return Err(Refusal::Failed(path_err(&id.files_path, err))),
    };
    if id.topdir.is_some() {
        // As for the listing: nothing on another disk may point elsewhere.
        let trash = id.trash_folder();
        for folder in [trash.to_path_buf(), trash.join(FILES), trash.join(INFO)] {
            if !is_absent(&folder) && real_folder(&folder).is_none() {
                return Err(Refusal::Failed(not_a_folder(&folder)));
            }
        }
    }
    Ok(Found {
        identity: Identity::from(&meta),
        lasting: Lasting::from(&meta),
        record: read_record(&id.info_path),
    })
}

impl Found {
    fn is_identical(&self, id: &TrashId) -> bool {
        id.item == Some(self.identity)
    }

    fn has_same_date(&self, id: &TrashId) -> bool {
        date_of(&self.record) == id.deletion_date
    }

    /// Whether there is a usable record, and it says what the old one said.
    fn has_same_record(&self, id: &TrashId) -> bool {
        let path = self.record.as_ref().ok().map(|record| &record.path);
        path.is_some() && path == id.record_path.as_ref() && self.has_same_date(id)
    }

    /// Whether this is certainly the item `id` stands for, whatever its
    /// record says now: the very same file or, after the disk was mounted
    /// again, one that agrees in everything that lasts.
    fn is_the_item(&self, id: &TrashId) -> bool {
        self.is_identical(id)
            || (id.lasting == Some(self.lasting)
                && self.lasting.modified.is_some()
                && self.has_same_record(id))
    }

    /// Whether this is certainly another item. An item never becomes another
    /// kind of thing. A new creation time alone proves little (a disk
    /// restored from a backup has them), and so does a new record alone (the
    /// same item, trashed again).
    fn is_another_item(&self, id: &TrashId) -> bool {
        let created = |item: Identity| item.created;
        let new_file = match (id.item.and_then(created), self.identity.created) {
            (Some(then), Some(now)) => then != now,
            _ => false,
        };
        !self.is_identical(id)
            && (id
                .lasting
                .is_some_and(|then| then.kind != self.lasting.kind)
                || (new_file && self.record.is_ok() && !self.has_same_record(id)))
    }
}

/// The record of the item `id` stands for, if that is what is at its place.
fn find_item(id: &TrashId) -> Result<TrashInfo, Refusal> {
    let found = look(id)?;
    if found.has_same_date(id) && found.is_the_item(id) {
        return found.record.map_err(|_| Refusal::NoRecord);
    }
    if found.is_another_item(id) {
        return Err(Refusal::Replaced);
    }
    Err(match found.record {
        Ok(_) => Refusal::Unsure,
        Err(VfsError::NotFound { .. }) => Refusal::NoRecord,
        Err(err) => Refusal::Failed(err),
    })
}

fn try_restore(id: &TrashId) -> Result<PathBuf, Refusal> {
    // Looked at before the record is read, so that the record is removed from
    // the folder it was read in. The one from the listing would be out of
    // date after a remount.
    let info_folder = Halves::of(id.trash_folder()).info;
    let record = find_item(id)?;
    let original = original_location(record.path, id.topdir.as_deref()).ok_or(Refusal::NoRecord)?;
    if let Some(parent) = original.parent()
        && let Err(err) = fs::metadata(parent)
    {
        return Err(match err.kind() {
            io::ErrorKind::NotFound => Refusal::FolderGone(parent.to_path_buf()),
            _ => Refusal::Failed(path_err(parent, err)),
        });
    }

    move_noreplace(&id.files_path, &original).map_err(Refusal::Failed)?;
    // The item is safely back: an orphaned `.trashinfo` is cosmetic clutter,
    // not a lost file, so a failure here doesn't fail the restore.
    remove_record(&id.info_path, info_folder, &mut |_| {});
    Ok(original)
}

/// Where the item of a record with `Path=path` came from. `None` when it
/// can't be used: an absolute path is required in the home trash, and one
/// that stays below the top folder on another disk, which may have been
/// written by anybody.
fn original_location(path: PathBuf, topdir: Option<&Path>) -> Option<PathBuf> {
    let Some(topdir) = topdir else {
        return path.is_absolute().then_some(path);
    };
    let stays_below = path.file_name().is_some()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    stays_below.then(|| topdir.join(path))
}

/// Removes `path` and everything in it without ever following a symlink — the
/// local-only "skip the trash" path for Shift+Delete and for any backend
/// `Caps::TRASH` doesn't cover (today, only the local backend claims it —
/// see the module doc comment).
pub fn delete_permanently(path: &Path) -> Result<(), VfsError> {
    remove_path_never_following_symlinks(path)
}

// ── Testable cores (env-free — see each public wrapper above) ─────────────

/// [`trash`] with the home trash given. Not private: `core::fs::undo`'s own
/// temp-dir tests and the app's Trash view tests reuse
/// this exact testable core to produce a real `TrashId` to restore
/// (Stage 10) — the alternative would be touching the real `$HOME` trash
/// via the public [`trash`] wrapper, which CLAUDE.md's "never
/// `std::env::set_var` in a test" rule rules out redirecting.
pub fn trash_into(path: &Path, home_trash: &Path) -> Result<TrashId, VfsError> {
    trash_to(path, resolve_trash_target(path, home_trash)?, local_zone())
}

/// [`trash_into`] once the trash directory is known, so a test can play
/// another disk's trash.
fn trash_to(path: &Path, target: TrashTarget, zone: &TimeZone) -> Result<TrashId, VfsError> {
    let name = path.file_name().ok_or_else(|| VfsError::Other {
        message: tr!("trash-no-file-name", path = path.display().to_string()),
    })?;
    let path_field_source: &Path = match &target.topdir {
        Some(topdir) => path.strip_prefix(topdir).unwrap_or(path),
        None => path,
    };
    let encoded_path = encode_percent(path_field_source.as_os_str().as_bytes());
    let deletion_date = deletion_date_in(SystemTime::now(), zone);
    let contents = format!("[Trash Info]\nPath={encoded_path}\nDeletionDate={deletion_date}\n");
    let (files_path, info_path) = in_free_slot(&target, name, |files_path, info_path| {
        move_into_slot(path, files_path, info_path, &contents)
    })?;

    // Looked at in the trash, where nothing swaps it for another file.
    let meta = fs::symlink_metadata(&files_path).ok();
    let mut id = TrashId {
        item: meta.as_ref().map(Identity::from),
        lasting: meta.as_ref().map(Lasting::from),
        record_path: Some(path_field_source.to_path_buf()),
        deletion_date: Some(deletion_date),
        folder: None,
        items_folder: None,
        halves: Halves {
            files: None,
            info: None,
        },
        info_path,
        files_path,
        topdir: target.topdir,
    };
    id.folder = folder_identity(id.trash_folder());
    id.items_folder = id.files_path.parent().and_then(followed).map(Box::new);
    id.halves = Halves::of(id.trash_folder());
    Ok(id)
}

/// Calls `take` with a free place in `target` and returns that place. Another
/// program may take it after the look; the next free name is tried then.
fn in_free_slot(
    target: &TrashTarget,
    name: &OsStr,
    mut take: impl FnMut(&Path, &Path) -> Result<(), VfsError>,
) -> Result<(PathBuf, PathBuf), VfsError> {
    let mut attempts = 0;
    loop {
        let (files_path, info_path) = pick_unique_slot(&target.files_dir, &target.info_dir, name)?;
        match take(&files_path, &info_path) {
            Ok(()) => return Ok((files_path, info_path)),
            Err(VfsError::AlreadyExists { .. }) if attempts < 100 => attempts += 1,
            Err(err) => return Err(err),
        }
    }
}

/// Writes the record, then moves `path` to `files_path`. If the move fails
/// the record is taken back; see [`trash`] for why this ordering keeps a
/// failed trash a true no-op.
fn move_into_slot(
    path: &Path,
    files_path: &Path,
    info_path: &Path,
    contents: &str,
) -> Result<(), VfsError> {
    let record = write_new_file(info_path, contents.as_bytes());
    let record = record.map_err(|err| path_err(info_path, err))?;
    if let Err(err) = move_noreplace(path, files_path) {
        // Only the file just written, not what may have its name by now.
        if Identity::of(info_path).is_ok_and(|now| now == record) {
            let _ = fs::remove_file(info_path);
        }
        return Err(err);
    }
    Ok(())
}

/// Every move into or out of the trash: the local backend's no-replace
/// rename (its guarantees, and the filesystems where they are weaker, are
/// on `Backend::rename_noreplace`). Called directly rather than through the
/// async trait because everything here is blocking code.
fn move_noreplace(from: &Path, to: &Path) -> Result<(), VfsError> {
    rename_noreplace_blocking(&Location::local(from), &Location::local(to))
}

/// What the home trash at `home_trash` holds; nothing when it doesn't exist.
/// An item whose record is missing or unusable is listed under its name in
/// the trash, because emptying removes exactly what the list shows.
pub fn list_from(home_trash: &Path) -> Result<Vec<TrashedItem>, VfsError> {
    list_folder(home_trash, None)
}

/// [`list_from`] for any trash folder; `topdir` as in [`TrashId`].
fn list_folder(trash: &Path, topdir: Option<&Path>) -> Result<Vec<TrashedItem>, VfsError> {
    let (files_dir, info_dir) = (trash.join(FILES), trash.join(INFO));
    // `files/` before `info/`: a record is written before its item arrives,
    // so every item found here has its record found too.
    let names = names_in(&files_dir)?;
    // A link to a disk that isn't mounted, say, as `files` or as the whole
    // trash. Not the same as empty.
    let leads_nowhere = |path: &&Path| !is_absent(path) && fs::metadata(path).is_err();
    if names.is_empty()
        && let Some(lost) = [trash, &files_dir].into_iter().find(leads_nowhere)
    {
        return Err(VfsError::NotFound {
            location: lost.display().to_string(),
        });
    }
    names_in(&info_dir)?;

    let (folder, halves) = (folder_identity(trash), Halves::of(trash));
    let items_folder = followed(&files_dir).map(Box::new);
    let mut items = Vec::new();
    let mut unread = None;
    for name in names {
        let files_path = files_dir.join(&name);
        let meta = match fs::symlink_metadata(&files_path) {
            Ok(meta) => meta,
            // Restored or deleted since the names were read.
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                eprintln!("skidbladnir: {} in the trash: {err}", files_path.display());
                unread = Some(path_err(&files_path, err));
                continue;
            }
        };
        let mut record = name.clone();
        record.push(".");
        record.push(TRASHINFO_SUFFIX);
        let info_path = info_dir.join(record);
        let record = read_record(&info_path);
        let deletion_date = date_of(&record);
        let record_path = record.as_ref().ok().map(|info| info.path.clone());
        let original_path = record
            .ok()
            .and_then(|info| original_location(info.path, topdir))
            .unwrap_or_else(|| {
                eprintln!(
                    "skidbladnir: no usable trash record at {}",
                    info_path.display()
                );
                PathBuf::from(&name)
            });
        items.push(TrashedItem {
            original_path,
            deletion_date: deletion_date.clone().unwrap_or_default(),
            kind: kind_from_metadata(&meta),
            size: meta.len(),
            is_symlink: meta.file_type().is_symlink(),
            id: TrashId {
                info_path,
                files_path,
                topdir: topdir.map(Path::to_path_buf),
                item: Some(Identity::from(&meta)),
                lasting: Some(Lasting::from(&meta)),
                record_path,
                deletion_date,
                folder,
                items_folder: items_folder.clone(),
                halves,
            },
        });
    }
    match unread {
        // Not the same as an empty trash.
        Some(err) if items.is_empty() => Err(err),
        _ => Ok(items),
    }
}

/// Deletes exactly `items`, and returns the ones that couldn't be deleted.
/// Each is looked at again first: one that may have been replaced since it was
/// listed is not ours to delete, and is returned too. One that is gone needs
/// no word. One stubborn item doesn't stop the rest, and it keeps its record.
/// Never follows a symlinked trash entry (see
/// [`remove_path_never_following_symlinks`]).
///
/// Records left without an item are cleared from the same trash folders, and
/// from the one at `home_trash` in any case.
pub fn empty(home_trash: Option<&Path>, items: Vec<TrashedItem>) -> Vec<Undeleted> {
    empty_watched(home_trash, items, &mut |_| {})
}

/// A point in the removal of a trashed item where [`empty_watched`] lets a
/// test change the disk, or make a read fail.
// Outside the tests nothing reads what the steps carry.
#[cfg_attr(not(test), expect(dead_code))]
enum Step<'a> {
    /// The item at this path was looked at, and is the listed one. Its folder
    /// is not held open yet.
    Looked(&'a Path),
    /// This file, link or emptied folder goes next.
    Removing(&'a Path),
    /// The folder at this path was read; the error, if it couldn't be read to
    /// the end.
    Listed(&'a Path, &'a mut Option<VfsError>),
    /// The folder of this record is held open and is the listed one. The
    /// record goes next.
    Record(&'a Path),
}

type Watch<'w> = dyn FnMut(Step<'_>) + 'w;

/// [`empty`], telling `watch` each [`Step`].
fn empty_watched(
    home_trash: Option<&Path>,
    items: Vec<TrashedItem>,
    watch: &mut Watch<'_>,
) -> Vec<Undeleted> {
    let mut folders: Vec<(PathBuf, Halves)> = Vec::new();
    let mut undeleted = Vec::new();
    for item in items {
        let folder = item.id.trash_folder();
        if !folders.iter().any(|(known, _)| known == folder) {
            folders.push((folder.to_path_buf(), item.id.halves));
        }
        if let Err(error) = delete_listed(&item.id, watch) {
            eprintln!(
                "skidbladnir: couldn't remove {} while emptying the trash: {error}",
                item.id.files_path.display()
            );
            let name = item.original_path.file_name();
            undeleted.push(Undeleted {
                name: name.unwrap_or_default().to_owned(),
                error,
            });
        }
    }
    // Without an item there is no listing to compare the home trash with.
    if let Some(home) = home_trash
        && !folders.iter().any(|(known, _)| known == home)
    {
        folders.push((home.to_path_buf(), Halves::of(home)));
    }
    for (folder, halves) in folders {
        remove_leftover_records(&folder, halves);
    }
    undeleted
}

/// Deletes one item, then its record: until the record is gone no other
/// program can take the name, and a failure leaves the item listed.
///
/// Stricter than [`restore`]: a delete can't be taken back, so only the very
/// same file will do, not one that agrees in everything that lasts.
fn delete_listed(id: &TrashId, watch: &mut Watch<'_>) -> Result<(), VfsError> {
    let refused = |message| Err(VfsError::Other { message });
    // It walks the whole item, so it comes before the look: little time should
    // pass between that and the removal.
    check_limits(&id.files_path)?;
    match look(id) {
        Ok(found) if found.is_identical(id) && found.has_same_date(id) => {}
        Ok(_) => return refused(tr!("trash-changed-since-listed")),
        Err(Refusal::Failed(err)) => return Err(err),
        Err(Refusal::Gone) => return Ok(()),
        Err(refusal) => {
            return Err(VfsError::Other {
                message: refusal.words(id),
            });
        }
    }
    watch(Step::Looked(&id.files_path));
    let removed = match hold_item(&id.files_path) {
        // The look above went by path. Only what is the listed item in the
        // folder now held open is removed.
        Ok((folder, name)) => match folder.stat(&name) {
            Ok(meta) if id.item == Some(Identity::from(&meta)) => remove_in(&folder, &name, watch),
            Ok(_) => return refused(tr!("trash-changed-since-listed")),
            Err(err) => Err(err),
        },
        Err(err) => Err(err),
    };
    if let Err(err) = removed {
        if matches!(look(id), Err(Refusal::Gone)) {
            return Ok(()); // someone else took it out, and its record is theirs
        }
        return Err(err);
    }
    if id.deletion_date.is_some() {
        remove_record(&id.info_path, id.halves.info, watch);
    }
    Ok(())
}

/// The names in `dir`; none when it doesn't exist (nothing trashed yet).
fn names_in(dir: &Path) -> Result<Vec<OsString>, VfsError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(path_err(dir, err)),
    };
    entries
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<_>>()
        .map_err(|err| path_err(dir, err))
}

/// Device and inode of a trash folder: the same one reached by another path,
/// or another one at the same path.
fn folder_identity(trash: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(trash).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// Device and inode of `path` if it is a folder itself, and not a link to one.
fn real_folder(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

/// How old a record without an item must be before [`empty`] removes it. A
/// trashing program writes the record first and may then need a long
/// time to copy the item in from another disk, so a younger one may belong
/// to an item that is still on its way.
const STALE_RECORD_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Removes old records without an item from the trash folder `trash`.
///
/// Only when `files` and `info` are still the real folders `listed`: another
/// disk may be mounted there by now. A link can lead to a disk that isn't
/// mounted, and then every item seems to be missing while its record is all
/// that says where it came from.
fn remove_leftover_records(trash: &Path, listed: Halves) {
    let files_dir = trash.join(FILES);
    let has_files = || listed.files.is_some() && real_folder(&files_dir) == listed.files;
    if !has_files() || fs::read_dir(&files_dir).is_err() {
        return;
    }
    let info_dir = trash.join(INFO);
    for record in names_in(&info_dir).unwrap_or_default() {
        let info_path = info_dir.join(&record);
        let item = files_dir.join(Path::new(&record).file_stem().unwrap_or(&record));
        // Looked at last: the whole disk can go away at any moment.
        if is_stale(&info_path) && is_absent(&item) && has_files() {
            remove_record(&info_path, listed.info, &mut |_| {});
        }
    }
}

/// Removes the record at `info_path`, if the folder it is in is still the
/// real folder `info`; `None` is a link, and nothing behind one is removed.
/// Nothing but a file named like a record is touched. The item is already
/// gone, so a failure is only clutter and is logged, not reported.
fn remove_record(info_path: &Path, info: Option<(u64, u64)>, watch: &mut Watch<'_>) {
    let is_record = info_path.extension() == Some(OsStr::new(TRASHINFO_SUFFIX));
    // Held open, so that the folder looked at is the one removed from.
    let folder = info_path
        .parent()
        .and_then(|dir| LocalFolder::open_real(dir).ok());
    let folder_now = folder
        .as_ref()
        .and_then(|folder| folder.id().ok())
        .map(|id| (id.device, id.inode));
    let (Some(folder), Some(name), true) = (folder, info_path.file_name(), is_record) else {
        eprintln!("skidbladnir: left {} alone", info_path.display());
        return;
    };
    if info.is_none() || folder_now != info {
        eprintln!("skidbladnir: left {} alone", info_path.display());
        return;
    }
    watch(Step::Record(info_path));
    if let Err(err) = folder.remove_file(name) {
        eprintln!(
            "skidbladnir: couldn't remove the trash record {}: {err}",
            info_path.display()
        );
    }
}

/// Whether there is certainly nothing at `path`, not even a dangling link.
fn is_absent(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(err) if err.kind() == io::ErrorKind::NotFound)
}

/// Whether `info_path` is older than [`STALE_RECORD_AGE`]. When in doubt
/// (unreadable, or dated in the future) it is not.
fn is_stale(info_path: &Path) -> bool {
    fs::symlink_metadata(info_path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age > STALE_RECORD_AGE)
}

/// The longest record that is read. A path has at most 4096 bytes, which is
/// three times as many characters when all of them are escaped.
const MAX_RECORD: u64 = 64 * 1024;

/// Reads the record at `info_path`. Only a regular file is opened: opening a
/// named pipe would wait for ever. One longer than [`MAX_RECORD`] can't be
/// used, and is not read to its end.
fn read_record(info_path: &Path) -> Result<TrashInfo, VfsError> {
    let failed = |err| path_err(info_path, err);
    let bad = || VfsError::Other {
        message: tr!("trash-bad-record", path = info_path.display().to_string()),
    };
    if !fs::symlink_metadata(info_path).map_err(failed)?.is_file() {
        return Err(bad());
    }
    let mut contents = Vec::new();
    let file = fs::File::open(info_path).map_err(failed)?;
    file.take(MAX_RECORD + 1)
        .read_to_end(&mut contents)
        .map_err(failed)?;
    if contents.len() as u64 > MAX_RECORD {
        return Err(bad());
    }
    let contents = String::from_utf8(contents).map_err(|_| bad())?;
    TrashInfo::parse(&contents).ok_or_else(bad)
}

/// The `DeletionDate=` of what [`read_record`] returned: empty when the
/// record has none or can't be used, `None` when there is no record.
fn date_of(record: &Result<TrashInfo, VfsError>) -> Option<String> {
    match record {
        Ok(info) => Some(info.deletion_date.clone()),
        Err(VfsError::NotFound { .. }) => None,
        Err(_) => Some(String::new()),
    }
}

// ── Trash-directory resolution (home vs. cross-device topdir) ─────────────

/// A resolved trash directory pair, ready to receive an item.
struct TrashTarget {
    files_dir: PathBuf,
    info_dir: PathBuf,
    topdir: Option<PathBuf>,
}

/// Picks (and ensures exist) the trash directory `path` should go into,
/// per the spec's fallback chain: `home_trash` if `path` lives on the same
/// device as it, else [`resolve_topdir_trash`]'s `$topdir/.Trash[-uid]`
/// chain. A read-only mount where nothing can be created surfaces as a
/// plain [`VfsError`] naming permanent delete as the alternative — the
/// "fail with wording offering permanent delete" behavior the stage calls
/// for; actually falling back to [`delete_permanently`] is the UI's
/// decision, not this function's.
fn resolve_trash_target(path: &Path, home_trash: &Path) -> Result<TrashTarget, VfsError> {
    let item_dev = dev_of(path).map_err(|err| path_err(path, err))?;
    // The home trash directory itself may not exist yet — fall back to its
    // parent (`$XDG_DATA_HOME`, which almost always does) purely to learn
    // which device it would land on.
    let home_dev = dev_of(home_trash)
        .or_else(|_| dev_of(home_trash.parent().unwrap_or(home_trash)))
        .ok();

    if home_dev == Some(item_dev) {
        let files_dir = home_trash.join(FILES);
        let info_dir = home_trash.join(INFO);
        create_trash_subdirs(&files_dir, &info_dir)?;
        return Ok(TrashTarget {
            files_dir,
            info_dir,
            topdir: None,
        });
    }

    let topdir = find_topdir(path);
    resolve_topdir_trash(&topdir, &Account::current()?)
}

/// The cross-device half of [`resolve_trash_target`], factored out purely
/// so it's unit-testable against a real temp directory standing in for
/// `topdir` — genuinely triggering the *device-comparison* decision above
/// needs two real filesystems, which isn't something a unit test can fake,
/// but everything this function does (sticky-bit/symlink validation,
/// falling back to `.Trash-$uid`) is our own logic over an ordinary
/// directory and is exactly what the stage's "topdir fallback" test
/// exercises.
fn resolve_topdir_trash(topdir: &Path, account: &Account) -> Result<TrashTarget, VfsError> {
    let ready = |trash: &Path| -> Result<TrashTarget, VfsError> {
        let owner = account.make_or_accept(trash)?;
        let (files_dir, info_dir) = (trash.join(FILES), trash.join(INFO));
        for half in [&files_dir, &info_dir] {
            make_private_folder(half)?;
            account.check_half(half, owner)?;
        }
        Ok(TrashTarget {
            files_dir,
            info_dir,
            topdir: Some(topdir.to_path_buf()),
        })
    };
    let shared = topdir.join(SHARED);
    if is_valid_shared_trash(&shared) {
        let trash = shared.join(account.uid.to_string());
        match ready(&trash) {
            Ok(target) => return Ok(target),
            Err(err) => eprintln!("skidbladnir: {} is not used: {err}", trash.display()),
        }
    }
    ready(&topdir.join(own_name(account.uid))).map_err(|err| VfsError::Other {
        message: tr!(
            "trash-no-directory",
            path = topdir.display().to_string(),
            reason = err.to_string()
        ),
    })
}

/// `$topdir/.Trash` must exist, be a real directory (never a symlink — the
/// spec: "must not be a symbolic link"), and have the sticky bit set, or
/// it's untrusted (any user on a shared mount could otherwise point it at
/// an arbitrary directory) and the spec says to skip straight to
/// `.Trash-$uid`.
fn is_valid_shared_trash(shared: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(shared) else {
        return false;
    };
    meta.is_dir() && (meta.mode() & STICKY_BIT != 0)
}

/// Whose trash is looked for on another disk.
///
/// A trash folder there has to belong to this account: on a shared disk
/// anybody can make a folder with its name and read what is put into it. But
/// some disks give every file the same owner (FAT, exFAT, some network
/// folders), and then the owner says nothing. What tells the two apart is a
/// file this app makes in the folder: if it gets the folder's owner too, the
/// folder is accepted. The listing and the trashing ask the same, so nothing
/// is put where it isn't shown.
struct Account {
    uid: u32,
    /// [`owner_of_a_new_file`], which a test replaces: it can't make files
    /// that belong to somebody else.
    owner_of_new: fn(&Path) -> io::Result<u32>,
}

impl Account {
    fn current() -> Result<Self, VfsError> {
        Ok(Account {
            uid: current_uid()?,
            owner_of_new: owner_of_a_new_file,
        })
    }

    /// The owner of the trash folder `trash`, if it can be used: a real
    /// folder, never a link, that is this account's as described above.
    fn accept(&self, trash: &Path) -> Result<u32, VfsError> {
        let meta = fs::symlink_metadata(trash).map_err(|err| path_err(trash, err))?;
        if !meta.is_dir() {
            return Err(not_a_folder(trash));
        }
        let owner = meta.uid();
        if owner == self.uid || (self.owner_of_new)(trash).is_ok_and(|new| new == owner) {
            return Ok(owner);
        }
        Err(VfsError::Other {
            message: tr!("trash-not-yours", path = trash.display().to_string()),
        })
    }

    /// [`Self::accept`], after making `trash` if it isn't there. One just
    /// made is taken back if it can't be used: it wouldn't be listed either.
    fn make_or_accept(&self, trash: &Path) -> Result<u32, VfsError> {
        let made = make_private_folder(trash)?;
        let accepted = self.accept(trash);
        if made && accepted.is_err() {
            let _ = fs::remove_dir(trash);
        }
        accepted
    }

    /// Whether `half`, the `files` or `info` of a trash folder accepted with
    /// `owner`, can be used too.
    fn check_half(&self, half: &Path, owner: u32) -> Result<(), VfsError> {
        let meta = fs::symlink_metadata(half).map_err(|err| path_err(half, err))?;
        if !meta.is_dir() {
            return Err(not_a_folder(half));
        }
        if meta.uid() != self.uid && meta.uid() != owner {
            return Err(VfsError::Other {
                message: tr!("trash-not-yours", path = half.display().to_string()),
            });
        }
        Ok(())
    }
}

/// Which owner the disk gives to a file made in `dir`. The file is removed
/// again at once.
fn owner_of_a_new_file(dir: &Path) -> io::Result<u32> {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let path = dir.join(format!(
        ".skidbladnir-{}-{}",
        std::process::id(),
        now.unwrap_or_default().as_nanos()
    ));
    write_new_file(&path, b"")?;
    let owner = fs::symlink_metadata(&path).map(|meta| meta.uid());
    fs::remove_file(&path)?;
    owner
}

/// Makes `dir` for this account alone; `false` if there is something already.
fn make_private_folder(dir: &Path) -> Result<bool, VfsError> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(path_err(dir, err)),
    }
}

fn not_a_folder(path: &Path) -> VfsError {
    VfsError::Other {
        message: tr!("trash-not-a-directory", path = path.display().to_string()),
    }
}

fn create_trash_subdirs(files_dir: &Path, info_dir: &Path) -> Result<(), VfsError> {
    for dir in [files_dir, info_dir] {
        fs::create_dir_all(dir).map_err(|err| path_err(dir, err))?;
    }
    Ok(())
}

/// A unique `(files/name, info/name.trashinfo)` pair for `base`: `base`
/// itself if free, else `base.2`, `base.3`, … — the exact numbering
/// doesn't matter for spec compliance (restore reads the *original* name
/// back out of `Path=`, never this on-disk name), only uniqueness does.
/// Bounded at 1000 attempts, the same "vanishingly unlikely, still has to
/// return something" ceiling `core::fs::ops::unique_rename_dest`/
/// `ui::dirview::rename::free_names` already use.
///
/// Looks without following symlinks: `Path::exists` calls a dangling link
/// free. A path that can't be looked at counts as free too, because the
/// steps that use the slot never replace anything and report the real error
/// (a name too long for its `.trashinfo`, say).
fn pick_unique_slot(
    files_dir: &Path,
    info_dir: &Path,
    base: &OsStr,
) -> Result<(PathBuf, PathBuf), VfsError> {
    for n in 0..1000u32 {
        let mut candidate = base.to_os_string();
        if n > 0 {
            candidate.push(format!(".{n}"));
        }
        let files_path = files_dir.join(&candidate);
        let mut info_name = candidate;
        info_name.push(".");
        info_name.push(TRASHINFO_SUFFIX);
        let info_path = info_dir.join(info_name);
        let taken = |path: &Path| fs::symlink_metadata(path).is_ok();
        if !taken(&files_path) && !taken(&info_path) {
            return Ok((files_path, info_path));
        }
    }
    Err(VfsError::Other {
        message: tr!("trash-no-free-slot", name = base.to_string_lossy()),
    })
}

/// Writes a file that must not exist yet, and returns which one it is.
fn write_new_file(path: &Path, contents: &[u8]) -> io::Result<Identity> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(contents)?;
    file.metadata().map(|meta| Identity::from(&meta))
}

/// Removes `path` and everything in it, without ever following a symlink
/// inside it: a directory is entered, anything else is unlinked, links
/// included. The folder that holds `path` is opened first, and every folder
/// below from the one that holds it ([`remove_in`]), so that swapping a part
/// of the path for a link during the removal sends nothing elsewhere. A link
/// that is on the way to `path` before it starts is followed, as any path is.
///
/// A tree beyond the limits ([`check_limits`]) is refused while it is still
/// whole.
fn remove_path_never_following_symlinks(path: &Path) -> Result<(), VfsError> {
    let (folder, name) = hold_item(path)?;
    check_limits(path)?;
    remove_in(&folder, &name, &mut |_| {})
}

/// The folder that holds `path`, held open, and the name of `path` in it.
fn hold_item(path: &Path) -> Result<(LocalFolder, OsString), VfsError> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok((LocalFolder::open(parent)?, name.to_os_string())),
        // The top of a filesystem is never removed.
        _ => Err(path_err(path, io::ErrorKind::PermissionDenied.into())),
    }
}

/// A folder [`remove_in`] is inside.
struct Emptying {
    /// `None` once closed to save a file descriptor.
    folder: Option<LocalFolder>,
    /// To know it again after closing it.
    id: FileId,
    name: OsString,
    /// What is still to be removed from it.
    rest: Vec<OsString>,
}

/// Removes the item `top` in `base` and everything in it, stopping at the
/// first failure. Never through a link, and every removal is in an open
/// folder. Only the folder being emptied and the one that holds it stay open,
/// besides `base`: further up is opened again as `..`, and the removal stops
/// if that is another folder than it was (the one left was moved).
///
/// A list instead of a function that calls itself, so depth costs memory and
/// not stack.
fn remove_in(base: &LocalFolder, top: &OsStr, watch: &mut Watch<'_>) -> Result<(), VfsError> {
    let mut open: Vec<Emptying> = Vec::new();
    let mut next = Some(top.to_os_string());
    loop {
        let holder = match open.last() {
            Some(level) => level.folder.as_ref().ok_or_else(folder_moved)?,
            None => base,
        };
        if let Some(name) = next.take() {
            if !holder.stat(&name)?.is_dir() {
                watch(Step::Removing(&holder.location().path.join(&name)));
                holder.remove_file(&name)?;
            } else if open.len() >= MAX_WALK_DEPTH {
                return Err(VfsError::TooDeep); // it grew since the check
            } else {
                let folder = holder.enter(&name)?;
                let id = folder.id()?;
                let (rest, mut unread) = folder.names()?;
                watch(Step::Listed(&folder.location().path, &mut unread));
                // Nothing in a folder that wasn't read completely is removed.
                if let Some(err) = unread {
                    return Err(err);
                }
                open.push(Emptying {
                    folder: Some(folder),
                    id,
                    name,
                    rest,
                });
                if let Some(far) = open.len().checked_sub(3)
                    && let Some(level) = open.get_mut(far)
                {
                    level.folder = None;
                }
            }
            continue;
        }

        let Some(level) = open.last_mut() else {
            return Ok(()); // `top` was not a folder, or is gone by now
        };
        if let Some(name) = level.rest.pop() {
            next = Some(name);
        } else if let Some(done) = open.pop() {
            let holder = match open.last_mut() {
                Some(level) => {
                    if level.folder.is_none()
                        && let Some(left) = &done.folder
                    {
                        let above = left.parent()?;
                        if above.id()? != level.id {
                            return Err(folder_moved());
                        }
                        level.folder = Some(above);
                    }
                    level.folder.as_ref().ok_or_else(folder_moved)?
                }
                None => base,
            };
            watch(Step::Removing(&holder.location().path.join(&done.name)));
            holder.remove(&done.name)?;
        }
    }
}

fn folder_moved() -> VfsError {
    VfsError::Other {
        message: tr!("error-folder-moved"),
    }
}

/// Whether everything under `path` can be reached: no folder deeper than
/// [`MAX_WALK_DEPTH`], no path too long for the system. Anything else that is
/// wrong is left for the removal to report.
fn check_limits(path: &Path) -> Result<(), VfsError> {
    let mut pending = vec![(path.to_path_buf(), 0)];
    while let Some((path, depth)) = pending.pop() {
        let entries = match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_dir() => continue,
            Ok(_) if depth >= MAX_WALK_DEPTH => return Err(VfsError::TooDeep),
            Ok(_) => fs::read_dir(&path),
            Err(err) => Err(err),
        };
        match entries {
            Ok(entries) => {
                pending.extend(entries.flatten().map(|entry| (entry.path(), depth + 1)));
            }
            Err(err) if err.kind() == io::ErrorKind::InvalidFilename => {
                return Err(VfsError::PathTooLong);
            }
            Err(_) => {}
        }
    }
    Ok(())
}

fn kind_from_metadata(meta: &fs::Metadata) -> EntryKind {
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        EntryKind::Other
    } else if file_type.is_dir() {
        EntryKind::Directory
    } else if file_type.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    }
}

// ── Device / mount-point plumbing ──────────────────────────────────────────

fn dev_of(path: &Path) -> io::Result<u64> {
    fs::symlink_metadata(path).map(|m| m.dev())
}

/// Walks upward from `path`'s parent directory to find its mount point:
/// the highest ancestor that still shares `path`'s device id. Falls back
/// to `/` if `path` (or an ancestor) can't be stat'd — a conservative
/// choice that only affects *which* cross-device trash directory gets
/// tried, never whether trashing is attempted at all.
fn find_topdir(path: &Path) -> PathBuf {
    let Ok(target_dev) = dev_of(path) else {
        return PathBuf::from("/");
    };
    let mut topdir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"));
    let mut current = topdir.parent().map(Path::to_path_buf);
    while let Some(dir) = current {
        match dev_of(&dir) {
            Ok(dev) if dev == target_dev => {
                current = dir.parent().map(Path::to_path_buf);
                topdir = dir;
            }
            _ => break,
        }
    }
    topdir
}

/// The running process's real uid, read from `/proc/self/status`'s `Uid:`
/// line. `std` has no safe `getuid()` — the `libc`/`nix` crates do, but
/// this app is Linux-only already (see this crate's top-level docs: niri
/// is Wayland-only), so reading the standard Linux `/proc` file is the
/// same "lean on a guaranteed-present platform interface instead of an FFI
/// dependency" posture `modules::local`'s own tests take shelling out to
/// `id -u` for the identical reason, just without spawning a process for
/// something this cheap to read directly.
fn current_uid() -> Result<u32, VfsError> {
    let status = fs::read_to_string("/proc/self/status").map_err(|err| VfsError::Other {
        message: tr!("trash-status-unreadable", detail = err.to_string()),
    })?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| VfsError::Other {
            message: tr!("trash-no-user-id"),
        })
}

// ── `$XDG_DATA_HOME/Trash` resolution ──────────────────────────────────────

/// Where the home trash is, or would be. Reads only the environment.
pub fn home_trash_dir() -> Option<PathBuf> {
    xdg_data_home().map(|data_home| data_home.join("Trash"))
}

/// Resolved at this one thin wrapper (CLAUDE.md: never `std::env::set_var`
/// in a test) — the testable core is [`data_home_from`].
fn xdg_data_home() -> Option<PathBuf> {
    data_home_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
}

/// The testable core of [`xdg_data_home`] — same shape as
/// `core::places::xdg_config_home`/`config::config_dir_from`: every env
/// var arrives as a plain argument, and a var set to the empty string
/// counts as unset.
fn data_home_from(xdg_data_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    if let Some(dir) = xdg_data_home.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    home.filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".local/share"))
}

// ── `.trashinfo` format ─────────────────────────────────────────────────────

struct TrashInfo {
    path: PathBuf,
    deletion_date: String,
}

impl TrashInfo {
    /// Hand-parses a `.trashinfo` file's two keys line by line (not a
    /// general INI parser — the spec's own format is exactly this simple:
    /// a `[Trash Info]` header, then `Key=value` lines). `None` when
    /// `Path=` never showed up — a `.trashinfo` without one isn't
    /// recoverable, so the caller treats it the way it treats any other
    /// unreadable trash record (skip, or surface as an error, per call
    /// site).
    fn parse(contents: &str) -> Option<Self> {
        let mut path = None;
        let mut deletion_date = None;
        for line in contents.lines() {
            let line = line.trim();
            if let Some(value) = line.strip_prefix("Path=") {
                let bytes = decode_percent(value);
                path = Some(PathBuf::from(OsString::from_vec(bytes)));
            } else if let Some(value) = line.strip_prefix("DeletionDate=") {
                deletion_date = Some(value.to_owned());
            }
        }
        Some(TrashInfo {
            path: path?,
            deletion_date: deletion_date.unwrap_or_default(),
        })
    }
}

/// `time` as `YYYY-MM-DDThh:mm:ss` in `zone`, the trash spec's
/// `DeletionDate=` shape.
fn deletion_date_in(time: SystemTime, zone: &TimeZone) -> String {
    let timestamp = Timestamp::try_from(time).unwrap_or(Timestamp::UNIX_EPOCH);
    let local = zone.to_datetime(timestamp);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        local.year(),
        local.month(),
        local.day(),
        local.hour(),
        local.minute(),
        local.second()
    )
}

/// Turns a `std::io::Error` into a human-worded [`VfsError`] keyed by
/// `path` — the same mapping `modules::local::io_error` does for a
/// `Location`, duplicated here in miniature because this module works in
/// `&Path`, not `Location` (trash is local-only — see the module doc
/// comment on why).
fn path_err(path: &Path, err: io::Error) -> VfsError {
    let location = path.display().to_string();
    match err.kind() {
        io::ErrorKind::NotFound => VfsError::NotFound { location },
        io::ErrorKind::PermissionDenied => VfsError::PermissionDenied { location },
        io::ErrorKind::AlreadyExists => VfsError::AlreadyExists { location },
        io::ErrorKind::NotADirectory => VfsError::NotADirectory { location },
        io::ErrorKind::IsADirectory => VfsError::IsADirectory { location },
        io::ErrorKind::InvalidFilename => VfsError::PathTooLong,
        _ => VfsError::Other {
            message: format!("{location}: {err}"),
        },
    }
}

#[cfg(test)]
mod swap_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    // ── tiny temp-dir helpers, matching `modules::local`'s/`core::fs::ops`'s
    // own copies (each test module keeps its own — see those files' docs) ──

    /// An account that owns nothing here: files made in a folder of this
    /// process would belong to it, and the folder doesn't.
    pub(super) fn somebody_else() -> Account {
        Account {
            uid: current_uid().unwrap() + 1,
            owner_of_new: |_| Ok(current_uid().unwrap() + 1),
        }
    }

    /// Gives `path` the modification time `age` ago.
    pub(super) fn set_age(path: &Path, age: Duration) {
        let file = std::fs::File::open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    pub(super) fn tempdir() -> PathBuf {
        let mut dir = std::env::temp_dir();
        let unique = format!(
            "skidbladnir-trash-test-{}-{}",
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

    pub(super) fn cleanup(dir: PathBuf) {
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Lists the trash and empties it of that at once.
    fn empty_from(home_trash: &Path) -> Result<Vec<Undeleted>, VfsError> {
        Ok(empty(Some(home_trash), list_from(home_trash)?))
    }

    fn os(s: &str) -> Option<OsString> {
        Some(OsString::from(s))
    }

    // ── data_home_from ──────────────────────────────────────────────────

    #[test]
    fn xdg_data_home_wins_when_set() {
        assert_eq!(
            data_home_from(os("/data"), os("/home/j")),
            Some(PathBuf::from("/data"))
        );
    }

    #[test]
    fn falls_back_to_home_local_share() {
        assert_eq!(
            data_home_from(None, os("/home/j")),
            Some(PathBuf::from("/home/j/.local/share"))
        );
    }

    #[test]
    fn empty_env_vars_count_as_unset() {
        assert_eq!(
            data_home_from(os(""), os("/home/j")),
            Some(PathBuf::from("/home/j/.local/share"))
        );
    }

    #[test]
    fn no_home_means_no_data_home() {
        assert_eq!(data_home_from(None, None), None);
    }

    // ── DeletionDate ────────────────────────────────────────────────────

    /// US Eastern, spelled as a rule so the test needs no zone database.
    fn eastern() -> TimeZone {
        TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap()
    }

    fn deletion_date_at(utc: &str) -> String {
        let time: SystemTime = utc.parse::<jiff::Timestamp>().unwrap().try_into().unwrap();
        deletion_date_in(time, &eastern())
    }

    #[test]
    fn a_deletion_date_is_local_time_on_both_sides_of_a_clock_change() {
        assert_eq!(
            deletion_date_at("2026-12-26T22:30:45Z"),
            "2026-12-26T17:30:45"
        );
        // The hour from 02:00 on 8 March does not exist.
        assert_eq!(
            deletion_date_at("2026-03-08T06:59:59Z"),
            "2026-03-08T01:59:59"
        );
        assert_eq!(
            deletion_date_at("2026-03-08T07:00:00Z"),
            "2026-03-08T03:00:00"
        );
        // The hour from 01:00 on 1 November happens twice.
        assert_eq!(
            deletion_date_at("2026-11-01T05:30:00Z"),
            "2026-11-01T01:30:00"
        );
        assert_eq!(
            deletion_date_at("2026-11-01T06:30:00Z"),
            "2026-11-01T01:30:00"
        );
    }

    #[test]
    fn trashing_writes_the_deletion_date_in_the_zone_given() {
        let root = tempdir();
        let path = root.join("name");
        std::fs::write(&path, b"x").unwrap();
        let target = resolve_trash_target(&path, &root.join("Trash")).unwrap();
        // 14 hours from UTC, so a date written in UTC cannot pass.
        let zone = TimeZone::fixed(jiff::tz::offset(14));

        let before = deletion_date_in(SystemTime::now(), &zone);
        let id = trash_to(&path, target, &zone).unwrap();
        let after = deletion_date_in(SystemTime::now(), &zone);

        let record = std::fs::read_to_string(&id.info_path).unwrap();
        let written = TrashInfo::parse(&record).unwrap().deletion_date;
        assert!(before <= written && written <= after, "{written}");
        cleanup(root);
    }

    // ── TrashInfo parsing ────────────────────────────────────────────────

    #[test]
    fn trash_info_parses_path_and_deletion_date() {
        let contents =
            "[Trash Info]\nPath=/home/jordan/My%20File.txt\nDeletionDate=2026-08-09T12:30:00\n";
        let info = TrashInfo::parse(contents).unwrap();
        assert_eq!(info.path, PathBuf::from("/home/jordan/My File.txt"));
        assert_eq!(info.deletion_date, "2026-08-09T12:30:00");
    }

    #[test]
    fn trash_info_without_a_path_is_unparseable() {
        assert!(TrashInfo::parse("[Trash Info]\nDeletionDate=2026-08-09T12:30:00\n").is_none());
    }

    #[test]
    fn trash_info_tolerates_extra_or_reordered_lines() {
        let contents = "[Trash Info]\nDeletionDate=2026-08-09T12:30:00\nPath=/a/b\n";
        let info = TrashInfo::parse(contents).unwrap();
        assert_eq!(info.path, PathBuf::from("/a/b"));
    }

    // ── pick_unique_slot ─────────────────────────────────────────────────

    #[test]
    fn pick_unique_slot_uses_the_base_name_when_free() {
        let dir = tempdir();
        let files_dir = dir.join(FILES);
        let info_dir = dir.join(INFO);
        std::fs::create_dir_all(&files_dir).unwrap();
        std::fs::create_dir_all(&info_dir).unwrap();

        let (files_path, info_path) =
            pick_unique_slot(&files_dir, &info_dir, OsStr::new("report.txt")).unwrap();
        assert_eq!(files_path, files_dir.join("report.txt"));
        assert_eq!(info_path, info_dir.join("report.txt.trashinfo"));

        cleanup(dir);
    }

    #[test]
    fn pick_unique_slot_numbers_past_a_collision() {
        let dir = tempdir();
        let files_dir = dir.join(FILES);
        let info_dir = dir.join(INFO);
        std::fs::create_dir_all(&files_dir).unwrap();
        std::fs::create_dir_all(&info_dir).unwrap();
        std::fs::write(files_dir.join("a.txt"), b"x").unwrap();
        std::fs::write(info_dir.join("a.txt.trashinfo"), b"x").unwrap();

        let (files_path, info_path) =
            pick_unique_slot(&files_dir, &info_dir, OsStr::new("a.txt")).unwrap();
        assert_eq!(files_path, files_dir.join("a.txt.1"));
        assert_eq!(info_path, info_dir.join("a.txt.1.trashinfo"));

        cleanup(dir);
    }

    // ── is_valid_shared_trash / resolve_topdir_trash ────────────────────

    #[test]
    fn is_valid_shared_trash_requires_a_real_sticky_directory() {
        let dir = tempdir();
        let shared = dir.join(".Trash");

        assert!(!is_valid_shared_trash(&shared), "missing dir");

        std::fs::create_dir(&shared).unwrap();
        assert!(!is_valid_shared_trash(&shared), "no sticky bit yet");

        let mut perms = std::fs::metadata(&shared).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o1777);
        std::fs::set_permissions(&shared, perms).unwrap();
        assert!(is_valid_shared_trash(&shared), "sticky bit now set");

        cleanup(dir);
    }

    #[test]
    fn is_valid_shared_trash_rejects_a_symlink() {
        let dir = tempdir();
        let real = dir.join("real-trash");
        std::fs::create_dir(&real).unwrap();
        let mut perms = std::fs::metadata(&real).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o1777);
        std::fs::set_permissions(&real, perms).unwrap();

        let shared = dir.join(".Trash");
        std::os::unix::fs::symlink(&real, &shared).unwrap();
        assert!(!is_valid_shared_trash(&shared));

        cleanup(dir);
    }

    #[test]
    fn resolve_topdir_trash_uses_the_shared_uid_subdir_when_valid() {
        let topdir = tempdir();
        let shared = topdir.join(".Trash");
        std::fs::create_dir(&shared).unwrap();
        let mut perms = std::fs::metadata(&shared).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o1777);
        std::fs::set_permissions(&shared, perms).unwrap();

        let target = resolve_topdir_trash(&topdir, &Account::current().unwrap()).unwrap();
        assert_eq!(
            target.files_dir,
            shared.join(current_uid().unwrap().to_string()).join(FILES)
        );
        assert_eq!(
            target.info_dir,
            shared.join(current_uid().unwrap().to_string()).join(INFO)
        );
        assert_eq!(target.topdir.as_deref(), Some(topdir.as_path()));
        assert!(target.files_dir.is_dir());

        cleanup(topdir);
    }

    #[test]
    fn resolve_topdir_trash_falls_back_when_shared_trash_is_missing() {
        let topdir = tempdir();
        // No `.Trash` at all.
        let target = resolve_topdir_trash(&topdir, &Account::current().unwrap()).unwrap();
        assert_eq!(
            target.files_dir,
            topdir
                .join(format!(".Trash-{}", current_uid().unwrap()))
                .join(FILES)
        );
        assert!(target.files_dir.is_dir());
        cleanup(topdir);
    }

    #[test]
    fn resolve_topdir_trash_falls_back_when_shared_trash_has_no_sticky_bit() {
        let topdir = tempdir();
        std::fs::create_dir(topdir.join(".Trash")).unwrap();
        // Default temp-dir permissions have no sticky bit.
        let target = resolve_topdir_trash(&topdir, &Account::current().unwrap()).unwrap();
        assert_eq!(
            target.files_dir,
            topdir
                .join(format!(".Trash-{}", current_uid().unwrap()))
                .join(FILES)
        );
        cleanup(topdir);
    }

    #[test]
    fn a_trash_folder_that_another_user_planted_is_not_used() {
        let topdir = tempdir();
        let account = somebody_else();
        let own = topdir.join(own_name(account.uid));
        // One that is made and then turns out to be somebody else's.
        assert!(resolve_topdir_trash(&topdir, &account).is_err());
        assert!(!own.exists(), "it is taken back");
        std::fs::create_dir(&own).unwrap();
        let refused = resolve_topdir_trash(&topdir, &account).err().unwrap();
        assert!(
            refused.to_string().contains("belongs to another user"),
            "{refused}"
        );
        assert_eq!(std::fs::read_dir(&own).unwrap().count(), 0);
        // Nor when it can't be told, because nothing can be made in it.
        let account = Account {
            owner_of_new: |_| Err(io::ErrorKind::ReadOnlyFilesystem.into()),
            ..account
        };
        assert!(resolve_topdir_trash(&topdir, &account).is_err());

        // `files` and `info` must be this account's, or its trash folder's.
        let mine = current_uid().unwrap();
        assert!(account.check_half(&own, account.uid).is_err());
        assert_eq!(account.check_half(&own, mine), Ok(()));
        cleanup(topdir);
    }

    #[test]
    fn a_disk_that_gives_every_file_one_owner_can_be_used() {
        // This account's files belong to somebody else in the eyes of
        // `account`, which is how it is on such a disk.
        let account = Account {
            uid: current_uid().unwrap() + 1,
            owner_of_new: owner_of_a_new_file,
        };
        for already_there in [false, true] {
            let topdir = tempdir();
            let own = topdir.join(own_name(account.uid));
            if already_there {
                std::fs::create_dir(&own).unwrap();
            }
            let target = resolve_topdir_trash(&topdir, &account).unwrap();
            assert_eq!(target.files_dir, own.join(FILES));
            let names = names_in(&own).unwrap();
            assert_eq!(names.len(), 2, "nothing is left behind: {names:?}");
            cleanup(topdir);
        }
    }

    #[test]
    fn a_trash_on_another_disk_with_a_link_in_it_is_not_used() {
        for half in [FILES, INFO] {
            let (topdir, elsewhere) = (tempdir(), tempdir());
            let trash = topdir.join(own_name(current_uid().unwrap()));
            std::fs::create_dir(&trash).unwrap();
            std::os::unix::fs::symlink(&elsewhere, trash.join(half)).unwrap();
            let account = Account::current().unwrap();
            assert!(resolve_topdir_trash(&topdir, &account).is_err(), "{half}");
            cleanup(topdir);
            cleanup(elsewhere);
        }
    }

    // ── trash_into / restore round trip ─────────────────────────────────

    #[test]
    fn trash_into_and_restore_round_trip_an_ordinary_file() {
        let source_dir = tempdir();
        let home_trash = tempdir().join("Trash");
        let path = source_dir.join("notes.txt");
        std::fs::write(&path, b"hello").unwrap();

        let id = trash_into(&path, &home_trash).unwrap();
        assert!(!path.exists(), "the original name is gone from its folder");
        assert!(id.files_path().exists(), "the bytes landed in files/");
        assert_eq!(std::fs::read(id.files_path()).unwrap(), b"hello");

        let restored = restore(&id).unwrap();
        assert_eq!(restored, path);
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        assert!(!id.files_path().exists(), "removed from files/ on restore");
        assert!(
            !id.info_path.exists(),
            "the .trashinfo sidecar is cleaned up too"
        );

        cleanup(source_dir);
        cleanup(home_trash.parent().unwrap().to_path_buf());
    }

    #[test]
    fn trash_into_and_restore_round_trip_a_non_utf8_name() {
        let source_dir = tempdir();
        let home_trash = tempdir().join("Trash");
        let raw_name = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
        let path = source_dir.join(raw_name);
        std::fs::write(&path, b"x").unwrap();

        let id = trash_into(&path, &home_trash).unwrap();
        let restored = restore(&id).unwrap();
        assert_eq!(restored, path);
        assert_eq!(
            restored.file_name().unwrap().as_bytes(),
            raw_name.as_bytes()
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"x");

        cleanup(source_dir);
        cleanup(home_trash.parent().unwrap().to_path_buf());
    }

    #[test]
    fn trash_into_writes_a_spec_shaped_trashinfo_file() {
        let source_dir = tempdir();
        let home_trash = tempdir().join("Trash");
        let path = source_dir.join("doc.odt");
        std::fs::write(&path, b"x").unwrap();

        let id = trash_into(&path, &home_trash).unwrap();
        let contents = std::fs::read_to_string(&id.info_path).unwrap();
        assert!(contents.starts_with("[Trash Info]\n"));
        assert!(contents.contains(&format!(
            "Path={}\n",
            encode_percent(path.as_os_str().as_bytes())
        )));
        assert!(contents.contains("DeletionDate="));

        cleanup(source_dir);
        cleanup(home_trash.parent().unwrap().to_path_buf());
    }

    #[test]
    fn trash_into_never_follows_a_symlinked_directory() {
        let source_dir = tempdir();
        let home_trash = tempdir().join("Trash");
        let real_target = source_dir.join("real-dir");
        std::fs::create_dir(&real_target).unwrap();
        std::fs::write(real_target.join("inside.txt"), b"x").unwrap();
        let link = source_dir.join("link-to-dir");
        std::os::unix::fs::symlink(&real_target, &link).unwrap();

        let id = trash_into(&link, &home_trash).unwrap();

        // The symlink itself moved into the trash, not the directory it
        // pointed at — the real directory is untouched at its original
        // location, and the trashed entry is still a symlink.
        assert!(real_target.join("inside.txt").exists());
        let meta = std::fs::symlink_metadata(id.files_path()).unwrap();
        assert!(meta.file_type().is_symlink());

        cleanup(source_dir);
        cleanup(home_trash.parent().unwrap().to_path_buf());
    }

    #[test]
    fn restore_fails_without_moving_anything_when_the_original_parent_is_gone() {
        let source_dir = tempdir();
        let home_trash = tempdir().join("Trash");
        let path = source_dir.join("orphan.txt");
        std::fs::write(&path, b"x").unwrap();

        let id = trash_into(&path, &home_trash).unwrap();
        // Remove the folder the file used to live in.
        std::fs::remove_dir_all(&source_dir).unwrap();

        let result = restore(&id);
        assert!(result.is_err());
        assert!(id.files_path().exists(), "the trashed copy is untouched");
        assert!(id.info_path.exists(), "and so is its record");
        assert!(!source_dir.exists(), "the folder is not recreated");

        cleanup(home_trash.parent().unwrap().to_path_buf());
    }

    // ── restore never replaces what took the old name since (#148) ──────

    /// One line per entry at and under `path`: inode, then contents, link
    /// target or folder. Equal before and after means nothing was touched.
    fn snapshot(path: &Path) -> Vec<String> {
        let meta = std::fs::symlink_metadata(path).unwrap();
        let what = if meta.is_symlink() {
            format!("link to {:?}", std::fs::read_link(path).unwrap())
        } else if meta.is_dir() {
            "folder".to_owned()
        } else {
            format!("file {:?}", std::fs::read(path).unwrap())
        };
        let mut lines = vec![format!("{} {what}", meta.ino())];
        if meta.is_dir() {
            let mut children: Vec<_> = std::fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            children.sort();
            lines.extend(children.iter().flat_map(|child| snapshot(child)));
        }
        lines
    }

    const KINDS: [&str; 5] = [
        "file",
        "folder",
        "empty folder",
        "symlink",
        "dangling symlink",
    ];

    /// Makes a `kind` at `path`; files say `text`. A working symlink points
    /// at the folder `path` is in.
    fn make(path: &Path, kind: &str, text: &str) {
        match kind {
            "file" => std::fs::write(path, text).unwrap(),
            "folder" => {
                std::fs::create_dir(path).unwrap();
                std::fs::write(path.join("inner"), text).unwrap();
            }
            "empty folder" => std::fs::create_dir(path).unwrap(),
            "symlink" => std::os::unix::fs::symlink(path.parent().unwrap(), path).unwrap(),
            "dangling symlink" => std::os::unix::fs::symlink("gone", path).unwrap(),
            other => panic!("unknown {other}"),
        }
    }

    #[test]
    fn restore_keeps_whatever_took_the_old_name_and_leaves_the_item_in_the_trash() {
        for trashed in KINDS {
            for newer in KINDS {
                let case = format!("{trashed} under a newer {newer}");
                let root = tempdir();
                let source_dir = root.join("home");
                std::fs::create_dir(&source_dir).unwrap();
                let path = source_dir.join("name");
                make(&path, trashed, "old");
                let item = snapshot(&path);
                let id = trash_into(&path, &root.join("Trash")).unwrap();
                let record = std::fs::read(&id.info_path).unwrap();
                make(&path, newer, "new");
                let taken = snapshot(&path);

                assert_eq!(
                    restore(&id),
                    Err(VfsError::AlreadyExists {
                        location: path.display().to_string()
                    }),
                    "{case}"
                );
                assert_eq!(snapshot(&path), taken, "{case}");
                assert_eq!(snapshot(id.files_path()), item, "{case}");
                assert_eq!(std::fs::read(&id.info_path).unwrap(), record, "{case}");
                assert_eq!(list_from(&root.join("Trash")).unwrap().len(), 1, "{case}");

                // Once the name is free again, the same item restores.
                remove_path_never_following_symlinks(&path).unwrap();
                assert_eq!(restore(&id).as_ref(), Ok(&path), "{case}");
                assert_eq!(snapshot(&path), item, "{case}");
                assert!(!id.info_path.exists(), "{case}");
                cleanup(root);
            }
        }
    }

    #[test]
    fn a_blocked_restore_does_not_hold_up_the_other_items() {
        let root = tempdir();
        let home_trash = root.join("Trash");
        let paths = ["a", "b", "c"].map(|name| root.join(name));
        let ids = paths.each_ref().map(|path| {
            std::fs::write(path, b"old").unwrap();
            trash_into(path, &home_trash).unwrap()
        });
        std::fs::write(&paths[1], b"new").unwrap();

        let results = ids.each_ref().map(|id| restore(id).is_ok());
        assert_eq!(results, [true, false, true]);
        let contents = paths.each_ref().map(|path| std::fs::read(path).unwrap());
        assert_eq!(contents, [b"old", b"new", b"old"]);
        let left = list_from(&home_trash).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, ids[1]);
        cleanup(root);
    }

    #[test]
    fn restore_from_another_disks_trash_never_replaces_either() {
        // A temp folder plays the other disk's top folder, as in the
        // `resolve_topdir_trash` tests; its records hold relative paths.
        let topdir = tempdir();
        let path = topdir.join("name");
        std::fs::write(&path, b"old").unwrap();
        let target = resolve_topdir_trash(&topdir, &Account::current().unwrap()).unwrap();
        let id = trash_to(&path, target, &TimeZone::UTC).unwrap();
        let record = std::fs::read_to_string(&id.info_path).unwrap();
        assert!(record.contains("Path=name\n"), "{record}");
        std::fs::write(&path, b"new").unwrap();

        assert!(matches!(restore(&id), Err(VfsError::AlreadyExists { .. })));
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(std::fs::read(id.files_path()).unwrap(), b"old");
        assert_eq!(std::fs::read_to_string(&id.info_path).unwrap(), record);

        std::fs::remove_file(&path).unwrap();
        assert_eq!(restore(&id).as_ref(), Ok(&path));
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        cleanup(topdir);
    }

    #[test]
    fn restore_onto_another_filesystem_is_refused_and_keeps_the_item() {
        // The original folder can end up on another disk than the trash (a
        // disk mounted over it since). Needs a second filesystem: /dev/shm
        // is one on an ordinary Linux machine.
        let root = tempdir();
        let away = Path::new("/dev/shm").join(root.file_name().unwrap());
        let here = std::fs::metadata(&root).unwrap().dev();
        if !std::fs::metadata("/dev/shm").is_ok_and(|meta| meta.dev() != here)
            || std::fs::create_dir(&away).is_err()
        {
            eprintln!("skipped: no second filesystem at /dev/shm");
            cleanup(root);
            return;
        }
        let path = root.join("name");
        std::fs::write(&path, b"old").unwrap();
        let id = trash_into(&path, &root.join("Trash")).unwrap();
        let record = std::fs::read_to_string(&id.info_path).unwrap();
        let record = record.replace(
            &path.display().to_string(),
            &away.join("name").display().to_string(),
        );
        std::fs::write(&id.info_path, &record).unwrap();

        let result = restore(&id);
        let arrived = away.join("name").exists();
        cleanup(away);
        assert!(
            matches!(result, Err(VfsError::CrossDevice { .. })),
            "{result:?}"
        );
        assert!(!arrived);
        assert_eq!(std::fs::read(id.files_path()).unwrap(), b"old");
        assert_eq!(std::fs::read_to_string(&id.info_path).unwrap(), record);
        cleanup(root);
    }

    #[test]
    fn a_leftover_record_after_a_restore_is_harmless() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempdir();
        let home_trash = root.join("Trash");
        let path = root.join("name");
        std::fs::write(&path, b"old").unwrap();
        let id = trash_into(&path, &home_trash).unwrap();
        // A read-only `info` folder: the item can move, its record can't go.
        let info_dir = home_trash.join(INFO);
        let mode = |bits| {
            std::fs::set_permissions(&info_dir, std::fs::Permissions::from_mode(bits)).unwrap();
        };
        mode(0o555);
        let restored = restore(&id);
        mode(0o755);
        assert_eq!(restored.as_ref(), Ok(&path), "the item is back");
        if !id.info_path.exists() {
            cleanup(root); // running as root, which ignores mode bits
            return;
        }
        // Not listed, and restoring the same item again changes nothing.
        assert!(list_from(&home_trash).unwrap().is_empty());
        assert!(restore(&id).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        // The next item of that name gets a record of its own.
        let next = trash_into(&path, &home_trash).unwrap();
        assert_ne!(next.info_path, id.info_path);
        assert_eq!(restore(&next).as_ref(), Ok(&path));
        cleanup(root);
    }

    // ── trashing never replaces what is already in the trash ────────────

    #[test]
    fn trash_into_keeps_a_dangling_link_of_the_same_name() {
        for trashed in KINDS {
            let root = tempdir();
            let home_trash = root.join("Trash");
            let path = root.join("name");
            make(&path, "dangling symlink", "");
            let link = snapshot(&path);
            let first = trash_into(&path, &home_trash).unwrap();
            // Without its record (another program, a crash) only the link
            // itself shows that the name is taken.
            std::fs::remove_file(&first.info_path).unwrap();

            make(&path, trashed, "newer");
            let item = snapshot(&path);
            let second = trash_into(&path, &home_trash).unwrap();
            assert_ne!(first.files_path, second.files_path, "{trashed}");
            assert_eq!(snapshot(first.files_path()), link, "{trashed}");
            assert_eq!(snapshot(second.files_path()), item, "{trashed}");
            cleanup(root);
        }
    }

    #[test]
    fn pick_unique_slot_counts_a_dangling_link_as_taken_in_either_folder() {
        for (taken_dir, taken_name) in [(FILES, "a"), (INFO, "a.trashinfo")] {
            let root = tempdir();
            let (files_dir, info_dir) = (root.join(FILES), root.join(INFO));
            std::fs::create_dir(&files_dir).unwrap();
            std::fs::create_dir(&info_dir).unwrap();
            make(
                &root.join(taken_dir).join(taken_name),
                "dangling symlink",
                "",
            );
            let (files_path, info_path) =
                pick_unique_slot(&files_dir, &info_dir, OsStr::new("a")).unwrap();
            assert_eq!(files_path, files_dir.join("a.1"), "{taken_dir}");
            assert_eq!(info_path, info_dir.join("a.1.trashinfo"), "{taken_dir}");
            cleanup(root);
        }
    }

    #[test]
    fn a_trash_name_taken_at_the_last_moment_is_refused_and_leaves_no_record() {
        let root = tempdir();
        let (path, files_path) = (root.join("name"), root.join("slot"));
        let info_path = root.join("slot.trashinfo");
        std::fs::write(&path, b"mine").unwrap();
        std::fs::write(&files_path, b"another program's").unwrap();

        let result = move_into_slot(&path, &files_path, &info_path, "record");
        assert!(matches!(result, Err(VfsError::AlreadyExists { .. })));
        assert_eq!(std::fs::read(&path).unwrap(), b"mine");
        assert_eq!(std::fs::read(&files_path).unwrap(), b"another program's");
        assert!(!info_path.exists(), "the record is taken back");
        cleanup(root);
    }

    #[test]
    fn a_record_that_already_exists_is_kept_and_nothing_moves() {
        let root = tempdir();
        let (path, files_path) = (root.join("name"), root.join("slot"));
        let info_path = root.join("slot.trashinfo");
        std::fs::write(&path, b"mine").unwrap();
        std::fs::write(&info_path, b"another program's").unwrap();

        let result = move_into_slot(&path, &files_path, &info_path, "record");
        assert!(matches!(result, Err(VfsError::AlreadyExists { .. })));
        assert_eq!(std::fs::read(&info_path).unwrap(), b"another program's");
        assert_eq!(std::fs::read(&path).unwrap(), b"mine");
        assert!(!files_path.exists());
        cleanup(root);
    }

    #[test]
    fn a_name_another_program_takes_while_trashing_leads_to_the_next_one() {
        // It gets as far as its record, or has moved its item in too.
        for whole in [false, true] {
            let root = tempdir();
            let path = root.join("name");
            std::fs::write(&path, b"mine").unwrap();
            let target = resolve_trash_target(&path, &root.join("Trash")).unwrap();
            let mut taken = Vec::new();
            let place = in_free_slot(&target, OsStr::new("name"), |files_path, info_path| {
                if taken.len() < 2 {
                    std::fs::write(info_path, b"theirs").unwrap();
                    if whole {
                        std::fs::write(files_path, b"theirs").unwrap();
                    }
                    taken.push(info_path.to_path_buf());
                }
                move_into_slot(&path, files_path, info_path, "record")
            });
            let (files_path, _) = place.unwrap();
            assert_eq!(files_path, target.files_dir.join("name.2"), "{whole}");
            assert_eq!(std::fs::read(&files_path).unwrap(), b"mine");
            for record in taken {
                assert_eq!(std::fs::read(record).unwrap(), b"theirs");
            }
            cleanup(root);
        }
    }

    // ── an old id never stands for a newer item ─────────────────────────

    #[test]
    fn an_old_id_never_restores_what_has_its_place_now() {
        for newer in KINDS {
            let root = tempdir();
            let home_trash = root.join("Trash");
            let path = root.join("name");
            make(&path, "file", "old");
            let old = trash_into(&path, &home_trash).unwrap();
            // Keeps the inode in use. Handed out again within the same tick
            // of the clock, it would leave nothing to tell the two apart.
            std::fs::hard_link(old.files_path(), root.join("other link")).unwrap();
            empty_from(&home_trash).unwrap();
            make(&path, newer, "newer");
            let item = snapshot(&path);
            let new = trash_into(&path, &home_trash).unwrap();
            // Deleted later than within the same second.
            let record = std::fs::read_to_string(&new.info_path).unwrap();
            let date = new.deletion_date.clone().unwrap();
            let later = "2100-01-01T00:00:00";
            std::fs::write(&new.info_path, record.replace(&date, later)).unwrap();
            let new = TrashId {
                deletion_date: Some(later.to_owned()),
                ..new
            };
            assert_eq!(old.slot(), new.slot(), "the same place in the trash");

            let refused = restore_or_explain(&old).unwrap_err().to_string();
            assert!(
                refused.starts_with("another item has its place"),
                "{refused}"
            );
            assert!(!path.exists(), "{newer}");
            assert_eq!(snapshot(new.files_path()), item, "{newer}");
            assert_eq!(restore(&new).as_ref(), Ok(&path), "{newer}");
            cleanup(root);
        }
    }

    #[test]
    fn an_old_id_never_restores_the_same_item_trashed_again() {
        let root = tempdir();
        let path = root.join("name");
        std::fs::write(&path, b"x").unwrap();
        let old = trash_into(&path, &root.join("Trash")).unwrap();
        // As if it had been restored and trashed an hour later: the same
        // inode, another date.
        let record = std::fs::read_to_string(&old.info_path).unwrap();
        let date = old.deletion_date.as_deref().unwrap();
        std::fs::write(&old.info_path, record.replace(date, "2100-01-01T00:00:00")).unwrap();
        // It is no other item, so that is not said.
        let refused = restore_or_explain(&old).unwrap_err().to_string();
        assert!(
            refused.starts_with("it could not be confirmed"),
            "{refused}"
        );
        assert!(old.files_path().exists());
        cleanup(root);
    }

    /// `id` as it would be if its disk had been mounted again since: FAT and
    /// exFAT count their inodes anew, and any disk can get another device
    /// number.
    fn from_before_a_remount(id: &TrashId, new_inodes: bool) -> TrashId {
        let was = |n: u64, changed| if changed { n + 1 } else { n };
        let folder = |(device, inode)| (was(device, true), was(inode, new_inodes));
        TrashId {
            item: id.item.map(|item| Identity {
                device: was(item.device, true),
                inode: was(item.inode, new_inodes),
                ..item
            }),
            folder: id.folder.map(folder),
            halves: Halves {
                files: id.halves.files.map(folder),
                info: id.halves.info.map(folder),
            },
            ..id.clone()
        }
    }

    #[test]
    fn an_item_is_restored_after_its_disk_was_mounted_again() {
        for kind in KINDS {
            for new_inodes in [false, true] {
                let topdir = tempdir();
                let path = topdir.join("name");
                make(&path, kind, "old");
                let item = snapshot(&path);
                let account = Account::current().unwrap();
                let target = resolve_topdir_trash(&topdir, &account).unwrap();
                let id = trash_to(&path, target, &TimeZone::UTC).unwrap();
                let id = from_before_a_remount(&id, new_inodes);
                assert_eq!(restore_or_explain(&id).as_ref(), Ok(&path), "{kind}");
                assert_eq!(snapshot(&path), item, "{kind}");
                assert!(!id.info_path.exists(), "{kind}: its record goes too");
                cleanup(topdir);
            }
        }
    }

    #[test]
    fn after_a_remount_an_item_that_differs_in_anything_is_not_taken_for_the_old_one() {
        type Spoil = fn(&TrashId);
        let edit = |id: &TrashId, from: &str, to: &str| {
            let record = std::fs::read_to_string(&id.info_path).unwrap();
            assert!(record.contains(from));
            std::fs::write(&id.info_path, record.replace(from, to)).unwrap();
        };
        let unsure = "it could not be confirmed that the item in the trash is still the same \
                      one; you can restore it from the Trash view";
        let cases: [(&str, &str, Spoil); 6] = [
            ("size", unsure, |id| {
                let modified = std::fs::metadata(&id.files_path).unwrap().modified();
                std::fs::write(&id.files_path, b"longer").unwrap();
                let file = std::fs::File::open(&id.files_path).unwrap();
                file.set_modified(modified.unwrap()).unwrap();
            }),
            ("time", unsure, |id| {
                set_age(&id.files_path, Duration::from_secs(60))
            }),
            ("date", unsure, |_| {}),
            ("path", unsure, |_| {}),
            ("record", "nothing says which folder it came from", |id| {
                std::fs::remove_file(&id.info_path).unwrap()
            }),
            (
                "kind",
                "another item has its place in the trash now, so nothing was restored",
                |id| {
                    std::fs::remove_file(&id.files_path).unwrap();
                    std::fs::create_dir(&id.files_path).unwrap();
                },
            ),
        ];
        for (case, words, spoil) in cases {
            let root = tempdir();
            let path = root.join("name");
            std::fs::write(&path, b"old").unwrap();
            let id = trash_into(&path, &root.join("Trash")).unwrap();
            spoil(&id);
            match case {
                "date" => edit(
                    &id,
                    id.deletion_date.as_deref().unwrap(),
                    "2100-01-01T00:00:00",
                ),
                "path" => edit(&id, "/name", "/other"),
                _ => {}
            }
            let refused = restore_or_explain(&from_before_a_remount(&id, true)).unwrap_err();
            assert_eq!(refused.to_string(), words, "{case}");
            assert!(id.files_path.exists() && !path.exists(), "{case}");
            cleanup(root);
        }
    }

    #[test]
    fn emptying_leaves_a_look_alike_and_says_so() {
        // The same size, time and record, but another file: enough to restore
        // it, not to delete it for good.
        let root = tempdir();
        let home_trash = root.join("Trash");
        let path = root.join("name");
        std::fs::write(&path, b"old").unwrap();
        trash_into(&path, &home_trash).unwrap();
        let mut items = list_from(&home_trash).unwrap();
        items[0].id = from_before_a_remount(&items[0].id, true);
        let undeleted = empty(Some(&home_trash), items);
        assert_eq!(undeleted.len(), 1);
        assert_eq!(undeleted[0].name, "name");
        assert_eq!(
            undeleted[0].error.to_string(),
            "it may have changed since it was listed, so it was left in the trash"
        );
        assert_eq!(list_from(&home_trash).unwrap().len(), 1);
        cleanup(root);
    }

    // ── what a refusal says ─────────────────────────────────────────────

    #[test]
    fn a_refused_restore_says_whether_the_item_is_still_in_the_trash() {
        type Spoil = fn(&Path, &TrashId);
        let cases: [(&str, Spoil); 6] = [
            (
                "the item is still in the trash, because another “name” is in its old folder now",
                |root, _| std::fs::write(root.join("docs/name"), b"new").unwrap(),
            ),
            (
                "the item is still in the trash, because its old folder “docs” no longer exists",
                |root, _| std::fs::remove_dir(root.join("docs")).unwrap(),
            ),
            (
                "the item is still in the trash, because nothing says which folder it came from",
                |_, id| std::fs::remove_file(&id.info_path).unwrap(),
            ),
            ("the item is no longer in the trash", |_, id| {
                std::fs::remove_file(&id.files_path).unwrap()
            }),
            ("the disk with its trash is not connected", |root, _| {
                std::fs::rename(root.join("Trash"), root.join("away")).unwrap()
            }),
            (
                "another item has its place in the trash now, so nothing was restored",
                |_, id| {
                    std::fs::remove_file(&id.files_path).unwrap();
                    std::fs::create_dir(&id.files_path).unwrap();
                },
            ),
        ];
        for (words, spoil) in cases {
            let root = tempdir();
            std::fs::create_dir(root.join("docs")).unwrap();
            let path = root.join("docs/name");
            std::fs::write(&path, b"old").unwrap();
            let id = trash_into(&path, &root.join("Trash")).unwrap();
            spoil(&root, &id);
            let refused = restore_or_explain(&id).unwrap_err();
            assert_eq!(refused.to_string(), words);
            cleanup(root);
        }
    }

    // ── "gone" only when the same trash folder was read ─────────────────

    /// Moves the "disk" at `disk` away, so that a test can put it back.
    fn unmount(disk: &Path) -> PathBuf {
        let away = disk.with_extension("away");
        std::fs::rename(disk, &away).unwrap();
        away
    }

    /// Neither a restore nor emptying may take an item that is out of reach
    /// for one that is gone.
    fn assert_out_of_reach(item: &TrashedItem, case: &str) {
        let words = "the trash it was in is not there now";
        let refused = restore_or_explain(&item.id).unwrap_err();
        assert_eq!(refused.to_string(), words, "{case}");
        let undeleted = empty(None, vec![item.clone()]);
        assert_eq!(undeleted.len(), 1, "{case}");
        assert_eq!(undeleted[0].error.to_string(), words, "{case}");
    }

    #[test]
    fn another_disk_mounted_in_the_same_place_does_not_make_an_item_gone() {
        let root = tempdir();
        let disk = root.join("disk");
        std::fs::create_dir(&disk).unwrap();
        let account = Account::current().unwrap();
        let target = resolve_topdir_trash(&disk, &account).unwrap();
        std::fs::write(disk.join("name"), b"old").unwrap();
        trash_to(&disk.join("name"), target, &TimeZone::UTC).unwrap();
        let item = list_disk(&disk).unwrap().items.remove(0);

        let away = unmount(&disk);
        std::fs::create_dir(&disk).unwrap();
        resolve_topdir_trash(&disk, &account).unwrap();
        assert_out_of_reach(&item, "another stick");

        std::fs::remove_dir_all(&disk).unwrap();
        std::fs::rename(away, &disk).unwrap();
        assert_eq!(restore_or_explain(&item.id), Ok(disk.join("name")));
        cleanup(root);
    }

    #[test]
    fn a_home_trash_behind_a_link_to_an_unmounted_disk_does_not_make_an_item_gone() {
        for linked in ["Trash", "files"] {
            let root = tempdir();
            let (disk, home_trash) = (root.join("disk"), root.join("Trash"));
            let target = disk.join("held");
            std::fs::create_dir_all(&target).unwrap();
            let link = match linked {
                "Trash" => home_trash.clone(),
                _ => {
                    std::fs::create_dir(&home_trash).unwrap();
                    home_trash.join(FILES)
                }
            };
            std::os::unix::fs::symlink(&target, link).unwrap();
            std::fs::write(root.join("name"), b"old").unwrap();
            trash_into(&root.join("name"), &home_trash).unwrap();
            let item = list_from(&home_trash).unwrap().remove(0);

            let away = unmount(&disk);
            assert_out_of_reach(&item, linked);
            // Nor is a trash that can't be reached an empty one.
            assert!(list_from(&home_trash).is_err(), "{linked}");

            std::fs::rename(away, &disk).unwrap();
            assert_eq!(
                restore_or_explain(&item.id),
                Ok(root.join("name")),
                "{linked}"
            );
            cleanup(root);
        }
    }

    // ── items without a usable record, records without an item ──────────

    #[test]
    fn an_item_without_a_usable_record_is_listed_and_emptied_but_not_restored() {
        type Spoil = fn(&Path);
        let cases: [Spoil; 4] = [
            |record| std::fs::remove_file(record).unwrap(),
            |record| std::fs::write(record, b"nonsense").unwrap(),
            |record| std::fs::write(record, b"[Trash Info]\nPath=not/absolute\n").unwrap(),
            // Opening a named pipe would wait for a writer for ever.
            |record| {
                use rustix::fs::{CWD, FileType, Mode, mknodat};
                std::fs::remove_file(record).unwrap();
                mknodat(CWD, record, FileType::Fifo, Mode::RUSR, 0).unwrap();
            },
        ];
        for (case, spoil) in cases.into_iter().enumerate() {
            let root = tempdir();
            let home_trash = root.join("Trash");
            let path = root.join("name");
            std::fs::write(&path, b"x").unwrap();
            let id = trash_into(&path, &home_trash).unwrap();
            spoil(&id.info_path);

            let items = list_from(&home_trash).unwrap();
            assert_eq!(items.len(), 1, "{case}");
            assert_eq!(items[0].original_path, Path::new("name"), "{case}");
            assert!(restore(&items[0].id).is_err(), "{case}");
            assert!(id.files_path().exists(), "{case}");
            assert_eq!(empty(Some(&home_trash), items), Vec::new(), "{case}");
            assert!(is_absent(id.files_path()), "{case}");
            assert!(is_absent(&id.info_path), "{case}");
            cleanup(root);
        }
    }

    #[test]
    fn records_are_left_alone_when_their_items_cannot_be_listed() {
        // `files` leads to a disk that isn't mounted: nothing is at the end
        // of the link, or only the empty folder the disk is mounted on.
        for mount_point_exists in [false, true] {
            let root = tempdir();
            let home_trash = root.join("Trash");
            let path = root.join("name");
            std::fs::write(&path, b"x").unwrap();
            let id = trash_into(&path, &home_trash).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&id.info_path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - 2 * STALE_RECORD_AGE)
                .unwrap();
            let away = root.join("disk");
            std::fs::rename(home_trash.join(FILES), root.join("unplugged")).unwrap();
            std::os::unix::fs::symlink(&away, home_trash.join(FILES)).unwrap();
            if mount_point_exists {
                std::fs::create_dir(&away).unwrap();
            }

            let listed = list_from(&home_trash);
            assert_eq!(
                listed.is_err(),
                !mount_point_exists,
                "said, not shown empty"
            );
            assert_eq!(empty(Some(&home_trash), Vec::new()), Vec::new());
            assert!(id.info_path.exists(), "{mount_point_exists}");
            // Plugged in again, the item is there and can be restored.
            let _ = std::fs::remove_dir(&away);
            std::fs::rename(root.join("unplugged"), &away).unwrap();
            assert_eq!(list_from(&home_trash).unwrap().len(), 1);
            assert_eq!(restore(&id).as_ref(), Ok(&path));
            cleanup(root);
        }
    }

    // ── list_from / empty_from ──────────────────────────────────────────

    #[test]
    fn list_from_reports_every_trashed_item() {
        let source_dir = tempdir();
        let home_trash = tempdir().join("Trash");
        let a = source_dir.join("a.txt");
        let b = source_dir.join("b.txt");
        std::fs::write(&a, b"aaa").unwrap();
        std::fs::write(&b, b"bb").unwrap();
        trash_into(&a, &home_trash).unwrap();
        trash_into(&b, &home_trash).unwrap();

        let mut items = list_from(&home_trash).unwrap();
        items.sort_by(|x, y| x.original_path.cmp(&y.original_path));
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].original_path, a);
        assert_eq!(items[0].size, 3);
        assert_eq!(items[0].kind, EntryKind::File);
        assert_eq!(items[1].original_path, b);

        cleanup(source_dir);
        cleanup(home_trash.parent().unwrap().to_path_buf());
    }

    #[test]
    fn list_from_an_empty_or_absent_trash_is_an_empty_list() {
        let home_trash = tempdir().join("Trash");
        assert!(list_from(&home_trash).unwrap().is_empty());
        cleanup(home_trash.parent().unwrap().to_path_buf());
    }

    #[test]
    fn empty_from_removes_files_and_directory_trees_alike() {
        let source_dir = tempdir();
        let home_trash = tempdir().join("Trash");
        let file = source_dir.join("solo.txt");
        std::fs::write(&file, b"x").unwrap();
        let dir = source_dir.join("a-folder");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("nested.txt"), b"x").unwrap();

        trash_into(&file, &home_trash).unwrap();
        trash_into(&dir, &home_trash).unwrap();
        assert_eq!(list_from(&home_trash).unwrap().len(), 2);

        empty_from(&home_trash).unwrap();
        assert!(list_from(&home_trash).unwrap().is_empty());
        assert!(
            std::fs::read_dir(home_trash.join(FILES))
                .unwrap()
                .next()
                .is_none()
        );
        assert!(
            std::fs::read_dir(home_trash.join(INFO))
                .unwrap()
                .next()
                .is_none()
        );

        cleanup(source_dir);
        cleanup(home_trash.parent().unwrap().to_path_buf());
    }

    #[test]
    fn emptying_keeps_a_tree_beyond_the_limits_whole_and_deletes_the_rest() {
        use crate::core::fs::ops::depth_tests::{DeepDir, STACK};
        let dir = DeepDir::new();
        let trash = dir.at("Trash");
        dir.chain("fits", "d", MAX_WALK_DEPTH);
        dir.chain("deep", "d", MAX_WALK_DEPTH + 1);
        std::fs::write(dir.at("deep/first"), b"x").unwrap();
        // Each half can be named, the two together can't.
        let long = "n".repeat(200);
        let inner = dir.chain("long", &long, 15);
        dir.chain("spare", &long, 10);
        std::fs::rename(dir.at("spare"), inner.join(&long)).unwrap();
        for name in ["fits", "deep", "long"] {
            trash_into(&dir.at(name), &trash).unwrap();
        }

        let root = trash.clone();
        let mut undeleted = std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(move || empty_from(&root).unwrap())
            .unwrap()
            .join()
            .unwrap();
        undeleted.sort_by(|a, b| a.name.cmp(&b.name));

        let kept = |name: &str, error| Undeleted {
            name: name.into(),
            error,
        };
        assert_eq!(
            undeleted,
            [
                kept("deep", VfsError::TooDeep),
                kept("long", VfsError::PathTooLong)
            ]
        );
        assert!(!trash.join("files/fits").exists());
        assert!(trash.join("files/deep/first").exists());
        assert!(inner_end(&trash.join("files/long"), &long));
        assert_eq!(list_from(&trash).unwrap().len(), 2);
    }

    /// Whether the 15 folders that can be named from `top` are still there.
    fn inner_end(top: &Path, name: &str) -> bool {
        let mut path = top.to_path_buf();
        path.extend(std::iter::repeat_n(name, 14));
        path.join("end").exists()
    }

    /// A trashed read-only folder that holds a file, which can't be deleted.
    /// `None` when running as root, which ignores mode bits.
    fn trash_undeletable(source: &Path, home_trash: &Path) -> Option<TrashId> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir(source).unwrap();
        std::fs::write(source.join("kept.txt"), b"kept").unwrap();
        let id = trash_into(source, home_trash).unwrap();
        std::fs::set_permissions(id.files_path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = id.files_path().join("probe");
        if std::fs::write(&probe, b"").is_ok() {
            return None;
        }
        Some(id)
    }

    fn make_deletable(id: &TrashId) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(id.files_path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn an_item_that_cannot_be_deleted_stays_listed_and_is_reported() {
        let root = tempdir();
        let home_trash = root.join("Trash");
        // An earlier item of the same name, so the name inside the trash
        // differs from the one the person knows.
        let stuck_path = root.join("stuck");
        std::fs::write(&stuck_path, b"x").unwrap();
        trash_into(&stuck_path, &home_trash).unwrap();
        let Some(stuck) = trash_undeletable(&stuck_path, &home_trash) else {
            cleanup(root);
            return;
        };

        let undeleted = empty_from(&home_trash).unwrap();
        let left = list_from(&home_trash).unwrap();
        make_deletable(&stuck);
        assert_eq!(undeleted.len(), 1);
        assert_eq!(undeleted[0].name, OsString::from("stuck"));
        assert!(matches!(
            undeleted[0].error,
            VfsError::PermissionDenied { .. }
        ));
        // Only the stuck item is left, and it can still be restored.
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, stuck);
        assert_eq!(restore(&stuck).as_ref(), Ok(&stuck_path));
        assert_eq!(std::fs::read(stuck_path.join("kept.txt")).unwrap(), b"kept");
        cleanup(root);
    }

    #[test]
    fn an_item_trashed_while_emptying_is_left_alone() {
        let root = tempdir();
        let home_trash = root.join("Trash");
        let (old, new) = (root.join("old"), root.join("new"));
        std::fs::write(&old, b"old").unwrap();
        std::fs::write(&new, b"new").unwrap();
        trash_into(&old, &home_trash).unwrap();

        let listing = list_from(&home_trash).unwrap();
        let id = trash_into(&new, &home_trash).unwrap();
        assert_eq!(empty(Some(&home_trash), listing), Vec::new());

        let left = list_from(&home_trash).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, id);
        assert_eq!(restore(&id), Ok(new));
        cleanup(root);
    }

    #[test]
    fn an_item_that_took_a_listed_name_while_emptying_is_left_alone() {
        let root = tempdir();
        let home_trash = root.join("Trash");
        let (path, moved) = (root.join("name"), root.join("moved"));
        std::fs::write(&path, b"first").unwrap();
        let first = trash_into(&path, &home_trash).unwrap();

        let listing = list_from(&home_trash).unwrap();
        restore(&first).unwrap();
        std::fs::rename(&path, &moved).unwrap();
        std::fs::write(&path, b"second").unwrap();
        let second = trash_into(&path, &home_trash).unwrap();
        assert_eq!(first.slot(), second.slot(), "the same place in the trash");
        let undeleted = empty(Some(&home_trash), listing);
        assert_eq!(undeleted.len(), 1, "and that is said");
        assert_eq!(undeleted[0].name, "name");

        assert_eq!(restore(&second).as_ref(), Ok(&path));
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        cleanup(root);
    }

    #[test]
    fn a_record_without_an_item_goes_only_once_it_is_old() {
        let root = tempdir();
        let home_trash = root.join("Trash");
        let info_dir = home_trash.join(INFO);
        std::fs::create_dir_all(home_trash.join(FILES)).unwrap();
        std::fs::create_dir_all(&info_dir).unwrap();
        // The new one: another program wrote it and is about to move its
        // item in. The old one: left behind by something long over.
        let (new, old) = (
            info_dir.join("new.trashinfo"),
            info_dir.join("old.trashinfo"),
        );
        std::fs::write(&new, "[Trash Info]\nPath=/new\n").unwrap();
        std::fs::write(&old, "[Trash Info]\nPath=/old\n").unwrap();
        let long_ago = std::time::SystemTime::now() - 2 * STALE_RECORD_AGE;
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();

        assert_eq!(empty_from(&home_trash), Ok(Vec::new()));
        assert!(new.exists());
        assert!(!old.exists());
        cleanup(root);
    }

    /// A trash with one item, listed, and in its `info` an old record without
    /// an item.
    fn listed_with_a_leftover(home_trash: &Path) -> (Vec<TrashedItem>, PathBuf) {
        let path = home_trash.with_file_name("name");
        std::fs::write(&path, b"x").unwrap();
        trash_into(&path, home_trash).unwrap();
        let leftover = home_trash.join(INFO).join("precious.trashinfo");
        std::fs::write(&leftover, b"[Trash Info]\nPath=/x\n").unwrap();
        set_age(&leftover, 2 * STALE_RECORD_AGE);
        (list_from(home_trash).unwrap(), leftover)
    }

    #[test]
    fn nothing_is_removed_through_an_info_folder_that_is_a_link() {
        // Swapped after the listing, or a link all along.
        for swapped in [true, false] {
            let root = tempdir();
            let home_trash = root.join("Trash");
            let (mut items, leftover) = listed_with_a_leftover(&home_trash);
            let (info, away) = (home_trash.join(INFO), root.join("away"));
            std::fs::write(info.join("precious.txt"), b"x").unwrap();
            set_age(&info.join("precious.txt"), 2 * STALE_RECORD_AGE);
            std::fs::rename(&info, &away).unwrap();
            std::os::unix::fs::symlink(&away, &info).unwrap();
            if !swapped {
                items = list_from(&home_trash).unwrap();
            }
            let count = std::fs::read_dir(&away).unwrap().count();

            assert_eq!(empty(Some(&home_trash), items), Vec::new());
            assert_eq!(empty(Some(&home_trash), Vec::new()), Vec::new());
            assert!(list_from(&home_trash).unwrap().is_empty());
            assert_eq!(std::fs::read_dir(&away).unwrap().count(), count);
            assert!(leftover.exists());

            // A restore moves the item, and leaves its record there too.
            let path = root.join("again");
            std::fs::write(&path, b"x").unwrap();
            let id = trash_into(&path, &home_trash).unwrap();
            assert_eq!(restore(&id).as_ref(), Ok(&path));
            assert_eq!(std::fs::read_dir(&away).unwrap().count(), count + 1);
            cleanup(root);
        }
    }

    #[test]
    fn records_of_another_trash_at_the_same_place_are_left_alone() {
        // Another disk was plugged in since the listing, or only one of the
        // two folders is another one.
        for swapped in [&[FILES, INFO][..], &[FILES], &[INFO]] {
            let root = tempdir();
            let home_trash = root.join("Trash");
            let (items, leftover) = listed_with_a_leftover(&home_trash);
            for half in swapped {
                // Kept aside, so the new folder can't get its inode.
                std::fs::rename(home_trash.join(half), root.join(half)).unwrap();
                std::fs::create_dir(home_trash.join(half)).unwrap();
            }
            std::fs::write(&leftover, b"[Trash Info]\nPath=/x\n").unwrap();
            set_age(&leftover, 2 * STALE_RECORD_AGE);
            empty(Some(&home_trash), items);
            assert!(leftover.exists(), "{swapped:?}");
            cleanup(root);
        }
    }

    #[test]
    fn only_files_named_like_a_record_are_cleared() {
        let root = tempdir();
        let home_trash = root.join("Trash");
        let (items, leftover) = listed_with_a_leftover(&home_trash);
        let info = home_trash.join(INFO);
        let folder = info.join("folder.trashinfo");
        std::fs::create_dir(&folder).unwrap();
        for other in [info.join("notes.txt"), folder.join("inner")] {
            std::fs::write(&other, b"x").unwrap();
            set_age(&other, 2 * STALE_RECORD_AGE);
        }
        set_age(&folder, 2 * STALE_RECORD_AGE);
        assert_eq!(empty(Some(&home_trash), items), Vec::new());
        assert!(!leftover.exists());
        assert!(info.join("notes.txt").exists());
        assert!(folder.join("inner").exists());
        cleanup(root);
    }

    #[test]
    fn a_record_that_is_too_long_is_no_record() {
        let root = tempdir();
        let home_trash = root.join("Trash");
        let path = root.join("name");
        std::fs::write(&path, b"x").unwrap();
        let id = trash_into(&path, &home_trash).unwrap();
        let mut record = std::fs::read(&id.info_path).unwrap();
        for (length, usable) in [(MAX_RECORD, true), (MAX_RECORD + 1, false)] {
            record.resize(length as usize, b'\n');
            std::fs::write(&id.info_path, &record).unwrap();
            assert_eq!(read_record(&id.info_path).is_ok(), usable, "{length}");
            let listed = list_from(&home_trash).unwrap();
            assert_eq!(listed[0].original_path == path, usable, "{length}");
        }
        cleanup(root);
    }

    #[test]
    fn a_trash_whose_items_cannot_be_looked_at_is_not_shown_empty() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempdir();
        let home_trash = root.join("Trash");
        let path = root.join("name");
        std::fs::write(&path, b"x").unwrap();
        let id = trash_into(&path, &home_trash).unwrap();
        let mode = |bits| {
            let mode = std::fs::Permissions::from_mode(bits);
            std::fs::set_permissions(home_trash.join(FILES), mode).unwrap();
        };
        // The names can be read, and nothing else.
        mode(0o400);
        let as_root = std::fs::symlink_metadata(id.files_path()).is_ok();
        let listed = list_from(&home_trash);
        mode(0o700);
        assert!(as_root || listed.is_err());
        cleanup(root);
    }

    #[test]
    fn a_trash_that_cannot_be_read_is_an_error_and_nothing_is_deleted() {
        let root = tempdir();
        let home_trash = root.join("Trash");
        let path = root.join("name");
        std::fs::write(&path, b"x").unwrap();
        let id = trash_into(&path, &home_trash).unwrap();
        // A plain file where the records belong can't be listed.
        std::fs::remove_dir_all(home_trash.join(INFO)).unwrap();
        std::fs::write(home_trash.join(INFO), b"").unwrap();

        assert!(empty_from(&home_trash).is_err());
        assert!(id.files_path().exists());
        cleanup(root);
    }

    // ── delete_permanently ───────────────────────────────────────────────

    #[test]
    fn delete_permanently_removes_a_plain_file() {
        let dir = tempdir();
        let file = dir.join("gone.txt");
        std::fs::write(&file, b"x").unwrap();
        delete_permanently(&file).unwrap();
        assert!(!file.exists());
        cleanup(dir);
    }

    #[test]
    fn delete_permanently_removes_a_directory_tree() {
        let dir = tempdir();
        let sub = dir.join("tree");
        std::fs::create_dir_all(sub.join("nested")).unwrap();
        std::fs::write(sub.join("nested/leaf.txt"), b"x").unwrap();
        delete_permanently(&sub).unwrap();
        assert!(!sub.exists());
        cleanup(dir);
    }

    #[test]
    fn delete_permanently_never_follows_a_symlinked_directory() {
        let dir = tempdir();
        let real = dir.join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("keep.txt"), b"x").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        delete_permanently(&link).unwrap();

        assert!(!link.exists(), "the symlink itself is gone");
        assert!(
            real.join("keep.txt").exists(),
            "the real target is untouched"
        );

        cleanup(dir);
    }
}
