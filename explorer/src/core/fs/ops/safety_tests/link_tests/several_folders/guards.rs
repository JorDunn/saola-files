//! One test for each place that has to go by where a picked item really is,
//! or has to tell [`Picked`] of something new.

use super::*;

/// Every answer is Overwrite, on a backend that works.
async fn run(
    places: Places,
    backend: Steps,
    kind: OpKind,
    sources: &[PathBuf],
    into: &Path,
) -> Went {
    paste_with(
        places,
        backend,
        kind,
        sources,
        into,
        |_| (LinkChoice::Overwrite, false),
        |_| (ConflictChoice::Overwrite, false),
    )
    .await
}

fn message(id: &str) -> VfsError {
    VfsError::Other {
        message: match id {
            "into-itself-move" => crate::tr!("move-into-itself"),
            "into-itself-copy" => crate::tr!("copy-into-itself"),
            _ => crate::tr!("error-picked-replaced"),
        },
    }
}

/// `l` leads to `p`. It is picked together with `l/r`, which holds the folder
/// pasted into. The first rename takes `l` away, and `l/r` with it: the folder
/// that would be walked is still `p/r`.
#[tokio::test]
async fn a_folder_that_holds_the_destination_is_refused_however_it_is_reached() {
    for places in TOGETHER {
        for kind in KINDS {
            let root = new_root(&["p/r/d"]);
            put(root.join("p/r/f"), NEW);
            link(root.join("p"), root.join("l"));
            let sources = [root.join("l"), root.join("l/r")];
            let went = run(
                places,
                places.backend(),
                kind,
                &sources,
                &root.join("p/r/d"),
            )
            .await;
            let what = format!("{places:?} {kind:?}: {:?}", went.errors);
            let refused = match kind {
                OpKind::Move => message("into-itself-move"),
                _ => message("into-itself-copy"),
            };
            let [(at, err)] = &went.errors[..] else {
                panic!("{what}");
            };
            assert_eq!(
                (at, err),
                (&places.at(&sources[1], true), &refused),
                "{what}"
            );
            assert_eq!(read(root.join("p/r/f")), NEW, "{what}");
            assert!(!present(root.join("p/r/d/r")), "{what}");
            cleanup(root);
        }
    }
}

/// What is counted before the first write is what gets walked, also when the
/// picked path no longer leads there.
#[tokio::test]
async fn what_is_reached_through_a_moved_link_is_still_counted() {
    for places in TOGETHER {
        let root = new_root(&["p", "x"]);
        put(root.join("p/f"), NEW);
        put(root.join("x/f"), OLD);
        link(root.join("p"), root.join("l"));
        let sources = [root.join("l"), root.join("l/f")];
        let went = run(
            places,
            places.backend(),
            OpKind::Move,
            &sources,
            &root.join("x"),
        )
        .await;
        let what = format!("{places:?}: {:?}", went.errors);
        assert!(went.errors.is_empty(), "{what}");
        assert_eq!(read(root.join("x/f")), NEW, "{what}");
        // Across two disks the link is one of them.
        let counted = 1 + usize::from(places == Places::TwoDisks);
        assert_eq!(went.files_total, counted, "{what}");
        cleanup(root);
    }
}

/// A server that doesn't say where a link leads: the items are taken by the
/// paths they were picked with, all of them.
#[tokio::test]
async fn every_item_reached_through_a_link_goes_where_no_real_path_can_be_told() {
    for places in [Places::OneServer, Places::FromServer] {
        for kind in KINDS {
            let root = new_root(&["d", "dst"]);
            let names = ["a", "b", "c", "e"];
            names
                .iter()
                .for_each(|name| put(root.join("d").join(name), NEW));
            link(root.join("d"), root.join("via"));
            let sources = names.map(|name| root.join("via").join(name));
            let backend = Steps {
                blind: true,
                ..places.backend()
            };
            let went = run(places, backend, kind, &sources, &root.join("dst")).await;
            let what = format!("{places:?} {kind:?}: {:?}", went.errors);
            assert!(went.errors.is_empty(), "{what}");
            for name in names {
                assert_eq!(read(root.join("dst").join(name)), NEW, "{what}");
            }
            cleanup(root);
        }
    }
}

