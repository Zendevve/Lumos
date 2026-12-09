//! Transient OSD Toast: a layered, click-through Win32 window showing
//! the result of a hotkey action. Created lazily on the message-pump
//! thread; GDI-rendered text only (no GPUI/DirectX in the daemon).

#[cfg(windows)]
pub use win::OsdToast;

#[cfg(not(windows))]
pub struct OsdToast;

#[cfg(not(windows))]
impl OsdToast {
    pub fn new() -> Result<Self, crate::Win32Error> {
        Err(crate::Win32Error::Platform(
            "OSD Toast is only supported on Windows".to_string(),
        ))
    }

    pub fn show(&mut self, _text: &str) {}

    pub fn reduced_motion(&self) -> bool {
        false
    }
}

/// How long the toast stays at full alpha once fade-in completes.
/// Unchanged by the #22 retiming (muscle-memory timing).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const TOAST_HOLD_MS: u32 = 1600;

/// Fade-in pacing: three 40 ms intervals take the stepped alpha
/// 64 -> 128 -> 192 -> 255, reaching full alpha ~120 ms after show.
#[cfg_attr(not(windows), allow(dead_code))]
const TOAST_FADE_IN_STEP_MS: u32 = 40;
#[cfg_attr(not(windows), allow(dead_code))]
const TOAST_FADE_IN_ALPHAS: [u8; 4] = [64, 128, 192, 255];

/// Fade-out pacing: three visible 50 ms steps (180 -> 120 -> 60) then
/// the hide step, reaching hidden ~150 ms after the hold expires.
#[cfg_attr(not(windows), allow(dead_code))]
const TOAST_FADE_OUT_STEP_MS: u32 = 50;
#[cfg_attr(not(windows), allow(dead_code))]
const TOAST_FADE_OUT_ALPHAS: [u8; 4] = [180, 120, 60, 0];

/// One sequenced toast step: layered-window alpha to apply now, the
/// delay after which the next timer tick is due (`None` when done),
/// and whether the window should hide instead of staying visible.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ToastTimerStep {
    pub(crate) alpha: u8,
    pub(crate) next_delay_ms: Option<u32>,
    pub(crate) hide: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ToastPhase {
    FadingIn,
    Holding,
    FadingOut,
    #[default]
    Done,
}

/// Pure fade-in -> hold -> fade-out sequencing for the OSD Toast
/// (#22). `start` is called on every `show` (including retriggers, so
/// a retrigger during fade-in, hold, or fade-out resets cleanly with
/// no stuck alpha); `on_timer` advances one timer tick. Reduced
/// Motion skips fade-in entirely (full alpha immediately) and hides
/// immediately after the hold — no fade-out steps — collapsing every
/// Phase-4 duration to instant (spec #18 / ADR-0008).
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Default)]
pub(crate) struct ToastSequencer {
    phase: ToastPhase,
    index: usize,
    reduced_motion: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl ToastSequencer {
    pub(crate) fn start(&mut self, reduced_motion: bool) -> ToastTimerStep {
        self.index = 0;
        self.reduced_motion = reduced_motion;
        if reduced_motion {
            self.phase = ToastPhase::Holding;
            ToastTimerStep {
                alpha: 255,
                next_delay_ms: Some(TOAST_HOLD_MS),
                hide: false,
            }
        } else {
            self.phase = ToastPhase::FadingIn;
            ToastTimerStep {
                alpha: TOAST_FADE_IN_ALPHAS[0],
                next_delay_ms: Some(TOAST_FADE_IN_STEP_MS),
                hide: false,
            }
        }
    }

    pub(crate) fn on_timer(&mut self) -> ToastTimerStep {
        match self.phase {
            ToastPhase::FadingIn => {
                self.index = self.index.saturating_add(1);
                let alpha = TOAST_FADE_IN_ALPHAS[self.index];
                if alpha == 255 {
                    self.phase = ToastPhase::Holding;
                    self.index = 0;
                    ToastTimerStep {
                        alpha,
                        next_delay_ms: Some(TOAST_HOLD_MS),
                        hide: false,
                    }
                } else {
                    ToastTimerStep {
                        alpha,
                        next_delay_ms: Some(TOAST_FADE_IN_STEP_MS),
                        hide: false,
                    }
                }
            }
            ToastPhase::Holding => {
                if self.reduced_motion {
                    self.phase = ToastPhase::Done;
                    self.index = 0;
                    ToastTimerStep {
                        alpha: 0,
                        next_delay_ms: None,
                        hide: true,
                    }
                } else {
                    self.phase = ToastPhase::FadingOut;
                    self.index = 0;
                    ToastTimerStep {
                        alpha: TOAST_FADE_OUT_ALPHAS[0],
                        next_delay_ms: Some(TOAST_FADE_OUT_STEP_MS),
                        hide: false,
                    }
                }
            }
            ToastPhase::FadingOut => {
                self.index = self.index.saturating_add(1);
                let alpha = TOAST_FADE_OUT_ALPHAS[self.index];
                if alpha == 0 {
                    self.phase = ToastPhase::Done;
                    ToastTimerStep {
                        alpha,
                        next_delay_ms: None,
                        hide: true,
                    }
                } else {
                    ToastTimerStep {
                        alpha,
                        next_delay_ms: Some(TOAST_FADE_OUT_STEP_MS),
                        hide: false,
                    }
                }
            }
            ToastPhase::Done => ToastTimerStep {
                alpha: 0,
                next_delay_ms: None,
                hide: true,
            },
        }
    }
}

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::OnceLock;

