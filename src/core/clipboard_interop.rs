//! Foreign (Wayland) clipboard interop (Stage 10) — writing what another
//! file manager's Paste expects to see on this app's Copy/Cut, and a
//! best-effort read of what another app's Copy/Cut left behind for this
//! app's Paste. This is deliberately **not** `core::fs::ops::Clipboard`
//! (that stays "the internal `{op, locations}` model CLAUDE.md calls
//! authoritative" — see that type's own doc comment): this module only
//! translates `Location`s to/from the two MIME payloads a real desktop
//! clipboard understands, and remembers which entry there is its own.
//!
//! **Only local files are offered.** Other programs get `file://`
//! addresses, which can only name a file on this computer. When any item
//! is on a server, no address is offered at all: the same path here may be
//! an unrelated file, and a Cut would make the other program move it. The
//! entry then holds only the marker below, so that whatever was on the
//! clipboard before does not pass for what was just copied.
//!
//! **Every entry carries a marker**, an extra MIME type that names this
//! [`SystemClipboard`] and the entry's number. [`SystemClipboard::read`]
//! skips its own entries (the internal clipboard is empty when it is asked,
//! so such an entry is a Cut that was already pasted), and
//! [`SystemClipboard::retire`] clears one without touching an entry another
//! program has put there meanwhile.
//!
//! **A Cut is pasted once.** Another window of this app that pastes a Cut
//! takes the entry off the clipboard ([`SystemClipboard::retire_pasted`])
//! when its move *starts*, and the window that cut looks at the clipboard
//! before it pastes ([`SystemClipboard::holds`]). Windows are separate
//! processes that can't see each other's work, so once its entry is gone
//! the Cut is dropped, whatever replaced it: the files may still be in place
//! only because the other move has not finished. What the clipboard can't
//! say:
//!
//! - A program that pastes a Cut and leaves the entry there can't be seen at
//!   all, and neither can a clipboard manager that puts a cleared entry back.
//!   The window that cut would move whatever then has the old names.
//! - Looking and taking are separate requests, so two pastes in two windows
//!   within the same few milliseconds could both move.
//! - An entry that is gone may never have been pasted. The person has to cut
//!   again, and is told so.
//!
//! **Two MIME types, one write.** [`SystemClipboard::write`] offers both
//! [`URI_LIST_MIME`] (`text/uri-list`, RFC 2483 — every clipboard consumer
//! on Linux understands this one, including browsers/GTK/Qt apps with no
//! notion of "file manager clipboard" at all) and
//! [`GNOME_COPIED_FILES_MIME`] (`x-special/gnome-copied-files` — the
//! Nautilus-originated format that additionally carries the copy/cut
//! distinction, and which Dolphin, PCManFM, and every other mainstream
//! Linux file manager also reads) in the same `copy_multi` call, so a
//! paste into *any* of them sees a coherent, correctly-labeled file list.
//!
//! **Reading prefers the richer format.** [`SystemClipboard::read`] tries
//! [`GNOME_COPIED_FILES_MIME`] first and only falls back to
//! [`URI_LIST_MIME`] if that MIME type wasn't offered — a source that only
//! ever writes a plain URI list (a browser's dragged-file clipboard entry,
//! say) has no copy/cut concept at all, so a fallback read is always
//! treated as [`crate::core::fs::ops::ClipboardOp::Copy`] — the
//! conservative reading: worst case a paste-then-manual-delete costs one
//! extra step, never a surprise deletion of something the user only meant
//! to copy.
//!
//! **Best-effort, always — never blocks, never panics, never surfaces a
//! hard error to the caller of [`SystemClipboard::read`].** No Wayland compositor at all
//! (`$WAYLAND_DISPLAY` unset — every headless CI sandbox this crate's own
//! test suite runs in) is `wl_clipboard_rs`'s ordinary
//! `ConnectError::NoCompositor`, not a panic; `read` turns *every* failure
//! into `None` rather than propagating one, per PLAN.md's explicit "never
//! block paste on a foreign clipboard" — the internal clipboard
//! (`core::fs::ops::Clipboard`) always wins when it has contents, and a
//! foreign-clipboard failure or empty result just means "nothing to
//! paste", exactly like an empty internal clipboard already means today.
//! [`SystemClipboard::write`]'s failures *are* surfaced (as a `Result`) since a Copy/Cut is
//! a deliberate, visible user action whose caller (`main.rs`) already
//! words every other backend failure to stderr the same way.
//!
//! **`spawn_blocking`, not async — `wl_clipboard_rs` is a synchronous
//! library** (it opens its own Wayland connection and either serves
//! copy-paste requests off a background `std::thread` it spawns itself, or
//! blocks the calling thread reading a pipe until data arrives). Every
//! public function here wraps its blocking core in
//! `tokio::task::spawn_blocking`, the same shape `modules::local::
//! run_blocking`/`ui::trashview`'s own `run_blocking` already use for
//! exactly this reason (CLAUDE.md: "one async runtime … never construct a
//! second" — this never spins up its own executor, it borrows a blocking-
//! pool thread from the one iced already owns).

