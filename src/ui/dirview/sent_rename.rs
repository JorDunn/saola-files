//! An inline rename from the moment it is sent, kept apart from the rename
//! field.
//!
//! A rename can be slow (a server), and the person goes on: types more,
//! presses Escape, renames another item, leaves the folder, closes the view.
//! So nothing about a finished rename is read from the field.
//! [`SentRename`] holds everything it needs and comes back inside
//! `Message::RenameResult`.
//!
//! In a watched folder the same rename arrives twice, as its result and as
//! the watcher's report, in either order and sometimes long apart. The first
//! of the two changes the rows and the second must not: its old name can
//! belong to another item by then (`a` to `x`, then `b` to `a`).
//! [`SentRenames`] tells them apart.

use std::ffi::{OsStr, OsString};

use iced::Task;

use crate::core::failure::{Failure, Incident, Operation};
use crate::core::vfs::{Caps, Location, VfsError};

use super::{DirectoryView, Event, Message};

/// One inline rename as it was sent to the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentRename {
    /// Tells this rename from every other one, since an [`Incident`] is
    /// never used twice. Minted when the person pressed Enter, so that a
    /// late failure does not replace the notice of a newer action.
    pub(super) id: Incident,
    /// The folder the item is in.
    pub(super) dir: Location,
    pub(super) old_name: OsString,
    pub(super) new_name: OsString,
}

impl SentRename {
    /// What the owner is told of a rename that worked: what to undo.
    pub(super) fn renamed(&self) -> Event {
        Event::Renamed(self.dir.join(&self.old_name), self.dir.join(&self.new_name))
    }

    /// What the owner is told of a rename that failed, when the rename field
    /// can't say it. `on_screen` is whether the person is looking at the
    /// folder; if not, the notice names it.
    pub(super) fn failed(&self, error: VfsError, on_screen: bool) -> Event {
        let mut failure = Failure::new(self.old_name.clone(), error).to(self.new_name.clone());
        if !on_screen {
            failure = failure.in_folder(&self.dir);
        }
        Event::Failed(self.id, Operation::Rename, vec![failure])
    }

    /// What the owner is told when the view that sent it has been closed.
    pub(super) fn outcome_without_view(&self, result: Result<(), VfsError>) -> Event {
        match result {
            Ok(()) => self.renamed(),
            Err(err) => {
                self.log(&err);
                self.failed(err, false)
            }
        }
    }

    pub(super) fn log(&self, error: &VfsError) {
        let (old, new, dir) = (&self.old_name, &self.new_name, &self.dir);
        eprintln!("skidbladnir: could not rename {old:?} to {new:?} in {dir}: {error}");
    }
}

/// How much of a rename the view has heard of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heard {
    Nothing,
    /// The watcher's report came first; the rows are changed.
    Report,
    /// The result came first; the rows are changed.
    Result,
}

/// The renames of one view that will still be heard of.
#[derive(Debug, Default)]
pub(super) struct SentRenames(Vec<(SentRename, Heard)>);

impl SentRenames {
    pub(super) fn sent(&mut self, rename: SentRename) {
        self.0.push((rename, Heard::Nothing));
    }

    /// The result of `rename` has come. Returns whether the watcher has
    /// already reported it.
    pub(super) fn ended(&mut self, rename: &SentRename) -> bool {
        let at = self.0.iter().position(|(sent, _)| sent.id == rename.id);
        at.is_some_and(|at| self.0.remove(at).1 == Heard::Report)
    }

    /// The rows were changed for the result of `rename`; the watcher's
    /// report is still to come.
    fn expect_report(&mut self, rename: SentRename) {
        self.0.push((rename, Heard::Result));
    }

