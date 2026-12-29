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
//! # A stopped operation
//!
//! One that the app stopped, because a folder it worked in was lost, has one
//! notice: the headline says that it stopped and why, and every failure, also
//! a single one, is behind Details. It is never counted together with another.
//!
//! # Refusals and caveats
//!
//! "Another file operation is still running" and "opened a read-only copy"
//! are notices too, as are those about what a Copy, Cut or Paste left alone,
//! but nothing failed. So is "you cancelled the copy", under the errors of an
//! operation that was also cancelled. A newer one replaces an older one of its
//! kind, so they don't pile up; none ever replaces a failure.
//!
//! "Moved to the trash because it was no longer empty"
//! ([`Operation::UndoKeptInTrash`]) is no failure either, but it stacks like
//! one: each names a file the person may want back.
//!
//! # A click is only for what was there
//!
//! A notice can arrive under a pointer that is about to dismiss another one.
//! Every close button is therefore a [`FreshPointer`]: it ignores the
//! pointer until it has been seen somewhere else since that notice arrived,
//! last changed ([`NoticeId`]) or moved because one below it was closed.
//!
//! # Bounded
//!
//! A failed 100k-item delete must not hold or format 100k failures. A
//! notice stores a total count and at most [`MAX_DETAIL_LINES`] failures
//! (the rest are dropped on arrival), and its headline and detail lines are
//! counted once per report. Drawing builds the sentences of the few notices
//! and lines on screen again, to shorten their names to the width; the
//! search for that length runs only when the width or the text changes.
//!
//! Many failed actions must not pile up either. Beyond [`MAX_NOTICES`], the
//! two oldest failure notices of the same operation become one: their counts
//! add up and some failures of each stay listed. The newest notice is never
//! joined, so what just failed is always named. That leaves at most
//! `MAX_NOTICES` notices or, if that is more, one per kind of operation, a
//! refusal, the caveats and the newest.
//!
//! # Severity is wording
//!
//! No danger colour exists in the style guide. A strip looks like the
//! `widget::footer_strip` of the progress strip and undo toast, with an
//! `Icon::Info` glyph; the sentence says what is wrong. It is drawn here,
//! not by that function, because it has to grow with a long sentence.
//!
//! A strip can grow taller than the room for notices, which then scrolls.
//! The glyph and the buttons stay at its top, so the close button is in view
//! without scrolling.
//!
//! State lives here and is mutated by [`update`]; `App` owns the [`Slot`]
//! and the Esc routing. Like the other dialogs this module holds no clock
//! and ticks nothing.

use iced::widget::text::Wrapping;
use iced::widget::{
    Space, button, column, container, keyed_column, responsive, row, scrollable, text,
};
use iced::{Center, Element, Fill, Shrink};
use midgard::icon::{self, Icon};
use midgard::theme::PADDINGS;
use midgard::{Chrome, ColorExt, Theme, convert, style};

use crate::core::failure::{self, Failure, Incident, Operation, Stopped, Summary};
use crate::tr;
use crate::ui::display_name;
use crate::ui::fitted_sentence::FittedSentence;
use crate::ui::fresh_pointer::FreshPointer;

/// Failures kept (and detail lines drawn) per notice; the rest are counted
/// ("…and N more") and dropped.
pub const MAX_DETAIL_LINES: usize = 8;