use std::hash::{BuildHasher as _, RandomState};
use std::io::Read as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures::future::BoxFuture;
use wl_clipboard_rs::copy::{self, MimeSource, MimeType as CopyMimeType, Options, Source};
use wl_clipboard_rs::paste::{self, ClipboardType, MimeType as PasteMimeType, Seat};

use crate::core::fs::ops::ClipboardOp;
use crate::core::places::{file_uri, parse_file_uri};
use crate::core::vfs::Location;

pub const URI_LIST_MIME: &str = "text/uri-list";
pub const GNOME_COPIED_FILES_MIME: &str = "x-special/gnome-copied-files";

/// What a best-effort [`SystemClipboard::read`] found: the copy/cut verb
/// (defaulted to `Copy` for a bare `text/uri-list` source — see the module
/// doc comment) and every `file://` URI it could parse back into a
/// `Location`. A line this app can't act on (a non-`file://` URI — an
/// `http://` link dragged in from a browser, say) is silently dropped
/// rather than turned into a bogus local path; an all-dropped result still
/// comes back as `Some` with an empty `locations` — `main.rs` treats that
/// exactly like an empty internal clipboard, no special-casing needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignClipboard {
    pub op: ClipboardOp,
    pub locations: Vec<Location>,
    /// How many addresses in the entry are not local files, and so are not
    /// in `locations`.
    pub others: usize,
    /// Which entry this was read from.
    pub seen: Seen,
}

/// The entry a [`ForeignClipboard`] came from, so that a Cut can be taken off
/// the clipboard once it is pasted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seen {
    types: Vec<String>,
    mime: &'static str,
    contents: Vec<u8>,
    /// How many Cuts had been pasted when the read was asked for.
    pasted_before: u64,
}

/// What became of an entry this app put on the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    /// It is still there.
    Yes,
    /// Something cleared or replaced it: it may have been pasted.
    Gone,
    /// The clipboard can't be read, so neither can be said.
    Unknown,
}

// ── The desktop's clipboard ─────────────────────────────────────────────

/// One clipboard entry: its contents under each MIME type it offers.
pub type Entry = Vec<(String, Vec<u8>)>;

/// The four things this module asks of the desktop's clipboard. A trait so
/// tests can use [`MemoryDesktop`]: there is one real clipboard and it
/// belongs to the person at the screen. Every call may block.
pub trait Desktop: Send + Sync + 'static {
    /// The MIME types of the current entry; empty when there is none.
    fn types(&self) -> Result<Vec<String>, String>;
    /// The current entry's contents as `mime`, if it is offered.
    fn contents(&self, mime: &str) -> Option<Vec<u8>>;
    /// Replaces the current entry with one offering all of `sources`.
    fn offer(&self, sources: Entry) -> Result<(), String>;
    fn clear(&self) -> Result<(), String>;
}

/// The real thing, through `wl_clipboard_rs`.
pub struct WaylandDesktop;

impl Desktop for WaylandDesktop {
    fn types(&self) -> Result<Vec<String>, String> {
        match paste::get_mime_types_ordered(ClipboardType::Regular, Seat::Unspecified) {
            Ok(types) => Ok(types),
            Err(paste::Error::NoSeats | paste::Error::ClipboardEmpty) => Ok(Vec::new()),
            Err(err) => Err(err.to_string()),
        }
    }