    /// The watcher reports a rename in `dir`. Returns the view's own rename
    /// it is about, with what was heard of that before.
    fn reported(
        &mut self,
        dir: &Location,
        from: &OsStr,
        to: &OsStr,
    ) -> Option<(SentRename, Heard)> {
        // The oldest, because reports come in the order of the renames.
        let at = self.0.iter().position(|(sent, heard)| {
            *heard != Heard::Report
                && sent.old_name == from
                && sent.new_name == to
                && sent.dir == *dir
        })?;
        let heard = self.0.get(at)?.1;
        if heard == Heard::Result {
            return Some(self.0.remove(at));
        }
        let (sent, state) = self.0.get_mut(at)?;
        *state = Heard::Report;
        Some((sent.clone(), heard))
    }

    /// The view leaves the folder, and its watcher with it: only results can
    /// still come.
    pub(super) fn left_folder(&mut self) {
        self.0.retain(|(_, heard)| *heard != Heard::Result);
    }
}

impl DirectoryView {
    /// `update`'s `Message::RenameResult` arm. Matched by the rename that
    /// was sent; the field may be closed, edited or about another item.
    pub(super) fn on_rename_result(
        &mut self,
        sent: SentRename,
        result: Result<(), VfsError>,
    ) -> (Task<Message>, Option<Event>) {
        let reported = self.sent_renames.ended(&sent);
        let here = sent.dir == self.location;
        let err = match result {
            Ok(()) if here => return (self.finish_rename(&sent, reported), Some(sent.renamed())),
            Ok(()) => return (Task::none(), Some(sent.renamed())),
            Err(err) => err,
        };
        sent.log(&err);

        // The field says it, if it is on screen and still about this rename.
        let row = self.row_of(&sent.old_name);
        if let Some(state) = self.rename.as_mut()
            && state.sent.as_ref() == Some(&sent)
        {
            state.sent = None;
            if row.is_none() {
                // Without its row the field would take the keys unseen.
                self.rename = None;
            } else if state.typed() == sent.new_name && !self.covered {
                // Short on purpose: the field's error has room for a few
                // words, and the usual "<path> already exists" would be cut
                // off before it says what is wrong.
                state.error = Some(match err {
                    VfsError::AlreadyExists { .. } => crate::tr!("dirview-rename-taken"),
                    other => other.to_string(),
                });
                return (Task::none(), None);
            }
        }
        let on_screen = here && !self.covered;
        (Task::none(), Some(sent.failed(err, on_screen)))
    }

    /// The rename worked and its folder is the one shown.
    fn finish_rename(&mut self, sent: &SentRename, reported: bool) -> Task<Message> {
        // Unchanged since Enter: the field has done its work.
        if self.rename.as_ref().is_some_and(|state| {
            state.sent.as_ref() == Some(sent) && state.typed() == sent.new_name
        }) {
            self.rename = None;
        }
        let old_listed = !reported && self.has_entry(&sent.old_name);
        // A listing on its way can be from before the rename. One that shows
        // the new name next to the old one is out of date as well.
        let out_of_date = self.loading || (old_listed && self.has_entry(&sent.new_name));
        let mut task = Task::none();
        if !reported {
            if old_listed && self.caps().contains(Caps::WATCH) {
                self.sent_renames.expect_report(sent.clone());
            }
            task = self.show_new_name(sent);
        }
        if let Some(state) = self.rename.as_mut()
            && state.sent.as_ref() == Some(sent)
        {
            state.sent = None;
        }
        if out_of_date {
            task = Task::batch([task, self.load()]);
        }
        task
    }

    /// Gives the renamed item its new name in the rows, the selection and an
    /// open rename field.
    fn show_new_name(&mut self, sent: &SentRename) -> Task<Message> {
        let row_before = self.row_of(&sent.old_name);
        if self.has_entry(&sent.old_name) {
            self.rename_entry_by_name(&sent.old_name, sent.new_name.clone());
            self.selection.rename(&sent.old_name, sent.new_name.clone());
            self.recompute_visible();
        }
        let row = self.row_of(&sent.new_name);
        let hidden = row.is_none() && self.has_entry(&sent.new_name);

        let Some(state) = self.rename.as_mut() else {
            return Task::none();
        };
        if state.original != sent.old_name {
            return Task::none();
        }
        if hidden {
            // The field went with its row; open, it would take the keys.
            self.rename = None;
            return Task::none();
        }
        if state.sent.is_none() && state.is_untouched() {
            // Opened again on the same item: it starts from the new name.
            state.buffer = sent.new_name.to_string_lossy().into_owned();
        }
        state.original = sent.new_name.clone();
        // iced keeps the focus by place in the list, so a row that moves
        // loses it.
        if row == row_before || self.covered || self.menu_open || self.open_with_open {
            return Task::none();
        }
        Task::batch([self.reveal_cursor(), self.refocus_field()])
    }

