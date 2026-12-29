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

use iced::Task;

use crate::core::vfs::Location;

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
        let task = self.enter(location.clone());
        self.path_edit = path_edit;
        (task, Some(Event::FolderLost(location, unsent)))
    }

    pub(super) fn on_mounts_changed(&mut self, location: Location) -> Task<Message> {
        if location != self.location || self.error.is_none() {
            return Task::none();
        }
        self.load()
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
    use crate::core::vfs::VfsError;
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
