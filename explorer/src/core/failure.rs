//! Failures worded for a person: what was being done, to what, and why it
//! didn't work.
//!
//! Everything that can fail on a person's behalf (copy, move, rename,
//! trash, mkdir, open, launch, ...) funnels through one vocabulary here, so
//! the window can show "Couldn't move “a.txt” to “Docs”: permission denied."
//! instead of a silent stderr line. This module is pure: it maps data to
//! sentences and knows nothing about iced. `ui::dialogs::error_notice`
//! draws the result; `App` decides when to show it.
//!
//! # Pieces
//!
//! - [`Operation`] — what the person asked for.
//! - [`Cause`] — what went wrong: a [`VfsError`], or one of the launch
//!   problems that are not filesystem errors (no app, app uninstalled, the
//!   program missing).
//! - [`Failure`] — one thing that failed: operation target, optional
//!   destination, cause.
//! - [`describe`] — one failure as one sentence.
//! - [`summarize`] — several failures from one operation as a headline
//!   ("3 items couldn't be copied") plus one detail line each.
//!
//! # Severity is wording
//!
//! The style guide has no danger colour; the sentence carries the severity.
//! Nothing here (or in the notice that draws it) picks a colour.
//!
//! # Why error text is classified here
//!
//! [`VfsError`] has specific variants for the common cases but folds
//! everything else into `Other { message }`. "No space left on device" and
//! "cross-device link" arrive as `Other`, with the OS error number in the
//! message (`io::Error`'s `Display` ends in `(os error 28)`). [`reason`]
//! recognises those two numbers so they get their own wording. A cleaner
//! fix is dedicated `VfsError` variants produced by `modules::local`; that
//! touches the backend layer and is left to its own task. When it lands,
//! only [`reason`] changes.
//!
//! Filenames stay `OsString` until [`describe`] needs a sentence, and are
//! passed to the catalogue as arguments, never spliced into message text.

use std::ffi::OsString;
use std::io;
use std::path::Path;

use unicode_segmentation::UnicodeSegmentation;

use crate::core::fs::ops::OpKind;
use crate::core::vfs::{Location, VfsError};
use crate::tr;

/// One user-visible incident: a single user action (or one engine
/// operation) and everything that failed inside it. Failures aggregate into
/// one notice only when they share an `Incident`; every other failure gets
/// a notice of its own.
///
/// Ordered: a later-minted incident compares greater. Mint one with
/// [`Incident::mint`] when the action *starts* and carry it (it is `Copy`)
/// through the tasks and result messages the action spawns, so ordering
/// reflects when the person asked, not when a result happened to arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Incident(u64);

impl Incident {
    /// A new incident, newer than every one minted before it.
    ///
    /// Teaching note: the counter is a process-wide `AtomicU64` rather than
    /// a field on `App`, because incidents are minted from several places
    /// (the app, a directory view starting New Folder, the trash browser)
    /// that must all agree on one global order. `fetch_add` is a single
    /// indivisible "read, add one, write back", so two callers can never get
    /// the same number; `Relaxed` is enough because only the number matters,
    /// not ordering against other memory.
    pub fn mint() -> Incident {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Incident(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// What the person asked for. Picks the sentence in [`describe`] and the
/// headline in [`summarize`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Copy,
    Move,
    Rename,
    /// Move to the trash.
    Trash,
    /// Permanent delete.
    Delete,
    /// New Folder or New File; the target is the new item's name and the
    /// destination the folder it was going into.
    Create,
    /// Open with the default app.
    Open,
    /// Open with a specific app; the app's name is the destination.
    OpenWith,
    /// "Open in terminal"; the target is the folder.
    OpenTerminal,
    /// A `[[action]]` from `files.toml`; the target is its command.
    RunAction,
    Undo,
    /// An undo that put some items back, but not all.
    UndoPartly,
    /// Restore from the trash.
    Restore,
    EmptyTrash,
    /// Publishing copied items to the system clipboard.
    Clipboard,
    /// Not a failure: the "this is a read-only copy" caveat shown after a
    /// file without a local path (SFTP, ...) was downloaded and opened.
    /// It rides the failure notice because that band already gives a
    /// message an incident, a dismiss button, Esc and long-name truncation.
    /// Only a newer caveat replaces it. The target is the file's name; the
    /// cause is unused.
    OpenedCopy,
    /// Not a failure either: something on a server was copied or cut, so no
    /// other window or program gets an address to paste. Only a newer one
    /// replaces it. The target is an item's name; the cause is unused.
    PastesHereOnly,
    /// Not a failure either: cut items were not moved because the clipboard
    /// no longer holds the Cut. The target is an item's name.
    CutDropped,
    /// Nor this: the clipboard could not be read, so nothing was moved. The
    /// target is an item's name.
    CutUnchecked,
    /// Nor this: addresses on the clipboard that are not local files were
    /// left out of a paste. They have no name.
    NotPasted,
    /// Not a failure either: undoing New File found contents in the file,
    /// so it went to the trash instead of just disappearing. Its notices
    /// stack like failures, so no file goes unmentioned. The target is
    /// the file's name; the cause is unused.
    UndoKeptInTrash,
    /// Opening a server address. The target is the server (`host[:port]`)
    /// and the destination the user; both are listed on lines of their own,
    /// drawn whole, so a long name can't hide which server it is.
    OpenAddress,
    /// Another program asked for an item to be shown and it can't be. The
    /// target is the item's name, or the address as it came.
    Show,
    /// Not a failure either: the person cancelled an operation that also had
    /// errors, and this says so under them. The target is the destination
    /// folder's name, which the removals don't use; the cause is unused.
    Cancelled(OpKind),
}

/// What went wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// A backend or filesystem error.
    Vfs(VfsError),
    /// Nothing is registered to open this kind of file.
    NoDefaultApp,
    /// The chosen app's launcher entry has disappeared since the menu was
    /// built (uninstalled while the window was open).
    AppUninstalled,
    /// Starting a program failed. Kept as `kind` plus text because
    /// `io::Error` is not `Clone`, and messages must be.
    Launch {
        kind: io::ErrorKind,
        message: String,
    },
}

impl Cause {
    /// A failed `Command::spawn` (or any `io::Error` from launching).
    pub fn launch(err: &io::Error) -> Self {
        Cause::Launch {
            kind: err.kind(),
            message: err.to_string(),
        }
    }
}

/// For the engines that report failure as plain text (undo, the system
/// clipboard): the text is shown as given.
impl From<String> for Cause {
    fn from(message: String) -> Self {
        Cause::Vfs(VfsError::Other { message })
    }
}

impl From<VfsError> for Cause {
    fn from(err: VfsError) -> Self {
        Cause::Vfs(err)
    }
}

/// One thing that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The item acted on: a file name, or for the operations without one,
    /// whatever [`Operation`] documents. Empty when there is none (undo,
    /// empty trash, clipboard).
    pub target: OsString,
    /// Where it was going: the destination folder (copy, move, create),
    /// the new name (rename) or the app's name (open with). `None` picks
    /// the sentence that doesn't mention one.
    pub destination: Option<OsString>,
    /// The folder it is in, when the person isn't looking at it. Only the
    /// sentence for a rename to a known name mentions it.
    pub folder: Option<OsString>,
    pub cause: Cause,
}

