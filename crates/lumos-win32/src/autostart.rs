//! Windows HKCU `Run` key startup registration matching `config.general.autostart`.

use std::path::Path;

use crate::Win32Error;

/// Default HKCU subkey for per-user Windows startup programs.
pub const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Registry value name owned by Lumos under HKCU `Run`.
pub const AUTOSTART_VALUE_NAME: &str = "Lumos";

/// Formats the quoted command line stored under HKCU `Run` (`"<exe>" --daemon`).
pub fn build_autostart_command(exe_path: &Path) -> String {
    format!("\"{}\" --daemon", exe_path.display())
}

/// Synchronizes HKCU `Run\Lumos` with `enabled` using the current executable path.
pub fn sync_autostart(enabled: bool) -> Result<(), Win32Error> {
    #[cfg(windows)]
    {
        let cmd = if enabled {
            let exe = std::env::current_exe().map_err(|e| {
                Win32Error::Platform(format!("failed to resolve current executable path: {e}"))
            })?;
            build_autostart_command(&exe)
        } else {
            String::new()
        };
        win::sync_autostart_in_subkey(RUN_SUBKEY, AUTOSTART_VALUE_NAME, enabled, &cmd)
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Err(Win32Error::Platform(
            "autostart registry key is only supported on Windows".to_string(),
        ))
    }
}

