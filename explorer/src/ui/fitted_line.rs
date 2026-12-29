//! One line of text that ends in `…` where its room ends.
//!
//! `midgard::overflow::truncate` cuts by a count of letters, which is only
//! an estimate: a name of wide letters, or a line in the monospace face,
//! still runs past its column. This widget measures the shaped line with the
//! font that draws it and cuts again only if it does not fit, so what fits
//! looks as a plain `text` does.
//!
//! It starts at the left of its room, or stands [`FittedLine::centred`] in
//! it. A `text` can't do the second: with an alignment set, iced 0.14 draws
//! right-to-left words at the edge of the room it was offered, and without
//! one, words wider than the room run out to one side.
//!
//! It takes the width it is given and is as high as its line, so laying it out
//! measures nothing. The measuring waits until the line is drawn: a list of
//! thousands of items pays for the ones on screen only, also while the window
//! is resized.

use std::cell::{RefCell, RefMut};

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::text::{self as core_text, Paragraph as _};
use iced::advanced::widget::{self, Tree, Widget};
use iced::widget::text::{LineHeight, Shaping, Wrapping};
use iced::{Color, Element, Font, Length, Pixels, Rectangle, Size, mouse};
use midgard::overflow;

type Paragraph = <iced::Renderer as core_text::Renderer>::Paragraph;

fn line(content: &str, size: f32, font: Font) -> core_text::Text<&str> {
    core_text::Text {
        content,
        bounds: Size::INFINITE,
        size: Pixels(size),
        line_height: LineHeight::default(),
        font,
        align_x: core_text::Alignment::Default,
        align_y: iced::alignment::Vertical::Top,
        shaping: Shaping::default(),
        wrapping: Wrapping::None,
    }
}

/// How wide `content` is drawn on one line.
pub fn natural_width(content: &str, size: f32, font: Font) -> f32 {
    Paragraph::with_text(line(content, size, font))
        .min_bounds()
        .width
}

/// `content`, or as much of it as fits in `room` with a `…` after it.
fn cut_to(content: &str, size: f32, font: Font, room: f32) -> String {
    let fits = |text: &str| natural_width(text, size, font) <= room;
    if fits(content) {
        return content.to_owned();
    }
    // Found by halving, in the width units `truncate` counts: two for a
    // wide letter, so twice the number of letters covers every name.
    let (mut low, mut high) = (1, content.chars().count().saturating_mul(2));
    while low < high {
        let units = low + (high - low).div_ceil(2);
        if fits(&overflow::truncate(content, units)) {
            low = units;
        } else {
            high = units - 1;
        }
    }
    overflow::truncate(content, low)
}

pub struct FittedLine {
    content: String,
    size: f32,
    font: Font,
    color: Option<Color>,
    centred: bool,
}

impl FittedLine {
    pub fn new(content: String, size: f32, font: Font) -> Self {
        FittedLine {
            content,
            size,
            font,
            color: None,
            centred: false,
        }
    }

    /// The words in the middle of the room.
    pub fn centred(mut self) -> Self {
        self.centred = true;
        self
    }

    /// Where words `width` wide go in `bounds`.
    fn placed(&self, bounds: Rectangle, width: f32) -> Rectangle {
        let width = width.min(bounds.width);
        let spare = if self.centred {
            (bounds.width - width) / 2.0
        } else {
            0.0
        };
        Rectangle {
            x: bounds.x + spare,
            width,
            ..bounds
        }
    }

    /// Without one it takes the color of the text around it.
    pub fn color(mut self, color: Color) -> Self {
        self.color = Some(color);
        self
    }
}

/// The line as last cut, and what it was cut from: a view is drawn again and
/// again, and the measuring need not be done again.
#[derive(Default)]
struct Drawn {
    paragraph: core_text::paragraph::Plain<Paragraph>,
    content: String,
    shown: String,
    room: f32,
    size: f32,
    font: Font,
}

