//! Opening files that have no local path: download a read-only copy, then
//! open the copy.
//!
//! A backend without `Caps::LOCAL_PATH` (SFTP today) cannot hand an
//! application a path, so Enter / double-click, Open with…, and a custom
//! `[[action]]` with `%f`/`%F` all take this detour (AGENTS.md:
//! capability-honest UI). Local files never come here: [`App::divert_remote`]
//! hands them straight back to the caller, so they open in place exactly as
//! before.
//!
//! # The flow (one `OpenRequest` carries it end to end)
//!
//! 1. [`App::divert_remote`] splits the locations by
//!    `core::open_copy::open_plan`. Local ones go back to the caller. Unsafe
//!    names and busy states are reported at once. The rest start step 2.
//! 2. `prepare` (async): per source, check it is a file (a folder is never
//!    downloaded: the engine would walk everything in it), then create the
//!    private per-open slot directory (`core::open_copy::create_slot`).
//!    Nothing is downloaded when anything here fails.
//! 3. [`App::remote_open_prepared`] submits an ordinary `OpKind::Copy`
//!    through the ops engine into the slot, so the footer strip shows
//!    "Downloading ..." with the existing Cancel button, and a large file is
//!    never fetched silently.
//! 4. [`App::remote_open_event`] intercepts that op's `Started`, `Finished`
//!    and `Cancelled` events (everything else flows through the generic
//!    progress handling). Any failure or cancel: nothing is launched, the
//!    slot (with any partial file) is deleted, and the notice says so.
//! 5. On success `core::open_copy::seal` makes the copy read-only and reads
//!    each head; [`App::remote_open_sealed`] launches the app (the head
//!    sniffs an untyped name, since the bytes are local now) and shows the
//!    caveat in the notice band. If the launch itself fails, the slot is
//!    deleted.
//!
//! Failures use one `Incident` minted when the action starts, so a 3-file
//! open that fails shows one notice ("3 items couldn't be opened").
//!
//! Only one download runs at a time: the ops engine has one active op, and
//! a second open while it is busy is refused with a worded notice rather
//! than queued.

use std::ffi::OsString;
use std::path::PathBuf;

use iced::Task;

use core::apps::DesktopEntry;
use core::failure::{Cause, Failure, Incident, Operation};
use core::fs::entry::EntryKind;
use core::fs::ops;
use core::open_copy::{self, OpenPlan, SealedCopy};
use core::vfs::{Backend, Caps, Location, VfsError};
use skidbladnir::{core, modules, tr, ui};

use super::{App, Message};

/// What to do with the copy once it is local.
#[derive(Debug, Clone)]
pub(crate) enum Launch {
    /// The default app for its mimetype (Enter, double-click).
    Default,
    /// A specific app, by desktop id (Open with…).
    With(String),
    /// A custom `[[action]]`'s command line.
    Custom(String),
}

impl Launch {
    /// The notice sentence's verb for a failure of this launch.
    fn operation(&self) -> Operation {
        match self {
            Launch::Default => Operation::Open,
            Launch::With(_) => Operation::OpenWith,
            Launch::Custom(_) => Operation::RunAction,
        }
    }
}

/// One open action, from the click to the launch. `Clone` because it rides
/// inside `Message`s.
#[derive(Debug, Clone)]
pub(crate) struct OpenRequest {
    incident: Incident,
    launch: Launch,
    /// The remote files, in order; the sealed copies come back in the same
    /// order.
    sources: Vec<Location>,
}

/// The one download in flight, kept on `App` so the op's events can be
/// recognised as ours.
pub(crate) struct PendingOpen {
    op: ops::OpId,
    request: OpenRequest,
    slot: PathBuf,
    /// The size the server reported for each source (`None` when it can't
    /// be trusted, e.g. a symlink), checked against the downloaded copy.
    sizes: Vec<Option<u64>>,
    /// The engine asked to resolve a name conflict. An open never prompts:
    /// it skips that file and fails the whole open at the end.
    conflicted: bool,
}

/// What `prepare` hands back: the empty slot and the reported sizes.
#[derive(Debug, Clone)]
pub(crate) struct Prepared {
    slot: PathBuf,
    sizes: Vec<Option<u64>>,
}

/// This feature's slice of `app::Message`.
#[derive(Debug, Clone)]
pub(crate) enum OpenMessage {
    /// `prepare` finished: the slot to download into, or why not.
    Prepared(OpenRequest, Result<Prepared, Vec<Failure>>),
    /// The copies were sealed read-only (or that failed).
    Sealed(OpenRequest, PathBuf, Result<Vec<SealedCopy>, VfsError>),
}

impl App {
    /// Splits `locations` into ones to open in place (returned for the
    /// caller's existing code) and ones that need a downloaded copy
    /// (started here; the returned `Task` drives them).
    pub(super) fn divert_remote(
        &mut self,
        locations: Vec<Location>,
        launch: Launch,
    ) -> (Vec<Location>, Task<Message>) {
        let split = partition(locations, caps_of);
        if split.download.is_empty() && split.refused.is_empty() {
            return (split.direct, Task::none());
        }
        let incident = self.new_incident();
        let operation = launch.operation();

        let mut failures: Vec<Failure> = split
            .refused
            .iter()
            .map(|location| Failure::at(location, Cause::from(tr!("open-unsafe-name"))))
            .collect();

        // A default-app open whose name already says the type, and nothing
        // is registered for it, would only fail after the download: say so
        // now. Untyped names wait for the sniff of the downloaded head.
        let mut sources = Vec::new();
        for location in split.download {
            if matches!(launch, Launch::Default)
                && let Some(name) = location.path.file_name()
            {
                let by_name = self.mime_db.guess(name, None);
                if !core::mime::needs_sniff(&by_name)
                    && self.apps_db.default_for(&by_name).is_none()
                {
                    eprintln!("skidbladnir: no app is associated with {by_name} for {location}");
                    failures.push(Failure::at(&location, Cause::NoDefaultApp));
                    continue;
                }
            }
            sources.push(location);
        }

        let busy = self.file_work_busy();
        self.report_failures(incident, operation, failures);
        if sources.is_empty() {
            return (split.direct, Task::none());
        }
        if busy {
            // Apart from the failures above: a later refusal replaces this
            // notice, and must not take a real failure with it.
            let refused = sources
                .iter()
                .map(|location| Failure::at(location, Cause::from(tr!("open-busy"))))
                .collect();
            self.report_refusal(operation, refused);
            return (split.direct, Task::none());
        }

        let request = OpenRequest {
            incident,
            launch,
            sources: sources.clone(),
        };
        let root = open_copy::open_root_from_env();
        // `Task::perform(future, to_message)`: runs `future` on iced's
        // runtime and turns its output into a `Message` for `update`.
        let task = Task::perform(prepare(sources, root, modules::resolve), move |result| {
            Message::RemoteOpen(OpenMessage::Prepared(request.clone(), result))
        });
        (split.direct, task)
    }

