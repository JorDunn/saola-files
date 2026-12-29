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
//! the field open to retry, see `sent_rename.rs`). Wiring
//! it through the ops engine's progress/conflict machinery for a single
//! metadata-only call would be ceremony with no payoff.
//!
//! The `impl DirectoryView` block below holds the rename/New Folder/New
//! File methods and their `Message::Rename*`/`CreateResult` arms. What
//! happens to a rename once it is sent is in `sent_rename.rs`.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};

use iced::widget::{TextInput, mouse_area};
use iced::{Element, Task};

use crate::core::failure::{Failure, Incident, Operation};
use crate::core::fs::create::{self, NewKind};
use crate::core::fs::entry::FileEntry;
use crate::core::vfs::{Location, VfsError};
use crate::{tr, tr_static};

// A module importing itself by name: the methods below moved here from
// `mod.rs`, where they spelled these items `rename::RenameState` etc.;
// this keeps those paths resolving unchanged.
use super::menu;
use super::note::Note;
use super::rename;
use super::sent_rename::SentRename;
use super::stand_ins::StandIns;
use super::{DirectoryView, Event, Message};

/// Widget id for the inline rename `text_input`. Shared between "who
/// builds the widget" (`list.rs`/`grid.rs`) and "who issues the focus/
/// select_all operations" (`DirectoryView::start_rename_named`) — the same
/// split `breadcrumbs::PATH_INPUT_ID` already has, and for the same reason.
pub const RENAME_INPUT_ID: &str = "skidbladnir-rename-input";

/// The rename `field`, which keeps every press to itself while the rename
/// runs. iced's read-only field holds a left press or a tap, but lets the
/// other buttons through to the listing, which would open its own menu. The
/// wrapper is always there, so that the field keeps its state.
pub(super) fn holding_presses<'a>(
    field: TextInput<'a, Message>,
    sent: bool,
) -> Element<'a, Message> {
    let area = mouse_area(field);
    if !sent {
        return area.into();
    }
    let nothing = Message::Menu(menu::Message::Swallow);
    area.on_right_press(nothing.clone())
        .on_middle_press(nothing)
        .into()
}

/// Inline-rename UI state: `Some` on `DirectoryView` while a row is
/// mid-edit.
#[derive(Debug, Clone)]
pub struct RenameState {
    /// The entry's name *before* editing — what `Message::RenameSubmitted`
    /// compares the typed text against (typing the same name back is a
    /// no-op, not a rename) and what the eventual `Backend::rename_noreplace` call's
    /// `from` half is built from. The target is fixed by name at the
    /// moment F2/"Rename…" is pressed, not re-resolved from a row position
    /// that could shift under a concurrent watch event. It changes only when
    /// an earlier rename of the same item ends while the field is open.
    pub original: OsString,
    /// The live `text_input` buffer. Where the name has a character that
    /// can't be seen, or would break the field, it holds a mark for it
    /// (`stand_ins.rs`), so it is not always the name: see
    /// [`Self::typed_text`].
    pub buffer: String,
    /// What the marks in `buffer` stand for.
    stand_ins: StandIns,
    /// Set after a failed rename (a name collision, permission
    /// denial, …) — the row stays in edit mode so the typed name isn't
    /// lost, and the message is worded inline rather than in a modal
    /// (CLAUDE.md's capability-honest posture: EACCES is a normal
    /// Tuesday). Cleared the moment the buffer changes again.
    pub error: Option<String>,
    /// The rename this field sent that is still running. Until it ends the
    /// field takes no text and sends nothing; Escape closes it.
    pub sent: Option<SentRename>,
    /// A key that has to wait for that rename was pressed, so the status bar
    /// says why nothing happens.
    pub(super) blocked: bool,
    /// A running rename of this field's item, set when the rows no longer
    /// show which file has the old name. A field without it, opened on that
    /// name later, is about another file.
    pub(super) follows: Option<Incident>,
    /// A bulk rename or its undo took or gave the name, and nothing certain
    /// has followed the item since (`batch.rs`).
    pub(super) unsure: bool,
}

impl RenameState {
    pub fn new(original: OsString) -> Self {
        let (stand_ins, buffer) = StandIns::open(&original.to_string_lossy());
        RenameState {
            original,
            buffer,
            stand_ins,
            error: None,
            sent: None,
            blocked: false,
            follows: None,
            unsure: false,
        }
    }