/// The folder pasted into is reached through a link. What arrives there is
/// still known by where it really is.
#[tokio::test]
async fn what_arrives_through_a_linked_destination_is_not_taken_for_a_picked_item() {
    for places in TOGETHER {
        for kind in KINDS {
            let root = new_root(&["a/x", "b/x", "d"]);
            put(root.join("a/x/z"), OLD);
            put(root.join("b/x/z"), NEW);
            link(root.join("a/x"), root.join("d/l"));
            link(root.join("a"), root.join("to-a"));
            let mut sources = vec![root.join("b/x"), root.join("d/l/z")];
            if kind == OpKind::Move {
                sources.insert(0, root.join("a/x/z"));
            }
            let went = run(places, places.backend(), kind, &sources, &root.join("to-a")).await;
            let what = format!("{places:?} {kind:?}");
            assert_left_out(&went, &root.join("d/l/z"), &what);
            assert_eq!(read(root.join("a/x/z")), NEW, "{what}");
            assert_eq!(present(root.join("a/z")), kind == OpKind::Move, "{what}");
            cleanup(root);
        }
    }
}

/// `dst/m/<name>` is picked and moved up into `dst`. Then `src/m` is merged
/// into `dst/m` and brings something of that name. The third pick is the first
/// one again, spelled through a link.
struct Refilled {
    name: &'static str,
    /// The picked one and what `src/m` brings are folders.
    folders: bool,
    /// `dst/m` has another item of the name that `src/m` brings, so both are
    /// kept, and the new one gets the picked one's freed name.
    keep_both: bool,
}

#[tokio::test]
async fn a_name_filled_again_inside_a_merged_folder_is_not_the_picked_item() {
    let cases = [
        Refilled {
            name: "x",
            folders: false,
            keep_both: false,
        },
        Refilled {
            name: "x",
            folders: true,
            keep_both: false,
        },
        Refilled {
            name: "x (copy)",
            folders: false,
            keep_both: true,
        },
    ];
    for places in TOGETHER {
        for case in &cases {
            let root = new_root(&["dst/m", "src/m"]);
            let old = root.join("dst/m").join(case.name);
            // What comes in: under the freed name, or beside a taken one.
            let brought = if case.keep_both { "x" } else { case.name };
            let new = root.join("src/m").join(brought);
            if case.folders {
                folder(&old);
                folder(&new);
                put(old.join("old"), OLD);
                put(new.join("new"), NEW);
            } else {
                put(&old, OLD);
                put(&new, NEW);
            }
            if case.keep_both {
                put(root.join("dst/m/x"), b"theirs");
            }
            link(root.join("dst/m"), root.join("via"));
            let through = root.join("via").join(case.name);
            let sources = [old.clone(), root.join("src/m"), through.clone()];
            let went = paste_with(
                places,
                places.backend(),
                OpKind::Move,
                &sources,
                &root.join("dst"),
                |_| (LinkChoice::Cancel, false),
                |asked| {
                    let kept = asked.dest.path.ends_with("m/x");
                    let choice = match kept {
                        true => ConflictChoice::RenameCopy,
                        false => ConflictChoice::Overwrite,
                    };
                    (choice, false)
                },
            )
            .await;
            let what = format!("{places:?} {} folders: {}", case.name, case.folders);
            assert_left_out(&went, &through, &what);
            let up = root.join("dst").join(case.name);
            if case.folders {
                assert_eq!(read(up.join("old")), OLD, "{what}");
                assert!(!present(up.join("new")), "{what}");
                assert_eq!(read(old.join("new")), NEW, "{what}");
            } else {
                assert_eq!(read(&up), OLD, "{what}");
                assert_eq!(read(&old), NEW, "{what}");
            }
            cleanup(root);
        }
    }
}

/// The link `dst/m/l` is picked, by another spelling. The folder `src/m/l`
/// takes its place first, in one rename or built beside it.
#[tokio::test]
async fn a_folder_that_took_a_picked_links_place_is_not_moved_for_it() {
    for places in TOGETHER {
        let root = new_root(&["dst/m", "dst/l", "src/m/l", "behind"]);
        put(root.join("src/m/l/new"), NEW);
        link(root.join("behind"), root.join("dst/m/l"));
        link(root.join("dst/m"), root.join("via"));
        let sources = [root.join("src/m"), root.join("via/l")];
        let went = run(
            places,
            places.backend(),
            OpKind::Move,
            &sources,
            &root.join("dst"),
        )
        .await;
        let what = format!("{places:?}: {:?}", went.errors);
        // Named by its real path: the links of the paths have been settled.
        assert_left_out(&went, &root.join("dst/m/l"), &what);
        assert_eq!(read(root.join("dst/m/l/new")), NEW, "{what}");
        assert!(!present(root.join("dst/l/new")), "{what}");
        cleanup(root);
    }
}

