//! Dedicated worker-threaded Windows GDI gamma ramp setter and readback.
//!
//! Never calls `SetDeviceGammaRamp` or `GetDeviceGammaRamp` on the UI or Win32
//! message-pump thread. Uses RAII `DeviceContextGuard` (`CreateDCW` -> `DeleteDC`).

use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, JoinHandle};

use lumos_core::color::GammaRamp;
use tracing::warn;
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Graphics::Gdi::{CreateDCW, DeleteDC, HDC};
use windows::Win32::UI::ColorSystem::{GetDeviceGammaRamp, SetDeviceGammaRamp};
use windows::core::PCWSTR;

use crate::DisplayError;
use crate::topology::to_wide_null;

/// C-ABI `WORD[3][256]` gamma LUT buffer required by `SetDeviceGammaRamp`/`GetDeviceGammaRamp`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Win32GammaRamp {
    red: [u16; 256],
    green: [u16; 256],
    blue: [u16; 256],
}

const _: () = assert!(std::mem::size_of::<Win32GammaRamp>() == 256 * 3 * 2);

impl From<&GammaRamp> for Win32GammaRamp {
    fn from(ramp: &GammaRamp) -> Self {
        Self {
            red: ramp.red,
            green: ramp.green,
            blue: ramp.blue,
        }
    }
}

impl From<Win32GammaRamp> for GammaRamp {
    fn from(ramp: Win32GammaRamp) -> Self {
        Self {
            red: ramp.red,
            green: ramp.green,
            blue: ramp.blue,
        }
    }
}

struct DeviceContextGuard(HDC);

impl DeviceContextGuard {
    fn create_for_display(device_name: &str) -> Result<Self, DisplayError> {
        if device_name.trim().is_empty() {
            return Err(DisplayError::MonitorNotFound(
                "empty display device name".to_string(),
            ));
        }
        let device_w = to_wide_null(device_name);
        // SAFETY: Passing `NULL` driver and `device_w` binds strictly to that specific
        // display device (failing cleanly with NULL for stale/nonexistent devices).
        let hdc = unsafe {
            CreateDCW(
                PCWSTR::null(),
                PCWSTR(device_w.as_ptr()),
                PCWSTR::null(),
                None,
            )
        };
        if hdc.is_invalid() || hdc.0.is_null() {
            // SAFETY: Safe query of thread-local Win32 error code.
            let err = unsafe { GetLastError() };
            return Err(DisplayError::BackendFailure(format!(
                "CreateDCW failed for '{device_name}' (last_error={})",
                err.0
            )));
        }
        Ok(Self(hdc))
    }
}