    /// The name that Enter would give the item. `None` if the field holds a
    /// `�` that may or may not be a mark.
    pub(super) fn typed(&self) -> Option<OsString> {
        // The trimming is of what is shown: a mark is never blank, so a line
        // break that a name ends in stays.
        let skipped = self.buffer.chars().count() - self.buffer.trim_start().chars().count();
        self.stand_ins
            .real(self.buffer.trim(), skipped)
            .map(OsString::from)
    }

    /// What has been typed, with the characters the marks stand for, or as
    /// the field shows it where that can't be told.
    pub(super) fn typed_text(&self) -> String {
        let real = self.stand_ins.real(&self.buffer, 0);
        real.unwrap_or_else(|| self.buffer.clone())
    }

    /// Takes what the field now holds.
    fn set_text(&mut self, value: &str, pasted: bool) {
        self.buffer = self.stand_ins.edit(&self.buffer, value, pasted);
    }

    /// Shows `name` in the field instead, for an item that has been renamed.
    pub(super) fn show_name(&mut self, name: &OsStr) {
        (self.stand_ins, self.buffer) = StandIns::open(&name.to_string_lossy());
    }

    /// Whether the field still reads as the item's name does. Compared as
    /// shown, because a name that is not valid text can't be typed back.
    pub(super) fn is_untouched(&self) -> bool {
        self.stand_ins
            .real(&self.buffer, 0)
            .is_some_and(|real| real == self.original.to_string_lossy())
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
    /// What the open rename field must say before Enter. The name of its
    /// item is not text, so the field shows “�” where it has other bytes, and
    /// a changed name is saved as it is shown. Or the field holds marks for
    /// characters that can't be seen. Or a `�` was put in that looks like
    /// such a mark and is none.
    ///
    /// Unreadable bytes are not said of a server item, whose rename is
    /// refused with its own reason.
    pub(super) fn rename_warning(&self) -> Option<&'static str> {
        let state = self.rename.as_ref()?;
        let unreadable = state.original.to_str().is_none();
        let marks = state.stand_ins.has_marks();
        if unreadable && self.location.is_local() {
            return Some(if marks {
                tr_static!("dirview-rename-inexact-hidden")
            } else {
                tr_static!("dirview-rename-inexact")
            });
        }
        if marks {
            return Some(tr_static!("dirview-rename-hidden"));
        }
        // A `�` that the name itself holds goes without saying.
        let typed = !state.original.to_string_lossy().contains('\u{FFFD}')
            && state.stand_ins.has_plain_sign(&state.buffer);
        typed.then(|| tr_static!("dirview-rename-plain-sign"))
    }

    /// What is said beside the open name field, wherever it is (`note.rs`).
    /// This is the one source of those words. Why a name was refused goes
    /// before the warning about the name, which returns with the next change.
    pub(super) fn rename_note(&self) -> Option<Note> {
        let state = self.rename.as_ref()?;
        let text = state.error.as_deref().or_else(|| self.rename_warning())?;
        let folder = self.location.to_string();
        let name = state.original.to_string_lossy().into_owned();
        Some(Note::new(text, [folder, name]))
    }

    /// `update`'s `Message::RenameChanged` and `Message::RenamePasted` arms.
    pub(super) fn on_rename_changed(
        &mut self,
        value: String,
        pasted: bool,
    ) -> (Task<Message>, Option<Event>) {
        // The widget takes no text while its rename runs; this is for a
        // change made before it was drawn that way.
        if let Some(state) = self.rename.as_mut().filter(|state| state.sent.is_none()) {
            state.set_text(&value, pasted);
            state.error = None;
        }
        // It has the focus.
        self.refocus_on_scroll = false;
        (Task::none(), None)
    }

    /// `update`'s `Message::RenameCancelled` arm, moved here verbatim.
    pub(super) fn on_rename_cancelled(&mut self) -> (Task<Message>, Option<Event>) {
        self.rename = None;
        (Task::none(), None)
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
        // where the view is now: both outcomes reach the owner either way,
        // but nothing is selected or renamed in the wrong folder.
        let in_place = dir_location == self.location;
        let made = (in_place && result.is_ok()).then_some(name.as_os_str());
        self.own_creates.ended(incident, made);
        let event = create_outcome(incident, &dir_location, kind, name.clone(), result);
        let task = if in_place && matches!(event, Event::Created(..)) {
            self.pending_select = Some(name);
            self.pending_rename = true;
            self.load()
        } else {
            Task::none()
        };
        (task, Some(event))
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
        let unsure = self.is_unsure(&name);
        self.rename = Some(rename::RenameState {
            unsure,
            ..rename::RenameState::new(name)
        });
        self.menu_open = false;
        self.open_with_open = false;
        // One field at a time, so that one Esc closes what is being typed in.
        self.path_edit = None;
        Task::batch([
            iced::widget::operation::focus(rename::RENAME_INPUT_ID),
            iced::widget::operation::select_all(rename::RENAME_INPUT_ID),
        ])
    }

