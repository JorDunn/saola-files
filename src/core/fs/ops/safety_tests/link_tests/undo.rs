//! The undo of a Move that asked about a link (issues #150 and #160): a Merge
//! comes back item by item, a folder that took a link's place stays and is
//! named, and no undo acts on what an Overwrite put there.

use super::*;
use crate::core::fs::move_record::UndoMoveStep;
use crate::core::fs::undo::{Applied, UndoEntry, UndoStack, Undone, apply_step, identify};

/// Where the undo can run: it uses the real local backend.
const LOCAL: [Places; 2] = [Places::OneDisk, Places::TwoDisks];

/// Pushes `entry` as the app does.
async fn push(stack: &mut UndoStack, entry: UndoEntry) {
    let id = stack.push(entry.clone());
    stack.record(id, identify(entry).await);
}

async fn undo_newest(stack: &mut UndoStack) -> Applied {
    let applied = apply_step(stack.pop_step().expect("a step")).await;
    stack.recognise(&applied.made_again);
    stack.distrust(&applied.unsettled);
    applied
}

async fn undo(record: MoveRecord) -> Applied {
    let mut stack = UndoStack::new();
    push(&mut stack, UndoEntry::Move(record)).await;
    undo_newest(&mut stack).await
}

#[tokio::test]
async fn undoing_a_merge_through_a_link_takes_back_only_what_was_moved() {
    for at in ["x", "pack/in/x"] {
        for choice in [ConflictChoice::Skip, ConflictChoice::RenameCopy] {
            let root = folder_meets_link(at, "home");
            put(root.join("home/f"), OLD);
            folder(root.join("home/sub"));
            put(root.join("home/sub/other"), OLD);
            let before = all_items(&root);
            let first = root.join("src").join(at.split('/').next().unwrap());
            let went = paste_with(
                Places::OneDisk,
                Places::OneDisk.backend(),
                OpKind::Move,
                &[first],
                &root.join("dst"),
                |_| (LinkChoice::Merge, false),
                |_| (choice, false),
            )
            .await;
            assert_eq!(went.errors, []);
            assert_eq!(read(root.join("home/sub/g")), NEW);
            let undone = undo(went.record.expect("it moved something")).await;
            assert_eq!(undone.result, Ok(Undone::Reverted), "{at} {choice:?}");
            assert_eq!(all_items(&root), before, "{at} {choice:?}");
            cleanup(root);
        }
    }
}

#[tokio::test]
async fn a_folder_in_the_place_of_a_link_stays_and_the_undo_says_so() {
    for places in LOCAL {
        for at in ["x", "pack/in/x"] {
            let what = format!("{places:?} {at}");
            let root = folder_meets_link(at, "home");
            let first = root.join("src").join(at.split('/').next().unwrap());
            put(root.join("src/beside"), NEW);
            let sources = [first, root.join("src/beside")];
            let went = paste_onto_link(
                places,
                OpKind::Move,
                &sources,
                &root.join("dst"),
                LinkChoice::Overwrite,
            )
            .await;
            assert_eq!(went.errors, [], "{what}");
            let after = all_items(&root);
            let record = went.record.expect("it moved something");
            // What came with it by a rename does come back.
            assert_eq!(record.can_be_undone(), places == Places::OneDisk);
            let undone = undo(record).await;
            let told = undone.result.expect_err("something stays");
            assert!(told.contains("“x” replaced another item"), "{told}");
            assert!(is_whole(&root.join("dst").join(at)), "{what}");
            assert!(!present(root.join("src").join(at)), "{what}");
            let link = Location::local(root.join("dst").join(at));
            assert!(undone.unsettled.contains(&link), "{what}");
            if places == Places::OneDisk {
                assert_eq!(read(root.join("src/beside")), NEW);
            } else {
                assert_eq!(all_items(&root), after, "{what}");
            }
            cleanup(root);
        }
    }
}

/// Both older steps were about the link that an Overwrite then replaced.
#[tokio::test]
async fn an_older_undo_leaves_what_took_the_place_of_a_link_alone() {
    for places in LOCAL {
        for kind in KINDS {
            // Where the backend can't tell items apart, only the doubt that
            // the app raises holds an older step back.
            for identified in [true, false] {
                let what = format!("{places:?} {kind:?} {identified}");
                let root = folder_meets_link("x", "home");
                let at = |path: &str| Location::local(root.join(path));
                let mut stack = UndoStack::new();

                // `dst/x` was called `dst/old`.
                std::fs::rename(root.join("dst/x"), root.join("dst/old")).unwrap();
                std::fs::rename(root.join("dst/old"), root.join("dst/x")).unwrap();
                let renamed = UndoEntry::Rename {
                    from: at("dst/old"),
                    to: at("dst/x"),
                };
                // `f` went into the folder behind it.
                folder(root.join("from"));
                put(root.join("from/f"), b"moved earlier");
                let pair = (at("from/f"), at("dst/x/f"));
                std::fs::rename(&pair.0.path, &pair.1.path).unwrap();
                let moved = UndoEntry::Move(MoveRecord::of_renames([pair]));
                for entry in [renamed, moved] {
                    if identified {
                        push(&mut stack, entry).await;
                    } else {
                        stack.push(entry);
                    }
                }

                let sources = [root.join("src/x")];
                let into = root.join("dst");
                let went =
                    paste_onto_link(places, kind, &sources, &into, LinkChoice::Overwrite).await;
                assert_eq!(went.errors, [], "{what}");
                if !identified {
                    stack.distrust(&[at("dst/x")]);
                }
                let after = all_items(&root);
                for _ in 0..2 {
                    let undone = undo_newest(&mut stack).await;
                    assert!(undone.result.is_err(), "{what}");
                    assert_eq!(all_items(&root), after, "{what}");
                }
                cleanup(root);
            }
        }
    }
}

