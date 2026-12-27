//! Inline rename (F2 / the context menu's "Rename…") and the name-
//! uniquification helper New Folder/New File both use.
//!
//! [`RenameState`] lives on `DirectoryView` (`mod.rs`'s private `rename`
//! field) rather than getting its own file-scoped state struct with a
//! `Message`/`update` of its own — there is exactly one row being renamed
//! at a time, per view, the same "one thing, not a collection" shape
//! `path_edit`/`type_ahead` already have, and `mod.rs`'s `Message::Rename*`
//! variants are few enough not to earn a submodule `Message` the way
//! `typeahead`'s own internal state machine did.
//!
//! Renaming itself is deliberately **not** routed through
//! `core::fs::ops`'s engine: it's one `Backend::rename_noreplace` call, already
//! `async` and already cheap (same-directory, no streaming, no conflict
//! prompt — a name collision just surfaces as an inline error and leaves
//! the field open to retry, see `mod.rs`'s `Message::RenameResult`). Wiring
//! it through the ops engine's progress/conflict machinery for a single
//! metadata-only call would be ceremony with no payoff.
//!
//! The `impl DirectoryView` block below holds the rename/New Folder/New
//! File methods and their `Message::Rename*`/`CreateResult` arms.

use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};

use iced::Task;

use crate::core::failure::{Failure, Incident, Operation};
use crate::core::fs::create::{self, NewKind};
use crate::core::fs::entry::FileEntry;
use crate::core::vfs::{Location, VfsError};
use crate::tr;

// A module importing itself by name: the methods below moved here from
// `mod.rs`, where they spelled these items `rename::RenameState` etc.;
// this keeps those paths resolving unchanged.
use super::rename;
use super::{DirectoryView, Event, Message};

/// Widget id for the inline rename `text_input`. Shared between "who
/// builds the widget" (`list.rs`/`grid.rs`) and "who issues the focus/
/// select_all operations" (`DirectoryView::start_rename_named`) — the same
/// split `breadcrumbs::PATH_INPUT_ID` already has, and for the same reason.
pub const RENAME_INPUT_ID: &str = "skidbladnir-rename-input";

/// Inline-rename UI state: `Some` on `DirectoryView` while a row is
/// mid-edit.
#[derive(Debug, Clone)]
pub struct RenameState {
    /// The entry's name *before* editing — what `Message::RenameSubmitted`
    /// compares the typed text against (typing the same name back is a
    /// no-op, not a rename) and what the eventual `Backend::rename_noreplace` call's
    /// `from` half is built from. Never touched again after
    /// `RenameState::new` — renaming what a stale index would have pointed
    /// at is exactly what this avoids: the target is fixed by name at the
    /// moment F2/"Rename…" is pressed, not re-resolved from a row position
    /// that could shift under a concurrent watch event.
    pub original: OsString,
    /// The live `text_input` buffer.
    pub buffer: String,
    /// Set after a failed rename (a name collision, permission
    /// denial, …) — the row stays in edit mode so the typed name isn't
    /// lost, and the message is worded inline rather than in a modal
    /// (CLAUDE.md's capability-honest posture: EACCES is a normal
    /// Tuesday). Cleared the moment the buffer changes again.
    pub error: Option<String>,
}

impl RenameState {
    pub fn new(original: OsString) -> Self {
        let buffer = original.to_string_lossy().into_owned();
        RenameState {
            original,
            buffer,
            error: None,
        }
    }
}

