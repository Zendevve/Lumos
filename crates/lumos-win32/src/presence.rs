//! Presence queries for idle dimming / Remote-Desktop hold (#77): last-input
//! time via `GetLastInputInfo` and the remote-session flag via
//! `GetSystemMetrics(SM_REMOTESESSION)`, verified against the pinned
//! windows 0.62.2 registry signatures.
//!
//! Media-playback limitation (v1): production idle-dimming blockers are
//! fullscreen-foreground only. The core `media_playing` fact seam exists
//! (the coordinator passes `false`), but no WASAPI /
//! GlobalSystemMediaTransportControls probe ships in v1: an "active audio
//! session" is not media playback (system sounds and notification blips
//! count as active; a muted video still plays), and a COM apartment
//! lifecycle (`CoInitialize` on the coordinator thread plus
//! `IMMDeviceEnumerator`/`IAudioSessionManager2` enumeration, with no
//! precedent in this codebase) is disproportionate for a reconcile-tick
//! probe. Documented limitation per spec #72; the injected fact lets a
//! future probe plug in without touching tier logic.

use std::time::Duration;

/// Decodes an idle duration from the 32-bit `GetTickCount` stamp of the
/// last input event (`LASTINPUTINFO.dwTime`) and the current 64-bit tick
/// count: the low 32 bits of `now` minus `dwTime`, wrapping, match both
/// counters' shared 2^32 epoch, so the difference is exact for idle times
/// under ~49.7 days.
#[must_use]
pub fn decode_idle_duration(last_input_tick_ms: u32, now_tick_ms: u64) -> Duration {
    let now_low = (now_tick_ms & 0xFFFF_FFFF) as u32;
    Duration::from_millis(u64::from(now_low.wrapping_sub(last_input_tick_ms)))
}

/// Decodes the `SM_REMOTESESSION` metric: nonzero means the calling
/// session is a Remote Desktop (terminal services) session.
#[must_use]
pub fn decode_remote_session(metric: i32) -> bool {
    metric != 0
}

/// Time since the last keyboard/mouse input, or `None` when the query
/// fails (callers must treat unknown idle time as "not idle").
#[must_use]
pub fn last_input_idle() -> Option<Duration> {
    #[cfg(windows)]
    {
        win::last_input_idle()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Whether the calling session is a Remote Desktop session.
#[must_use]
pub fn is_remote_session() -> bool {
    #[cfg(windows)]
    {
        win::is_remote_session()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
mod win {
    use std::time::Duration;

    use windows::Win32::System::SystemInformation::GetTickCount64;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};

    pub fn last_input_idle() -> Option<Duration> {
        let mut info = LASTINPUTINFO {
            cbSize: u32::try_from(std::mem::size_of::<LASTINPUTINFO>()).ok()?,
            dwTime: 0,
        };
        // SAFETY: `info` is valid stack storage and `cbSize` carries its
        // size per the `GetLastInputInfo` contract.
        if unsafe { GetLastInputInfo(&mut info) }.as_bool() {
            // SAFETY: `GetTickCount64` is a plain query with no preconditions.
            let now = unsafe { GetTickCount64() };
            Some(super::decode_idle_duration(info.dwTime, now))
        } else {
            None
        }
    }

    pub fn is_remote_session() -> bool {
        // SAFETY: `GetSystemMetrics` with a constant index has no preconditions.
        super::decode_remote_session(unsafe { GetSystemMetrics(SM_REMOTESESSION) })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{decode_idle_duration, decode_remote_session};

    #[test]
    fn idle_duration_is_now_minus_last_input() {
        assert_eq!(
            decode_idle_duration(1_000_000, 1_335_000),
            Duration::from_secs(335)
        );
        assert_eq!(decode_idle_duration(42_000, 42_000), Duration::ZERO);
    }

    #[test]
    fn idle_duration_wraps_the_32_bit_tick_counter() {
        // Last input 16 ms before the 2^32 wrap; now 16 ms after it.
        assert_eq!(
            decode_idle_duration(0xFFFF_FFF0, 0x1_0000_0010),
            Duration::from_millis(32)
        );
    }

    #[test]
    fn remote_session_is_any_nonzero_metric() {
        assert!(!decode_remote_session(0));
        assert!(decode_remote_session(1));
    }

    #[cfg(windows)]
    #[test]
    fn live_queries_do_not_panic_and_idle_is_bounded() {
        let idle = super::last_input_idle().expect("GetLastInputInfo succeeds");
        assert!(idle < Duration::from_secs(86_400));
        let _ = super::is_remote_session();
    }
}
