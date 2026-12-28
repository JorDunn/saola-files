//! The application: `App`'s state, its `Message` vocabulary, and the
//! iced entry points (`new`/`update`/`view`/`subscription`/`theme`/
//! `style`) `main.rs` hands to `iced::application`.
//!
//! Binary-private on purpose: this tree is declared from `main.rs`, not
//! `lib.rs`, because `App` wires `integration/` (D-Bus) into the UI,
//! and the layer rule forbids `ui/` from importing `integration/` — so
//! the one place allowed to see every layer lives in the binary, not
//! the library. `mod.rs` keeps the types and the `update` dispatch;
//! each child module carries its own `impl App { … }` block for one
//! feature area, so parallel feature work lands in different files.
//! Child modules can read `App`'s private fields (Rust privacy is
//! per-module-tree: a private item is visible to its own module and
//! every descendant), so only methods called *across* siblings are
//! marked `pub(super)`.

mod bulk_rename;
mod confirm_delete;
mod connect;
mod dbus;
mod escape;
mod failures;
mod file_ops;
mod file_work;
mod folders;
#[cfg(test)]
mod link_conflict_tests;
#[cfg(test)]
mod narrow_tests;
mod navigation;
#[cfg(test)]
mod pointer_tests;
mod properties;
mod remote_open;
mod reread;
mod service;
mod session;
#[cfg(test)]
mod small_window_tests;
mod sniff;
mod statusbar;
mod subscription;
#[cfg(test)]
mod test_support;
mod thumbs;
mod trash_watch;
#[cfg(test)]
mod undo_told_tests;
mod view;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use iced::{Task, keyboard};
use midgard::theme::Mode;
use midgard::{Chrome, Theme};

use core::fs::entry::FileEntry;
use core::fs::{ops, size, undo};
use core::vfs::Location;
use skidbladnir::keymap::AppAction;
use skidbladnir::{cli, config, core, integration, ui};
use ui::explorer::{ViewId, ViewIdSource};

use core::remote;

use bulk_rename::PendingBulkRename;
use connect::{Arrival, PendingConnect};
use escape::{Dialog, is_repeat};
use file_ops::{PendingConflict, PendingLinkConflict};
use folders::Folders;
use properties::PendingProperties;
pub(crate) use service::Service;
use thumbs::{THUMB_LRU_CAPACITY, THUMB_MAX_CONCURRENT};

/// The smallest window the app asks for (logical pixels): low enough for
/// three stacked windows on a 1080-pixel screen. What does not fit at this
/// size scrolls.
pub(crate) const MIN_WINDOW_SIZE: iced::Size = iced::Size::new(360.0, 320.0);

#[derive(Debug, Clone)]
pub(crate) enum Message {
    Window(ui::window::Event),
    Explorer(ui::explorer::Message),
    /// A raw keyboard event from `iced::keyboard::listen`. Belongs to the
    /// app, not to a view: `App::update` hands it to the focused view
    /// (`App::focused`), which resolves it through `keymap.rs`.
    Keyboard(keyboard::Event),
    /// Stage 8: an event off the active op's progress stream
    /// (`ui::dialogs::progress::subscription`).
    OpEvent(ops::OpEvent),
    /// The ops strip's Cancel button.
    Progress(ui::dialogs::progress::Message),
    /// The conflict dialog's buttons/checkbox.
    Conflict(ui::dialogs::conflict::Message),
    /// The question about a folder that meets a link.
    LinkConflict(ui::dialogs::link_conflict::Message),
    /// The Trash browser (Stage 9) — routed here rather than nested inside
    /// `ui::explorer::Message` the way `sidebar`/`dirview` are, because
    /// `TrashView` isn't part of that portal seam at all (see
    /// `ui::trashview`'s module doc comment): it's a separate top-level
    /// surface `App` swaps in for the explorer body, not a child of it.
    Trash(ui::trashview::Message),
    /// The undo toast's own tick/button messages (Stage 10) — same
    /// top-level status as `Progress`/`Conflict`, for the same reason
    /// (`ui::dialogs::undo_toast` isn't part of `ui::explorer`'s portal
    /// seam either).
    UndoToast(ui::dialogs::undo_toast::Message),
    /// A best-effort foreign-clipboard read (`core::clipboard_interop::
    /// read`) came back with something to paste — `Event::PasteRequested`'s
    /// fallback path when the internal clipboard is empty (Stage 10). Carries
    /// what was read and `dest_dir`; see `Self::paste_foreign`, which ends
    /// in `Self::submit_paste_op` like the internal-clipboard case.
    ForeignPasteReady(core::clipboard_interop::ForeignClipboard, Location),
    /// A background thumbnail generation (`core::thumbs::thumbnail_for`)
    /// finished (Stage 11) — `location`/`modified` identify exactly which
    /// request this answers (mirrors `Message::RenameResult`'s staleness-
    /// guard shape, though here the guard is "is this still in
    /// `thumb_inflight`", not a location comparison — see
    /// `Self::request_thumbnails`'s doc comment), with the version of the
    /// file it was asked for. See `core::thumbs::Thumbnail` for the answers.
    ThumbnailReady(Location, core::thumbs::FileStamp, core::thumbs::Thumbnail),
    /// The properties dialog's "Close" button, or a click on its own modal
    /// scrim (Stage 13) — unlike the conflict dialog's scrim, this closes
    /// it; see `ui::dialogs::properties::Message::CloseRequested`'s doc
    /// comment for why that's the right default here.
    Properties(ui::dialogs::properties::Message),
    /// An event off the properties dialog's live directory-size count
    /// (`core::fs::size::run`'s stream) — the exact same bounded-bridge/
    /// `AtomicBool`-cancel shape `Message::OpEvent` already bridges for
    /// `core::fs::ops`, a different engine for a different, non-mutating
    /// job (see `core::fs::size`'s module doc comment for why it isn't
    /// just `ops::count_tree` reused).
    SizeEvent(size::SizeEvent),
    /// The connect dialog's own messages (Stage 14) — URI field, saved-
    /// server picks, the host-key/auth prompt buttons and fields.
    Connect(ui::dialogs::connect::Message),
    /// An event off a running connect attempt's stream
    /// (`core::remote::connect`'s `Subscription`, bridged by `ui::dialogs::
    /// connect::subscription`) — the same "translate the raw event into
    /// App/dialog state, the dialog module never sees it directly" split
    /// `Message::OpEvent`/`Message::SizeEvent` already establish.
    ConnectEvent(remote::ConnectId, remote::ConnectEvent),
    /// A decoded D-Bus call (Stage 15) — `org.freedesktop.FileManager1`/
    /// `io.nodetwo.Midgard.Files1`, bridged from
    /// `integration::dbus::subscription` exactly like every other worker's
    /// events above. See `Self::handle_dbus_event`.
    Dbus(integration::dbus::Event),
    /// `Self::handle_dbus_event`'s `Event::Properties` arm resolved every
    /// requested location's metadata (Stage 15) — the async half of
    /// opening the properties dialog for a D-Bus `ShowItemProperties`
    /// call, one `modules::resolve` + `Backend::metadata` per
    /// location. A location that cannot be read is not in the first list; it
    /// comes back as a failure in the second (see
    /// `resolve_dbus_properties`), so one does not fail the whole call.
    DbusPropertiesResolved(Vec<(Location, FileEntry)>, Vec<core::failure::Failure>),
    /// Nothing to do: what a task that has nothing to report resolves to.
    Noop,
    // --- features (alphabetical) ---
    /// What an address from outside names, on a connected server: the
    /// request's number, the location, and whether it is a file.
    AddressProbed(u64, Location, Location, bool),
    /// The bulk-rename dialog's controls, Apply and Cancel.
    BulkRename(ui::dialogs::bulk_rename::Message),
    /// A bulk rename finished or stopped (`app::bulk_rename`); carries the
    /// incident minted when it started and what changed.
    BulkRenameDone(
        core::failure::Incident,
        Location,
        core::fs::bulk_rename::ApplyReport,
    ),
    /// The permanent-delete question's buttons (`app::confirm_delete`).
    ConfirmDelete(ui::dialogs::confirm_delete::Message),
    /// Whether the cut that had this serial is still on the system
    /// clipboard, asked before it is pasted into the folder (`app::file_ops`).
    CutChecked(u64, core::clipboard_interop::Held, Location),
    /// The error notice's buttons, and the way anything reports a failure
    /// into it (`error_notice::Message::Report`; see `failures::failed`).
    ErrorNotice(ui::dialogs::error_notice::Message),
    /// File work tracked by `app::file_work` ended: its result, and the
    /// proof that kept it counted as running until now.
    FileWorkEnded(file_work::Held, Box<Message>),
    /// A `statfs` for a view's free space came back (`app::statusbar`).
    FreeSpace(
        ViewId,
        Location,
        Result<core::vfs::FsStats, core::vfs::VfsError>,
    ),
    /// A step of opening a file that has no local path (`remote_open.rs`).
    RemoteOpen(remote_open::OpenMessage),
    /// The bus names have been given up (`App::leave`): close the window,
    /// or keep it open (`false`) because a request came in.
    Retired(Option<iced::window::Id>, bool),
    /// `app::service`: D-Bus started this process, but the request it was
    /// started for has not come. Means nothing once a window is open.
    ServiceRequestOverdue,
    /// Session-state events (`session.rs`): window resizes.
    Session(session::Message),
    /// A batch of background content-sniff head reads finished
    /// (`app::sniff`).
    SniffReady(Vec<sniff::SniffOutcome>),
    /// A file held back after a discarded thumbnail may be tried again
    /// (`app/thumbs.rs`): its location and the timer's serial.
    ThumbnailHoldOver(Location, u64),
    /// An undo finished (`start_undo`): the incident minted when it
    /// started, and what came of it.
    UndoFinished(core::failure::Incident, Box<undo::Applied>),
    /// Which items a pushed undo entry is about (`push_undo`).
    UndoIdentified(undo::StepId, undo::Identities),
}

/// Where a raw key event should go; see [`App::keyboard_target`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyboardTarget {
    /// A dialog that Esc cancels. It takes no other key.
    Dialog(Dialog),
    /// The focused `DirectoryView` (which still guards its own popovers).
    FocusedView,
    /// The permanent-delete question is up: it takes its few keys and
    /// everything else is dropped.
    ConfirmDelete,
    /// A modal or the Trash view owns the screen: drop the event.
    Nobody,
    /// The Trash view is showing (no modal) and an error notice is up: the
    /// view takes no keys, but a bare Esc may still dismiss the notice, so
    /// the keyboard is listened to and [`App::key_route`] lets only that
    /// one key through.
    NoticeOnly,
}

