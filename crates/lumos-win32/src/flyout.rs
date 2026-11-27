//! DPI-scaled taskbar notification-area flyout positioning and Win32 visibility helpers.

/// Logical margin (in DIPs) separating the flyout from screen work-area edges / taskbar.
pub const FLYOUT_ANCHOR_MARGIN_LOGICAL: f32 = 12.0;

/// Edge of the monitor where the Windows taskbar is docked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarEdge {
    Bottom,
    Top,
    Left,
    Right,
}

/// Physical pixel rectangle in virtual-screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRectPx {
    pub fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

/// Computed DPI-aware target geometry for anchoring the flyout near the notification area.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlyoutPlacement {
    /// GPUI-compatible `DisplayId` value (`hmonitor.0 as u64`).
    pub display_id: u64,
    /// Effective monitor scale factor (`dpi / 96.0`), clamped to `[1.0, 4.0]`.
    pub scale_factor: f32,
    pub taskbar_edge: TaskbarEdge,
    pub physical_x: i32,
    pub physical_y: i32,
    pub physical_width: i32,
    pub physical_height: i32,
    pub logical_x: f32,
    pub logical_y: f32,
    pub logical_width: f32,
    pub logical_height: f32,
}

/// Infers which monitor edge hosts the taskbar from `rcMonitor`, `rcWork`, and optional `Shell_TrayWnd` rect.
pub fn detect_taskbar_edge(
    monitor_rect: ScreenRectPx,
    work_rect: ScreenRectPx,
    taskbar_rect: Option<ScreenRectPx>,
) -> TaskbarEdge {
    if work_rect.bottom < monitor_rect.bottom {
        return TaskbarEdge::Bottom;
    }
    if work_rect.top > monitor_rect.top {
        return TaskbarEdge::Top;
    }
    if work_rect.left > monitor_rect.left {
        return TaskbarEdge::Left;
    }
    if work_rect.right < monitor_rect.right {
        return TaskbarEdge::Right;
    }

    // Auto-hide taskbar (`work_rect == monitor_rect`): infer from taskbar HWND bounds if overlapping this monitor.
    if let Some(tb) = taskbar_rect {
        let overlaps_h = tb.right > monitor_rect.left && tb.left < monitor_rect.right;
        let overlaps_v = tb.bottom > monitor_rect.top && tb.top < monitor_rect.bottom;
        if overlaps_h && overlaps_v {
            if tb.width() >= tb.height() {
                let mid_tb_y = i64::from(tb.top) + i64::from(tb.bottom);
                let mid_mon_y = i64::from(monitor_rect.top) + i64::from(monitor_rect.bottom);
                return if mid_tb_y < mid_mon_y {
                    TaskbarEdge::Top
                } else {
                    TaskbarEdge::Bottom
                };
            }
            let mid_tb_x = i64::from(tb.left) + i64::from(tb.right);
            let mid_mon_x = i64::from(monitor_rect.left) + i64::from(monitor_rect.right);
            return if mid_tb_x < mid_mon_x {
                TaskbarEdge::Left
            } else {
                TaskbarEdge::Right
            };
        }
    }

    TaskbarEdge::Bottom
}

/// Display metrics passed into [`compute_flyout_placement`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlyoutMonitorMetrics {
    pub display_id: u64,
    pub monitor_rect: ScreenRectPx,
    pub work_rect: ScreenRectPx,
    pub taskbar_rect: Option<ScreenRectPx>,
    pub scale_factor: f32,
}

