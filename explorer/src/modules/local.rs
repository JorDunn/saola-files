//! `LocalBackend` — the only place in the app allowed to touch `std::fs`
//! directly (CLAUDE.md's rule: all file access goes through a `Backend`).
//! Always compiled, no feature gate: local disk access is the baseline
//! every build ships.
//!
//! Every `std::fs` call runs inside `tokio::task::spawn_blocking`. This
//! module deliberately never calls `tokio::fs` (which does its own
//! internal blocking dispatch): going through `std::fs` directly keeps
//! every blocking call visible in one place and keeps us on
//! `DirEntry::metadata`/`fs::symlink_metadata` exactly, which — per the Rust
//! docs — do not follow a symlink, matching the no-panic, never-follow
//! rule.
//!
//! **`watch()` (Stage 5).** Real inotify, via the `inotify` crate's async
//! `stream` feature (see the dated survey comment in `Cargo.toml`) — no
//! polling, per CLAUDE.md's "signal, never poll" rule. [`watch`] itself
//! stays synchronous (`Inotify::init`/`Watches::add` are fast syscalls; a
//! failure there — e.g. the directory doesn't exist, or the process is out
//! of inotify watches — degrades to `None`, same as a backend that never
//! had `Caps::WATCH`), and spawns [`process_watch_stream`] onto the shared
//! tokio runtime to translate raw kernel events into [`DirEvent`]s and
//! `try_send` them across a bounded `futures::channel::mpsc` — the exact
//! same type `iced::futures::channel::mpsc` names (this crate's `core`/
//! `modules` layers stay iced-free by depending on the `futures` crate
//! directly rather than through `iced`; see `core::vfs`'s `ReadStream`/
//! `WriteSink` for the same pattern already established there — `Cargo.lock`
//! only ever resolves one `futures` in the graph, so the types are
//! identical either way `use` names them).
//!
//! The task, and with it the inotify instance (a per-user limit that other
//! programs share), lasts as long as the returned stream: dropping the stream
//! ends it, also when nothing ever changes in the folder.
//!
//! **The folder going away.** The stream also ends by itself when what is at
//! the watched path is no longer the folder that was there: it was deleted,
//! renamed or replaced, a folder above it was, its disk was unmounted, or
//! something was mounted over it. The folder's own watch is silent about most
//! of that (all of it while another program holds the folder), so the folders
//! above are watched as well, and the mount table (`core::mounts`). Whether it
//! is still the same folder is told by its device and file numbers.
//!
//! Two inotify gotchas this stage handles explicitly (verified against the
//! `inotify` crate's own docs, see `EventMask`):
//! - **Renames split across two raw events** (`IN_MOVED_FROM`/
//!   `IN_MOVED_TO`, correlated by a shared `cookie`) that aren't guaranteed
//!   to arrive back-to-back — [`process_watch_stream`] holds a
//!   `MOVED_FROM` pending for up to [`RENAME_PAIR_WINDOW`] waiting for its
//!   `MOVED_TO` partner; if no partner shows up in time (the file was
//!   moved *out* of the watched directory), the pending half is emitted as
//!   a plain [`DirEvent::Removed`] instead of holding it forever. A bare
//!   `MOVED_TO` with no pending partner (moved *in* from elsewhere) is
//!   emitted immediately as [`DirEvent::Created`] — there's nothing to
//!   wait for.
//! - **Queue overflow** (`EventMask::Q_OVERFLOW`, or this backend's own
//!   bridge channel filling up because the consumer fell behind) means the
//!   backend can no longer promise it reported every change — see
//!   [`DirEvent::Overflow`]'s docs for why the recovery is a full re-list,
//!   not an attempt to reconcile.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::future::Future;
use std::io;
use std::ops::ControlFlow;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::SinkExt;
use futures::channel::{mpsc, oneshot};
use futures::future;
use futures::sink::Sink;
use futures::stream::{self, BoxStream, StreamExt};
use inotify::{Event, EventMask, EventStream, Inotify, WatchDescriptor, WatchMask, Watches};
use tokio::task::JoinHandle;
use tokio::time::Instant as TokioInstant;

use crate::core::fs::entry::{EntryKind, FileEntry};
use crate::core::mounts;
use crate::core::vfs::{
    Backend, Caps, DirEvent, FileId, Folder, FsStats, LinkTarget, Location, ReadStream, VfsError,
    WriteOptions, WriteSink,
};

pub(crate) mod folder;
#[cfg(test)]
mod probe;

use folder::LocalFolder;

/// How long after the watched folder changed its place the watch ends. Long
/// enough for a program that replaces a folder in two steps to be done, so
/// that the folder is not read in between and reported as gone.
const SETTLE: Duration = Duration::from_millis(100);

/// Bytes read/written per chunk on `read`/`write` — big enough that a
/// multi-gigabyte file doesn't produce an absurd number of channel sends,
/// small enough that a slow consumer doesn't force buffering a huge chunk.
const CHUNK_SIZE: usize = 64 * 1024;

/// How many chunks may sit in the read/write channel before the producer
/// blocks — bounded, per CLAUDE.md's async-bridging rule (never an
/// unbounded channel).
const CHANNEL_CAPACITY: usize = 4;

/// Raw inotify read buffer size, in bytes — comfortably more than one
/// `inotify_event` plus a `NAME_MAX`-length filename, so an ordinary burst
/// doesn't force multiple syscalls to drain a single wakeup. (The crate's
/// own docs warn a `Vec::with_capacity` alone is wrong here — it has
/// reserved capacity but length `0` — so this is built with `vec![0u8; N]`
/// everywhere it's used.)
const WATCH_BUFFER_BYTES: usize = 4096;

/// How many translated [`DirEvent`]s may sit in [`LocalBackend::watch`]'s
/// bridge channel before `try_send` starts failing (CLAUDE.md: bounded,
/// `try_send`, never blocking) — past this, [`process_watch_stream`] stops
/// trying to deliver individual events and owes the consumer one
/// [`DirEvent::Overflow`] instead (see the module docs' "queue overflow"
/// gotcha).
const WATCH_CHANNEL_CAPACITY: usize = 64;

/// How long a `MOVED_FROM` may sit unpaired before [`process_watch_stream`]
/// gives up waiting for its `MOVED_TO` and emits a plain
/// [`DirEvent::Removed`] instead (see the module docs' rename-pairing
/// gotcha).
const RENAME_PAIR_WINDOW: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
pub struct LocalBackend;

impl LocalBackend {
    pub const SCHEME: &'static str = "file";

    pub fn new() -> Self {
        LocalBackend
    }
}

/// Turn a `std::io::Error` into a human-worded [`VfsError`], mapping the
/// kinds that have a specific wording and falling back to
/// [`VfsError::Other`] otherwise. `location` names *what the human asked
/// for*, not raw OS path syntax.
fn io_error(location: &Location, err: io::Error) -> VfsError {
    match err.kind() {
        io::ErrorKind::NotFound => VfsError::NotFound {
            location: location.to_string(),
        },
        io::ErrorKind::PermissionDenied => VfsError::PermissionDenied {
            location: location.to_string(),
        },
        io::ErrorKind::AlreadyExists => VfsError::AlreadyExists {
            location: location.to_string(),
        },
        io::ErrorKind::NotADirectory => VfsError::NotADirectory {
            location: location.to_string(),
        },
        io::ErrorKind::IsADirectory => VfsError::IsADirectory {
            location: location.to_string(),
        },
        io::ErrorKind::CrossesDevices => VfsError::CrossDevice {
            message: format!("{location}: {err}"),
        },
        io::ErrorKind::InvalidFilename => VfsError::PathTooLong,
        _ => VfsError::Other {
            message: format!("{location}: {err}"),
        },
    }
}

/// Build a [`FileEntry`] from a `symlink_metadata`-equivalent result —
/// never a followed `metadata()`.
fn entry_from_metadata(name: OsString, meta: &fs::Metadata) -> FileEntry {
    let file_type = meta.file_type();
    let kind = if file_type.is_symlink() {
        EntryKind::Other
    } else if file_type.is_dir() {
        EntryKind::Directory
    } else if file_type.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    FileEntry {
        name,
        kind,
        size: meta.len(),
        modified: meta.modified().ok(),
        is_symlink: file_type.is_symlink(),
        // `st_mode & 0o7777`: the permission bits alone, without the file-
        // type bits `st_mode`'s upper bits also carry (`kind`/`is_symlink`
        // already cover that) — `Permissions::mode()` returns the full
        // `st_mode`, so this masks it down to just what a `chmod` argument
        // or an `rwxr-xr-x` rendering wants (`ui::dialogs::properties`).
        mode: Some(meta.permissions().mode() & 0o7777),
    }
}

/// Run a blocking closure on the blocking pool, turning a `JoinError`
/// (the task panicked) into a worded [`VfsError`] rather than propagating
/// a panic — the no-panic rule extends to background work.
async fn run_blocking<F, T>(location: &Location, f: F) -> Result<T, VfsError>
where
    F: FnOnce() -> Result<T, VfsError> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => result,
        Err(join_err) => Err(VfsError::Other {
            message: crate::tr!(
                "vfs-internal-working",
                location = location.to_string(),
                detail = join_err.to_string()
            ),
        }),
    }
}

/// The entries, and whether one of them had to be left out.
fn list_blocking(location: &Location) -> Result<(Vec<FileEntry>, bool), VfsError> {
    let read_dir = fs::read_dir(&location.path).map_err(|err| io_error(location, err))?;
    Ok(examine(location, read_dir))
}

/// The entries behind `items`, and whether one of them had to be left out.
/// Apart from [`list_blocking`] so that a test can delete an item between the
/// two steps.
fn examine(
    location: &Location,
    items: impl Iterator<Item = io::Result<fs::DirEntry>>,
) -> (Vec<FileEntry>, bool) {
    let mut entries = Vec::new();
    let mut left_out = false;
    for item in items {
        let item = match item {
            Ok(item) => item,
            Err(err) => {
                // One unreadable entry (e.g. a race with a concurrent
                // delete) doesn't sink the whole listing.
                eprintln!("skidbladnir: skipping an entry in {location}: {err}");
                left_out = true;
                continue;
            }
        };
        // `DirEntry::metadata` on Unix uses `fstatat` without
        // `AT_SYMLINK_FOLLOW` — it does not traverse a symlink, matching
        // `symlink_metadata` exactly, without a second path lookup.
        let meta = match item.metadata() {
            Ok(meta) => meta,
            // Deleted since its name was read: it is not there to leave out.
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                eprintln!(
                    "skidbladnir: skipping {:?} in {location}: {err}",
                    item.file_name()
                );
                left_out = true;
                continue;
            }
        };
        entries.push(entry_from_metadata(item.file_name(), &meta));
    }
    (entries, left_out)
}

fn metadata_blocking(location: &Location) -> Result<FileEntry, VfsError> {
    let meta = fs::symlink_metadata(&location.path).map_err(|err| io_error(location, err))?;
    let name = location
        .path
        .file_name()
        .map(OsString::from)
        .unwrap_or_default();
    Ok(entry_from_metadata(name, &meta))
}

fn mkdir_blocking(location: &Location) -> Result<(), VfsError> {
    fs::create_dir(&location.path).map_err(|err| io_error(location, err))
}

fn rename_blocking(from: &Location, to: &Location) -> Result<(), VfsError> {
    fs::rename(&from.path, &to.path).map_err(|err| io_error(from, err))
}

/// [`LocalBackend::rename_noreplace`]: the kernel's atomic no-replace
/// rename, plus the case-only rename it can't do by itself. `core::fs::trash`
/// calls it directly, being blocking code itself.
pub(crate) fn rename_noreplace_blocking(from: &Location, to: &Location) -> Result<(), VfsError> {
    rename_noreplace_or_respell(from, to, renameat2_noreplace, is_same_entry)
}

/// [`rename_noreplace_blocking`]'s decision, with the system call and the
/// same-entry check as parameters: a test can then play a case-insensitive
/// folder on a disk that has none.
fn rename_noreplace_or_respell(
    from: &Location,
    to: &Location,
    syscall: impl Fn(&Path, &Path) -> rustix::io::Result<()>,
    same_entry: impl Fn(&Path, &Path) -> bool,
) -> Result<(), VfsError> {
    match rename_noreplace_with(from, to, syscall) {
        Err(VfsError::AlreadyExists { .. }) if same_entry(&from.path, &to.path) => {
            rename_through_temp(from, to)
        }
        other => other,
    }
}

