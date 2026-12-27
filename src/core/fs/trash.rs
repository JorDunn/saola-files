//! Freedesktop Trash spec (v1.0) implementation — hand-rolled, local-only.
//! [`trash`] moves a path into the appropriate trash directory (the home
//! trash, or a cross-device `$topdir/.Trash[-uid]` fallback) and writes its
//! `.trashinfo` sidecar; [`restore`] is its exact inverse — see
//! [`TrashId`]'s doc comment, which is also precisely what a future undo
//! stack's "undo a trash-delete" must call. [`list`]/[`empty`] serve
//! `ui::trashview`; [`delete_permanently`] is the local-only recursive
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
//! **Known, stated gap:** [`list`]/[`empty`] only ever look at the *home*
//! trash (`$XDG_DATA_HOME/Trash`) — see [`list`]'s doc comment. [`trash`]
//! itself fully supports the cross-device `$topdir/.Trash[-uid]` fallback
//! (an item trashed from a different filesystem really does get trashed,
//! `gio trash --list` just won't be the tool that shows it), but
//! `ui::trashview` has no registry of "every topdir something has ever
//! been trashed from" to enumerate there too.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::core::fs::MAX_WALK_DEPTH;
use crate::core::fs::entry::EntryKind;
use crate::core::fs::format::local_zone;
use crate::core::places::{decode_percent, encode_percent};
use crate::core::vfs::{Location, VfsError};
use crate::modules::local::rename_noreplace_blocking;
use crate::tr;

/// Trash-dir subdirectory names, per spec.
const FILES: &str = "files";
const INFO: &str = "info";
const TRASHINFO_SUFFIX: &str = "trashinfo";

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
}

impl TrashId {
    /// Where the trashed bytes actually live right now. `ui::trashview`
    /// doesn't need this itself (it only ever restores/empties by
    /// `TrashId`), but a future "preview before restoring" affordance
    /// would, so it's exposed rather than kept fully opaque.
    pub fn files_path(&self) -> &Path {
        &self.files_path
    }
}

/// One row `ui::trashview` renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashedItem {
    pub id: TrashId,
    /// Where it came from — restoring puts it back exactly here.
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
///   ([`VfsError::CrossDevice`]).
///
/// The sidecar goes last, so a failure between the two steps leaves a
/// restored item and a stale record, never an item without a record.
pub fn restore(id: &TrashId) -> Result<PathBuf, VfsError> {
    let contents = fs::read_to_string(&id.info_path).map_err(|err| path_err(&id.info_path, err))?;
    let info = TrashInfo::parse(&contents).ok_or_else(|| VfsError::Other {
        message: tr!(
            "trash-bad-record",
            path = id.info_path.display().to_string()
        ),
    })?;

    let original = match &id.topdir {
        Some(topdir) => topdir.join(&info.path),
        None => info.path,
    };
    let parent_exists = match original.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.exists(),
        _ => true,
    };
    if !parent_exists {
        return Err(VfsError::NotFound {
            location: original
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        });
    }

    move_noreplace(&id.files_path, &original)?;
    if let Err(err) = fs::remove_file(&id.info_path) {
        // The item is safely back — an orphaned `.trashinfo` is cosmetic
        // clutter, not a lost file, so this doesn't fail the restore.
        eprintln!(
            "skidbladnir: restored {} but couldn't remove its trash record {}: {err}",
            original.display(),
            id.info_path.display()
        );
    }
    Ok(original)
}

/// Enumerates the home trash's contents for `ui::trashview`. **Only the
/// home trash** (`$XDG_DATA_HOME/Trash`) — see the module doc comment's
/// stated gap on why cross-device `$topdir/.Trash[-uid]` entries aren't
/// enumerable here. One bad `.trashinfo`/missing `files/` entry is skipped
/// with a stderr warning rather than failing the whole listing, matching
/// `modules::local::list_blocking`'s own "one bad entry doesn't sink the
/// rest" posture.
pub fn list() -> Result<Vec<TrashedItem>, VfsError> {
    match home_trash_dir() {
        Some(home_trash) => list_from(&home_trash),
        None => Ok(Vec::new()),
    }
}

/// Empties the home trash of what it held when the call started, and returns
/// the items that couldn't be deleted. One stubborn item doesn't stop the
/// rest, and it keeps its record; an item trashed meanwhile is left alone.
/// `Err` means the trash couldn't be read, and nothing was deleted. Never
/// follows a symlinked trash entry (see
/// [`remove_path_never_following_symlinks`]).
pub fn empty() -> Result<Vec<Undeleted>, VfsError> {
    match home_trash_dir() {
        Some(home_trash) => empty_from(&home_trash),
        None => Ok(Vec::new()),
    }
}