/// What [`App::key_route`] decided for one key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyRoute {
    /// Cancel the dialog on top.
    CloseDialog(Dialog),
    /// Hand it to the focused `DirectoryView`.
    View,
    /// Answer, or move the focus in, the permanent-delete question.
    ConfirmDelete(ui::dialogs::confirm_delete::Message),
    /// A bare Esc that dismisses the newest error notice.
    DismissNotice,
    /// Nobody wants it.
    Drop,
}

pub(crate) struct App {
    theme: Theme,
    /// Every open directory view, each paired with its id (the tabs
    /// seam). The UI shows only the focused one for now. Looked up by id
    /// (`ui::explorer::find`/`find_mut`), never by position — see
    /// `ui::explorer`'s module docs, "View ids".
    views: Vec<(ViewId, ui::dirview::DirectoryView)>,
    /// The view the window shows and keyboard input goes to.
    focused: ViewId,
    /// Mints a fresh [`ViewId`] for every view opened; ids are never
    /// reused. Only `Self::new` draws from it so far (the first view's id
    /// is taken before `App` exists), so nothing reads the field yet; the
    /// tabs and split-pane features will, when they open more views.
    #[allow(dead_code)]
    view_ids: ViewIdSource,
    /// The places sidebar (Stage 7) — its own self-contained state
    /// (`core::places::Place`s built once at startup, `core::udisks::
    /// Mount`s updated live), composed beside `views`/`focused` by
    /// `ui::explorer::view` rather than folded into the tabs seam: unlike
    /// a `DirectoryView`, there is exactly one sidebar for the whole app,
    /// not one per tab.
    sidebar: ui::sidebar::Sidebar,
    /// Shared caches (CLAUDE.md: "Shared caches (thumbs, mime, apps, …)
    /// live on the App, never per-view") — built once at startup, since
    /// both walk real filesystem trees (`$XDG_DATA_DIRS/mime`,
    /// `$XDG_DATA_DIRS/applications`) that don't change while the app is
    /// running.
    mime_db: core::mime::MimeDb,
    apps_db: core::apps::AppsDb,
    /// `files.toml`'s `terminal` knob, the one piece of `Config` this app
    /// still needs after startup (every other knob is baked into the
    /// first `DirectoryView` at construction and never read back — see
    /// `Self::new`'s comment on `config`). Resolved the rest of the way
    /// (`$TERMINAL`, then `alacritty`) at the point of use via
    /// `core::apps::resolve_terminal_from_env`, not cached here — it's a
    /// cheap env read, not worth a second cache.
    terminal: Option<String>,
    /// The internal clipboard (Stage 8) — a shared cache like `mime_db`/
    /// `apps_db`/`sidebar`, not per-view: Ctrl+C in one tab and Ctrl+V in
    /// another (once tabs exist) must see the same clipboard.
    clipboard: ops::Clipboard,
    /// Monotonic [`ops::OpId`] allocator — one per `App`, per
    /// `ops::OpIdSource`'s own doc comment.
    op_ids: ops::OpIdSource,
    /// The one currently-running copy/move op, if any. Stage 8 never runs
    /// more than one at a time — see `Self::start_paste`'s doc comment for
    /// why a second paste while one is in flight is dropped rather than
    /// queued.
    active_op: Option<ops::OpRequest>,
    /// Whether the running operation met something at its destination, which
    /// it may then have replaced (`reread.rs`).
    active_op_had_conflict: bool,
    /// The live progress snapshot for `active_op`, accumulated from its
    /// event stream by `Self::handle_op_event`. Always `Some` exactly when
    /// `active_op` is (kept as two `Option`s rather than one combined type
    /// only because `active_op` needs to be handed to
    /// `ui::dialogs::progress::subscription` by itself, without also
    /// borrowing the progress snapshot `App::subscription` doesn't touch).
    active_op_progress: Option<ui::dialogs::progress::Progress>,
    /// The conflict the active op is waiting on an answer for, if any —
    /// `App`'s half of the capacity-1 reply-channel pattern (CLAUDE.md; see
    /// `core::fs::ops`'s module docs).
    pending_conflict: Option<PendingConflict>,
    /// The same for a folder that meets a link. One op waits for one answer,
    /// so at most one of the two is set.
    pending_link_conflict: Option<PendingLinkConflict>,
    /// The Trash browser (Stage 9) — always constructed, like `sidebar`
    /// (not `Option`), so its list survives being switched away from and
    /// back to without reloading from scratch mid-transition. `files.
    /// toml`'s `confirm-empty-trash` knob is baked into it at construction,
    /// the same "config knob becomes fixed per-surface state" posture
    /// `DirectoryView::new` already takes for its own config-derived
    /// fields.
    trash_view: ui::trashview::TrashView,
    /// Whether the Trash browser is what's currently showing in place of
    /// the ordinary explorer body — set by `navigate_active` the moment
    /// the sidebar's Trash place (`core::places::trash_location()`) is
    /// clicked, cleared the moment any other place/mount is. `views`/
    /// `focused` (the tabs seam) are untouched either way: switching into
    /// Trash doesn't navigate the hidden `DirectoryView` anywhere, it's
    /// still pointed at whatever it was showing before, and switching back
    /// out shows exactly that again.
    trash_active: bool,
    /// The session undo stack (Stage 10) — a shared cache like
    /// `clipboard`/`op_ids`, never per-view (CLAUDE.md). See
    /// `core::fs::undo`'s module doc comment for exactly what's pushed and
    /// what's a dead end.
    undo_stack: undo::UndoStack,
    /// The undo toast currently fading in/showing/fading out in the ops
    /// strip, if any — `Self::push_undo` sets this every time it pushes
    /// onto `undo_stack`, so an offer is for the current top of the
    /// stack (see `undo::UndoStack::peek_label`'s own doc comment on why
    /// that invariant needs no extra bookkeeping to hold: undoing always
    /// pops *and* clears this together, in `Self::start_undo`).
    /// Once an undo is done it says what was undone instead, unless a newer
    /// offer is up.
    undo_toast: Option<ui::dialogs::undo_toast::Toast>,
    /// The ~512-handle LRU of decoded thumbnails (Stage 11) — a shared
    /// cache like `clipboard`/`undo_stack`, never per-view. See
    /// `core::thumbs::ThumbCache`'s own doc comment for why it's keyed by
    /// `(Location, mtime)` rather than `Location` alone.
    thumb_cache: core::thumbs::ThumbCache,
    /// The thumbnailer registry (Stage 11) — built once at startup, `Arc`'d
    /// so `Self::request_thumbnails` can clone it cheaply into each
    /// `Task::perform`'d generation.
    thumb_registry: Arc<core::thumbs::Registry>,
    /// Bounds concurrent thumbnail generation (Stage 11) — see
    /// `THUMB_MAX_CONCURRENT`'s doc comment.
    thumb_semaphore: Arc<tokio::sync::Semaphore>,
    /// `$XDG_CACHE_HOME/thumbnails` (or `~/.cache/thumbnails`), resolved
    /// once at startup — `None` when neither is derivable (no `$HOME`,
    /// e.g. a minimal CI sandbox), in which case thumbnails are still
    /// generated per-request but never persisted to disk (see
    /// `core::thumbs::generate_blocking`'s handling of a `None` cache
    /// root).
    thumb_cache_root: Option<PathBuf>,
    /// Locations with a generation request currently in flight (Stage 11),
    /// with the version being made — prevents `Self::request_thumbnails`
    /// from dispatching a second generation for the same file while the
    /// first hasn't come back yet (e.g. two `Scrolled` batches in a row
    /// both covering the same rows).
    /// Cleared the moment `Message::ThumbnailReady` lands, success or not.
    thumb_inflight: HashMap<Location, core::thumbs::FileStamp>,
    /// Locations known to have failed thumbnailing this session, keyed to
    /// the exact version that failed (Stage 11) — a file that changes gets
    /// a fresh attempt, but a file that fails repeatedly at the *same*
    /// version isn't retried on every scroll. Also holds a version that was
    /// gone by the time it was read.
    /// **Not** the spec's persistent `fail/` cache directory (see
    /// `core::thumbs`'s module doc comment's "Known gaps") — this resets
    /// every app restart.
    thumb_failed: HashMap<Location, core::thumbs::FileStamp>,
    /// Candidates whose *name* gave no thumbnailable type but whose content
    /// sniff is still pending; re-requested once `Message::SniffReady`
    /// lands (see `app/thumbs.rs`), so an extensionless image gets its
    /// thumbnail.
    thumb_awaiting_sniff: HashMap<Location, ui::dirview::ThumbCandidate>,
    /// `files.toml`'s `thumbnails` knob — `Self::request_thumbnails`'
    /// first gate, checked before any of the more granular ones.
    thumbnails_enabled: bool,
    /// `files.toml`'s `thumbnail-max-mb` knob, unconverted — passed to
    /// `core::thumbs::exceeds_max_size` at the point of use rather than
    /// pre-multiplied into bytes here, so that pure predicate stays the
    /// one place the MiB-to-bytes conversion happens.
    thumbnail_max_mb: u64,
    /// The properties dialog currently showing, if any (Stage 13) — mirrors
    /// `pending_conflict`'s split: the pure render-time snapshot
    /// (`ui::dialogs::properties::Properties`) bundled with the App-owned
    /// plumbing (`size_request`'s cancel handle) that module has no
    /// business holding itself.
    pending_properties: Option<PendingProperties>,
    /// Monotonic [`size::SizeRequestId`] allocator — one per `App`, the
    /// same "one shared counter, never per-view" posture as `op_ids`.
    size_ids: size::SizeIdSource,
    /// The connection manager for remote backends (Stage 14) — a shared
    /// cache like `mime_db`/`thumb_cache`, never per-view. Its pool is
    /// published globally at construction (`Self::new`'s
    /// `remote.install_global()` call) so `modules::resolve` can reach it
    /// from deep inside `core::fs::ops`/`ui::dirview` — see `core::
    /// remote`'s own module doc comment for the full reasoning.
    remote: remote::RemoteManager,
    /// Monotonic [`remote::ConnectId`] allocator — one per `App`, the same
    /// posture `op_ids`/`size_ids` already take.
    connect_ids: remote::ConnectIdSource,
    /// The connect dialog currently showing, if any (Stage 14) — mirrors
    /// `pending_properties`'s split: the pure render-time snapshot
    /// (`ui::dialogs::connect::Connect`) bundled with the App-owned
    /// plumbing (the in-flight `ConnectRequest` and the two prompt reply
    /// channels) that module has no business holding itself.
    pending_connect: Option<PendingConnect>,
    /// The parsed CLI invocation this process was launched with (Stage
    /// 15) — kept around (not just consumed at construction, like the
    /// rest of `Config`/`Cli` — see `Self::new`'s comment on `config`)
    /// purely to hand a clone to `integration::dbus::subscription` every
    /// frame as `Subscription::run_with`'s identity key. It never changes
    /// after `Self::new` sets it: if this process turns out to be a
    /// *second* instance, that subscription's worker forwards this exact
    /// value to the already-running primary and exits before `App` ever
    /// gets to do anything else with it.
    activation: cli::Cli,
    // --- features (alphabetical) ---
    /// Numbers the addresses opened, so only the latest one's look at the
    /// server is acted on.
    address_seq: u64,
    /// The bulk-rename dialog currently showing, if any. A modal: listed
    /// in [`App::keyboard_target`].
    pending_bulk_rename: Option<PendingBulkRename>,
    /// What the running undo takes back, for the notice once it has
    /// (`file_ops.rs`). One is enough: a second undo waits for the first.
    undoing: Option<core::fs::undo_told::Told>,
    /// The folder of a bulk rename, or of the undo of one, that the views
    /// have not been told is over (`bulk_rename.rs`).
    unfinished_batch: Option<Location>,
    /// `files.toml`'s `confirm-permanent-delete` knob.
    confirm_permanent_delete: bool,
    /// The permanent-delete question currently showing, if any, holding the
    /// items it asks about. A modal: listed in [`App::keyboard_target`].
    pending_delete: Option<ui::dialogs::confirm_delete::ConfirmDelete>,
    /// Keeps a D-Bus request from being accepted while the app ends
    /// (`integration::dbus`).
    dbus_gate: integration::dbus::Gate,
    /// Stops the listing the last D-Bus request (or the start itself) is
    /// waiting for, so it can't land after a newer request and move the
    /// view back (`app::dbus`).
    dbus_listing: iced::task::Handle,
    /// The failure notices in the footer band. Each persists until
    /// dismissed; see `ui::dialogs::error_notice` and `failures`.
    error_notice: ui::dialogs::error_notice::Slot,
    /// Undo, restore, renames and creates that are running
    /// (`file_work.rs`).
    file_work: file_work::FileWork,
    /// Each view's free-space reading for the status bar (`statusbar.rs`).
    free_space: statusbar::FreeSpace,
    /// The trash that removals and undo move items into, from [`Folders`].
    home_trash: Option<PathBuf>,
    /// Incident bookkeeping for failure notices (see `failures`).
    incidents: failures::Incidents,
    /// Where downloaded copies of server files are kept, from [`Folders`].
    open_copy_root: Option<PathBuf>,
    /// The download whose completion launches an app on a read-only copy,
    /// if one is in flight (`remote_open.rs`).
    pending_open: Option<remote_open::PendingOpen>,
    /// Remembered window size, last location and per-folder view
    /// settings (`session.rs`).
    session: session::Session,
    /// Files with a content-sniff head read in flight (`app::sniff`), so a
    /// second scroll batch does not queue a duplicate read.
    sniff_inflight: HashSet<Location>,
    /// The clipboard shared with other programs; `clipboard` is this app's
    /// own.
    system_clipboard: core::clipboard_interop::SystemClipboard,
    /// Files that are changing too fast to thumbnail, each waiting a while
    /// (`app/thumbs.rs`).
    thumb_held: HashMap<Location, thumbs::Hold>,
    /// Numbers the starts and the hold timers.
    thumb_serial: u64,
    /// When each file of the folder last had a generation started, so that
    /// those waiting longest go first.
    thumb_turns: HashMap<Location, u64>,
    /// Thumbnails wanted and not yet started, each with its mimetype. Only
    /// `THUMB_MAX_CONCURRENT` are started at a time, and each new batch from
    /// the view replaces the rest, so files scrolled away don't hold up the
    /// ones on screen (`app/thumbs.rs`).
    thumb_queue: VecDeque<(ui::dirview::ThumbCandidate, String)>,
    /// The folder `thumb_queue` and `thumb_awaiting_sniff` were filled for;
    /// both are emptied when the view moves elsewhere.
    thumb_folder: Option<Location>,
}

