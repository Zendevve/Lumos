//! Windows `GdiIcmGammaRange` registry reader and elevated `--unlock-gamma` helper.

use serde::{Deserialize, Serialize};

use crate::DisplayError;

/// Registry subkey under `HKEY_LOCAL_MACHINE` controlling Windows GDI gamma limits.
pub const ICM_REGISTRY_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ICM";
/// DWORD value name read by `win32k` at boot to permit full `0..=65535` gamma LUT ramps.
pub const GDI_ICM_GAMMA_RANGE_VALUE: &str = "GdiIcmGammaRange";
/// Value required for full 256-step extended GDI gamma range (`< 0.502` channel scale).
pub const EXTENDED_GAMMA_RANGE_VALUE: u32 = 256;

/// Status of `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ICM\GdiIcmGammaRange`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GammaRangeStatus {
    Unlocked,
    Locked { current_value: Option<u32> },
}

impl GammaRangeStatus {
    pub fn is_unlocked(self) -> bool {
        matches!(self, Self::Unlocked)
    }
}

/// Result of attempting to unlock `GdiIcmGammaRange = 256`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlockOutcome {
    AlreadyUnlocked,
    UnlockedDirect { reboot_required: bool },
    UnlockedElevated { reboot_required: bool },
}

/// Reads the current Windows `GdiIcmGammaRange` registry status.
pub fn read_gdi_icm_gamma_range_status() -> GammaRangeStatus {
    #[cfg(windows)]
    {
        win::read_icm_gamma_range()
    }
    #[cfg(not(windows))]
    {
        GammaRangeStatus::Locked {
            current_value: None,
        }
    }
}

/// Returns `true` if `GdiIcmGammaRange` is currently set to `256`.
pub fn is_extended_gamma_unlocked() -> bool {
    read_gdi_icm_gamma_range_status().is_unlocked()
}

/// Writes `GdiIcmGammaRange = 256` under `HKLM\...\ICM`, requesting UAC elevation via
/// `ShellExecuteExW("runas")` when run from an unelevated process.
pub fn unlock_extended_gamma_range(
    already_elevated_attempt: bool,
) -> Result<UnlockOutcome, DisplayError> {
    #[cfg(windows)]
    {
        win::unlock_icm_gamma_range(already_elevated_attempt)
    }
    #[cfg(not(windows))]
    {
        let _ = already_elevated_attempt;
        Err(DisplayError::Unsupported(
            "GdiIcmGammaRange unlock is only supported on Windows".to_string(),
        ))
    }
}

