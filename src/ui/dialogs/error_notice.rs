//! The error notice: how a failed operation shows up in the window.
//!
//! A copy that hits a read-only folder, a file with no app to open it, a
//! New Folder that can't be created: each used to print a line to stderr
//! and nothing else. This notice puts the sentence
//! (`core::failure::describe`) in the window, and keeps it there until the
//! person dismisses it (its close button, or Esc via `App`). Nothing else
//! takes it away: not navigating, and not another failure.
//!
//! # Where it sits (the ordering rule)
//!
//! The footer band is a stack, top to bottom: the window body, then the
//! notices, then the progress strip or undo toast. The notices are rows in
//! that column, not an overlay, so they shrink the body instead of covering
//! anything, and **never cover a running operation's progress strip**,
//! which always stays the bottom-most thing in the window. An open Details
//! list is a card directly above its notice's own strip.
//!
//! The newest notice is on top, so the ones already there don't move when it
//! arrives. At most [`MAX_NOTICES`] are drawn, fewer in a small window; a
//! line below them counts the earlier ones, which come back into view as
//! the others are dismissed.
//!
//! # One notice = one incident
//!
//! Every failure carries an [`Incident`]: one user action (or one engine
//! operation), minted when it started. A failure of the same incident and
//! operation as a notice still up joins it ("3 items couldn't be trashed"
//! grows from two to three) and brings it to the top. Any other failure
//! gets a notice of its own, whatever started first: a person who saw only
//! the newest could take a failed copy for a finished one and delete the
//! originals. For the same reason a late failure of a notice that was
//! already dismissed is shown, as a new notice holding only what is new.
//!
//! # Refusals and caveats
//!
//! "Another file operation is still running" and "opened a read-only copy"
//! are notices too, but nothing failed. A newer one replaces an older one of
//! its kind, so they don't pile up; neither ever replaces a failure.
//!
//! # A click is only for what was there
//!
//! A notice can arrive under a pointer that is about to dismiss another one.
//! Every close button is therefore a [`FreshPointer`]: it ignores the
//! pointer until it has been seen somewhere else since that notice arrived
//! or last changed ([`NoticeId`]).
//!
//! # Bounded
//!
//! A failed 100k-item delete must not hold or format 100k failures. A
//! notice stores a total count and only the first [`MAX_DETAIL_LINES`]
//! failures (the rest are dropped on arrival), and its text is built once
//! per report, not per frame.
//!
//! Many failed actions must not pile up either. Beyond [`MAX_NOTICES`], the
//! two oldest failure notices of the same operation become one, and their
//! counts add up. So there are never more than `MAX_NOTICES` notices or, if
//! that is more, one per kind of operation plus a refusal and a caveat.
//!
//! # Severity is wording
//!
//! No danger colour exists in the style guide. The strip is the same
//! `footer_strip` the progress strip and undo toast use, with an
//! `Icon::Info` glyph; the sentence says what is wrong.
//!
//! State lives here and is mutated by [`update`]; `App` owns the [`Slot`]
//! and the Esc routing. Like the other dialogs this module holds no clock
//! and ticks nothing.

use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, keyed_column, responsive, row, scrollable, text};
use iced::{Center, Element, Fill, Shrink, Size};
use saola_theme::icon::{self, Icon};
use saola_theme::{ColorExt, Surface, Theme, convert, overflow, style, widget};

use crate::core::failure::{self, Failure, Incident, Operation, Summary};
use crate::tr;
use crate::ui::fresh_pointer::FreshPointer;

/// Failures kept (and detail lines drawn) per notice; the rest are counted
/// ("…and N more") and dropped.
pub const MAX_DETAIL_LINES: usize = 8;

/// Notices drawn at once, and how many are held before older ones of the
/// same operation are put together. Three is the style guide's limit for
/// stacked notification popups.
pub const MAX_NOTICES: usize = 3;

/// Width reserved for the Details button when working out how much of the
/// headline fits: its label is the longer of two translated words, so its
/// width is not known up front. This is a local fixed column width, a
/// generous guess rather than a measurement, pending a saola-theme token
/// for it; the precedent is the fixed `SIZE_COLUMN`/`DATE_COLUMN` in
/// `ui/dirview/list.rs`.
const DETAILS_COLUMN: f32 = 120.0;