impl App {
    pub(crate) fn new(
        config: config::Config,
        args: cli::Cli,
        state: core::state::Store,
    ) -> (Self, Task<Message>) {
        Self::new_in(config, args, state, Folders::of_the_person())
    }

    /// [`Self::new`], with the person's folders given.
    fn new_in(
        config: config::Config,
        args: cli::Cli,
        state: core::state::Store,
        folders: Folders,
    ) -> (Self, Task<Message>) {
        let Folders {
            home,
            home_trash,
            user_dirs,
            bookmarks,
            apps,
            open_copies,
            thumbnails,
        } = folders;

        // The sidebar's place list (Stage 7): built once, the same
        // "walk it at startup, never again" posture `mime_db`/`apps_db`
        // already take below.
        let places = core::places::build(&home, &user_dirs, &bookmarks, &config.servers);

        let fallback = Location::local(home);

        // Most of `config` is consumed entirely here (view/sort/
        // show-hidden/actions defaults baked into the first
        // `DirectoryView` at construction, custom actions cloned onto it
        // too); `App` only keeps `terminal` back out as its own field
        // (Stage 6 — resolving "open in terminal"/`Terminal=true` apps
        // needs it after startup, not just at construction). A future
        // "new tab" action that needs the rest of these defaults would
        // resolve `Config::load` again or thread a clone through at that
        // point.
        //
        // Cloned *before* the `if let Some(select) = args.select { .. }`
        // below partially moves `args` apart (Stage 15): `Self::
        // activation` needs the whole, untouched `Cli` this process was
        // launched with, for `integration::dbus::subscription` to forward
        // if this turns out to be a second instance.
        let activation = args.clone();
        let mut session = session::Session::new(state, fallback.clone());
        // A server address asked for on the command line, opened once `App`
        // exists (it needs the connect dialog).
        let mut address = None;
        let options = config.view_options();
        let (mut view, task) = match args.start() {
            cli::Start::Select(select) => {
                ui::dirview::DirectoryView::open_select(select, fallback, &options)
            }
            cli::Start::Target(target) => {
                ui::dirview::DirectoryView::open_target(target, fallback, &options)
            }
            cli::Start::Address { location, reveal } => {
                let arrival = if reveal {
                    Arrival::Reveal
                } else {
                    Arrival::Open
                };
                address = Some((location, arrival));
                // Where the window waits, and stays if the server can't
                // be reached.
                ui::dirview::DirectoryView::open(fallback, &options)
            }
            cli::Start::LastSession => {
                // Nothing asked for: reopen where the last session ended.
                let start = match session.last_location() {
                    Some(last) => {
                        session.begin_restore(last.clone());
                        last
                    }
                    None => fallback,
                };
                ui::dirview::DirectoryView::open(start, &options)
            }
        };

        // The one-arm translation of the config vocabulary ("paper"/"ink")
        // into the theme's: Classic in one of its two modes.
        // `config::WindowSurface` exists precisely so `config.rs` never has
        // to import the theme crate; this is the single place the two
        // vocabularies meet.
        let mode = match config.surface {
            config::WindowSurface::Paper => Mode::Light,
            config::WindowSurface::Ink => Mode::Dark,
        };

        let mut view_ids = ViewIdSource::default();
        let view_id = view_ids.alloc();
        // Apply this folder's saved view settings to the first view.
        session.view_updated(view_id, &mut view);

        let mut trash_view = ui::trashview::TrashView::new(config.confirm_empty_trash);
        if let Some(dir) = &home_trash {
            trash_view = trash_view.with_home_trash(dir.clone());
        }

        let (task, dbus_listing) = task.abortable();
        let mut app = App {
            theme: Theme::classic(mode),
            views: vec![(view_id, view)],
            focused: view_id,
            view_ids,
            sidebar: ui::sidebar::Sidebar::new(places),
            mime_db: core::mime::MimeDb::new(),
            apps_db: apps,
            terminal: config.terminal.clone(),
            clipboard: ops::Clipboard::new(),
            op_ids: ops::OpIdSource::default(),
            active_op: None,
            active_op_had_conflict: false,
            active_op_progress: None,
            pending_conflict: None,
            pending_link_conflict: None,
            trash_view,
            trash_active: false,
            undo_stack: undo::UndoStack::new(),
            undo_toast: None,
            thumb_cache: core::thumbs::ThumbCache::new(THUMB_LRU_CAPACITY),
            thumb_registry: Arc::new(core::thumbs::Registry::with_defaults()),
            thumb_semaphore: Arc::new(tokio::sync::Semaphore::new(THUMB_MAX_CONCURRENT)),
            thumb_cache_root: thumbnails,
            thumb_inflight: HashMap::new(),
            thumb_failed: HashMap::new(),
            thumb_awaiting_sniff: HashMap::new(),
            thumbnails_enabled: config.thumbnails,
            thumbnail_max_mb: config.thumbnail_max_mb,
            pending_properties: None,
            size_ids: size::SizeIdSource::default(),
            remote: remote::RemoteManager::new(),
            connect_ids: remote::ConnectIdSource::default(),
            pending_connect: None,
            activation,
            // --- features (alphabetical) ---
            address_seq: 0,
            pending_bulk_rename: None,
            undoing: None,
            unfinished_batch: None,
            confirm_permanent_delete: config.confirm_permanent_delete,
            pending_delete: None,
            dbus_gate: integration::dbus::Gate::default(),
            dbus_listing,
            error_notice: ui::dialogs::error_notice::Slot::default(),
            file_work: file_work::FileWork::default(),
            free_space: statusbar::FreeSpace::default(),
            home_trash,
            incidents: failures::Incidents::default(),
            open_copy_root: open_copies.clone(),
            pending_open: None,
            session,
            sniff_inflight: HashSet::new(),
            system_clipboard: file_ops::system_clipboard(),
            thumb_held: HashMap::new(),
            thumb_serial: 0,
            thumb_turns: HashMap::new(),
            thumb_queue: VecDeque::new(),
            thumb_folder: None,
        };
        // Stage 14: publish this `App`'s `RemoteManager` pool for
        // `modules::resolve` to reach — see that function's own doc
        // comment and `core::remote`'s module docs for why this is safe
        // (single-instance app) and why it happens exactly once, here.
        app.remote.install_global();
        let connect_task = match address {
            Some((location, arrival)) => app.open_address(location, arrival),
            None => Task::none(),
        };
        (
            app,
            Task::batch([
                directory_task(view_id, task),
                connect_task,
                remote_open::startup_sweep(open_copies),
            ]),
        )
    }

