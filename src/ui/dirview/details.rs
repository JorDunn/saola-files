//! Reading the size and date of files the watcher reports, without ever
//! showing older details over newer ones.
//!
//! Two reads that run at once can answer in either order, so only one runs
//! at a time. Names reported meanwhile wait, and one more read starts for
//! them when it answers. A file that changes all the time is therefore still
//! shown changing, one read behind.
//!
//! A listing reads the same details, so the two are kept apart:
//!
//! - while a listing is on the way, a read only adds and removes rows. It
//!   cannot be told which of the two looked at a file last, so the details
//!   of a listed row are left alone, and read once more when the listing
//!   has landed;
//! - the answer of a read that a listing started or landed after is not
//!   applied, and its names are read again;
//! - a file removed while the listing was on the way is taken out of it.
//!
//! No clock is involved: the rules are about which answer was asked for
//! first.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};

use iced::Task;

use crate::core::fs::entry::FileEntry;
use crate::core::vfs::Location;

use super::old_rows::AwaitedTarget;
use super::{DirectoryView, Event, Message};

/// What a read says of each name: its details, or `None` when it is not there.
type Results = Vec<(OsString, Option<FileEntry>)>;

/// The reads of one view's folder.
#[derive(Debug, Default)]
pub(super) struct DetailsReads {
    /// Names to read as soon as a read may start.
    waiting: HashSet<OsString>,
    running: Option<Running>,
    /// The number of the last read started, never used twice: it tells the
    /// running read from one of a folder left since.
    last: u64,
    /// Names to read again once no listing is on the way.
    after_listing: HashSet<OsString>,
    /// Names removed while a listing was on the way.
    removed_from_listing: HashSet<OsString>,
}

/// The one read under way.
#[derive(Debug)]
struct Running {
    number: u64,
    names: Vec<OsString>,
    /// A listing has started or landed since.
    overtaken: bool,
    /// Names whose answer is about a file that had the name before.
    void: HashSet<OsString>,
}

impl DetailsReads {
    /// The view left the folder: nothing asked about it matters any more.
    pub(super) fn leave(&mut self) {
        self.waiting.clear();
        self.running = None;
        self.after_listing.clear();
        self.removed_from_listing.clear();
    }

    /// A listing has started or landed: the running read may be older.
    pub(super) fn overtake(&mut self) {
        if let Some(running) = self.running.as_mut() {
            running.overtaken = true;
        }
    }

    /// Another item may have `name` now than when the running read was asked
    /// for.
    pub(super) fn void(&mut self, name: &OsStr) {
        if let Some(running) = self.running.as_mut() {
            running.void.insert(name.to_owned());
        }
    }

    /// The watcher says `name` is gone. `listing_awaited`: a listing that
    /// may still hold it is on the way.
    pub(super) fn removed(&mut self, name: &OsStr, listing_awaited: bool) {
        self.void(name);
        if listing_awaited {
            self.removed_from_listing.insert(name.to_owned());
        }
    }

    /// The watcher says `name` is there.
    pub(super) fn present(&mut self, name: &OsStr) {
        self.removed_from_listing.remove(name);
    }

    /// Drops the removed names: reports were lost, so one may be back
    /// without a word, or no listing that could hold one is left.
    pub(super) fn forget_removed(&mut self) {
        self.removed_from_listing.clear();
    }

    pub(super) fn want(&mut self, names: impl IntoIterator<Item = OsString>) {
        self.waiting.extend(names);
    }

    /// The number and names of a new read, unless one is running or there
    /// is nothing to read.
    fn start(&mut self) -> Option<(u64, Vec<OsString>)> {
        if self.running.is_some() || self.waiting.is_empty() {
            return None;
        }
        self.last = self.last.wrapping_add(1);
        let names: Vec<OsString> = self.waiting.drain().collect();
        self.running = Some(Running {
            number: self.last,
            names: names.clone(),
            overtaken: false,
            void: HashSet::new(),
        });
        Some((self.last, names))
    }

    /// The read `number` has answered with `results`: those still to be
    /// applied. `None` when nothing of it may be.
    fn answered(&mut self, number: u64, mut results: Results) -> Option<Results> {
        let running = self.running.take_if(|running| running.number == number)?;
        if running.overtaken {
            self.waiting.extend(running.names);
            return None;
        }
        // "Gone" is not believed for a name reported again since.
        results.retain(|(name, entry)| {
            !running.void.contains(name) && (entry.is_some() || !self.waiting.contains(name))
        });
        // Only the names it was asked about, to read them again.
        let again = running.names.into_iter();
        self.waiting
            .extend(again.filter(|name| running.void.contains(name)));
        Some(results)
    }