/// Names for a new item that nothing in `existing` holds, best first:
/// `base`, then `base (2)`, `base (3)`, … the same "keep both" numbering
/// `core::fs::ops::unique_rename_dest` uses for copy conflicts, just
/// without a "(copy)" segment (there is nothing here to be a copy *of*: a
/// fresh "New Folder" and a second fresh "New Folder" are two independent
/// new things, not one file colliding with another).
///
/// `existing` is the view's loaded listing, which can be out of date, so
/// these are only candidates: `create::create_first_free` goes through them
/// until the backend finds one that is really free. Never empty.
fn free_names(existing: &[FileEntry], base: &str) -> Vec<OsString> {
    // A set, because a big folder is checked against many candidates.
    let taken: HashSet<&OsStr> = existing
        .iter()
        .map(|entry| entry.name.as_os_str())
        .collect();
    let numbered =
        (2..1000u32).map(|n| OsString::from(tr!("dirview-name-with-counter", base = base, n = n)));
    let mut names: Vec<OsString> = std::iter::once(OsString::from(base))
        .chain(numbered)
        .filter(|name| !taken.contains(name.as_os_str()))
        .take(create::MAX_ATTEMPTS)
        .collect();
    if names.is_empty() {
        // Every one of 999 candidates is taken. The backend then refuses
        // `base`, which is reported as the taken name it is.
        names.push(OsString::from(base));
    }
    names
}

/// The rename itself: `submit_rename`'s async half. Never replaces: a name
/// that is taken comes back as [`VfsError::AlreadyExists`], checked by the
/// backend against the folder as it is now, not against this view's listing.
async fn rename_item(from: &Location, to: &Location) -> Result<(), VfsError> {
    let Some(backend) = crate::modules::resolve(from) else {
        return Err(VfsError::Other {
            message: tr!("error-no-backend", scheme = from.scheme.as_str()),
        });
    };
    backend.rename_noreplace(from, to).await
}

impl DirectoryView {
    /// `update`'s `Message::RenameChanged` arm, moved here verbatim.
    pub(super) fn on_rename_changed(&mut self, value: String) -> (Task<Message>, Option<Event>) {
        if let Some(state) = self.rename.as_mut() {
            state.buffer = value;
            state.error = None;
        }
        (Task::none(), None)
    }

    /// `update`'s `Message::RenameCancelled` arm, moved here verbatim.
    pub(super) fn on_rename_cancelled(&mut self) -> (Task<Message>, Option<Event>) {
        self.rename = None;
        (Task::none(), None)
    }

    /// `update`'s `Message::RenameResult` arm, moved here verbatim.
    pub(super) fn on_rename_result(
        &mut self,
        dir_location: Location,
        old_name: OsString,
        result: Result<(), VfsError>,
    ) -> (Task<Message>, Option<Event>) {
        if dir_location != self.location {
            // A later navigation raced ahead of this response.
            return (Task::none(), None);
        }
        match result {
            Ok(()) => {
                if let Some(state) = self.rename.take() {
                    let new_name = OsString::from(state.buffer.trim());
                    let from = dir_location.join(&old_name);
                    let to = dir_location.join(&new_name);
                    self.rename_rows(&[(&old_name, &new_name)]);
                    self.recompute_visible();
                    (Task::none(), Some(Event::Renamed(from, to)))
                } else {
                    (Task::none(), None)
                }
            }
            Err(err) => {
                if let Some(state) = self.rename.as_mut() {
                    // Short on purpose: the field's error has room for a
                    // few words, and the usual "<path> already exists"
                    // would be cut off before it says what is wrong.
                    state.error = Some(match err {
                        VfsError::AlreadyExists { .. } => tr!("dirview-rename-taken"),
                        other => other.to_string(),
                    });
                }
                (Task::none(), None)
            }
        }
    }

    /// `update`'s `Message::RowsRenamed` arm.
    pub(super) fn on_rows_renamed(
        &mut self,
        renames: &[(OsString, OsString)],
    ) -> (Task<Message>, Option<Event>) {
        let renames: Vec<(&OsStr, &OsStr)> = renames
            .iter()
            .map(|(from, to)| (from.as_os_str(), to.as_os_str()))
            .collect();
        self.rename_rows(&renames);
        self.recompute_visible();
        (Task::none(), self.thumbnail_event())
    }

