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
//!
//! A new listing can also come before both. It shows the folder after the
//! rename, but not that a rename was the reason. See
//! [`DirectoryView::doubt_sent_renames`].
//!
//! | State of a sent rename     | Rows                     | Ends with      |
//! |----------------------------|--------------------------|----------------|
//! | nothing heard              | old name                 | result, report |
//! | nothing heard, in doubt    | may show the new name;   | result, report |
//! |                            | the item is held         |                |
//! | report heard               | changed                  | result         |
//! | result heard (it worked)   | changed                  | report, or a   |
//! |                            |                          | lost report    |
//!
//! A held item is out of the selection until it has a name again. A Ctrl+click
//! elsewhere keeps it; any other new selection lets it go.

use std::ffi::{OsStr, OsString};
use std::time::Duration;

use iced::Task;

use crate::core::failure::{Failure, Incident, Operation};
use crate::core::vfs::{Caps, Location, VfsError};

use super::listing::is_hidden_name;
use super::selection::Held;
use super::{DirectoryView, Event, Message};

/// How long nothing stays selected before the status bar says why. A local
/// rename ends well within it, so the words don't flash.
pub(super) const HOLD_NOTICE_AFTER: Duration = Duration::from_millis(500);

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
    /// The folder the item is in.
    pub fn folder(&self) -> &Location {
        &self.dir
    }

    /// Where the item was, and where it is to be.
    pub fn locations(&self) -> [Location; 2] {
        [self.dir.join(&self.old_name), self.dir.join(&self.new_name)]
    }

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

/// One rename the view will still hear of.
#[derive(Debug, Clone)]
struct Tracked {
    sent: SentRename,
    heard: Heard,
    /// The rows have changed in a way that the rename may explain: the old
    /// name is gone, or the new one is there. From then on a row with the
    /// old name can be another file.
    doubted: bool,
    /// The watcher was off or lost reports since the rename was sent, so
    /// its report may never come.
    reports_lost: bool,
}

impl Tracked {
    fn new(sent: SentRename, heard: Heard) -> Tracked {
        Tracked {
            sent,
            heard,
            doubted: false,
            reports_lost: false,
        }
    }
}

/// The renames of one view that will still be heard of.
#[derive(Debug, Default)]
pub(super) struct SentRenames(Vec<Tracked>);

impl SentRenames {
    pub(super) fn sent(&mut self, rename: SentRename) {
        self.0.push(Tracked::new(rename, Heard::Nothing));
    }

    /// The result of `rename` has come: takes its record out.
    fn ended(&mut self, rename: &SentRename) -> Tracked {
        let at = self.0.iter().position(|known| known.sent.id == rename.id);
        match at {
            Some(at) => self.0.remove(at),
            None => Tracked::new(rename.clone(), Heard::Nothing),
        }
    }

    /// The rows were changed for the result of `rename`; the watcher's
    /// report is still to come.
    fn expect_report(&mut self, rename: SentRename) {
        self.0.push(Tracked::new(rename, Heard::Result));
    }

    /// The watcher reports a rename in `dir`. Returns the view's own rename
    /// it is about, as it was before this report.
    fn reported(&mut self, dir: &Location, from: &OsStr, to: &OsStr) -> Option<Tracked> {
        // The oldest, because reports come in the order of the renames.
        let at = self.0.iter().position(|known| {
            known.heard != Heard::Report
                && known.sent.old_name == from
                && known.sent.new_name == to
                && known.sent.dir == *dir
        })?;
        if self.0.get(at)?.heard == Heard::Result {
            return Some(self.0.remove(at));
        }
        let known = self.0.get_mut(at)?;
        let before = known.clone();
        known.heard = Heard::Report;
        Some(before)
    }

    /// Whether a report of `from` to `to` in `dir` is about one of these.
    pub(super) fn expects(&self, dir: &Location, from: &OsStr, to: &OsStr) -> bool {
        self.0.iter().any(|known| {
            known.heard != Heard::Report
                && known.sent.old_name == from
                && known.sent.new_name == to
                && known.sent.dir == *dir
        })
    }

    /// The watcher stopped (the view leaves the folder) or lost reports: one
    /// that has not come may never do.
    pub(super) fn reports_lost(&mut self) {
        self.0.retain(|known| known.heard != Heard::Result);
        for known in &mut self.0 {
            known.reports_lost = true;
        }
    }

    /// Whether a rename that gives an item `name` may be in the rows already
    /// while its report is still to come. Reports come in order, so one about
    /// `name` that comes before can be about an older file, which had the
    /// name first: it says nothing about the row.
    pub(super) fn is_newer_than_reports(&self, dir: &Location, name: &OsStr) -> bool {
        self.0.iter().any(|known| {
            let shown =
                known.heard == Heard::Result || (known.heard == Heard::Nothing && known.doubted);
            shown && known.sent.new_name == name && known.sent.dir == *dir
        })
    }

    /// Whether any rename is running, as far as the view has heard.
    pub(super) fn any_running(&self) -> bool {
        self.0.iter().any(|known| known.heard == Heard::Nothing)
    }

    /// Whether a rename of `name` in `dir` is running, as far as the view
    /// has heard.
    pub(super) fn is_running(&self, dir: &Location, name: &OsStr) -> bool {
        self.0.iter().any(|known| {
            known.heard == Heard::Nothing && known.sent.old_name == name && known.sent.dir == *dir
        })
    }
}

/// The names of the items that the cursor and the Shift anchor are on. The
/// selection holds only row numbers for them, which mean nothing once the
/// rows change.
pub(super) struct Marks {
    cursor: Option<OsString>,
    anchor: Option<OsString>,
    /// The view put the cursor there, not the person (`Selection::stray_to`).
    stray: bool,
}

impl Marks {
    /// [`Self::rename`] for several items at once, so that two which swap
    /// names are followed. A mark on a name that another item has taken is
    /// dropped.
    pub(super) fn rename_all(&mut self, pairs: &[(OsString, OsString)]) {
        for mark in [&mut self.cursor, &mut self.anchor] {
            let Some(name) = mark else {
                continue;
            };
            if let Some((_, new)) = pairs.iter().find(|(old, _)| old == name) {
                name.clone_from(new);
            } else if pairs.iter().any(|(_, new)| new == name) {
                *mark = None;
            }
        }
    }

    /// Drops the marks on names that `keep` turns down.
    pub(super) fn retain(&mut self, keep: impl Fn(&OsStr) -> bool) {
        for mark in [&mut self.cursor, &mut self.anchor] {
            mark.take_if(|name| !keep(name));
        }
    }

    /// Which of the two are on something.
    pub(super) fn present(&self) -> (bool, bool) {
        (self.cursor.is_some(), self.anchor.is_some())
    }

