//! What is said about the open name field, such as why its name was refused:
//! a card drawn over the listing, directly below the field, or above it when
//! there is no room below. It may cover other rows and tiles while it shows.
//! In a window so low that neither side of the listing holds it, it may also
//! cover what the host has around the listing.
//!
//! [`NoteBeside`] wraps the thing the card must not cover and works the place
//! out while it is drawn. Only then is it known what of the listing is on
//! screen, so the card follows a scroll by itself and nothing is laid out for
//! it: nothing moves when it comes or goes. It takes no events.

use std::cell::RefCell;

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer::{self, Renderer as _};
use iced::advanced::text::{self as core_text, Paragraph as _, Renderer as _};
use iced::advanced::widget::{self, Tree, Widget};
use iced::advanced::{Clipboard, Shell, overlay};
use iced::widget::text::{LineHeight, Shaping, Wrapping};
use iced::{Element, Event, Font, Length, Padding, Pixels, Point, Rectangle, Size, Vector, mouse};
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
        let readable = display_name::readable_words;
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
    /// What is around the listing that a card may cover when the listing has
    /// no room for it.
    around: Padding,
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
            around: Padding::ZERO,
            inset: None,
        }
    }

    /// A card above may also use this much over the scrolled rows: the
    /// list's column header. A small window has little room without it.
    pub(super) fn headroom(mut self, headroom: f32) -> Self {
        self.headroom = headroom;
        self
    }

    /// A card that no side of the listing holds may go this far past it. A
    /// low window has a few lines of listing, and how many lines a card
    /// takes depends on the fonts.
    pub(super) fn around(mut self, around: Padding) -> Self {
        self.around = around;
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

    fn words<'t>(
        &self,
        content: &'t str,
        width: f32,
        wrapping: Wrapping,
    ) -> core_text::Text<&'t str, Font> {
        core_text::Text {
            content,
            bounds: Size::new(width, f32::INFINITY),
            size: Pixels(self.theme.typography.roles.secondary.size),
            line_height: LineHeight::default(),
            font: convert::ui_font_regular(self.theme),
            align_x: core_text::Alignment::Default,
            align_y: iced::alignment::Vertical::Top,
            shaping: Shaping::Advanced,
            wrapping,
        }
    }

    fn measure(&self, content: &str, width: f32, wrapping: Wrapping) -> Size {
        type Paragraph = <iced::Renderer as core_text::Renderer>::Paragraph;
        Paragraph::with_text(self.words(content, width, wrapping)).min_bounds()
    }

    /// How `content` is wrapped to stay within `width`, the width of the box
    /// that takes, and the room the words then need. Words stay together where they can. A line that holds both
    /// directions of writing can come out too wide that way; it is broken
    /// anywhere instead, and in a narrower box if even that is not enough.
    ///
    /// It has to be drawn in that same box: such a line is not laid out the
    /// same again in a box only as wide as the words came out.
    fn wrapped(&self, content: &str, width: f32) -> (Wrapping, f32, Size) {
        let fits = |size: Size| size.width <= width + 0.5;
        let usual = self.measure(content, width, Wrapping::WordOrGlyph);
        if fits(usual) {
            return (Wrapping::WordOrGlyph, width, usual);
        }
        let step = self.theme.typography.roles.secondary.size / 2.0;
        std::iter::successors(Some(width), |w| Some(w - step).filter(|w| *w > step))
            .map(|w| (w, self.measure(content, w, Wrapping::Glyph)))
            .find(|(_, size)| fits(*size))
            .map_or((Wrapping::WordOrGlyph, width, usual), |(w, size)| {
                (Wrapping::Glyph, w, size)
            })
    }

    /// What the card says if it keeps to `view`: `(view, the text, the width
    /// it is wrapped to, whether a side of `anchor` holds all of it)`.
    fn fit(
        &self,
        note: &Note,
        anchor: Rectangle,
        view: Rectangle,
    ) -> (Rectangle, String, f32, bool) {
        let sizes = &self.theme.sizes;
        let (pad, gap) = (self.padding(), sizes.pill_gap / 4.0);
        // Clear of the scrollbar, which lies over the right of the listing.
        let right = sizes.grid_tile_gap;
        let widest = (view.width - gap - right - 2.0 * pad.width).max(1.0);
        let usual = widest.min(sizes.menu_width);
        // More than any card needs picks the larger side.
        let room = side(anchor, view, f32::INFINITY, gap).0.height;
        // A line that holds both directions of writing can be laid out wider
        // than the width, so the height alone doesn't tell.
        let fits = |text: &str, width: f32| {
            let words = self.measure(text, width, Wrapping::WordOrGlyph);
            words.height + 2.0 * pad.height <= room && words.width <= width + 0.5
        };
        // Wider than usual only if that is what it takes.
        let width = if fits(&note.text, usual) {
            usual
        } else {
            widest
        };
        let text = note.fitted(|text| fits(text, width));
        let fits = fits(&text, width);
        (view, text, width, fits)
    }

    /// Where the card goes and what it says: `(the part of the window it is
    /// drawn in, the card, the text, how it wraps and in what width)`. `None` while `anchor` is out of sight.
    fn place(
        &self,
        anchor: Rectangle,
        view: Rectangle,
    ) -> Option<(Rectangle, Rectangle, String, (Wrapping, f32))> {
        let note = self.note.as_ref()?;
        if anchor.y >= view.y + view.height || anchor.y + anchor.height <= view.y {
            return None;
        }
        let view = Rectangle {
            y: view.y - self.headroom,
            height: view.height + self.headroom,
            ..view
        };
        let (mut view, mut text, mut width, fits) = self.fit(note, anchor, view);
        if !fits {
            let Padding { top, left, .. } = self.around;
            let wider = Rectangle {
                x: view.x - left,
                y: view.y - top,
                width: view.width + left,
                height: view.height + top,
            };
            (view, text, width, _) = self.fit(note, anchor, wider);
        }
        let sizes = &self.theme.sizes;
        let (pad, gap) = (self.padding(), sizes.pill_gap / 4.0);
        // Clear of the scrollbar, which lies over the right of the listing.
        let right = sizes.grid_tile_gap;
        let (wrapping, wrap_width, words) = self.wrapped(&text, width);
        let size = Size::new(
            words.width + 2.0 * pad.width,
            words.height + 2.0 * pad.height,
        );
        let (part, below) = side(anchor, view, size.height, gap);
        // By the field, moved in from the edges of the area.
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
        let card = Rectangle::new(Point::new(x, y), size);
        Some((part, card, text, (wrapping, wrap_width)))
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
        let Some((part, card, text, (wrapping, width))) = placed else {
            drawn.replace(None);
            return;
        };
        let pad = self.padding();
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
            // The box it was measured in, so that it wraps as it did then.
            let words = self.words(&text, width, wrapping);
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
        let words = self.measure(&text, width, wrapping);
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

    /// The path to a temporary folder and a name read right to left, as a
    /// server words them, at every width a small listing leaves the card.
    #[test]
    fn a_reason_read_both_ways_is_never_wrapped_wider_than_the_card() {
        let theme = Theme::classic(midgard::theme::Mode::Light);
        let beside: NoteBeside<'_, ()> = NoteBeside::new(iced::widget::Space::new(), None, &theme);
        let names = [
            "משפחה 2026.docx",
            "משפחה שלום עולם דוח 2026.docx",
            "تقرير المبيعات السنوي 2026.docx",
        ];
        for name in names {
            for folder in ["/tmp/a", "/tmp/reason-3461418-18f55ab642a3e5b5-10"] {
                for text in [
                    format!("{folder}/{name} doesn't exist"),
                    format!("You don't have permission to open {folder}/{name}"),
                    format!("/tmp/skid…e5b5-10/{name} doesn't exist"),
                ] {
                    for width in (100..=320).step_by(3) {
                        let width = width as f32;
                        let (wrapping, wrap, size) = beside.wrapped(&text, width);
                        // As the card draws it.
                        assert_eq!(beside.measure(&text, wrap, wrapping), size);
                        assert!(
                            size.width <= width + 0.5,
                            "{} of {width}: {text:?}",
                            size.width
                        );
                    }
                }
            }
        }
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
