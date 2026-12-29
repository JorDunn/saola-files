//! Bulk renames and their undo, as one view sees them.
//!
//! While one runs, a name can pass from one file to another (a swap, a
//! chain). Which file a name of the batch stands for is not certain from the
//! start until a listing asked for after the end has landed, so for that
//! long nothing with such a name stays selected, and the cursor and the
//! Shift anchor leave it. Nothing is selected again afterwards.
//!
//! An open rename field on such a name stays while the batch runs. After it,
//! the field goes on only if file work says where its item went
//! (`reread.rs`): until then Enter renames nothing, and the listing closes it.
//!
//! The watcher reports each step, during the batch or long after it, and a
//! report that old can be about a name that another file has now. So a
//! report that involves a name of a batch never renames a row: the view
//! looks at both names and picks neither.
//!
//! The view's own steps are told from another program's changes by the list
//! of them that comes with the end of a batch. Each is expected once, in the
//! order they were made. One that is expected and comes after the listing
//! has landed takes no pick away, so an open menu stays. Nothing is expected
//! unless the folder's watch was in place from the start of the batch on, and
//! no longer once a report may be missing (`DirectoryView::reports_lost`).

use std::collections::{HashSet, VecDeque};
use std::ffi::{OsStr, OsString};

use super::DirectoryView;
use crate::core::vfs::Location;

type Pair = (OsString, OsString);

/// What a view knows about the batches of one folder. Forgotten when the
/// view moves on, unless the rows of that folder are still to be listed.
#[derive(Debug, Default)]
pub(super) struct Batch {
    /// Every name a batch of this folder takes an item from or gives one
    /// to. Each step of a batch has one of these at one end.
    names: HashSet<OsString>,
    running: bool,
    /// The number of the first listing asked for after the last batch ended,
    /// until that listing lands.
    landing: Option<u64>,
    /// The watcher has reported this folder to the view since the running
    /// batch started, and has lost nothing.
    watched: bool,
    /// Reports of the running batch's names, in the order they came. Which
    /// of them are its own steps is only known when it ends.
    seen: Vec<Pair>,
    /// Names reported as removed or made while the batch ran: a step with
    /// one of them may have been reported that way, in two halves.
    broken: HashSet<OsString>,
    /// Steps of ended batches whose reports are still to come.
    awaited: VecDeque<Pair>,
}

impl Batch {
    /// Whether the rows can be wrong about which file has a name.
    pub(super) fn is_active(&self) -> bool {
        self.running || self.landing.is_some()
    }

    /// The watcher was off or lost reports: what has not come may never
    /// come, and a later report like it is another program's.
    pub(super) fn reports_lost(&mut self) {
        self.watched = false;
        self.seen.clear();
        self.broken.clear();
        self.awaited.clear();
    }

    /// Both names of every step still awaited.
    pub(super) fn awaited_names(&self) -> impl Iterator<Item = &OsString> {
        self.awaited.iter().flat_map(|(from, to)| [from, to])
    }

    /// Gives up the steps that have one of `names`.
    fn forget_steps(steps: &mut VecDeque<Pair>, names: &HashSet<OsString>) {
        steps.retain(|(from, to)| !names.contains(from) && !names.contains(to));
    }
}

/// Takes `report` off `steps`, together with the steps before it: reports
/// come in order, so theirs are not coming any more.
fn take_step(steps: &mut VecDeque<Pair>, report: &Pair) -> bool {
    let at = steps.iter().position(|step| step == report);
    if let Some(at) = at {
        steps.drain(..=at);
    }
    at.is_some()
}

impl DirectoryView {
    /// `Message::BulkRenameStarted`: a batch of renames in `dir` begins.
    pub(super) fn on_bulk_rename_started(&mut self, dir: Location, moves: Vec<Pair>) {
        let watched = dir == self.location && self.watch_heard;
        let batch = self.batches.entry(dir).or_default();
        batch.watched = watched;
        batch.seen.clear();
        batch.broken.clear();
        batch.running = true;
        batch.landing = None;
        for (from, to) in moves {
            batch.names.extend([from, to]);
        }
        if let Some(state) = self.rename.as_mut()
            && batch.names.contains(&state.original)
        {
            state.unsure = true;
        }
        self.drop_unsure(true);
    }

    /// `Message::BulkRenameEnded`: it is over.
    pub(super) fn on_bulk_rename_ended(&mut self, dir: Location, steps: Vec<Pair>) {
        let batch = self.batches.entry(dir).or_default();
        batch.running = false;
        let seen = std::mem::take(&mut batch.seen);
        let broken = std::mem::take(&mut batch.broken);
        if std::mem::take(&mut batch.watched) {
            let mut left = VecDeque::from(steps);
            for report in &seen {
                take_step(&mut left, report);
            }
            Batch::forget_steps(&mut left, &broken);
            batch.awaited.append(&mut left);
        }
        // The listing that is asked for next.
        batch.landing = Some(self.readings.wrapping_add(1));
    }

    /// Whether a batch of this folder is running, as far as the view has
    /// heard.
    pub(super) fn batch_is_running(&self) -> bool {
        self.batches
            .get(&self.location)
            .is_some_and(|batch| batch.running)
    }

    /// Whether rows of `dir` asked for as reading `number` can be older than
    /// the end of its last batch.
    pub(super) fn predates_a_batch_end(&self, dir: &Location, number: u64) -> bool {
        self.batches
            .get(dir)
            .is_some_and(|batch| batch.landing.is_some_and(|first| number < first))
    }