    /// `update`'s `Message::CreateResult` arm, moved here verbatim.
    pub(super) fn on_create_result(
        &mut self,
        incident: Incident,
        dir_location: Location,
        kind: NewKind,
        name: OsString,
        result: Result<(), VfsError>,
    ) -> (Task<Message>, Option<Event>) {
        // A late result is judged by where the create was attempted, not
        // where the view is now: a failure is reported either way, but a
        // success must not select or rename anything in the wrong folder.
        let in_place = dir_location == self.location;
        match result {
            // Succeeded after the user moved on: nothing visible to do.
            Ok(()) if !in_place => (Task::none(), None),
            Ok(()) => {
                let created = dir_location.join(&name);
                self.pending_select = Some(name);
                self.pending_rename = true;
                (self.load(), Some(Event::Created(created, kind)))
            }
            Err(err) => {
                eprintln!("skidbladnir: could not create {name:?} in {dir_location}: {err}");
                let failure = Failure::new(name, err).into_folder(&dir_location);
                (
                    Task::none(),
                    Some(Event::Failed(incident, Operation::Create, vec![failure])),
                )
            }
        }
    }

    // ── Stage 8: rename / new folder / new file helpers ─────────────────

    /// Forgets that a just-created entry should start being renamed once it
    /// is listed. For the owner, while something of its own has the keyboard.
    /// The entry keeps its default name; F2 renames it later.
    pub fn drop_pending_rename(&mut self) {
        self.pending_rename = false;
    }

    /// Starts inline-renaming `name`, if nothing is already being renamed
    /// (defensive — no known call site can currently trigger this while
    /// `self.rename` is already `Some`, but "start a second rename mid-edit"
    /// has no sane meaning, so this degrades to a no-op rather than
    /// clobbering the in-flight one). Returns the focus/select-all task the
    /// same way `Action::EditPath` does for the breadcrumb editor.
    pub(super) fn start_rename_named(&mut self, name: OsString) -> Task<Message> {
        if self.rename.is_some() {
            return Task::none();
        }
        self.rename = Some(rename::RenameState::new(name));
        self.menu_open = false;
        self.open_with_open = false;
        Task::batch([
            iced::widget::operation::focus(rename::RENAME_INPUT_ID),
            iced::widget::operation::select_all(rename::RENAME_INPUT_ID),
        ])
    }

    /// `Message::RenameSubmitted`'s handling: validates the typed name,
    /// and — if it's both non-empty and actually different from the
    /// original — kicks off the rename ([`rename_item`]). An empty/`.`/`..`/
    /// path-separator-containing name re-opens the field with an inline
    /// error instead of ever reaching the backend (those would either be
    /// silently meaningless or, for `/`, attempt to rename into a
    /// different directory entirely, which "Rename" must never do —
    /// that's what cut+paste is for). Typing the same name back commits to
    /// a silent no-op, matching every mainstream file manager.
    pub(super) fn submit_rename(&mut self) -> Task<Message> {
        let Some(mut state) = self.rename.take() else {
            return Task::none();
        };
        let trimmed = state.buffer.trim().to_owned();
        if trimmed.is_empty() || trimmed == "." || trimmed == ".." || trimmed.contains('/') {
            state.error = Some(tr!("dirview-rename-invalid"));
            self.rename = Some(state);
            return Task::none();
        }
        if trimmed == state.original.to_string_lossy() {
            return Task::none();
        }

        let from = self.location.join(&state.original);
        let to = self.location.join(&trimmed);
        let dir_location = self.location.clone();
        let old_name = state.original.clone();
        // Kept `Some` (not cleared) while the async call is in flight, so
        // the row stays in edit mode showing what was just submitted —
        // `Message::RenameResult` is what finally clears it, on success.
        self.rename = Some(state);

        Task::perform(
            async move { rename_item(&from, &to).await },
            move |result| Message::RenameResult(dir_location.clone(), old_name.clone(), result),
        )
    }

    /// Renames rows in place, each `(from, to)` pair, all at once (so a
    /// swap works). A pair whose `from` has no row does nothing: that
    /// rename is already applied.
    ///
    /// This is the only code that changes an entry's name. The same name in
    /// `shown` and in the selection changes with it, so that the resort
    /// (`follow_rows`) finds the file again instead of treating it as gone.
    pub(super) fn rename_rows(&mut self, renames: &[(&OsStr, &OsStr)]) {
        let by_old: HashMap<&OsStr, &OsStr> = renames.iter().copied().collect();
        let names = self.entries.iter_mut().map(|entry| &mut entry.name);
        for name in names.chain(&mut self.shown) {
            if let Some(to) = by_old.get(name.as_os_str()) {
                *name = to.to_os_string();
            }
        }
        self.selection.rename_all(renames);
    }