/// Removes `path` and everything in it without ever following a symlink — the
/// local-only "skip the trash" path for Shift+Delete and for any backend
/// `Caps::TRASH` doesn't cover (today, only the local backend claims it —
/// see the module doc comment).
pub fn delete_permanently(path: &Path) -> Result<(), VfsError> {
    remove_path_never_following_symlinks(path)
}

// ── Testable cores (env-free — see each public wrapper above) ─────────────

/// `pub(crate)`, not private: `core::fs::undo`'s own temp-dir tests reuse
/// this exact testable core to produce a real `TrashId` to restore
/// (Stage 10) — the alternative would be touching the real `$HOME` trash
/// via the public [`trash`] wrapper, which CLAUDE.md's "never
/// `std::env::set_var` in a test" rule rules out redirecting.
pub(crate) fn trash_into(path: &Path, home_trash: &Path) -> Result<TrashId, VfsError> {
    trash_to(path, resolve_trash_target(path, home_trash)?, local_zone())
}

/// [`trash_into`] once the trash directory is known, so a test can play
/// another disk's trash.
fn trash_to(path: &Path, target: TrashTarget, zone: &TimeZone) -> Result<TrashId, VfsError> {
    let name = path.file_name().ok_or_else(|| VfsError::Other {
        message: tr!("trash-no-file-name", path = path.display().to_string()),
    })?;
    let (files_path, info_path) = pick_unique_slot(&target.files_dir, &target.info_dir, name)?;

    let path_field_source: &Path = match &target.topdir {
        Some(topdir) => path.strip_prefix(topdir).unwrap_or(path),
        None => path,
    };
    let encoded_path = encode_percent(path_field_source.as_os_str().as_bytes());
    let contents = format!(
        "[Trash Info]\nPath={encoded_path}\nDeletionDate={}\n",
        deletion_date_in(SystemTime::now(), zone)
    );
    move_into_slot(path, &files_path, &info_path, &contents)?;

    Ok(TrashId {
        info_path,
        files_path,
        topdir: target.topdir,
    })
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
    write_new_file(info_path, contents.as_bytes()).map_err(|err| path_err(info_path, err))?;
    if let Err(err) = move_noreplace(path, files_path) {
        let _ = fs::remove_file(info_path);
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

fn list_from(home_trash: &Path) -> Result<Vec<TrashedItem>, VfsError> {
    let info_dir = home_trash.join(INFO);
    let files_dir = home_trash.join(FILES);

    let entries = match fs::read_dir(&info_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(path_err(&info_dir, err)),
    };

    let mut items = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let info_path = entry.path();
        if info_path.extension().and_then(|e| e.to_str()) != Some(TRASHINFO_SUFFIX) {
            continue;
        }
        let Ok(contents) = fs::read_to_string(&info_path) else {
            eprintln!("skidbladnir: couldn't read {}", info_path.display());
            continue;
        };
        let Some(info) = TrashInfo::parse(&contents) else {
            eprintln!(
                "skidbladnir: {} isn't a valid .trashinfo file — skipping",
                info_path.display()
            );
            continue;
        };
        let Some(stem) = info_path.file_stem() else {
            continue;
        };
        let files_path = files_dir.join(stem);
        let Ok(meta) = fs::symlink_metadata(&files_path) else {
            eprintln!(
                "skidbladnir: {} has no matching trashed file at {} — skipping",
                info_path.display(),
                files_path.display()
            );
            continue;
        };
        items.push(TrashedItem {
            id: TrashId {
                info_path,
                files_path,
                topdir: None,
            },
            original_path: info.path,
            deletion_date: info.deletion_date,
            kind: kind_from_metadata(&meta),
            size: meta.len(),
            is_symlink: meta.file_type().is_symlink(),
        });
    }
    Ok(items)
}

fn empty_from(home_trash: &Path) -> Result<Vec<Undeleted>, VfsError> {
    empty_listed(home_trash, TrashListing::take(home_trash)?)
}

/// How old a record without an item must be before [`empty_listed`] removes
/// it. A trashing program writes the record first and may then need a long
/// time to copy the item in from another disk, so a younger one may belong
/// to an item that is still on its way.
const STALE_RECORD_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// What the trash held at one moment: the only things emptying may touch.
struct TrashListing {
    /// Each name in `files/`, with which file it was ([`file_identity`];
    /// `None` if that couldn't be read).
    items: Vec<(OsString, Option<(u64, u64)>)>,
    /// Every name in `info/`.
    records: HashSet<OsString>,
}

impl TrashListing {
    /// Reads `files/` before `info/`. A record is written before its item
    /// arrives, so every item listed here has its record listed too.
    fn take(home_trash: &Path) -> Result<Self, VfsError> {
        let files_dir = home_trash.join(FILES);
        let items = names_in(&files_dir)?
            .into_iter()
            .map(|name| {
                let identity = file_identity(&files_dir.join(&name)).ok();
                (name, identity)
            })
            .collect();
        let records = names_in(&home_trash.join(INFO))?.into_iter().collect();
        Ok(TrashListing { items, records })
    }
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

/// Device and inode: tells a listed item from another one that has taken
/// its name since.
fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
    fs::symlink_metadata(path).map(|meta| (meta.dev(), meta.ino()))
}

/// [`empty_from`] once the listing is taken, so a test can change the trash
/// in between.
///
/// Each item goes before its record: until the record is gone no other
/// program can take the name, and a failure leaves the item listed.
fn empty_listed(home_trash: &Path, listing: TrashListing) -> Result<Vec<Undeleted>, VfsError> {
    let files_dir = home_trash.join(FILES);
    let info_dir = home_trash.join(INFO);
    let TrashListing { items, mut records } = listing;
    let mut undeleted = Vec::new();

    for (name, listed) in items {
        let files_path = files_dir.join(&name);
        let mut record = name.clone();
        record.push(".");
        record.push(TRASHINFO_SUFFIX);
        // Taken out whatever happens next, so the loop over leftover
        // records below never sees a record that has an item.
        let has_record = records.remove(&record);
        let info_path = info_dir.join(record);

        let removed = match file_identity(&files_path) {
            // Restored or replaced since the listing: not ours to delete.
            Ok(now) if listed != Some(now) => continue,
            Ok(_) => remove_path_never_following_symlinks(&files_path),
            Err(err) => Err(path_err(&files_path, err)),
        };
        if let Err(err) = removed {
            if is_absent(&files_path) {
                continue; // someone else took it out, and its record is theirs
            }
            eprintln!(
                "skidbladnir: couldn't remove {} while emptying the trash: {err}",
                files_path.display()
            );
            undeleted.push(Undeleted {
                name: original_name(&info_path).unwrap_or(name),
                error: err,
            });
            continue;
        }
        if has_record {
            remove_record(&info_path);
        }
    }

    for record in records {
        let info_path = info_dir.join(&record);
        let item = files_dir.join(Path::new(&record).file_stem().unwrap_or(&record));
        if is_stale(&info_path) && is_absent(&item) {
            remove_record(&info_path);
        }
    }
    Ok(undeleted)
}

/// Removes something from `info/`. Its item is already gone, so a failure
/// is only clutter and is logged, not reported.
fn remove_record(info_path: &Path) {
    if let Err(err) = remove_path_never_following_symlinks(info_path) {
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

/// The name an item had before it was trashed, from its record.
fn original_name(info_path: &Path) -> Option<OsString> {
    let info = TrashInfo::parse(&fs::read_to_string(info_path).ok()?)?;
    info.path.file_name().map(OsStr::to_owned)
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
    let uid = current_uid()?;
    resolve_topdir_trash(&topdir, uid)
}

/// The cross-device half of [`resolve_trash_target`], factored out purely
/// so it's unit-testable against a real temp directory standing in for
/// `topdir` — genuinely triggering the *device-comparison* decision above
/// needs two real filesystems, which isn't something a unit test can fake,
/// but everything this function does (sticky-bit/symlink validation,
/// falling back to `.Trash-$uid`) is our own logic over an ordinary
/// directory and is exactly what the stage's "topdir fallback" test
/// exercises.
fn resolve_topdir_trash(topdir: &Path, uid: u32) -> Result<TrashTarget, VfsError> {
    let shared = topdir.join(".Trash");
    if is_valid_shared_trash(&shared) {
        let uid_dir = shared.join(uid.to_string());
        if ensure_uid_owned_dir(&uid_dir).is_ok() {
            let files_dir = uid_dir.join(FILES);
            let info_dir = uid_dir.join(INFO);
            if create_trash_subdirs(&files_dir, &info_dir).is_ok() {
                return Ok(TrashTarget {
                    files_dir,
                    info_dir,
                    topdir: Some(topdir.to_path_buf()),
                });
            }
        }
    }

    let fallback = topdir.join(format!(".Trash-{uid}"));
    ensure_uid_owned_dir(&fallback).map_err(|err| VfsError::Other {
        message: tr!(
            "trash-no-directory",
            path = topdir.display().to_string(),
            reason = err.to_string()
        ),
    })?;
    let files_dir = fallback.join(FILES);
    let info_dir = fallback.join(INFO);
    create_trash_subdirs(&files_dir, &info_dir)?;
    Ok(TrashTarget {
        files_dir,
        info_dir,
        topdir: Some(topdir.to_path_buf()),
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

/// Creates `dir` (mode `0700`) if it doesn't exist; if it does, only
/// accepts it when it's a real directory, never a symlink — the same
/// "don't trust a symlinked trash directory" posture [`is_valid_shared_trash`]
/// takes for the shared `.Trash` case.
fn ensure_uid_owned_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            tr!("trash-not-a-directory", path = dir.display().to_string()),
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new().mode(0o700).create(dir)
        }
        Err(err) => Err(err),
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

fn write_new_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(contents)
}

/// Removes `path`: with everything in it, if it's a real directory (never a
/// symlink — `symlink_metadata`'s `is_dir()` is `false` for a symlink even
/// when it points at a directory, matching `modules::local::
/// entry_from_metadata`'s own "never resolved" posture); as a single
/// `remove_file` (which unlinks, not follows) otherwise — covering plain
/// files and symlinks alike in one branch.
///
/// A tree beyond the limits ([`check_limits`]) is refused while it is still
/// whole.
fn remove_path_never_following_symlinks(path: &Path) -> Result<(), VfsError> {
    let failed = |err| path_err(path, err);
    check_limits(path)?;
    // Still to be done, last first: a folder is put back, as `emptied`, below
    // what it holds. A list instead of a function that calls itself, so depth
    // costs memory and not stack.
    let mut pending = vec![(path.to_path_buf(), 0, false)];
    while let Some((path, depth, emptied)) = pending.pop() {
        if emptied {
            fs::remove_dir(&path).map_err(failed)?;
        } else if !fs::symlink_metadata(&path).map_err(failed)?.is_dir() {
            fs::remove_file(&path).map_err(failed)?;
        } else if depth >= MAX_WALK_DEPTH {
            return Err(VfsError::TooDeep); // it grew since the check
        } else {
            let entries = fs::read_dir(&path).map_err(failed)?;
            pending.push((path, depth, true));
            for entry in entries {
                pending.push((entry.map_err(failed)?.path(), depth + 1, false));
            }
        }
    }
    Ok(())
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

fn home_trash_dir() -> Option<PathBuf> {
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
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    // ── tiny temp-dir helpers, matching `modules::local`'s/`core::fs::ops`'s
    // own copies (each test module keeps its own — see those files' docs) ──

    fn tempdir() -> PathBuf {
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

    fn cleanup(dir: PathBuf) {
        let _ = std::fs::remove_dir_all(dir);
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

        let target = resolve_topdir_trash(&topdir, 1000).unwrap();
        assert_eq!(target.files_dir, shared.join("1000").join(FILES));
        assert_eq!(target.info_dir, shared.join("1000").join(INFO));
        assert_eq!(target.topdir.as_deref(), Some(topdir.as_path()));
        assert!(target.files_dir.is_dir());

        cleanup(topdir);
    }

    #[test]
    fn resolve_topdir_trash_falls_back_when_shared_trash_is_missing() {
        let topdir = tempdir();
        // No `.Trash` at all.
        let target = resolve_topdir_trash(&topdir, 1000).unwrap();
        assert_eq!(target.files_dir, topdir.join(".Trash-1000").join(FILES));
        assert!(target.files_dir.is_dir());
        cleanup(topdir);
    }

    #[test]
    fn resolve_topdir_trash_falls_back_when_shared_trash_has_no_sticky_bit() {
        let topdir = tempdir();
        std::fs::create_dir(topdir.join(".Trash")).unwrap();
        // Default temp-dir permissions have no sticky bit.
        let target = resolve_topdir_trash(&topdir, 1000).unwrap();
        assert_eq!(target.files_dir, topdir.join(".Trash-1000").join(FILES));
        cleanup(topdir);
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
        let target = resolve_topdir_trash(&topdir, 1000).unwrap();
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
        let record = format!("[Trash Info]\nPath={}\n", away.join("name").display());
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

        let listing = TrashListing::take(&home_trash).unwrap();
        let id = trash_into(&new, &home_trash).unwrap();
        assert_eq!(empty_listed(&home_trash, listing), Ok(Vec::new()));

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

        let listing = TrashListing::take(&home_trash).unwrap();
        restore(&first).unwrap();
        std::fs::rename(&path, &moved).unwrap();
        std::fs::write(&path, b"second").unwrap();
        let second = trash_into(&path, &home_trash).unwrap();
        assert_eq!(first, second, "the same place in the trash");
        assert_eq!(empty_listed(&home_trash, listing), Ok(Vec::new()));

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