/// Pure deterministic placement calculator anchoring a `logical_width × logical_height` flyout
/// inside `work_rect` near the Windows notification area corner, scaled by `scale_factor`.
pub fn compute_flyout_placement(
    metrics: FlyoutMonitorMetrics,
    logical_width: f32,
    logical_height: f32,
    margin_logical: f32,
) -> FlyoutPlacement {
    let display_id = metrics.display_id;
    let monitor_rect = metrics.monitor_rect;
    let work_rect = metrics.work_rect;
    let taskbar_rect = metrics.taskbar_rect;
    let scale_factor = metrics.scale_factor;
    let scale = if scale_factor.is_finite() {
        scale_factor.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let logical_width = logical_width.max(120.0);
    let logical_height = logical_height.max(120.0);
    let margin_logical = margin_logical.max(0.0);

    let phys_w = (logical_width * scale)
        .round()
        .min(work_rect.width().max(120) as f32) as i32;
    let phys_h = (logical_height * scale)
        .round()
        .min(work_rect.height().max(120) as f32) as i32;
    let margin_px = (margin_logical * scale).round() as i32;

    let taskbar_edge = detect_taskbar_edge(monitor_rect, work_rect, taskbar_rect);

    let (raw_x, raw_y) = match taskbar_edge {
        TaskbarEdge::Bottom => (
            work_rect.right - phys_w - margin_px,
            work_rect.bottom - phys_h - margin_px,
        ),
        TaskbarEdge::Top => (
            work_rect.right - phys_w - margin_px,
            work_rect.top + margin_px,
        ),
        TaskbarEdge::Left => (
            work_rect.left + margin_px,
            work_rect.bottom - phys_h - margin_px,
        ),
        TaskbarEdge::Right => (
            work_rect.right - phys_w - margin_px,
            work_rect.bottom - phys_h - margin_px,
        ),
    };

    let min_x = work_rect.left;
    let max_x = (work_rect.right - phys_w).max(min_x);
    let min_y = work_rect.top;
    let max_y = (work_rect.bottom - phys_h).max(min_y);

    let physical_x = raw_x.clamp(min_x, max_x);
    let physical_y = raw_y.clamp(min_y, max_y);

    FlyoutPlacement {
        display_id,
        scale_factor: scale,
        taskbar_edge,
        physical_x,
        physical_y,
        physical_width: phys_w,
        physical_height: phys_h,
        logical_x: physical_x as f32 / scale,
        logical_y: physical_y as f32 / scale,
        logical_width: phys_w as f32 / scale,
        logical_height: phys_h as f32 / scale,
    }
}

/// Resolves the DPI-scaled flyout placement anchored near the active Windows taskbar notification area.
pub fn resolve_tray_flyout_placement(logical_width: f32, logical_height: f32) -> FlyoutPlacement {
    #[cfg(windows)]
    {
        win::resolve_tray_flyout_placement(logical_width, logical_height)
    }
    #[cfg(not(windows))]
    {
        let monitor = ScreenRectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let work = ScreenRectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        compute_flyout_placement(
            FlyoutMonitorMetrics {
                display_id: 0,
                monitor_rect: monitor,
                work_rect: work,
                taskbar_rect: None,
                scale_factor: 1.0,
            },
            logical_width,
            logical_height,
            FLYOUT_ANCHOR_MARGIN_LOGICAL,
        )
    }
}

/// Applies exact physical screen position/size and Windows 11 rounded popup styling to `hwnd_raw`.
pub fn apply_flyout_hwnd_bounds(hwnd_raw: isize, placement: &FlyoutPlacement) {
    #[cfg(windows)]
    {
        win::apply_flyout_hwnd_bounds(hwnd_raw, placement);
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd_raw, placement);
    }
}

/// Repositions, shows, and brings the flyout `HWND` to the foreground.
/// Returns `true` if Windows granted foreground activation (`SetForegroundWindow` succeeded).
pub fn show_and_activate_flyout_hwnd(hwnd_raw: isize, placement: &FlyoutPlacement) -> bool {
    #[cfg(windows)]
    {
        win::show_and_activate_flyout_hwnd(hwnd_raw, placement)
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd_raw, placement);
        false
    }
}

