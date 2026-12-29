//! The per-view watch [`Subscription`]: resolves the active `Location`'s
//! backend, and — if it can signal (`Backend::watch` returns `Some`) —
//! bridges its raw [`DirEvent`] stream into debounced `Vec<DirEvent>`
//! batches as [`Message::Watch`]. `DirectoryView::apply_watch_events`
//! (the `impl` block at the bottom of this file) is what actually mutates
//! `entries`/`selection` off of those; the top half of the file is only
//! the plumbing that gets a batch there.
//!
//! Backends without `Caps::WATCH` (`watch()` returns `None`, or nothing
//! resolves for the location's scheme at all) produce an empty stream here
//! — those backends' whole live-update story stays refresh-on-navigate +
//! F5 (CLAUDE.md), which `ui::header`'s conditional refresh button and the
//! existing `Action::Refresh` already cover. The app also reads them again
//! after file work (`src/app/reread.rs`); there is nothing else to wire up.
//!
//! The `impl DirectoryView` block at the bottom holds the receiving end:
//! `apply_watch_events` and the `Message::WatchRefreshed` arm.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use iced::Subscription;
use iced::futures::stream::{self, BoxStream, Stream, StreamExt};

use std::ffi::OsString;

use iced::Task;
use tokio::time::Instant;

use crate::core::fs::entry::FileEntry;
use crate::core::mounts;
use crate::core::vfs::{DirEvent, Location};

use super::{DirectoryView, Event, Message};

#[cfg(test)]
thread_local! {
    /// Rows looked at by name lookups, so a test can bound the work.
    pub(super) static ROWS_VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts `rows` looked at, in tests.
pub(super) fn visited(_rows: usize) {
    #[cfg(test)]
    ROWS_VISITED.with(|count| count.set(count.get() + _rows));
}

/// The quiet gap that ends a batch of watch events, which is flushed as one
/// [`Message::Watch`]. Bounds how often `DirectoryView` re-sorts during a
/// burst: once for the burst, not once per file.
const DEBOUNCE_WINDOW: Duration = Duration::from_millis(40);

/// The longest a batch waits after its first event, for a folder that never
/// goes quiet (a file being written to). A change still shows at once to the
/// eye, and such a folder costs at most ten batches a second.
const MAX_BATCH_WAIT: Duration = Duration::from_millis(100);

/// Hard cap on how many events one batch holds before it is flushed early.
const MAX_BATCH: usize = 256;

/// `Subscription::run_with`'s builder must be a bare `fn` pointer, not a
/// capturing closure — `data` (here, `location.clone()`) plus this pointer
/// together are the subscription's identity, which is how iced knows to
/// keep the underlying stream alive across re-renders of the *same*
/// location, and to tear it down and rebuild fresh the moment the view
/// navigates somewhere else (see `Subscription::run_with`'s docs). This
/// wrapper exists only so `DirectoryView::subscription` doesn't have to
/// name `build`'s function-pointer type itself.
///
/// `watch` is in the identity so that a watch that ended can be replaced, and
/// `waiting` so that a view whose folder could not be read listens to the
/// mount table instead.
pub fn subscription(
    location: &Location,
    watch: u64,
    waiting: bool,
    generation: u64,
) -> Subscription<Message> {
    Subscription::run_with((location.clone(), watch, waiting, generation), build)
}

fn build(
    (location, watch, waiting, generation): &(Location, u64, bool, u64),
) -> BoxStream<'static, Message> {
    let (location, watch) = (location.clone(), *watch);
    if *waiting {
        // Its first message comes once it listens, so nothing mounted
        // between the failed reading and now is missed.
        return mounts::watch(PathBuf::from(mounts::TABLE))
            .map(move |()| Message::MountsChanged(location.clone()))
            .boxed();
    }
    let location = &location;
    let Some(backend) = crate::modules::resolve(location) else {
        return stream::empty().boxed();
    };
    let Some(events) = backend.watch(location) else {
        return stream::empty().boxed();
    };
    let location = location.clone();
    let lost = Message::WatchLost(location.clone(), watch);
    // Said only here, where there is a watch: it may have failed to start.
    let started = Message::WatchStarted(location.clone(), *generation);
    stream::once(std::future::ready(started))
        .chain(debounced(events).map(move |events| Message::WatchedIn(location.clone(), events)))
        // Reached only if the watch ends by itself: a view that leaves the
        // folder drops the whole stream.
        .chain(stream::once(std::future::ready(lost)))
        .boxed()
}

