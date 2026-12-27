//! One rule for every end of file work: each open folder that the work could
//! have changed, and whose backend can't report changes, is read again.
//!
//! What the work may change is noted when it starts, so it is read again
//! however it ends: done, failed half-way or cancelled. A watched folder is
//! left to its watcher.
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

use skidbladnir::core::fs::{ops, undo};
use skidbladnir::core::vfs::{Caps, Location};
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
    /// `(name now, name afterwards)` of items an undo gives a name back, so
    /// that the selection can go with them.
    renamed: Vec<(Location, Location)>,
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

    /// An operation of the ops engine.
    pub(super) fn by_op(request: &ops::OpRequest) -> Changed {
        let sources = request.sources.iter();
        let arrivals = sources
            .clone()
            .filter_map(|source| Some(request.dest_dir.join(source.path.file_name()?)));
        match request.kind {
            ops::OpKind::Copy => Changed {
                folders: vec![request.dest_dir.clone()],
                items: arrivals.collect(),
                ..Changed::default()
            },
            ops::OpKind::Move => Changed {
                folders: vec![request.dest_dir.clone()],
                items: arrivals.chain(sources.cloned()).collect(),
                ..Changed::default()
            },
            ops::OpKind::Trash | ops::OpKind::Delete => Changed::items(sources.cloned()),
        }
    }

    /// The undo of `entry`.
    pub(super) fn by_undo(entry: &undo::UndoEntry) -> Changed {
        let renamed: Vec<(Location, Location)> = match entry {
            undo::UndoEntry::Move { pairs } => pairs
                .iter()
                .map(|(from, to)| (to.clone(), from.clone()))
                .collect(),
            undo::UndoEntry::Rename { from, to } => vec![(to.clone(), from.clone())],
            undo::UndoEntry::BulkRename { dir, moves } => moves
                .iter()
                .map(|(current, original)| (dir.join(current), dir.join(original)))
                .collect(),
            undo::UndoEntry::Trash { original, .. } => {
                return Changed::items([original.clone()]);
            }
            undo::UndoEntry::New { created } | undo::UndoEntry::NewFile { created } => {
                return Changed::items([created.clone()]);
            }
        };
        let items = renamed
            .iter()
            .flat_map(|(now, back)| [now.clone(), back.clone()])
            .collect();
        Changed {
            items,
            renamed,
            ..Changed::default()
        }
    }

    /// The undo failed, so nothing says which items got their name back.
    pub(super) fn forget_renames(&mut self) {
        self.renamed.clear();
    }

    /// View `id` has changed its rows of `folder` itself.
    pub(super) fn applied_by(&mut self, id: ViewId, folder: Location) {
        self.applied = Some((id, folder));
    }

    fn affects(&self, shown: &Location) -> bool {
        self.folders.contains(shown)
            || self.items.iter().any(|item| {
                item.parent().as_ref() == Some(shown)
                    || (item.scheme == shown.scheme
                        && item.authority == shown.authority
                        && shown.path.starts_with(&item.path))
            })
    }

    /// The renames that happen within `shown`, as names.
    fn renamed_in(&self, shown: &Location) -> Vec<(OsString, OsString)> {
        let name = |location: &Location| {
            (location.parent().as_ref() == Some(shown))
                .then(|| location.path.file_name().map(OsString::from))
                .flatten()
        };
        self.renamed
            .iter()
            .filter_map(|(now, back)| Some((name(now)?, name(back)?)))
            .collect()
    }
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
        let affected: Vec<ViewId> = self
            .views
            .iter()
            .filter(|(id, view)| {
                changed.affects(view.location())
                    && !view.caps().contains(Caps::WATCH)
                    && changed
                        .applied
                        .as_ref()
                        .is_none_or(|(by, dir)| by != id || dir != view.location())
                    && explorer::find(before, *id).is_none_or(|n| *n == view.readings())
            })
            .map(|(id, _)| *id)
            .collect();
        let mut tasks = Vec::new();
        for id in affected {
            if let Some(view) = explorer::find_mut(&mut self.views, id) {
                let renamed = changed.renamed_in(view.location());
                tasks.push(directory_task(id, view.read_again(renamed)));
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

    use super::super::{App, Message, directory_message};
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::core::fs::{ops, undo};
    use skidbladnir::core::vfs::{
        Backend, Caps, DirEvent, Location, ReadStream, VfsError, WriteSink,
    };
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
            let app = App::new(
                config::Config::parse("").expect("valid TOML"),
                cli::Cli::default(),
                core::state::Store::default(),
            )
            .0;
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
            self.app.push_undo(entry);
            let task = self.event(Event::UndoRequested);
            run(&mut self.app, task).await;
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
    async fn an_undone_swap_keeps_the_same_item_selected() {
        let mut bench = Bench::new().await;
        // `a` and `b` have swapped names, say, and `a` is the one selected.
        bench.select(1).await;
        assert_eq!(bench.selected(), ["a"]);

        let dir = bench.dir.clone();
        let moves = vec![("a".into(), "b".into()), ("b".into(), "a".into())];
        bench.undo(undo::UndoEntry::BulkRename { dir, moves }).await;

        assert_eq!(bench.selected(), ["b"]);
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

            let pairs = vec![(bench.at("/srv/a"), bench.at("/srv/sub/a"))];
            bench.undo(undo::UndoEntry::Move { pairs }).await;

            assert_eq!(bench.listings(), before + 1, "{shown}");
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

        let pairs = vec![
            (bench.at("/srv/a"), bench.at("/srv/sub/a")),
            (bench.at("/srv/b"), bench.at("/srv/sub/b")),
        ];
        bench.undo(undo::UndoEntry::Move { pairs }).await;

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
        bench.app.push_undo(undo::UndoEntry::Rename {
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
}