    /// `results` were read while a listing was on the way, which may be
    /// older or newer than them: they are all read again after it.
    fn answered_before_listing(&mut self, results: &Results) {
        for (name, entry) in results {
            self.after_listing.insert(name.clone());
            match entry {
                Some(_) => self.present(name),
                None => {
                    self.removed_from_listing.insert(name.clone());
                }
            }
        }
    }

    /// No listing is on the way any more.
    fn no_listing_awaited(&mut self) {
        self.waiting.extend(self.after_listing.drain());
    }

    /// What was removed while listings were on the way, kept while another
    /// one, which may still hold it, is to come.
    fn removed_names(&mut self, more_to_come: bool) -> HashSet<OsString> {
        if more_to_come {
            self.removed_from_listing.clone()
        } else {
            std::mem::take(&mut self.removed_from_listing)
        }
    }
}

impl DirectoryView {
    /// Whether a listing of this folder is still to come.
    pub(super) fn listing_awaited(&self) -> bool {
        self.awaited_target == AwaitedTarget::Awaited || self.reading_unanswered()
    }

    /// Starts reading what waits to be read, if nothing is in the way.
    pub(super) fn read_details(&mut self) -> Task<Message> {
        if !self.listing_awaited() {
            self.details.no_listing_awaited();
        }
        let Some((number, names)) = self.details.start() else {
            return Task::none();
        };
        let location = self.location.clone();
        let message_location = self.location.clone();
        Task::perform(
            async move {
                let backend = crate::modules::resolve(&location);
                let mut results = Vec::with_capacity(names.len());
                for name in names {
                    let entry = match &backend {
                        Some(backend) => backend.metadata(&location.join(&name)).await.ok(),
                        None => None,
                    };
                    results.push((name, entry));
                }
                results
            },
            move |results| Message::DetailsRead(number, message_location.clone(), results),
        )
    }

    /// `update`'s `Message::DetailsRead` arm.
    pub(super) fn on_details_read(
        &mut self,
        number: u64,
        location: Location,
        results: Results,
    ) -> (Task<Message>, Option<Event>) {
        let (task, event) = match self.details.answered(number, results) {
            Some(mut results) => {
                if self.listing_awaited() {
                    self.details.answered_before_listing(&results);
                    let listed: HashSet<&OsStr> = self
                        .entries
                        .iter()
                        .map(|entry| entry.name.as_os_str())
                        .collect();
                    results.retain(|(name, entry)| {
                        entry.is_none() || !listed.contains(name.as_os_str())
                    });
                }
                self.update(Message::WatchRefreshed(location, results))
            }
            None => (Task::none(), None),
        };
        (Task::batch([task, self.read_details()]), event)
    }

