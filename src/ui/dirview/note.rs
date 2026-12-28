//! What is said about the open name field, such as why its name was refused:
//! a card drawn over the listing, directly below the field, or above it when
//! there is no room below. It may cover other rows and tiles while it shows.
//!
//! [`NoteBeside`] wraps the thing the card must not cover and works the place
//! out while it is drawn. Only then is it known what of the listing is on
//! screen, so the card follows a scroll by itself and nothing is laid out for
//! it: nothing moves when it comes or goes. It takes no events.

use std::cell::RefCell;
use std::ffi::OsStr;

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer::{self, Renderer as _};
use iced::advanced::text::{self as core_text, Paragraph as _, Renderer as _};
use iced::advanced::widget::{self, Tree, Widget};
use iced::advanced::{Clipboard, Shell, overlay};
use iced::widget::text::{LineHeight, Shaping, Wrapping};
use iced::{Element, Event, Font, Length, Pixels, Point, Rectangle, Size, Vector, mouse};
use midgard::{Chrome, Theme, convert, style};

use crate::ui::display_name;

/// The id the words of a note are reported under.
pub const NOTE_ID: &str = "rename-note";

/// The fewest width units a shortened path or name keeps.
const LEAST_UNITS: usize = 12;

/// The words of a note.
pub(super) struct Note {
    text: String,
    /// Paths and names in `text` that may be shortened in the middle, the
    /// first one first, when the whole of it has no room.
    long: [String; 2],
}

impl Note {
    pub(super) fn new(text: &str, long: [String; 2]) -> Self {
        // A server words some reasons itself, and names can hold anything.
        let readable = |text: &str| display_name::readable(OsStr::new(text));
        Note {
            text: readable(text),
            long: long.map(|part| readable(&part)),
        }
    }

    /// The text with as much of its paths and names as `fits` allows.
    fn fitted(&self, fits: impl Fn(&str) -> bool) -> String {
        let mut text = self.text.clone();
        for part in &self.long {
            if fits(&text) {
                break;
            }
            let units = part.chars().count();
            if units <= LEAST_UNITS || !text.contains(part.as_str()) {
                continue;
            }
            let cut = |units| text.replace(part.as_str(), &display_name::elide_middle(part, units));
            // The most units that fit, found by halving.
            let (mut low, mut high) = (LEAST_UNITS, units);
            while low < high {
                let middle = low + (high - low).div_ceil(2);
                if fits(&cut(middle)) {
                    low = middle;
                } else {
                    high = middle - 1;
                }
            }
            text = cut(low);
        }
        text
    }
}

/// Which side of `anchor` a card goes, as the part of `view` it may use
/// there, and whether that is below. `height` is what the card needs.
fn side(anchor: Rectangle, view: Rectangle, height: f32, gap: f32) -> (Rectangle, bool) {
    let top = (anchor.y + anchor.height + gap).max(view.y);
    let below = Rectangle {
        y: top,
        height: (view.y + view.height - top).max(0.0),
        ..view
    };
    let above = Rectangle {
        height: (anchor.y - gap - view.y).clamp(0.0, view.height),
        ..view
    };
    if height <= below.height || (height > above.height && below.height >= above.height) {
        (below, true)
    } else {
        (above, false)
    }
}

/// `content`, with `note` drawn beside it.
pub(super) struct NoteBeside<'a, Message> {
    content: Element<'a, Message>,
    note: Option<Note>,
    theme: &'a Theme,
    headroom: f32,
    /// Where the card starts, from the left of `content`; `None` centres it.
    inset: Option<f32>,
}

impl<'a, Message> NoteBeside<'a, Message> {
    /// Without a note it is `content` alone, and keeps `content`'s state when
    /// one comes: the thing that can get a note is always wrapped.
    pub(super) fn new(
        content: impl Into<Element<'a, Message>>,
        note: Option<Note>,
        theme: &'a Theme,
    ) -> Self {
        NoteBeside {
            content: content.into(),
            note,
            theme,
            headroom: 0.0,
            inset: None,
        }
    }

    /// A card above may also use this much over the scrolled rows: the
    /// list's column header. A small window has little room without it.
    pub(super) fn headroom(mut self, headroom: f32) -> Self {
        self.headroom = headroom;
        self
    }