    pub(crate) fn update(&mut self, message: Message) -> Task<Message> {
        // Before the message, so that it acts on names that are free again.
        let ended = self.end_lost_batch();
        let task = Task::batch([ended, self.dispatch(message)]);
        // The one place every change of folder passes, however it was asked
        // for and whether or not the new folder has anything to thumbnail.
        self.forget_left_folder();
        self.forget_idle_holds();
        match self.report_unshown() {
            Some(scroll) => Task::batch([task, scroll]),
            None => task,
        }
    }

    /// The message match `update` wraps.
    fn dispatch(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Window(event) => {
                // The header's close button: flush session state first.
                if matches!(event, ui::window::Event::Close) {
                    self.session_flush();
                    return self.leave(None);
                }
                ui::window::update(event)
            }
            Message::Explorer(ui::explorer::Message::Sidebar(inner)) => {
                let new_mounts = matches!(inner, ui::sidebar::Message::MountsUpdated(_));
                match self.sidebar.update(inner) {
                    None if new_mounts => trash_task(
                        self.trash_view
                            .set_disks(self.sidebar.mounts(), self.trash_active),
                    ),
                    Some(ui::sidebar::Event::OpenDirectory(location)) => {
                        self.navigate_active(location)
                    }
                    Some(ui::sidebar::Event::ConnectRequested) => {
                        self.open_connect_dialog(None, false)
                    }
                    None => Task::none(),
                }
            }
            Message::Explorer(ui::explorer::Message::Directory(id, inner)) => {
                self.update_view(id, inner)
            }
            Message::Keyboard(event) => match self.key_route(&event) {
                // Checked here as well as in `subscription`: an event
                // already queued when a modal opened must not slip through.
                KeyRoute::View => {
                    self.update_view(self.focused, ui::dirview::Message::Keyboard(event))
                }
                KeyRoute::ConfirmDelete(answer) => self.handle_confirm_delete(answer),
                KeyRoute::DismissNotice => {
                    self.error_notice.dismiss_newest();
                    Task::none()
                }
                KeyRoute::CloseDialog(dialog) => self.close_dialog(dialog),
                KeyRoute::Drop => Task::none(),
            },
            Message::OpEvent(event) => {
                // A finished or cancelled operation changed what is free.
                let ended = statusbar::op_event_ends_op(&event);
                // Noted now: the handling lets go of the request.
                let changed = self.active_op.as_ref().filter(|_| ended).map(|request| {
                    let had_conflict = std::mem::take(&mut self.active_op_had_conflict);
                    reread::Changed::by_op(request, had_conflict)
                });
                let task = self.handle_op_event(event);
                if ended {
                    let changed = changed.unwrap_or_default();
                    let listing = self.read_again(&changed, &[]);
                    Task::batch([task, self.refresh_all_free_space(), listing])
                } else {
                    task
                }
            }
            Message::Progress(ui::dialogs::progress::Message::CancelRequested) => {
                if let Some(request) = &self.active_op {
                    request.request_cancel();
                }
                Task::none()
            }
            Message::LinkConflict(message) => {
                self.handle_link_conflict(message);
                Task::none()
            }
            Message::Conflict(ui::dialogs::conflict::Message::ChoiceSelected(choice)) => {
                self.answer_conflict(choice);
                Task::none()
            }
            Message::Conflict(ui::dialogs::conflict::Message::ApplyToAllToggled(value)) => {
                if let Some(pending) = self.pending_conflict.as_mut() {
                    pending.apply_to_all = value;
                }
                Task::none()
            }
            Message::Noop => Task::none(),
            Message::Trash(inner) => self.handle_trash_message(inner),
            Message::UndoToast(ui::dialogs::undo_toast::Message::UndoClicked) => self.start_undo(),
            Message::UndoToast(ui::dialogs::undo_toast::Message::Tick) => {
                if let Some(toast) = &self.undo_toast
                    && toast.expired(&self.theme, std::time::Instant::now())
                {
                    self.undo_toast = None;
                }
                Task::none()
            }
            Message::ForeignPasteReady(foreign, dest_dir) => self.paste_foreign(foreign, dest_dir),
            Message::ThumbnailReady(location, stamp, made) => {
                self.handle_thumbnail_ready(location, stamp, made)
            }
            Message::Properties(ui::dialogs::properties::Message::CloseRequested) => {
                self.close_properties();
                Task::none()
            }
            Message::SizeEvent(event) => self.handle_size_event(event),
            Message::Connect(inner) => self.handle_connect_message(inner),
            Message::ConnectEvent(id, event) => self.handle_connect_event(id, event),
            Message::Dbus(event) => {
                self.dbus_gate.delivered();
                self.handle_dbus_event(event)
            }
            Message::DbusPropertiesResolved(items, failures) => {
                self.report_new(core::failure::Operation::Show, failures);
                self.open_properties(items)
            }
            // --- features (alphabetical) ---
            Message::AddressProbed(seq, from, location, is_file) => {
                self.handle_address_probed(seq, from, location, is_file)
            }
            Message::BulkRename(inner) => self.handle_bulk_rename_message(inner),
            Message::BulkRenameDone(incident, dir, report) => {
                self.handle_bulk_rename_done(incident, dir, report)
            }
            Message::ConfirmDelete(inner) => self.handle_confirm_delete(inner),
            Message::CutChecked(serial, held, dest_dir) => {
                self.handle_cut_checked(serial, held, dest_dir)
            }
            Message::ErrorNotice(inner) => self.handle_error_notice(inner),
            Message::FileWorkEnded(held, result) => self.handle_file_work_ended(held, *result),
            Message::FreeSpace(id, location, result) => self.on_free_space(id, location, result),
            Message::RemoteOpen(inner) => self.handle_remote_open(inner),
            Message::Retired(window, true) => dbus::close_window(window),
            Message::Retired(_, false) => Task::none(),
            Message::ServiceRequestOverdue => Task::none(),
            Message::Session(inner) => self.handle_session_message(inner),
            Message::SniffReady(outcomes) => self.handle_sniff_ready(outcomes),
            Message::ThumbnailHoldOver(location, serial) => {
                self.handle_thumbnail_hold_over(location, serial)
            }
            Message::UndoFinished(incident, applied) => {
                self.handle_undo_finished(incident, *applied)
            }
            Message::UndoIdentified(id, identities) => {
                self.undo_stack.record(id, identities);
                Task::none()
            }
        }
    }

    /// Delivers `message` to the view with id `id` and acts on whatever
    /// `Event` it bubbles. A view that has since closed is simply not
    /// found, and the message is dropped — late async results (a listing)
    /// for a closed view are expected, not an error. The result of something
    /// that changed files still has to be recorded or reported.
    fn update_view(&mut self, id: ViewId, message: ui::dirview::Message) -> Task<Message> {
        let covered = self.keyboard_target() != KeyboardTarget::FocusedView;
        let Some(view) = ui::explorer::find_mut(&mut self.views, id) else {
            return match ui::dirview::event_without_view(message) {
                Some(event) => self.handle_directory_event(id, event),
                None => Task::none(),
            };
        };
        // A New Folder reply can land while the permanent-delete question is
        // up. The new entry is listed, but its rename box must not take the
        // keyboard from the question.
        if self.pending_delete.is_some() {
            view.drop_pending_rename();
        }
        view.set_covered(covered);
        let epoch_before = view.refresh_epoch();
        let (task, event) = view.update(message);
        // A listing or watch batch landed: the free space may have changed.
        let refreshed = view.refresh_epoch() != epoch_before;
        // A view-mode or sort change (or back/forward) is a session event.
        let session_task = self.session_view_updated(id);
        let free_space_task = self.free_space_after_view_update(id, refreshed);
        let mut tasks = vec![directory_task(id, task), session_task, free_space_task];
        if let Some(event) = event {
            tasks.push(self.handle_directory_event(id, event));
        }
        Task::batch(tasks)
    }

    /// The single routing decision for raw key events: who gets them?
    ///
    /// Every App-level modal must be listed here (conflict, properties,
    /// connect, bulk rename, the permanent-delete question). A new dialog
    /// that is not added lets keys (Delete, Ctrl+Z, ...) fall through to the directory
    /// behind its scrim. Popovers (overflow menu, Open with) are NOT listed:
    /// they live inside the focused `DirectoryView`, whose `handle_keyboard`
    /// swallows every key but Esc (which closes them) while one is open.
    /// The empty-trash confirm is inline in the Trash view, covered by
    /// `trash_active`. A modal dialog that can be cancelled takes only Esc
    /// (`Dialog`); the permanent-delete question has keys of its own
    /// (`ConfirmDelete`).
    pub(crate) fn keyboard_target(&self) -> KeyboardTarget {
        // First, because it is drawn above everything else.
        if self.pending_delete.is_some() {
            return KeyboardTarget::ConfirmDelete;
        }
        // Then the other dialogs, the one drawn highest first
        // (`App::view`).
        if self.pending_bulk_rename.is_some() {
            KeyboardTarget::Dialog(Dialog::BulkRename)
        } else if self.pending_conflict.is_some() || self.pending_link_conflict.is_some() {
            // It has to be answered, so Esc doesn't close it.
            KeyboardTarget::Nobody
        } else if self.pending_connect.is_some() {
            KeyboardTarget::Dialog(Dialog::Connect)
        } else if self.pending_properties.is_some() {
            KeyboardTarget::Dialog(Dialog::Properties)
        } else if self.trash_active {
            if self.error_notice.is_showing() {
                KeyboardTarget::NoticeOnly
            } else {
                KeyboardTarget::Nobody
            }
        } else {
            KeyboardTarget::FocusedView
        }
    }

    /// Where one key event goes: [`Self::keyboard_target`] first, then the
    /// Esc rule for the error notice. This and `keyboard_target` are the
    /// only places key routing is decided.
    ///
    /// - The permanent-delete question is open: its own keys go to it
    ///   (`ui::dialogs::confirm_delete::key_message`), the view hears only
    ///   that a modifier changed, and the rest is dropped.
    /// - A dialog that can be cancelled (properties, connect, bulk rename) is
    ///   on top: only a bare Esc, which cancels it. A conflict has to
    ///   be answered, so it gets nothing. Nothing reaches behind a modal.
    /// - The Trash view is up: only a bare Esc, and only to dismiss the
    ///   notice (`KeyboardTarget::NoticeOnly`). Every other key is dropped.
    /// - Otherwise the focused view gets the key, except a bare Esc while a
    ///   notice is showing and the view has nothing of its own for Esc to
    ///   close (menu, Open with, rename, path editor): that one dismisses
    ///   the newest notice. So with a popover open, the first Esc closes the
    ///   popover and the second dismisses the notice. Holding Esc down does
    ///   not count as more presses, here or on a dialog.
    pub(crate) fn key_route(&self, event: &keyboard::Event) -> KeyRoute {
        let escape = failures::is_bare_escape(event);
        match self.keyboard_target() {
            // The view still has to see modifiers change: it tracks them for
            // clicks, and the Shift of Shift+Delete is let go of while the
            // question is up.
            KeyboardTarget::ConfirmDelete => match event {
                keyboard::Event::ModifiersChanged(_) => KeyRoute::View,
                _ => ui::dialogs::confirm_delete::key_message(event)
                    .map_or(KeyRoute::Drop, KeyRoute::ConfirmDelete),
            },
            KeyboardTarget::Nobody => KeyRoute::Drop,
            // Holding Esc down is one press: it must not go on to close
            // what was under the thing it just closed.
            _ if escape && is_repeat(event) => KeyRoute::Drop,
            KeyboardTarget::Dialog(dialog) if escape => KeyRoute::CloseDialog(dialog),
            KeyboardTarget::Dialog(_) => KeyRoute::Drop,
            KeyboardTarget::NoticeOnly if escape => failures::escape_route(event),
            KeyboardTarget::NoticeOnly => KeyRoute::Drop,
            KeyboardTarget::FocusedView => {
                let view_owns_escape = self.focused_view().is_some_and(|v| v.owns_escape());
                if escape && self.error_notice.is_showing() && !view_owns_escape {
                    failures::escape_route(event)
                } else {
                    KeyRoute::View
                }
            }
        }
    }

    fn focused_view(&self) -> Option<&ui::dirview::DirectoryView> {
        ui::explorer::find(&self.views, self.focused)
    }

    /// Carries out an app-level keymap action (`keymap::Action::App`),
    /// bubbled up from a view as `dirview::Event::App`.
    ///
    /// `AppAction` has no variants yet, so this `match` has no arms: the
    /// compiler knows no value of the type can exist and accepts the empty
    /// match as complete. Each feature that adds an `AppAction` variant
    /// adds its arm here, under the marker.
    pub(super) fn handle_app_action(&mut self, action: AppAction) -> Task<Message> {
        match action {
            // --- features (alphabetical) ---
        }
    }

    pub(crate) fn theme(&self) -> iced::Theme {
        midgard::to_iced_theme(&self.theme, Chrome::Window)
    }

    pub(crate) fn style(&self, theme: &iced::Theme) -> iced::theme::Style {
        midgard::chrome::transparent_clear(theme)
    }
}