#[cfg(test)]
pub(super) fn build_for_test(location: &Location, watch: u64) -> BoxStream<'static, Message> {
    build(&(location.clone(), watch, false, 0))
}

/// Groups a raw `DirEvent` stream into `Vec<DirEvent>` batches. A batch ends
/// after a quiet gap of [`DEBOUNCE_WINDOW`], at the latest [`MAX_BATCH_WAIT`]
/// after its first event, or at [`MAX_BATCH`] events.
///
/// Event-driven, not polling (CLAUDE.md's signal-never-poll rule): an idle
/// watch blocks on `events.next()` with nothing ticking — a timer only
/// exists while a batch is open.
pub fn debounced(
    events: BoxStream<'static, DirEvent>,
) -> impl Stream<Item = Vec<DirEvent>> + 'static {
    // `unfold` calls `step` once per batch, handing the source stream from
    // one call to the next.
    stream::unfold(events, step)
}

/// Collects the next batch. `None` ends the subscription: the source ended
/// (the watched folder is no longer at its place, see `Backend::watch`).
async fn step(
    mut events: BoxStream<'static, DirEvent>,
) -> Option<(Vec<DirEvent>, BoxStream<'static, DirEvent>)> {
    let mut batch = vec![events.next().await?];
    let latest = Instant::now() + MAX_BATCH_WAIT;
    while batch.len() < MAX_BATCH {
        // `timeout_at` takes what is ready before it looks at the clock, so
        // events that have already arrived still join the batch.
        let deadline = latest.min(Instant::now() + DEBOUNCE_WINDOW);
        match tokio::time::timeout_at(deadline, events.next()).await {
            Ok(Some(event)) => batch.push(event),
            // Ended mid-batch, or time is up: hand over what there is.
            Ok(None) | Err(_) => break,
        }
    }
    Some((batch, events))
}

impl DirectoryView {
    /// `Message::WatchStarted`: from now on every change is reported.
    pub(super) fn on_watch_started(&mut self, location: Location, generation: u64) {
        // Not one that was still queued when its watch was replaced.
        if location == self.location && generation == self.watch_generation && self.error.is_none()
        {
            self.watch_heard = true;
        }
    }

    /// Reports of the shown folder may be missing. Every one still awaited
    /// is given up here, and only here: what is awaited holds only while all
    /// reports since were heard. One that comes later is another program's.
    pub(super) fn reports_lost(&mut self) {
        // A missing report may hide a change of a name whose own report was
        // still to come, so a menu on one is no longer sure.
        let awaited: Vec<OsString> = self
            .batches
            .get(&self.location)
            .map(|batch| batch.awaited_names().cloned().collect())
            .unwrap_or_default();
        for name in &awaited {
            self.note_name_taken(name);
        }
        self.own_creates.reports_lost();
        self.sent_renames.reports_lost();
        self.batches
            .values_mut()
            .for_each(|batch| batch.reports_lost());
    }

    /// The watch of the shown folder is ended or replaced. Nothing is heard
    /// until the next one says that it has started.
    pub(super) fn watch_dropped(&mut self) {
        self.watch_heard = false;
        self.watch_generation = self.watch_generation.wrapping_add(1);
        self.reports_lost();
    }

    /// `update`'s `Message::WatchRefreshed` arm, moved here verbatim.
    pub(super) fn on_watch_refreshed(
        &mut self,
        location: Location,
        results: Vec<(OsString, Option<FileEntry>)>,
    ) -> (Task<Message>, Option<Event>) {
        if location != self.location {
            // A later navigation raced ahead of this fetch.
            return (Task::none(), None);
        }
        if !self.rows_ready {
            // No listing to add to: a few rows must not pass for one.
            return (Task::none(), None);
        }
        let marks = self.marks();
        let click = self.pending_click();
        self.apply_details(&location, results);
        self.doubt_sent_renames(&marks);
        self.recompute_visible();
        self.follow(&marks);
        self.keep_click(click);
        (Task::none(), self.thumbnail_event())
    }

