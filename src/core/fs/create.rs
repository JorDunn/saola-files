//! Creating an empty file or folder without ever touching what is already
//! there: New File and New Folder.
//!
//! The caller offers names that look free in a listing, but a listing can
//! be out of date (SFTP reports no changes at all). So the backend decides:
//! it creates exclusively, and a name it finds taken leads to the next one.

use std::ffi::OsString;

use futures::SinkExt;

use crate::core::vfs::{Backend, Location, VfsError, WriteOptions};
use crate::tr;

/// How many names are tried before giving up. Each one costs a round trip
/// or two on a remote server, so this is far below what a listing check
/// could afford; it only runs out in a folder whose listing is missing
/// that many items of the same name.
pub const MAX_ATTEMPTS: usize = 100;

/// What to create.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewKind {
    Folder,
    File,
}

/// Creates an empty `kind` in `dir` under the first of `names` (at most
/// [`MAX_ATTEMPTS`] of them) that nothing on disk holds. A file, a folder
/// and a symlink, a dangling one too, all hold their name.
///
/// Returns the name together with the result, because the name created is
/// what the caller must select, rename and record for undo. On a failure it
/// is the first name, the one the person would recognise. Only a taken name
/// moves on to the next; any other error would meet the next name too.
pub async fn create_first_free(
    backend: &dyn Backend,
    dir: &Location,
    names: Vec<OsString>,
    kind: NewKind,
) -> (OsString, Result<(), VfsError>) {
    let first = names.first().cloned().unwrap_or_default();
    for name in names.into_iter().take(MAX_ATTEMPTS) {
        match create_exclusively(backend, &dir.join(&name), kind).await {
            Ok(()) => return (name, Ok(())),
            Err(VfsError::AlreadyExists { .. }) => {}
            Err(err) => return (first, Err(err)),
        }
    }
    let location = dir.join(&first).to_string();
    (first, Err(VfsError::AlreadyExists { location }))
}

/// Creates `location`, or fails with [`VfsError::AlreadyExists`] and
/// changes nothing when the name is taken.
async fn create_exclusively(
    backend: &dyn Backend,
    location: &Location,
    kind: NewKind,
) -> Result<(), VfsError> {
    match kind {
        // `mkdir` never replaces anything.
        NewKind::Folder => backend.mkdir(location).await,
        NewKind::File => {
            let options = WriteOptions {
                create_new: true,
                ..WriteOptions::default()
            };
            // Opening creates the file; closing the sink without sending a
            // chunk leaves it empty.
            let mut sink = backend.write_with(location, options).await?;
            sink.close().await.map_err(|_| VfsError::Other {
                message: tr!("error-create-failed", location = location.to_string()),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::local::LocalBackend;
    use std::path::PathBuf;

    fn tempdir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "skidbladnir-create-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    fn names(names: &[&str]) -> Vec<OsString> {
        names.iter().map(OsString::from).collect()
    }

    #[tokio::test]
    async fn whatever_holds_a_name_is_kept_and_the_next_name_is_used() {
        for kind in [NewKind::File, NewKind::Folder] {
            let root = tempdir("held");
            std::fs::write(root.join("file"), b"precious").unwrap();
            std::fs::create_dir(root.join("folder")).unwrap();
            std::fs::write(root.join("target"), b"behind the link").unwrap();
            std::os::unix::fs::symlink("target", root.join("link")).unwrap();
            std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();

            let offered = names(&["file", "folder", "link", "dangling", "free", "unused"]);
            let here = Location::local(&root);
            let (name, result) =
                create_first_free(&LocalBackend::new(), &here, offered, kind).await;

            assert_eq!((name, result), ("free".into(), Ok(())));
            let made = std::fs::symlink_metadata(root.join("free")).unwrap();
            assert_eq!(made.is_dir(), kind == NewKind::Folder);
            assert_eq!(std::fs::read(root.join("file")).unwrap(), b"precious");
            assert!(root.join("folder").is_dir());
            assert_eq!(
                std::fs::read(root.join("target")).unwrap(),
                b"behind the link"
            );
            for (link, target) in [("link", "target"), ("dangling", "nowhere")] {
                assert_eq!(
                    std::fs::read_link(root.join(link)).unwrap(),
                    PathBuf::from(target)
                );
            }
            assert!(!root.join("nowhere").exists());
            assert!(!root.join("unused").exists());
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test]
    async fn the_attempts_are_bounded_and_running_out_is_a_worded_failure() {
        let root = tempdir("bounded");
        let offered: Vec<OsString> = (0..=MAX_ATTEMPTS)
            .map(|n| OsString::from(format!("n{n}")))
            .collect();
        for name in offered.iter().take(MAX_ATTEMPTS) {
            std::fs::write(root.join(name), b"precious").unwrap();
        }

        let here = Location::local(&root);
        let (name, result) =
            create_first_free(&LocalBackend::new(), &here, offered, NewKind::File).await;

        assert_eq!(name, "n0");
        assert!(matches!(result, Err(VfsError::AlreadyExists { .. })));
        assert!(!root.join(format!("n{MAX_ATTEMPTS}")).exists());
        assert_eq!(std::fs::read(root.join("n0")).unwrap(), b"precious");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn any_other_failure_stops_at_once_and_is_reported_as_it_is() {
        let root = tempdir("missing");
        let gone = Location::local(root.join("gone"));
        for kind in [NewKind::File, NewKind::Folder] {
            let (name, result) =
                create_first_free(&LocalBackend::new(), &gone, names(&["a", "b"]), kind).await;
            assert_eq!(name, "a");
            assert!(matches!(result, Err(VfsError::NotFound { .. })));
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
