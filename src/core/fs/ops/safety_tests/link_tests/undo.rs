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
        let moved = UndoEntry::Move(went.record.expect("it was moved"));
        // Nothing is known about the items, as on a server.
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
    let root = folder_meets_link("x", "home");
    // The link comes neither first nor last, in whatever order a folder is
    // listed.
    for number in 0..12 {
        if number == 6 {
            folder(root.join("home/pack/link"));
        }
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
    let went = paste_with(
        Places::OneDisk,
        Places::OneDisk.backend(),
        OpKind::Move,
        &[root.join("dst/x/pack"), root.join("src/x")],
        &root.join("dst"),
        |_| (LinkChoice::Overwrite, false),
        |_| (ConflictChoice::Skip, false),
    )
    .await;
    assert_eq!(went.links.len(), 2);
    assert_eq!(went.errors, [], "a skipped file is no error");
    assert!(undo(went.record.unwrap()).await.result.is_err());
    for number in 0..12 {
        let moved = format!("home/pack/early{number}/moved");
        assert_eq!(read(root.join(&moved)), b"mine", "{moved}");
    }
    assert!(!present(root.join("dst/x/pack")), "not in the new folder");
    cleanup(root);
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
        if plan.as_ref().is_some_and(|plan| plan.tangled) {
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