    /// Applies one debounced batch of watch events (Stage 5) — see the
    /// module docs' "Live updates" section for the split between what
    /// happens synchronously here vs. in `Message::WatchRefreshed`.
    pub(super) fn apply_watch_events(&mut self, events: Vec<DirEvent>) -> Task<Message> {
        // Any `Overflow` in the batch means the backend can no longer
        // promise it reported every change (see `DirEvent::Overflow`'s
        // docs) — the rest of the batch is superseded by a full re-list,
        // not worth applying first.
        if events
            .iter()
            .any(|event| matches!(event, DirEvent::Overflow))
        {
            // The listing that follows can't say which file a name is, so
            // what the batch still says about taken names counts.
            for event in &events {
                if let DirEvent::Created(name) | DirEvent::Renamed { to: name, .. } = event {
                    self.note_name_taken(name);
                }
            }
            self.reports_lost();
            self.details.forget_removed();
            return self.load();
        }

        // Deduplicated: a rapid create-then-modify (e.g. `touch`, or a
        // download landing) can produce two events for the same name
        // within one batch, and there's no reason to fetch its metadata
        // twice.
        let mut to_fetch: std::collections::HashSet<OsString> = std::collections::HashSet::new();
        let mut refocus = Task::none();
        let mut marks = self.marks();
        let click = self.pending_click();
        // Names in reports that involve a bulk rename.
        let mut unpicked = std::collections::HashSet::new();
        // Built by the first event that needs it.
        let mut index = None;
        for event in events {
            if let DirEvent::Renamed { from, to } = &event {
                // This view's own rename, which its result may have shown
                // long ago: `from` can be another item's name by now.
                if self.sent_renames.expects(&self.location, from, to) {
                    if let Some(index) = index.take() {
                        self.apply_removals(index);
                    }
                    let old_listed = self.has_entry(from);
                    if let Some(task) = self.own_rename_reported(from, to, &mut marks) {
                        refocus = Task::batch([refocus, task]);
                        if old_listed {
                            to_fetch.insert(from.clone());
                        }
                        to_fetch.insert(to.clone());
                        self.details.void(from);
                        self.details.present(to);
                        continue;
                    }
                }
                // A step of a bulk rename, reported after its listing: the
                // rows have shown it already, and picks on its names stand.
                if self.batch_step_reported(from, to)
                    && !self.is_unsure(from)
                    && !self.is_unsure(to)
                {
                    for name in [from, to] {
                        self.details.void(name);
                        to_fetch.insert(name.clone());
                    }
                    self.details.present(to);
                    continue;
                }
                // Not the view's own, so another file may have the name now.
                self.note_name_taken(to);
                // Possibly a step of a bulk rename, or older than one: it says
                // nothing certain about the rows, so only look at both
                // names, and pick neither.
                if self.involves_a_batch(from, to) {
                    for name in [from, to] {
                        unpicked.insert(name.clone());
                        self.details.void(name);
                        to_fetch.insert(name.clone());
                    }
                    self.details.present(to);
                    continue;
                }
            }
            if let DirEvent::Created(name) | DirEvent::Removed(name) = &event {
                self.batch_step_broken(name);
            }
            if let DirEvent::Created(name) = &event
                && !self.own_creates.reported(name)
            {
                self.note_name_taken(name);
            }
            match event {
                DirEvent::Created(name) | DirEvent::Changed(name) => {
                    self.details.present(&name);
                    to_fetch.insert(name);
                }
                // About a file that had the name before this view gave it to
                // another one. Only a look at the folder tells what is true
                // now.
                DirEvent::Removed(name)
                    if self
                        .sent_renames
                        .is_newer_than_reports(&self.location, &name) =>
                {
                    to_fetch.insert(name);
                }
                DirEvent::Renamed { from, to }
                    if self
                        .sent_renames
                        .is_newer_than_reports(&self.location, &from) =>
                {
                    to_fetch.extend([from, to]);
                }
                DirEvent::Removed(name) => {
                    self.details.removed(&name, self.listing_awaited());
                    let at = index.get_or_insert_with(|| self.name_index());
                    self.remove_row(at, &name);
                    self.selection.forget(&name);
                    // An item held under this name is gone too.
                    let _ = self.selection.release(&name);
                }
                DirEvent::Renamed { from, to } => {
                    let _ = self.selection.release(&from);
                    self.details.removed(&from, self.listing_awaited());
                    self.details.void(&to);
                    self.details.present(&to);
                    // Keep the row under its new name until the fetch
                    // below lands, or the resort would deselect it.
                    let at = index.get_or_insert_with(|| self.name_index());
                    if self.rename_row(at, &from, &to) {
                        marks.rename(&from, &to);
                    }
                    to_fetch.insert(to);
                }
                // Already handled by the early return above, which scans
                // the same `events` this loop was built from — a no-op
                // here rather than `unreachable!()`, per CLAUDE.md's
                // no-panic rule: if that invariant is ever wrong, silently
                // skipping one event is a far better failure mode than
                // taking the app down.
                DirEvent::Overflow => {}
            }
        }
        if let Some(index) = index {
            self.apply_removals(index);
        }
        self.doubt_sent_renames(&marks);
        // One resort for every synchronous removal/rename in the batch,
        // not one per event — the "debounced re-sort" the stage calls
        // for. `Message::WatchRefreshed` below does the second (and last)
        // one, for whatever this call kicks off fetching.
        self.recompute_visible();
        self.follow(&marks);
        self.unpick(&unpicked);
        self.keep_click(click);

        self.details.want(to_fetch);
        Task::batch([refocus, self.read_details()])
    }