    pub(super) fn handle_remote_open(&mut self, message: OpenMessage) -> Task<Message> {
        match message {
            OpenMessage::Prepared(request, result) => self.remote_open_prepared(request, result),
            OpenMessage::Sealed(request, slot, result) => {
                self.remote_open_sealed(request, slot, result)
            }
        }
    }

    /// Step 3: submit the download as an ordinary copy into the slot.
    fn remote_open_prepared(
        &mut self,
        request: OpenRequest,
        result: Result<Prepared, Vec<Failure>>,
    ) -> Task<Message> {
        let Prepared { slot, sizes } = match result {
            Ok(prepared) => prepared,
            Err(failures) => {
                self.report_failures(request.incident, request.launch.operation(), failures);
                return Task::none();
            }
        };
        // Other file work may have started while `prepare` ran.
        if self.file_work_busy() {
            let failures = request
                .sources
                .iter()
                .map(|location| Failure::at(location, Cause::from(tr!("open-busy"))))
                .collect();
            self.report_refusal(request.launch.operation(), failures);
            return remove_slot_task(slot);
        }
        let id = self.op_ids.alloc();
        self.active_op_had_conflict = false;
        self.active_op = Some(
            ops::OpRequest::new(
                id,
                ops::OpKind::Copy,
                request.sources.clone(),
                Location::local(slot.clone()),
            )
            // A link in the slot would open a file of this computer.
            .contents_only(),
        );
        self.pending_open = Some(PendingOpen {
            op: id,
            request,
            slot,
            sizes,
            conflicted: false,
        });
        Task::none()
    }

    /// Step 4: recognise our download's events. `None` means "not ours, or
    /// not an event we care about": the generic handler takes it.
    pub(super) fn remote_open_event(&mut self, event: &ops::OpEvent) -> Option<Task<Message>> {
        let pending = self.pending_open.as_ref()?;
        if self.active_op.as_ref().map(|request| request.id) != Some(pending.op) {
            return None;
        }
        match event {
            ops::OpEvent::Started {
                files_total,
                bytes_total,
            } => {
                let mut progress = ui::dialogs::progress::Progress::started(
                    ops::OpKind::Copy,
                    *files_total,
                    *bytes_total,
                );
                progress.downloading = true;
                self.active_op_progress = Some(progress);
                Some(Task::none())
            }
            // An open must never show the conflict dialog (its "keep both"
            // would write a different name than the one we seal and launch).
            // Answer "skip" so the engine moves on, and fail the open when
            // it finishes.
            // No folder is ever downloaded for an open, so this can't come.
            ops::OpEvent::LinkConflict { reply, .. } => {
                let _ = reply.clone().try_send(ops::LinkDecision {
                    choice: ops::LinkChoice::Cancel,
                    apply_to_all: true,
                });
                Some(Task::none())
            }
            ops::OpEvent::Conflict { reply, .. } => {
                let mut reply = reply.clone();
                let _ = reply.try_send(ops::ConflictDecision {
                    choice: ops::ConflictChoice::Skip,
                    apply_to_all: true,
                });
                if let Some(pending) = self.pending_open.as_mut() {
                    pending.conflicted = true;
                }
                Some(Task::none())
            }
            // The errors follow, and say it for a download.
            ops::OpEvent::CancelledWithErrors => Some(Task::none()),
            ops::OpEvent::Finished { errors, .. } => {
                let cancelled = self
                    .active_op
                    .as_ref()
                    .is_some_and(ops::OpRequest::cancel_requested);
                let pending = self.pending_open.take()?;
                self.clear_active_op();
                if pending.conflicted {
                    let failures = pending
                        .request
                        .sources
                        .iter()
                        .map(|location| Failure::at(location, Cause::from(tr!("open-conflict"))))
                        .collect();
                    return Some(self.abandon(pending, failures));
                }
                // The download may have ended before the Cancel was
                // noticed. Opening is still to come, so it doesn't happen.
                if cancelled && errors.is_empty() {
                    let failures = pending
                        .request
                        .sources
                        .iter()
                        .map(|location| Failure::at(location, Cause::from(tr!("open-cancelled"))))
                        .collect();
                    return Some(self.abandon(pending, failures));
                }
                if !errors.is_empty() {
                    for (location, err) in errors {
                        eprintln!("skidbladnir: downloading {location}: {err}");
                    }
                    let mut failures: Vec<Failure> = errors
                        .iter()
                        .map(|(location, err)| Failure::at(location, err.clone()))
                        .collect();
                    if cancelled {
                        // The others didn't fail, but they don't open either.
                        let others = pending.request.sources.iter().filter(|source| {
                            !errors.iter().any(|(location, _)| location == *source)
                        });
                        failures.extend(others.map(|location| {
                            Failure::at(location, Cause::from(tr!("open-cancelled")))
                        }));
                    }
                    return Some(self.abandon(pending, failures));
                }
                let names: Vec<OsString> = pending
                    .request
                    .sources
                    .iter()
                    .filter_map(|location| location.path.file_name().map(OsString::from))
                    .collect();
                let (slot, request, sizes) = (pending.slot, pending.request, pending.sizes);
                let sealed_slot = slot.clone();
                Some(Task::perform(
                    async move {
                        blocking(move || open_copy::seal(&sealed_slot, &names, &sizes))
                            .await
                            .map_err(open_copy::SlotError::into_vfs)
                    },
                    move |result| {
                        Message::RemoteOpen(OpenMessage::Sealed(
                            request.clone(),
                            slot.clone(),
                            result,
                        ))
                    },
                ))
            }
            ops::OpEvent::Cancelled => {
                let pending = self.pending_open.take()?;
                self.clear_active_op();
                let failures = pending
                    .request
                    .sources
                    .iter()
                    .map(|location| Failure::at(location, Cause::from(tr!("open-cancelled"))))
                    .collect();
                Some(self.abandon(pending, failures))
            }
            _ => None,
        }
    }

