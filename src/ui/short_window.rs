//! Two widgets for text in a window that may be shorter than it:
//! [`ShortWindow`] swaps in a shorter version, and [`WholeLines`] cuts what
//! still doesn't fit between lines, never through one.

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::widget::{self, Tree, Widget};
use iced::advanced::{Clipboard, Shell};
use iced::{Element, Event, Length, Rectangle, Size, mouse};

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
        // The viewport is what text is clipped to when it is drawn.
        if let Some(child) = tree.children.first()
            && let Some(visible) = layout.bounds().intersection(viewport)
        {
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

/// Shows the first of several versions of some content that fits the height
/// there is, and the last when none does. It measures rather than going by
/// the window's height, so it holds with any font.
pub struct ShortWindow<'a, Message, Theme, Renderer> {
    /// From the fullest to the shortest.
    versions: Vec<Element<'a, Message, Theme, Renderer>>,
}

/// Which version the last layout chose.
#[derive(Default)]
struct Chosen(usize);

impl<'a, Message, Theme, Renderer> ShortWindow<'a, Message, Theme, Renderer> {
    pub fn new(versions: Vec<Element<'a, Message, Theme, Renderer>>) -> Self {
        Self { versions }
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
        self.versions.iter().map(Tree::new).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&self.versions);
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
        for (index, (version, tree)) in self.versions.iter_mut().zip(&mut tree.children).enumerate()
        {
            // The last one has to make do with the height there is.
            let offered = if index == last { limits } else { &unbounded };
            let node = version.as_widget_mut().layout(tree, renderer, offered);
            if index == last || node.size().height <= limits.max().height {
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
        if let Some(version) = self.versions.get_mut(chosen)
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
        if let Some(version) = self.versions.get_mut(chosen)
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
        if let Some(version) = self.versions.get(chosen)
            && let Some(tree) = tree.children.get(chosen)
            && let Some(layout) = layout.children().next()
        {
            version
                .as_widget()
                .draw(tree, renderer, theme, style, layout, cursor, viewport);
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
        assert_eq!(seen.get(), Some(node.bounds()));
    }

    fn chosen_height(room: f32) -> f32 {
        let mut short: ShortWindow<'_, (), Theme, ()> = ShortWindow::new(
            [100.0, 60.0, 20.0]
                .map(|height| Space::new().height(height).into())
                .into(),
        );
        let mut tree = Tree::empty();
        tree.state = short.state();
        tree.children = short.children();
        let limits = Limits::new(Size::ZERO, Size::new(100.0, room));
        short.layout(&mut tree, &(), &limits).size().height
    }

    #[test]
    fn a_shorter_version_shows_only_when_a_fuller_one_does_not_fit() {
        assert_eq!(chosen_height(100.0), 100.0);
        assert_eq!(chosen_height(99.0), 60.0);
        assert_eq!(chosen_height(59.0), 20.0);
    }
}
