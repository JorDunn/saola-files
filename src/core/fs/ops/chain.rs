//! Where a removal is: the folders from one that holds a picked item down to
//! the one it is working in ([`Chain`]), and which folder holds each picked
//! item ([`Holders`]).
//!
//! With a backend that can hold a folder open ([`Backend::open_folder`]),
//! everything is looked up in the open folder, so another program that swaps a
//! folder on the way for a link sends nothing somewhere else. Without one (a
//! server), everything goes by its full path.
//!
//! **Open folders.** The first one, the one being worked in and the one that
//! holds that: three at most, however deep the tree (and one more for the
//! moment it takes to open or list one). Going back up past them opens `..`
//! of the folder being left, and goes on only if that is the folder that was
//! entered from. It is not when another program moved the folder away, and
//! then the walk stops there: it no longer knows where it is.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::Component;

use crate::core::fs::entry::FileEntry;
use crate::core::vfs::{Backend, FileId, Folder, Location, VfsError};

pub(super) struct Chain {
    base: Location,
    /// `base`, held open. `None` for a backend that works by path, and then
    /// every level's folder is `None` too.
    held: Option<Box<dyn Folder>>,
    /// The folders entered below `base`, outermost first.
    levels: Vec<Level>,
}

struct Level {
    name: OsString,
    location: Location,
    /// `None` once closed to save a file descriptor.
    folder: Option<Box<dyn Folder>>,
    /// To know it again after closing it.
    id: Option<FileId>,
}

impl Chain {
    pub(super) async fn open(backend: &dyn Backend, base: Location) -> Result<Self, VfsError> {
        let held = backend.open_folder(&base).await?;
        Ok(Chain {
            base,
            held,
            levels: Vec::new(),
        })
    }

    /// Whether this works from open folders.
    pub(super) fn is_held(&self) -> bool {
        self.held.is_some()
    }

    /// Which folder the first one is; `None` for a backend that works by path.
    async fn base_id(&self) -> Result<Option<FileId>, VfsError> {
        match &self.held {
            Some(folder) => folder.id().await.map(Some),
            None => Ok(None),
        }
    }

    /// The folder being worked in, by its path.
    pub(super) fn location(&self) -> &Location {
        self.levels
            .last()
            .map_or(&self.base, |level| &level.location)
    }

    /// Back to the first folder.
    pub(super) fn reset(&mut self) {
        self.levels.clear();
    }

    /// The first folder's path is spelled differently from here on. The open
    /// folder stays the one it is.
    pub(super) fn respell(&mut self, base: Location) {
        self.reset();
        self.base = base;
    }

    /// The folder being worked in, held open; `None` to work by path. Never
    /// `None` for a folder that should be open but isn't: that must not turn
    /// into working by path.
    fn folder(&self) -> Result<Option<&dyn Folder>, VfsError> {
        let Some(held) = &self.held else {
            return Ok(None);
        };
        match self.levels.last() {
            None => Ok(Some(held.as_ref())),
            Some(level) => match &level.folder {
                Some(folder) => Ok(Some(folder.as_ref())),
                None => Err(folder_moved()),
            },
        }
    }

    pub(super) async fn metadata(
        &self,
        backend: &dyn Backend,
        name: &OsStr,
    ) -> Result<FileEntry, VfsError> {
        match self.folder()? {
            Some(folder) => folder.metadata(name).await,
            None => backend.metadata(&self.location().join(name)).await,
        }
    }

    pub(super) async fn identity(
        &self,
        backend: &dyn Backend,
        name: &OsStr,
    ) -> Result<Option<FileId>, VfsError> {
        match self.folder()? {
            Some(folder) => folder.identity(name).await.map(Some),
            None => backend.identity(&self.location().join(name)).await,
        }
    }

    /// What is in the folder being worked in, and whether something had to be
    /// left out.
    pub(super) async fn list(
        &self,
        backend: &dyn Backend,
    ) -> Result<(Vec<FileEntry>, bool), VfsError> {
        match self.folder()? {
            Some(folder) => folder.list().await,
            None => backend.list_reporting_gaps(self.location()).await,
        }
    }

    pub(super) async fn remove(&self, backend: &dyn Backend, name: &OsStr) -> Result<(), VfsError> {
        match self.folder()? {
            Some(folder) => folder.remove(name).await,
            None => backend.remove(&self.location().join(name)).await,
        }
    }

    /// Goes into the folder `name`. By path nothing is looked at.
    pub(super) async fn enter(&mut self, name: &OsStr) -> Result<(), VfsError> {
        let location = self.location().join(name);
        let (folder, id) = match self.folder()? {
            Some(holder) => {
                let folder = holder.enter(name).await?;
                let id = folder.id().await?;
                (Some(folder), Some(id))
            }
            None => (None, None),
        };
        self.levels.push(Level {
            name: name.to_os_string(),
            location,
            folder,
            id,
        });
        // Keeps this one and the one that holds it.
        if let Some(far) = self.levels.len().checked_sub(3)
            && let Some(level) = self.levels.get_mut(far)
        {
            level.folder = None;
        }
        Ok(())
    }