    /// A listing has landed: takes out of it what was removed while it was
    /// on the way.
    pub(super) fn drop_removed_from(&mut self, entries: &mut Vec<FileEntry>) {
        self.details.overtake();
        let more_to_come = self.listing_awaited();
        let removed = self.details.removed_names(more_to_come);
        if !removed.is_empty() {
            entries.retain(|entry| !removed.contains(&entry.name));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use iced::Task;

    use super::super::test_support::*;
    use super::super::{DirectoryView, Message};
    use crate::core::vfs::{DirEvent, Location, VfsError};
    use crate::keymap::Action;

    /// A folder on disk, removed on drop.
    struct Folder(PathBuf);

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Folder {
        fn new(label: &str) -> Folder {
            let root = std::env::temp_dir().join(format!(
                "skidbladnir-details-{}-{label}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir(&root).expect("a temporary directory");
            Folder(root)
        }

        fn write(&self, name: &str, size: usize) {
            std::fs::write(self.0.join(name), vec![b'x'; size]).expect("written");
        }

        fn remove(&self, name: &str) {
            std::fs::remove_file(self.0.join(name)).expect("removed");
        }

        fn location(&self) -> Location {
            Location::local(&self.0)
        }

        /// A view that has listed the folder as it is now.
        async fn view(&self) -> DirectoryView {
            let mut view = DirectoryView::new(self.location(), &config());
            let listing = view.load();
            for message in run(listing).await {
                let _ = view.update(message);
            }
            view
        }
    }

    /// Runs `task` and returns what it says, without telling the view: the
    /// test decides when each answer arrives, and so which read is slow.
    async fn run(task: Task<Message>) -> Vec<Message> {
        use futures::StreamExt;
        use iced_test::runtime::{Action, task};
        let mut messages = Vec::new();
        if let Some(mut stream) = task::into_stream(task) {
            while let Some(action) = stream.next().await {
                if let Action::Output(message) = action {
                    messages.push(message);
                }
            }
        }
        messages
    }

    /// Delivers `messages`, and the answers to whatever they start, until
    /// nothing is left.
    async fn settle(view: &mut DirectoryView, mut messages: Vec<Message>) {
        while !messages.is_empty() {
            let (task, _) = view.update(messages.remove(0));
            messages.extend(run(task).await);
        }
    }

    fn changed(view: &mut DirectoryView, name: &str) -> Task<Message> {
        view.update(Message::Watch(vec![DirEvent::Changed(name.into())]))
            .0
    }

    fn removed(view: &mut DirectoryView, name: &str) -> Task<Message> {
        view.update(Message::Watch(vec![DirEvent::Removed(name.into())]))
            .0
    }

    fn size(view: &DirectoryView, name: &str) -> Option<u64> {
        let entry = view.entries.iter().find(|entry| entry.name == name);
        entry.map(|entry| entry.size)
    }

    impl DirectoryView {
        /// What `app/dbus.rs` sends for a "show in folder" request.
        fn load_target(&mut self, folder: Location) -> Task<Message> {
            let listed = folder.clone();
            Task::perform(
                async move {
                    let backend = crate::modules::resolve(&listed).expect("a backend");
                    backend.list(&listed).await
                },
                move |result| Message::TargetResolved(folder, None, result),
            )
        }
    }

    #[tokio::test]
    async fn a_first_read_that_finishes_last_does_not_replace_the_newer_details() {
        let folder = Folder::new("reverse");
        folder.write("a", 1);
        let mut view = folder.view().await;

        folder.write("a", 2);
        let first = changed(&mut view, "a");
        let first = run(first).await;
        folder.write("a", 3);
        let second = changed(&mut view, "a");
        let second = run(second).await;

        settle(&mut view, second).await;
        settle(&mut view, first).await;

        assert_eq!(size(&view, "a"), Some(3));
    }

    #[tokio::test]
    async fn a_read_from_before_a_listing_does_not_replace_its_rows() {
        let folder = Folder::new("listing");
        folder.write("a", 1);
        let mut view = folder.view().await;

        folder.write("a", 2);
        let read = changed(&mut view, "a");
        let read = run(read).await;
        folder.write("a", 3);
        let listing = view.load();
        let listing = run(listing).await;

        settle(&mut view, listing).await;
        settle(&mut view, read).await;

        assert_eq!(size(&view, "a"), Some(3));
    }

    #[tokio::test]
    async fn an_older_listing_does_not_replace_newer_details() {
        let folder = Folder::new("older-listing");
        folder.write("a", 1);
        let mut view = folder.view().await;

        let listing = view.load();
        let listing = run(listing).await;
        folder.write("a", 2);
        let read = changed(&mut view, "a");
        let read = run(read).await;

        settle(&mut view, read).await;
        settle(&mut view, listing).await;

        assert_eq!(size(&view, "a"), Some(2));
    }

    #[tokio::test]
    async fn an_older_listing_does_not_replace_a_newer_one() {
        let folder = Folder::new("two-listings");
        folder.write("a", 1);
        let mut view = folder.view().await;

        let first = view.load();
        let first = run(first).await;
        folder.write("a", 2);
        let second = view.load();
        let second = run(second).await;

        settle(&mut view, second).await;
        settle(&mut view, first).await;

        assert_eq!(size(&view, "a"), Some(2));
    }

    #[tokio::test]
    async fn a_file_removed_during_a_read_does_not_come_back() {
        let folder = Folder::new("removed");
        folder.write("a", 1);
        let mut view = folder.view().await;

        let read = changed(&mut view, "a");
        let read = run(read).await;
        folder.remove("a");
        let gone = removed(&mut view, "a");

        settle(&mut view, read).await;
        let gone = run(gone).await;
        settle(&mut view, gone).await;

        assert_eq!(size(&view, "a"), None);
    }

    #[tokio::test]
    async fn a_file_removed_during_a_listing_does_not_come_back() {
        let folder = Folder::new("removed-listing");
        folder.write("a", 1);
        let mut view = folder.view().await;

        let listing = view.load();
        let listing = run(listing).await;
        folder.remove("a");
        let gone = removed(&mut view, "a");

        for message in listing {
            let (task, _) = view.update(message);
            assert_eq!(size(&view, "a"), None, "not even until the next read");
            settle(&mut view, run(task).await).await;
        }
        settle(&mut view, run(gone).await).await;

        assert_eq!(size(&view, "a"), None);
    }

    #[tokio::test]
    async fn a_file_made_or_gone_during_a_listing_shows_before_it_lands() {
        let folder = Folder::new("during-listing");
        folder.write("old", 1);
        let mut view = folder.view().await;

        let listing = view.load();
        let listing = run(listing).await;
        folder.write("new", 2);
        let made = changed(&mut view, "new");
        settle(&mut view, run(made).await).await;
        assert_eq!(size(&view, "new"), Some(2));
        folder.remove("old");
        let gone = changed(&mut view, "old");
        settle(&mut view, run(gone).await).await;
        assert_eq!(size(&view, "old"), None);

        settle(&mut view, listing).await;

        // The listing knew neither, and both are put right after it.
        assert_eq!(size(&view, "new"), Some(2));
        assert_eq!(size(&view, "old"), None);
    }

    #[tokio::test]
    async fn a_read_answered_between_two_listings_does_not_stay_older_than_the_second() {
        let folder = Folder::new("between");
        folder.write("a", 1);
        let mut view = folder.view().await;

        let first = view.load();
        let first = run(first).await;
        let second = view.load();
        settle(&mut view, first).await;
        folder.write("a", 2);
        let second = run(second).await;
        folder.write("a", 3);
        let read = changed(&mut view, "a");
        settle(&mut view, run(read).await).await;
        settle(&mut view, second).await;

        assert_eq!(size(&view, "a"), Some(3));
    }

    /// Selects `from`, F2, types the name of a folder, Enter: the returned
    /// rename will be refused when it runs.
    fn refused_rename(view: &mut DirectoryView, from: &str, taken: &str) -> Task<Message> {
        let row = (0..view.visible.len())
            .find(|&row| view.entry_at(row).is_some_and(|entry| entry.name == from))
            .expect("a row");
        view.selection.click(row, from.into());
        let _ = view.update(Message::Action(Action::Rename));
        let _ = view.update(Message::RenameChanged(taken.to_owned()));
        let _ = view.update(Message::RenameSubmitted);
        view.submit_rename()
    }

    #[tokio::test]
    async fn a_refused_rename_and_listings_out_of_order_do_not_freeze_the_sizes() {
        let folder = Folder::new("refused");
        folder.write("a", 1);
        std::fs::create_dir(folder.0.join("taken")).expect("a folder");
        let mut view = folder.view().await;

        let rename = refused_rename(&mut view, "a", "taken");
        let first = view.load();
        let first = run(first).await;
        let second = view.load();
        let second = run(second).await;
        settle(&mut view, second).await;
        settle(&mut view, first).await;
        settle(&mut view, run(rename).await).await;

        assert!(!view.is_loading());
        folder.write("a", 4);
        let read = changed(&mut view, "a");
        settle(&mut view, run(read).await).await;
        assert_eq!(size(&view, "a"), Some(4));
    }

    #[tokio::test]
    async fn a_file_removed_with_two_listings_on_the_way_does_not_come_back() {
        let folder = Folder::new("two-removed");
        folder.write("a", 1);
        let mut view = folder.view().await;

        let first = view.load();
        let first = run(first).await;
        let second = view.load();
        let second = run(second).await;
        folder.remove("a");
        let gone = removed(&mut view, "a");
        settle(&mut view, run(gone).await).await;
        settle(&mut view, first).await;
        settle(&mut view, second).await;

        assert_eq!(size(&view, "a"), None);
    }

    /// The listing of a "show in folder" request, as the app asks for it.
    async fn target(view: &mut DirectoryView, folder: &Folder) -> Vec<Message> {
        view.expect_target();
        let listed = view.load_target(folder.location());
        run(listed).await
    }

    #[tokio::test]
    async fn an_older_listing_answered_after_a_requested_one_does_not_keep_its_rows() {
        let folder = Folder::new("target-first");
        folder.write("a", 1);
        folder.write("b", 1);
        let mut view = folder.view().await;

        let older = view.load();
        let older = run(older).await;
        let shown = target(&mut view, &folder).await;
        settle(&mut view, shown).await;
        folder.write("a", 3);
        let read = changed(&mut view, "a");
        settle(&mut view, run(read).await).await;
        folder.remove("b");
        let gone = removed(&mut view, "b");
        settle(&mut view, run(gone).await).await;
        settle(&mut view, older).await;

        assert_eq!(size(&view, "a"), Some(3));
        assert_eq!(size(&view, "b"), None);
    }

    #[tokio::test]
    async fn a_requested_listing_from_before_lost_reports_does_not_keep_its_rows() {
        let folder = Folder::new("target-overflow");
        folder.write("a", 1);
        let mut view = folder.view().await;

        let shown = target(&mut view, &folder).await;
        folder.write("a", 3);
        let reload = view.update(Message::Watch(vec![DirEvent::Overflow])).0;
        settle(&mut view, run(reload).await).await;
        settle(&mut view, shown).await;

        assert_eq!(size(&view, "a"), Some(3));
    }

    #[tokio::test]
    async fn a_listing_that_a_newer_one_has_passed_does_not_stop_reads() {
        let folder = Folder::new("hanging");
        folder.write("a", 1);
        let mut view = folder.view().await;

        // Never answers.
        let _hanging = view.load();
        let second = view.load();
        settle(&mut view, run(second).await).await;
        folder.write("a", 2);
        let read = changed(&mut view, "a");
        settle(&mut view, run(read).await).await;

        assert_eq!(size(&view, "a"), Some(2));
    }

    #[tokio::test]
    async fn a_request_met_from_newer_rows_lets_the_waiting_reads_start() {
        let folder = Folder::new("target-waited");
        folder.write("a", 1);
        let mut view = folder.view().await;

        let shown = target(&mut view, &folder).await;
        let listing = view.load();
        settle(&mut view, run(listing).await).await;
        folder.write("a", 2);
        let read = changed(&mut view, "a");
        settle(&mut view, run(read).await).await;
        settle(&mut view, shown).await;

        assert_eq!(size(&view, "a"), Some(2));
    }

    #[tokio::test]
    async fn an_old_listing_applied_during_a_refused_rename_is_read_over() {
        let folder = Folder::new("left-refused");
        folder.write("a", 1);
        std::fs::create_dir(folder.0.join("taken")).expect("a folder");
        let mut view = folder.view().await;

        let before = view.load();
        let before = run(before).await;
        folder.write("a", 4);
        let away = view.navigate(Location::local(folder.0.join("taken")));
        drop(away);
        let back = view.navigate(folder.location());
        settle(&mut view, run(back).await).await;
        let rename = refused_rename(&mut view, "a", "taken");
        settle(&mut view, before).await;
        settle(&mut view, run(rename).await).await;

        assert_eq!(size(&view, "a"), Some(4));
    }

    #[tokio::test]
    async fn a_listing_that_is_dropped_is_not_waited_for() {
        let folder = Folder::new("dropped");
        folder.write("a", 1);
        let mut view = folder.view().await;

        drop(view.load());
        folder.write("a", 2);
        let read = changed(&mut view, "a");
        settle(&mut view, run(read).await).await;

        assert_eq!(size(&view, "a"), Some(2));
    }

    #[tokio::test]
    async fn a_read_of_a_folder_left_since_is_dropped() {
        let folder = Folder::new("left");
        folder.write("a", 1);
        let mut view = folder.view().await;

        folder.write("a", 2);
        let read = changed(&mut view, "a");
        let read = run(read).await;
        folder.write("a", 3);
        let away = view.navigate(Location::local(folder.0.join("elsewhere")));
        let back = view.navigate(folder.location());
        drop(away);
        settle(&mut view, run(back).await).await;
        settle(&mut view, read).await;

        assert_eq!(size(&view, "a"), Some(3));
    }

    #[tokio::test]
    async fn many_changes_leave_the_selection_and_an_open_rename_field_alone() {
        let folder = Folder::new("many");
        let names: Vec<String> = (0..500).map(|n| format!("f{n:03}")).collect();
        for name in &names {
            folder.write(name, 1);
        }
        let mut view = folder.view().await;
        let _ = view.update(Message::Action(Action::MoveCursorDown));
        let _ = view.update(Message::Action(Action::Rename));
        let _ = view.update(Message::RenameChanged("typed".to_owned()));
        let field = view.rename.as_ref().map(|state| state.original.clone());
        let selected = view.selected_count();

        for name in &names {
            folder.write(name, 2);
        }
        let events = names.iter().map(|n| DirEvent::Changed(n.into())).collect();
        let read = view.update(Message::Watch(events)).0;
        settle(&mut view, run(read).await).await;

        assert!(view.entries.iter().all(|entry| entry.size == 2));
        assert_eq!(view.entries.len(), names.len());
        assert_eq!(view.selected_count(), selected);
        let state = view.rename.as_ref().expect("the field");
        assert_eq!(Some(state.original.clone()), field);
        assert_eq!(state.buffer, "typed");
    }

    /// A small generator, so that a failing order can be run again.
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) as usize % limit
        }
    }

    const NAMES: [&str; 4] = ["a", "b", "c", "d"];

    /// What a task is, for the operations that pick one.
    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Listing,
        /// The listing of a "show in folder" request.
        Target,
        Other,
    }