/// The steps before the Overwrite were spelled through the link.
#[tokio::test]
async fn steps_through_a_link_that_is_replaced_later_are_undone_where_they_were() {
    for places in LOCAL {
        let root = folder_meets_link("x", "home");
        put(root.join("home/early"), b"early");
        folder(root.join("home/late"));
        folder(root.join("dst/late"));
        put(root.join("home/late/a"), b"a");
        put(root.join("home/late/skipped"), b"mine");
        put(root.join("dst/late/skipped"), b"theirs");
        let sources = ["dst/x/early", "dst/x/late", "src/x"].map(|path| root.join(path));
        let went = paste_with(
            places,
            places.backend(),
            OpKind::Move,
            &sources,
            &root.join("dst"),
            |_| (LinkChoice::Overwrite, false),
            |_| (ConflictChoice::Skip, false),
        )
        .await;
        assert_eq!(went.errors, [], "{places:?}");
        let undone = undo(went.record.expect("it moved something")).await;
        assert!(undone.result.is_err());
        assert!(is_whole(&root.join("dst/x")), "{places:?}");
        assert!(!present(root.join("dst/x/early")));
        if places == Places::OneDisk {
            assert_eq!(read(root.join("home/early")), b"early");
            assert_eq!(read(root.join("home/late/a")), b"a");
        }
        assert_eq!(read(root.join("home/late/skipped")), b"mine");
        cleanup(root);
    }
}

/// Two picked items of one name: the second takes the place of the first.
#[tokio::test]
async fn an_item_that_the_same_move_replaced_is_not_mixed_up_with_the_other() {
    for thing in ["file", "link"] {
        let root = folder_meets_link("x", "home");
        folder(root.join("other"));
        folder(root.join("empty"));
        if thing == "file" {
            put(root.join("src/x.txt"), b"second");
            put(root.join("other/x.txt"), b"first");
        } else {
            link(root.join("home"), root.join("other/x"));
        }
        let name = if thing == "file" { "x.txt" } else { "x" };
        let sources = ["other", "src"].map(|from| root.join(from).join(name));
        let went = paste_with(
            Places::OneDisk,
            Places::OneDisk.backend(),
            OpKind::Move,
            &sources,
            &root.join("empty"),
            |_| (LinkChoice::Overwrite, false),
            |_| (ConflictChoice::Overwrite, false),
        )
        .await;
        assert_eq!(went.errors, []);
        let after = all_items(&root);
        let undone = undo(went.record.expect("it moved something")).await;
        assert!(undone.result.is_err(), "{thing}");
        assert_eq!(all_items(&root), after, "{thing}");
        cleanup(root);
    }
}

/// Two picked folders of one name. Undoing a part could take the wrong one
/// back; undoing all of it can't.
#[tokio::test]
async fn folders_of_one_name_come_back_together_or_not_at_all() {
    for choice in [ConflictChoice::Overwrite, ConflictChoice::RenameCopy] {
        let root = tempdir();
        for at in ["a/p", "b/p", "dst"] {
            folder(root.join(at));
        }
        put(root.join("a/p/both"), b"first");
        put(root.join("b/p/both"), b"second");
        put(root.join("b/p/mine"), b"mine");
        let before = all_items(&root);
        let went = paste_with(
            Places::OneDisk,
            Places::OneDisk.backend(),
            OpKind::Move,
            &[root.join("a/p"), root.join("b/p")],
            &root.join("dst"),
            |_| panic!("no link"),
            |_| (choice, false),
        )
        .await;
        assert_eq!(went.errors, []);
        let after = all_items(&root);
        let record = went.record.unwrap();
        let can_be_undone = record.can_be_undone();
        let undone = undo(record).await;
        if choice == ConflictChoice::Overwrite {
            assert!(!can_be_undone, "so no toast offers it");
            let told = undone.result.unwrap_err();
            assert!(told.ends_with("so nothing was put back"), "{told}");
            assert_eq!(all_items(&root), after);
        } else {
            assert_eq!(undone.result, Ok(Undone::Reverted));
            assert_eq!(all_items(&root), before);
        }
        cleanup(root);
    }
}

/// A Move writes down real paths, and another step may know the same folder
/// by a path through a link. A doubt has to reach either from the other.
#[tokio::test]
async fn a_doubt_reaches_a_step_that_spells_the_folder_in_another_way() {
    for refused_first in ["the Move", "the other step"] {
        let root = folder_meets_link("x", "home");
        let at = |path: &str| Location::local(root.join(path));
        put(root.join("home/f"), OLD);
        put(root.join("new"), NEW);
        folder(root.join("out"));
        let (source, into) = match refused_first {
            "the Move" => ("dst/x/f", "out"),
            _ => ("new", "dst/x"),
        };
        let went = paste_with(
            Places::OneDisk,
            Places::OneDisk.backend(),
            OpKind::Move,
            &[root.join(source)],
            &root.join(into),
            |_| panic!("no question"),
            no_name_question,
        )
        .await;
        let mut record = went.record.expect("it was moved");
        // Nothing is known about the items, as on a server.
        record.forget_identities();
        let moved = UndoEntry::Move(record);
        let mut stack = UndoStack::new();
        if refused_first == "the Move" {
            let (from, to) = (at("dst/x/e"), at("dst/x/f"));
            stack.push(UndoEntry::Rename { from, to });
            stack.push(moved);
            put(root.join("home/f"), b"somebody else's");
        } else {
            stack.push(moved);
            stack.distrust(&[at("dst/x/new")]);
        }
        let after = all_items(&root);
        while !stack.is_empty() {
            let undone = undo_newest(&mut stack).await;
            assert!(undone.result.is_err(), "{refused_first}");
            assert_eq!(all_items(&root), after, "{refused_first}");
        }
        cleanup(root);
    }
}

