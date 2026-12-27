//! A bulk rename of the shown folder, as one view sees it.
//!
//! While it runs, a name can pass from one file to another (a swap, a
//! chain), so the items being renamed are taken out of the selection at the
//! start. They come back, under their new names, when the folder is listed
//! after the batch has ended: rows and names are then known to agree. If
//! anything else was selected meanwhile, or the folder was left, they stay
//! out.
//!
//! The watcher reports each step, during the batch or long after it. Such a
//! report must not rename the rows or the selection again, so the view only
//! looks at both names.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};

use super::DirectoryView;

type Pair = (OsString, OsString);

/// The last bulk rename of the folder, kept until the folder is left.
#[derive(Debug, Default)]
pub(super) struct Batch {
    /// Every name the batch takes an item from or gives one to.
    names: HashSet<OsString>,
    running: bool,
    /// How many reports of each step are still to come. Below zero while
    /// the batch runs: reports that came before the list of steps.
    owed: HashMap<Pair, i32>,
    /// The number of the first listing asked for after the batch ended,
    /// until that listing lands.
    landing: Option<u64>,
}

impl Batch {
    /// Whether the watcher's report of `from` to `to` is about this batch.
    pub(super) fn claims(&mut self, from: &OsStr, to: &OsStr) -> bool {
        // Temporary names are not known here, but each step has one end in
        // `names`.
        if self.running && !(self.names.contains(from) || self.names.contains(to)) {
            return false;
        }
        let step = (from.to_os_string(), to.to_os_string());
        if self.running {
            *self.owed.entry(step).or_default() -= 1;
            return true;
        }
        match self.owed.get_mut(&step) {
            Some(count) if *count > 0 => {
                *count -= 1;
                true
            }
            _ => false,
        }
    }

    /// The watcher lost reports: none of those owed can be counted on.
    pub(super) fn reports_lost(&mut self) {
        self.owed.clear();
    }
}

impl DirectoryView {
    /// `Message::BulkRenameStarted`.
    pub(super) fn on_bulk_rename_started(&mut self, moves: &[Pair]) {
        let sources: HashSet<&OsStr> = moves.iter().map(|(from, _)| from.as_os_str()).collect();
        let marked = |row: Option<usize>| {
            let name = &self.entry_at(row?)?.name;
            sources.contains(name.as_os_str()).then(|| name.clone())
        };
        let cursor = marked(self.selection.cursor());
        let anchor = marked(self.selection.anchor());
        self.selection
            .set_aside(|name| sources.contains(name), cursor, anchor);
        self.batch = Some(Batch {
            names: moves
                .iter()
                .flat_map(|(from, to)| [from.clone(), to.clone()])
                .collect(),
            running: true,
            ..Batch::default()
        });
    }

    /// `Message::BulkRenameEnded`. `moved` is `(current, original)`.
    pub(super) fn on_bulk_rename_ended(&mut self, moved: Vec<Pair>, steps: Vec<Pair>) {
        // A view that did not hear of the start takes the names from here.
        let batch = self.batch.get_or_insert_default();
        batch.running = false;
        for step in steps {
            batch.names.extend([step.0.clone(), step.1.clone()]);
            *batch.owed.entry(step).or_default() += 1;
        }
        batch.owed.retain(|_, count| *count > 0);
        // The listing that is asked for next.
        batch.landing = Some(self.readings.wrapping_add(1));
        let now: HashMap<OsString, OsString> = moved
            .into_iter()
            .map(|(current, original)| (original, current))
            .collect();
        self.selection.rename_set_aside(&now);
        // Picked while the names were changing: it can be any of the files.
        self.selection.retain(|name| !batch.names.contains(name));
    }

