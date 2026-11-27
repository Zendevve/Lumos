//! Safe enumeration of running desktop applications for the UI App Rules picker.

use std::collections::BTreeSet;

/// Returns a sorted, deduplicated list of `.exe` filenames for visible top-level desktop windows
/// (excluding `lumos.exe` and Windows shell overlay hosts).
pub fn enumerate_running_apps() -> Vec<String> {
    #[cfg(windows)]
    {
        win::enumerate_running_apps()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

pub(crate) fn filter_and_sort_app_names(
    raw_names: impl IntoIterator<Item = String>,
) -> Vec<String> {
    const IGNORED_EXES: &[&str] = &[
        "lumos.exe",
        "TextInputHost.exe",
        "ShellExperienceHost.exe",
        "StartMenuExperienceHost.exe",
        "SearchHost.exe",
        "LockApp.exe",
    ];

    let mut unique: BTreeSet<String> = BTreeSet::new();
    let mut seen_lower: BTreeSet<String> = BTreeSet::new();
    for name in raw_names {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        if IGNORED_EXES
            .iter()
            .any(|ignored| ignored.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if seen_lower.insert(lower) {
            unique.insert(trimmed.to_string());
        }
    }
    unique.into_iter().collect()
}

#[cfg(windows)]
mod win {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM};
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowTextLengthW, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible,
    };
    use windows::core::{BOOL, PWSTR};

    use super::filter_and_sort_app_names;
    use crate::window_watch::{extract_exe_name_from_path, is_ignored_shell_class};

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0.0.is_null() {
                // SAFETY: `self.0` was opened via `OpenProcess`.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn is_window_cloaked(hwnd: HWND) -> bool {
        let mut cloaked: u32 = 0;
        // SAFETY: `cloaked` is a valid 4-byte output buffer.
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        hr.is_ok() && cloaked != 0
    }

    fn query_window_class(hwnd: HWND) -> Option<String> {
        let mut buf = [0u16; 128];
        // SAFETY: `buf` is valid writable UTF-16 storage.
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        if len <= 0 {
            None
        } else {
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        }
    }

    fn query_exe_name(hwnd: HWND) -> Option<String> {
        let mut pid = 0u32;
        // SAFETY: `pid` is valid stack storage.
        let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == 0 {
            return None;
        }
        // SAFETY: Limited read-only query handle wrapped in `HandleGuard`.
        let guard = HandleGuard(
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?,
        );
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `guard.0` is valid and `buf` holds `len` UTF-16 units.
        unsafe {
            QueryFullProcessImageNameW(
                guard.0,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        }
        .ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        extract_exe_name_from_path(&path)
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to `Vec<String>` living for the duration of `EnumWindows`.
        let list = unsafe { &mut *(lparam.0 as *mut Vec<String>) };
        // SAFETY: `hwnd` is supplied by `EnumWindows`.
        let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
        if !visible || is_window_cloaked(hwnd) {
            return BOOL(1);
        }
        // Skip zero-title background helper windows, except minimized app windows still have titles.
        // SAFETY: Safe query of title length.
        let title_len = unsafe { GetWindowTextLengthW(hwnd) };
        let iconic = unsafe { IsIconic(hwnd) }.as_bool();
        if title_len <= 0 && !iconic {
            return BOOL(1);
        }
        if query_window_class(hwnd)
            .as_deref()
            .is_some_and(is_ignored_shell_class)
        {
            return BOOL(1);
        }
        if let Some(exe) = query_exe_name(hwnd) {
            list.push(exe);
        }
        BOOL(1)
    }

    pub fn enumerate_running_apps() -> Vec<String> {
        let mut collected: Vec<String> = Vec::new();
        let lparam = LPARAM((&raw mut collected) as isize);
        // SAFETY: `enum_proc` never panics across FFI and `collected` outlives `EnumWindows`.
        let _ = unsafe { EnumWindows(Some(enum_proc), lparam) };
        filter_and_sort_app_names(collected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_deduplicates_and_excludes_shell_and_lumos() {
        let filtered = filter_and_sort_app_names(vec![
            "Code.exe".to_string(),
            "code.exe".to_string(),
            "lumos.exe".to_string(),
            "TextInputHost.exe".to_string(),
            "Photoshop.exe".to_string(),
            "  ".to_string(),
        ]);
        assert_eq!(
            filtered,
            vec!["Code.exe".to_string(), "Photoshop.exe".to_string()]
        );
    }

    #[cfg(windows)]
    #[test]
    fn enumerate_running_apps_succeeds_without_panicking() {
        let apps = enumerate_running_apps();
        assert!(!apps.iter().any(|a| a.eq_ignore_ascii_case("lumos.exe")));
    }
}