/// Two links are replaced, the second being the one that the first picked
/// folder was reached through. What was only noted by then, folders to be
/// removed and folders to be kept, has to follow to the real paths.
#[tokio::test]
async fn what_waits_for_its_removal_follows_to_the_real_paths() {
    // The link is listed first, last and at every place between.
    for place in 0..=12 {
        let root = folder_meets_link("x", "home");
        folder(root.join("home/pack/link"));
        for number in 0..12 {
            let name = format!("pack/early{number}");
            folder(root.join("home").join(&name));
            folder(root.join("dst").join(&name));
            put(root.join("home").join(&name).join("moved"), b"mine");
            if number % 2 == 0 {
                put(root.join("home").join(&name).join("skipped"), b"mine");
                put(root.join("dst").join(&name).join("skipped"), b"theirs");
            }
        }
        folder(root.join("elsewhere"));
        link(root.join("elsewhere"), root.join("dst/pack/link"));
        let mut backend = Places::OneDisk.backend();
        backend.listed_at = Some(("link", place));
        let went = paste_with(
            Places::OneDisk,
            backend,
            OpKind::Move,
            &[root.join("dst/x/pack"), root.join("src/x")],
            &root.join("dst"),
            |_| (LinkChoice::Overwrite, false),
            |_| (ConflictChoice::Skip, false),
        )
        .await;
        assert_eq!(went.links.len(), 2, "{place}");
        assert_eq!(went.errors, [], "{place}: a skipped file is no error");
        assert!(undo(went.record.unwrap()).await.result.is_err(), "{place}");
        for number in 0..12 {
            let moved = format!("home/pack/early{number}/moved");
            assert_eq!(read(root.join(&moved)), b"mine", "{place}: {moved}");
        }
        assert!(
            !present(root.join("dst/x/pack")),
            "{place}: not in the new folder"
        );
        cleanup(root);
    }
}

/// Moves whose steps build on each other are left as they are.
#[tokio::test]
async fn a_tangled_move_with_something_that_stays_is_not_undone_in_part() {
    for case in ["an item and its folder", "a folder that got an item"] {
        let root = folder_meets_link("x", "home");
        folder(root.join("out"));
        let sources = if case == "an item and its folder" {
            folder(root.join("z"));
            put(root.join("z/z"), NEW);
            put(root.join("out/z"), OLD);
            ["z/z", "z"]
        } else {
            folder(root.join("p"));
            put(root.join("p/item"), NEW);
            link(root.join("home"), root.join("out/p"));
            link(root.join("src"), root.join("out/home"));
            ["p", "home"]
        };
        let went = paste_with(
            Places::OneDisk,
            Places::OneDisk.backend(),
            OpKind::Move,
            &sources.map(|path| root.join(path)),
            &root.join("out"),
            |asked| match asked.dest.path.ends_with("p") {
                true => (LinkChoice::Merge, false),
                false => (LinkChoice::Overwrite, false),
            },
            |asked| match asked.source.path.ends_with("z/z") {
                true => (ConflictChoice::Overwrite, false),
                false => (ConflictChoice::RenameCopy, false),
            },
        )
        .await;
        assert_eq!(went.errors, [], "{case}");
        let after = all_items(&root);
        let record = went.record.unwrap();
        assert!(record.plan().tangled, "{case}: {record:?}");
        assert!(undo(record).await.result.is_err(), "{case}");
        assert_eq!(all_items(&root), after, "{case}");
        cleanup(root);
    }
}

/// Another program changes where the paths of a Move lead while a question is
/// open. Then it isn't certain where the later items went or came from.
#[tokio::test]
async fn a_folder_that_changed_during_a_question_is_not_taken_for_the_one_before() {
    let changes = [
        "destination link",
        "source link",
        "destination folder",
        "there and back",
    ];
    for change in changes {
        let root = std::fs::canonicalize(tempdir()).unwrap();
        for at in ["x", "y", "src", "src2"] {
            folder(root.join(at));
        }
        for at in ["src", "src2"] {
            put(root.join(at).join("taken"), NEW);
            put(root.join(at).join("zfile"), at.as_bytes());
        }
        link(root.join("x"), root.join("way"));
        link(root.join("src"), root.join("from"));
        for name in ["taken", "zfile"] {
            put(root.join("x").join(name), b"theirs");
        }
        let into = if change == "destination folder" {
            "x"
        } else {
            "way"
        };
        let went = paste_with(
            Places::OneDisk,
            Places::OneDisk.backend(),
            OpKind::Move,
            &["from/taken", "from/zfile"].map(|path| root.join(path)),
            &root.join(into),
            |_| panic!("no folder meets a link"),
            |asked| {
                let repoint = |way: &str, to: &str| {
                    std::fs::remove_file(root.join(way)).unwrap();
                    link(root.join(to), root.join(way));
                };
                if !asked.source.path.ends_with("taken") {
                    if change == "there and back" {
                        repoint("way", "x");
                    }
                    return (ConflictChoice::RenameCopy, false);
                }
                match change {
                    "destination link" => repoint("way", "y"),
                    // Its next item meets a file there, and asks once more.
                    "there and back" => {
                        put(root.join("y/zfile"), b"theirs");
                        repoint("way", "y");
                    }
                    "source link" => repoint("from", "src2"),
                    _ => {
                        std::fs::rename(root.join("x"), root.join("aside")).unwrap();
                        folder(root.join("x"));
                    }
                }
                (ConflictChoice::Skip, false)
            },
        )
        .await;
        assert_eq!(went.errors, [], "{change}");
        if change != "source link" {
            put(root.join("x/zfile"), b"theirs");
        }
        let after = all_items(&root);
        let record = went.record.expect("it moved something");
        assert!(!record.can_be_undone(), "{change}");
        let told = undo(record).await.result.expect_err("it says so");
        assert!(told.contains("nothing was put back"), "{change}: {told}");
        assert_eq!(all_items(&root), after, "{change}");
        cleanup(root);
    }
}

