//! What tests use to see which inotify instances are still open. The app's
//! `ui/trashview.rs` includes this file in its own tests.

use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// How many inotify instances of this process watch `dir`.
///
/// The kernel lists an instance's watches, by inode number, in
/// `/proc/self/fdinfo`. Counting by the inode of a test's own folder
/// leaves out the watches that other tests have open at the same time.
pub(crate) fn instances_watching(dir: &Path) -> usize {
    let inode = format!(" ino:{:x} ", std::fs::metadata(dir).unwrap().ino());
    std::fs::read_dir("/proc/self/fdinfo")
        .unwrap()
        // A descriptor can close between the listing and the read.
        .filter_map(|entry| std::fs::read_to_string(entry.ok()?.path()).ok())
        .filter(|info| {
            info.lines()
                .any(|line| line.starts_with("inotify wd:") && line.contains(&inode))
        })
        .count()
}
