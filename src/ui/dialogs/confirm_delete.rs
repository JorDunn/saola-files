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
//! one of its two buttons is focused, drawn as the filled one (the style
//! guide's "the thing that will happen when you press Enter"). It starts on
//! Cancel. Escape cancels from anywhere, Tab and Left/Right move the focus,
//! Enter presses the focused button. Every other key does nothing, and so
//! does a key that is merely still held down ([`key_message`]).

use std::ffi::OsStr;

use iced::keyboard;
use iced::keyboard::key::Named;
use iced::widget::text::Wrapping;
use iced::widget::{Space, button, container, row, text};
use iced::{Center, Element, Fill, Length};
use midgard::icon::{self, Icon};
use midgard::theme::PADDINGS;
use midgard::{Chrome, ColorExt, Theme, convert, overflow, style, widget};

use crate::core::vfs::Location;
use crate::tr;
use crate::ui::display_name;
use crate::ui::fresh_pointer::FreshPointer;
use crate::ui::pinned_footer::PinnedFooter;

/// Roughly how many lines of the title the name may take, so that the whole
/// question can normally be read in a small window. The buttons don't rely
/// on it; see [`PinnedFooter`].
const NAME_LINES: f32 = 1.5;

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
}

impl ConfirmDelete {
    pub fn new(locations: Vec<Location>) -> Self {
        ConfirmDelete {
            locations,
            focus: Focus::default(),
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
                    Focus::Cancel => Focus::Delete,
                    Focus::Delete => Focus::Cancel,
                };
                None
            }
        }
    }

    /// "Delete “a.txt” permanently?" for one item, a count for more.
    /// The name is made readable and cut in the middle to `name_units`, so
    /// no name can garble the question or push the buttons out of view.
    fn title(&self, name_units: usize) -> String {
        let name = self
            .locations
            .first()
            .map(|location| match location.path.file_name() {
                Some(name) => display_name::readable(name),
                None => display_name::readable(OsStr::new(&location.to_string())),
            })
            .unwrap_or_default();
        let name = display_name::elide_middle(&name, name_units);
        tr!(
            "confirm-delete-title",
            count = self.locations.len(),
            name = name
        )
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

pub fn view<'a>(t: &'a Theme, dialog: &'a ConfirmDelete) -> Element<'a, Message> {
    // `WordOrGlyph`: a long name without spaces wraps instead of running out
    // of the card.
    let name_units = overflow::unit_budget(
        t.sizes.dialog_width * NAME_LINES,
        t.typography.roles.dialog_title.size,
    );
    let title = text(dialog.title(name_units))
        .size(t.typography.roles.dialog_title.size)
        .font(convert::display_font(t))
        .color(t.ground(Chrome::Window).text.primary.into_iced())
        .wrapping(Wrapping::WordOrGlyph)
        .width(Fill);
    let body = text(tr!("confirm-delete-body"))
        .size(t.typography.roles.secondary.size)
        .font(convert::ui_font_regular(t))
        .color(t.ground(Chrome::Window).text.secondary.into_iced())
        .width(Fill);

    // If the window is too small for all of it, the title gives way first,
    // then the warning, and the buttons never do. How tall the text is
    // depends on the installed fonts, so this can't be settled by limiting
    // the name alone.
    let spacing = t.sizes.popover_padding / 2.0;
    let words = PinnedFooter::new(
        container(title).clip(true),
        container(body).clip(true),
        spacing,
    );
    let content = PinnedFooter::new(words, footer(t, dialog.focus), spacing);
    container(container(content).width(Length::Fixed(t.sizes.dialog_width)))
        .style(style::dialog::surface(t, Chrome::Window))
        .padding(t.sizes.popover_padding)
        .into()
}

fn footer<'a>(t: &'a Theme, focus: Focus) -> Element<'a, Message> {
    let label = |words: String| {
        text(words)
            .size(t.typography.roles.body.size)
            .font(convert::ui_font(t))
    };
    let on_delete = focus == Focus::Delete;
    let cancel = button(label(tr!("action-cancel")))
        .style(style::button::emphasis(t, Chrome::Window, !on_delete))
        .padding(PADDINGS.dialog_button)
        .on_press(Message::CancelRequested);

    // The glyph is tinted here, not by the button, so it follows the label:
    // the label of a filled control, or of one at rest.
    let ground = t.ground(Chrome::Window);
    let glyph = if on_delete {
        ground.interaction.on_active.into_iced()
    } else {
        ground.control.rest_text.into_iced()
    };
    let delete = button(
        row![
            icon::icon(t, Icon::Trash2, t.sizes.icon_row, glyph),
            label(tr!("confirm-delete-button")),
        ]
        .spacing(t.sizes.pill_gap)
        .align_y(Center),
    )
    .style(style::button::emphasis(t, Chrome::Window, on_delete))
    .padding(PADDINGS.dialog_button)
    .on_press(Message::DeleteRequested);

    widget::footer_strip(
        t,
        Chrome::Window,
        row![
            cancel,
            Space::new().width(Fill),
            // The second half of a double-click on the menu's Delete row must
            // not land here unseen.
            FreshPointer::new(delete)
        ]
        .width(Fill)
        .align_y(Center),
    )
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
        let t = Theme::classic(midgard::theme::Mode::Light);
        let mut dialog = question(&["a"]);
        let _ = view(&t, &dialog);
        dialog.update(Message::FocusMoved);
        let _ = view(&t, &dialog);
    }
}
