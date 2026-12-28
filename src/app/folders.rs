//! The folders of the person that `App` reads from or writes to, as one
//! value. A test build has no way to the real ones: there `App::new` builds
//! with [`Folders::nowhere`], and a test that needs a folder names its own.

use std::path::PathBuf;

use skidbladnir::core::{apps::AppsDb, places};

pub(crate) struct Folders {
    /// Where a view starts when nothing else says, and the sidebar's places.
    pub(super) home: PathBuf,
    /// The trash in the home folder.
    pub(super) home_trash: Option<PathBuf>,
    /// The XDG user folders and GTK bookmarks, from the config folder.
    pub(super) user_dirs: places::UserDirs,
    pub(super) bookmarks: Vec<places::Bookmark>,
    /// Installed apps and the person's choices among them.
    pub(super) apps: AppsDb,
    /// Downloaded copies of server files; old ones are removed at start.
    pub(super) open_copies: Option<PathBuf>,
    /// Where thumbnails are cached.
    pub(super) thumbnails: Option<PathBuf>,
}

impl Folders {
    /// The person's own, from the environment.
    #[cfg(not(test))]
    pub(super) fn of_the_person() -> Self {
        use skidbladnir::core::{fs::trash, open_copy, thumbs};

        // `$HOME` unset (e.g. a minimal CI sandbox) falls back to `/`
        // rather than failing to start — the config loader takes the same
        // posture for its own directory chain.
        let home = std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        Folders {
            home_trash: trash::home_trash_dir(),
            // A missing or unreadable file is an empty one.
            user_dirs: places::UserDirs::load(&home),
            bookmarks: places::load_bookmarks(&home),
            apps: AppsDb::load(),
            open_copies: open_copy::open_root_from_env(),
            thumbnails: thumbs::resolve_cache_root(),
            home,
        }
    }

    /// A test build never reads the environment for them, as it never takes
    /// the real clipboard (`file_ops::system_clipboard`).
    #[cfg(test)]
    pub(super) fn of_the_person() -> Self {
        Self::nowhere()
    }

    /// None of them: nothing is read, stored or removed.
    #[cfg(test)]
    pub(crate) fn nowhere() -> Self {
        Folders {
            home: PathBuf::from("/nonexistent"),
            home_trash: Some(PathBuf::from("/nonexistent/.local/share/Trash")),
            user_dirs: places::UserDirs::default(),
            bookmarks: Vec::new(),
            apps: AppsDb::build(&[], &[]),
            open_copies: None,
            thumbnails: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use skidbladnir::core::fs::ops;
    use skidbladnir::core::fs::trash;
    use skidbladnir::core::fs::undo::UndoEntry;
    use skidbladnir::core::vfs::Location;
    use skidbladnir::{cli, config, core};

    use super::Folders;
    use crate::app::App;
    use crate::app::tests::settle;

    /// A folder of the test's own, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(test: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("skidbladnir-folders-{test}-{}", std::process::id()));
            std::fs::create_dir_all(&root).expect("a folder for the test");
            Scratch(root)
        }

        fn file(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, b"contents").expect("a file");
            path
        }

        fn trash(&self) -> PathBuf {
            self.0.join("Trash")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// An app whose home trash is in `scratch`.
    fn app_trashing_into(scratch: &Scratch) -> App {
        let folders = Folders {
            home_trash: Some(scratch.trash()),
            ..Folders::nowhere()
        };
        App::new_in(
            config::Config::default(),
            cli::Cli::default(),
            core::state::Store::default(),
            folders,
        )
        .0
    }

    fn names_in(trash_folder: &Path) -> Vec<std::ffi::OsString> {
        trash::list_from(trash_folder)
            .expect("the trash can be listed")
            .into_iter()
            .filter_map(|item| item.original_path.file_name().map(ToOwned::to_owned))
            .collect()
    }

    #[test]
    fn an_app_built_by_a_test_has_none_of_the_persons_folders() {
        let app = App::new(
            config::Config::default(),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0;
        assert_eq!(app.thumb_cache_root, None);
        assert_eq!(
            app.focused_view().expect("a view").location(),
            &Location::local("/nonexistent")
        );
    }

    #[tokio::test]
    async fn what_the_app_moves_to_the_trash_goes_into_its_own_trash() {
        use iced::futures::StreamExt;
        let scratch = Scratch::new("removal");
        let mut app = app_trashing_into(&scratch);
        let file = scratch.file("thrown away");
        app.submit_removal(ops::OpKind::Trash, vec![Location::local(&file)]);
        let request = app.active_op.clone().expect("the op was accepted");
        let _: Vec<_> = ops::run(&request).collect().await;
        assert_eq!(names_in(&scratch.trash()), ["thrown away"]);
    }

    #[tokio::test]
    async fn what_an_undo_moves_to_the_trash_goes_into_the_apps_trash() {
        let scratch = Scratch::new("undo");
        let mut app = app_trashing_into(&scratch);
        // Written to since it was made, so undo keeps it in the trash.
        let created = Location::local(scratch.file("new file"));
        let identify = app.push_undo(UndoEntry::NewFile { created });
        settle(&mut app, identify).await;
        let undo = app.start_undo();
        settle(&mut app, undo).await;
        assert_eq!(names_in(&scratch.trash()), ["new file"]);
    }

    #[tokio::test]
    async fn the_trash_view_lists_the_apps_trash() {
        let scratch = Scratch::new("view");
        let file = scratch.file("listed");
        let request = ops::OpRequest::removal(
            ops::OpIdSource::default().alloc(),
            ops::OpKind::Trash,
            vec![Location::local(file)],
        )
        .with_trash_root(scratch.trash());
        use iced::futures::StreamExt;
        let _: Vec<_> = ops::run(&request).collect().await;

        let mut app = app_trashing_into(&scratch);
        let load = super::super::trash_task(app.trash_view.load());
        settle(&mut app, load).await;
        assert_eq!(app.trash_view.item_count(), 1);
    }
}
