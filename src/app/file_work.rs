//! One question for everything that changes files: is file work already
//! running? ([`App::file_work_busy`])
//!
//! Only one thing may change files at a time. Two at once could pick the
//! same temporary names, or swap names so that a delete removes another file
//! than the one it asked about. Copies, moves, removals and downloads run on
//! the ops engine and are known by `App::active_op`. The rest (undo, restore,
//! Empty Trash, bulk rename, inline rename, New Folder, New File) are plain
//! `Task`s, tracked here.
//!
//! There is no "running" flag to clear, because a flag that one outcome
//! forgets to clear would block the window for ever. Instead the running task
//! owns a [`Held`], and the work counts as running for as long as any `Held`
//! exists. [`App::hold`] puts it into the task; the task's result carries it
//! back inside [`Message::FileWorkEnded`]; it is dropped once that result has
//! been dealt with. Rust drops it on every other way out too: the task
//! panics, is thrown away, or its view has closed.
//!
//! Reading (listings, thumbnails, the clipboard, looking at a file before
//! downloading it) is never held and never refused.

use std::sync::Arc;

use iced::Task;

use skidbladnir::core::failure::{Failure, Operation};
use skidbladnir::core::fs::create::NewKind;
use skidbladnir::core::vfs::{Location, VfsError};
use skidbladnir::tr;
use skidbladnir::ui::dirview;
use skidbladnir::ui::explorer::{self, ViewId};
use skidbladnir::ui::trashview;

use super::reread::Changed;
use super::{App, Message, directory_task, trash_task};

/// Proof that file work is running; see the module docs. Cloning it (iced
/// messages must be `Clone`) keeps the work counted until every copy is gone.
#[derive(Debug, Clone)]
pub(crate) struct Held {
    #[allow(dead_code)]
    token: Arc<()>,
    /// What to read again when the work ends (`reread.rs`).
    changed: Arc<Changed>,
}

/// `App`'s side of the tracking.
#[derive(Debug, Default)]
pub(super) struct FileWork {
    /// Every [`Held`] is a clone of this `Arc`, so its reference count says
    /// whether one still exists.
    token: Arc<()>,
    /// How many times something that changes files has started.
    started: u64,
    /// `started` when the permanent-delete question opened.
    pub(super) delete_asked_at: u64,
    /// `started` when Empty Trash was last asked for, which opens its "really
    /// empty?" strip.
    empty_asked_at: u64,
}

impl FileWork {
    /// Something that changes files is starting.
    pub(super) fn note_start(&mut self) {
        self.started = self.started.wrapping_add(1);
    }

    /// Compared with a later value, says whether files may have been changed
    /// since: work that started and ended while a question was open leaves
    /// nothing running to notice.
    pub(super) fn started(&self) -> u64 {
        self.started
    }

    fn is_running(&self) -> bool {
        Arc::strong_count(&self.token) > 1
    }
}

/// Why new file work is refused while other work runs.
pub(super) fn busy() -> VfsError {
    VfsError::Other {
        message: tr!("error-op-busy"),
    }
}

impl App {
    /// Whether something that changes files is running, so anything else that
    /// does has to be refused. Every such request asks this, and only this.
    pub(super) fn file_work_busy(&self) -> bool {
        self.active_op.is_some() || self.file_work.is_running()
    }

    /// Something that changes files is starting.
    pub(super) fn note_work_start(&mut self) {
        self.file_work.note_start();
        for (_, view) in &mut self.views {
            view.note_work_start();
        }
    }

    /// Counts `task` as file work until its result has been handled. For
    /// tasks with one result, which is what `Task::perform` makes.
    pub(super) fn hold(&mut self, task: Task<Message>) -> Task<Message> {
        self.hold_changing(Changed::default(), task)
    }

    /// [`Self::hold`] for work after which `changed` is read again.
    pub(super) fn hold_changing(&mut self, changed: Changed, task: Task<Message>) -> Task<Message> {
        if task.units() == 0 {
            return task;
        }
        self.note_work_start();
        // The closure owns the `Held` and iced keeps the closure inside the
        // task. `take` moves it into the first (only) result.
        let mut held = Some(Held {
            token: self.file_work.token.clone(),
            changed: Arc::new(changed),
        });
        task.map(move |message| match held.take() {
            Some(held) => Message::FileWorkEnded(held, Box::new(message)),
            None => message,
        })
    }

    /// `Message::FileWorkEnded`: deals with the result, then lets go.
    pub(super) fn handle_file_work_ended(&mut self, held: Held, result: Message) -> Task<Message> {
        let mut changed = Changed::clone(&held.changed);
        match &result {
            Message::UndoFinished(_, applied) => changed.renamed_to(applied.renamed.clone()),
            Message::BulkRenameDone(_, dir, report) => changed.renamed_to(
                report
                    .moved
                    .iter()
                    .map(|(now, before)| (dir.join(before), dir.join(now))),
            ),
            Message::Explorer(explorer::Message::Directory(
                id,
                dirview::Message::RenameResult(sent, Ok(())),
            )) => changed.applied_by(*id, sent.folder().clone()),
            _ => {}
        }
        let before = self.readings();
        let task = self.dispatch(result);
        drop(held);
        Task::batch([task, self.read_again(&changed, &before)])
    }

    /// The worded notice for a request on `locations` turned down by
    /// [`Self::file_work_busy`].
    pub(super) fn refuse_busy(&mut self, operation: Operation, locations: &[Location]) {
        let failures = locations
            .iter()
            .map(|location| Failure::at(location, busy()))
            .collect();
        self.report_refusal(operation, failures);
    }

    /// `Event::CreateRequested`: New Folder or New File in view `id`.
    pub(super) fn start_create(&mut self, id: ViewId, kind: NewKind) -> Task<Message> {
        let busy_now = self.file_work_busy();
        let Some(view) = explorer::find_mut(&mut self.views, id) else {
            return Task::none();
        };
        if busy_now {
            let name = match kind {
                NewKind::Folder => tr!("dirview-new-folder-name"),
                NewKind::File => tr!("dirview-new-file-name"),
            };
            let failure = Failure::new(name, busy()).into_folder(view.location());
            self.report_refusal(Operation::Create, vec![failure]);
            return Task::none();
        }
        let changed = Changed::folder(view.location().clone());
        let task = directory_task(id, view.create_new(kind));
        self.hold_changing(changed, task)
    }

    /// `Event::RenameRequested`: the name typed in view `id`'s rename field.
    /// Refused, the field stays open with the name in it.
    pub(super) fn start_rename(&mut self, id: ViewId) -> Task<Message> {
        let busy_now = self.file_work_busy();
        let Some(view) = explorer::find_mut(&mut self.views, id) else {
            return Task::none();
        };
        if busy_now {
            let name = view.rename_state().map(|state| state.original.clone());
            let failure = Failure::new(name.unwrap_or_default(), busy());
            self.report_refusal(Operation::Rename, vec![failure]);
            return Task::none();
        }
        let task = directory_task(id, view.submit_rename());
        let sent = view.rename_state().and_then(|state| state.sent.as_ref());
        let changed = sent.map_or_else(Changed::default, |sent| Changed::items(sent.locations()));
        self.hold_changing(changed, task)
    }