    fn contents(&self, mime: &str) -> Option<Vec<u8>> {
        let (mut pipe, _mime) = paste::get_contents(
            ClipboardType::Regular,
            Seat::Unspecified,
            PasteMimeType::Specific(mime),
        )
        .ok()?;
        let mut buf = Vec::new();
        pipe.read_to_end(&mut buf).ok()?;
        Some(buf)
    }

    fn offer(&self, sources: Entry) -> Result<(), String> {
        let sources = sources
            .into_iter()
            .map(|(mime, bytes)| MimeSource {
                source: Source::Bytes(bytes.into_boxed_slice()),
                mime_type: CopyMimeType::Specific(mime),
            })
            .collect();
        Options::new()
            .copy_multi(sources)
            .map_err(|err| err.to_string())
    }

    fn clear(&self) -> Result<(), String> {
        copy::clear(copy::ClipboardType::Regular, copy::Seat::All).map_err(|err| err.to_string())
    }
}

/// A clipboard in memory, for tests (the app's too, which are in another
/// crate and so can't reach a `#[cfg(test)]` item here). Clones share it.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct MemoryDesktop(Arc<Mutex<Entry>>);

impl Desktop for MemoryDesktop {
    fn types(&self) -> Result<Vec<String>, String> {
        let entry = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(entry.iter().map(|(mime, _)| mime.clone()).collect())
    }

    fn contents(&self, mime: &str) -> Option<Vec<u8>> {
        let entry = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (_, bytes) = entry.iter().find(|(offered, _)| offered == mime)?;
        Some(bytes.clone())
    }

    fn offer(&self, sources: Entry) -> Result<(), String> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = sources;
        Ok(())
    }

    fn clear(&self) -> Result<(), String> {
        self.offer(Vec::new())
    }
}

// ── This app's side of it ────────────────────────────────────────────────

/// This app's access to the system clipboard; one per `App`.
#[derive(Clone)]
pub struct SystemClipboard(Arc<Shared>);

struct Shared {
    desktop: Box<dyn Desktop>,
    /// The start of the marker type of every entry written through this;
    /// the entry's number follows.
    marker: String,
    /// The number of the newest entry. Moved on by the calls themselves,
    /// not by the blocking work they start, so work that runs late can tell
    /// that it is out of date.
    newest: AtomicU64,
    /// The number of the last entry that reached the clipboard with file
    /// addresses, so that others could paste it; 0 before there is one.
    offered: AtomicU64,
    /// How many Cuts read from the clipboard have been pasted here.
    pasted: AtomicU64,
    /// Held while the clipboard is changed. `retire` looks before it
    /// clears, and an entry of ours must not arrive in between.
    changing: Mutex<()>,
}

impl SystemClipboard {
    pub fn new(desktop: impl Desktop) -> Self {
        // `RandomState` is seeded by the system, so no other copy of this
        // app, running or closed, has the same marker.
        let id = RandomState::new().hash_one(std::process::id());
        SystemClipboard(Arc::new(Shared {
            desktop: Box::new(desktop),
            marker: format!("application/x-skidbladnir-entry-{id:016x}-"),
            newest: AtomicU64::new(0),
            offered: AtomicU64::new(0),
            pasted: AtomicU64::new(0),
            changing: Mutex::new(()),
        }))
    }

