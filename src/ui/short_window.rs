//! Widgets for a question in a window that may be too small for it:
//! [`ShortWindow`] takes the first version of it that can be drawn whole,
//! [`Ends`], [`WrappedName`] and [`FittedLine`] tell it when their part can't
//! be, and [`WholeLines`] cuts between lines, never through one.

use std::cell::Cell;
use std::rc::Rc;

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::text::{self as core_text, Paragraph as _};
use iced::advanced::widget::{self, Tree, Widget};
use iced::advanced::{Clipboard, Shell};
use iced::widget::text::{LineHeight, Shaping, Wrapping};
use iced::{Color, Element, Event, Font, Length, Pixels, Point, Rectangle, Size, Vector, mouse};

use crate::ui::display_name;

/// Set during layout by a part of one version of a question when it can't be
/// drawn whole at the width there is, so that [`ShortWindow`] passes over that
/// version.
#[derive(Debug, Clone, Default)]
pub struct Fit(Rc<Cell<bool>>);

impl Fit {
    fn miss(&self) {
        self.0.set(true);
    }

    fn take_miss(&self) -> bool {
        self.0.replace(false)
    }
}

/// Clips its content to a whole number of lines of the height it is given.
///
/// It reports itself to widget operations as a [`Clip`], which is how a test
/// can tell that a text on screen is clipped.
pub struct WholeLines<'a, Message, Theme, Renderer> {
    content: Element<'a, Message, Theme, Renderer>,
    line: f32,
}

/// See [`WholeLines`].
pub struct Clip;

/// Less than a pixel, below the reach of any descender; see the drawing.
const CLIP_HAIR: f32 = 0.5;

impl<'a, Message, Theme, Renderer> WholeLines<'a, Message, Theme, Renderer> {
    pub fn new(content: impl Into<Element<'a, Message, Theme, Renderer>>, line: f32) -> Self {
        Self {
            content: content.into(),
            line,
        }
    }
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for WholeLines<'_, Message, Theme, Renderer>
where
    Renderer: iced::advanced::Renderer,
{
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
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let Some(child) = tree.children.first_mut() else {
            return layout::Node::new(Size::ZERO);
        };
        let max = limits.max();
        let whole = if self.line > 0.0 && max.height.is_finite() {
            (max.height / self.line).floor() * self.line
        } else {
            max.height
        };
        let min = limits.min();
        let limits = layout::Limits::new(
            Size::new(min.width, min.height.min(whole)),
            Size::new(max.width, whole),
        );
        self.content
            .as_widget_mut()
            .layout(child, renderer, &limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        operation.custom(None, layout.bounds(), &mut Clip);
        if let Some(child) = tree.children.first_mut() {
            self.content
                .as_widget_mut()
                .operate(child, layout, renderer, operation);
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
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

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        // The viewport is what text is clipped to when it is drawn. The
        // software renderer only applies it to text whose own box sticks out
        // of it, and marks piled on a letter reach past that box; so the
        // viewport is a hair shorter than the content.
        if let Some(child) = tree.children.first()
            && let Some(mut visible) = layout.bounds().intersection(viewport)
        {
            visible.height = (visible.height - CLIP_HAIR).max(0.0);
            self.content
                .as_widget()
                .draw(child, renderer, theme, style, layout, cursor, &visible);
        }
    }
}

impl<'a, Message, Theme, Renderer> From<WholeLines<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    fn from(lines: WholeLines<'a, Message, Theme, Renderer>) -> Self {
        Element::new(lines)
    }
}

/// Shows the first of several versions of some content that can be drawn
/// whole in the room there is, and the last when none can. It measures rather
/// than going by the window's size, so it holds with any font.
pub struct ShortWindow<'a, Message, Theme, Renderer> {
    /// From the fullest to the shortest, each with what its parts report to.
    versions: Vec<(Element<'a, Message, Theme, Renderer>, Fit)>,
    /// See [`Self::on_chosen`].
    on_chosen: Option<Box<dyn Fn(usize) -> Option<Message> + 'a>>,
}

/// Which version the last layout chose.
#[derive(Default)]
struct Chosen(usize);