    /// The first half of a double-click, with the item it was on.
    fn pending_click(&self) -> Option<(usize, std::time::Instant, OsString)> {
        let (row, at) = self.last_click?;
        Some((row, at, self.entry_at(row)?.name.clone()))
    }

    /// `recompute_visible` drops a pending click, as the rows may have moved.
    /// A busy folder brings a batch between the two clicks of most
    /// double-clicks, so it stays if its item is still on its row.
    fn keep_click(&mut self, click: Option<(usize, std::time::Instant, OsString)>) {
        if let Some((row, at, name)) = click
            && self.entry_at(row).is_some_and(|entry| entry.name == name)
        {
            self.last_click = Some((row, at));
        }
    }

    /// Puts `results` into the rows: a name with details is added or
    /// replaced, one without is removed. One pass over the rows, however
    /// many files changed.
    fn apply_details(&mut self, location: &Location, results: Vec<(OsString, Option<FileEntry>)>) {
        let mut fresh: HashMap<OsString, Option<FileEntry>> = results.into_iter().collect();
        // Gone because this view is renaming it: the row stays until the
        // result or the report gives it the new name.
        fresh
            .retain(|name, entry| entry.is_some() || !self.sent_renames.is_running(location, name));
        self.entries
            .retain_mut(|existing| match fresh.remove(&existing.name) {
                None => true,
                Some(Some(entry)) => {
                    *existing = entry;
                    true
                }
                Some(None) => false,
            });
        // What is left was not listed. Vanished again before it was read (a
        // create-then-delete race): there is nothing to add.
        self.entries.extend(fresh.into_values().flatten());
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::action::Action;
    use iced::futures::FutureExt;
    use std::ffi::{OsStr, OsString};

    fn created(name: &str) -> DirEvent {
        DirEvent::Created(OsString::from(name))
    }

    /// Drives `debounced` over a stream that fires several events with no
    /// gap, then ends: one batch, not one message per event. The waits are
    /// tested in paused time further down.
    #[tokio::test]
    async fn a_burst_with_no_gaps_collapses_into_one_batch_when_the_source_ends() {
        let raw = stream::iter(vec![created("a"), created("b"), created("c")]).boxed();
        let mut batches = debounced(raw).boxed();
        let batch = batches.next().await.unwrap();
        assert_eq!(batch, vec![created("a"), created("b"), created("c")]);
        assert!(batches.next().await.is_none());
    }

    #[tokio::test]
    async fn an_empty_source_stream_produces_no_batches() {
        let raw = stream::empty::<DirEvent>().boxed();
        let mut batches = debounced(raw).boxed();
        assert!(batches.next().await.is_none());
    }

    #[tokio::test]
    async fn a_batch_flushes_early_once_it_hits_the_max_size() {
        let events: Vec<DirEvent> = (0..(MAX_BATCH + 5))
            .map(|i| created(&format!("f{i}")))
            .collect();
        let raw = stream::iter(events.clone()).boxed();
        let mut batches = debounced(raw).boxed();

        let first = batches.next().await.unwrap();
        assert_eq!(first.len(), MAX_BATCH);

        let second = batches.next().await.unwrap();
        assert_eq!(second.len(), 5);
    }

    // ── how long a batch may wait (#287), in paused time ────────────────

    /// A source that sends its n-th event `at_ms[n]` milliseconds after
    /// `start`, and then ends or, with `stays_open`, says nothing more.
    fn source(at_ms: Vec<u64>, start: Instant, stays_open: bool) -> BoxStream<'static, DirEvent> {
        let events = stream::iter(at_ms.into_iter().enumerate()).then(move |(n, at)| async move {
            tokio::time::sleep_until(start + Duration::from_millis(at)).await;
            created(&n.to_string())
        });
        if stays_open {
            events.chain(stream::pending()).boxed()
        } else {
            events.boxed()
        }
    }