/// `renameat2(2)` with `RENAME_NOREPLACE` via rustix (a direct syscall, no
/// libc): the kernel checks and renames in one step.
fn renameat2_noreplace(from: &Path, to: &Path) -> rustix::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)
}

/// Renames through `syscall`, or through a checked fallback where that call
/// isn't available: `ENOSYS` (an old kernel, some FUSE filesystems),
/// `EINVAL` (a filesystem that doesn't know the flag, such as NFS) and
/// `EOPNOTSUPP`. `syscall` is a parameter so a test can play such a
/// filesystem.
///
/// **The fallback is not atomic.** It looks (without following a symlink)
/// and then calls `rename(2)`, which replaces: a file another program
/// creates at `to` in the microseconds between the two is lost. Nothing
/// that was there when we looked can be. `EINVAL` also means "a folder into
/// itself"; the fallback's `rename` then refuses it the same way.
fn rename_noreplace_with(
    from: &Location,
    to: &Location,
    syscall: impl Fn(&Path, &Path) -> rustix::io::Result<()>,
) -> Result<(), VfsError> {
    use rustix::io::Errno;
    let taken = || VfsError::AlreadyExists {
        location: to.to_string(),
    };
    match syscall(&from.path, &to.path) {
        Ok(()) => Ok(()),
        Err(Errno::EXIST) => Err(taken()),
        Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => {
            match fs::symlink_metadata(&to.path) {
                Ok(_) => Err(taken()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => rename_blocking(from, to),
                Err(err) => Err(io_error(to, err)),
            }
        }
        Err(errno) => Err(io_error(from, io::Error::from(errno))),
    }
}

/// Whether `to` is just another spelling of the directory entry `from`: a
/// case-insensitive folder (vfat, or ext4/tmpfs with casefolding) finds
/// `a` when asked for `A`.
///
/// Anything that can't be checked is "no", so the caller refuses the rename.
fn is_same_entry(from: &Path, to: &Path) -> bool {
    let Some(Ok(entries)) = to.parent().map(fs::read_dir) else {
        return false;
    };
    is_same_entry_among(from, to, entries.map(|entry| entry.map(|e| e.file_name())))
}

/// [`is_same_entry`] given the names in `to`'s folder. Each check rules out
/// a taken name that is *not* `from` respelled:
///
/// - another folder: `to` can be a different hard link to the same file;
/// - another inode: `to` respells some other entry (`a` -> `OTHER` next to
///   `other`);
/// - `to` listed exactly as spelled: a second hard link in this folder.
///
/// The rename that follows is no-replace either way, so a wrong "yes" could
/// not lose a file. It would send `from` through a temporary name for
/// nothing, and leave it there if the app were killed at that moment.
fn is_same_entry_among(
    from: &Path,
    to: &Path,
    mut entries: impl Iterator<Item = io::Result<OsString>>,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Some(folder), Some(new_name)) = (to.parent(), to.file_name()) else {
        return false;
    };
    if from.parent() != Some(folder) {
        return false;
    }
    let (Ok(a), Ok(b)) = (fs::symlink_metadata(from), fs::symlink_metadata(to)) else {
        return false;
    };
    if a.dev() != b.dev() || a.ino() != b.ino() {
        return false;
    }
    // `all` stops at the first unreadable entry or exact match: both "no".
    entries.all(|entry| entry.is_ok_and(|name| name != new_name))
}

/// Renames an entry to another spelling of its own name. `rename(2)` can't:
/// source and target are one inode, so it reports success and does nothing.
/// So the entry goes to a temporary name first, which frees both spellings.
/// Both steps are no-replace. If the second fails the first is undone; if
/// that fails too, the error names the temporary file. (A crash between the
/// two steps leaves the item under the temporary name, contents intact.)
fn rename_through_temp(from: &Location, to: &Location) -> Result<(), VfsError> {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let temp = Location::local(from.path.with_file_name(format!(
        ".midgard-files-renaming-{:x}-{nanos:x}",
        std::process::id()
    )));
    let step = |a: &Location, b: &Location| rename_noreplace_with(a, b, renameat2_noreplace);
    step(from, &temp)?;
    let Err(err) = step(&temp, to) else {
        return Ok(());
    };
    if step(&temp, from).is_ok() {
        return Err(err);
    }
    Err(VfsError::Other {
        message: crate::tr!("rename-stranded", temp = temp.to_string()),
    })
}

/// Non-recursive: removes an empty directory or a single file/symlink. A
/// recursive delete (and trash integration) belongs to the ops engine in
/// a later stage, not this trait method.
fn remove_blocking(location: &Location) -> Result<(), VfsError> {
    let meta = fs::symlink_metadata(&location.path).map_err(|err| io_error(location, err))?;
    if meta.is_dir() {
        fs::remove_dir(&location.path).map_err(|err| io_error(location, err))
    } else {
        fs::remove_file(&location.path).map_err(|err| io_error(location, err))
    }
}

/// The times of the item that has the name, never of what a link there leads
/// to. A time that is `None` stays as it is.
///
/// The item is opened as for [`set_permissions_nofollow_blocking`]. Setting
/// its times then takes only its ownership, not permission to read or write it.
fn set_times_blocking(
    location: &Location,
    accessed: Option<SystemTime>,
    modified: Option<SystemTime>,
) -> Result<(), VfsError> {
    use rustix::fs::{AtFlags, CWD, Timestamps};
    let (_item, opened) = open_nofollow(location)?;
    let times = Timestamps {
        last_access: timespec(accessed),
        last_modification: timespec(modified),
    };
    rustix::fs::utimensat(CWD, &opened, &times, AtFlags::empty())
        .map_err(|errno| io_error(location, errno.into()))
}

/// `time` as the kernel takes it; `None` as "leave this one". Before 1970 the
/// seconds are negative and the nanoseconds count forward from them.
fn timespec(time: Option<SystemTime>) -> rustix::fs::Timespec {
    let Some(time) = time else {
        return rustix::fs::Timespec {
            tv_sec: 0,
            tv_nsec: rustix::fs::UTIME_OMIT,
        };
    };
    let (mut seconds, mut nanos) = match time.duration_since(UNIX_EPOCH) {
        Ok(after) => (after.as_secs() as i64, i64::from(after.subsec_nanos())),
        Err(before) => {
            let before = before.duration();
            (
                -(before.as_secs() as i64),
                -i64::from(before.subsec_nanos()),
            )
        }
    };
    if nanos < 0 {
        seconds -= 1;
        nanos += 1_000_000_000;
    }
    rustix::fs::Timespec {
        tv_sec: seconds,
        tv_nsec: nanos as _,
    }
}

/// Create a symlink. `std::os::unix::fs::symlink` takes the target as a
/// `Path`, which on Unix is raw bytes, so a non-UTF-8 target is stored
/// exactly as given.
fn symlink_blocking(target: &Path, link: &Location) -> Result<(), VfsError> {
    std::os::unix::fs::symlink(target, &link.path).map_err(|err| io_error(link, err))
}

/// `fs::read_link` gives the target's raw bytes; `fs::metadata` follows the
/// whole chain. Three failures there say for certain that it leads nowhere:
/// nothing has the name, a file is used as a folder on the way, or the links
/// go round in a circle.
fn read_link_blocking(link: &Location) -> Result<LinkTarget, VfsError> {
    let path = fs::read_link(&link.path).map_err(|err| io_error(link, err))?;
    let circle = rustix::io::Errno::LOOP.raw_os_error();
    let leads_to = match fs::metadata(&link.path) {
        Ok(meta) => Some(entry_from_metadata(OsString::new(), &meta).kind),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) || err.raw_os_error() == Some(circle) =>
        {
            None
        }
        Err(err) => return Err(io_error(link, err)),
    };
    Ok(LinkTarget { path, leads_to })
}

/// chmod. `from_mode` keeps only what the caller passes; masking to
/// `0o7777` drops any file-type bits so a mode copied from `st_mode`
/// cannot confuse the call.
fn set_permissions_blocking(location: &Location, mode: u32) -> Result<(), VfsError> {
    fs::set_permissions(&location.path, fs::Permissions::from_mode(mode & 0o7777))
        .map_err(|err| io_error(location, err))
}

fn mkdir_private_blocking(location: &Location) -> Result<(), VfsError> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&location.path)
        .map_err(|err| io_error(location, err))
}

/// Opens the item that has the name, without following it
/// (`O_PATH | O_NOFOLLOW` opens a link itself), and refuses a link.
///
/// The path that comes with it, `/proc/self/fd/<n>`, reaches exactly that open
/// item as long as the file is held, so a link put at the name meanwhile
/// changes nothing. Calls such as `fchmod` can't work on one opened with
/// `O_PATH` directly.
fn open_nofollow(location: &Location) -> Result<(fs::File, String), VfsError> {
    use rustix::fs::{Mode, OFlags};
    use std::os::fd::AsRawFd;
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let item = rustix::fs::open(&location.path, flags, Mode::empty())
        .map_err(|errno| io_error(location, errno.into()))?;
    let item = fs::File::from(item);
    let meta = item.metadata().map_err(|err| io_error(location, err))?;
    if meta.is_symlink() {
        return Err(VfsError::link_at_name(location));
    }
    let opened = format!("/proc/self/fd/{}", item.as_raw_fd());
    Ok((item, opened))
}

/// chmod of the item that has the name, never of what a link there leads to.
fn set_permissions_nofollow_blocking(location: &Location, mode: u32) -> Result<(), VfsError> {
    let (_item, opened) = open_nofollow(location)?;
    fs::set_permissions(opened, fs::Permissions::from_mode(mode & 0o7777))
        .map_err(|err| io_error(location, err))
}

/// `statvfs(2)` via rustix (safe, no libc). Block counts are in units of
/// the fragment size (`f_frsize`); the multiplications saturate rather
/// than overflow on a hostile or absurd filesystem.
fn statfs_blocking(location: &Location) -> Result<FsStats, VfsError> {
    let stat = rustix::fs::statvfs(&location.path)
        // `Errno` converts to `io::Error`, so the existing worded mapping
        // (NotFound, PermissionDenied, ...) applies unchanged.
        .map_err(|errno| io_error(location, io::Error::from(errno)))?;
    let unit = stat.f_frsize;
    Ok(FsStats {
        total: stat.f_blocks.saturating_mul(unit),
        free: stat.f_bfree.saturating_mul(unit),
        available: stat.f_bavail.saturating_mul(unit),
    })
}

/// A writer that can also be flushed to stable storage. `fs::File` is the
/// real one; tests implement it for in-memory writers so a failing flush
/// can be injected without a broken disk.
trait SyncWrite: io::Write {
    fn sync(&mut self) -> io::Result<()>;
}

impl SyncWrite for fs::File {
    /// `sync_all` (fsync), not `sync_data` (fdatasync): for a file that was
    /// just created and written, fdatasync must commit the new size and
    /// block allocations anyway, so it saves nothing measurable here, and
    /// fsync is the call every filesystem implements without surprises.
    fn sync(&mut self) -> io::Result<()> {
        self.sync_all()
    }
}

/// Opens `location` for [`LocalBackend::write_with`]. `create_new` maps to
/// `O_CREAT | O_EXCL`, which also refuses a symlink at the name rather than
/// following it; otherwise create-or-truncate, like `File::create`.
/// `owner_only` creates the file as `0o600` (`OpenOptionsExt::mode`, which
/// only applies when the file is created; the umask can narrow it further,
/// never widen it).
fn open_for_write(location: &Location, options: WriteOptions) -> Result<fs::File, VfsError> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut open = fs::OpenOptions::new();
    open.write(true);
    if options.owner_only {
        open.mode(0o600);
    }
    if options.create_new {
        open.create_new(true);
    } else {
        open.create(true).truncate(true);
    }
    open.open(&location.path)
        .map_err(|err| io_error(location, err))
}

