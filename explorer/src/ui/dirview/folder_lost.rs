//! The shown folder goes away: deleted, renamed, its disk unmounted, or
//! another folder in its place.
//!
//! The view stays where it is and reads the location again, so it shows what
//! is there now, or says that nothing is. It never moves the person somewhere
//! else: history and the marked place keep fitting what is shown. Whatever it
//! held about the old folder goes first, as on a change of folder, because a
//! folder of the same name is not the same folder.
//!
//! Nothing polls. What tells of the loss is the end of the folder's watch
//! (`Backend::watch`). While the location can't be read, the mount table is
//! listened to (`watch.rs`), so that a disk mounted there again shows by
//! itself. A folder made again by other means shows at the next visit or F5.
//!
//! An automounted disk (`fstab`'s `x-systemd.automount`, autofs) is the
//! exception: reading its folder mounts it, which would undo the unmount that
//! was just asked for. Such a folder is left unread and says that it is not
//! mounted, until the person reloads it or something else mounts it.

use iced::Task;

use crate::core::mounts::Mounts;
use crate::core::vfs::{Location, VfsError};
use crate::tr;

use super::{DirectoryView, Event, Message};

impl DirectoryView {
    pub(super) fn on_watch_lost(
        &mut self,
        location: Location,
        watch: u64,
    ) -> (Task<Message>, Option<Event>) {
        if location != self.location || watch != self.watches {
            return (Task::none(), None);
        }
        self.watches = self.watches.wrapping_add(1);
        // A name being typed. One that was sent is reported by its result.
        let unsent = self
            .rename
            .as_ref()
            .filter(|state| state.sent.is_none() && !state.is_untouched())
            .map(|state| (state.original.clone(), state.buffer.clone()));
        // A reading that was asked for before may show the old folder.
        self.ignore_readings(self.readings);
        // A path that is being typed is not about this folder.
        let path_edit = self.path_edit.take();
        let task = if self.would_automount() {
            self.leave_unread(location.clone())
        } else {
            self.enter(location.clone())
        };
        self.path_edit = path_edit;
        (task, Some(Event::FolderLost(location, unsent)))
    }

    pub(super) fn on_mounts_changed(&mut self, location: Location) -> Task<Message> {
        if location != self.location || self.error.is_none() || self.would_automount() {
            return Task::none();
        }
        self.load()
    }

    /// Whether reading the folder would mount a disk that is not mounted now.
    fn would_automount(&self) -> bool {
        self.location.is_local()
            && Mounts::read(&self.mount_table).would_automount(&self.location.path)
    }

    /// Forgets the old folder as [`Self::enter`] does, but reads nothing:
    /// an unmount or an idle automounter has just let the disk go.
    fn leave_unread(&mut self, location: Location) -> Task<Message> {
        // No timer for the old rows: they go at once.
        let _ = self.forget_folder(location);
        self.old_rows = None;
        self.loading = false;
        self.listed = false;
        self.unmounted = true;
        self.error = Some(VfsError::Other {
            message: tr!(
                "folder-lost-unmounted",
                location = self.location.to_string()
            ),
        });
        self.recompute_visible();
        Task::none()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use iced::futures::StreamExt;
    use iced::futures::stream::BoxStream;

    use super::super::test_support::*;
    use super::*;
    use crate::action::Action;
    use crate::test_dir::TestDir;

    /// A view of `folder` as it is on disk.
    fn shown(folder: &Path) -> DirectoryView {
        let location = Location::local(folder);
        let mut view = DirectoryView::new(location.clone(), &config());
        list(&mut view);
        view
    }

    /// Answers a reading of the view's folder with what is on disk now.
    fn list(view: &mut DirectoryView) {
        let location = view.location.clone();
        let backend = crate::modules::resolve(&location).expect("local");
        let result = tokio::runtime::Runtime::new()
            .expect("a runtime")
            .block_on(backend.list(&location));
        let _ = view.update(Message::Listed(location, result));
    }

    fn lose(view: &mut DirectoryView) -> Option<Event> {
        let location = view.location.clone();
        let watch = view.watches;
        view.update(Message::WatchLost(location, watch)).1
    }

    /// `disk/open` under `root`, holding `file`.
    fn folder(root: &Path, file: &str) -> std::path::PathBuf {
        let folder = root.join("disk/open");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(file), b"x").unwrap();
        folder
    }

