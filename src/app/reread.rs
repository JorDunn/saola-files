//! One rule for every end of file work: each open folder that the work could
//! have changed, and whose backend can't report changes, is read again.
//!
//! What the work may change is noted when it starts, so it is read again
//! however it ends: done, failed part way or cancelled. A watched folder is
//! left to its watcher. Readings from before the end are out of date.
//!
//! When the work has ended, the selection goes with every item that is known
//! to have been renamed, before the new listing is there. A name whose item
//! can't be known is dropped from it (`ui/dirview/reread.rs`).
//! The names of a bulk rename, or of its undo, are not followed: nothing with
//! such a name stays selected (`ui/dirview/batch.rs`).
//!
//! - Work that runs as a task carries its [`Changed`] in its
//!   [`Held`](super::file_work::Held) ([`App::hold_changing`]).
//! - An operation of the ops engine has it in its request ([`Changed::by_op`]).
//!
//! The one reading left out: a view that has put a successful inline rename
//! into its own rows already (`sent_rename.rs`).
//!
//! Restore and Empty Trash note nothing: the trash is local, and local
//! folders are watched.

use std::ffi::OsString;

use iced::Task;

use skidbladnir::core::fs::move_record::UndoMoveStep;
use skidbladnir::core::fs::{ops, undo};
use skidbladnir::core::vfs::{Caps, Location};
use skidbladnir::ui::dirview::Replaced;
use skidbladnir::ui::explorer::{self, ViewId};

use super::{App, Message, directory_task};

/// What a piece of file work may change.
#[derive(Debug, Clone, Default)]
pub(super) struct Changed {
    /// Folders whose contents may change.
    folders: Vec<Location>,
    /// Items that may appear, go or change name. The folder each is in is
    /// affected, and so is a shown folder that is the item or lies inside it.
    items: Vec<Location>,
    /// `(where it was, where it is now)` of items known to have been
    /// renamed, filled in when the work ends.
    renamed: Vec<(Location, Location)>,
    /// Names that the work may have given to another item.
    replaced: Vec<Location>,
    /// A view whose rows for this folder show the change already.
    applied: Option<(ViewId, Location)>,
}

impl Changed {
    pub(super) fn folder(folder: Location) -> Changed {
        Changed {
            folders: vec![folder],
            ..Changed::default()
        }
    }

    pub(super) fn items(items: impl IntoIterator<Item = Location>) -> Changed {
        Changed {
            items: items.into_iter().collect(),
            ..Changed::default()
        }
    }

    /// An operation of the ops engine. `had_conflict`: it may have replaced
    /// an item at the destination.
    pub(super) fn by_op(request: &ops::OpRequest, had_conflict: bool) -> Changed {
        let sources = request.sources.iter();
        let arrivals = sources
            .clone()
            .filter_map(|source| Some(request.dest_dir.join(source.path.file_name()?)));
        let mut changed = match request.kind {
            ops::OpKind::Copy => Changed::items(arrivals.clone()),
            ops::OpKind::Move => Changed::items(arrivals.clone().chain(sources.cloned())),
            ops::OpKind::Trash | ops::OpKind::Delete => return Changed::items(sources.cloned()),
        };
        changed.folders.push(request.dest_dir.clone());
        if had_conflict {
            changed.replaced = arrivals.collect();
        }
        changed
    }

    /// The undo of `entry`.
    pub(super) fn by_undo(entry: &undo::UndoEntry) -> Changed {
        match entry {
            undo::UndoEntry::Move(record) => {
                // With the folders the undo makes again or takes away.
                let folders = record
                    .plan()
                    .steps
                    .into_iter()
                    .filter_map(|step| match step {
                        UndoMoveStep::MakeFolder(folder) => Some(folder.at),
                        UndoMoveStep::RemoveFolder(folder) => Some(folder),
                        UndoMoveStep::PutBack { .. } => None,
                    });
                let moved = record.moved();
                let moved = moved.flat_map(|(from, to)| [from.clone(), to.clone()]);
                Changed::items(moved.chain(folders))
            }
            undo::UndoEntry::Rename { from, to } => Changed::items([from.clone(), to.clone()]),
            undo::UndoEntry::BulkRename { dir, moves } => {
                let names = moves
                    .iter()
                    .flat_map(|(current, original)| [current, original]);
                Changed::items(names.map(|name| dir.join(name)))
            }
            undo::UndoEntry::Trash { original, .. } => Changed::items([original.clone()]),
            undo::UndoEntry::New { created } | undo::UndoEntry::NewFile { created } => {
                Changed::items([created.clone()])
            }
        }
    }

    /// What the work turned out to have renamed.
    pub(super) fn renamed_to(&mut self, pairs: impl IntoIterator<Item = (Location, Location)>) {
        self.renamed = pairs.into_iter().collect();
    }

    /// View `id` has changed its rows of `folder` itself.
    pub(super) fn applied_by(&mut self, id: ViewId, folder: Location) {
        self.applied = Some((id, folder));
    }

    fn affects(&self, shown: &Location) -> bool {
        self.folders.contains(shown)
            || self
                .items
                .iter()
                .any(|item| item.parent().as_ref() == Some(shown) || is_within(shown, item))
    }

    /// The renames that happen within `shown`, as names.
    fn renamed_in(&self, shown: &Location) -> Vec<(OsString, OsString)> {
        let name = |location: &Location| name_in(location, shown);
        self.renamed
            .iter()
            .filter_map(|(from, to)| Some((name(from)?, name(to)?)))
            .collect()
    }

    /// The names in `shown` that may be another item's now.
    fn replaced_in(&self, shown: &Location) -> Replaced {
        // Inside a folder that was merged into, any name can be.
        let inside = self.replaced.iter().any(|item| is_within(shown, item));
        if inside {
            Replaced::All
        } else {
            Replaced::Names(
                self.replaced
                    .iter()
                    .filter_map(|item| name_in(item, shown))
                    .collect(),
            )
        }
    }
}

/// The name of `item` when it is directly in `folder`.
fn name_in(item: &Location, folder: &Location) -> Option<OsString> {
    (item.parent().as_ref() == Some(folder))
        .then(|| item.path.file_name().map(OsString::from))
        .flatten()
}

/// Whether `folder` is `item` or lies inside it.
pub(super) fn is_within(folder: &Location, item: &Location) -> bool {
    folder.scheme == item.scheme
        && folder.authority == item.authority
        && folder.path.starts_with(&item.path)
}