/// Names one notice as it stands: a notice that changes gets a new id, so
/// a click meant for the old text can't dismiss the new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoticeId(u64);

#[derive(Debug, Clone)]
pub enum Message {
    /// A notice's close button.
    Dismiss(NoticeId),
    /// A notice's Details / Hide details button.
    ToggleDetails(NoticeId),
    /// Something failed: show it. This is the message other code sends;
    /// `App` has a helper that builds it.
    Report(Incident, Operation, Vec<Failure>),
}

/// One thing the window is currently telling the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    id: NoticeId,
    incident: Incident,
    operation: Operation,
    /// The first [`MAX_DETAIL_LINES`] failures; never more.
    failures: Vec<Failure>,
    /// How many failed in all, including those not stored.
    total: usize,
    expanded: bool,
    /// Nothing failed; the request was turned down (module docs).
    refusal: bool,
    /// Text for `failures`/`total`, rebuilt only when they change.
    summary: Summary,
}

impl Notice {
    fn new(incident: Incident, operation: Operation) -> Self {
        Notice {
            // `Slot::push` gives it its real one.
            id: NoticeId(0),
            incident,
            operation,
            failures: Vec::new(),
            total: 0,
            expanded: false,
            refusal: false,
            summary: Summary {
                headline: String::new(),
                details: Vec::new(),
            },
        }
    }

    /// Counts `failures`, keeps what fits, and rebuilds the text.
    fn add(&mut self, failures: Vec<Failure>, omitted: usize) {
        self.total = self
            .total
            .saturating_add(failures.len().saturating_add(omitted));
        let room = MAX_DETAIL_LINES.saturating_sub(self.failures.len());
        self.failures.extend(failures.into_iter().take(room));
        if let Some(summary) = failure::summarize(self.operation, &self.failures, self.total) {
            self.summary = summary;
        }
    }

    /// Something really failed: neither a refusal nor a caveat.
    fn is_failure(&self) -> bool {
        !self.refusal && self.operation != Operation::OpenedCopy
    }

    pub fn id(&self) -> NoticeId {
        self.id
    }

    pub fn incident(&self) -> Incident {
        self.incident
    }

    pub fn operation(&self) -> Operation {
        self.operation
    }

    /// How many failed in all (more than are stored).
    pub fn total(&self) -> usize {
        self.total
    }

    /// The stored failures: at most [`MAX_DETAIL_LINES`].
    pub fn failures(&self) -> &[Failure] {
        &self.failures
    }

    pub fn is_expanded(&self) -> bool {
        self.expanded
    }

    /// The sentence(s) to draw.
    pub fn summary(&self) -> &Summary {
        &self.summary
    }
}

/// Every notice not dismissed yet.
#[derive(Debug, Default)]
pub struct Slot {
    /// Oldest first.
    notices: Vec<Notice>,
    last_id: u64,
}

impl Slot {
    /// The newest notice.
    pub fn notice(&self) -> Option<&Notice> {
        self.notices.last()
    }

    /// All of them, newest first.
    pub fn notices(&self) -> impl Iterator<Item = &Notice> {
        self.notices.iter().rev()
    }

    pub fn is_showing(&self) -> bool {
        !self.notices.is_empty()
    }

    /// Shows `failures`: in the notice of the same incident and operation if
    /// it is still up, in a new one otherwise (module docs). An empty list
    /// changes nothing.
    pub fn report(&mut self, incident: Incident, operation: Operation, failures: Vec<Failure>) {
        self.report_omitting(incident, operation, failures, 0);
    }

    /// [`Self::report`] for an engine that kept only the first few
    /// failures: `omitted` more failed and are counted in the headline.
    pub fn report_omitting(
        &mut self,
        incident: Incident,
        operation: Operation,
        failures: Vec<Failure>,
        omitted: usize,
    ) {
        if failures.is_empty() {
            return;
        }
        let same = self
            .notices
            .iter()
            .position(|notice| notice.incident == incident && notice.operation == operation);
        let mut notice = match same {
            // `remove` can't panic: `position` just found the index.
            Some(index) => self.notices.remove(index),
            None => Notice::new(incident, operation),
        };
        notice.add(failures, omitted);
        self.push(notice);
    }

