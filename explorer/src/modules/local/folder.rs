//! A local folder held open ([`LocalFolder`]): the calls that look up a name
//! in one folder (`openat(2)` and `unlinkat(2)`), so that nothing done in it
//! goes anywhere else when another program changes the paths that led to it.
//!
//! The methods here block. `core::fs::trash` calls them as they are; the ops
//! engine reaches them through [`Folder`], which runs each on the blocking
//! pool.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use rustix::fs::{AtFlags, Dir, Mode, OFlags};

use super::{entry_from_metadata, file_id, io_error, run_blocking};
use crate::core::fs::entry::FileEntry;
use crate::core::fs::ops::is_unsafe_entry_name;
use crate::core::vfs::{FileId, Folder, Location, VfsError};

/// For a folder that only holds others: needs no permission to read it, so a
/// folder that can't be listed still works as the one something is removed
/// from.
const HOLD: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);

/// For a folder that is going to be listed. `NOFOLLOW`: never through a link.
const LIST: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// An open folder, one file descriptor. Cheap to clone: the clones share it.
#[derive(Debug, Clone)]
pub(crate) struct LocalFolder {
    fd: Arc<OwnedFd>,
    /// The path that led here, for the wording of errors only.
    location: Location,
}

impl LocalFolder {
    /// Opens the folder at `path`, following links.
    pub(crate) fn open(path: &Path) -> Result<Self, VfsError> {
        Self::open_with(path, HOLD)
    }

    /// Like [`Self::open`], but refuses a `path` that is a link itself.
    pub(crate) fn open_real(path: &Path) -> Result<Self, VfsError> {
        Self::open_with(path, HOLD.union(OFlags::NOFOLLOW))
    }

    fn open_with(path: &Path, flags: OFlags) -> Result<Self, VfsError> {
        // The parent of a bare name is "", which the system doesn't take.
        let path = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        let location = Location::local(path);
        let fd = rustix::fs::open(path, flags, Mode::empty())
            .map_err(|err| io_error(&location, err.into()))?;
        Ok(LocalFolder {
            fd: Arc::new(fd),
            location,
        })
    }

    pub(crate) fn location(&self) -> &Location {
        &self.location
    }

    /// The path of the entry `name`, for errors. Refuses a `name` that is not
    /// one entry of this folder: `..` or a `/` would leave it.
    fn entry(&self, name: &OsStr) -> Result<Location, VfsError> {
        if is_unsafe_entry_name(name) {
            return Err(VfsError::Other {
                message: crate::tr!("error-unsafe-entry-name"),
            });
        }
        Ok(self.location.join(name))
    }

    /// Looks at the entry `name` itself, never through a link.
    pub(crate) fn stat(&self, name: &OsStr) -> Result<fs::Metadata, VfsError> {
        let at = self.entry(name)?;
        self.look(name).map_err(|err| io_error(&at, err))
    }

    fn look(&self, name: &OsStr) -> io::Result<fs::Metadata> {
        let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(&self.fd, name, flags, Mode::empty())?;
        // `File::metadata` is `fstat`: std then describes it as it would
        // describe a path, so identities from both compare.
        fs::File::from(fd).metadata()
    }

    pub(crate) fn id(&self) -> Result<FileId, VfsError> {
        let failed = |err| io_error(&self.location, err);
        let fd = self.fd.try_clone().map_err(failed)?;
        let meta = fs::File::from(fd).metadata().map_err(failed)?;
        Ok(file_id(&meta))
    }

    /// The names in the folder, and the first error if it couldn't be read to
    /// the end. Call it once per opened folder: it reads on from where the
    /// last call stopped.
    pub(crate) fn names(&self) -> Result<(Vec<OsString>, Option<VfsError>), VfsError> {
        let failed = |err: io::Error| io_error(&self.location, err);
        // `Dir` takes a descriptor of its own.
        let fd = self.fd.try_clone().map_err(failed)?;
        let dir = Dir::new(fd).map_err(|err| failed(err.into()))?;
        let mut names = Vec::new();
        for item in dir {
            match item {
                Ok(item) => {
                    let name = item.file_name().to_bytes();
                    if name != b"." && name != b".." {
                        names.push(OsStr::from_bytes(name).to_os_string());
                    }
                }
                Err(err) => return Ok((names, Some(failed(err.into())))),
            }
        }
        Ok((names, None))
    }