    /// A listing numbered `number` has landed, or is about to be applied.
    pub(super) fn finish_bulk_rename(&mut self, number: u64) {
        let landed = self.batches.get(&self.location).is_some_and(|batch| {
            !batch.running && batch.landing.is_some_and(|first| number >= first)
        });
        if !landed {
            return;
        }
        // Picked on rows that were still the old ones.
        self.drop_unsure(true);
        // Which file the field was opened on can't be told from these rows.
        if self.rename.as_ref().is_some_and(|state| state.unsure) {
            self.rename = None;
        }
        if let Some(batch) = self.batches.get_mut(&self.location) {
            batch.landing = None;
        }
    }

    /// Runs after every message: once a batch has ended, the rows are old
    /// until the listing lands, so nothing picked on them lasts. While it
    /// runs the cursor may pass over its names, but no action can take one,
    /// because none of them stays selected.
    pub(super) fn drop_unsure_picks(&mut self) {
        let Some(batch) = self.batches.get(&self.location) else {
            return;
        };
        let (running, waiting) = (batch.running, batch.landing.is_some());
        if running || waiting {
            self.drop_unsure(!running);
        }
    }

    /// Deselects the names of this folder's batches, and with `marks` takes
    /// the cursor and the anchor off them.
    fn drop_unsure(&mut self, marks: bool) {
        let Some(batch) = self.batches.get(&self.location) else {
            return;
        };
        let names = batch.names.clone();
        if marks {
            self.unpick(&names);
        } else {
            self.selection.retain(|name| !names.contains(name));
        }
    }

    /// Whether the file that had `name` when the rows were last built can no
    /// longer be told by that name.
    pub(super) fn is_unsure(&self, name: &OsStr) -> bool {
        self.batches
            .get(&self.location)
            .is_some_and(|batch| batch.is_active() && batch.names.contains(name))
    }

    /// Whether a report of `from` to `to` involves a name of a batch.
    pub(super) fn involves_a_batch(&self, from: &OsStr, to: &OsStr) -> bool {
        self.batches
            .get(&self.location)
            .is_some_and(|batch| batch.names.contains(from) || batch.names.contains(to))
    }

    /// The watcher reports a rename of `from` to `to`. Whether that is a
    /// step of a batch which has ended, awaited until now.
    pub(super) fn batch_step_reported(&mut self, from: &OsStr, to: &OsStr) -> bool {
        let involved = self.involves_a_batch(from, to);
        let Some(batch) = self.batches.get_mut(&self.location) else {
            return false;
        };
        if !involved {
            return false;
        }
        let report = (from.to_owned(), to.to_owned());
        if take_step(&mut batch.awaited, &report) {
            return true;
        }
        if batch.watched {
            batch.seen.push(report);
        }
        false
    }

    /// The watcher reports that `name` was removed or made. A rename can be
    /// reported as those two, so no step with the name is awaited any more.
    pub(super) fn batch_step_broken(&mut self, name: &OsStr) {
        if let Some(batch) = self.batches.get_mut(&self.location)
            && batch.names.contains(name)
        {
            batch
                .awaited
                .retain(|(from, to)| from != name && to != name);
            // The steps of a running batch are only known when it ends.
            if batch.running && batch.watched {
                batch.broken.insert(name.to_owned());
            }
        }
    }