    /// Replaces the system clipboard's entry with `locations`; see the
    /// module doc comment for what is offered. An empty `locations` is a
    /// no-op.
    ///
    /// Not an `async fn`: the entry gets its number now, before the
    /// returned future first runs, so entries are ordered by when the person
    /// asked for them.
    pub fn write(
        &self,
        op: ClipboardOp,
        locations: Vec<Location>,
    ) -> BoxFuture<'static, Result<(), String>> {
        if locations.is_empty() {
            return Box::pin(async { Ok(()) });
        }
        let shared = self.0.clone();
        let number = shared.newest.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(run_blocking(move || {
            let _changing = shared.lock();
            // Replaced or retired before it got here.
            if shared.newest.load(Ordering::SeqCst) != number {
                return Ok(());
            }
            let mut sources = file_sources(op, &locations);
            let has_addresses = !sources.is_empty();
            sources.push((format!("{}{number}", shared.marker), Vec::new()));
            shared.desktop.offer(sources)?;
            if has_addresses {
                shared.offered.store(number, Ordering::SeqCst);
            }
            Ok(())
        }))
    }

    /// Takes this app's newest entry off the system clipboard, after a Cut
    /// was pasted: the files are no longer there, and a new file with the
    /// same name is not what was cut. Leaves another program's entry alone.
    /// (Wayland has no "clear if it is still mine", so an entry that arrives
    /// between the look and the clear, a moment later, is lost.)
    pub fn retire(&self) -> BoxFuture<'static, Result<(), String>> {
        let shared = self.0.clone();
        let retired = shared.newest.fetch_add(1, Ordering::SeqCst);
        Box::pin(run_blocking(move || {
            let _changing = shared.lock();
            match shared.own_entry(&shared.desktop.types()?) {
                Some(number) if number <= retired => shared.desktop.clear(),
                _ => Ok(()),
            }
        }))
    }

    /// This app's newest entry, if other programs and windows could have
    /// pasted it. `None` while it is not on the clipboard yet, when writing
    /// it failed, and when it held no file addresses.
    pub fn shared_entry(&self) -> Option<u64> {
        let newest = self.0.newest.load(Ordering::SeqCst);
        (newest != 0 && self.0.offered.load(Ordering::SeqCst) == newest).then_some(newest)
    }

    /// Whether `entry`, from [`Self::shared_entry`], is still on the
    /// clipboard.
    pub fn holds(&self, entry: u64) -> BoxFuture<'static, Held> {
        let shared = self.0.clone();
        Box::pin(async move {
            run_blocking(move || {
                let _changing = shared.lock();
                let types = shared.desktop.types()?;
                Ok(if shared.own_entry(&types) == Some(entry) {
                    Held::Yes
                } else {
                    Held::Gone
                })
            })
            .await
            .unwrap_or(Held::Unknown)
        })
    }

    /// Whether another Cut read from the clipboard was pasted since `seen`
    /// was asked for: two quick pastes read the same entry.
    pub fn pasted_since(&self, seen: &Seen) -> bool {
        self.0.pasted.load(Ordering::SeqCst) != seen.pasted_before
    }

    /// Takes a Cut that was just pasted here off the clipboard, whoever put
    /// it there, so that no one pastes it again. An entry that has arrived
    /// since it was read is left alone (with the same gap as
    /// [`Self::retire`]).
    pub fn retire_pasted(&self, seen: Seen) -> BoxFuture<'static, Result<(), String>> {
        let shared = self.0.clone();
        shared.pasted.fetch_add(1, Ordering::SeqCst);
        Box::pin(run_blocking(move || {
            let _changing = shared.lock();
            if shared.desktop.types()? == seen.types
                && shared.desktop.contents(seen.mime) == Some(seen.contents)
            {
                shared.desktop.clear()?;
            }
            Ok(())
        }))
    }

    /// Best-effort read of what another program put on the clipboard, for
    /// `App::start_paste` when the *internal* clipboard is empty. See the
    /// module doc comment's "Best-effort, always" section for what degrades
    /// to `None`.
    pub fn read(&self) -> BoxFuture<'static, Option<ForeignClipboard>> {
        let shared = self.0.clone();
        let pasted_before = shared.pasted.load(Ordering::SeqCst);
        Box::pin(async move {
            run_blocking(move || Ok(shared.read_blocking(pasted_before)))
                .await
                .ok()
                .flatten()
        })
    }
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.changing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The number of the entry offering `types`, if this app wrote it.
    fn own_entry(&self, types: &[String]) -> Option<u64> {
        types
            .iter()
            .find_map(|mime| mime.strip_prefix(&self.marker)?.parse().ok())
    }

    fn read_blocking(&self, pasted_before: u64) -> Option<ForeignClipboard> {
        let types = self.desktop.types().ok()?;
        if self.own_entry(&types).is_some() {
            return None;
        }
        let (mime, contents) = [GNOME_COPIED_FILES_MIME, URI_LIST_MIME]
            .into_iter()
            .find_map(|mime| Some((mime, self.desktop.contents(mime)?)))?;
        // Each look is a request of its own: the entry may have been
        // replaced between them, by one of ours too.
        if self.desktop.types().ok()? != types {
            return None;
        }
        let (op, locations) = if mime == GNOME_COPIED_FILES_MIME {
            parse_gnome_copied_files(&contents)
        } else {
            (ClipboardOp::Copy, parse_uri_list(&contents))
        };
        // Blank lines and comments are no address; neither is the verb.
        let verb = usize::from(mime == GNOME_COPIED_FILES_MIME);
        let others = lines(&contents)
            .skip(verb)
            .filter(|line| !line.is_empty() && !line.starts_with(b"#"))
            .filter(|line| parse_file_uri(line).is_none())
            .count();
        Some(ForeignClipboard {
            op,
            locations,
            others,
            seen: Seen {
                types,
                mime,
                contents,
                pasted_before,
            },
        })
    }
}

