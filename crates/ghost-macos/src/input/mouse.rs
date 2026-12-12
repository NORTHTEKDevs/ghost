//! Mouse input: `CGEventCreateMouseEvent` and `CGEventCreateScrollWheelEvent2`
//! events posted with `CGEventPost` at the HID level (see `cg.rs`: no
//! Accessibility grant is an error, never a click that silently vanished).
//!
//! Coordinates are global display points with the origin at the top left of
//! the main display: the space AX frames are reported in, so a rect from
//! element discovery can be clicked as is. These are real pointer events: the
//! user's pointer moves, as with `SendInput` on Windows. Modifiers held with
//! `keyboard::key_down` ride along (Cmd-click).

use core_graphics::event::{CGEvent, CGEventType, CGMouseButton, EventField, ScrollEventUnit};
use core_graphics::event_source::CGEventSource;
use core_graphics::geometry::CGPoint;

use super::{cg, keyboard};
use crate::error::CoreError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Left,
    Right,
}

/// One pointer event to post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Move(i32, i32),
    /// Button down at a point; the last field is the click count (2 for the
    /// second press of a double click).
    Down(Button, i32, i32, i64),
    Up(Button, i32, i32, i64),
    /// Pointer move with the left button held.
    Drag(i32, i32),
    /// Lines to scroll: vertical (positive is up), horizontal (positive is left).
    Scroll(i32, i32),
}

/// Intermediate moves of a drag: many drag handlers only start a drag after
/// they see movement while the button is held (same count as ghost-linux).
const DRAG_STEPS: i32 = 8;

fn click_plan(x: i32, y: i32, b: Button) -> Vec<Step> {
    vec![Step::Move(x, y), Step::Down(b, x, y, 1), Step::Up(b, x, y, 1)]
}

fn double_click_plan(x: i32, y: i32) -> Vec<Step> {
    let mut plan = click_plan(x, y, Button::Left);
    plan.extend([Step::Down(Button::Left, x, y, 2), Step::Up(Button::Left, x, y, 2)]);
    plan
}

fn drag_plan(from: (i32, i32), to: (i32, i32)) -> Vec<Step> {
    let mut plan = vec![Step::Move(from.0, from.1), Step::Down(Button::Left, from.0, from.1, 1)];
    for i in 1..=DRAG_STEPS {
        plan.push(Step::Drag(from.0 + (to.0 - from.0) * i / DRAG_STEPS, from.1 + (to.1 - from.1) * i / DRAG_STEPS));
    }
    plan.push(Step::Up(Button::Left, to.0, to.1, 1));
    plan
}

fn scroll_plan(x: i32, y: i32, direction: &str, amount: i32) -> Result<Vec<Step>, CoreError> {
    let (v, h) = match direction.trim().to_ascii_lowercase().as_str() {
        "up" => (amount, 0),
        "down" => (-amount, 0),
        "left" => (0, amount),
        "right" => (0, -amount),
        other => {
            return Err(CoreError::Desktop(format!(
                "scroll direction {other:?} is not supported (expected up, down, left or right)"
            )))
        }
    };
    Ok(vec![Step::Move(x, y), Step::Scroll(v, h)])
}

