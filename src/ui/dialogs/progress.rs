//! The ops progress strip — live progress + Cancel for the app's one
//! active copy/move op — and the `Subscription` bridge from
//! `core::fs::ops::run`'s plain event stream.
//!
//! `main.rs::App` owns the actual [`Progress`] snapshot (updated in place
//! as `OpEvent::Started`/`Progress` arrive off the subscription below);
//! this module only ever renders whatever snapshot it's handed. Kept
//! separate from `core::fs::ops::OpEvent` itself so the strip's rendering
//! doesn't have to pattern-match a raw event on every frame — `App::update`
//! does that translation once, per event, same split `ui::sidebar` draws
//! between `core::udisks::Mount`s and its own render-time `view`.

use iced::widget::{button, column, row, text};
use iced::{Center, Element, Fill, Subscription};
use midgard::icon::{self, Icon};
use midgard::theme::PADDINGS;
use midgard::{Chrome, ColorExt, Theme, convert, style, widget};

use crate::core::fs::ops::{OpEvent, OpKind, OpRequest};
use crate::tr;
use crate::ui::display_name::readable;

#[derive(Debug, Clone, Copy)]
pub enum Message {
    CancelRequested,
}

/// The live progress snapshot `App` accumulates from one op's event
/// stream. `main.rs` builds one from `OpEvent::Started` and mutates it in
/// place off every later `OpEvent::Progress`/`FileStarted`.
#[derive(Debug, Clone)]
pub struct Progress {
    pub kind: OpKind,
    pub current_name: Option<std::ffi::OsString>,
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// The copy is the first half of opening a file that has no local path:
    /// the strip says "Downloading", not "Copying".
    pub downloading: bool,
    /// `(done, total, more)` while a Move removes the originals of a folder
    /// it has copied. The strip then says so and counts those. `more` says
    /// that other items wait behind the folder.
    pub removing: Option<(usize, usize, bool)>,
}

impl Progress {
    pub fn started(kind: OpKind, files_total: usize, bytes_total: u64) -> Self {
        Progress {
            kind,
            current_name: None,
            files_done: 0,
            files_total,
            bytes_done: 0,
            bytes_total,
            downloading: false,
            removing: None,
        }
    }

    /// `0.0..=100.0`, clamped. `core::fs::ops::count_tree`'s pre-scan is
    /// documented best-effort (it can undercount on a permission-denied
    /// subtree), so `bytes_done` can end up slightly past `bytes_total`
    /// near the end of such an op — this must still read as "done", never
    /// overshoot the bar past its own end.
    pub fn percent(&self) -> f32 {
        if let Some((done, total, _)) = self.removing {
            return ((done as f64 / total.max(1) as f64) * 100.0).clamp(0.0, 100.0) as f32;
        }
        // Removing is counted in items: bytes are not what takes the time.
        if matches!(self.kind, OpKind::Trash | OpKind::Delete) {
            // A removal announces itself with a total of 0 while it still
            // counts what is there, so unknown reads as "not started".
            if self.files_total == 0 {
                return 0.0;
            }
            return ((self.files_done as f64 / self.files_total as f64) * 100.0).clamp(0.0, 100.0)
                as f32;
        }
        if self.bytes_total == 0 {
            // Nothing to divide by (every source was an empty directory,
            // or the pre-scan saw nothing at all) — "done" is the honest
            // reading, not a divide-by-zero.
            return 100.0;
        }
        ((self.bytes_done as f64 / self.bytes_total as f64) * 100.0).clamp(0.0, 100.0) as f32
    }
}

/// Bridges `core::fs::ops::run`'s plain `BoxStream` into an
/// `iced::Subscription`, identified by `request` (`OpRequest`'s manual
/// `Hash`-by-`id` — see that type's doc comment) so iced keeps the same
/// running op's stream alive across re-renders and tears it down the
/// moment `App::subscription` stops including it (the op finished, or
/// `active_op` was replaced by a fresh one). Mirrors `ui::dirview::watch::
/// subscription`'s `Subscription::run_with(location.clone(), build)` shape
/// exactly, just keyed by an op instead of a `Location`.
pub fn subscription(request: &OpRequest) -> Subscription<OpEvent> {
    Subscription::run_with(request.clone(), crate::core::fs::ops::run)
}

/// Whether Cancel would still stop anything.
fn can_cancel(progress: &Progress) -> bool {
    !matches!(progress.removing, Some((_, _, false)))
}

/// What the strip says.
fn label(progress: &Progress) -> String {
    if let Some((done, total, more)) = progress.removing {
        return if more {
            tr!("progress-removing-originals", done = done, total = total)
        } else {
            tr!(
                "progress-removing-originals-last",
                done = done,
                total = total
            )
        };
    }
    let name = progress
        .current_name
        .as_deref()
        .map(readable)
        .unwrap_or_default();
    let (done, total) = (progress.files_done, progress.files_total);
    // One whole message per verb and per with/without-name case, not a verb
    // spliced into a sentence: other languages inflect the verb.
    match (progress.kind, name.is_empty()) {
        (_, true) if progress.downloading => {
            tr!("progress-downloading", done = done, total = total)
        }
        (_, false) if progress.downloading => {
            tr!(
                "progress-downloading-named",
                name = name.as_str(),
                done = done,
                total = total
            )
        }
        (OpKind::Copy, true) => tr!("progress-copying", done = done, total = total),
        (OpKind::Copy, false) => {
            tr!(
                "progress-copying-named",
                name = name.as_str(),
                done = done,
                total = total
            )
        }
        (OpKind::Move, true) => tr!("progress-moving", done = done, total = total),
        (OpKind::Move, false) => {
            tr!(
                "progress-moving-named",
                name = name.as_str(),
                done = done,
                total = total
            )
        }
        (OpKind::Trash, true) => tr!("progress-trashing", done = done, total = total),
        (OpKind::Trash, false) => {
            tr!(
                "progress-trashing-named",
                name = name.as_str(),
                done = done,
                total = total
            )
        }
        (OpKind::Delete, true) => tr!("progress-deleting", done = done, total = total),
        (OpKind::Delete, false) => {
            tr!(
                "progress-deleting-named",
                name = name.as_str(),
                done = done,
                total = total
            )
        }
    }
}

