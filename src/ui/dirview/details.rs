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

    /// Reports were lost, so a removed name may be back without a word.
    pub(super) fn reports_lost(&mut self) {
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

    /// Takes what was removed while the listing was on the way.
    fn take_removed(&mut self) -> HashSet<OsString> {
        std::mem::take(&mut self.removed_from_listing)
    }
}

impl DirectoryView {
    /// Whether a listing of this folder is still to come.
    pub(super) fn listing_awaited(&self) -> bool {
        self.loading || self.awaited_target == AwaitedTarget::Awaited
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
        let removed = self.details.take_removed();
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
    use crate::core::vfs::{DirEvent, Location};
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
