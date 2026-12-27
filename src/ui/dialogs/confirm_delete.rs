//! The question asked before anything is deleted for good: Shift+Delete, and
//! a plain Delete where there is no trash. Moving to the trash never asks.
//!
//! `App` owns when it opens and what an answer does
//! (`app::confirm_delete`); this module is the state, the key mapping and
//! the drawing.
//!
//! The dialog holds the items it asks about. They are fixed when it opens,
//! so nothing that happens to the folder or the selection behind it changes
//! what an answer applies to.
//!
//! # Keyboard
//!
//! iced buttons have no keyboard focus of their own, so the dialog keeps it:
//! one of its two buttons is focused, drawn as the terracotta one (the style
//! guide's "the thing that will happen when you press Enter"). It starts on
//! Cancel. Escape cancels from anywhere, Tab and Left/Right move the focus,
//! Enter presses the focused button. Every other key does nothing, and so
//! does a key that is merely still held down ([`key_message`]).
//!
//! # Small windows
//!
//! The delete button is offered only while the name and "cannot be undone"
//! are drawn whole beside it. A window too small for that gets Cancel alone,
//! and the keyboard follows: the view reports what it shows
//! ([`Message::Offered`]), and until it has, the focus can't leave Cancel.

use std::ffi::OsStr;

use iced::keyboard;
use iced::keyboard::key::Named;
use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, row, text};
use iced::{Center, Element, Fill, Length, Padding, Pixels};
use saola_theme::icon::{self, Icon};
use saola_theme::{Chrome, ColorExt, Surface, Theme, convert, overflow, style, widget};

use crate::core::vfs::Location;
use crate::tr;
use crate::ui::display_name;
use crate::ui::fresh_pointer::FreshPointer;
use crate::ui::pinned_footer::PinnedFooter;
use crate::ui::short_window::{Ends, Fit, FittedLine, ShortWindow, WholeLines};

/// Roughly how many lines of the title the name may take, so that the whole
/// question can normally be read in a small window. The buttons don't rely
/// on it: a window too short for the question gets the short one, see
/// [`ShortWindow`].
const NAME_LINES: f32 = 1.5;

/// The same for a window too short for that: about half a line, so that the
/// widest letters still fit one.
const SHORT_NAME_LINES: f32 = 0.6;

/// Which button Enter presses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    /// The default: a stray Enter keeps the files.
    #[default]
    Cancel,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Message {
    /// The Cancel button, or Escape.
    CancelRequested,
    /// The delete button.
    DeleteRequested,
    /// Enter: whichever button is focused.
    FocusedPressed,
    /// Tab and friends. There are two buttons, so "the other one" is the
    /// answer in either direction.
    FocusMoved,
    /// From the view: whether the delete button is on screen, with the whole
    /// question above it.
    Offered(bool),
}

/// What the person decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Cancel,
    Delete,
}

/// The open question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmDelete {
    locations: Vec<Location>,
    focus: Focus,
    /// See [`Message::Offered`]. Only the drawn dialog sets it.
    offered: bool,
}

impl ConfirmDelete {
    pub fn new(locations: Vec<Location>) -> Self {
        ConfirmDelete {
            locations,
            focus: Focus::default(),
            offered: false,
        }
    }

    /// The items the question is about.
    pub fn locations(&self) -> &[Location] {
        &self.locations
    }

