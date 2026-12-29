//! A sentence that names things, wrapped to the width it is given, with the
//! names shortened as far as it takes to keep it to a few lines.
//!
//! The names are shortened before the sentence is built: the caller gives a
//! function that builds it around a name cutter. So nothing searches a
//! finished sentence, and no name can be mistaken for the words around it.
//!
//! The widget measures the shaped text against the real width, which no
//! estimate from the letter count gets right for wide or unknown characters.
//! What is still too long with the names at their shortest is drawn whole,
//! in more lines: the widget is always as tall as what it draws.

use std::ffi::OsStr;

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::text::{self as core_text, Paragraph as _};
use iced::advanced::widget::{self, Tree, Widget};
use iced::widget::text::{LineHeight, Shaping, Wrapping};
use iced::{Color, Element, Font, Length, Pixels, Point, Rectangle, Size, mouse};

use crate::core::failure;
use crate::ui::display_name;

/// Lines the names are shortened to keep to, unless the caller says.
const LINES: f32 = 3.0;

/// The fewest graphemes a shortened name keeps.
const LEAST_NAME: usize = 10;

/// More of a name than any sentence shows.
const MOST_NAME: usize = 1024;

/// Makes a name fit to show, at the length now being tried.
pub type Cut<'c> = dyn Fn(&str) -> String + 'c;

pub struct FittedSentence<'a> {
    sentence: Box<dyn Fn(&Cut<'_>) -> String + 'a>,
    size: f32,
    font: Font,
    lines: f32,
    color: Option<Color>,
    /// What the last layout chose to show.
    shown: String,
}

impl<'a> FittedSentence<'a> {
    pub fn new(sentence: impl Fn(&Cut<'_>) -> String + 'a, size: f32, font: Font) -> Self {
        FittedSentence {
            sentence: Box::new(sentence),
            size,
            font,
            lines: LINES,
            color: None,
            shown: String::new(),
        }
    }

    /// Keeps to `lines` instead, for a place with less room.
    pub fn lines(mut self, lines: u8) -> Self {
        self.lines = f32::from(lines);
        self
    }

    /// Without one it takes the color of the text around it.
    pub fn color(mut self, color: Color) -> Self {
        self.color = Some(color);
        self
    }

    /// The sentence with every name cut to `keep` graphemes.
    fn with_names_of(&self, keep: usize) -> String {
        let cut =
            |name: &str| failure::shorten_name(&display_name::readable(OsStr::new(name)), keep);
        // The words around the names come from backends too.
        display_name::readable_words(&(self.sentence)(&cut))
    }
}

impl FittedSentence<'_> {
    /// `whole`, or the sentence with the longest names that keep it to
    /// its lines in `width`, or with the shortest names if none do.
    fn fit(&self, whole: &str, width: f32) -> String {
        let (size, font) = (self.size, self.font);
        // Half a line over, for rounding.
        let most = LineHeight::default().to_absolute(Pixels(size)).0 * (self.lines + 0.5);
        // A line that holds both directions of writing can be laid out wider
        // than the width, so the height alone doesn't tell.
        let fits = |text: &str| {
            let taken = Paragraph::with_text(wrapped(text, size, font, width)).min_bounds();
            taken.height <= most && taken.width <= width + 0.5
        };
        if fits(whole) {
            return whole.to_owned();
        }
        // Found by halving.
        // No name in the sentence is longer than the sentence.
        let longest = whole.chars().count().clamp(LEAST_NAME, MOST_NAME);
        let (mut low, mut high) = (LEAST_NAME, longest);
        let mut best = self.with_names_of(LEAST_NAME);
        while low < high {
            let keep = low + (high - low).div_ceil(2);
            let candidate = self.with_names_of(keep);
            if fits(&candidate) {
                low = keep;
                best = candidate;
            } else {
                high = keep - 1;
            }
        }
        best
    }
}

type Paragraph = <iced::Renderer as core_text::Renderer>::Paragraph;

fn wrapped(content: &str, size: f32, font: Font, width: f32) -> core_text::Text<&str> {
    core_text::Text {
        content,
        bounds: Size::new(width, f32::INFINITY),
        size: Pixels(size),
        line_height: LineHeight::default(),
        font,
        align_x: core_text::Alignment::Default,
        align_y: iced::alignment::Vertical::Top,
        shaping: Shaping::Advanced,
        wrapping: Wrapping::WordOrGlyph,
    }
}

/// How `content` is drawn so that none of it is wider than `width`. A line
/// that holds both directions of writing can come out too wide when words are
/// kept together, also with its names at their shortest. It is then broken
/// anywhere, and in a narrower box if even that is not enough.
fn held(content: &str, size: f32, font: Font, width: f32) -> core_text::Text<&str> {
    let fits = |text| Paragraph::with_text(text).min_bounds().width <= width + 0.5;
    let usual = wrapped(content, size, font, width);
    if fits(usual) {
        return usual;
    }
    let step = size / 2.0;
    std::iter::successors(Some(width), |w| Some(w - step).filter(|w| *w > step))
        .map(|w| core_text::Text {
            wrapping: Wrapping::Glyph,
            ..wrapped(content, size, font, w)
        })
        .find(|text| fits(*text))
        .unwrap_or(usual)
}