impl Drop for DeviceContextGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` was created by `CreateDCW` and is owned exclusively by this guard.
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

enum GdiWorkerMsg {
    ApplyRamp {
        device_name: String,
        ramp: Box<GammaRamp>,
        reply: SyncSender<Result<(), DisplayError>>,
    },
    ReadRamp {
        device_name: String,
        reply: SyncSender<Result<GammaRamp, DisplayError>>,
    },
    ResetMany {
        device_names: Vec<String>,
        reply: SyncSender<Result<(), DisplayError>>,
    },
    Shutdown,
}

/// Dedicated background thread owning all GDI `CreateDCW` / `SetDeviceGammaRamp` /
/// `GetDeviceGammaRamp` FFI calls.
pub struct GdiGammaWorker {
    tx: Option<Sender<GdiWorkerMsg>>,
    handle: Option<JoinHandle<()>>,
}

impl GdiGammaWorker {
    pub fn spawn() -> Result<Self, DisplayError> {
        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("lumos-gdi-worker".to_string())
            .spawn(move || worker_loop(rx))
            .map_err(|e| {
                DisplayError::BackendFailure(format!("failed to spawn GDI worker thread: {e}"))
            })?;

        Ok(Self {
            tx: Some(tx),
            handle: Some(handle),
        })
    }

    pub fn apply_ramp(&self, device_name: &str, ramp: GammaRamp) -> Result<(), DisplayError> {
        let tx = self.tx.as_ref().ok_or_else(|| {
            DisplayError::BackendFailure("GDI worker has already shut down".to_string())
        })?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(GdiWorkerMsg::ApplyRamp {
            device_name: device_name.to_string(),
            ramp: Box::new(ramp),
            reply: reply_tx,
        })
        .map_err(|_| DisplayError::BackendFailure("GDI worker channel disconnected".to_string()))?;

        reply_rx
            .recv()
            .map_err(|_| DisplayError::BackendFailure("GDI worker failed to reply".to_string()))?
    }

    pub fn read_ramp(&self, device_name: &str) -> Result<GammaRamp, DisplayError> {
        let tx = self.tx.as_ref().ok_or_else(|| {
            DisplayError::BackendFailure("GDI worker has already shut down".to_string())
        })?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(GdiWorkerMsg::ReadRamp {
            device_name: device_name.to_string(),
            reply: reply_tx,
        })
        .map_err(|_| DisplayError::BackendFailure("GDI worker channel disconnected".to_string()))?;

        reply_rx
            .recv()
            .map_err(|_| DisplayError::BackendFailure("GDI worker failed to reply".to_string()))?
    }

    pub fn reset_many(&self, device_names: Vec<String>) -> Result<(), DisplayError> {
        let tx = self.tx.as_ref().ok_or_else(|| {
            DisplayError::BackendFailure("GDI worker has already shut down".to_string())
        })?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(GdiWorkerMsg::ResetMany {
            device_names,
            reply: reply_tx,
        })
        .map_err(|_| DisplayError::BackendFailure("GDI worker channel disconnected".to_string()))?;

        reply_rx
            .recv()
            .map_err(|_| DisplayError::BackendFailure("GDI worker failed to reply".to_string()))?
    }
}

impl Drop for GdiGammaWorker {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(GdiWorkerMsg::Shutdown);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn worker_loop(rx: Receiver<GdiWorkerMsg>) {
    while let Ok(msg) = rx.recv() {
        match msg {
            GdiWorkerMsg::ApplyRamp {
                device_name,
                ramp,
                reply,
            } => {
                let _ = reply.send(apply_ramp_blocking(&device_name, &ramp));
            }
            GdiWorkerMsg::ReadRamp { device_name, reply } => {
                let _ = reply.send(read_ramp_blocking(&device_name));
            }
            GdiWorkerMsg::ResetMany {
                device_names,
                reply,
            } => {
                let neutral = GammaRamp::neutral();
                let mut first_err = None;
                for name in device_names {
                    if let Err(err) = apply_ramp_blocking(&name, &neutral) {
                        warn!(device = %name, error = %err, "Failed to restore neutral GDI gamma ramp");
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
                let _ = reply.send(match first_err {
                    Some(err) => Err(err),
                    None => Ok(()),
                });
            }
            GdiWorkerMsg::Shutdown => break,
        }
    }
}

fn apply_ramp_blocking(device_name: &str, ramp: &GammaRamp) -> Result<(), DisplayError> {
    let hdc = DeviceContextGuard::create_for_display(device_name)?;
    let win_ramp = Win32GammaRamp::from(ramp);
    // SAFETY: `hdc.0` is a valid display DC and `win_ramp` has C-compatible `WORD[3][256]` layout.
    let ok = unsafe {
        SetDeviceGammaRamp(
            hdc.0,
            (&win_ramp as *const Win32GammaRamp).cast::<core::ffi::c_void>(),
        )
    };
    if !ok.as_bool() {
        // SAFETY: Query thread-local error immediately after failing Win32 call.
        let last_err = unsafe { GetLastError() };
        warn!(
            device = %device_name,
            last_error = last_err.0,
            "SetDeviceGammaRamp returned FALSE"
        );
        return Err(DisplayError::BackendFailure(format!(
            "SetDeviceGammaRamp returned FALSE for '{device_name}' (last_error={})",
            last_err.0
        )));
    }
    Ok(())
}

fn read_ramp_blocking(device_name: &str) -> Result<GammaRamp, DisplayError> {
    let hdc = DeviceContextGuard::create_for_display(device_name)?;
    let mut win_ramp = Win32GammaRamp {
        red: [0; 256],
        green: [0; 256],
        blue: [0; 256],
    };
    // SAFETY: `hdc.0` is a valid display DC and `win_ramp` is writable `WORD[3][256]` memory.
    let ok = unsafe {
        GetDeviceGammaRamp(
            hdc.0,
            (&mut win_ramp as *mut Win32GammaRamp).cast::<core::ffi::c_void>(),
        )
    };
    if !ok.as_bool() {
        // SAFETY: Query thread-local error immediately after failing Win32 call.
        let last_err = unsafe { GetLastError() };
        return Err(DisplayError::BackendFailure(format!(
            "GetDeviceGammaRamp returned FALSE for '{device_name}' (last_error={})",
            last_err.0
        )));
    }
    Ok(GammaRamp::from(win_ramp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::enumerate_display_topology;

    #[test]
    fn win32_gamma_ramp_round_trips_layout() {
        let neutral = GammaRamp::neutral();
        let win_ramp = Win32GammaRamp::from(&neutral);
        let back = GammaRamp::from(win_ramp);
        assert_eq!(back, neutral);
    }

    #[test]
    fn worker_reads_existing_gamma_ramp_read_only_without_mutating_display() {
        let worker = GdiGammaWorker::spawn().expect("spawn GDI worker");
        let monitors = enumerate_display_topology().expect("enumerate topology");
        for entry in monitors {
            if entry.info.supports_gdi_gamma {
                // Read-only readback; driver returns current ramp or FALSE on virtual adapters.
                if let Ok(ramp) = worker.read_ramp(&entry.info.device_name) {
                    assert!(ramp.is_monotonic());
                    assert_eq!(ramp.red.len(), 256);
                    assert_eq!(ramp.green.len(), 256);
                    assert_eq!(ramp.blue.len(), 256);
                }
            }
        }
        assert!(worker.read_ramp(r"\\.\NONEXISTENT_DISPLAY_999").is_err());
        assert!(worker.read_ramp("").is_err());
        assert!(worker.apply_ramp("", GammaRamp::neutral()).is_err());
    }
}
