//! Two parts, one above the other, where the lower one is never squeezed.
//!
//! iced's `column` hands out height from the top down: text that needs more
//! lines than expected pushes whatever is below it out of the window. How
//! many lines a text needs depends on the installed fonts, so no limit on
//! its length can rule that out. This widget measures the *footer* first and
//! gives the content what is left.
//!
//! When everything fits, it looks exactly like a `column`. When it doesn't,
//! the content is laid out in less height than it asked for; wrap it in a
//! `container(..).clip(true)` so the rest is cut off, not drawn over the
//! footer, or in a [`WholeLines`](crate::ui::short_window::WholeLines) for
//! text. Nest two of these to rank three parts.

use iced::advanced::layout::{self, Layout};
use iced::advanced::overlay;
use iced::advanced::renderer;
use iced::advanced::widget::{self, Tree, Widget};
use iced::advanced::{Clipboard, Shell};
use iced::{Element, Event, Length, Rectangle, Size, Vector, mouse};

pub struct PinnedFooter<'a, Message, Theme, Renderer> {
    /// The content, then the footer.
    parts: [Element<'a, Message, Theme, Renderer>; 2],
    spacing: f32,
}

impl<'a, Message, Theme, Renderer> PinnedFooter<'a, Message, Theme, Renderer> {
    pub fn new(
        content: impl Into<Element<'a, Message, Theme, Renderer>>,
        footer: impl Into<Element<'a, Message, Theme, Renderer>>,
        spacing: f32,
    ) -> Self {
        Self {
            parts: [content.into(), footer.into()],
            spacing,
        }
    }
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for PinnedFooter<'_, Message, Theme, Renderer>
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
        let [content, footer] = &mut self.parts;
        let [content_tree, footer_tree] = tree.children.as_mut_slice() else {
            return layout::Node::new(Size::ZERO);
        };
        let limits = limits.width(Length::Fill).height(Length::Shrink);
        let footer = footer
            .as_widget_mut()
            .layout(footer_tree, renderer, &limits);
        let reserved = footer.size().height + self.spacing;
        let content = content.as_widget_mut().layout(
            content_tree,
            renderer,
            &limits.shrink(Size::new(0.0, reserved)),
        );

        let footer = footer.translate(Vector::new(0.0, content.size().height + self.spacing));
        let size = limits.resolve(
            Length::Fill,
            Length::Shrink,
            Size::new(
                content.size().width.max(footer.size().width),
                content.size().height + reserved,
            ),
        );
        layout::Node::with_children(size, vec![content, footer])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            for ((part, tree), layout) in self
                .parts
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
            {
                part.as_widget_mut()
                    .operate(tree, layout, renderer, operation);
            }
        });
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

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        overlay::from_children(
            &mut self.parts,
            tree,
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message, Theme, Renderer> From<PinnedFooter<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    fn from(pinned: PinnedFooter<'a, Message, Theme, Renderer>) -> Self {
        Element::new(pinned)
    }
}

#[cfg(test)]
mod tests {
    use iced::advanced::Widget;
    use iced::advanced::layout::Limits;
    use iced::advanced::widget::Tree;
    use iced::widget::Space;
    use iced::{Rectangle, Size};

    use super::PinnedFooter;

    /// The bounds of the content and the footer in a 100x100 area. The unit
    /// renderer `()` is enough: there is no text, so no fonts either.
    fn lay_out(content: f32, footer: f32) -> Vec<Rectangle> {
        let mut pinned: PinnedFooter<'_, (), iced::Theme, ()> = PinnedFooter::new(
            Space::new().height(content),
            Space::new().height(footer),
            10.0,
        );
        let mut tree = Tree::empty();
        tree.children = pinned.children();
        let limits = Limits::new(Size::ZERO, Size::new(100.0, 100.0));
        let node = pinned.layout(&mut tree, &(), &limits);
        node.children().iter().map(|part| part.bounds()).collect()
    }

    #[test]
    fn what_fits_is_stacked_like_a_column() {
        let parts = lay_out(30.0, 20.0);
        assert_eq!((parts[0].y, parts[0].height), (0.0, 30.0));
        assert_eq!((parts[1].y, parts[1].height), (40.0, 20.0));
    }

    #[test]
    fn content_that_is_too_tall_shrinks_and_the_footer_does_not() {
        let parts = lay_out(1000.0, 20.0);
        assert_eq!((parts[0].y, parts[0].height), (0.0, 70.0));
        assert_eq!((parts[1].y, parts[1].height), (80.0, 20.0));
    }
}