impl App {
    /// How many readings each view has started. Taken before a result is
    /// handled, so that [`Self::read_again`] can tell that the handling
    /// already started one.
    pub(super) fn readings(&self) -> Vec<(ViewId, u64)> {
        self.views
            .iter()
            .map(|(id, view)| (*id, view.readings()))
            .collect()
    }

    /// Reads again what `changed` may have changed. `before` is from
    /// [`Self::readings`]; empty when nothing can have started a reading.
    pub(super) fn read_again(
        &mut self,
        changed: &Changed,
        before: &[(ViewId, u64)],
    ) -> Task<Message> {
        let mut tasks = Vec::new();
        for (id, view) in &mut self.views {
            // A "show in folder" listing under way for a folder that the
            // view is not in yet. Asked first: the folder shown now can be
            // watched, or untouched.
            if view
                .awaited_folder()
                .is_some_and(|dir| changed.affects(dir))
            {
                view.outdate_target();
            }
            if view.caps().contains(Caps::WATCH) {
                continue;
            }
            let shown = view.location().clone();
            let applied = changed
                .applied
                .as_ref()
                .is_some_and(|(by, dir)| by == id && *dir == shown);
            if !changed.affects(&shown) {
                continue;
            }
            let handled = explorer::find(before, *id).copied();
            let started = handled.is_some_and(|n| n != view.readings());
            if applied && !started {
                continue;
            }
            view.outdate(handled.unwrap_or_else(|| view.readings()));
            let followed =
                view.follow_work(&changed.renamed_in(&shown), &changed.replaced_in(&shown));
            tasks.push(directory_task(*id, followed));
            if !started {
                tasks.push(directory_task(*id, view.read_again()));
            }
        }
        Task::batch(tasks)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use iced::Task;
    use iced::futures::stream::BoxStream;
    use iced::futures::{StreamExt, future};
    use iced_test::runtime::{Action as Work, task};

    use super::super::test_support::Screen;
    use super::super::{App, Message, directory_message};
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::core::fs::move_record::{MoveRecord, MoveStep, RemovedFolder};
    use skidbladnir::core::fs::{ops, undo};
    use skidbladnir::core::vfs::{
        Backend, Caps, DirEvent, Location, ReadStream, VfsError, WriteSink,
    };
    use skidbladnir::integration;
    use skidbladnir::keymap::Action;
    use skidbladnir::ui::dirview::{self, Event};
    use skidbladnir::{cli, config, core};

    /// A server that keeps what it is told to and reports no changes.
    #[derive(Default)]
    struct Server {
        /// Every item, and whether it is a folder.
        items: Mutex<BTreeMap<PathBuf, bool>>,
        /// An item that refuses to be moved.
        stuck: Mutex<Option<PathBuf>>,
        /// How often a folder has been listed.
        listings: AtomicUsize,
    }

    fn missing(path: &Path) -> VfsError {
        VfsError::NotFound {
            location: path.display().to_string(),
        }
    }

    impl Server {
        fn put(&self, path: &str, is_dir: bool) {
            self.items
                .lock()
                .expect("items")
                .insert(path.into(), is_dir);
        }

        fn entry(path: &Path, is_dir: bool) -> FileEntry {
            FileEntry {
                name: path.file_name().unwrap_or_default().to_owned(),
                kind: if is_dir {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                },
                size: 0,
                modified: None,
                is_symlink: false,
                mode: None,
            }
        }

        fn take(&self, path: &Path) -> Result<bool, VfsError> {
            let mut items = self.items.lock().expect("items");
            items.remove(path).ok_or_else(|| missing(path))
        }
    }

    #[async_trait::async_trait]
    impl Backend for Server {
        fn scheme(&self) -> &'static str {
            "sftp"
        }
        fn caps(&self) -> Caps {
            Caps::RENAME_IN_PLACE
        }
        async fn list(&self, location: &Location) -> Result<Vec<FileEntry>, VfsError> {
            self.listings.fetch_add(1, Ordering::Relaxed);
            let items = self.items.lock().expect("items");
            Ok(items
                .iter()
                .filter(|(path, _)| path.parent() == Some(&location.path))
                .map(|(path, is_dir)| Server::entry(path, *is_dir))
                .collect())
        }
        async fn metadata(&self, location: &Location) -> Result<FileEntry, VfsError> {
            let items = self.items.lock().expect("items");
            let is_dir = items
                .get(&location.path)
                .ok_or_else(|| missing(&location.path))?;
            Ok(Server::entry(&location.path, *is_dir))
        }
        async fn read(&self, _: &Location) -> Result<ReadStream, VfsError> {
            Ok(iced::futures::stream::empty().boxed())
        }
        async fn write(&self, location: &Location) -> Result<WriteSink, VfsError> {
            self.items
                .lock()
                .expect("items")
                .insert(location.path.clone(), false);
            Ok(Box::pin(iced::futures::sink::unfold((), |(), _| {
                future::ready(Ok(()))
            })))
        }
        async fn mkdir(&self, location: &Location) -> Result<(), VfsError> {
            self.items
                .lock()
                .expect("items")
                .insert(location.path.clone(), true);
            Ok(())
        }
        async fn rename(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
            if self.stuck.lock().expect("stuck").as_ref() == Some(&from.path) {
                return Err(VfsError::PermissionDenied {
                    location: from.to_string(),
                });
            }
            let is_dir = self.take(&from.path)?;
            self.items
                .lock()
                .expect("items")
                .insert(to.path.clone(), is_dir);
            Ok(())
        }
        async fn rename_noreplace(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
            if self.items.lock().expect("items").contains_key(&to.path) {
                return Err(VfsError::AlreadyExists {
                    location: to.to_string(),
                });
            }
            self.rename(from, to).await
        }
        async fn remove(&self, location: &Location) -> Result<(), VfsError> {
            self.take(&location.path).map(|_| ())
        }
        async fn set_times(
            &self,
            _: &Location,
            _: Option<std::time::SystemTime>,
            _: Option<std::time::SystemTime>,
        ) -> Result<(), VfsError> {
            Ok(())
        }
        fn watch(&self, _: &Location) -> Option<BoxStream<'static, DirEvent>> {
            None
        }
    }

    /// An app showing `/srv`, which holds the folder `sub` and the files
    /// `a`, `b` and `c`.
    struct Bench {
        app: App,
        server: Arc<Server>,
        dir: Location,
    }

    fn new_app() -> App {
        App::new(
            config::Config::parse("").expect("valid TOML"),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0
    }

    /// Carries out `task` and everything that follows from it.
    async fn run(app: &mut App, task: Task<Message>) {
        let mut waiting = vec![task];
        while !waiting.is_empty() {
            let Some(mut actions) = task::into_stream(waiting.remove(0)) else {
                continue;
            };
            while let Some(action) = actions.next().await {
                if let Work::Output(message) = action {
                    waiting.push(app.update(message));
                }
            }
        }
    }

    /// The first message `task` produces, not yet delivered.
    async fn first(task: Task<Message>) -> Message {
        let mut actions = task::into_stream(task).expect("a task");
        while let Some(action) = actions.next().await {
            if let Work::Output(message) = action {
                return message;
            }
        }
        panic!("the task produced nothing");
    }

    impl Bench {
        async fn new() -> Bench {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let app = new_app();
            let dir = Location::parse(&format!("sftp://reread{n}.invalid/srv"));
            let server = Arc::new(Server::default());
            server.put("/srv", true);
            server.put("/srv/sub", true);
            for name in ["a", "b", "c"] {
                server.put(&format!("/srv/{name}"), false);
            }
            app.remote.register(&dir, server.clone());
            let mut bench = Bench { app, server, dir };
            bench.go(bench.dir.clone()).await;
            bench
        }

        async fn go(&mut self, location: Location) {
            let task = self.app.navigate_active(location);
            run(&mut self.app, task).await;
        }

        fn view(&mut self, message: dirview::Message) -> Task<Message> {
            let id = self.app.focused;
            self.app.update(directory_message((id, message)))
        }

        async fn act(&mut self, action: Action) {
            let task = self.view(dirview::Message::Action(action));
            run(&mut self.app, task).await;
        }

        fn event(&mut self, event: Event) -> Task<Message> {
            self.app.handle_directory_event(self.app.focused, event)
        }

        async fn undo(&mut self, entry: undo::UndoEntry) {
            let identify = self.app.push_undo(entry);
            run(&mut self.app, identify).await;
            let task = self.event(Event::UndoRequested);
            run(&mut self.app, task).await;
        }

        /// Applies a bulk rename of `moves`, the way the dialog's Apply does.
        fn bulk_rename(
            &mut self,
            moves: Vec<(std::ffi::OsString, std::ffi::OsString)>,
        ) -> Task<Message> {
            let request = dirview::BulkRenameRequest {
                dir: self.dir.clone(),
                selected: moves.iter().map(|(old, _)| old.clone()).collect(),
                others: Vec::new(),
            };
            self.app.start_bulk_rename(request.dir, moves)
        }

        fn listings(&self) -> usize {
            self.server.listings.load(Ordering::Relaxed)
        }

        /// The names on screen, folders first.
        fn shown(&mut self) -> Vec<String> {
            // Selecting everything shown names it; the selection is then
            // put back by the caller's next click.
            let id = self.app.focused;
            let view =
                skidbladnir::ui::explorer::find_mut(&mut self.app.views, id).expect("a view");
            let _ = view.update(dirview::Message::Action(Action::SelectAll));
            names(view.selected_entries())
        }

        fn selected(&self) -> Vec<String> {
            names(self.app.focused_view().expect("a view").selected_entries())
        }

        /// Selects the row `row` rows down from the first.
        async fn select(&mut self, row: usize) {
            for _ in 0..=row {
                self.act(Action::MoveCursorDown).await;
            }
        }

        fn at(&self, path: &str) -> Location {
            Location {
                path: path.into(),
                ..self.dir.clone()
            }
        }
    }

    fn names(entries: Vec<&FileEntry>) -> Vec<String> {
        let mut names: Vec<String> = entries
            .iter()
            .map(|entry| entry.display_name().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Renames on the server, behind the view's back, as a done rename.
    fn renamed(bench: &Bench, from: &str, to: &str) {
        let is_dir = bench.server.take(Path::new(from)).expect("the item");
        bench.server.put(to, is_dir);
    }

    /// Ends the work `task` stands for and hands back what was asked for
    /// next, not yet carried out: the reading on a slow server.
    async fn end_work(bench: &mut Bench, task: Task<Message>) -> Task<Message> {
        let result = first(task).await;
        bench.app.update(result)
    }

    /// [`Bench::undo`] without the reading that follows it.
    async fn undo_unread(bench: &mut Bench, entry: undo::UndoEntry) -> Task<Message> {
        let identify = bench.app.push_undo(entry);
        run(&mut bench.app, identify).await;
        let task = bench.event(Event::UndoRequested);
        end_work(bench, task).await
    }

    fn rename_entry(bench: &Bench, from: &str, to: &str) -> undo::UndoEntry {
        undo::UndoEntry::Rename {
            from: bench.at(&format!("/srv/{from}")),
            to: bench.at(&format!("/srv/{to}")),
        }
    }

    /// `/srv` after `c` was renamed to `x`, then `b` to `c`, with the item
    /// now called `c` selected.
    async fn chained() -> (Bench, [undo::UndoEntry; 2]) {
        let mut bench = Bench::new().await;
        renamed(&bench, "/srv/c", "/srv/x");
        renamed(&bench, "/srv/b", "/srv/c");
        bench.act(Action::Refresh).await;
        bench.select(2).await;
        assert_eq!(bench.selected(), ["c"]);
        let newest = rename_entry(&bench, "b", "c");
        let oldest = rename_entry(&bench, "c", "x");
        (bench, [newest, oldest])
    }

    #[tokio::test]
    async fn two_undos_before_a_reading_lands_keep_the_same_item_selected() {
        let (mut bench, [newest, oldest]) = chained().await;
        let one = undo_unread(&mut bench, newest).await;
        let two = undo_unread(&mut bench, oldest).await;
        assert_eq!(bench.selected(), ["b"], "before anything lands");
        run(&mut bench.app, one).await;
        run(&mut bench.app, two).await;
        assert_eq!(bench.selected(), ["b"]);
        assert_eq!(bench.shown(), ["a", "b", "c", "sub"]);
    }

    #[tokio::test]
    async fn one_item_renamed_twice_stays_selected_through_two_undos() {
        let mut bench = Bench::new().await;
        renamed(&bench, "/srv/a", "/srv/z");
        bench.act(Action::Refresh).await;
        bench.select(3).await;
        let newest = rename_entry(&bench, "y", "z");
        let oldest = rename_entry(&bench, "a", "y");
        let one = undo_unread(&mut bench, newest).await;
        let two = undo_unread(&mut bench, oldest).await;
        run(&mut bench.app, one).await;
        run(&mut bench.app, two).await;
        assert_eq!(bench.selected(), ["a"]);
    }

    #[tokio::test]
    async fn work_that_follows_an_undo_keeps_the_selection_on_the_item() {
        for next in ["copy", "rename", "bulk rename"] {
            let (mut bench, [newest, _]) = chained().await;
            let one = undo_unread(&mut bench, newest).await;
            assert_eq!(bench.selected(), ["b"], "{next}");
            let (two, expected) = match next {
                "copy" => {
                    let sources = vec![bench.at("/srv/a")];
                    let into = bench.at("/srv/sub");
                    let task = bench.app.submit_paste_op(ops::OpKind::Copy, sources, into);
                    drop(task);
                    let end = ops::OpEvent::Finished {
                        errors: Vec::new(),
                        omitted: 0,
                    };
                    (bench.app.update(Message::OpEvent(end)), "b")
                }
                "rename" => {
                    let _ = bench.view(dirview::Message::Action(Action::Rename));
                    let _ = bench.view(dirview::Message::RenameChanged("k".to_owned()));
                    let task = bench.view(dirview::Message::RenameSubmitted);
                    (end_work(&mut bench, task).await, "k")
                }
                _ => {
                    let moves = vec![("b".into(), "m".into())];
                    let task = bench.bulk_rename(moves);
                    // `batch.rs`: nothing with a name of the batch stays
                    // selected.
                    (end_work(&mut bench, task).await, "")
                }
            };
            run(&mut bench.app, two).await;
            run(&mut bench.app, one).await;
            let expected: Vec<_> = Some(expected)
                .filter(|e| !e.is_empty())
                .into_iter()
                .collect();
            assert_eq!(bench.selected(), expected, "{next}");
        }
    }

    #[tokio::test]
    async fn owed_renames_do_not_follow_to_another_folder() {
        let (mut bench, [newest, oldest]) = chained().await;
        let one = undo_unread(&mut bench, newest).await;
        bench.go(bench.at("/srv/sub")).await;
        bench.go(bench.dir.clone()).await;
        bench.select(2).await;
        assert_eq!(bench.selected(), ["b"]);
        bench.act(Action::MoveCursorDown).await;
        assert_eq!(bench.selected(), ["x"]);
        let two = undo_unread(&mut bench, oldest).await;
        run(&mut bench.app, one).await;
        run(&mut bench.app, two).await;
        assert_eq!(bench.selected(), ["c"]);
    }

    /// `a`, `b` and `c` were renamed to `b`, `c` and `d`, and `d` has been
    /// deleted since, so the undo can only do part of its work.
    async fn partly_undoable() -> (Bench, undo::UndoEntry) {
        let mut bench = Bench::new().await;
        renamed(&bench, "/srv/c", "/srv/d");
        renamed(&bench, "/srv/b", "/srv/c");
        renamed(&bench, "/srv/a", "/srv/b");
        bench.act(Action::Refresh).await;
        bench.server.take(Path::new("/srv/d")).expect("d");
        let entry = undo::UndoEntry::BulkRename {
            dir: bench.dir.clone(),
            moves: vec![
                ("b".into(), "a".into()),
                ("c".into(), "b".into()),
                ("d".into(), "c".into()),
            ],
        };
        (bench, entry)
    }

    #[tokio::test]
    async fn a_partly_done_undo_selects_no_file_it_may_have_renamed() {
        // Rows: sub, b, c, d.
        for row in [1, 2, 3] {
            let (mut bench, entry) = partly_undoable().await;
            bench.select(row).await;
            bench.undo(entry).await;
            assert!(bench.app.error_notice.is_showing());
            assert!(
                bench.selected().is_empty(),
                "row {row}: {:?}",
                bench.selected()
            );
            assert_eq!(bench.shown(), ["a", "b", "sub"], "row {row}");
        }
    }

    #[tokio::test]
    async fn an_open_rename_field_follows_its_file_or_closes() {
        for (row, expected) in [(1, Some("a")), (3, None)] {
            let (mut bench, entry) = partly_undoable().await;
            bench.select(row).await;
            let _ = bench.app.push_undo(entry);
            let _ = bench.view(dirview::Message::Action(Action::Rename));
            let task = bench.event(Event::UndoRequested);
            run(&mut bench.app, task).await;
            let view = bench.app.focused_view().expect("a view");
            let field = view.rename_state().map(|state| state.original.clone());
            assert_eq!(field, expected.map(Into::into), "row {row}");
        }
    }

    #[tokio::test]
    async fn a_reading_that_lands_during_the_work_drops_the_names_it_touched() {
        let (mut bench, [newest, _]) = chained().await;
        let _ = bench.app.push_undo(newest);
        let task = bench.event(Event::UndoRequested);
        let result = first(task).await;
        // The server has renamed; F5 shows it before the undo is done.
        bench.act(Action::Refresh).await;
        let task = bench.app.update(result);
        run(&mut bench.app, task).await;
        assert!(bench.selected().is_empty(), "{:?}", bench.selected());
    }

    #[tokio::test]
    async fn a_name_that_was_deleted_is_not_selected_when_it_comes_back() {
        let mut bench = Bench::new().await;
        bench.select(1).await;
        let sources = vec![bench.at("/srv/a")];
        bench.app.submit_removal(ops::OpKind::Delete, sources);
        bench.server.take(Path::new("/srv/a")).expect("a");
        let end = ops::OpEvent::Cancelled;
        let task = bench.app.update(Message::OpEvent(end));
        run(&mut bench.app, task).await;
        bench.server.put("/srv/a", false);
        bench.act(Action::Refresh).await;
        assert!(bench.selected().is_empty(), "{:?}", bench.selected());
        bench.act(Action::ExtendSelectionDown).await;
        assert!(!bench.selected().contains(&"a".to_owned()));
    }

    #[tokio::test]
    async fn a_done_bulk_rename_reads_the_folder_and_selects_none_of_its_names() {
        let mut bench = Bench::new().await;
        bench.select(1).await;
        let moves = vec![("a".into(), "b".into()), ("b".into(), "a".into())];
        let before = bench.listings();
        let task = bench.bulk_rename(moves);
        let task = end_work(&mut bench, task).await;
        run(&mut bench.app, task).await;
        // The second listing is the one after the work.
        assert!(bench.listings() > before + 1);
        assert!(bench.selected().is_empty(), "{:?}", bench.selected());
    }

    #[tokio::test]
    async fn an_older_reading_answered_last_is_ignored() {
        let mut bench = Bench::new().await;
        renamed(&bench, "/srv/a", "/srv/x");
        bench.act(Action::Refresh).await;
        let refresh = bench.view(dirview::Message::Action(Action::Refresh));
        let old = first(refresh).await;
        let entry = rename_entry(&bench, "a", "x");
        let owed = undo_unread(&mut bench, entry).await;
        // F5 again, answered before either of the others.
        bench.act(Action::Refresh).await;
        run(&mut bench.app, owed).await;
        let task = bench.app.update(old);
        run(&mut bench.app, task).await;
        assert_eq!(bench.shown(), ["a", "b", "c", "sub"]);
    }

    #[tokio::test]
    async fn an_overtaken_show_request_still_selects_its_item() {
        for listing_first in [false, true] {
            let mut bench = Bench::new().await;
            renamed(&bench, "/srv/a", "/srv/x");
            bench.act(Action::Refresh).await;
            let reveal = bench
                .app
                .update(Message::Dbus(integration::dbus::Event::Reveal(
                    bench.at("/srv/c"),
                )));
            let listing = reveal_listing(reveal).await;
            let entry = rename_entry(&bench, "a", "x");
            let owed = undo_unread(&mut bench, entry).await;
            if listing_first {
                let task = bench.app.update(listing);
                run(&mut bench.app, task).await;
                run(&mut bench.app, owed).await;
            } else {
                run(&mut bench.app, owed).await;
                let task = bench.app.update(listing);
                run(&mut bench.app, task).await;
            }
            assert_eq!(bench.selected(), ["c"], "{listing_first}");
            assert_eq!(bench.shown(), ["a", "b", "c", "sub"], "{listing_first}");
        }
    }

    #[tokio::test]
    async fn a_show_request_for_a_folder_the_work_changed_is_listed_again() {
        let mut bench = Bench::new().await;
        let reveal = bench
            .app
            .update(Message::Dbus(integration::dbus::Event::Reveal(
                bench.at("/srv/sub/a"),
            )));
        // Listed before `a` got there.
        let listing = reveal_listing(reveal).await;
        let sources = vec![bench.at("/srv/a")];
        let into = bench.at("/srv/sub");
        drop(bench.app.submit_paste_op(ops::OpKind::Move, sources, into));
        renamed(&bench, "/srv/a", "/srv/sub/a");
        let end = ops::OpEvent::Finished {
            errors: Vec::new(),
            omitted: 0,
        };
        let task = bench.app.update(Message::OpEvent(end));
        run(&mut bench.app, task).await;

        let task = bench.app.update(listing);
        run(&mut bench.app, task).await;

        assert_eq!(bench.selected(), ["a"]);
        let notice = bench
            .app
            .error_notice
            .notice()
            .map(|n| n.summary().headline.clone());
        assert_eq!(notice, None);
    }

    /// The folder listing among what a show request asks for.
    async fn reveal_listing(task: Task<Message>) -> Message {
        let mut actions = task::into_stream(task).expect("a task");
        while let Some(action) = actions.next().await {
            if let Work::Output(message) = action
                && matches!(message, Message::Explorer(_))
            {
                return message;
            }
        }
        panic!("no listing");
    }

    #[tokio::test]
    async fn an_overwritten_name_is_no_longer_selected() {
        let mut bench = Bench::new().await;
        bench.server.put("/srv/sub/a", false);
        bench.go(bench.at("/srv/sub")).await;
        bench.select(0).await;
        let sources = vec![bench.at("/srv/a")];
        let into = bench.at("/srv/sub");
        let task = bench.app.submit_paste_op(ops::OpKind::Copy, sources, into);
        drop(task);
        let (reply, _answers) = iced::futures::channel::mpsc::channel(1);
        let conflict = ops::Conflict {
            source: bench.at("/srv/a"),
            dest: bench.at("/srv/sub/a"),
        };
        deliver(
            &mut bench,
            Message::OpEvent(ops::OpEvent::Conflict { conflict, reply }),
        )
        .await;
        let end = ops::OpEvent::Finished {
            errors: Vec::new(),
            omitted: 0,
        };
        let task = bench.app.update(Message::OpEvent(end));
        run(&mut bench.app, task).await;
        assert!(bench.selected().is_empty(), "{:?}", bench.selected());
    }

    #[tokio::test]
    async fn an_undone_rename_shows_the_old_name_and_stays_selected() {
        let mut bench = Bench::new().await;
        renamed(&bench, "/srv/b", "/srv/z");
        bench.act(Action::Refresh).await;
        bench.select(3).await;
        assert_eq!(bench.selected(), ["z"]);

        let (from, to) = (bench.at("/srv/b"), bench.at("/srv/z"));
        bench.undo(undo::UndoEntry::Rename { from, to }).await;

        assert_eq!(bench.selected(), ["b"]);
        assert_eq!(bench.shown(), ["a", "b", "c", "sub"]);
    }

    #[tokio::test]
    async fn an_undone_swap_selects_neither_of_the_swapped_names() {
        let mut bench = Bench::new().await;
        // `a` and `b` have swapped names, say, and `a` is the one selected.
        bench.select(1).await;
        assert_eq!(bench.selected(), ["a"]);

        let dir = bench.dir.clone();
        let moves = vec![("a".into(), "b".into()), ("b".into(), "a".into())];
        bench.undo(undo::UndoEntry::BulkRename { dir, moves }).await;

        assert!(bench.selected().is_empty(), "{:?}", bench.selected());
    }

    #[tokio::test]
    async fn an_undone_bulk_rename_reads_the_folder_again() {
        let mut bench = Bench::new().await;
        renamed(&bench, "/srv/a", "/srv/x");
        renamed(&bench, "/srv/b", "/srv/y");
        bench.act(Action::Refresh).await;

        let dir = bench.dir.clone();
        let moves = vec![("x".into(), "a".into()), ("y".into(), "b".into())];
        bench.undo(undo::UndoEntry::BulkRename { dir, moves }).await;

        assert_eq!(bench.shown(), ["a", "b", "c", "sub"]);
    }

    #[tokio::test]
    async fn an_undone_move_reads_whichever_side_is_shown() {
        for (shown, expected) in [("/srv", vec!["a", "b", "c", "sub"]), ("/srv/sub", vec![])] {
            let mut bench = Bench::new().await;
            renamed(&bench, "/srv/a", "/srv/sub/a");
            bench.go(bench.at(shown)).await;
            let before = bench.listings();

            let pairs = [(bench.at("/srv/a"), bench.at("/srv/sub/a"))];
            bench
                .undo(undo::UndoEntry::Move(MoveRecord::of_renames(pairs)))
                .await;

            assert_eq!(bench.listings(), before + 1, "{shown}");
            assert_eq!(bench.shown(), expected, "{shown}");
        }
    }

    #[tokio::test]
    async fn an_undone_move_reads_the_folders_it_makes_again_and_takes_away() {
        // Moving `d` into `sub` made a folder there and emptied the old one.
        for (shown, expected) in [
            ("/srv", vec!["a", "b", "c", "d", "sub"]),
            ("/srv/sub", vec![]),
        ] {
            let mut bench = Bench::new().await;
            bench.server.put("/srv/sub/d", true);
            bench.server.put("/srv/sub/d/x", false);
            bench.go(bench.at(shown)).await;
            let mut record = MoveRecord::default();
            record.push(MoveStep::FolderMade {
                from: bench.at("/srv/d"),
                to: bench.at("/srv/sub/d"),
                id: None,
            });
            record.push(MoveStep::Renamed {
                from: bench.at("/srv/d/x"),
                to: bench.at("/srv/sub/d/x"),
                id: None,
            });
            record.push(MoveStep::FolderRemoved(RemovedFolder {
                at: bench.at("/srv/d"),
                mode: None,
                modified: None,
                id: None,
            }));
            record.end_item(bench.at("/srv/d"));

            bench.undo(undo::UndoEntry::Move(record)).await;

            assert_eq!(bench.shown(), expected, "{shown}");
        }
    }

    #[tokio::test]
    async fn an_undone_new_folder_and_new_file_are_gone_from_the_list() {
        for name in ["new", "new-folder"] {
            let mut bench = Bench::new().await;
            let path = format!("/srv/{name}");
            let is_dir = name == "new-folder";
            bench.server.put(&path, is_dir);
            bench.act(Action::Refresh).await;

            let created = bench.at(&path);
            let entry = if is_dir {
                undo::UndoEntry::New { created }
            } else {
                undo::UndoEntry::NewFile { created }
            };
            bench.undo(entry).await;

            assert_eq!(bench.shown(), ["a", "b", "c", "sub"], "{name}");
        }
    }

    #[tokio::test]
    async fn an_undo_that_fails_half_way_still_reads_the_folder_again() {
        let mut bench = Bench::new().await;
        renamed(&bench, "/srv/a", "/srv/sub/a");
        renamed(&bench, "/srv/b", "/srv/sub/b");
        bench.act(Action::Refresh).await;
        *bench.server.stuck.lock().expect("stuck") = Some("/srv/sub/b".into());

        let pairs = [
            (bench.at("/srv/a"), bench.at("/srv/sub/a")),
            (bench.at("/srv/b"), bench.at("/srv/sub/b")),
        ];
        bench
            .undo(undo::UndoEntry::Move(MoveRecord::of_renames(pairs)))
            .await;

        assert!(bench.app.error_notice.is_showing());
        assert_eq!(bench.shown(), ["a", "c", "sub"]);
    }

    #[tokio::test]
    async fn a_folder_the_undo_did_not_touch_is_not_read_again() {
        let mut bench = Bench::new().await;
        renamed(&bench, "/srv/a", "/srv/x");
        bench.go(bench.at("/srv/sub")).await;
        let before = bench.listings();

        let (from, to) = (bench.at("/srv/a"), bench.at("/srv/x"));
        bench.undo(undo::UndoEntry::Rename { from, to }).await;

        assert_eq!(bench.listings(), before);
    }

    #[tokio::test]
    async fn a_reading_under_way_when_the_undo_ends_is_followed_by_a_new_one() {
        let mut bench = Bench::new().await;
        renamed(&bench, "/srv/a", "/srv/x");
        bench.act(Action::Refresh).await;
        bench.select(3).await;
        // Read before the undo, delivered after it.
        let refresh = bench.view(dirview::Message::Action(Action::Refresh));
        let old = first(refresh).await;

        let (from, to) = (bench.at("/srv/a"), bench.at("/srv/x"));
        bench.undo(undo::UndoEntry::Rename { from, to }).await;
        let task = bench.app.update(old);
        run(&mut bench.app, task).await;

        assert_eq!(bench.selected(), ["a"]);
        assert_eq!(bench.shown(), ["a", "b", "c", "sub"]);
    }

    #[tokio::test]
    async fn an_open_rename_field_keeps_its_text() {
        let mut bench = Bench::new().await;
        renamed(&bench, "/srv/a", "/srv/x");
        bench.act(Action::Refresh).await;
        bench.select(3).await;
        let _ = bench.app.push_undo(undo::UndoEntry::Rename {
            from: bench.at("/srv/a"),
            to: bench.at("/srv/x"),
        });
        let _ = bench.view(dirview::Message::Action(Action::Rename));
        let _ = bench.view(dirview::Message::RenameChanged("typed".to_owned()));

        let task = bench.event(Event::UndoRequested);
        run(&mut bench.app, task).await;

        let view = bench.app.focused_view().expect("a view");
        let field = view.rename_state().expect("the field");
        assert_eq!(field.buffer, "typed");
        assert_eq!(field.original, "a");
        assert_eq!(bench.selected(), ["a"]);
    }

    #[tokio::test]
    async fn a_finished_or_cancelled_operation_reads_the_folder_again() {
        for cancelled in [false, true] {
            let mut bench = Bench::new().await;
            let sources = vec![bench.at("/srv/a")];
            let into = bench.at("/srv/sub");
            let task = bench.app.submit_paste_op(ops::OpKind::Move, sources, into);
            run(&mut bench.app, task).await;
            // Whatever the engine got done before it ended.
            renamed(&bench, "/srv/a", "/srv/sub/a");
            let end = if cancelled {
                ops::OpEvent::Cancelled
            } else {
                ops::OpEvent::Finished {
                    errors: Vec::new(),
                    omitted: 0,
                }
            };

            let task = bench.app.update(Message::OpEvent(end));
            run(&mut bench.app, task).await;

            assert_eq!(bench.shown(), ["b", "c", "sub"], "cancelled: {cancelled}");
        }
    }

    #[tokio::test]
    async fn a_watched_folder_is_left_to_its_watcher() {
        let scratch =
            std::env::temp_dir().join(format!("skidbladnir-reread-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).expect("scratch folder");
        std::fs::write(scratch.join("z"), b"").expect("a file");
        let mut bench = Bench::new().await;
        bench.go(Location::local(&scratch)).await;
        let before = bench.app.readings();

        let from = Location::local(scratch.join("a"));
        let to = Location::local(scratch.join("z"));
        bench.undo(undo::UndoEntry::Rename { from, to }).await;

        let undone = scratch.join("a").exists();
        let _ = std::fs::remove_dir_all(&scratch);
        assert!(undone);
        assert_eq!(bench.app.readings(), before);
    }

    #[tokio::test]
    async fn a_failed_rename_reads_the_folder_again() {
        let mut bench = Bench::new().await;
        bench.select(1).await;
        let _ = bench.view(dirview::Message::Action(Action::Rename));
        let _ = bench.view(dirview::Message::RenameChanged("z".to_owned()));
        // Someone else moved it first.
        renamed(&bench, "/srv/a", "/srv/y");

        let task = bench.view(dirview::Message::RenameSubmitted);
        run(&mut bench.app, task).await;

        assert_eq!(bench.shown(), ["b", "c", "sub", "y"]);
    }

    #[tokio::test]
    async fn a_new_item_reads_the_folder_once_and_a_done_rename_not_at_all() {
        for (action, reads) in [(Action::NewFolder, 1), (Action::Rename, 0)] {
            let mut bench = Bench::new().await;
            bench.select(1).await;
            let before = bench.listings();

            let task = if action == Action::Rename {
                let _ = bench.view(dirview::Message::Action(action));
                let _ = bench.view(dirview::Message::RenameChanged("z".to_owned()));
                bench.view(dirview::Message::RenameSubmitted)
            } else {
                bench.view(dirview::Message::Action(action))
            };
            run(&mut bench.app, task).await;

            assert_eq!(bench.listings(), before + reads, "{action:?}");
        }
    }

    /// Presses Refresh and hands back the answer, not yet delivered.
    async fn asked(bench: &mut Bench) -> Message {
        let task = bench.view(dirview::Message::Action(Action::Refresh));
        first(task).await
    }

    async fn deliver(bench: &mut Bench, message: Message) {
        let task = bench.app.update(message);
        run(&mut bench.app, task).await;
    }

    #[tokio::test]
    async fn a_click_after_a_reading_during_the_work_does_not_move_to_another_file() {
        let mut bench = Bench::new().await;
        renamed(&bench, "/srv/a", "/srv/x");
        bench.act(Action::Refresh).await;
        let _ = bench.app.push_undo(rename_entry(&bench, "a", "x"));
        let task = bench.event(Event::UndoRequested);
        let result = first(task).await;
        // The undo is done on the server, and another program has made a new
        // `x` since. F5 shows both before the result is handled.
        bench.server.put("/srv/x", false);
        bench.act(Action::Refresh).await;
        // Rows: sub, a, b, c, x.
        bench.select(4).await;
        assert_eq!(bench.selected(), ["x"]);
        deliver(&mut bench, result).await;
        assert!(bench.selected().is_empty(), "{:?}", bench.selected());
    }

    /// Shows `shown`, asks for `/srv/sub/a` before `a` is moved there, and
    /// delivers that listing after the Move.
    async fn shown_item_moved_in_meanwhile(bench: &mut Bench, shown: Location) {
        bench.go(shown).await;
        let reveal = bench
            .app
            .update(Message::Dbus(integration::dbus::Event::Reveal(
                bench.at("/srv/sub/a"),
            )));
        let listing = reveal_listing(reveal).await;
        let sources = vec![bench.at("/srv/a")];
        let into = bench.at("/srv/sub");
        drop(bench.app.submit_paste_op(ops::OpKind::Move, sources, into));
        renamed(bench, "/srv/a", "/srv/sub/a");
        let end = ops::OpEvent::Finished {
            errors: Vec::new(),
            omitted: 0,
        };
        deliver(bench, Message::OpEvent(end)).await;
        deliver(bench, listing).await;

        assert_eq!(bench.selected(), ["a"]);
        assert!(!bench.app.error_notice.is_showing());
    }

    #[tokio::test]
    async fn a_show_request_is_listed_again_while_an_untouched_folder_is_shown() {
        let mut bench = Bench::new().await;
        bench.server.put("/srv/other", true);
        let other = bench.at("/srv/other");
        shown_item_moved_in_meanwhile(&mut bench, other).await;
    }

    #[tokio::test]
    async fn a_show_request_is_listed_again_while_a_watched_folder_is_shown() {
        let scratch =
            std::env::temp_dir().join(format!("skidbladnir-reread-shown-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).expect("scratch folder");
        let mut bench = Bench::new().await;
        shown_item_moved_in_meanwhile(&mut bench, Location::local(&scratch)).await;
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[tokio::test]
    async fn a_listing_from_before_a_rename_does_not_bring_the_old_name_back() {
        // How many of the two answers land before the rename ends.
        for early in [0, 1, 2] {
            let mut bench = Bench::new().await;
            bench.select(1).await;
            let mut answers = vec![asked(&mut bench).await, asked(&mut bench).await];
            let _ = bench.view(dirview::Message::Action(Action::Rename));
            let _ = bench.view(dirview::Message::RenameChanged("x".to_owned()));
            let task = bench.view(dirview::Message::RenameSubmitted);
            let late = answers.split_off(early);
            for answer in answers {
                deliver(&mut bench, answer).await;
            }
            run(&mut bench.app, task).await;
            for answer in late {
                deliver(&mut bench, answer).await;
            }
            assert_eq!(bench.shown(), ["b", "c", "sub", "x"], "{early}");
        }
    }

    #[tokio::test]
    async fn an_old_answer_during_a_second_rename_does_not_bring_the_first_old_name_back() {
        let mut bench = Bench::new().await;
        bench.select(1).await;
        let old = asked(&mut bench).await;
        let _ = bench.view(dirview::Message::Action(Action::Rename));
        let _ = bench.view(dirview::Message::RenameChanged("x".to_owned()));
        let task = bench.view(dirview::Message::RenameSubmitted);
        // The reading that the end of the rename asks for is not answered
        // yet when the next one starts.
        let reading = end_work(&mut bench, task).await;
        // Rows: sub, b, c, x. Rename `b`.
        bench.act(Action::MoveCursorHome).await;
        bench.act(Action::MoveCursorDown).await;
        let _ = bench.view(dirview::Message::Action(Action::Rename));
        let _ = bench.view(dirview::Message::RenameChanged("y".to_owned()));
        let second = bench.view(dirview::Message::RenameSubmitted);
        deliver(&mut bench, old).await;
        assert_eq!(bench.shown(), ["b", "c", "sub", "x"]);
        run(&mut bench.app, reading).await;
        run(&mut bench.app, second).await;
        assert_eq!(bench.shown(), ["c", "sub", "x", "y"]);
    }

    #[tokio::test]
    async fn a_passed_reading_from_before_a_rename_stays_ignored_during_the_next_one() {
        let mut bench = Bench::new().await;
        bench.select(1).await;
        let passed = asked(&mut bench).await;
        bench.act(Action::Refresh).await;
        let _ = bench.view(dirview::Message::Action(Action::Rename));
        let _ = bench.view(dirview::Message::RenameChanged("x".to_owned()));
        let task = bench.view(dirview::Message::RenameSubmitted);
        run(&mut bench.app, task).await;
        bench.act(Action::MoveCursorHome).await;
        bench.act(Action::MoveCursorDown).await;
        let _ = bench.view(dirview::Message::Action(Action::Rename));
        let _ = bench.view(dirview::Message::RenameChanged("y".to_owned()));
        let _second = bench.view(dirview::Message::RenameSubmitted);
        deliver(&mut bench, passed).await;
        assert_eq!(bench.shown(), ["b", "c", "sub", "x"]);
    }

    #[tokio::test]
    async fn a_rename_reads_again_what_the_readings_around_it_should_have_shown() {
        // Both answers land during the rename, the older one last; or the
        // newer one is still on the way when the rename ends.
        for older_last in [true, false] {
            let mut bench = Bench::new().await;
            bench.select(1).await;
            let older = asked(&mut bench).await;
            bench.server.put("/srv/new", false);
            let newer = asked(&mut bench).await;
            let _ = bench.view(dirview::Message::Action(Action::Rename));
            let _ = bench.view(dirview::Message::RenameChanged("x".to_owned()));
            let task = bench.view(dirview::Message::RenameSubmitted);
            let late = if older_last {
                deliver(&mut bench, newer).await;
                deliver(&mut bench, older).await;
                None
            } else {
                deliver(&mut bench, older).await;
                Some(newer)
            };
            run(&mut bench.app, task).await;
            if let Some(late) = late {
                deliver(&mut bench, late).await;
            }
            assert_eq!(bench.shown(), ["b", "c", "new", "sub", "x"], "{older_last}");
        }
    }

    #[tokio::test]
    async fn an_older_reading_does_not_replace_the_rows_of_a_show_request() {
        let mut bench = Bench::new().await;
        let old = asked(&mut bench).await;
        bench.server.put("/srv/new", false);
        let reveal = bench
            .app
            .update(Message::Dbus(integration::dbus::Event::Reveal(
                bench.at("/srv/new"),
            )));
        let listing = reveal_listing(reveal).await;
        deliver(&mut bench, listing).await;
        deliver(&mut bench, old).await;
        assert_eq!(bench.selected(), ["new"]);
    }

    #[tokio::test]
    async fn an_undo_that_hides_the_file_closes_its_rename_field() {
        let mut bench = Bench::new().await;
        renamed(&bench, "/srv/a", "/srv/x");
        bench.server.put("/srv/x", false);
        bench.act(Action::Refresh).await;
        bench.select(3).await;
        let _ = bench.app.push_undo(rename_entry(&bench, ".a", "x"));
        let _ = bench.view(dirview::Message::Action(Action::Rename));
        let task = bench.event(Event::UndoRequested);
        let _ = end_work(&mut bench, task).await;
        let view = bench.app.focused_view().expect("a view");
        assert!(view.rename_state().is_none());
    }

    /// An undo, or a reading after other work, can move the row of an open
    /// rename field. Its focus has to come along.
    #[tokio::test]
    async fn typing_goes_on_when_an_undo_or_a_reading_moves_the_field() {
        for moved_by in ["an undo", "a reading"] {
            let mut bench = Bench::new().await;
            bench.select(1).await;
            let _ = bench.app.push_undo(rename_entry(&bench, "z", "a"));
            let _ = bench.view(dirview::Message::Action(Action::Rename));
            let _ = bench.view(dirview::Message::RenameChanged("typed".to_owned()));
            let work = (moved_by == "an undo").then(|| bench.app.start_undo());
            let result = match work {
                Some(work) => first(work).await,
                None => {
                    bench.server.put("/srv/0", true);
                    asked(&mut bench).await
                }
            };
            let app = std::mem::replace(&mut bench.app, new_app());
            let mut screen = Screen::new(app, 1100.0, 720.0);
            screen.run(iced::widget::operation::focus(dirview::RENAME_INPUT_ID));
            assert!(screen.focused_field().is_some(), "{moved_by}: before");
            screen.update(result);
            assert!(screen.focused_field().is_some(), "{moved_by}: after");
        }
    }

    /// A copy of a server's file is kept in a cache folder, which in a test
    /// is never the person's.
    #[tokio::test]
    async fn a_downloaded_copy_is_kept_in_the_folder_the_app_was_given() {
        let mut bench = Bench::new().await;
        let base =
            std::env::temp_dir().join(format!("skidbladnir-copy-root-{}", std::process::id()));
        // The folder and its parent are the app's own, so both must be private.
        let root = base.join("open");
        bench.app.open_copy_root = Some(root.clone());
        let remote = vec![bench.at("/srv/a")];
        let launch = crate::app::remote_open::Launch::With("viewer.desktop".to_owned());
        let (_, task) = bench.app.divert_remote(remote, launch);
        // The empty place for the copy is made; the download is not started.
        let _ = first(task).await;
        let made = std::fs::read_dir(&root).map(|entries| entries.count());
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(made.ok(), Some(1));
    }
}
