//! `SftpBackend` — the SFTP protocol module (Stage 14, `feature = "sftp"`).
//! See the dated survey comment in `Cargo.toml` for why `russh` +
//! `russh-sftp` were chosen over shelling out to the system `ssh` binary,
//! and the documented fallback design if that choice needs revisiting
//! later (the module boundary means switching never touches `core::vfs::
//! Backend`, `core::remote::RemoteManager`, or `ui::dialogs::connect`).
//!
//! **Handshake shape.** [`connect`] is the only entry point, called by
//! `core::remote::RemoteManager::connect`'s spawned task (never by
//! anything else — a real SSH session is too expensive to build
//! speculatively). It runs, in order:
//!
//! 1. **TCP + key exchange** (`russh::client::connect`), during which
//!    [`ClientHandler::check_server_key`] fires exactly once. It checks
//!    the standard `~/.ssh/known_hosts` (`russh::keys::known_hosts`,
//!    which understands OpenSSH's format including hashed `|1|salt|hash`
//!    entries) via a `spawn_blocking` call — file I/O never runs on the
//!    async task. A **known, matching** key returns immediately; a
//!    **changed** key (`known_hosts::Error::KeyChanged`, a real
//!    MITM-shaped mismatch) rejects the connection with no prompt at all
//!    — there is no sane "trust anyway" default for that case, unlike
//!    first contact. A genuinely **unknown** host sends
//!    `ConnectEvent::HostKeyPrompt` up `core::remote`'s event channel and
//!    awaits the human's answer (timeout-bounded — CLAUDE.md's "timeout
//!    foreign waits"); accepting appends to `known_hosts` via
//!    `learn_known_hosts` so the *next* connection to this host is silent.
//! 2. **Auth**, tried in the order CLAUDE.md's stage description names:
//!    ssh-agent (`russh::keys::agent::client::AgentClient::connect_env`,
//!    tried silently — an absent/unreachable agent is routine, not worth
//!    a prompt), then each default key file under `~/.ssh/`
//!    (`id_ed25519`, `id_ecdsa`, `id_rsa` — prompting for a passphrase
//!    only for a key that's actually encrypted, via
//!    `ConnectEvent::AuthPrompt { stage: AuthStage::KeyPassphrase, .. }`),
//!    then a plain password prompt
//!    (`AuthStage::Password`) as the last resort. Every prompt reuses
//!    `core::fs::ops`'s capacity-1 reply-channel pattern.
//! 3. **SFTP subsystem**: `channel_open_session` →
//!    `request_subsystem(true, "sftp")` → `SftpSession::new` over that
//!    channel's byte stream — exactly `russh-sftp`'s own documented
//!    client shape (see its `sftp_client.rs` example).
//!
//! **Disclosed simplifications** (all named here once rather than
//! scattered as inline caveats):
//! - A key file that fails to decode with no passphrase is *always*
//!   treated as "needs a passphrase, ask" — this crate doesn't
//!   distinguish that from a genuinely corrupt/unsupported key file, since
//!   either way the only next step available is asking and moving on if
//!   the answer doesn't help.
//! - Password auth gets exactly one attempt; a wrong password fails the
//!   whole connect rather than re-prompting. A future stage that wants
//!   OpenSSH's usual 3-attempt UX can loop `authenticate`'s password
//!   branch without touching anything else here.
//! - [`parse_authority`] doesn't understand bracketed IPv6 literals
//!   (`[::1]:2222`) — a literal with a colon in it will misparse. Every
//!   sibling Saola surface that types a URI by hand has the same gap
//!   today; revisit if it ever matters in practice.
//! - `russh-sftp` carries every name as a `String`, and turns bytes that
//!   aren't UTF-8 into U+FFFD as it receives them, so the real name of such
//!   an item is lost before this module sees it. The item is listed
//!   ([`listed_names`]), but nothing can act on it: every path goes to the
//!   server through [`wire_text`], which refuses any name it can't vouch
//!   for. The dated survey comment in `Cargo.toml` says what the crate would
//!   need.
//!
//! **No `Caps::WATCH`, `Caps::TRASH`, `Caps::LOCAL_PATH`, or
//! `Caps::THUMBNAILS`** — see [`SftpBackend::caps`]'s own doc comment for
//! why each is honestly absent. `Caps::RENAME_IN_PLACE` *is* set: SFTP's
//! `SSH_FXP_RENAME` is a real single server-side operation, not something
//! this module fakes with a copy+delete.

use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::channel::mpsc;
use futures::sink::{Sink, SinkExt};
use futures::stream::{BoxStream, StreamExt};
use russh::client;
use russh::keys::{HashAlg, PrivateKeyWithHashAlg};
use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::fs::Metadata;
use russh_sftp::extensions::Statvfs;
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::task::JoinHandle;

use crate::core::fs::entry::{EntryKind, FileEntry};
use crate::core::remote::{AuthStage, ConnectEvent, ConnectRequest, HostKeyPrompt, PROMPT_TIMEOUT};
use crate::core::vfs::{
    Backend, Caps, DirEvent, FsStats, LinkTarget, Location, ReadStream, SSH_PORT, VfsError,
    WriteOptions, WriteSink, split_authority,
};
use crate::tr;

/// Default SSH port when the URI/authority didn't specify one — the same
/// default OpenSSH itself uses.
const DEFAULT_PORT: u16 = SSH_PORT;

/// Bytes read/written per chunk on `read`/`write` — same value and
/// reasoning as `modules::local::CHUNK_SIZE`.
const CHUNK_SIZE: usize = 64 * 1024;

/// Channel capacity for `read`/`write`'s chunk bridge — same value and
/// reasoning as `modules::local::CHANNEL_CAPACITY`.
const CHANNEL_CAPACITY: usize = 4;

/// How long the initial TCP + key-exchange step waits before giving up —
/// separate from `PROMPT_TIMEOUT` (which bounds a *human* answering a
/// prompt): this bounds the network itself being unreachable, which
/// should fail far sooner than two minutes.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Default key files tried, in order, after ssh-agent — the same
/// precedence OpenSSH's own client uses for its default `IdentityFile`
/// list (minus the legacy DSA entry, which nothing this app targets still
/// generates).
const DEFAULT_KEY_NAMES: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];

pub const SCHEME: &str = "sftp";

/// A live, authenticated SFTP session — see the module doc comment for
/// how [`connect`] builds one. `Clone` is cheap (every field is an `Arc`);
/// `modules::resolve` clones one out of `core::remote`'s pool on every
/// call, the same "backends are cheap to hand out" posture
/// `modules::local::LocalBackend` (a unit struct) already has, just paid
/// for once at connect time instead of never.
#[derive(Clone)]
pub struct SftpBackend {
    /// Keeps the underlying SSH connection alive for as long as any clone
    /// of this backend exists. Never touched again after [`connect`]'s
    /// handshake (every VFS operation goes through `sftp`, whose methods
    /// all take `&self`) — a bare `Arc` (no `Mutex`) is enough because
    /// nothing here ever needs `&mut Handle` a second time. Prefixed `_`
    /// because it's genuinely never *read*, only kept alive; naming it
    /// this way (rather than `#[allow(dead_code)]`) is self-documenting
    /// about why a field with no accessor still earns its place in the
    /// struct.
    ///
    /// `dyn Any` because nothing here uses its type, which lets a test put
    /// an SFTP session without SSH underneath into a real backend.
    _session: Arc<dyn std::any::Any + Send + Sync>,
    sftp: Arc<SftpSession>,
    /// Whether the server offers `statvfs@openssh.com`, probed once in
    /// [`connect`]. Decides [`Caps::STATFS`]; `caps()` is synchronous, so
    /// the answer has to be stored, not asked for on each call.
    statfs: bool,
}