/// Returns `true` if `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Lumos` exists and is non-empty.
pub fn is_autostart_enabled() -> Result<bool, Win32Error> {
    #[cfg(windows)]
    {
        Ok(
            win::read_autostart_value_in_subkey(RUN_SUBKEY, AUTOSTART_VALUE_NAME)?
                .is_some_and(|v| !v.trim().is_empty()),
        )
    }
    #[cfg(not(windows))]
    {
        Ok(false)
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
        REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW,
        RegQueryValueExW, RegSetValueExW,
    };
    use windows::core::PCWSTR;

    use crate::Win32Error;

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` was opened or created via Win32 Registry APIs.
                unsafe {
                    let _ = RegCloseKey(self.0);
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

    pub fn sync_autostart_in_subkey(
        subkey: &str,
        value_name: &str,
        enabled: bool,
        command: &str,
    ) -> Result<(), Win32Error> {
        if enabled {
            write_reg_sz(HKEY_CURRENT_USER, subkey, value_name, command)
        } else {
            delete_reg_value(HKEY_CURRENT_USER, subkey, value_name)
        }
    }

    pub fn read_autostart_value_in_subkey(
        subkey: &str,
        value_name: &str,
    ) -> Result<Option<String>, Win32Error> {
        read_reg_sz(HKEY_CURRENT_USER, subkey, value_name)
    }

    fn write_reg_sz(
        root: HKEY,
        subkey: &str,
        value_name: &str,
        data: &str,
    ) -> Result<(), Win32Error> {
        let subkey_w = to_wide_null(subkey);
        let name_w = to_wide_null(value_name);
        let mut hkey = HKEY::default();

        // SAFETY: Null-terminated wide subkey string and valid writable `HKEY`.
        let err = unsafe {
            RegCreateKeyExW(
                root,
                PCWSTR(subkey_w.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
        };
        if err != ERROR_SUCCESS {
            return Err(Win32Error::Platform(format!(
                "RegCreateKeyExW('{subkey}') failed with error {}",
                err.0
            )));
        }
        let _guard = RegKeyGuard(hkey);

        let wide = to_wide_null(data);
        let mut bytes = Vec::with_capacity(wide.len() * 2);
        for unit in wide {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }

        // SAFETY: `hkey` is open with `KEY_SET_VALUE`, and `bytes` is UTF-16LE with trailing NUL.
        let set_err =
            unsafe { RegSetValueExW(hkey, PCWSTR(name_w.as_ptr()), None, REG_SZ, Some(&bytes)) };
        if set_err != ERROR_SUCCESS {
            return Err(Win32Error::Platform(format!(
                "RegSetValueExW('{value_name}') failed with error {}",
                set_err.0
            )));
        }
        Ok(())
    }

    fn delete_reg_value(root: HKEY, subkey: &str, value_name: &str) -> Result<(), Win32Error> {
        let subkey_w = to_wide_null(subkey);
        let name_w = to_wide_null(value_name);
        let mut hkey = HKEY::default();

        // SAFETY: Null-terminated wide subkey string and valid `HKEY` out parameter.
        let err = unsafe {
            RegOpenKeyExW(
                root,
                PCWSTR(subkey_w.as_ptr()),
                None,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if err != ERROR_SUCCESS {
            return Err(Win32Error::Platform(format!(
                "RegOpenKeyExW('{subkey}') failed with error {}",
                err.0
            )));
        }
        let _guard = RegKeyGuard(hkey);

        // SAFETY: `hkey` is open with `KEY_SET_VALUE` and `name_w` is null-terminated.
        let del_err = unsafe { RegDeleteValueW(hkey, PCWSTR(name_w.as_ptr())) };
        if del_err == ERROR_FILE_NOT_FOUND || del_err == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(Win32Error::Platform(format!(
                "RegDeleteValueW('{value_name}') failed with error {}",
                del_err.0
            )))
        }
    }

    fn read_reg_sz(
        root: HKEY,
        subkey: &str,
        value_name: &str,
    ) -> Result<Option<String>, Win32Error> {
        let subkey_w = to_wide_null(subkey);
        let name_w = to_wide_null(value_name);
        let mut hkey = HKEY::default();

        // SAFETY: Null-terminated wide subkey string and valid `HKEY` out parameter.
        let err =
            unsafe { RegOpenKeyExW(root, PCWSTR(subkey_w.as_ptr()), None, KEY_READ, &mut hkey) };
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if err != ERROR_SUCCESS {
            return Err(Win32Error::Platform(format!(
                "RegOpenKeyExW('{subkey}') failed with error {}",
                err.0
            )));
        }
        let _guard = RegKeyGuard(hkey);

        let mut val_type = REG_VALUE_TYPE::default();
        let mut cb_data = 0u32;
        // SAFETY: Queries required byte size for `REG_SZ` buffer.
        let size_err = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(name_w.as_ptr()),
                None,
                Some(&mut val_type),
                None,
                Some(&mut cb_data),
            )
        };
        if size_err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if size_err != ERROR_SUCCESS {
            return Err(Win32Error::Platform(format!(
                "RegQueryValueExW('{value_name}') size query failed with error {}",
                size_err.0
            )));
        }
        if val_type != REG_SZ {
            return Ok(None);
        }
        if cb_data == 0 {
            return Ok(Some(String::new()));
        }

        let mut buf = vec![0u8; cb_data as usize];
        // SAFETY: `buf` has exact size `cb_data` reported by Windows.
        let read_err = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(name_w.as_ptr()),
                None,
                Some(&mut val_type),
                Some(buf.as_mut_ptr()),
                Some(&mut cb_data),
            )
        };
        if read_err != ERROR_SUCCESS {
            return Err(Win32Error::Platform(format!(
                "RegQueryValueExW('{value_name}') read failed with error {}",
                read_err.0
            )));
        }
        buf.truncate(cb_data as usize);

        let mut units = Vec::with_capacity(buf.len() / 2);
        let (chunks, _) = buf.as_chunks::<2>();
        for &[lo, hi] in chunks {
            units.push(u16::from_le_bytes([lo, hi]));
        }
        while units.last() == Some(&0) {
            units.pop();
        }
        Ok(Some(String::from_utf16_lossy(&units)))
    }

    #[cfg(test)]
    mod tests {
        use std::path::Path;

        use windows::Win32::System::Registry::RegDeleteTreeW;

        use super::*;
        use crate::autostart::{AUTOSTART_VALUE_NAME, build_autostart_command};

        #[test]
        fn formats_autostart_command_with_quotes_and_daemon_flag() {
            let cmd = build_autostart_command(Path::new(r"C:\Program Files\Lumos\lumos.exe"));
            assert_eq!(cmd, r#""C:\Program Files\Lumos\lumos.exe" --daemon"#);
        }

        #[test]
        fn sync_autostart_creates_reads_and_deletes_hkcu_sandbox_key() {
            let pid = std::process::id();
            let root_cleanup = format!(r"Software\LumosAutostartTest_{pid}");
            let subkey = format!(r"{root_cleanup}\Run");
            let root_w = to_wide_null(&root_cleanup);

            // SAFETY: Cleanup test-only HKCU key before/after test.
            unsafe {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(root_w.as_ptr()));
            }

            assert_eq!(
                read_autostart_value_in_subkey(&subkey, AUTOSTART_VALUE_NAME).unwrap(),
                None
            );

            // Deleting absent value must be idempotent
            sync_autostart_in_subkey(&subkey, AUTOSTART_VALUE_NAME, false, "").unwrap();

            let expected = r#""C:\Apps\lumos.exe" --daemon"#;
            sync_autostart_in_subkey(&subkey, AUTOSTART_VALUE_NAME, true, expected).unwrap();
            assert_eq!(
                read_autostart_value_in_subkey(&subkey, AUTOSTART_VALUE_NAME).unwrap(),
                Some(expected.to_string())
            );

            sync_autostart_in_subkey(&subkey, AUTOSTART_VALUE_NAME, false, "").unwrap();
            assert_eq!(
                read_autostart_value_in_subkey(&subkey, AUTOSTART_VALUE_NAME).unwrap(),
                None
            );

            // SAFETY: Cleanup test-only HKCU key.
            unsafe {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(root_w.as_ptr()));
            }
        }
    }
}