    /// A folder that changes while its view is told late, in any order. The
    /// disk is the model: in the end the rows must say what it says.
    struct World {
        folder: Folder,
        view: DirectoryView,
        /// Work that has not looked at the disk yet.
        tasks: Vec<(Kind, Task<Message>)>,
        /// Answers the view has not heard.
        messages: Vec<(Kind, Message)>,
        /// Changes the watcher has not reported yet, in order.
        unreported: Vec<DirEvent>,
        clock: usize,
    }

    impl World {
        fn path(&self, name: &str) -> PathBuf {
            self.folder.0.join(name)
        }

        fn write(&mut self, name: &str) {
            self.clock += 1;
            self.folder.write(name, self.clock);
            self.unreported.push(DirEvent::Changed(name.into()));
        }

        fn remove(&mut self, name: &str) {
            if std::fs::remove_file(self.path(name)).is_ok() {
                self.unreported.push(DirEvent::Removed(name.into()));
            }
        }

        fn rename(&mut self, from: &str, to: &str) {
            if from != to && std::fs::rename(self.path(from), self.path(to)).is_ok() {
                let (from, to) = (from.into(), to.into());
                self.unreported.push(DirEvent::Renamed { from, to });
            }
        }

        fn update(&mut self, message: Message) {
            let (task, _) = self.view.update(message);
            self.tasks.push((Kind::Other, task));
        }