impl Failure {
    pub fn new(target: impl Into<OsString>, cause: impl Into<Cause>) -> Self {
        Failure {
            target: target.into(),
            destination: None,
            folder: None,
            cause: cause.into(),
        }
    }

    /// A failure on `location`, named by its last path component (or the
    /// whole location when it has none, e.g. the root of a server).
    pub fn at(location: &Location, cause: impl Into<Cause>) -> Self {
        Failure::new(display_name(location), cause)
    }

    /// Adds the destination ([`Failure::destination`]).
    pub fn to(mut self, destination: impl Into<OsString>) -> Self {
        self.destination = Some(destination.into());
        self
    }

    /// Like [`Failure::to`], naming a destination folder by `location`.
    pub fn into_folder(self, location: &Location) -> Self {
        self.to(display_name(location))
    }

    /// Adds the folder the item is in ([`Failure::folder`]).
    pub fn in_folder(mut self, location: &Location) -> Self {
        self.folder = Some(display_name(location));
        self
    }
}

/// The short name for `location`: its final path component, or the whole
/// location (`sftp://host/`) when there isn't one.
pub fn display_name(location: &Location) -> OsString {
    match location.path.file_name() {
        Some(name) => name.to_owned(),
        None => OsString::from(location.to_string()),
    }
}

/// Why it failed, in the closed set of reasons the catalogue words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    PermissionDenied,
    NotFound,
    AlreadyExists,
    NoSpace,
    CrossDevice,
    ReadOnly,
    /// A remote backend dropped or could not be reached.
    Disconnected,
    NotAFolder,
    IsAFolder,
    NoDefaultApp,
    AppUninstalled,
    /// The program to launch does not exist.
    ProgramMissing,
    /// Anything else: the backend's own words.
    Other(String),
    /// The location can't do this at all (a backend without the matching
    /// capability); carries the refused operation as a noun phrase.
    Unsupported(String),
    /// An error that came with no words at all.
    Unknown,
}

/// Classifies `cause`. Pure; see the module docs for why `Other` text is
/// inspected.
pub fn reason(cause: &Cause) -> Reason {
    match cause {
        Cause::NoDefaultApp => Reason::NoDefaultApp,
        Cause::AppUninstalled => Reason::AppUninstalled,
        Cause::Launch { kind, message } => match kind {
            io::ErrorKind::NotFound => Reason::ProgramMissing,
            io::ErrorKind::PermissionDenied => Reason::PermissionDenied,
            _ => other_reason(message),
        },
        Cause::Vfs(err) => match err {
            VfsError::NotFound { .. } => Reason::NotFound,
            VfsError::PermissionDenied { .. } => Reason::PermissionDenied,
            VfsError::AlreadyExists { .. } => Reason::AlreadyExists,
            VfsError::NotADirectory { .. } => Reason::NotAFolder,
            VfsError::IsADirectory { .. } => Reason::IsAFolder,
            VfsError::Unavailable { .. } => Reason::Disconnected,
            VfsError::Unsupported { operation } => Reason::Unsupported(operation.clone()),
            VfsError::CrossDevice { .. } => Reason::CrossDevice,
            VfsError::TooDeep | VfsError::PathTooLong => Reason::Other(err.to_string()),
            VfsError::Other { message } => classify_other(message),
        },
    }
}