/// `(ViewId, dirview::Message) -> Message`: the message for view `id`,
/// nested two enums deep. Takes its two parts as one tuple because that is
/// the item type `Subscription::with` produces — see `App::subscription`,
/// which passes this function itself (not a closure) to
/// `Subscription::map`.
fn directory_message((id, inner): (ViewId, ui::dirview::Message)) -> Message {
    Message::Explorer(ui::explorer::Message::Directory(id, inner))
}

/// Wraps a `Task<dirview::Message>` from view `id` into `Task<Message>`,
/// so its result comes back addressed to that same view. Unlike
/// `Subscription::map`, `Task::map` accepts a capturing closure; `move`
/// copies `id` into it.
fn directory_task(id: ViewId, task: Task<ui::dirview::Message>) -> Task<Message> {
    task.map(move |inner| directory_message((id, inner)))
}

/// `Task<ui::trashview::Message> -> Task<Message>`, the `ui::trashview`
/// counterpart to `directory_task` above.
fn trash_task(task: Task<ui::trashview::Message>) -> Task<Message> {
    task.map(Message::Trash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use skidbladnir::core::fs::move_record::MoveRecord;

    fn app() -> App {
        App::new(
            config::Config::default(),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0
    }

    /// Opens the copy-conflict prompt the way a running op does.
    fn open_conflict(app: &mut App) {
        let (reply, _rx) = futures::channel::mpsc::channel(1);
        let loc = Location::local(PathBuf::from("/nonexistent"));
        let _ = app.handle_op_event(ops::OpEvent::Conflict {
            conflict: ops::Conflict {
                source: loc.clone(),
                dest: loc,
            },
            reply,
        });
    }

    fn key(named: keyboard::key::Named, modifiers: keyboard::Modifiers) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(named),
            modified_key: keyboard::Key::Named(named),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        }
    }

    fn esc() -> keyboard::Event {
        key(keyboard::key::Named::Escape, keyboard::Modifiers::empty())
    }

    /// Puts a notice on screen the way a failed action would.
    fn show_notice(app: &mut App) {
        let failure = core::failure::Failure::new(
            "a.txt",
            core::vfs::VfsError::PermissionDenied {
                location: "a.txt".to_owned(),
            },
        );
        app.report_new(core::failure::Operation::Open, vec![failure]);
        assert!(app.error_notice.is_showing());
    }

    #[test]
    fn esc_dismisses_a_notice_when_the_view_has_nothing_to_close() {
        let mut app = app();
        show_notice(&mut app);
        assert_eq!(app.key_route(&esc()), KeyRoute::DismissNotice);
    }

    #[test]
    fn esc_goes_to_the_view_when_there_is_no_notice() {
        assert_eq!(app().key_route(&esc()), KeyRoute::View);
    }

    #[test]
    fn other_keys_and_modified_esc_still_reach_the_view_under_a_notice() {
        let mut app = app();
        show_notice(&mut app);
        let delete = key(keyboard::key::Named::Delete, keyboard::Modifiers::empty());
        assert_eq!(app.key_route(&delete), KeyRoute::View);
        let shift_esc = key(keyboard::key::Named::Escape, keyboard::Modifiers::SHIFT);
        assert_eq!(app.key_route(&shift_esc), KeyRoute::View);
    }

    #[test]
    fn esc_dismisses_a_notice_shown_over_the_trash_view_and_nothing_else_does() {
        let mut app = app();
        app.trash_active = true;
        show_notice(&mut app);
        assert_eq!(app.keyboard_target(), KeyboardTarget::NoticeOnly);
        assert_eq!(app.key_route(&esc()), KeyRoute::DismissNotice);
        let delete = key(keyboard::key::Named::Delete, keyboard::Modifiers::empty());
        assert_eq!(app.key_route(&delete), KeyRoute::Drop);
        let ctrl_esc = key(keyboard::key::Named::Escape, keyboard::Modifiers::CTRL);
        assert_eq!(app.key_route(&ctrl_esc), KeyRoute::Drop);
    }

    #[test]
    fn a_modal_keeps_esc_from_reaching_anything() {
        let mut app = app();
        show_notice(&mut app);
        open_conflict(&mut app);
        assert_eq!(app.key_route(&esc()), KeyRoute::Drop);
        // Also over the Trash view.
        app.trash_active = true;
        assert_eq!(app.key_route(&esc()), KeyRoute::Drop);
    }

    #[test]
    fn esc_closes_the_views_own_popup_first_then_the_notice() {
        let mut app = app();
        show_notice(&mut app);
        // Opens the path editor in the focused view (Ctrl+L's effect).
        let focused = app.focused;
        let ctrl_l = keyboard::Event::KeyPressed {
            key: keyboard::Key::Character("l".into()),
            modified_key: keyboard::Key::Character("l".into()),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL,
            text: None,
            repeat: false,
        };
        let _ = app.update_view(focused, ui::dirview::Message::Keyboard(ctrl_l));
        assert!(app.focused_view().is_some_and(|v| v.owns_escape()));
        assert_eq!(app.key_route(&esc()), KeyRoute::View);
        // The view handles that Esc by closing the editor.
        let _ = app.update_view(focused, ui::dirview::Message::Keyboard(esc()));
        assert!(app.focused_view().is_some_and(|v| !v.owns_escape()));
        assert_eq!(app.key_route(&esc()), KeyRoute::DismissNotice);
    }

    fn denied() -> core::vfs::VfsError {
        core::vfs::VfsError::PermissionDenied {
            location: "x".to_owned(),
        }
    }

    /// What is on screen, newest first: each notice's incident and count.
    fn showing(app: &App) -> Vec<(core::failure::Incident, usize)> {
        app.error_notice
            .notices()
            .map(|notice| (notice.incident(), notice.total()))
            .collect()
    }

    #[test]
    fn two_failed_trash_requests_are_two_notices_not_one_count() {
        use ui::trashview::Message as Trash;
        let mut app = app();
        let first = core::failure::Incident::mint();
        let second = core::failure::Incident::mint();
        // The second request's failure lands first, then the first's late
        // one: neither hides the other, and they don't read "2 items ...".
        app.report_trash_failure(&Trash::RestoreResult(second, "b".into(), Err(denied())));
        app.report_trash_failure(&Trash::RestoreResult(first, "a".into(), Err(denied())));
        assert_eq!(showing(&app), [(first, 1), (second, 1)]);
    }

    #[test]
    fn a_restore_or_undo_blocked_by_a_taken_name_says_so() {
        use ui::trashview::Message as Trash;
        let taken = core::vfs::VfsError::AlreadyExists {
            location: "/home/a.txt".to_owned(),
        };
        let mut app = app();
        let incident = core::failure::Incident::mint();
        app.report_trash_failure(&Trash::RestoreResult(
            incident,
            "a.txt".into(),
            Err(taken.clone()),
        ));
        assert_eq!(
            app.error_notice
                .notice()
                .expect("a notice")
                .summary()
                .headline,
            "Couldn't restore “a.txt” from the trash: something with that name already exists."
        );
        let incident = core::failure::Incident::mint();
        let applied = undo::Applied {
            log: None,
            result: Err(taken.to_string()),
            retry: None,
            unsettled: Vec::new(),
            partly: false,
            made_again: Vec::new(),
            bulk_rename: None,
            trashed: None,
            renamed: Vec::new(),
        };
        let _ = app.handle_undo_finished(incident, applied);
        assert_eq!(
            app.error_notice
                .notice()
                .expect("a notice")
                .summary()
                .headline,
            "Couldn't undo that: /home/a.txt already exists."
        );
        let applied = undo::Applied {
            log: None,
            result: Err(taken.to_string()),
            retry: None,
            unsettled: Vec::new(),
            partly: true,
            made_again: Vec::new(),
            bulk_rename: None,
            trashed: None,
            renamed: Vec::new(),
        };
        let _ = app.handle_undo_finished(core::failure::Incident::mint(), applied);
        assert_eq!(
            app.error_notice
                .notice()
                .expect("a notice")
                .summary()
                .headline,
            "That was undone only in part: /home/a.txt already exists."
        );
    }

    #[test]
    fn a_failed_empty_reports_under_its_own_incident() {
        use ui::trashview::Message as Trash;
        let mut app = app();
        let restore = core::failure::Incident::mint();
        let empty = core::failure::Incident::mint();
        app.report_trash_failure(&Trash::RestoreResult(restore, "a".into(), Err(denied())));
        app.report_trash_failure(&Trash::EmptyResult(empty, Err(denied())));
        let notice = app.error_notice.notice().expect("a notice");
        assert_eq!(notice.operation(), core::failure::Operation::EmptyTrash);
        assert_eq!(showing(&app), [(empty, 1), (restore, 1)]);
    }

    #[test]
    fn items_that_emptying_could_not_delete_are_named_in_one_notice() {
        use super::core::fs::trash::Undeleted;
        use ui::trashview::Message as Trash;
        let undeleted = |name: &str| Undeleted {
            name: name.into(),
            error: denied(),
        };
        let mut app = app();
        let incident = core::failure::Incident::mint();
        let _ = app.update(Message::Trash(Trash::EmptyResult(incident, Ok(Vec::new()))));
        assert!(!app.error_notice.is_showing(), "everything was deleted");

        let _ = app.update(Message::Trash(Trash::EmptyResult(
            incident,
            Ok(vec![undeleted("a"), undeleted("b")]),
        )));
        let summary = app.error_notice.notice().expect("a notice").summary();
        assert_eq!(showing(&app), [(incident, 2)]);
        assert_eq!(summary.headline, "2 items couldn't be deleted");
        assert_eq!(
            summary.details[0],
            "Couldn't delete “a”: permission denied."
        );
    }

    #[test]
    fn a_cancel_beside_errors_is_said_and_offers_no_undo() {
        let (a, b) = (
            Location::local("/nonexistent/a"),
            Location::local("/nonexistent/b"),
        );
        for (kind, said) in [
            (ops::OpKind::Copy, "You cancelled the copy."),
            (ops::OpKind::Move, "You cancelled the move."),
            (ops::OpKind::Delete, "You cancelled the delete."),
            (ops::OpKind::Trash, "You cancelled moving to the trash."),
        ] {
            let mut app = app();
            let sources = vec![a.clone(), b.clone()];
            if matches!(kind, ops::OpKind::Copy | ops::OpKind::Move) {
                let _ = app.submit_paste_op(kind, sources, Location::local("/nonexistent/to"));
            } else {
                app.submit_removal(kind, sources);
            }
            app.active_op.as_ref().expect("an op").request_cancel();
            let err = core::vfs::VfsError::PermissionDenied {
                location: a.to_string(),
            };
            let _ = app.handle_op_event(ops::OpEvent::CancelledWithErrors);
            let _ = app.handle_op_event(ops::OpEvent::Finished {
                errors: vec![(a.clone(), err)],
                omitted: 0,
            });
            let lines: Vec<&str> = app
                .error_notice
                .notices()
                .map(|notice| notice.summary().headline.as_str())
                .collect();
            // The failure on top, the cancel under it.
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert!(lines[0].contains("“a”"), "{lines:?}");
            assert!(lines[1].starts_with(said), "{lines:?}");
            if matches!(kind, ops::OpKind::Copy | ops::OpKind::Move) {
                assert!(lines[1].contains("“to”"), "{lines:?}");
            }
            // Nothing says whether `b` was reached before the cancel.
            assert!(app.undo_stack.is_empty(), "{kind:?}");
        }
    }

    #[test]
    fn the_strip_enters_and_leaves_the_removal_of_the_originals() {
        let mut app = app();
        let _ = app.submit_paste_op(
            ops::OpKind::Move,
            vec![Location::local("/nonexistent/a")],
            Location::local("/nonexistent/to"),
        );
        let _ = app.handle_op_event(ops::OpEvent::Started {
            files_total: 1,
            bytes_total: 1,
        });
        let removing = |app: &App| app.active_op_progress.as_ref().expect("a strip").removing;
        for end in [
            ops::OpEvent::Progress {
                files_done: 1,
                bytes_done: 1,
            },
            ops::OpEvent::FileStarted { name: "b".into() },
        ] {
            let _ = app.handle_op_event(ops::OpEvent::Removing {
                done: 1,
                total: 3,
                more: true,
            });
            assert_eq!(removing(&app), Some((1, 3, true)));
            let _ = app.handle_op_event(end);
            assert_eq!(removing(&app), None);
        }
    }

    #[test]
    fn an_item_too_deep_to_empty_is_said_to_be_restorable() {
        use super::core::fs::trash::Undeleted;
        use ui::trashview::Message as Trash;
        let mut app = app();
        let incident = core::failure::Incident::mint();
        let deep = Undeleted {
            name: "deep".into(),
            error: super::core::vfs::VfsError::TooDeep,
        };
        let emptied = Trash::EmptyResult(incident, Ok(vec![deep]));
        let _ = app.update(Message::Trash(emptied));
        let summary = app.error_notice.notice().expect("a notice").summary();
        assert_eq!(
            summary.headline,
            "Couldn't delete “deep”: its folders are nested too deeply, so it can be \
             restored but not emptied from this app."
        );
    }

    #[test]
    fn each_press_of_esc_dismisses_one_notice_and_holding_it_no_more() {
        for trash_active in [false, true] {
            let mut app = app();
            app.trash_active = trash_active;
            show_notice(&mut app);
            show_notice(&mut app);
            let _ = app.update(Message::Keyboard(esc()));
            assert_eq!(showing(&app).len(), 1);
            let mut held = esc();
            if let keyboard::Event::KeyPressed { repeat, .. } = &mut held {
                *repeat = true;
            }
            let _ = app.update(Message::Keyboard(held));
            assert_eq!(showing(&app).len(), 1, "holding Esc is one press");
            let _ = app.update(Message::Keyboard(esc()));
            assert!(!app.error_notice.is_showing());
        }
    }

    #[test]
    fn each_op_keeps_its_own_incident() {
        let mut incidents = failures::Incidents::default();
        let mut ids = ops::OpIdSource::default();
        let (a, b) = (ids.alloc(), ids.alloc());
        incidents.begin_op(a);
        incidents.begin_op(b);
        let first = incidents.end_op(Some(a));
        let second = incidents.end_op(Some(b));
        assert!(first < second);
        // Ending an unknown op still yields a usable (newer) incident.
        assert!(incidents.end_op(Some(a)) > second);
    }

    #[test]
    fn a_notice_survives_navigation() {
        let mut app = app();
        show_notice(&mut app);
        let _ = app.navigate_active(Location::local(PathBuf::from("/nonexistent")));
        assert!(app.error_notice.is_showing());
    }

    #[test]
    fn keys_reach_the_view_when_nothing_is_open() {
        assert_eq!(app().keyboard_target(), KeyboardTarget::FocusedView);
    }

    #[test]
    fn conflict_dialog_takes_keys_away_from_the_view() {
        let mut app = app();
        open_conflict(&mut app);
        assert_eq!(app.keyboard_target(), KeyboardTarget::Nobody);
    }

    #[test]
    fn trash_view_takes_keys_away_from_the_view() {
        let mut app = app();
        app.trash_active = true;
        assert_eq!(app.keyboard_target(), KeyboardTarget::Nobody);
    }

    #[test]
    fn properties_dialog_takes_keys_away_from_the_view() {
        let mut app = app();
        app.pending_properties = Some(PendingProperties {
            properties: ui::dialogs::properties::Properties::new(
                Vec::new(),
                core::vfs::Caps::empty(),
            ),
            size_request: None,
        });
        assert_eq!(
            app.keyboard_target(),
            KeyboardTarget::Dialog(Dialog::Properties)
        );
    }

    #[test]
    fn connect_dialog_takes_keys_away_from_the_view() {
        let mut app = app();
        let _ = app.open_connect_dialog(None, false);
        assert_eq!(
            app.keyboard_target(),
            KeyboardTarget::Dialog(Dialog::Connect)
        );
    }

    fn bulk_request() -> ui::dirview::BulkRenameRequest {
        ui::dirview::BulkRenameRequest {
            dir: Location::local("/tmp"),
            selected: vec!["a".into(), "b".into()],
            others: Vec::new(),
        }
    }

    #[test]
    fn bulk_rename_dialog_takes_keys_away_from_the_view() {
        let mut app = app();
        assert_eq!(app.keyboard_target(), KeyboardTarget::FocusedView);
        let _ = app.open_bulk_rename(bulk_request());
        assert_eq!(
            app.keyboard_target(),
            KeyboardTarget::Dialog(Dialog::BulkRename)
        );
        // Cancel closes it and the view gets its keys back.
        let _ = app.handle_bulk_rename_message(ui::dialogs::bulk_rename::Message::CancelRequested);
        assert_eq!(app.keyboard_target(), KeyboardTarget::FocusedView);
    }

    #[test]
    fn a_second_bulk_rename_is_refused_while_one_is_running() {
        let mut app = app();
        let running = test_support::other_work(&mut app);
        let _ = app.open_bulk_rename(bulk_request());
        assert!(app.pending_bulk_rename.is_none());
        assert!(app.error_notice.is_showing());
        // And a paste is refused while the batch runs.
        let _ = app.submit_paste_op(
            ops::OpKind::Copy,
            vec![Location::local("/tmp/a")],
            Location::local("/tmp"),
        );
        assert!(app.active_op.is_none());
        // Once the batch is gone nothing is in the way.
        drop(running);
        assert!(!app.file_work_busy());
    }

    #[test]
    fn a_delete_is_refused_with_a_notice_while_a_bulk_rename_is_running() {
        for mode in [
            ui::dirview::DeleteMode::ToTrash,
            ui::dirview::DeleteMode::Permanent,
        ] {
            let mut app = app();
            let running = test_support::other_work(&mut app);
            // Nothing runs the op here: only the request would be recorded.
            let _ = app.start_delete(vec![Location::local("/nonexistent/a")], mode);
            assert!(app.active_op.is_none(), "no delete starts mid-batch");
            assert!(app.error_notice.is_showing(), "and it says why");

            // Once the batch is done the same request is accepted.
            drop(running);
            let _ = app.start_delete(vec![Location::local("/nonexistent/a")], mode);
            confirm_if_asked(&mut app);
            assert!(app.active_op.is_some_and(|request| request.is_removal()));
        }
    }

    /// Answers "delete" to the permanent-delete question if it is showing
    /// (`app::confirm_delete` tests when it is).
    fn confirm_if_asked(app: &mut App) {
        let _ = app.update(Message::ConfirmDelete(
            ui::dialogs::confirm_delete::Message::DeleteRequested,
        ));
    }

    /// A delete op the app believes is running (nothing executes it).
    fn running_delete(app: &mut App) -> ops::OpId {
        let id = app.op_ids.alloc();
        app.active_op = Some(ops::OpRequest::removal(
            id,
            ops::OpKind::Delete,
            vec![Location::local("/nonexistent/busy")],
        ));
        id
    }

    #[test]
    fn start_delete_trashes_or_deletes_exactly_as_asked() {
        // Getting this backwards would delete for good on a plain Delete.
        for (mode, expected) in [
            (ui::dirview::DeleteMode::ToTrash, ops::OpKind::Trash),
            (ui::dirview::DeleteMode::Permanent, ops::OpKind::Delete),
        ] {
            let mut app = app();
            let sources = vec![Location::local("/nonexistent/a")];
            let _ = app.start_delete(sources.clone(), mode);
            confirm_if_asked(&mut app);
            let request = app.active_op.as_ref().expect("an op was submitted");
            assert_eq!(request.kind, expected, "for {mode:?}");
            assert_eq!(request.sources, sources);
        }
    }

    #[test]
    fn a_delete_is_refused_with_a_notice_while_another_op_is_running() {
        for mode in [
            ui::dirview::DeleteMode::ToTrash,
            ui::dirview::DeleteMode::Permanent,
        ] {
            let mut app = app();
            let running = running_delete(&mut app);
            let _ = app.start_delete(vec![Location::local("/nonexistent/a")], mode);
            assert_eq!(
                app.active_op.as_ref().map(|request| request.id),
                Some(running),
                "the running op is not replaced"
            );
            assert!(app.error_notice.is_showing(), "and it says why");
        }
    }

    /// Undoing while a delete runs could put files into the very folder
    /// being deleted. Every way to ask for an undo has to refuse.
    #[test]
    fn undo_waits_for_a_running_op_and_keeps_its_entry() {
        let entry = undo::UndoEntry::Move(MoveRecord::of_renames([(
            Location::local("/nonexistent/busy/a"),
            Location::local("/nonexistent/a"),
        )]));
        type Ask = fn(&mut App);
        let asks: [(&str, Ask); 2] = [
            ("the keyboard shortcut", |app| {
                let id = app.focused;
                let _ = app.handle_directory_event(id, ui::dirview::Event::UndoRequested);
            }),
            ("the toast's button", |app| {
                let _ = app.update(Message::UndoToast(
                    ui::dialogs::undo_toast::Message::UndoClicked,
                ));
            }),
        ];
        for (name, ask) in asks {
            let mut app = app();
            let _ = app.push_undo(entry.clone());
            running_delete(&mut app);
            ask(&mut app);
            let notice = app.error_notice.notice().expect("a busy notice");
            assert_eq!(notice.operation(), core::failure::Operation::Undo);
            assert_eq!(
                app.undo_stack.pop().as_ref(),
                Some(&entry),
                "{name}: the entry must stay on the stack"
            );
        }
    }

    #[test]
    fn undo_with_nothing_to_undo_is_silent_even_while_an_op_runs() {
        let mut app = app();
        running_delete(&mut app);
        let _ = app.start_undo();
        assert!(!app.error_notice.is_showing());
    }

    /// The engine's real `Trashed` events, fed to the app: each must become
    /// an undo entry that names, and restores, its own item.
    #[tokio::test]
    async fn trashed_events_become_undo_entries_that_restore_their_item() {
        use iced::futures::StreamExt;

        let root = std::env::temp_dir().join(format!(
            "skidbladnir-app-trash-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let sources = [root.join("a.txt"), root.join("b.txt")];
        std::fs::write(&sources[0], b"first").unwrap();
        std::fs::write(&sources[1], b"second").unwrap();

        let mut app = app();
        let request = ops::OpRequest::removal(
            app.op_ids.alloc(),
            ops::OpKind::Trash,
            sources.iter().map(Location::local).collect(),
        )
        .with_trash_root(root.join("Trash"));
        app.active_op = Some(request.clone());
        let mut expected = Vec::new();
        let mut events = ops::run(&request);
        while let Some(event) = events.next().await {
            if let ops::OpEvent::Trashed { original, id } = &event {
                expected.push(undo::UndoEntry::Trash {
                    id: id.clone(),
                    original: original.clone(),
                });
            }
            let _ = app.handle_op_event(event);
        }
        assert!(app.active_op.is_none(), "the op finished");
        assert_eq!(expected.len(), 2);
        assert!(app.undo_toast.is_some());
        assert!(!sources[0].exists() && !sources[1].exists());

        // Newest first: b.txt, then a.txt.
        for (path, content) in [(&sources[1], "second"), (&sources[0], "first")] {
            let entry = app.undo_stack.pop().expect("one entry per item");
            assert_eq!(Some(&entry), expected.pop().as_ref());
            let undo::UndoEntry::Trash { id, original } = entry else {
                panic!("expected a trash entry");
            };
            assert_eq!(original, Location::local(path));
            assert_eq!(&core::fs::trash::restore(&id).unwrap(), path);
            assert_eq!(std::fs::read_to_string(path).unwrap(), content);
        }
        assert!(app.undo_stack.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Copies are not undoable, so undo can never take the original for one.
    #[tokio::test]
    async fn a_folder_copied_beside_itself_leaves_nothing_to_undo() {
        use iced::futures::StreamExt;

        let root = std::env::temp_dir().join(format!(
            "skidbladnir-app-beside-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let folder = root.join("d");
        std::fs::create_dir_all(&folder).unwrap();
        let mut app = app();
        let request = ops::OpRequest::new(
            app.op_ids.alloc(),
            ops::OpKind::Copy,
            vec![Location::local(&folder)],
            Location::local(&root),
        );
        app.active_op = Some(request.clone());
        let mut events = ops::run(&request);
        while let Some(event) = events.next().await {
            let _ = app.handle_op_event(event);
        }
        assert!(root.join("d (copy)").is_dir());
        assert!(app.undo_stack.is_empty() && app.undo_toast.is_none());
        let _ = app.start_undo();
        assert!(folder.is_dir());
        let _ = std::fs::remove_dir_all(root);
    }

    /// New File found "New File" taken on disk and made "New File (2)".
    #[tokio::test]
    async fn undoing_a_new_file_removes_the_one_created_not_the_one_in_the_way() {
        let root = std::env::temp_dir().join(format!(
            "skidbladnir-undo-new-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("New File"), b"precious").unwrap();
        std::fs::write(root.join("New File (2)"), b"").unwrap();

        let mut app = app();
        let created = ui::dirview::Message::CreateResult(
            core::failure::Incident::mint(),
            Location::local(&root),
            core::fs::create::NewKind::File,
            "New File (2)".into(),
            Ok(()),
        );
        let mut view = ui::dirview::DirectoryView::new(Location::local(&root), &Default::default());
        let (_, event) = view.update(created);
        let _ = app.handle_directory_event(app.focused, event.expect("a Created event"));

        let entry = app.undo_stack.pop().expect("an undo entry");
        let undone = undo::apply_in(entry, Some(&root.join("Trash"))).await;
        assert_eq!(undone, Ok(undo::Undone::Reverted));
        assert!(!root.join("New File (2)").exists());
        assert_eq!(std::fs::read(root.join("New File")).unwrap(), b"precious");
        let _ = std::fs::remove_dir_all(root);
    }

    /// What a process writes to its log can only be read from outside it, so
    /// this test starts itself again and reads what the second run wrote.
    #[tokio::test]
    async fn a_failed_undo_is_logged_once_with_the_full_path() {
        const CHILD: &str = "SKIDBLADNIR_TEST_UNDO_LOG_IN";
        if let Some(root) = std::env::var_os(CHILD) {
            fail_two_undos(std::path::Path::new(&root)).await;
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "skidbladnir-undo-log-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let module = module_path!().split_once("::").expect("a crate name").1;
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(format!(
                "{module}::a_failed_undo_is_logged_once_with_the_full_path"
            ))
            .args(["--exact", "--nocapture"])
            .env(CHILD, &root)
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&child.stderr);
        assert!(child.status.success(), "{log}");
        for name in ["renamed back", "made and filled"] {
            let path = root.join(name).display().to_string();
            let lines = log.lines().filter(|line| line.contains(name)).count();
            assert_eq!(lines, 1, "{name}: {log}");
            assert!(log.contains(&path), "{name}: {log}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Two undos that fail: of a rename, because something has the old name,
    /// and of a New Folder that has something in it by now.
    async fn fail_two_undos(root: &std::path::Path) {
        let old = root.join("renamed back");
        std::fs::write(root.join("new"), b"").unwrap();
        std::fs::write(&old, b"theirs").unwrap();
        let filled = root.join("made and filled");
        std::fs::create_dir(&filled).unwrap();
        std::fs::write(filled.join("kept"), b"precious").unwrap();
        for entry in [
            undo::UndoEntry::Rename {
                from: Location::local(&old),
                to: Location::local(root.join("new")),
            },
            undo::UndoEntry::New {
                created: Location::local(&filled),
            },
        ] {
            let mut app = app();
            app.undo_stack.push(entry);
            let task = app.start_undo();
            settle(&mut app, task).await;
            assert!(app.error_notice.is_showing(), "the undo failed");
        }
    }

    /// Runs `task` to its end and hands every message it causes to the app.
    /// (`Screen::run` drops whatever has to wait, such as disk work.)
    pub(super) async fn settle(app: &mut App, task: Task<Message>) {
        use iced::futures::StreamExt;
        use iced_test::runtime::{Action, task};

        let mut waiting = vec![task];
        while let Some(task) = waiting.pop() {
            let Some(mut actions) = task::into_stream(task) else {
                continue;
            };
            while let Some(action) = actions.next().await {
                if let Action::Output(message) = action {
                    waiting.push(app.update(message));
                }
            }
        }
    }

    /// New Folder, renamed; then another folder takes the first name. The
    /// undo of the rename is refused, and the next undo must not remove the
    /// other folder. `known` is false where the location can't tell one
    /// item from another (SFTP).
    #[tokio::test]
    async fn after_a_refused_undo_the_next_one_leaves_another_item_of_that_name_alone() {
        for known in [true, false] {
            let root = std::env::temp_dir().join(format!(
                "skidbladnir-undo-refused-{known}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&root).unwrap();
            let (first, renamed) = (root.join("New Folder"), root.join("photos"));
            let mut app = app();
            let view = app.focused;

            std::fs::create_dir(&first).unwrap();
            let created = ui::dirview::Event::Created(
                Location::local(&first),
                core::fs::create::NewKind::Folder,
            );
            let task = app.handle_directory_event(view, created);
            if known {
                settle(&mut app, task).await;
            }
            std::fs::rename(&first, &renamed).unwrap();
            let event =
                ui::dirview::Event::Renamed(Location::local(&first), Location::local(&renamed));
            let task = app.handle_directory_event(view, event);
            if known {
                settle(&mut app, task).await;
            }
            std::fs::create_dir(&first).unwrap(); // somebody else's

            for undos in 1..=2 {
                let task = app.start_undo();
                settle(&mut app, task).await;
                assert!(first.is_dir(), "known: {known}, undo {undos}");
                assert!(renamed.is_dir(), "known: {known}, undo {undos}");
                assert_eq!(app.error_notice.notices().count(), undos);
            }
            let told = &app
                .error_notice
                .notice()
                .expect("a notice")
                .summary()
                .headline;
            let why = if known {
                "“New Folder” has been replaced since then"
            } else {
                "“New Folder” may be a different item by now"
            };
            assert!(told.contains(why), "{told}");
            assert!(app.undo_stack.is_empty());
            let _ = std::fs::remove_dir_all(root);
        }
    }

    /// A folder that an undo made again is still the one that the step before
    /// it is about.
    #[tokio::test]
    async fn the_undo_before_knows_a_folder_that_was_made_again() {
        use skidbladnir::core::fs::move_record::{MoveStep, RemovedFolder};
        use skidbladnir::core::vfs::Backend;
        let root = std::env::temp_dir().join(format!(
            "skidbladnir-undo-again-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("q")).unwrap();
        let at = |name: &str| Location::local(root.join(name));
        let mut app = app();
        let (from, to) = (at("p"), at("q"));
        let task = app.push_undo(undo::UndoEntry::Rename { from, to });
        settle(&mut app, task).await;

        let backend = skidbladnir::modules::local::LocalBackend::new();
        let mut record = MoveRecord::default();
        record.push(MoveStep::FolderRemoved(RemovedFolder {
            at: at("q"),
            mode: None,
            modified: None,
            id: backend.identity(&at("q")).await.unwrap(),
        }));
        // An item has to come back too, or there is nothing to undo.
        std::fs::write(root.join("moved"), b"").unwrap();
        record.push(MoveStep::Renamed {
            from: at("item"),
            to: at("moved"),
            id: None,
        });
        std::fs::remove_dir(root.join("q")).unwrap();
        let task = app.push_undo(undo::UndoEntry::Move(record));
        settle(&mut app, task).await;

        for _ in 0..2 {
            let task = app.start_undo();
            settle(&mut app, task).await;
            assert!(!app.error_notice.is_showing());
        }
        assert!(root.join("p").is_dir() && root.join("item").is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_move_that_failed_in_part_still_offers_to_undo_the_rest() {
        let (a, b) = (
            Location::local("/nonexistent/a"),
            Location::local("/nonexistent/b"),
        );
        let to = Location::local("/nonexistent/to");
        let mut app = app();
        let _ = app.submit_paste_op(ops::OpKind::Move, vec![a.clone(), b.clone()], to.clone());
        let err = core::vfs::VfsError::PermissionDenied {
            location: a.to_string(),
        };
        let record = MoveRecord::of_renames([(b.clone(), to.join("b"))]);
        let _ = app.handle_op_event(ops::OpEvent::Moved(record.clone()));
        let _ = app.handle_op_event(ops::OpEvent::Finished {
            errors: vec![(a, err)],
            omitted: 0,
        });
        assert!(app.error_notice.is_showing());
        assert_eq!(app.undo_stack.pop(), Some(undo::UndoEntry::Move(record)));
    }

    /// Runs the app's active operation on the real engine, answering every
    /// question with `choice`.
    async fn run_active_op(app: &mut App, choice: ops::ConflictChoice) {
        use iced::futures::StreamExt;
        let mut events = ops::run(app.active_op.as_ref().expect("an op"));
        while let Some(event) = events.next().await {
            let asks = matches!(event, ops::OpEvent::Conflict { .. });
            let task = app.handle_op_event(event);
            if asks {
                app.answer_conflict(choice);
            }
            settle(app, task).await;
        }
    }

    /// A merge offers an undo that leaves the destination's own files, and a
    /// Move that only replaced something says that it can't be undone before
    /// anything older is.
    #[tokio::test]
    async fn a_merge_is_undone_exactly_and_a_replacing_move_says_it_cannot_be() {
        let root = std::env::temp_dir().join(format!(
            "skidbladnir-app-merge-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let put = |path: &str, contents: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        };
        let read = |path: &str| std::fs::read_to_string(root.join(path)).ok();
        put("src/p/mine", "mine");
        put("out/p/theirs", "theirs");
        put("src/file", "mine");
        put("out/file", "theirs");
        let mut app = app();
        let paste = |app: &mut App, name: &str| {
            let _ = app.submit_paste_op(
                ops::OpKind::Move,
                vec![Location::local(root.join("src").join(name))],
                Location::local(root.join("out")),
            );
        };

        paste(&mut app, "p");
        run_active_op(&mut app, ops::ConflictChoice::Skip).await;
        assert!(app.undo_toast.is_some());
        let label = app.undo_stack.peek_label();
        assert_eq!(label.as_deref(), Some("Moved “p”"));
        paste(&mut app, "file");
        run_active_op(&mut app, ops::ConflictChoice::Overwrite).await;
        assert!(app.undo_toast.is_none(), "nothing to offer");
        assert!(!app.error_notice.is_showing());

        let task = app.start_undo();
        settle(&mut app, task).await;
        let notice = app.error_notice.notice().expect("a notice");
        let told = &notice.summary().headline;
        assert!(told.contains("“file” replaced another item"), "{told}");
        assert_eq!(read("out/file").as_deref(), Some("mine"));
        assert_eq!(read("src/p/mine"), None, "the older step waits");

        let task = app.start_undo();
        settle(&mut app, task).await;
        assert_eq!(app.error_notice.notices().count(), 1);
        assert_eq!(read("src/p/mine").as_deref(), Some("mine"));
        assert_eq!(read("out/p/theirs").as_deref(), Some("theirs"));
        assert_eq!(read("out/p/mine"), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn undo_waits_for_a_running_bulk_rename_and_keeps_its_entry() {
        let mut app = app();
        app.undo_stack.push(undo::UndoEntry::New {
            created: Location::local("/tmp/x"),
        });
        let _running = test_support::other_work(&mut app);
        let _ = app.start_undo();
        assert!(
            !app.undo_stack.is_empty(),
            "the entry must stay on the stack"
        );
        assert!(app.error_notice.is_showing());
    }

    #[test]
    fn an_undo_that_kept_a_file_in_the_trash_says_so_and_a_plain_one_is_silent() {
        let mut app = app();
        let incident = core::failure::Incident::mint;
        let applied = |undone| undo::Applied {
            log: None,
            result: Ok(undone),
            retry: None,
            unsettled: Vec::new(),
            partly: false,
            made_again: Vec::new(),
            bulk_rename: None,
            trashed: None,
            renamed: Vec::new(),
        };
        let _ = app.handle_undo_finished(incident(), applied(undo::Undone::Reverted));
        assert!(!app.error_notice.is_showing());

        let kept = undo::Undone::KeptInTrash("notes.txt".into());
        let _ = app.handle_undo_finished(incident(), applied(kept));
        assert_eq!(
            app.error_notice
                .notice()
                .expect("a notice")
                .summary()
                .headline,
            "“notes.txt” was moved to the trash because it was no longer empty."
        );
    }

    #[test]
    fn a_stuck_bulk_rename_undo_pushes_its_retry_entry_back() {
        let mut app = app();
        let retry = undo::UndoEntry::BulkRename {
            dir: Location::local("/tmp"),
            moves: vec![(".midgard-files-tmp-1".into(), "a".into())],
        };
        let _ = app.handle_undo_finished(
            core::failure::Incident::mint(),
            undo::Applied {
                log: None,
                result: Err("stuck".to_owned()),
                retry: Some(retry.clone().into()),
                unsettled: Vec::new(),
                partly: false,
                made_again: Vec::new(),
                bulk_rename: None,
                trashed: None,
                renamed: Vec::new(),
            },
        );
        assert!(app.error_notice.is_showing());
        assert_eq!(app.undo_stack.pop(), Some(retry));
    }

    #[test]
    fn a_finished_bulk_rename_pushes_one_undo_entry_for_the_whole_batch() {
        let mut app = app();
        let report = core::fs::bulk_rename::ApplyReport {
            moved: vec![
                ("b".into(), "a".into()),
                ("c".into(), "b".into()),
                ("d".into(), "c".into()),
            ],
            ..Default::default()
        };
        let _ = app.handle_bulk_rename_done(
            core::failure::Incident::mint(),
            Location::local("/tmp"),
            report,
        );
        assert_eq!(
            app.undo_stack.peek_label(),
            Some("Renamed 3 items".to_owned())
        );
        // One pop empties it: a single Ctrl+Z reverts the batch.
        assert!(app.undo_stack.pop().is_some());
        assert!(app.undo_stack.is_empty());
    }

    #[test]
    fn a_batch_that_rolled_back_cleanly_pushes_no_undo_but_one_notice() {
        let mut app = app();
        let report = core::fs::bulk_rename::ApplyReport {
            failure: Some(core::fs::bulk_rename::StepFailure {
                name: "c".into(),
                target: "C".into(),
                error: core::vfs::VfsError::PermissionDenied {
                    location: "/tmp/c".into(),
                },
            }),
            ..Default::default()
        };
        let _ = app.handle_bulk_rename_done(
            core::failure::Incident::mint(),
            Location::local("/tmp"),
            report,
        );
        assert!(app.undo_stack.is_empty());
        assert!(app.error_notice.is_showing());
    }
}
