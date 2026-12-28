//! The one temporary folder every test that writes files uses (compiled only
//! under `cfg(test)`: into the library, and again into the app's library and
//! its binary, which take this file by its path).
//!
//! Each [`TestDir`] is new and its own, and is removed when it is dropped:
//! when the test ends, and also when an assertion fails or it panics. A
//! folder a test left read-only is made writable first.

use std::ffi::OsStr;
use std::fs;
use std::ops::Deref;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) struct TestDir(PathBuf);

impl TestDir {
    /// A new, empty folder under the system's temporary directory. `tag` only
    /// says who made it.
    pub(crate) fn new(tag: &str) -> Self {
        Self::create(&std::env::temp_dir(), tag).expect("a new temporary folder")
    }

    /// A new, empty folder on another disk than `than`, for a test of what
    /// happens between two disks. It is made in `/dev/shm`, which is one on
    /// an ordinary Linux machine; `None` where it isn't or can't be written.
    pub(crate) fn on_another_disk(than: &Path, tag: &str) -> Option<Self> {
        let shm = Path::new("/dev/shm");
        let other = fs::metadata(shm).ok()?.dev() != fs::metadata(than).ok()?.dev();
        other.then(|| Self::create(shm, tag).ok()).flatten()
    }

    fn create(parent: &Path, tag: &str) -> std::io::Result<Self> {
        // The counter keeps tests of one run apart, the process id keeps two
        // runs apart, and the time keeps clear of an earlier run's leftovers.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = parent.join(format!(
            "skidbladnir-{tag}-{}-{nanos:x}-{n}",
            std::process::id()
        ));
        // `create_dir`, not `create_dir_all`: a folder that already exists is
        // never taken over (and so never deleted by us).
        fs::create_dir(&path)?;
        Ok(TestDir(path))
    }

    /// The same folder under its real path, without any link, for a test
    /// that compares it with what the app shows.
    ///
    /// Use this, not `fs::canonicalize(TestDir::new(..))`: that drops the
    /// folder at the end of the statement, and whatever the test then makes
    /// under the path is never removed.
    pub(crate) fn canonical(mut self) -> Self {
        self.0 = fs::canonicalize(&self.0).expect("the folder is there");
        self
    }
}

impl Deref for TestDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

// No `AsRef<Path>`: with it a function could take a `TestDir` by value and
// drop it, removing the folder the caller still means to use.

// Lets `&TestDir` go wherever an `impl Into<PathBuf>` is asked for.
impl AsRef<OsStr> for TestDir {
    fn as_ref(&self) -> &OsStr {
        self.0.as_os_str()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        make_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Gives the owner back full access to `dir` and every folder in it. Links
/// are not followed, so nothing outside is touched.
fn make_writable(dir: &Path) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let mode = meta.permissions().mode();
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700));
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        make_writable(&entry.path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_canonical_folder_is_removed_like_any_other() {
        let dir = TestDir::new("test-dir-canonical").canonical();
        let path = dir.to_path_buf();
        assert!(path.is_dir() && path == fs::canonicalize(&path).unwrap());
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn a_panicking_test_still_removes_its_read_only_folders() {
        let outside = TestDir::new("test-dir-outside");
        fs::set_permissions(&*outside, fs::Permissions::from_mode(0o500)).unwrap();
        let mut made = PathBuf::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let dir = TestDir::new("test-dir-inside");
            made = dir.to_path_buf();
            let locked = dir.join("locked");
            fs::create_dir_all(locked.join("deeper")).unwrap();
            fs::write(locked.join("deeper/file"), b"x").unwrap();
            std::os::unix::fs::symlink(&*outside, dir.join("link")).unwrap();
            for path in [locked.join("deeper"), locked] {
                fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
            }
            panic!("the test fails");
        }));
        assert!(result.is_err());
        assert!(!made.as_os_str().is_empty() && !made.exists());
        let mode = fs::metadata(&*outside).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o500, "a link's target is left alone");
    }

    #[test]
    fn a_folder_on_another_disk_is_removed_when_a_test_panics() {
        let here = TestDir::new("test-dir-here");
        let mut made = PathBuf::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let Some(away) = TestDir::on_another_disk(&here, "test-dir-away") else {
                return;
            };
            made = away.to_path_buf();
            fs::write(away.join("file"), b"x").unwrap();
            panic!("the test fails");
        }));
        if made.as_os_str().is_empty() {
            eprintln!("skipped: no second filesystem at /dev/shm");
            return;
        }
        assert!(result.is_err());
        assert!(made.starts_with("/dev/shm") && !made.exists());
    }

    /// Files with temporary folders of their own, written beside this helper.
    /// Some remove them only when the test passes. No new ones.
    const OWN_TEMPORARY: &[&str] = &[
        "app/bulk_rename.rs",
        "app/file_ops.rs",
        "app/folders.rs",
        "app/mod.rs",
        "app/narrow_tests.rs",
        "app/reread.rs",
        "app/undo_told_tests.rs",
        "core/fs/undo_told.rs",
        "modules/local.rs",
        "modules/local/folder.rs",
        "ui/dirview/left_out.rs",
        "ui/trashview.rs",
    ];
    const OWN_SHARED_MEMORY: &[&str] = &[
        "core/fs/ops/safety_tests/swap_tests.rs",
        "core/fs/ops/safety_tests/unread_tests.rs",
    ];

    /// A folder named by hand under the temporary directory, or in
    /// `/dev/shm`, collides between parallel tests and is left behind by a
    /// failing one.
    #[test]
    fn only_this_helper_names_a_temporary_folder() {
        fn visit(dir: &Path, found: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    visit(&path, found);
                } else if path.file_name() != Some("test_dir.rs".as_ref())
                    && fs::read_to_string(&path).is_ok_and(|source| names_one(&path, &source))
                {
                    found.push(path);
                }
            }
        }
        fn names_one(path: &Path, source: &str) -> bool {
            let listed = |list: &[&str]| list.iter().any(|end| path.ends_with(end));
            source.contains("env::temp_dir") && !listed(OWN_TEMPORARY)
                // A test that makes a folder there asks for its path first.
                || source.contains("Path::new(\"/dev/shm\")") && !listed(OWN_SHARED_MEMORY)
        }
        // This is compiled into both packages; the library's manifest is two
        // folders down.
        let mut root = Path::new(env!("CARGO_MANIFEST_DIR"));
        if root.ends_with("explorer/crate") {
            root = root.ancestors().nth(2).unwrap();
        }
        let mut found = Vec::new();
        visit(&root.join("src"), &mut found);
        visit(&root.join("explorer/src"), &mut found);
        assert!(found.is_empty(), "use TestDir in {found:?}");
    }
}