/// `io::Error`'s `Display` for an OS error *ends* in `(os error N)`, and
/// local backend messages are `"{path}: {err}"`. Only the end is trusted: a
/// file named `x (os error 28)` that fails for another reason must not be
/// reported as out of space. Linux errno values with their own wording:
/// ENOSPC (28) and EDQUOT (122) no space; EXDEV (18) cross-device; EROFS
/// (30) read-only.
fn classify_other(message: &str) -> Reason {
    let tail = message.trim_end();
    let ends = |errno: u32| tail.ends_with(&format!("(os error {errno})"));
    if ends(28) || ends(122) {
        Reason::NoSpace
    } else if ends(18) {
        Reason::CrossDevice
    } else if ends(30) {
        Reason::ReadOnly
    } else {
        other_reason(message)
    }
}

/// The backend's own words, or [`Reason::Unknown`] when there are none.
fn other_reason(message: &str) -> Reason {
    if message.trim().is_empty() {
        Reason::Unknown
    } else {
        Reason::Other(message.to_owned())
    }
}

/// The reason as a lower-case phrase that completes a sentence
/// ("... : permission denied.").
fn reason_text(reason: &Reason, cut: &dyn Fn(&str) -> String) -> String {
    match reason {
        Reason::PermissionDenied => tr!("failure-reason-permission-denied"),
        Reason::NotFound => tr!("failure-reason-not-found"),
        Reason::AlreadyExists => tr!("failure-reason-already-exists"),
        Reason::NoSpace => tr!("failure-reason-no-space"),
        Reason::CrossDevice => tr!("failure-reason-cross-device"),
        Reason::ReadOnly => tr!("failure-reason-read-only"),
        Reason::Disconnected => tr!("failure-reason-disconnected"),
        Reason::NotAFolder => tr!("failure-reason-not-a-folder"),
        Reason::IsAFolder => tr!("failure-reason-is-a-folder"),
        Reason::NoDefaultApp => tr!("failure-reason-no-default-app"),
        Reason::AppUninstalled => tr!("failure-reason-app-uninstalled"),
        Reason::ProgramMissing => tr!("failure-reason-program-missing"),
        // The sentence supplies its own full stop.
        Reason::Other(message) => {
            let message = without_folders(message, cut);
            let words = message.trim().trim_end_matches('.').trim_end();
            if words.is_empty() {
                tr!("failure-reason-unknown")
            } else {
                tr!("failure-reason-other", message = words)
            }
        }
        Reason::Unsupported(operation) => {
            tr!("failure-reason-unsupported", operation = operation.as_str())
        }
        Reason::Unknown => tr!("failure-reason-unknown"),
    }
}

/// Why `err` happened, as a phrase to build a longer reason from.
pub fn reason_phrase(err: &VfsError) -> String {
    reason_text(&reason(&Cause::Vfs(err.clone())), &name_in_a_reason)
}

/// How many graphemes at the end of a name [`shorten_name`] looks in for the
/// dot that starts its extension, `.tar.gz` included.
const EXTENSION_REACH: usize = 12;

/// `name` with at most `keep` graphemes (what a reader sees as one character)
/// left of it, cut from the middle. The end keeps half, and never less than
/// the extension.
pub fn shorten_name(name: &str, keep: usize) -> String {
    let graphemes: Vec<&str> = name.graphemes(true).collect();
    let count = graphemes.len();
    if count <= keep {
        return name.to_owned();
    }
    // A dot that begins the name does not start an extension.
    let reach = count.saturating_sub(EXTENSION_REACH).max(1);
    let extension = graphemes
        .iter()
        .skip(reach)
        .position(|g| *g == ".")
        .map_or(0, |at| count - reach - at);
    let tail = (keep / 2).max(extension.min(keep));
    let mut out: String = graphemes.iter().take(keep - tail).copied().collect();
    out.push('\u{2026}');
    out.extend(graphemes.iter().skip(count - tail).copied());
    out
}

/// The most of a name that a reason worded here keeps. Such a reason is
/// passed on as plain text, so its name can't be shortened to fit later.
const NAME_IN_A_REASON: usize = 32;

/// The name of the file at `location` (a path or a `scheme://` address).
fn file_name(location: &str) -> Option<String> {
    Some(
        Path::new(location)
            .file_name()?
            .to_string_lossy()
            .into_owned(),
    )
}

fn quoted(name: &str) -> String {
    tr!("failure-quoted-name", name = name)
}

/// An operating system error reads "<path>: <what is wrong> (os error N)".
/// Only the file is named: the folders say nothing about what went wrong.
/// Any other message is kept as it is.
fn without_folders(message: &str, cut: &dyn Fn(&str) -> String) -> String {
    let is_path = message.starts_with('/') || message.contains("://");
    if is_path
        && message.trim_end().ends_with(')')
        && message.contains("(os error ")
        && let Some((location, words)) = message.rsplit_once(": ")
        && let Some(name) = file_name(location)
    {
        return format!("{}: {words}", quoted(&cut(&name)));
    }
    message.to_owned()
}

/// A file name as a reason shows it: short, in quotes, and with nothing in
/// it that would break the sentence.
pub fn name_in_a_reason(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect();
    shorten_name(&name, NAME_IN_A_REASON)
}

/// Why an undo, or a part of it, failed: worded once for the person and
/// once for the log. Nothing here writes to the log; whoever shows `said`
/// writes `log`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoError {
    /// Short, naming files without the folders above them.
    pub said: String,
    /// The same with full paths.
    pub log: String,
}

