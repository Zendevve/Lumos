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

/// Wakes the Win32 message-pump thread after wheel notches are
/// published, so a stationary-cursor scroll is drained promptly
/// instead of waiting for the next unrelated pump message.
pub type WheelWakeFn = std::sync::Arc<dyn Fn() + Send + Sync>;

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

/// RAII owner of the transient `WH_MOUSE_LL` hook thread. Armed on tray
/// hover with the icon rect; the hook uninstalls itself when the cursor
/// leaves the rect (pure [`WheelDecision::Disarm`]) or on
/// [`TrayWheelHook::disarm`]/drop (tray rebuild, daemon exit). Wheel
/// notches are published on the channel given at construction.
pub struct TrayWheelHook {
    #[cfg(windows)]
    inner: win::HookGuard,
    #[cfg(not(windows))]
    _unused: [u8; 0],
}

impl TrayWheelHook {
    /// Creates an unarmed hook publishing wheel notches on `tx`;
    /// `wake` runs after each publish to wake the message pump.
    #[cfg(windows)]
    pub fn new(tx: std::sync::mpsc::Sender<i32>, wake: WheelWakeFn) -> Self {
        Self {
            inner: win::HookGuard::new(tx, wake),
        }
    }

    /// Creates an unarmed hook (non-Windows stub: never fires).
    #[cfg(not(windows))]
    pub fn new(_tx: std::sync::mpsc::Sender<i32>, _wake: WheelWakeFn) -> Self {
        Self { _unused: [] }
    }

    /// Arms (or updates the rect of) the hook: installs the transient
    /// WH_MOUSE_LL hook on first arm.
    pub fn arm(&mut self, rect: TrayWheelRect) {
        #[cfg(windows)]
        self.inner.arm(rect);
        #[cfg(not(windows))]
        let _ = rect;
    }

    /// Disarms and uninstalls the hook, joining its thread.
    pub fn disarm(&mut self) {
        #[cfg(windows)]
        self.inner.disarm();
    }
}

