//! What the host decides about a directory view, as plain values: how it
//! starts, its own context-menu rows and its shortcuts. Where these come from
//! (a settings file, a request from another program) is the host's business.

use std::sync::Arc;

use crate::action::{NoShortcuts, Shortcuts};

/// How a directory is presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum View {
    #[default]
    List,
    Grid,
}

/// Which column a directory sorts by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortKey {
    #[default]
    Name,
    Size,
    Modified,
    Type,
}

/// The settings of one folder's view that a host may want to remember.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderPrefs {
    pub view: View,
    pub sort: SortKey,
    pub descending: bool,
}

/// A row that the host adds to the context menu of selected items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuAction {
    /// The label, shown as it is.
    pub name: String,
    /// Whatever the host needs to know the row by. The library never reads
    /// it: it comes back in `dirview::Event::RunCustomAction`.
    pub token: String,
    /// Types the row is for, such as `image/png` or `text/*`; empty means
    /// all.
    pub mimetypes: Vec<String>,
    /// Location schemes the row is for, such as `file`; empty means all.
    pub schemes: Vec<String>,
}

/// Everything a new `dirview::DirectoryView` is told by its host.
#[derive(Debug, Clone)]
pub struct ViewOptions {
    pub view: View,
    pub sort: SortKey,
    pub sort_descending: bool,
    pub show_hidden: bool,
    pub actions: Vec<MenuAction>,
    /// Shared by every view of the host, so in an `Arc`: cloning it copies a
    /// pointer, not the table behind it.
    pub shortcuts: Arc<dyn Shortcuts>,
}

impl Default for ViewOptions {
    /// A list by name, without hidden files, extra rows or shortcuts.
    fn default() -> Self {
        ViewOptions {
            view: View::default(),
            sort: SortKey::default(),
            sort_descending: false,
            show_hidden: false,
            actions: Vec::new(),
            shortcuts: Arc::new(NoShortcuts),
        }
    }
}