    /// Consumes the question, handing back exactly the items it named.
    pub fn into_locations(self) -> Vec<Location> {
        self.locations
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    /// `Some` once the question has been answered.
    pub fn update(&mut self, message: Message) -> Option<Outcome> {
        match message {
            Message::CancelRequested => Some(Outcome::Cancel),
            Message::DeleteRequested => Some(Outcome::Delete),
            Message::FocusedPressed => Some(match self.focus {
                Focus::Cancel => Outcome::Cancel,
                Focus::Delete => Outcome::Delete,
            }),
            Message::FocusMoved => {
                self.focus = match self.focus {
                    Focus::Cancel if self.offered => Focus::Delete,
                    _ => Focus::Cancel,
                };
                None
            }
            Message::Offered(offered) => {
                self.offered = offered;
                if !offered {
                    self.focus = Focus::Cancel;
                }
                None
            }
        }
    }

    /// The first item's name, made safe to read.
    fn name(&self) -> String {
        self.locations
            .first()
            .map(|location| match location.path.file_name() {
                Some(name) => display_name::readable(name),
                None => display_name::readable(OsStr::new(&location.to_string())),
            })
            .unwrap_or_default()
    }

    /// "Delete “a.txt” permanently?" for one item, a count for more, with
    /// `name` as it is to be shown.
    fn sentence(&self, name: &str) -> String {
        tr!(
            "confirm-delete-title",
            count = self.locations.len(),
            name = name
        )
    }

    /// The sentence with the name cut in the middle to `name_units`, so no
    /// name can push the buttons out of view.
    fn title(&self, name_units: usize) -> String {
        self.sentence(&display_name::elide_middle(&self.name(), name_units))
    }
}

/// What a key press means to the open question; `None` for keys it ignores.
///
/// A repeat (the key is still held from before) only ever counts for Escape,
/// the safe direction. So a key that opened the question can't also answer
/// it, and holding Enter or Tab can't run through the focus and the answer.
/// Escape works with modifiers held, because the Shift of Shift+Delete may
/// still be down; Enter must be bare.
pub fn key_message(event: &keyboard::Event) -> Option<Message> {
    let keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(named),
        modifiers,
        repeat,
        ..
    } = event
    else {
        return None;
    };
    match named {
        Named::Escape => Some(Message::CancelRequested),
        _ if *repeat => None,
        Named::Enter if modifiers.is_empty() => Some(Message::FocusedPressed),
        Named::Tab if modifiers.is_empty() || *modifiers == keyboard::Modifiers::SHIFT => {
            Some(Message::FocusMoved)
        }
        Named::ArrowLeft | Named::ArrowRight if modifiers.is_empty() => Some(Message::FocusMoved),
        _ => None,
    }
}

/// How many of the view's versions, from the first, have the delete button.
const WITH_DELETE: usize = 6;

pub fn view<'a>(t: &'a Theme, dialog: &'a ConfirmDelete) -> Element<'a, Message> {
    let gap = t.sizes.popover_padding / 2.0;
    let edge = t.sizes.pill_gap / 2.0;
    let around_a_small_one = Padding::from([edge, t.sizes.popover_padding]);

    // `WordOrGlyph`: a long name without spaces wraps instead of running out
    // of the card. The buttons sit side by side in the usual strip, or, where
    // a font makes them too wide for that, one under the other without it.
    let roomy = |name_lines: f32, stacked: bool| {
        let fit = Fit::default();
        let size = t.typography.size.dialog_title;
        let name_units = overflow::unit_budget(t.sizes.dialog_width * name_lines, size);
        let title = wrapped(t, dialog.title(name_units), size);
        let words = words(t, title, size, tr!("confirm-delete-body"), gap);
        let pair = buttons(
            t,
            dialog.focus,
            t.paddings.dialog_button,
            fit.clone(),
            stacked,
        );
        let footer = if stacked {
            pair
        } else {
            widget::footer_strip(t, Surface::Paper, pair)
        };
        let card = card(t, words, footer, gap, t.sizes.popover_padding.into());
        (card, fit)
    };
    // For a window too small even for that: the name on one smaller line, cut
    // to the width there really is, over smaller buttons.
    let cramped = |body: String| {
        let fit = Fit::default();
        let size = t.typography.size.body;
        let title = FittedLine::new(
            dialog.name(),
            |name| dialog.sentence(name),
            size,
            convert::display_font(t),
            t.on_paper.primary.into_iced(),
            fit.clone(),
        );
        let words = words(t, title.into(), size, body, 0.0);
        let footer = buttons(t, dialog.focus, t.paddings.pill_button, fit.clone(), true);
        (card(t, words, footer, edge, around_a_small_one), fit)
    };
    // Where the question can't be shown whole it isn't asked: Cancel alone,
    // under a line saying why if there is room for one.
    let too_small = |said: bool| {
        let why: Element<'a, Message> = if said {
            body_text(t, tr!("confirm-delete-too-small"))
        } else {
            column![].into()
        };
        let cancel = cancel_button(t, true, t.paddings.pill_button);
        let card = card(t, why, cancel, edge, around_a_small_one);
        (card, Fit::default())
    };

    let offered = dialog.offered;
    ShortWindow::new(vec![
        roomy(NAME_LINES, false),
        roomy(SHORT_NAME_LINES, false),
        roomy(NAME_LINES, true),
        roomy(SHORT_NAME_LINES, true),
        cramped(tr!("confirm-delete-body")),
        cramped(tr!("confirm-delete-body-short")),
        too_small(true),
        too_small(false),
    ])
    .on_chosen(move |chosen| {
        let now = chosen < WITH_DELETE;
        (now != offered).then_some(Message::Offered(now))
    })
    .into()
}