#[async_trait]
impl Backend for SftpBackend {
    fn scheme(&self) -> &'static str {
        SCHEME
    }

    fn caps(&self) -> Caps {
        // No `WATCH`: SFTP has no server-push change notification; the UI
        // falls back to refresh-on-navigate + F5 (CLAUDE.md).
        // No `TRASH`: no server-side recycle bin to move into —
        // a delete here is a permanent `OpKind::Delete`
        // (`app::file_ops::plan_removal`), worded as such.
        // No `LOCAL_PATH`: files live on the remote host; "open" downloads
        // to a read-only temp copy (`core::open_copy`,
        // `app::remote_open`), with a caveat.
        // No `THUMBNAILS`: generating a directory's worth of thumbnails
        // one network round trip per file at a time is a real performance
        // concern this stage doesn't take on (see `core::thumbs`'s "known
        // gaps" for the local equivalent's own stated limits) — a future
        // stage could opt this in once there's a cache-first story.
        // `RENAME_IN_PLACE` *is* honest: `SSH_FXP_RENAME` really is one
        // server-side operation, so `core::fs::ops`'s same-backend fast
        // path and `core::fs::undo::can_undo_rename` both apply for free.
        // `SET_PERMISSIONS`: `SSH_FXP_SETSTAT` with a permissions
        // attribute is part of the base protocol, every server has it.
        // `SYMLINK`: `SSH_FXP_SYMLINK` is base protocol too; a server that
        // refuses answers `SSH_FX_OP_UNSUPPORTED`, which `sftp_error`
        // words as `Unsupported`. There is no way to ask in advance.
        // `STATFS` is the one that is optional: only set when the connect
        // probe saw `statvfs@openssh.com`.
        caps_for(self.statfs)
    }

    async fn list(&self, location: &Location) -> Result<Vec<FileEntry>, VfsError> {
        Ok(self.list_reporting_gaps(location).await?.0)
    }

    async fn list_reporting_gaps(
        &self,
        location: &Location,
    ) -> Result<(Vec<FileEntry>, bool), VfsError> {
        let path = wire_path(location)?;
        let entries = self
            .sftp
            .read_dir(path.clone())
            .await
            .map_err(|err| sftp_error(location, err))?;
        let mut name_of = listed_names();
        let mut left_out = false;
        let listed: Vec<_> = entries
            .filter(|entry| {
                // Drops empty names and names with a "/" (the crate has
                // already dropped "." and ".."): none is a real child, and
                // each is dangerous to join onto a path (see
                // `core::fs::ops::is_unsafe_entry_name`).
                let unsafe_name = crate::core::fs::ops::is_unsafe_entry_name(std::ffi::OsStr::new(
                    &entry.file_name(),
                ));
                left_out |= unsafe_name;
                !unsafe_name
            })
            .map(|entry| entry_from_metadata(name_of(entry.file_name()), &entry.metadata()))
            .collect();
        // A server may leave out, without a word, what it can't look at:
        // OpenSSH's lists a folder that can't be entered (mode 0444) as
        // empty. Looking at "." inside it is refused there, which tells the
        // two apart. Only an empty listing needs the extra round trip. Any
        // failure counts, a lost connection too: the folder is then not known
        // to be empty.
        //
        // What this can't see: a server that drops some items and sends the
        // others.
        if listed.is_empty() && !left_out {
            let inside = self.sftp.symlink_metadata(format!("{path}/.")).await;
            left_out = inside.is_err();
        }
        Ok((listed, left_out))
    }

    async fn metadata(&self, location: &Location) -> Result<FileEntry, VfsError> {
        let path = wire_path(location)?;
        let meta = self
            .sftp
            .symlink_metadata(path)
            .await
            .map_err(|err| sftp_error(location, err))?;
        let name = location
            .path
            .file_name()
            .map(OsString::from)
            .unwrap_or_default();
        Ok(entry_from_metadata(name, &meta))
    }

    async fn read(&self, location: &Location) -> Result<ReadStream, VfsError> {
        let path = wire_path(location)?;
        let mut file = self
            .sftp
            .open(path)
            .await
            .map_err(|err| sftp_error(location, err))?;

        let (mut tx, rx) = mpsc::channel::<Result<Vec<u8>, VfsError>>(CHANNEL_CAPACITY);
        let loc = location.clone();
        // Detached, like `modules::local::LocalBackend::read` — `tokio::
        // spawn`, not `spawn_blocking`: `File`'s `AsyncRead` impl talks to
        // the SFTP channel over the shared runtime, it isn't a blocking
        // syscall wrapped for the blocking pool.
        tokio::spawn(async move {
            let mut buf = vec![0u8; CHUNK_SIZE];
            loop {
                match file.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(Ok(buf[..n].to_vec())).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        // Network death mid-read surfaces here as an
                        // ordinary `io::Error` — worded, never a panic.
                        let _ = tx
                            .send(Err(VfsError::Unavailable {
                                message: format!("{loc}: {err}"),
                            }))
                            .await;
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
        let path = wire_path(location)?;
        let opened = self
            .sftp
            .open_with_flags_and_attributes(path, open_flags(options), open_attrs(options))
            .await;
        let file = match opened {
            Ok(file) => file,
            Err(err) => {
                let err = sftp_error(location, err);
                return Err(if options.create_new {
                    taken_or(&self.sftp, location, err).await
                } else {
                    err
                });
            }
        };

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAPACITY);
        let loc = location.clone();
        let join = tokio::spawn(async move {
            let result = write_remote(file, &mut rx, options.sync).await;
            if let Err(err) = &result {
                eprintln!("skidbladnir: write to {loc} failed: {err}");
            }
            result
        });

        Ok(Box::pin(SftpWriterSink {
            tx,
            join: Some(join),
            location: location.clone(),
        }))
    }

    /// Compares the server's canonical paths (`SSH_FXP_REALPATH`, which
    /// OpenSSH resolves with `realpath(3)`, following symlinks). SFTP v3
    /// reports no inode numbers, so two hard links to one file are not
    /// recognised; the ops engine's replace-by-rename is safe for them
    /// anyway (see `core::fs::ops`).
    ///
    /// A side the server says doesn't exist is `Ok(false)`; any other
    /// failure (a lost connection, permission denied) is the error, since
    /// it can't rule out the same file.
    async fn same_file(&self, a: &Location, b: &Location) -> Result<bool, VfsError> {
        // Equal names say nothing when they aren't the real ones.
        wire_path(a)?;
        wire_path(b)?;
        if a == b {
            return Ok(true);
        }
        match (
            canonical_path(&self.sftp, a).await?,
            canonical_path(&self.sftp, b).await?,
        ) {
            (Some(a), Some(b)) => Ok(a == b),
            _ => Ok(false),
        }
    }

    async fn is_inside(&self, location: &Location, folder: &Location) -> Result<bool, VfsError> {
        is_inside_remote(&self.sftp, location, folder).await
    }

    async fn real_path(&self, location: &Location) -> Result<Location, VfsError> {
        match canonical_path(&self.sftp, location).await? {
            Some(path) => Ok(Location {
                path: PathBuf::from(path),
                ..location.clone()
            }),
            None => Err(VfsError::NotFound {
                location: location.to_string(),
            }),
        }
    }

    async fn mkdir(&self, location: &Location) -> Result<(), VfsError> {
        match self.sftp.create_dir(wire_path(location)?).await {
            Ok(()) => Ok(()),
            Err(err) => Err(taken_or(&self.sftp, location, sftp_error(location, err)).await),
        }
    }

    /// russh-sftp's `create_dir` sends no attributes, so the folder is closed
    /// right after it is made. It is still empty then. A server that refuses
    /// leaves it with its own default; the files put into it are still asked to
    /// be created for their owner only.
    ///
    /// The set-group-ID bit that a folder gets from the one around it is set
    /// again with the rest, which would clear it otherwise.
    async fn mkdir_private(&self, location: &Location) -> Result<(), VfsError> {
        self.mkdir(location).await?;
        let made = self
            .metadata(location)
            .await
            .ok()
            .and_then(|made| made.mode);
        let mode = 0o700 | (made.unwrap_or(0) & 0o2000);
        if let Err(err) = self.set_permissions_nofollow(location, mode).await {
            eprintln!("skidbladnir: couldn't close the new folder {location}: {err}");
        }
        Ok(())
    }

    async fn rename(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        rename_remote(&self.sftp, from, to).await
    }

    async fn rename_noreplace(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        rename_remote_noreplace(&self.sftp, from, to).await
    }

    /// Non-recursive, like `modules::local::LocalBackend::remove` — the
    /// same contract `core::vfs::Backend::remove` documents everywhere:
    /// removes an empty directory or a single file/symlink, recursion is
    /// `core::fs::ops`'s job.
    async fn remove(&self, location: &Location) -> Result<(), VfsError> {
        let path = wire_path(location)?;
        let meta = self
            .sftp
            .symlink_metadata(&path)
            .await
            .map_err(|err| sftp_error(location, err))?;
        let result = if meta.is_dir() {
            self.sftp.remove_dir(&path).await
        } else {
            self.sftp.remove_file(&path).await
        };
        result.map_err(|err| sftp_error(location, err))
    }

    async fn set_times(
        &self,
        location: &Location,
        accessed: Option<SystemTime>,
        modified: Option<SystemTime>,
    ) -> Result<(), VfsError> {
        let path = wire_path(location)?;
        let Some(attrs) = times_attrs(accessed, modified, SystemTime::now()) else {
            return Ok(());
        };
        // The request follows a link; the look is a step of its own.
        if self.metadata(location).await?.is_symlink {
            return Err(VfsError::link_at_name(location));
        }
        self.sftp
            .set_metadata(path, attrs)
            .await
            .map_err(|err| sftp_error(location, err))
    }

    /// `target` is stored as written. The argument mapping, and why it
    /// looks reversed, is documented on [`sftp_symlink_args`].
    async fn symlink(&self, target: &Path, link: &Location) -> Result<(), VfsError> {
        let (first, second) = sftp_symlink_args(target, link)?;
        match self.sftp.symlink(first, second).await {
            Ok(()) => Ok(()),
            Err(err) => Err(taken_or(&self.sftp, link, sftp_error(link, err)).await),
        }
    }

    /// `SSH_FXP_READLINK`, then `SSH_FXP_STAT`, which follows links. OpenSSH
    /// answers "no such file" for a circle of links too.
    async fn read_link(&self, link: &Location) -> Result<LinkTarget, VfsError> {
        let path = wire_path(link)?;
        let target = self
            .sftp
            .read_link(&path)
            .await
            .map_err(|err| sftp_error(link, err))?;
        // Not the target as the server has it: a Move would lose the right one.
        let target = exact(target)?;
        let leads_to = match self.sftp.metadata(&path).await {
            Ok(meta) => Some(entry_from_metadata(OsString::new(), &meta).kind),
            Err(err) => match sftp_error(link, err) {
                VfsError::NotFound { .. } => None,
                other => return Err(other),
            },
        };
        Ok(LinkTarget {
            path: PathBuf::from(target),
            leads_to,
        })
    }

    async fn set_permissions(&self, location: &Location, mode: u32) -> Result<(), VfsError> {
        self.sftp
            .set_metadata(wire_path(location)?, permissions_attrs(mode))
            .await
            .map_err(|err| sftp_error(location, err))
    }

    async fn statfs(&self, location: &Location) -> Result<FsStats, VfsError> {
        if !self.statfs {
            return Err(unsupported(&tr!("vfs-operation-free-space")));
        }
        match self.sftp.fs_info(wire_path(location)?).await {
            Ok(Some(raw)) => Ok(fs_stats_from(&raw)),
            Ok(None) => Err(unsupported(&tr!("vfs-operation-free-space"))),
            Err(err) => Err(sftp_error(location, err)),
        }
    }

    /// Always `None` — no `Caps::WATCH` (see [`Self::caps`]).
    fn watch(&self, _location: &Location) -> Option<BoxStream<'static, DirEvent>> {
        None
    }
}

/// The text to send for `path`, or an error when the server would not read
/// it as exactly this path. The only way from a path to the wire, for link
/// targets too.
///
/// Refused: bytes that aren't UTF-8 (the crate sends text only), and U+FFFD,
/// which is what the crate puts in place of such bytes in a name it receives.
/// A name can really hold that character, but the two can't be told apart,
/// and acting on the wrong one of them would change another file. Asking the
/// server doesn't settle it: it only says whether the name exists, not
/// whether that is the item the person chose.
fn wire_text(path: &Path) -> Result<String, VfsError> {
    match path.to_str() {
        Some(text) => exact(text.to_owned()),
        None => Err(name_not_exact()),
    }
}

/// [`wire_text`] for the path of `location`.
fn wire_path(location: &Location) -> Result<String, VfsError> {
    wire_text(&location.path)
}

/// `text` from or for the server, unless it may stand for other bytes.
fn exact(text: String) -> Result<String, VfsError> {
    if text.contains(char::REPLACEMENT_CHARACTER) {
        Err(name_not_exact())
    } else {
        Ok(text)
    }
}

fn name_not_exact() -> VfsError {
    VfsError::Other {
        message: tr!("sftp-name-not-exact"),
    }
}

/// Names the items of one folder listing, in order.
///
/// Rows, the selection and undo know an item by its name, so items whose real
/// names became the same text need different ones. The first keeps the text;
/// for each later one a byte that is never UTF-8 takes the place of one
/// U+FFFD. It reads the same on screen, and [`wire_text`] refuses it.
fn listed_names() -> impl FnMut(String) -> OsString {
    let mut seen: HashMap<String, usize> = HashMap::new();
    move |text| {
        if !text.contains(char::REPLACEMENT_CHARACTER) {
            return OsString::from(text);
        }
        let earlier = seen.entry(text.clone()).or_default();
        let name = earlier.checked_sub(1).and_then(|nth| stand_in(&text, nth));
        *earlier += 1;
        name.unwrap_or_else(|| OsString::from(text))
    }
}

/// The `nth` name that reads as `text` but differs from it in one U+FFFD.
/// `None` when they run out, after 64 for each U+FFFD: those rows then share
/// a name, and are still refused.
fn stand_in(text: &str, nth: usize) -> Option<OsString> {
    // Bytes that only continue a character: with none to continue, each is
    // shown as one U+FFFD.
    const FIRST: u8 = 0x80;
    const COUNT: usize = 0x40;
    let (at, mark) = text
        .match_indices(char::REPLACEMENT_CHARACTER)
        .nth(nth / COUNT)?;
    let byte = FIRST + u8::try_from(nth % COUNT).ok()?;
    let mut bytes = text.as_bytes().to_vec();
    bytes.splice(at..at + mark.len(), [byte]);
    Some(OsString::from_vec(bytes))
}

/// Builds a [`FileEntry`] from an SFTP [`Metadata`] — the remote
/// equivalent of `modules::local::entry_from_metadata`, same "never
/// resolve a symlink's target kind" posture: a symlink's `file_type()`
/// reports `FileType::Symlink`, which is neither `is_dir()` nor
/// `is_file()`, so it falls to [`EntryKind::Other`] exactly the way a
/// local symlink does.
fn entry_from_metadata(name: OsString, meta: &Metadata) -> FileEntry {
    let is_symlink = meta.file_type().is_symlink();
    let kind = if meta.file_type().is_dir() {
        EntryKind::Directory
    } else if meta.file_type().is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    FileEntry {
        name,
        kind,
        size: meta.len(),
        modified: meta.modified().ok(),
        is_symlink,
        mode: meta.permissions.map(|mode| mode & 0o7777),
    }
}

/// The capability set for a connected server; `statfs` is whether the
/// connect probe found `statvfs@openssh.com`. Split out of `caps()` so the
/// rule is testable without a live session.
fn caps_for(statfs: bool) -> Caps {
    let mut caps = Caps::RENAME_IN_PLACE | Caps::SET_PERMISSIONS | Caps::SYMLINK;
    caps.set(Caps::STATFS, statfs);
    caps
}