/// The writer thread's body: writes each chunk to `file` in order, stops at
/// the first error and returns it, flushes at the end and, when `sync` is
/// set, flushes to stable storage too (a failed sync is a failed write).
/// Generic over [`SyncWrite`] (not tied to `fs::File`) so a test can inject
/// a writer that fails on chunk N or on the sync. When this returns early
/// the receiver is dropped, so later `send`s on the sink fail too;
/// `poll_close` carries the real error.
fn write_chunks<W: SyncWrite>(
    mut file: W,
    rx: &mut mpsc::Receiver<Vec<u8>>,
    sync: bool,
) -> io::Result<()> {
    while let Some(chunk) = futures::executor::block_on(rx.next()) {
        file.write_all(&chunk)?;
    }
    file.flush()?;
    if sync {
        file.sync()?;
    }
    Ok(())
}

/// [`LocalBackend::same_file`]'s check: same device and inode, following
/// symlinks (`fs::metadata`, not `symlink_metadata`), so a hard link, a
/// symlink to the file and a path through a symlinked folder all count.
/// A side that doesn't exist (a dangling symlink included) is `Ok(false)`;
/// any other failure to look (permission denied, a symlink loop) is the
/// error, because it can't rule out the same file.
fn same_inode(a: &Location, b: &Location) -> Result<bool, VfsError> {
    use std::os::unix::fs::MetadataExt;
    let stat = |location: &Location| match fs::metadata(&location.path) {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_error(location, err)),
    };
    match (stat(a)?, stat(b)?) {
        (Some(a), Some(b)) => Ok(a.dev() == b.dev() && a.ino() == b.ino()),
        _ => Ok(false),
    }
}

/// [`LocalBackend::identity`]'s look, at the entry itself
/// (`symlink_metadata`).
fn identity_blocking(location: &Location) -> Result<FileId, VfsError> {
    let meta = fs::symlink_metadata(&location.path).map_err(|err| io_error(location, err))?;
    Ok(file_id(&meta))
}

fn file_id(meta: &fs::Metadata) -> FileId {
    use std::os::unix::fs::MetadataExt;
    FileId {
        device: meta.dev(),
        inode: meta.ino(),
        created: meta.created().ok(),
        is_folder: meta.is_dir(),
        is_link: meta.is_symlink(),
    }
}

/// [`LocalBackend::is_inside`]'s check: resolves `location` to its real path
/// and compares each folder on the way up with `folder` by device and inode.
/// The real path sees through symlinks. The inodes see through what it keeps:
/// a bind mount of `folder`, or another spelling of it on a case-insensitive
/// disk. (A bind mount of something *inside* `folder` is missed: above the
/// mount point its path has nothing to do with `folder`.)
fn is_inside_blocking(location: &Location, folder: &Location) -> Result<bool, VfsError> {
    use std::os::unix::fs::MetadataExt;
    is_inside_with(location, folder, |path| {
        fs::metadata(path).map(|meta| (meta.dev(), meta.ino()))
    })
}

/// [`is_inside_blocking`]'s decision. `identity` gives a path's device and
/// inode; as a parameter, a test can play a bind mount, which takes root.
fn is_inside_with(
    location: &Location,
    folder: &Location,
    identity: impl Fn(&Path) -> io::Result<(u64, u64)>,
) -> Result<bool, VfsError> {
    let or_missing = |at: &Location, err: io::Error| match err.kind() {
        io::ErrorKind::NotFound => Ok(false),
        _ => Err(io_error(at, err)),
    };
    let wanted = match identity(&folder.path) {
        Ok(wanted) => wanted,
        Err(err) => return or_missing(folder, err),
    };
    let real = match fs::canonicalize(&location.path) {
        Ok(real) => real,
        Err(err) => return or_missing(location, err),
    };
    for ancestor in real.ancestors() {
        if identity(ancestor).map_err(|err| io_error(location, err))? == wanted {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The [`WriteSink`] `LocalBackend::write` returns.
///
/// Wraps the raw `mpsc::Sender<Vec<u8>>` fed to the detached blocking
/// writer thread (see `write`'s doc comment on why the write itself runs
/// on `spawn_blocking`) so that `Sink::close` — the one signal a caller
/// has for "I'm done writing" — actually waits for that thread to finish
/// flushing every queued chunk to disk before resolving.
///
/// **The bug this fixes, and why it mattered.** `mpsc::Sender<T>`'s own
/// `Sink` impl (`futures_channel::mpsc::sink_impl`) makes `poll_close`
/// call `self.disconnect()` and return `Ready` *immediately* — it only
/// closes the channel, it does not wait for the receiver (here, the
/// spawn_blocking thread) to drain it. A caller treating a bare `tx.
/// sink_map_err(..)`'s `close().await` as "the write is durable" (Stage
/// 8's `core::fs::ops::copy_bytes` did, until this was caught by that
/// stage's own `conflict_apply_to_all_answers_every_later_conflict_
/// without_prompting` integration test flaking on the *last* file in a
/// multi-file op — the one with the least slack time before the test's
/// own assertions ran) gets a **false completion signal**: the file can
/// still be mid-`write_all` on the blocking thread when `close()` returns.
/// For an ordinary copy that's a flaky read-back; for `core::fs::ops`'s
/// Move (which deletes the *source* immediately after a successful copy)
/// it was a real, if narrow, data-loss window. Fixing it here — the one
/// place `WriteSink` is actually constructed — benefits every present and
/// future caller of `Backend::write`, not just the one that happened to
/// notice.
struct WriterSink {
    tx: mpsc::Sender<Vec<u8>>,
    /// `None` after `poll_close` has already joined it once — `Sink::
    /// close` can be polled more than once after completing (callers are
    /// allowed to call it repeatedly), and joining an already-joined
    /// `JoinHandle` panics, so this is `take()`n the moment it resolves.
    ///
    /// The thread's result is its first write error, if any: a failed
    /// `write_all` (ENOSPC on the last chunks, say) must reach the caller
    /// through `poll_close`, or a truncated file reports as written.
    join: Option<JoinHandle<io::Result<()>>>,
    location: Location,
}

impl Sink<Vec<u8>> for WriterSink {
    type Error = VfsError;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), VfsError>> {
        Pin::new(&mut self.tx)
            .poll_ready(cx)
            .map_err(|_| VfsError::Other {
                message: crate::tr!(
                    "vfs-write-channel-closed",
                    location = self.location.to_string()
                ),
            })
    }

    fn start_send(mut self: Pin<&mut Self>, item: Vec<u8>) -> Result<(), VfsError> {
        Pin::new(&mut self.tx)
            .start_send(item)
            .map_err(|_| VfsError::Other {
                message: crate::tr!(
                    "vfs-write-channel-closed",
                    location = self.location.to_string()
                ),
            })
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), VfsError>> {
        Pin::new(&mut self.tx)
            .poll_flush(cx)
            .map_err(|_| VfsError::Other {
                message: crate::tr!(
                    "vfs-write-channel-closed",
                    location = self.location.to_string()
                ),
            })
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), VfsError>> {
        // Closing the channel is what lets the writer thread's `rx.next()`
        // loop see `None` and exit — idempotent (`mpsc::Sender::disconnect`
        // tolerates being called more than once), so no need to guard it
        // with the same `Option`-based "already done" tracking `join` needs.
        let _ = Pin::new(&mut self.tx).poll_close(cx);

        let Some(join) = self.join.as_mut() else {
            // Already joined by an earlier `poll_close` — nothing left to
            // wait for.
            return Poll::Ready(Ok(()));
        };
        match Pin::new(join).poll(cx) {
            Poll::Ready(result) => {
                self.join = None;
                match result {
                    // The blocking task panicked — the no-panic rule
                    // extends to background work (see `run_blocking`'s
                    // identical posture for the read/list/mkdir side).
                    Err(err) => Poll::Ready(Err(VfsError::Other {
                        message: crate::tr!(
                            "vfs-internal-writing",
                            location = self.location.to_string(),
                            detail = err.to_string()
                        ),
                    })),
                    // The writer hit an I/O error: durable-on-close means
                    // the caller must hear about it.
                    Ok(Err(err)) => Poll::Ready(Err(io_error(&self.location, err))),
                    Ok(Ok(())) => Poll::Ready(Ok(())),
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[async_trait]
impl Backend for LocalBackend {
    fn scheme(&self) -> &'static str {
        Self::SCHEME
    }

    fn caps(&self) -> Caps {
        // `WATCH` as of Stage 5 (`watch()` below is real inotify). `TRASH`
        // as of Stage 9: `remove()` is still a real permanent delete (the
        // `Backend` trait has no `trash()` method — see
        // `core::fs::trash`'s module doc comment on why that stays a
        // standalone local-only module instead), but the UI's delete
        // handling (`main.rs`) checks this bit and calls
        // `core::fs::trash::trash` directly for local locations rather
        // than going through this trait when it's set, so claiming it here
        // is honest, not a capability lie the way it would have been
        // before this stage existed. `SET_PERMISSIONS`, `SYMLINK` and
        // `STATFS` each have a real method below (std chmod, std symlink,
        // rustix statvfs), so all three are honest too.
        Caps::WATCH
            | Caps::TRASH
            | Caps::RENAME_IN_PLACE
            | Caps::LOCAL_PATH
            | Caps::THUMBNAILS
            | Caps::SET_PERMISSIONS
            | Caps::SYMLINK
            | Caps::STATFS
    }

    async fn list(&self, location: &Location) -> Result<Vec<FileEntry>, VfsError> {
        Ok(self.list_reporting_gaps(location).await?.0)
    }

    async fn list_reporting_gaps(
        &self,
        location: &Location,
    ) -> Result<(Vec<FileEntry>, bool), VfsError> {
        let loc = location.clone();
        run_blocking(location, move || list_blocking(&loc)).await
    }

    async fn metadata(&self, location: &Location) -> Result<FileEntry, VfsError> {
        let loc = location.clone();
        run_blocking(location, move || metadata_blocking(&loc)).await
    }

    async fn read(&self, location: &Location) -> Result<ReadStream, VfsError> {
        let loc = location.clone();
        let file = run_blocking(location, move || {
            fs::File::open(&loc.path).map_err(|err| io_error(&loc, err))
        })
        .await?;

        let (mut tx, rx) = mpsc::channel::<Result<Vec<u8>, VfsError>>(CHANNEL_CAPACITY);
        let loc = location.clone();
        // Detached: the receiver end (`rx`, boxed below) drives how long
        // this runs — dropping it makes the next blocked `send` fail,
        // which the loop treats as "reader gave up" and exits on.
        tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut file = file;
            let mut buf = vec![0u8; CHUNK_SIZE];
            loop {
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if futures::executor::block_on(tx.send(Ok(buf[..n].to_vec()))).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = futures::executor::block_on(tx.send(Err(io_error(&loc, err))));
                        break;
                    }
                }
            }
        });

        Ok(rx.boxed())
    }

    async fn write(&self, location: &Location) -> Result<WriteSink, VfsError> {
        self.write_with(location, WriteOptions::default()).await
    }

    async fn write_with(
        &self,
        location: &Location,
        options: WriteOptions,
    ) -> Result<WriteSink, VfsError> {
        let loc = location.clone();
        let file = run_blocking(location, move || open_for_write(&loc, options)).await?;

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAPACITY);
        let loc = location.clone();
        let join = tokio::task::spawn_blocking(move || {
            let result = write_chunks(file, &mut rx, options.sync);
            if let Err(err) = &result {
                eprintln!("skidbladnir: write to {loc} failed: {err}");
            }
            result
        });

        Ok(Box::pin(WriterSink {
            tx,
            join: Some(join),
            location: location.clone(),
        }))
    }

    async fn same_file(&self, a: &Location, b: &Location) -> Result<bool, VfsError> {
        if a == b {
            return Ok(true);
        }
        let (a_owned, b_owned) = (a.clone(), b.clone());
        run_blocking(a, move || same_inode(&a_owned, &b_owned)).await
    }

    async fn is_inside(&self, location: &Location, folder: &Location) -> Result<bool, VfsError> {
        let (inner, outer) = (location.clone(), folder.clone());
        run_blocking(location, move || is_inside_blocking(&inner, &outer)).await
    }

    async fn real_path(&self, location: &Location) -> Result<Location, VfsError> {
        let loc = location.clone();
        run_blocking(location, move || {
            let real = fs::canonicalize(&loc.path).map_err(|err| io_error(&loc, err))?;
            Ok(Location::local(real))
        })
        .await
    }

    async fn identity(&self, location: &Location) -> Result<Option<FileId>, VfsError> {
        let loc = location.clone();
        run_blocking(location, move || identity_blocking(&loc).map(Some)).await
    }

    async fn mkdir(&self, location: &Location) -> Result<(), VfsError> {
        let loc = location.clone();
        run_blocking(location, move || mkdir_blocking(&loc)).await
    }

    async fn rename(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        let (f, t) = (from.clone(), to.clone());
        run_blocking(from, move || rename_blocking(&f, &t)).await
    }

    async fn rename_noreplace(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        let (f, t) = (from.clone(), to.clone());
        run_blocking(from, move || rename_noreplace_blocking(&f, &t)).await
    }

    async fn remove(&self, location: &Location) -> Result<(), VfsError> {
        let loc = location.clone();
        run_blocking(location, move || remove_blocking(&loc)).await
    }

    async fn open_folder(&self, location: &Location) -> Result<Option<Box<dyn Folder>>, VfsError> {
        let loc = location.clone();
        let folder = run_blocking(location, move || LocalFolder::open(&loc.path)).await?;
        Ok(Some(Box::new(folder)))
    }

    async fn set_times(
        &self,
        location: &Location,
        accessed: Option<SystemTime>,
        modified: Option<SystemTime>,
    ) -> Result<(), VfsError> {
        let loc = location.clone();
        run_blocking(location, move || {
            set_times_blocking(&loc, accessed, modified)
        })
        .await
    }

    async fn symlink(&self, target: &Path, link: &Location) -> Result<(), VfsError> {
        // Owned copies: the closure runs on another thread and must be
        // `'static`, so it cannot borrow the arguments.
        let (target, link_owned) = (target.to_path_buf(), link.clone());
        run_blocking(link, move || symlink_blocking(&target, &link_owned)).await
    }

    async fn read_link(&self, link: &Location) -> Result<LinkTarget, VfsError> {
        let loc = link.clone();
        run_blocking(link, move || read_link_blocking(&loc)).await
    }

    async fn set_permissions(&self, location: &Location, mode: u32) -> Result<(), VfsError> {
        let loc = location.clone();
        run_blocking(location, move || set_permissions_blocking(&loc, mode)).await
    }

    async fn mkdir_private(&self, location: &Location) -> Result<(), VfsError> {
        let loc = location.clone();
        run_blocking(location, move || mkdir_private_blocking(&loc)).await
    }

    async fn set_permissions_nofollow(
        &self,
        location: &Location,
        mode: u32,
    ) -> Result<(), VfsError> {
        let loc = location.clone();
        run_blocking(location, move || {
            set_permissions_nofollow_blocking(&loc, mode)
        })
        .await
    }

    async fn statfs(&self, location: &Location) -> Result<FsStats, VfsError> {
        let loc = location.clone();
        run_blocking(location, move || statfs_blocking(&loc)).await
    }

    fn watch(&self, location: &Location) -> Option<BoxStream<'static, DirEvent>> {
        spawn_watch(location).map(|(events, _task)| events)
    }
}

