//! Items picked from several folders, and paths that come to mean something
//! else while the operation runs (issue #233).

use std::os::unix::fs::PermissionsExt;

use super::*;

mod random;

/// The only error is the one for `left`, which was left where it is because
/// its path leads elsewhere now.
fn assert_left_out(went: &Went, left: &Path, what: &str) {
    let replaced = VfsError::Other {
        message: crate::tr!("error-picked-replaced"),
    };
    let [(at, err)] = &went.errors[..] else {
        panic!("{what}: {:?}", went.errors);
    };
    assert_eq!((at.path.as_path(), err), (left, &replaced), "{what}");
}

fn new_root(folders: &[&str]) -> PathBuf {
    let root = std::fs::canonicalize(tempdir()).unwrap();
    folders.iter().for_each(|name| folder(root.join(name)));
    root
}

/// `c/l` leads to `a/x/z`. That folder is moved away, and a link to `q`
/// arrives under its name before the turn of `c/l/f`.
#[tokio::test]
async fn a_path_through_a_name_that_something_else_took_is_left_out() {
    for places in TOGETHER {
        let root = new_root(&["a/x/z", "b/x", "c", "q"]);
        put(root.join("a/x/z/f"), NEW);
        put(root.join("q/f"), OLD);
        link(root.join("q"), root.join("b/x/z"));
        link(root.join("a/x/z"), root.join("c/l"));
        let sources = [root.join("a/x/z"), root.join("b/x"), root.join("c/l/f")];
        let went = overwrite_all(places, OpKind::Move, &sources, &root.join("a")).await;
        let what = format!("{places:?}");
        // A disk tells by the folder that is held, a server by the path.
        let [(at, _)] = &went.errors[..] else {
            panic!("{what}: {:?}", went.errors);
        };
        assert_eq!(at.path, sources[2], "{what}");
        assert_eq!(read(root.join("q/f")), OLD, "{what}");
        assert_eq!(read(root.join("a/z/f")), NEW, "{what}");
        assert_eq!(target_of(root.join("a/x/z")), root.join("q"), "{what}");
        assert!(!present(root.join("a/f")), "{what}");
        cleanup(root);
    }
}

/// The same on a server that doesn't say where a link leads. It can't be told
/// that the name on the way is the one that was taken.
#[tokio::test]
async fn a_path_that_cannot_be_told_is_left_out_once_something_has_arrived() {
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
    let went = paste_with(
        places,
        backend,
        OpKind::Move,
        &sources,
        &root.join("a"),
        |_| (LinkChoice::Cancel, false),
        |_| (ConflictChoice::Overwrite, false),
    )
    .await;
    assert_left_out(&went, &sources[2], "blind");
    assert_eq!(read(root.join("q/f")), OLD);
    assert_eq!(read(root.join("a/z/f")), NEW);
    cleanup(root);
}

/// `d/l/z` is `a/x/z`, by way of a link. That file is moved away and another
/// arrives under its name, in the very same folder.
#[tokio::test]
async fn a_file_that_took_the_name_of_a_moved_one_is_left_out() {
    for places in TOGETHER {
        for kind in KINDS {
            let root = new_root(&["a/x", "b/x", "d"]);
            put(root.join("a/x/z"), OLD);
            put(root.join("b/x/z"), NEW);
            link(root.join("a/x"), root.join("d/l"));
            let mut sources = vec![root.join("b/x"), root.join("d/l/z")];
            if kind == OpKind::Move {
                sources.insert(0, root.join("a/x/z"));
            }
            let went = overwrite_all(places, kind, &sources, &root.join("a")).await;
            let what = format!("{places:?} {kind:?}");
            assert_left_out(&went, &root.join("d/l/z"), &what);
            assert_eq!(read(root.join("a/x/z")), NEW, "{what}");
            let moved = kind == OpKind::Move;
            assert_eq!(present(root.join("a/z")), moved, "{what}");
            cleanup(root);
        }
    }
}