    pub(super) fn rename(&mut self, old: &OsStr, new: &OsStr) {
        for mark in [&mut self.cursor, &mut self.anchor].into_iter().flatten() {
            if mark == old {
                *mark = new.to_owned();
            }
        }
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
        let known = self.sent_renames.ended(&sent);
        let here = sent.dir == self.location;
        let err = match result {
            Ok(()) if here => return (self.finish_rename(&known), Some(sent.renamed())),
            Ok(()) => return (Task::none(), Some(sent.renamed())),
            Err(err) => err,
        };
        sent.log(&err);
        // A reading from before others landed while the rename ran, and
        // nothing has replaced it: read over it.
        let again = if here && std::mem::take(&mut self.older_rows) {
            self.load()
        } else {
            Task::none()
        };

        if here && let Some(held) = self.selection.release(&sent.old_name) {
            // Nothing was renamed, so the old name is still the item's own,
            // unless the item was not there any more.
            // Nor can it be selected if it has been hidden meanwhile.
            let gone = matches!(err, VfsError::NotFound { .. });
            if !gone && self.row_of(&sent.old_name).is_some() {
                let mut marks = self.marks();
                self.put_back(&held, &sent.old_name, &mut marks);
                self.follow(&marks);
            }
        }
        // The field says it, if it is on screen and still about this rename.
        // It is on the row of the name it has now: another program can have
        // made the same rename first.
        let field = self.rename.as_ref();
        let row = field.and_then(|state| self.row_of(&state.original));
        if let Some(state) = self.rename.as_mut()
            && (state.sent.as_ref() == Some(&sent) || state.follows == Some(sent.id))
        {
            let sender = state.sent.take().is_some();
            state.follows = None;
            if row.is_none() {
                // Without its row the field would take the keys unseen.
                self.rename = None;
            } else if sender && state.typed() == sent.new_name && !self.covered {
                // Short on purpose: beside the field, the usual "<path>
                // already exists" says where before it says what is wrong.
                state.error = Some(match err {
                    VfsError::AlreadyExists { .. } => crate::tr!("dirview-rename-taken"),
                    other => other.to_string(),
                });
                return (again, None);
            }
        }
        let on_screen = here && !self.covered;
        (again, Some(sent.failed(err, on_screen)))
    }