/// The two strings to hand to `SftpSession::symlink(path, target)`, in
/// that order, so that the target string is the FIRST string on the wire.
///
/// Wire fact, read from russh-sftp 2.4.0 source: `symlink(path, target)`
/// builds `protocol::Symlink { linkpath: path, targetpath: target }`, and
/// the serializer writes struct fields in declaration order, `linkpath`
/// then `targetpath`. So the library's parameter named `path` is sent
/// first, and it is the parameter named `path` that must carry our
/// *target*. OpenSSH's `sftp-server` (and its own `sftp` client) treat the
/// first string as the target and the second as the new link, which is the
/// opposite of the order the protocol draft names them in. Getting this
/// wrong silently creates a link at the target's path.
///
/// Re-verify against the serializer on any russh-sftp upgrade; the test
/// `symlink_target_string_precedes_the_link_string_on_the_wire` pins it.
fn sftp_symlink_args(target: &Path, link: &Location) -> Result<(String, String), VfsError> {
    Ok((wire_text(target)?, wire_path(link)?))
}

fn unsupported(operation: &str) -> VfsError {
    VfsError::Unsupported {
        operation: operation.to_owned(),
    }
}

/// A setstat that changes the times. Version 3 has whole seconds from 1970 to
/// 2106, and sends both times or neither: one left out would arrive as 1970.
/// So without an access time `now` is sent, and `None` (nothing to send) when
/// there is no modification time it can hold.
fn times_attrs(
    accessed: Option<SystemTime>,
    modified: Option<SystemTime>,
    now: SystemTime,
) -> Option<FileAttributes> {
    let mtime = system_time_to_u32(modified?)?;
    Some(FileAttributes {
        atime: system_time_to_u32(accessed.unwrap_or(now)),
        mtime: Some(mtime),
        ..FileAttributes::default()
    })
}

/// A setstat that changes only the permission bits (`0o7777`).
fn permissions_attrs(mode: u32) -> FileAttributes {
    FileAttributes {
        permissions: Some(mode & 0o7777),
        ..FileAttributes::default()
    }
}

/// `statvfs@openssh.com` counts blocks of `fragment_size` bytes (the same
/// meaning as POSIX `f_frsize`); saturating so a bogus reply cannot panic.
fn fs_stats_from(raw: &Statvfs) -> FsStats {
    let unit = raw.fragment_size;
    FsStats {
        total: raw.blocks.saturating_mul(unit),
        free: raw.blocks_free.saturating_mul(unit),
        available: raw.blocks_avail.saturating_mul(unit),
    }
}

/// Whether the connect-time `fs_info` probe means the server speaks
/// `statvfs@openssh.com`. `Ok(None)` is the library's "extension not
/// offered"; a status error (say, permission denied on the probe path)
/// still proves the server understood the request, except
/// `OP_UNSUPPORTED`, which says it did not; a transport error proves
/// nothing, so it counts as unsupported.
fn statfs_probe_supported(probe: &Result<Option<Statvfs>, SftpError>) -> bool {
    match probe {
        Ok(reply) => reply.is_some(),
        Err(SftpError::Status(status)) => status.status_code != StatusCode::OpUnsupported,
        Err(_) => false,
    }
}

fn system_time_to_u32(time: SystemTime) -> Option<u32> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u32::try_from(duration.as_secs()).ok())
}

/// Maps an SFTP protocol/transport error onto a human-worded [`VfsError`]
/// — the remote equivalent of `modules::local::io_error`. A
/// `SSH_FX_*`-status failure gets a specific wording where one exists;
/// anything else (a dropped connection, a malformed reply) degrades to
/// [`VfsError::Unavailable`], never a panic — CLAUDE.md: "Network death
/// mid-op must surface as a worded `VfsError`".
fn sftp_error(location: &Location, err: SftpError) -> VfsError {
    if let SftpError::Status(status) = &err {
        return match status.status_code {
            StatusCode::NoSuchFile => VfsError::NotFound {
                location: location.to_string(),
            },
            StatusCode::PermissionDenied => VfsError::PermissionDenied {
                location: location.to_string(),
            },
            StatusCode::OpUnsupported => VfsError::Unsupported {
                operation: tr!("vfs-operation-other"),
            },
            StatusCode::NoConnection | StatusCode::ConnectionLost => VfsError::Unavailable {
                message: tr!("sftp-connection-lost", location = location.to_string()),
            },
            // The server only says "Failure" when a path is too long for it.
            // This is the limit on Linux.
            _ if location.path.as_os_str().len() >= crate::core::fs::PATH_MAX => {
                VfsError::PathTooLong
            }
            _ => VfsError::Other {
                message: format!("{location}: {err}"),
            },
        };
    }
    VfsError::Unavailable {
        message: format!("{location}: {err}"),
    }
}

/// `SSH_FXP_OPEN` flags for [`SftpBackend::write_with`]: always write +
/// create; `create_new` adds `EXCLUDE` (the server's `O_EXCL`, which also
/// refuses a symlink at the name), otherwise `TRUNCATE`.
fn open_flags(options: WriteOptions) -> OpenFlags {
    let mut flags = OpenFlags::WRITE | OpenFlags::CREATE;
    if options.create_new {
        flags |= OpenFlags::EXCLUDE;
    } else {
        flags |= OpenFlags::TRUNCATE;
    }
    flags
}

/// The server's canonical path for `location` (`SSH_FXP_REALPATH`), or
/// `None` when the server says it doesn't exist; see `same_file`. An answer
/// that isn't the exact path (a link may lead to one) is an error: two
/// different ones could look equal.
async fn canonical_path(
    sftp: &SftpSession,
    location: &Location,
) -> Result<Option<String>, VfsError> {
    match sftp.canonicalize(wire_path(location)?).await {
        Ok(path) => exact(path).map(Some),
        Err(err) => match sftp_error(location, err) {
            VfsError::NotFound { .. } => Ok(None),
            other => Err(other),
        },
    }
}

/// What a refusal to create something at `to` means.
///
/// SFTP v3 has no "already exists" status: OpenSSH refuses a taken name
/// with the catch-all "Failure". So only for that catch-all, and only if
/// something is at `to` (lstat, so a dangling symlink counts), the answer is
/// [`VfsError::AlreadyExists`]. A refusal with a status of its own
/// (permission denied) keeps it.
async fn taken_or(sftp: &SftpSession, to: &Location, err: VfsError) -> VfsError {
    match (err, wire_path(to)) {
        (VfsError::Other { .. }, Ok(path)) if sftp.symlink_metadata(&path).await.is_ok() => {
            VfsError::AlreadyExists {
                location: to.to_string(),
            }
        }
        (other, _) => other,
    }
}

/// `SftpBackend::is_inside`: compares the server's canonical paths by whole
/// components, so `/a/foobar` is not inside `/a/foo`. As blind as `same_file`
/// to what the protocol doesn't show: a bind mount on the server, or a server
/// whose `realpath` doesn't follow symlinks.
async fn is_inside_remote(
    sftp: &SftpSession,
    location: &Location,
    folder: &Location,
) -> Result<bool, VfsError> {
    match (
        canonical_path(sftp, location).await?,
        canonical_path(sftp, folder).await?,
    ) {
        (Some(location), Some(folder)) => Ok(Path::new(&location).starts_with(folder)),
        _ => Ok(false),
    }
}

/// `SSH_FXP_RENAME`, which is what russh-sftp's `SftpSession::rename` sends
/// (never the replacing `posix-rename@openssh.com`).
///
/// A taken `to` is recognised by [`taken_or`]. The server gives the same
/// "Failure" for a few other causes, a rename across its own filesystems
/// among them, and with something at `to` those can't be told apart.
async fn rename_remote(sftp: &SftpSession, from: &Location, to: &Location) -> Result<(), VfsError> {
    match sftp.rename(wire_path(from)?, wire_path(to)?).await {
        Ok(()) => Ok(()),
        Err(err) => Err(taken_or(sftp, to, sftp_error(from, err)).await),
    }
}

/// `SftpBackend::rename_noreplace`: look first (lstat), then rename.
///
/// The protocol (v3 draft, 6.5) calls an existing target an error, but a
/// client can't lean on that alone:
/// - OpenSSH's server is race-free for a regular file (it uses `link(2)`),
///   but for a folder or a symlink it checks with `stat`, which follows
///   links, so it replaces a *dangling symlink* with a renamed symlink;
/// - other servers just call `rename(2)`, which replaces files.
///
/// So the lstat here is what protects an entry that already exists, on
/// every server. **It is not atomic:** something created at `to` between
/// the two requests is protected only as far as the server's own rename
/// refuses it. The protocol offers nothing stronger that works for folders.
///
/// A case-only rename on a case-insensitive server is refused too: SFTP has
/// no inode numbers to tell it from a second file.
async fn rename_remote_noreplace(
    sftp: &SftpSession,
    from: &Location,
    to: &Location,
) -> Result<(), VfsError> {
    match sftp.symlink_metadata(wire_path(to)?).await {
        Ok(_) => Err(VfsError::AlreadyExists {
            location: to.to_string(),
        }),
        Err(err) => match sftp_error(to, err) {
            VfsError::NotFound { .. } => rename_remote(sftp, from, to).await,
            other => Err(other),
        },
    }
}

/// `SSH_FXP_OPEN` attributes for [`SftpBackend::write_with`]: with
/// `owner_only`, permissions `0o600` (OpenSSH's server passes them to
/// `open(2)` as the creation mode, so they apply only to a new file, and
/// its umask can only narrow them); otherwise none, the server's default.
fn open_attrs(options: WriteOptions) -> FileAttributes {
    if options.owner_only {
        FileAttributes {
            permissions: Some(0o600),
            ..FileAttributes::default()
        }
    } else {
        FileAttributes::empty()
    }
}

/// The writer task's body: writes each chunk in order and returns the
/// first error, then (when `sync` is set) flushes, then closes the handle.
///
/// Generic over `AsyncWrite` (not tied to `russh_sftp`'s `File`) so a test
/// can inject a writer that fails, the same seam `modules::local`'s
/// `write_chunks` has, without standing up the fake SFTP server the tests
/// below use for whole requests.
///
/// Why each step reports: russh-sftp pipelines writes, so `write_all`
/// returning only means the request was queued; a server's refusal of an
/// earlier chunk surfaces on a later `write_all`, on `flush` or on
/// `shutdown`, all of which wait for the outstanding acknowledgements.
/// `flush` also sends `fsync@openssh.com` when the server offers it (and
/// quietly does nothing more when it doesn't: the server then makes no
/// stable-storage promise this client could ask for). `shutdown` is the
/// handle's `SSH_FXP_CLOSE`, whose status is the server's last word.
///
/// Returning early drops `rx`, so the engine's next `send` fails and it
/// closes the sink, which hands it this error (see `SftpWriterSink`).
async fn write_remote<W: AsyncWrite + Unpin>(
    mut file: W,
    rx: &mut mpsc::Receiver<Vec<u8>>,
    sync: bool,
) -> std::io::Result<()> {
    while let Some(chunk) = rx.next().await {
        file.write_all(&chunk).await?;
    }
    if sync {
        file.flush().await?;
    }
    file.shutdown().await
}

/// The [`WriteSink`] `SftpBackend::write` returns — a straight port of
/// `modules::local::WriterSink`'s shape (see that type's doc comment for
/// the full "why `Sink::close` must join the writer task" story); only
/// the writer task's own body differs (async SFTP writes instead of a
/// blocking-pool `std::fs::File`).
struct SftpWriterSink {
    tx: mpsc::Sender<Vec<u8>>,
    /// The writer task's result is its first write error, if any — a
    /// remote write the server refused must reach the caller through
    /// `poll_close`, or a partial upload reports as done and a Move then
    /// deletes its local source.
    join: Option<JoinHandle<std::io::Result<()>>>,
    location: Location,
}