    /// Drops the engine's per-op state once the download has ended.
    fn clear_active_op(&mut self) {
        self.active_op = None;
        self.active_op_progress = None;
        self.pending_conflict = None;
        self.pending_link_conflict = None;
    }

    /// Reports `failures` of a download and deletes its slot (and with it
    /// any partial file). Nothing is launched.
    fn abandon(&mut self, pending: PendingOpen, failures: Vec<Failure>) -> Task<Message> {
        self.report_failures(
            pending.request.incident,
            pending.request.launch.operation(),
            failures,
        );
        remove_slot_task(pending.slot)
    }

    /// Step 5: launch the app on the sealed copies, then show the caveat;
    /// deletes the slot when no application ended up holding the copy.
    fn remote_open_sealed(
        &mut self,
        request: OpenRequest,
        slot: PathBuf,
        result: Result<Vec<SealedCopy>, VfsError>,
    ) -> Task<Message> {
        match self.launch_and_report(request, slot, result) {
            Some(unused) => remove_slot_task(unused),
            None => Task::none(),
        }
    }

    /// The synchronous half of [`Self::remote_open_sealed`]: launches and
    /// reports, and returns the slot to delete (`None`: an app holds it).
    fn launch_and_report(
        &mut self,
        request: OpenRequest,
        slot: PathBuf,
        result: Result<Vec<SealedCopy>, VfsError>,
    ) -> Option<PathBuf> {
        let operation = request.launch.operation();
        let copies = match result {
            Ok(copies) if copies.len() == request.sources.len() => copies,
            other => {
                let cause = match other {
                    Ok(_) => VfsError::Other {
                        message: tr!("failure-reason-unknown"),
                    },
                    Err(err) => err,
                };
                let failures = request
                    .sources
                    .iter()
                    .map(|location| Failure::at(location, cause.clone()))
                    .collect();
                self.report_failures(request.incident, operation, failures);
                return Some(slot);
            }
        };

        let terminal = core::apps::resolve_terminal_from_env(self.terminal.as_deref());
        let mut failures = Vec::new();
        // The files an application was started for.
        let mut opened: Vec<&Location> = Vec::new();
        match &request.launch {
            Launch::Default => {
                for (source, copy) in request.sources.iter().zip(&copies) {
                    let mimetype = self.copy_mimetype(copy);
                    let Some(entry) = self.apps_db.default_for(&mimetype) else {
                        eprintln!("skidbladnir: no app is associated with {mimetype} for {source}");
                        failures.push(Failure::at(source, Cause::NoDefaultApp));
                        continue;
                    };
                    match core::apps::open(entry, std::slice::from_ref(&copy.path), &terminal) {
                        Ok(()) => opened.push(source),
                        Err(err) => {
                            eprintln!("skidbladnir: could not open {source}: {err}");
                            failures.push(Failure::at(source, Cause::launch(&err)));
                        }
                    }
                }
            }
            Launch::With(desktop_id) => {
                let paths: Vec<PathBuf> = copies.iter().map(|copy| copy.path.clone()).collect();
                match self.apps_db.entry(desktop_id).cloned() {
                    None => failures.extend(request.sources.iter().map(|source| {
                        Failure::at(source, Cause::AppUninstalled).to(desktop_id.as_str())
                    })),
                    Some(entry) => match core::apps::open(&entry, &paths, &terminal) {
                        Ok(()) => opened.extend(&request.sources),
                        Err(err) => failures.extend(request.sources.iter().map(|source| {
                            Failure::at(source, Cause::launch(&err)).to(entry_name(&entry))
                        })),
                    },
                }
            }
            Launch::Custom(exec) => {
                let paths: Vec<PathBuf> = copies.iter().map(|copy| copy.path.clone()).collect();
                let argvs = core::apps::build_argv(exec, &paths);
                // One program per file, or one for all of them.
                let one_each = argvs.len() == request.sources.len();
                for (index, argv) in argvs.into_iter().enumerate() {
                    let Some((program, args)) = argv.split_first() else {
                        continue;
                    };
                    match core::apps::spawn_argv(program, args) {
                        Ok(()) if one_each => opened.extend(request.sources.get(index)),
                        Ok(()) => opened.extend(&request.sources),
                        Err(err) => {
                            eprintln!("skidbladnir: custom action \"{exec}\" failed: {err}");
                            failures.push(Failure::new(program.clone(), Cause::launch(&err)));
                        }
                    }
                }
            }
        }

        // The caveat: one entry per copy, so several read "Opened read-only
        // copies of 3 items". It stays until it is dismissed or another open
        // replaces it. Failures are reported after it, so they are on top.
        let nothing_launched = opened.is_empty();
        let caveats = opened
            .into_iter()
            .map(|source| Failure::at(source, Cause::from(String::new())))
            .collect();
        self.report_failures(request.incident, Operation::OpenedCopy, caveats);
        self.report_failures(request.incident, operation, failures);
        // No application holds the copy when nothing launched: nothing to
        // protect, so it goes.
        nothing_launched.then_some(slot)
    }

    /// The mimetype to open a downloaded copy with: the name's own type
    /// when it has one, else a sniff of the copy's head.
    fn copy_mimetype(&self, copy: &SealedCopy) -> String {
        let name = copy.path.file_name().unwrap_or_default();
        let by_name = self.mime_db.guess(name, None);
        if core::mime::needs_sniff(&by_name) {
            self.mime_db.guess(name, copy.head.as_deref())
        } else {
            by_name
        }
    }
}

fn entry_name(entry: &DesktopEntry) -> &str {
    entry.name.as_str()
}

