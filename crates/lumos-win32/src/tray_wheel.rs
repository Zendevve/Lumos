//! Tray-wheel capture producer for #83: a transient, hover-armed
//! `WH_MOUSE_LL` hook that fires [`crate::tray::TrayAction::Wheel`] steps
//! only while the cursor is over the tray icon (Explorer never forwards
//! `WM_MOUSEWHEEL` to a notify-icon callback window — see the capture
//! note on `TrayAction::Wheel`).
//!
//! The decision logic here is pure and headlessly tested: given the
//! armed icon rect and one low-level mouse event, it decides whether to
//! forward wheel notches, disarm (cursor left the icon; the Win32
//! adapter then uninstalls the hook), or ignore. The adapter owns the
//! dedicated hook-pump thread, always chains via `CallNextHookEx`
//! promptly, and never swallows input (observe-only).

/// `WM_MOUSEMOVE` message id (mirrors the Win32 constant; kept local so
/// the pure core stays platform-agnostic and testable anywhere).
pub const WM_MOUSEMOVE_MSG: u32 = 0x0200;

/// `WM_MOUSEWHEEL` message id.
pub const WM_MOUSEWHEEL_MSG: u32 = 0x020A;

/// Screen-space tray icon rectangle in physical pixels, Win32 `RECT`
/// containment semantics: `left`/`top` inclusive, `right`/`bottom`
/// exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayWheelRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl TrayWheelRect {
    /// Whole-cover conversion from a `tray-icon` rect: floor the origin
    /// and ceil the far edges so the armed rect always covers the icon.
    #[must_use]
    pub fn from_tray_rect(rect: &tray_icon::Rect) -> Self {
        let clamp = |v: f64| v.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
        Self {
            left: clamp(rect.position.x.floor()),
            top: clamp(rect.position.y.floor()),
            right: clamp((rect.position.x + f64::from(rect.size.width)).ceil()),
            bottom: clamp((rect.position.y + f64::from(rect.size.height)).ceil()),
        }
    }

    /// Point-in-rect with Win32 semantics; an empty rect contains nothing.
    #[must_use]
    pub fn contains(&self, x: i32, y: i32) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }
}

/// One low-level mouse event, reduced to the fields the wheel producer
/// decides on. `wheel_delta` is the signed high word of `mouseData`
/// (`WM_MOUSEWHEEL` only; `0` otherwise).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlMouseEvent {
    pub message: u32,
    pub x: i32,
    pub y: i32,
    pub wheel_delta: i16,
}

/// What the adapter must do for one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelDecision {
    /// Forward these signed notches as `TrayAction::Wheel`.
    Forward(i32),
    /// Cursor left the armed rect: clear the arm and uninstall the hook.
    Disarm,
    /// Observe-only: chain and move on.
    Ignore,
}

/// Pure producer decision for one event against the armed rect (the
/// adapter owns the disarmed state and never calls this unarmed). Wheel
/// steps inside the rect forward whole notches;
/// move/wheel events outside disarm so the hook stays transient.
#[must_use]
pub fn decide_wheel_event(rect: TrayWheelRect, event: &LlMouseEvent) -> WheelDecision {
    if !matches!(event.message, WM_MOUSEMOVE_MSG | WM_MOUSEWHEEL_MSG) {
        return WheelDecision::Ignore;
    }
    if !rect.contains(event.x, event.y) {
        return WheelDecision::Disarm;
    }
    if event.message == WM_MOUSEWHEEL_MSG {
        let notches = crate::tray::tray_wheel_notches(event.wheel_delta);
        if notches != 0 {
            return WheelDecision::Forward(notches);
        }
    }
    WheelDecision::Ignore
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect() -> TrayWheelRect {
        TrayWheelRect {
            left: 10,
            top: 10,
            right: 20,
            bottom: 20,
        }
    }

    fn wheel(x: i32, y: i32, delta: i16) -> LlMouseEvent {
        LlMouseEvent {
            message: WM_MOUSEWHEEL_MSG,
            x,
            y,
            wheel_delta: delta,
        }
    }

    fn mouse_move(x: i32, y: i32) -> LlMouseEvent {
        LlMouseEvent {
            message: WM_MOUSEMOVE_MSG,
            x,
            y,
            wheel_delta: 0,
        }
    }

    #[test]
    fn contains_uses_win32_edges() {
        let r = rect();
        assert!(r.contains(10, 10));
        assert!(r.contains(19, 19));
        assert!(!r.contains(20, 15));
        assert!(!r.contains(15, 20));
        assert!(!r.contains(9, 15));
        assert!(!r.contains(15, 9));
    }

    #[test]
    fn empty_rect_contains_nothing() {
        let r = TrayWheelRect {
            left: 5,
            top: 5,
            right: 5,
            bottom: 5,
        };
        assert!(!r.contains(5, 5));
    }

    #[test]
    fn from_tray_rect_floors_origin_and_ceils_far_edge() {
        let tray_rect = tray_icon::Rect {
            position: tray_icon::dpi::PhysicalPosition::new(10.2, 20.7),
            size: tray_icon::dpi::PhysicalSize::new(16, 16),
        };
        let r = TrayWheelRect::from_tray_rect(&tray_rect);
        assert_eq!(
            r,
            TrayWheelRect {
                left: 10,
                top: 20,
                right: 27,
                bottom: 37,
            }
        );
    }

    #[test]
    fn wheel_inside_forwards_whole_notches() {
        let r = rect();
        assert_eq!(
            decide_wheel_event(r, &wheel(15, 15, 120)),
            WheelDecision::Forward(1)
        );
        assert_eq!(
            decide_wheel_event(r, &wheel(15, 15, 240)),
            WheelDecision::Forward(2)
        );
        assert_eq!(
            decide_wheel_event(r, &wheel(15, 15, -120)),
            WheelDecision::Forward(-1)
        );
    }

    #[test]
    fn partial_or_zero_notch_inside_is_ignored() {
        let r = rect();
        assert_eq!(
            decide_wheel_event(r, &wheel(15, 15, 60)),
            WheelDecision::Ignore
        );
        assert_eq!(
            decide_wheel_event(r, &wheel(15, 15, 0)),
            WheelDecision::Ignore
        );
    }

    #[test]
    fn wheel_outside_disarms() {
        assert_eq!(
            decide_wheel_event(rect(), &wheel(100, 15, 120)),
            WheelDecision::Disarm
        );
    }

    #[test]
    fn move_outside_disarms_move_inside_ignored() {
        let r = rect();
        assert_eq!(
            decide_wheel_event(r, &mouse_move(100, 15)),
            WheelDecision::Disarm
        );
        assert_eq!(
            decide_wheel_event(r, &mouse_move(15, 15)),
            WheelDecision::Ignore
        );
    }

    #[test]
    fn other_messages_never_disarm() {
        let click = LlMouseEvent {
            message: 0x0201,
            x: 100,
            y: 15,
            wheel_delta: 0,
        };
        assert_eq!(decide_wheel_event(rect(), &click), WheelDecision::Ignore);
    }
}