    /// Whether the watcher's report of a rename is about one this view sent.
    /// If so it is dealt with, and the task is what is left to do.
    pub(super) fn own_rename_reported(
        &mut self,
        from: &OsStr,
        to: &OsStr,
    ) -> Option<Task<Message>> {
        let (sent, heard) = self.sent_renames.reported(&self.location, from, to)?;
        Some(match heard {
            Heard::Nothing => self.show_new_name(&sent),
            Heard::Report | Heard::Result => Task::none(),
        })
    }

    /// Tells the view that something is in front of it (the Trash, a
    /// dialog): its rename field can't be read and must not take the focus.
    pub fn set_covered(&mut self, covered: bool) {
        self.covered = covered;
    }

    pub(super) fn has_entry(&self, name: &OsStr) -> bool {
        self.entries.iter().any(|entry| entry.name == name)
    }

    /// The row `name` is on, `None` when it is hidden or not listed.
    fn row_of(&self, name: &OsStr) -> Option<usize> {
        (0..self.visible.len())
            .find(|&row| self.entry_at(row).is_some_and(|entry| entry.name == name))
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStringExt;
    use std::path::{Path, PathBuf};

    use iced::Task;

    use super::super::test_support::*;
    use super::super::{DirectoryView, Event, Message};
    use crate::core::vfs::{DirEvent, Location};
    use crate::keymap::Action;

    /// A folder on disk holding empty files, removed on drop.
    struct Folder(PathBuf);

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Folder {
        fn new(names: &[&OsStr]) -> Folder {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "skidbladnir-sent-rename-{}-{n}",
                std::process::id()
            ));
            std::fs::create_dir(&root).unwrap();
            for name in names {
                std::fs::write(root.join(name), b"").unwrap();
            }
            Folder(root)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn at(&self, name: impl AsRef<Path>) -> Location {
            Location::local(self.0.join(name))
        }

        /// A view that lists the folder as it is on disk.
        async fn view(&self) -> DirectoryView {
            let mut view = DirectoryView::new(Location::local(self.path()), &config());
            let listing = view.load();
            deliver(&mut view, listing).await;
            view
        }
    }

    /// Runs `task`, gives its messages to `view` and returns the last event.
    async fn deliver(view: &mut DirectoryView, task: Task<Message>) -> Option<Event> {
        use futures::StreamExt;
        use iced_test::runtime::{Action as Work, task};
        let mut stream = task::into_stream(task)?;
        let mut last = None;
        while let Some(work) = stream.next().await {
            if let Work::Output(message) = work {
                last = view.update(message).1.or(last);
            }
        }
        last
    }

    fn select(view: &mut DirectoryView, name: &OsStr) {
        let row = (0..view.visible.len())
            .find(|&row| view.entry_at(row).is_some_and(|entry| entry.name == name))
            .expect("a row");
        view.selection.click(row, name.to_owned());
    }

    /// Selects `from`, F2, types `to`, Enter. The rename runs when the
    /// returned task does.
    fn send(view: &mut DirectoryView, from: &OsStr, to: &str) -> Task<Message> {
        select(view, from);
        let _ = view.update(Message::Action(Action::Rename));
        let _ = view.update(Message::RenameChanged(to.to_owned()));
        let (_, event) = view.update(Message::RenameSubmitted);
        assert!(matches!(event, Some(Event::RenameRequested)), "{event:?}");
        view.submit_rename()
    }