    /// Shows that a request was turned down because something else is
    /// running (module docs, Refusals and caveats).
    pub fn report_refusal(&mut self, operation: Operation, failures: Vec<Failure>) {
        if failures.is_empty() {
            return;
        }
        // Nothing else ever reports under this incident, so no failure can
        // join the refusal.
        let mut notice = Notice::new(Incident::mint(), operation);
        notice.refusal = true;
        notice.add(failures, 0);
        self.push(notice);
    }

    /// Puts `notice` on top under a new id and keeps the list short.
    fn push(&mut self, mut notice: Notice) {
        if !notice.is_failure() {
            self.notices
                .retain(|other| other.is_failure() || other.refusal != notice.refusal);
        }
        notice.id = self.next_id();
        self.notices.push(notice);
        if self.notices.len() > MAX_NOTICES {
            self.join_oldest_pair();
        }
    }

    fn next_id(&mut self) -> NoticeId {
        self.last_id = self.last_id.wrapping_add(1);
        NoticeId(self.last_id)
    }

    /// Joins the oldest failure notice that has a newer one of the same
    /// operation into that newer one. Does nothing when there is no such
    /// pair; the number of operations bounds the list then.
    fn join_oldest_pair(&mut self) {
        let pair = self.notices.iter().enumerate().find_map(|(old, notice)| {
            let newer = self
                .notices
                .iter()
                .skip(old + 1)
                .position(|other| other.is_failure() && other.operation == notice.operation)?;
            // `newer` counts from `old + 1`; once `old` is taken out,
            // everything after it is one place earlier.
            notice.is_failure().then_some((old, old + newer))
        });
        let Some((old, newer)) = pair else {
            return;
        };
        let id = self.next_id();
        let old = self.notices.remove(old);
        if let Some(notice) = self.notices.get_mut(newer) {
            let later = std::mem::replace(&mut notice.failures, old.failures);
            // The older notice's total, including what it did not store;
            // `add` counts the newer one's on top.
            let later_omitted = notice.total.saturating_sub(later.len());
            notice.total = old.total;
            notice.add(later, later_omitted);
            notice.id = id;
        }
    }

    pub fn dismiss(&mut self, id: NoticeId) {
        self.notices.retain(|notice| notice.id != id);
    }

    /// Esc: the one on top, which is always in view.
    pub fn dismiss_newest(&mut self) {
        self.notices.pop();
    }

    /// Opens or closes a notice's Details. One list is open at a time, so
    /// the notices can't fill the window.
    pub fn toggle_details(&mut self, id: NoticeId) {
        for notice in &mut self.notices {
            notice.expanded = notice.id == id && !notice.expanded;
        }
    }
}

/// Applies `message` to the slot.
pub fn update(slot: &mut Slot, message: Message) {
    match message {
        Message::Dismiss(id) => slot.dismiss(id),
        Message::ToggleDetails(id) => slot.toggle_details(id),
        Message::Report(incident, operation, failures) => {
            slot.report(incident, operation, failures);
        }
    }
}

/// How many notices to draw in `height`, the space the body and the notices
/// share: all of them up to [`MAX_NOTICES`], as long as one more strip would
/// still fit (for the body and the "earlier" line), and never none.
fn shown_in(t: &Theme, height: f32) -> usize {
    // `as usize` on an f32 saturates; a negative or huge height is harmless.
    let fitting = (height / t.sizes.ops_strip) as usize;
    fitting.saturating_sub(1).clamp(1, MAX_NOTICES)
}

/// Renders the notices, newest on top, and the line counting those there is
/// no room for (module docs, Where it sits).
///
/// `responsive` hands the closure the space the notices may take: the width
/// decides where long names are cut, the height how many notices are drawn
/// and how tall an open Details list gets.
pub fn view<'a>(t: &'a Theme, slot: &'a Slot) -> Element<'a, Message> {
    responsive(move |size| {
        let shown = shown_in(t, size.height).min(slot.notices.len());
        let earlier = slot.notices.len() - shown;
        let font_size = t.typography.size.secondary;

        // What the strips and the line leave for an open Details list.
        let line_height =
            text::LineHeight::default().to_absolute(font_size.into()).0 + 2.0 * t.sizes.gap_tight;
        let details_height = size.height
            - shown as f32 * t.sizes.ops_strip
            - if earlier > 0 { line_height } else { 0.0 };
        let details_size = Size::new(size.width, details_height.max(0.0));

        // Keyed, so a notice keeps its button state (which one is pressed,
        // whether the pointer may use it) when others come and go.
        let strips = keyed_column(
            slot.notices()
                .take(shown)
                .map(|notice| (notice.id.0, notice_view(t, notice, details_size))),
        )
        .width(Fill);

        if earlier == 0 {
            return strips.into();
        }
        let line = container(
            text(tr!("error-notice-earlier", count = earlier))
                .size(font_size)
                .font(convert::ui_font(t))
                .wrapping(Wrapping::None),
        )
        .style(style::container::card(t, Surface::Paper))
        .width(Fill)
        .padding([t.sizes.gap_tight, t.sizes.popover_padding / 2.0]);
        column![strips, line].width(Fill).into()
    })
    .width(Fill)
    .height(Shrink)
    .into()
}