/// Steps that build on each other stop at the first one that can't be undone.
#[tokio::test]
async fn an_undo_that_fails_puts_nothing_into_another_folder() {
    for taken in ["two/p", "two/p/second", "nested", "nothing"] {
        let root = std::fs::canonicalize(tempdir()).unwrap();
        for at in ["one/p", "two/p", "out", "foreign"] {
            folder(root.join(at));
        }
        put(root.join("one/p/first"), NEW);
        put(root.join("two/p/second"), NEW);
        let sources = if taken == "nested" {
            ["one/p/first", "one/p"]
        } else {
            ["one/p", "two/p"]
        };
        let went = paste_with(
            Places::OneDisk,
            Places::OneDisk.backend(),
            OpKind::Move,
            &sources.map(|path| root.join(path)),
            &root.join("out"),
            |_| panic!("no link"),
            no_name_question,
        )
        .await;
        assert_eq!(went.errors, [], "{taken}");
        match taken {
            "two/p" => put(root.join("two/p"), b"theirs"),
            // `two/p` is made again, and then there is nothing to put there.
            "nothing" => {
                std::fs::rename(root.join("out/p/second"), root.join("aside")).unwrap();
            }
            "two/p/second" => {
                folder(root.join("two/p"));
                put(root.join("two/p/second"), b"theirs");
            }
            _ => link(root.join("foreign"), root.join("one/p")),
        }
        let before = all_items(&root);
        let undone = undo(went.record.expect("it moved something")).await;
        assert!(undone.result.is_err(), "{taken}");
        assert_eq!(all_items(&root), before, "{taken}");
        cleanup(root);
    }
}

/// A folder that comes back is a new one on the disk, but the same one to the
/// steps before.
#[tokio::test]
async fn older_steps_know_a_folder_that_an_undo_made_again() {
    for older in ["rename", "move", "paste", "new"] {
        let root = std::fs::canonicalize(tempdir()).unwrap();
        for at in ["work", "elsewhere", "out/q"] {
            folder(root.join(at));
        }
        let at = |path: &str| Location::local(root.join(path));
        put(root.join("out/q/theirs"), OLD);
        let mut stack = UndoStack::new();
        let start = all_items(&root);
        let (first, from) = match older {
            "rename" => {
                let (from, to) = (at("work/p"), at("work/q"));
                (UndoEntry::Rename { from, to }, Some("work/p"))
            }
            "move" => {
                let pair = (at("elsewhere/q"), at("work/q"));
                let record = MoveRecord::of_renames([pair]);
                (UndoEntry::Move(record), Some("elsewhere/q"))
            }
            _ => {
                let created = at("work/q");
                (UndoEntry::New { created }, None)
            }
        };
        let (first, from) = if older == "paste" {
            folder(root.join("elsewhere/q"));
            let went = paste_with(
                Places::OneDisk,
                Places::OneDisk.backend(),
                OpKind::Move,
                &[root.join("elsewhere/q")],
                &root.join("work"),
                |_| panic!("no link"),
                no_name_question,
            )
            .await;
            (UndoEntry::Move(went.record.unwrap()), Some("elsewhere/q"))
        } else {
            folder(root.join("work/q"));
            (first, from)
        };
        // An empty folder is all that New Folder's undo takes away.
        if from.is_some() {
            put(root.join("work/q/file"), NEW);
        }
        push(&mut stack, first).await;
        let went = paste_with(
            Places::OneDisk,
            Places::OneDisk.backend(),
            OpKind::Move,
            &[root.join("work/q")],
            &root.join("out"),
            |_| panic!("no link"),
            no_name_question,
        )
        .await;
        push(&mut stack, UndoEntry::Move(went.record.unwrap())).await;
        for _ in 0..2 {
            let undone = undo_newest(&mut stack).await;
            assert_eq!(undone.result, Ok(Undone::Reverted), "{older}");
        }
        if let Some(from) = from {
            assert_eq!(read(root.join(from).join("file")), NEW, "{older}");
            std::fs::remove_dir_all(root.join(from)).unwrap();
        }
        assert_eq!(all_items(&root), start, "{older}");
        cleanup(root);
    }
}