/// Grants foreground activation permission to the `--ui` process (fresh spawn or waking hidden instance).
pub fn allow_ui_foreground_activation(pid: Option<u32>) {
    #[cfg(windows)]
    {
        win::allow_ui_foreground_activation(pid);
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

/// Hides the flyout `HWND` cleanly without destroying the GPUI window during the 15 s grace window.
pub fn hide_flyout_hwnd(hwnd_raw: isize) {
    #[cfg(windows)]
    {
        win::hide_flyout_hwnd(hwnd_raw);
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd_raw;
    }
}

/// Returns `true` if `hwnd_raw` is currently visible (`IsWindowVisible`).
pub fn is_flyout_hwnd_visible(hwnd_raw: isize) -> bool {
    #[cfg(windows)]
    {
        win::is_flyout_hwnd_visible(hwnd_raw)
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd_raw;
        false
    }
}

#[cfg(windows)]
mod win {
    use core::ffi::c_void;

    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::Graphics::Dwm::{
        DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        DwmSetWindowAttribute,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
        MonitorFromPoint, MonitorFromWindow,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, FindWindowW, GA_ROOT, GetAncestor, GetClassNameW,
        GetCursorPos, GetWindowRect, HWND_TOPMOST, IsWindowVisible, SW_HIDE, SW_SHOW,
        SWP_NOACTIVATE, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowPos, ShowWindow,
        USER_DEFAULT_SCREEN_DPI, WindowFromPoint,
    };
    use windows::core::w;

    use super::{
        FLYOUT_ANCHOR_MARGIN_LOGICAL, FlyoutPlacement, ScreenRectPx, compute_flyout_placement,
    };

    fn rect_to_px(r: RECT) -> ScreenRectPx {
        ScreenRectPx {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }

    fn hwnd_from_raw(raw: isize) -> Option<HWND> {
        if raw == 0 {
            None
        } else {
            Some(HWND(raw as *mut c_void))
        }
    }

    fn window_class_name(hwnd: HWND) -> Option<String> {
        let mut buf = [0u16; 128];
        // SAFETY: `buf` is valid UTF-16 stack buffer.
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        if len <= 0 {
            None
        } else {
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        }
    }

    fn is_taskbar_window(hwnd: HWND) -> bool {
        if hwnd.0.is_null() {
            return false;
        }
        // SAFETY: `hwnd` is non-null; `GetAncestor(GA_ROOT)` resolves root shell window safely.
        let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        let target = if root.0.is_null() { hwnd } else { root };
        window_class_name(target).is_some_and(|c| {
            c.eq_ignore_ascii_case("Shell_TrayWnd")
                || c.eq_ignore_ascii_case("Shell_SecondaryTrayWnd")
        })
    }

    fn query_primary_taskbar() -> (Option<HWND>, Option<ScreenRectPx>) {
        // SAFETY: Read-only lookup of Windows primary taskbar class `Shell_TrayWnd`.
        let Ok(tray_hwnd) = (unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }) else {
            return (None, None);
        };
        if tray_hwnd.0.is_null() {
            return (None, None);
        }
        let mut rect = RECT::default();
        // SAFETY: `tray_hwnd` is valid and `rect` is stack storage.
        let rect_opt = if unsafe { GetWindowRect(tray_hwnd, &mut rect) }.is_ok() {
            Some(rect_to_px(rect))
        } else {
            None
        };
        (Some(tray_hwnd), rect_opt)
    }

    fn target_monitor_and_taskbar() -> (HMONITOR, Option<ScreenRectPx>) {
        let (primary_tray, primary_tray_rect) = query_primary_taskbar();

        let mut cursor = POINT::default();
        // SAFETY: `cursor` is stack storage.
        if unsafe { GetCursorPos(&mut cursor) }.is_ok() {
            // SAFETY: `WindowFromPoint` accepts cursor `POINT` by value.
            let under_cursor = unsafe { WindowFromPoint(cursor) };
            if is_taskbar_window(under_cursor) {
                // SAFETY: Returns monitor containing the clicked taskbar.
                let hmon = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
                if !hmon.is_invalid() && !hmon.0.is_null() {
                    // Check root window rect of the taskbar under cursor.
                    // SAFETY: `under_cursor` is valid.
                    let root = unsafe { GetAncestor(under_cursor, GA_ROOT) };
                    let tb_hwnd = if root.0.is_null() { under_cursor } else { root };
                    let mut tb_rect = RECT::default();
                    // SAFETY: `tb_rect` is stack storage.
                    let rect = unsafe { GetWindowRect(tb_hwnd, &mut tb_rect) }
                        .ok()
                        .map(|()| rect_to_px(tb_rect))
                        .or(primary_tray_rect);
                    return (hmon, rect);
                }
            }
        }

        if let Some(tray_hwnd) = primary_tray {
            // SAFETY: `tray_hwnd` was returned by `FindWindowW`.
            let hmon = unsafe { MonitorFromWindow(tray_hwnd, MONITOR_DEFAULTTOPRIMARY) };
            if !hmon.is_invalid() && !hmon.0.is_null() {
                return (hmon, primary_tray_rect);
            }
        }

        // SAFETY: Fallback to primary monitor at origin.
        let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        (hmon, primary_tray_rect)
    }

    pub fn resolve_tray_flyout_placement(
        logical_width: f32,
        logical_height: f32,
    ) -> FlyoutPlacement {
        let (hmon, taskbar_rect) = target_monitor_and_taskbar();
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `mi.cbSize` is initialized to exact `MONITORINFO` byte size.
        let ok = unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool();
        let (monitor_rect, work_rect) = if ok {
            (rect_to_px(mi.rcMonitor), rect_to_px(mi.rcWork))
        } else {
            let fallback = ScreenRectPx {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            };
            (fallback, fallback)
        };

        let mut dpi_x = USER_DEFAULT_SCREEN_DPI;
        let mut dpi_y = USER_DEFAULT_SCREEN_DPI;
        // SAFETY: `dpi_x` and `dpi_y` are valid output pointers for `GetDpiForMonitor`.
        let scale_factor =
            if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
                && dpi_x > 0
            {
                dpi_x as f32 / USER_DEFAULT_SCREEN_DPI as f32
            } else {
                1.0
            };

        compute_flyout_placement(
            super::FlyoutMonitorMetrics {
                display_id: hmon.0 as u64,
                monitor_rect,
                work_rect,
                taskbar_rect,
                scale_factor,
            },
            logical_width,
            logical_height,
            FLYOUT_ANCHOR_MARGIN_LOGICAL,
        )
    }

    pub fn apply_flyout_hwnd_bounds(hwnd_raw: isize, placement: &FlyoutPlacement) {
        let Some(hwnd) = hwnd_from_raw(hwnd_raw) else {
            return;
        };

        let corner_pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        // SAFETY: `corner_pref` is valid stack storage; safely ignored on pre-Win11 builds.
        let _ = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&raw const corner_pref).cast(),
                std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            )
        };

        // Call `SetWindowPos` twice: if the first call crosses onto a monitor with a different DPI,
        // Windows sends `WM_DPICHANGED` synchronously and GPUI resizes to Windows' suggested RECT;
        // the second call enforces our exact target physical size and corner anchor on the new DPI.
        for _ in 0..2 {
            // SAFETY: `hwnd` is a valid window owned by this thread; `HWND_TOPMOST` keeps flyout above taskbar.
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    placement.physical_x,
                    placement.physical_y,
                    placement.physical_width,
                    placement.physical_height,
                    SWP_NOACTIVATE,
                )
            };
        }
    }

    pub fn show_and_activate_flyout_hwnd(hwnd_raw: isize, placement: &FlyoutPlacement) -> bool {
        let Some(hwnd) = hwnd_from_raw(hwnd_raw) else {
            return false;
        };
        apply_flyout_hwnd_bounds(hwnd_raw, placement);
        // SAFETY: `hwnd` is valid on this UI thread.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                placement.physical_x,
                placement.physical_y,
                placement.physical_width,
                placement.physical_height,
                SWP_SHOWWINDOW,
            );
            let _ = ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd).as_bool()
        }
    }

    pub fn allow_ui_foreground_activation(pid: Option<u32>) {
        let target = pid.unwrap_or(ASFW_ANY);
        // SAFETY: Best-effort Win32 hint letting `--ui` acquire foreground focus on tray launch/wake.
        unsafe {
            let _ = AllowSetForegroundWindow(target);
        }
    }

    pub fn hide_flyout_hwnd(hwnd_raw: isize) {
        let Some(hwnd) = hwnd_from_raw(hwnd_raw) else {
            return;
        };
        // SAFETY: `hwnd` is valid on this UI thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }

    pub fn is_flyout_hwnd_visible(hwnd_raw: isize) -> bool {
        let Some(hwnd) = hwnd_from_raw(hwnd_raw) else {
            return false;
        };
        // SAFETY: `IsWindowVisible` is read-only and safe for valid HWND.
        unsafe { IsWindowVisible(hwnd) }.as_bool()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_scales_and_anchors_across_dpi_and_taskbar_edges() {
        // 1. Standard 1920x1080 @ 100% DPI with bottom taskbar (48px)
        let mon = ScreenRectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let work_bottom = ScreenRectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        let p1 = compute_flyout_placement(
            FlyoutMonitorMetrics {
                display_id: 1,
                monitor_rect: mon,
                work_rect: work_bottom,
                taskbar_rect: None,
                scale_factor: 1.0,
            },
            360.0,
            440.0,
            12.0,
        );
        assert_eq!(p1.taskbar_edge, TaskbarEdge::Bottom);
        assert_eq!(p1.physical_width, 360);
        assert_eq!(p1.physical_height, 440);
        assert_eq!(p1.physical_x, 1920 - 360 - 12);
        assert_eq!(p1.physical_y, 1032 - 440 - 12);

        // 2. 4K monitor @ 150% DPI (144 DPI)
        let mon_4k = ScreenRectPx {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        };
        let work_4k = ScreenRectPx {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2088,
        };
        let p150 = compute_flyout_placement(
            FlyoutMonitorMetrics {
                display_id: 2,
                monitor_rect: mon_4k,
                work_rect: work_4k,
                taskbar_rect: None,
                scale_factor: 1.5,
            },
            360.0,
            440.0,
            12.0,
        );
        assert_eq!(p150.physical_width, 540);
        assert_eq!(p150.physical_height, 660);
        assert_eq!(p150.physical_x, 3840 - 540 - 18);
        assert_eq!(p150.physical_y, 2088 - 660 - 18);
        assert!((p150.logical_width - 360.0).abs() < 1e-3);

        // 3. Top taskbar on secondary monitor with negative coordinates @ 125% DPI
        let mon_sec = ScreenRectPx {
            left: -2560,
            top: 0,
            right: 0,
            bottom: 1440,
        };
        let work_top = ScreenRectPx {
            left: -2560,
            top: 60,
            right: 0,
            bottom: 1440,
        };
        let p_top = compute_flyout_placement(
            FlyoutMonitorMetrics {
                display_id: 3,
                monitor_rect: mon_sec,
                work_rect: work_top,
                taskbar_rect: None,
                scale_factor: 1.25,
            },
            360.0,
            440.0,
            12.0,
        );
        assert_eq!(p_top.taskbar_edge, TaskbarEdge::Top);
        assert_eq!(p_top.physical_width, 450);
        assert_eq!(p_top.physical_height, 550);
        assert_eq!(p_top.physical_x, -450 - 15);
        assert_eq!(p_top.physical_y, 60 + 15);

        // 4. Left taskbar
        let work_left = ScreenRectPx {
            left: 72,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let p_left = compute_flyout_placement(
            FlyoutMonitorMetrics {
                display_id: 4,
                monitor_rect: mon,
                work_rect: work_left,
                taskbar_rect: None,
                scale_factor: 1.0,
            },
            360.0,
            440.0,
            12.0,
        );
        assert_eq!(p_left.taskbar_edge, TaskbarEdge::Left);
        assert_eq!(p_left.physical_x, 72 + 12);
        assert_eq!(p_left.physical_y, 1080 - 440 - 12);

        // 5. Auto-hide taskbar at top (`work == mon`, taskbar rect at top)
        let tb_top = ScreenRectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 2,
        };
        assert_eq!(
            detect_taskbar_edge(mon, mon, Some(tb_top)),
            TaskbarEdge::Top
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_tray_placement_returns_valid_non_zero_bounds() {
        let p = resolve_tray_flyout_placement(360.0, 440.0);
        assert!(p.scale_factor >= 1.0 && p.scale_factor <= 4.0);
        assert!(p.physical_width >= 360);
        assert!(p.physical_height >= 440);
    }
}