/// One notice: an optional Details card above a `footer_strip` holding the
/// glyph, the headline, a Details toggle (only when more than one thing
/// failed) and the close button. `size` is the window's width and the most
/// height the Details card may take; it scrolls when it needs more.
///
/// Long names are cut with `overflow::truncate` (one `…`), budgeted from the
/// width, the same technique as `ui::trashview`'s rows.
fn notice_view<'a>(t: &'a Theme, notice: &'a Notice, size: Size) -> Element<'a, Message> {
    let has_details = !notice.summary.details.is_empty();
    let font = convert::ui_font(t);
    let font_size = t.typography.size.secondary;
    let glyph = icon::icon(Icon::Info, t.sizes.icon_row, t.on_paper.primary.into_iced());

    // What the strip spends its width on besides the headline: its own
    // padding, the glyph, the close button (glyph + the button's
    // padding), the gaps between children, and the Details button.
    let strip_padding = t.sizes.popover_padding;
    let close_width = t.sizes.icon_row + 2.0 * t.paddings.strip[1];
    let children = if has_details { 4.0 } else { 3.0 };
    let reserved = strip_padding
        + t.sizes.icon_row
        + close_width
        + (children - 1.0) * t.sizes.pill_gap
        + if has_details { DETAILS_COLUMN } else { 0.0 };
    let headline_units = overflow::unit_budget(size.width - reserved, font_size);

    let headline = text(overflow::truncate(&notice.summary.headline, headline_units))
        .size(font_size)
        .font(font)
        .wrapping(Wrapping::None)
        .width(Fill);

    let mut strip = row![glyph, headline]
        .spacing(t.sizes.pill_gap)
        .align_y(Center)
        .width(Fill);

    if has_details {
        let label = if notice.expanded {
            tr!("error-notice-hide-details")
        } else {
            tr!("error-notice-details")
        };
        strip = strip.push(
            button(text(label).size(font_size).font(font))
                .style(style::button::bare(t, Surface::Paper))
                .padding(t.paddings.strip)
                .on_press(Message::ToggleDetails(notice.id)),
        );
    }

    strip = strip.push(
        FreshPointer::new(
            button(icon::icon(
                Icon::X,
                t.sizes.icon_row,
                t.on_paper.primary.into_iced(),
            ))
            .style(style::button::bare(t, Surface::Paper))
            .padding(t.paddings.strip)
            .on_press(Message::Dismiss(notice.id)),
        )
        .for_item(notice.id.0),
    );

    let strip = widget::footer_strip(t, Surface::Paper, strip);

    if has_details && notice.expanded {
        let card_padding = t.sizes.popover_padding;
        let line_units = overflow::unit_budget(size.width - card_padding, font_size);
        let mut lines: Vec<Element<'_, Message>> = notice
            .summary
            .details
            .iter()
            .map(|line| {
                text(overflow::truncate(line, line_units))
                    .size(font_size)
                    .font(font)
                    .wrapping(Wrapping::None)
                    .into()
            })
            .collect();
        if notice.total > notice.failures.len() {
            lines.push(
                text(tr!(
                    "error-notice-more",
                    count = notice.total - notice.failures.len()
                ))
                .size(font_size)
                .font(font)
                .into(),
            );
        }
        let card = container(
            scrollable(column(lines).spacing(t.sizes.gap_tight).width(Fill))
                .style(style::scrollable::rest(t, Surface::Paper))
                .width(Fill),
        )
        .style(style::container::card(t, Surface::Paper))
        .width(Fill)
        .max_height(size.height)
        .padding([t.sizes.pill_gap / 2.0, t.sizes.popover_padding / 2.0]);
        column![card, strip].width(Fill).into()
    } else {
        strip
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::vfs::VfsError;

    fn failure(name: &str) -> Failure {
        Failure::new(
            name,
            VfsError::PermissionDenied {
                location: name.to_owned(),
            },
        )
    }

    fn two_incidents() -> (Incident, Incident) {
        (Incident::mint(), Incident::mint())
    }

    /// Operation and count of every notice, newest first.
    fn shown(slot: &Slot) -> Vec<(Operation, usize)> {
        slot.notices().map(|n| (n.operation(), n.total())).collect()
    }

    fn report_new(slot: &mut Slot, operation: Operation, name: &str) {
        slot.report(Incident::mint(), operation, vec![failure(name)]);
    }

    /// Clicks the newest notice's Details button.
    fn toggle_newest(slot: &mut Slot) {
        let id = slot.notice().expect("a notice").id();
        update(slot, Message::ToggleDetails(id));
    }

    #[test]
    fn a_report_into_an_empty_slot_shows_it() {
        let (first, _) = two_incidents();
        let mut slot = Slot::default();
        slot.report(first, Operation::Copy, vec![failure("a")]);
        let notice = slot.notice().expect("a notice");
        assert_eq!(notice.operation(), Operation::Copy);
        assert_eq!(notice.total(), 1);
        assert!(!notice.is_expanded());
    }

    #[test]
    fn omitted_failures_count_toward_the_total() {
        let mut slot = Slot::default();
        let incident = Incident::mint();
        slot.report_omitting(
            incident,
            Operation::Delete,
            vec![failure("a"), failure("b")],
            98,
        );
        assert_eq!(slot.notice().expect("a notice").total(), 100);
    }

    #[test]
    fn an_empty_report_changes_nothing() {
        let (first, second) = two_incidents();
        let mut slot = Slot::default();
        slot.report(first, Operation::Copy, Vec::new());
        slot.report_refusal(Operation::Copy, Vec::new());
        assert!(!slot.is_showing());
        slot.report(first, Operation::Copy, vec![failure("a")]);
        slot.report(second, Operation::Move, Vec::new());
        assert_eq!(shown(&slot), [(Operation::Copy, 1)]);
    }

    #[test]
    fn failures_of_the_same_incident_aggregate() {
        let (first, _) = two_incidents();
        let mut slot = Slot::default();
        for name in ["a", "b", "c"] {
            slot.report(first, Operation::Trash, vec![failure(name)]);
        }
        let notice = slot.notice().expect("a notice");
        assert_eq!(notice.total(), 3);
        assert_eq!(
            notice.summary().headline,
            "3 items couldn't be moved to the trash"
        );
        assert_eq!(notice.summary().details.len(), 3);
    }

    #[test]
    fn failures_of_different_incidents_all_stay_in_either_order() {
        for reversed in [false, true] {
            let (first, second) = two_incidents();
            let mut reports = [(first, "a"), (second, "b")];
            if reversed {
                reports.reverse();
            }
            let mut slot = Slot::default();
            for (incident, name) in reports {
                slot.report(incident, Operation::Copy, vec![failure(name)]);
            }
            assert_eq!(shown(&slot), [(Operation::Copy, 1); 2]);
            let newest = slot.notice().expect("a notice");
            assert_eq!(newest.incident(), reports[1].0, "the last to arrive");
        }
    }

    #[test]
    fn one_incidents_failure_and_caveat_are_two_notices() {
        // A remote open of two files: one has no app, the other opens.
        let (incident, _) = two_incidents();
        let mut slot = Slot::default();
        slot.report(incident, Operation::Open, vec![failure("a")]);
        slot.report(incident, Operation::OpenedCopy, vec![failure("b")]);
        assert_eq!(
            shown(&slot),
            [(Operation::OpenedCopy, 1), (Operation::Open, 1)]
        );
    }

    #[test]
    fn a_late_failure_of_a_dismissed_notice_shows_only_what_is_new() {
        let (first, _) = two_incidents();
        let mut slot = Slot::default();
        slot.report(first, Operation::Open, vec![failure("a"), failure("b")]);
        slot.dismiss_newest();
        slot.report(first, Operation::Open, vec![failure("late")]);
        assert_eq!(shown(&slot), [(Operation::Open, 1)]);
        let headline = &slot.notice().expect("a notice").summary().headline;
        assert!(headline.contains("“late”"), "{headline}");
    }

    #[test]
    fn a_growing_notice_comes_to_the_top_and_cannot_be_dismissed_as_it_was() {
        let (first, _) = two_incidents();
        let mut slot = Slot::default();
        slot.report(first, Operation::Trash, vec![failure("a")]);
        let as_it_was = slot.notice().expect("a notice").id();
        report_new(&mut slot, Operation::Open, "x");
        slot.report(first, Operation::Trash, vec![failure("b")]);
        update(&mut slot, Message::Dismiss(as_it_was));
        assert_eq!(shown(&slot), [(Operation::Trash, 2), (Operation::Open, 1)]);
    }

    #[test]
    fn refusals_and_caveats_replace_only_their_own_kind() {
        let mut slot = Slot::default();
        report_new(&mut slot, Operation::Copy, "a");
        slot.report_refusal(Operation::Undo, vec![failure("x")]);
        report_new(&mut slot, Operation::OpenedCopy, "n");
        assert_eq!(slot.notices().count(), 3);
        report_new(&mut slot, Operation::OpenedCopy, "m");
        slot.report_refusal(Operation::Trash, vec![failure("y")]);
        assert_eq!(
            shown(&slot),
            [
                (Operation::Trash, 1),
                (Operation::OpenedCopy, 1),
                (Operation::Copy, 1)
            ]
        );
    }

    #[test]
    fn a_failure_never_joins_a_refusal_of_the_same_operation() {
        let mut slot = Slot::default();
        slot.report_refusal(Operation::Copy, vec![failure("busy")]);
        for name in ["a", "b", "c"] {
            report_new(&mut slot, Operation::Copy, name);
        }
        slot.report_refusal(Operation::Copy, vec![failure("busy")]);
        let refusals: Vec<_> = slot.notices().map(|n| (n.refusal, n.total())).collect();
        assert_eq!(refusals, [(true, 1), (false, 1), (false, 2)]);
    }

    #[test]
    fn beyond_the_limit_the_oldest_of_one_operation_are_counted_together() {
        let mut slot = Slot::default();
        let mut ids = Vec::new();
        for name in ["a", "b", "c", "d"] {
            report_new(&mut slot, Operation::Copy, name);
            ids.push(slot.notice().expect("a notice").id());
        }
        assert_eq!(
            shown(&slot),
            [
                (Operation::Copy, 1),
                (Operation::Copy, 1),
                (Operation::Copy, 2)
            ]
        );
        let oldest = slot.notices().last().expect("a notice").summary();
        assert_eq!(oldest.headline, "2 items couldn't be copied");
        assert!(oldest.details[0].contains("“a”"));
        assert!(oldest.details[1].contains("“b”"));
        // A click meant for "a" or "b" alone doesn't take both.
        slot.dismiss(ids[0]);
        slot.dismiss(ids[1]);
        assert_eq!(slot.notices().count(), 3);
    }

    #[test]
    fn joining_counts_what_either_notice_did_not_store() {
        let mut slot = Slot::default();
        for omitted in [100, 1000, 0, 0] {
            slot.report_omitting(
                Incident::mint(),
                Operation::Delete,
                (0..5).map(|i| failure(&i.to_string())).collect(),
                omitted,
            );
        }
        let oldest = slot.notices().last().expect("a notice");
        assert_eq!(oldest.total(), 1110);
        assert_eq!(oldest.failures().len(), MAX_DETAIL_LINES);
    }

    #[test]
    fn many_failures_of_every_kind_are_all_counted_in_bounded_space() {
        const KINDS: [Operation; 14] = [
            Operation::Copy,
            Operation::Move,
            Operation::Rename,
            Operation::Trash,
            Operation::Delete,
            Operation::Create,
            Operation::Open,
            Operation::OpenWith,
            Operation::OpenTerminal,
            Operation::RunAction,
            Operation::Undo,
            Operation::Restore,
            Operation::EmptyTrash,
            Operation::Clipboard,
        ];
        let mut slot = Slot::default();
        for _ in 0..100 {
            for operation in KINDS {
                report_new(&mut slot, operation, "a");
                slot.report_refusal(operation, vec![failure("busy")]);
                report_new(&mut slot, Operation::OpenedCopy, "n");
            }
        }
        assert!(slot.notices().count() <= KINDS.len() + 2);
        let failed: usize = slot
            .notices()
            .filter(|n| n.is_failure())
            .map(Notice::total)
            .sum();
        assert_eq!(failed, 1400, "none is lost from the count");
    }

    #[test]
    fn dismissing_takes_only_the_notice_named() {
        let mut slot = Slot::default();
        for operation in [Operation::Copy, Operation::Move, Operation::Open] {
            report_new(&mut slot, operation, "a");
        }
        let middle = slot.notices().nth(1).expect("three notices").id();
        update(&mut slot, Message::Dismiss(middle));
        update(&mut slot, Message::Dismiss(middle));
        assert_eq!(shown(&slot), [(Operation::Open, 1), (Operation::Copy, 1)]);
        slot.dismiss_newest();
        assert_eq!(shown(&slot), [(Operation::Copy, 1)]);
    }

    #[test]
    fn one_details_list_is_open_at_a_time_and_joining_keeps_it_open() {
        let (first, second) = two_incidents();
        let mut slot = Slot::default();
        slot.report(first, Operation::Copy, vec![failure("a"), failure("b")]);
        toggle_newest(&mut slot);
        slot.report(first, Operation::Copy, vec![failure("c")]);
        assert!(slot.notice().is_some_and(Notice::is_expanded));
        slot.report(second, Operation::Move, vec![failure("d"), failure("e")]);
        let open = |slot: &Slot| -> Vec<bool> { slot.notices().map(|n| n.expanded).collect() };
        assert_eq!(open(&slot), [false, true]);
        toggle_newest(&mut slot);
        assert_eq!(open(&slot), [true, false]);
        toggle_newest(&mut slot);
        assert_eq!(open(&slot), [false, false]);
    }

    #[test]
    fn toggle_on_nothing_is_harmless() {
        let mut slot = Slot::default();
        update(&mut slot, Message::ToggleDetails(NoticeId(0)));
        update(&mut slot, Message::Dismiss(NoticeId(0)));
        slot.dismiss_newest();
        assert!(!slot.is_showing());
    }

    #[test]
    fn a_huge_report_is_counted_but_only_the_first_few_are_kept() {
        let (first, _) = two_incidents();
        let mut slot = Slot::default();
        let many: Vec<Failure> = (0..100_000).map(|i| failure(&i.to_string())).collect();
        slot.report(first, Operation::Delete, many);
        // More arrive in a second batch for the same incident.
        slot.report(first, Operation::Delete, vec![failure("x"), failure("y")]);
        let notice = slot.notice().expect("a notice");
        assert_eq!(notice.total(), 100_002);
        assert_eq!(notice.failures().len(), MAX_DETAIL_LINES);
        assert_eq!(notice.summary().details.len(), MAX_DETAIL_LINES);
        assert_eq!(
            notice.summary().headline,
            "100002 items couldn't be deleted"
        );
    }

    #[test]
    fn a_small_window_draws_fewer_notices_but_never_none() {
        let t = Theme::saola();
        let strips = |count: f32| shown_in(&t, count * t.sizes.ops_strip);
        assert_eq!(strips(100.0), MAX_NOTICES);
        assert_eq!(strips(4.0), 3);
        assert_eq!(strips(3.5), 2);
        assert_eq!(strips(2.0), 1);
        assert_eq!(strips(0.5), 1);
        assert_eq!(strips(-1.0), 1);
    }

    #[test]
    fn the_view_builds_for_every_state() {
        // Smoke test: building the widget tree must not panic in any state
        // (single, collapsed group, expanded group, more than the cap).
        let theme = Theme::saola();
        let (first, _) = two_incidents();
        for count in [1, 3, MAX_DETAIL_LINES + 3] {
            for expanded in [false, true] {
                let mut slot = Slot::default();
                let failures = (0..count).map(|i| failure(&format!("f{i}"))).collect();
                slot.report(first, Operation::Copy, failures);
                if expanded {
                    toggle_newest(&mut slot);
                }
                let _element = view(&theme, &slot);
            }
        }
    }
}