#[cfg(windows)]
mod win {
    use super::{LlMouseEvent, TrayWheelRect, WheelDecision, decide_wheel_event};
    use std::sync::mpsc::Sender;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread::{self, JoinHandle};
    use tracing::warn;
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, HHOOK, MSG, MSLLHOOKSTRUCT,
        PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SetWindowsHookExW, TranslateMessage,
        UnhookWindowsHookEx, WH_MOUSE_LL, WM_QUIT,
    };

    struct SharedState {
        rect: Option<TrayWheelRect>,
        tx: Option<Sender<i32>>,
        wake: Option<super::WheelWakeFn>,
        thread_id: u32,
        hhook: Option<usize>,
    }

    /// The installed hook proc reaches its state through this slot (set
    /// at spawn, cleared at thread exit; one tray hook exists at a time).
    static SHARED: OnceLock<Mutex<Option<Arc<Mutex<SharedState>>>>> = OnceLock::new();

    fn shared() -> Option<Arc<Mutex<SharedState>>> {
        SHARED
            .get()
            .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()))
    }

    fn lock_shared(shared: &Arc<Mutex<SharedState>>) -> std::sync::MutexGuard<'_, SharedState> {
        shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Publishes this guard's state for the hook proc, initializing the
    /// slot on first use. An uninitialized slot would read as disarmed
    /// forever via SHARED.get() and silently disable the producer.
    fn publish_shared(shared: &Arc<Mutex<SharedState>>) {
        let slot = SHARED.get_or_init(|| Mutex::new(None));
        if let Ok(mut g) = slot.lock() {
            *g = Some(shared.clone());
        }
    }

    fn clear_shared(shared: &Arc<Mutex<SharedState>>) {
        if let Some(slot) = SHARED.get()
            && let Ok(mut g) = slot.lock()
            && g.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, shared))
        {
            *g = None;
        }
    }

    /// Low-level mouse hook proc. Observe-only: compute the pure
    /// decision under a brief lock, always chain via CallNextHookEx
    /// promptly, then act (channel send / thread quit) afterwards.
    ///
    /// # Safety
    /// lparam points to an OS-supplied MSLLHOOKSTRUCT while code is
    /// HC_ACTION; it is only read here, never written.
    unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let mut decision = WheelDecision::Ignore;
        let mut tx: Option<Sender<i32>> = None;
        let mut wake: Option<super::WheelWakeFn> = None;
        let mut thread_id = 0u32;
        let mut hhook: Option<HHOOK> = None;
        if code == HC_ACTION as i32
            && let Some(shared) = shared()
        {
            // SAFETY: WH_MOUSE_LL lparam is an MSLLHOOKSTRUCT.
            let data = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            let event = LlMouseEvent {
                message: wparam.0 as u32,
                x: data.pt.x,
                y: data.pt.y,
                wheel_delta: (data.mouseData >> 16) as i16,
            };
            let mut st = lock_shared(&shared);
            if let Some(rect) = st.rect {
                decision = decide_wheel_event(rect, &event);
                if decision == WheelDecision::Disarm {
                    st.rect = None;
                }
                tx = st.tx.clone();
                wake = st.wake.clone();
                thread_id = st.thread_id;
                hhook = st.hhook.map(|v| HHOOK(v as *mut core::ffi::c_void));
            }
        }
        let result = unsafe { CallNextHookEx(hhook, code, wparam, lparam) };
        match decision {
            WheelDecision::Forward(notches) => {
                if let Some(tx) = tx {
                    let _ = tx.send(notches);
                }
                // Wake the host pump after publishing so the queued
                // notch drains now, not on the next unrelated message.
                if let Some(wake) = wake {
                    wake();
                }
            }
            WheelDecision::Disarm => {
                if thread_id != 0 {
                    let _ = unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
                }
            }
            WheelDecision::Ignore => {}
        }
        result
    }

    /// Hook thread: create the message queue, install WH_MOUSE_LL,
    /// signal readiness, then pump until WM_QUIT and unhook.
    fn thread_main(shared: Arc<Mutex<SharedState>>, ready: Sender<Result<(), String>>) {
        let mut msg = MSG::default();
        // Create the queue up front so a racing WM_QUIT post cannot miss.
        unsafe {
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        }
        let thread_id = unsafe { GetCurrentThreadId() };
        {
            let mut st = lock_shared(&shared);
            st.thread_id = thread_id;
        }
        let hhook = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(hook_proc), None, 0) } {
            Ok(h) => h,
            Err(e) => {
                let _ = ready.send(Err(e.to_string()));
                clear_shared(&shared);
                return;
            }
        };
        {
            let mut st = lock_shared(&shared);
            st.hhook = Some(hhook.0 as usize);
        }
        let _ = ready.send(Ok(()));
        loop {
            let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if ret.0 == -1 {
                break; // GetMessageW error
            }
            if ret.0 == 0 {
                // WM_QUIT: exit only if still disarmed. A hover re-arm
                // during the exit window sets the rect again; honor it
                // and keep pumping instead of losing that arm.
                if lock_shared(&shared).rect.is_none() {
                    break;
                }
                continue;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let _ = unsafe { UnhookWindowsHookEx(hhook) };
        {
            let mut st = lock_shared(&shared);
            st.hhook = None;
            st.thread_id = 0;
        }
        clear_shared(&shared);
    }

    /// Guard owning one hook thread; see the `TrayWheelHook` contract.
    pub struct HookGuard {
        shared: Arc<Mutex<SharedState>>,
        thread: Option<JoinHandle<()>>,
    }

    impl HookGuard {
        pub fn new(tx: Sender<i32>, wake: super::WheelWakeFn) -> Self {
            Self {
                shared: Arc::new(Mutex::new(SharedState {
                    rect: None,
                    tx: Some(tx),
                    wake: Some(wake),
                    thread_id: 0,
                    hhook: None,
                })),
                thread: None,
            }
        }

        pub fn arm(&mut self, rect: TrayWheelRect) {
            {
                let mut st = lock_shared(&self.shared);
                st.rect = Some(rect);
            }
            if let Some(h) = &self.thread
                && !h.is_finished()
            {
                return; // already installed; rect updated above
            }
            if let Some(h) = self.thread.take() {
                let _ = h.join(); // reap a self-disarmed thread
            }
            publish_shared(&self.shared);
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let shared = self.shared.clone();
            match thread::Builder::new()
                .name("lumos-tray-wheel".to_string())
                .spawn(move || thread_main(shared, ready_tx))
            {
                Ok(h) => self.thread = Some(h),
                Err(e) => {
                    warn!(error = %e, "tray-wheel hook thread spawn failed");
                    return;
                }
            }
            // Bounded wait: arm() runs on the Win32 message-pump thread;
            // on timeout the thread keeps installing async and the rect
            // is already published for its first events.
            match ready_rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    warn!(error = %e, "tray-wheel WH_MOUSE_LL install failed");
                    if let Some(h) = self.thread.take() {
                        let _ = h.join();
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    warn!("tray-wheel hook install still pending after 2s; continuing async");
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    warn!("tray-wheel hook thread exited before install");
                    if let Some(h) = self.thread.take() {
                        let _ = h.join();
                    }
                }
            }
        }

        pub fn disarm(&mut self) {
            let thread_id = {
                let mut st = lock_shared(&self.shared);
                st.rect = None;
                st.thread_id
            };
            if thread_id != 0 {
                let _ = unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
            }
            if let Some(h) = self.thread.take() {
                let _ = h.join();
            }
        }
    }

    impl Drop for HookGuard {
        fn drop(&mut self) {
            self.disarm();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn publish_shared_initializes_slot_and_roundtrips() {
            let state: Arc<Mutex<SharedState>> = Arc::new(Mutex::new(SharedState {
                rect: None,
                tx: None,
                wake: None,
                thread_id: 0,
                hhook: None,
            }));
            publish_shared(&state);
            let seen = shared().expect("published state must be visible to hook proc");
            assert!(Arc::ptr_eq(&seen, &state));
            clear_shared(&state);
            assert!(shared().is_none());
        }

        #[test]
        fn hook_proc_forward_publishes_notch_and_wakes_pump() {
            use std::sync::atomic::{AtomicUsize, Ordering};

            let (tx, rx) = std::sync::mpsc::channel();
            let wakes = Arc::new(AtomicUsize::new(0));
            let wake_count = Arc::clone(&wakes);
            let guard = HookGuard::new(
                tx,
                Arc::new(move || {
                    wake_count.fetch_add(1, Ordering::SeqCst);
                }),
            );
            {
                let mut st = lock_shared(&guard.shared);
                st.rect = Some(TrayWheelRect {
                    left: 10,
                    top: 10,
                    right: 20,
                    bottom: 20,
                });
            }
            publish_shared(&guard.shared);
            let data = windows::Win32::UI::WindowsAndMessaging::MSLLHOOKSTRUCT {
                pt: windows::Win32::Foundation::POINT { x: 15, y: 15 },
                mouseData: 120 << 16,
                ..Default::default()
            };
            // SAFETY: data outlives the call; hook_proc only reads it.
            let _result = unsafe {
                hook_proc(
                    HC_ACTION as i32,
                    WPARAM(super::super::WM_MOUSEWHEEL_MSG as usize),
                    LPARAM(&data as *const _ as isize),
                )
            };
            clear_shared(&guard.shared);
            assert_eq!(rx.recv().expect("notch published"), 1);
            assert_eq!(wakes.load(Ordering::SeqCst), 1, "pump woke after publish");
        }
    }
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