// ── Writing (Copy/Cut) ───────────────────────────────────────────────────

/// `locations` under both file-list types, or nothing when any of them is
/// not a local file: part of a selection would pass for all of it.
fn file_sources(op: ClipboardOp, locations: &[Location]) -> Entry {
    let Some(uris) = locations.iter().map(file_uri).collect::<Option<Vec<_>>>() else {
        return Vec::new();
    };
    vec![
        (URI_LIST_MIME.to_owned(), uri_list_body(&uris)),
        (
            GNOME_COPIED_FILES_MIME.to_owned(),
            gnome_copied_files_body(op, &uris),
        ),
    ]
}

/// The `text/uri-list` payload: one `file://` URI per line, **CRLF-joined
/// with a trailing CRLF** — RFC 2483's own line ending, which every reader
/// tested against this format tolerates (several *require* it).
fn uri_list_body(uris: &[String]) -> Vec<u8> {
    let mut out = String::new();
    for uri in uris {
        out.push_str(uri);
        out.push_str("\r\n");
    }
    out.into_bytes()
}

/// The `x-special/gnome-copied-files` payload: `copy`/`cut` on its own
/// first line, then one `file://` URI per line, **LF-joined, no trailing
/// newline** — Nautilus's own on-the-wire format. Deliberately *not*
/// CRLF like [`uri_list_body`] above: this is the one difference between
/// the two payloads, and it matters — at least one mainstream reader
/// (PCManFM) treats a trailing `\r` as part of the path rather than
/// trimming it, so writing CRLF here would corrupt every pasted file name
/// by one invisible character on that reader.
fn gnome_copied_files_body(op: ClipboardOp, uris: &[String]) -> Vec<u8> {
    let verb = match op {
        ClipboardOp::Copy => "copy",
        ClipboardOp::Cut => "cut",
    };
    let mut out = String::from(verb);
    for uri in uris {
        out.push('\n');
        out.push_str(uri);
    }
    out.into_bytes()
}

// ── Reading (Paste) ──────────────────────────────────────────────────────

/// The lines of a file list, without their LF or CRLF. Bytes, not text: a
/// name that another program did not escape keeps its exact bytes.
fn lines(buf: &[u8]) -> impl Iterator<Item = &[u8]> {
    buf.split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
}

fn local_files<'a>(lines: impl Iterator<Item = &'a [u8]>) -> Vec<Location> {
    // Blank lines and comments are not `file://` addresses.
    lines
        .filter_map(parse_file_uri)
        .map(Location::local)
        .collect()
}

fn parse_uri_list(buf: &[u8]) -> Vec<Location> {
    local_files(lines(buf))
}

fn parse_gnome_copied_files(buf: &[u8]) -> (ClipboardOp, Vec<Location>) {
    let mut lines = lines(buf);
    let op = match lines.next() {
        Some(b"cut") => ClipboardOp::Cut,
        // "copy", a missing first line, or anything else unrecognized —
        // the same conservative default the module doc comment explains
        // for a bare `text/uri-list` source.
        _ => ClipboardOp::Copy,
    };
    (op, local_files(lines))
}

// ── spawn_blocking bridge ────────────────────────────────────────────────