/// Nothing goes through a link that took the place of a source folder.
#[tokio::test]
async fn nothing_goes_back_through_a_link_in_the_place_of_its_folder() {
    let root = std::fs::canonicalize(tempdir()).unwrap();
    for at in ["src/in", "out", "foreign/in"] {
        folder(root.join(at));
    }
    put(root.join("src/in/f"), NEW);
    let went = paste_with(
        Places::OneDisk,
        Places::OneDisk.backend(),
        OpKind::Move,
        &[root.join("src/in/f")],
        &root.join("out"),
        |_| panic!("no link"),
        no_name_question,
    )
    .await;
    std::fs::rename(root.join("src"), root.join("aside")).unwrap();
    link(root.join("foreign"), root.join("src"));
    let before = all_items(&root);
    assert!(undo(went.record.unwrap()).await.result.is_err());
    assert_eq!(all_items(&root), before);
    cleanup(root);
}

/// An item that was moved already is changed for another one, while the Move
/// still asks about the next. The undo leaves that one alone.
#[tokio::test]
async fn an_item_changed_while_the_move_still_ran_is_not_taken_for_ours() {
    let root = std::fs::canonicalize(tempdir()).unwrap();
    for at in ["src/first", "out"] {
        folder(root.join(at));
    }
    put(root.join("src/taken"), NEW);
    put(root.join("out/taken"), OLD);
    let went = paste_with(
        Places::OneDisk,
        Places::OneDisk.backend(),
        OpKind::Move,
        &["src/first", "src/taken"].map(|path| root.join(path)),
        &root.join("out"),
        |_| panic!("no link"),
        |_| {
            std::fs::rename(root.join("out/first"), root.join("aside")).unwrap();
            folder(root.join("out/first"));
            put(root.join("out/first/theirs"), OLD);
            (ConflictChoice::Skip, false)
        },
    )
    .await;
    let before = all_items(&root);
    let mut stack = UndoStack::new();
    push(&mut stack, UndoEntry::Move(went.record.unwrap())).await;
    let undone = undo_newest(&mut stack).await;
    assert!(undone.result.unwrap_err().contains("“first”"));
    assert!(!undone.partly);
    assert_eq!(all_items(&root), before);
    cleanup(root);
}

/// The same for an item inside a folder that is merged into another one. A
/// file in its place could be the same one, saved again by an editor, if the
/// Move had not looked at once which one it is.
#[tokio::test]
async fn an_inner_item_changed_while_the_move_still_ran_is_not_taken_for_ours() {
    for theirs in ["folder", "file"] {
        let root = std::fs::canonicalize(tempdir()).unwrap();
        for at in ["src/pack", "out/pack"] {
            folder(root.join(at));
        }
        for name in ["src/pack/mine", "src/pack/both", "src/last"] {
            put(root.join(name), NEW);
        }
        for name in ["out/pack/both", "out/last"] {
            put(root.join(name), OLD);
        }
        let mine = root.join("out/pack/mine");
        let went = paste_with(
            Places::OneDisk,
            Places::OneDisk.backend(),
            OpKind::Move,
            &["src/pack", "src/last"].map(|path| root.join(path)),
            &root.join("out"),
            |_| panic!("no link"),
            |asked| {
                // All of `pack` is done by then, in whatever order it is listed.
                if asked.source.path.ends_with("last") {
                    std::fs::rename(&mine, root.join("aside")).unwrap();
                    if theirs == "folder" {
                        folder(&mine);
                        put(mine.join("theirs"), OLD);
                    } else {
                        put(&mine, OLD);
                    }
                }
                (ConflictChoice::Skip, false)
            },
        )
        .await;
        assert_eq!(went.errors, [], "{theirs}");
        assert!(present(root.join("aside")), "{theirs}");
        let before = all_items(&root);
        let mut stack = UndoStack::new();
        push(&mut stack, UndoEntry::Move(went.record.unwrap())).await;
        assert!(undo_newest(&mut stack).await.result.is_err(), "{theirs}");
        assert_eq!(all_items(&root), before, "{theirs}");
        cleanup(root);
    }
}

/// An empty folder can come back from another disk, a file can't. The notice
/// must not say that nothing was undone.
#[tokio::test]
async fn an_undo_that_only_made_a_folder_again_went_in_part() {
    let places = Places::TwoDisks;
    let root = std::fs::canonicalize(tempdir()).unwrap();
    for at in ["src/empty", "src/full", "out"] {
        folder(root.join(at));
    }
    put(root.join("src/full/file"), NEW);
    let went = paste_with(
        places,
        places.backend(),
        OpKind::Move,
        &["src/empty", "src/full"].map(|path| root.join(path)),
        &root.join("out"),
        |_| panic!("no link"),
        no_name_question,
    )
    .await;
    assert_eq!(went.errors, []);
    let undone = undo(went.record.unwrap()).await;
    assert!(undone.result.is_err() && undone.partly);
    assert!(present(root.join("src/empty")));
    cleanup(root);
}

/// Looked up for the last time at the end, also where nothing was asked.
#[tokio::test]
async fn a_link_pointed_elsewhere_by_the_end_of_a_move_leaves_nothing_to_undo() {
    let root = std::fs::canonicalize(tempdir()).unwrap();
    for at in ["x", "y", "src"] {
        folder(root.join(at));
    }
    link(root.join("x"), root.join("way"));
    let at = |path: &str| Location::local(root.join(path));
    let resolve: Resolve = Arc::new(|_| Some(Box::new(Places::OneDisk.backend())));
    let names = links::RealNames::of(&[at("src/f")], &at("way"), &resolve).await;
    for changed in [false, true] {
        if changed {
            std::fs::remove_file(root.join("way")).unwrap();
            link(root.join("y"), root.join("way"));
        }
        let mut record = MoveRecord::of_renames([(at("src/f"), at("way/f"))]);
        names.settle(&mut record, &resolve, false).await;
        assert_eq!(record.can_be_undone(), !changed);
    }
    cleanup(root);
}