/// Renders the strip: an icon, "Copying/Moving <name>… N of M", a progress
/// bar, and a Cancel button. `App::view` only calls this while
/// `active_op`/`active_op_progress` are both `Some` — there is no "empty"
/// rendering here to keep honest, the caller decides whether to show it at
/// all.
pub fn view<'a>(t: &'a Theme, progress: &'a Progress) -> Element<'a, Message> {
    let label = label(progress);

    let icon = icon::icon(
        t,
        Icon::ClipboardPaste,
        t.sizes.icon_row,
        t.ground(Chrome::Window).text.primary.into_iced(),
    );

    let text_col = column![
        text(label)
            .size(t.typography.roles.secondary.size)
            .font(convert::ui_font(t)),
        widget::progress_rule(t, Chrome::Window, progress.percent() / 100.0),
    ]
    .spacing(t.sizes.gap_tight)
    .width(Fill);

    let cancel = button(icon::icon(
        t,
        Icon::X,
        t.sizes.icon_row,
        t.ground(Chrome::Window).text.primary.into_iced(),
    ))
    .style(style::button::bare(t, Chrome::Window))
    .padding(PADDINGS.strip)
    // Without `on_press` the button is drawn disabled.
    .on_press_maybe(can_cancel(progress).then_some(Message::CancelRequested));

    // Stage 12: `widget::footer_strip` — the footer band a window docks its
    // transient chrome into (this strip and `ui::dialogs::undo_toast`'s,
    // which occupy the identical band and must read as one continuous piece
    // of chrome when one replaces the other — see that helper's doc
    // comment, promoted from exactly this pair).
    widget::footer_strip(
        t,
        Chrome::Window,
        row![icon, text_col, cancel]
            .spacing(t.sizes.pill_gap)
            .align_y(Center)
            .width(Fill),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_strip_marks_the_name_it_is_working_on() {
        let mut progress = Progress::started(OpKind::Copy, 1, 1);
        progress.current_name = Some("a\u{202E}b\nc".into());
        let name = "a\u{FFFD}b\u{FFFD}c";
        assert_eq!(
            label(&progress),
            tr!("progress-copying-named", name = name, done = 0, total = 1)
        );
    }

    #[test]
    fn percent_is_zero_at_the_start() {
        let progress = Progress::started(OpKind::Copy, 4, 4000);
        assert_eq!(progress.percent(), 0.0);
    }

    #[test]
    fn percent_scales_with_bytes_done() {
        let mut progress = Progress::started(OpKind::Copy, 4, 4000);
        progress.bytes_done = 2000;
        assert_eq!(progress.percent(), 50.0);
    }

    #[test]
    fn percent_never_exceeds_100_even_if_bytes_done_overshoots() {
        let mut progress = Progress::started(OpKind::Copy, 1, 100);
        progress.bytes_done = 150; // the pre-scan undercounted
        assert_eq!(progress.percent(), 100.0);
    }

    #[test]
    fn removal_percent_counts_items_not_bytes() {
        let mut progress = Progress::started(OpKind::Delete, 4, 0);
        progress.files_done = 1;
        assert_eq!(progress.percent(), 25.0);
        let mut trashing = Progress::started(OpKind::Trash, 2, 0);
        trashing.files_done = 2;
        assert_eq!(trashing.percent(), 100.0);
    }

    #[test]
    fn removing_the_originals_is_said_and_counted() {
        let mut progress = Progress::started(OpKind::Move, 2, 100);
        progress.bytes_done = 100;
        progress.removing = Some((1, 4, true));
        assert_eq!(progress.percent(), 25.0);
        assert_eq!(
            label(&progress),
            "Removing the copied originals\u{2026} 1 of 4. Cancel won't stop this, only later items."
        );
        assert!(can_cancel(&progress));
        progress.removing = Some((1, 4, false));
        assert_eq!(
            label(&progress),
            "Removing the copied originals\u{2026} 1 of 4. This can't be cancelled."
        );
        assert!(!can_cancel(&progress));
    }

    #[test]
    fn percent_is_100_when_the_total_is_zero() {
        let progress = Progress::started(OpKind::Copy, 0, 0);
        assert_eq!(progress.percent(), 100.0);
    }

    /// What clicking everywhere on the strip sends.
    fn clicked_all_over(progress: &Progress) -> Vec<Message> {
        let theme = Theme::classic(midgard::theme::Mode::Light);
        let mut ui = iced_test::simulator(view(&theme, progress));
        for x in (4..1024).step_by(8) {
            for y in (4..100).step_by(8) {
                ui.point_at(iced::Point::new(x as f32, y as f32));
                ui.simulate(iced_test::simulator::click());
            }
        }
        ui.into_messages().collect()
    }

    #[test]
    fn the_cancel_button_does_nothing_once_nothing_can_be_cancelled() {
        let mut progress = Progress::started(OpKind::Move, 2, 100);
        progress.removing = Some((1, 4, true));
        assert!(!clicked_all_over(&progress).is_empty());
        progress.removing = Some((1, 4, false));
        assert!(clicked_all_over(&progress).is_empty());
    }
}
