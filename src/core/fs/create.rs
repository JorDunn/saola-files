//! Creating an empty file or folder without ever touching what is already
//! there: New File and New Folder.
//!
//! The caller offers names that look free in a listing, but a listing can
//! be out of date (SFTP reports no changes at all). So the backend decides:
//! it creates exclusively, and a name it finds taken leads to the next one.

use std::ffi::OsString;

use futures::SinkExt;

use crate::core::failure::reason_phrase;
use crate::core::fs::entry::{EntryKind, FileEntry};
use crate::core::fs::undo::reads_as_empty;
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
/// is the name that was being tried; when every name was taken, the first,
/// the one the person would recognise. Only a taken name moves on to the
/// next; any other error would meet the next name too.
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
            Err(err) => return (name, Err(err)),
        }
    }
    let location = dir.join(&first).to_string();
    (first, Err(VfsError::AlreadyExists { location }))
}

/// Creates `location`, or fails with [`VfsError::AlreadyExists`] and
/// changes nothing when the name is taken. A file that fails while closing
/// is taken away again where that is safe ([`take_back`]).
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
            // How the new file looks while it is certainly the one just
            // made, to know it again if closing fails. One more round trip.
            let made = backend.metadata(location).await.ok();
            let Err(err) = sink.close().await else {
                return Ok(());
            };
            // Let go of the file before touching it again.
            drop(sink);
            if take_back(backend, location, made).await {
                return Err(err);
            }
            eprintln!("skidbladnir: closing the new file {location} failed: {err}");
            Err(VfsError::Other {
                message: tr!("error-create-left", reason = reason_phrase(&err)),
            })
        }
    }
}