    /// For each batch, when it came in milliseconds and how many events it
    /// held. Checks that no event is lost or out of order.
    async fn batches_of(at_ms: Vec<u64>, stays_open: bool) -> Vec<(u64, usize)> {
        let start = Instant::now();
        let count = at_ms.len();
        let mut batches = debounced(source(at_ms, start, stays_open)).boxed();
        let (mut seen, mut names) = (Vec::new(), Vec::new());
        while names.len() < count {
            let batch = batches.next().await.expect("a batch");
            seen.push((start.elapsed().as_millis() as u64, batch.len()));
            names.extend(batch);
        }
        let sent: Vec<DirEvent> = (0..count).map(|n| created(&n.to_string())).collect();
        assert_eq!(names, sent);
        seen
    }

    /// Events every `every` ms for two seconds: each batch must come at the
    /// latest `MAX_BATCH_WAIT` after its first event.
    async fn a_steady_stream_keeps_the_limit(every: u64) {
        let at: Vec<u64> = (0..2000 / every).map(|n| n * every).collect();
        let limit = MAX_BATCH_WAIT.as_millis() as u64;
        let mut first = 0;
        for (came, held) in batches_of(at.clone(), true).await {
            let waited = came - at[first];
            assert!(waited <= limit + 1, "{every} ms apart: waited {waited} ms");
            first += held;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_with_an_event_each_25_ms_is_handed_over_in_time() {
        a_steady_stream_keeps_the_limit(25).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_with_an_event_each_39_ms_is_handed_over_in_time() {
        a_steady_stream_keeps_the_limit(39).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_busy_folder_gives_few_batches() {
        let at: Vec<u64> = (0..80).map(|n| n * 25).collect();
        let batches = batches_of(at, true).await;
        assert!(batches.len() <= 2000 / 100 + 1, "{batches:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_is_cut_only_at_the_size_limit() {
        let batches = batches_of(vec![0; 1000], true).await;
        assert_eq!(batches, [(0, 256), (0, 256), (0, 256), (40, 232)]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_of_the_source_hands_over_at_once() {
        assert_eq!(batches_of(vec![0, 30, 60], false).await, [(60, 3)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_single_event_waits_only_for_the_quiet_gap() {
        assert_eq!(batches_of(vec![0], true).await, [(40, 1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn events_that_stop_near_the_limit_are_all_handed_over_in_time() {
        // Quiet before the limit: the gap ends the batch.
        assert_eq!(batches_of(vec![0, 30, 59], true).await, [(99, 3)]);
        // The last one just before the limit.
        assert_eq!(batches_of(vec![0, 33, 66, 99], true).await, [(100, 4)]);
        // And just after it: a batch of its own.
        assert_eq!(
            batches_of(vec![0, 33, 66, 101], true).await,
            [(100, 3), (141, 1)]
        );
    }

    /// Polled outside a runtime, a timer panics: none may exist while
    /// nothing is waiting to be handed over.
    #[test]
    fn an_idle_watch_has_no_timer() {
        let (mut sender, receiver) = iced::futures::channel::mpsc::channel(4);
        let mut batches = debounced(receiver.boxed()).boxed();
        assert!(batches.next().now_or_never().is_none());

        sender.try_send(created("a")).expect("room");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("a runtime");
        // The batch already waited for by the poll above is finished here.
        let batch = runtime.block_on(batches.next());
        assert_eq!(batch, Some(vec![created("a")]));
        drop(runtime);

        assert!(batches.next().now_or_never().is_none());
    }

    // ── a pair of changes split over two batches ────────────────────────

    /// What a person sees of their own marks after `events`, delivered as
    /// the batches `split` cuts them into.
    fn after(events: &[DirEvent], split: usize) -> (Option<String>, Option<String>, Vec<String>) {
        let mut view = on_a();
        let (first, second) = events.split_at(split);
        for batch in [first, second] {
            if !batch.is_empty() {
                watch(&mut view, batch.to_vec());
            }
        }
        (cursor_name(&view), anchor_name(&view), selected(&view))
    }

    #[test]
    fn renames_split_over_two_batches_keep_the_marks_as_one_batch_does() {
        let pairs = [
            vec![renamed("a", "z"), DirEvent::Changed("c".into())],
            vec![renamed("a", "y"), renamed("b", "a")],
            vec![renamed("a", "tmp"), renamed("b", "a"), renamed("tmp", "b")],
            vec![renamed("a", "c"), created("a")],
            vec![DirEvent::Removed("a".into()), created("a")],
        ];
        for events in pairs {
            let whole = after(&events, events.len());
            for split in 0..events.len() {
                assert_eq!(after(&events, split), whole, "{events:?} cut at {split}");
            }
        }
    }

    // ── a click that is half of a double-click ──────────────────────────

    /// A batch for a file that is written to, with what is read for it.
    fn written_to(view: &mut DirectoryView, name: &str) {
        watch(view, vec![DirEvent::Changed(name.into())]);
        let now = FileEntry {
            size: 99,
            ..file(name)
        };
        let _ = view.update(Message::WatchRefreshed(
            Location::local("/home"),
            vec![(name.into(), Some(now))],
        ));
    }

    #[test]
    fn a_double_click_works_while_a_file_is_written_to() {
        let mut view = listed_view(vec![dir("docs"), file("log")]);
        let _ = view.update(Message::RowClicked(0));
        written_to(&mut view, "log");

        let (_, event) = view.update(Message::RowClicked(0));

        assert!(matches!(event, Some(Event::OpenDirectory(_))), "{event:?}");
    }

    #[test]
    fn a_click_does_not_pair_when_another_item_has_taken_the_row() {
        let mut view = listed_view(vec![dir("docs"), file("log")]);
        let _ = view.update(Message::RowClicked(0));
        watch(&mut view, vec![DirEvent::Removed("docs".into())]);

        let (_, event) = view.update(Message::RowClicked(0));

        assert!(event.is_none(), "{event:?}");
    }

    #[test]
    fn a_location_with_no_backend_subscribes_to_an_empty_stream() {
        let location = Location {
            scheme: "gopher".to_owned(),
            authority: None,
            path: std::path::PathBuf::from("/"),
        };
        // No panic, no runtime needed — `build` degrades synchronously
        // before ever touching a stream.
        let _ = build(&(location, 0, false, 0));
    }

    // ── Stage 5: watch events ────────────────────────────────────────────

    #[test]
    fn watch_created_is_applied_only_once_metadata_comes_back() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.apply_watch_events_for_test(vec![DirEvent::Created(OsString::from("b"))]);
        // The name alone isn't enough to add a row — `entries` is
        // untouched until `WatchRefreshed` supplies the metadata.
        assert_eq!(view.entries, vec![file("a")]);

        let (_, event) = view.update(Message::WatchRefreshed(
            Location::local("/home"),
            vec![(OsString::from("b"), Some(file("b")))],
        ));
        assert!(event.is_none());
        assert!(view.entries.contains(&file("b")));
    }

    #[test]
    fn watch_removed_drops_the_entry_and_its_selection_immediately() {
        let mut view = listed_view(vec![file("a"), file("b")]);
        view.selection.click(0, OsString::from("a"));
        assert!(view.selection.is_selected(OsStr::new("a")));

        let _ = view.apply_watch_events_for_test(vec![DirEvent::Removed(OsString::from("a"))]);

        assert!(!view.entries.iter().any(|e| e.name == "a"));
        assert!(!view.selection.is_selected(OsStr::new("a")));
        assert!(view.entries.contains(&file("b")));
    }

    #[test]
    fn watch_rename_keeps_the_renamed_entry_selected() {
        let mut view = listed_view(vec![file("old.txt")]);
        view.selection.click(0, OsString::from("old.txt"));

        let _ = view.apply_watch_events_for_test(vec![DirEvent::Renamed {
            from: OsString::from("old.txt"),
            to: OsString::from("new.txt"),
        }]);
        // The row takes its new name immediately and stays selected; its
        // metadata is still being fetched.
        assert!(!view.entries.iter().any(|e| e.name == "old.txt"));
        assert!(!view.selection.is_selected(OsStr::new("old.txt")));
        assert!(view.selection.is_selected(OsStr::new("new.txt")));

        let (_, event) = view.update(Message::WatchRefreshed(
            Location::local("/home"),
            vec![(OsString::from("new.txt"), Some(file("new.txt")))],
        ));
        assert!(event.is_none());
        assert!(view.entries.contains(&file("new.txt")));
        assert!(view.selection.is_selected(OsStr::new("new.txt")));
    }

    #[test]
    fn watch_changed_refreshes_an_existing_entrys_metadata() {
        let mut view = listed_view(vec![file("a")]);
        let mut updated = file("a");
        updated.size = 999;

        let _ = view.apply_watch_events_for_test(vec![DirEvent::Changed(OsString::from("a"))]);
        let (_, event) = view.update(Message::WatchRefreshed(
            Location::local("/home"),
            vec![(OsString::from("a"), Some(updated.clone()))],
        ));
        assert!(event.is_none());
        assert_eq!(view.entries, vec![updated]);
    }

    #[test]
    fn watch_overflow_falls_back_to_a_full_reload_and_drops_the_rest_of_the_batch() {
        let mut view = listed_view(vec![file("a")]);
        assert!(!view.is_loading());

        let _ = view.apply_watch_events_for_test(vec![
            DirEvent::Created(OsString::from("b")),
            DirEvent::Overflow,
        ]);
        // `load()` sets `loading` synchronously, before its `Task` resolves
        // — the same signal `Action::Refresh`'s own test checks.
        assert!(view.is_loading());
    }

    #[test]
    fn watch_refreshed_for_a_stale_location_is_dropped() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.navigate(Location::local("/elsewhere"));

        let (_, event) = view.update(Message::WatchRefreshed(
            Location::local("/home"),
            vec![(OsString::from("stale"), Some(file("stale")))],
        ));
        assert!(event.is_none());
        assert!(!view.entries.iter().any(|e| e.name == "stale"));
    }

    #[test]
    fn watch_refreshed_removes_an_entry_that_vanished_before_the_fetch_landed() {
        let mut view = listed_view(vec![file("a")]);
        let _ = view.update(Message::WatchRefreshed(
            Location::local("/home"),
            vec![(OsString::from("a"), None)],
        ));
        assert!(!view.entries.iter().any(|e| e.name == "a"));
    }

    impl DirectoryView {
        /// Test-only shim: `apply_watch_events` is private (only reached
        /// via `Message::Watch` normally), but driving it directly keeps
        /// these tests from having to build a real `watch::subscription`
        /// stream (which needs a live tokio runtime and a real inotify
        /// watch — exercised instead by `modules::local`'s own temp-dir
        /// tests and the stage's manual done-criterion).
        fn apply_watch_events_for_test(&mut self, events: Vec<DirEvent>) -> Task<Message> {
            self.apply_watch_events(events)
        }
    }

    #[test]
    fn a_watched_removal_moves_the_cursor_to_the_next_row() {
        let mut view = listed_view(vec![file("a"), file("b"), file("c"), file("d")]);
        view.selection.click(2, OsString::from("c"));

        let _ = view.apply_watch_events(vec![DirEvent::Removed(OsString::from("c"))]);

        assert_eq!(view.selection.cursor(), Some(2));
        assert_eq!(view.entry_at(2).map(|e| e.name.clone()), Some("d".into()));
        assert!(view.selection.is_empty());
    }

    #[test]
    fn a_watched_rename_to_a_hidden_name_deselects_the_file() {
        let mut view = listed_view(vec![file("a"), file("b")]);
        view.selection.click(0, OsString::from("a"));

        let _ = view.apply_watch_events(vec![DirEvent::Renamed {
            from: OsString::from("a"),
            to: OsString::from(".a"),
        }]);

        assert!(view.selection.is_empty());
    }

    #[test]
    fn a_watched_rename_reported_after_our_own_keeps_the_selection() {
        let mut view = listed_view(vec![file("new"), file("z")]);
        view.selection.click(0, OsString::from("new"));

        let _ = view.apply_watch_events(vec![DirEvent::Renamed {
            from: OsString::from("old"),
            to: OsString::from("new"),
        }]);

        assert!(view.selection.is_selected(OsStr::new("new")));
    }

    // ── the cursor and Shift anchor stay on a renamed file ──────────────

    fn renamed(from: &str, to: &str) -> DirEvent {
        DirEvent::Renamed {
            from: OsString::from(from),
            to: OsString::from(to),
        }
    }

    fn watch(view: &mut DirectoryView, events: Vec<DirEvent>) {
        let _ = view.update(Message::Watch(events));
    }

    /// Rows `a`, `b`, `c`, with `a` under the cursor and selected.
    fn on_a() -> DirectoryView {
        let mut view = listed_view(vec![file("a"), file("b"), file("c")]);
        act(&mut view, Action::MoveCursorDown);
        view
    }

    fn assert_on(view: &DirectoryView, name: &str) {
        assert_eq!(cursor_name(view).as_deref(), Some(name));
        assert_eq!(anchor_name(view).as_deref(), Some(name));
        assert_eq!(selected(view), [name]);
    }

    #[test]
    fn a_watched_rename_keeps_the_cursor_and_anchor_on_the_file() {
        let mut view = on_a();
        watch(&mut view, vec![renamed("a", "z")]);
        assert_on(&view, "z");
        assert_eq!(menu_trash(&mut view), ["z"]);
    }

    #[test]
    fn the_anchor_follows_a_watched_rename_apart_from_the_cursor() {
        let mut view = on_a();
        act(&mut view, Action::ExtendSelectionDown); // anchor "a", cursor "b"
        watch(&mut view, vec![renamed("a", "z")]); // rows b, c, z
        assert_eq!(cursor_name(&view).as_deref(), Some("b"));
        assert_eq!(anchor_name(&view).as_deref(), Some("z"));
        act(&mut view, Action::ExtendSelectionDown);
        assert_eq!(selected(&view), ["c", "z"]);
    }

    #[test]
    fn two_watched_renames_in_one_batch_keep_the_cursor_on_its_file() {
        let mut view = on_a();
        watch(&mut view, vec![renamed("a", "y"), renamed("b", "a")]);
        assert_on(&view, "y");
        assert_eq!(menu_trash(&mut view), ["y"]);
    }

    #[test]
    fn a_watched_swap_moves_the_cursor_with_its_file() {
        let mut view = on_a();
        watch(
            &mut view,
            vec![
                renamed("a", ".tmp"),
                renamed("b", "a"),
                renamed(".tmp", "b"),
            ],
        );
        assert_on(&view, "b");
        assert_eq!(menu_trash(&mut view), ["b"]);
    }

    #[test]
    fn a_watched_rename_over_another_file_keeps_the_cursor_on_the_renamed_one() {
        let mut view = on_a();
        watch(&mut view, vec![renamed("a", "c")]);
        assert_on(&view, "c");
        assert_eq!(view.visible.len(), 2, "one row per name");
        assert_eq!(menu_trash(&mut view), ["c"]);
    }

    /// A look asked for before a rename is not about the file that has the
    /// new name after it.
    #[test]
    fn a_look_at_the_new_name_asked_for_before_a_rename_is_dropped() {
        let mut view = on_a();
        let _ = view.update(Message::ReadDetails(vec!["b".into()]));
        watch(&mut view, vec![renamed("a", "b")]);
        let old = FileEntry {
            size: 99,
            ..file("b")
        };
        let home = Location::local("/home");
        let _ = view.update(Message::DetailsRead(1, home, vec![("b".into(), Some(old))]));
        assert!(view.entries.iter().all(|entry| entry.size != 99));
    }

    /// A long batch is one pass over the rows, not one for each event.
    #[test]
    fn many_watched_renames_and_removals_look_at_each_row_a_few_times() {
        let files = 500;
        let names: Vec<_> = (0..files).map(|i| file(&format!("a{i:04}"))).collect();
        let mut view = listed_view(names);
        act(&mut view, Action::SelectAll);
        let events: Vec<DirEvent> = (0..files)
            .map(|i| match i % 5 {
                0 => DirEvent::Removed(format!("a{i:04}").into()),
                _ => renamed(&format!("a{i:04}"), &format!("b{i:04}")),
            })
            .collect();
        ROWS_VISITED.with(|count| count.set(0));

        watch(&mut view, events);

        assert_eq!(view.visible.len(), 400);
        assert_eq!(view.selection.len(), 400);
        let looked_at = ROWS_VISITED.with(|count| count.get());
        assert!(looked_at <= 20 * files, "{looked_at} rows looked at");
    }
}