/// The startup task: remove slots left by earlier runs that are older than
/// `open_copy::STALE_AFTER`. `root` is where the copies are kept.
pub(super) fn startup_sweep(root: Option<PathBuf>) -> Task<Message> {
    Task::perform(
        blocking(move || {
            // No cache directory: nothing was ever stored, nothing to sweep.
            let Some(root) = root else {
                return Ok(0);
            };
            Ok(open_copy::sweep_stale(
                &root,
                std::time::SystemTime::now(),
                open_copy::STALE_AFTER,
                open_copy::current_uid(),
            ))
        }),
        |_| Message::Noop,
    )
}

fn remove_slot_task(slot: PathBuf) -> Task<Message> {
    Task::perform(
        blocking(move || {
            open_copy::remove_slot(&slot);
            Ok::<(), open_copy::SlotError>(())
        }),
        |_| Message::Noop,
    )
}

/// Runs blocking `std::fs` work off the UI thread. A worker that panicked
/// comes back as an I/O error rather than propagating.
///
/// Teaching note: `spawn_blocking` moves the closure onto tokio's pool of
/// threads meant for blocking calls, so the UI thread never waits on the
/// disk. It returns a `JoinHandle`; awaiting that gives
/// `Result<closure's result, JoinError>`.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, open_copy::SlotError> + Send + 'static,
) -> Result<T, open_copy::SlotError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(join_err) => Err(open_copy::SlotError::Io(std::io::Error::other(
            join_err.to_string(),
        ))),
    }
}

/// The capabilities of `location`'s backend. A location with no backend
/// (a disconnected server) is treated as having none, so it is routed
/// through `prepare`, which then words "no backend", rather than being
/// handed to an app as a path that means nothing locally.
fn caps_of(location: &Location) -> Caps {
    modules::resolve(location)
        .map(|backend| backend.caps())
        .unwrap_or_else(Caps::empty)
}

/// The result of [`partition`].
#[derive(Debug, Default, PartialEq, Eq)]
struct Partition {
    /// Open in place, as before.
    direct: Vec<Location>,
    /// Download a copy first.
    download: Vec<Location>,
    /// Names that must not become local files.
    refused: Vec<Location>,
}

/// Sorts `locations` by `open_plan`, keeping order within each group. Pure:
/// the capability lookup is injected.
fn partition(locations: Vec<Location>, caps_of: impl Fn(&Location) -> Caps) -> Partition {
    let mut split = Partition::default();
    for location in locations {
        match open_copy::open_plan(caps_of(&location), &location) {
            OpenPlan::Direct(_) => split.direct.push(location),
            OpenPlan::DownloadFirst { .. } => split.download.push(location),
            OpenPlan::Refused(_) => split.refused.push(location),
        }
    }
    split
}

/// Names that would land on the same file in one slot, so a conflict can
/// never arise: returns the indices of every source after the first with a
/// given name. Pure.
fn duplicate_name_indices(sources: &[Location]) -> Vec<usize> {
    let mut seen = std::collections::HashSet::new();
    sources
        .iter()
        .enumerate()
        .filter(|(_, source)| !seen.insert(source.path.file_name().map(OsString::from)))
        .map(|(index, _)| index)
        .collect()
}

