//! What the undo notice says: what an undo would take back, or has taken
//! back, and in which folder when that isn't the one on screen. An undo can
//! change a folder nobody is looking at.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};

use crate::core::fs::move_record::MoveRecord;
use crate::core::fs::undo::UndoEntry;
use crate::core::vfs::Location;
use crate::tr;

/// One notice's worth of an undo entry, kept after the entry is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Told {
    undone: bool,
    what: What,
    place: Place,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum What {
    Nothing,
    Moved(OsString),
    MovedMany(usize),
    Renamed(OsString),
    BulkRenamed(usize),
    Deleted(OsString),
    Created(OsString),
}

/// The folder the items are in.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Place {
    Unknown,
    /// More than one, so none is named.
    Several,
    /// The folder, then any other paths it is known by.
    Folder(Vec<Location>),
}

impl Told {
    /// What an undo of `entry` would take back. The items are where the
    /// operation left them.
    pub fn offered(entry: &UndoEntry) -> Self {
        Self::new(entry, false)
    }

    /// What an undo of `entry` has taken back. The items are where they were
    /// before the operation.
    pub fn undone(entry: &UndoEntry) -> Self {
        Self::new(entry, true)
    }

    fn new(entry: &UndoEntry, undone: bool) -> Self {
        let (what, place) = match entry {
            UndoEntry::Move(record) => {
                let what = match record.items() {
                    [] => What::Nothing,
                    [one] => What::Moved(name_of(one)),
                    many => What::MovedMany(many.len()),
                };
                let place = match undone {
                    true => sources(record),
                    false => destination(record),
                };
                (what, place)
            }
            UndoEntry::Rename { from, .. } => (What::Renamed(name_of(from)), parent_of(from)),
            UndoEntry::BulkRename { dir, moves } => (
                What::BulkRenamed(moves.len()),
                Place::Folder(vec![dir.clone()]),
            ),
            UndoEntry::Trash { original, .. } => {
                (What::Deleted(name_of(original)), parent_of(original))
            }
            UndoEntry::New { created } | UndoEntry::NewFile { created } => {
                (What::Created(name_of(created)), parent_of(created))
            }
        };
        Told {
            undone,
            what,
            place,
        }
    }

    /// Whether this tells of an undo that is over.
    pub fn is_undone(&self) -> bool {
        self.undone
    }

    /// The sentence without the folder.
    pub(crate) fn what(&self, cut: &dyn Fn(&str) -> String) -> String {
        let cut_name = |name: &OsStr| cut(&name.to_string_lossy());
        match (&self.what, self.undone) {
            (What::Nothing, _) => tr!("undo-label-nothing"),
            (What::Moved(name), false) => tr!("undo-label-moved", name = cut_name(name)),
            (What::Moved(name), true) => tr!("undo-done-moved", name = cut_name(name)),
            (What::MovedMany(count), false) => tr!("undo-label-moved-many", count = *count),
            (What::MovedMany(count), true) => tr!("undo-done-moved-many", count = *count),
            (What::Renamed(name), false) => tr!("undo-label-renamed", name = cut_name(name)),
            (What::Renamed(name), true) => tr!("undo-done-renamed", name = cut_name(name)),
            (What::BulkRenamed(count), false) => tr!("undo-bulk-rename", count = *count),
            (What::BulkRenamed(count), true) => tr!("undo-done-bulk-rename", count = *count),
            (What::Deleted(name), false) => tr!("undo-label-deleted", name = cut_name(name)),
            (What::Deleted(name), true) => tr!("undo-done-deleted", name = cut_name(name)),
            (What::Created(name), false) => tr!("undo-label-created", name = cut_name(name)),
            (What::Created(name), true) => tr!("undo-done-created", name = cut_name(name)),
        }
    }

    /// The text, with every name passed through `cut`. A folder is named only
    /// if it isn't `on_screen`; `None` is for a screen that shows no folder.
    pub fn sentence(&self, on_screen: Option<&Location>, cut: &dyn Fn(&str) -> String) -> String {
        let what = self.what(cut);
        let cut_name = |name: &OsStr| cut(&name.to_string_lossy());
        let place = match &self.place {
            Place::Unknown => return what,
            Place::Several => tr!("undo-place-several"),
            Place::Folder(spellings) => {
                if on_screen.is_some_and(|shown| spellings.contains(shown)) {
                    return what;
                }
                let Some(folder) = spellings.first() else {
                    return what;
                };
                // `/` has no last part to go by.
                let name = folder.path.file_name().unwrap_or(folder.path.as_os_str());
                match &folder.authority {
                    Some(server) => tr!(
                        "undo-place-server",
                        folder = cut_name(name),
                        server = cut(server)
                    ),
                    None => tr!("undo-place-folder", folder = cut_name(name)),
                }
            }
        };
        match self.what {
            What::Moved(_) | What::MovedMany(_) => {
                tr!("undo-told-to", what = what, place = place)
            }
            What::Deleted(_) => tr!("undo-told-from", what = what, place = place),
            _ => tr!("undo-told-in", what = what, place = place),
        }
    }
}