    /// Goes back to the folder that holds this one, and returns the name of
    /// the one left. An `Err` means the way up is lost: [`Self::reset`] before
    /// any other use.
    pub(super) async fn leave(&mut self) -> Result<OsString, VfsError> {
        let Some(left) = self.levels.pop() else {
            return Err(folder_moved());
        };
        if let Some(level) = self.levels.last_mut()
            && level.folder.is_none()
            && let Some(child) = &left.folder
        {
            let holder = child.parent().await?;
            if Some(holder.id().await?) != level.id {
                return Err(folder_moved());
            }
            level.folder = Some(holder);
        }
        Ok(left.name)
    }

    /// Makes `folder`, somewhere below the first one, the one worked in,
    /// going only as far up as the two ways differ.
    pub(super) async fn go_to(&mut self, folder: &Location) -> Result<(), VfsError> {
        let Ok(below) = folder.path.strip_prefix(&self.base.path) else {
            return Err(folder_moved());
        };
        let mut names = Vec::new();
        for part in below.components() {
            match part {
                Component::Normal(name) => names.push(name),
                _ => return Err(folder_moved()),
            }
        }
        let shared = self
            .levels
            .iter()
            .zip(&names)
            .take_while(|(level, name)| level.name == **name)
            .count();
        while self.levels.len() > shared {
            if let Err(err) = self.leave().await {
                self.reset();
                return Err(err);
            }
        }
        for name in names.into_iter().skip(shared) {
            self.enter(name).await?;
        }
        Ok(())
    }
}

/// The folders that the picked items of one operation are in.
///
/// Which folder is at each of those paths is noted before anything is changed
/// ([`Self::note`]), so that a path that leads elsewhere by the time its turn
/// comes is seen. Only one of them is held open at a time: the number of items
/// and of folders they are in costs no descriptors, and 10,000 items from one
/// folder are served by the one that was opened first. A folder that can't be
/// opened refuses its items with the reason; nothing is done by path instead.
#[derive(Default)]
pub(super) struct Holders {
    noted: HashMap<Location, Result<Option<FileId>, VfsError>>,
    current: Option<Chain>,
}

impl Holders {
    /// Looks up the folder at `parent`, once.
    pub(super) async fn note(
        &mut self,
        backend: &dyn Backend,
        parent: &Location,
    ) -> Result<Option<FileId>, VfsError> {
        if let Some(noted) = self.noted.get(parent) {
            return noted.clone();
        }
        let noted = match Chain::open(backend, parent.clone()).await {
            Ok(chain) => {
                let id = chain.base_id().await;
                // The first one stays open from here on.
                if self.current.is_none() && id.is_ok() {
                    self.current = Some(chain);
                }
                id
            }
            Err(err) => Err(err),
        };
        self.noted.insert(parent.clone(), noted.clone());
        noted
    }

    /// The folder noted at `parent`, held open. The one already held is kept,
    /// wherever its path leads by now; another is opened by its path and
    /// refused unless it is the one noted.
    pub(super) async fn hold(
        &mut self,
        backend: &dyn Backend,
        parent: &Location,
    ) -> Result<&mut Chain, VfsError> {
        let noted = self.note(backend, parent).await?;
        let held = match self.current.take() {
            Some(chain) if chain.base == *parent => chain,
            _ => {
                let chain = Chain::open(backend, parent.clone()).await?;
                if chain.base_id().await? != noted {
                    return Err(folder_moved());
                }
                chain
            }
        };
        Ok(self.current.insert(held))
    }

    /// The folder held last, for the item that it was held for.
    pub(super) fn current(&mut self) -> Option<&mut Chain> {
        self.current.as_mut()
    }

    /// Fails unless the path `parent` still leads to the folder noted there,
    /// for what goes by path and not through a held folder.
    pub(super) async fn still_there(
        &mut self,
        backend: &dyn Backend,
        parent: &Location,
    ) -> Result<(), VfsError> {
        let noted = self.note(backend, parent).await?;
        if noted.is_none() {
            return Ok(()); // a backend that can't say
        }
        let now = Chain::open(backend, parent.clone()).await?;
        if now.base_id().await? != noted {
            return Err(folder_moved());
        }
        Ok(())
    }

    /// The folder noted at `old` is spelled `new` from here on.
    pub(super) fn respell(&mut self, old: &Location, new: &Location) {
        if old == new {
            return;
        }
        if let Some(noted) = self.noted.get(old).cloned() {
            self.noted.entry(new.clone()).or_insert(noted);
        }
        if let Some(chain) = &mut self.current
            && chain.base == *old
        {
            chain.respell(new.clone());
        }
    }
}

pub(super) fn folder_moved() -> VfsError {
    VfsError::Other {
        message: crate::tr!("error-folder-moved"),
    }
}
