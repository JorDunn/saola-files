//! Lays out the explorer toolbar in the room it has: on one line where it
//! can, on two where it can't, never squeezing a button.
//!
//! What gives way, first to last:
//!
//! 1. The path gets a line of its own, under the buttons.
//! 2. The view switcher, hidden files toggle and refresh button leave the
//!    toolbar; the menu button's menu offers them instead (`ui::menus`).
//! 3. So does forward, then up, then back, if even the arrows don't fit
//!    beside the menu button.
//!
//! There is never a third line: it would take the listing's height, which a
//! narrow window that is also short has none of to spare.
//!
//! A custom widget rather than rows built to the width: the children, and so
//! their widget state (the path field's focus, the trail's scroll position),
//! stay the same however they are arranged. A child without a place is kept,
//! but not laid out, drawn or told of events.

use iced::advanced::layout::{self, Layout};
use iced::advanced::overlay;
use iced::advanced::renderer;
use iced::advanced::widget::{self, Tree, Widget};
use iced::advanced::{Clipboard, Shell};
use iced::{Element, Event, Length, Point, Rectangle, Size, Vector, mouse};

/// The theme's measures the arrangement goes by.
#[derive(Debug, Clone, Copy)]
pub struct Metrics {
    /// Gap and side inset while everything is on one line.
    pub gap: f32,
    /// Gap, and the most side inset, on two lines.
    pub tight_gap: f32,
    /// The least width of the path beside the buttons.
    pub path_min: f32,
    /// Height of a button, and so of a line.
    pub line: f32,
    /// Height of the toolbar while it is one line.
    pub height: f32,
    /// How much further in the path starts on a line of its own.
    pub path_indent: f32,
}

/// The children of the toolbar, each group in display order.
pub struct Parts<'a, Message> {
    /// Back, forward and up.
    pub nav: [Element<'a, Message>; 3],
    pub path: Element<'a, Message>,
    pub controls: Vec<Element<'a, Message>>,
    pub menu: Element<'a, Message>,
}

/// The arrows from the last to give way to the first: back, up, forward.
const NAV_PRIORITY: [usize; 3] = [0, 2, 1];
const PATH: usize = 3;

/// Which child goes on which line, by index.
#[derive(Debug, PartialEq)]
pub struct Arrangement {
    lines: Vec<Vec<usize>>,
    inset: f32,
    gap: f32,
}

impl Arrangement {
    /// Whether the child at `index` is in the toolbar at all.
    pub fn shows(&self, index: usize) -> bool {
        self.lines.iter().any(|line| line.contains(&index))
    }
}

fn total(widths: &[f32], items: &[usize], gap: f32) -> f32 {
    let sum: f32 = items.iter().filter_map(|&i| widths.get(i)).sum();
    sum + gap * items.len().saturating_sub(1) as f32
}

/// `widths` are the children's widths, in tree order: three arrows, the path
/// (not read), the controls and the menu button.
pub fn arrange(widths: &[f32], width: f32, m: Metrics) -> Arrangement {
    let menu = widths.len().saturating_sub(1);
    let all: Vec<usize> = (0..widths.len()).collect();
    let buttons: Vec<usize> = all.iter().copied().filter(|&i| i != PATH).collect();

    // The path counts as one more item with a gap of its own.
    if total(widths, &buttons, m.gap) + m.gap + m.path_min + 2.0 * m.gap <= width {
        return Arrangement {
            lines: vec![all],
            inset: m.gap,
            gap: m.gap,
        };
    }

    // The inset gives way before back, up or the menu button would.
    let needed = total(widths, &[0, 2, menu], m.tight_gap);
    let inset = ((width - needed) / 2.0).clamp(0.0, m.tight_gap);
    let room = width - 2.0 * inset;

    let first = if total(widths, &buttons, m.tight_gap) <= room {
        buttons
    } else {
        let mut first = vec![menu];
        for arrow in NAV_PRIORITY {
            first.push(arrow);
            if total(widths, &first, m.tight_gap) > room {
                first.pop();
                break;
            }
        }
        first.sort_unstable();
        first
    };
    Arrangement {
        lines: vec![first, vec![PATH]],
        inset,
        gap: m.tight_gap,
    }
}

pub struct Toolbar<'a, Message> {
    children: Vec<Element<'a, Message>>,
    /// The width of each child, which the arrangement goes by. Given rather
    /// than measured, so that the menu can tell what is missing here.
    widths: Vec<f32>,
    metrics: Metrics,
}

impl<'a, Message> Toolbar<'a, Message> {
    pub fn new(parts: Parts<'a, Message>, widths: Vec<f32>, metrics: Metrics) -> Self {
        let mut children: Vec<_> = parts.nav.into_iter().collect();
        children.push(parts.path);
        children.extend(parts.controls);
        children.push(parts.menu);
        Toolbar {
            children,
            widths,
            metrics,
        }
    }
}

/// A child without a place has an empty node, and is left alone.
fn placed(layout: Layout<'_>) -> bool {
    layout.bounds().width > 0.0
}

