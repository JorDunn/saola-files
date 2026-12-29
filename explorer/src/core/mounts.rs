//! The kernel's mount table, to tell when a disk has come or gone.
//!
//! It is what knows about every mount, also one made by hand with no disk
//! service. inotify doesn't report a mount, and the kernel does not have to be
//! asked again and again: `/proc/self/mountinfo` raises a priority event
//! (`EPOLLPRI`) when the table changes, which [`watch`] waits for.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use futures::stream::{self, BoxStream, StreamExt};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

/// Where the kernel shows the mount table of this process.
pub const TABLE: &str = "/proc/self/mountinfo";

/// The mount table as it was when it was read: for each mount point, the line
/// of the mount on top of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mounts(HashMap<PathBuf, Vec<u8>>);

impl Mounts {
    /// Empty when the table can't be read, so that nothing ever differs.
    pub fn read(table: &Path) -> Self {
        match fs::read(table) {
            Ok(table) => Self::parse(&table),
            Err(err) => {
                eprintln!("skidbladnir: couldn't read {}: {err}", table.display());
                Mounts::default()
            }
        }
    }

    fn parse(table: &[u8]) -> Self {
        let lines = table.split(|byte| *byte == b'\n');
        let mounts = lines.filter_map(|line| {
            // The fifth field is the mount point.
            let at = line.split(|byte| *byte == b' ').nth(4)?;
            Some((PathBuf::from(unescape(at)), line.to_vec()))
        });
        // A later line is mounted over an earlier one, and so replaces it.
        Mounts(mounts.collect())
    }

    /// Whether reading `path` would make an automounter mount something: the
    /// mount it is on is an automount point with nothing mounted over it.
    pub fn would_automount(&self, path: &Path) -> bool {
        self.holding(path).is_some_and(|line| {
            // The filesystem type is the first field after a lone `-`.
            let mut fields = line.split(|byte| *byte == b' ');
            fields.by_ref().find(|field| *field == b"-");
            fields.next() == Some(b"autofs")
        })
    }

    /// The mount that `path` is on. It is another one, or says something else,
    /// after a disk at or above `path` was mounted or unmounted.
    pub fn holding(&self, path: &Path) -> Option<&[u8]> {
        path.ancestors()
            .find_map(|at| self.0.get(at))
            .map(Vec::as_slice)
    }
}

/// A path as the table writes it: a space, tab, line break or backslash is a
/// backslash and three octal digits.
fn unescape(field: &[u8]) -> OsString {
    let mut bytes = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&first, after)) = rest.split_first() {
        let escaped = after
            .get(..3)
            .filter(|_| first == b'\\')
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match escaped {
            Some(byte) => {
                bytes.push(byte);
                rest = after.get(3..).unwrap_or_default();
            }
            None => {
                bytes.push(first);
                rest = after;
            }
        }
    }
    OsString::from_vec(bytes)
}

enum Watching {
    Start(PathBuf),
    On(AsyncFd<File>),
}

/// One message once the watch is in place, so that no change from before then
/// is missed, and one after each change of the table. It ends if the table
/// can't be watched.
pub fn watch(table: PathBuf) -> BoxStream<'static, ()> {
    // `unfold` hands the state from one message to the next, so the open file
    // lives as long as the stream, and dropping the stream closes it.
    stream::unfold(Watching::Start(table), |watching| async move {
        match watching {
            Watching::Start(table) => {
                // `AsyncFd` registers the file with the runtime's `epoll`,
                // for priority events only: it is always readable.
                let file = File::open(&table)
                    .and_then(|file| AsyncFd::with_interest(file, Interest::PRIORITY));
                match file {
                    Ok(file) => Some(((), Watching::On(file))),
                    Err(err) => {
                        eprintln!("skidbladnir: couldn't watch {}: {err}", table.display());
                        None
                    }
                }
            }
            Watching::On(file) => {
                // The guard borrows `file`, so it goes before `file` is moved.
                // Clearing it makes the next wait sleep until the next change.
                file.ready(Interest::PRIORITY).await.ok()?.clear_ready();
                Some(((), Watching::On(file)))
            }
        }
    })
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::time::Duration;

    const TABLE_TEXT: &str = "\
25 1 8:2 / / rw shared:1 - ext4 /dev/sda2 rw
90 25 8:17 / /run/media/me/My\\040Stick rw shared:2 - vfat /dev/sdb1 rw
";

    #[test]
    fn a_path_is_on_the_nearest_mount_above_it() {
        let mounts = Mounts::parse(TABLE_TEXT.as_bytes());
        let line = |path: &str| mounts.holding(Path::new(path)).unwrap();
        assert!(line("/run/media/me/My Stick").starts_with(b"90 "));
        assert!(line("/run/media/me/My Stick/folder").starts_with(b"90 "));
        assert!(line("/run/media/me").starts_with(b"25 "));
        assert_eq!(Mounts::default().holding(Path::new("/")), None);
    }

    #[test]
    fn the_mount_on_top_counts() {
        let over = format!("{TABLE_TEXT}91 25 0:50 / /run/media/me rw - tmpfs t rw\n");
        let mounts = Mounts::parse(format!("{over}92 91 0:51 / /run/media/me rw").as_bytes());
        let line = mounts.holding(Path::new("/run/media/me")).unwrap();
        assert!(line.starts_with(b"92 "));
    }

    #[test]
    fn reading_below_an_idle_automount_would_mount_it() {
        let idle = "25 1 8:2 / / rw - ext4 /dev/sda2 rw\n\
            60 25 0:40 / /mnt/disk rw shared:3 - autofs systemd-1 rw\n";
        let mounted = format!("{idle}61 60 8:17 / /mnt/disk rw - vfat /dev/sdb1 rw\n");
        let would = |table: &str, path: &str| {
            Mounts::parse(table.as_bytes()).would_automount(Path::new(path))
        };
        assert!(would(idle, "/mnt/disk"));
        assert!(would(idle, "/mnt/disk/folder"));
        assert!(!would(idle, "/mnt"));
        assert!(!would(&mounted, "/mnt/disk/folder"));
    }

    #[test]
    fn an_escaped_name_keeps_its_bytes() {
        assert_eq!(
            unescape(br"a\040b\011c\012d\134e").as_bytes(),
            b"a b\tc\nd\\e"
        );
        // Not an escape, and not UTF-8.
        assert_eq!(unescape(b"a\\9\xff\\").as_bytes(), b"a\\9\xff\\");
    }

    #[tokio::test]
    async fn the_watch_says_that_it_is_in_place_and_then_waits_for_a_change() {
        let mut changes = watch(PathBuf::from(TABLE));
        assert_eq!(changes.next().await, Some(()));
        // A watch that woke up for no reason would send one message after the
        // other. Something else on the computer may mount during the test, so
        // a few are allowed.
        let mut more = 0;
        let count = async {
            while more < 100 && changes.next().await.is_some() {
                more += 1;
            }
        };
        let _ = tokio::time::timeout(Duration::from_millis(200), count).await;
        assert!(more < 100, "it doesn't wait for a change");
    }
}
