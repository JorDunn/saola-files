//! Where a removal is: the folders from one that holds a picked item down to
//! the one it is working in ([`Chain`]).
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

fn folder_moved() -> VfsError {
    VfsError::Other {
        message: crate::tr!("error-folder-moved"),
    }
}