        fn report(&mut self) {
            if !self.unreported.is_empty() {
                let event = self.unreported.remove(0);
                self.update(Message::Watch(vec![event]));
            }
        }

        async fn run(&mut self, which: usize) {
            let (kind, task) = self.tasks.remove(which);
            let answers = run(task).await;
            self.messages.extend(answers.into_iter().map(|m| (kind, m)));
        }

        fn hear(&mut self, which: usize) {
            let (_, message) = self.messages.remove(which);
            self.update(message);
        }

        fn list(&mut self) {
            let task = self.view.load();
            self.tasks.push((Kind::Listing, task));
        }

        fn drop_waiting(&mut self, kind: Kind) {
            self.tasks.retain(|(k, _)| *k != kind);
            self.messages.retain(|(k, _)| *k != kind);
        }

        /// A newer request takes the place of the one before.
        fn show_in_folder(&mut self) {
            self.drop_waiting(Kind::Target);
            self.view.expect_target();
            let task = self.view.load_target(self.folder.location());
            self.tasks.push((Kind::Target, task));
        }

        /// The service aborts the listing it started a window with, and
        /// lists the folder anew.
        fn abort_start(&mut self) {
            self.drop_waiting(Kind::Target);
            let task = self.view.list_again();
            self.tasks.push((Kind::Listing, task));
        }