impl<'a, Message, Theme, Renderer> ShortWindow<'a, Message, Theme, Renderer> {
    pub fn new(versions: Vec<(Element<'a, Message, Theme, Renderer>, Fit)>) -> Self {
        Self {
            versions,
            on_chosen: None,
        }
    }

    /// Asked with the index of the version that is showing, at every event.
    /// A message is for when the owner doesn't know that yet.
    pub fn on_chosen(mut self, on_chosen: impl Fn(usize) -> Option<Message> + 'a) -> Self {
        self.on_chosen = Some(Box::new(on_chosen));
        self
    }
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for ShortWindow<'_, Message, Theme, Renderer>
where
    Renderer: iced::advanced::Renderer,
{
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<Chosen>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(Chosen::default())
    }

    fn children(&self) -> Vec<Tree> {
        self.versions
            .iter()
            .map(|(version, _)| Tree::new(version))
            .collect()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children_custom(
            &self.versions,
            |tree, (version, _)| tree.diff(version),
            |(version, _)| Tree::new(version),
        );
    }

    fn size(&self) -> Size<Length> {
        // As wide as the chosen version, so that it can be centred.
        Size::new(Length::Shrink, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let unbounded =
            layout::Limits::new(limits.min(), Size::new(limits.max().width, f32::INFINITY));
        let last = self.versions.len().saturating_sub(1);
        let mut found = None;
        for (index, ((version, fit), tree)) in
            self.versions.iter_mut().zip(&mut tree.children).enumerate()
        {
            // The last one has to make do with the height there is.
            let offered = if index == last { limits } else { &unbounded };
            fit.take_miss();
            let node = version.as_widget_mut().layout(tree, renderer, offered);
            let whole = !fit.take_miss() && node.size().height <= limits.max().height;
            if index == last || whole {
                found = Some((index, node));
                break;
            }
        }
        let Some((chosen, node)) = found else {
            return layout::Node::new(Size::ZERO);
        };
        tree.state.downcast_mut::<Chosen>().0 = chosen;
        layout::Node::with_children(node.size(), vec![node])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        let chosen = tree.state.downcast_ref::<Chosen>().0;
        if let Some((version, _)) = self.versions.get_mut(chosen)
            && let Some(tree) = tree.children.get_mut(chosen)
            && let Some(layout) = layout.children().next()
        {
            version
                .as_widget_mut()
                .operate(tree, layout, renderer, operation);
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let chosen = tree.state.downcast_ref::<Chosen>().0;
        if let Some(message) = self.on_chosen.as_ref().and_then(|on| on(chosen)) {
            shell.publish(message);
        }
        if let Some((version, _)) = self.versions.get_mut(chosen)
            && let Some(tree) = tree.children.get_mut(chosen)
            && let Some(layout) = layout.children().next()
        {
            version.as_widget_mut().update(
                tree, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let chosen = tree.state.downcast_ref::<Chosen>().0;
        if let Some((version, _)) = self.versions.get(chosen)
            && let Some(tree) = tree.children.get(chosen)
            && let Some(layout) = layout.children().next()
        {
            version
                .as_widget()
                .draw(tree, renderer, theme, style, layout, cursor, viewport);
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let chosen = tree.state.downcast_ref::<Chosen>().0;
        match (
            self.versions.get(chosen),
            tree.children.get(chosen),
            layout.children().next(),
        ) {
            (Some((version, _)), Some(tree), Some(layout)) => version
                .as_widget()
                .mouse_interaction(tree, layout, cursor, viewport, renderer),
            _ => mouse::Interaction::None,
        }
    }
}

impl<'a, Message, Theme, Renderer> From<ShortWindow<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    fn from(short: ShortWindow<'a, Message, Theme, Renderer>) -> Self {
        Element::new(short)
    }
}

/// One thing at the left end and one at the right, `gap` or more apart,
/// each at its natural width, centred on one line. Reports to `fit` when there isn't room for
/// that, and squeezes the right one. With [`Self::or_stacked`] the right one
/// goes under the left one instead, and only one too wide by itself is
/// reported.
pub struct Ends<'a, Message, Theme, Renderer> {
    parts: [Element<'a, Message, Theme, Renderer>; 2],
    gap: f32,
    fit: Fit,
    may_stack: bool,
}

impl<'a, Message, Theme, Renderer> Ends<'a, Message, Theme, Renderer> {
    pub fn new(
        left: impl Into<Element<'a, Message, Theme, Renderer>>,
        right: impl Into<Element<'a, Message, Theme, Renderer>>,
        gap: f32,
        fit: Fit,
    ) -> Self {
        Self {
            parts: [left.into(), right.into()],
            gap,
            fit,
            may_stack: false,
        }
    }

    pub fn or_stacked(mut self) -> Self {
        self.may_stack = true;
        self
    }
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for Ends<'_, Message, Theme, Renderer>
where
    Renderer: iced::advanced::Renderer,
{
    fn children(&self) -> Vec<Tree> {
        self.parts.iter().map(Tree::new).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&self.parts);
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let max = limits.max();
        let free = layout::Limits::new(Size::ZERO, Size::new(f32::INFINITY, max.height));
        let mut natural = [0.0_f32; 2];
        for ((part, tree), width) in self
            .parts
            .iter_mut()
            .zip(&mut tree.children)
            .zip(&mut natural)
        {
            *width = part
                .as_widget_mut()
                .layout(tree, renderer, &free)
                .size()
                .width;
        }
        // Half a pixel of rounding is not a squeeze.
        let [first, second] = natural;
        let too_wide = |width: f32| width > max.width + 0.5;
        let stacked = self.may_stack && too_wide(first + self.gap + second);
        let missed = if stacked {
            too_wide(first.max(second))
        } else {
            too_wide(first + self.gap + second)
        };
        if missed {
            self.fit.miss();
        }
        let within = layout::Limits::new(Size::ZERO, max);
        let [left, right] = &mut self.parts;
        let [left_tree, right_tree] = tree.children.as_mut_slice() else {
            return layout::Node::new(Size::ZERO);
        };
        let left = left.as_widget_mut().layout(left_tree, renderer, &within);
        let right = right.as_widget_mut().layout(right_tree, renderer, &within);
        let (left_height, right_height) = (left.size().height, right.size().height);
        // Beside each other, both are centred on one line.
        let (left_y, y, height) = if stacked {
            let y = left_height + self.gap;
            (0.0, y, y + right_height)
        } else {
            let height = left_height.max(right_height);
            let middle = |part: f32| (height - part) / 2.0;
            (middle(left_height), middle(right_height), height)
        };
        let x = max.width - right.size().width;
        let left = left.translate(Vector::new(0.0, left_y));
        let right = right.translate(Vector::new(x, y));
        layout::Node::with_children(Size::new(max.width, height), vec![left, right])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        for ((part, tree), layout) in self
            .parts
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
        {
            part.as_widget_mut()
                .operate(tree, layout, renderer, operation);
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        for ((part, tree), layout) in self
            .parts
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
        {
            part.as_widget_mut().update(
                tree, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.parts
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .map(|((part, tree), layout)| {
                part.as_widget()
                    .mouse_interaction(tree, layout, cursor, viewport, renderer)
            })
            .max()
            .unwrap_or_default()
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        for ((part, tree), layout) in self.parts.iter().zip(&tree.children).zip(layout.children()) {
            part.as_widget()
                .draw(tree, renderer, theme, style, layout, cursor, viewport);
        }
    }
}

impl<'a, Message, Theme, Renderer> From<Ends<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    fn from(ends: Ends<'a, Message, Theme, Renderer>) -> Self {
        Element::new(ends)
    }
}

/// Text that names something, wrapped to the width there is. Reports to `fit`
/// when it is drawn wider than that all the same: a letter wider than the box,
/// or a line that holds both directions of writing.
pub struct WrappedName {
    content: String,
    size: f32,
    font: Font,
    color: Color,
    fit: Fit,
}

impl WrappedName {
    pub fn new(content: String, size: f32, font: Font, color: Color, fit: Fit) -> Self {
        Self {
            content,
            size,
            font,
            color,
            fit,
        }
    }
}

/// The paragraph [`WrappedName`] was last drawn from.
#[derive(Default)]
struct Wrapped(core_text::paragraph::Plain<Paragraph>);

impl<Message> Widget<Message, iced::Theme, iced::Renderer> for WrappedName {
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<Wrapped>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(Wrapped::default())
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
        let paragraph = &mut tree.state.downcast_mut::<Wrapped>().0;
        let _ = paragraph.update(core_text::Text {
            content: &self.content,
            bounds: Size::new(width, limits.max().height),
            size: Pixels(self.size),
            line_height: LineHeight::default(),
            font: self.font,
            align_x: core_text::Alignment::Default,
            align_y: iced::alignment::Vertical::Top,
            shaping: Shaping::default(),
            wrapping: Wrapping::WordOrGlyph,
        });
        let taken = paragraph.min_bounds();
        // Half a pixel of rounding is not a cut.
        if taken.width > width + 0.5 {
            self.fit.miss();
        }
        layout::Node::new(limits.resolve(
            Length::Fill,
            Length::Shrink,
            Size::new(width, taken.height),
        ))
    }

    fn operate(
        &mut self,
        _tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &iced::Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        operation.text(None, layout.bounds(), &self.content);
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        _theme: &iced::Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        core_text::Renderer::fill_paragraph(
            renderer,
            tree.state.downcast_ref::<Wrapped>().0.raw(),
            Point::new(bounds.x, bounds.y),
            self.color,
            *viewport,
        );
    }
}

impl<'a, Message: 'a> From<WrappedName> for Element<'a, Message> {
    fn from(name: WrappedName) -> Self {
        Element::new(name)
    }
}

/// One line naming something, with the name cut in the middle just as far as
/// the measured width asks (see [`display_name::shorten_until`]). Reports to
/// `fit` when no cut is short enough.
pub struct FittedLine<'a> {
    name: String,
    /// The line, around a name.
    sentence: Box<dyn Fn(&str) -> String + 'a>,
    size: f32,
    font: Font,
    color: Color,
    fit: Fit,
    /// What the last layout chose to show.
    shown: String,
}

impl<'a> FittedLine<'a> {
    pub fn new(
        name: String,
        sentence: impl Fn(&str) -> String + 'a,
        size: f32,
        font: Font,
        color: Color,
        fit: Fit,
    ) -> Self {
        Self {
            name,
            sentence: Box::new(sentence),
            size,
            font,
            color,
            fit,
            shown: String::new(),
        }
    }
}

type Paragraph = <iced::Renderer as core_text::Renderer>::Paragraph;

/// The line `sentence` makes around `name`, with the name cut as far as `fits`
/// asks, and whether that was far enough. It is not for a sentence too wide
/// without any of the name, such as one that only counts items.
fn cut_line(
    name: &str,
    sentence: impl Fn(&str) -> String,
    fits: impl Fn(&str) -> bool,
) -> (String, bool) {
    match display_name::shorten_until(name, |name| fits(&sentence(name))) {
        Some(name) => (sentence(&name), true),
        None => (sentence("…"), false),
    }
}

/// `content` as text that stays on one line, however long.
fn one_line(content: &str, size: f32, font: Font) -> core_text::Text<&str> {
    core_text::Text {
        content,
        bounds: Size::new(f32::INFINITY, f32::INFINITY),
        size: Pixels(size),
        line_height: LineHeight::default(),
        font,
        align_x: core_text::Alignment::Default,
        align_y: iced::alignment::Vertical::Top,
        shaping: Shaping::Advanced,
        wrapping: Wrapping::None,
    }
}

/// The paragraph the line was last drawn from.
#[derive(Default)]
struct Line(core_text::paragraph::Plain<Paragraph>);

impl<Message> Widget<Message, iced::Theme, iced::Renderer> for FittedLine<'_> {
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<Line>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(Line::default())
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
        let height = LineHeight::default().to_absolute(Pixels(size)).0;
        let fits =
            |line: &str| Paragraph::with_text(one_line(line, size, font)).min_width() <= width;
        let (shown, whole) = cut_line(&self.name, &self.sentence, fits);
        self.shown = shown;
        if !whole {
            self.fit.miss();
        }
        let _ = tree
            .state
            .downcast_mut::<Line>()
            .0
            .update(one_line(&self.shown, size, font));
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
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        core_text::Renderer::fill_paragraph(
            renderer,
            tree.state.downcast_ref::<Line>().0.raw(),
            Point::new(bounds.x, bounds.y),
            self.color,
            *viewport,
        );
    }
}