/// The dialog's surface with `words` over `footer`, `spacing` apart.
///
/// The buttons are pinned: if even this doesn't fit, the words give way.
fn card<'a>(
    t: &'a Theme,
    words: Element<'a, Message>,
    footer: Element<'a, Message>,
    spacing: f32,
    padding: Padding,
) -> Element<'a, Message> {
    let content = PinnedFooter::new(words, footer, spacing);
    container(container(content).width(Length::Fixed(t.sizes.dialog_width)))
        .style(style::dialog::surface(t))
        .padding(padding)
        .into()
}

/// A title that wraps.
fn wrapped<'a>(t: &'a Theme, title: String, size: f32) -> Element<'a, Message> {
    text(title)
        .size(size)
        .font(convert::display_font(t))
        .color(t.on_paper.primary.into_iced())
        .wrapping(Wrapping::WordOrGlyph)
        .width(Fill)
        .into()
}

fn body_text<'a>(t: &'a Theme, words: String) -> Element<'a, Message> {
    text(words)
        .size(t.typography.size.secondary)
        .font(convert::ui_font_regular(t))
        .color(t.on_paper.secondary.into_iced())
        .wrapping(Wrapping::WordOrGlyph)
        .width(Fill)
        .into()
}

/// The title and the warning under it, `gap` apart. Only whole lines are
/// drawn.
fn words<'a>(
    t: &'a Theme,
    title: Element<'a, Message>,
    size: f32,
    body: String,
    gap: f32,
) -> Element<'a, Message> {
    let line = |size: f32| {
        iced::widget::text::LineHeight::default()
            .to_absolute(Pixels(size))
            .0
    };
    column![
        WholeLines::new(title, line(size)),
        WholeLines::new(body_text(t, body), line(t.typography.size.secondary)),
    ]
    .spacing(gap)
    .into()
}

fn button_label<'a>(t: &'a Theme, words: String) -> iced::widget::Text<'a> {
    text(words)
        .size(t.typography.size.body)
        .font(convert::ui_font(t))
}

fn cancel_button<'a>(t: &'a Theme, focused: bool, padding: [f32; 2]) -> Element<'a, Message> {
    button(button_label(t, tr!("action-cancel")))
        .style(style::button::emphasis(
            t,
            Surface::Paper,
            Chrome::Window,
            focused,
        ))
        .padding(padding)
        .on_press(Message::CancelRequested)
        .into()
}

