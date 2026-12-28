//! The English that `core/` and `modules/` put on screen, written down as it
//! read before it moved into the message catalogue. A changed word fails.
//! Sentences that only a private function can produce are pinned next to
//! that function or in `i18n`'s catalogue tests.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

use crate::core::fs::format::human_size;
use crate::core::fs::move_record::MoveRecord;
use crate::core::fs::trash;
use crate::core::fs::undo::{self, UndoEntry};
use crate::core::places::{self, UserDirs};
use crate::core::vfs::{Location, VfsError};

#[test]
fn sidebar_places() {
    let dirs = UserDirs {
        desktop: Some("/h/a".into()),
        download: Some("/h/b".into()),
        documents: Some("/h/c".into()),
        music: Some("/h/d".into()),
        pictures: Some("/h/e".into()),
        videos: Some("/h/f".into()),
        ..UserDirs::default()
    };
    let labels: Vec<String> = places::build(&PathBuf::from("/h"), &dirs, &[], &[])
        .into_iter()
        .map(|place| place.label)
        .collect();
    assert_eq!(
        labels,
        [
            "Home",
            "Desktop",
            "Downloads",
            "Documents",
            "Music",
            "Pictures",
            "Videos",
            "Trash"
        ]
    );
}

#[test]
fn undo_labels() {
    let at = |path: &str| Location::local(PathBuf::from(path));
    let moved = |count: usize| {
        let pairs = vec![(at("/a/x.txt"), at("/b/x.txt")); count];
        UndoEntry::Move(MoveRecord::of_renames(pairs))
    };
    assert_eq!(moved(0).label(), "Nothing to undo");
    assert_eq!(moved(1).label(), "Moved \"x.txt\"");
    assert_eq!(moved(2).label(), "Moved 2 items");
    assert_eq!(moved(1234).label(), "Moved 1234 items");

    let rename = UndoEntry::Rename {
        from: at("/a/{ $name }.txt"),
        to: at("/a/new"),
    };
    assert_eq!(rename.label(), "Renamed \"{ $name }.txt\"");

    let dir = scratch("label");
    let name = dir.join(OsString::from_vec(b"b\xff".to_vec()));
    std::fs::write(&name, "").expect("write");
    let deleted = UndoEntry::Trash {
        id: trash::trash_into(&name, &dir.join("Trash")).expect("trash"),
        original: Location::local(name),
    };
    let label = deleted.label();
    std::fs::remove_dir_all(&dir).expect("clean up");
    assert_eq!(label, "Deleted \"b\u{fffd}\"");

    let created = UndoEntry::New { created: at("/") };
    assert_eq!(created.label(), "Created \"/\"");
    let created = UndoEntry::NewFile {
        created: at("/a/New File"),
    };
    assert_eq!(created.label(), "Created \"New File\"");
}

#[tokio::test]
async fn undo_without_a_backend() {
    let at = |path: &str| Location {
        scheme: "gopher".into(),
        authority: None,
        path: path.into(),
    };
    let entry = UndoEntry::Rename {
        from: at("/a"),
        to: at("/b"),
    };
    assert_eq!(
        undo::apply(entry).await,
        Err("no backend for scheme \"gopher\"".to_owned())
    );
}

#[test]
fn vfs_errors() {
    let location = || "/x/{ $y }".to_owned();
    let message = || "the backend's words".to_owned();
    let cases = [
        (
            VfsError::NotFound {
                location: location(),
            },
            "/x/{ $y } doesn't exist",
        ),
        (
            VfsError::PermissionDenied {
                location: location(),
            },
            "You don't have permission to open /x/{ $y }",
        ),
        (
            VfsError::AlreadyExists {
                location: location(),
            },
            "/x/{ $y } already exists",
        ),
        (
            VfsError::NotADirectory {
                location: location(),
            },
            "/x/{ $y } isn't a folder",
        ),
        (
            VfsError::IsADirectory {
                location: location(),
            },
            "/x/{ $y } is a folder",
        ),
        (
            VfsError::Unavailable { message: message() },
            "the backend's words",
        ),
        (
            VfsError::Unsupported {
                operation: "creating links".to_owned(),
            },
            "This location doesn't support creating links",
        ),
        (
            VfsError::CrossDevice { message: message() },
            "the backend's words",
        ),
        (VfsError::TooDeep, "its folders are nested too deeply"),
        (
            VfsError::PathTooLong,
            "a name in it, or a path, is too long",
        ),
        (
            VfsError::Other { message: message() },
            "the backend's words",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
}

#[test]
fn size_units() {
    assert_eq!(human_size(0), "0 B");
    assert_eq!(human_size(1), "1 B");
    assert_eq!(human_size(1023), "1023 B");
    assert_eq!(human_size(1536), "1.5 KB");
    assert_eq!(human_size(3 << 20), "3.0 MB");
    assert_eq!(human_size(3 << 30), "3.0 GB");
    assert_eq!(human_size(3 << 40), "3.0 TB");
    assert_eq!(human_size(3000 << 40), "3000.0 TB");
}

#[test]
fn a_trash_record_that_cannot_be_read() {
    let dir = scratch("record");
    let file = dir.join("x");
    std::fs::write(&file, "").expect("write");
    let trash_dir = dir.join("Trash");
    let id = trash::trash_into(&file, &trash_dir).expect("trash");
    let info_path = trash_dir.join("info/x.trashinfo");
    std::fs::write(&info_path, "nonsense").expect("write");
    let error = trash::restore(&id);
    std::fs::remove_dir_all(&dir).expect("clean up");
    assert_eq!(
        error.map_err(|error| error.to_string()),
        Err(format!(
            "{} isn't a valid .trashinfo file",
            info_path.display()
        ))
    );
}

/// An empty temporary directory, removed by the test that asked for it.
fn scratch(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("skidbladnir-wording-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}