/// [`LocalBackend::watch`], which also hands back the task it spawns so that
/// a test can wait for it to end.
fn spawn_watch(location: &Location) -> Option<(BoxStream<'static, DirEvent>, JoinHandle<()>)> {
    let inotify = match Inotify::init() {
        Ok(inotify) => inotify,
        Err(err) => {
            eprintln!("skidbladnir: could not start watching {location}: {err}");
            return None;
        }
    };

    // `MODIFY`/`ATTRIB`/`CLOSE_WRITE` all fold into `DirEvent::Changed`
    // downstream (`process_watch_stream`) — kept as separate mask bits
    // here only because that's how inotify itself reports them.
    let mask = WatchMask::CREATE
        | WatchMask::DELETE
        | WatchMask::MOVED_FROM
        | WatchMask::MOVED_TO
        | WatchMask::MODIFY
        | WatchMask::ATTRIB
        | WatchMask::CLOSE_WRITE
        | WatchMask::DELETE_SELF
        | WatchMask::MOVE_SELF;
    let watch = match inotify.watches().add(&location.path, mask) {
        Ok(watch) => watch,
        Err(err) => {
            eprintln!("skidbladnir: could not watch {location}: {err}");
            return None;
        }
    };
    let place = Place {
        holders: watch_path(&mut inotify.watches(), &location.path),
        on_automount: would_automount(&location.path),
        folder: watch,
        id: identity_of(&location.path),
        path: location.path.clone(),
    };

    let stream = match inotify.into_event_stream(vec![0u8; WATCH_BUFFER_BYTES]) {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!("skidbladnir: could not start an inotify stream for {location}: {err}");
            return None;
        }
    };

    let (tx, rx) = mpsc::channel::<DirEvent>(WATCH_CHANNEL_CAPACITY);
    // A quiet folder never sends, so the task cannot learn from `tx` that the
    // receiver is gone. `alive` goes into the returned stream and is dropped
    // with it, which completes `dropped` and wakes the task.
    let (alive, dropped) = oneshot::channel::<()>();
    // Detached, like `read`/`write`'s spawned work above. Uses `tokio::spawn`
    // (not `spawn_blocking`, unlike this file's other backend calls): the
    // inotify `EventStream` is genuinely non-blocking async I/O against the
    // shared runtime's `AsyncFd`, not a blocking syscall wrapped for the
    // blocking pool.
    let task = tokio::spawn(async move {
        // `select` returns as soon as either side is done and drops the
        // other. Dropping the watcher drops the `EventStream` it owns, which
        // closes the inotify instance.
        future::select(pin!(process_watch_stream(stream, place, tx)), dropped).await;
    });
    // A `move` closure takes what it names into itself, so naming `alive` is
    // enough to give it the same lifetime as the stream.
    let events = rx.map(move |event| {
        let _ = &alive;
        event
    });

    Some((events.boxed(), task))
}

/// Where a watched folder was when its watch began.
struct Place {
    path: PathBuf,
    /// Its device and file numbers.
    id: Option<(u64, u64)>,
    /// The watch of the folder itself.
    folder: WatchDescriptor,
    /// The watches of the folders that hold it, each with its name there:
    /// by the path, and by where links in the path lead.
    holders: Vec<(WatchDescriptor, OsString)>,
    /// Whether the watch began on an automount point itself.
    on_automount: bool,
}

impl Place {
    /// Whether an event of a folder above says that the watched one may
    /// have gone from its path.
    fn may_have_moved(&self, event: &Event<OsString>) -> bool {
        event.mask.contains(EventMask::MOVE_SELF)
            || self
                .holders
                .iter()
                .any(|(watch, name)| *watch == event.wd && event.name.as_ref() == Some(name))
    }

    /// Whether another folder, or none, is at the path now.
    async fn is_gone(&self) -> bool {
        let path = self.path.clone();
        let on_automount = self.on_automount;
        let now = tokio::task::spawn_blocking(move || {
            // Looking at the path would mount the disk again.
            if !on_automount && would_automount(&path) {
                return None;
            }
            identity_of(&path)
        });
        now.await.ok().flatten() != self.id
    }
}

fn would_automount(path: &Path) -> bool {
    mounts::Mounts::read(Path::new(mounts::TABLE)).would_automount(path)
}

/// [`watch_above`] for the path as it is written and, where it goes through
/// links, for where it leads. The watches of the folders that hold the folder
/// are returned with its name in them.
fn watch_path(watches: &mut Watches, path: &Path) -> Vec<(WatchDescriptor, OsString)> {
    let real = fs::canonicalize(path).ok().filter(|real| real != path);
    std::iter::once(path)
        .chain(real.as_deref())
        .filter_map(|path| Some((watch_above(watches, path)?, path.file_name()?.to_owned())))
        .collect()
}