/// Removes the file a failed create left behind, but only when it still
/// looks exactly as it did right after it was made (`made`) and reading it
/// finds nothing. Returns whether nothing is left under the name.
///
/// Whatever can't be checked counts as someone else's: a failed look, a
/// server that gives no modification time, any difference at all.
///
/// Neither local folders' `Backend` nor SFTP has a file identity to compare,
/// so another empty file put there with the same time and permissions would
/// pass for this one. **Not atomic** either: something written between the
/// read and the remove is lost.
async fn take_back(backend: &dyn Backend, location: &Location, made: Option<FileEntry>) -> bool {
    let now = match backend.metadata(location).await {
        Ok(now) => now,
        Err(VfsError::NotFound { .. }) => return true,
        Err(_) => return false,
    };
    let untouched = made.is_some_and(|made| made == now)
        && now.kind == EntryKind::File
        && !now.is_symlink
        && now.size == 0
        && now.modified.is_some()
        // The size isn't enough; see `reads_as_empty`.
        && matches!(reads_as_empty(backend, location).await, Ok(true));
    untouched && backend.remove(location).await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::vfs::{Caps, DirEvent, ReadStream, WriteSink};
    use crate::modules::local::LocalBackend;
    use futures::Sink;
    use futures::stream::{BoxStream, StreamExt};
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

    /// What happens to the new file while closing it fails.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Meanwhile {
        Nothing,
        /// Somebody writes to it.
        Written,
        /// Written to, by a server that reports no sizes.
        WrittenUnsized,
        /// Another empty file takes its place.
        Replaced,
        /// It is removed.
        Removed,
        /// The server stops answering.
        ConnectionLost,
    }

    #[derive(Debug, Default)]
    struct OneFile {
        /// The one file: its contents and modification time.
        file: Option<(Vec<u8>, u64)>,
        lost: bool,
        unsized_server: bool,
    }

    /// Closing changes what is on the server as `meanwhile` says, then fails.
    struct RefusesToClose {
        state: Arc<Mutex<OneFile>>,
        meanwhile: Meanwhile,
    }

    impl Sink<Vec<u8>> for RefusesToClose {
        type Error = VfsError;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), VfsError>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(self: Pin<&mut Self>, _: Vec<u8>) -> Result<(), VfsError> {
            Ok(())
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), VfsError>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), VfsError>> {
            let mut state = self.state.lock().unwrap();
            match self.meanwhile {
                Meanwhile::Nothing => {}
                Meanwhile::Written => state.file = Some((b"theirs".to_vec(), 1)),
                Meanwhile::WrittenUnsized => {
                    state.unsized_server = true;
                    state.file = Some((b"theirs".to_vec(), 1));
                }
                Meanwhile::Replaced => state.file = Some((Vec::new(), 2)),
                Meanwhile::Removed => state.file = None,
                Meanwhile::ConnectionLost => state.lost = true,
            }
            Poll::Ready(Err(VfsError::Other {
                message: "refused".to_owned(),
            }))
        }
    }

    /// A server with room for one file, whose every close fails.
    struct FailingClose {
        state: Arc<Mutex<OneFile>>,
        meanwhile: Meanwhile,
        /// Whether it reports modification times.
        times: bool,
    }

    impl FailingClose {
        fn look(&self) -> Result<(Vec<u8>, u64), VfsError> {
            let state = self.state.lock().unwrap();
            if state.lost {
                return Err(VfsError::Unavailable {
                    message: "gone".to_owned(),
                });
            }
            state.file.clone().ok_or_else(|| VfsError::NotFound {
                location: "it".to_owned(),
            })
        }
    }

    #[async_trait::async_trait]
    impl Backend for FailingClose {
        fn scheme(&self) -> &'static str {
            "sftp"
        }
        fn caps(&self) -> Caps {
            Caps::RENAME_IN_PLACE
        }
        async fn list(&self, _: &Location) -> Result<Vec<FileEntry>, VfsError> {
            Ok(Vec::new())
        }
        async fn metadata(&self, _: &Location) -> Result<FileEntry, VfsError> {
            let (contents, time) = self.look()?;
            let unsized_server = self.state.lock().unwrap().unsized_server;
            Ok(FileEntry {
                name: "New File".into(),
                kind: EntryKind::File,
                size: if unsized_server {
                    0
                } else {
                    contents.len() as u64
                },
                modified: self.times.then(|| UNIX_EPOCH + Duration::from_secs(time)),
                is_symlink: false,
                mode: Some(0o644),
            })
        }
        async fn read(&self, _: &Location) -> Result<ReadStream, VfsError> {
            let (contents, _) = self.look()?;
            let chunks = (!contents.is_empty()).then_some(Ok(contents));
            Ok(futures::stream::iter(chunks).boxed())
        }
        async fn write(&self, _: &Location) -> Result<WriteSink, VfsError> {
            self.state.lock().unwrap().file = Some((Vec::new(), 1));
            Ok(Box::pin(RefusesToClose {
                state: self.state.clone(),
                meanwhile: self.meanwhile,
            }))
        }
        async fn mkdir(&self, location: &Location) -> Result<(), VfsError> {
            let location = location.to_string();
            if location.ends_with("taken") {
                Err(VfsError::AlreadyExists { location })
            } else {
                Err(VfsError::PermissionDenied { location })
            }
        }
        async fn rename(&self, _: &Location, _: &Location) -> Result<(), VfsError> {
            Ok(())
        }
        async fn remove(&self, _: &Location) -> Result<(), VfsError> {
            self.state.lock().unwrap().file = None;
            Ok(())
        }
        async fn set_times(
            &self,
            _: &Location,
            _: Option<SystemTime>,
            _: Option<SystemTime>,
        ) -> Result<(), VfsError> {
            Ok(())
        }
        fn watch(&self, _: &Location) -> Option<BoxStream<'static, DirEvent>> {
            None
        }
    }

    /// Makes a new file on a [`FailingClose`]. Returns the message and
    /// whether a file is left.
    async fn create_and_fail_to_close(meanwhile: Meanwhile, times: bool) -> (String, bool) {
        let state = Arc::new(Mutex::new(OneFile::default()));
        let backend = FailingClose {
            state: state.clone(),
            meanwhile,
            times,
        };
        let dir = Location::parse("sftp://host/srv");
        let (name, result) =
            create_first_free(&backend, &dir, names(&["New File"]), NewKind::File).await;
        assert_eq!(name, "New File");
        let left = state.lock().unwrap().file.is_some();
        match result {
            Err(VfsError::Other { message }) => (message, left),
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    /// The server's own words: the notice around them says what failed.
    const GONE: &str = "refused";
    const MAY_BE_LEFT: &str = "refused, and a file may be left under that name";

    #[tokio::test]
    async fn a_file_that_fails_while_closing_is_taken_away_again() {
        for meanwhile in [Meanwhile::Nothing, Meanwhile::Removed] {
            let (message, left) = create_and_fail_to_close(meanwhile, true).await;
            assert_eq!((message.as_str(), left), (GONE, false), "{meanwhile:?}");
        }
    }

    #[tokio::test]
    async fn a_file_that_may_not_be_the_one_just_made_is_left_and_said_so() {
        for (meanwhile, times) in [
            (Meanwhile::Written, true),
            (Meanwhile::WrittenUnsized, true),
            (Meanwhile::Replaced, true),
            (Meanwhile::ConnectionLost, true),
            // Without a modification time, a replacement can't be seen.
            (Meanwhile::Nothing, false),
        ] {
            let (message, left) = create_and_fail_to_close(meanwhile, times).await;
            assert_eq!(
                (message.as_str(), left),
                (MAY_BE_LEFT, true),
                "{meanwhile:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_failure_is_under_the_name_that_was_being_tried() {
        let backend = FailingClose {
            state: Arc::default(),
            meanwhile: Meanwhile::Nothing,
            times: true,
        };
        let dir = Location::parse("sftp://host/srv");
        let offered = names(&["taken", "refused", "unused"]);
        let (name, result) = create_first_free(&backend, &dir, offered, NewKind::Folder).await;
        assert_eq!(name, "refused");
        assert!(matches!(result, Err(VfsError::PermissionDenied { .. })));
    }
}