    #[test]
    fn a_lost_folder_shows_no_old_row_and_says_that_it_is_gone() {
        let root = TestDir::new("lost");
        let path = folder(&root, "a");
        let mut view = shown(&path);
        let _ = view.navigate(Location::local(&path));
        list(&mut view);
        act(&mut view, Action::SelectAll);
        std::fs::remove_dir_all(root.join("disk")).unwrap();

        let event = lose(&mut view);
        assert!(
            matches!(event, Some(Event::FolderLost(_, None))),
            "{event:?}"
        );
        assert!(view.entries.is_empty());
        assert!(selected(&view).is_empty());
        list(&mut view);
        assert!(
            matches!(view.error, Some(VfsError::NotFound { .. })),
            "{:?}",
            view.error
        );
        // Where the person is and how they got there stay.
        assert_eq!(view.location(), &Location::local(&path));
        assert!(view.can_go_back());
    }

    #[test]
    fn a_folder_of_the_same_name_is_not_the_one_that_was_selected() {
        let root = TestDir::new("same-name");
        let path = folder(&root, "a");
        let mut view = shown(&path);
        act(&mut view, Action::SelectAll);
        act(&mut view, Action::OpenContextMenu);
        assert!(view.menu_open);
        std::fs::rename(root.join("disk"), root.join("old")).unwrap();
        folder(&root, "a");

        lose(&mut view);
        list(&mut view);
        assert!(view.error.is_none());
        assert_eq!(view.entries.len(), 1);
        assert!(selected(&view).is_empty());
        assert!(!view.menu_open);
        // What the old menu offered does nothing now.
        let (_, event) = view.update(Message::Menu(super::super::menu::Message::DeleteRequested));
        assert!(event.is_none(), "{event:?}");
    }

    #[test]
    fn a_name_being_typed_is_handed_back() {
        let root = TestDir::new("typing");
        let path = folder(&root, "a");
        let mut view = shown(&path);
        act(&mut view, Action::SelectAll);
        act(&mut view, Action::Rename);
        let _ = view.update(Message::RenameChanged("new name".to_owned()));
        std::fs::remove_dir_all(&path).unwrap();

        let Some(Event::FolderLost(_, unsent)) = lose(&mut view) else {
            panic!("expected FolderLost");
        };
        assert_eq!(unsent, Some(("a".into(), "new name".to_owned())));
        assert!(view.rename_state().is_none());
        let (_, event) = view.update(Message::RenameSubmitted);
        assert!(event.is_none(), "{event:?}");
    }

    #[test]
    fn a_path_being_typed_stays() {
        let root = TestDir::new("path");
        let path = folder(&root, "a");
        let mut view = shown(&path);
        act(&mut view, Action::EditPath);
        let _ = view.update(Message::PathInputChanged("/somewhere".to_owned()));
        lose(&mut view);
        assert_eq!(view.path_edit(), Some("/somewhere"));
    }

    #[test]
    fn the_end_of_an_earlier_watch_changes_nothing() {
        let root = TestDir::new("earlier");
        let path = folder(&root, "a");
        let mut view = shown(&path);
        let earlier = view.watches;
        lose(&mut view);
        list(&mut view);
        act(&mut view, Action::SelectAll);

        let (_, event) = view.update(Message::WatchLost(Location::local(&path), earlier));
        assert!(event.is_none(), "{event:?}");
        assert_eq!(selected(&view), ["a"]);
    }

    /// What tells of a mount, with what is on disk standing in for the disk.
    #[test]
    fn a_folder_that_could_not_be_read_is_read_again_after_a_mount() {
        let root = TestDir::new("mounted-again");
        let path = folder(&root, "a");
        let mut view = shown(&path);
        std::fs::remove_dir_all(root.join("disk")).unwrap();
        lose(&mut view);
        list(&mut view);
        assert!(view.error.is_some());

        folder(&root, "b");
        let _ = view.update(Message::MountsChanged(Location::local(&path)));
        assert!(view.is_loading());
        list(&mut view);
        assert!(view.error.is_none());
        assert_eq!(view.entries.len(), 1);
    }