    /// A listing numbered `number` has landed. If it was asked for after the
    /// batch ended, the items that were set aside are selected again.
    pub(super) fn finish_bulk_rename(&mut self, number: u64) {
        let Some(batch) = self.batch.as_mut() else {
            return;
        };
        if batch.landing.is_none_or(|first| number < first) {
            return;
        }
        batch.landing = None;
        // Picked on rows that were still the old ones.
        self.selection.retain(|name| !batch.names.contains(name));
        let Some(aside) = self.selection.take_set_aside() else {
            return;
        };
        let rows: HashMap<OsString, usize> = self
            .shown
            .iter()
            .enumerate()
            .map(|(row, name)| (name.clone(), row))
            .collect();
        for name in aside.selected {
            if rows.contains_key(&name) {
                self.selection.add(name);
            }
        }
        let row_of = |mark: Option<OsString>| rows.get(&mark?).copied();
        if let Some(row) = row_of(aside.cursor) {
            self.selection.set_cursor(Some(row));
        }
        if let Some(row) = row_of(aside.anchor) {
            self.selection.set_anchor(Some(row));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, VecDeque};
    use std::sync::Arc;

    use super::super::test_support::*;
    use super::super::{Message, context};
    use super::*;
    use crate::core::fs::entry::FileEntry;
    use crate::core::vfs::{DirEvent, Location, VfsError};
    use crate::keymap::Action;

    type Pair = (OsString, OsString);

    /// A folder on disk (each name with a number that stays with its file,
    /// shown as the file's size) and a view of it. The test decides when
    /// each rename, report and listing happens.
    struct Folder {
        view: DirectoryView,
        disk: BTreeMap<String, u64>,
        /// Watcher reports not delivered yet.
        reports: VecDeque<DirEvent>,
        watched: bool,
        /// Every rename made so far in the batch.
        steps: Vec<Pair>,
        /// `(current, original)` of each item, as the report has it.
        moved: Vec<Pair>,
    }

    fn home() -> Location {
        Location::local("/home")
    }

    fn pair(from: &str, to: &str) -> Pair {
        (from.into(), to.into())
    }

    type Listing = (u64, Vec<FileEntry>);

    impl Folder {
        fn new(names: &[&str]) -> Folder {
            let disk: BTreeMap<String, u64> = names
                .iter()
                .zip(1..)
                .map(|(name, id)| (name.to_string(), id))
                .collect();
            let mut folder = Folder {
                view: DirectoryView::new(home(), &config()),
                disk,
                reports: VecDeque::new(),
                watched: true,
                steps: Vec::new(),
                moved: Vec::new(),
            };
            let entries = folder.entries();
            let _ = folder.view.update(Message::Listed(home(), Ok(entries)));
            folder
        }

        fn entries(&self) -> Vec<FileEntry> {
            self.disk
                .iter()
                .map(|(name, id)| FileEntry {
                    size: *id,
                    ..file(name)
                })
                .collect()
        }

        fn start(&mut self, moves: &[(&str, &str)]) {
            let moves = moves.iter().map(|(from, to)| pair(from, to)).collect();
            self.send(Message::BulkRenameStarted(moves));
        }

        fn send(&mut self, message: Message) {
            let _ = self.view.update(message);
        }

        fn act(&mut self, action: Action) {
            self.send(Message::Action(action));
        }

        /// One rename on disk.
        fn step(&mut self, from: &str, to: &str) {
            let Some(id) = self.disk.remove(from) else {
                panic!("no {from} to rename");
            };
            assert!(self.disk.insert(to.to_string(), id).is_none(), "{to} taken");
            self.steps.push(pair(from, to));
            match self.moved.iter_mut().find(|(now, _)| now == from) {
                Some(item) => item.0 = to.into(),
                None => self.moved.push(pair(to, from)),
            }
            if self.watched {
                self.reports.push_back(DirEvent::Renamed {
                    from: from.into(),
                    to: to.into(),
                });
            }
        }

        fn end(&mut self) {
            let moved = std::mem::take(&mut self.moved)
                .into_iter()
                .filter(|(now, original)| now != original)
                .collect();
            let steps = std::mem::take(&mut self.steps);
            self.send(Message::BulkRenameEnded { moved, steps });
        }

        /// Delivers up to `count` reports as one batch.
        fn report(&mut self, count: usize) {
            let count = count.min(self.reports.len());
            if count > 0 {
                let events = self.reports.drain(..count).collect();
                self.send(Message::Watch(events));
            }
        }

        /// Asks for a listing; it shows the folder as it is now.
        fn ask(&mut self) -> Listing {
            self.act(Action::Refresh);
            (self.view.readings, self.entries())
        }

        fn land(&mut self, (number, entries): Listing) {
            self.send(Message::Read(Arc::new(number), home(), Ok(entries)));
        }

        fn list(&mut self) {
            let listing = self.ask();
            self.land(listing);
        }

        /// Looks at single files, as `watch.rs` does after a report.
        fn look(&mut self, names: &[String]) {
            let results = names
                .iter()
                .map(|name| {
                    let entry = self.disk.get(name).map(|id| FileEntry {
                        size: *id,
                        ..file(name)
                    });
                    (OsString::from(name), entry)
                })
                .collect();
            self.send(Message::WatchRefreshed(home(), results));
        }

        fn pick(&mut self, name: &str, add: bool) {
            let row = (0..self.view.visible.len()).find(|&row| {
                self.view
                    .entry_at(row)
                    .is_some_and(|entry| entry.name == name)
            });
            let row = row.unwrap_or_else(|| panic!("{name} is not listed"));
            if add {
                self.view.selection.toggle_click(row, name.into());
            } else {
                self.view.selection.click(row, name.into());
            }
        }

        fn selected(&self) -> Vec<u64> {
            let mut ids: Vec<u64> = self
                .view
                .selected_entries()
                .iter()
                .map(|e| e.size)
                .collect();
            ids.sort();
            ids
        }

        fn at(&self, row: Option<usize>) -> Option<u64> {
            Some(self.view.entry_at(row?)?.size)
        }

        fn cursor(&self) -> Option<u64> {
            self.at(self.view.selection.cursor())
        }

        fn anchor(&self) -> Option<u64> {
            self.at(self.view.selection.anchor())
        }
    }

    /// Files 1 `a`, 2 `b`, 3 `c`; `a` and `c` picked, `a` is renamed away.
    fn swapping() -> Folder {
        let mut folder = Folder::new(&["a", "b", "c"]);
        folder.pick("c", false);
        folder.pick("a", true);
        folder.start(&[("a", "b"), ("b", "a")]);
        folder
    }

    fn swap(folder: &mut Folder) {
        folder.step("a", ".tmp");
        folder.step("b", "a");
        folder.step(".tmp", "b");
    }

    #[track_caller]
    fn assert_kept(folder: &Folder) {
        assert_eq!(folder.selected(), [1, 3]);
        assert_eq!(folder.cursor(), Some(1));
        assert_eq!(folder.anchor(), Some(1));
    }

    #[test]
    fn only_the_renamed_items_leave_the_selection_while_it_runs() {
        let folder = swapping();
        assert_eq!(folder.selected(), [3]);
    }

    #[test]
    fn a_swap_keeps_selection_cursor_and_anchor_on_their_files() {
        let mut folder = swapping();
        swap(&mut folder);
        folder.end();
        folder.list();
        assert_kept(&folder);
    }

    #[test]
    fn reports_that_come_after_the_listing_move_nothing() {
        let mut folder = swapping();
        swap(&mut folder);
        folder.end();
        folder.list();
        folder.report(2);
        assert_kept(&folder);
        folder.report(1);
        assert_kept(&folder);
        assert_eq!(folder.view.visible.len(), 3);
    }

    #[test]
    fn reports_that_come_during_the_batch_move_nothing_twice() {
        let mut folder = swapping();
        folder.step("a", ".tmp");
        folder.report(1);
        folder.step("b", "a");
        folder.step(".tmp", "b");
        folder.report(1);
        folder.end();
        folder.report(1);
        folder.list();
        assert_kept(&folder);
    }

    #[test]
    fn a_listing_during_the_batch_changes_nothing_about_the_outcome() {
        let mut folder = swapping();
        folder.step("a", ".tmp");
        folder.list();
        folder.step("b", "a");
        folder.step(".tmp", "b");
        folder.list();
        folder.report(3);
        folder.end();
        folder.list();
        assert_kept(&folder);
    }

    #[test]
    fn a_listing_asked_for_before_the_end_does_not_bring_the_selection_back() {
        let mut folder = swapping();
        let early = folder.ask();
        swap(&mut folder);
        folder.end();
        folder.land(early);
        assert_eq!(folder.selected(), [3], "old rows");
        folder.list();
        assert_kept(&folder);
    }

    #[test]
    fn a_listing_that_fails_leaves_the_selection_to_the_next_one() {
        let mut folder = swapping();
        swap(&mut folder);
        folder.end();
        folder.act(Action::Refresh);
        let error = VfsError::Other {
            message: "lost".to_string(),
        };
        let number = Arc::new(folder.view.readings);
        folder.send(Message::Read(number, home(), Err(error)));
        assert!(folder.selected().is_empty());
        folder.list();
        assert_eq!(folder.selected(), [1], "3 went with the rows");
    }

    #[test]
    fn a_chain_keeps_the_picked_files() {
        let mut folder = Folder::new(&["1", "2", "other"]);
        folder.pick("other", false);
        folder.pick("1", true);
        folder.start(&[("2", "3"), ("1", "2")]);
        folder.step("2", "3");
        folder.step("1", "2");
        folder.end();
        folder.list();
        folder.report(2);
        assert_eq!(folder.selected(), [1, 3]);
        assert_eq!(folder.cursor(), Some(1));
    }

    #[test]
    fn a_batch_that_was_rolled_back_gives_the_old_names_back() {
        let mut folder = swapping();
        folder.step("a", ".tmp");
        folder.step(".tmp", "a");
        folder.end();
        folder.list();
        folder.report(2);
        assert_kept(&folder);
    }

    #[test]
    fn a_pick_made_while_it_runs_is_not_carried_to_another_file() {
        let mut folder = swapping();
        swap(&mut folder);
        folder.list();
        folder.pick("a", false); // file 2 by now
        folder.end();
        assert!(folder.selected().is_empty());
        folder.list();
        assert!(folder.selected().is_empty());
    }

    #[test]
    fn a_pick_made_on_old_rows_after_the_end_is_dropped() {
        let mut folder = swapping();
        swap(&mut folder);
        folder.end();
        folder.pick("a", false); // the row still shows file 1
        folder.list();
        assert!(folder.selected().is_empty());
    }

    #[test]
    fn a_click_on_empty_space_is_not_undone_by_the_batch() {
        let mut folder = swapping();
        folder.send(Message::Context(context::Message::EmptyPressed));
        swap(&mut folder);
        folder.end();
        folder.list();
        assert!(folder.selected().is_empty());
    }

    #[test]
    fn leaving_the_folder_forgets_the_batch() {
        let mut folder = swapping();
        let _ = folder.view.navigate(Location::local("/other"));
        let _ = folder.view.navigate(home());
        swap(&mut folder);
        folder.list();
        folder.end();
        folder.list();
        assert!(folder.selected().is_empty());
    }

    #[test]
    fn a_later_rename_by_another_program_is_still_followed() {
        let mut folder = swapping();
        swap(&mut folder);
        folder.end();
        folder.list();
        folder.report(3);
        folder.step("c", "z");
        folder.report(1);
        assert_eq!(folder.selected(), [1, 3]);
        assert_eq!(folder.view.shown, ["a", "b", "z"]);
    }

    /// A report heard during the batch is not waited for afterwards: the
    /// same rename made again, by someone else, is followed.
    #[test]
    fn a_step_heard_during_the_batch_is_not_waited_for_again() {
        let mut folder = Folder::new(&["a", "b"]);
        folder.pick("a", false);
        folder.start(&[("a", "x")]);
        folder.step("a", "x");
        folder.report(1);
        folder.end();
        folder.list();
        folder.step("x", "a");
        folder.report(1);
        folder.step("a", "x");
        folder.report(1);
        assert_eq!(folder.view.shown, ["b", "x"]);
        assert_eq!(folder.selected(), [1]);
    }

    /// The batch belongs to its folder: in the next one the same names are
    /// followed as usual.
    #[test]
    fn a_rename_in_another_folder_is_followed_after_leaving() {
        let mut folder = swapping();
        let other = Location::local("/other");
        let _ = folder.view.navigate(other.clone());
        folder.send(Message::Listed(other, Ok(vec![file("a")])));
        folder.pick("a", false);
        folder.send(Message::Watch(vec![DirEvent::Renamed {
            from: "a".into(),
            to: "b".into(),
        }]));
        assert_eq!(folder.view.shown, ["b"]);
        assert_eq!(folder.view.selection.len(), 1);
    }

    // ── random orders ───────────────────────────────────────────────────

    /// A small repeatable random number generator (xorshift).
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % limit.max(1) as u64) as usize
        }

        fn one_in(&mut self, n: usize) -> bool {
            self.below(n) == 0
        }

        fn take<T>(&mut self, from: &mut Vec<T>) -> Option<T> {
            (!from.is_empty()).then(|| from.swap_remove(self.below(from.len())))
        }
    }

    /// One random batch in a random order of renames, reports, listings and
    /// looks at files.
    fn random_run(seed: u64) {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let pool = ["a", "b", "c", "d", "e", "f", "g", "h"];
        let present: Vec<&str> = pool.iter().take(3 + random.below(5)).copied().collect();
        let mut folder = Folder::new(&present);
        folder.watched = !random.one_in(3);

        let first = present.get(random.below(present.len())).copied();
        folder.pick(first.expect("a file"), false);
        for name in &present {
            if random.one_in(3) {
                folder.pick(name, true);
            }
        }
        if random.one_in(2) {
            folder.act(Action::ExtendSelectionDown);
        }
        let picked = folder.selected();
        let (cursor, anchor) = (folder.cursor(), folder.anchor());

        // Some files get new names: each other's, or free ones.
        let mut sources: Vec<&str> = present.clone();
        sources.retain(|_| !random.one_in(3));
        let mut targets = sources.clone();
        targets.extend(pool.iter().filter(|name| !present.contains(name)));
        let moves: Vec<(&str, &str)> = sources
            .iter()
            .filter_map(|from| Some((*from, random.take(&mut targets)?)))
            .filter(|(from, to)| from != to)
            .collect();
        if moves.is_empty() {
            return;
        }
        folder.start(&moves);
        let renamed: BTreeSet<u64> = moves
            .iter()
            .filter_map(|(from, _)| folder.disk.get(*from).copied())
            .collect();

        // Through temporary names, so that any permutation works.
        let temps: Vec<String> = (0..moves.len()).map(|i| format!(".tmp-{i}")).collect();
        let mut steps: VecDeque<(String, String)> = VecDeque::new();
        for ((from, _), temp) in moves.iter().zip(&temps) {
            steps.push_back((from.to_string(), temp.clone()));
        }
        for ((_, to), temp) in moves.iter().zip(&temps) {
            steps.push_back((temp.clone(), to.to_string()));
        }

        let mut ended = false;
        let mut landed = false;
        let mut pending: Vec<(Listing, bool)> = Vec::new();
        let mut turns = 0;
        while !(landed && steps.is_empty() && folder.reports.is_empty() && pending.is_empty()) {
            turns += 1;
            assert!(turns < 2000, "seed {seed}: never ends");
            match random.below(6) {
                0 => {
                    if let Some((from, to)) = steps.pop_front() {
                        folder.step(&from, &to);
                    } else if !ended {
                        folder.end();
                        ended = true;
                        let listing = folder.ask();
                        pending.push((listing, true));
                    }
                }
                1 => folder.report(1 + random.below(4)),
                2 if random.one_in(3) => {
                    let listing = folder.ask();
                    pending.push((listing, ended));
                }
                3 => {
                    if let Some((listing, after_end)) = random.take(&mut pending) {
                        landed |= after_end;
                        folder.land(listing);
                    }
                }
                4 => {
                    let name = pool.get(random.below(pool.len())).map(|n| n.to_string());
                    folder.look(&name.into_iter().collect::<Vec<_>>());
                }
                _ => {}
            }

            // Never another file than the person picked.
            let selected = folder.selected();
            assert!(
                selected.iter().all(|id| picked.contains(id)),
                "seed {seed}: {selected:?} selected, {picked:?} picked"
            );
            assert_eq!(
                selected.len(),
                folder.view.selection.len(),
                "seed {seed}: a selected name has no row"
            );
            if !landed {
                assert!(
                    selected.iter().all(|id| !renamed.contains(id)),
                    "seed {seed}: a renamed item selected before the listing"
                );
            }
        }

        assert_eq!(folder.selected(), picked, "seed {seed}");
        assert_eq!(folder.cursor(), cursor, "seed {seed}: cursor");
        assert_eq!(folder.anchor(), anchor, "seed {seed}: anchor");
        let rows: Vec<u64> = (0..folder.view.visible.len())
            .filter_map(|row| folder.at(Some(row)))
            .collect();
        let shown: Vec<u64> = folder
            .disk
            .iter()
            .filter(|(name, _)| !name.starts_with('.'))
            .map(|(_, id)| *id)
            .collect();
        assert_eq!(rows, shown, "seed {seed}: rows");
    }

    #[test]
    fn random_orders_never_select_another_file() {
        for seed in 1..=3000 {
            random_run(seed);
        }
    }
}