impl<Message> Widget<Message, iced::Theme, iced::Renderer> for Toolbar<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&self.children);
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let m = self.metrics;
        let width = limits.max().width;
        let arrangement = arrange(&self.widths, width, m);
        let Arrangement { inset, gap, .. } = arrangement;
        let room = (width - 2.0 * inset).max(0.0);
        let one_line = arrangement.lines.len() == 1;
        let menu = self.widths.len().saturating_sub(1);
        let mut nodes = vec![layout::Node::default(); self.children.len()];
        // Two lines touch each other and the toolbar's edges: the listing
        // needs the height, and the path is shorter than its line.
        let mut top = if one_line {
            (m.height - m.line) / 2.0
        } else {
            0.0
        };
        for line in &arrangement.lines {
            // What the path gets: the line less everything else on it.
            let others: f32 = line
                .iter()
                .filter(|&&i| i != PATH)
                .filter_map(|&i| self.widths.get(i))
                .sum();
            // On a line of its own the path reaches the toolbar's foot, where
            // its scroll bar would stick out of the rounded corner: it starts
            // further in, under the back arrow. A toolbar so narrow that its
            // side inset gave way has no room for that.
            let indent = if !one_line && inset >= m.tight_gap && line.contains(&PATH) {
                m.path_indent
            } else {
                0.0
            };
            let path_width =
                (room - indent - others - gap * line.len().saturating_sub(1) as f32).max(0.0);
            let mut left = inset + indent;
            for &index in line {
                let (Some(child), Some(tree), Some(node), Some(&own)) = (
                    self.children.get_mut(index),
                    tree.children.get_mut(index),
                    nodes.get_mut(index),
                    self.widths.get(index),
                ) else {
                    continue;
                };
                let own = if index == PATH { path_width } else { own };
                *node = child.as_widget_mut().layout(
                    tree,
                    renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(own, m.line)),
                );
                let size = node.size();
                let x = if index == menu {
                    width - inset - size.width
                } else {
                    left
                };
                node.move_to_mut(Point::new(x, top + (m.line - size.height) / 2.0));
                left += own + gap;
            }
            top += m.line;
        }
        let height = if one_line { m.height } else { top };
        layout::Node::with_children(Size::new(width, height), nodes)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            self.children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
                .filter(|(_, layout)| placed(*layout))
                .for_each(|((child, tree), layout)| {
                    child
                        .as_widget_mut()
                        .operate(tree, layout, renderer, operation);
                });
        });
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
        for ((child, tree), layout) in self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
            .filter(|(_, layout)| placed(*layout))
        {
            child.as_widget_mut().update(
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
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .filter(|(_, layout)| placed(*layout))
            .map(|((child, tree), layout)| {
                child
                    .as_widget()
                    .mouse_interaction(tree, layout, cursor, viewport, renderer)
            })
            .max()
            .unwrap_or_default()
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        for ((child, tree), layout) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .filter(|(_, layout)| placed(*layout))
        {
            child
                .as_widget()
                .draw(tree, renderer, theme, style, layout, cursor, viewport);
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, iced::Theme, iced::Renderer>> {
        let overlays: Vec<_> = self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(layout.children())
            .filter(|(_, layout)| placed(*layout))
            .filter_map(|((child, tree), layout)| {
                child
                    .as_widget_mut()
                    .overlay(tree, layout, renderer, viewport, translation)
            })
            .collect();
        (!overlays.is_empty()).then(|| overlay::Group::with_children(overlays).overlay())
    }
}

impl<'a, Message: 'a> From<Toolbar<'a, Message>> for Element<'a, Message> {
    fn from(toolbar: Toolbar<'a, Message>) -> Self {
        Element::new(toolbar)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const METRICS: Metrics = Metrics {
        gap: 8.0,
        tight_gap: 4.0,
        path_min: 200.0,
        line: 40.0,
        height: 46.0,
        path_indent: 12.0,
    };

    /// Three arrows, the path, the switcher, the toggle and the menu button.
    const WIDTHS: [f32; 7] = [40.0, 40.0, 40.0, 0.0, 84.0, 93.0, 40.0];

    fn lines(width: f32) -> Vec<Vec<usize>> {
        arrange(&WIDTHS, width, METRICS).lines
    }

    #[test]
    fn a_wide_toolbar_is_one_line() {
        assert_eq!(lines(700.0), [vec![0, 1, 2, 3, 4, 5, 6]]);
    }

    #[test]
    fn the_path_is_the_first_to_take_a_line_of_its_own() {
        assert_eq!(lines(450.0), [vec![0, 1, 2, 4, 5, 6], vec![3]]);
    }

    #[test]
    fn then_the_view_controls_leave() {
        assert_eq!(lines(190.0), [vec![0, 1, 2, 6], vec![3]]);
    }

    #[test]
    fn then_forward_leaves_and_then_up_and_the_inset_gives_way() {
        assert_eq!(lines(130.0), [vec![0, 2, 6], vec![3]]);
        assert_eq!(arrange(&WIDTHS, 130.0, METRICS).inset, 1.0);
        assert_eq!(lines(100.0)[0], [0, 6]);
    }
}
