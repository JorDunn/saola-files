//! The only place where one thing is drawn over or under another.
//!
//! iced keeps widget state (scroll offsets, text field focus, a press in
//! progress) in a tree that it matches to the view by shape. A view that is
//! the content alone while a layer is closed, and a stack or column around it
//! while open, changes shape, and all that state is thrown away: the file
//! list jumps to the top. The two helpers here give the same shape either
//! way, so every layer goes through one of them.

use iced::widget::{Column, Stack, column};
use iced::{Element, Fill};

/// `below` with `layers` drawn over it, lowest first: a scrim and a card, or
/// nothing at all while closed. A stack of `below` alone draws and handles
/// events as `below` would.
pub fn over<'a, M: 'a>(
    below: Element<'a, M>,
    layers: impl IntoIterator<Item = Element<'a, M>>,
) -> Element<'a, M> {
    Stack::with_children(std::iter::once(below).chain(layers)).into()
}

/// `body` with a strip under it (status bar, notice, progress), or filling
/// the space alone while there is none.
pub fn under<'a, M: 'a>(body: Element<'a, M>, strip: Option<Element<'a, M>>) -> Element<'a, M> {
    let column: Column<'a, M> = column![body];
    column.extend(strip).width(Fill).height(Fill).into()
}