/// Cancel at one end, delete at the other.
fn buttons<'a>(
    t: &'a Theme,
    focus: Focus,
    padding: [f32; 2],
    fit: Fit,
    stacked: bool,
) -> Element<'a, Message> {
    let on_delete = focus == Focus::Delete;
    let cancel = cancel_button(t, !on_delete, padding);

    // The glyph is tinted here, not by the button, so it follows the label:
    // ivory on terracotta, ink at rest.
    let glyph = if on_delete {
        t.palette.paper.into_iced()
    } else {
        t.on_paper.primary.into_iced()
    };
    let delete = button(
        row![
            icon::icon(Icon::Trash2, t.sizes.icon_row, glyph),
            button_label(t, tr!("confirm-delete-button")),
        ]
        .spacing(t.sizes.pill_gap)
        .align_y(Center),
    )
    .style(style::button::emphasis(
        t,
        Surface::Paper,
        Chrome::Window,
        on_delete,
    ))
    .padding(padding)
    .on_press(Message::DeleteRequested);

    // The second half of a double-click on the menu's Delete row must not
    // land on the delete button unseen.
    let delete = FreshPointer::new(delete).clear_of_surroundings();
    let ends = Ends::new(cancel, delete, t.sizes.pill_gap, fit);
    if stacked {
        ends.or_stacked().into()
    } else {
        ends.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(names: &[&str]) -> ConfirmDelete {
        ConfirmDelete::new(
            names
                .iter()
                .map(|name| Location::local(format!("/scratch/{name}")))
                .collect(),
        )
    }

    fn press(named: Named, modifiers: keyboard::Modifiers, repeat: bool) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(named),
            modified_key: keyboard::Key::Named(named),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat,
        }
    }

    const NONE: keyboard::Modifiers = keyboard::Modifiers::empty();

    #[test]
    fn one_item_is_named_and_more_are_counted() {
        assert_eq!(
            question(&["a b.txt"]).title(50),
            "Delete “a b.txt” permanently?"
        );
        assert_eq!(
            question(&["a", "b", "c"]).title(50),
            "Delete 3 items permanently?"
        );
        assert!(tr!("confirm-delete-body").contains("cannot be undone"));
    }

    #[test]
    fn a_hostile_or_endless_name_cannot_garble_the_question() {
        assert_eq!(
            question(&["cod\u{202E}exe\n.txt"]).title(50),
            "Delete “cod\u{FFFD}exe\u{FFFD}.txt” permanently?"
        );
        assert_eq!(
            question(&["abcdefghij.txt"]).title(9),
            "Delete “abcd….txt” permanently?"
        );
    }

    #[test]
    fn enter_cancels_until_the_focus_is_moved_to_delete() {
        let mut dialog = question(&["a"]);
        assert_eq!(dialog.focus(), Focus::Cancel);
        // Nothing has drawn the delete button yet, so it can't be focused.
        assert_eq!(dialog.update(Message::FocusMoved), None);
        assert_eq!(dialog.focus(), Focus::Cancel);
        dialog.update(Message::Offered(true));
        assert_eq!(
            dialog.update(Message::FocusedPressed),
            Some(Outcome::Cancel)
        );
        assert_eq!(dialog.update(Message::FocusMoved), None);
        assert_eq!(
            dialog.update(Message::FocusedPressed),
            Some(Outcome::Delete)
        );
        assert_eq!(dialog.update(Message::FocusMoved), None);
        assert_eq!(dialog.focus(), Focus::Cancel);
        // The window shrinks under a focused delete button.
        dialog.update(Message::FocusMoved);
        dialog.update(Message::Offered(false));
        assert_eq!(
            dialog.update(Message::FocusedPressed),
            Some(Outcome::Cancel)
        );
    }

    #[test]
    fn a_held_key_can_only_cancel() {
        for named in [
            Named::Enter,
            Named::Tab,
            Named::ArrowLeft,
            Named::ArrowRight,
            Named::Delete,
        ] {
            assert_eq!(key_message(&press(named, NONE, true)), None, "{named:?}");
        }
        assert_eq!(
            key_message(&press(Named::Escape, NONE, true)),
            Some(Message::CancelRequested)
        );
    }

    #[test]
    fn only_the_dialogs_own_keys_mean_anything() {
        let shift = keyboard::Modifiers::SHIFT;
        assert_eq!(
            key_message(&press(Named::Enter, NONE, false)),
            Some(Message::FocusedPressed)
        );
        assert_eq!(
            key_message(&press(Named::Tab, shift, false)),
            Some(Message::FocusMoved)
        );
        // Shift may still be down from Shift+Delete.
        assert_eq!(
            key_message(&press(Named::Escape, shift, false)),
            Some(Message::CancelRequested)
        );
        assert_eq!(key_message(&press(Named::Enter, shift, false)), None);
        assert_eq!(key_message(&press(Named::Delete, NONE, false)), None);
        assert_eq!(key_message(&press(Named::Delete, shift, false)), None);
        assert_eq!(key_message(&press(Named::Space, NONE, false)), None);
    }

    #[test]
    fn both_focus_states_draw_without_panicking() {
        let t = Theme::saola();
        let mut dialog = question(&["a"]);
        let _ = view(&t, &dialog);
        dialog.update(Message::Offered(true));
        dialog.update(Message::FocusMoved);
        let _ = view(&t, &dialog);
    }
}