impl<'a, Message: 'a> From<FittedLine<'a>> for Element<'a, Message> {
    fn from(line: FittedLine<'a>) -> Self {
        Element::new(line)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use iced::advanced::layout::Limits;
    use iced::widget::Space;
    use iced::{Point, Theme};

    use super::*;

    /// 100 tall, or as much of that as there is; keeps the viewport it was
    /// drawn with.
    struct Tall(Rc<Cell<Option<Rectangle>>>);

    impl Widget<(), Theme, ()> for Tall {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Fill, Length::Shrink)
        }

        fn layout(&mut self, _: &mut Tree, _: &(), limits: &Limits) -> layout::Node {
            layout::Node::new(limits.resolve(Length::Fill, Length::Shrink, Size::new(100.0, 100.0)))
        }

        fn draw(
            &self,
            _: &Tree,
            _: &mut (),
            _: &Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            viewport: &Rectangle,
        ) {
            self.0.set(Some(*viewport));
        }
    }

    #[test]
    fn content_is_cut_between_lines_and_drawn_only_inside_them() {
        let seen = Rc::new(Cell::new(None));
        let mut lines = WholeLines::new(Element::new(Tall(seen.clone())), 30.0);
        let mut tree = Tree::empty();
        tree.children = lines.children();
        let limits = Limits::new(Size::ZERO, Size::new(100.0, 80.0));
        let node = lines.layout(&mut tree, &(), &limits);
        assert_eq!(node.size().height, 60.0, "two whole lines of three");

        let window = Rectangle::new(Point::ORIGIN, Size::new(500.0, 500.0));
        lines.draw(
            &tree,
            &mut (),
            &Theme::Light,
            &renderer::Style {
                text_color: iced::Color::BLACK,
            },
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &window,
        );
        let mut inside = node.bounds();
        inside.height -= CLIP_HAIR;
        assert_eq!(seen.get(), Some(inside));
    }

    fn chosen_height(room: f32) -> f32 {
        let mut short: ShortWindow<'_, (), Theme, ()> = ShortWindow::new(
            [100.0, 60.0, 20.0]
                .map(|height| (Space::new().height(height).into(), Fit::default()))
                .into(),
        );
        let mut tree = Tree::empty();
        tree.state = short.state();
        tree.children = short.children();
        let limits = Limits::new(Size::ZERO, Size::new(100.0, room));
        short.layout(&mut tree, &(), &limits).size().height
    }

    #[test]
    fn a_version_with_a_part_that_does_not_fit_is_passed_over() {
        let fit = Fit::default();
        let ends = |fit: Fit| {
            Element::new(Ends::new(
                Space::new().width(60.0).height(10.0),
                Space::new().width(60.0).height(10.0),
                5.0,
                fit,
            ))
        };
        for (width, height) in [(125.0, 10.0), (124.0, 30.0)] {
            let mut short: ShortWindow<'_, (), Theme, ()> = ShortWindow::new(vec![
                (ends(fit.clone()), fit.clone()),
                (Space::new().height(30.0).into(), Fit::default()),
            ]);
            let mut tree = Tree::empty();
            tree.state = short.state();
            tree.children = short.children();
            let limits = Limits::new(Size::ZERO, Size::new(width, 100.0));
            let node = short.layout(&mut tree, &(), &limits);
            assert_eq!(node.size().height, height, "at width {width}");
        }
    }

    #[test]
    fn ends_that_may_stack_go_one_under_the_other_when_too_wide_together() {
        let lay_out = |width: f32| {
            let fit = Fit::default();
            let mut ends: Ends<'_, (), Theme, ()> = Ends::new(
                Space::new().width(60.0).height(10.0),
                Space::new().width(60.0).height(10.0),
                5.0,
                fit.clone(),
            )
            .or_stacked();
            let mut tree = Tree::empty();
            tree.children = ends.children();
            let limits = Limits::new(Size::ZERO, Size::new(width, 100.0));
            let node = ends.layout(&mut tree, &(), &limits);
            let right = node.children()[1].bounds();
            (node.size().height, right.y, fit.take_miss())
        };
        assert_eq!(lay_out(125.0), (10.0, 0.0, false));
        assert_eq!(lay_out(124.0), (25.0, 15.0, false));
        assert_eq!(lay_out(59.0), (25.0, 15.0, true));
    }

    #[test]
    fn a_line_that_stays_too_wide_is_not_whole() {
        let fits = |line: &str| line.chars().count() <= 12;
        let around = |name: &str| format!("Go {name}?");
        assert_eq!(cut_line("abc", around, fits), ("Go abc?".to_owned(), true));
        // Not even the extension has room.
        assert_eq!(
            cut_line("abc.long-ending", around, fits),
            ("Go …?".to_owned(), false)
        );
        // A sentence with no name in it can be too wide just as well.
        let counted = |_: &str| "Delete 3 items?".to_owned();
        assert_eq!(
            cut_line("abc", counted, fits),
            ("Delete 3 items?".to_owned(), false)
        );
    }

    #[test]
    fn a_shorter_version_shows_only_when_a_fuller_one_does_not_fit() {
        assert_eq!(chosen_height(100.0), 100.0);
        assert_eq!(chosen_height(99.0), 60.0);
        assert_eq!(chosen_height(59.0), 20.0);
    }
}