    use windows::Win32::Foundation::{
        COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT,
        WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
        CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DeleteDC, DeleteObject, EndPaint,
        FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY, GetDC, GetTextExtentPoint32W,
        HDC, HGDIOBJ, InvalidateRect, PAINTSTRUCT, PS_SOLID, ReleaseDC, RoundRect, SRCCOPY,
        SelectObject, SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, HMENU, HWND_TOPMOST,
        KillTimer, LWA_ALPHA, RegisterClassW, SWP_NOACTIVATE, SWP_SHOWWINDOW,
        SYSTEM_PARAMETERS_INFO_ACTION, SetLayeredWindowAttributes, SetTimer, SetWindowPos,
        ShowWindow, SystemParametersInfoW, WM_DESTROY, WM_PAINT, WM_TIMER, WNDCLASSW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        WS_POPUP,
    };
    use windows::core::PCWSTR;

    use crate::Win32Error;

    const WINDOW_CLASS_NAME: &str = "LumosOsdToastWindow";
    const TOAST_TIMER_ID: usize = 1;
    // PRD palette: canvas #0B0B0D, accent amber #F5A623 (COLORREF 0x00BBGGRR).
    const COLOR_BG: u32 = 0x000D0B0B;
    const COLOR_ACCENT: u32 = 0x0023A6F5;

    static CLASS_INIT: OnceLock<Result<(), String>> = OnceLock::new();
    static FONT_FACE: OnceLock<Vec<u16>> = OnceLock::new();

    thread_local! {
        static STATE: RefCell<OsdState> = RefCell::new(OsdState::default());
    }

    #[derive(Default)]
    struct OsdState {
        text: String,
        sequencer: super::ToastSequencer,
    }

    /// Layered click-through toast window. Must be created, shown, and
    /// dropped on the Win32 message-pump thread that owns its HWND.
    pub struct OsdToast {
        hwnd: HWND,
        reduced_motion: bool,
    }