    /// The rename worked and its folder is the one shown.
    fn finish_rename(&mut self, known: &Tracked) -> Task<Message> {
        let sent = &known.sent;
        // Unchanged since Enter: the field has done its work.
        if self.rename.as_ref().is_some_and(|state| {
            state.sent.as_ref() == Some(sent) && state.typed() == sent.new_name
        }) {
            self.rename = None;
        }
        let reported = known.heard == Heard::Report;
        let old_listed = !reported && self.has_entry(&sent.old_name);
        // A listing on its way can be from before the rename. So is every
        // one asked for until now, and one of those may be in the rows
        // already. Rows that hold the old name and don't show which file has
        // it are no better.
        let unanswered = self.reading_unanswered();
        self.ignore_readings(self.readings);
        let older_rows = std::mem::take(&mut self.older_rows);
        let out_of_date = self.loading
            || unanswered
            || older_rows
            || (old_listed && (known.doubted || self.has_entry(&sent.new_name)));
        let mut task = Task::none();
        if !reported {
            // After lost reports, this one still comes if the rows are newer
            // than the loss and older than the rename.
            let report_comes = !known.reports_lost || (old_listed && !self.loading);
            if report_comes && self.caps().contains(Caps::WATCH) {
                self.sent_renames.expect_report(sent.clone());
            }
            task = self.show_new_name(known, &mut self.marks());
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
    /// open rename field. The cursor and the Shift anchor stay on their
    /// items, and `marks` is kept up to date for the caller.
    fn show_new_name(&mut self, known: &Tracked, marks: &mut Marks) -> Task<Message> {
        let (old, new) = (&known.sent.old_name, &known.sent.new_name);
        let row_before = self.row_of(old);
        // A read asked for before this would bring the old name back.
        self.details.void(old);
        self.details.void(new);
        if known.doubted {
            // What has the old name now, in the rows or the selection, can
            // be another file. Only what was held is the renamed item.
            if let Some(held) = self.selection.release(old) {
                self.put_back(&held, new, marks);
                // A hidden name has no row, so it can't be selected. A name
                // that is not listed yet stays: a listing is coming.
                if !self.show_hidden && is_hidden_name(new) {
                    self.selection.forget(new);
                }
            }
        } else {
            marks.rename(old, new);
            // Never two rows with one name. If the new one is listed, the
            // old row goes with the look at the folder that follows.
            if !self.has_entry(new) {
                let mut index = self.name_index();
                self.rename_row(&mut index, old, new);
                self.apply_removals(index);
            } else {
                self.selection.rename(old, new.clone());
            }
            self.recompute_visible();
        }
        self.follow(marks);
        let row = self.row_of(new);
        let hidden = row.is_none() && self.has_entry(new);

        let Some(state) = self.rename.as_mut() else {
            return Task::none();
        };
        let follows = state.follows.take() == Some(known.sent.id);
        if state.original != *old || (known.doubted && !follows) {
            return Task::none();
        }
        if hidden {
            // The field went with its row; open, it would take the keys.
            self.rename = None;
            return Task::none();
        }
        if state.sent.is_none() && state.is_untouched() {
            // Opened again on the same item: it starts from the new name.
            state.buffer = new.to_string_lossy().into_owned();
        }
        state.original = new.clone();
        // iced keeps the focus by place in the list, so a row that moves
        // loses it.
        let Some(row) = row else {
            return Task::none();
        };
        if Some(row) == row_before || !self.field_has_keyboard() {
            return Task::none();
        }
        // If this scrolls, the field is drawn only after the scroll is
        // reported, too late for the focus asked for here.
        self.refocus_on_scroll = true;
        Task::batch([self.reveal_row(row), self.refocus_field()])
    }

    /// Starts one wake-up for a hold that has just left nothing selected, so
    /// that the status bar can say why if it lasts.
    pub(super) fn time_hold(&mut self) -> Task<Message> {
        let Some(hold) = self.selection.waiting_for() else {
            return Task::none();
        };
        if hold == self.hold_timed {
            return Task::none();
        }
        self.hold_timed = hold;
        let after = self.hold_notice_after;
        // The `sleep` is made inside the `async` block because it needs the
        // running runtime, which `update` does not have.
        Task::perform(async move { tokio::time::sleep(after).await }, move |()| {
            Message::HoldLasted(hold)
        })
    }

    /// Whether nothing has been selected for a while because a rename is
    /// still running.
    pub(super) fn waits_for_rename(&self) -> bool {
        self.selection.waiting_for() == Some(self.hold_noticed)
    }

    /// Whether what is typed goes to the open rename field.
    pub(super) fn field_has_keyboard(&self) -> bool {
        self.rename.is_some() && !self.covered && !self.menu_open && !self.open_with_open
    }

    /// The list has scrolled. If that was to show the open rename field, it
    /// is on screen now and gets the focus back.
    pub(super) fn refocus_after_scroll(&mut self) -> Task<Message> {
        if std::mem::take(&mut self.refocus_on_scroll) && self.field_has_keyboard() {
            self.refocus_field()
        } else {
            Task::none()
        }
    }

    /// What the cursor and the anchor are on. Asked before the rows change.
    pub(super) fn marks(&self) -> Marks {
        let name = |row: Option<usize>| Some(self.entry_at(row?)?.name.clone());
        let cursor = name(self.selection.cursor());
        Marks {
            stray: cursor
                .as_ref()
                .is_some_and(|name| self.selection.is_stray(name)),
            cursor,
            anchor: name(self.selection.anchor()),
        }
    }

    /// Puts the cursor and the anchor on the rows their items are on now.
    /// One whose item is not listed stays where it is.
    pub(super) fn follow(&mut self, marks: &Marks) {
        let row_of = |mark: &Option<OsString>| self.row_of(mark.as_ref()?);
        let (cursor, anchor) = (row_of(&marks.cursor), row_of(&marks.anchor));
        if cursor.is_some() {
            self.selection.set_cursor(cursor);
            // Still not the person's row, under whatever name it has now.
            if let Some(name) = marks.cursor.as_ref().filter(|_| marks.stray) {
                self.selection.stray_to(name.clone());
            }
        }
        if anchor.is_some() {
            self.selection.set_anchor(anchor);
        }
    }

    /// Selects a held item again under `name`, with the marks it had.
    fn put_back(&mut self, held: &Held, name: &OsStr, marks: &mut Marks) {
        self.selection.put_back(held, name.to_owned());
        if held.cursor {
            marks.cursor = Some(name.to_owned());
            marks.stray = false;
        }
        if held.anchor {
            marks.anchor = Some(name.to_owned());
        }
    }

    /// Called when `entries` has changed other than by a finished rename,
    /// before `recompute_visible`. `marks` is from before the change.
    ///
    /// The rows can be ahead of what the view has heard: a listing shows
    /// that a rename has happened before its result comes. The old name is
    /// then free, and another program can use it at once. So the item is
    /// held until the result or the report says what became of it.
    pub(super) fn doubt_sent_renames(&mut self, marks: &Marks) {
        let listed = |name: &OsStr| self.entries.iter().any(|entry| entry.name == name);
        for known in &mut self.sent_renames.0 {
            let old = &known.sent.old_name;
            if known.heard != Heard::Nothing
                || known.sent.dir != self.location
                || (listed(old) && !listed(&known.sent.new_name))
            {
                continue;
            }
            if !std::mem::replace(&mut known.doubted, true) {
                let is_on = |mark: &Option<OsString>| mark.as_ref() == Some(old);
                let new = &known.sent.new_name;
                self.selection
                    .hold(old, new, is_on(&marks.cursor), is_on(&marks.anchor));
                if let Some(state) = self.rename.as_mut()
                    && state.original == *old
                {
                    state.follows = Some(known.sent.id);
                }
            } else if !listed(old) {
                self.selection.forget(old);
            }
        }
    }

    /// Whether the watcher's report of a rename is about one this view sent.
    /// If so it is dealt with, and the task is what is left to do.
    pub(super) fn own_rename_reported(
        &mut self,
        from: &OsStr,
        to: &OsStr,
        marks: &mut Marks,
    ) -> Option<Task<Message>> {
        let known = self.sent_renames.reported(&self.location, from, to)?;
        Some(match known.heard {
            Heard::Nothing => self.show_new_name(&known, marks),
            Heard::Report | Heard::Result => Task::none(),
        })
    }

    /// Tells the view that something is in front of it (the Trash, a
    /// dialog): its rename field can't be read and must not take the focus.
    pub fn set_covered(&mut self, covered: bool) {
        self.covered = covered;
    }

    pub(super) fn has_entry(&self, name: &OsStr) -> bool {
        super::watch::visited(self.entries.len());
        self.entries.iter().any(|entry| entry.name == name)
    }

    /// The row `name` is on, `None` when it is hidden or not listed.
    pub(super) fn row_of(&self, name: &OsStr) -> Option<usize> {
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
    use super::super::{DirectoryView, Event, Message, SentRename};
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
            // Tests run every task to its end.
            view.hold_notice_after = std::time::Duration::ZERO;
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

    /// Does the work of `task` and returns the messages it ends with, which
    /// the view has not heard yet.
    async fn work(task: Task<Message>) -> Vec<Message> {
        use futures::StreamExt;
        use iced_test::runtime::{Action as Work, task};
        let Some(stream) = task::into_stream(task) else {
            return Vec::new();
        };
        let output = |work| async move {
            match work {
                Work::Output(message) => Some(message),
                _ => None,
            }
        };
        stream.filter_map(output).collect().await
    }

    /// Renames on disk; the returned result is still on its way to the view.
    async fn run(task: Task<Message>) -> Message {
        work(task).await.pop().expect("a result")
    }

    /// F5, from the key to the new rows.
    async fn refresh(view: &mut DirectoryView) {
        let (task, _) = view.update(Message::Action(Action::Refresh));
        deliver(view, task).await;
    }

    /// Another program makes `name`, and the watcher says so.
    async fn created(view: &mut DirectoryView, folder: &Folder, name: &str) {
        std::fs::write(folder.path().join(name), b"").unwrap();
        let event = DirEvent::Created(name.into());
        let (task, _) = view.update(Message::Watch(vec![event]));
        deliver(view, task).await;
    }

    /// Another program renames, and the watcher says so.
    async fn renamed(view: &mut DirectoryView, folder: &Folder, from: &str, to: &str) {
        std::fs::rename(folder.path().join(from), folder.path().join(to)).unwrap();
        report_str(view, from, to).await;
    }

    /// The items that Delete would ask about.
    fn delete_asks_for(view: &mut DirectoryView) -> Vec<Location> {
        match view.apply_action_for_test(Action::Delete).1 {
            Some(Event::DeleteRequested(targets, _)) => targets,
            _ => Vec::new(),
        }
    }

    fn field(view: &DirectoryView) -> Option<(OsString, String)> {
        let state = view.rename_state()?;
        Some((state.original.clone(), state.buffer.clone()))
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
        let result = run(task).await;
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

    // ── rows that are ahead of the result and the report ────────────────

    #[tokio::test]
    async fn the_selection_follows_when_a_listing_comes_before_the_result() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        let task = send(&mut view, OsStr::new("a"), "x");
        let result = run(task).await;
        refresh(&mut view).await;
        assert_eq!(rows(&view), ["b", "x"]);
        let _ = view.update(result);
        assert_eq!(chosen(&view), ["x"]);
        assert_eq!(at_cursor(&view), Some("x".into()));
        assert_eq!(delete_asks_for(&mut view), [folder.at("x")]);
        // Shift+Up selects from the renamed item.
        let _ = view.update(Message::Action(Action::ExtendSelectionUp));
        assert_eq!(view.selection.len(), 2);
    }

    /// The old name is free on disk before the view hears why.
    #[tokio::test]
    async fn a_new_file_with_the_old_name_is_never_selected() {
        for report_first in [false, true] {
            let folder = Folder::new(&names(&["a", "b"]));
            let mut view = folder.view().await;
            let task = send(&mut view, OsStr::new("a"), "x");
            let result = run(task).await;
            refresh(&mut view).await;
            if report_first {
                report_str(&mut view, "a", "x").await;
                assert_eq!(chosen(&view), ["x"]);
            }
            created(&mut view, &folder, "a").await;
            assert_eq!(rows(&view), ["a", "b", "x"]);
            assert!(!chosen(&view).contains(&"a".into()), "{report_first}");
            let _ = view.update(result);
            assert_eq!(delete_asks_for(&mut view), [folder.at("x")]);
            assert_eq!(at_cursor(&view), Some("x".into()));
        }
    }

    #[tokio::test]
    async fn renaming_there_and_back_ends_on_the_first_name() {
        for listing in [false, true] {
            let folder = Folder::new(&names(&["a", "b"]));
            let mut view = folder.view().await;
            rename(&mut view, "a", "x").await;
            let task = send(&mut view, OsStr::new("x"), "a");
            let result = run(task).await;
            if listing {
                refresh(&mut view).await;
            }
            report_str(&mut view, "a", "x").await;
            report_str(&mut view, "x", "a").await;
            assert_eq!(chosen(&view), ["a"], "listing: {listing}");
            let _ = view.update(result);
            assert_eq!(chosen(&view), ["a"], "listing: {listing}");
            assert_eq!(at_cursor(&view), Some("a".into()), "listing: {listing}");
            assert_eq!(rows(&view), ["a", "b"], "listing: {listing}");
        }
    }

    #[tokio::test]
    async fn a_selection_made_meanwhile_is_left_alone() {
        for (pick, report_first) in [("a", false), ("a", true), ("b", false), ("b", true)] {
            let folder = Folder::new(&names(&["a", "b"]));
            let mut view = folder.view().await;
            let task = send(&mut view, OsStr::new("a"), "x");
            let _ = view.update(Message::RenameCancelled);
            let result = run(task).await;
            // Another program's `a`: not the item that was renamed.
            std::fs::write(folder.path().join("a"), b"").unwrap();
            refresh(&mut view).await;
            select(&mut view, OsStr::new(pick));
            if report_first {
                report_str(&mut view, "a", "x").await;
            }
            let (task, _) = view.update(result);
            deliver(&mut view, task).await;
            if !report_first {
                report_str(&mut view, "a", "x").await;
            }
            assert_eq!(chosen(&view), [pick], "report first: {report_first}");
            assert_eq!(at_cursor(&view), Some(pick.into()));
            assert_eq!(rows(&view), ["a", "b", "x"]);
        }
    }

    /// The listing has shown the new name already, so nothing in the rows
    /// tells that a report is still to come.
    #[tokio::test]
    async fn a_report_after_the_listing_and_the_result_moves_nothing() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        let task = send(&mut view, OsStr::new("a"), "x");
        let result = run(task).await;
        refresh(&mut view).await;
        let _ = view.update(result);
        created(&mut view, &folder, "a").await;
        select(&mut view, OsStr::new("a"));
        report_str(&mut view, "a", "x").await;
        assert_eq!(chosen(&view), ["a"]);
        assert_eq!(rows(&view), ["a", "b", "x"]);
    }

    #[tokio::test]
    async fn a_failed_rename_gives_the_selection_back() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        let task = send(&mut view, OsStr::new("a"), "x");
        std::fs::write(folder.path().join("x"), b"").unwrap();
        refresh(&mut view).await;
        deliver(&mut view, task).await;
        assert_eq!(rows(&view), ["a", "b", "x"]);
        assert_eq!(chosen(&view), ["a"]);
        assert_eq!(at_cursor(&view), Some("a".into()));
        assert_eq!(view.selection.anchor(), Some(0));
    }

    #[tokio::test]
    async fn the_shift_anchor_moves_with_the_renamed_row() {
        let folder = Folder::new(&names(&["a", "b", "c", "y"]));
        let mut view = folder.view().await;
        rename(&mut view, "a", "x").await;
        assert_eq!(rows(&view), ["b", "c", "x", "y"]);
        let _ = view.update(Message::Action(Action::ExtendSelectionDown));
        let mut chosen = chosen(&view);
        chosen.sort();
        assert_eq!(chosen, ["x", "y"]);
    }

    /// Reading a folder while a file in it is renamed can find both names.
    #[tokio::test]
    async fn a_listing_with_both_names_never_gives_two_rows_with_one_name() {
        for report_first in [true, false] {
            let folder = Folder::new(&names(&["a", "b"]));
            let mut view = folder.view().await;
            let task = send(&mut view, OsStr::new("a"), "x");
            let result = run(task).await;
            let both = ["a", "b", "x"].map(file).to_vec();
            let _ = view.update(Message::Listed(Location::local(folder.path()), Ok(both)));

            let message = if report_first {
                Message::Watch(vec![DirEvent::Renamed {
                    from: "a".into(),
                    to: "x".into(),
                }])
            } else {
                result
            };
            let (look, _) = view.update(message);
            assert_eq!(rows(&view), ["a", "b", "x"], "{report_first}");
            assert_eq!(chosen(&view), ["x"], "{report_first}");
            // The look at the folder takes the old row away.
            deliver(&mut view, look).await;
            assert_eq!(rows(&view), ["b", "x"], "{report_first}");
            assert_eq!(chosen(&view), ["x"], "{report_first}");
            assert_eq!(at_cursor(&view), Some("x".into()), "{report_first}");
        }
    }

    /// The new name can be listed from before, when its file is gone but the
    /// view has not heard so.
    #[tokio::test]
    async fn a_name_taken_only_in_old_rows_makes_the_folder_list_again() {
        let folder = Folder::new(&names(&["a", "b", "x"]));
        let mut view = folder.view().await;
        std::fs::remove_file(folder.path().join("x")).unwrap();
        let task = send(&mut view, OsStr::new("a"), "x");
        let (again, _) = view.update(run(task).await);
        assert_eq!(rows(&view), ["a", "b", "x"], "no name twice");
        assert_eq!(chosen(&view), ["x"]);
        deliver(&mut view, again).await;
        assert_eq!(rows(&view), ["b", "x"]);
        assert_eq!(chosen(&view), ["x"]);
        assert_eq!(at_cursor(&view), Some("x".into()));
    }

    /// After an overflow the report may be among the lost ones.
    #[tokio::test]
    async fn a_report_lost_in_an_overflow_is_not_waited_for() {
        for result_first in [true, false] {
            let folder = Folder::new(&names(&["a", "b"]));
            let mut view = folder.view().await;
            let task = send(&mut view, OsStr::new("a"), "x");
            let mut result = Some(run(task).await);
            if result_first {
                let _ = view.update(result.take().expect("a result"));
            }
            let (list, _) = view.update(Message::Watch(vec![DirEvent::Overflow]));
            deliver(&mut view, list).await;
            if let Some(result) = result {
                let _ = view.update(result);
            }

            renamed(&mut view, &folder, "x", "a").await;
            select(&mut view, OsStr::new("a"));
            renamed(&mut view, &folder, "a", "x").await;
            assert_eq!(chosen(&view), ["x"], "result first: {result_first}");
            assert_eq!(rows(&view), ["b", "x"]);
        }
    }

    #[tokio::test]
    async fn a_failure_keeps_a_field_that_already_follows_the_new_name() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        let task = send(&mut view, OsStr::new("a"), "x");
        let _ = view.update(Message::RenameChanged("later".to_owned()));
        // Another program is quicker with the same rename.
        renamed(&mut view, &folder, "a", "x").await;
        let event = deliver(&mut view, task).await;
        assert!(matches!(event, Some(Event::Failed(..))), "{event:?}");
        assert_eq!(field(&view), Some(("x".into(), "later".to_owned())));
        assert_eq!(chosen(&view), ["x"]);
    }