    #[test]
    fn a_mount_elsewhere_does_not_read_a_folder_that_is_shown() {
        let root = TestDir::new("unrelated");
        let path = folder(&root, "a");
        let mut view = shown(&path);
        let _ = view.update(Message::MountsChanged(Location::local(&path)));
        assert!(!view.is_loading());
    }

    /// A mount table with `path` as an automount point, and `over` it, if
    /// any, what has been mounted there.
    fn table(view: &mut DirectoryView, root: &Path, path: &Path, over: &str) {
        let file = root.join("table");
        let at = path.display();
        let mut lines = format!("60 25 0:40 / {at} rw - autofs systemd-1 rw\n");
        if !over.is_empty() {
            lines.push_str(&format!("61 60 8:17 / {at} rw - {over} /dev/sdb1 rw\n"));
        }
        std::fs::write(&file, lines).unwrap();
        view.mount_table = file;
    }

    /// Reading it would mount again what has just been unmounted.
    #[test]
    fn an_automounted_folder_that_was_unmounted_is_not_read_by_itself() {
        let root = TestDir::new("automount");
        let path = folder(&root, "a");
        let mut view = shown(&path);
        table(&mut view, &root, &path, "");

        let event = lose(&mut view);
        assert!(matches!(event, Some(Event::FolderLost(..))), "{event:?}");
        assert!(!view.is_loading());
        assert!(view.entries.is_empty() && view.old_rows.is_none());
        assert!(view.error.is_some());
        assert!(view.unmounted());

        // Nor does a change of the mount table read it.
        let _ = view.update(Message::MountsChanged(Location::local(&path)));
        assert!(!view.is_loading());

        // Once something else has mounted it, it shows.
        table(&mut view, &root, &path, "vfat");
        let _ = view.update(Message::MountsChanged(Location::local(&path)));
        assert!(view.is_loading());
        assert!(!view.unmounted());
    }

    /// Reloading is the person asking for the disk.
    #[test]
    fn a_reload_reads_an_unmounted_automount() {
        let root = TestDir::new("automount-reload");
        let path = folder(&root, "a");
        let mut view = shown(&path);
        table(&mut view, &root, &path, "");
        lose(&mut view);
        act(&mut view, Action::Refresh);
        assert!(view.is_loading() && !view.unmounted());
    }

    /// Without it the view would await no report of its own renames.
    #[tokio::test]
    async fn a_watch_that_is_in_place_says_so_first() {
        let root = TestDir::new("stream-started");
        let location = Location::local(folder(&root, "a"));
        let mut stream = super::super::watch::build_for_test(&location, 7);

        let first = tokio::time::timeout(Duration::from_secs(10), stream.next()).await;
        let first = first.expect("nothing was said");
        assert!(
            matches!(&first, Some(Message::WatchStarted(at, 0)) if *at == location),
            "{first:?}"
        );

        // A folder that cannot be watched says nothing.
        let missing = Location::local(root.join("missing"));
        let mut stream = super::super::watch::build_for_test(&missing, 7);
        assert!(stream.next().await.is_none());
    }

    /// The stream iced runs, from the folder going to the view being told.
    #[tokio::test]
    async fn the_watch_of_a_folder_that_goes_ends_with_the_loss() {
        let root = TestDir::new("stream");
        let path = folder(&root, "a");
        let location = Location::local(&path);
        let mut stream: BoxStream<'static, Message> =
            super::super::watch::build_for_test(&location, 7);
        std::fs::rename(root.join("disk"), root.join("old")).unwrap();

        let ends = async {
            while let Some(message) = stream.next().await {
                if let Message::WatchLost(at, 7) = message {
                    return Some(at);
                }
            }
            None
        };
        let lost = tokio::time::timeout(Duration::from_secs(10), ends).await;
        assert_eq!(lost.expect("the watch went on"), Some(location));
    }
}