    /// `Action::NewFolder`/the context menu's New Folder/New File: offers
    /// names that look free in the listing (`free_names`) and creates the
    /// item under the first one that is free on disk.
    /// `Message::CreateResult` carries the name really used; it reloads the
    /// listing and starts renaming the new entry on success.
    pub(super) fn create_new(&mut self, kind: NewKind) -> Task<Message> {
        let base = match kind {
            NewKind::Folder => tr!("dirview-new-folder-name"),
            NewKind::File => tr!("dirview-new-file-name"),
        };
        let names = free_names(&self.entries, &base);
        let dir = self.location.clone();
        let dir_for_message = dir.clone();
        // Minted now, when the person asked, not when the result arrives: a
        // slow create (a remote folder) that fails after a later action's
        // failure is older and must not replace that newer notice.
        let incident = Incident::mint();

        Task::perform(
            async move {
                match crate::modules::resolve(&dir) {
                    Some(backend) => {
                        create::create_first_free(backend.as_ref(), &dir, names, kind).await
                    }
                    None => (
                        OsString::from(base),
                        Err(VfsError::Other {
                            message: tr!("error-no-backend", scheme = dir.scheme.as_str()),
                        }),
                    ),
                }
            },
            move |(name, result)| {
                Message::CreateResult(incident, dir_for_message.clone(), kind, name, result)
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::core::fs::entry::EntryKind;
    use crate::keymap::Action;
    use iced::keyboard;

    fn entry(name: &str) -> FileEntry {
        FileEntry {
            name: OsString::from(name),
            kind: EntryKind::File,
            size: 0,
            modified: None,
            is_symlink: false,
            mode: None,
        }
    }

    #[test]
    fn rename_state_seeds_the_buffer_from_the_original_name() {
        let state = RenameState::new(OsString::from("report.txt"));
        assert_eq!(state.buffer, "report.txt");
        assert_eq!(state.original, OsString::from("report.txt"));
        assert!(state.error.is_none());
    }

    #[test]
    fn free_names_returns_the_base_when_nothing_collides() {
        let existing = vec![entry("readme.txt")];
        assert_eq!(free_names(&existing, "New Folder")[0], "New Folder");
    }

    #[test]
    fn free_names_numbers_past_a_collision() {
        let existing = vec![entry("New Folder"), entry("New Folder (2)")];
        assert_eq!(free_names(&existing, "New Folder")[0], "New Folder (3)");
    }

    #[test]
    fn free_names_fills_a_gap_left_by_a_deleted_middle_candidate() {
        let existing = vec![entry("New Folder"), entry("New Folder (3)")];
        // "New Folder (2)" is free even though "(3)" is taken — the
        // numbering always starts back at 2, it doesn't remember history.
        assert_eq!(free_names(&existing, "New Folder")[0], "New Folder (2)");
    }

    #[test]
    fn free_names_are_bounded_and_never_empty() {
        assert_eq!(free_names(&[], "New File").len(), create::MAX_ATTEMPTS);
        let mut full = vec![entry("New File")];
        full.extend((2..1000).map(|n| entry(&format!("New File ({n})"))));
        assert_eq!(free_names(&full, "New File"), ["New File"]);
    }

    #[test]
    fn rename_starts_inline_editing_when_exactly_one_entry_is_selected() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        assert!(view.rename_state().is_none());
        let (_, event) = view.apply_action_for_test(Action::Rename);
        assert!(event.is_none());
        let state = view.rename_state().expect("rename should have started");
        assert_eq!(state.original, OsString::from("a"));
        assert_eq!(state.buffer, "a");
    }

    #[test]
    fn rename_with_multiple_selected_starts_no_inline_edit() {
        let mut view = listed_view(vec![file("a"), file("b")]);
        let _ = view.apply_action_for_test(Action::SelectAll);
        let _ = view.apply_action_for_test(Action::Rename);
        assert!(view.rename_state().is_none());
    }

    #[test]
    fn rename_changed_updates_the_buffer_and_clears_a_previous_error() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        let _ = view.apply_action_for_test(Action::Rename);
        view.rename.as_mut().unwrap().error = Some("boom".to_owned());

        let _ = view.update(Message::RenameChanged("a-new".to_owned()));
        let state = view.rename_state().unwrap();
        assert_eq!(state.buffer, "a-new");
        assert!(state.error.is_none());
    }

    #[test]
    fn rename_cancelled_clears_the_edit_state() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        let _ = view.apply_action_for_test(Action::Rename);
        assert!(view.rename_state().is_some());
        let _ = view.update(Message::RenameCancelled);
        assert!(view.rename_state().is_none());
    }