impl Sink<Vec<u8>> for SftpWriterSink {
    type Error = VfsError;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), VfsError>> {
        Pin::new(&mut self.tx)
            .poll_ready(cx)
            .map_err(|_| channel_closed(&self.location))
    }

    fn start_send(mut self: Pin<&mut Self>, item: Vec<u8>) -> Result<(), VfsError> {
        Pin::new(&mut self.tx)
            .start_send(item)
            .map_err(|_| channel_closed(&self.location))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), VfsError>> {
        Pin::new(&mut self.tx)
            .poll_flush(cx)
            .map_err(|_| channel_closed(&self.location))
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), VfsError>> {
        let _ = Pin::new(&mut self.tx).poll_close(cx);

        let Some(join) = self.join.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        match Pin::new(join).poll(cx) {
            Poll::Ready(result) => {
                self.join = None;
                Poll::Ready(writer_result(&self.location, result))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// What the joined writer task means for `close`: a panicked task or a
/// failed remote write is an error, worded like the rest of this module
/// (the `io::Error` text keeps the server's own message).
fn writer_result(
    location: &Location,
    joined: Result<std::io::Result<()>, tokio::task::JoinError>,
) -> Result<(), VfsError> {
    match joined {
        Err(err) => Err(VfsError::Other {
            message: tr!(
                "vfs-internal-writing",
                location = location.to_string(),
                detail = err.to_string()
            ),
        }),
        Ok(Err(err)) => Err(VfsError::Other {
            message: format!("{location}: {err}"),
        }),
        Ok(Ok(())) => Ok(()),
    }
}

fn channel_closed(location: &Location) -> VfsError {
    VfsError::Other {
        message: tr!("vfs-write-channel-closed", location = location.to_string()),
    }
}

// ── Connect / auth / host-key handshake ─────────────────────────────────

/// `russh::client::Handler` — see the module doc comment for the full
/// host-key flow. Everything else (`channel_open_confirmation` etc.) uses
/// the trait's own default (no-op) implementations; this backend only
/// ever opens one session channel and never receives unsolicited server
/// requests it needs to react to.
struct ClientHandler {
    host: String,
    port: u16,
    tx: mpsc::Sender<ConnectEvent>,
    /// Set by `check_server_key` when it rejects the connection, so
    /// [`connect`] can build a precise error message afterward —
    /// `client::connect` itself only bubbles up a generic "key rejected"-
    /// shaped `russh::Error` with no room for *why*.
    reject_reason: Arc<Mutex<Option<String>>>,
}

impl ClientHandler {
    fn set_reject_reason(&self, reason: String) {
        let mut guard = lock_mutex(&self.reject_reason);
        *guard = Some(reason);
    }
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKey,
    ) -> Result<bool, Self::Error> {
        let host = self.host.clone();
        let port = self.port;
        let key_for_check = server_public_key.clone();
        let known = tokio::task::spawn_blocking(move || {
            russh::keys::known_hosts::check_known_hosts(&host, port, &key_for_check)
        })
        .await;

        match known {
            Ok(Ok(true)) => return Ok(true),
            // Not found at all — first contact, fall through to the
            // prompt below.
            Ok(Ok(false)) => {}
            // A recorded key exists and doesn't match (`KeyChanged`), or
            // the known_hosts file itself couldn't be parsed — either way
            // this is a hard reject with no prompt, per the module doc
            // comment: there is no sane "trust anyway" default here.
            Ok(Err(err)) => {
                self.set_reject_reason(tr!("sftp-known-hosts-failed", detail = err.to_string()));
                return Ok(false);
            }
            Err(join_err) => {
                self.set_reject_reason(tr!(
                    "sftp-known-hosts-internal",
                    detail = join_err.to_string()
                ));
                return Ok(false);
            }
        }

        let fingerprint = server_public_key.fingerprint(HashAlg::Sha256).to_string();
        let prompt = HostKeyPrompt {
            host: self.host.clone(),
            port: self.port,
            key_type: server_public_key.algorithm().to_string(),
            fingerprint,
        };
        let (reply_tx, mut reply_rx) = mpsc::channel(1);
        if !deliver(
            &mut self.tx,
            ConnectEvent::HostKeyPrompt {
                prompt,
                reply: reply_tx,
            },
        )
        .await
        {
            self.set_reject_reason(tr!("sftp-no-host-key-listener"));
            return Ok(false);
        }

        match tokio::time::timeout(PROMPT_TIMEOUT, reply_rx.next()).await {
            Ok(Some(true)) => {
                let host = self.host.clone();
                let port = self.port;
                let key_for_learn = server_public_key.clone();
                // Best-effort: a failed write to `known_hosts` doesn't
                // undo the human's decision to trust this key for *this*
                // session — it just means the next connection prompts
                // again, same as tonight's key never having been learned.
                let _ = tokio::task::spawn_blocking(move || {
                    russh::keys::known_hosts::learn_known_hosts(&host, port, &key_for_learn)
                })
                .await;
                Ok(true)
            }
            Ok(Some(false)) | Ok(None) => {
                self.set_reject_reason(tr!("sftp-host-key-rejected"));
                Ok(false)
            }
            Err(_elapsed) => {
                self.set_reject_reason(tr!("sftp-host-key-timed-out"));
                Ok(false)
            }
        }
    }
}

/// Delivers `event`, retrying through a full channel rather than dropping
/// it — every `ConnectEvent` is must-deliver (see that type's own doc
/// comment). Mirrors `core::fs::ops::send_event`'s identical shape and
/// reasoning, just for this module's own `ConnectEvent` type.
async fn deliver(tx: &mut mpsc::Sender<ConnectEvent>, event: ConnectEvent) -> bool {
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

/// Parses a [`Location`]'s `authority` (`"user@host:port"`, or any prefix
/// of that) into its three parts, defaulting the port to [`DEFAULT_PORT`]
/// when absent. Pure and hand-testable (no environment/network reads) —
/// see the module doc comment for the disclosed IPv6-literal gap.
/// Public so the prompts can be tested against what is dialled.
pub fn parse_authority(authority: &str) -> (Option<String>, String, u16) {
    // The same split the prompts show the server with.
    let (user, host, port) = split_authority(authority);
    (
        user.map(str::to_owned),
        host.to_owned(),
        port.unwrap_or(DEFAULT_PORT),
    )
}

fn default_user() -> String {
    std::env::var("USER")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "root".to_owned())
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn cancelled_error() -> VfsError {
    VfsError::Unavailable {
        message: tr!("remote-cancelled"),
    }
}

fn connect_error(
    host: &str,
    port: u16,
    err: russh::Error,
    reject_reason: &Arc<Mutex<Option<String>>>,
) -> VfsError {
    match lock_mutex(reject_reason).clone() {
        Some(reason) => VfsError::Unavailable {
            message: format!("{host}:{port}: {reason}"),
        },
        None => VfsError::Unavailable {
            message: tr!(
                "sftp-unreachable",
                host = host,
                port = port.to_string(),
                detail = err.to_string()
            ),
        },
    }
}

fn ssh_error(host: &str, err: russh::Error) -> VfsError {
    VfsError::Unavailable {
        message: format!("{host}: {err}"),
    }
}

/// One default key file's whole attempt: decode it (prompting for a
/// passphrase if it's encrypted), then try public-key auth with it.
/// Returns `Ok(true)` only on a genuine `AuthResult::Success`; everything
/// else (decode failure even after a passphrase, a passphrase prompt the
/// human skipped/let time out, or the server simply not accepting this
/// key) is `Ok(false)` — "try the next candidate", not an error, since
/// exhausting every key is an entirely ordinary path to falling through
/// to password auth.
async fn try_key_file(
    session: &mut client::Handle<ClientHandler>,
    user: &str,
    path: &Path,
    tx: &mut mpsc::Sender<ConnectEvent>,
) -> bool {
    let key = match russh::keys::load_secret_key(path, None) {
        Ok(key) => key,
        Err(_) => {
            let (reply_tx, mut reply_rx) = mpsc::channel(1);
            let delivered = deliver(
                tx,
                ConnectEvent::AuthPrompt {
                    stage: AuthStage::KeyPassphrase {
                        key_path: path.to_path_buf(),
                    },
                    reply: reply_tx,
                },
            )
            .await;
            if !delivered {
                return false;
            }
            let passphrase = match tokio::time::timeout(PROMPT_TIMEOUT, reply_rx.next()).await {
                Ok(Some(Some(passphrase))) => passphrase,
                _ => return false,
            };
            match russh::keys::load_secret_key(path, Some(&passphrase)) {
                Ok(key) => key,
                Err(_) => return false,
            }
        }
    };

    let with_hash = PrivateKeyWithHashAlg::new(Arc::new(key), None);
    match session.authenticate_publickey(user, with_hash).await {
        Ok(result) => result.success(),
        Err(_) => false,
    }
}

/// The whole auth ladder — ssh-agent, then default key files, then
/// password — see the module doc comment for the full reasoning behind
/// the order and each step's prompting behavior.
async fn authenticate(
    session: &mut client::Handle<ClientHandler>,
    user: &str,
    host: &str,
    tx: &mut mpsc::Sender<ConnectEvent>,
) -> Result<(), VfsError> {
    if let Ok(mut agent) = russh::keys::agent::client::AgentClient::connect_env().await
        && let Ok(identities) = agent.request_identities().await
    {
        for key in identities {
            if let Ok(result) = session
                .authenticate_publickey_with(user, key, None, &mut agent)
                .await
                && result.success()
            {
                return Ok(());
            }
        }
    }

    if let Some(home) = home_dir() {
        for name in DEFAULT_KEY_NAMES {
            let path = home.join(".ssh").join(name);
            if path.is_file() && try_key_file(session, user, &path, tx).await {
                return Ok(());
            }
        }
    }

    let (reply_tx, mut reply_rx) = mpsc::channel(1);
    let delivered = deliver(
        tx,
        ConnectEvent::AuthPrompt {
            stage: AuthStage::Password {
                user: user.to_owned(),
            },
            reply: reply_tx,
        },
    )
    .await;
    if !delivered {
        return Err(VfsError::Unavailable {
            message: tr!("sftp-no-password-listener"),
        });
    }
    let password = match tokio::time::timeout(PROMPT_TIMEOUT, reply_rx.next()).await {
        Ok(Some(Some(password))) => password,
        _ => {
            return Err(VfsError::PermissionDenied {
                location: host.to_owned(),
            });
        }
    };
    match session.authenticate_password(user, password).await {
        Ok(result) if result.success() => Ok(()),
        _ => Err(VfsError::PermissionDenied {
            location: host.to_owned(),
        }),
    }
}

/// The whole handshake — see the module doc comment. Called only from
/// `core::remote::RemoteManager`'s spawned connect task; `request` is
/// checked for cancellation between each major phase (there's no finer
/// granularity than that to check at — a single SFTP round trip isn't
/// interruptible mid-flight the way `core::fs::ops`'s chunked copy is).
pub(crate) async fn connect(
    location: &Location,
    request: &ConnectRequest,
    tx: &mut mpsc::Sender<ConnectEvent>,
) -> Result<SftpBackend, VfsError> {
    let authority = location.authority.as_deref().unwrap_or_default();
    let (user, host, port) = parse_authority(authority);
    let user = user.unwrap_or_else(default_user);

    if request.is_cancelled() {
        return Err(cancelled_error());
    }

    let reject_reason: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let handler = ClientHandler {
        host: host.clone(),
        port,
        tx: tx.clone(),
        reject_reason: reject_reason.clone(),
    };

    let config = Arc::new(client::Config::default());
    let connect_future = client::connect(config, (host.as_str(), port), handler);
    let mut session = match tokio::time::timeout(CONNECT_TIMEOUT, connect_future).await {
        Ok(Ok(session)) => session,
        Ok(Err(err)) => return Err(connect_error(&host, port, err, &reject_reason)),
        Err(_elapsed) => {
            return Err(VfsError::Unavailable {
                message: tr!("sftp-timed-out", host = host, port = port.to_string()),
            });
        }
    };

    if request.is_cancelled() {
        return Err(cancelled_error());
    }

    authenticate(&mut session, &user, &host, tx).await?;

    if request.is_cancelled() {
        return Err(cancelled_error());
    }

    let channel = session
        .channel_open_session()
        .await
        .map_err(|err| ssh_error(&host, err))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|err| ssh_error(&host, err))?;
    let sftp = SftpSession::new(channel.into_stream())
        .await
        .map_err(|err| VfsError::Unavailable {
            message: tr!(
                "sftp-subsystem-failed",
                host = host.as_str(),
                detail = err.to_string()
            ),
        })?;

    // One cheap round trip to learn whether `statvfs@openssh.com` works;
    // the home directory (`.`) is a path every account can stat.
    let statfs = statfs_probe_supported(&sftp.fs_info(".").await);

    Ok(SftpBackend {
        _session: Arc::new(session),
        sftp: Arc::new(sftp),
        statfs,
    })
}

#[cfg(test)]
mod raw_name_tests;

#[cfg(test)]
mod wording_tests {
    use super::*;
    use russh_sftp::protocol::Status;

    #[test]
    fn errors_read_as_they_did_before_the_catalogue() {
        let at = Location::parse("sftp://host/{ $x }");
        assert_eq!(cancelled_error().to_string(), "connection cancelled");
        assert_eq!(
            channel_closed(&at).to_string(),
            "write channel to sftp://host/{ $x } closed"
        );
        let status = |status_code| {
            SftpError::Status(Status {
                id: 0,
                status_code,
                error_message: String::new(),
                language_tag: String::new(),
            })
        };
        assert_eq!(
            sftp_error(&at, status(StatusCode::ConnectionLost)).to_string(),
            "sftp://host/{ $x }: the connection to the server was lost"
        );
        assert_eq!(
            sftp_error(&at, status(StatusCode::OpUnsupported)).to_string(),
            "This location doesn't support that operation"
        );
        let failed = writer_result(&at, Ok(Err(std::io::Error::other("disk full"))));
        assert_eq!(
            failed.map_err(|error| error.to_string()),
            Err("sftp://host/{ $x }: disk full".to_owned())
        );
        let reason = Arc::new(Mutex::new(Some("why".to_owned())));
        assert_eq!(
            connect_error("h", 22, russh::Error::Disconnect, &reason).to_string(),
            "h:22: why"
        );
        let none = Arc::new(Mutex::new(None));
        assert_eq!(
            connect_error("h", 22, russh::Error::Disconnect, &none).to_string(),
            format!("could not reach h:22: {}", russh::Error::Disconnect)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fs::create::{NewKind, create_first_free};

    // ── `parse_authority` — pure, no environment/network reads ──────────

    #[test]
    fn parses_user_host_and_port() {
        assert_eq!(
            parse_authority("jordan@10.0.0.10:2222"),
            (Some("jordan".to_owned()), "10.0.0.10".to_owned(), 2222)
        );
    }

    #[test]
    fn defaults_to_port_22_with_no_port_given() {
        assert_eq!(
            parse_authority("jordan@10.0.0.10"),
            (Some("jordan".to_owned()), "10.0.0.10".to_owned(), 22)
        );
    }

    #[test]
    fn a_bare_host_has_no_user() {
        assert_eq!(
            parse_authority("example.com"),
            (None, "example.com".to_owned(), 22)
        );
    }

    #[test]
    fn a_bare_host_with_a_port_still_has_no_user() {
        assert_eq!(
            parse_authority("example.com:2200"),
            (None, "example.com".to_owned(), 2200)
        );
    }

    #[test]
    fn a_non_numeric_port_keeps_the_whole_remainder_as_the_host() {
        assert_eq!(
            parse_authority("jordan@host:notaport"),
            (Some("jordan".to_owned()), "host:notaport".to_owned(), 22)
        );
    }

    #[test]
    fn an_empty_user_before_the_at_sign_is_treated_as_no_user() {
        assert_eq!(parse_authority("@host"), (None, "host".to_owned(), 22));
    }

    #[test]
    fn round_trips_through_locations_display_and_parse() {
        // `Location::parse`/`Display` (core::vfs) already own the
        // `scheme://authority/path` grammar — this proves this module's
        // own `parse_authority` agrees with what a human-typed connect
        // dialog URI actually produces for the `authority` half.
        let location = Location::parse("sftp://jordan@10.0.0.10:2222/srv");
        let authority = location.authority.as_deref().unwrap_or_default();
        assert_eq!(
            parse_authority(authority),
            (Some("jordan".to_owned()), "10.0.0.10".to_owned(), 2222)
        );
    }

    // ── `wire_path` ───────────────────────────────────────────────────────

    #[test]
    fn wire_path_renders_the_locations_path_as_a_plain_string() {
        let location = Location {
            scheme: "sftp".to_owned(),
            authority: Some("jordan@host".to_owned()),
            path: PathBuf::from("/srv/data"),
        };
        assert_eq!(wire_path(&location), Ok("/srv/data".to_owned()));
    }

    // ── `sftp_error` ─────────────────────────────────────────────────────

    #[test]
    fn sftp_error_words_no_such_file_as_not_found() {
        use russh_sftp::protocol::Status;
        let location = Location::parse("sftp://jordan@host/missing");
        let err = SftpError::Status(Status {
            id: 1,
            status_code: StatusCode::NoSuchFile,
            error_message: "no such file".to_owned(),
            language_tag: String::new(),
        });
        assert!(matches!(
            sftp_error(&location, err),
            VfsError::NotFound { .. }
        ));
    }

    #[test]
    fn sftp_error_falls_back_to_unavailable_for_a_transport_failure() {
        let location = Location::parse("sftp://jordan@host/x");
        let err = SftpError::IO("connection reset".to_owned());
        assert!(matches!(
            sftp_error(&location, err),
            VfsError::Unavailable { .. }
        ));
    }

    // ── `system_time_to_u32` ────────────────────────────────────────────

    #[test]
    fn system_time_to_u32_converts_a_reasonable_timestamp() {
        let time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(system_time_to_u32(time), Some(1_700_000_000));
    }

    #[test]
    fn system_time_to_u32_is_none_before_the_epoch() {
        let time = UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(system_time_to_u32(time), None);
    }

    // ── symlink / set_permissions / statfs helpers ──────────────────────

    #[test]
    fn caps_include_statfs_only_when_the_server_offered_it() {
        let with = caps_for(true);
        let without = caps_for(false);
        assert!(with.contains(Caps::STATFS));
        assert!(!without.contains(Caps::STATFS));
        for caps in [with, without] {
            assert!(caps.contains(Caps::SYMLINK));
            assert!(caps.contains(Caps::SET_PERMISSIONS));
            assert!(caps.contains(Caps::RENAME_IN_PLACE));
        }
    }

    #[test]
    fn permissions_attrs_sets_only_the_permission_bits() {
        let attrs = permissions_attrs(0o100_755);
        assert_eq!(attrs.permissions, Some(0o755));
        assert_eq!(attrs.atime, None);
        assert_eq!(attrs.mtime, None);
        assert_eq!(attrs.size, None);
    }

    #[test]
    fn fs_stats_multiply_blocks_by_the_fragment_size() {
        let raw = Statvfs {
            block_size: 4096,
            fragment_size: 1024,
            blocks: 1000,
            blocks_free: 400,
            blocks_avail: 300,
            inodes: 0,
            inodes_free: 0,
            inodes_avail: 0,
            fs_id: 0,
            flags: 0,
            name_max: 255,
        };
        assert_eq!(
            fs_stats_from(&raw),
            FsStats {
                total: 1_024_000,
                free: 409_600,
                available: 307_200,
            }
        );
    }

    #[test]
    fn probe_means_supported_for_a_reply_or_a_status_error_only() {
        use russh_sftp::protocol::Status;
        assert!(!statfs_probe_supported(&Ok(None)));
        let status = SftpError::Status(Status {
            id: 1,
            status_code: StatusCode::PermissionDenied,
            error_message: String::new(),
            language_tag: String::new(),
        });
        assert!(statfs_probe_supported(&Err(status)));
        assert!(!statfs_probe_supported(&Err(SftpError::IO(
            "reset".to_owned()
        ))));
        let unsupported = SftpError::Status(Status {
            id: 1,
            status_code: StatusCode::OpUnsupported,
            error_message: String::new(),
            language_tag: String::new(),
        });
        assert!(!statfs_probe_supported(&Err(unsupported)));
    }

    #[test]
    fn symlink_target_string_precedes_the_link_string_on_the_wire() {
        use russh_sftp::protocol::Symlink;
        let (first, second) = sftp_symlink_args(
            Path::new("the-target"),
            &Location::parse("sftp://jordan@host/dir/the-link"),
        )
        .unwrap();
        // Built exactly as russh-sftp 2.4.0's `RawSftpSession::symlink`
        // does: first parameter -> `linkpath`, second -> `targetpath`.
        let packet = Symlink {
            id: 7,
            linkpath: first,
            targetpath: second,
        };
        let bytes = russh_sftp::ser::to_bytes(&packet).unwrap();
        let find = |needle: &[u8]| bytes.windows(needle.len()).position(|w| w == needle);
        let target_at = find(b"the-target").unwrap();
        let link_at = find(b"/dir/the-link").unwrap();
        assert!(target_at < link_at, "target must be sent first");
    }

    #[test]
    fn sftp_error_words_op_unsupported_as_unsupported() {
        use russh_sftp::protocol::Status;
        let location = Location::parse("sftp://jordan@host/x");
        let err = SftpError::Status(Status {
            id: 1,
            status_code: StatusCode::OpUnsupported,
            error_message: String::new(),
            language_tag: String::new(),
        });
        assert!(matches!(
            sftp_error(&location, err),
            VfsError::Unsupported { .. }
        ));
    }

    #[test]
    fn a_plain_failure_on_a_path_beyond_the_limit_is_worded_as_too_long() {
        use russh_sftp::protocol::Status;
        let failure = || {
            SftpError::Status(Status {
                id: 1,
                status_code: StatusCode::Failure,
                error_message: String::new(),
                language_tag: String::new(),
            })
        };
        let at = |length: usize| Location::parse("sftp://host/").join("n".repeat(length));
        assert_eq!(sftp_error(&at(5000), failure()), VfsError::PathTooLong);
        assert!(matches!(
            sftp_error(&at(100), failure()),
            VfsError::Other { .. }
        ));
    }

    // ── the remote writer reports its first failure (issue #119) ────────

    /// An `AsyncWrite` standing in for a remote file: accepts `ok` writes,
    /// then refuses (like a server answering `SSH_FX_FAILURE` on a full
    /// disk); `fail_flush`/`fail_close` make the fsync or the close refuse.
    #[derive(Default)]
    struct FakeRemote {
        ok: usize,
        written: Vec<u8>,
        fail_flush: bool,
        fail_close: bool,
        flushed: bool,
        closed: bool,
    }

    impl AsyncWrite for FakeRemote {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.ok == 0 {
                return Poll::Ready(Err(std::io::Error::other("Failure: disk full")));
            }
            self.ok -= 1;
            self.written.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            self.flushed = true;
            if self.fail_flush {
                return Poll::Ready(Err(std::io::Error::other("fsync failed")));
            }
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            self.closed = true;
            if self.fail_close {
                return Poll::Ready(Err(std::io::Error::other("close failed")));
            }
            Poll::Ready(Ok(()))
        }
    }

    fn queued(chunks: &[&[u8]]) -> mpsc::Receiver<Vec<u8>> {
        let (mut tx, rx) = mpsc::channel::<Vec<u8>>(chunks.len().max(1));
        for chunk in chunks {
            tx.try_send(chunk.to_vec()).expect("room in the channel");
        }
        rx
    }

    #[tokio::test]
    async fn remote_writer_returns_the_first_write_error() {
        let mut rx = queued(&[b"one", b"two", b"three"]);
        let mut remote = FakeRemote {
            ok: 1,
            ..FakeRemote::default()
        };
        let err = write_remote(&mut remote, &mut rx, true)
            .await
            .expect_err("a refused chunk must fail the write");
        assert!(err.to_string().contains("disk full"), "{err}");
        assert_eq!(remote.written, b"one");
        // Nothing after the failure: no fsync, no "successful" close.
        assert!(!remote.flushed && !remote.closed);
    }

    #[tokio::test]
    async fn remote_writer_reports_a_failed_flush_and_a_failed_close() {
        let mut flush_fails = FakeRemote {
            ok: 9,
            fail_flush: true,
            ..FakeRemote::default()
        };
        let mut rx = queued(&[b"x"]);
        assert!(write_remote(&mut flush_fails, &mut rx, true).await.is_err());

        let mut close_fails = FakeRemote {
            ok: 9,
            fail_close: true,
            ..FakeRemote::default()
        };
        let mut rx = queued(&[b"x"]);
        assert!(
            write_remote(&mut close_fails, &mut rx, false)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn remote_writer_flushes_only_when_sync_is_asked_for() {
        let mut remote = FakeRemote {
            ok: 9,
            ..FakeRemote::default()
        };
        let mut rx = queued(&[b"a", b"b"]);
        write_remote(&mut remote, &mut rx, false).await.unwrap();
        assert_eq!(remote.written, b"ab");
        assert!(!remote.flushed && remote.closed);

        let mut remote = FakeRemote {
            ok: 9,
            ..FakeRemote::default()
        };
        let mut rx = queued(&[b"a"]);
        write_remote(&mut remote, &mut rx, true).await.unwrap();
        assert!(remote.flushed && remote.closed);
    }

    #[tokio::test]
    async fn sftp_sink_close_reports_a_failed_remote_write() {
        // The sink as `SftpBackend::write_with` builds it, around a fake
        // remote file that refuses the second chunk.
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAPACITY);
        let join = tokio::spawn(async move {
            let remote = FakeRemote {
                ok: 1,
                ..FakeRemote::default()
            };
            write_remote(remote, &mut rx, true).await
        });
        let mut sink = SftpWriterSink {
            tx,
            join: Some(join),
            location: Location::parse("sftp://me@host/srv/f"),
        };
        let _ = sink.send(vec![1]).await;
        let _ = sink.send(vec![2]).await;
        let err = sink.close().await.expect_err("close must report it");
        assert!(err.to_string().contains("disk full"), "{err}");
    }

    #[test]
    fn open_attrs_ask_for_owner_only_permissions_only_when_told() {
        let private = open_attrs(WriteOptions {
            owner_only: true,
            ..WriteOptions::default()
        });
        assert_eq!(private.permissions, Some(0o600));
        assert_eq!(open_attrs(WriteOptions::default()).permissions, None);
    }

    #[test]
    fn open_flags_create_exclusively_or_truncate() {
        let new = open_flags(WriteOptions {
            create_new: true,
            sync: false,
            owner_only: false,
        });
        assert!(new.contains(OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE));
        assert!(!new.contains(OpenFlags::TRUNCATE));
        let plain = open_flags(WriteOptions::default());
        assert!(plain.contains(OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE));
        assert!(!plain.contains(OpenFlags::EXCLUDE));
    }

    // ── rename_noreplace, against an in-process SFTP server ─────────────

    /// A server that answers lstat and rename on a set of names. `replaces`
    /// picks a server whose rename replaces an existing target.
    struct RenameServer {
        names: Arc<Mutex<std::collections::BTreeMap<String, &'static str>>>,
        replaces: bool,
        /// Every rename is refused with this status.
        refuses_with: Option<StatusCode>,
        /// A name that appears right after the first lstat.
        plant: Option<(&'static str, &'static str)>,
    }

    impl russh_sftp::server::Handler for RenameServer {
        type Error = StatusCode;

        fn unimplemented(&self) -> StatusCode {
            StatusCode::OpUnsupported
        }

        async fn lstat(
            &mut self,
            id: u32,
            path: String,
        ) -> Result<russh_sftp::protocol::Attrs, StatusCode> {
            let mut names = lock_mutex(&self.names);
            let found = names.contains_key(&path);
            if let Some((name, contents)) = self.plant.take() {
                names.insert(name.to_owned(), contents);
            }
            if path == "/denied" {
                return Err(StatusCode::PermissionDenied);
            }
            found
                .then(|| russh_sftp::protocol::Attrs {
                    id,
                    attrs: FileAttributes::empty(),
                })
                .ok_or(StatusCode::NoSuchFile)
        }

        async fn rename(
            &mut self,
            id: u32,
            oldpath: String,
            newpath: String,
        ) -> Result<russh_sftp::protocol::Status, StatusCode> {
            if let Some(status) = self.refuses_with {
                return Err(status);
            }
            let mut names = lock_mutex(&self.names);
            if names.contains_key(&newpath) && !self.replaces {
                return Err(StatusCode::Failure);
            }
            let contents = names.remove(&oldpath).ok_or(StatusCode::NoSuchFile)?;
            names.insert(newpath, contents);
            Ok(russh_sftp::protocol::Status {
                id,
                status_code: StatusCode::Ok,
                error_message: String::new(),
                language_tag: String::new(),
            })
        }
    }

    /// Renames `/a` to `to` on a server holding `/a` and `/b`. Returns the
    /// result and what the server holds afterwards.
    async fn rename_on_server(
        to: &str,
        replaces: bool,
        plant: Option<(&'static str, &'static str)>,
    ) -> (Result<(), VfsError>, Vec<(String, &'static str)>) {
        let names = Arc::new(Mutex::new(
            [("/a".to_owned(), "was a"), ("/b".to_owned(), "was b")]
                .into_iter()
                .collect(),
        ));
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let server = RenameServer {
            names: names.clone(),
            replaces,
            refuses_with: None,
            plant,
        };
        russh_sftp::server::run(theirs, server).await;
        let sftp = SftpSession::new(ours).await.unwrap();
        let at = |path: &str| Location {
            scheme: SCHEME.to_owned(),
            authority: Some("host".to_owned()),
            path: PathBuf::from(path),
        };
        let result = rename_remote_noreplace(&sftp, &at("/a"), &at(to)).await;
        let held = lock_mutex(&names).clone().into_iter().collect();
        (result, held)
    }

    fn held(names: &[(&str, &'static str)]) -> Vec<(String, &'static str)> {
        names.iter().map(|(n, c)| ((*n).to_owned(), *c)).collect()
    }

    #[tokio::test]
    async fn rename_noreplace_protects_a_taken_name_even_on_a_replacing_server() {
        for replaces in [false, true] {
            let (result, now) = rename_on_server("/b", replaces, None).await;
            assert!(matches!(result, Err(VfsError::AlreadyExists { .. })));
            assert_eq!(now, held(&[("/a", "was a"), ("/b", "was b")]));

            let (result, now) = rename_on_server("/c", replaces, None).await;
            assert_eq!(result, Ok(()));
            assert_eq!(now, held(&[("/b", "was b"), ("/c", "was a")]));

            // "Couldn't look" is not "free".
            let (result, now) = rename_on_server("/denied", replaces, None).await;
            assert!(matches!(result, Err(VfsError::PermissionDenied { .. })));
            assert_eq!(now, held(&[("/a", "was a"), ("/b", "was b")]));
        }
    }

    #[tokio::test]
    async fn a_refusal_by_the_server_is_worded_as_a_taken_name() {
        // `/c` appears between the look and the rename; a server that
        // follows the protocol refuses with a bare "Failure".
        let (result, now) = rename_on_server("/c", false, Some(("/c", "new"))).await;
        assert!(matches!(result, Err(VfsError::AlreadyExists { .. })));
        assert_eq!(
            now,
            held(&[("/a", "was a"), ("/b", "was b"), ("/c", "new")])
        );
    }

    #[tokio::test]
    async fn a_plain_rename_reports_a_taken_name_only_for_a_real_refusal() {
        for (to, refuses_with, taken) in [
            ("/b", None, true),
            ("/b", Some(StatusCode::PermissionDenied), false),
            ("/c", Some(StatusCode::Failure), false),
        ] {
            let names = [("/a".to_owned(), "was a"), ("/b".to_owned(), "was b")];
            let (ours, theirs) = tokio::io::duplex(64 * 1024);
            let server = RenameServer {
                names: Arc::new(Mutex::new(names.into_iter().collect())),
                replaces: false,
                refuses_with,
                plant: None,
            };
            russh_sftp::server::run(theirs, server).await;
            let sftp = SftpSession::new(ours).await.unwrap();
            let at = |path: &str| Location {
                scheme: SCHEME.to_owned(),
                authority: Some("host".to_owned()),
                path: PathBuf::from(path),
            };
            let result = rename_remote(&sftp, &at("/a"), &at(to)).await;
            let says_taken = matches!(result, Err(VfsError::AlreadyExists { .. }));
            assert_eq!(says_taken, taken, "{to} {refuses_with:?}: {result:?}");
            assert!(result.is_err());
        }
    }

    // ── exclusive create, against an in-process SFTP server ─────────────

    #[derive(Debug, Clone, PartialEq)]
    enum Node {
        File(&'static str),
        Folder,
        Link(&'static str),
    }

    type Nodes = std::collections::BTreeMap<String, Node>;

    /// A server that creates files and folders the way OpenSSH's does: a
    /// taken name gets the catch-all "Failure", and an open without
    /// `EXCLUDE` empties the file or follows the link.
    struct CreateServer {
        nodes: Arc<Mutex<Nodes>>,
        /// Every create is refused with this status.
        refuses_with: Option<StatusCode>,
        /// Closing a file that was opened for writing fails.
        refuses_close: bool,
    }

    fn ok_status(id: u32) -> russh_sftp::protocol::Status {
        russh_sftp::protocol::Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        }
    }

    impl russh_sftp::server::Handler for CreateServer {
        type Error = StatusCode;

        fn unimplemented(&self) -> StatusCode {
            StatusCode::OpUnsupported
        }

        async fn open(
            &mut self,
            id: u32,
            filename: String,
            pflags: OpenFlags,
            _attrs: FileAttributes,
        ) -> Result<russh_sftp::protocol::Handle, StatusCode> {
            if let Some(status) = self.refuses_with {
                return Err(status);
            }
            let mut nodes = lock_mutex(&self.nodes);
            if !pflags.contains(OpenFlags::CREATE) {
                // Opened for reading.
                return Ok(russh_sftp::protocol::Handle {
                    id,
                    handle: "read".to_owned(),
                });
            }
            let mut written = filename.clone();
            match nodes.get(&filename) {
                Some(_) if pflags.contains(OpenFlags::EXCLUDE) => return Err(StatusCode::Failure),
                Some(Node::Folder) => return Err(StatusCode::Failure),
                Some(Node::Link(target)) => written = (*target).to_owned(),
                _ => {}
            }
            nodes.insert(written, Node::File(""));
            Ok(russh_sftp::protocol::Handle {
                id,
                handle: filename,
            })
        }

        async fn close(
            &mut self,
            id: u32,
            handle: String,
        ) -> Result<russh_sftp::protocol::Status, StatusCode> {
            if self.refuses_close && handle != "read" {
                return Err(StatusCode::Failure);
            }
            Ok(ok_status(id))
        }

        /// Every file here is empty.
        async fn read(
            &mut self,
            _id: u32,
            _handle: String,
            _offset: u64,
            _len: u32,
        ) -> Result<russh_sftp::protocol::Data, StatusCode> {
            Err(StatusCode::Eof)
        }

        async fn remove(
            &mut self,
            id: u32,
            filename: String,
        ) -> Result<russh_sftp::protocol::Status, StatusCode> {
            lock_mutex(&self.nodes).remove(&filename);
            Ok(ok_status(id))
        }

        async fn mkdir(
            &mut self,
            id: u32,
            path: String,
            _attrs: FileAttributes,
        ) -> Result<russh_sftp::protocol::Status, StatusCode> {
            if let Some(status) = self.refuses_with {
                return Err(status);
            }
            let mut nodes = lock_mutex(&self.nodes);
            if nodes.contains_key(&path) {
                return Err(StatusCode::Failure);
            }
            nodes.insert(path, Node::Folder);
            Ok(ok_status(id))
        }

        async fn lstat(
            &mut self,
            id: u32,
            path: String,
        ) -> Result<russh_sftp::protocol::Attrs, StatusCode> {
            lock_mutex(&self.nodes)
                .contains_key(&path)
                .then(|| russh_sftp::protocol::Attrs {
                    id,
                    // A regular file, as far as a create looks.
                    attrs: FileAttributes {
                        size: Some(0),
                        permissions: Some(0o100_644),
                        mtime: Some(7),
                        ..FileAttributes::empty()
                    },
                })
                .ok_or(StatusCode::NoSuchFile)
        }
    }

    /// Offers `names` in `/d` to New File or New Folder on a server holding
    /// one of everything. Returns the outcome and what the server holds
    /// before and after.
    async fn create_on_server(
        names: &[&str],
        kind: NewKind,
        refuses_with: Option<StatusCode>,
        refuses_close: bool,
    ) -> ((OsString, Result<(), VfsError>), Nodes, Nodes) {
        let before: Nodes = [
            ("/d/file", Node::File("precious")),
            ("/d/folder", Node::Folder),
            ("/d/target", Node::File("behind the link")),
            ("/d/link", Node::Link("/d/target")),
            ("/d/dangling", Node::Link("/d/nowhere")),
        ]
        .into_iter()
        .map(|(path, node)| (path.to_owned(), node))
        .collect();
        let nodes = Arc::new(Mutex::new(before.clone()));
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let server = CreateServer {
            nodes: nodes.clone(),
            refuses_with,
            refuses_close,
        };
        russh_sftp::server::run(theirs, server).await;
        let backend = SftpBackend {
            _session: Arc::new(()),
            sftp: Arc::new(SftpSession::new(ours).await.unwrap()),
            statfs: false,
        };
        let dir = Location {
            scheme: SCHEME.to_owned(),
            authority: Some("host".to_owned()),
            path: PathBuf::from("/d"),
        };
        let names = names.iter().map(OsString::from).collect();
        let outcome = create_first_free(&backend, &dir, names, kind).await;
        let after = lock_mutex(&nodes).clone();
        (outcome, before, after)
    }

    #[tokio::test]
    async fn a_new_item_never_touches_whatever_holds_a_name_on_the_server() {
        for (kind, made) in [
            (NewKind::File, Node::File("")),
            (NewKind::Folder, Node::Folder),
        ] {
            let offered = ["file", "folder", "link", "dangling", "free", "unused"];
            let (outcome, before, after) = create_on_server(&offered, kind, None, false).await;
            assert_eq!(outcome, ("free".into(), Ok(())));
            let mut expected = before;
            expected.insert("/d/free".to_owned(), made);
            assert_eq!(after, expected);
        }
    }

    #[tokio::test]
    async fn a_create_refused_for_another_reason_is_not_called_a_taken_name() {
        for kind in [NewKind::File, NewKind::Folder] {
            // The catch-all on a free name, and a clear reason on a taken one.
            for (name, status) in [
                ("free", StatusCode::Failure),
                ("file", StatusCode::PermissionDenied),
            ] {
                let ((_, result), before, after) =
                    create_on_server(&[name], kind, Some(status), false).await;
                match status {
                    StatusCode::Failure => assert!(matches!(result, Err(VfsError::Other { .. }))),
                    _ => assert!(matches!(result, Err(VfsError::PermissionDenied { .. }))),
                }
                assert_eq!(after, before);
            }
        }
    }

    #[tokio::test]
    async fn a_file_the_server_fails_to_close_is_removed() {
        let ((_, result), before, after) =
            create_on_server(&["free"], NewKind::File, None, true).await;
        assert!(matches!(result, Err(VfsError::Other { .. })), "{result:?}");
        assert_eq!(after, before);
    }

    // ── is_inside, against an in-process SFTP server ────────────────────

    /// A server that only resolves paths. `/in` is a symlink to
    /// `/a/foo/sub`, and `/a/foo/out` one to `/a/foobar`.
    struct RealpathServer;

    impl russh_sftp::server::Handler for RealpathServer {
        type Error = StatusCode;

        fn unimplemented(&self) -> StatusCode {
            StatusCode::OpUnsupported
        }

        async fn realpath(
            &mut self,
            id: u32,
            path: String,
        ) -> Result<russh_sftp::protocol::Name, StatusCode> {
            let real = match path.as_str() {
                "/denied" => return Err(StatusCode::PermissionDenied),
                "/missing" => return Err(StatusCode::NoSuchFile),
                "/a/foo/out" => "/a/foobar".to_owned(),
                other => match other.strip_prefix("/in") {
                    Some(rest) => format!("/a/foo/sub{rest}"),
                    None => other.to_owned(),
                },
            };
            Ok(russh_sftp::protocol::Name {
                id,
                files: vec![russh_sftp::protocol::File::dummy(real)],
            })
        }
    }

    #[tokio::test]
    async fn is_inside_compares_the_servers_canonical_paths() {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        russh_sftp::server::run(theirs, RealpathServer).await;
        let sftp = SftpSession::new(ours).await.unwrap();
        let at = |path: &str| Location {
            scheme: SCHEME.to_owned(),
            authority: Some("host".to_owned()),
            path: PathBuf::from(path),
        };
        for (location, expected) in [
            ("/a/foo", true),
            ("/a/foo/sub", true),
            ("/a/foo/sub/deep", true),
            ("/in", true),
            ("/in/deep", true),
            ("/a/foobar", false),
            ("/a/foo/out", false),
            ("/a", false),
            ("/missing", false),
        ] {
            let answer = is_inside_remote(&sftp, &at(location), &at("/a/foo")).await;
            assert_eq!(answer, Ok(expected), "{location}");
        }
        // "Couldn't look" is not "outside".
        let answer = is_inside_remote(&sftp, &at("/denied"), &at("/a/foo")).await;
        assert!(matches!(answer, Err(VfsError::PermissionDenied { .. })));

        let backend = SftpBackend {
            _session: Arc::new(()),
            sftp: Arc::new(sftp),
            statfs: false,
        };
        let real = backend.real_path(&at("/in/deep")).await;
        assert_eq!(real, Ok(at("/a/foo/sub/deep")));
        let missing = backend.real_path(&at("/missing")).await;
        assert!(matches!(missing, Err(VfsError::NotFound { .. })));
    }

    // ── links, against an in-process SFTP server ────────────────────────

    /// `/l` links to the folder `/a`, `/broken` to nothing. Every link that
    /// is made is refused, as OpenSSH refuses a taken name.
    struct LinkServer;

    impl russh_sftp::server::Handler for LinkServer {
        type Error = StatusCode;

        fn unimplemented(&self) -> StatusCode {
            StatusCode::OpUnsupported
        }

        async fn readlink(
            &mut self,
            id: u32,
            path: String,
        ) -> Result<russh_sftp::protocol::Name, StatusCode> {
            let target = match path.as_str() {
                "/l" => "../a",
                "/broken" => "gone",
                "/denied" => "secret",
                "/lossy" => "a-\u{fffd}",
                _ => return Err(StatusCode::NoSuchFile),
            };
            Ok(russh_sftp::protocol::Name {
                id,
                files: vec![russh_sftp::protocol::File::dummy(target)],
            })
        }

        async fn stat(
            &mut self,
            id: u32,
            path: String,
        ) -> Result<russh_sftp::protocol::Attrs, StatusCode> {
            if path == "/denied" {
                return Err(StatusCode::PermissionDenied);
            }
            if path != "/l" {
                return Err(StatusCode::NoSuchFile);
            }
            let mut attrs = FileAttributes::empty();
            attrs.set_dir(true);
            Ok(russh_sftp::protocol::Attrs { id, attrs })
        }

        async fn lstat(
            &mut self,
            id: u32,
            _path: String,
        ) -> Result<russh_sftp::protocol::Attrs, StatusCode> {
            Ok(russh_sftp::protocol::Attrs {
                id,
                attrs: FileAttributes::empty(),
            })
        }

        async fn symlink(
            &mut self,
            _id: u32,
            _linkpath: String,
            _targetpath: String,
        ) -> Result<russh_sftp::protocol::Status, StatusCode> {
            Err(StatusCode::Failure)
        }
    }

    #[tokio::test]
    async fn links_are_read_and_a_taken_name_or_bad_target_is_worded() {
        use std::os::unix::ffi::OsStrExt;
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        russh_sftp::server::run(theirs, LinkServer).await;
        let backend = SftpBackend {
            _session: Arc::new(()),
            sftp: Arc::new(SftpSession::new(ours).await.unwrap()),
            statfs: false,
        };
        let at = |path: &str| Location {
            scheme: SCHEME.to_owned(),
            authority: Some("host".to_owned()),
            path: PathBuf::from(path),
        };
        for (link, target, leads_to) in [
            ("/l", "../a", Some(EntryKind::Directory)),
            ("/broken", "gone", None),
        ] {
            let expected = LinkTarget {
                path: PathBuf::from(target),
                leads_to,
            };
            assert_eq!(backend.read_link(&at(link)).await, Ok(expected));
        }
        let denied = backend.read_link(&at("/denied")).await;
        assert!(matches!(denied, Err(VfsError::PermissionDenied { .. })));
        let lossy = backend.read_link(&at("/lossy")).await.unwrap_err();
        assert_eq!(lossy.to_string(), tr!("sftp-name-not-exact"));
        let taken = backend.symlink(Path::new("a"), &at("/l")).await;
        assert!(matches!(taken, Err(VfsError::AlreadyExists { .. })));
        let bytes = Path::new(std::ffi::OsStr::from_bytes(b"a-\xff"));
        let refused = backend.symlink(bytes, &at("/new")).await.unwrap_err();
        assert_eq!(refused.to_string(), tr!("sftp-name-not-exact"));
    }

    // ── permissions, against OpenSSH's own `sftp-server` ────────────────

    const SFTP_SERVER: &str = "/usr/lib/ssh/sftp-server";

    /// A backend that talks to a `sftp-server` on this machine, over a socket
    /// pair in place of SSH. `None` where there is none.
    async fn local_server(args: &[&str]) -> Option<(SftpBackend, std::process::Child)> {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        if !Path::new(SFTP_SERVER).exists() {
            eprintln!("skipped: no {SFTP_SERVER}");
            return None;
        }
        let (ours, theirs) = UnixStream::pair().unwrap();
        let server = std::process::Command::new(SFTP_SERVER)
            .args(args)
            .stdin(OwnedFd::from(theirs.try_clone().unwrap()))
            .stdout(OwnedFd::from(theirs))
            .spawn()
            .unwrap();
        ours.set_nonblocking(true).unwrap();
        let ours = tokio::net::UnixStream::from_std(ours).unwrap();
        let backend = SftpBackend {
            _session: Arc::new(()),
            sftp: Arc::new(SftpSession::new(ours).await.unwrap()),
            statfs: false,
        };
        Some((backend, server))
    }

    #[tokio::test]
    async fn copies_to_and_from_a_server_keep_the_permissions() {
        use crate::core::fs::ops::{OpEvent, OpIdSource, OpKind, OpRequest, run_with};
        use futures::StreamExt;
        use std::os::unix::fs::PermissionsExt;
        let Some((server, mut child)) = local_server(&[]).await else {
            return;
        };
        let root = crate::test_dir::TestDir::new("sftp-modes");
        let at = |path: &str| root.join(path);
        let chmod = |path: &str, mode| {
            std::fs::set_permissions(at(path), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let mode = |path: &str| std::fs::metadata(at(path)).unwrap().permissions().mode() & 0o7777;
        for folder in ["here/tree", "there", "back"] {
            std::fs::create_dir_all(at(folder)).unwrap();
        }
        std::fs::write(at("here/tree/private"), "p").unwrap();
        std::fs::write(at("here/tree/script"), "s").unwrap();
        chmod("here/tree", 0o700);
        chmod("here/tree/private", 0o600);
        chmod("here/tree/script", 0o750);
        let remote = |path: &str| Location {
            scheme: SCHEME.to_owned(),
            authority: Some("host".to_owned()),
            path: at(path),
        };
        let steps = [
            (Location::local(at("here/tree")), remote("there")),
            (remote("there/tree"), Location::local(at("back"))),
        ];
        for (source, dest) in steps {
            let request = OpRequest::new(
                OpIdSource::default().alloc(),
                OpKind::Move,
                vec![source],
                dest,
            );
            let server = server.clone();
            let resolve = move |location: &Location| -> Option<Box<dyn Backend>> {
                match location.is_local() {
                    true => Some(Box::new(crate::modules::local::LocalBackend::new())),
                    false => Some(Box::new(server.clone())),
                }
            };
            let mut events = run_with(&request, resolve);
            while let Some(event) = events.next().await {
                if let OpEvent::Finished { errors, .. } = event {
                    assert!(errors.is_empty(), "{errors:?}");
                }
            }
        }
        assert_eq!(mode("back/tree"), 0o700);
        assert_eq!(mode("back/tree/private"), 0o600);
        assert_eq!(mode("back/tree/script"), 0o750);
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Moves or copies `source` into `dest` between this disk and `server`,
    /// and returns what went wrong.
    async fn run_between(
        server: &SftpBackend,
        source: Location,
        dest: Location,
    ) -> Vec<(Location, VfsError)> {
        use crate::core::fs::ops::{OpEvent, OpIdSource, OpKind, OpRequest, run_with};
        use futures::StreamExt;
        let request = OpRequest::new(
            OpIdSource::default().alloc(),
            OpKind::Move,
            vec![source],
            dest,
        );
        let server = server.clone();
        let resolve = move |location: &Location| -> Option<Box<dyn Backend>> {
            match location.is_local() {
                true => Some(Box::new(crate::modules::local::LocalBackend::new())),
                false => Some(Box::new(server.clone())),
            }
        };
        let mut events = run_with(&request, resolve);
        while let Some(event) = events.next().await {
            if let OpEvent::Finished { errors, .. } = event {
                return errors;
            }
        }
        panic!("the op never finished");
    }

    /// A folder `here/tree` (700) holding a private file, and `there` to move
    /// it to, with the mode `there`.
    fn private_tree(there: u32) -> crate::test_dir::TestDir {
        use std::os::unix::fs::PermissionsExt;
        let root = crate::test_dir::TestDir::new("sftp-private");
        std::fs::create_dir_all(root.join("here/tree")).unwrap();
        std::fs::create_dir(root.join("there")).unwrap();
        std::fs::write(root.join("here/tree/private"), "p").unwrap();
        for (path, mode) in [
            ("here/tree", 0o700),
            ("here/tree/private", 0o600),
            ("there", there),
        ] {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(root.join(path), mode).unwrap();
        }
        root
    }

    fn on_server(path: std::path::PathBuf) -> Location {
        Location {
            scheme: SCHEME.to_owned(),
            authority: Some("host".to_owned()),
            path,
        }
    }

    #[tokio::test]
    async fn a_folder_made_in_a_shared_folder_on_a_server_keeps_its_group_bit() {
        use std::os::unix::fs::PermissionsExt;
        let Some((server, mut child)) = local_server(&[]).await else {
            return;
        };
        let root = private_tree(0o2775);
        let errors = run_between(
            &server,
            Location::local(root.join("here/tree")),
            on_server(root.join("there")),
        )
        .await;
        assert!(errors.is_empty(), "{errors:?}");
        let made = std::fs::metadata(root.join("there/tree")).unwrap();
        assert_eq!(made.permissions().mode() & 0o7777, 0o2700);
        let _ = child.kill();
        let _ = child.wait();
    }

    #[tokio::test]
    async fn a_move_to_a_server_that_sets_no_modes_keeps_a_private_folder() {
        let refused = ["-P", "setstat,fsetstat"];
        let Some((server, mut child)) = local_server(&refused).await else {
            return;
        };
        let root = private_tree(0o755);
        let errors = run_between(
            &server,
            Location::local(root.join("here/tree")),
            on_server(root.join("there")),
        )
        .await;
        assert!(root.join("here/tree/private").exists(), "{errors:?}");
        let said = errors
            .iter()
            .map(|(_, err)| err.to_string())
            .collect::<String>();
        assert!(said.contains("original was kept"), "{said}");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[tokio::test]
    async fn moves_to_and_from_a_server_keep_the_times_to_the_second() {
        let Some((server, mut child)) = local_server(&[]).await else {
            return;
        };
        let root = private_tree(0o755);
        std::fs::create_dir(root.join("back")).unwrap();
        // The folder last: filling it changes its time.
        for path in ["here/tree/private", "here/tree"] {
            date(&root.join(path), then());
        }
        let steps = [
            (
                Location::local(root.join("here/tree")),
                on_server(root.join("there")),
            ),
            (
                on_server(root.join("there/tree")),
                Location::local(root.join("back")),
            ),
        ];
        let whole = std::time::UNIX_EPOCH + std::time::Duration::from_secs(981_000_000);
        for (source, dest) in steps {
            let errors = run_between(&server, source, dest).await;
            assert!(errors.is_empty(), "{errors:?}");
        }
        for path in ["back/tree", "back/tree/private"] {
            let made = std::fs::metadata(root.join(path)).unwrap();
            assert_eq!(made.modified().unwrap(), whole, "{path}");
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Moves `source` into `dest`, answering "Replace" to every question, on a
    /// server known by any authority.
    async fn move_replacing(
        server: &SftpBackend,
        source: Location,
        dest: Location,
    ) -> Vec<(Location, VfsError)> {
        use crate::core::fs::ops::{
            ConflictChoice, ConflictDecision, OpEvent, OpIdSource, OpKind, OpRequest, run_with,
        };
        use futures::StreamExt;
        let request = OpRequest::new(
            OpIdSource::default().alloc(),
            OpKind::Move,
            vec![source],
            dest,
        );
        let server = server.clone();
        let resolve = move |location: &Location| -> Option<Box<dyn Backend>> {
            match location.is_local() {
                true => Some(Box::new(crate::modules::local::LocalBackend::new())),
                false => Some(Box::new(server.clone())),
            }
        };
        let mut events = run_with(&request, resolve);
        while let Some(event) = events.next().await {
            match event {
                OpEvent::Conflict { mut reply, .. } => {
                    let decision = ConflictDecision {
                        choice: ConflictChoice::Overwrite,
                        apply_to_all: true,
                    };
                    reply.try_send(decision).unwrap();
                }
                OpEvent::Finished { errors, .. } => return errors,
                _ => {}
            }
        }
        panic!("the op never finished");
    }

    /// One folder reached as two places the engine can't know to be one. A
    /// Move from one into the other that replaces must not remove what it
    /// just wrote.
    #[tokio::test]
    async fn a_move_onto_the_same_file_by_another_name_keeps_it() {
        let Some((server, mut child)) = local_server(&[]).await else {
            return;
        };
        let other = |path: std::path::PathBuf| Location {
            authority: Some("other".to_owned()),
            ..on_server(path)
        };
        // Files long unchanged, and just written.
        for old in [true, false] {
            for item in ["private", ""] {
                for shape in ["two names", "local path", "local source"] {
                    let root = private_tree(0o755);
                    let kept = root.join("here/tree/private");
                    if old {
                        date(&kept, then());
                    }
                    let (item_at, into) = match item {
                        "" => (root.join("here/tree"), root.join("here")),
                        name => (root.join("here/tree").join(name), root.join("here/tree")),
                    };
                    let (source, dest) = match shape {
                        "two names" => (on_server(item_at), other(into)),
                        "local path" => (on_server(item_at), Location::local(into)),
                        _ => (Location::local(item_at), on_server(into)),
                    };

                    let errors = move_replacing(&server, source, dest).await;

                    let case = format!("old: {old}, item: {item:?}, {shape}");
                    let contents = std::fs::read_to_string(&kept).ok();
                    assert_eq!(contents.as_deref(), Some("p"), "{case}: {errors:?}");
                    assert!(!errors.is_empty(), "{case}");
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    #[tokio::test]
    async fn a_server_that_sets_no_times_fails_no_copy() {
        let refused = ["-P", "setstat,fsetstat"];
        let Some((server, mut child)) = local_server(&refused).await else {
            return;
        };
        let root = private_tree(0o755);
        let file = root.join("here/tree/private");
        // Nothing for others to open, so that the refused mode says nothing.
        let dest = on_server(root.join("there/private"));
        date(&file, then());
        let errors = run_between(
            &server,
            Location::local(&file),
            on_server(root.join("there")),
        )
        .await;
        assert!(server.metadata(&dest).await.is_ok(), "{errors:?}");
        assert!(
            errors
                .iter()
                .all(|(_, err)| err.to_string().contains("permissions")),
            "{errors:?}"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[tokio::test]
    async fn a_time_is_never_set_through_a_link_on_a_server() {
        let Some((server, mut child)) = local_server(&[]).await else {
            return;
        };
        let root = private_tree(0o755);
        let file = root.join("here/tree/private");
        date(&file, then());
        std::os::unix::fs::symlink(&file, root.join("link")).unwrap();
        let link = on_server(root.join("link"));

        let set = server
            .set_times(&link, None, Some(std::time::UNIX_EPOCH))
            .await;

        assert!(set.is_err());
        let kept = std::fs::metadata(&file).unwrap().modified().unwrap();
        assert_eq!(kept, then());
        let _ = child.kill();
        let _ = child.wait();
    }

    /// A moment long ago, with a part of a second.
    fn then() -> std::time::SystemTime {
        std::time::UNIX_EPOCH + std::time::Duration::new(981_000_000, 123_456_789)
    }

    fn date(path: &Path, time: std::time::SystemTime) {
        let item = std::fs::File::open(path).unwrap();
        item.set_modified(time).unwrap();
    }

    #[test]
    fn a_time_goes_to_a_server_with_an_access_time() {
        let now = UNIX_EPOCH + Duration::from_secs(9);
        let at = |secs| Some(UNIX_EPOCH + Duration::from_secs(secs));
        let sent = |accessed, modified| {
            times_attrs(accessed, modified, now).map(|attrs| (attrs.atime, attrs.mtime))
        };
        // Both go or neither does: a missing one would be sent as 1970.
        assert_eq!(sent(None, at(5)), Some((Some(9), Some(5))));
        assert_eq!(sent(at(3), at(5)), Some((Some(3), Some(5))));
        assert_eq!(sent(None, None), None);
        assert_eq!(sent(None, Some(UNIX_EPOCH - Duration::from_secs(1))), None);
        assert_eq!(times_attrs(None, at(5), now).and_then(|a| a.size), None);
    }
}