fn event(src: &CGEventSource, step: Step) -> Result<CGEvent, CoreError> {
    let fail = |what: &str| CoreError::Desktop(format!("{what} returned null"));
    let mouse = |ty, x: i32, y: i32, button| {
        CGEvent::new_mouse_event(src.clone(), ty, CGPoint::new(x as f64, y as f64), button)
            .map_err(|()| fail("CGEventCreateMouseEvent"))
    };
    let e = match step {
        Step::Move(x, y) => mouse(CGEventType::MouseMoved, x, y, CGMouseButton::Left)?,
        Step::Drag(x, y) => mouse(CGEventType::LeftMouseDragged, x, y, CGMouseButton::Left)?,
        Step::Down(b, x, y, n) | Step::Up(b, x, y, n) => {
            let down = matches!(step, Step::Down(..));
            let (ty, button) = match (b, down) {
                (Button::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
                (Button::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
                (Button::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
                (Button::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
            };
            let e = mouse(ty, x, y, button)?;
            e.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, n);
            e
        }
        Step::Scroll(v, h) => CGEvent::new_scroll_event(src.clone(), ScrollEventUnit::LINE, 2, v, h, 0)
            .map_err(|()| fail("CGEventCreateScrollWheelEvent2"))?,
    };
    e.set_flags(keyboard::held());
    Ok(e)
}

fn post(plan: &[Step]) -> Result<(), CoreError> {
    let src = cg::source()?;
    let events = plan.iter().map(|&s| event(&src, s)).collect::<Result<Vec<_>, _>>()?;
    cg::post_all(&events)
}

pub fn click(x: i32, y: i32) -> Result<(), CoreError> {
    post(&click_plan(x, y, Button::Left))
}

pub fn hover(x: i32, y: i32) -> Result<(), CoreError> {
    post(&[Step::Move(x, y)])
}

pub fn right_click(x: i32, y: i32) -> Result<(), CoreError> {
    post(&click_plan(x, y, Button::Right))
}

pub fn double_click(x: i32, y: i32) -> Result<(), CoreError> {
    post(&double_click_plan(x, y))
}

pub fn drag(from_x: i32, from_y: i32, to_x: i32, to_y: i32) -> Result<(), CoreError> {
    post(&drag_plan((from_x, from_y), (to_x, to_y)))
}

/// Scroll `amount` lines (wheel notches) at `(x, y)`.
pub fn scroll(x: i32, y: i32, direction: &str, amount: i32) -> Result<(), CoreError> {
    post(&scroll_plan(x, y, direction, amount)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_moves_there_then_presses_and_releases_once() {
        assert_eq!(
            click_plan(10, 20, Button::Left),
            vec![Step::Move(10, 20), Step::Down(Button::Left, 10, 20, 1), Step::Up(Button::Left, 10, 20, 1)]
        );
        assert!(matches!(click_plan(1, 2, Button::Right)[1], Step::Down(Button::Right, 1, 2, 1)));
    }

    #[test]
    fn a_double_click_carries_click_counts_one_then_two() {
        let counts: Vec<i64> = double_click_plan(5, 5)
            .iter()
            .filter_map(|s| match s {
                Step::Down(_, _, _, n) | Step::Up(_, _, _, n) => Some(*n),
                _ => None,
            })
            .collect();
        assert_eq!(counts, vec![1, 1, 2, 2]);
    }

    #[test]
    fn a_drag_holds_the_button_through_its_moves_and_ends_on_target() {
        let plan = drag_plan((0, 0), (80, -40));
        assert_eq!(plan[0], Step::Move(0, 0));
        assert_eq!(plan[1], Step::Down(Button::Left, 0, 0, 1));
        let moves: Vec<_> = plan.iter().filter(|s| matches!(s, Step::Drag(..))).collect();
        assert_eq!(moves.len(), DRAG_STEPS as usize);
        assert_eq!(*moves[0], Step::Drag(10, -5));
        assert_eq!(*moves[moves.len() - 1], Step::Drag(80, -40));
        assert_eq!(plan.last(), Some(&Step::Up(Button::Left, 80, -40, 1)));
    }

    #[test]
    fn scroll_directions_map_to_signed_wheel_lines() {
        let wheel = |d: &str| scroll_plan(3, 4, d, 2).unwrap()[1];
        assert_eq!(wheel("up"), Step::Scroll(2, 0));
        assert_eq!(wheel(" Down "), Step::Scroll(-2, 0));
        assert_eq!(wheel("left"), Step::Scroll(0, 2));
        assert_eq!(wheel("right"), Step::Scroll(0, -2));
        assert_eq!(scroll_plan(3, 4, "up", 2).unwrap()[0], Step::Move(3, 4), "scrolls where it points");
        assert!(matches!(scroll_plan(0, 0, "sideways", 1), Err(CoreError::Desktop(m)) if m.contains("sideways")));
    }

    /// The events carry the type, location, button and click count of the
    /// plan. Builds events only; nothing is posted.
    #[test]
    fn mouse_events_carry_type_location_and_click_count() {
        let src = cg::source().expect("event source");
        let down = event(&src, Step::Down(Button::Left, 12, 34, 2)).unwrap();
        assert_eq!(down.get_type() as u32, CGEventType::LeftMouseDown as u32);
        let at = down.location();
        assert_eq!((at.x, at.y), (12.0, 34.0));
        assert_eq!(down.get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE), 2);
        let up = event(&src, Step::Up(Button::Right, 1, 1, 1)).unwrap();
        assert_eq!(up.get_type() as u32, CGEventType::RightMouseUp as u32);
        let drag = event(&src, Step::Drag(5, 6)).unwrap();
        assert_eq!(drag.get_type() as u32, CGEventType::LeftMouseDragged as u32);
        let wheel = event(&src, Step::Scroll(3, -1)).unwrap();
        assert_eq!(wheel.get_type() as u32, CGEventType::ScrollWheel as u32);
        assert_eq!(wheel.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1), 3);
        assert_eq!(wheel.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2), -1);
    }

    /// Without the grant a click is an error and the pointer is not moved.
    #[test]
    fn without_accessibility_a_click_fails_and_posts_nothing() {
        if crate::uia::ax::is_trusted() {
            return; // would really click: covered by the live tests instead
        }
        let before = crate::system::cursor_pos();
        assert!(matches!(
            click(1, 1),
            Err(CoreError::Desktop(m))
                if m.contains("Accessibility") && m.contains("System Settings → Privacy & Security → Accessibility")
        ));
        assert!(scroll(1, 1, "down", 1).is_err());
        assert_eq!(crate::system::cursor_pos(), before);
    }
}