impl UndoError {
    /// Adds `path` to the log's wording, unless it is there already.
    pub fn at(mut self, path: impl std::fmt::Display) -> Self {
        let path = path.to_string();
        if !self.log.contains(&path) {
            self.log = format!("{} ({path})", self.log);
        }
        self
    }

    /// This reason, then `next`.
    pub fn then(self, next: UndoError) -> Self {
        UndoError {
            said: tr!("undo-reasons", first = self.said, second = next.said),
            log: format!("{}; {}", self.log, next.log),
        }
    }
}

/// A sentence with nothing to shorten reads the same in the log.
impl From<String> for UndoError {
    fn from(said: String) -> Self {
        UndoError {
            log: said.clone(),
            said,
        }
    }
}

impl From<UndoError> for Cause {
    fn from(why: UndoError) -> Self {
        Cause::from(why.said)
    }
}

/// `err` in words that name only the file, not the folders above it. For the
/// undo engine, which reports plain text: a full path in front of "already
/// exists" left no room for those words. The full error is kept for the log.
pub fn naming_only_the_file(err: VfsError) -> UndoError {
    let log = err.to_string();
    let cut = |name: &str| name_in_a_reason(name);
    let short = |location: String| match file_name(&location) {
        Some(name) => quoted(&cut(&name)),
        None => location,
    };
    let said = match err {
        VfsError::NotFound { location } => VfsError::NotFound {
            location: short(location),
        },
        VfsError::PermissionDenied { location } => VfsError::PermissionDenied {
            location: short(location),
        },
        VfsError::AlreadyExists { location } => VfsError::AlreadyExists {
            location: short(location),
        },
        VfsError::NotADirectory { location } => VfsError::NotADirectory {
            location: short(location),
        },
        VfsError::IsADirectory { location } => VfsError::IsADirectory {
            location: short(location),
        },
        VfsError::Other { message } => VfsError::Other {
            message: without_folders(&message, &cut),
        },
        other => other,
    };
    UndoError {
        said: said.to_string(),
        log,
    }
}

/// [`reason_text`] for a part of the core that words a reason of its own
/// around it. Names in it are cut short.
pub(crate) fn reason_words(err: &VfsError) -> String {
    reason_text(&reason(&Cause::from(err.clone())), &name_in_a_reason)
}

/// One failure as one sentence ending in a full stop.
pub fn describe(operation: Operation, failure: &Failure) -> String {
    describe_with(operation, failure, &str::to_owned)
}

/// [`describe`] with every name it puts into the sentence passed through
/// `cut` first. For a window that has to make room: the names are shortened
/// before the sentence is built, so nothing ever searches the finished
/// sentence for them (a name may hold any character, and any wording).
pub fn describe_with(
    operation: Operation,
    failure: &Failure,
    cut: &dyn Fn(&str) -> String,
) -> String {
    let name = cut(&failure.target.to_string_lossy());
    let name = name.as_str();
    let destination = failure
        .destination
        .as_ref()
        .map(|d| cut(&d.to_string_lossy()));
    let reason = reason_text(&reason(&failure.cause), cut);
    let reason = reason.as_str();

    match (operation, destination.as_deref()) {
        (Operation::Copy, Some(dest)) => {
            tr!(
                "failure-copy-to",
                name = name,
                destination = dest,
                reason = reason
            )
        }
        (Operation::Copy, None) => tr!("failure-copy", name = name, reason = reason),
        (Operation::Move, Some(dest)) => {
            tr!(
                "failure-move-to",
                name = name,
                destination = dest,
                reason = reason
            )
        }
        (Operation::Move, None) => tr!("failure-move", name = name, reason = reason),
        (Operation::Rename, Some(new_name)) if failure.folder.is_some() => {
            let folder = failure.folder.as_deref().unwrap_or_default();
            tr!(
                "failure-rename-in",
                name = name,
                destination = new_name,
                folder = cut(&folder.to_string_lossy()),
                reason = reason
            )
        }
        (Operation::Rename, Some(new_name)) => {
            tr!(
                "failure-rename-to",
                name = name,
                destination = new_name,
                reason = reason
            )
        }
        (Operation::Rename, None) => tr!("failure-rename", name = name, reason = reason),
        (Operation::Trash, _) => tr!("failure-trash", name = name, reason = reason),
        (Operation::Delete, _) => tr!("failure-delete", name = name, reason = reason),
        (Operation::Create, Some(dest)) => {
            tr!(
                "failure-create-in",
                name = name,
                destination = dest,
                reason = reason
            )
        }
        (Operation::Create, None) => tr!("failure-create", name = name, reason = reason),
        (Operation::Open, _) => tr!("failure-open", name = name, reason = reason),
        (Operation::OpenWith, Some(app)) => {
            tr!(
                "failure-open-with",
                name = name,
                destination = app,
                reason = reason
            )
        }
        (Operation::OpenWith, None) => tr!("failure-open", name = name, reason = reason),
        (Operation::OpenTerminal, _) => tr!("failure-open-terminal", name = name, reason = reason),
        (Operation::RunAction, _) => tr!("failure-run-action", name = name, reason = reason),
        (Operation::Undo, _) => tr!("failure-undo", reason = reason),
        (Operation::UndoPartly, _) => tr!("failure-undo-partly", reason = reason),
        (Operation::Restore, _) if name.is_empty() => {
            tr!("failure-restore-unnamed", reason = reason)
        }
        (Operation::Restore, _) => tr!("failure-restore", name = name, reason = reason),
        (Operation::EmptyTrash, _) => tr!("failure-empty-trash", reason = reason),
        (Operation::Clipboard, _) => tr!("failure-clipboard", reason = reason),
        (Operation::OpenedCopy, _) => tr!("notice-opened-copy", name = name),
        (Operation::PastesHereOnly, _) => tr!("notice-pastes-here-only", name = name),
        (Operation::CutDropped, _) => tr!("notice-cut-dropped", name = name),
        (Operation::CutUnchecked, _) => tr!("notice-cut-unchecked", name = name),
        (Operation::NotPasted, _) => tr!("notice-not-pasted"),
        (Operation::UndoKeptInTrash, _) => tr!("notice-undo-kept-in-trash", name = name),
        (Operation::OpenAddress, _) => tr!("failure-address-reason", reason = reason),
        (Operation::Show, _) if name.is_empty() => tr!("failure-show-unnamed", reason = reason),
        (Operation::Show, _) => tr!("failure-show", name = name, reason = reason),
        (Operation::Cancelled(OpKind::Copy), _) => tr!("notice-cancelled-copy", name = name),
        (Operation::Cancelled(OpKind::Move), _) => tr!("notice-cancelled-move", name = name),
        (Operation::Cancelled(OpKind::Delete), _) => tr!("notice-cancelled-delete"),
        (Operation::Cancelled(OpKind::Trash), _) => tr!("notice-cancelled-trash"),
    }
}