    /// `Message::Trash`: the trash browser's own messages. Restore and Empty
    /// Trash change files; the rest only reads or answers.
    pub(super) fn handle_trash_message(&mut self, message: trashview::Message) -> Task<Message> {
        self.report_trash_failure(&message);
        let Some((operation, name)) = self.trash_view.file_work(&message) else {
            return trash_task(self.trash_view.update(message));
        };
        if self.file_work_busy() {
            // The browser never sees the request, so its "really empty?"
            // strip stays open for another try.
            self.report_refusal(operation, vec![Failure::new(name, busy())]);
            return Task::none();
        }
        let started = self.file_work.started();
        match message {
            trashview::Message::EmptyRequested => self.file_work.empty_asked_at = started,
            // Work that ended while the strip was open can have put a file
            // into the trash that the list does not show. The strip closes,
            // the list is read again, and the person can look and ask again.
            trashview::Message::EmptyConfirmClicked if started != self.file_work.empty_asked_at => {
                let changed = VfsError::Other {
                    message: tr!("trash-files-changed"),
                };
                self.report_refusal(operation, vec![Failure::new(name, changed)]);
                let close = self
                    .trash_view
                    .update(trashview::Message::EmptyCancelClicked);
                return trash_task(Task::batch([close, self.trash_view.load()]));
            }
            _ => {}
        }
        let task = trash_task(self.trash_view.update(message));
        self.hold(task)
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::sync::Arc;

    use iced::futures::{FutureExt, StreamExt, future};
    use iced::{Rectangle, Task};
    use iced_test::runtime::{Action as Work, task};

    use super::super::test_support::{Screen, other_work};
    use super::super::{App, Message, directory_message};
    use crate::test_dir::TestDir;
    use skidbladnir::core::clipboard_interop::ForeignClipboard;
    use skidbladnir::core::failure::Operation;
    use skidbladnir::core::fs::create::NewKind;
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::core::fs::{ops, trash, undo};
    use skidbladnir::core::vfs::{
        Backend, Caps, DirEvent, Location, ReadStream, VfsError, WriteOptions, WriteSink,
    };
    use skidbladnir::keymap::Action;
    use skidbladnir::ui::dialogs::{bulk_rename, confirm_delete, undo_toast};
    use skidbladnir::ui::dirview::{self, BulkRenameRequest, DeleteMode, Event, menu};
    use skidbladnir::ui::trashview::{Message as Trash, TrashView};
    use skidbladnir::ui::{explorer, sidebar};
    use skidbladnir::{cli, config, core};
    use std::path::PathBuf;

    mod renames;

    /// How a change on [`SlowServer`] ends once it is let through.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Ending {
        Success,
        Failure,
        Panic,
    }

    /// A server holding the files `a`, `b` and `c`. It answers questions at
    /// once and holds every change back until `gate` has a permit.
    struct SlowServer {
        gate: Arc<tokio::sync::Semaphore>,
        ending: Ending,
    }

    impl SlowServer {
        async fn change(&self) -> Result<(), VfsError> {
            let _permit = self.gate.acquire().await;
            match self.ending {
                Ending::Success => Ok(()),
                Ending::Failure => Err(VfsError::PermissionDenied {
                    location: "the server".to_owned(),
                }),
                Ending::Panic => panic!("this test's server panics on purpose"),
            }
        }
    }

    fn file(name: &str) -> FileEntry {
        FileEntry {
            name: name.into(),
            kind: EntryKind::File,
            size: 1,
            modified: None,
            is_symlink: false,
            mode: None,
        }
    }

    fn files() -> Vec<FileEntry> {
        ["a", "b", "c"].map(file).into()
    }