/// Step 2: checks every source is a downloadable file, that the cache
/// folder has room for all of them, then creates the slot under `root`.
/// `backend_for` is injected so tests use fake backends (it is asked for
/// the local backend too, to read the cache folder's free space).
async fn prepare<F>(
    sources: Vec<Location>,
    root: Option<PathBuf>,
    backend_for: F,
) -> Result<Prepared, Vec<Failure>>
where
    F: Fn(&Location) -> Option<Box<dyn Backend>>,
{
    let mut failures = Vec::new();
    let mut sizes = Vec::with_capacity(sources.len());
    for source in &sources {
        let Some(backend) = backend_for(source) else {
            let err = VfsError::Other {
                message: tr!("error-no-backend", scheme = source.scheme.as_str()),
            };
            failures.push(Failure::at(source, err));
            continue;
        };
        match backend.metadata(source).await {
            // A folder is never downloaded: the copy engine would walk
            // everything in it. (A symlink is classified as a symlink, never
            // followed into a folder, so it cannot trigger a walk either.)
            Ok(entry) if entry.kind == EntryKind::Directory => {
                let err = VfsError::IsADirectory {
                    location: source.to_string(),
                };
                failures.push(Failure::at(source, err));
            }
            // A symlink's reported size is the link's, not the target's:
            // not usable to verify the download.
            Ok(entry) if entry.is_symlink => sizes.push(None),
            Ok(entry) => sizes.push(Some(entry.size)),
            Err(err) => failures.push(Failure::at(source, err)),
        }
    }
    for index in duplicate_name_indices(&sources) {
        if let Some(source) = sources.get(index) {
            let err = VfsError::Other {
                message: tr!("open-duplicate-name"),
            };
            failures.push(Failure::at(source, err));
        }
    }
    if !failures.is_empty() {
        return Err(failures);
    }
    let fail_all = |err: VfsError| -> Vec<Failure> {
        sources
            .iter()
            .map(|source| Failure::at(source, err.clone()))
            .collect()
    };
    let Some(root) = root else {
        return Err(fail_all(open_copy::SlotError::NoCacheDir.into_vfs()));
    };
    let slot = match blocking(move || open_copy::create_slot(&root)).await {
        Ok(slot) => slot,
        Err(err) => return Err(fail_all(err.into_vfs())),
    };

    // Refuse before downloading when the cache folder is known not to have
    // room. An unknown answer (no statfs) does not block the open.
    // Saturating: server-reported sizes are untrusted, and a plain sum
    // could overflow (panic in debug, wrap past the check in release).
    let needed: u64 = sizes
        .iter()
        .flatten()
        .fold(0u64, |total, size| total.saturating_add(*size));
    let here = Location::local(slot.clone());
    if let Some(backend) = backend_for(&here)
        && let Ok(stats) = backend.statfs(&here).await
        && needed > stats.available
    {
        let remove = slot.clone();
        let _ = blocking(move || {
            open_copy::remove_slot(&remove);
            Ok::<(), open_copy::SlotError>(())
        })
        .await;
        return Err(fail_all(VfsError::Other {
            message: tr!("open-no-space"),
        }));
    }
    Ok(Prepared { slot, sizes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use skidbladnir::core::fs::entry::FileEntry;
    use skidbladnir::core::vfs::FakeBackend;

    fn remote(path: &str) -> Location {
        Location {
            scheme: "fake".to_owned(),
            authority: Some("host".to_owned()),
            path: PathBuf::from(path),
        }
    }

    fn entry(name: &str, kind: EntryKind) -> FileEntry {
        FileEntry {
            name: OsString::from(name),
            kind,
            size: 3,
            modified: None,
            is_symlink: false,
            mode: None,
        }
    }

    fn fake() -> FakeBackend {
        FakeBackend::new().with_dir(
            "/srv",
            vec![
                entry("note.txt", EntryKind::File),
                entry("album", EntryKind::Directory),
            ],
        )
    }

    fn scratch_root(tag: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!(
                "skidbladnir-remote-open-{tag}-{}",
                std::process::id()
            ))
            .join("files")
            .join("open")
    }

    #[test]
    fn local_locations_stay_direct_and_remote_ones_download() {
        let local = Location::local("/home/me/a.txt");
        let remote_file = remote("/srv/note.txt");
        let split = partition(vec![local.clone(), remote_file.clone()], |l| {
            if l.is_local() {
                Caps::LOCAL_PATH
            } else {
                Caps::empty()
            }
        });
        assert_eq!(split.direct, vec![local]);
        assert_eq!(split.download, vec![remote_file]);
        assert!(split.refused.is_empty());
    }

    #[test]
    fn a_fake_backend_without_local_path_is_a_download() {
        let backend = fake();
        let split = partition(vec![remote("/srv/note.txt")], |_| backend.caps());
        assert_eq!(split.download.len(), 1);
        assert!(split.direct.is_empty());
    }

    #[test]
    fn a_rootless_location_is_refused_not_downloaded() {
        let split = partition(vec![remote("/")], |_| Caps::empty());
        assert_eq!(split.refused.len(), 1);
        assert!(split.download.is_empty() && split.direct.is_empty());
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
    }

    /// The scratch tree's top (parent of `files`), for cleanup.
    fn scratch_top(root: &Path) -> PathBuf {
        root.parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| root.to_path_buf())
    }

    use std::path::Path;

    #[test]
    fn a_file_is_prepared_into_a_private_slot_with_its_reported_size() {
        let root = scratch_root("ok");
        let prepared = runtime()
            .block_on(prepare(
                vec![remote("/srv/note.txt")],
                Some(root.clone()),
                |_| Some(Box::new(fake())),
            ))
            .expect("a slot");
        assert!(prepared.slot.starts_with(&root) && prepared.slot.is_dir());
        assert_eq!(prepared.sizes, vec![Some(3)]);
        let _ = std::fs::remove_dir_all(scratch_top(&root));
    }

    #[test]
    fn a_folder_is_never_downloaded_and_nothing_is_created() {
        let root = scratch_root("dir");
        let failures = runtime()
            .block_on(prepare(
                vec![remote("/srv/album")],
                Some(root.clone()),
                |_| Some(Box::new(fake())),
            ))
            .expect_err("a folder must be refused");
        assert_eq!(failures.len(), 1);
        assert!(matches!(
            failures[0].cause,
            Cause::Vfs(VfsError::IsADirectory { .. })
        ));
        assert!(!root.exists(), "no slot for a refused open");
    }

    #[test]
    fn a_missing_file_and_a_missing_backend_are_both_reported() {
        let root = scratch_root("missing");
        let rt = runtime();
        let missing = rt
            .block_on(prepare(
                vec![remote("/srv/gone.txt")],
                Some(root.clone()),
                |_| Some(Box::new(fake())),
            ))
            .expect_err("missing file");
        assert!(matches!(
            missing[0].cause,
            Cause::Vfs(VfsError::NotFound { .. })
        ));
        let no_backend = rt
            .block_on(prepare(
                vec![remote("/srv/note.txt")],
                Some(root.clone()),
                |_| None,
            ))
            .expect_err("no backend");
        assert_eq!(no_backend.len(), 1);
        assert!(!root.exists());
    }

    #[test]
    fn every_failing_source_is_reported_under_one_call() {
        let root = scratch_root("several");
        let failures = runtime()
            .block_on(prepare(
                vec![
                    remote("/srv/album"),
                    remote("/srv/gone.txt"),
                    remote("/srv/note.txt"),
                ],
                Some(root.clone()),
                |_| Some(Box::new(fake())),
            ))
            .expect_err("two of three fail");
        assert_eq!(failures.len(), 2);
    }

    #[test]
    fn two_files_with_the_same_name_cannot_be_opened_together() {
        // Different folders, same file name: they would share one slot file.
        assert_eq!(
            duplicate_name_indices(&[remote("/a/x.txt"), remote("/b/y.txt"), remote("/b/x.txt")]),
            vec![2]
        );
        assert!(duplicate_name_indices(&[remote("/a/x"), remote("/a/y")]).is_empty());
        let root = scratch_root("dups");
        let backend = FakeBackend::new().with_dir("/srv", vec![entry("note.txt", EntryKind::File)]);
        let two = vec![remote("/srv/note.txt"), remote("/srv/note.txt")];
        let failures = runtime()
            .block_on(prepare(two, Some(root.clone()), move |_| {
                Some(Box::new(
                    FakeBackend::new().with_dir("/srv", vec![entry("note.txt", EntryKind::File)]),
                ))
            }))
            .expect_err("duplicate names");
        drop(backend);
        assert_eq!(failures.len(), 1);
        assert!(!root.exists(), "nothing is created for a refused open");
    }

    #[test]
    fn no_cache_directory_refuses_the_open_with_wording() {
        let failures = runtime()
            .block_on(prepare(vec![remote("/srv/note.txt")], None, |_| {
                Some(Box::new(fake()))
            }))
            .expect_err("no cache dir");
        let sentence = core::failure::describe(Operation::Open, &failures[0]);
        assert!(sentence.contains("cache"), "{sentence}");
    }

    #[test]
    fn a_download_bigger_than_the_free_space_is_refused_before_it_starts() {
        let root = scratch_root("space");
        let tight = |_: &Location| -> Option<Box<dyn Backend>> {
            Some(Box::new(
                FakeBackend::new()
                    .with_caps(Caps::STATFS)
                    .with_stats(skidbladnir::core::vfs::FsStats {
                        total: 100,
                        free: 2,
                        available: 2,
                    })
                    .with_dir("/srv", vec![entry("note.txt", EntryKind::File)]),
            ))
        };
        let failures = runtime()
            .block_on(prepare(
                vec![remote("/srv/note.txt")],
                Some(root.clone()),
                tight,
            ))
            .expect_err("3 bytes needed, 2 available");
        let sentence = core::failure::describe(Operation::Open, &failures[0]);
        assert!(sentence.contains("free space"), "{sentence}");
        let leftover = std::fs::read_dir(&root).map(|d| d.count()).unwrap_or(0);
        assert_eq!(leftover, 0, "the slot is removed again");
        let _ = std::fs::remove_dir_all(scratch_top(&root));
    }

    #[test]
    fn each_launch_words_its_own_operation() {
        assert_eq!(Launch::Default.operation(), Operation::Open);
        assert_eq!(
            Launch::With("x.desktop".into()).operation(),
            Operation::OpenWith
        );
        assert_eq!(
            Launch::Custom("x %f".into()).operation(),
            Operation::RunAction
        );
    }

    #[test]
    fn the_caveat_uses_the_wording_the_issue_asks_for() {
        let failure = Failure::new("x", Cause::from(String::new()));
        assert_eq!(
            core::failure::describe(Operation::OpenedCopy, &failure),
            "Opened a read-only copy of “x” — changes won't be saved to the server."
        );
        let summary =
            core::failure::summarize(Operation::OpenedCopy, &[failure.clone(), failure], 2)
                .expect("summary");
        assert_eq!(
            summary.headline,
            "Opened read-only copies of 2 items — changes won't be saved to the server."
        );
    }

    // --- the intercept, on a real `App` ---

    fn app() -> App {
        App::new(
            skidbladnir::config::Config::default(),
            skidbladnir::cli::Cli::default(),
            skidbladnir::core::state::Store::default(),
        )
        .0
    }

    /// Makes `app` look like a download of `remote_path` is running.
    fn start_download(app: &mut App, slot: &Path) -> ops::OpId {
        let id = app.op_ids.alloc();
        let source = remote("/srv/note.txt");
        app.active_op = Some(ops::OpRequest::new(
            id,
            ops::OpKind::Copy,
            vec![source.clone()],
            Location::local(slot.to_path_buf()),
        ));
        app.pending_open = Some(PendingOpen {
            op: id,
            request: OpenRequest {
                incident: Incident::mint(),
                launch: Launch::Default,
                sources: vec![source],
            },
            slot: slot.to_path_buf(),
            sizes: vec![Some(3)],
            conflicted: false,
        });
        id
    }

    #[test]
    fn an_ordinary_copy_is_left_to_the_generic_handler() {
        let mut app = app();
        // A paste is running; no open is pending.
        let id = app.op_ids.alloc();
        app.active_op = Some(ops::OpRequest::new(
            id,
            ops::OpKind::Copy,
            vec![Location::local("/a")],
            Location::local("/b"),
        ));
        for event in [
            ops::OpEvent::Started {
                files_total: 1,
                bytes_total: 1,
            },
            ops::OpEvent::Finished {
                errors: Vec::new(),
                omitted: 0,
            },
            ops::OpEvent::Cancelled,
        ] {
            assert!(app.remote_open_event(&event).is_none());
        }
        assert!(app.active_op.is_some(), "the paste is untouched");

        // An open is pending, but the running op is a different one.
        let slot = std::env::temp_dir();
        start_download(&mut app, &slot);
        let other = app.op_ids.alloc();
        app.active_op = Some(ops::OpRequest::new(
            other,
            ops::OpKind::Copy,
            vec![Location::local("/a")],
            Location::local("/b"),
        ));
        assert!(
            app.remote_open_event(&ops::OpEvent::Finished {
                errors: Vec::new(),
                omitted: 0
            })
            .is_none()
        );
        assert!(app.pending_open.is_some(), "the open is still waiting");
    }

    /// A server's link names a path on the server. Made again in the slot it
    /// would lead to a file of this computer, which would then be opened.
    #[tokio::test]
    async fn a_download_never_makes_a_link() {
        use iced::futures::StreamExt;
        let root = scratch_root("links");
        let slot = root.join("slot");
        std::fs::create_dir_all(&slot).unwrap();
        for target in ["gone", "slot"] {
            let link = root.join(format!("to-{target}"));
            std::os::unix::fs::symlink(target, &link).unwrap();
            let mut app = app();
            let request = OpenRequest {
                incident: Incident::mint(),
                launch: Launch::Default,
                sources: vec![Location::local(&link)],
            };
            let prepared = Prepared {
                slot: slot.clone(),
                sizes: vec![None],
            };
            let _ = app.remote_open_prepared(request, Ok(prepared));
            let op = app.active_op.clone().expect("the download is submitted");
            let mut events = ops::run(&op);
            let mut failed = 0;
            while let Some(event) = events.next().await {
                if let ops::OpEvent::Finished { errors, .. } = event {
                    failed = errors.len();
                }
            }
            assert_eq!(failed, 1, "{target}");
            assert_eq!(std::fs::read_dir(&slot).unwrap().count(), 0, "{target}");
        }
        std::fs::remove_dir_all(scratch_top(&root)).unwrap();
    }

    #[test]
    fn a_cancel_as_the_download_ends_still_opens_nothing() {
        let mut app = app();
        let slot = std::env::temp_dir().join(format!(
            "skidbladnir-remote-open-late-cancel-{}",
            std::process::id()
        ));
        start_download(&mut app, &slot);
        if let Some(request) = &app.active_op {
            request.request_cancel();
        }
        // The copy was complete before it noticed.
        let handled = app.remote_open_event(&ops::OpEvent::Finished {
            errors: Vec::new(),
            omitted: 0,
        });
        assert!(handled.is_some() && app.pending_open.is_none());
        let notice = app.error_notice.notice().expect("a notice");
        assert!(notice.summary().headline.contains("cancelled"));
    }

    #[test]
    fn a_cancelled_download_with_errors_says_nothing_of_a_copy_of_its_own() {
        let mut app = app();
        let slot = std::env::temp_dir();
        start_download(&mut app, &slot);
        let handled = app.remote_open_event(&ops::OpEvent::CancelledWithErrors);
        assert!(handled.is_some() && !app.error_notice.is_showing());
        assert!(app.pending_open.is_some(), "the errors are still to come");
    }

    #[test]
    fn a_cancelled_download_with_errors_also_names_the_files_that_will_not_open() {
        let mut app = app();
        let slot = std::env::temp_dir().join(format!(
            "skidbladnir-remote-open-cancel-errors-{}",
            std::process::id()
        ));
        start_download(&mut app, &slot);
        if let Some(pending) = app.pending_open.as_mut() {
            pending.request.sources.push(remote("/srv/other.txt"));
        }
        if let Some(request) = &app.active_op {
            request.request_cancel();
        }
        let _ = app.remote_open_event(&ops::OpEvent::Finished {
            errors: vec![(remote("/srv/note.txt"), VfsError::PathTooLong)],
            omitted: 0,
        });
        let notice = app.error_notice.notice().expect("a notice");
        assert_eq!(notice.total(), 2);
        let other = &notice.summary().details[1];
        assert!(other.contains("other.txt") && other.contains("cancelled"));
    }

    #[test]
    fn a_conflict_during_an_open_is_skipped_and_fails_the_open_never_prompts() {
        let mut app = app();
        let slot = std::env::temp_dir();
        start_download(&mut app, &slot);
        let (reply, mut answers) = futures::channel::mpsc::channel(1);
        let source = remote("/srv/note.txt");
        let handled = app.remote_open_event(&ops::OpEvent::Conflict {
            conflict: ops::Conflict {
                source: source.clone(),
                dest: Location::local("/x"),
            },
            reply,
        });
        assert!(handled.is_some(), "the open's intercept takes it");
        assert!(app.pending_conflict.is_none(), "no dialog is opened");
        let decision = answers.try_recv().expect("a decision");
        assert_eq!(decision.choice, ops::ConflictChoice::Skip);

        // When the engine finishes, the open is failed, not launched.
        let finished = app.remote_open_event(&ops::OpEvent::Finished {
            errors: Vec::new(),
            omitted: 0,
        });
        assert!(finished.is_some());
        assert!(app.pending_open.is_none() && app.active_op.is_none());
        let notice = app.error_notice.notice().expect("a failure notice");
        assert_eq!(notice.operation(), Operation::Open);
    }

    #[test]
    fn a_failed_download_launches_nothing_and_reports() {
        let mut app = app();
        start_download(&mut app, &std::env::temp_dir());
        let err = VfsError::Other {
            message: "disk full (os error 28)".to_owned(),
        };
        let task = app.remote_open_event(&ops::OpEvent::Finished {
            errors: vec![(remote("/srv/note.txt"), err)],
            omitted: 0,
        });
        assert!(task.is_some());
        let notice = app.error_notice.notice().expect("a notice");
        assert!(notice.summary().headline.contains("note.txt"));
        assert!(app.pending_open.is_none());
    }

    #[test]
    fn an_open_refused_at_once_never_hides_a_failure() {
        super::super::failures::refusal_checks::assert_refusal_never_hides_a_failure(
            |_| {},
            |app| {
                let launch = Launch::Custom("/nonexistent/program %f".to_owned());
                let _ = app.divert_remote(vec![remote("/srv/note.txt")], launch);
            },
        );
    }

    #[test]
    fn an_open_refused_after_preparing_never_hides_a_failure() {
        super::super::failures::refusal_checks::assert_refusal_never_hides_a_failure(
            |_| {},
            |app| {
                let request = OpenRequest {
                    incident: Incident::mint(),
                    launch: Launch::Default,
                    sources: vec![remote("/srv/note.txt")],
                };
                let prepared = Prepared {
                    slot: PathBuf::from("/nonexistent/slot"),
                    sizes: vec![Some(3)],
                };
                // The returned task (removing the slot) is never run.
                let _ = app.remote_open_prepared(request, Ok(prepared));
                assert!(app.pending_open.is_none(), "the open was refused");
            },
        );
    }

    /// Work that started while the file was being looked at: the download is
    /// refused, and the private folder made for it goes too.
    #[tokio::test]
    async fn a_download_that_is_ready_during_other_work_is_refused_and_leaves_nothing() {
        use iced::futures::StreamExt;

        let base = scratch_root("ready-while-busy");
        let slot = open_copy::create_slot(&base).expect("slot");
        std::fs::write(slot.join("note.txt"), b"abc").expect("file");
        let mut app = app();
        let work = crate::app::test_support::other_work(&mut app);
        assert!(app.active_op.is_none(), "it is not an engine operation");

        let request = OpenRequest {
            incident: Incident::mint(),
            launch: Launch::Default,
            sources: vec![remote("/srv/note.txt")],
        };
        let ready = |slot: &Path| {
            let prepared = Prepared {
                slot: slot.to_path_buf(),
                sizes: vec![Some(3)],
            };
            Message::RemoteOpen(OpenMessage::Prepared(request.clone(), Ok(prepared)))
        };
        let task = app.update(ready(&slot));

        assert!(app.active_op.is_none(), "no download starts");
        assert!(app.pending_open.is_none());
        let notice = app.error_notice.notice().expect("a notice");
        assert_eq!(notice.operation(), Operation::Open);
        assert_eq!(
            notice.summary().headline,
            "Couldn't open “note.txt”: another file operation is still running."
        );
        let mut cleanup = iced_test::runtime::task::into_stream(task).expect("a clean-up");
        while cleanup.next().await.is_some() {}
        assert!(!slot.exists(), "nothing is left behind");

        // Once that work is over the same message starts the download.
        drop(work);
        let _ = app.update(ready(&slot));
        assert!(app.active_op.is_some() && app.pending_open.is_some());
        let _ = std::fs::remove_dir_all(scratch_top(&base));
    }

    /// One open of two files: one can't be opened at all, the other only has
    /// to wait. Neither answer may stand in for the other.
    #[test]
    fn an_open_with_a_failure_and_a_refusal_shows_both() {
        let mut screen = crate::app::test_support::Screen::new(app(), 1100.0, 720.0);
        super::super::failures::refusal_checks::start_op(&mut screen.app);
        let _ = screen.app.divert_remote(
            vec![remote("/"), remote("/srv/note.txt")],
            Launch::Custom("/nonexistent/program %f".to_owned()),
        );
        assert!(screen.find_starting("Couldn't run “fake://").is_some());
        assert!(screen.find_starting("Couldn't run “note.txt”").is_some());
    }

    #[test]
    fn a_failed_launch_removes_the_slot() {
        let base = scratch_root("launch-fail");
        let slot = open_copy::create_slot(&base).expect("slot");
        std::fs::write(slot.join("note.txt"), b"abc").expect("file");
        let sealed =
            open_copy::seal(&slot, &[OsString::from("note.txt")], &[Some(3)]).expect("seal");
        let mut app = app();
        let request = OpenRequest {
            incident: Incident::mint(),
            // Runs a program that does not exist, so the launch fails.
            launch: Launch::Custom("/nonexistent/skidbladnir-test-program %f".to_owned()),
            sources: vec![remote("/srv/note.txt")],
        };
        let unused = app.launch_and_report(request, slot.clone(), Ok(sealed));
        let notice = app.error_notice.notice().expect("a failure, not a caveat");
        assert_eq!(notice.operation(), Operation::RunAction);
        // The slot is handed back for deletion; the delete itself is
        // `remove_slot`, which also removes a sealed (0500) slot.
        assert_eq!(unused.as_deref(), Some(slot.as_path()));
        open_copy::remove_slot(&slot);
        assert!(!slot.exists(), "nothing holds the copy, so it is deleted");
        let _ = std::fs::remove_dir_all(scratch_top(&base));
    }

    #[test]
    fn a_file_no_app_opens_does_not_hide_the_read_only_warning_of_another() {
        let base = scratch_root("one-of-two");
        let slot = open_copy::create_slot(&base).expect("slot");
        let names = [OsString::from("a.txt"), OsString::from("b.html")];
        for name in &names {
            std::fs::write(slot.join(name), b"abc").expect("file");
        }
        let sealed = open_copy::seal(&slot, &names, &[Some(3); 2]).expect("seal");

        // An app database that opens the first file's type and nothing else.
        let mut app = app();
        let opens = app.mime_db.guess(&names[0], None);
        assert_ne!(opens, app.mime_db.guess(&names[1], None));
        let data = scratch_top(&base).join("data");
        std::fs::create_dir_all(data.join("applications")).expect("dir");
        std::fs::write(
            data.join("applications/viewer.desktop"),
            format!("[Desktop Entry]\nName=Viewer\nExec=true %f\nMimeType={opens};\n"),
        )
        .expect("desktop entry");
        std::fs::write(
            data.join("mimeapps.list"),
            format!("[Default Applications]\n{opens}=viewer.desktop\n"),
        )
        .expect("mimeapps");
        let dirs = [data];
        app.apps_db = core::apps::AppsDb::build(&dirs, &dirs);

        let request = OpenRequest {
            incident: Incident::mint(),
            launch: Launch::Default,
            sources: vec![remote("/srv/a.txt"), remote("/srv/b.html")],
        };
        let unused = app.launch_and_report(request, slot.clone(), Ok(sealed));
        assert_eq!(unused, None, "an app holds one of the copies");
        let shown: Vec<_> = app
            .error_notice
            .notices()
            .map(|notice| (notice.operation(), notice.summary().headline.as_str()))
            .collect();
        let [(Operation::Open, failure), (Operation::OpenedCopy, caveat)] = shown[..] else {
            panic!("the failure, then the warning: {shown:?}");
        };
        assert!(failure.contains("“b.html”"), "{failure}");
        assert!(caveat.contains("“a.txt”"), "{caveat}");
        open_copy::remove_slot(&slot);
        let _ = std::fs::remove_dir_all(scratch_top(&base));
    }

    #[test]
    fn a_truncated_seal_failure_is_reported_and_the_slot_removed() {
        let base = scratch_root("seal-fail");
        let slot = open_copy::create_slot(&base).expect("slot");
        std::fs::write(slot.join("note.txt"), b"ab").expect("file");
        let result = open_copy::seal(&slot, &[OsString::from("note.txt")], &[Some(3)])
            .map_err(open_copy::SlotError::into_vfs);
        let mut app = app();
        let request = OpenRequest {
            incident: Incident::mint(),
            launch: Launch::Default,
            sources: vec![remote("/srv/note.txt")],
        };
        let unused = app.launch_and_report(request, slot.clone(), result);
        let notice = app.error_notice.notice().expect("a notice");
        assert!(notice.summary().headline.contains("complete"));
        assert_eq!(unused.as_deref(), Some(slot.as_path()));
        open_copy::remove_slot(&slot);
        assert!(!slot.exists());
        let _ = std::fs::remove_dir_all(scratch_top(&base));
    }

    #[test]
    fn huge_reported_sizes_do_not_overflow_the_space_check() {
        let root = scratch_root("huge");
        let huge = |_: &Location| -> Option<Box<dyn Backend>> {
            let mut big = entry("a.bin", EntryKind::File);
            big.size = u64::MAX;
            let mut big2 = entry("b.bin", EntryKind::File);
            big2.size = u64::MAX;
            Some(Box::new(
                FakeBackend::new()
                    .with_caps(Caps::STATFS)
                    .with_stats(skidbladnir::core::vfs::FsStats {
                        total: u64::MAX,
                        free: u64::MAX - 1,
                        available: u64::MAX - 1,
                    })
                    .with_dir("/srv", vec![big, big2]),
            ))
        };
        let failures = runtime()
            .block_on(prepare(
                vec![remote("/srv/a.bin"), remote("/srv/b.bin")],
                Some(root.clone()),
                huge,
            ))
            .expect_err("two u64::MAX files cannot fit");
        let sentence = core::failure::describe(Operation::Open, &failures[0]);
        assert!(sentence.contains("free space"), "{sentence}");
        let _ = std::fs::remove_dir_all(scratch_top(&root));
    }
}