/// An address failure's lines: the server first, then the user, then why.
fn address_lines(failure: &Failure) -> Vec<String> {
    let mut lines = Vec::new();
    if !failure.target.is_empty() {
        lines.push(tr!("connect-server-label"));
        lines.push(failure.target.to_string_lossy().into_owned());
    }
    if let Some(user) = &failure.destination {
        lines.push(tr!("connect-user-label"));
        lines.push(user.to_string_lossy().into_owned());
    }
    lines.push(describe(Operation::OpenAddress, failure));
    lines
}

/// How an operation's failures read as a group: the line in the notice's
/// strip, and the lines behind its Details button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub headline: String,
    /// One [`describe`] line per failure, in order. Empty for a single
    /// failure, whose headline already is that sentence — so "has details"
    /// is exactly "more than one thing failed". The exception is
    /// [`Operation::OpenAddress`], which always lists its server here.
    pub details: Vec<String>,
}

/// Groups failures of `operation` for display. `shown` is the stored
/// prefix (the notice keeps only the first few) and `total` how many
/// failed in all; `None` when there is nothing to show.
///
/// One failure: the full sentence, no details. Several: a count headline
/// ("3 items couldn't be copied") from `total`, and a sentence per *shown*
/// failure as detail lines. Only what is shown is formatted.
pub fn summarize(operation: Operation, shown: &[Failure], total: usize) -> Option<Summary> {
    let (first, _) = shown.split_first()?;
    if operation == Operation::OpenAddress {
        // The headline never names a server: it is one cut-off line.
        let headline = if total <= 1 {
            tr!("failure-address")
        } else {
            group_headline(operation, total)
        };
        let details = shown.iter().flat_map(address_lines).collect();
        return Some(Summary { headline, details });
    }
    // Addresses without a name: a line for each would say the same thing.
    if operation == Operation::NotPasted && total > 1 {
        return Some(Summary {
            headline: group_headline(operation, total),
            details: Vec::new(),
        });
    }
    if total <= 1 {
        return Some(Summary {
            headline: describe(operation, first),
            details: Vec::new(),
        });
    }
    Some(Summary {
        headline: group_headline(operation, total),
        details: shown.iter().map(|f| describe(operation, f)).collect(),
    })
}

/// An operation the app stopped because a folder it worked in was lost: its
/// disk unmounted, or the folder deleted, renamed or replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stopped {
    /// The name of the lost folder.
    pub folder: OsString,
    /// A Move whose originals are not in that folder: what it had not moved
    /// is where it was.
    pub originals_stay: bool,
}

/// What a stopped operation's notice says, `cut` shortening the folder's name
/// as in [`describe_with`]. It says nothing about what had already arrived:
/// that may be on a disk that was pulled out, and nobody can look.
pub fn describe_stopped(
    operation: Operation,
    stopped: &Stopped,
    cut: &dyn Fn(&str) -> String,
) -> String {
    let name = cut(&stopped.folder.to_string_lossy());
    let name = name.as_str();
    match operation {
        Operation::Move if stopped.originals_stay => {
            tr!("notice-stopped-move-originals-stay", name = name)
        }
        Operation::Move => tr!("notice-stopped-move", name = name),
        Operation::Trash => tr!("notice-stopped-trash", name = name),
        Operation::Delete => tr!("notice-stopped-delete", name = name),
        // Only the four file operations are stopped.
        _ => tr!("notice-stopped-copy", name = name),
    }
}

/// [`summarize`] for a stopped operation: the headline says why it stopped,
/// and every failure, also a single one, is a detail line.
pub fn summarize_stopped(operation: Operation, stopped: &Stopped, shown: &[Failure]) -> Summary {
    Summary {
        headline: describe_stopped(operation, stopped, &str::to_owned),
        details: shown.iter().map(|f| describe(operation, f)).collect(),
    }
}

