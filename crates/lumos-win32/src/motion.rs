//! Reduced Motion: the user's Windows client-area animation preference.
//!
//! Each Lumos process reads the OS setting itself at startup/construction
//! (ADR-0008); there is deliberately no IPC message and no Lumos config key
//! for it. The raw OS value is a Win32 `BOOL`: `TRUE` means client-area
//! animations are enabled, `FALSE` (0) is **Reduced Motion**.

/// Decodes the raw `SPI_GETCLIENTAREAANIMATION` Win32 `BOOL` into the
/// Reduced Motion flag: animations disabled (`0`) means Reduced Motion is on.
#[must_use]
pub fn decode_reduced_motion(client_area_animation_enabled: i32) -> bool {
    client_area_animation_enabled == 0
}

/// Reads the Windows client-area animation setting
/// (`SPI_GETCLIENTAREAANIMATION`) and returns whether Reduced Motion is on.
///
/// Callers read this once per process (UI startup, OSD Toast construction).
/// On non-Windows platforms, or if the OS query fails, returns `false`
/// (animations assumed enabled) so motion is never collapsed on a guess.
#[must_use]
pub fn reduced_motion_enabled() -> bool {
    #[cfg(windows)]
    {
        win::reduced_motion_enabled()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
mod win {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };
    use windows::core::BOOL;

    pub fn reduced_motion_enabled() -> bool {
        // Assume animations are enabled (not reduced) if the query fails,
        // so a failed OS read never collapses motion on a guess.
        let mut animation_enabled = BOOL(1);
        // SAFETY: `animation_enabled` is valid storage for the BOOL out-value.
        let result = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some(&mut animation_enabled as *mut BOOL as *mut core::ffi::c_void),
                Default::default(),
            )
        };
        match result {
            Ok(()) => super::decode_reduced_motion(animation_enabled.0),
            Err(err) => {
                tracing::warn!(error = %err, "SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION) failed; assuming animations enabled");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::decode_reduced_motion;

    #[test]
    fn client_area_animation_off_means_reduced_motion_on() {
        assert!(decode_reduced_motion(0));
    }

    #[test]
    fn client_area_animation_on_means_reduced_motion_off() {
        assert!(!decode_reduced_motion(1));
    }

    #[test]
    fn any_nonzero_client_area_animation_value_means_not_reduced() {
        assert!(!decode_reduced_motion(2));
    }
}