    /// `Message::RenameSubmitted`'s handling: validates the typed name,
    /// and — if it's both non-empty and actually different from the
    /// original — asks the owner to start the rename
    /// ([`Event::RenameRequested`], then [`Self::submit_rename`]), which it
    /// refuses while other file work runs. An empty/`.`/`..`/
    /// path-separator-containing name re-opens the field with an inline
    /// error instead of ever reaching the backend (those would either be
    /// silently meaningless or, for `/`, attempt to rename into a
    /// different directory entirely, which "Rename" must never do —
    /// that's what cut+paste is for). Typing the same name back commits to
    /// a silent no-op, matching every mainstream file manager. Enter again
    /// while the rename runs asks for nothing.
    pub(super) fn on_rename_submitted(&mut self) -> (Task<Message>, Option<Event>) {
        let Some(mut state) = self.rename.take() else {
            return (Task::none(), None);
        };
        // Already sent. Asking again would be refused as other file work,
        // which reads as if this rename had failed.
        if state.sent.is_some() {
            state.blocked = true;
            self.rename = Some(state);
            return (Task::none(), None);
        }
        // The batch is over, so the app would start the rename, and another
        // file can have the name. While it runs the app refuses as busy.
        if state.unsure && !self.batch_is_running() {
            return (Task::none(), None);
        }
        if state.is_untouched() {
            return (Task::none(), None);
        }
        let Some(typed) = state.typed() else {
            state.error = Some(tr!("dirview-rename-unknown-mark"));
            self.rename = Some(state);
            return (Task::none(), None);
        };
        let trimmed = typed.to_string_lossy();
        if trimmed.is_empty() || trimmed == "." || trimmed == ".." || trimmed.contains('/') {
            state.error = Some(tr!("dirview-rename-invalid"));
            self.rename = Some(state);
            return (Task::none(), None);
        }
        if trimmed == state.original.to_string_lossy() {
            return (Task::none(), None);
        }
        self.rename = Some(state);
        (Task::none(), Some(Event::RenameRequested))
    }

    /// Starts the rename asked for with [`Event::RenameRequested`]. The name
    /// has passed [`Self::on_rename_submitted`]'s checks.
    pub fn submit_rename(&mut self) -> Task<Message> {
        // Stays `Some` (not cleared) while the async call is in flight, so
        // the row shows what was just submitted, not editable —
        // `Message::RenameResult` is what clears it, on success, or opens it
        // for another try.
        let Some(state) = self.rename.as_mut() else {
            return Task::none();
        };
        // It passed the checks above, so it has a name.
        let Some(new_name) = state.typed() else {
            return Task::none();
        };
        let sent = SentRename {
            id: Incident::mint(),
            dir: self.location.clone(),
            old_name: state.original.clone(),
            new_name,
        };
        state.sent = Some(sent.clone());
        state.blocked = false;
        self.sent_renames.sent(sent.clone());
        let from = sent.dir.join(&sent.old_name);
        let to = sent.dir.join(&sent.new_name);

        Task::perform(
            async move { rename_item(&from, &to).await },
            // `Task::perform` wants a closure it could call again, so the
            // record is copied out of it rather than moved.
            move |result| Message::RenameResult(sent.clone(), result),
        )
    }