/// The paragraph the sentence was last drawn from, and what it was fitted
/// from: a view is laid out again on every event, and the search for a length
/// that fits need not be.
#[derive(Default)]
struct Drawn {
    paragraph: core_text::paragraph::Plain<Paragraph>,
    whole: String,
    width: f32,
    size: f32,
    font: Font,
    shown: String,
    /// How often the words were measured for drawing.
    #[cfg(test)]
    measured: usize,
}

impl<Message> Widget<Message, iced::Theme, iced::Renderer> for FittedSentence<'_> {
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<Drawn>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(Drawn::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let width = limits.max().width;
        let (size, font) = (self.size, self.font);
        let whole = self.with_names_of(MOST_NAME);
        let drawn = tree.state.downcast_mut::<Drawn>();
        if drawn.shown.is_empty()
            || drawn.whole != whole
            || drawn.width != width
            || drawn.size != size
            || drawn.font != font
        {
            drawn.shown = self.fit(&whole, width);
            drawn.whole = whole;
            (drawn.width, drawn.size, drawn.font) = (width, size, font);
            // `held` shapes the text to measure it, so only here.
            let _ = drawn
                .paragraph
                .update(held(&drawn.shown, size, font, width));
            #[cfg(test)]
            {
                drawn.measured += 1;
            }
        }
        self.shown.clone_from(&drawn.shown);
        let height = drawn.paragraph.min_bounds().height;
        layout::Node::new(limits.resolve(Length::Fill, Length::Shrink, Size::new(width, height)))
    }

    fn operate(
        &mut self,
        _tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &iced::Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        operation.text(None, layout.bounds(), &self.shown);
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

impl<'a, Message: 'a> From<FittedSentence<'a>> for Element<'a, Message> {
    fn from(sentence: FittedSentence<'a>) -> Self {
        Element::new(sentence)
    }
}

#[cfg(test)]
mod tests {
    use iced::futures::FutureExt;

    use super::*;

    /// A line that holds both directions of writing can be laid out wider
    /// than its box while it is no taller than it may be.
    #[test]
    fn a_name_read_the_other_way_is_shortened_until_it_fits_the_width() {
        let (size, font) = (13.0, Font::DEFAULT);
        let names = [
            "משפחה שלום עולם דוח שנתי סיכום הנהלה",
            "تقرير المبيعات السنوي فاتورة العملاء الشهرية",
            "گزارش فروش سالانه شرکت خانواده پرونده",
        ];
        for words in names {
            let words: Vec<&str> = words.split(' ').collect();
            for count in 1..=words.len() {
                let name = format!("{} 2026.docx", words[..count].join(" "));
                let sentence =
                    FittedSentence::new(|cut| format!("Renamed \"{}\"", cut(&name)), size, font)
                        .lines(2);
                for width in (150..=450).step_by(4) {
                    let width = width as f32;
                    let shown = sentence.fit(&sentence.with_names_of(MOST_NAME), width);
                    let taken = Paragraph::with_text(wrapped(&shown, size, font, width))
                        .min_bounds()
                        .width;
                    assert!(taken <= width + 0.5, "{taken} of {width}: {shown:?}");
                }
            }
        }
    }

    /// Two names read the other way, too wide even at their shortest.
    /// A view is laid out again on every event: nothing is measured again
    /// unless the words or the room changed.
    #[test]
    fn the_same_sentence_in_the_same_room_is_measured_once() {
        type Words<'a> = dyn Widget<(), iced::Theme, iced::Renderer> + 'a;
        let renderer = <iced::Renderer as iced::advanced::renderer::Headless>::new(
            Font::DEFAULT,
            Pixels(16.0),
            Some("tiny-skia"),
        )
        .now_or_never()
        .flatten()
        .expect("the software renderer needs no device");
        let mut words = FittedSentence::new(|_| "Renamed it".to_owned(), 13.0, Font::DEFAULT);
        let mut tree = Tree::new(&words as &Words<'_>);
        let mut lay_out = |width: f32| {
            let limits = layout::Limits::new(Size::ZERO, Size::new(width, 600.0));
            let _ = (&mut words as &mut Words<'_>).layout(&mut tree, &renderer, &limits);
            tree.state.downcast_ref::<Drawn>().measured
        };
        assert_eq!(lay_out(200.0), 1);
        assert_eq!(lay_out(200.0), 1);
        assert_eq!(lay_out(150.0), 2);
    }

    #[test]
    fn a_sentence_no_shortening_brings_inside_is_broken_until_it_is() {
        let (size, font) = (13.0, Font::DEFAULT);
        let question = "Permanently delete 12 items in the trash? This includes the disks \
                        “مرحبا بكم في القرص الكبير” and “אבגאבגאבגאבגאבגאבגאבגאבג”.";
        for width in (150..=900).step_by(3) {
            let width = width as f32;
            let taken = Paragraph::with_text(held(question, size, font, width))
                .min_bounds()
                .width;
            assert!(taken <= width + 0.5, "{taken} of {width}");
        }
    }
}