        fn lose_reports(&mut self) {
            self.unreported.clear();
            let (task, _) = self.view.update(Message::Watch(vec![DirEvent::Overflow]));
            self.tasks.push((Kind::Listing, task));
        }

        /// The first listing waiting fails.
        fn fail(&mut self) {
            let found = self.messages.iter_mut().find_map(|(_, m)| match m {
                Message::Read(_, _, result) => Some(result),
                _ => None,
            });
            if let Some(result) = found {
                *result = Err(VfsError::Other {
                    message: "gone".to_owned(),
                });
            }
        }

        fn rename_is_refused(&mut self, name: &str) {
            if !self.view.entries.iter().any(|entry| entry.name == name) {
                return;
            }
            let _ = self.view.update(Message::RenameCancelled);
            let task = refused_rename(&mut self.view, name, "taken");
            self.tasks.push((Kind::Other, task));
        }

        fn leave_and_return(&mut self) {
            let elsewhere = Location::local(self.path("taken"));
            let away = self.view.navigate(elsewhere);
            self.tasks.push((Kind::Other, away));
            let back = self.view.navigate(self.folder.location());
            self.tasks.push((Kind::Listing, back));
        }

        async fn step(&mut self, random: &mut Random) {
            let name = NAMES[random.below(NAMES.len())];
            match random.below(32) {
                0..=2 => self.write(name),
                3 | 4 => self.remove(name),
                5 => self.rename(name, NAMES[random.below(NAMES.len())]),
                6..=10 => self.report(),
                11..=16 if !self.tasks.is_empty() => {
                    self.run(random.below(self.tasks.len())).await;
                }
                17..=21 if !self.messages.is_empty() => {
                    self.hear(random.below(self.messages.len()));
                }
                22..=25 => self.list(),
                26 => self.show_in_folder(),
                27 => self.abort_start(),
                28 => self.fail(),
                29 => self.rename_is_refused(name),
                30 if random.below(3) == 0 => self.leave_and_return(),
                31 if random.below(3) == 0 => self.lose_reports(),
                _ => {}
            }
        }