/// One of three items can't go back: the notice doesn't say that none did.
#[tokio::test]
async fn an_undo_that_went_only_in_part_says_so() {
    for taken in [1, 2] {
        let root = std::fs::canonicalize(tempdir()).unwrap();
        for at in ["src", "out"] {
            folder(root.join(at));
        }
        let names = ["src/one", "src/two", "src/three"];
        for name in names {
            put(root.join(name), NEW);
        }
        let went = paste_with(
            Places::OneDisk,
            Places::OneDisk.backend(),
            OpKind::Move,
            &names.map(|path| root.join(path)),
            &root.join("out"),
            |_| panic!("no link"),
            no_name_question,
        )
        .await;
        for name in names.iter().take(taken) {
            put(root.join(name), OLD);
        }
        let undone = undo(went.record.unwrap()).await;
        assert!(undone.partly);
        assert_eq!(read(root.join("src/three")), NEW);
        let told = undone.result.unwrap_err();
        let says = told.contains("2 items in all were not put back");
        assert_eq!(says, taken == 2, "{told}");
        cleanup(root);
    }
}

// ── random operations ────────────────────────────────────────────────────

/// Random operations as in `random_operations_touch_only_what_was_picked`,
/// some of which go wrong or are cancelled at a random call, and then the
/// undo. Everything is as before, except what the undo names and what an
/// Overwrite was answered for, and no contents are ever lost.
#[tokio::test]
async fn undoing_random_operations_brings_back_all_that_it_does_not_name() {
    let (mut exact, mut named, mut tangled) = (0, 0, 0);
    let (mut links, mut troubled) = (0, 0);
    for seed in 0..1000 {
        let mut dice = Dice(0x150_0000 + seed);
        let root = random_tree(&mut dice);
        let into = random_path(&mut dice, &root);
        let mut sources = Vec::new();
        for _ in 0..12 {
            let source = random_path(&mut dice, &root).join(dice.pick(&NAMES));
            if present(&source) && sources.len() < 3 && !sources.contains(&source) {
                sources.push(source);
            }
        }
        let kind = if dice.roll(8) == 0 {
            OpKind::Copy
        } else {
            OpKind::Move
        };
        let places = *dice.pick(&LOCAL);
        let mut backend = places.backend();
        let wrong = *dice.pick(&[Wrong::Fails, Wrong::Dead, Wrong::Cancel, Wrong::AnswerLost]);
        if dice.roll(5) == 0 {
            backend.trip = Trip::at(1 + dice.roll(120), wrong, Arc::default());
        }
        let trip = backend.trip.clone();
        let before = all_items(&root);

        // What an Overwrite was answered for, as it was then.
        let given_up = std::cell::RefCell::new(Vec::new());
        let give_up = |at: &Location| {
            let real = real_entry(&at.path).expect("it exists");
            let held = all_items(real.parent().unwrap()).remove(&real);
            given_up.borrow_mut().push((real, held));
        };
        // Folders where Keep both put a second one beside an item.
        let doubled = std::cell::RefCell::new(Vec::new());
        let dice = std::cell::RefCell::new(dice);
        let went = paste_with(
            places,
            backend,
            kind,
            &sources,
            &into,
            |asked| match dice.borrow_mut().roll(8) {
                0 => (LinkChoice::Cancel, false),
                1..=4 if asked.merge == MergeOffer::Possible => (LinkChoice::Merge, false),
                _ => {
                    give_up(&asked.dest);
                    (LinkChoice::Overwrite, false)
                }
            },
            |asked| match dice.borrow_mut().roll(8) {
                0..=2 => (ConflictChoice::Skip, false),
                3 | 4 => {
                    let real = |at: &Location| std::fs::canonicalize(&at.path).ok();
                    if real(&asked.source) == real(&asked.dest) {
                        let beside = real_entry(&asked.dest.path).unwrap();
                        doubled
                            .borrow_mut()
                            .extend(beside.parent().map(Path::to_path_buf));
                    }
                    (ConflictChoice::RenameCopy, false)
                }
                _ => {
                    give_up(&asked.dest);
                    (ConflictChoice::Overwrite, false)
                }
            },
        )
        .await;
        links += went.links.len();
        let done = all_items(&root);
        let tripped = trip.at > 0 && trip.tripped();
        let lost_answer = tripped && wrong == Wrong::AnswerLost;
        let clean = went.errors.is_empty() && !went.cancelled;
        troubled += usize::from(!clean);

        let plan = went.record.as_ref().map(MoveRecord::plan);
        let undone = match went.record.clone() {
            Some(record) => Some(undo(record).await),
            None => None,
        };
        let after = all_items(&root);
        let given_up = given_up.into_inner();
        let doubled = doubled.into_inner();
        let what = || {
            format!(
                "seed {seed}, {places:?} {kind:?} {sources:?} into {into:?}\n\
                 {wrong:?} {tripped} errors {:?}\nrecord {:?}\nundone {undone:?}\n\
                 given up {given_up:?}\nbefore {before:?}\ndone {done:?}\nafter {after:?}",
                went.errors, went.record
            )
            .replace(&format!("{}/", root.display()), "")
        };

        // Nothing is lost, whatever went wrong.
        let holds = |items: &std::collections::BTreeMap<PathBuf, Item>, item: &Item| {
            items.values().any(|other| other == item)
        };
        for item in before.values() {
            if let Item::File(_) = item {
                let agreed = given_up.iter().any(|(_, held)| held.as_ref() == Some(item));
                assert!(
                    holds(&after, item) || agreed,
                    "{item:?} is lost\n{}",
                    what()
                );
            }
        }
        if plan
            .as_ref()
            .is_some_and(|plan| plan.tangled || plan.unsure)
        {
            assert_eq!(after, done, "{}", what());
            assert!(undone.is_some_and(|undone| undone.result.is_err()));
            tangled += 1;
            cleanup(root);
            continue;
        }
        // The error says where to look for these, and no undo touches them.
        let stranded: Vec<&PathBuf> = went
            .errors
            .iter()
            .filter(|(_, err)| err.to_string().contains("it isn't certain"))
            .map(|(source, _)| &source.path)
            .collect();
        let is_stranded = |at: &Path| stranded.iter().any(|gone| at.starts_with(gone));
        let Some(plan) = plan else {
            // Nothing to undo: nothing was taken from where it was.
            for (at, item) in &before {
                let replaced = given_up.iter().any(|(gone, _)| gone == at);
                assert!(
                    lost_answer || replaced || is_stranded(at) || after.get(at) == Some(item),
                    "{at:?} changed\n{}",
                    what()
                );
            }
            cleanup(root);
            continue;
        };

        // What the undo names: where it was and where it is.
        let is_back = |from: &Location| {
            plan.steps.iter().any(
                |step| matches!(step, UndoMoveStep::PutBack { from: back, .. } if back == from),
            )
        };
        let stays: Vec<PathBuf> = went
            .record
            .iter()
            .flat_map(MoveRecord::moved)
            .filter(|(from, _)| !is_back(from))
            .flat_map(|(from, to)| [&from.path, &to.path])
            .map(|at| real_entry(at).unwrap_or_else(|| at.clone()))
            .collect();
        let result = undone.as_ref().map(|undone| undone.result.clone());
        if stays.is_empty() {
            if !lost_answer {
                assert_eq!(result, Some(Ok(Undone::Reverted)), "{}", what());
            }
            exact += 1;
        } else {
            assert!(matches!(result, Some(Err(_))), "{}", what());
            named += 1;
        }
        let is_named = |at: &Path| {
            is_stranded(at)
                || stays.iter().any(|named| at.starts_with(named))
                || given_up.iter().any(|(gone, _)| at == gone)
        };
        // A folder stays away if only items that stay were in it. That names
        // the outermost, not each empty one in it.
        let holds_named = |at: &Path| stays.iter().any(|named| named.starts_with(at));
        if !lost_answer {
            for (at, item) in &before {
                let was_in_one = plan
                    .copied
                    .iter()
                    .any(|(from, _)| at.starts_with(&from.path));
                let is_emptied = *item == Item::Folder
                    && !after.contains_key(at)
                    && (holds_named(at) || was_in_one);
                assert!(
                    is_named(at) || is_emptied || after.get(at) == Some(item),
                    "{at:?} changed\n{}",
                    what()
                );
            }
        }
        for (at, item) in after.iter().filter(|(at, _)| !before.contains_key(*at)) {
            // A copy whose original stayed: something went wrong, or the item
            // was put beside itself.
            let is_beside = doubled.iter().any(|folder| at.parent() == Some(folder));
            // A folder that stays is named, not each empty one in it.
            let stays_whole =
                *item == Item::Folder && plan.copied.iter().any(|(_, to)| at.starts_with(&to.path));
            let left_behind = (!clean || is_beside) && done.get(at) == Some(item);
            assert!(
                is_named(at) || holds_named(at) || stays_whole || left_behind || lost_answer,
                "{at:?} is new\n{}",
                what()
            );
        }
        cleanup(root);
    }
    let seen = format!(
        "{exact} exact, {named} named, {tangled} tangled, {links} links, {troubled} in trouble"
    );
    assert!(
        exact > 80 && named > 200 && tangled > 50 && links > 100 && troubled > 200,
        "{seen}"
    );
}