    #[tokio::test]
    async fn a_field_opened_on_a_new_file_with_the_old_name_stays_on_it() {
        for opened_after in [true, false] {
            let folder = Folder::new(&names(&["a", "b"]));
            let mut view = folder.view().await;
            let task = send(&mut view, OsStr::new("a"), "x");
            let _ = view.update(Message::RenameCancelled);
            if !opened_after {
                let _ = view.update(Message::Action(Action::Rename));
            }
            let result = run(task).await;
            std::fs::write(folder.path().join("a"), b"").unwrap();
            refresh(&mut view).await;
            if opened_after {
                select(&mut view, OsStr::new("a"));
                let _ = view.update(Message::Action(Action::Rename));
            }
            let _ = view.update(Message::RenameChanged("later".to_owned()));
            let _ = view.update(result);
            let item = if opened_after { "a" } else { "x" };
            assert_eq!(field(&view), Some((item.into(), "later".to_owned())));
        }
    }

    /// Two listings can arrive in the wrong order.
    #[tokio::test]
    async fn an_old_listing_after_a_new_one_is_replaced_when_the_rename_ends() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        let task = send(&mut view, OsStr::new("a"), "x");
        let old_look = view.load();
        let old_rows = run(old_look).await;
        let result = run(task).await;
        refresh(&mut view).await;
        let _ = view.update(old_rows);
        assert_eq!(rows(&view), ["a", "b"]);
        let (again, _) = view.update(result);
        deliver(&mut view, again).await;
        assert_eq!(rows(&view), ["b", "x"]);
        assert_eq!(chosen(&view), ["x"]);
    }

    /// Another program takes the item away and uses its name again, before
    /// the rename gets to it.
    #[tokio::test]
    async fn a_failed_rename_does_not_select_a_new_file_with_the_old_name() {
        for (reported, moved) in [(false, true), (true, true), (true, false)] {
            let when = format!("reported: {reported}, moved: {moved}");
            let folder = Folder::new(&names(&["a", "b"]));
            let mut view = folder.view().await;
            let path = |name: &str| folder.path().join(name);
            let task = send(&mut view, OsStr::new("a"), "x");
            let _ = view.update(Message::RenameCancelled);
            if reported {
                // The new name is taken, so the item is in doubt.
                std::fs::write(path("x"), b"").unwrap();
                refresh(&mut view).await;
            }
            if moved {
                std::fs::rename(path("a"), path("q")).unwrap();
            } else {
                std::fs::remove_file(path("a")).unwrap();
            }
            let result = if reported {
                let event = if moved {
                    DirEvent::Renamed {
                        from: "a".into(),
                        to: "q".into(),
                    }
                } else {
                    DirEvent::Removed("a".into())
                };
                let (look, _) = view.update(Message::Watch(vec![event]));
                deliver(&mut view, look).await;
                created(&mut view, &folder, "a").await;
                run(task).await
            } else {
                let result = run(task).await;
                std::fs::write(path("a"), b"").unwrap();
                std::fs::write(path("x"), b"").unwrap();
                refresh(&mut view).await;
                result
            };
            assert!(matches!(result, Message::RenameResult(_, Err(_))), "{when}");
            let _ = view.update(result);
            assert!(rows(&view).contains(&"a".into()), "{when}");
            assert!(!chosen(&view).contains(&"a".into()), "{when}");
        }
    }

    /// The name was another file's until just now, and what happened to that
    /// file is reported late.
    #[tokio::test]
    async fn a_late_report_about_an_older_file_does_not_touch_the_renamed_one() {
        for moved in [true, false] {
            let folder = Folder::new(&names(&["a", "b"]));
            let mut view = folder.view().await;
            let path = |name: &str| folder.path().join(name);
            let older = if moved {
                std::fs::rename(path("b"), path("q")).unwrap();
                DirEvent::Renamed {
                    from: "b".into(),
                    to: "q".into(),
                }
            } else {
                std::fs::remove_file(path("b")).unwrap();
                DirEvent::Removed("b".into())
            };
            rename(&mut view, "a", "b").await;
            assert_eq!(chosen(&view), ["b"]);
            let (look, _) = view.update(Message::Watch(vec![older]));
            deliver(&mut view, look).await;
            assert_eq!(chosen(&view), ["b"], "moved: {moved}");
            report_str(&mut view, "a", "b").await;
            assert_eq!(chosen(&view), ["b"], "moved: {moved}");
            let expected: &[&str] = if moved { &["b", "q"] } else { &["b"] };
            assert_eq!(rows(&view), expected);
        }
    }

    /// The person selects another program's new `a`, which goes again.
    #[tokio::test]
    async fn a_selected_file_that_goes_during_a_rename_is_forgotten() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        let task = send(&mut view, OsStr::new("a"), "x");
        let result = run(task).await;
        std::fs::write(folder.path().join("a"), b"").unwrap();
        refresh(&mut view).await;
        select(&mut view, OsStr::new("a"));
        std::fs::remove_file(folder.path().join("a")).unwrap();
        refresh(&mut view).await;
        created(&mut view, &folder, "a").await;
        assert!(chosen(&view).is_empty());
        let _ = view.update(result);
        assert!(chosen(&view).is_empty());
    }

    #[tokio::test]
    async fn the_cursor_stays_on_the_renamed_item_when_a_row_above_it_goes() {
        for removed_first in [true, false] {
            let folder = Folder::new(&names(&["a", "b", "c", "d"]));
            let mut view = folder.view().await;
            // In a fixed order, which a real folder does not promise.
            let entries = ["a", "b", "c", "d"].map(file).to_vec();
            let _ = view.update(Message::Listed(folder.at(""), Ok(entries)));
            let _result = run(send(&mut view, OsStr::new("c"), "x")).await;
            std::fs::remove_file(folder.path().join("a")).unwrap();
            let mut batch = vec![
                DirEvent::Removed("a".into()),
                DirEvent::Renamed {
                    from: "c".into(),
                    to: "x".into(),
                },
            ];
            if !removed_first {
                batch.reverse();
            }
            let _ = view.update(Message::Watch(batch));
            assert_eq!(rows(&view), ["b", "d", "x"]);
            assert_eq!(at_cursor(&view), Some("x".into()), "{removed_first}");
        }
    }

    // ── while the renamed item is held ──────────────────────────────────

    /// Sends `a` to `x`, then lists the folder before the result has come.
    async fn held(folder: &Folder) -> (DirectoryView, Message) {
        let mut view = folder.view().await;
        let task = send(&mut view, OsStr::new("a"), "x");
        let _ = view.update(Message::RenameCancelled);
        let result = run(task).await;
        refresh(&mut view).await;
        (view, result)
    }

    fn enter(view: &mut DirectoryView) -> Option<Event> {
        view.apply_action_for_test(Action::Descend).1
    }

    /// The row the cursor was on is gone, or is another file's by now.
    #[tokio::test]
    async fn enter_opens_no_neighbour_while_the_renamed_item_is_held() {
        for new_old_name in [false, true] {
            let folder = Folder::new(&names(&["a", "b"]));
            let (mut view, result) = held(&folder).await;
            if new_old_name {
                created(&mut view, &folder, "a").await;
            }
            let event = enter(&mut view);
            assert!(event.is_none(), "{new_old_name}: {event:?}");
            let _ = view.update(Message::Action(Action::OpenContextMenu));
            assert!(chosen(&view).is_empty(), "{new_old_name}");
            let _ = view.update(Message::Menu(super::super::menu::Message::Close));

            let _ = view.update(result);
            let event = enter(&mut view);
            assert!(
                matches!(&event, Some(Event::Activated(to)) if *to == [folder.at("x")]),
                "{event:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_ctrl_click_keeps_the_held_item_in_the_selection() {
        let folder = Folder::new(&names(&["a", "b", "c"]));
        let (mut view, result) = held(&folder).await;
        view.modifiers = iced::keyboard::Modifiers::CTRL;
        let row = view.row_of(OsStr::new("b")).expect("a row");
        let _ = view.update(Message::RowClicked(row));
        let _ = view.update(result);
        let mut chosen = chosen(&view);
        chosen.sort();
        assert_eq!(chosen, ["b", "x"]);
        // The Ctrl+click was the person's last move, so the cursor stays.
        assert_eq!(at_cursor(&view), Some("b".into()));
    }

    #[tokio::test]
    async fn the_menu_key_picks_no_neighbour_after_the_selection_is_cleared() {
        let folder = Folder::new(&names(&["a", "b"]));
        let (mut view, _result) = held(&folder).await;
        let _ = view.update(Message::Context(
            super::super::context::Message::EmptyPressed,
        ));
        let close = || Message::Menu(super::super::menu::Message::Close);
        let _ = view.update(close());
        let _ = view.update(Message::Action(Action::OpenContextMenu));
        assert!(chosen(&view).is_empty());
        let _ = view.update(close());
        let event = enter(&mut view);
        assert!(event.is_none(), "{event:?}");
    }

    #[tokio::test]
    async fn ctrl_clicks_on_the_listed_new_name_have_the_last_word() {
        for (clicks, left) in [(1, vec!["x"]), (2, vec![])] {
            let folder = Folder::new(&names(&["a", "b"]));
            let (mut view, result) = held(&folder).await;
            view.modifiers = iced::keyboard::Modifiers::CTRL;
            for _ in 0..clicks {
                let row = view.row_of(OsStr::new("x")).expect("a row");
                let _ = view.update(Message::RowClicked(row));
                // Not a double-click.
                view.last_click = None;
            }
            let _ = view.update(result);
            assert_eq!(chosen(&view), left, "{clicks}");
        }
    }

    /// The rows are from before the rename when the person picks one.
    #[tokio::test]
    async fn an_old_row_picked_before_the_result_leaves_no_name_behind() {
        for listed_first in [false, true] {
            let folder = Folder::new(&names(&["a", "b"]));
            let mut view = folder.view().await;
            let task = send(&mut view, OsStr::new("a"), "x");
            let _ = view.update(Message::RenameCancelled);
            let result = run(task).await;
            if listed_first {
                let both = ["a", "b", "x"].map(file).to_vec();
                let _ = view.update(Message::Listed(folder.at(""), Ok(both)));
            }
            select(&mut view, OsStr::new("a"));
            let (look, _) = view.update(result);
            deliver(&mut view, look).await;
            refresh(&mut view).await;
            created(&mut view, &folder, "a").await;
            assert!(!chosen(&view).contains(&"a".into()), "{listed_first}");
        }
    }

    /// A listing shows the renamed item under its new name, and only then
    /// comes what happened to the file that had that name before.
    #[tokio::test]
    async fn a_late_report_about_an_older_file_leaves_a_listed_new_name() {
        for moved in [true, false] {
            let folder = Folder::new(&names(&["a", "c", "x"]));
            let mut view = folder.view().await;
            let path = |name: &str| folder.path().join(name);
            let older = if moved {
                std::fs::rename(path("x"), path("q")).unwrap();
                DirEvent::Renamed {
                    from: "x".into(),
                    to: "q".into(),
                }
            } else {
                std::fs::remove_file(path("x")).unwrap();
                DirEvent::Removed("x".into())
            };
            let task = send(&mut view, OsStr::new("a"), "x");
            let _ = view.update(Message::RenameCancelled);
            let result = run(task).await;
            refresh(&mut view).await;
            let (look, _) = view.update(Message::Watch(vec![older]));
            deliver(&mut view, look).await;
            assert!(rows(&view).contains(&"x".into()), "moved: {moved}");

            let (look, _) = view.update(result);
            deliver(&mut view, look).await;
            report_str(&mut view, "a", "x").await;
            assert_eq!(chosen(&view), ["x"], "moved: {moved}");
            assert_eq!(at_cursor(&view), Some("x".into()), "moved: {moved}");
        }
    }

    #[tokio::test]
    async fn the_view_says_why_nothing_is_selected_only_after_a_while() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        let task = send(&mut view, OsStr::new("a"), "x");
        let result = run(task).await;
        // The listing holds the item and starts the one wake-up.
        let (look, _) = view.update(Message::Action(Action::Refresh));
        let mut timer = Task::none();
        for listing in work(look).await {
            timer = view.update(listing).0;
        }
        assert!(!view.summary().waiting, "not at once");
        deliver(&mut view, timer).await;
        assert!(view.summary().waiting);
        let _ = view.update(result);
        assert!(!view.summary().waiting);
        assert_eq!(chosen(&view), ["x"]);
    }

    /// After lost reports, the report still comes if the rows are newer than
    /// the loss and still older than the rename.
    #[tokio::test]
    async fn a_report_is_awaited_when_rows_read_after_a_loss_lack_the_rename() {
        let folder = Folder::new(&names(&["a", "b"]));
        let mut view = folder.view().await;
        let task = send(&mut view, OsStr::new("a"), "x");
        let (list, _) = view.update(Message::Watch(vec![DirEvent::Overflow]));
        deliver(&mut view, list).await;
        assert_eq!(rows(&view), ["a", "b"]);
        deliver(&mut view, task).await;
        assert!(
            view.sent_renames
                .expects(&view.location, OsStr::new("a"), OsStr::new("x"))
        );
    }

    #[tokio::test]
    async fn typing_in_the_field_cancels_the_focus_owed_after_a_scroll() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.start_rename_named("a".into());
        view.refocus_on_scroll = true;
        let _ = view.update(Message::RenameChanged("b".to_owned()));
        assert!(!view.refocus_on_scroll);
    }

    // ── generated orders ────────────────────────────────────────────────

    /// A small random number generator, so that a failure can be repeated
    /// from its seed.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }

        fn name(&mut self) -> &'static str {
            ["a", "b", "x", "y"][self.below(4)]
        }
    }

    /// Work the view has asked for: first not done, then done but not heard.
    enum Pending {
        Asked(Task<Message>),
        Done(Vec<Message>),
    }

    /// A view, the folder it shows and what is on its way between them. Each
    /// file has a size of its own, so a row tells which file it is.
    struct Play {
        folder: Folder,
        view: DirectoryView,
        others: bool,
        files_made: usize,
        rename: Option<(SentRename, Pending)>,
        looks: Vec<Pending>,
        /// With whether it is about the view's own rename.
        reports: Vec<(DirEvent, bool)>,
        /// The file the person selected last.
        picked: Option<u64>,
        /// Whether that was on a row whose file was gone already. The view
        /// can't know, so a file that takes the name later passes for it.
        picked_old_row: bool,
        /// Whether `picked` was the renamed file when the rename was sent
        /// and has not been changed since.
        renamed_is_picked: bool,
        /// The file that was renamed last.
        renamed_file: Option<u64>,
        /// Whether the rename that is on its way found no file to rename.
        renamed_gone: bool,
        /// The new name of the picked file, once it was really given.
        given: Option<OsString>,
        /// The old name after a failed rename, which gives the selection
        /// back by that name.
        kept: Option<OsString>,
        /// The name another program gave the selected file, by its report.
        followed: Option<OsString>,
        log: Vec<String>,
    }

    /// The selected names that have a row, and all of them.
    struct NamesSelected {
        listed: Vec<OsString>,
        all: Vec<OsString>,
    }

    impl Play {
        async fn new(others: bool) -> Play {
            let folder = Folder::new(&[]);
            let mut view = DirectoryView::new(Location::local(folder.path()), &config());
            view.hold_notice_after = std::time::Duration::ZERO;
            let mut play = Play {
                folder,
                view,
                others,
                files_made: 0,
                rename: None,
                looks: Vec::new(),
                reports: Vec::new(),
                picked: None,
                picked_old_row: false,
                renamed_is_picked: false,
                renamed_file: None,
                renamed_gone: false,
                given: None,
                kept: None,
                followed: None,
                log: Vec::new(),
            };
            for name in ["a", "b"] {
                play.make(name);
            }
            play.reports.clear();
            let listing = play.view.load();
            deliver(&mut play.view, listing).await;
            play
        }

        fn on_disk(&self, name: &str) -> bool {
            self.folder.path().join(name).exists()
        }

        /// The file that has `name` on disk now.
        fn file_called(&self, name: &OsStr) -> Option<u64> {
            let data = std::fs::metadata(self.folder.path().join(name));
            data.ok().map(|data| data.len())
        }

        fn make(&mut self, name: &str) {
            self.files_made += 1;
            let path = self.folder.path().join(name);
            std::fs::write(path, vec![0; self.files_made]).unwrap();
            self.reports.push((DirEvent::Created(name.into()), false));
        }

        fn names_selected(&self) -> NamesSelected {
            NamesSelected {
                listed: self.selected().into_iter().map(|(name, _)| name).collect(),
                all: chosen(&self.view),
            }
        }

        /// The selected rows: name and file.
        fn selected(&self) -> Vec<(OsString, u64)> {
            let entries = self.view.selected_entries();
            entries.iter().map(|e| (e.name.clone(), e.size)).collect()
        }

        fn another_program(&mut self, dice: &mut Dice) {
            let (from, to) = (dice.name(), dice.name());
            let path = |name: &str| self.folder.path().join(name);
            match (self.on_disk(from), self.on_disk(to)) {
                (false, _) => {
                    self.make(from);
                    self.log.push(format!("other makes {from}"));
                }
                (true, false) => {
                    std::fs::rename(path(from), path(to)).unwrap();
                    let renamed = DirEvent::Renamed {
                        from: from.into(),
                        to: to.into(),
                    };
                    self.reports.push((renamed, false));
                    self.log.push(format!("other renames {from} to {to}"));
                }
                (true, true) => {
                    std::fs::remove_file(path(from)).unwrap();
                    self.reports.push((DirEvent::Removed(from.into()), false));
                    self.log.push(format!("other deletes {from}"));
                }
            }
        }

        fn pick(&mut self, dice: &mut Dice) -> bool {
            let rows = rows(&self.view);
            if rows.is_empty() {
                return false;
            }
            let name = &rows[dice.below(rows.len())];
            select(&mut self.view, name);
            self.log.push(format!("select {name:?}"));
            self.picked = self.selected().first().map(|(_, file)| *file);
            self.picked_old_row = self.file_called(name) != self.picked;
            self.renamed_is_picked = false;
            self.given = None;
            self.kept = None;
            self.followed = None;
            true
        }

        fn send(&mut self, dice: &mut Dice) {
            if self.rename.is_some() || !self.pick(dice) {
                return;
            }
            let to = dice.name();
            let _ = self.view.update(Message::RenameCancelled);
            let _ = self.view.update(Message::Action(Action::Rename));
            let _ = self.view.update(Message::RenameChanged(to.to_owned()));
            if self.view.update(Message::RenameSubmitted).1.is_none() {
                return;
            }
            let task = self.view.submit_rename();
            let sent = self.view.rename_state().and_then(|s| s.sent.clone());
            let sent = sent.expect("a rename was sent");
            self.log.push(format!("send {:?} to {to}", sent.old_name));
            self.rename = Some((sent, Pending::Asked(task)));
            self.renamed_is_picked = true;
            match dice.below(3) {
                0 => drop(self.view.update(Message::RenameCancelled)),
                1 => drop(self.view.update(Message::RenameChanged("later".into()))),
                _ => {}
            }
        }

        /// The rename moves one step on: done on disk, then heard of.
        async fn rename_goes_on(&mut self) {
            match self.rename.take() {
                Some((sent, Pending::Asked(task))) => {
                    let file = self.file_called(&sent.old_name);
                    // A held item is selected too: it comes back.
                    let on_it = chosen(&self.view).contains(&sent.old_name)
                        || self.view.selection.waiting_for().is_some();
                    self.renamed_gone = file.is_none();
                    let done = work(task).await;
                    let worked = matches!(done[..], [Message::RenameResult(_, Ok(()))]);
                    self.log.push(format!("rename done, worked: {worked}"));
                    if worked {
                        self.renamed_file = file;
                        if self.renamed_is_picked || on_it || file == self.picked {
                            self.given = Some(sent.new_name.clone());
                        }
                        let (from, to) = (sent.old_name.clone(), sent.new_name.clone());
                        self.reports.push((DirEvent::Renamed { from, to }, true));
                    }
                    self.rename = Some((sent, Pending::Done(done)));
                }
                Some((sent, Pending::Done(messages))) => {
                    self.log.push("result".to_owned());
                    let worked = matches!(messages[..], [Message::RenameResult(_, Ok(()))]);
                    for message in messages {
                        let (task, _) = self.view.update(message);
                        self.looks.push(Pending::Asked(task));
                    }
                    // Without other programs nothing excuses a lost
                    // selection. After a failure the old row has to be there
                    // still: an old listing can have taken it away. Its row
                    // can also be left from before an earlier rename, and then
                    // there was no file to keep selected.
                    if worked && self.picked == self.renamed_file {
                        // Picked under its old name, after the rename.
                        self.given = Some(sent.new_name.clone());
                    }
                    if !worked {
                        self.kept = Some(sent.old_name.clone());
                    }
                    let name = if worked { sent.new_name } else { sent.old_name };
                    let there = worked || (!self.renamed_gone && self.view.has_entry(&name));
                    if self.renamed_is_picked && !self.others && there {
                        assert_eq!(chosen(&self.view), [name], "{:#?}", self.log);
                    }
                }
                None => {}
            }
        }

        fn refresh(&mut self) {
            let (task, _) = self.view.update(Message::Action(Action::Refresh));
            self.looks.push(Pending::Asked(task));
            self.log.push("F5".to_owned());
        }

        /// One look at the folder moves one step on.
        async fn look_goes_on(&mut self, dice: &mut Dice) {
            if self.looks.is_empty() {
                return;
            }
            let at = dice.below(self.looks.len());
            match self.looks.remove(at) {
                Pending::Asked(task) => {
                    let done = work(task).await;
                    if !done.is_empty() {
                        self.log.push(format!("look {at} done"));
                        self.looks.insert(at, Pending::Done(done));
                    }
                }
                Pending::Done(messages) => {
                    self.log.push(format!("look {at} heard"));
                    for message in messages {
                        let (task, _) = self.view.update(message);
                        self.looks.push(Pending::Asked(task));
                    }
                }
            }
        }

        fn hear_reports(&mut self, count: usize) {
            let batch: Vec<_> = self.reports.drain(..count).collect();
            self.log.push(format!("reports {batch:?}"));
            let events = batch.iter().map(|(event, _)| event.clone()).collect();
            let (task, _) = self.view.update(Message::Watch(events));
            self.looks.push(Pending::Asked(task));
            let chosen = chosen(&self.view);
            for (event, own) in batch {
                if let DirEvent::Renamed { to, .. } = event
                    && !own
                    && chosen.contains(&to)
                {
                    self.followed = Some(to);
                }
            }
        }

        async fn step(&mut self, dice: &mut Dice) {
            let before = self.names_selected();
            match dice.below(if self.others { 12 } else { 10 }) {
                0 => self.send(dice),
                1..=3 => self.rename_goes_on().await,
                4 => self.refresh(),
                5 | 6 => self.look_goes_on(dice).await,
                7 | 8 => {
                    let count = dice.below(self.reports.len() + 1);
                    self.hear_reports(count);
                }
                9 => drop(self.pick(dice)),
                _ => self.another_program(dice),
            }
            self.check(&before);
        }

        /// No name is listed twice, and what is selected is the file the
        /// person picked, or nothing.
        fn check(&mut self, before: &NamesSelected) {
            let mut listed: Vec<_> = self.view.entries.iter().map(|e| &e.name).collect();
            listed.sort();
            let count = listed.len();
            listed.dedup();
            assert_eq!(listed.len(), count, "a name twice: {:#?}", self.log);

            // An old listing without the new name can cost the selection.
            if let Some((sent, Pending::Done(_))) = &self.rename
                && !self.reports.iter().any(|(_, own)| *own)
                && !self.view.has_entry(&sent.new_name)
            {
                self.renamed_is_picked = false;
            }

            let selected = self.selected();
            assert!(selected.len() <= 1, "{selected:?}: {:#?}", self.log);
            let Some((name, file)) = selected.first() else {
                return;
            };
            // The row can be out of date, or the disk ahead of the view. It
            // is wrong only if neither is the picked file.
            if self.given.as_ref() == Some(name) {
                return;
            }
            if Some(*file) == self.picked || self.file_called(name) == self.picked {
                return;
            }
            // Names can't tell everything. The selected name can stay the
            // same while its row shows another file: an old look at the
            // folder arrived, or another program replaced the file and the
            // view saw no moment without it. That is excused unless the
            // rows gave a hint, by listing the new name too. The view also
            // follows a rename by another program that it hears of late.
            let running = self.rename.as_ref();
            let running = running.filter(|(sent, _)| sent.old_name == *name);
            // A rename that has failed on disk gave nothing the new name, so
            // that row is another file's and hints at nothing.
            let explained = running.is_some_and(|(sent, work)| {
                let failed = matches!(work, Pending::Done(done)
                    if matches!(done[..], [Message::RenameResult(_, Err(_))]));
                !failed && self.view.has_entry(&sent.new_name)
            });
            let same_name = before.listed.contains(name);
            let replaced = (same_name || self.kept.as_ref() == Some(name)) && !explained;
            // Deleted, and made again by another program: not about renames.
            let came_back = before.all.contains(name) && running.is_none();
            let followed = self.followed.as_ref() == Some(name);
            assert!(
                self.picked_old_row || replaced || came_back || followed,
                "{name:?} is file {file}, not {:?}: {:#?}",
                self.picked,
                self.log
            );
            self.picked = Some(*file);
        }

        /// Everything on its way arrives, and the rows are right.
        async fn settle(&mut self, dice: &mut Dice) {
            while self.rename.is_some() || !self.looks.is_empty() || !self.reports.is_empty() {
                let before = self.names_selected();
                self.rename_goes_on().await;
                self.check(&before);
                let before = self.names_selected();
                self.hear_reports(self.reports.len());
                self.check(&before);
                while !self.looks.is_empty() {
                    let before = self.names_selected();
                    self.look_goes_on(dice).await;
                    self.check(&before);
                }
            }
            refresh(&mut self.view).await;
            let on_disk = ["a", "b", "x", "y"].into_iter();
            let on_disk: Vec<_> = on_disk.filter(|name| self.on_disk(name)).collect();
            assert_eq!(rows(&self.view), on_disk, "{:#?}", self.log);
        }
    }

    async fn play(seed: u64, others: bool) {
        // Spread out, because small seeds start with small numbers.
        let mut dice = Dice(0x9E37_79B9_7F4A_7C15_u64.wrapping_mul(seed));
        let mut play = Play::new(others).await;
        play.log.push(format!("seed {seed}, others: {others}"));
        for _ in 0..30 {
            play.step(&mut dice).await;
        }
        play.settle(&mut dice).await;
    }

    #[tokio::test]
    async fn no_order_of_events_selects_another_file_or_lists_a_name_twice() {
        for others in [false, true] {
            for seed in 1..=2000 {
                play(seed, others).await;
            }
        }
    }

    /// Orders that longer runs found, kept because the short run has none
    /// like them: a rename of a file that was gone already, and a new name
    /// that another file had while the rename failed.
    #[tokio::test]
    async fn orders_from_longer_runs_pass() {
        for seed in [13567, 42576] {
            play(seed, false).await;
        }
        for seed in [16677, 60381] {
            play(seed, true).await;
        }
    }
}
