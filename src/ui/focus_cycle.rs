//! Tab and Shift+Tab inside one dialog.
//!
//! iced's own `focus_next` walks the whole window, so it would reach the
//! header and the fields behind a dialog, and it has an empty place between
//! the last stop and the first. [`step`] stays inside one container and goes
//! round. A stop is anything that takes iced's focus: a text field, or a
//! control in `midgard::widget::focus_stop`.

use iced::advanced::widget::operation::focusable::{self, Count};
use iced::advanced::widget::operation::{self, Focusable, Operation, Outcome};
use iced::advanced::widget::{Id, operate};
use iced::keyboard::{self, key::Named};
use iced::{Rectangle, Task};

/// Where the focus goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The first stop, taking the focus from whatever else has it, in the
    /// window too.
    First,
    Next,
    Previous,
}

/// The step a key press asks for: Tab or Shift+Tab.
pub fn tab_step(event: &keyboard::Event) -> Option<Step> {
    let keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(Named::Tab),
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    if modifiers.is_empty() {
        Some(Step::Next)
    } else {
        (*modifiers == keyboard::Modifiers::SHIFT).then_some(Step::Previous)
    }
}

/// Moves the focus among the stops inside the container with id `scope`. With
/// no stop there, `First` leaves nothing focused and the others do nothing.
pub fn step<M: Send + 'static>(scope: &'static str, step: Step) -> Task<M> {
    // Two operations, because the second sees only what is in the scope.
    let release = match step {
        Step::First => release(),
        Step::Next | Step::Previous => Task::none(),
    };
    // Counted first, then moved: the count says where the ends are. `then`
    // takes a plain function, so each step has its own.
    let build: fn(Count) -> Move = match step {
        Step::First => |count| Move::new(Step::First, count),
        Step::Next => |count| Move::new(Step::Next, count),
        Step::Previous => |count| Move::new(Step::Previous, count),
    };
    let moved = operation::then(focusable::count(), build);
    release.chain(operate(operation::scope(Id::new(scope), moved)))
}

/// Takes the focus from whatever has it: an id that no widget has.
pub fn release<M: Send + 'static>() -> Task<M> {
    iced::widget::operation::focus(Id::new("focus-cycle-nothing"))
}

/// The index of the stop to focus, out of `total`.
fn target(step: Step, focused: Option<usize>, total: usize) -> Option<usize> {
    let last = total.checked_sub(1)?;
    Some(match (step, focused) {
        (Step::Next, Some(at)) if at < last => at + 1,
        (Step::Previous, Some(at)) if at > 0 => at - 1,
        (Step::Previous, _) => last,
        (Step::First | Step::Next, _) => 0,
    })
}

struct Move {
    target: Option<usize>,
    current: usize,
}

impl Move {
    fn new(step: Step, count: Count) -> Self {
        Move {
            target: target(step, count.focused, count.total),
            current: 0,
        }
    }
}

impl<T> Operation<T> for Move {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        operate(self);
    }

    fn focusable(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
        if self.target == Some(self.current) {
            state.focus();
        } else {
            state.unfocus();
        }
        self.current += 1;
    }

    fn finish(&self) -> Outcome<T> {
        Outcome::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cycle_goes_round_both_ways() {
        assert_eq!(target(Step::Next, Some(2), 3), Some(0));
        assert_eq!(target(Step::Next, Some(0), 3), Some(1));
        assert_eq!(target(Step::Previous, Some(0), 3), Some(2));
        assert_eq!(target(Step::Previous, Some(2), 3), Some(1));
    }

    #[test]
    fn with_nothing_focused_it_starts_at_an_end() {
        assert_eq!(target(Step::Next, None, 3), Some(0));
        assert_eq!(target(Step::Previous, None, 3), Some(2));
        assert_eq!(target(Step::First, Some(2), 3), Some(0));
        assert_eq!(target(Step::Next, None, 0), None);
    }
}
