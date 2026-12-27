//! The folders of the person that `App::new` reads from or writes to, as
//! one argument, so that a test can run the start tasks without touching
//! the real ones.

use std::path::PathBuf;

use skidbladnir::core::{apps::AppsDb, open_copy, places, thumbs};

pub(crate) struct Folders {
    /// Where a view starts when nothing else says, and the sidebar's places.
    pub(super) home: PathBuf,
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
    /// The real ones, under `home`.
    pub(super) fn under(home: PathBuf) -> Self {
        Folders {
            // A missing or unreadable file is an empty one.
            user_dirs: places::UserDirs::load(&home),
            bookmarks: places::load_bookmarks(&home),
            apps: AppsDb::load(),
            open_copies: open_copy::open_root_from_env(),
            thumbnails: thumbs::resolve_cache_root(),
            home,
        }
    }

    /// None of them: nothing is read, stored or removed.
    #[cfg(test)]
    pub(crate) fn nowhere() -> Self {
        Folders {
            home: PathBuf::from("/nonexistent"),
            user_dirs: places::UserDirs::default(),
            bookmarks: Vec::new(),
            apps: AppsDb::build(&[], &[]),
            open_copies: None,
            thumbnails: None,
        }
    }
}