/// Launches an elevated copy of the current executable with `params` via `ShellExecuteExW("runas")`.
#[cfg(windows)]
pub(crate) fn elevate_self(params: &str) -> Result<(), DisplayError> {
    win::elevate_and_apply(params)
}

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    use tracing::{info, warn};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS,
        HANDLE, HWND, WAIT_OBJECT_0, WIN32_ERROR,
    };
    use windows::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_DWORD,
        REG_OPTION_NON_VOLATILE, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegOpenKeyExW,
        RegQueryValueExW, RegSetValueExW,
    };
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::PCWSTR;

    use super::{
        EXTENDED_GAMMA_RANGE_VALUE, GDI_ICM_GAMMA_RANGE_VALUE, GammaRangeStatus,
        ICM_REGISTRY_SUBKEY, UnlockOutcome,
    };
    use crate::DisplayError;

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` was opened/created via RegOpenKeyExW/RegCreateKeyExW.
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0.0.is_null() {
                // SAFETY: `self.0` is a valid process handle owned by this guard.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub fn read_icm_gamma_range() -> GammaRangeStatus {
        match read_dword_value(
            HKEY_LOCAL_MACHINE,
            ICM_REGISTRY_SUBKEY,
            GDI_ICM_GAMMA_RANGE_VALUE,
        ) {
            Ok(Some(EXTENDED_GAMMA_RANGE_VALUE)) => GammaRangeStatus::Unlocked,
            Ok(current_value) => GammaRangeStatus::Locked { current_value },
            Err(err) => {
                warn!(error = %err, "Failed to query GdiIcmGammaRange registry value");
                GammaRangeStatus::Locked {
                    current_value: None,
                }
            }
        }
    }

    pub fn unlock_icm_gamma_range(
        already_elevated_attempt: bool,
    ) -> Result<UnlockOutcome, DisplayError> {
        if read_icm_gamma_range().is_unlocked() {
            return Ok(UnlockOutcome::AlreadyUnlocked);
        }

        match write_dword_value(
            HKEY_LOCAL_MACHINE,
            ICM_REGISTRY_SUBKEY,
            GDI_ICM_GAMMA_RANGE_VALUE,
            EXTENDED_GAMMA_RANGE_VALUE,
        ) {
            Ok(()) => {
                info!("Set HKLM\\...\\ICM\\GdiIcmGammaRange = 256");
                Ok(UnlockOutcome::UnlockedDirect {
                    reboot_required: true,
                })
            }
            Err(WriteRegistryError::Win32(err)) if err == ERROR_ACCESS_DENIED => {
                if already_elevated_attempt {
                    return Err(DisplayError::BackendFailure(
                        "access denied writing GdiIcmGammaRange even in elevated mode".to_string(),
                    ));
                }
                elevate_and_apply("--unlock-gamma --unlock-gamma-elevated")?;
                if read_icm_gamma_range().is_unlocked() {
                    Ok(UnlockOutcome::UnlockedElevated {
                        reboot_required: true,
                    })
                } else {
                    Err(DisplayError::BackendFailure(
                        "elevated helper completed but GdiIcmGammaRange is still not 256"
                            .to_string(),
                    ))
                }
            }
            Err(err) => Err(DisplayError::BackendFailure(err.to_string())),
        }
    }

    pub(super) fn elevate_and_apply(params: &str) -> Result<(), DisplayError> {
        let exe = std::env::current_exe().map_err(|e| {
            DisplayError::BackendFailure(format!("failed to resolve current executable path: {e}"))
        })?;
        let exe_w: Vec<u16> = exe
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let verb_w = to_wide_null("runas");
        let params_w = to_wide_null(params);

        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            hwnd: HWND::default(),
            lpVerb: PCWSTR(verb_w.as_ptr()),
            lpFile: PCWSTR(exe_w.as_ptr()),
            lpParameters: PCWSTR(params_w.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };

        // SAFETY: All wide buffers outlive `ShellExecuteExW`; `cbSize` matches struct size.
        if let Err(err) = unsafe { ShellExecuteExW(&mut sei) } {
            let code = err.code().0 as u32;
            if code == (0x8007_0000 | ERROR_CANCELLED.0) || code == ERROR_CANCELLED.0 {
                return Err(DisplayError::BackendFailure(
                    "UAC elevation was cancelled by the user".to_string(),
                ));
            }
            return Err(DisplayError::BackendFailure(format!(
                "ShellExecuteExW elevation failed: {err}"
            )));
        }

        let proc_guard = HandleGuard(sei.hProcess);
        if proc_guard.0.is_invalid() || proc_guard.0.0.is_null() {
            return Err(DisplayError::BackendFailure(
                "ShellExecuteExW did not return a child process handle".to_string(),
            ));
        }

        // SAFETY: `proc_guard.0` is a valid process handle from `SEE_MASK_NOCLOSEPROCESS`.
        let wait_res = unsafe { WaitForSingleObject(proc_guard.0, INFINITE) };
        if wait_res != WAIT_OBJECT_0 {
            return Err(DisplayError::BackendFailure(format!(
                "waiting for elevated helper failed with status {}",
                wait_res.0
            )));
        }

        let mut exit_code = 1u32;
        // SAFETY: `proc_guard.0` has completed and `exit_code` is valid writable storage.
        unsafe {
            GetExitCodeProcess(proc_guard.0, &mut exit_code).map_err(|e| {
                DisplayError::BackendFailure(format!(
                    "failed to query elevated helper exit code: {e}"
                ))
            })?;
        }
        if exit_code != 0 {
            return Err(DisplayError::BackendFailure(format!(
                "elevated helper exited with code {exit_code}"
            )));
        }

        Ok(())
    }

    #[derive(Debug)]
    enum WriteRegistryError {
        Win32(WIN32_ERROR),
    }

    impl std::fmt::Display for WriteRegistryError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Win32(err) => write!(f, "Win32 registry error code {}", err.0),
            }
        }
    }

    fn read_dword_value(root: HKEY, subkey: &str, name: &str) -> Result<Option<u32>, String> {
        let subkey_w = to_wide_null(subkey);
        let name_w = to_wide_null(name);
        let mut hkey = HKEY::default();

        // SAFETY: Valid null-terminated wide key path and output HKEY storage.
        let open_err = unsafe {
            RegOpenKeyExW(
                root,
                PCWSTR(subkey_w.as_ptr()),
                None,
                KEY_READ | KEY_WOW64_64KEY,
                &mut hkey,
            )
        };
        if open_err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if open_err != ERROR_SUCCESS {
            return Err(format!("RegOpenKeyExW failed with code {}", open_err.0));
        }
        let _guard = RegKeyGuard(hkey);

        let mut val_type = REG_VALUE_TYPE::default();
        let mut data = 0u32;
        let mut cb_data = std::mem::size_of::<u32>() as u32;

        // SAFETY: `hkey` is open; `data` buffer size `cb_data` is 4 bytes.
        let query_err = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(name_w.as_ptr()),
                None,
                Some(&mut val_type),
                Some(&mut data as *mut u32 as *mut u8),
                Some(&mut cb_data),
            )
        };
        if query_err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if query_err != ERROR_SUCCESS {
            return Err(format!("RegQueryValueExW failed with code {}", query_err.0));
        }
        if val_type != REG_DWORD || cb_data != 4 {
            return Err(format!(
                "unexpected registry value type {:?} (size {cb_data})",
                val_type.0
            ));
        }
        Ok(Some(data))
    }

    fn write_dword_value(
        root: HKEY,
        subkey: &str,
        name: &str,
        value: u32,
    ) -> Result<(), WriteRegistryError> {
        let subkey_w = to_wide_null(subkey);
        let name_w = to_wide_null(name);
        let mut hkey = HKEY::default();

        // SAFETY: Valid wide subkey string and writable HKEY out parameter.
        let create_err = unsafe {
            RegCreateKeyExW(
                root,
                PCWSTR(subkey_w.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | KEY_WOW64_64KEY,
                None,
                &mut hkey,
                None,
            )
        };
        if create_err != ERROR_SUCCESS {
            return Err(WriteRegistryError::Win32(create_err));
        }
        let _guard = RegKeyGuard(hkey);

        let bytes = value.to_le_bytes();
        // SAFETY: `hkey` is open with `KEY_SET_VALUE`, and `bytes` is a 4-byte LE DWORD.
        let set_err =
            unsafe { RegSetValueExW(hkey, PCWSTR(name_w.as_ptr()), None, REG_DWORD, Some(&bytes)) };
        if set_err != ERROR_SUCCESS {
            return Err(WriteRegistryError::Win32(set_err));
        }

        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};

        use super::*;

        #[test]
        fn reads_and_writes_dword_safely_in_hkcu_sandbox() {
            let pid = std::process::id();
            let subkey = format!(r"Software\LumosTest_{pid}\ICM");
            let root_cleanup = format!(r"Software\LumosTest_{pid}");

            // Ensure clean start
            let root_w = to_wide_null(&root_cleanup);
            // SAFETY: Cleaning up test-only HKCU key.
            unsafe {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(root_w.as_ptr()));
            }

            assert_eq!(
                read_dword_value(HKEY_CURRENT_USER, &subkey, GDI_ICM_GAMMA_RANGE_VALUE).unwrap(),
                None
            );

            write_dword_value(
                HKEY_CURRENT_USER,
                &subkey,
                GDI_ICM_GAMMA_RANGE_VALUE,
                EXTENDED_GAMMA_RANGE_VALUE,
            )
            .expect("write test DWORD");

            assert_eq!(
                read_dword_value(HKEY_CURRENT_USER, &subkey, GDI_ICM_GAMMA_RANGE_VALUE).unwrap(),
                Some(256)
            );

            // Cleanup test key
            // SAFETY: Cleaning up test-only HKCU key.
            unsafe {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(root_w.as_ptr()));
            }
        }

        #[test]
        fn reads_hklm_icm_status_without_panicking() {
            let status = crate::registry::read_gdi_icm_gamma_range_status();
            let _ = status.is_unlocked();
        }
    }
}