// ── several moves and all their undos ────────────────────────────────────

/// Where each item is, by what tells it from others.
type ById = std::collections::HashMap<(u64, u64), (PathBuf, Item)>;

fn by_inode(root: &Path) -> ById {
    use std::os::unix::fs::MetadataExt;
    all_items(root)
        .into_iter()
        .map(|(path, item)| {
            let meta = std::fs::symlink_metadata(&path).unwrap();
            ((meta.dev(), meta.ino()), (path, item))
        })
        .collect()
}

/// Another program takes a random item away from its name, and most often
/// puts something else there. It never deletes anything.
fn meddle(dice: &mut Dice, root: &Path, count: &mut usize) {
    let items: Vec<PathBuf> = all_items(root)
        .into_keys()
        .filter(|at| !at.starts_with(root.join("aside")) && at.parent() != Some(root))
        .collect();
    if items.is_empty() {
        return;
    }
    let at = dice.pick(&items).clone();
    *count += 1;
    folder(root.join("aside"));
    std::fs::rename(&at, root.join(format!("aside/{count}"))).unwrap();
    match dice.roll(5) {
        0 => {}
        1 => link(root.join(dice.pick(&["a", "b", "c"])), &at),
        2 => link(dice.pick(&items), &at),
        3 => {
            folder(&at);
            put(
                at.join(dice.pick(&NAMES)),
                format!("theirs {count}").as_bytes(),
            );
        }
        _ => put(&at, format!("theirs {count}").as_bytes()),
    }
}