    /// `Action::NewFolder`/the context menu's New Folder/New File, once the
    /// owner has agreed to [`Event::CreateRequested`]: offers names that look
    /// free in the listing (`free_names`) and creates the item under the
    /// first one that is free on disk. `Message::CreateResult` carries the
    /// name really used; it reloads the listing and starts renaming the new
    /// entry on success.
    pub fn create_new(&mut self, kind: NewKind) -> Task<Message> {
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
        self.own_creates.asked(incident);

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

/// What the owner is told of a finished New File or New Folder: what to
/// record for undo, or what to report. It needs no view, so the owner calls
/// it too when the view that asked has been closed
/// ([`event_without_view`]).
fn create_outcome(
    incident: Incident,
    dir: &Location,
    kind: NewKind,
    name: OsString,
    result: Result<(), VfsError>,
) -> Event {
    match result {
        Ok(()) => Event::Created(dir.join(&name), kind),
        Err(err) => {
            eprintln!("skidbladnir: could not create {name:?} in {dir}: {err}");
            let failure = Failure::new(name, err).into_folder(dir);
            Event::Failed(incident, Operation::Create, vec![failure])
        }
    }
}

/// What the owner must still be told of `message` when the view it is for
/// has been closed. Everything else about a closed view is dropped.
pub fn event_without_view(message: Message) -> Option<Event> {
    match message {
        Message::CreateResult(incident, dir, kind, name, result) => {
            Some(create_outcome(incident, &dir, kind, name, result))
        }
        Message::RenameResult(sent, result) => Some(sent.outcome_without_view(result)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::action::Action;
    use crate::core::fs::entry::EntryKind;
    use crate::test_dir::TestDir;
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
    fn a_hidden_character_is_kept_through_an_edit_and_goes_when_deleted() {
        for (typed, expected) in [
            // The stand-in stays where it was; the extension changes.
            ("c \u{FFFD}gnp.zip", "c \u{202E}gnp.zip"),
            // Moved, it is no longer known to be the mark.
            ("\u{FFFD}c gnp.exe", "\u{FFFD}c gnp.exe"),
            ("c gnp.exe", "c gnp.exe"),
            // A pasted one is shown at once, and saved.
            ("a\u{202D}b", "a\u{202D}b"),
        ] {
            let mut view = listed_view(vec![file("c \u{202E}gnp.exe")]);
            let _ = view.start_rename_named(OsString::from("c \u{202E}gnp.exe"));
            let _ = view.on_rename_changed(typed.to_owned(), true);
            let state = view.rename_state().unwrap();
            assert_eq!(state.typed(), Some(expected.into()), "{typed:?}");
            assert!(
                !state.buffer.contains(['\u{202D}', '\u{202E}']),
                "{typed:?}"
            );
            let (_, event) = view.on_rename_submitted();
            assert!(matches!(event, Some(Event::RenameRequested)), "{typed:?}");
        }
    }

    #[test]
    fn a_line_break_at_the_end_of_a_name_survives_an_edit() {
        let mut view = listed_view(vec![file("a.txt\n")]);
        let _ = view.start_rename_named(OsString::from("a.txt\n"));
        let _ = view.on_rename_changed("b.txt\u{FFFD}".to_owned(), false);
        assert_eq!(view.rename_state().unwrap().typed(), Some("b.txt\n".into()));
    }

    /// A view with the field open on `name`, then changed to each text in
    /// turn; `true` is a paste.
    fn editing(name: &str, changes: &[(&str, bool)]) -> DirectoryView {
        let mut view = listed_view(vec![file(name)]);
        let _ = view.start_rename_named(OsString::from(name));
        for (value, pasted) in changes {
            let _ = view.update(if *pasted {
                Message::RenamePasted((*value).to_owned())
            } else {
                Message::RenameChanged((*value).to_owned())
            });
        }
        view
    }

    #[test]
    fn a_pasted_sign_is_saved_as_itself_and_the_card_says_so() {
        let mut view = editing("c \u{202E}gnp.exe", &[("Jos\u{FFFD}.pdf", true)]);
        let said = crate::tr!("dirview-rename-plain-sign");
        assert_eq!(view.rename_warning(), Some(said.as_str()));
        let (_, event) = view.on_rename_submitted();
        assert!(matches!(event, Some(Event::RenameRequested)));
        let typed = view.rename_state().unwrap().typed();
        assert_eq!(typed, Some("Jos\u{FFFD}.pdf".into()));
    }

    #[test]
    fn a_rename_is_refused_while_a_mark_cannot_be_told_apart() {
        let mut view = editing("a\nb", &[("a\u{FFFD}\u{FFFD}b", true)]);
        let (_, event) = view.on_rename_submitted();
        assert!(event.is_none());
        let state = view.rename_state().unwrap();
        assert!(!state.is_untouched());
        assert_eq!(
            state.error,
            Some(crate::tr!("dirview-rename-unknown-mark")),
            "{:?}",
            state.buffer
        );
        // With both gone there is a name again.
        let _ = view.update(Message::RenameChanged("ab".to_owned()));
        let (_, event) = view.on_rename_submitted();
        assert!(matches!(event, Some(Event::RenameRequested)));
    }

    #[test]
    fn a_field_opened_again_after_a_refused_rename_still_knows_its_marks() {
        for error in [
            VfsError::AlreadyExists {
                location: "/home/x".to_owned(),
            },
            VfsError::Other {
                message: "no".to_owned(),
            },
        ] {
            let mut view = editing("a\nb", &[("x\u{FFFD}b", false)]);
            let (_, event) = view.on_rename_submitted();
            assert!(matches!(event, Some(Event::RenameRequested)));
            let _ = view.submit_rename();
            let sent = view.rename_state().unwrap().sent.clone().unwrap();
            assert_eq!(sent.new_name, "x\nb");
            let _ = view.update(Message::RenameResult(sent, Err(error)));
            let _ = view.update(Message::RenameChanged("y\u{FFFD}b".to_owned()));
            let state = view.rename_state().unwrap();
            assert_eq!(state.typed(), Some("y\nb".into()));
        }
    }

    #[test]
    fn the_card_is_right_for_unreadable_bytes_beside_a_hidden_character() {
        let name: &OsStr = std::os::unix::ffi::OsStrExt::from_bytes(b"caf\xe9\n.txt");
        let (_root, view) = renaming_on_disk("both", name);
        let warning = crate::tr!("dirview-rename-inexact-hidden");
        assert_eq!(view.rename_warning(), Some(warning.as_str()));
    }

    #[test]
    fn enter_on_an_unedited_name_with_hidden_characters_renames_nothing() {
        let name = "line\nbreak\u{202E}";
        let mut view = listed_view(vec![file(name)]);
        let _ = view.start_rename_named(OsString::from(name));
        assert!(view.rename_state().unwrap().is_untouched());
        let (_, event) = view.on_rename_submitted();
        assert!(event.is_none());
        assert!(view.rename_state().is_none());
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
    fn rename_result_for_another_directory_is_recorded_but_not_shown() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        let _ = view.apply_action_for_test(Action::Rename);
        let sent = send_rename(&mut view, "b");
        let _ = view.navigate(Location::local("/elsewhere"));
        let elsewhere = Location::local("/elsewhere");
        let _ = view.update(Message::Listed(elsewhere, Ok(vec![file("a")])));

        let (_, event) = view.update(Message::RenameResult(sent, Ok(())));
        assert!(
            matches!(&event, Some(Event::Renamed(from, to))
                if *from == Location::local("/home/a") && *to == Location::local("/home/b")),
            "{event:?}"
        );
        // This folder's own `a` is another file.
        assert_eq!(view.entries, [file("a")]);
        assert!(view.rename_state().is_none());
    }

    #[test]
    fn rename_result_success_renames_the_entry_and_selection_in_place() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.apply_action_for_test(Action::MoveCursorDown);
        let _ = view.apply_action_for_test(Action::Rename);
        let sent = send_rename(&mut view, "a-renamed");

        let (_, event) = view.update(Message::RenameResult(sent, Ok(())));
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
        let sent = send_rename(&mut view, "b");

        let (_, event) = view.update(Message::RenameResult(
            sent,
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
    fn a_create_that_ends_after_leaving_is_recorded_but_not_shown() {
        let mut view = listed_view(vec![]);
        let _ = view.navigate(Location::local("/elsewhere"));
        let (_, event) = view.update(Message::CreateResult(
            Incident::mint(),
            Location::local("/home"),
            NewKind::Folder,
            OsString::from("New Folder"),
            Ok(()),
        ));
        assert!(
            matches!(&event, Some(Event::Created(made, NewKind::Folder))
                if *made == Location::local("/home/New Folder")),
            "{event:?}"
        );
        assert_eq!(view.location(), &Location::local("/elsewhere"));
        assert!(view.rename_state().is_none());
        assert_eq!(view.pending_select, None);
    }

    /// A fresh folder on disk for one test.
    fn scratch(label: &str) -> TestDir {
        TestDir::new(label)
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
    }

    #[tokio::test]
    async fn renaming_onto_a_taken_name_keeps_both_files_and_says_so() {
        let root = TestDir::new("inline-rename");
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
        let sent = send_rename(&mut view, "b");
        let (_, event) = view.update(Message::RenameResult(sent, result));
        assert!(event.is_none());
        let state = view.rename_state().expect("the field stays open");
        assert_eq!(state.buffer, "b", "the typed name is kept");
        assert_eq!(state.error.as_deref(), Some("That name is taken"));
    }

    // ── the cursor and Shift anchor stay on a renamed file ──────────────

    /// F2 on `from`, type `to`, and the backend says it worked.
    fn rename_inline(view: &mut DirectoryView, from: &str, to: &str) {
        let _ = view.start_rename_named(OsString::from(from));
        let sent = send_rename(view, to);
        let _ = view.update(Message::RenameResult(sent, Ok(())));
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
        let sent = send_rename(&mut view, "z");
        let _ = view.update(Message::Watch(vec![crate::core::vfs::DirEvent::Renamed {
            from: OsString::from("a"),
            to: OsString::from("z"),
        }]));
        let _ = view.update(Message::RenameResult(sent, Ok(())));
        assert_eq!(cursor_name(&view).as_deref(), Some("z"));
        assert_eq!(selected(&view), ["z"]);
    }

    /// A listing shows the new name before the result comes.
    #[test]
    fn a_new_hidden_name_listed_before_the_result_is_not_selected() {
        let mut view = on_a();
        let _ = view.start_rename_named(OsString::from("a"));
        let sent = send_rename(&mut view, ".a");
        let listing = vec![file(".a"), file("b"), file("c")];
        let _ = view.update(Message::Listed(Location::local("/home"), Ok(listing)));
        let _ = view.update(Message::RenameResult(sent, Ok(())));
        assert!(selected(&view).is_empty());
    }

    #[test]
    fn a_failed_rename_does_not_select_an_item_hidden_meanwhile() {
        let mut view = listed_view(vec![file(".a"), file("b")]);
        act(&mut view, Action::ToggleHidden);
        act(&mut view, Action::MoveCursorDown); // ".a"
        let _ = view.start_rename_named(OsString::from(".a"));
        let sent = send_rename(&mut view, "z");
        // Doubted, so held: a listing shows both names.
        let listing = vec![file(".a"), file("b"), file("z")];
        let _ = view.update(Message::Listed(Location::local("/home"), Ok(listing)));
        act(&mut view, Action::ToggleHidden);
        let refused = VfsError::Other {
            message: "no".to_string(),
        };
        let _ = view.update(Message::RenameResult(sent, Err(refused)));
        assert!(selected(&view).is_empty());
    }

    // ── names that are not UTF-8, on real files ─────────────────────────

    /// A view of a new folder that holds one file called `name`, with the
    /// rename field open on it.
    fn renaming_on_disk(test: &str, name: &OsStr) -> (TestDir, DirectoryView) {
        let root = TestDir::new(&format!("rename-bytes-{test}"));
        std::fs::write(root.join(name), b"body").unwrap();
        let mut entry = entry("");
        entry.name = name.to_owned();
        let mut view = listed_view(vec![entry]);
        view.location = Location::local(&root);
        let _ = view.start_rename_named(name.to_owned());
        (root, view)
    }

    fn names_on_disk(root: &std::path::Path) -> Vec<OsString> {
        std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect()
    }

    fn odd_name() -> &'static OsStr {
        std::os::unix::ffi::OsStrExt::from_bytes(b"caf\xe9.txt")
    }

    #[test]
    fn enter_on_an_unedited_odd_name_renames_nothing() {
        let (root, mut view) = renaming_on_disk("unedited", odd_name());

        let (_, event) = view.on_rename_submitted();

        assert!(event.is_none());
        assert!(view.rename.is_none());
        assert_eq!(names_on_disk(&root), [odd_name()]);
    }

    #[tokio::test]
    async fn the_field_warns_before_it_replaces_the_bytes_of_a_name() {
        let (root, mut view) = renaming_on_disk("edited", odd_name());
        let warning = crate::tr!("dirview-rename-inexact");
        assert_eq!(view.rename_warning(), Some(warning.as_str()));

        let _ = view.on_rename_changed("caf\u{FFFD}.md".to_owned(), false);
        assert_eq!(view.rename_warning(), Some(warning.as_str()));
        let (_, event) = view.on_rename_submitted();
        assert!(matches!(event, Some(Event::RenameRequested)));
        let state = view.rename.as_ref().unwrap();
        let from = view.location.join(&state.original);
        let to = view.location.join(state.typed().unwrap());
        rename_item(&from, &to).await.unwrap();

        assert_eq!(names_on_disk(&root), ["caf\u{FFFD}.md"]);
    }

    #[test]
    fn a_name_that_really_holds_the_replacement_character_has_no_warning() {
        let name = OsStr::new("caf\u{FFFD}.txt");
        let (_root, view) = renaming_on_disk("real", name);

        assert_eq!(view.rename_warning(), None);
    }

    #[test]
    fn the_warning_says_that_the_odd_characters_are_replaced() {
        let warning = crate::tr!("dirview-rename-inexact");
        assert!(warning.contains("will be replaced"), "{warning}");
    }
}
