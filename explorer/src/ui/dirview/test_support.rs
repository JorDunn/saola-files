//! Shared test fixtures for the `dirview` submodules' tests (compiled
//! only under `cfg(test)`).

use std::ffi::OsString;
use std::time::SystemTime;

use iced::Task;

use crate::action::Action;
use crate::core::fs::entry::{EntryKind, FileEntry};
use crate::core::vfs::Location;
use crate::options::ViewOptions;

use super::{DirectoryView, Event, Message, SentRename};

pub(super) fn config() -> ViewOptions {
    ViewOptions::default()
}

pub(super) fn file(name: &str) -> FileEntry {
    FileEntry {
        name: OsString::from(name),
        kind: EntryKind::File,
        size: 10,
        modified: None,
        is_symlink: false,
        mode: None,
    }
}

pub(super) fn dir(name: &str) -> FileEntry {
    FileEntry {
        name: OsString::from(name),
        kind: EntryKind::Directory,
        size: 0,
        modified: None,
        is_symlink: false,
        mode: None,
    }
}

/// A regular file with a known `modified` time — the shape
/// `DirectoryView::thumbnail_candidates` actually requires (`file()`
/// above deliberately has `modified: None`, so it never qualifies —
/// see that helper's use across every pre-Stage-11 test in this
/// module, none of which should start bubbling `Event::
/// ThumbnailsNeeded` just because this stage exists).
pub(super) fn thumbnailable_file(name: &str) -> FileEntry {
    FileEntry {
        name: OsString::from(name),
        kind: EntryKind::File,
        size: 10,
        modified: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000)),
        is_symlink: false,
        mode: None,
    }
}

/// Directly exercises `recompute_visible`/selection plumbing by
/// driving `update` with a synthetic `Listed` message — this is the
/// "selection model (via FakeBackend)" test the stage plan calls for;
/// `FakeBackend` itself is exercised in `core::vfs`'s own tests, and
/// this view intentionally resolves backends by scheme (never takes
/// one as a constructor argument), so we feed its `entries` the same
/// shape a `FakeBackend::list` call would have produced.
pub(super) fn listed_view(entries: Vec<FileEntry>) -> DirectoryView {
    let mut view = DirectoryView::new(Location::local("/home"), &config());
    let (_, event) = view.update(Message::Listed(Location::local("/home"), Ok(entries)));
    assert!(event.is_none());
    view
}

/// Types `to` into the open rename field and sends it. Nothing runs: the
/// test says how it ended with `Message::RenameResult`.
pub(super) fn send_rename(view: &mut DirectoryView, to: &str) -> SentRename {
    let _ = view.update(Message::RenameChanged(to.to_owned()));
    let _ = view.submit_rename();
    let sent = view.rename_state().and_then(|state| state.sent.clone());
    sent.expect("a rename was sent")
}

impl DirectoryView {
    /// Test-only shim: `apply_action` is private (only reached via
    /// `Message::Keyboard` normally), but driving it directly keeps
    /// these tests from having to fabricate `iced::keyboard::Event`s.
    pub(super) fn apply_action_for_test(
        &mut self,
        action: Action,
    ) -> (Task<Message>, Option<Event>) {
        self.apply_action(action)
    }
}

/// The selected names, sorted.
pub(super) fn selected(view: &DirectoryView) -> Vec<String> {
    let mut names: Vec<String> = view
        .selection
        .selected_names()
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The name on the cursor row.
pub(super) fn cursor_name(view: &DirectoryView) -> Option<String> {
    let row = view.selection.cursor()?;
    view.entry_at(row)
        .map(|entry| entry.display_name().into_owned())
}

/// The name on the Shift anchor row.
pub(super) fn anchor_name(view: &DirectoryView) -> Option<String> {
    let row = view.selection.anchor()?;
    view.entry_at(row)
        .map(|entry| entry.display_name().into_owned())
}

/// One action through `update`, as a key press delivers it.
pub(super) fn act(view: &mut DirectoryView, action: Action) {
    let _ = view.update(Message::Action(action));
}

/// The Menu key, then "Move to Trash": the names the app is asked to trash.
pub(super) fn menu_trash(view: &mut DirectoryView) -> Vec<String> {
    act(view, Action::OpenContextMenu);
    let (_, event) = view.update(Message::Menu(super::menu::Message::DeleteRequested));
    let Some(Event::DeleteRequested(targets, _)) = event else {
        panic!("expected DeleteRequested, got {event:?}");
    };
    let mut names: Vec<String> = targets
        .iter()
        .filter_map(|target| target.path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}