    async fn rename(view: &mut DirectoryView, from: &str, to: &str) {
        let task = send(view, OsStr::new(from), to);
        let event = deliver(view, task).await;
        assert!(matches!(event, Some(Event::Renamed(..))), "{event:?}");
    }

    /// What the watcher reports, and the look at the files that follows.
    async fn report(view: &mut DirectoryView, from: &OsStr, to: &OsStr) {
        let renamed = DirEvent::Renamed {
            from: from.to_owned(),
            to: to.to_owned(),
        };
        let (task, _) = view.update(Message::Watch(vec![renamed]));
        deliver(view, task).await;
    }

    async fn report_str(view: &mut DirectoryView, from: &str, to: &str) {
        report(view, OsStr::new(from), OsStr::new(to)).await;
    }

    fn rows(view: &DirectoryView) -> Vec<OsString> {
        (0..view.visible.len())
            .filter_map(|row| view.entry_at(row).map(|entry| entry.name.clone()))
            .collect()
    }

    fn chosen(view: &DirectoryView) -> Vec<OsString> {
        view.selection.selected_names().cloned().collect()
    }

    /// The name under the cursor.
    fn at_cursor(view: &DirectoryView) -> Option<OsString> {
        let row = view.selection.cursor()?;
        view.entry_at(row).map(|entry| entry.name.clone())
    }

    fn names(names: &[&'static str]) -> Vec<&'static OsStr> {
        names.iter().map(|name| OsStr::new(*name)).collect()
    }

    #[tokio::test]
    async fn a_late_report_of_one_rename_does_not_move_the_selection_of_the_next() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        rename(&mut view, "a", "x").await;
        rename(&mut view, "b", "a").await;
        assert_eq!(chosen(&view), ["a"]);

        // The folder kept changing, so the reports come only now.
        report_str(&mut view, "a", "x").await;
        assert_eq!(chosen(&view), ["a"]);
        assert_eq!(rows(&view), ["a", "x"]);
        assert_eq!(at_cursor(&view), Some("a".into()));
        report_str(&mut view, "b", "a").await;
        assert_eq!(chosen(&view), ["a"]);
        assert_eq!(rows(&view), ["a", "x"]);
        assert_eq!(at_cursor(&view), Some("a".into()));
    }

    #[tokio::test]
    async fn both_late_reports_in_one_batch_change_nothing_either() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        rename(&mut view, "a", "x").await;
        rename(&mut view, "b", "a").await;
        let renamed = |from: &str, to: &str| DirEvent::Renamed {
            from: from.into(),
            to: to.into(),
        };
        let batch = vec![renamed("a", "x"), renamed("b", "a")];
        let (task, _) = view.update(Message::Watch(batch));
        assert_eq!(rows(&view), ["a", "x"], "no row goes even for a moment");
        deliver(&mut view, task).await;
        assert_eq!(chosen(&view), ["a"]);
        assert_eq!(rows(&view), ["a", "x"]);
    }

    /// Only one report belongs to a rename. The next one with the same names
    /// is another program's.
    #[tokio::test]
    async fn a_later_rename_by_another_program_is_still_followed() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        rename(&mut view, "a", "x").await;
        report_str(&mut view, "a", "x").await;