async fn run_blocking<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => result,
        Err(join_err) => Err(crate::tr!(
            "clipboard-internal",
            detail = join_err.to_string()
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    use super::*;

    // ── uri_list_body / gnome_copied_files_body shape ───────────────────

    #[test]
    fn uri_list_body_is_crlf_joined_with_a_trailing_crlf() {
        let body = uri_list_body(&["file:///a".to_owned(), "file:///b".to_owned()]);
        assert_eq!(body, b"file:///a\r\nfile:///b\r\n".to_vec());
    }

    #[test]
    fn gnome_copied_files_body_starts_with_the_verb_and_is_lf_joined() {
        let body = gnome_copied_files_body(
            ClipboardOp::Cut,
            &["file:///a".to_owned(), "file:///b".to_owned()],
        );
        assert_eq!(body, b"cut\nfile:///a\nfile:///b".to_vec());
    }

    #[test]
    fn gnome_copied_files_body_words_copy_correctly_too() {
        let body = gnome_copied_files_body(ClipboardOp::Copy, &["file:///a".to_owned()]);
        assert!(String::from_utf8(body).unwrap().starts_with("copy\n"));
    }

    // ── parse_uri_list / parse_gnome_copied_files ───────────────────────

    #[test]
    fn parse_uri_list_skips_blank_lines_and_non_file_uris() {
        let buf = b"file:///a\r\n\r\nhttp://example.com/x\r\nfile:///b\r\n";
        let locations = parse_uri_list(buf);
        assert_eq!(
            locations,
            vec![Location::local("/a"), Location::local("/b")]
        );
    }

    #[test]
    fn parse_gnome_copied_files_reads_the_cut_verb_and_every_uri() {
        let buf = b"cut\nfile:///a\nfile:///b";
        let parsed = parse_gnome_copied_files(buf);
        assert_eq!(parsed.0, ClipboardOp::Cut);
        assert_eq!(parsed.1, vec![Location::local("/a"), Location::local("/b")]);
    }

    #[test]
    fn parse_gnome_copied_files_defaults_to_copy_for_an_unrecognized_first_line() {
        // A bare `text/uri-list`-shaped payload happened to be offered
        // under this MIME type by some other producer — still parsed as a
        // list, just conservatively as `Copy` (see the module doc comment).
        let buf = b"file:///a";
        let parsed = parse_gnome_copied_files(buf);
        assert_eq!(parsed.0, ClipboardOp::Copy);
        assert!(
            parsed.1.is_empty(),
            "the \"verb\" line was consumed, not a path"
        );
    }

    // ── SystemClipboard, on a clipboard in memory ───────────────────────

    fn clipboard() -> (SystemClipboard, MemoryDesktop) {
        let desktop = MemoryDesktop::default();
        (SystemClipboard::new(desktop.clone()), desktop)
    }

    fn server(path: &str) -> Location {
        Location::parse(&format!("sftp://me@host{path}"))
    }

    /// What another file manager leaves after copying `/theirs`.
    fn copy_elsewhere(desktop: &MemoryDesktop) {
        let entry = (URI_LIST_MIME.to_owned(), b"file:///theirs\r\n".to_vec());
        desktop.offer(vec![entry]).unwrap();
    }

    fn offers_files(desktop: &MemoryDesktop) -> bool {
        [URI_LIST_MIME, GNOME_COPIED_FILES_MIME]
            .iter()
            .any(|mime| desktop.contents(mime).is_some())
    }

    #[tokio::test]
    async fn local_files_are_offered_as_file_addresses() {
        let (clipboard, desktop) = clipboard();
        let files = vec![Location::local("/a b")];
        clipboard.write(ClipboardOp::Cut, files).await.unwrap();
        assert_eq!(
            desktop.contents(URI_LIST_MIME).unwrap(),
            b"file:///a%20b\r\n"
        );
        assert_eq!(
            desktop.contents(GNOME_COPIED_FILES_MIME).unwrap(),
            b"cut\nfile:///a%20b"
        );
    }

    #[tokio::test]
    async fn server_items_offer_no_address_and_replace_the_older_entry() {
        let mixed = vec![Location::local("/a"), server("/srv/x")];
        // How the app holds a server name it does not know exactly: a lone
        // continuation byte. It is no real address anywhere.
        let stand_in = server("/srv").join(OsStr::from_bytes(b"caf\x80.txt"));
        for items in [vec![server("/srv/x")], mixed, vec![stand_in]] {
            for op in [ClipboardOp::Copy, ClipboardOp::Cut] {
                let (clipboard, desktop) = clipboard();
                let older = vec![Location::local("/older")];
                clipboard.write(ClipboardOp::Copy, older).await.unwrap();
                clipboard.write(op, items.clone()).await.unwrap();
                assert!(!offers_files(&desktop), "{op:?} {items:?}");
                let types = desktop.types().unwrap();
                assert_eq!(types.len(), 1, "only the marker: {types:?}");
                assert_eq!(desktop.contents(&types[0]).unwrap(), b"");
            }
        }
    }

    #[tokio::test]
    async fn another_programs_entry_is_read_and_our_own_is_not() {
        let (clipboard, desktop) = clipboard();
        assert_eq!(clipboard.read().await, None, "nothing there");
        let files = vec![Location::local("/a")];
        clipboard.write(ClipboardOp::Cut, files).await.unwrap();
        assert_eq!(clipboard.read().await, None);
        let other_copy_of_the_app = SystemClipboard::new(desktop.clone());
        let read = other_copy_of_the_app.read().await.unwrap();
        assert_eq!(read.op, ClipboardOp::Cut);
        assert_eq!(read.locations, [Location::local("/a")]);
        copy_elsewhere(&desktop);
        let read = clipboard.read().await.unwrap();
        assert_eq!(read.locations, [Location::local("/theirs")]);
    }

    #[tokio::test]
    async fn retiring_clears_our_entry_and_leaves_another_programs() {
        let (clipboard, desktop) = clipboard();
        let files = vec![Location::local("/a")];
        clipboard
            .write(ClipboardOp::Cut, files.clone())
            .await
            .unwrap();
        clipboard.retire().await.unwrap();
        assert_eq!(desktop.types().unwrap(), Vec::<String>::new());

        clipboard.write(ClipboardOp::Cut, files).await.unwrap();
        copy_elsewhere(&desktop);
        clipboard.retire().await.unwrap();
        assert!(offers_files(&desktop));
    }

    /// The blocking work may run in another order than the person asked.
    #[tokio::test]
    async fn late_work_does_not_undo_what_was_asked_after_it() {
        let (clipboard, desktop) = clipboard();
        let write = |path: &str| clipboard.write(ClipboardOp::Cut, vec![Location::local(path)]);
        let (first, second) = (write("/first"), write("/second"));
        second.await.unwrap();
        first.await.unwrap();
        assert_eq!(
            desktop.contents(URI_LIST_MIME).unwrap(),
            b"file:///second\r\n"
        );

        let retire = clipboard.retire();
        write("/third").await.unwrap();
        retire.await.unwrap();
        assert_eq!(
            desktop.contents(URI_LIST_MIME).unwrap(),
            b"file:///third\r\n"
        );

        let (cut, retire) = (write("/pasted"), clipboard.retire());
        retire.await.unwrap();
        cut.await.unwrap();
        assert!(
            !offers_files(&desktop),
            "it was pasted before it was written"
        );
    }

    #[tokio::test]
    async fn only_an_entry_with_addresses_is_asked_after() {
        let (clipboard, desktop) = clipboard();
        let write = |item| clipboard.write(ClipboardOp::Cut, vec![item]);
        write(server("/srv/x")).await.unwrap();
        assert_eq!(clipboard.shared_entry(), None);

        let cut = write(Location::local("/a"));
        assert_eq!(clipboard.shared_entry(), None, "not written yet");
        cut.await.unwrap();
        let entry = clipboard.shared_entry().unwrap();
        assert_eq!(clipboard.holds(entry).await, Held::Yes);
        copy_elsewhere(&desktop);
        assert_eq!(clipboard.holds(entry).await, Held::Gone);
        desktop.clear().unwrap();
        assert_eq!(clipboard.holds(entry).await, Held::Gone);
    }

    #[tokio::test]
    async fn a_pasted_cut_is_not_cleared_once_another_entry_has_arrived() {
        let (clipboard, desktop) = clipboard();
        let cut = |path: &str| {
            let body = format!("cut\nfile://{path}").into_bytes();
            vec![(GNOME_COPIED_FILES_MIME.to_owned(), body)]
        };
        desktop.offer(cut("/read")).unwrap();
        let read = clipboard.read().await.unwrap();
        // Of the same types, so only the contents tell them apart.
        desktop.offer(cut("/newer")).unwrap();

        clipboard.retire_pasted(read.seen).await.unwrap();

        assert_eq!(
            desktop.contents(GNOME_COPIED_FILES_MIME).unwrap(),
            b"cut\nfile:///newer"
        );
    }

    #[tokio::test]
    async fn writing_nothing_leaves_the_clipboard_alone() {
        let (clipboard, desktop) = clipboard();
        copy_elsewhere(&desktop);
        clipboard
            .write(ClipboardOp::Copy, Vec::new())
            .await
            .unwrap();
        assert!(offers_files(&desktop));
    }

    #[tokio::test]
    async fn an_address_on_a_server_is_never_read_as_a_local_path() {
        let (clipboard, desktop) = clipboard();
        let list = "sftp://me@host/srv/x\nfile://host/srv/x\nfile://localhost/ok";
        for (mime, body) in [
            (GNOME_COPIED_FILES_MIME, format!("cut\n{list}")),
            (URI_LIST_MIME, list.replace('\n', "\r\n")),
        ] {
            let entry = (mime.to_owned(), body.into_bytes());
            desktop.offer(vec![entry]).unwrap();
            let read = clipboard.read().await.unwrap();
            assert_eq!(read.locations, [Location::local("/ok")], "{mime}");
        }
    }

    /// A clipboard whose entry is replaced between two looks at it.
    struct Swapped {
        entry: MemoryDesktop,
        next: Mutex<Option<Entry>>,
    }

    impl Desktop for Swapped {
        fn types(&self) -> Result<Vec<String>, String> {
            self.entry.types()
        }

        fn contents(&self, mime: &str) -> Option<Vec<u8>> {
            if let Some(next) = self.next.lock().unwrap().take() {
                self.entry.offer(next).unwrap();
            }
            self.entry.contents(mime)
        }

        fn offer(&self, sources: Entry) -> Result<(), String> {
            self.entry.offer(sources)
        }

        fn clear(&self) -> Result<(), String> {
            self.entry.clear()
        }
    }

    /// Among others, our own new entry must not be read as another program's.
    #[tokio::test]
    async fn an_entry_replaced_while_it_is_read_is_not_pasted() {
        let entry = MemoryDesktop::default();
        copy_elsewhere(&entry);
        let newer = vec![
            (URI_LIST_MIME.to_owned(), b"file:///newer".to_vec()),
            ("application/x-newer".to_owned(), Vec::new()),
        ];
        let desktop = Swapped {
            entry,
            next: Mutex::new(Some(newer)),
        };
        assert_eq!(SystemClipboard::new(desktop).read().await, None);
    }

    // ── names that are not UTF-8, on real files ─────────────────────────

    /// A new folder that holds one file whose name is not UTF-8.
    fn odd_file(test: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "skidbladnir-clipboard-{test}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join(OsStr::from_bytes(b"caf\xe9 \xff.txt"));
        std::fs::write(&path, b"body").unwrap();
        (root, path)
    }

    /// The path written as it is, without a single escape.
    fn raw_uri(path: &std::path::Path) -> Vec<u8> {
        [b"file://", path.as_os_str().as_bytes()].concat()
    }

    #[test]
    fn unescaped_bytes_in_a_uri_list_are_kept() {
        let (root, path) = odd_file("uri-list");
        let buf = [raw_uri(&path), b"\r\n".to_vec()].concat();

        let locations = parse_uri_list(&buf);

        assert_eq!(locations, [Location::local(&path)]);
        assert_eq!(std::fs::read(&locations[0].path).unwrap(), b"body");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unescaped_bytes_in_gnome_copied_files_are_kept() {
        let (root, path) = odd_file("gnome");
        let buf = [b"cut\n".to_vec(), raw_uri(&path)].concat();

        let parsed = parse_gnome_copied_files(&buf);

        assert_eq!(parsed.0, ClipboardOp::Cut);
        assert_eq!(parsed.1, [Location::local(&path)]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn another_programs_files_keep_their_bytes_escaped_or_not() {
        let (root, path) = odd_file("foreign");
        let escaped = file_uri(&Location::local(&path)).unwrap().into_bytes();
        for body in [escaped, raw_uri(&path)] {
            let (clipboard, desktop) = clipboard();
            let entry = (URI_LIST_MIME.to_owned(), body);
            desktop.offer(vec![entry]).unwrap();

            let read = clipboard.read().await.unwrap();

            assert_eq!(read.locations, [Location::local(&path)]);
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
