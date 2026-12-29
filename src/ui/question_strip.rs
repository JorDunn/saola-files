//! A question and its two buttons in a strip across the top of a view.
//!
//! The buttons are beside the question while that leaves it `readable` wide.
//! In a narrower strip the question is above them, and they are one above the
//! other when even the two of them don't fit beside each other. The buttons
//! are measured first, so they are always whole: the question gets the height
//! they leave, and whatever wraps it must be able to scroll.
//!
//! All layouts have the same three children in the same order, so what a
//! child remembers (the guard of the button that empties) survives a resize.

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::widget::{self, Tree, Widget};
use iced::advanced::{Clipboard, Shell};
use iced::{Element, Event, Length, Point, Rectangle, Size, mouse};

pub struct QuestionStrip<'a, Message, Theme, Renderer> {
    /// The question, then Cancel, then the button that answers yes.
    parts: [Element<'a, Message, Theme, Renderer>; 3],
    gap: f32,
    height: f32,
    readable: f32,
}

impl<'a, Message, Theme, Renderer> QuestionStrip<'a, Message, Theme, Renderer> {
    /// `gap` is around and between the parts. The strip is at least `height`
    /// high.
    pub fn new(
        question: impl Into<Element<'a, Message, Theme, Renderer>>,
        cancel: impl Into<Element<'a, Message, Theme, Renderer>>,
        confirm: impl Into<Element<'a, Message, Theme, Renderer>>,
        gap: f32,
        height: f32,
        readable: f32,
    ) -> Self {
        Self {
            parts: [question.into(), cancel.into(), confirm.into()],
            gap,
            height,
            readable,
        }
    }
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for QuestionStrip<'_, Message, Theme, Renderer>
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
        let gap = self.gap;
        let [question, cancel, confirm] = &mut self.parts;
        let [question_tree, cancel_tree, confirm_tree] = tree.children.as_mut_slice() else {
            return layout::Node::new(Size::ZERO);
        };
        let inner = (max.width - 2.0 * gap).max(0.0);
        // At their own width: the narrowest window the app allows holds
        // either button.
        let free = layout::Limits::new(Size::ZERO, Size::INFINITE);
        let cancel = cancel.as_widget_mut().layout(cancel_tree, renderer, &free);
        let confirm = confirm
            .as_widget_mut()
            .layout(confirm_tree, renderer, &free);
        let (c, y) = (cancel.size(), confirm.size());
        let pair = c.width + gap + y.width;
        let mut question = |width: f32, height: f32| {
            let room = Size::new(width, height.max(0.0));
            question.as_widget_mut().layout(
                question_tree,
                renderer,
                &layout::Limits::new(Size::ZERO, room),
            )
        };
        let end = max.width - gap;

        let beside = inner - pair - gap;
        let (height, question, cancel_at, confirm_at) = if beside >= self.readable {
            let words = question(beside, max.height - 2.0 * gap);
            let height = (words.size().height + 2.0 * gap)
                .max(c.height.max(y.height))
                .max(self.height);
            let middle = |part: f32| (height - part) / 2.0;
            let words_at = Point::new(gap, middle(words.size().height));
            (
                height,
                words.move_to(words_at),
                Point::new(end - y.width - gap - c.width, middle(c.height)),
                Point::new(end - y.width, middle(y.height)),
            )
        } else {
            let stacked = pair > inner;
            let buttons = if stacked {
                c.height + gap + y.height
            } else {
                c.height.max(y.height)
            };
            let words = question(inner, max.height - buttons - 3.0 * gap);
            let top = words.size().height + 2.0 * gap;
            let (cancel_at, confirm_at) = if stacked {
                (
                    Point::new(end - c.width, top),
                    Point::new(end - y.width, top + c.height + gap),
                )
            } else {
                (
                    Point::new(end - y.width - gap - c.width, top),
                    Point::new(end - y.width, top),
                )
            };
            (
                top + buttons + gap,
                words.move_to(Point::new(gap, gap)),
                cancel_at,
                confirm_at,
            )
        };
        layout::Node::with_children(
            Size::new(max.width, height),
            vec![
                question,
                cancel.move_to(cancel_at),
                confirm.move_to(confirm_at),
            ],
        )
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
}

impl<'a, Message, Theme, Renderer> From<QuestionStrip<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    fn from(strip: QuestionStrip<'a, Message, Theme, Renderer>) -> Self {
        Element::new(strip)
    }
}