    /// Starts the card `inset` from the left of `content`, where the name is,
    /// instead of centring it: a list row is much wider than its name field.
    pub(super) fn inset(mut self, inset: f32) -> Self {
        self.inset = Some(inset);
        self
    }

    fn padding(&self) -> Size {
        // Little above and below: every line counts in a small window.
        Size::new(self.theme.sizes.pill_gap, self.theme.sizes.pill_gap / 4.0)
    }

    fn words<'t>(&self, content: &'t str, width: f32) -> core_text::Text<&'t str, Font> {
        core_text::Text {
            content,
            bounds: Size::new(width, f32::INFINITY),
            size: Pixels(self.theme.typography.roles.secondary.size),
            line_height: LineHeight::default(),
            font: convert::ui_font_regular(self.theme),
            align_x: core_text::Alignment::Default,
            align_y: iced::alignment::Vertical::Top,
            shaping: Shaping::Advanced,
            wrapping: Wrapping::WordOrGlyph,
        }
    }

    fn measure(&self, content: &str, width: f32) -> Size {
        type Paragraph = <iced::Renderer as core_text::Renderer>::Paragraph;
        Paragraph::with_text(self.words(content, width)).min_bounds()
    }

    /// Where the card goes and what it says: `(the part of the listing it is
    /// drawn in, the card, the text)`. `None` while `anchor` is out of sight.
    fn place(&self, anchor: Rectangle, view: Rectangle) -> Option<(Rectangle, Rectangle, String)> {
        let note = self.note.as_ref()?;
        if anchor.y >= view.y + view.height || anchor.y + anchor.height <= view.y {
            return None;
        }
        let sizes = &self.theme.sizes;
        let (pad, gap) = (self.padding(), sizes.pill_gap / 4.0);
        let view = Rectangle {
            y: view.y - self.headroom,
            height: view.height + self.headroom,
            ..view
        };
        // Clear of the scrollbar, which lies over the right of the listing.
        let right = sizes.grid_tile_gap;
        let widest = (view.width - gap - right - 2.0 * pad.width).max(1.0);
        let usual = widest.min(sizes.menu_width);
        let card_height = |text: &str, width| self.measure(text, width).height + 2.0 * pad.height;

        // More than any card needs picks the larger side.
        let room = side(anchor, view, f32::INFINITY, gap).0.height;
        // Wider than usual only if that is what it takes.
        let width = if card_height(&note.text, usual) <= room {
            usual
        } else {
            widest
        };
        let text = note.fitted(|text| card_height(text, width) <= room);
        let words = self.measure(&text, width);
        let size = Size::new(
            words.width + 2.0 * pad.width,
            words.height + 2.0 * pad.height,
        );
        let (part, below) = side(anchor, view, size.height, gap);
        // By the field, moved in from the edges of the listing.
        let x = self
            .inset
            .map_or(anchor.center_x() - size.width / 2.0, |inset| {
                anchor.x + inset
            })
            .min(view.x + view.width - right - size.width)
            .max(view.x + gap);
        let y = if below {
            part.y
        } else {
            // Too tall for the room: its start is what has to be seen.
            (part.y + part.height - size.height).max(part.y)
        };
        Some((part, Rectangle::new(Point::new(x, y), size), text))
    }
}

/// Where the last frame drew the words, and what they were: for `operate`,
/// which is not told what is on screen.
#[derive(Default)]
struct Drawn(RefCell<Option<(Rectangle, String)>>);