    /// The entries, and whether one of them had to be left out.
    fn list(&self) -> Result<(Vec<FileEntry>, bool), VfsError> {
        let (names, unread) = self.names()?;
        let mut left_out = unread.is_some();
        if let Some(err) = unread {
            eprintln!("skidbladnir: skipping entries: {err}");
        }
        let mut entries = Vec::new();
        for name in names {
            match self.look(&name) {
                Ok(meta) => entries.push(entry_from_metadata(name, &meta)),
                // Deleted since its name was read: not there to leave out.
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    eprintln!("skidbladnir: skipping {name:?} in {}: {err}", self.location);
                    left_out = true;
                }
            }
        }
        Ok((entries, left_out))
    }

    /// Opens the folder `name` to list it. Anything else is refused.
    pub(crate) fn enter(&self, name: &OsStr) -> Result<Self, VfsError> {
        let location = self.entry(name)?;
        let fd = rustix::fs::openat(&self.fd, name, LIST, Mode::empty())
            .map_err(|err| io_error(&location, err.into()))?;
        Ok(LocalFolder {
            fd: Arc::new(fd),
            location,
        })
    }

    /// Opens `..`: the folder that holds this one now.
    pub(crate) fn parent(&self) -> Result<Self, VfsError> {
        let location = self.location.parent();
        let location = location.unwrap_or_else(|| self.location.clone());
        let fd = rustix::fs::openat(&self.fd, "..", HOLD, Mode::empty())
            .map_err(|err| io_error(&location, err.into()))?;
        Ok(LocalFolder {
            fd: Arc::new(fd),
            location,
        })
    }

    /// Removes a file, a link or an empty folder.
    pub(crate) fn remove(&self, name: &OsStr) -> Result<(), VfsError> {
        let flags = if self.stat(name)?.is_dir() {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        self.unlink(name, flags)
    }

    /// Removes the file or link `name`; a folder is refused.
    pub(crate) fn remove_file(&self, name: &OsStr) -> Result<(), VfsError> {
        self.entry(name)?;
        self.unlink(name, AtFlags::empty())
    }

    fn unlink(&self, name: &OsStr, flags: AtFlags) -> Result<(), VfsError> {
        rustix::fs::unlinkat(&self.fd, name, flags)
            .map_err(|err| io_error(&self.location.join(name), err.into()))
    }
}

impl LocalFolder {
    /// Runs `call` on the blocking pool, with its own handle on this folder
    /// and its own copy of `name`: the closure outlives the borrows.
    async fn blocking<T: Send + 'static>(
        &self,
        name: &OsStr,
        call: impl FnOnce(LocalFolder, OsString) -> Result<T, VfsError> + Send + 'static,
    ) -> Result<T, VfsError> {
        let (folder, name) = (self.clone(), name.to_os_string());
        run_blocking(&self.location, move || call(folder, name)).await
    }
}

#[async_trait]
impl Folder for LocalFolder {
    async fn list(&self) -> Result<(Vec<FileEntry>, bool), VfsError> {
        self.blocking(OsStr::new(""), |folder, _| LocalFolder::list(&folder))
            .await
    }

    async fn metadata(&self, name: &OsStr) -> Result<FileEntry, VfsError> {
        self.blocking(name, |folder, name| {
            let meta = folder.stat(&name)?;
            Ok(entry_from_metadata(name, &meta))
        })
        .await
    }

    async fn identity(&self, name: &OsStr) -> Result<FileId, VfsError> {
        self.blocking(name, |folder, name| Ok(file_id(&folder.stat(&name)?)))
            .await
    }

    async fn id(&self) -> Result<FileId, VfsError> {
        self.blocking(OsStr::new(""), |folder, _| LocalFolder::id(&folder))
            .await
    }

    async fn enter(&self, name: &OsStr) -> Result<Box<dyn Folder>, VfsError> {
        let folder = self
            .blocking(name, |folder, name| LocalFolder::enter(&folder, &name))
            .await?;
        Ok(Box::new(folder))
    }

    async fn parent(&self) -> Result<Box<dyn Folder>, VfsError> {
        let folder = self
            .blocking(OsStr::new(""), |folder, _| LocalFolder::parent(&folder))
            .await?;
        Ok(Box::new(folder))
    }

    async fn remove(&self, name: &OsStr) -> Result<(), VfsError> {
        self.blocking(name, |folder, name| LocalFolder::remove(&folder, &name))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name that would lead out of the folder is refused by every call that
    /// takes one.
    #[test]
    fn a_name_that_is_not_one_entry_of_the_folder_is_refused() {
        let root =
            std::env::temp_dir().join(format!("skidbladnir-folder-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("held/sub")).unwrap();
        std::fs::write(root.join("kept"), b"contents").unwrap();
        std::fs::write(root.join("held/sub/kept"), b"contents").unwrap();
        let folder = LocalFolder::open(&root.join("held")).unwrap();
        let refused = VfsError::Other {
            message: crate::tr!("error-unsafe-entry-name"),
        };

        for name in ["..", ".", "", "../kept", "sub/kept"].map(OsStr::new) {
            assert_eq!(folder.stat(name).map(|_| ()), Err(refused.clone()));
            assert_eq!(folder.enter(name).map(|_| ()), Err(refused.clone()));
            assert_eq!(folder.remove(name), Err(refused.clone()));
            assert_eq!(folder.remove_file(name), Err(refused.clone()));
        }

        assert!(root.join("kept").exists());
        assert!(root.join("held/sub/kept").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