    /// Takes the selection, cursor and anchor off `names`.
    pub(super) fn unpick(&mut self, names: &HashSet<OsString>) {
        if names.is_empty() {
            return;
        }
        self.selection.retain(|name| !names.contains(name));
        let on_one = |row: Option<usize>| {
            row.and_then(|row| self.entry_at(row))
                .is_some_and(|entry| names.contains(&entry.name))
        };
        let (cursor, anchor) = (
            on_one(self.selection.cursor()),
            on_one(self.selection.anchor()),
        );
        if cursor {
            self.selection.set_cursor(None);
        }
        if anchor {
            self.selection.set_anchor(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, VecDeque};
    use std::sync::Arc;

    use super::super::selection::Selection;
    use super::super::test_support::*;
    use super::super::{Event, Message, context, menu};
    use super::*;
    use crate::action::Action;
    use crate::core::fs::entry::FileEntry;
    use crate::core::vfs::{DirEvent, VfsError};

    /// A folder on disk. Each file has a number that stays with it through
    /// renames, shown as the file's size.
    struct Disk {
        files: BTreeMap<String, u64>,
        next: u64,
    }

    fn home() -> Location {
        Location::local("/home")
    }

    fn pair(from: &str, to: &str) -> Pair {
        (from.into(), to.into())
    }

    type Listing = (u64, Vec<FileEntry>);

    impl Disk {
        fn new(names: &[&str]) -> Disk {
            Disk {
                files: names
                    .iter()
                    .zip(1..)
                    .map(|(name, id)| (name.to_string(), id))
                    .collect(),
                next: names.len() as u64 + 1,
            }
        }

        fn entry(&self, name: &str) -> Option<FileEntry> {
            self.files.get(name).map(|id| FileEntry {
                size: *id,
                ..file(name)
            })
        }

        fn entries(&self) -> Vec<FileEntry> {
            self.files.keys().filter_map(|n| self.entry(n)).collect()
        }

        /// Renames, unless the old name is free or the new one is taken.
        fn rename(&mut self, from: &str, to: &str) -> bool {
            if self.files.contains_key(to) {
                return false;
            }
            let Some(id) = self.files.remove(from) else {
                return false;
            };
            self.files.insert(to.to_string(), id);
            true
        }
    }

    /// One view of the folder, with what has not reached it yet.
    struct Screen {
        view: DirectoryView,
        /// Watcher reports not delivered yet.
        reports: VecDeque<DirEvent>,
        watched: bool,
    }

    impl Screen {
        fn on(disk: &Disk, watched: bool) -> Screen {
            let mut view = DirectoryView::new(home(), &config());
            let _ = view.update(Message::Listed(home(), Ok(disk.entries())));
            Screen {
                view,
                reports: VecDeque::new(),
                watched,
            }
        }

        fn send(&mut self, message: Message) -> Option<Event> {
            self.view.update(message).1
        }

        fn act(&mut self, action: Action) {
            self.send(Message::Action(action));
        }

        fn is_home(&self) -> bool {
            *self.view.location() == home()
        }

        fn heard(&mut self, from: &str, to: &str) {
            if self.watched && self.is_home() {
                self.reports.push_back(DirEvent::Renamed {
                    from: from.into(),
                    to: to.into(),
                });
            }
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
        fn ask(&mut self, disk: &Disk) -> Listing {
            self.act(Action::Refresh);
            (self.view.readings, disk.entries())
        }

        fn land(&mut self, (number, entries): Listing) {
            self.send(Message::Read(Arc::new(number), home(), Ok(entries)));
        }

        fn row_of(&self, name: &str) -> Option<usize> {
            (0..self.view.visible.len()).find(|&row| {
                self.view
                    .entry_at(row)
                    .is_some_and(|entry| entry.name == name)
            })
        }

        fn click(&mut self, name: &str) {
            let row = self.row_of(name).unwrap_or_else(|| panic!("no {name}"));
            self.send(Message::RowClicked(row));
        }

        fn selected(&self) -> Vec<String> {
            let mut names: Vec<String> = self
                .view
                .selection
                .selected_names()
                .map(|n| n.to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        fn at(&self, row: Option<usize>) -> Option<(String, u64)> {
            let entry = self.view.entry_at(row?)?;
            Some((entry.name.to_string_lossy().into_owned(), entry.size))
        }

        fn cursor(&self) -> Option<String> {
            self.at(self.view.selection.cursor()).map(|(name, _)| name)
        }

        fn anchor(&self) -> Option<String> {
            self.at(self.view.selection.anchor()).map(|(name, _)| name)
        }

        #[track_caller]
        fn assert_nothing_picked(&self) {
            assert_eq!(self.selected(), Vec::<String>::new(), "selection");
            assert_eq!(self.cursor(), None, "cursor");
            assert_eq!(self.anchor(), None, "anchor");
        }

        #[track_caller]
        fn assert_on(&self, name: &str) {
            assert_eq!(self.selected(), [name], "selection");
            assert_eq!(self.cursor().as_deref(), Some(name), "cursor");
            assert_eq!(self.anchor().as_deref(), Some(name), "anchor");
        }
    }

    /// One view and the folder it shows, for the cases written out by hand.
    struct Folder {
        disk: Disk,
        screen: Screen,
    }

    impl Folder {
        fn new(names: &[&str]) -> Folder {
            let disk = Disk::new(names);
            let screen = Screen::on(&disk, true);
            Folder { disk, screen }
        }

        fn start(&mut self, moves: &[(&str, &str)]) {
            let moves = moves.iter().map(|(from, to)| pair(from, to)).collect();
            self.screen.send(Message::BulkRenameStarted(home(), moves));
        }

        fn step(&mut self, from: &str, to: &str) {
            assert!(self.disk.rename(from, to), "{from} to {to}");
            self.screen.heard(from, to);
        }

        fn end(&mut self) {
            self.screen
                .send(Message::BulkRenameEnded(home(), Vec::new()));
        }

        fn ask(&mut self) -> Listing {
            self.screen.ask(&self.disk)
        }

        fn list(&mut self) {
            let listing = self.ask();
            self.screen.land(listing);
        }

        /// A whole batch, its listing and its reports.
        fn run(&mut self, moves: &[(&str, &str)]) {
            self.start(moves);
            for (from, to) in moves {
                self.step(from, to);
            }
            self.end();
            self.list();
            self.screen.report(usize::MAX);
        }
    }

    /// The renames 3 to 4, 2 to 3, 1 to 2, in the order that works.
    const UP: [(&str, &str); 3] = [("3", "4"), ("2", "3"), ("1", "2")];
    const DOWN: [(&str, &str); 3] = [("2", "1"), ("3", "2"), ("4", "3")];

    /// What Delete, then the Menu key with "Move to Trash", ask for.
    fn trash_asks_for(screen: &mut Screen) -> Vec<String> {
        let mut asked = vec![screen.send(Message::Action(Action::Delete))];
        screen.act(Action::OpenContextMenu);
        asked.push(screen.send(Message::Menu(menu::Message::DeleteRequested)));
        asked
            .into_iter()
            .filter_map(|event| match event {
                Some(Event::DeleteRequested(targets, _)) => Some(targets),
                _ => None,
            })
            .flatten()
            .filter_map(|target| Some(target.path.file_name()?.to_string_lossy().into_owned()))
            .collect()
    }

    #[test]
    fn enter_in_a_field_left_open_over_a_batch_renames_nothing() {
        for typed in [false, true] {
            for listed in [false, true] {
                let mut folder = Folder::new(&["a", "b", "c"]);
                folder.screen.click("b");
                folder.screen.act(Action::Rename);
                if typed {
                    folder.screen.send(Message::RenameChanged("new".into()));
                }
                // The undo of a swap: the file that was "b" is now "a".
                folder.start(&[("a", "b"), ("b", "a")]);
                folder.end();
                if listed {
                    let listing = folder.ask();
                    folder.screen.land(listing);
                    assert!(folder.screen.view.rename_state().is_none(), "{typed}");
                }
                let event = folder.screen.send(Message::RenameSubmitted);
                assert!(event.is_none(), "{typed}, {listed}: {event:?}");
                assert!(folder.screen.view.rename_state().is_none(), "{typed}");
            }
        }
    }

    #[test]
    fn a_field_on_another_name_is_not_touched_by_a_batch() {
        let mut folder = Folder::new(&["a", "b", "c"]);
        folder.screen.click("c");
        folder.screen.act(Action::Rename);
        folder.screen.send(Message::RenameChanged("new".into()));
        folder.start(&[("a", "b"), ("b", "a")]);
        folder.end();
        let listing = folder.ask();
        folder.screen.land(listing);
        let event = folder.screen.send(Message::RenameSubmitted);
        assert!(matches!(event, Some(Event::RenameRequested)), "{event:?}");
    }

    /// Leaves for another folder, then comes back as a "show in folder"
    /// request for `name` does.
    fn show_in_folder(folder: &mut Folder, name: &str) {
        folder.screen.view.expect_target();
        let entries = folder.disk.entries();
        let target = Message::TargetResolved(home(), Some(name.into()), Ok(entries));
        folder.screen.send(target);
    }

    #[test]
    fn show_in_folder_selects_what_a_batch_renamed_while_the_view_was_away() {
        for undone in [false, true] {
            let mut folder = Folder::new(&["a", "c"]);
            folder.start(&[("a", "b")]);
            if undone {
                folder.step("a", "b");
                folder.end();
                let listing = folder.screen.ask(&folder.disk);
                folder.screen.land(listing);
                let _ = folder.screen.view.navigate(Location::local("/other"));
                folder.start(&[("b", "a")]);
                folder.step("b", "a");
            } else {
                let _ = folder.screen.view.navigate(Location::local("/other"));
                folder.step("a", "b");
            }
            folder.end();

            show_in_folder(&mut folder, if undone { "a" } else { "b" });
            let shown = if undone { "a" } else { "b" };
            assert_eq!(folder.screen.selected(), [shown], "undone: {undone}");
            folder.screen.click("c");
            folder.screen.click(shown);
            assert_eq!(folder.screen.selected(), [shown], "undone: {undone}");
        }
    }

    /// The request was made while the batch ran, so its listing can be from
    /// the middle of it: it is not the last word on the names.
    #[test]
    fn show_in_folder_asked_during_a_batch_waits_for_newer_rows() {
        let mut folder = Folder::new(&["a", "c"]);
        folder.start(&[("a", "b")]);
        let _ = folder.screen.view.navigate(Location::local("/other"));
        folder.screen.view.expect_target();
        let old = folder.disk.entries();
        folder.step("a", "b");
        folder.end();

        let target = Message::TargetResolved(home(), Some("b".into()), Ok(old));
        folder.screen.send(target);
        assert!(folder.screen.view.is_loading(), "listed again");
        let newer = (folder.screen.view.readings, folder.disk.entries());
        folder.screen.land(newer);
        assert_eq!(folder.screen.selected(), ["b"]);
    }

    #[test]
    fn nothing_of_the_batch_stays_picked_from_its_start() {
        let mut folder = Folder::new(&["1", "2", "z"]);
        folder.screen.click("1");
        folder.start(&[("1", "x")]);
        folder.screen.assert_nothing_picked();
    }

    #[test]
    fn items_outside_the_batch_stay_picked() {
        let mut folder = Folder::new(&["1", "2", "z"]);
        folder.screen.click("z");
        folder.run(&[("1", "x")]);
        folder.screen.assert_on("z");
    }

    #[test]
    fn a_name_the_batch_gives_away_is_unpicked_too() {
        let mut folder = Folder::new(&["1", "b"]);
        folder.disk.files.remove("b");
        folder.screen.click("b"); // the row is out of date
        folder.start(&[("1", "b")]);
        folder.screen.assert_nothing_picked();
    }

    /// The review's example: select `1`, rename 1 to 2, 2 to 3, 3 to 4,
    /// undo. Delete must not ask for `2`.
    #[test]
    fn a_chain_and_its_undo_leave_no_other_file_to_delete() {
        for watched in [true, false] {
            let mut folder = Folder::new(&["1", "2", "3"]);
            folder.screen.watched = watched;
            folder.screen.click("1");
            folder.run(&UP);
            folder.screen.assert_nothing_picked();
            folder.run(&DOWN);
            folder.screen.assert_nothing_picked();
            assert_eq!(trash_asks_for(&mut folder.screen), Vec::<String>::new());
        }
    }

    /// Picked after the rename; the undo takes the name away again.
    #[test]
    fn a_pick_on_a_new_name_is_dropped_by_the_undo() {
        let mut folder = Folder::new(&["1", "2", "3"]);
        folder.run(&UP);
        folder.screen.click("2");
        folder.run(&DOWN);
        folder.screen.assert_nothing_picked();
    }

    #[test]
    fn an_undo_before_the_listing_after_the_rename_selects_nothing() {
        let mut folder = Folder::new(&["1", "2", "3"]);
        folder.screen.click("1");
        folder.start(&UP);
        for (from, to) in UP {
            folder.step(from, to);
        }
        folder.end();
        let renamed = folder.ask();
        folder.start(&DOWN);
        for (from, to) in DOWN {
            folder.step(from, to);
        }
        folder.screen.land(renamed);
        folder.screen.click("2");
        folder.end();
        folder.screen.assert_nothing_picked();
        folder.list();
        folder.screen.report(usize::MAX);
        folder.screen.assert_nothing_picked();
    }

    #[test]
    fn a_pick_during_the_batch_is_not_there_for_the_menu_key_after_it() {
        for watched in [true, false] {
            let mut folder = Folder::new(&["1", "2", "3"]);
            folder.screen.watched = watched;
            folder.start(&UP);
            folder.screen.click("2");
            assert_eq!(folder.screen.selected(), Vec::<String>::new());
            for (from, to) in UP {
                folder.step(from, to);
            }
            folder.end();
            folder.list();
            folder.screen.assert_nothing_picked();
            assert_eq!(trash_asks_for(&mut folder.screen), Vec::<String>::new());
        }
    }

    #[test]
    fn cut_during_the_batch_takes_nothing_of_it() {
        let mut folder = Folder::new(&["1", "z"]);
        folder.start(&[("1", "x")]);
        folder.screen.click("1");
        let asked = folder.screen.send(Message::Action(Action::Cut));
        assert!(
            !matches!(asked, Some(Event::CutRequested(items)) if !items.is_empty()),
            "cut a name that is changing"
        );
    }

    #[test]
    fn a_pick_on_old_rows_after_the_end_is_dropped() {
        let mut folder = Folder::new(&["1", "z"]);
        folder.start(&[("1", "x")]);
        folder.step("1", "x");
        folder.end();
        folder.screen.click("1");
        folder.screen.assert_nothing_picked();
        folder
            .screen
            .send(Message::Context(context::Message::RowPressed(0)));
        folder.screen.assert_nothing_picked();
    }

    #[test]
    fn a_listing_that_fails_leaves_the_names_unsure() {
        let mut folder = Folder::new(&["1", "z"]);
        folder.start(&[("1", "x")]);
        folder.step("1", "x");
        folder.end();
        folder.screen.act(Action::Refresh);
        let error = VfsError::Other {
            message: "lost".to_string(),
        };
        let number = Arc::new(folder.screen.view.readings);
        folder
            .screen
            .send(Message::Read(number, home(), Err(error)));
        assert!(folder.screen.view.is_unsure(std::ffi::OsStr::new("x")));
        folder.list();
        folder.screen.click("x");
        folder.screen.assert_on("x");
    }

    #[test]
    fn a_listing_asked_for_before_the_end_does_not_free_the_names() {
        let mut folder = Folder::new(&["1", "z"]);
        folder.start(&[("1", "x")]);
        let early = folder.ask();
        folder.step("1", "x");
        folder.end();
        folder.screen.land(early);
        folder.screen.click("1");
        folder.screen.assert_nothing_picked();
    }

    #[test]
    fn the_names_can_be_picked_once_the_folder_is_listed() {
        let mut folder = Folder::new(&["1", "z"]);
        folder.run(&[("1", "x")]);
        folder.screen.click("x");
        folder.screen.assert_on("x");
    }

    /// Files 1 `a` and 2 `b` swapped, with `a` picked while it ran, and no
    /// report delivered yet.
    fn swapped() -> Folder {
        let mut folder = Folder::new(&["a", "b"]);
        folder.start(&[("a", "b"), ("b", "a")]);
        folder.step("a", ".tmp");
        folder.step("b", "a");
        folder.step(".tmp", "b");
        folder.end();
        folder
    }

    #[test]
    fn a_report_that_comes_late_takes_the_pick_away_and_renames_nothing() {
        let mut folder = swapped();
        folder.list();
        folder.screen.click("a");
        folder.screen.report(usize::MAX);
        folder.screen.assert_nothing_picked();
        assert_eq!(folder.screen.view.shown, ["a", "b"]);
    }

    #[test]
    fn reports_after_an_overflow_are_still_known_as_the_batchs() {
        let mut folder = swapped();
        folder.screen.send(Message::Watch(vec![DirEvent::Overflow]));
        folder.list();
        folder.screen.click("a");
        folder.screen.report(2);
        assert_eq!(folder.screen.view.shown, ["a", "b"]);
        assert!(folder.screen.selected().is_empty());
    }

    #[test]
    fn a_second_batch_does_not_forget_the_reports_of_the_first() {
        let mut folder = swapped();
        folder.start(&[("x", "y")]);
        folder.end();
        folder.list();
        folder.screen.click("b");
        folder.screen.report(1); // a to .tmp
        folder.screen.report(1); // b to a
        assert_eq!(folder.screen.view.shown, ["a", "b"]);
    }

    #[test]
    fn a_batch_is_remembered_over_leaving_and_returning() {
        let mut folder = Folder::new(&["1", "2", "3"]);
        folder.start(&UP);
        let _ = folder.screen.view.navigate(Location::local("/other"));
        let _ = folder.screen.view.navigate(home());
        let listing = folder.ask();
        folder.screen.land(listing);
        folder.screen.click("2");
        assert!(folder.screen.selected().is_empty(), "the batch still runs");
        for (from, to) in UP {
            folder.step(from, to);
        }
        folder.end();
        folder.list();
        folder.screen.assert_nothing_picked();
        folder.screen.click("2");
        folder.screen.report(usize::MAX);
        assert_eq!(folder.screen.view.shown, ["2", "3", "4"]);
    }

    #[test]
    fn the_names_are_free_in_another_folder() {
        let mut folder = Folder::new(&["a", "b"]);
        folder.start(&[("a", "b"), ("b", "a")]);
        let other = Location::local("/other");
        let _ = folder.screen.view.navigate(other.clone());
        folder
            .screen
            .send(Message::Listed(other, Ok(vec![file("a")])));
        folder.screen.click("a");
        folder.screen.send(Message::Watch(vec![DirEvent::Renamed {
            from: "a".into(),
            to: "b".into(),
        }]));
        folder.screen.assert_on("b");
    }

    #[test]
    fn a_later_rename_by_another_program_is_still_followed() {
        let mut folder = Folder::new(&["a", "c"]);
        folder.screen.click("c");
        folder.run(&[("a", "x")]);
        folder.step("c", "z");
        folder.screen.report(1);
        folder.screen.assert_on("z");
    }

    /// A look asked for before a step of the batch is not about the file
    /// that has the name after it.
    #[test]
    fn a_look_asked_for_before_a_step_of_the_batch_is_dropped() {
        let mut folder = Folder::new(&["a", "b"]);
        folder.screen.send(Message::ReadDetails(vec!["a".into()]));
        folder.start(&[("a", "x")]);
        folder.step("a", "x");
        folder.screen.report(1);
        let old = FileEntry {
            size: 99,
            ..file("a")
        };
        let answer = vec![("a".into(), Some(old))];
        folder.screen.send(Message::DetailsRead(1, home(), answer));
        assert!(folder.screen.view.entries.iter().all(|e| e.size != 99));
    }

    /// Another program renamed `a` while the batch ran, and the report comes
    /// after the listing, where `a` is a different file.
    #[test]
    fn a_report_older_than_the_listing_renames_no_row() {
        let mut folder = swapped();
        folder.screen.reports.clear();
        folder.list();
        folder.screen.send(Message::Watch(vec![DirEvent::Renamed {
            from: "a".into(),
            to: "z".into(),
        }]));
        assert_eq!(folder.screen.view.shown, ["a", "b"]);
    }

    /// The view's own rename is known for what it is, so it is followed.
    #[test]
    fn an_inline_rename_of_a_renamed_item_stays_selected() {
        let mut folder = Folder::new(&["1", "z"]);
        folder.run(&[("1", "x")]);
        folder.screen.click("x");
        let _ = folder.screen.view.start_rename_named("x".into());
        let sent = send_rename(&mut folder.screen.view, "y");
        folder.step("x", "y");
        folder.screen.send(Message::RenameResult(sent, Ok(())));
        folder.screen.report(1);
        assert_eq!(folder.screen.selected(), ["y"]);
    }

    /// A new visit to the folder starts a new watch, with nothing old in it.
    #[test]
    fn leaving_the_folder_after_the_listing_forgets_the_batch() {
        let mut folder = Folder::new(&["a", "c"]);
        folder.run(&[("a", "x")]);
        let _ = folder.screen.view.navigate(Location::local("/other"));
        let _ = folder.screen.view.navigate(home());
        folder.list();
        folder.screen.click("x");
        folder.step("x", "y");
        folder.screen.report(1);
        folder.screen.assert_on("y");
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

        fn any<'a, T>(&mut self, from: &'a [T]) -> Option<&'a T> {
            from.get(self.below(from.len()))
        }
    }

    /// One view in a random run, with the numbers of the files the person
    /// picked in it.
    struct Person {
        screen: Screen,
        pending: Vec<Listing>,
        picked: BTreeSet<u64>,
    }

    struct Running {
        steps: VecDeque<(String, String)>,
        /// `(new, old)` of each item: what an undo would do.
        back: Vec<(String, String)>,
    }

    struct World {
        seed: u64,
        random: Random,
        disk: Disk,
        people: Vec<Person>,
        running: Option<Running>,
        /// The names of the running batch.
        names: BTreeSet<String>,
        /// `(current, original)` of the last batch.
        undo: Vec<(String, String)>,
        /// Whether another program changes files too. Then the cursor and
        /// the anchor may move to a neighbour of a file that left, so only
        /// the selection is checked.
        others: bool,
    }

    const POOL: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];

    impl World {
        fn new(seed: u64) -> World {
            let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let count = 3 + random.below(4);
            let disk = Disk::new(POOL.get(..count).unwrap_or_default());
            let people = (0..2)
                .map(|_| Person {
                    screen: Screen::on(&disk, !random.one_in(3)),
                    pending: Vec::new(),
                    picked: BTreeSet::new(),
                })
                .collect();
            let others = random.one_in(3);
            World {
                seed,
                random,
                disk,
                people,
                running: None,
                names: BTreeSet::new(),
                undo: Vec::new(),
                others,
            }
        }

        fn tell(&mut self, message: Message) {
            for person in &mut self.people {
                person.screen.send(message.clone());
            }
        }

        /// Starts renaming each `from` to its `to`, through temporary names
        /// so that any permutation works.
        fn start(&mut self, moves: Vec<(String, String)>) {
            if moves.is_empty() {
                return;
            }
            let mut steps = VecDeque::new();
            for (i, (from, _)) in moves.iter().enumerate() {
                steps.push_back((from.clone(), format!(".tmp-{i}")));
            }
            for (i, (_, to)) in moves.iter().enumerate() {
                steps.push_back((format!(".tmp-{i}"), to.clone()));
            }
            self.names = moves
                .iter()
                .flat_map(|(from, to)| [from.clone(), to.clone()])
                .collect();
            self.running = Some(Running {
                steps,
                back: moves.iter().map(|(a, b)| (b.clone(), a.clone())).collect(),
            });
            let moves = moves.iter().map(|(a, b)| pair(a, b)).collect();
            self.tell(Message::BulkRenameStarted(home(), moves));
        }

        fn start_new(&mut self) {
            let present: Vec<String> = self.disk.files.keys().cloned().collect();
            let mut sources: Vec<String> = present
                .iter()
                .filter(|name| !name.starts_with('.'))
                .cloned()
                .collect();
            sources.retain(|_| !self.random.one_in(3));
            let mut targets = sources.clone();
            targets.extend(
                POOL.iter()
                    .map(|name| name.to_string())
                    .filter(|name| !present.contains(name)),
            );
            let moves = sources
                .into_iter()
                .filter_map(|from| Some((from, self.random.take(&mut targets)?)))
                .filter(|(from, to)| from != to)
                .collect();
            self.start(moves);
        }

        fn start_undo(&mut self) {
            let mut moves = std::mem::take(&mut self.undo);
            let files = &self.disk.files;
            moves.retain(|(current, _)| files.contains_key(current));
            // As the planner does: skip what has a taken name in its way.
            loop {
                let sources: BTreeSet<String> = moves.iter().map(|(c, _)| c.clone()).collect();
                let before = moves.len();
                moves.retain(|(_, original)| {
                    !files.contains_key(original) || sources.contains(original)
                });
                if moves.len() == before {
                    break;
                }
            }
            self.start(moves);
        }

        fn rename(&mut self, from: &str, to: &str) -> bool {
            if !self.disk.rename(from, to) {
                return false;
            }
            for person in &mut self.people {
                person.screen.heard(from, to);
            }
            true
        }

        fn step(&mut self) {
            let Some(mut running) = self.running.take() else {
                return;
            };
            if let Some((from, to)) = running.steps.pop_front() {
                self.rename(&from, &to);
                self.running = Some(running);
                return;
            }
            self.undo = running.back;
            self.names.clear();
            self.tell(Message::BulkRenameEnded(home(), Vec::new()));
            let World { people, disk, .. } = self;
            for person in people.iter_mut().filter(|p| p.screen.is_home()) {
                let listing = person.screen.ask(disk);
                person.pending.push(listing);
            }
        }

        /// A change by another program, never to a name used before.
        fn other_program(&mut self) {
            let present: Vec<String> = self.disk.files.keys().cloned().collect();
            let fresh = format!("n{}", self.disk.next);
            self.disk.next += 1;
            let report = match (self.random.below(3), self.random.any(&present)) {
                (0, Some(old)) => {
                    self.rename(old, &fresh);
                    return;
                }
                (1, Some(old)) => {
                    self.disk.files.remove(old);
                    DirEvent::Removed(old.into())
                }
                _ => {
                    self.disk.files.insert(fresh.clone(), self.disk.next);
                    DirEvent::Created(fresh.into())
                }
            };
            for person in &mut self.people {
                if person.screen.watched && person.screen.is_home() {
                    person.screen.reports.push_back(report.clone());
                }
            }
        }

        /// The person picks in one view, by mouse or keys.
        fn pick(&mut self, who: usize) {
            let kind = self.random.below(7);
            let roll = self.random.below(64);
            let Some(person) = self.people.get_mut(who) else {
                return;
            };
            let screen = &mut person.screen;
            let rows = screen.view.visible.len();
            if rows == 0 || !screen.is_home() {
                return;
            }
            let row = roll % rows;
            let before = screen.selected();
            let shown: Vec<(String, u64)> = (0..rows).filter_map(|r| screen.at(Some(r))).collect();
            match kind {
                0 => {
                    screen.send(Message::RowClicked(row));
                }
                1 => {
                    screen.send(Message::Context(context::Message::RowPressed(row)));
                    screen.send(Message::Menu(menu::Message::Close));
                }
                2 => screen.act(Action::MoveCursorDown),
                3 => screen.act(Action::MoveCursorUp),
                4 => screen.act(Action::ExtendSelectionDown),
                5 => screen.act(Action::SelectAll),
                _ => screen.act(Action::OpenContextMenu),
            }
            screen.send(Message::Menu(menu::Message::Close));
            // What is newly picked, as the rows showed it then.
            let mut names = screen.selected();
            names.retain(|name| !before.contains(name));
            if matches!(kind, 0 | 1) {
                names.extend(shown.get(row).map(|(name, _)| name.clone()));
            }
            names.extend(screen.cursor());
            for (name, id) in shown {
                if names.contains(&name) {
                    person.picked.insert(id);
                }
            }
        }

        fn turn(&mut self) {
            let who = self.random.below(2);
            match self.random.below(16) {
                0 if self.running.is_none() && self.random.one_in(2) => self.start_new(),
                1 if self.running.is_none() => self.start_undo(),
                2..=4 => self.step(),
                5 | 6 => {
                    let count = 1 + self.random.below(4);
                    if let Some(person) = self.people.get_mut(who) {
                        person.screen.report(count);
                    }
                }
                7 => {
                    let World { people, disk, .. } = self;
                    if let Some(person) = people.get_mut(who)
                        && person.screen.is_home()
                    {
                        let listing = person.screen.ask(disk);
                        person.pending.push(listing);
                    }
                }
                8 => {
                    if let Some(person) = self.people.get_mut(who)
                        && let Some(listing) = self.random.take(&mut person.pending)
                        && person.screen.is_home()
                    {
                        person.screen.land(listing);
                    }
                }
                9 if self.random.one_in(3) => {
                    let World { people, disk, .. } = self;
                    if let Some(person) = people.get_mut(who)
                        && person.screen.watched
                        && person.screen.is_home()
                    {
                        person.screen.reports.clear();
                        person.screen.send(Message::Watch(vec![DirEvent::Overflow]));
                        let number = person.screen.view.readings;
                        person.pending.push((number, disk.entries()));
                    }
                }
                10 if self.random.one_in(3) => {
                    let World { people, disk, .. } = self;
                    if let Some(person) = people.get_mut(who) {
                        if person.screen.is_home() {
                            let _ = person.screen.view.navigate(Location::local("/other"));
                            person.screen.reports.clear();
                        } else {
                            let _ = person.screen.view.navigate(home());
                            // Else the old cursor index lands on the first
                            // row, as it always has: not a pick.
                            person.screen.view.selection = Selection::new();
                            let number = person.screen.view.readings;
                            person.pending.push((number, disk.entries()));
                        }
                        // Leaving drops the selection; what was asked for
                        // before is never answered.
                        person.picked.clear();
                        person
                            .pending
                            .retain(|(n, _)| *n == person.screen.view.readings);
                    }
                }
                11 if self.others => self.other_program(),
                12 => {
                    let name = self.random.any(&POOL).copied().unwrap_or("a");
                    let result = (OsString::from(name), self.disk.entry(name));
                    if let Some(person) = self.people.get_mut(who) {
                        person
                            .screen
                            .send(Message::WatchRefreshed(home(), vec![result]));
                    }
                }
                _ => self.pick(who),
            }
            self.check("on the way");
        }

        /// No selected row, cursor or anchor stands for a file the person did
        /// not pick.
        fn check(&self, when: &str) {
            let seed = self.seed;
            for (who, person) in self.people.iter().enumerate() {
                let screen = &person.screen;
                if !screen.is_home() {
                    continue;
                }
                let mut marked: Vec<(&str, String)> = screen
                    .selected()
                    .into_iter()
                    .map(|name| ("selected", name))
                    .collect();
                for (_, name) in &marked {
                    assert!(
                        screen.row_of(name).is_some(),
                        "seed {seed} view {who} {when}: {name} selected with no row"
                    );
                    assert!(
                        self.running.is_none() || !self.names.contains(name),
                        "seed {seed} view {who} {when}: {name} selected while it changes"
                    );
                }
                // While a batch runs no action can take its names, and the
                // cursor may pass over them.
                if self.running.is_some() {
                    continue;
                }
                if !self.others {
                    marked.extend(screen.cursor().map(|name| ("cursor", name)));
                    marked.extend(screen.anchor().map(|name| ("anchor", name)));
                }
                for (what, name) in marked {
                    let row = screen.row_of(&name).and_then(|r| screen.at(Some(r)));
                    for id in row
                        .map(|(_, id)| id)
                        .into_iter()
                        .chain(self.disk.files.get(&name).copied())
                    {
                        assert!(
                            person.picked.contains(&id),
                            "seed {seed} view {who} {when}: {what} {name} is file {id}, \
                             picked {:?}",
                            person.picked
                        );
                    }
                }
            }
        }

        /// Everything arrives, and each view is listed once more.
        fn settle(&mut self) {
            while self.running.is_some() {
                self.step();
                self.check("settling");
            }
            let World { people, disk, .. } = self;
            for person in people.iter_mut() {
                if !person.screen.is_home() {
                    let _ = person.screen.view.navigate(home());
                    person.screen.view.selection = Selection::new();
                    person.picked.clear();
                    person.pending.clear();
                }
                while let Some(listing) = self.random.take(&mut person.pending) {
                    person.screen.land(listing);
                }
                person.screen.report(usize::MAX);
                let listing = person.screen.ask(disk);
                person.screen.land(listing);
            }
            self.check("at the end");
            let shown: Vec<u64> = self
                .disk
                .files
                .iter()
                .filter(|(name, _)| !name.starts_with('.'))
                .map(|(_, id)| *id)
                .collect();
            for person in &self.people {
                let view = &person.screen.view;
                let mut rows: Vec<u64> = (0..view.visible.len())
                    .filter_map(|r| person.screen.at(Some(r)).map(|(_, id)| id))
                    .collect();
                rows.sort();
                let mut shown = shown.clone();
                shown.sort();
                assert_eq!(rows, shown, "seed {}: rows", self.seed);
            }
        }
    }

    /// `BATCH_SEEDS` runs more of them than the default.
    #[test]
    fn random_orders_never_leave_another_file_picked() {
        let seeds = option_env!("BATCH_SEEDS")
            .and_then(|count| count.parse().ok())
            .unwrap_or(1500);
        for seed in 1..=seeds {
            let mut world = World::new(seed);
            for _ in 0..80 {
                world.turn();
            }
            world.settle();
        }
    }
}