/// The link on the way is itself picked and moved, and another link arrives
/// under its name. Nothing is put where the item really was, so it is still
/// the one that goes.
#[tokio::test]
async fn a_path_through_a_link_that_another_took_the_place_of_means_the_same_item() {
    for places in TOGETHER {
        let root = new_root(&["a/sub", "b/sub", "one", "two"]);
        put(root.join("one/f"), NEW);
        put(root.join("two/f"), OLD);
        link(root.join("one"), root.join("a/sub/m"));
        link(root.join("two"), root.join("b/sub/m"));
        // Taken, so that the last item is not renamed at once.
        put(root.join("a/f"), OLD);
        let sources = [
            root.join("a/sub/m"),
            root.join("b/sub"),
            root.join("a/sub/m/f"),
        ];
        let went = overwrite_all(places, OpKind::Move, &sources, &root.join("a")).await;
        let what = format!("{places:?}: {:?}", went.errors);
        assert!(went.errors.is_empty(), "{what}");
        assert_eq!(read(root.join("two/f")), OLD, "{what}");
        assert_eq!(read(root.join("a/f")), NEW, "{what}");
        assert!(!present(root.join("one/f")), "{what}");
        cleanup(root);
    }
}

/// Ordinary picks from several folders, also reached through links, all go.
#[tokio::test]
async fn items_from_several_folders_and_through_links_all_arrive() {
    for places in EVERYWHERE {
        for kind in KINDS {
            let root = new_root(&["one/x", "two/x", "dst"]);
            put(root.join("one/x/f"), OLD);
            put(root.join("two/x/g"), NEW);
            put(root.join("one/h"), OLD);
            link(root.join("one"), root.join("to-one"));
            link("../two", root.join("one/to-two"));
            let sources = [
                root.join("to-one/x"),
                root.join("one/to-two/x"),
                root.join("to-one/h"),
            ];
            let went = overwrite_all(places, kind, &sources, &root.join("dst")).await;
            let what = format!("{places:?} {kind:?}: {:?}", went.errors);
            assert!(went.errors.is_empty(), "{what}");
            assert_eq!(read(root.join("dst/x/f")), OLD, "{what}");
            assert_eq!(read(root.join("dst/x/g")), NEW, "{what}");
            assert_eq!(read(root.join("dst/h")), OLD, "{what}");
            cleanup(root);
        }
    }
}