        for (from, to) in [("x", "a"), ("a", "x")] {
            std::fs::rename(folder.path().join(from), folder.path().join(to)).unwrap();
            report_str(&mut view, from, to).await;
            assert_eq!(chosen(&view), [to]);
        }
        assert_eq!(rows(&view), ["b", "x"]);
    }

    /// The watcher stops when the view leaves, so a report that had not come
    /// by then never does.
    #[tokio::test]
    async fn a_report_missed_by_leaving_is_not_waited_for() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        rename(&mut view, "a", "x").await;
        let _ = view.navigate(Location::local("/nonexistent"));
        let back = view.go_back();
        deliver(&mut view, back).await;

        std::fs::rename(folder.path().join("x"), folder.path().join("a")).unwrap();
        report_str(&mut view, "x", "a").await;
        select(&mut view, OsStr::new("a"));
        std::fs::rename(folder.path().join("a"), folder.path().join("x")).unwrap();
        report_str(&mut view, "a", "x").await;
        assert_eq!(chosen(&view), ["x"]);
        assert_eq!(rows(&view), ["b", "x"]);
    }

    #[tokio::test]
    async fn a_report_that_comes_before_the_result_counts_once() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        let task = send(&mut view, OsStr::new("a"), "x");
        let _ = view.update(Message::RenameChanged("later".to_owned()));
        // The rename happens; its result is still on the way.
        let mut stream = iced_test::runtime::task::into_stream(task).expect("a task");
        let work = futures::StreamExt::next(&mut stream).await;
        let Some(iced_test::runtime::Action::Output(result)) = work else {
            panic!("no result");
        };
        report_str(&mut view, "a", "x").await;
        assert_eq!(chosen(&view), ["x"]);
        // Another program makes a new `a`, which nobody renamed.
        std::fs::write(folder.path().join("a"), b"").unwrap();
        let created = Message::Watch(vec![DirEvent::Created("a".into())]);
        let (task, _) = view.update(created);
        deliver(&mut view, task).await;

        let (_, event) = view.update(result);
        assert!(
            matches!(&event, Some(Event::Renamed(from, to))
                if *from == folder.at("a") && *to == folder.at("x")),
            "{event:?}"
        );
        assert_eq!(rows(&view), ["a", "b", "x"]);
        assert_eq!(chosen(&view), ["x"]);
        let field = view.rename_state().expect("the text is kept");
        assert_eq!(
            (field.original.as_os_str(), &*field.buffer),
            (OsStr::new("x"), "later")
        );
    }

    #[tokio::test]
    async fn a_name_that_is_not_text_is_kept_byte_for_byte() {
        let raw = OsString::from_vec(b"caf\xe9".to_vec());
        let folder = Folder::new(&[&raw]);
        let mut view = folder.view().await;
        let task = send(&mut view, &raw, "x");
        let _ = view.update(Message::RenameCancelled);
        let event = deliver(&mut view, task).await;
        assert!(
            matches!(&event, Some(Event::Renamed(from, to))
                if *from == folder.at(&raw) && *to == folder.at("x")),
            "{event:?}"
        );
        assert_eq!(rows(&view), ["x"]);
        assert_eq!(chosen(&view), ["x"]);
        report(&mut view, &raw, OsStr::new("x")).await;
        assert_eq!(rows(&view), ["x"]);
        assert_eq!(chosen(&view), ["x"]);
    }

    #[tokio::test]
    async fn a_rename_that_only_changes_the_case_is_followed() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        rename(&mut view, "a", "A").await;
        assert_eq!(rows(&view), ["A", "b"]);
        assert_eq!(chosen(&view), ["A"]);
        report_str(&mut view, "a", "A").await;
        assert_eq!(rows(&view), ["A", "b"]);
        assert_eq!(chosen(&view), ["A"]);
    }

    /// Spaces around a typed name are dropped, but not from a name nobody
    /// touched.
    #[tokio::test]
    async fn enter_on_an_untouched_name_renames_nothing() {
        let raw = OsString::from_vec(b" caf\xe9 ".to_vec());
        for name in [OsStr::new("a"), OsStr::new(" a "), OsStr::new(" "), &raw] {
            let folder = Folder::new(&[name]);
            let mut view = folder.view().await;
            select(&mut view, name);
            let _ = view.update(Message::Action(Action::Rename));
            let (_, event) = view.update(Message::RenameSubmitted);
            assert!(event.is_none(), "{name:?}: {event:?}");
            assert!(view.rename_state().is_none(), "{name:?}");
        }
    }

    #[tokio::test]
    async fn a_new_name_that_is_hidden_does_not_leave_a_field_nobody_can_see() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        let task = send(&mut view, OsStr::new("a"), ".a");
        let _ = view.update(Message::RenameChanged("later".to_owned()));
        deliver(&mut view, task).await;
        assert_eq!(rows(&view), ["b"]);
        assert!(view.rename_state().is_none());
    }
}