/// One to three moves and then all their undos. In half of the runs another
/// program changes things meanwhile. An undo brings an item only to where it
/// was before the Move that took it, and one that reports nothing has put
/// everything back.
#[tokio::test]
async fn every_undo_of_several_moves_touches_only_what_its_own_move_did() {
    let (mut clean, mut met, mut refused) = (0, 0, 0);
    for seed in 0..400 {
        let mut dice = Dice(0x232_0000 + seed);
        let root = random_tree(&mut dice);
        let is_alone = dice.roll(2) == 0;
        let mut meddled = 0;
        let mut stack = UndoStack::new();
        // For each step: the states before and during its Move, and whether
        // all of it can come back.
        let mut steps = Vec::new();
        let mut log = Vec::new();
        for _ in 0..1 + dice.roll(3) {
            let into = random_path(&mut dice, &root);
            let mut sources = Vec::new();
            for _ in 0..12 {
                let source = random_path(&mut dice, &root).join(dice.pick(&NAMES));
                if present(&source) && sources.len() < 2 && !sources.contains(&source) {
                    sources.push(source);
                }
            }
            let states = std::cell::RefCell::new(vec![(all_items(&root), by_inode(&root))]);
            let cell = std::cell::RefCell::new((&mut dice, &mut meddled));
            let answered = |choices: &[usize]| {
                let (dice, meddled) = &mut *cell.borrow_mut();
                if !is_alone && dice.roll(4) == 0 {
                    meddle(dice, &root, meddled);
                    states
                        .borrow_mut()
                        .push((all_items(&root), by_inode(&root)));
                }
                *dice.pick(choices)
            };
            let places = Places::OneDisk;
            let went = paste_with(
                places,
                places.backend(),
                OpKind::Move,
                &sources,
                &into,
                |asked| match answered(&[0, 1, 1]) {
                    1 if asked.merge == MergeOffer::Possible => (LinkChoice::Merge, false),
                    _ => (LinkChoice::Overwrite, false),
                },
                |asked| match answered(&[0, 0, 1, 1, 2]) {
                    // Keep both would put a copy beside the item itself.
                    _ if std::fs::canonicalize(&asked.source.path).ok()
                        == std::fs::canonicalize(&asked.dest.path).ok() =>
                    {
                        (ConflictChoice::Skip, false)
                    }
                    0 => (ConflictChoice::Skip, false),
                    1 => (ConflictChoice::RenameCopy, false),
                    _ => (ConflictChoice::Overwrite, false),
                },
            )
            .await;
            log.push(format!("{sources:?} into {into:?}: {:?}", went.errors));
            if let Some(record) = went.record {
                log.push(format!("{record:?}"));
                let plan = record.plan();
                let is_whole = plan.replaced.is_empty() && !plan.tangled && !plan.unsure;
                push(&mut stack, UndoEntry::Move(record)).await;
                steps.push((states.into_inner(), all_items(&root), is_whole));
            }
            if !is_alone && dice.roll(2) == 0 {
                meddle(&mut dice, &root, &mut meddled);
            }
        }

        // Which one each folder was before it was made again.
        let mut once = std::collections::HashMap::new();
        while let Some((states, done, is_whole)) = steps.pop() {
            let (now, places) = (all_items(&root), by_inode(&root));
            let undone = undo_newest(&mut stack).await;
            let (after, places_after) = (all_items(&root), by_inode(&root));
            let what = || {
                format!(
                    "seed {seed}, alone {is_alone}\n{log:#?}\nundone {undone:?}\n\
                     now {now:?}\nafter {after:?}"
                )
                .replace(&format!("{}/", root.display()), "")
            };
            if meddled == 0 && now == done && is_whole {
                assert_eq!(undone.result, Ok(Undone::Reverted), "{}", what());
                assert!(after == states[0].0, "{}", what());
                clean += 1;
            }
            refused += usize::from(undone.result.is_err());
            for (was, now) in &undone.made_again {
                once.insert((now.device, now.inode), (was.device, was.inode));
            }
            for (id, (was, item)) in &places {
                let Some((is, still)) = places_after.get(id) else {
                    assert_eq!(*item, Item::Folder, "{was:?} is lost\n{}", what());
                    continue;
                };
                assert_eq!(still, item, "{was:?} changed\n{}", what());
                if is == was {
                    continue;
                }
                met += usize::from(meddled > 0);
                let ids: Vec<_> =
                    std::iter::successors(Some(*id), |id| once.get(id).copied()).collect();
                let was_there = states.iter().any(|(_, places)| {
                    ids.iter()
                        .any(|id| places.get(id).is_some_and(|(at, _)| at == is))
                });
                // In a folder that came back with everything in it.
                let went_along = is.file_name() == was.file_name()
                    && places
                        .iter()
                        .find(|(_, (at, _))| Some(at.as_path()) == was.parent())
                        .and_then(|(folder, _)| places_after.get(folder))
                        .is_some_and(|(at, _)| Some(at.as_path()) == is.parent());
                // A file under the name of one of ours can be ours, saved again.
                let maybe_saved = matches!(item, Item::File(text) if text.starts_with("theirs"));
                assert!(
                    was_there || went_along || maybe_saved,
                    "{was:?} went to {is:?}\n{}",
                    what()
                );
            }
        }
        cleanup(root);
    }
    let seen = format!("{clean} whole, {met} items back after a change, {refused} refused");
    assert!(clean > 100 && met > 50 && refused > 50, "{seen}");
}