    impl OsdToast {
        pub fn new() -> Result<Self, Win32Error> {
            let hinstance = module_instance()?;
            register_class(hinstance)?;
            let class_name = to_wide_null(WINDOW_CLASS_NAME);
            // SAFETY: class registered above; window starts hidden and is
            // only shown from `show` on the owning pump thread.
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_LAYERED
                        | WS_EX_TOPMOST
                        | WS_EX_NOACTIVATE
                        | WS_EX_TRANSPARENT
                        | WS_EX_TOOLWINDOW,
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR::null(),
                    WS_POPUP,
                    0,
                    0,
                    10,
                    10,
                    None,
                    Some(HMENU::default()),
                    Some(hinstance),
                    None,
                )
            }
            .map_err(|e| Win32Error::Platform(format!("CreateWindowExW(OSD toast) failed: {e}")))?;
            if hwnd.is_invalid() || hwnd.0.is_null() {
                return Err(Win32Error::Platform(
                    "CreateWindowExW(OSD toast) returned null HWND".to_string(),
                ));
            }
            // The daemon process reads the OS setting itself at construction
            // (no IPC; ADR-0008). The OSD fade retiming consumes this flag.
            let reduced_motion = crate::motion::reduced_motion_enabled();
            Ok(Self {
                hwnd,
                reduced_motion,
            })
        }

        /// Whether the user disabled Windows client-area animations when
        /// this toast was constructed.
        pub fn reduced_motion(&self) -> bool {
            self.reduced_motion
        }

        pub fn show(&mut self, text: &str) {
            // `start` resets the sequencer from any phase, so a retrigger
            // during fade-in, hold, or fade-out restarts cleanly: the old
            // timer is killed below before the new one is set, and the
            // alpha restarts at the fade-in first step (or full alpha
            // under Reduced Motion) instead of sticking at a stale step.
            let step = STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.text = text.to_string();
                st.sequencer.start(self.reduced_motion)
            });
            let wide = to_wide_null(text);
            let text_len = wide.len().saturating_sub(1);
            let text_w = measure_text_width(&wide[..text_len]);
            let width = (text_w + 56).max(120);
            let height: i32 = 38;
            let (x, y) = toast_position(width, height);
            // SAFETY: `self.hwnd` is a live window owned by this thread.
            unsafe {
                let _ = SetLayeredWindowAttributes(self.hwnd, COLORREF(0), step.alpha, LWA_ALPHA);
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = InvalidateRect(Some(self.hwnd), None, true);
                let _ = KillTimer(Some(self.hwnd), TOAST_TIMER_ID);
                if let Some(delay) = step.next_delay_ms {
                    let _ = SetTimer(Some(self.hwnd), TOAST_TIMER_ID, delay, None);
                }
            }
        }
    }

    impl Drop for OsdToast {
        fn drop(&mut self) {
            if !self.hwnd.is_invalid() && !self.hwnd.0.is_null() {
                // SAFETY: destroying our own window on its owning thread.
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TOAST_TIMER_ID);
                    let _ = DestroyWindow(self.hwnd);
                }
                self.hwnd = HWND::default();
            }
        }
    }

    fn register_class(hinstance: HINSTANCE) -> Result<(), Win32Error> {
        let res = CLASS_INIT.get_or_init(|| {
            let class_w = to_wide_null(WINDOW_CLASS_NAME);
            let wnd_class = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinstance,
                lpszClassName: PCWSTR(class_w.as_ptr()),
                ..Default::default()
            };
            // SAFETY: `wnd_class` and `class_w` remain valid for the call.
            let atom = unsafe { RegisterClassW(&wnd_class) };
            if atom == 0 {
                // SAFETY: safe read of the thread-local Win32 error code.
                let err = unsafe { GetLastError() };
                if err != ERROR_CLASS_ALREADY_EXISTS {
                    return Err(format!(
                        "RegisterClassW(OSD toast) failed (last_error={})",
                        err.0
                    ));
                }
            }
            Ok(())
        });
        res.clone().map_err(Win32Error::Platform)
    }

    fn module_instance() -> Result<HINSTANCE, Win32Error> {
        // SAFETY: queries the current process module handle (NULL name).
        let hmodule = unsafe { GetModuleHandleW(PCWSTR::null()) }
            .map_err(|e| Win32Error::Platform(format!("GetModuleHandleW failed: {e}")))?;
        Ok(HINSTANCE(hmodule.0))
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn font_face() -> &'static [u16] {
        FONT_FACE.get_or_init(|| to_wide_null("Segoe UI"))
    }

    fn measure_text_width(text: &[u16]) -> i32 {
        if text.is_empty() {
            return 0;
        }
        // SAFETY: `text` is valid UTF-16 for the call duration.
        unsafe {
            let dc = GetDC(None);
            if dc.is_invalid() {
                return 0;
            }
            let font = toast_font();
            let prev = SelectObject(dc, gdiobj(font.0));
            let mut size = windows::Win32::Foundation::SIZE::default();
            let ok = GetTextExtentPoint32W(dc, text, &mut size as *mut _);
            if !prev.is_invalid() {
                let _ = SelectObject(dc, prev);
            }
            let _ = DeleteObject(gdiobj(font.0));
            let _ = ReleaseDC(None, dc);
            if ok.as_bool() { size.cx } else { 0 }
        }
    }

    fn toast_font() -> windows::Win32::Graphics::Gdi::HFONT {
        // SAFETY: static face-name string; the caller owns/destroys the handle.
        unsafe {
            CreateFontW(
                -15,
                0,
                0,
                0,
                600,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                FONT_OUTPUT_PRECISION(0),
                FONT_CLIP_PRECISION(0),
                FONT_QUALITY(0),
                u32::from(DEFAULT_PITCH.0),
                PCWSTR(font_face().as_ptr()),
            )
        }
    }

    fn gdiobj(ptr: *mut core::ffi::c_void) -> HGDIOBJ {
        HGDIOBJ(ptr)
    }

    fn toast_position(width: i32, height: i32) -> (i32, i32) {
        let mut work = RECT::default();
        // SAFETY: `work` is valid storage for the work-area rect.
        unsafe {
            let _ = SystemParametersInfoW(
                SYSTEM_PARAMETERS_INFO_ACTION(48), // SPI_GETWORKAREA
                0,
                Some(&mut work as *mut RECT as *mut core::ffi::c_void),
                Default::default(),
            );
        }
        if work.right <= work.left || work.bottom <= work.top {
            return (0, 0);
        }
        let x = work.left + (work.right - work.left - width).max(0) / 2;
        let y = work.bottom - height - 24;
        (x, y)
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_PAINT => {
                paint(hwnd);
                LRESULT(0)
            }
            WM_TIMER => {
                if wparam.0 == TOAST_TIMER_ID {
                    on_timer(hwnd);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                // SAFETY: killing our own timer on the owning thread.
                unsafe {
                    let _ = KillTimer(Some(hwnd), TOAST_TIMER_ID);
                }
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn on_timer(hwnd: HWND) {
        let step = STATE.with(|s| s.borrow_mut().sequencer.on_timer());
        // SAFETY: `hwnd` is our live layered window.
        unsafe {
            if step.hide {
                let _ = KillTimer(Some(hwnd), TOAST_TIMER_ID);
                let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_HIDE);
            } else {
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), step.alpha, LWA_ALPHA);
                match step.next_delay_ms {
                    Some(delay) => {
                        let _ = SetTimer(Some(hwnd), TOAST_TIMER_ID, delay, None);
                    }
                    None => {
                        let _ = KillTimer(Some(hwnd), TOAST_TIMER_ID);
                        let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_HIDE);
                    }
                }
            }
        }
    }

    fn paint(hwnd: HWND) {
        // SAFETY: `hwnd` is a live window; all GDI objects are released below.
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps as *mut PAINTSTRUCT);
            let mut rect = RECT::default();
            if GetClientRect(hwnd, &mut rect as *mut RECT).is_err() || rect.right <= rect.left {
                let _ = EndPaint(hwnd, &ps);
                return;
            }
            let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
            let mem: HDC = CreateCompatibleDC(Some(hdc));
            let bitmap = CreateCompatibleBitmap(hdc, w, h);
            let prev_bmp = SelectObject(mem, gdiobj(bitmap.0));

            let brush = CreateSolidBrush(COLORREF(COLOR_BG));
            let pen = CreatePen(PS_SOLID, 1, COLORREF(COLOR_BG));
            let prev_brush = SelectObject(mem, gdiobj(brush.0));
            let prev_pen = SelectObject(mem, gdiobj(pen.0));
            let _ = RoundRect(mem, 0, 0, w, h, 16, 16);
            if !prev_brush.is_invalid() {
                let _ = SelectObject(mem, prev_brush);
            }
            if !prev_pen.is_invalid() {
                let _ = SelectObject(mem, prev_pen);
            }
            let _ = DeleteObject(gdiobj(brush.0));
            let _ = DeleteObject(gdiobj(pen.0));

            let text = STATE.with(|s| s.borrow().text.clone());
            if !text.is_empty() {
                let wide = to_wide_null(&text);
                let visible = &wide[..wide.len().saturating_sub(1)];
                let font = toast_font();
                let prev_font = SelectObject(mem, gdiobj(font.0));
                let _ = SetBkMode(mem, TRANSPARENT);
                let _ = SetTextColor(mem, COLORREF(COLOR_ACCENT));
                let mut size = windows::Win32::Foundation::SIZE::default();
                let _ = GetTextExtentPoint32W(mem, visible, &mut size as *mut _);
                let tx = ((w - size.cx) / 2).max(0);
                let ty = ((h - 15) / 2).max(0);
                let _ = TextOutW(mem, tx, ty, visible);
                if !prev_font.is_invalid() {
                    let _ = SelectObject(mem, prev_font);
                }
                let _ = DeleteObject(gdiobj(font.0));
            }

            let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
            if !prev_bmp.is_invalid() {
                let _ = SelectObject(mem, prev_bmp);
            }
            let _ = DeleteObject(gdiobj(bitmap.0));
            let _ = DeleteDC(mem);
            let _ = EndPaint(hwnd, &ps);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ToastSequencer, ToastTimerStep};

    fn step(alpha: u8, next_delay_ms: Option<u32>) -> ToastTimerStep {
        ToastTimerStep {
            alpha,
            next_delay_ms,
            hide: alpha == 0,
        }
    }

    /// Drives a fresh (non-reduced) sequencer through fade-in; returns
    /// every step from `start` until full alpha is reached.
    fn fade_in_steps(seq: &mut ToastSequencer) -> Vec<ToastTimerStep> {
        let mut steps = vec![seq.start(false)];
        while steps.last().expect("one step").alpha != 255 {
            steps.push(seq.on_timer());
        }
        steps
    }

    #[test]
    fn fade_in_rises_monotonically_to_full_alpha_in_about_120ms_then_holds_1600ms() {
        let mut seq = ToastSequencer::default();
        let steps = fade_in_steps(&mut seq);
        assert_eq!(
            steps,
            vec![
                step(64, Some(40)),
                step(128, Some(40)),
                step(192, Some(40)),
                step(255, Some(1600)),
            ]
        );
        assert!(steps.windows(2).all(|w| w[1].alpha > w[0].alpha));
        // Time from show until full alpha: sum of delays before the 255 step.
        let time_to_full: u32 = steps[..steps.len() - 1]
            .iter()
            .filter_map(|s| s.next_delay_ms)
            .sum();
        assert_eq!(time_to_full, 120);
    }

    #[test]
    fn fade_out_follows_hold_over_about_150ms_and_hides() {
        let mut seq = ToastSequencer::default();
        let _ = fade_in_steps(&mut seq);
        let out = vec![
            seq.on_timer(),
            seq.on_timer(),
            seq.on_timer(),
            seq.on_timer(),
        ];
        assert_eq!(
            out,
            vec![
                step(180, Some(50)),
                step(120, Some(50)),
                step(60, Some(50)),
                step(0, None),
            ]
        );
        assert!(out.windows(2).all(|w| w[1].alpha < w[0].alpha));
        // From the first fade-out step until the hide step: sum of the
        // delays of the visible fade-out steps.
        let fade_out_span: u32 = out[..3].iter().filter_map(|s| s.next_delay_ms).sum();
        assert_eq!(fade_out_span, 150);
        for s in &out[..3] {
            assert!(!s.hide);
        }
        assert!(out[3].hide);
    }

    #[test]
    fn reduced_motion_starts_at_full_alpha_and_hides_immediately_after_hold() {
        let mut seq = ToastSequencer::default();
        assert_eq!(seq.start(true), step(255, Some(1600)));
        // Reduced Motion collapses every Phase-4 duration to instant
        // (spec #18 / ADR-0008): no fade-out steps after the hold.
        assert_eq!(seq.on_timer(), step(0, None));
    }

    #[test]
    fn retrigger_during_fade_in_resets_cleanly_to_new_fade_in() {
        let mut seq = ToastSequencer::default();
        assert_eq!(seq.start(false), step(64, Some(40)));
        assert_eq!(seq.on_timer(), step(128, Some(40)));
        // Retrigger with new text mid-fade-in: back to the first step,
        // then monotonically to full alpha again (no stuck alpha).
        assert_eq!(seq.start(false), step(64, Some(40)));
        assert_eq!(seq.on_timer(), step(128, Some(40)));
        assert_eq!(seq.on_timer(), step(192, Some(40)));
        assert_eq!(seq.on_timer(), step(255, Some(1600)));
    }

    #[test]
    fn retrigger_during_hold_resets_cleanly_to_new_fade_in() {
        let mut seq = ToastSequencer::default();
        let _ = fade_in_steps(&mut seq);
        assert_eq!(seq.start(false), step(64, Some(40)));
        let steps = {
            let mut v = Vec::new();
            while v.last().is_none_or(|s: &ToastTimerStep| s.alpha != 255) {
                v.push(seq.on_timer());
            }
            v
        };
        assert_eq!(
            steps,
            vec![
                step(128, Some(40)),
                step(192, Some(40)),
                step(255, Some(1600)),
            ]
        );
    }

    #[test]
    fn retrigger_during_fade_out_resets_cleanly() {
        let mut seq = ToastSequencer::default();
        let _ = fade_in_steps(&mut seq);
        assert_eq!(seq.on_timer(), step(180, Some(50)));
        assert_eq!(seq.start(false), step(64, Some(40)));
        assert_eq!(seq.on_timer(), step(128, Some(40)));
    }
}