/// Another program puts a file where the folder behind `dst/l` was, while the
/// question about `dst/l` is open. The later item was in that folder.
#[tokio::test]
async fn a_link_that_leads_to_a_file_by_now_still_has_the_paths_made_real() {
    for places in TOGETHER {
        for kind in KINDS {
            let root = new_root(&["dst", "behind", "other", "src"]);
            put(root.join("behind/z"), NEW);
            put(root.join("other/z"), OLD);
            // Taken, so that a Move doesn't rename the later item at once.
            put(root.join("dst/z"), OLD);
            link(root.join("behind"), root.join("dst/l"));
            link(root.join("other"), root.join("src/l"));
            let sources = [root.join("src/l"), root.join("dst/l/z")];
            let behind = root.join("behind");
            let went = paste_with(
                places,
                places.backend(),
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
            let what = format!("{places:?} {kind:?}: {:?}", went.errors);
            // Gone, which is known from the real path; not merely changed.
            let [(at, VfsError::NotFound { .. } | VfsError::NotADirectory { .. })] =
                &went.errors[..]
            else {
                panic!("{what}");
            };
            assert!(at.path.ends_with("behind/z"), "{what}");
            assert_eq!(read(root.join("other/z")), OLD, "{what}");
            assert_eq!(read(root.join("dst/z")), OLD, "{what}");
            cleanup(root);
        }
    }
}

/// The destination is spelled through `a/f/l`, which leads back to `a`, and a
/// file replaces that link while `src/f` is being merged into `a/f`.
#[tokio::test]
async fn the_folders_being_filled_are_made_real_too() {
    for places in TOGETHER {
        for kind in KINDS {
            let root = new_root(&["a/f", "src/f"]);
            link("..", root.join("a/f/l"));
            put(root.join("src/f/l"), NEW);
            put(root.join("src/f/z"), NEW);
            let backend = Steps {
                listed_at: Some(("l", 0)),
                ..places.backend()
            };
            let went = paste_with(
                places,
                backend,
                kind,
                &[root.join("src/f")],
                &root.join("a/f/l"),
                |_| (LinkChoice::Overwrite, false),
                |_| (ConflictChoice::Overwrite, false),
            )
            .await;
            let what = format!("{places:?} {kind:?}: {:?}", went.errors);
            assert!(went.errors.is_empty(), "{what}");
            assert_eq!(read(root.join("a/f/l")), NEW, "{what}");
            assert_eq!(read(root.join("a/f/z")), NEW, "{what}");
            cleanup(root);
        }
    }
}

/// One of the waiting items is under a folder that can't be searched: from the
/// start, or from the time of the question on.
#[tokio::test]
async fn a_folder_that_cannot_be_opened_refuses_only_its_own_item() {
    if running_as_root() {
        return;
    }
    let lock = |at: &Path, mode: u32| {
        std::fs::set_permissions(at, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    for places in TOGETHER {
        for kind in KINDS {
            for from_the_start in [false, true] {
                let root = new_root(&["dst", "home", "x", "locked/sub"]);
                link(root.join("home"), root.join("dst/l"));
                put(root.join("x/l"), NEW);
                put(root.join("x/z"), NEW);
                put(root.join("locked/sub/f"), NEW);
                // Taken, so that a Move doesn't rename these at once.
                put(root.join("dst/f"), OLD);
                put(root.join("dst/z"), OLD);
                let locked = root.join("locked");
                if from_the_start {
                    lock(&locked, 0o000);
                }
                let sources = [
                    root.join("x/l"),
                    root.join("locked/sub/f"),
                    root.join("x/z"),
                ];
                let went = paste_with(
                    places,
                    places.backend(),
                    kind,
                    &sources,
                    &root.join("dst"),
                    |_| (LinkChoice::Overwrite, false),
                    |_| {
                        lock(&locked, 0o000);
                        (ConflictChoice::Overwrite, false)
                    },
                )
                .await;
                lock(&locked, 0o755);
                let what = format!("{places:?} {kind:?} {from_the_start}: {:?}", went.errors);
                let [(at, VfsError::PermissionDenied { .. })] = &went.errors[..] else {
                    panic!("{what}");
                };
                assert_eq!(at.path, sources[1], "{what}");
                assert_eq!(read(root.join("dst/l")), NEW, "{what}");
                assert_eq!(read(root.join("dst/z")), NEW, "{what}");
                assert_eq!(read(root.join("dst/f")), OLD, "{what}");
                assert_eq!(read(root.join("locked/sub/f")), NEW, "{what}");
                cleanup(root);
            }
        }
    }
}

/// Every call of an Overwrite on a server goes wrong once. What was moved
/// aside and is still there under that name is always named.
#[tokio::test]
async fn an_old_file_left_aside_on_a_server_is_always_named() {
    for places in [Places::OneServer, Places::ToServer] {
        for wrong in [Wrong::Fails, Wrong::AnswerLost, Wrong::Dead] {
            for at in 1.. {
                let root = new_root(&["src", "dst"]);
                put(root.join("src/f"), NEW);
                put(root.join("dst/f"), OLD);
                let backend = Steps {
                    trip: Trip::at(at, wrong, Arc::default()),
                    ..places.backend()
                };
                let trip = backend.trip.clone();
                let went = paste_with(
                    places,
                    backend,
                    OpKind::Copy,
                    &[root.join("src/f")],
                    &root.join("dst"),
                    |_| (LinkChoice::Cancel, false),
                    |_| (ConflictChoice::Overwrite, false),
                )
                .await;
                let what = format!("{places:?} {wrong:?} at {at}: {:?}", went.errors);
                let said: String = went.errors.iter().map(|(_, e)| e.to_string()).collect();
                for name in temporaries(&root.join("dst")) {
                    if name.starts_with(REPLACED_PREFIX) {
                        assert!(said.contains(&name), "{what}: {name}");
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