impl FittedLine {
    /// The line cut to `room`, measured anew only if something changed.
    fn fitted<'t>(&self, tree: &'t Tree, room: f32) -> RefMut<'t, Drawn> {
        // `draw` and `operate` only get to read the tree, hence the cell.
        let mut drawn = tree.state.downcast_ref::<RefCell<Drawn>>().borrow_mut();
        if drawn.content != self.content
            || drawn.room != room
            || drawn.size != self.size
            || drawn.font != self.font
        {
            drawn.shown = cut_to(&self.content, self.size, self.font, room);
            drawn.content.clone_from(&self.content);
            (drawn.room, drawn.size, drawn.font) = (room, self.size, self.font);
        }
        let Drawn {
            paragraph, shown, ..
        } = &mut *drawn;
        let _ = paragraph.update(line(shown, self.size, self.font));
        drawn
    }
}

impl<Message> Widget<Message, iced::Theme, iced::Renderer> for FittedLine {
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<RefCell<Drawn>>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(RefCell::new(Drawn::default()))
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let lines = self.content.lines().count().max(1) as f32;
        let height = lines * f32::from(LineHeight::default().to_absolute(Pixels(self.size)));
        let room = limits.max().width;
        layout::Node::new(limits.resolve(Length::Fill, Length::Shrink, Size::new(room, height)))
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &iced::Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        let bounds = layout.bounds();
        let drawn = self.fitted(tree, bounds.width);
        // Where the words are, as a `text` reports it, not the whole room.
        let words = self.placed(bounds, drawn.paragraph.min_bounds().width);
        operation.text(None, words, &drawn.shown);
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        _theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        // Rows out of sight are not measured.
        if !bounds.intersects(viewport) {
            return;
        }
        let drawn = self.fitted(tree, bounds.width);
        let words = self.placed(bounds, drawn.paragraph.min_bounds().width);
        core_text::Renderer::fill_paragraph(
            renderer,
            drawn.paragraph.raw(),
            words.position(),
            self.color.unwrap_or(style.text_color),
            *viewport,
        );
    }
}

impl<'a, Message: 'a> From<FittedLine> for Element<'a, Message> {
    fn from(line: FittedLine) -> Self {
        Element::new(line)
    }
}

#[cfg(test)]
mod tests {
    use iced::advanced::renderer::Headless;
    use iced::futures::FutureExt;

    use super::*;

    /// A list of thousands of lines stays quick: laying a line out measures
    /// nothing, and neither does drawing one that is out of sight.
    #[test]
    fn only_a_line_in_sight_is_measured() {
        let mut renderer =
            <iced::Renderer as Headless>::new(Font::DEFAULT, Pixels(16.0), Some("tiny-skia"))
                .now_or_never()
                .flatten()
                .expect("the software renderer needs no device");
        let mut line = FittedLine::new("a line".repeat(20), 13.0, Font::DEFAULT);
        let mut tree = Tree::new(&line as &dyn Widget<(), iced::Theme, iced::Renderer>);
        let limits = layout::Limits::new(Size::ZERO, Size::new(80.0, 600.0));
        let node = <FittedLine as Widget<(), iced::Theme, iced::Renderer>>::layout(
            &mut line, &mut tree, &renderer, &limits,
        );
        let shown = |tree: &Tree| {
            let drawn = tree.state.downcast_ref::<RefCell<Drawn>>();
            drawn.borrow().shown.clone()
        };
        assert_eq!(shown(&tree), "", "measured by the layout");
        let style = renderer::Style {
            text_color: Color::BLACK,
        };
        let mut draw = |tree: &Tree, seen: Rectangle| {
            <FittedLine as Widget<(), iced::Theme, iced::Renderer>>::draw(
                &line,
                tree,
                &mut renderer,
                &iced::Theme::Light,
                &style,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &seen,
            );
        };
        let below = Rectangle {
            x: 0.0,
            y: 500.0,
            width: 80.0,
            height: 100.0,
        };
        draw(&tree, below);
        assert_eq!(shown(&tree), "", "measured out of sight");
        draw(&tree, Rectangle::with_size(Size::new(80.0, 100.0)));
        assert!(shown(&tree).ends_with('…'), "{:?}", shown(&tree));
    }
}
