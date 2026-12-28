//! What a directory view can be asked to do, and how the host says which
//! key asks for it.
//!
//! The view never decides what a key means: it hands each press to the
//! host's [`Shortcuts`] and acts on the [`Action`] that comes back. Buttons
//! send the same `Action`s, so a click and its key do the same thing.

use iced::keyboard::{Key, Modifiers};

/// The host's keyboard shortcuts.
///
/// Not asked for the keys the view keeps for itself: what is typed into an
/// open text field, Escape closing what is in front, and bare letters that
/// this returns `None` for, which jump to a name (type-ahead).
///
/// Teaching note: `Send + Sync` because a view keeps this in an `Arc`, which
/// can only be shared between threads if what it points to can.
pub trait Shortcuts: std::fmt::Debug + Send + Sync {
    /// What this key press asks for, or `None` if it is no shortcut.
    fn resolve(&self, key: &Key, modifiers: Modifiers) -> Option<Action>;
}

/// No shortcuts at all: every action is reached with the pointer.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoShortcuts;

impl Shortcuts for NoShortcuts {
    fn resolve(&self, _: &Key, _: Modifiers) -> Option<Action> {
        None
    }
}

/// A keyboard command the active directory view can act on. Deliberately
/// UI-shaped ("move the cursor down"), not "what key was pressed" — no
/// caller past [`Shortcuts::resolve`] sees a `Key`/`Modifiers` again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    MoveCursorUp,
    MoveCursorDown,
    /// Grid view's column stepping (Stage 4: `ui::dirview::grid`); a no-op
    /// in list view, which has no notion of "the next column over".
    MoveCursorLeft,
    MoveCursorRight,
    MoveCursorHome,
    MoveCursorEnd,
    MoveCursorPageUp,
    MoveCursorPageDown,
    /// Same keys with Shift held: extend the selection to the new cursor
    /// position (anchored at the last plain click/move) instead of moving
    /// a bare cursor.
    ExtendSelectionUp,
    ExtendSelectionDown,
    ExtendSelectionLeft,
    ExtendSelectionRight,
    ExtendSelectionHome,
    ExtendSelectionEnd,
    ExtendSelectionPageUp,
    ExtendSelectionPageDown,
    /// Ctrl+Space: toggle the cursor row's membership without touching the
    /// rest of the selection. Kept distinct from Ctrl+click, which
    /// `ui::dirview::selection` handles directly from the click message.
    ToggleCursorSelected,
    SelectAll,
    /// Enter: open the selection (descend into a lone selected directory,
    /// or activate the selected file(s)).
    Descend,
    /// Alt+Up or Backspace: navigate to the parent directory.
    Ascend,
    ToggleHidden,
    /// Alt+Left: step back through this view's own history — the
    /// browser-style back button (`DirectoryView`'s back/forward stacks,
    /// Stage 4). Handled entirely inside the view (unlike `Ascend`, which
    /// bubbles an `Event::OpenDirectory` for the owner to act on): back/
    /// forward is inherently per-view, never a "maybe open in a new tab"
    /// situation the way descending into a row is.
    HistoryBack,
    /// Alt+Right: the redo side of [`Action::HistoryBack`].
    HistoryForward,
    /// Ctrl+L: swap the breadcrumb trail for an editable path/URI
    /// `text_input`, focused with its text selected.
    EditPath,
    /// Ctrl+1: switch this view to the list presentation.
    SetViewList,
    /// Ctrl+2: switch this view to the grid presentation.
    SetViewGrid,
    /// F5: re-list the current directory — the manual fallback for
    /// backends that can't signal changes themselves (`Caps::WATCH`
    /// unset).
    Refresh,

    // ── Stage 8: clipboard, rename, new folder ──────────────────────────
    /// Ctrl+C: copy the current selection to the internal clipboard.
    Copy,
    /// Ctrl+X: cut the current selection to the internal clipboard.
    Cut,
    /// Ctrl+V: paste the internal clipboard into the current directory.
    Paste,
    /// F2: start inline-renaming the cursor row (only meaningful with
    /// exactly one entry selected — `DirectoryView::apply_action` decides
    /// that, not this module).
    Rename,
    /// Ctrl+Shift+N: create a new folder in the current directory.
    NewFolder,

    // ── Stage 9: trash / permanent delete ───────────────────────────────
    /// Delete: trash the selection where the backend supports it
    /// (`Caps::TRASH`), permanent delete worded as such otherwise —
    /// `DirectoryView`/`App` decide which, not this module (see
    /// `core::fs::trash`).
    Delete,
    /// Shift+Delete: always a permanent delete, regardless of
    /// `Caps::TRASH`.
    PermanentDelete,

    // ── Stage 10: undo ────────────────────────────────────────────────────
    /// Ctrl+Z: pop and invert the most recent invertible op — see
    /// `core::fs::undo`'s module doc comment for exactly what's invertible.
    Undo,

    // ── Stage 13: properties ────────────────────────────────────────────
    /// Alt+Enter: open the properties dialog for the current selection —
    /// `DirectoryView`/`App` decide what that shows (name, mime, size,
    /// dates, permissions), not this module. Deliberately Alt+Enter, not
    /// plain Enter (already `Action::Descend`) or F2 (already
    /// `Action::Rename`) — matches the mainstream file-manager convention
    /// this style guide follows for "get info".
    Properties,

    /// An app-level command: something the window (not one directory
    /// view) carries out, such as a future "new tab". `DirectoryView`
    /// never handles these itself; it bubbles them unchanged as
    /// `dirview::Event::App` so `App` can act on them. Nesting them here
    /// keeps `Action` from growing a variant per app feature — a feature
    /// adds its variant to [`AppAction`] instead.
    App(AppAction),
    // --- features (alphabetical) ---
    /// Menu key or Shift+F10: open the context menu at the cursor row.
    OpenContextMenu,
}

/// Keyboard commands that belong to the whole app rather than to one
/// directory view (see [`Action::App`]).
///
/// Empty for now: every shortcut that exists today acts on a directory
/// view. An enum with no variants is a type with no values, so nothing can
/// construct an `Action::App` yet, and `App`'s handler is the empty match
/// `match action {}` — the compiler accepts that as exhaustive because
/// there is no value it could ever be called with. The first feature that
/// adds a variant here turns that match into an ordinary one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
//
// When a variant is added: give it a `BINDINGS` row in the app's `keymap.rs`
// and extend the exhaustive `match` in `coverage` (keymap tests), or
// `Keymap::resolve` can never produce it.
pub enum AppAction {
    // --- features (alphabetical) ---
}