/// Notices drawn at once, and how many are held before older ones of the
/// same operation are put together. Three is the style guide's limit for
/// stacked notification popups.
pub const MAX_NOTICES: usize = 3;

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
    /// The Details button of a notice that would have opened by itself,
    /// had the window had room.
    ShowDetails(NoticeId),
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
    /// The failures listed: at most [`MAX_DETAIL_LINES`].
    failures: Vec<Failure>,
    /// How many failed in all, including those not stored.
    total: usize,
    expanded: bool,
    /// Expanded without being asked, so the card keeps to the room that
    /// leaves the file list in view.
    unasked: bool,
    /// Nothing failed; the request was turned down (module docs).
    refusal: bool,
    /// The app stopped the operation (module docs, A stopped operation).
    stopped: Option<Stopped>,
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
            unasked: false,
            refusal: false,
            stopped: None,
            summary: Summary {
                headline: String::new(),
                details: Vec::new(),
            },
        }
    }

    /// Counts `failures`, keeps what fits, and rebuilds the text. When not
    /// all fit, some of both the stored and the new ones are kept, so what
    /// has just failed is always named; the oldest stored ones go first.
    fn add(&mut self, failures: Vec<Failure>, omitted: usize) {
        self.total = self
            .total
            .saturating_add(failures.len().saturating_add(omitted));
        // The new ones may use all the space that is free, and at least half.
        let room = MAX_DETAIL_LINES
            .saturating_sub(self.failures.len())
            .max(MAX_DETAIL_LINES / 2)
            .min(failures.len());
        let kept = MAX_DETAIL_LINES - room;
        self.failures
            .drain(..self.failures.len().saturating_sub(kept));
        self.failures.extend(failures.into_iter().take(room));
        self.word();
    }

    /// Rebuilds the text from what the notice holds.
    fn word(&mut self) {
        let summary = match &self.stopped {
            Some(stopped) => Some(failure::summarize_stopped(
                self.operation,
                stopped,
                &self.failures,
            )),
            None => failure::summarize(self.operation, &self.failures, self.total),
        };
        if let Some(summary) = summary {
            self.summary = summary;
        }
    }

    /// Neither a refusal nor a caveat, so nothing replaces it. A file kept
    /// in the trash by an undo counts too (module docs).
    fn is_failure(&self) -> bool {
        !self.refusal
            && !matches!(
                self.operation,
                Operation::OpenedCopy
                    | Operation::PastesHereOnly
                    | Operation::CutDropped
                    | Operation::CutUnchecked
                    | Operation::NotPasted
                    | Operation::Cancelled(_)
            )
    }

    /// Whether it can be counted together with another. A stopped operation
    /// can't: its headline says what happened to that one.
    fn is_joinable(&self) -> bool {
        self.is_failure() && self.stopped.is_none()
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
        let mut notice = self
            .take(incident, operation)
            .unwrap_or_else(|| Notice::new(incident, operation));
        notice.add(failures, omitted);
        // An address's server is in the Details card: open it, so which
        // server this is about is on screen without a click.
        if operation == Operation::OpenAddress {
            for other in &mut self.notices {
                other.expanded = false;
            }
            notice.expanded = true;
            notice.unasked = true;
        }
        self.push(notice);
    }

    /// Says that the operation of `incident` was stopped, and why: in its
    /// notice if one is up, in a new one otherwise. Failures reported for it
    /// afterwards join this notice.
    pub fn report_stopped(&mut self, incident: Incident, operation: Operation, stopped: Stopped) {
        let mut notice = self
            .take(incident, operation)
            .unwrap_or_else(|| Notice::new(incident, operation));
        notice.stopped = Some(stopped);
        notice.word();
        self.push(notice);
    }

    /// Takes back [`Self::report_stopped`] for an operation that turned out
    /// to have done all of its work, so it has no failures to keep.
    pub fn withdraw_stopped(&mut self, incident: Incident) {
        self.notices.retain(|notice| {
            notice.incident != incident || notice.stopped.is_none() || notice.total > 0
        });
    }

    /// Whether `incident`'s notice of `operation` is still up.
    pub fn shows(&self, incident: Incident, operation: Operation) -> bool {
        self.notices
            .iter()
            .any(|notice| notice.incident == incident && notice.operation == operation)
    }

    /// Removes and hands back the notice of `incident` and `operation`.
    fn take(&mut self, incident: Incident, operation: Operation) -> Option<Notice> {
        let index = self
            .notices
            .iter()
            .position(|notice| notice.incident == incident && notice.operation == operation)?;
        // `remove` can't panic: `position` just found the index.
        Some(self.notices.remove(index))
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
            // A refusal replaces the last refusal; a caveat only one that
            // says the same kind of thing.
            self.notices.retain(|other| {
                other.is_failure()
                    || other.refusal != notice.refusal
                    || (!notice.refusal && other.operation != notice.operation)
            });
        }
        // What opened by itself closes again under a newer notice.
        for other in &mut self.notices {
            if other.unasked {
                other.expanded = false;
                other.unasked = false;
            }
        }
        notice.id = self.next_id();
        self.notices.push(notice);
        // Once is enough: a push adds one notice, so at most one new pair.
        if self.notices.len() > MAX_NOTICES {
            self.join_oldest_pair();
        }
    }

    fn next_id(&mut self) -> NoticeId {
        self.last_id = self.last_id.wrapping_add(1);
        NoticeId(self.last_id)
    }

    /// Joins the oldest failure notice that has a newer one of the same
    /// operation into that newer one. The notice that just arrived is left
    /// alone, so what it says can be read. Does nothing when there is no
    /// such pair; the number of operations bounds the list then.
    fn join_oldest_pair(&mut self) {
        let earlier = self.notices.split_last().map_or(&[][..], |(_, rest)| rest);
        let pair = earlier.iter().enumerate().find_map(|(old, notice)| {
            let newer = earlier
                .iter()
                .skip(old + 1)
                .position(|other| other.is_joinable() && other.operation == notice.operation)?;
            // `newer` counts from `old + 1`; once `old` is taken out,
            // everything after it is one place earlier.
            notice.is_joinable().then_some((old, old + newer))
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

    /// Opens a notice's Details, closing any other.
    fn show_details(&mut self, id: NoticeId) {
        for notice in &mut self.notices {
            notice.expanded = notice.id == id;
            notice.unasked = false;
        }
    }

    /// Opens or closes a notice's Details. One list is open at a time, so
    /// the notices can't fill the window.
    pub fn toggle_details(&mut self, id: NoticeId) {
        for notice in &mut self.notices {
            notice.expanded = notice.id == id && !notice.expanded;
            notice.unasked = false;
        }
    }
}

/// Applies `message` to the slot.
pub fn update(slot: &mut Slot, message: Message) {
    match message {
        Message::Dismiss(id) => slot.dismiss(id),
        Message::ToggleDetails(id) => slot.toggle_details(id),
        Message::ShowDetails(id) => slot.show_details(id),
        Message::Report(incident, operation, failures) => {
            slot.report(incident, operation, failures);
        }
    }
}

/// The part of the height kept free of notices, in strips: enough for the
/// "earlier" line, the file list's own header and at least one file row.
const BODY_STRIPS: usize = 3;

/// How many notices to draw in `height`, the space the body and the notices
/// share: all of them up to [`MAX_NOTICES`], as long as [`BODY_STRIPS`] stay
/// free, and never none.
fn shown_in(t: &Theme, height: f32) -> usize {
    // `as usize` on an f32 saturates; a negative or huge height is harmless.
    let fitting = (height / t.sizes.ops_strip) as usize;
    fitting.saturating_sub(BODY_STRIPS).clamp(1, MAX_NOTICES)
}

/// Renders the notices, newest on top, and the line counting those there is
/// no room for (module docs, Where it sits).
///
/// `responsive` hands the closure the space the notices may take: the width
/// decides where long names are cut, the height how many notices are drawn
/// and how tall an open Details list gets.
pub fn view<'a>(t: &'a Theme, slot: &'a Slot) -> Element<'a, Message> {
    responsive(move |size| {
        let font_size = t.typography.roles.secondary.size;
        let line_height = text::LineHeight::default().to_absolute(font_size.into()).0;
        // Long sentences make tall strips. Together they leave the list's
        // header and a row free, and scroll when that is not enough. An open
        // Details list that was asked for may cover those too.
        // The body above them: the toolbar, the column header and a row,
        // with the gaps above, between and below.
        let body = t.sizes.window_header + 2.0 * t.sizes.list_row + 3.0 * t.sizes.island_gap;
        let kept_free = (size.height - body).max(t.sizes.ops_strip);

        // A card nobody asked for opens only if it can show all of itself
        // above its own strip: the first lines of a long host alone could
        // pass for another server.
        let older = slot.notices.len().saturating_sub(1);
        let unasked_height =
            kept_free - t.sizes.ops_strip - if older > 0 { line_height } else { 0.0 };
        let opens_itself = slot.notice().is_some_and(|top| {
            top.unasked && card_height(t, &top.summary.details, size.width) <= unasked_height
        });
        let open = |notice: &Notice| notice.expanded && (!notice.unasked || opens_itself);

        // An open address notice on top takes the older strips' room, so
        // its server is not squeezed out; they are counted below it.
        let room = match slot.notice() {
            Some(top) if top.operation == Operation::OpenAddress && open(top) => 1,
            _ => shown_in(t, size.height),
        };
        let shown = room.min(slot.notices.len());
        let earlier = slot.notices.len() - shown;

        // What the strips and the line leave for an open Details list.
        let details_height = size.height
            - shown as f32 * t.sizes.ops_strip
            - if earlier > 0 { line_height } else { 0.0 };
        let details_height = details_height.max(0.0);
        let asked = |notice: &Notice| notice.expanded && !notice.unasked;
        let most_height = if slot.notices.iter().any(asked) {
            size.height
        } else {
            kept_free
        };

        // Keyed, so a notice keeps its button state (which one is pressed,
        // whether the pointer may use it) when others come and go.
        let strips = keyed_column(
            slot.notices()
                .take(shown)
                .enumerate()
                .map(|(index, notice)| {
                    let below = shown - 1 - index;
                    let height = if notice.unasked {
                        unasked_height.max(0.0)
                    } else {
                        details_height
                    };
                    let view = notice_view(t, notice, below, open(notice), height);
                    (notice.id.0, view)
                }),
        )
        .width(Fill);
        let strips = container(
            scrollable(strips)
                .style(style::scrollable::rest(t, Chrome::Window))
                .spacing(t.sizes.gap_tight)
                .width(Fill),
        )
        .max_height(most_height);

        if earlier == 0 {
            return strips.into();
        }
        let line = container(
            text(tr!("error-notice-earlier", count = earlier))
                .size(font_size)
                .font(convert::ui_font(t))
                .wrapping(Wrapping::None),
        )
        .style(style::container::card(t, Chrome::Window))
        .width(Fill)
        // No vertical padding: in a short window it would cut the file row.
        .padding([0.0, t.sizes.popover_padding / 2.0]);
        column![strips, line].width(Fill).into()
    })
    .width(Fill)
    .height(Shrink)
    .into()
}

/// An upper guess at the height of an open address card: its lines are in
/// the monospace face, about 0.6 of the size wide per letter. A little more
/// is assumed, for other faces.
fn card_height(t: &Theme, lines: &[String], width: f32) -> f32 {
    let size = t.typography.roles.secondary.size;
    let line_height = text::LineHeight::default().to_absolute(size.into()).0;
    // The card's padding, and the room beside the lines for the scrollbar.
    let inner = width - t.sizes.popover_padding - 2.0 * t.sizes.gap_tight;
    let per_row = (inner / (0.65 * size)).max(1.0) as usize;
    let rows: usize = lines
        .iter()
        .map(|line| line.chars().count().div_ceil(per_row).max(1))
        .sum();
    rows as f32 * line_height
        + lines.len().saturating_sub(1) as f32 * t.sizes.gap_tight
        + t.sizes.pill_gap
}

/// One notice: an optional Details card above a strip holding the glyph, the
/// headline, a Details toggle (only when more than one thing failed) and the
/// close button. `below` is how many notices are drawn under it. `height` is
/// the most the Details card may take; it scrolls when it needs more.
///
/// A long sentence wraps and its names are shortened ([`FittedSentence`]).
/// What is left is drawn whole, and the strip is as tall as it needs.
fn notice_view<'a>(
    t: &'a Theme,
    notice: &'a Notice,
    below: usize,
    open: bool,
    height: f32,
) -> Element<'a, Message> {
    let has_details = !notice.summary.details.is_empty();
    let font = convert::ui_font(t);
    let font_size = t.typography.roles.secondary.size;
    let glyph = icon::icon(
        t,
        Icon::Info,
        t.sizes.icon_row,
        t.ground(Chrome::Window).text.primary.into_iced(),
    );

    // One failure's sentence names things, so it is built from the failure;
    // the count headline of several names nothing.
    let single = match notice.failures.first() {
        Some(failure) if !has_details => Some(failure),
        _ => None,
    };
    let headline = FittedSentence::new(
        move |cut| match (&notice.stopped, single) {
            (Some(stopped), _) => failure::describe_stopped(notice.operation, stopped, cut),
            (None, Some(failure)) => failure::describe_with(notice.operation, failure, cut),
            (None, None) => notice.summary.headline.clone(),
        },
        font_size,
        font,
    );

    // As tall as the theme's footer strip, or as the sentence if it is taller.
    // TODO(libmidgard): `widget::footer_strip` has a fixed height, so this is
    // its own recipe with the height as a least one. libmidgard needs to let
    // `footer_strip` take a least height (or add a variant that does); then
    // draw the strip with it.
    let edge = t.sizes.pill_gap / 2.0;
    let band_height = t.sizes.ops_strip - 2.0 * edge;
    // What stands beside the sentence is centred in a band as tall as the
    // least strip, at the top: in the middle of a very tall strip the close
    // button would be scrolled out of view.
    let in_band =
        move |control: Element<'a, Message>| container(control).height(band_height).align_y(Center);
    let sentence = row![Space::new().height(band_height), headline]
        .align_y(Center)
        .width(Fill);
    let mut strip = row![in_band(glyph.into()), sentence]
        .spacing(t.sizes.pill_gap)
        .width(Fill);

    if has_details {
        let label = if open {
            tr!("error-notice-hide-details")
        } else {
            tr!("error-notice-details")
        };
        // Held back for lack of room: the press opens it, not closes it.
        let press = if notice.expanded && !open {
            Message::ShowDetails(notice.id)
        } else {
            Message::ToggleDetails(notice.id)
        };
        strip = strip.push(in_band(
            button(text(label).size(font_size).font(font))
                .style(style::button::bare(t, Chrome::Window))
                .padding(PADDINGS.strip)
                .on_press(press)
                .into(),
        ));
    }

    let close = FreshPointer::new(
        button(icon::icon(
            t,
            Icon::X,
            t.sizes.icon_row,
            t.ground(Chrome::Window).text.primary.into_iced(),
        ))
        .style(style::button::bare(t, Chrome::Window))
        .padding(PADDINGS.strip)
        .on_press(Message::Dismiss(notice.id)),
    )
    // With its place: when a notice below goes, this button can land under
    // a pointer that is still double-clicking.
    .for_item(notice.id.0, below);
    strip = strip.push(in_band(close.into()));

    let strip = container(strip)
        .style(style::container::card(t, Chrome::Window))
        .width(Fill)
        .padding([edge, t.sizes.popover_padding / 2.0]);

    if has_details && open {
        // Address lines are never cut: every one is wrapped by character,
        // so a long host can be read to its end.
        let mut lines: Vec<Element<'_, Message>> = if notice.operation == Operation::OpenAddress {
            notice
                .summary
                .details
                .iter()
                .map(|line| {
                    text(display_name::readable_words(line))
                        .size(font_size)
                        .font(convert::mono_font(t))
                        // Names have no spaces and break anywhere; the
                        // reason's sentence breaks between words.
                        .wrapping(if line.contains(' ') {
                            Wrapping::WordOrGlyph
                        } else {
                            Wrapping::Glyph
                        })
                        .width(Fill)
                        .into()
                })
                .collect()
        } else {
            notice
                .failures
                .iter()
                .map(|failure| {
                    FittedSentence::new(
                        move |cut| failure::describe_with(notice.operation, failure, cut),
                        font_size,
                        font,
                    )
                    .into()
                })
                .collect()
        };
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
                .style(style::scrollable::rest(t, Chrome::Window))
                // Beside the lines, not over their ends.
                .spacing(t.sizes.gap_tight)
                .width(Fill),
        )
        .style(style::container::card(t, Chrome::Window))
        .width(Fill)
        .max_height(height)
        .padding([t.sizes.pill_gap / 2.0, t.sizes.popover_padding / 2.0]);
        column![card, strip].width(Fill).into()
    } else {
        strip.into()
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
        // A remote open of two files: the first one's name already says that
        // no app opens it, so that is reported before the download. The
        // second is downloaded and opens, which reports the caveat.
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
    fn a_caveat_leaves_a_caveat_about_something_else() {
        let mut slot = Slot::default();
        report_new(&mut slot, Operation::OpenedCopy, "n");
        report_new(&mut slot, Operation::PastesHereOnly, "a");
        report_new(&mut slot, Operation::PastesHereOnly, "b");
        assert_eq!(
            shown(&slot),
            [(Operation::PastesHereOnly, 1), (Operation::OpenedCopy, 1)]
        );
    }

    #[test]
    fn a_file_kept_in_the_trash_stacks_like_a_failure() {
        // Each names a file the person may want back, so none replaces
        // another or is replaced by a caveat.
        let mut slot = Slot::default();
        report_new(&mut slot, Operation::UndoKeptInTrash, "a");
        report_new(&mut slot, Operation::UndoKeptInTrash, "b");
        report_new(&mut slot, Operation::OpenedCopy, "n");
        assert_eq!(
            shown(&slot),
            [
                (Operation::OpenedCopy, 1),
                (Operation::UndoKeptInTrash, 1),
                (Operation::UndoKeptInTrash, 1)
            ]
        );
    }

    #[test]
    fn joining_drops_names_from_the_oldest_batch_first() {
        let mut slot = Slot::default();
        for batch in ["a", "b", "c"] {
            let failures = (0..4).map(|i| failure(&format!("{batch}{i}"))).collect();
            slot.report(Incident::mint(), Operation::Copy, failures);
        }
        for name in ["x", "y"] {
            report_new(&mut slot, Operation::Copy, name);
        }
        let joined = slot.notices().last().expect("a notice");
        assert_eq!(joined.total(), 12);
        let named = &joined.summary().details;
        let count = |batch: &str| {
            let quoted = format!("“{batch}");
            named.iter().filter(|line| line.contains(&quoted)).count()
        };
        assert_eq!((count("a"), count("b"), count("c")), (0, 4, 4), "{named:?}");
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
    fn a_notice_that_just_arrived_is_never_joined() {
        // Each time, the only two of one operation include the new one.
        let mut slot = Slot::default();
        for operation in [Operation::Copy, Operation::Move, Operation::Trash] {
            report_new(&mut slot, operation, "old");
        }
        for (count, operation) in [(4, Operation::Copy), (4, Operation::Trash)] {
            report_new(&mut slot, operation, "precious");
            let newest = slot.notice().expect("a notice");
            assert_eq!((newest.operation(), newest.total()), (operation, 1));
            assert!(newest.summary().headline.contains("“precious”"));
            assert_eq!(slot.notices().count(), count);
        }
    }

    #[test]
    fn joining_keeps_details_of_both_sides() {
        let names = |prefix: &str, count: usize| -> Vec<Failure> {
            (0..count)
                .map(|i| failure(&format!("{prefix}{i}")))
                .collect()
        };
        // How many fail in the older and the newer notice, and how many of
        // each are still named afterwards.
        for (old, new, kept_old, kept_new) in [
            (20, 20, 4, 4),
            (20, 1, 7, 1),
            (1, 20, 1, 7),
            (3, 2, 3, 2),
            (20, 3, 5, 3),
        ] {
            let mut slot = Slot::default();
            slot.report(Incident::mint(), Operation::Copy, names("old", old));
            slot.report(Incident::mint(), Operation::Copy, names("new", new));
            for name in ["x", "y"] {
                report_new(&mut slot, Operation::Copy, name);
            }
            let joined = slot.notices().last().expect("a notice");
            assert_eq!(joined.total(), old + new);
            let named = |prefix: &str| {
                let quoted = format!("“{prefix}");
                let details = &joined.summary().details;
                details.iter().filter(|line| line.contains(&quoted)).count()
            };
            assert_eq!((named("old"), named("new")), (kept_old, kept_new));
        }
    }

    #[test]
    fn a_full_notice_that_grows_names_its_newest_failure() {
        let incident = Incident::mint();
        let mut slot = Slot::default();
        for i in 0..20 {
            slot.report(incident, Operation::Open, vec![failure(&format!("f{i}"))]);
            let notice = slot.notice().expect("a notice");
            assert_eq!(notice.total(), i + 1);
            assert!(notice.failures().len() <= MAX_DETAIL_LINES);
            assert_eq!(notice.failures().last(), Some(&failure(&format!("f{i}"))));
        }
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
        assert!(slot.notices().count() <= KINDS.len() + 3);
        let failed: usize = slot
            .notices()
            .filter(|n| n.is_failure())
            .map(Notice::total)
            .sum();
        assert_eq!(failed, 1400, "none is lost from the count");
    }

    #[test]
    fn a_newer_cancel_notice_replaces_the_older_one_and_is_never_counted_as_a_failure() {
        let cancelled = Operation::Cancelled(crate::core::fs::ops::OpKind::Copy);
        let mut slot = Slot::default();
        report_new(&mut slot, Operation::Copy, "broken");
        for folder in ["one", "two", "three", "four"] {
            report_new(&mut slot, cancelled, folder);
        }
        assert_eq!(shown(&slot), [(cancelled, 1), (Operation::Copy, 1)]);
        let newest = slot.notice().expect("a notice");
        assert!(newest.summary().headline.contains("“four”"));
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
    fn what_opened_by_itself_closes_under_a_newer_notice() {
        let mut slot = Slot::default();
        report_new(&mut slot, Operation::OpenAddress, "host");
        assert!(slot.notice().is_some_and(Notice::is_expanded));
        report_new(&mut slot, Operation::Copy, "a");
        assert!(!slot.notices().any(Notice::is_expanded));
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
        let t = Theme::classic(midgard::theme::Mode::Light);
        let strips = |count: f32| shown_in(&t, count * t.sizes.ops_strip);
        assert_eq!(strips(100.0), MAX_NOTICES);
        assert_eq!(strips(6.0), 3);
        assert_eq!(strips(5.5), 2);
        assert_eq!(strips(4.0), 1);
        assert_eq!(strips(0.5), 1);
        assert_eq!(strips(-1.0), 1);
    }

    #[test]
    fn the_view_builds_for_every_state() {
        // Smoke test: building the widget tree must not panic in any state
        // (single, collapsed group, expanded group, more than the cap).
        let theme = Theme::classic(midgard::theme::Mode::Light);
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

    fn stopped() -> Stopped {
        Stopped {
            folder: "disk".into(),
            originals_stay: false,
        }
    }

    #[test]
    fn a_stopped_operation_has_its_failures_behind_details_also_a_single_one() {
        let mut slot = Slot::default();
        let (incident, _) = two_incidents();
        slot.report_stopped(incident, Operation::Copy, stopped());
        let notice = slot.notice().expect("a notice");
        assert_eq!(notice.total(), 0);
        assert!(notice.summary().details.is_empty());

        slot.report(incident, Operation::Copy, vec![failure("a")]);
        assert_eq!(shown(&slot), [(Operation::Copy, 1)]);
        let summary = slot.notice().expect("a notice").summary();
        assert!(summary.headline.starts_with("The copy stopped"));
        assert_eq!(summary.details.len(), 1);
    }

    #[test]
    fn only_a_stopped_notice_with_no_failures_is_taken_back() {
        let mut slot = Slot::default();
        let (first, second) = two_incidents();
        slot.report(first, Operation::Copy, vec![failure("a")]);
        slot.report_stopped(second, Operation::Copy, stopped());
        slot.withdraw_stopped(first);
        assert_eq!(slot.notices().count(), 2);
        slot.withdraw_stopped(second);
        assert_eq!(shown(&slot), [(Operation::Copy, 1)]);
    }

    #[test]
    fn a_stopped_operation_is_never_counted_together_with_another() {
        let mut slot = Slot::default();
        let (incident, _) = two_incidents();
        slot.report_stopped(incident, Operation::Copy, stopped());
        for name in ["a", "b", "c", "d"] {
            report_new(&mut slot, Operation::Copy, name);
        }
        let oldest = slot.notices().last().expect("a notice").summary();
        assert!(
            oldest.headline.starts_with("The copy stopped"),
            "{oldest:?}"
        );
        assert_eq!(slot.notices().count(), MAX_NOTICES);
    }
}