    #[async_trait::async_trait]
    impl Backend for SlowServer {
        fn scheme(&self) -> &'static str {
            "sftp"
        }
        fn caps(&self) -> Caps {
            Caps::RENAME_IN_PLACE
        }
        async fn list(&self, _: &Location) -> Result<Vec<FileEntry>, VfsError> {
            Ok(files())
        }
        async fn metadata(&self, location: &Location) -> Result<FileEntry, VfsError> {
            // The three files are in the folder `/srv` and nowhere else.
            if location.path == std::path::Path::new("/srv") {
                return Ok(FileEntry {
                    kind: EntryKind::Directory,
                    ..file("srv")
                });
            }
            let name = location
                .path
                .file_name()
                .filter(|_| location.path.parent() == Some("/srv".as_ref()));
            files()
                .into_iter()
                .find(|entry| Some(entry.name.as_os_str()) == name)
                .ok_or_else(|| VfsError::NotFound {
                    location: location.to_string(),
                })
        }
        async fn read(&self, _: &Location) -> Result<ReadStream, VfsError> {
            Ok(iced::futures::stream::empty().boxed())
        }
        async fn write(&self, _: &Location) -> Result<WriteSink, VfsError> {
            self.change().await?;
            Ok(Box::pin(iced::futures::sink::unfold((), |(), _| {
                future::ready(Ok(()))
            })))
        }
        async fn write_with(
            &self,
            location: &Location,
            _: WriteOptions,
        ) -> Result<WriteSink, VfsError> {
            self.write(location).await
        }
        async fn mkdir(&self, _: &Location) -> Result<(), VfsError> {
            self.change().await
        }
        async fn rename(&self, _: &Location, _: &Location) -> Result<(), VfsError> {
            self.change().await
        }
        async fn rename_noreplace(&self, _: &Location, _: &Location) -> Result<(), VfsError> {
            self.change().await
        }
        async fn remove(&self, _: &Location) -> Result<(), VfsError> {
            self.change().await
        }
        async fn set_times(
            &self,
            _: &Location,
            _: Option<std::time::SystemTime>,
            _: Option<std::time::SystemTime>,
        ) -> Result<(), VfsError> {
            Ok(())
        }
        fn watch(
            &self,
            _: &Location,
        ) -> Option<iced::futures::stream::BoxStream<'static, DirEvent>> {
            None
        }
    }

    /// An app looking at a folder on a [`SlowServer`], with everything a
    /// refusal could lose: a cut file on the clipboard, an undo entry, a
    /// selected file, and a new name typed into its rename field.
    struct Bench {
        app: App,
        dir: Location,
        gate: Arc<tokio::sync::Semaphore>,
        /// Holds an injected trash; removed on drop.
        scratch: TestDir,
        /// The item in that trash.
        thrown_away: trash::TrashId,
    }

    /// Moves `path` into the trash at `root` (never the real one).
    fn throw_away(path: &std::path::Path, root: &std::path::Path) -> trash::TrashId {
        let request = ops::OpRequest::removal(
            ops::OpIdSource::default().alloc(),
            ops::OpKind::Trash,
            vec![Location::local(path)],
        )
        .with_trash_root(root.to_owned());
        // A thread of its own, because some callers are already inside a
        // runtime, which can't start another one.
        let events: Vec<ops::OpEvent> = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime")
                .block_on(async { ops::run(&request).collect().await })
        })
        .join()
        .expect("the trash operation ran");
        events
            .into_iter()
            .find_map(|event| match event {
                ops::OpEvent::Trashed { id, .. } => Some(id),
                _ => None,
            })
            .expect("the file is in the trash")
    }

    fn new_app(contents: &str) -> App {
        App::new(
            config::Config::parse(contents).expect("valid TOML"),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0
    }

    impl Bench {
        fn new(ending: Ending) -> Bench {
            Self::with_config(ending, "")
        }

        fn with_config(ending: Ending, contents: &str) -> Bench {
            // The pool of servers is shared by the whole test process, so
            // each bench has a server name of its own.
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let app = new_app(contents);
            let dir = Location::parse(&format!("sftp://bench{n}.invalid/srv"));
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let server = SlowServer {
                gate: gate.clone(),
                ending,
            };
            app.remote.register(&dir, Arc::new(server));

            let scratch = TestDir::new("file-work");
            let thrown_away = scratch.join("thrown away");
            std::fs::write(&thrown_away, b"kept").expect("a file");
            let id = throw_away(&thrown_away, &scratch.join("Trash"));

            let mut bench = Bench {
                app,
                dir,
                gate,
                scratch,
                thrown_away: id.clone(),
            };
            let _ = bench.view(dirview::Message::TargetResolved(
                bench.dir.clone(),
                None,
                Ok(files()),
            ));
            let _ = bench.view(dirview::Message::Action(Action::MoveCursorDown));
            let _ = bench.view(dirview::Message::Action(Action::Rename));
            let _ = bench.view(dirview::Message::RenameChanged("typed".to_owned()));
            for name in ["older", "newer"] {
                let _ = bench.app.push_undo(undo::UndoEntry::Rename {
                    from: bench.dir.join(name),
                    to: bench.dir.join("a"),
                });
            }
            bench.app.clipboard.set_cut(vec![bench.dir.join("b")]);
            let _ = bench.app.update(Message::Trash(Trash::Loaded(Ok(vec![
                trash::TrashedItem {
                    id,
                    original_path: thrown_away,
                    deletion_date: "2026-01-01T00:00:00".to_owned(),
                    kind: EntryKind::File,
                    size: 4,
                    is_symlink: false,
                },
            ]))));
            assert!(!bench.app.file_work_busy());
            bench
        }

        fn view(&mut self, message: dirview::Message) -> Task<Message> {
            let id = self.app.focused;
            self.app.update(directory_message((id, message)))
        }

        fn event(&mut self, event: Event) -> Task<Message> {
            self.app.handle_directory_event(self.app.focused, event)
        }

        fn bulk_request(&self) -> BulkRenameRequest {
            BulkRenameRequest {
                dir: self.dir.clone(),
                selected: vec!["a".into(), "b".into()],
                others: vec!["c".into()],
            }
        }

        /// Opens the bulk-rename dialog and types a pattern.
        fn open_bulk_rename(&mut self) {
            let request = self.bulk_request();
            let _ = self.event(Event::BulkRenameRequested(request));
            for message in [
                bulk_rename::Message::ModeSelected(bulk_rename::Mode::Numbering),
                bulk_rename::Message::PatternChanged("new {n}".to_owned()),
            ] {
                let _ = self.app.update(Message::BulkRename(message));
            }
            assert!(self.app.pending_bulk_rename.is_some());
        }

        /// What a refusal must leave alone.
        fn kept(&self) -> String {
            let view = self.app.focused_view().expect("a view");
            format!(
                "clipboard {:?} {:?}, undo {:?}, selected {:?}, typed {:?}, op {:?}, dialog {}, question {}",
                self.app.clipboard.op(),
                self.app.clipboard.locations(),
                self.app.undo_stack.peek_label(),
                view.selected_entries(),
                view.rename_state().map(|state| state.buffer.clone()),
                self.app.active_op.as_ref().map(|request| request.id),
                self.app.pending_bulk_rename.is_some(),
                self.app.pending_delete.is_some(),
            )
        }

        /// Passes on what the engine reports for the running operation, as
        /// the app's subscription does.
        async fn run_op(&mut self) {
            let request = self.app.active_op.clone().expect("an operation");
            let mut events = pin!(ops::run(&request));
            while let Some(event) = events.next().await {
                let _ = self.app.update(Message::OpEvent(event));
            }
        }
    }

    /// The first message `task` produces. The work that message then asks
    /// for is up to the caller.
    async fn result(task: Task<Message>) -> Option<Message> {
        let mut actions = task::into_stream(task)?;
        while let Some(action) = actions.next().await {
            if let Work::Output(message) = action {
                return Some(message);
            }
        }
        None
    }

    type Start = fn(&mut Bench) -> Task<Message>;

    const UNDO: Start = |bench| bench.event(Event::UndoRequested);
    const RENAME: Start = |bench| bench.view(dirview::Message::RenameSubmitted);
    const NEW_FOLDER: Start = |bench| bench.view(dirview::Message::Action(Action::NewFolder));
    const NEW_FILE: Start =
        |bench| bench.view(dirview::Message::Menu(menu::Message::NewFileRequested));
    const BULK_RENAME: Start = |bench| {
        bench.open_bulk_rename();
        bench
            .app
            .update(Message::BulkRename(bulk_rename::Message::ApplyRequested))
    };
    const RESTORE: Start = |bench| {
        let id = bench.thrown_away.clone();
        bench
            .app
            .update(Message::Trash(Trash::RestoreRequested(id)))
    };
    /// Only started, never run: it would empty the real trash.
    const EMPTY: Start = |bench| bench.app.update(Message::Trash(Trash::EmptyConfirmClicked));
    const DELETE: Start = |bench| {
        let targets = vec![bench.dir.join("a")];
        let _ = bench.event(Event::DeleteRequested(targets, DeleteMode::Permanent));
        bench.app.update(Message::ConfirmDelete(
            confirm_delete::Message::DeleteRequested,
        ))
    };
    /// What a read of another program's clipboard entry brings.
    fn foreign(op: ops::ClipboardOp) -> ForeignClipboard {
        ForeignClipboard {
            op,
            locations: vec![Location::local("/nonexistent/foreign")],
            others: 0,
            seen: Default::default(),
        }
    }

    const PASTE_FOREIGN: Start = |bench| {
        bench.app.update(Message::ForeignPasteReady(
            foreign(ops::ClipboardOp::Copy),
            bench.dir.clone(),
        ))
    };

    /// Everything that changes files and runs as a task on the server, so it
    /// can be held back and made to end in each way.
    const ON_THE_SERVER: [(&str, Start); 5] = [
        ("an undo", UNDO),
        ("a rename", RENAME),
        ("a new folder", NEW_FOLDER),
        ("a new file", NEW_FILE),
        ("a bulk rename", BULK_RENAME),
    ];

    const RUNNING: [(&str, Start); 9] = [
        ON_THE_SERVER[0],
        ON_THE_SERVER[1],
        ON_THE_SERVER[2],
        ON_THE_SERVER[3],
        ON_THE_SERVER[4],
        ("a restore", RESTORE),
        ("an empty trash", EMPTY),
        ("a delete", DELETE),
        ("a paste", PASTE_FOREIGN),
    ];

    /// Every way to ask for a change, and what its notice is about.
    const REQUESTS: [(&str, Operation, Start); 17] = [
        ("undo", Operation::Undo, UNDO),
        ("the undo toast", Operation::Undo, |bench| {
            bench
                .app
                .update(Message::UndoToast(undo_toast::Message::UndoClicked))
        }),
        ("rename", Operation::Rename, RENAME),
        ("new folder", Operation::Create, NEW_FOLDER),
        ("new folder from the menu", Operation::Create, |bench| {
            bench.view(dirview::Message::Menu(menu::Message::NewFolderRequested))
        }),
        ("new file", Operation::Create, NEW_FILE),
        ("bulk rename", Operation::Rename, |bench| {
            let request = bench.bulk_request();
            bench.event(Event::BulkRenameRequested(request))
        }),
        ("restore", Operation::Restore, RESTORE),
        ("empty trash", Operation::EmptyTrash, |bench| {
            bench.app.update(Message::Trash(Trash::EmptyRequested))
        }),
        ("empty trash, confirmed", Operation::EmptyTrash, EMPTY),
        ("trash", Operation::Trash, |bench| {
            let targets = vec![Location::local("/nonexistent/x")];
            bench.event(Event::DeleteRequested(targets, DeleteMode::ToTrash))
        }),
        ("delete", Operation::Delete, |bench| {
            let targets = vec![bench.dir.join("a")];
            bench.event(Event::DeleteRequested(targets, DeleteMode::Permanent))
        }),
        ("paste of cut files", Operation::Move, |bench| {
            bench.view(dirview::Message::Action(Action::Paste))
        }),
        ("paste of copied files", Operation::Copy, |bench| {
            let (op, files) = (
                bench.app.clipboard.op(),
                bench.app.clipboard.locations().to_vec(),
            );
            bench.app.clipboard.set_copy(files.clone());
            let task = bench.view(dirview::Message::Action(Action::Paste));
            assert_eq!(bench.app.clipboard.locations(), files);
            if op == Some(ops::ClipboardOp::Cut) {
                bench.app.clipboard.set_cut(files);
            }
            task
        }),
        ("paste from another app", Operation::Copy, PASTE_FOREIGN),
        ("cut in another app", Operation::Move, |bench| {
            bench.app.update(Message::ForeignPasteReady(
                foreign(ops::ClipboardOp::Cut),
                bench.dir.clone(),
            ))
        }),
        ("open a server's file", Operation::RunAction, |bench| {
            let targets = vec![bench.dir.join("c")];
            let command = "/nonexistent/program %f".to_owned();
            bench.event(Event::RunCustomAction(command, targets))
        }),
    ];

    #[test]
    fn a_change_is_refused_in_words_while_another_runs_and_nothing_is_lost() {
        let mut wrong = Vec::new();
        for (running, start) in RUNNING {
            for (asked, operation, request) in REQUESTS {
                // Emptying the trash again while it is being emptied is a
                // double click; it is ignored.
                if running == "an empty trash" && operation == Operation::EmptyTrash {
                    continue;
                }
                // So is Enter again in the field of a running rename.
                if running == "a rename" && asked == "rename" {
                    continue;
                }
                let mut bench = Bench::new(Ending::Success);
                let _work = start(&mut bench);
                assert!(bench.app.file_work_busy(), "{running} counts as running");
                assert!(!bench.app.error_notice.is_showing(), "{running}: accepted");
                let before = (bench.kept(), bench.app.file_work.started());

                let _ = request(&mut bench);

                let notice = bench.app.error_notice.notice().map(|n| n.operation());
                if notice != Some(operation) {
                    wrong.push(format!("{asked} during {running}: notice {notice:?}"));
                }
                let after = (bench.kept(), bench.app.file_work.started());
                if after != before {
                    wrong.push(format!(
                        "{asked} during {running}:\n  {before:?}\n  {after:?}"
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
    }

    #[test]
    fn the_refusal_says_that_something_else_is_running() {
        let mut bench = Bench::new(Ending::Success);
        let _undo = UNDO(&mut bench);
        let _ = bench.view(dirview::Message::Action(Action::Paste));
        let headline = bench.app.error_notice.notice().expect("a notice").summary();
        assert_eq!(
            headline.headline,
            "Couldn't move “b” to “srv”: another file operation is still running."
        );
    }

    #[test]
    fn nothing_running_means_every_change_is_accepted() {
        for (asked, _, request) in REQUESTS {
            let mut bench = Bench::new(Ending::Success);
            let _task = request(&mut bench);
            assert!(!bench.app.error_notice.is_showing(), "{asked}");
        }
    }

    #[tokio::test]
    async fn the_app_is_free_again_once_the_work_has_succeeded_or_failed() {
        for ending in [Ending::Success, Ending::Failure] {
            for (name, start) in ON_THE_SERVER {
                let mut bench = Bench::new(ending);
                let mut work = Box::pin(result(start(&mut bench)));
                assert!((&mut work).now_or_never().is_none(), "{name} is held back");
                assert!(bench.app.file_work_busy(), "{name}, {ending:?}: running");

                bench.gate.add_permits(1000);
                let message = work.await.expect("a result");
                assert!(bench.app.file_work_busy(), "{name}: not dealt with yet");
                let _ = bench.app.update(message);
                assert!(!bench.app.file_work_busy(), "{name}, {ending:?}: free");
            }
        }
    }

    #[tokio::test]
    async fn the_app_is_free_again_after_a_restore() {
        for missing in [false, true] {
            let mut bench = Bench::new(Ending::Success);
            if missing {
                let _ = std::fs::remove_dir_all(bench.scratch.join("Trash"));
            }
            let message = result(RESTORE(&mut bench)).await.expect("a result");
            assert!(bench.app.file_work_busy());
            // What comes back lists the real trash; it is not run.
            let _ = bench.app.update(message);
            assert!(!bench.app.file_work_busy());
            assert_eq!(bench.scratch.join("thrown away").exists(), !missing);
            assert_eq!(bench.app.error_notice.is_showing(), missing);
        }
    }

    #[tokio::test]
    async fn the_app_is_free_again_when_the_work_panics() {
        for (name, start) in ON_THE_SERVER {
            let mut bench = Bench::new(Ending::Panic);
            let work = tokio::spawn(result(start(&mut bench)));
            assert!(bench.app.file_work_busy(), "{name}");
            bench.gate.add_permits(1000);
            assert!(work.await.is_err(), "{name} panicked");
            assert!(!bench.app.file_work_busy(), "{name}");
        }
    }

    #[tokio::test]
    async fn a_batch_or_its_undo_that_panics_lets_names_be_picked_again() {
        for undone in [false, true] {
            let mut bench = Bench::new(Ending::Panic);
            // The field that the bench leaves open would take the keys.
            let _ = bench.view(dirview::Message::RenameCancelled);
            let moves = vec![("a".into(), "m".into())];
            let task = if undone {
                let dir = bench.dir.clone();
                bench
                    .app
                    .undo_stack
                    .push(undo::UndoEntry::BulkRename { dir, moves });
                UNDO(&mut bench)
            } else {
                bench.app.start_bulk_rename(bench.dir.clone(), moves)
            };
            let work = tokio::spawn(result(task));
            bench.gate.add_permits(1000);
            assert!(work.await.is_err(), "panicked");

            // The next message ends the batch, and the folder is listed again.
            let next = bench.view(dirview::Message::Action(Action::Refresh));
            crate::app::tests::settle(&mut bench.app, next).await;
            let _ = bench.view(dirview::Message::Action(Action::SelectAll));
            let view = bench.app.focused_view().expect("a view");
            assert_eq!(view.selected_count(), 3, "undone: {undone}");
        }
    }

    #[test]
    fn the_app_is_free_again_when_the_work_is_thrown_away() {
        for (name, start) in RUNNING {
            let mut bench = Bench::new(Ending::Success);
            let work = start(&mut bench);
            if bench.app.active_op.is_some() {
                // The engine's work is not a task; see the test below.
                continue;
            }
            assert!(bench.app.file_work_busy(), "{name}");
            drop(work);
            assert!(!bench.app.file_work_busy(), "{name}");
        }
    }

    #[tokio::test]
    async fn the_app_is_free_again_however_an_engine_operation_ends() {
        for ending in [Ending::Success, Ending::Failure, Ending::Panic] {
            let mut bench = Bench::new(ending);
            let _ = DELETE(&mut bench);
            assert!(bench.app.file_work_busy());
            bench.gate.add_permits(1000);
            bench.run_op().await;
            assert!(!bench.app.file_work_busy(), "{ending:?}");
            assert_eq!(
                bench.app.error_notice.is_showing(),
                ending != Ending::Success,
                "{ending:?}"
            );
        }
        let mut bench = Bench::new(Ending::Success);
        let _ = DELETE(&mut bench);
        bench
            .app
            .active_op
            .as_ref()
            .expect("running")
            .request_cancel();
        bench.gate.add_permits(1000);
        bench.run_op().await;
        assert!(!bench.app.file_work_busy(), "cancelled");
    }

    /// A move that died part-way must not be offered for undo as if every
    /// file had arrived.
    #[tokio::test]
    async fn a_move_that_panics_leaves_no_undo_entry() {
        let mut bench = Bench::new(Ending::Panic);
        bench.gate.add_permits(1000);
        let elsewhere = bench.dir.join("elsewhere");
        let _ = bench.event(Event::PasteRequested(elsewhere));
        let before = bench.app.undo_stack.peek_label();
        bench.run_op().await;
        assert!(!bench.app.file_work_busy());
        assert!(bench.app.error_notice.is_showing());
        assert_eq!(bench.app.undo_stack.peek_label(), before);
    }

    #[tokio::test]
    async fn leaving_the_folder_or_closing_the_view_does_not_block_the_app() {
        for (name, start) in ON_THE_SERVER {
            for close in [false, true] {
                let mut bench = Bench::new(Ending::Success);
                let work = start(&mut bench);
                if close {
                    bench.app.views.clear();
                } else {
                    let elsewhere = bench.dir.join("elsewhere");
                    let _ = bench.event(Event::OpenDirectory(elsewhere));
                }
                assert!(bench.app.file_work_busy(), "{name}: still running");
                bench.gate.add_permits(1000);
                let _ = bench.app.update(result(work).await.expect("a result"));
                assert!(!bench.app.file_work_busy(), "{name}, closed: {close}");
            }
        }
    }

    #[test]
    fn a_refused_request_works_once_the_other_work_is_over() {
        let mut bench = Bench::new(Ending::Success);
        let work = other_work(&mut bench.app);
        let _ = bench.view(dirview::Message::Action(Action::Paste));
        assert!(bench.app.active_op.is_none());
        drop(work);
        let _ = bench.view(dirview::Message::Action(Action::Paste));
        let request = bench.app.active_op.as_ref().expect("the paste started");
        assert_eq!(request.kind, ops::OpKind::Move);
        assert_eq!(request.sources, [bench.dir.join("b")]);
        assert_eq!(bench.app.clipboard.op(), None, "cut files paste once");
    }

    #[test]
    fn looking_around_is_never_refused() {
        let mut bench = Bench::new(Ending::Success);
        let _undo = UNDO(&mut bench);
        let elsewhere = bench.dir.join("elsewhere");
        let task = bench.event(Event::OpenDirectory(elsewhere.clone()));
        assert!(task.units() > 0, "the folder is being read");
        assert_eq!(
            *bench.app.focused_view().expect("a view").location(),
            elsewhere
        );
        let _ = bench.view(dirview::Message::Action(Action::Refresh));
        let _ = bench.event(Event::ThumbnailsNeeded(Vec::new()));
        let _ = bench.event(Event::CopyRequested(vec![elsewhere.join("a")]));
        // Nothing of our own to paste: the system clipboard is still read.
        bench.app.clipboard.clear();
        assert!(bench.event(Event::PasteRequested(elsewhere)).units() > 0);
        // Only that the copied item, on a server, pastes nowhere else.
        let notices = bench.app.error_notice.notices();
        let told: Vec<_> = notices.map(|notice| notice.operation()).collect();
        assert_eq!(told, [Operation::PastesHereOnly]);
    }

    // --- questions already open ---

    /// Starts a paste behind whatever is open and lets it finish.
    fn paste_and_finish(bench: &mut Bench) {
        let _ = PASTE_FOREIGN(bench);
        assert!(bench.app.active_op.is_some(), "the paste started");
        let _ = bench.app.update(Message::OpEvent(ops::OpEvent::Finished {
            errors: Vec::new(),
            omitted: 0,
        }));
        assert!(!bench.app.file_work_busy());
        assert!(!bench.app.error_notice.is_showing());
    }

    #[test]
    fn a_delete_confirmed_after_files_changed_behind_the_question_is_refused() {
        let mut bench = Bench::new(Ending::Success);
        let ask = |bench: &mut Bench| {
            let targets = vec![bench.dir.join("a")];
            let _ = bench.event(Event::DeleteRequested(targets, DeleteMode::Permanent));
        };
        let confirm = Message::ConfirmDelete(confirm_delete::Message::DeleteRequested);
        ask(&mut bench);
        paste_and_finish(&mut bench);
        let _ = bench.app.update(confirm.clone());
        assert!(bench.app.active_op.is_none(), "nothing is deleted");
        let notice = bench.app.error_notice.notice().expect("a notice");
        assert_eq!(notice.operation(), Operation::Delete);

        // Asked again, it is about the files as they are now.
        ask(&mut bench);
        let _ = bench.app.update(confirm);
        assert!(bench.app.active_op.is_some());
    }

    #[test]
    fn a_bulk_rename_applied_after_files_changed_behind_it_is_refused_and_kept() {
        let mut bench = Bench::new(Ending::Success);
        bench.open_bulk_rename();
        paste_and_finish(&mut bench);
        for _ in 0..2 {
            let apply = Message::BulkRename(bulk_rename::Message::ApplyRequested);
            let _ = bench.app.update(apply);
            assert!(!bench.app.file_work_busy(), "nothing is renamed");
            assert!(bench.app.pending_bulk_rename.is_some(), "the pattern stays");
        }
    }

    #[test]
    fn a_bulk_rename_applied_while_other_work_runs_can_be_applied_afterwards() {
        let mut bench = Bench::new(Ending::Success);
        bench.open_bulk_rename();
        // A download changes nothing the dialog shows.
        let id = bench.app.op_ids.alloc();
        let target = Location::local("/nonexistent/copy");
        bench.app.active_op = Some(ops::OpRequest::new(
            id,
            ops::OpKind::Copy,
            vec![bench.dir.join("c")],
            target,
        ));
        let apply = Message::BulkRename(bulk_rename::Message::ApplyRequested);
        let _ = bench.app.update(apply.clone());
        assert!(bench.app.pending_bulk_rename.is_some(), "the pattern stays");

        let _ = bench.app.update(Message::OpEvent(ops::OpEvent::Finished {
            errors: Vec::new(),
            omitted: 0,
        }));
        let _work = bench.app.update(apply);
        assert!(bench.app.pending_bulk_rename.is_none());
        assert!(bench.app.file_work_busy());
    }

    #[test]
    fn a_refused_empty_trash_leaves_its_question_open() {
        let question = "Permanently delete everything in the trash?";
        let mut bench = Bench::new(Ending::Success);
        let _ = bench.app.update(Message::Trash(Trash::EmptyRequested));
        bench.app.trash_active = true;
        let _undo = bench.app.start_undo();
        let _ = EMPTY(&mut bench);
        let mut screen = screen(&mut bench, (1100.0, 720.0));
        assert!(screen.find(question).is_some());
    }

    #[test]
    fn a_second_press_while_the_trash_is_being_emptied_needs_no_notice() {
        let mut bench = Bench::with_config(Ending::Success, "confirm-empty-trash = false");
        let press = Message::Trash(Trash::EmptyRequested);
        let _work = bench.app.update(press.clone());
        assert!(bench.app.file_work_busy());
        assert_eq!(bench.app.update(press).units(), 0);
        assert!(!bench.app.error_notice.is_showing());
    }

    // --- a refusal can be read ---

    const APPLY: Message = Message::BulkRename(bulk_rename::Message::ApplyRequested);
    const BUSY: &str = "Nothing was renamed, because another file operation is still running. \
                        Try again when it has finished.";
    const CHANGED: &str = "Nothing was renamed, because files were changed while this window was \
                           open. Press Cancel, then select the items and open it again.";
    /// The usual size, the sizes from the review, and very small ones.
    const SIZES: [(f32, f32); 5] = [
        (1100.0, 720.0),
        (900.0, 600.0),
        (700.0, 420.0),
        (480.0, 360.0),
        (360.0, 300.0),
    ];

    fn screen(bench: &mut Bench, (width, height): (f32, f32)) -> Screen {
        // `Bench` cleans up when dropped, so its app is swapped out.
        let app = std::mem::replace(&mut bench.app, new_app(""));
        Screen::new(app, width, height)
    }

    fn paper(screen: &Screen) -> iced::Color {
        midgard::ColorExt::into_iced(
            screen
                .app
                .theme
                .ground(midgard::Chrome::Window)
                .surface
                .raised,
        )
    }

    #[test]
    fn a_refused_bulk_rename_says_why_inside_its_dialog() {
        for size in SIZES {
            for (reason, busy) in [(BUSY, true), (CHANGED, false)] {
                let when = format!("{size:?}, busy: {busy}");
                let mut bench = Bench::new(Ending::Success);
                bench.open_bulk_rename();
                let work = other_work(&mut bench.app);
                let _work = busy.then_some(work);
                let mut screen = screen(&mut bench, size);
                assert_eq!(screen.find(reason), None, "{when}: not refused yet");

                let apply = screen.text_bounds("Rename 2 items").expect("the button");
                screen.move_to(apply.center());
                screen.click_here(iced::mouse::Button::Left);

                let ground = paper(&screen);
                screen.assert_readable(reason, ground, &when);
                let window = Rectangle::with_size(iced::Size::new(size.0, size.1));
                for button in ["Cancel", "Rename 2 items"] {
                    let bounds = screen.text_bounds(button).expect("a button");
                    assert!(bounds.is_within(&window), "{when}: {button} {bounds:?}");
                }
                assert!(!screen.app.error_notice.is_showing(), "said once");
                screen.click("Cancel");
                assert!(screen.app.pending_bulk_rename.is_none(), "{when}");
            }
        }
    }

    #[test]
    fn the_reason_goes_when_it_is_over_or_the_pattern_changes() {
        let edit = Message::BulkRename(bulk_rename::Message::PatternChanged("x {n}".to_owned()));
        let mut bench = Bench::new(Ending::Success);
        bench.open_bulk_rename();
        let work = other_work(&mut bench.app);
        let mut screen = screen(&mut bench, (1100.0, 720.0));
        screen.update(APPLY);
        assert!(screen.find(BUSY).is_some());
        screen.update(edit.clone());
        assert_eq!(screen.find(BUSY), None, "the person changed something");

        // The work ends. What it leaves behind is the other reason, and the
        // way on is said at once.
        screen.update(APPLY);
        drop(work);
        assert_eq!(screen.find(BUSY), None, "no longer true");
        assert!(screen.find(CHANGED).is_some());
        screen.update(edit);
        assert_eq!(screen.find(CHANGED), None);
        screen.update(APPLY);
        assert!(screen.find(CHANGED).is_some(), "still refused, still said");

        // Following it works.
        screen.click("Cancel");
        let dir = screen
            .app
            .focused_view()
            .expect("a view")
            .location()
            .clone();
        let _ = screen.app.open_bulk_rename(BulkRenameRequest {
            dir,
            selected: vec!["a".into(), "b".into()],
            others: vec!["c".into()],
        });
        for message in [
            bulk_rename::Message::ModeSelected(bulk_rename::Mode::Numbering),
            bulk_rename::Message::PatternChanged("new {n}".to_owned()),
        ] {
            screen.update(Message::BulkRename(message));
        }
        let _work = screen.app.update(APPLY);
        assert!(screen.app.pending_bulk_rename.is_none());
        assert!(screen.app.file_work_busy());
    }

    /// The delete question closes when it is refused, so nothing is over
    /// the notice at the bottom of the window.
    #[test]
    fn a_refused_delete_says_why_with_nothing_over_it() {
        for size in [(1100.0, 720.0), (900.0, 600.0), (700.0, 420.0)] {
            for (reason, busy) in [
                (
                    "Couldn't delete “a”: another file operation is still running.",
                    true,
                ),
                (
                    "Couldn't delete “a”: files changed in the meantime; try again.",
                    false,
                ),
            ] {
                let when = format!("{size:?}, busy: {busy}");
                let mut bench = Bench::new(Ending::Success);
                let targets = vec![bench.dir.join("a")];
                let _ = bench.event(Event::DeleteRequested(targets, DeleteMode::Permanent));
                let work = other_work(&mut bench.app);
                let _work = busy.then_some(work);
                let mut screen = screen(&mut bench, size);
                screen.click("Delete permanently");
                assert!(screen.app.pending_delete.is_none(), "{when}");
                let ground = paper(&screen);
                screen.assert_readable(reason, ground, &when);
            }
        }
    }

    /// Undo of New File moves a file with contents to the trash, and the
    /// list behind the question does not show it.
    #[tokio::test]
    async fn emptying_the_trash_confirmed_after_files_changed_is_refused() {
        let question = "Permanently delete ";
        let mut bench = Bench::new(Ending::Success);
        bench.app.trash_active = true;
        let _ = bench.app.update(Message::Trash(Trash::EmptyRequested));
        bench.gate.add_permits(1000);
        let undone = result(UNDO(&mut bench)).await.expect("a result");
        let _ = bench.app.update(undone);
        assert!(!bench.app.file_work_busy());

        // Not run: it lists the real trash.
        let list = EMPTY(&mut bench);
        assert!(!bench.app.file_work_busy(), "nothing is emptied");
        assert!(list.units() > 0 && bench.app.trash_view.is_loading());

        let mut screen = screen(&mut bench, (1100.0, 720.0));
        assert_eq!(
            screen.find_starting(question),
            None,
            "it has to be asked again"
        );
        let reason = "Couldn't empty the trash: files changed in the meantime; \
                      check the list and try again.";
        let ground = paper(&screen);
        screen.assert_readable(reason, ground, "over the trash");

        // Asked again, it is about the trash as it is now.
        screen.click("Empty Trash");
        assert!(screen.find_starting(question).is_some());
        let _work = screen
            .app
            .update(Message::Trash(Trash::EmptyConfirmClicked));
        assert!(screen.app.file_work_busy());
    }

    // --- the trash of other disks ---

    /// Deletes a file from a "disk", a folder of the bench's own, whose trash
    /// the Trash view then reads instead of any real one.
    fn delete_on_a_disk(bench: &mut Bench) -> (PathBuf, trash::TrashId) {
        delete_on_the_disk(bench, "disk")
    }

    /// The same on the disk in the folder `folder`, when there are several.
    fn delete_on_the_disk(bench: &mut Bench, folder: &str) -> (PathBuf, trash::TrashId) {
        use std::os::unix::fs::MetadataExt;
        let disk = bench.scratch.join(folder);
        std::fs::create_dir_all(&disk).expect("a disk");
        let uid = std::fs::metadata(&disk).expect("the disk").uid();
        let trash = disk.join(format!(".Trash-{uid}"));
        for folder in ["files", "info"] {
            std::fs::create_dir_all(trash.join(folder)).expect("a folder");
        }
        std::fs::write(trash.join("files/on disk"), b"old").expect("an item");
        let record = "[Trash Info]\nPath=on%20disk\nDeletionDate=2026-01-01T00:00:00\n";
        std::fs::write(trash.join("info/on disk.trashinfo"), record).expect("a record");
        bench.app.trash_view = TrashView::new(true).with_home_trash(bench.scratch.join("Trash"));
        let listed = trash::list_disk(&disk).expect("the trash of the disk");
        (disk, listed.items[0].id.clone())
    }

    /// The sidebar's report of the mounted disks.
    fn mounted(app: &mut App, disk: PathBuf, label: &str) -> Task<Message> {
        mounted_all(app, vec![(disk, label.to_owned())])
    }

    fn mounted_all(app: &mut App, disks: Vec<(PathBuf, String)>) -> Task<Message> {
        let mounts = disks
            .into_iter()
            .map(|(mount_point, label)| core::udisks::Mount {
                label,
                mount_point,
                removable: true,
            });
        app.update(Message::Explorer(explorer::Message::Sidebar(
            sidebar::Message::MountsUpdated(mounts.collect()),
        )))
    }

    /// How high `text` is when wrapped to `width` as the question is.
    fn height_of_question(theme: &midgard::Theme, text: &str, width: f32) -> f32 {
        use iced::advanced::text::{Paragraph, Renderer, Text, Wrapping};
        <iced::Renderer as Renderer>::Paragraph::with_text(Text {
            content: text,
            bounds: iced::Size::new(width, f32::INFINITY),
            size: iced::Pixels(theme.typography.roles.body.size),
            line_height: Default::default(),
            font: midgard::convert::ui_font(theme),
            align_x: Default::default(),
            align_y: iced::alignment::Vertical::Top,
            shaping: Default::default(),
            wrapping: Wrapping::WordOrGlyph,
        })
        .min_bounds()
        .height
    }

    /// Runs `task` and what comes of it until the Trash view has its list.
    async fn until_listed(app: &mut App, task: Task<Message>) {
        let mut stream = task::into_stream(task).expect("a task");
        while app.trash_view.is_loading() {
            if let Some(Work::Output(message)) = stream.next().await {
                let _ = app.update(message);
            }
        }
    }

    #[tokio::test]
    async fn the_question_names_the_disk_and_its_buttons_stay_in_the_window() {
        let long = "A very long disk name ".repeat(9);
        let other = "Another-very-long-disk-name-".repeat(9);
        // With the names as the question shows them: the view shortens one
        // to 24 width units.
        let short = |name: &str| midgard::overflow::truncate(name, 24);
        let cases = [
            vec!["USB".to_owned()],
            vec![long.clone()],
            vec![long, other],
        ];
        for labels in &cases {
            for size in [
                (1100.0, 720.0),
                (700.0, 420.0),
                (640.0, 720.0),
                (560.0, 420.0),
            ] {
                let mut bench = Bench::new(Ending::Success);
                let disks = labels.iter().enumerate().map(|(n, label)| {
                    let (disk, _) = delete_on_the_disk(&mut bench, &format!("disk{n}"));
                    (disk, label.clone())
                });
                let disks = disks.collect();
                let _ = mounted_all(&mut bench.app, disks);
                let list = bench.app.navigate_active(core::places::trash_location());
                until_listed(&mut bench.app, list).await;
                let count = labels.len() + 1;
                assert_eq!(bench.app.trash_view.item_count(), count);

                let disks = match labels.as_slice() {
                    [one] => format!("the disk “{}”", short(one)),
                    many => format!("the disks “{}” and “{}”", short(&many[0]), short(&many[1])),
                };
                let words = format!(
                    "Permanently delete {count} items in the trash? This includes {disks}."
                );
                let when = format!("{words}, {size:?}");
                let mut screen = screen(&mut bench, size);
                screen.click("Empty Trash");
                let question = screen
                    .find_starting(&words)
                    .unwrap_or_else(|| panic!("{when}: the question"));
                let window = Rectangle::with_size(iced::Size::new(size.0, size.1));
                assert!(question.is_within(&window), "{when}: {question:?}");
                for button in ["Cancel", "Empty Trash"] {
                    let bounds = screen.text_bounds(button).expect("a button");
                    assert!(bounds.is_within(&window), "{when}: {button} {bounds:?}");
                    assert!(question.intersection(&bounds).is_none(), "{when}");
                }
                // Text in a strip too low for it is laid out in less height
                // than it needs, and the rest of it is not drawn.
                let needed = height_of_question(&screen.app.theme, &words, question.width);
                assert!(
                    question.height >= needed - 0.5,
                    "{when}: {question:?} shows less than the {needed} its text needs"
                );
            }
        }
    }

    /// Another program throws something away while the question is open, and
    /// the list shows it before the answer.
    #[tokio::test]
    async fn the_answer_deletes_only_what_was_listed_when_the_button_was_pressed() {
        let mut bench = Bench::new(Ending::Success);
        let (disk, id) = delete_on_a_disk(&mut bench);
        let home = bench.thrown_away.clone();
        let _ = mounted(&mut bench.app, disk, "USB");
        let list = bench.app.navigate_active(core::places::trash_location());
        until_listed(&mut bench.app, list).await;
        let (late, root) = (bench.scratch.join("late"), bench.scratch.join("Trash"));

        let mut screen = screen(&mut bench, (1100.0, 720.0));
        screen.click("Empty Trash");
        let question = "Permanently delete 2 items in the trash?";
        assert!(screen.find_starting(question).is_some());
        std::fs::write(&late, b"late").expect("a file");
        let late = throw_away(&late, &root);
        let list = super::trash_task(screen.app.trash_view.load());
        until_listed(&mut screen.app, list).await;
        assert_eq!(screen.app.trash_view.item_count(), 3);
        assert!(screen.find_starting(question).is_some());

        let button = screen.text_bounds("Empty Trash").expect("the button");
        // Where the toolbar's button was: it is pressed only by a pointer
        // that has been elsewhere since.
        screen.leave();
        screen.move_to(button.center());
        let pressed = screen.messages_of_a_click();
        assert_eq!(pressed.len(), 1);
        for message in pressed {
            let emptied = result(screen.app.update(message)).await.expect("a result");
            let Message::FileWorkEnded(_, ended) = &emptied else {
                panic!("{emptied:?}");
            };
            let all_deleted = matches!(
                ended.as_ref(),
                Message::Trash(Trash::EmptyResult(_, Ok(undeleted))) if undeleted.is_empty()
            );
            assert!(all_deleted, "{emptied:?}");
        }
        assert!(!id.files_path().exists() && !home.files_path().exists());
        assert!(
            late.files_path().exists(),
            "nobody was asked about this one"
        );
    }

    /// An app with the Trash view open on a trash of the bench's own, which
    /// holds one item.
    async fn showing_the_trash() -> Bench {
        let mut bench = Bench::new(Ending::Success);
        bench.app.trash_view = TrashView::new(true).with_home_trash(bench.scratch.join("Trash"));
        let list = bench.app.navigate_active(core::places::trash_location());
        until_listed(&mut bench.app, list).await;
        assert_eq!(bench.app.trash_view.item_count(), 1);
        bench
    }

    /// Runs all of `task` and says how many reads of the home trash answered,
    /// so that the end of some work reads it once and not twice.
    async fn home_reads(app: &mut App, task: Task<Message>) -> usize {
        let mut reads = 0;
        let mut actions = task::into_stream(task).expect("a task");
        while let Some(action) = actions.next().await {
            if let Work::Output(message) = action {
                reads += usize::from(matches!(message, Message::Trash(Trash::HomeRead(..))));
                let _ = app.update(message);
            }
        }
        reads
    }

    #[tokio::test]
    async fn the_open_trash_is_read_again_when_an_operation_ends() {
        let finished = ops::OpEvent::Finished {
            errors: Vec::new(),
            omitted: 0,
        };
        for last in [finished, ops::OpEvent::Cancelled] {
            let mut bench = showing_the_trash().await;
            let thrown = bench.scratch.join("more");
            std::fs::write(&thrown, b"more").expect("a file");
            throw_away(&thrown, &bench.scratch.join("Trash"));
            let task = bench.app.update(Message::OpEvent(last));
            assert_eq!(home_reads(&mut bench.app, task).await, 1);
            assert_eq!(bench.app.trash_view.item_count(), 2);
        }
    }

    #[tokio::test]
    async fn the_open_trash_is_read_again_when_an_undo_ends() {
        let mut bench = showing_the_trash().await;
        let entry = undo::UndoEntry::Trash {
            id: bench.thrown_away.clone(),
            original: Location::local(bench.scratch.join("thrown away")),
        };
        let _ = bench.app.push_undo(entry);
        let undone = result(UNDO(&mut bench)).await.expect("a result");
        let task = bench.app.update(undone);
        assert_eq!(home_reads(&mut bench.app, task).await, 1);
        assert_eq!(bench.app.trash_view.item_count(), 0);
    }

    #[tokio::test]
    async fn the_open_trash_is_read_again_when_a_restore_ends() {
        let mut bench = showing_the_trash().await;
        let restored = result(RESTORE(&mut bench)).await.expect("a result");
        let task = bench.app.update(restored);
        assert_eq!(home_reads(&mut bench.app, task).await, 1);
        assert_eq!(bench.app.trash_view.item_count(), 0);
    }

    #[tokio::test]
    async fn the_trash_is_watched_only_while_it_is_on_screen() {
        use iced::advanced::subscription::into_recipes;
        let mut bench = showing_the_trash().await;
        let watches = |bench: &Bench| into_recipes(bench.app.trash_subscription()).len();
        assert_eq!(watches(&bench), 2, "`files` and `info`");
        let _ = bench.event(Event::OpenDirectory(bench.dir.clone()));
        assert_eq!(watches(&bench), 0);
        let ended = bench.app.update(Message::OpEvent(ops::OpEvent::Cancelled));
        assert_eq!(ended.units(), 0, "nor read at the end of work");
    }

    #[tokio::test]
    async fn the_mount_table_is_watched_only_while_the_trash_is_on_screen() {
        use iced::advanced::subscription::into_recipes;
        let mut bench = showing_the_trash().await;
        let watches = |bench: &Bench| into_recipes(bench.app.trash_mounts_subscription()).len();
        assert_eq!(watches(&bench), 1);
        let _ = bench.event(Event::OpenDirectory(bench.dir.clone()));
        assert_eq!(watches(&bench), 0);
    }

    /// Nothing but the undo itself tells the Trash view about this disk.
    #[tokio::test]
    async fn what_an_undo_moves_to_the_trash_of_an_unreported_disk_is_listed() {
        let mut bench = showing_the_trash().await;
        let (_disk, id) = delete_on_a_disk(&mut bench);
        bench.app.trash_view = TrashView::new(true).with_home_trash(bench.scratch.join("Trash"));
        let applied = undo::Applied {
            log: None,
            result: Ok(undo::Undone::Reverted),
            retry: None,
            unsettled: Vec::new(),
            partly: false,
            made_again: Vec::new(),
            bulk_rename: None,
            trashed: Some(id),
            renamed: Vec::new(),
            steps: Vec::new(),
        };
        let task = bench.app.update(Message::UndoFinished(
            core::failure::Incident::mint(),
            Box::new(applied),
        ));
        until_listed(&mut bench.app, task).await;
        assert_eq!(bench.app.trash_view.item_count(), 2);
    }

    #[test]
    fn a_mounted_disk_is_read_at_once_only_while_the_trash_is_showing() {
        for showing in [false, true] {
            let mut bench = Bench::new(Ending::Success);
            bench.app.trash_active = showing;
            let (disk, _) = delete_on_a_disk(&mut bench);
            let _ = mounted(&mut bench.app, disk, "USB");
            assert_eq!(bench.app.trash_view.is_loading(), showing);
        }
    }

    /// Nothing but the delete itself tells the Trash view about this disk.
    #[tokio::test]
    async fn after_a_refused_undo_the_item_can_be_restored_from_the_trash_view() {
        let mut bench = Bench::new(Ending::Success);
        let (disk, id) = delete_on_a_disk(&mut bench);
        let path = disk.join("on disk");
        let _ = bench.app.handle_op_event(ops::OpEvent::Trashed {
            original: Location::local(&path),
            id: id.clone(),
        });
        std::fs::write(&path, b"new").expect("a new file with the old name");

        let undone = result(UNDO(&mut bench)).await.expect("a result");
        let _ = bench.app.update(undone);
        let notice = bench.app.error_notice.notice().expect("a notice");
        assert_eq!(
            notice.summary().headline,
            "Couldn't undo that: the item is still in the trash, because another “on disk” \
             is in its old folder now."
        );

        std::fs::remove_file(&path).expect("the name is free again");
        let list = bench.app.navigate_active(core::places::trash_location());
        until_listed(&mut bench.app, list).await;
        assert_eq!(bench.app.trash_view.item_count(), 2, "with the bench's own");
        let restore = Message::Trash(Trash::RestoreRequested(id));
        let restored = result(bench.app.update(restore)).await.expect("a result");
        let _ = bench.app.update(restored);
        assert_eq!(std::fs::read(&path).expect("it is back"), b"old");
    }

    #[test]
    fn the_empty_button_is_disabled_while_the_trash_is_being_emptied() {
        let mut bench = Bench::with_config(Ending::Success, "confirm-empty-trash = false");
        bench.app.trash_active = true;
        let _work = bench.app.update(Message::Trash(Trash::EmptyRequested));
        let before = bench.app.file_work.started();
        let mut screen = screen(&mut bench, (1100.0, 720.0));
        let button = screen.text_bounds("Empty Trash").expect("the button");
        screen.move_to(button.center());
        assert!(screen.messages_of_a_click().is_empty());
        assert_eq!(screen.app.file_work.started(), before);

        // Done, and the item could not be deleted: it can be tried again.
        let ended = Trash::EmptyResult(core::failure::Incident::mint(), Ok(Vec::new()));
        let _ = screen.app.update(Message::Trash(ended));
        assert!(!screen.messages_of_a_click().is_empty());
    }

    /// Ctrl+Shift+N, New Folder, as the keyboard sends it.
    fn new_folder_key(bench: &mut Bench, repeat: bool) -> Task<Message> {
        use iced::keyboard::{self, Modifiers, key};
        let key = keyboard::Key::Character("n".into());
        bench.view(dirview::Message::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::CTRL | Modifiers::SHIFT,
            text: None,
            repeat,
        }))
    }

    /// The bench with nothing being renamed, so that shortcuts are heard.
    fn bench_for_keys(ending: Ending) -> Bench {
        let mut bench = Bench::new(ending);
        let _ = bench.view(dirview::Message::RenameCancelled);
        bench
    }

    #[tokio::test]
    async fn holding_the_new_folder_shortcut_makes_one_folder() {
        let mut bench = bench_for_keys(Ending::Success);
        let mut work = Box::pin(result(new_folder_key(&mut bench, false)));
        assert!((&mut work).now_or_never().is_none(), "held back");
        let started = bench.app.file_work.started();
        // Repeats while it runs: nothing at all, not even a refusal.
        for _ in 0..3 {
            let _ = new_folder_key(&mut bench, true);
        }
        assert!(!bench.app.error_notice.is_showing());

        bench.gate.add_permits(1000);
        let _ = bench.app.update(work.await.expect("a result"));
        let _ = bench.view(dirview::Message::RenameCancelled);
        // And after it has ended: still nothing.
        let _ = new_folder_key(&mut bench, true);
        assert_eq!(bench.app.file_work.started(), started);
        assert!(!bench.app.file_work_busy());

        // A second press asks for a second folder.
        let _second = new_folder_key(&mut bench, false);
        assert!(bench.app.file_work_busy());
        assert_eq!(bench.app.file_work.started(), started + 1);
    }

    #[test]
    fn a_second_press_while_the_first_create_runs_is_refused_in_words() {
        let mut bench = bench_for_keys(Ending::Success);
        let _first = new_folder_key(&mut bench, false);
        let started = bench.app.file_work.started();
        let _ = new_folder_key(&mut bench, false);

        assert_eq!(bench.app.file_work.started(), started, "one create only");
        let notice = bench.app.error_notice.notice().expect("a notice");
        assert_eq!(
            notice.summary().headline,
            "Couldn't create “New Folder” in “srv”: another file operation is still running."
        );
    }

    /// Starts `start`, leaves the folder (or closes the view), and only then
    /// lets the server answer.
    async fn finish_after_leaving(ending: Ending, start: Start, close: bool) -> Bench {
        let mut bench = Bench::new(ending);
        let mut work = Box::pin(result(start(&mut bench)));
        assert!((&mut work).now_or_never().is_none(), "held back");
        if close {
            bench.app.views.clear();
        } else {
            let id = bench.app.focused;
            let view = skidbladnir::ui::explorer::find_mut(&mut bench.app.views, id);
            let _ = view
                .expect("a view")
                .navigate(Location::parse("sftp://elsewhere.invalid/"));
        }
        bench.gate.add_permits(1000);
        let message = work.await.expect("a result");
        let _ = bench.app.update(message);
        assert!(!bench.app.file_work_busy());
        bench
    }

    #[tokio::test]
    async fn what_is_created_after_leaving_the_folder_can_be_undone() {
        for close in [false, true] {
            for (start, kind, name) in [
                (NEW_FOLDER, NewKind::Folder, "New Folder"),
                (NEW_FILE, NewKind::File, "New File"),
            ] {
                let mut bench = finish_after_leaving(Ending::Success, start, close).await;
                // In the folder it was made in, not the one on screen now.
                let made = undo::UndoEntry::created(kind, bench.dir.join(name));
                assert_eq!(bench.app.undo_stack.pop(), Some(made), "closed: {close}");
                assert!(!bench.app.error_notice.is_showing());
            }
        }
    }

    #[tokio::test]
    async fn a_create_that_fails_after_its_view_closed_is_still_reported() {
        let bench = finish_after_leaving(Ending::Failure, NEW_FOLDER, true).await;
        let notice = bench.app.error_notice.notice().expect("a notice");
        assert_eq!(notice.operation(), Operation::Create);
    }
}