    #[test]
    fn escape_while_renaming_cancels_via_the_keyboard_path() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        let _ = view.apply_action_for_test(Action::Rename);

        let escape = keyboard::Event::KeyPressed {
            key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
            modified_key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
            physical_key: iced::keyboard::key::Physical::Unidentified(
                iced::keyboard::key::NativeCode::Unidentified,
            ),
            location: iced::keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        };
        let _ = view.update(Message::Keyboard(escape));
        assert!(view.rename_state().is_none());
    }

    #[test]
    fn submitting_an_empty_or_slash_containing_name_re_opens_with_an_inline_error() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        let _ = view.apply_action_for_test(Action::Rename);

        let _ = view.update(Message::RenameChanged("   ".to_owned()));
        let _ = view.update(Message::RenameSubmitted);
        assert!(view.rename_state().unwrap().error.is_some());

        let _ = view.update(Message::RenameChanged("a/b".to_owned()));
        let _ = view.update(Message::RenameSubmitted);
        assert!(view.rename_state().unwrap().error.is_some());
    }

    #[test]
    fn submitting_the_same_name_back_is_a_silent_no_op() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        let _ = view.apply_action_for_test(Action::Rename);
        let _ = view.update(Message::RenameSubmitted);
        // No backend call was needed — the field just closes.
        assert!(view.rename_state().is_none());
    }

    #[test]
    fn rename_result_for_a_stale_directory_is_dropped() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        let _ = view.apply_action_for_test(Action::Rename);
        let _ = view.navigate(Location::local("/elsewhere"));

        let (_, event) = view.update(Message::RenameResult(
            Location::local("/home"),
            OsString::from("a"),
            Ok(()),
        ));
        assert!(event.is_none());
        // `navigate` already cleared `rename`; the stale result must not
        // resurrect or otherwise touch it.
        assert!(view.rename_state().is_none());
    }

    #[test]
    fn rename_result_success_renames_the_entry_and_selection_in_place() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        let _ = view.apply_action_for_test(Action::Rename);
        let _ = view.update(Message::RenameChanged("a-renamed".to_owned()));

        let (_, event) = view.update(Message::RenameResult(
            Location::local("/home"),
            OsString::from("a"),
            Ok(()),
        ));
        // Stage 10: a successful rename bubbles `Event::Renamed` so `App`
        // can push it onto the undo stack.
        match event {
            Some(Event::Renamed(from, to)) => {
                assert_eq!(from, Location::local("/home/a"));
                assert_eq!(to, Location::local("/home/a-renamed"));
            }
            other => panic!("expected Renamed, got {other:?}"),
        }
        assert!(view.rename_state().is_none());
        assert!(view.entries.iter().any(|e| e.name == "a-renamed"));
        assert!(!view.entries.iter().any(|e| e.name == "a"));
        assert!(view.selection.is_selected(OsStr::new("a-renamed")));
    }

    #[test]
    fn rename_result_failure_keeps_editing_with_an_inline_error() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        let _ = view.apply_action_for_test(Action::Rename);
        let _ = view.update(Message::RenameChanged("b".to_owned()));

        let (_, event) = view.update(Message::RenameResult(
            Location::local("/home"),
            OsString::from("a"),
            Err(VfsError::AlreadyExists {
                location: "/home/b".to_owned(),
            }),
        ));
        assert!(event.is_none());
        let state = view
            .rename_state()
            .expect("edit should stay open on failure");
        assert!(state.error.is_some());
        // Nothing renamed in `entries` — the backend call never succeeded.
        assert!(view.entries.iter().any(|e| e.name == "a"));
    }

    #[test]
    fn create_result_success_reloads_selects_and_starts_renaming_the_new_entry() {
        let mut view = listed_view(vec![file("existing")]);
        let (_, event) = view.update(Message::CreateResult(
            Incident::mint(),
            Location::local("/home"),
            NewKind::Folder,
            OsString::from("New Folder"),
            Ok(()),
        ));
        // Stage 10: a successful create bubbles `Event::Created` so `App`
        // can push it onto the undo stack.
        match event {
            Some(Event::Created(created, kind)) => {
                assert_eq!(created, Location::local("/home/New Folder"));
                assert_eq!(kind, NewKind::Folder);
            }
            other => panic!("expected Created, got {other:?}"),
        }
        assert!(view.is_loading());

        // The reload lands, carrying the freshly created entry.
        let _ = view.update(Message::Listed(
            Location::local("/home"),
            Ok(vec![file("existing"), dir("New Folder")]),
        ));
        assert!(view.selection.is_selected(OsStr::new("New Folder")));
        let state = view
            .rename_state()
            .expect("New Folder should start already in rename mode");
        assert_eq!(state.original, OsString::from("New Folder"));
    }

    #[test]
    fn create_result_failure_bubbles_a_worded_failure() {
        let mut view = listed_view(vec![]);
        let (_, event) = view.update(Message::CreateResult(
            Incident::mint(),
            Location::local("/home"),
            NewKind::Folder,
            OsString::from("New Folder"),
            Err(VfsError::PermissionDenied {
                location: "/home".to_owned(),
            }),
        ));
        match event {
            Some(Event::Failed(_, Operation::Create, failures)) => {
                assert_eq!(failures.len(), 1);
                assert_eq!(
                    crate::core::failure::describe(Operation::Create, &failures[0]),
                    "Couldn't create “New Folder” in “home”: permission denied."
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        // Nothing was created, so nothing is selected or being renamed.
        assert!(view.rename_state().is_none());
    }

    #[test]
    fn a_failed_create_carries_the_incident_it_started_with() {
        let mut view = listed_view(vec![]);
        let started = Incident::mint();
        let _later_action = Incident::mint();
        let (_, event) = view.update(Message::CreateResult(
            started,
            Location::local("/home"),
            NewKind::Folder,
            OsString::from("New Folder"),
            Err(VfsError::PermissionDenied {
                location: "/home".to_owned(),
            }),
        ));
        match event {
            Some(Event::Failed(incident, Operation::Create, _)) => assert_eq!(incident, started),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn a_failed_create_still_reports_after_navigating_away() {
        let mut view = listed_view(vec![]);
        let _ = view.navigate(Location::local("/elsewhere"));
        let started = Incident::mint();
        let (_, event) = view.update(Message::CreateResult(
            started,
            Location::local("/home"),
            NewKind::Folder,
            OsString::from("New Folder"),
            Err(VfsError::PermissionDenied {
                location: "/home".to_owned(),
            }),
        ));
        match event {
            Some(Event::Failed(incident, Operation::Create, failures)) => {
                assert_eq!(incident, started);
                // The sentence names where the create was attempted
                // ("home"), not the folder the view is in now.
                assert_eq!(
                    crate::core::failure::describe(Operation::Create, &failures[0]),
                    "Couldn't create “New Folder” in “home”: permission denied."
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(view.location(), &Location::local("/elsewhere"));
        assert!(view.rename_state().is_none());
        assert!(!view.selection.is_selected(OsStr::new("New Folder")));
    }

    #[test]
    fn create_result_for_a_stale_directory_is_dropped() {
        let mut view = listed_view(vec![]);
        let _ = view.navigate(Location::local("/elsewhere"));
        let (_, event) = view.update(Message::CreateResult(
            Incident::mint(),
            Location::local("/home"),
            NewKind::Folder,
            OsString::from("New Folder"),
            Ok(()),
        ));
        assert!(event.is_none());
        assert_eq!(view.location(), &Location::local("/elsewhere"));
        assert!(view.rename_state().is_none());
    }

    /// A fresh folder on disk for one test.
    fn scratch(label: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "skidbladnir-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        root
    }

    /// Every message `task` produces, waiting for real disk work.
    async fn messages(task: Task<Message>) -> Vec<Message> {
        use futures::StreamExt;
        use iced_test::runtime::{Action, task};
        let Some(stream) = task::into_stream(task) else {
            return Vec::new();
        };
        stream
            .filter_map(|action| async move {
                match action {
                    Action::Output(message) => Some(message),
                    _ => None,
                }
            })
            .collect()
            .await
    }

    /// Asks for a new item in a view of `root` that still shows the folder
    /// as empty, and carries it through to the end. Returns the view and
    /// where it says the item was created.
    async fn create_with_an_old_listing(
        root: &std::path::Path,
        kind: NewKind,
    ) -> (DirectoryView, Location) {
        let here = Location::local(root);
        let mut view = DirectoryView::new(here.clone(), &config());
        let _ = view.update(Message::Listed(here, Ok(Vec::new())));
        let mut created = None;
        let mut waiting = messages(view.create_new(kind)).await;
        while let Some(message) = waiting.pop() {
            let (task, event) = view.update(message);
            match event {
                Some(Event::Created(location, made)) => {
                    assert_eq!(made, kind);
                    created = Some(location);
                }
                Some(Event::Failed(_, _, failures)) => panic!("not created: {failures:?}"),
                _ => {}
            }
            waiting.extend(messages(task).await);
        }
        (view, created.expect("something was created"))
    }

    #[tokio::test]
    async fn new_file_keeps_a_file_that_appeared_after_the_listing_was_loaded() {
        let root = scratch("new-file-old-listing");
        std::fs::write(root.join("New File"), b"precious").unwrap();

        let (view, created) = create_with_an_old_listing(&root, NewKind::File).await;

        assert_eq!(std::fs::read(root.join("New File")).unwrap(), b"precious");
        // The next free name, and everything afterwards uses that name: the
        // event the undo entry is made from, the selection, the rename.
        assert_eq!(created, Location::local(root.join("New File (2)")));
        assert_eq!(std::fs::read(root.join("New File (2)")).unwrap(), b"");
        assert!(view.selection.is_selected(OsStr::new("New File (2)")));
        let rename = view.rename_state().expect("renaming starts");
        assert_eq!(rename.original, OsString::from("New File (2)"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn new_folder_takes_the_next_name_when_the_listing_is_old() {
        let root = scratch("new-folder-old-listing");
        std::fs::create_dir(root.join("New Folder")).unwrap();
        std::fs::write(root.join("New Folder/kept"), b"precious").unwrap();

        let (view, created) = create_with_an_old_listing(&root, NewKind::Folder).await;

        assert_eq!(created, Location::local(root.join("New Folder (2)")));
        assert!(root.join("New Folder (2)").is_dir());
        assert!(root.join("New Folder/kept").exists());
        let rename = view.rename_state().expect("renaming starts");
        assert_eq!(rename.original, OsString::from("New Folder (2)"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn renaming_onto_a_taken_name_keeps_both_files_and_says_so() {
        let root = std::env::temp_dir().join(format!(
            "skidbladnir-inline-rename-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a"), b"contents of a").unwrap();
        std::fs::write(root.join("b"), b"contents of b").unwrap();

        let here = Location::local(&root);
        let result = rename_item(&here.join("a"), &here.join("b")).await;
        assert_eq!(std::fs::read(root.join("b")).unwrap(), b"contents of b");
        assert_eq!(std::fs::read(root.join("a")).unwrap(), b"contents of a");

        // What the field shows for exactly that result.
        let mut view = DirectoryView::new(here.clone(), &config());
        let _ = view.update(Message::Listed(
            here.clone(),
            Ok(vec![file("a"), file("b")]),
        ));
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        let _ = view.apply_action_for_test(Action::Rename);
        let _ = view.update(Message::RenameChanged("b".to_owned()));
        let (_, event) = view.update(Message::RenameResult(here, OsString::from("a"), result));
        assert!(event.is_none());
        let state = view.rename_state().expect("the field stays open");
        assert_eq!(state.buffer, "b", "the typed name is kept");
        assert_eq!(state.error.as_deref(), Some("That name is taken"));
        let _ = std::fs::remove_dir_all(root);
    }

    // ── the cursor and Shift anchor stay on a renamed file ──────────────

    /// F2 on `from`, type `to`, and the backend says it worked.
    fn rename_inline(view: &mut DirectoryView, from: &str, to: &str) {
        let _ = view.start_rename_named(OsString::from(from));
        let _ = view.update(Message::RenameChanged(to.to_string()));
        let _ = view.update(Message::RenameResult(
            Location::local("/home"),
            OsString::from(from),
            Ok(()),
        ));
    }

    /// Rows `a`, `b`, `c`, with `a` under the cursor and selected.
    fn on_a() -> DirectoryView {
        let mut view = listed_view(vec![file("a"), file("b"), file("c")]);
        act(&mut view, Action::MoveCursorDown);
        view
    }

    #[test]
    fn an_inline_rename_keeps_the_cursor_and_anchor_on_the_file() {
        let mut view = on_a();
        rename_inline(&mut view, "a", "a2");
        assert_eq!(cursor_name(&view).as_deref(), Some("a2"));
        assert_eq!(anchor_name(&view).as_deref(), Some("a2"));
        assert_eq!(selected(&view), ["a2"]);
        assert_eq!(menu_trash(&mut view), ["a2"]);
    }

    #[test]
    fn shift_down_after_an_inline_rename_starts_at_the_renamed_file() {
        let mut view = on_a();
        rename_inline(&mut view, "a", "a2");
        act(&mut view, Action::ExtendSelectionDown);
        assert_eq!(selected(&view), ["a2", "b"]);
    }

    #[test]
    fn the_cursor_follows_a_renamed_file_to_its_new_sort_position() {
        let mut view = on_a();
        rename_inline(&mut view, "a", "z");
        assert_eq!(cursor_name(&view).as_deref(), Some("z"));
        assert_eq!(anchor_name(&view).as_deref(), Some("z"));
        assert_eq!(menu_trash(&mut view), ["z"]);
    }

    #[test]
    fn an_inline_rename_to_a_hidden_name_moves_the_cursor_to_the_next_row() {
        let mut view = on_a();
        rename_inline(&mut view, "a", ".a");
        assert!(selected(&view).is_empty());
        assert_eq!(cursor_name(&view).as_deref(), Some("b"));
        assert_eq!(anchor_name(&view).as_deref(), Some("b"));
        assert_eq!(menu_trash(&mut view), ["b"]);
    }

    #[test]
    fn a_rename_the_watcher_reports_before_the_result_keeps_the_cursor() {
        let mut view = on_a();
        let _ = view.start_rename_named(OsString::from("a"));
        let _ = view.update(Message::RenameChanged("z".to_string()));
        let _ = view.update(Message::Watch(vec![crate::core::vfs::DirEvent::Renamed {
            from: OsString::from("a"),
            to: OsString::from("z"),
        }]));
        let _ = view.update(Message::RenameResult(
            Location::local("/home"),
            OsString::from("a"),
            Ok(()),
        ));
        assert_eq!(cursor_name(&view).as_deref(), Some("z"));
        assert_eq!(selected(&view), ["z"]);
    }

    #[test]
    fn reported_renames_to_a_hidden_name_deselect_before_the_new_listing() {
        let mut view = on_a();
        let _ = view.update(Message::RowsRenamed(vec![("a".into(), ".a".into())]));
        assert!(selected(&view).is_empty());
        assert_eq!(cursor_name(&view).as_deref(), Some("b"));
    }
}