/// The last part of `location`, or all of it for a root.
fn name_of(location: &Location) -> OsString {
    location
        .path
        .file_name()
        .map_or_else(|| location.to_string().into(), OsStr::to_os_string)
}

fn parent_of(location: &Location) -> Place {
    location
        .parent()
        .map_or(Place::Unknown, |folder| Place::Folder(vec![folder]))
}

/// The folders the picked items of a Move came from.
fn sources(record: &MoveRecord) -> Place {
    let mut folders = record.items().iter().map(Location::parent);
    let Some(Some(first)) = folders.next() else {
        return Place::Unknown;
    };
    if folders.any(|folder| folder.as_ref() != Some(&first)) {
        return Place::Several;
    }
    spelled(record, first)
}

/// The folder a Move put its picked items in. One Move has one destination,
/// so the first step about a picked item, or something in one, tells it.
fn destination(record: &MoveRecord) -> Place {
    let items: HashSet<&Location> = record.items().iter().collect();
    for (from, to) in record.moved() {
        // The steps have real paths; the items are spelled as picked.
        let spellings = record.other_names(from);
        for from in spellings.iter().chain([from]) {
            let mut above = Some(from.clone());
            // As far below the picked item as `from` is, `to` is below where
            // that item landed.
            let mut landed = Some(to.clone());
            while let (Some(at), Some(there)) = (above, landed) {
                if items.contains(&at) {
                    return there
                        .parent()
                        .map_or(Place::Unknown, |folder| spelled(record, folder));
                }
                above = at.parent();
                landed = there.parent();
            }
        }
    }
    Place::Unknown
}