/// The same with every call going wrong once: what took the link's place is
/// never moved for it, also when the swap is left half done.
#[tokio::test]
async fn a_half_done_swap_does_not_get_the_new_folder_moved() {
    for places in TOGETHER {
        for wrong in [Wrong::Fails, Wrong::AnswerLost] {
            for at in 1.. {
                let root = new_root(&["dst/m", "dst/l", "src/m/l", "behind"]);
                put(root.join("src/m/l/new"), NEW);
                link(root.join("behind"), root.join("dst/m/l"));
                link(root.join("dst/m"), root.join("via"));
                let sources = [root.join("src/m"), root.join("via/l")];
                let backend = Steps {
                    trip: Trip::at(at, wrong, Arc::default()),
                    ..places.backend()
                };
                let trip = backend.trip.clone();
                let went = run(places, backend, OpKind::Move, &sources, &root.join("dst")).await;
                let what = format!("{places:?} {wrong:?} at {at}: {:?}", went.errors);
                assert!(!present(root.join("dst/l/new")), "{what}");
                cleanup(root);
                if !trip.tripped() {
                    break;
                }
            }
        }
    }
}

/// An Overwrite, or a new file, that fails and changes nothing takes no
/// picked item's place.
#[tokio::test]
async fn a_write_that_failed_and_changed_nothing_leaves_nothing_out() {
    if running_as_root() {
        return;
    }
    let lock = |at: &Path, mode: u32| {
        std::fs::set_permissions(at, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    // A Copy reads; a Move on one disk would only rename.
    for places in TOGETHER {
        let root = new_root(&["src", "dst"]);
        put(root.join("src/f"), NEW);
        put(root.join("dst/f"), OLD);
        lock(&root.join("src/f"), 0o000);
        link(root.join("dst"), root.join("via"));
        let sources = [root.join("src/f"), root.join("via/f")];
        let went = run(
            places,
            places.backend(),
            OpKind::Copy,
            &sources,
            &root.join("dst"),
        )
        .await;
        lock(&root.join("src/f"), 0o644);
        let what = format!("{places:?}: {:?}", went.errors);
        let [(at, VfsError::PermissionDenied { .. })] = &went.errors[..] else {
            panic!("{what}");
        };
        assert_eq!(at, &places.at(&sources[0], true), "{what}");
        assert_eq!(read(root.join("dst/f")), OLD, "{what}");
        cleanup(root);
    }
    // A folder never replaces a file, also when the answer is Overwrite.
    for places in TOGETHER {
        let root = new_root(&["src/f", "dst"]);
        put(root.join("dst/f"), OLD);
        link(root.join("dst"), root.join("via"));
        let sources = [root.join("src/f"), root.join("via/f")];
        let went = run(
            places,
            places.backend(),
            OpKind::Copy,
            &sources,
            &root.join("dst"),
        )
        .await;
        let what = format!("{places:?}: {:?}", went.errors);
        let [(_, VfsError::NotADirectory { .. })] = &went.errors[..] else {
            panic!("{what}");
        };
        assert_eq!(read(root.join("dst/f")), OLD, "{what}");
        cleanup(root);
    }
    // The freed name stays free: the last pick is gone, not replaced.
    let places = Places::TwoDisks;
    let root = new_root(&["dst/m", "src/m"]);
    put(root.join("dst/m/x"), OLD);
    put(root.join("src/m/x"), NEW);
    lock(&root.join("src/m/x"), 0o000);
    link(root.join("dst/m"), root.join("via"));
    let sources = [root.join("dst/m/x"), root.join("src/m"), root.join("via/x")];
    let went = run(
        places,
        places.backend(),
        OpKind::Move,
        &sources,
        &root.join("dst"),
    )
    .await;
    lock(&root.join("src/m/x"), 0o644);
    let gone = went.errors.iter().find(|(at, _)| at.path == sources[2]);
    assert!(
        matches!(gone, Some((_, VfsError::NotFound { .. }))),
        "{:?}",
        went.errors
    );
    cleanup(root);
}

/// An error from deep inside a picked folder names it by the path that was
/// picked, also one through a link.
#[tokio::test]
async fn errors_name_the_paths_as_they_were_picked() {
    if running_as_root() {
        return;
    }
    let lock = |at: &Path, mode: u32| {
        std::fs::set_permissions(at, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    for (places, kind) in [
        (Places::OneDisk, OpKind::Copy),
        (Places::TwoDisks, OpKind::Move),
        (Places::OneServer, OpKind::Copy),
    ] {
        let root = new_root(&["p/folder/sub", "dst"]);
        put(root.join("p/folder/sub/f"), NEW);
        lock(&root.join("p/folder/sub/f"), 0o000);
        link(root.join("p"), root.join("via"));
        let sources = [root.join("via/folder")];
        let went = run(places, places.backend(), kind, &sources, &root.join("dst")).await;
        lock(&root.join("p/folder/sub/f"), 0o644);
        let what = format!("{places:?} {kind:?}: {:?}", went.errors);
        let named: Vec<_> = went.errors.iter().map(|(at, _)| at.path.clone()).collect();
        assert_eq!(
            named.first(),
            Some(&root.join("via/folder/sub/f")),
            "{what}"
        );
        assert!(named.iter().all(|at| at.starts_with(&sources[0])), "{what}");
        cleanup(root);
    }
}

/// Each call in turn does its work and reports that it failed. What `src/m`
/// brought is still never moved for the third pick. (Where the first pick
/// failed, the third one is the only one that moves the folder, with what was
/// merged into it, which is right.)
#[tokio::test]
async fn a_lost_answer_does_not_hide_that_something_arrived() {
    for places in TOGETHER {
        for folders in [false, true] {
            for at in 1.. {
                let root = new_root(&["dst/m", "src/m"]);
                let (old, new) = (root.join("dst/m/x"), root.join("src/m/x"));
                if folders {
                    folder(&old);
                    folder(&new);
                    put(new.join("new"), NEW);
                } else {
                    put(&old, OLD);
                    put(&new, NEW);
                }
                link(root.join("dst/m"), root.join("via"));
                let sources = [old, root.join("src/m"), root.join("via/x")];
                let backend = Steps {
                    trip: Trip::at(at, Wrong::AnswerLost, Arc::default()),
                    ..places.backend()
                };
                let trip = backend.trip.clone();
                let went = run(places, backend, OpKind::Move, &sources, &root.join("dst")).await;
                let what = format!("{places:?} {folders} at {at}: {:?}", went.errors);
                let up = root.join("dst/x");
                let first = places.at(&sources[0], true);
                if went.errors.iter().all(|(at, _)| *at != first) {
                    // It is gone from where it was, so the third pick can
                    // only be refused: not there, or something else there.
                    let third = places.at(&sources[2], true);
                    assert!(went.errors.iter().any(|(at, _)| *at == third), "{what}");
                    if folders {
                        assert!(!present(up.join("new")), "{what}");
                    } else {
                        let holds_new = std::fs::read(&up).is_ok_and(|data| data == NEW);
                        assert!(!holds_new, "{what}");
                    }
                }
                cleanup(root);
                if !trip.tripped() {
                    break;
                }
            }
        }
    }
}

/// A server that doesn't say where a link leads: while a waiting item's path
/// may go through the link at the destination, the link is not replaced. A
/// Copy would otherwise take what is under that path afterwards.
#[tokio::test]
async fn a_link_stays_while_a_waiting_path_that_cannot_be_told_may_go_through_it() {
    for kind in KINDS {
        let root = new_root(&["dst", "home", "src/l"]);
        put(root.join("home/z"), OLD);
        put(root.join("src/l/z"), NEW);
        link(root.join("home"), root.join("dst/l"));
        link(root.join("dst"), root.join("via"));
        let sources = [root.join("src/l"), root.join("via/l/z")];
        let places = Places::OneServer;
        let backend = Steps {
            blind: true,
            ..places.backend()
        };
        let went = run(places, backend, kind, &sources, &root.join("dst")).await;
        let what = format!("{kind:?}: {:?}", went.errors);
        let unknown = VfsError::Other {
            message: crate::tr!("link-overwrite-path-unknown"),
        };
        let [(_, err)] = &went.errors[..] else {
            panic!("{what}");
        };
        assert_eq!(err, &unknown, "{what}");
        assert_eq!(target_of(root.join("dst/l")), root.join("home"), "{what}");
        assert_eq!(read(root.join("dst/z")), OLD, "{what}");
        cleanup(root);
    }
}

/// `dst/m/f` is picked through a link, and `src/m/f` overwrites it first. Also
/// with every call in turn losing its answer.
#[tokio::test]
async fn a_file_that_overwrote_a_picked_one_is_not_moved_for_it() {
    for places in TOGETHER {
        for at in 0.. {
            let root = new_root(&["dst/m", "src/m"]);
            put(root.join("dst/m/f"), OLD);
            put(root.join("src/m/f"), NEW);
            // Taken, so that the second pick is not renamed at once.
            put(root.join("dst/f"), b"theirs");
            link(root.join("dst/m"), root.join("via"));
            let sources = [root.join("src/m"), root.join("via/f")];
            let backend = Steps {
                trip: Trip::at(at, Wrong::AnswerLost, Arc::default()),
                ..places.backend()
            };
            let trip = backend.trip.clone();
            let went = run(places, backend, OpKind::Move, &sources, &root.join("dst")).await;
            let what = format!("{places:?} at {at}: {:?}", went.errors);
            assert_ne!(read(root.join("dst/f")), NEW, "{what}");
            if at == 0 {
                assert_left_out(&went, &sources[1], &what);
                assert_eq!(read(root.join("dst/m/f")), NEW, "{what}");
            }
            cleanup(root);
            if at > 0 && !trip.tripped() {
                break;
            }
        }
    }
}

/// The link replaced is on this computer and the items are on a server, so
/// none of their paths can go through it, though the server doesn't say where
/// its folders really are.
#[tokio::test]
async fn a_local_link_to_a_file_is_replaced_from_a_server_that_hides_its_links() {
    for kind in KINDS {
        let root = new_root(&["d", "dst", "home"]);
        put(root.join("d/f"), NEW);
        put(root.join("home/z"), OLD);
        link(root.join("home/z"), root.join("dst/f"));
        link(root.join("d"), root.join("via"));
        let places = Places::FromServer;
        let backend = Steps {
            blind: true,
            ..places.backend()
        };
        let sources = [root.join("via/f")];
        let went = run(places, backend, kind, &sources, &root.join("dst")).await;
        let what = format!("{kind:?}: {:?}", went.errors);
        assert!(went.errors.is_empty(), "{what}");
        let replaced = std::fs::symlink_metadata(root.join("dst/f")).unwrap();
        assert!(replaced.is_file(), "{what}");
        assert_eq!(read(root.join("dst/f")), NEW, "{what}");
        assert_eq!(read(root.join("home/z")), OLD, "{what}");
        cleanup(root);
    }
}

/// The accepted limit: a server that doesn't say where a link leads has its
/// items taken by the paths they were picked with. `c/l/f` then is whatever is
/// under that path by its turn, and `q/f`, which nobody picked, is moved.
#[tokio::test]
async fn a_server_that_hides_its_links_has_an_item_taken_by_its_path() {
    let root = new_root(&["a/x/z", "b/x", "c", "q"]);
    put(root.join("a/x/z/f"), NEW);
    put(root.join("q/f"), OLD);
    link(root.join("q"), root.join("b/x/z"));
    link(root.join("a/x/z"), root.join("c/l"));
    let sources = [root.join("a/x/z"), root.join("b/x"), root.join("c/l/f")];
    let places = Places::OneServer;
    let backend = Steps {
        blind: true,
        ..places.backend()
    };
    let went = run(places, backend, OpKind::Move, &sources, &root.join("a")).await;
    assert!(went.errors.is_empty(), "{:?}", went.errors);
    assert_eq!(read(root.join("a/f")), OLD);
    assert!(!present(root.join("q/f")));
    assert_eq!(read(root.join("a/z/f")), NEW);
    cleanup(root);
}

/// The names are free, so the link and the file behind it are both moved with
/// one rename each. The second one can't go by its path any more.
#[tokio::test]
async fn an_item_behind_a_link_that_was_renamed_first_is_still_moved() {
    for places in [Places::OneDisk, Places::OneServer] {
        let root = new_root(&["p", "x"]);
        put(root.join("p/f"), NEW);
        link(root.join("p"), root.join("l"));
        let sources = [root.join("l"), root.join("l/f")];
        let went = run(
            places,
            places.backend(),
            OpKind::Move,
            &sources,
            &root.join("x"),
        )
        .await;
        let what = format!("{places:?}: {:?}", went.errors);
        assert!(went.errors.is_empty(), "{what}");
        assert_eq!(read(root.join("x/f")), NEW, "{what}");
        assert!(!present(root.join("p/f")), "{what}");
        assert_eq!(went.files_total, 0, "{what}");
        cleanup(root);
    }
}

/// The question about a taken name shows the path that was picked, as errors
/// do.
#[tokio::test]
async fn a_question_names_the_source_as_it_was_picked() {
    for places in TOGETHER {
        for kind in KINDS {
            let root = new_root(&["p/folder", "dst/folder"]);
            put(root.join("p/folder/f"), NEW);
            put(root.join("dst/folder/f"), OLD);
            link(root.join("p"), root.join("via"));
            let sources = [root.join("via/folder")];
            let went = run(places, places.backend(), kind, &sources, &root.join("dst")).await;
            let what = format!("{places:?} {kind:?}: {:?}", went.errors);
            let asked: Vec<_> = went.names.iter().map(|c| c.source.clone()).collect();
            let picked = places.at(&root.join("via/folder/f"), true);
            assert_eq!(asked.last(), Some(&picked), "{what}");
            cleanup(root);
        }
    }
}

/// The same server as the link: a path on it can go through what takes the
/// link's place. The link led to a folder, another program put a file there
/// while the question was open, and the link pasted leads to a folder again.
#[tokio::test]
async fn a_link_to_a_file_stays_while_a_path_on_its_server_may_go_through_the_new_one() {
    for kind in KINDS {
        let root = new_root(&["dst", "behind", "other", "src"]);
        put(root.join("behind/z"), NEW);
        put(root.join("other/z"), OLD);
        put(root.join("dst/z"), b"theirs");
        link(root.join("behind"), root.join("dst/l"));
        link(root.join("other"), root.join("src/l"));
        link(root.join("dst"), root.join("via"));
        let sources = [root.join("src/l"), root.join("via/l/z")];
        let places = Places::OneServer;
        let backend = Steps {
            blind: true,
            ..places.backend()
        };
        let behind = root.join("behind");
        let went = paste_with(
            places,
            backend,
            kind,
            &sources,
            &root.join("dst"),
            |_| (LinkChoice::Overwrite, false),
            |_| {
                if behind.is_dir() {
                    std::fs::remove_dir_all(&behind).unwrap();
                    put(&behind, NEW);
                }
                (ConflictChoice::Overwrite, false)
            },
        )
        .await;
        let what = format!("{kind:?}: {:?}", went.errors);
        assert_eq!(target_of(root.join("dst/l")), behind, "{what}");
        assert_eq!(read(root.join("other/z")), OLD, "{what}");
        assert_eq!(read(root.join("dst/z")), b"theirs", "{what}");
        cleanup(root);
    }
}

/// A link to a folder stays, as before: such a server can be this computer,
/// and then its paths do go through a link here.
#[tokio::test]
async fn a_local_link_to_a_folder_stays_under_a_file_from_such_a_server() {
    for kind in KINDS {
        let root = new_root(&["d", "dst", "home"]);
        put(root.join("d/f"), NEW);
        link(root.join("home"), root.join("dst/f"));
        link(root.join("d"), root.join("via"));
        let places = Places::FromServer;
        let backend = Steps {
            blind: true,
            ..places.backend()
        };
        let sources = [root.join("via/f")];
        let went = run(places, backend, kind, &sources, &root.join("dst")).await;
        let what = format!("{kind:?}: {:?}", went.errors);
        let unknown = VfsError::Other {
            message: crate::tr!("link-overwrite-path-unknown"),
        };
        let [(_, err)] = &went.errors[..] else {
            panic!("{what}");
        };
        assert_eq!(err, &unknown, "{what}");
        assert_eq!(target_of(root.join("dst/f")), root.join("home"), "{what}");
        cleanup(root);
    }
}