/// Whether `err` is one that work on a disk that was just pulled out fails
/// with: nothing at the path any more, an input/output error, no device, or a
/// disk that has turned read-only.
pub fn may_be_lost_disk(err: &VfsError) -> bool {
    match err {
        VfsError::NotFound { .. } | VfsError::Unavailable { .. } => true,
        VfsError::Other { message } => {
            let tail = message.trim_end();
            // EIO, ENXIO, ENODEV, EROFS, ENOTCONN, ESTALE.
            [5, 6, 19, 30, 107, 116]
                .iter()
                .any(|errno| tail.ends_with(&format!("(os error {errno})")))
        }
        _ => false,
    }
}

/// The count headline for `count` (two or more) failures of `operation`.
/// Counts go into the catalogue as integers so each language picks its own
/// plural form.
fn group_headline(operation: Operation, count: usize) -> String {
    match operation {
        Operation::Copy => tr!("failure-summary-copy", count = count),
        Operation::Move => tr!("failure-summary-move", count = count),
        Operation::Rename => tr!("failure-summary-rename", count = count),
        Operation::Trash => tr!("failure-summary-trash", count = count),
        Operation::Delete => tr!("failure-summary-delete", count = count),
        Operation::Create => tr!("failure-summary-create", count = count),
        Operation::Open | Operation::OpenWith => tr!("failure-summary-open", count = count),
        Operation::Restore => tr!("failure-summary-restore", count = count),
        Operation::Show => tr!("failure-summary-show", count = count),
        Operation::OpenTerminal
        | Operation::RunAction
        | Operation::Undo
        | Operation::UndoPartly
        | Operation::EmptyTrash
        | Operation::Clipboard
        // Never seen for `Cancelled`, whose notice holds one line.
        | Operation::Cancelled(_) => tr!("failure-summary-other", count = count),
        Operation::OpenedCopy => tr!("notice-opened-copy-many", count = count),
        Operation::PastesHereOnly => tr!("notice-pastes-here-only-many", count = count),
        Operation::CutDropped => tr!("notice-cut-dropped-many", count = count),
        Operation::CutUnchecked => tr!("notice-cut-unchecked-many", count = count),
        Operation::NotPasted => tr!("notice-not-pasted-many", count = count),
        Operation::UndoKeptInTrash => tr!("notice-undo-kept-in-trash-many", count = count),
        Operation::OpenAddress => tr!("failure-summary-address", count = count),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn permission_denied() -> VfsError {
        VfsError::PermissionDenied {
            location: "/x".to_owned(),
        }
    }

    fn other(message: &str) -> VfsError {
        VfsError::Other {
            message: message.to_owned(),
        }
    }

    // --- names ---

    #[test]
    fn a_shortened_name_keeps_both_ends_and_its_extension() {
        assert_eq!(shorten_name("short.txt", 9), "short.txt");
        assert_eq!(shorten_name("abcdefghij.tar.gz", 10), "abc….tar.gz");
        assert_eq!(shorten_name(".hidden-file-name", 8), ".hid…name");
        // An accent stays on its letter, a flag stays whole.
        for piece in ["e\u{301}", "🇸🇪"] {
            let cut = shorten_name(&piece.repeat(30), 7);
            assert_eq!(cut, format!("{}…{}", piece.repeat(4), piece.repeat(3)));
        }
    }

    #[test]
    fn an_undo_reason_names_only_the_file() {
        let folder = "/home/someone/a folder";
        let taken = VfsError::AlreadyExists {
            location: format!("{folder}/a.txt"),
        };
        assert_eq!(naming_only_the_file(taken).said, "“a.txt” already exists");
        let system = other(&format!(
            "{folder}/a.txt: Directory not empty (os error 39)"
        ));
        assert_eq!(
            naming_only_the_file(system).said,
            "“a.txt”: Directory not empty (os error 39)"
        );
        let long = VfsError::AlreadyExists {
            location: format!("{folder}/{}.txt", "n".repeat(200)),
        };
        let words = naming_only_the_file(long).said;
        assert!(
            words.chars().count() < 80 && words.contains(".txt”"),
            "{words}"
        );
    }

    #[test]
    fn a_rename_in_another_folder_names_that_folder() {
        let failure = Failure::new("a", permission_denied())
            .to("b")
            .in_folder(&Location::local("/home/someone/Docs"));
        assert_eq!(
            describe(Operation::Rename, &failure),
            "Couldn't rename “a” to “b” in “Docs”: permission denied."
        );
        let cut = |name: &str| shorten_name(name, 3);
        assert_eq!(
            describe_with(Operation::Rename, &failure, &cut),
            "Couldn't rename “a” to “b” in “Do…s”: permission denied."
        );
    }

    // --- reason: every VfsError variant, plus the errno text cases ---

    #[test]
    fn every_vfs_error_variant_has_a_reason() {
        let loc = || "/x".to_owned();
        let cases = [
            (VfsError::NotFound { location: loc() }, Reason::NotFound),
            (permission_denied(), Reason::PermissionDenied),
            (
                VfsError::AlreadyExists { location: loc() },
                Reason::AlreadyExists,
            ),
            (
                VfsError::NotADirectory { location: loc() },
                Reason::NotAFolder,
            ),
            (
                VfsError::IsADirectory { location: loc() },
                Reason::IsAFolder,
            ),
            (
                VfsError::Unavailable {
                    message: "gone".to_owned(),
                },
                Reason::Disconnected,
            ),
            (
                VfsError::Unsupported {
                    operation: "creating links".to_owned(),
                },
                Reason::Unsupported("creating links".to_owned()),
            ),
            (
                VfsError::CrossDevice {
                    message: "x".to_owned(),
                },
                Reason::CrossDevice,
            ),
            (
                VfsError::TooDeep,
                Reason::Other("its folders are nested too deeply".to_owned()),
            ),
            (
                VfsError::PathTooLong,
                Reason::Other("a name in it, or a path, is too long".to_owned()),
            ),
            (other("odd"), Reason::Other("odd".to_owned())),
        ];
        for (err, expected) in cases {
            assert_eq!(reason(&Cause::Vfs(err.clone())), expected, "{err:?}");
        }
    }

    #[test]
    fn enospc_and_edquot_are_no_space() {
        for message in [
            "/x: No space left on device (os error 28)",
            "/x: Disk quota exceeded (os error 122)",
        ] {
            assert_eq!(reason(&Cause::Vfs(other(message))), Reason::NoSpace);
        }
    }

    #[test]
    fn a_file_named_like_an_errno_is_not_mistaken_for_one() {
        // The errno text is only trusted at the very end of the message.
        let text = "/x (os error 28): Text file busy (os error 26)";
        assert_eq!(
            reason(&Cause::Vfs(other(text))),
            Reason::Other(text.to_owned())
        );
        let real = Cause::Vfs(other(
            "/x (os error 18): No space left on device (os error 28)",
        ));
        assert_eq!(reason(&real), Reason::NoSpace);
    }

    #[test]
    fn an_empty_message_gets_a_real_sentence() {
        for message in ["", "   ", " . "] {
            let sentence = describe(Operation::Copy, &Failure::new("a", other(message)));
            assert_eq!(sentence, "Couldn't copy “a”: something went wrong.");
        }
    }

    #[test]
    fn a_restore_without_a_name_does_not_render_empty_quotes() {
        let sentence = describe(
            Operation::Restore,
            &Failure::new(OsString::new(), permission_denied()),
        );
        assert_eq!(
            sentence,
            "Couldn't restore an item from the trash: permission denied."
        );
    }

    #[test]
    fn incidents_are_strictly_increasing() {
        let (a, b) = (Incident::mint(), Incident::mint());
        assert!(a < b);
    }

    #[test]
    fn exdev_is_cross_device() {
        let cause = Cause::Vfs(other("/x: Invalid cross-device link (os error 18)"));
        assert_eq!(reason(&cause), Reason::CrossDevice);
    }

    #[test]
    fn erofs_is_read_only() {
        let cause = Cause::Vfs(other("/x: Read-only file system (os error 30)"));
        assert_eq!(reason(&cause), Reason::ReadOnly);
    }

    #[test]
    fn launch_errors_map_by_kind() {
        let missing = Cause::launch(&io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(reason(&missing), Reason::ProgramMissing);
        let denied = Cause::launch(&io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(reason(&denied), Reason::PermissionDenied);
        let odd = Cause::launch(&io::Error::other("boom"));
        assert_eq!(reason(&odd), Reason::Other("boom".to_owned()));
    }

    #[test]
    fn app_causes_have_their_own_reasons() {
        assert_eq!(reason(&Cause::NoDefaultApp), Reason::NoDefaultApp);
        assert_eq!(reason(&Cause::AppUninstalled), Reason::AppUninstalled);
    }

    // --- describe: wording, single target ---

    fn describe_move(cause: impl Into<Cause>) -> String {
        let failure = Failure::new("a.txt", cause).to("Docs");
        describe(Operation::Move, &failure)
    }

    #[test]
    fn the_issue_example_reads_as_written() {
        assert_eq!(
            describe_move(permission_denied()),
            "Couldn't move “a.txt” to “Docs”: permission denied."
        );
    }

    #[test]
    fn each_required_reason_has_specific_wording() {
        let expected = [
            (Cause::Vfs(permission_denied()), "permission denied"),
            (
                Cause::Vfs(VfsError::NotFound {
                    location: "/x".to_owned(),
                }),
                "it no longer exists",
            ),
            (
                Cause::Vfs(other("No space left on device (os error 28)")),
                "there isn't enough space",
            ),
            (
                Cause::Vfs(VfsError::AlreadyExists {
                    location: "/x".to_owned(),
                }),
                "something with that name already exists",
            ),
            (
                Cause::Vfs(other("Invalid cross-device link (os error 18)")),
                "the folders are on different drives",
            ),
            (
                Cause::Vfs(VfsError::Unavailable {
                    message: "x".to_owned(),
                }),
                "the connection was lost",
            ),
        ];
        for (cause, phrase) in expected {
            let sentence = describe_move(cause);
            assert!(sentence.contains(phrase), "{sentence:?} lacks {phrase:?}");
            assert!(sentence.ends_with('.'), "{sentence:?}");
        }
    }

    #[test]
    fn other_text_is_kept_and_not_given_a_double_full_stop() {
        let sentence = describe_move(other("the disk is on fire."));
        assert_eq!(
            sentence,
            "Couldn't move “a.txt” to “Docs”: the disk is on fire."
        );
    }

    #[test]
    fn a_failure_without_a_destination_drops_the_clause() {
        let failure = Failure::new("a.txt", permission_denied());
        assert_eq!(
            describe(Operation::Copy, &failure),
            "Couldn't copy “a.txt”: permission denied."
        );
    }

    #[test]
    fn every_operation_describes_without_leaking_an_id() {
        let ops = [
            Operation::Copy,
            Operation::Move,
            Operation::Rename,
            Operation::Trash,
            Operation::Delete,
            Operation::Create,
            Operation::Open,
            Operation::OpenWith,
            Operation::OpenTerminal,
            Operation::RunAction,
            Operation::Undo,
            Operation::Restore,
            Operation::EmptyTrash,
            Operation::Clipboard,
        ];
        for op in ops {
            for destination in [None, Some("Dest")] {
                let mut failure = Failure::new("thing", permission_denied());
                failure.destination = destination.map(OsString::from);
                let sentence = describe(op, &failure);
                // A missing catalogue id renders as the id itself.
                assert!(!sentence.starts_with("failure-"), "{op:?}: {sentence}");
                assert!(sentence.ends_with('.'), "{op:?}: {sentence}");
            }
        }
    }

    #[test]
    fn open_failures_explain_the_missing_app() {
        let none = Failure::new("a.xyz", Cause::NoDefaultApp);
        assert_eq!(
            describe(Operation::Open, &none),
            "Couldn't open “a.xyz”: no app is set up to open this kind of file."
        );
        let missing = Failure::new(
            "a.txt",
            Cause::launch(&io::Error::from(io::ErrorKind::NotFound)),
        );
        let sentence = describe(Operation::Open, &missing);
        assert!(sentence.contains("couldn't be found"), "{sentence}");
    }

    #[test]
    fn names_are_arguments_so_fluent_syntax_in_them_is_inert() {
        let failure = Failure::new("{ $reason } x", permission_denied());
        let sentence = describe(Operation::Trash, &failure);
        assert!(sentence.contains("{ $reason } x"), "{sentence}");
    }

    #[test]
    fn non_utf8_names_are_shown_lossily_and_never_panic() {
        use std::os::unix::ffi::OsStringExt;
        let name = OsString::from_vec(vec![b'a', 0xFF, b'b']);
        let failure = Failure::new(name, permission_denied());
        let sentence = describe(Operation::Delete, &failure);
        assert!(sentence.contains('\u{FFFD}'), "{sentence}");
    }

    #[test]
    fn at_names_a_location_by_its_last_component_or_whole() {
        let file = Failure::at(&Location::local("/home/me/a.txt"), permission_denied());
        assert_eq!(file.target, OsString::from("a.txt"));
        let root = Failure::at(&Location::local("/"), permission_denied());
        assert_eq!(root.target, OsString::from("/"));
    }

    // --- summarize: single vs several ---

    #[test]
    fn nothing_failed_is_no_summary() {
        assert_eq!(summarize(Operation::Copy, &[], 0), None);
    }

    #[test]
    fn one_failure_is_its_own_sentence_with_no_details() {
        let failure = Failure::new("a.txt", permission_denied()).to("Docs");
        let summary = summarize(Operation::Copy, std::slice::from_ref(&failure), 1);
        let summary = summary.expect("one failure summarises");
        assert_eq!(summary.headline, describe(Operation::Copy, &failure));
        assert!(summary.details.is_empty());
    }

    #[test]
    fn several_failures_aggregate_into_a_count_and_a_detail_per_item() {
        let failures: Vec<Failure> = ["a", "b", "c"]
            .into_iter()
            .map(|n| Failure::new(n, permission_denied()).to("Docs"))
            .collect();
        let summary = summarize(Operation::Copy, &failures, 3).expect("summarises");
        assert_eq!(summary.headline, "3 items couldn't be copied");
        assert_eq!(summary.details.len(), 3);
        assert_eq!(
            summary.details[1],
            "Couldn't copy “b” to “Docs”: permission denied."
        );
    }

    #[test]
    fn every_operation_has_a_group_headline() {
        for op in [
            Operation::Copy,
            Operation::Move,
            Operation::Rename,
            Operation::Trash,
            Operation::Delete,
            Operation::Create,
            Operation::Open,
            Operation::OpenWith,
            Operation::OpenTerminal,
            Operation::RunAction,
            Operation::Undo,
            Operation::Restore,
            Operation::EmptyTrash,
            Operation::Clipboard,
        ] {
            let headline = group_headline(op, 2);
            assert!(!headline.starts_with("failure-"), "{op:?}: {headline}");
            assert!(headline.contains('2'), "{op:?}: {headline}");
        }
    }

    #[test]
    fn what_a_pulled_disk_fails_with_is_told_from_other_failures() {
        for errno in [5, 6, 19, 30, 107, 116] {
            let err = other(&format!("/x: it broke (os error {errno})"));
            assert!(may_be_lost_disk(&err), "{errno}");
        }
        assert!(may_be_lost_disk(&VfsError::NotFound {
            location: "/x".to_owned()
        }));
        assert!(!may_be_lost_disk(&permission_denied()));
        assert!(!may_be_lost_disk(&other("/x: full (os error 28)")));
        assert!(!may_be_lost_disk(&other(
            "/x (os error 5): busy (os error 16)"
        )));
    }
}