/// `folder` with the other paths the Move knows it by.
fn spelled(record: &MoveRecord, folder: Location) -> Place {
    let others = record.other_names(&folder);
    Place::Folder(std::iter::once(folder).chain(others).collect())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::core::fs::move_record::MoveStep;

    fn at(path: &str) -> Location {
        Location::local(path)
    }

    fn server(path: &str) -> Location {
        Location {
            scheme: "sftp".to_owned(),
            authority: Some("me@host:22".to_owned()),
            path: PathBuf::from(path),
        }
    }

    fn whole(told: &Told, on_screen: Option<&Location>) -> String {
        told.sentence(on_screen, &str::to_owned)
    }

    /// A Move of each `(picked, landed)` pair by one rename.
    fn moved(pairs: &[(&str, &str)]) -> UndoEntry {
        let mut record = MoveRecord::default();
        for (from, to) in pairs {
            record.push(MoveStep::Renamed {
                from: at(from),
                to: at(to),
                id: None,
            });
            record.end_item(at(from));
        }
        UndoEntry::Move(record)
    }

    fn renamed() -> UndoEntry {
        UndoEntry::Rename {
            from: at("/home/docs/a.txt"),
            to: at("/home/docs/b.txt"),
        }
    }

    #[test]
    fn the_folder_on_screen_goes_unsaid() {
        let docs = at("/home/docs");
        let entry = renamed();
        assert_eq!(
            whole(&Told::offered(&entry), Some(&docs)),
            "Renamed \"a.txt\""
        );
        assert_eq!(
            whole(&Told::undone(&entry), Some(&docs)),
            "Undone: renamed \"a.txt\""
        );
    }

    #[test]
    fn another_folder_is_named() {
        let home = at("/home");
        let entry = renamed();
        for on_screen in [Some(&home), None] {
            assert_eq!(
                whole(&Told::offered(&entry), on_screen),
                "Renamed \"a.txt\" in “docs”"
            );
            assert_eq!(
                whole(&Told::undone(&entry), on_screen),
                "Undone: renamed \"a.txt\" in “docs”"
            );
        }
    }

    #[test]
    fn every_kind_of_entry_names_its_folder() {
        let created = UndoEntry::NewFile {
            created: at("/home/docs/n"),
        };
        let folder = UndoEntry::New {
            created: at("/home/docs/n"),
        };
        let bulk = UndoEntry::BulkRename {
            dir: at("/home/docs"),
            moves: vec![
                (OsString::from("b"), OsString::from("a")),
                (OsString::from("d"), OsString::from("c")),
            ],
        };
        for (entry, said) in [
            (created, "Undone: created \"n\" in “docs”"),
            (folder, "Undone: created \"n\" in “docs”"),
            (bulk, "Undone: renamed 2 items in “docs”"),
        ] {
            assert_eq!(whole(&Told::undone(&entry), None), said);
        }
    }

    /// Where the item is: at the destination until it is undone, and back
    /// at the source afterwards.
    #[test]
    fn a_move_names_where_its_item_is() {
        let entry = moved(&[("/home/src/a", "/home/dest/a")]);
        let (src, dest) = (at("/home/src"), at("/home/dest"));
        let offered = Told::offered(&entry);
        assert_eq!(whole(&offered, Some(&src)), "Moved \"a\" to “dest”");
        assert_eq!(whole(&offered, Some(&dest)), "Moved \"a\"");
        let undone = Told::undone(&entry);
        assert_eq!(
            whole(&undone, Some(&dest)),
            "Undone: moved \"a\" back to “src”"
        );
        assert_eq!(whole(&undone, Some(&src)), "Undone: moved \"a\" back");
    }

    /// A merge moves what is in the picked folder, not the folder.
    #[test]
    fn a_merged_folder_is_still_said_to_be_in_the_destination() {
        let mut record = MoveRecord::default();
        record.push(MoveStep::Renamed {
            from: at("/home/src/d/sub/f"),
            to: at("/home/dest/d/sub/f"),
            id: None,
        });
        record.end_item(at("/home/src/d"));
        let offered = Told::offered(&UndoEntry::Move(record));
        assert_eq!(whole(&offered, None), "Moved \"d\" to “dest”");
    }

    /// The record has real paths; the view may be in a folder through a link.
    #[test]
    fn a_folder_on_screen_under_another_path_goes_unsaid() {
        let mut record = MoveRecord::default();
        record.push(MoveStep::Renamed {
            from: at("/home/src/a"),
            to: at("/disk/dest/a"),
            id: None,
        });
        record.end_item(at("/home/src/a"));
        record.add_alias(at("/disk/dest"), at("/home/link"));
        let offered = Told::offered(&UndoEntry::Move(record));
        assert_eq!(whole(&offered, Some(&at("/home/link"))), "Moved \"a\"");
    }

    #[test]
    fn items_from_several_folders_are_said_to_go_back_to_several() {
        let entry = moved(&[("/a/x", "/dest/x"), ("/b/y", "/dest/y")]);
        assert_eq!(
            whole(&Told::undone(&entry), None),
            "Undone: moved 2 items back to several folders"
        );
    }

    #[test]
    fn a_folder_on_a_server_is_named_with_its_server() {
        let entry = UndoEntry::NewFile {
            created: server("/srv/www/x"),
        };
        assert_eq!(
            whole(&Told::undone(&entry), None),
            "Undone: created \"x\" in “www” on me@host:22"
        );
        let root = UndoEntry::New {
            created: server("/n"),
        };
        assert_eq!(
            whole(&Told::offered(&root), None),
            "Created \"n\" in “/” on me@host:22"
        );
        // The same path on this computer is another folder.
        assert!(whole(&Told::offered(&root), Some(&at("/"))).contains("on me@host"));
    }

    #[test]
    fn a_deleted_item_is_said_to_be_from_its_folder() {
        let root = std::env::temp_dir().join(format!(
            "skidbladnir-undo-told-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let docs = root.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("x"), b"").unwrap();
        let entry = UndoEntry::Trash {
            id: crate::core::fs::trash::trash_into(&docs.join("x"), &root.join("Trash")).unwrap(),
            original: Location::local(docs.join("x")),
        };
        assert_eq!(
            whole(&Told::offered(&entry), None),
            "Deleted \"x\" from “docs”"
        );
        assert_eq!(
            whole(&Told::undone(&entry), Some(&Location::local(&docs))),
            "Undone: deleted \"x\""
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn every_name_is_cut() {
        let entry = UndoEntry::Rename {
            from: server("/srv/folder/name"),
            to: server("/srv/folder/other"),
        };
        let said = Told::offered(&entry).sentence(None, &|_| "~".to_owned());
        assert_eq!(said, "Renamed \"~\" in “~” on ~");
    }
}