        /// The changes stop; only what is under way still happens.
        async fn settle(&mut self) {
            for _ in 0..10_000 {
                if !self.unreported.is_empty() {
                    self.report();
                } else if !self.tasks.is_empty() {
                    self.run(0).await;
                } else if !self.messages.is_empty() {
                    self.hear(0);
                } else {
                    return;
                }
            }
            panic!("still busy");
        }

        fn disk(&self) -> Vec<(&'static str, u64)> {
            NAMES
                .iter()
                .filter_map(|&name| {
                    let metadata = std::fs::metadata(self.path(name)).ok()?;
                    Some((name, metadata.len()))
                })
                .collect()
        }

        fn rows(&self) -> Vec<(&'static str, u64)> {
            NAMES
                .iter()
                .filter_map(|&name| Some((name, size(&self.view, name)?)))
                .collect()
        }
    }

    const SEEDS: u64 = 1500;

    #[tokio::test(start_paused = true)]
    async fn any_order_of_changes_listings_and_reads_ends_as_the_disk_is() {
        let mut wrong = Vec::new();
        for seed in 0..SEEDS {
            let folder = Folder::new(&format!("order-{seed}"));
            std::fs::create_dir(folder.0.join("taken")).expect("a folder");
            folder.write("a", 1);
            folder.write("b", 2);
            let view = folder.view().await;
            let mut world = World {
                folder,
                view,
                tasks: Vec::new(),
                messages: Vec::new(),
                unreported: Vec::new(),
                clock: 2,
            };
            let mut random = Random(seed);
            for _ in 0..40 {
                world.step(&mut random).await;
            }
            world.settle().await;
            // A failed listing left as the last one shows its error.
            if world.view.error.is_some() {
                continue;
            }
            if world.rows() != world.disk() || world.view.is_loading() {
                wrong.push((seed, world.rows(), world.disk()));
            }
        }
        assert!(
            wrong.is_empty(),
            "{} wrong: {:?}",
            wrong.len(),
            wrong.first()
        );
    }

    #[tokio::test]
    async fn a_file_that_changes_during_every_read_is_still_shown_growing() {
        let folder = Folder::new("steady");
        folder.write("a", 1);
        let mut view = folder.view().await;

        folder.write("a", 2);
        let read = changed(&mut view, "a");
        let mut read = run(read).await;
        for n in 3..8 {
            folder.write("a", n);
            let more = changed(&mut view, "a");
            assert!(run(more).await.is_empty(), "one read at a time");
            let mut next = Vec::new();
            for message in read {
                let (task, _) = view.update(message);
                next.extend(run(task).await);
            }
            // What was read one round ago is on screen.
            assert_eq!(size(&view, "a"), Some(n as u64 - 1));
            assert_eq!(next.len(), 1, "one more read after it");
            read = next;
        }
        settle(&mut view, read).await;

        assert_eq!(size(&view, "a"), Some(7));
    }
}