fn identity_of(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// Watches the folders above `path` for being renamed, and the one that holds
/// it also for what happens to `path`'s own name. Returns that last watch. A
/// folder that can't be read can't be watched, and is left out.
///
/// An inotify watch doesn't keep a disk busy, so an unmount goes as before.
fn watch_above(watches: &mut Watches, path: &Path) -> Option<WatchDescriptor> {
    let mut parent = None;
    for (above, folder) in path.ancestors().skip(1).enumerate() {
        // `MASK_ADD`: the same folder can turn up twice (bind mounts), and
        // the second watch must not take from the first.
        let mut mask = WatchMask::MOVE_SELF | WatchMask::MASK_ADD;
        if above == 0 {
            mask |= WatchMask::DELETE | WatchMask::MOVED_FROM | WatchMask::MOVED_TO;
        }
        let watch = watches.add(folder, mask);
        if above == 0 {
            parent = watch.ok();
        }
    }
    parent
}

/// What the watch task waits for.
enum Input {
    Kernel(io::Result<Event<OsString>>),
    /// The mount table changed.
    Mounts,
    /// The inotify stream ended.
    Closed,
}

/// Translate one directory's raw inotify events into [`DirEvent`]s and
/// `try_send` them into `tx` — the async task [`LocalBackend::watch`]
/// spawns. See the module docs for the rename-pairing and queue-overflow
/// gotchas this implements.
async fn process_watch_stream(
    events: EventStream<Vec<u8>>,
    place: Place,
    mut tx: mpsc::Sender<DirEvent>,
) {
    let kernel = events
        .map(Input::Kernel)
        .chain(stream::once(future::ready(Input::Closed)));
    let mounts = mounts::watch(PathBuf::from(mounts::TABLE)).map(|()| Input::Mounts);
    let mut inputs = stream::select(kernel, mounts);

    // `MOVED_FROM` names waiting for a same-`cookie` `MOVED_TO`, each with
    // the absolute instant it should be given up on and re-emitted as a
    // plain `Removed` instead (see `RENAME_PAIR_WINDOW`'s docs). Keyed by
    // cookie because that's the only thing that correlates the pair;
    // multiple renames can be in flight at once (e.g. a multi-select move),
    // each with its own independent deadline.
    let mut pending_moves: HashMap<u32, (OsString, TokioInstant)> = HashMap::new();
    // Set once a send has failed (channel full — the consumer fell
    // behind). While set, ordinary events are discarded instead of
    // attempted (there's no point queueing more when the one thing that
    // actually matters, "tell the consumer to re-list", hasn't gotten
    // through yet) — cleared the moment an `Overflow` notice is
    // successfully delivered.
    let mut overflowed = false;

    loop {
        let next_deadline = pending_moves.values().map(|&(_, at)| at).min();

        let next = match next_deadline {
            None => inputs.next().await,
            Some(deadline) => match tokio::time::timeout_at(deadline, inputs.next()).await {
                Ok(next) => next,
                Err(_elapsed) => {
                    // At least one pending `MOVED_FROM`'s window closed
                    // with no `MOVED_TO` partner. Only the ones actually
                    // past their deadline are flushed — a different
                    // pending rename with a later deadline keeps waiting.
                    let now = TokioInstant::now();
                    let expired: Vec<OsString> = pending_moves
                        .iter()
                        .filter(|&(_, &(_, at))| at <= now)
                        .map(|(_, (name, _))| name.clone())
                        .collect();
                    pending_moves.retain(|_, &mut (_, at)| at > now);
                    for name in expired {
                        let removed = DirEvent::Removed(name);
                        if send_or_mark_overflow(&mut tx, &mut overflowed, removed).is_break() {
                            return;
                        }
                    }
                    continue;
                }
            },
        };

        let result = match next {
            Some(Input::Kernel(result)) => result,
            // A change of the mount table: most have nothing to do with this
            // folder.
            Some(Input::Mounts) => {
                if place.is_gone().await {
                    tokio::time::sleep(SETTLE).await;
                    break;
                }
                continue;
            }
            // The underlying fd closed (the watch was torn down, or the
            // `Inotify` instance was dropped) — nothing more will arrive.
            Some(Input::Closed) | None => break,
        };

        let event = match result {
            Ok(event) => event,
            Err(err) => {
                eprintln!("skidbladnir: inotify read error: {err}");
                continue;
            }
        };

        // Events were dropped, and with them perhaps the ones that say that
        // the folder went.
        if event.mask.contains(EventMask::Q_OVERFLOW) && place.is_gone().await {
            tokio::time::sleep(SETTLE).await;
            break;
        }

        // From a watch above the folder. (An overflow has no watch.)
        if event.wd != place.folder && !event.mask.contains(EventMask::Q_OVERFLOW) {
            if place.may_have_moved(&event) && place.is_gone().await {
                tokio::time::sleep(SETTLE).await;
                break;
            }
            continue;
        }

        let dir_event = if event.mask.contains(EventMask::Q_OVERFLOW) {
            // The kernel dropped events we can't identify — any rename
            // we're mid-pairing on is now unrecoverable too.
            pending_moves.clear();
            DirEvent::Overflow
        } else if event.mask.contains(EventMask::IGNORED) {
            // The watch itself is gone (directory deleted, filesystem
            // unmounted) — no further events will arrive for it.
            tokio::time::sleep(SETTLE).await;
            break;
        } else if event.mask.contains(EventMask::MOVE_SELF) {
            if place.is_gone().await {
                tokio::time::sleep(SETTLE).await;
                break;
            }
            continue;
        } else {
            // Events on the watched directory itself (attrib
            // change on the dir) carry no `name` and aren't a row in this
            // directory's listing — nothing for the view to apply.
            let Some(name) = event.name else {
                continue;
            };

            if event.mask.contains(EventMask::MOVED_FROM) {
                pending_moves.insert(
                    event.cookie,
                    (name, TokioInstant::now() + RENAME_PAIR_WINDOW),
                );
                continue;
            }
            if event.mask.contains(EventMask::MOVED_TO) {
                match pending_moves.remove(&event.cookie) {
                    Some((from, _)) => DirEvent::Renamed { from, to: name },
                    // No pending `MOVED_FROM` with this cookie — moved in
                    // from outside the watched directory, so there's nothing
                    // to pair with; it's a plain creation.
                    None => DirEvent::Created(name),
                }
            } else if event.mask.contains(EventMask::CREATE) {
                DirEvent::Created(name)
            } else if event.mask.contains(EventMask::DELETE) {
                DirEvent::Removed(name)
            } else if event
                .mask
                .intersects(EventMask::MODIFY | EventMask::ATTRIB | EventMask::CLOSE_WRITE)
            {
                DirEvent::Changed(name)
            } else {
                continue;
            }
        };

        if send_or_mark_overflow(&mut tx, &mut overflowed, dir_event).is_break() {
            break;
        }
    }
}

/// `try_send`s `event`, per CLAUDE.md's async-bridging rule (bounded
/// channel, never a blocking send inside a message-producing path). A
/// full channel means the consumer fell behind; rather than buffering
/// unboundedly or silently dropping the specific change forever, this
/// escalates to `overflowed = true` so the *next* successful send is a
/// single [`DirEvent::Overflow`] instead of `event` — the view will do a
/// full re-list off that, which supersedes whatever this one event would
/// have told it anyway.
///
/// `Break` means the receiver is gone: there is nobody left to watch for.
// TODO: a pending `Overflow` is only sent along with a later event, so a
// burst that fills the channel and then stops is never reported.
fn send_or_mark_overflow(
    tx: &mut mpsc::Sender<DirEvent>,
    overflowed: &mut bool,
    event: DirEvent,
) -> ControlFlow<()> {
    let event = if *overflowed {
        DirEvent::Overflow
    } else {
        event
    };
    match tx.try_send(event) {
        Ok(()) => *overflowed = false,
        Err(err) if err.is_disconnected() => return ControlFlow::Break(()),
        // The only other way `try_send` fails is a full channel.
        Err(_) => *overflowed = true,
    }
    ControlFlow::Continue(())
}

#[cfg(test)]
mod tests {
    /// An item deleted after its name was read is gone, not left out.
    #[test]
    fn an_item_that_vanishes_while_listed_does_not_count_as_left_out() {
        let dir = std::env::temp_dir().join(format!(
            "skidbladnir-vanished-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("a"), b"a").unwrap();
        let items = std::fs::read_dir(&dir).unwrap().inspect(|item| {
            std::fs::remove_file(item.as_ref().unwrap().path()).unwrap();
        });

        let listed = super::examine(&super::Location::local(&dir), items);
        std::fs::remove_dir(&dir).unwrap();

        assert_eq!(listed, (Vec::new(), false));
    }

    use super::*;
    use crate::test_dir::TestDir;
    use std::os::unix::ffi::OsStrExt;

    fn backend() -> LocalBackend {
        LocalBackend::new()
    }

    // Every test below that touches a `Backend` method needs a live Tokio
    // runtime for `tokio::task::spawn_blocking` to run on (see the
    // `[dev-dependencies]` survey comment in `Cargo.toml`) — `#[tokio::test]`
    // provides a throwaway current-thread one per test, torn down when the
    // test function returns.

    #[tokio::test]
    async fn lists_a_temp_directory() {
        let dir = tempdir();
        std::fs::write(dir.join("a.txt"), b"hi").unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();

        let entries = backend().list(&Location::local(&dir)).await.unwrap();
        let mut names: Vec<_> = entries
            .iter()
            .map(|e| e.display_name().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["a.txt".to_owned(), "sub".to_owned()]);

        let sub = entries.iter().find(|e| e.name == "sub").unwrap();
        assert_eq!(sub.kind, EntryKind::Directory);
        let file = entries.iter().find(|e| e.name == "a.txt").unwrap();
        assert_eq!(file.kind, EntryKind::File);
        assert_eq!(file.size, 2);
    }

    #[tokio::test]
    async fn lists_a_non_utf8_named_entry() {
        let dir = tempdir();
        let raw_name = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
        std::fs::write(dir.join(raw_name), b"x").unwrap();

        let entries = backend().list(&Location::local(&dir)).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name.as_bytes(), raw_name.as_bytes());
    }

    #[tokio::test]
    async fn missing_directory_is_not_found() {
        let missing = Location::local("/nonexistent/skidbladnir-test-dir");
        let result = backend().list(&missing).await;
        assert!(matches!(result, Err(VfsError::NotFound { .. })));
    }

    #[tokio::test]
    async fn permission_denied_is_worded_not_panicked() {
        // Skip under a UID that ignores permission bits (root, some CI
        // sandboxes) rather than asserting a false failure.
        if running_as_root() {
            return;
        }
        let dir = tempdir();
        std::fs::create_dir(dir.join("locked")).unwrap();
        let locked = dir.join("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let result = backend().list(&Location::local(&locked)).await;

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(matches!(result, Err(VfsError::PermissionDenied { .. })));
    }

    #[tokio::test]
    async fn symlinks_are_never_followed_for_kind() {
        let dir = tempdir();
        std::fs::create_dir(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();

        let entries = backend().list(&Location::local(&dir)).await.unwrap();
        let link = entries.iter().find(|e| e.name == "link").unwrap();
        assert!(link.is_symlink);
        // Never resolved to `Directory`, even though the target is one.
        assert_eq!(link.kind, EntryKind::Other);
    }

    #[tokio::test]
    async fn watch_on_a_missing_directory_returns_none() {
        // `Watches::add` fails fast (ENOENT) rather than handing back a
        // stream that would just sit there never producing anything —
        // same "degrade to None" posture as any other unavailable
        // capability.
        let missing = Location::local("/nonexistent/skidbladnir-test-dir");
        assert!(backend().watch(&missing).is_none());
    }

    #[test]
    fn caps_claim_watch_and_trash() {
        // Capability-honest: `watch()` genuinely can signal changes (see
        // the temp-dir tests below), and as of Stage 9 the UI's delete
        // handling genuinely does route local deletes through
        // `core::fs::trash` when this bit is set — see `caps()`'s own doc
        // comment for why claiming it is no longer the lie it would have
        // been before that module existed.
        let caps = backend().caps();
        assert!(caps.contains(Caps::WATCH));
        assert!(caps.contains(Caps::TRASH));
        assert!(caps.contains(Caps::LOCAL_PATH));
    }

    // ── Stage 5: inotify watch ───────────────────────────────────────────
    //
    // Every test below performs a *real* filesystem mutation on a temp
    // directory and asserts the resulting `DirEvent` appears on the
    // returned stream — the "external create/rm/mv appears" integration
    // test the stage calls for, run directly against `LocalBackend::watch`
    // (the layer that actually owns inotify) rather than through the full
    // UI subscription stack, which needs a live iced runtime to drive.

    /// Bounded wait for the stream's next item. A real inotify event
    /// should land in well under this on any sane system (the stage's
    /// manual "≤100ms" criterion is checked live, not by this timeout) —
    /// a genuine hang here is a bug, not flakiness to paper over with a
    /// longer wait.
    async fn next_event(stream: &mut BoxStream<'static, DirEvent>) -> DirEvent {
        tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("timed out waiting for a watch event")
            .expect("watch stream ended unexpectedly")
    }

    #[tokio::test]
    async fn watch_reports_an_external_create() {
        let dir = tempdir();
        let mut stream = backend().watch(&Location::local(&dir)).unwrap();

        std::fs::write(dir.join("new.txt"), b"hi").unwrap();

        assert_eq!(
            next_event(&mut stream).await,
            DirEvent::Created(OsString::from("new.txt"))
        );
    }

    #[tokio::test]
    async fn watch_reports_an_external_remove() {
        let dir = tempdir();
        std::fs::write(dir.join("gone.txt"), b"hi").unwrap();
        let mut stream = backend().watch(&Location::local(&dir)).unwrap();

        std::fs::remove_file(dir.join("gone.txt")).unwrap();

        assert_eq!(
            next_event(&mut stream).await,
            DirEvent::Removed(OsString::from("gone.txt"))
        );
    }

    #[tokio::test]
    async fn watch_reports_an_external_rename_as_one_paired_event() {
        let dir = tempdir();
        std::fs::write(dir.join("old.txt"), b"hi").unwrap();
        let mut stream = backend().watch(&Location::local(&dir)).unwrap();

        std::fs::rename(dir.join("old.txt"), dir.join("new.txt")).unwrap();

        assert_eq!(
            next_event(&mut stream).await,
            DirEvent::Renamed {
                from: OsString::from("old.txt"),
                to: OsString::from("new.txt"),
            }
        );
    }

    #[tokio::test]
    async fn watch_reports_a_move_out_as_a_removal_once_the_pairing_window_closes() {
        let dir = tempdir();
        let outside = tempdir();
        std::fs::write(dir.join("leaving.txt"), b"hi").unwrap();
        let mut stream = backend().watch(&Location::local(&dir)).unwrap();

        // Moves to a directory we don't watch — `dir`'s watch only ever
        // sees the `MOVED_FROM` half, never a matching `MOVED_TO`.
        std::fs::rename(dir.join("leaving.txt"), outside.join("leaving.txt")).unwrap();

        // Give `RENAME_PAIR_WINDOW` (50ms) room to close before falling
        // back to the plain-`Removed` gotcha this test exists to prove —
        // still well inside the 2s bound `next_event` otherwise uses.
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), stream.next())
            .await
            .expect("timed out waiting for the pairing window to close")
            .expect("watch stream ended unexpectedly");
        assert_eq!(event, DirEvent::Removed(OsString::from("leaving.txt")));
    }

    /// Waits for watch tasks to end. The limit is only a safety net, so that
    /// a task that never ends fails the test instead of hanging it.
    async fn ended(tasks: Vec<JoinHandle<()>>) {
        tokio::time::timeout(Duration::from_secs(10), futures::future::join_all(tasks))
            .await
            .expect("a watch task outlived its receiver")
            .into_iter()
            .for_each(|task| task.expect("a watch task panicked"));
    }

    #[tokio::test]
    async fn dropped_watches_close_their_inotify_instances_in_a_quiet_folder() {
        let dir = tempdir();
        // A few dozen only: the limit is shared with the whole session.
        let (streams, tasks): (Vec<_>, Vec<_>) = (0..32)
            .map(|_| spawn_watch(&Location::local(&dir)).unwrap())
            .unzip();
        assert_eq!(probe::instances_watching(&dir), 32);

        drop(streams);
        // Nothing happens in the folder from here on.
        ended(tasks).await;

        assert_eq!(probe::instances_watching(&dir), 0);
    }

    #[tokio::test]
    async fn a_watch_dropped_while_a_rename_waits_for_its_partner_ends() {
        let dir = tempdir();
        let outside = tempdir();
        std::fs::write(dir.join("leaving"), b"x").unwrap();
        let (stream, task) = spawn_watch(&Location::local(&dir)).unwrap();

        std::fs::rename(dir.join("leaving"), outside.join("leaving")).unwrap();
        drop(stream);
        ended(vec![task]).await;

        assert_eq!(probe::instances_watching(&dir), 0);
    }

    #[tokio::test]
    async fn the_watch_of_a_deleted_folder_ends_its_stream() {
        let dir = tempdir();
        let (mut stream, task) = spawn_watch(&Location::local(&dir)).unwrap();

        std::fs::remove_dir(&*dir).unwrap();

        let next = tokio::time::timeout(Duration::from_secs(10), stream.next()).await;
        assert_eq!(next.expect("the stream did not end"), None);
        ended(vec![task]).await;
    }

    // ── the watched folder goes away (#292) ─────────────────────────────

    /// Waits for the stream to end, passing over what it reports on the way.
    async fn assert_ends(mut stream: BoxStream<'static, DirEvent>) {
        let drained = async { while stream.next().await.is_some() {} };
        tokio::time::timeout(Duration::from_secs(5), drained)
            .await
            .expect("the watch of a folder that is gone went on");
    }

    /// The watch of `folder`, with its task running. It looks at the folder
    /// once as it starts, which would notice a change made before that.
    async fn running_watch(folder: &Path) -> BoxStream<'static, DirEvent> {
        let stream = backend().watch(&Location::local(folder)).unwrap();
        tokio::time::sleep(SETTLE).await;
        stream
    }

    /// `p/f` under `root`, and its watch.
    async fn watched(root: &Path) -> (std::path::PathBuf, BoxStream<'static, DirEvent>) {
        let folder = root.join("p/f");
        std::fs::create_dir_all(&folder).unwrap();
        let stream = running_watch(&folder).await;
        (folder, stream)
    }

    #[tokio::test]
    async fn the_watch_ends_when_the_folder_or_a_folder_above_it_is_renamed() {
        for (from, to) in [("p/f", "p/g"), ("p", "q"), ("", "../moved")] {
            let outer = tempdir();
            let root = outer.join("root");
            let (_, stream) = watched(&root).await;
            std::fs::rename(root.join(from), root.join(to)).unwrap();
            assert_ends(stream).await;
        }
    }

    #[tokio::test]
    async fn the_watch_ends_when_another_folder_takes_the_name() {
        let root = tempdir();
        let (folder, stream) = watched(&root).await;
        std::fs::rename(&folder, root.join("old")).unwrap();
        std::fs::create_dir(&folder).unwrap();
        assert_ends(stream).await;
    }

    /// A folder that something still has open (a shell, another program)
    /// sends nothing about its own removal.
    #[tokio::test]
    async fn the_watch_ends_when_a_folder_held_open_is_deleted() {
        let root = tempdir();
        let (folder, stream) = watched(&root).await;
        let held = std::fs::File::open(&folder).unwrap();
        std::fs::remove_dir(&folder).unwrap();
        assert_ends(stream).await;
        drop(held);
    }

    #[tokio::test]
    async fn the_watch_goes_on_while_the_folder_is_the_same() {
        let root = tempdir();
        let (folder, mut stream) = watched(&root).await;
        // Changes beside it, and beside its parents.
        std::fs::create_dir(root.join("p/other")).unwrap();
        std::fs::rename(root.join("p/other"), root.join("p/moved")).unwrap();
        std::fs::remove_dir(root.join("p/moved")).unwrap();
        // Longer than a watch that ends would take.
        tokio::time::sleep(SETTLE * 3).await;

        std::fs::write(folder.join("new"), b"x").unwrap();
        assert_eq!(
            next_event(&mut stream).await,
            DirEvent::Created("new".into())
        );
    }

    /// With the kernel's queue full, the events that would say the folder
    /// went are dropped.
    #[tokio::test]
    async fn the_watch_ends_when_the_folder_goes_behind_a_full_queue() {
        let root = tempdir();
        let (folder, stream) = watched(&root).await;
        let limit: usize = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(16384);
        // Nothing reads the queue before the first await below. Each file
        // gives several events, so this fills it.
        let file = folder.join("f");
        for _ in 0..limit {
            std::fs::write(&file, b"").unwrap();
            std::fs::remove_file(&file).unwrap();
        }
        std::fs::rename(&folder, root.join("old")).unwrap();
        std::fs::create_dir(&folder).unwrap();
        assert_ends(stream).await;
    }

    #[tokio::test]
    async fn the_watch_ends_when_what_a_link_points_to_goes() {
        let root = tempdir();
        std::fs::create_dir_all(root.join("far/above/target")).unwrap();
        std::fs::create_dir(root.join("near")).unwrap();
        let link = root.join("near/link");
        std::os::unix::fs::symlink(root.join("far/above/target"), &link).unwrap();
        // A folder above the target is renamed.
        let stream = running_watch(&link).await;
        std::fs::rename(root.join("far/above"), root.join("far/other")).unwrap();
        assert_ends(stream).await;
        std::fs::rename(root.join("far/other"), root.join("far/above")).unwrap();

        // The target is deleted while something holds it.
        let held = std::fs::File::open(&link).unwrap();
        let stream = running_watch(&link).await;
        std::fs::remove_dir(root.join("far/above/target")).unwrap();
        assert_ends(stream).await;
        drop(held);
    }

    /// Needs a private user and mount namespace, where mounting is allowed:
    ///
    /// ```text
    /// unshare -Urm cargo test --all-features -p skidbladnir-explorer --lib mounts_end -- --ignored
    /// ```
    #[tokio::test]
    #[ignore = "needs a private mount namespace"]
    async fn mounts_end_the_watch_and_do_not_keep_a_disk_busy() {
        let run = |program: &str, args: &[&std::ffi::OsStr]| {
            let done = std::process::Command::new(program).args(args).status();
            done.is_ok_and(|status| status.success())
        };
        let mount = |at: &Path| {
            run(
                "mount",
                &["-t".as_ref(), "tmpfs".as_ref(), "t".as_ref(), at.as_ref()],
            )
        };
        let root = tempdir();
        let at = root.join("disk");
        std::fs::create_dir(&at).unwrap();
        // An ordinary unmount works with the folder watched.
        assert!(mount(&at), "run this inside `unshare -Urm`");
        std::fs::create_dir(at.join("f")).unwrap();
        let stream = running_watch(&at.join("f")).await;
        assert!(run("umount", &[at.as_os_str()]), "the watch keeps it busy");
        assert_ends(stream).await;

        // A lazy one, with the folder held, sends nothing but the table.
        assert!(mount(&at));
        std::fs::create_dir(at.join("f")).unwrap();
        let held = std::fs::File::open(at.join("f")).unwrap();
        let stream = running_watch(&at.join("f")).await;
        assert!(run("umount", &["-l".as_ref(), at.as_os_str()]));
        assert_ends(stream).await;
        drop(held);

        // And so does a mount over the folder, or over one above it.
        for over in [at.join("f"), at.clone()] {
            std::fs::create_dir_all(at.join("f")).unwrap();
            let stream = running_watch(&at.join("f")).await;
            assert!(mount(&over));
            assert_ends(stream).await;
            assert!(run("umount", &[over.as_os_str()]));
        }
    }

    #[test]
    fn a_full_channel_is_reported_as_an_overflow() {
        // A buffer of 0 still holds one message for its one sender.
        let (mut tx, mut rx) = mpsc::channel(0);
        let mut overflowed = false;
        let mut send = |name: &str, overflowed: &mut bool| {
            send_or_mark_overflow(&mut tx, overflowed, DirEvent::Created(name.into()))
        };

        assert!(send("a", &mut overflowed).is_continue());
        assert!(send("b", &mut overflowed).is_continue());
        assert!(overflowed);
        assert_eq!(rx.try_recv().ok(), Some(DirEvent::Created("a".into())));
        assert!(send("c", &mut overflowed).is_continue());
        assert!(!overflowed);
        assert_eq!(rx.try_recv().ok(), Some(DirEvent::Overflow));
    }

    #[test]
    fn a_receiver_that_is_gone_is_not_an_overflow() {
        for mut overflowed in [false, true] {
            let before = overflowed;
            let (mut tx, rx) = mpsc::channel(0);
            drop(rx);

            let sent = send_or_mark_overflow(&mut tx, &mut overflowed, DirEvent::Overflow);

            assert!(sent.is_break());
            assert_eq!(overflowed, before);
        }
    }

    #[tokio::test]
    async fn round_trips_metadata_mkdir_rename_remove() {
        let dir = tempdir();
        let child = Location::local(dir.join("child"));

        backend().mkdir(&child).await.unwrap();
        let meta = backend().metadata(&child).await.unwrap();
        assert_eq!(meta.kind, EntryKind::Directory);

        let renamed = Location::local(dir.join("renamed"));
        backend().rename(&child, &renamed).await.unwrap();
        assert!(dir.join("renamed").is_dir());

        backend().remove(&renamed).await.unwrap();
        assert!(!dir.join("renamed").exists());
    }

    #[tokio::test]
    async fn read_streams_a_files_full_contents_in_chunks() {
        let dir = tempdir();
        let path = dir.join("payload.bin");
        // Bigger than one chunk so the stream actually has to loop.
        let payload = vec![7u8; CHUNK_SIZE + 128];
        std::fs::write(&path, &payload).unwrap();

        let mut stream = backend().read(&Location::local(&path)).await.unwrap();
        let mut collected = Vec::new();
        while let Some(chunk) = stream.next().await {
            collected.extend(chunk.unwrap());
        }

        assert_eq!(collected, payload);
    }

    #[tokio::test]
    async fn write_creates_a_file_from_streamed_chunks() {
        let dir = tempdir();
        let path = dir.join("out.bin");

        {
            let mut sink = backend().write(&Location::local(&path)).await.unwrap();
            sink.send(vec![1, 2, 3]).await.unwrap();
            sink.send(vec![4, 5]).await.unwrap();
            // Dropping `sink` closes the channel; the detached blocking
            // writer task sees the close, flushes, and exits — its OS
            // thread runs independently of this async task, so the
            // runtime stays alive (we haven't returned from the test
            // function yet) while we poll for it below.
        }

        // Bounded poll, not a busy loop: 200 x 5ms is a 1s ceiling.
        let mut contents = Vec::new();
        for _ in 0..200 {
            contents = std::fs::read(&path).unwrap_or_default();
            if contents.len() == 5 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(contents, vec![1, 2, 3, 4, 5]);
    }

    // ── symlink / set_permissions / statfs ───────────────────────────────

    #[tokio::test]
    async fn caps_claim_links_permissions_and_space() {
        let caps = backend().caps();
        assert!(caps.contains(Caps::SYMLINK));
        assert!(caps.contains(Caps::SET_PERMISSIONS));
        assert!(caps.contains(Caps::STATFS));
    }

    #[tokio::test]
    async fn symlink_target_bytes_round_trip_even_when_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempdir();
        let link = dir.join("link");
        let target = std::path::Path::new(std::ffi::OsStr::from_bytes(b"gone-\xff\xfe.txt"));
        // The target need not exist: a dangling link is still a link.
        backend()
            .symlink(target, &Location::local(&link))
            .await
            .unwrap();
        let stored = std::fs::read_link(&link).unwrap();
        assert_eq!(stored.as_os_str().as_bytes(), target.as_os_str().as_bytes());
    }

    #[tokio::test]
    async fn relative_symlink_target_is_stored_verbatim() {
        let dir = tempdir();
        let link = dir.join("rel");
        backend()
            .symlink(Path::new("../sibling/x"), &Location::local(&link))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            Path::new("../sibling/x")
        );
    }

    #[tokio::test]
    async fn read_link_gives_the_stored_target_and_what_it_leads_to() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempdir();
        std::fs::create_dir(dir.join("folder")).unwrap();
        std::fs::write(dir.join("file"), b"x").unwrap();
        for (name, target, leads_to) in [
            ("a", &b"folder"[..], Some(EntryKind::Directory)),
            ("b", b"./file", Some(EntryKind::File)),
            ("c", b"a", Some(EntryKind::Directory)),
            ("d", b"gone-\xff", None),
            ("e", b"e", None),
            ("f", b"file/x", None),
        ] {
            let (link, target) = (dir.join(name), std::ffi::OsStr::from_bytes(target));
            std::os::unix::fs::symlink(target, &link).unwrap();
            let expected = LinkTarget {
                path: target.into(),
                leads_to,
            };
            let answer = backend().read_link(&Location::local(&link)).await;
            assert_eq!(answer, Ok(expected), "{name}");
        }
        let not_a_link = Location::local(dir.join("file"));
        assert!(backend().read_link(&not_a_link).await.is_err());

        // "Couldn't look" is not "leads nowhere". (Root can always look.)
        let closed = dir.join("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::write(closed.join("secret"), b"x").unwrap();
        std::os::unix::fs::symlink("closed/secret", dir.join("g")).unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&closed).is_err() {
            let answer = backend().read_link(&Location::local(dir.join("g"))).await;
            assert!(matches!(answer, Err(VfsError::PermissionDenied { .. })));
        }
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[tokio::test]
    async fn set_permissions_on_a_symlink_changes_the_target() {
        let dir = tempdir();
        let file = dir.join("real");
        let link = dir.join("link");
        std::fs::write(&file, b"x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        backend()
            .set_permissions(&Location::local(&link), 0o600)
            .await
            .unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o600);
    }

    #[tokio::test]
    async fn symlink_over_an_existing_name_is_already_exists() {
        let dir = tempdir();
        let link = dir.join("taken");
        std::fs::write(&link, b"x").unwrap();
        let err = backend()
            .symlink(std::path::Path::new("whatever"), &Location::local(&link))
            .await
            .unwrap_err();
        assert!(matches!(err, VfsError::AlreadyExists { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn a_private_folder_is_made_for_its_owner_only_through_a_shared_backend_too() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestDir::new("local-private-folder");
        let shared: std::sync::Arc<dyn Backend> = std::sync::Arc::new(backend());
        let folder = dir.join("closed");
        Backend::mkdir_private(&shared, &Location::local(&folder))
            .await
            .unwrap();
        let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
    }

    #[tokio::test]
    async fn set_permissions_applies_the_mode() {
        let dir = tempdir();
        let file = dir.join("f");
        std::fs::write(&file, b"x").unwrap();
        backend()
            .set_permissions(&Location::local(&file), 0o640)
            .await
            .unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o640);
        // File-type bits in the argument (as copied from `st_mode`) are
        // ignored rather than rejected.
        backend()
            .set_permissions(&Location::local(&file), 0o100_600)
            .await
            .unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o600);
    }

    #[tokio::test]
    async fn set_permissions_on_a_missing_file_is_not_found() {
        let dir = tempdir();
        let err = backend()
            .set_permissions(&Location::local(dir.join("nope")), 0o600)
            .await
            .unwrap_err();
        assert!(matches!(err, VfsError::NotFound { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn statfs_reports_plausible_numbers_for_a_temp_dir() {
        let dir = tempdir();
        let stats = backend().statfs(&Location::local(&dir)).await.unwrap();
        assert!(stats.total > 0);
        assert!(stats.free <= stats.total);
        assert!(stats.available <= stats.free);
    }

    #[tokio::test]
    async fn statfs_on_a_missing_path_is_not_found() {
        let dir = tempdir();
        let err = backend()
            .statfs(&Location::local(dir.join("nope")))
            .await
            .unwrap_err();
        assert!(matches!(err, VfsError::NotFound { .. }), "{err:?}");
    }

    // ── tiny temp-dir helpers (no `tempfile` dependency for this alone) ──

    /// A fresh, empty directory for one test. The per-process counter keeps
    /// two parallel tests that read the same nanosecond from sharing a
    /// directory (the cause of issue #106; see `core::fs::ops`'s helper).
    fn tempdir() -> TestDir {
        TestDir::new("local")
    }

    use std::os::unix::fs::PermissionsExt;

    /// Lets the permission-denied test skip under a UID that ignores mode
    /// bits (root, some CI sandboxes) without pulling in `libc`/`rustix`
    /// for one syscall — shells out to `id -u`, present on every Linux
    /// system this app targets.
    fn running_as_root() -> bool {
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .is_some_and(|uid| uid.trim() == "0")
    }

    // ── a failed write must surface on close (durable-on-close) ─────────

    /// A writer that accepts `ok` writes, then fails like a full disk.
    struct FailsAfter {
        ok: usize,
    }

    impl std::io::Write for FailsAfter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.ok == 0 {
                return Err(io::Error::from_raw_os_error(28)); // ENOSPC
            }
            self.ok -= 1;
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SyncWrite for FailsAfter {
        fn sync(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SyncWrite for &mut Vec<u8> {
        fn sync(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Accepts every write; the flush to stable storage fails (EIO), like a
    /// disk that drops the data on its way down.
    struct SyncFails {
        written: Vec<u8>,
        synced: bool,
    }

    impl std::io::Write for SyncFails {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SyncWrite for SyncFails {
        fn sync(&mut self) -> io::Result<()> {
            self.synced = true;
            Err(io::Error::from_raw_os_error(5)) // EIO
        }
    }

    #[test]
    fn a_failed_sync_is_a_failed_write_when_sync_is_asked_for() {
        let (mut tx, mut rx) = mpsc::channel::<Vec<u8>>(4);
        tx.try_send(vec![1, 2]).expect("send");
        drop(tx);
        let mut writer = SyncFails {
            written: Vec::new(),
            synced: false,
        };
        let err = write_chunks(&mut writer, &mut rx, true).expect_err("sync failure must surface");
        assert_eq!(err.raw_os_error(), Some(5));
        assert_eq!(writer.written, vec![1, 2]);
    }

    #[test]
    fn sync_is_skipped_when_not_asked_for() {
        let (mut tx, mut rx) = mpsc::channel::<Vec<u8>>(4);
        tx.try_send(vec![9]).expect("send");
        drop(tx);
        let mut writer = SyncFails {
            written: Vec::new(),
            synced: false,
        };
        write_chunks(&mut writer, &mut rx, false).expect("no sync, no failure");
        assert!(!writer.synced);
    }

    impl SyncWrite for &mut SyncFails {
        fn sync(&mut self) -> io::Result<()> {
            (**self).sync()
        }
    }

    #[tokio::test]
    async fn create_new_refuses_an_existing_file_and_leaves_it_alone() {
        let dir = tempdir();
        let path = dir.join("taken");
        std::fs::write(&path, b"precious").unwrap();
        let options = WriteOptions {
            create_new: true,
            sync: false,
            owner_only: false,
        };
        let result = backend().write_with(&Location::local(&path), options).await;
        assert!(matches!(result, Err(VfsError::AlreadyExists { .. })));
        assert_eq!(std::fs::read(&path).unwrap(), b"precious");
    }

    #[tokio::test]
    async fn create_new_never_writes_through_a_symlink() {
        let dir = tempdir();
        let target = dir.join("target");
        let link = dir.join("link");
        std::fs::write(&target, b"precious").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let options = WriteOptions {
            create_new: true,
            sync: true,
            owner_only: false,
        };
        let result = backend().write_with(&Location::local(&link), options).await;
        assert!(matches!(result, Err(VfsError::AlreadyExists { .. })));
        assert_eq!(std::fs::read(&target).unwrap(), b"precious");
        // A dangling link is refused too, and its target is not created.
        let dangling = dir.join("dangling");
        std::os::unix::fs::symlink(dir.join("nowhere"), &dangling).unwrap();
        assert!(
            backend()
                .write_with(&Location::local(&dangling), options)
                .await
                .is_err()
        );
        assert!(!dir.join("nowhere").exists());
    }

    #[tokio::test]
    async fn create_new_with_sync_writes_the_whole_file_by_close() {
        let dir = tempdir();
        let path = dir.join("fresh");
        let options = WriteOptions {
            create_new: true,
            sync: true,
            owner_only: false,
        };
        let mut sink = backend()
            .write_with(&Location::local(&path), options)
            .await
            .unwrap();
        sink.send(vec![1, 2, 3]).await.unwrap();
        sink.send(vec![4]).await.unwrap();
        sink.close().await.unwrap();
        // No polling: `close` resolved, so the bytes are there.
        assert_eq!(std::fs::read(&path).unwrap(), vec![1, 2, 3, 4]);
    }

    // ── rename_noreplace ─────────────────────────────────────────────────

    /// Everything that can hold a name, made at `path`.
    fn occupy(path: &Path, how: &str) {
        let source = path.with_file_name("source");
        match how {
            "file" => std::fs::write(path, b"already here").unwrap(),
            "empty folder" => std::fs::create_dir(path).unwrap(),
            "symlink" => std::os::unix::fs::symlink(source, path).unwrap(),
            "dangling symlink" => std::os::unix::fs::symlink("gone", path).unwrap(),
            "hard link to the source" => std::fs::hard_link(source, path).unwrap(),
            other => panic!("unknown {other}"),
        }
    }

    /// Runs `rename` against every kind of occupied target and a free one.
    fn assert_never_replaces(rename: impl Fn(&Location, &Location) -> Result<(), VfsError>) {
        use std::os::unix::fs::MetadataExt;
        for how in [
            "file",
            "empty folder",
            "symlink",
            "dangling symlink",
            "hard link to the source",
        ] {
            let dir = tempdir();
            let (from, to) = (dir.join("source"), dir.join("target"));
            std::fs::write(&from, b"the source").unwrap();
            occupy(&to, how);
            let before = std::fs::symlink_metadata(&to).unwrap().ino();
            let result = rename(&Location::local(&from), &Location::local(&to));
            assert_eq!(
                result,
                Err(VfsError::AlreadyExists {
                    location: to.display().to_string()
                }),
                "{how}"
            );
            assert_eq!(std::fs::read(&from).unwrap(), b"the source", "{how}");
            let after = std::fs::symlink_metadata(&to).unwrap().ino();
            assert_eq!(before, after, "{how}: the target is the same entry");
        }
        let dir = tempdir();
        let (from, to) = (dir.join("source"), dir.join("target"));
        std::fs::write(&from, b"the source").unwrap();
        let (from, to) = (Location::local(&from), Location::local(&to));
        // Onto itself: taken, and still there.
        assert!(matches!(
            rename(&from, &from),
            Err(VfsError::AlreadyExists { .. })
        ));
        assert_eq!(rename(&from, &to), Ok(()));
        assert_eq!(std::fs::read(&to.path).unwrap(), b"the source");
        assert!(!from.path.exists());
        // A source that isn't there is named as such.
        assert!(matches!(
            rename(&from, &from.parent().unwrap().join("free")),
            Err(VfsError::NotFound { .. })
        ));
    }

    #[test]
    fn rename_noreplace_refuses_everything_that_holds_the_name() {
        assert_never_replaces(rename_noreplace_blocking);
    }

    #[test]
    fn the_checked_fallback_refuses_everything_that_holds_the_name() {
        use rustix::io::Errno;
        for errno in [Errno::INVAL, Errno::NOSYS, Errno::OPNOTSUPP] {
            assert_never_replaces(|from, to| {
                rename_noreplace_with(from, to, |_: &Path, _: &Path| Err(errno))
            });
        }
    }

    #[test]
    fn another_failure_is_returned_and_never_falls_back_to_a_plain_rename() {
        let dir = tempdir();
        std::fs::write(dir.join("a"), b"a").unwrap();
        let result = rename_noreplace_with(
            &Location::local(dir.join("a")),
            &Location::local(dir.join("b")),
            |_: &Path, _: &Path| Err(rustix::io::Errno::XDEV),
        );
        assert!(result.is_err());
        assert!(dir.join("a").exists() && !dir.join("b").exists());
    }

    #[test]
    fn a_rename_through_a_temporary_name_leaves_only_the_new_name() {
        let dir = tempdir();
        let at = |name: &str| Location::local(dir.join(name));
        std::fs::write(dir.join("a"), b"contents").unwrap();
        rename_through_temp(&at("a"), &at("A")).unwrap();
        assert_eq!(std::fs::read(dir.join("A")).unwrap(), b"contents");
        // The new name taken after all: refused, and `A` is back in place.
        std::fs::write(dir.join("b"), b"other").unwrap();
        assert!(matches!(
            rename_through_temp(&at("A"), &at("b")),
            Err(VfsError::AlreadyExists { .. })
        ));
        assert_eq!(std::fs::read(dir.join("A")).unwrap(), b"contents");
        assert_eq!(std::fs::read(dir.join("b")).unwrap(), b"other");
        assert_eq!(std::fs::read_dir(&*dir).unwrap().count(), 2);
    }

    #[test]
    fn a_taken_name_that_is_the_same_entry_is_respelled() {
        // An ordinary folder plays a case-insensitive one: the call says
        // "taken", as the kernel does there for `a` -> `A`.
        let taken = |_: &Path, _: &Path| Err(rustix::io::Errno::EXIST);
        let dir = tempdir();
        let at = |name: &str| Location::local(dir.join(name));
        std::fs::write(dir.join("a"), b"contents").unwrap();
        let result = rename_noreplace_or_respell(&at("a"), &at("A"), taken, |_, _| false);
        assert!(matches!(result, Err(VfsError::AlreadyExists { .. })));
        assert!(dir.join("a").exists(), "really taken: nothing moved");
        rename_noreplace_or_respell(&at("a"), &at("A"), taken, |_, _| true).unwrap();
        assert!(!dir.join("a").exists());
        assert_eq!(std::fs::read(dir.join("A")).unwrap(), b"contents");
        assert_eq!(std::fs::read_dir(&*dir).unwrap().count(), 1);
    }

    #[test]
    fn only_a_respelling_of_the_entry_itself_counts_as_the_same_entry() {
        // The listing is made up, so that a name can exist without being in
        // it, which only happens in a case-insensitive folder.
        let dir = tempdir();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a"), b"a").unwrap();
        std::fs::write(dir.join("other"), b"other").unwrap();
        std::fs::hard_link(dir.join("a"), dir.join("A")).unwrap();
        std::fs::hard_link(dir.join("a"), dir.join("sub/a")).unwrap();
        let same = |to: &str, listed: &[&str]| {
            let names: Vec<_> = listed.iter().map(|n| Ok(OsString::from(n))).collect();
            is_same_entry_among(&dir.join("a"), &dir.join(to), names.into_iter())
        };
        assert!(same("A", &["a", "other"]));
        assert!(!same("A", &["a", "A", "other"]), "a second hard link");
        assert!(!same("other", &["a", "OTHER"]), "another file respelled");
        assert!(!same("sub/a", &["A"]), "a hard link in another folder");
        let unreadable = [Err(io::Error::other("unreadable"))].into_iter();
        assert!(!is_same_entry_among(
            &dir.join("a"),
            &dir.join("A"),
            unreadable
        ));
    }

    #[test]
    fn a_rename_across_filesystems_says_so() {
        let result = rename_noreplace_with(
            &Location::local("/a"),
            &Location::local("/b"),
            |_: &Path, _: &Path| Err(rustix::io::Errno::XDEV),
        );
        assert!(matches!(result, Err(VfsError::CrossDevice { .. })));
    }

    /// Needs a case-insensitive folder, which an ordinary test machine
    /// doesn't have. Run it by hand, in a private mount namespace:
    ///
    /// ```sh
    /// unshare -Urm sh -c 'mount -t tmpfs -o casefold tmpfs /mnt &&
    ///   mkdir /mnt/ci && chattr +F /mnt/ci &&
    ///   SKIDBLADNIR_TEST_CASEFOLD_DIR=/mnt/ci cargo test --lib -- --ignored case_only'
    /// ```
    #[test]
    #[ignore = "needs a case-insensitive folder, see its comment"]
    fn a_case_only_rename_works_on_a_case_insensitive_folder() {
        let dir =
            std::path::PathBuf::from(std::env::var_os("SKIDBLADNIR_TEST_CASEFOLD_DIR").unwrap());
        let names = || {
            let mut names: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let at = |name: &str| Location::local(dir.join(name));
        std::fs::write(dir.join("notes"), b"contents").unwrap();
        std::fs::write(dir.join("other"), b"other").unwrap();
        assert!(dir.join("NOTES").exists(), "the folder ignores case");

        rename_noreplace_blocking(&at("notes"), &at("Notes")).unwrap();
        assert_eq!(names(), ["Notes", "other"]);
        assert_eq!(std::fs::read(dir.join("Notes")).unwrap(), b"contents");
        // Another file under a different spelling is still another file.
        assert!(matches!(
            rename_noreplace_blocking(&at("Notes"), &at("OTHER")),
            Err(VfsError::AlreadyExists { .. })
        ));
        assert_eq!(names(), ["Notes", "other"]);
        assert_eq!(std::fs::read(dir.join("other")).unwrap(), b"other");
    }

    #[tokio::test]
    async fn same_file_sees_hard_links_symlinks_and_symlinked_folders() {
        let dir = tempdir();
        let file = dir.join("file");
        let other = dir.join("other");
        std::fs::write(&file, b"a").unwrap();
        std::fs::write(&other, b"a").unwrap();
        std::fs::hard_link(&file, dir.join("hard")).unwrap();
        std::os::unix::fs::symlink(&file, dir.join("soft")).unwrap();
        std::os::unix::fs::symlink(&*dir, dir.join("via")).unwrap();
        let at = |name: &str| Location::local(dir.join(name));
        let b = backend();
        assert_eq!(b.same_file(&at("file"), &at("file")).await, Ok(true));
        assert_eq!(b.same_file(&at("file"), &at("hard")).await, Ok(true));
        assert_eq!(b.same_file(&at("file"), &at("soft")).await, Ok(true));
        assert_eq!(b.same_file(&at("file"), &at("via/file")).await, Ok(true));
        assert_eq!(b.same_file(&at("file"), &at("other")).await, Ok(false));
        // Missing on one side: not the same, and no error.
        assert_eq!(b.same_file(&at("file"), &at("missing")).await, Ok(false));
        // A dangling symlink can't be the file either.
        std::os::unix::fs::symlink(dir.join("gone"), dir.join("dangling")).unwrap();
        assert_eq!(b.same_file(&at("file"), &at("dangling")).await, Ok(false));
        // A symlink loop can't be examined: an error, not a guess.
        std::os::unix::fs::symlink(dir.join("loop"), dir.join("loop")).unwrap();
        assert!(b.same_file(&at("file"), &at("loop")).await.is_err());
    }

    #[tokio::test]
    async fn an_item_keeps_its_identity_through_a_rename_and_no_other_has_it() {
        let dir = tempdir();
        let at = |name: &str| Location::local(dir.join(name));
        let b = LocalBackend::new();
        std::fs::write(dir.join("a"), b"").unwrap();
        std::os::unix::fs::symlink("a", dir.join("link")).unwrap();
        let first = b.identity(&at("a")).await.unwrap();
        assert!(first.is_some());
        assert_ne!(b.identity(&at("link")).await.unwrap(), first);

        std::fs::rename(dir.join("a"), dir.join("b")).unwrap();
        std::fs::write(dir.join("a"), b"").unwrap();
        assert_eq!(b.identity(&at("b")).await, Ok(first));
        assert_ne!(b.identity(&at("a")).await.unwrap(), first);
        assert!(matches!(
            b.identity(&at("gone")).await,
            Err(VfsError::NotFound { .. })
        ));
    }

    #[tokio::test]
    async fn is_inside_goes_by_where_a_folder_really_is() {
        let dir = tempdir();
        std::fs::create_dir_all(dir.join("foo/sub/deep")).unwrap();
        std::fs::create_dir(dir.join("foobar")).unwrap();
        let link = |to: &str, at: &str| {
            std::os::unix::fs::symlink(dir.join(to), dir.join(at)).unwrap();
        };
        link("foo/sub", "in");
        link("foobar", "foo/out");
        link("foo", "alias");
        link("loop", "loop");
        let at = |name: &str| Location::local(dir.join(name));
        let b = backend();
        for (location, expected) in [
            ("foo", true),
            ("foo/sub/deep", true),
            ("in", true),
            ("in/deep", true),
            ("alias/sub", true),
            ("foobar", false),
            ("foo/out", false),
            ("foo/..", false),
            ("missing", false),
        ] {
            for folder in ["foo", "alias"] {
                let answer = b.is_inside(&at(location), &at(folder)).await;
                assert_eq!(answer, Ok(expected), "{location} in {folder}");
            }
        }
        assert_eq!(b.is_inside(&at("foo"), &at("missing")).await, Ok(false));
        let real = b.real_path(&at("alias/sub/deep")).await.unwrap();
        let expected = std::fs::canonicalize(&*dir).unwrap().join("foo/sub/deep");
        assert_eq!(real, Location::local(expected));
        for nowhere in ["missing", "loop"] {
            assert!(b.real_path(&at(nowhere)).await.is_err(), "{nowhere}");
        }
        assert!(b.is_inside(&at("loop"), &at("foo")).await.is_err());
        assert!(b.is_inside(&at("foo"), &at("loop")).await.is_err());
    }

    #[test]
    fn is_inside_goes_by_device_and_inode_and_not_by_the_path() {
        let dir = tempdir();
        std::fs::create_dir_all(dir.join("mount/sub")).unwrap();
        std::fs::create_dir(dir.join("folder")).unwrap();
        let ask = |mount: (u64, u64)| {
            is_inside_with(
                &Location::local(dir.join("mount/sub")),
                &Location::local(dir.join("folder")),
                |path| {
                    Ok(match path.file_name().and_then(|name| name.to_str()) {
                        Some("folder") => (1, 7),
                        Some("mount") => mount,
                        _ => (1, 1),
                    })
                },
            )
        };
        // `folder` bind-mounted at `mount`: other paths, one folder.
        assert_eq!(ask((1, 7)), Ok(true));
        // The same inode number on another disk is another folder.
        assert_eq!(ask((2, 7)), Ok(false));
    }

    /// The same with the system's own answer: the top folders of virtual
    /// filesystems often have the same inode number.
    #[tokio::test]
    async fn is_inside_tells_two_disks_with_one_inode_number_apart() {
        use std::os::unix::fs::MetadataExt;
        let inode = |path: &str| std::fs::metadata(path).map(|meta| meta.ino()).ok();
        let (a, b) = ("/proc", "/sys");
        if inode(a).is_none() || inode(a) != inode(b) {
            eprintln!("skipped: {a} and {b} have no inode number in common");
            return;
        }
        let answer = backend()
            .is_inside(&Location::local(a), &Location::local(b))
            .await;
        assert_eq!(answer, Ok(false));
    }

    #[tokio::test]
    async fn a_write_that_fails_part_way_is_reported_by_close() {
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAPACITY);
        let join =
            tokio::task::spawn_blocking(move || write_chunks(FailsAfter { ok: 1 }, &mut rx, false));
        let mut sink = WriterSink {
            tx,
            join: Some(join),
            location: Location::local("/full"),
        };
        // The first chunk is written; the second fails on the thread. Later
        // sends may or may not notice; `close` must.
        let _ = sink.send(vec![1]).await;
        let _ = sink.send(vec![2]).await;
        let _ = sink.send(vec![3]).await;
        let err = sink
            .close()
            .await
            .expect_err("close must report the failure");
        assert!(format!("{err:?}").contains("28"), "{err:?}");
    }

    #[tokio::test]
    async fn writing_to_a_full_device_does_not_close_successfully() {
        // /dev/full accepts open() and fails every write with ENOSPC.
        let mut sink = backend()
            .write(&Location::local("/dev/full"))
            .await
            .expect("open /dev/full");
        let _ = sink.send(vec![0u8; 4096]).await;
        assert!(sink.close().await.is_err());
    }

    #[test]
    fn chunks_are_written_in_order_and_flushed_on_success() {
        let (mut tx, mut rx) = mpsc::channel::<Vec<u8>>(4);
        tx.try_send(vec![1, 2]).expect("send");
        tx.try_send(vec![3]).expect("send");
        drop(tx);
        let mut out = Vec::new();
        write_chunks(&mut out, &mut rx, true).expect("ok");
        assert_eq!(out, vec![1, 2, 3]);
    }
}