impl<Message> Widget<Message, iced::Theme, iced::Renderer> for NoteBeside<'_, Message> {
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<Drawn>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(Drawn::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let Some(child) = tree.children.first_mut() else {
            return layout::Node::new(Size::ZERO);
        };
        self.content.as_widget_mut().layout(child, renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        if let Some(child) = tree.children.first_mut() {
            self.content
                .as_widget_mut()
                .operate(child, layout, renderer, operation);
        }
        if self.note.is_some()
            && let Some((bounds, text)) = &*tree.state.downcast_ref::<Drawn>().0.borrow()
        {
            operation.text(Some(&widget::Id::new(NOTE_ID)), *bounds, text);
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Some(child) = tree.children.first_mut() {
            self.content.as_widget_mut().update(
                child, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        tree.children
            .first()
            .map_or(mouse::Interaction::None, |child| {
                self.content
                    .as_widget()
                    .mouse_interaction(child, layout, cursor, viewport, renderer)
            })
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        defaults: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        if let Some(child) = tree.children.first() {
            self.content
                .as_widget()
                .draw(child, renderer, theme, defaults, layout, cursor, viewport);
        }
        let placed = self.place(layout.bounds(), *viewport);
        let drawn = &tree.state.downcast_ref::<Drawn>().0;
        let Some((part, card, text)) = placed else {
            drawn.replace(None);
            return;
        };
        let pad = self.padding();
        let width = card.width - 2.0 * pad.width;
        let at = Point::new(card.x + pad.width, card.y + pad.height);
        let looks = style::container::tooltip(self.theme, Chrome::Window)(theme);
        let color = looks.text_color.unwrap_or(defaults.text_color);
        // A layer of its own: above the rest of the listing, and below what
        // the window stacks over the listing (menus, dialogs).
        renderer.with_layer(part, |renderer| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds: card,
                    border: looks.border,
                    shadow: looks.shadow,
                    ..renderer::Quad::default()
                },
                looks
                    .background
                    .unwrap_or(iced::Background::Color(iced::Color::TRANSPARENT)),
            );
            // Half a pixel to spare, so that rounding wraps no earlier than
            // it did when measured.
            let words = self.words(&text, width + 0.5);
            renderer.fill_text(
                core_text::Text {
                    content: text.clone(),
                    // A real height: the renderer cannot wrap in an endless one.
                    bounds: Size::new(words.bounds.width, card.height),
                    size: words.size,
                    line_height: words.line_height,
                    font: words.font,
                    align_x: words.align_x,
                    align_y: words.align_y,
                    shaping: words.shaping,
                    wrapping: words.wrapping,
                },
                at,
                color,
                // A little more than the layer on purpose. The software
                // renderer clips words to the layer only when their own
                // bounds reach past it; the other one clips to both.
                part.expand(1.0),
            );
        });
        let words = self.measure(&text, width + 0.5);
        drawn.replace(Some((Rectangle::new(at, words), text)));
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, iced::Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            tree.children.first_mut()?,
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message: 'a> From<NoteBeside<'a, Message>> for Element<'a, Message> {
    fn from(beside: NoteBeside<'a, Message>) -> Self {
        Element::new(beside)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEW: Rectangle = Rectangle {
        x: 0.0,
        y: 100.0,
        width: 200.0,
        height: 200.0,
    };

    fn anchor(y: f32) -> Rectangle {
        Rectangle {
            x: 10.0,
            y,
            width: 80.0,
            height: 20.0,
        }
    }

    #[test]
    fn a_card_goes_below_and_above_only_without_room() {
        let (part, below) = side(anchor(110.0), VIEW, 50.0, 4.0);
        assert!(below);
        assert_eq!((part.y, part.height), (134.0, 166.0));
        let (part, below) = side(anchor(260.0), VIEW, 50.0, 4.0);
        assert!(!below);
        assert_eq!((part.y, part.height), (100.0, 156.0));
        // Room nowhere: the larger side.
        assert!(side(anchor(150.0), VIEW, 500.0, 4.0).1);
        assert!(!side(anchor(230.0), VIEW, 500.0, 4.0).1);
    }

    #[test]
    fn only_a_path_or_a_name_is_shortened() {
        let path = "/home/somebody/a/very/long/way/down/to/the/folder".to_owned();
        let note = Note::new(
            &format!("You don't have permission to open {path}/a.txt"),
            [path.clone(), "a.txt".to_owned()],
        );
        assert_eq!(note.fitted(|_| true), note.text);
        let short = note.fitted(|text| text.chars().count() <= 70);
        assert!(short.starts_with("You don't have permission to open /home/"));
        assert!(short.ends_with("/folder/a.txt"), "{short}");
        assert!(short.contains('…'));
        assert!(short.chars().count() <= 70);
    }
}
