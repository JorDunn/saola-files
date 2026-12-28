//! One line of text that ends in `…` where its room ends.
//!
//! `midgard::overflow::truncate` cuts by a count of letters, which is only
//! an estimate: a name of wide letters, or a line in the monospace face,
//! still runs past its column. This widget measures the shaped line with the
//! font that draws it and cuts again only if it does not fit, so what fits
//! looks as a plain `text` does.

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::text::{self as core_text, Paragraph as _};
use iced::advanced::widget::{self, Tree, Widget};
use iced::widget::text::{LineHeight, Shaping, Wrapping};
use iced::{Color, Element, Font, Length, Pixels, Point, Rectangle, Size, mouse};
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
}

impl FittedLine {
    pub fn new(content: String, size: f32, font: Font) -> Self {
        FittedLine {
            content,
            size,
            font,
            color: None,
        }
    }

    /// Without one it takes the color of the text around it.
    pub fn color(mut self, color: Color) -> Self {
        self.color = Some(color);
        self
    }
}

/// The line as last cut, and what it was cut from: a view is laid out again
/// on every event, and the measuring need not be done again.
#[derive(Default)]
struct Drawn {
    paragraph: core_text::paragraph::Plain<Paragraph>,
    content: String,
    shown: String,
    room: f32,
    size: f32,
    font: Font,
}

impl<Message> Widget<Message, iced::Theme, iced::Renderer> for FittedLine {
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<Drawn>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(Drawn::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Shrink, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let room = limits.max().width;
        let drawn = tree.state.downcast_mut::<Drawn>();
        if drawn.content != self.content
            || drawn.room != room
            || drawn.size != self.size
            || drawn.font != self.font
        {
            drawn.shown = cut_to(&self.content, self.size, self.font, room);
            drawn.content.clone_from(&self.content);
            (drawn.room, drawn.size, drawn.font) = (room, self.size, self.font);
        }
        let _ = drawn
            .paragraph
            .update(line(&drawn.shown, self.size, self.font));
        let bounds = drawn.paragraph.min_bounds();
        layout::Node::new(limits.resolve(Length::Shrink, Length::Shrink, bounds))
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &iced::Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        let drawn = tree.state.downcast_ref::<Drawn>();
        operation.text(None, layout.bounds(), &drawn.shown);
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
        core_text::Renderer::fill_paragraph(
            renderer,
            tree.state.downcast_ref::<Drawn>().paragraph.raw(),
            Point::new(bounds.x, bounds.y),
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
