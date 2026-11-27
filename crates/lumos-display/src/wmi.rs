//! Dedicated worker-threaded WMI (`root\wmi`) laptop internal panel backlight backend.
//!
//! Uses `WmiMonitorBrightness` and `WmiMonitorBrightnessMethods::WmiSetBrightness`
//! with RAII COM, VARIANT, and SAFEARRAY guards. Degrades gracefully to empty/unsupported
//! on desktop monitors that do not expose WMI backlight classes.

use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, JoinHandle};

use tracing::debug;
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoSetProxyBlanket, CoUninitialize, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_IMP_LEVEL_IMPERSONATE, SAFEARRAY,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::System::Variant::{
    VARIANT, VT_ARRAY, VT_BOOL, VT_BSTR, VT_I4, VT_UI1, VT_UI2, VT_UI4, VariantClear,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemContext, IWbemLocator, IWbemServices, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_INFINITE, WbemLocator,
};
use windows::core::{BSTR, PCWSTR, w};

use crate::DisplayError;
use crate::guard::snap_wmi_level;

const RPC_C_AUTHN_WINNT: u32 = 10;
const RPC_C_AUTHZ_NONE: u32 = 0;

/// Metadata for an active WMI internal panel backlight device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WmiBacklightDevice {
    pub instance_name: String,
    pub current_brightness: u8,
    pub levels: Vec<u8>,
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_mta() -> Result<Self, DisplayError> {
        // SAFETY: Initializing COM apartment for this dedicated worker thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(DisplayError::BackendFailure(format!(
                "CoInitializeEx(COINIT_MULTITHREADED) failed: HRESULT 0x{:08X}",
                hr.0 as u32
            )))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Paired 1:1 with `S_OK`/`S_FALSE` from `CoInitializeEx`.
            unsafe { CoUninitialize() };
        }
    }
}

#[derive(Default)]
struct VariantGuard(VARIANT);

impl Drop for VariantGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was initialized by `VARIANT::default()` or a COM call.
        unsafe {
            let _ = VariantClear(&mut self.0);
        }
    }
}

struct SafeArrayAccessGuard<'a> {
    psa: *const SAFEARRAY,
    data: *mut u8,
    _marker: std::marker::PhantomData<&'a SAFEARRAY>,
}

impl<'a> SafeArrayAccessGuard<'a> {
    unsafe fn lock(psa: *const SAFEARRAY) -> Result<Self, DisplayError> {
        let mut raw_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: Caller guarantees `psa` is a valid locked-owner SAFEARRAY pointer.
        unsafe {
            SafeArrayAccessData(psa, &mut raw_ptr).map_err(|e| {
                DisplayError::BackendFailure(format!("SafeArrayAccessData failed: {e}"))
            })?;
        }
        Ok(Self {
            psa,
            data: raw_ptr.cast::<u8>(),
            _marker: std::marker::PhantomData,
        })
    }
}

impl Drop for SafeArrayAccessGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: Paired 1:1 with successful `SafeArrayAccessData`.
        unsafe {
            let _ = SafeArrayUnaccessData(self.psa);
        }
    }
}

enum WmiWorkerMsg {
    ListDevices {
        reply: SyncSender<Result<Vec<WmiBacklightDevice>, DisplayError>>,
    },
    SetBrightness {
        instance_name: String,
        percent: u8,
        reply: SyncSender<Result<(), DisplayError>>,
    },
    Shutdown,
}

/// Dedicated background worker thread owning COM MTA & WMI `IWbemServices` queries.
pub struct WmiBacklightWorker {
    tx: Option<Sender<WmiWorkerMsg>>,
    handle: Option<JoinHandle<()>>,
}

impl WmiBacklightWorker {
    pub fn spawn() -> Result<Self, DisplayError> {
        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("lumos-wmi-worker".to_string())
            .spawn(move || worker_loop(rx))
            .map_err(|e| {
                DisplayError::BackendFailure(format!("failed to spawn WMI worker thread: {e}"))
            })?;

        Ok(Self {
            tx: Some(tx),
            handle: Some(handle),
        })
    }

    pub fn list_devices(&self) -> Result<Vec<WmiBacklightDevice>, DisplayError> {
        let tx = self.tx.as_ref().ok_or_else(|| {
            DisplayError::BackendFailure("WMI worker has already shut down".to_string())
        })?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(WmiWorkerMsg::ListDevices { reply: reply_tx })
            .map_err(|_| DisplayError::BackendFailure("WMI worker disconnected".to_string()))?;

        reply_rx
            .recv()
            .map_err(|_| DisplayError::BackendFailure("WMI worker failed to reply".to_string()))?
    }

    pub fn read_brightness(&self, instance_name: &str) -> Result<u8, DisplayError> {
        let devices = self.list_devices()?;
        devices
            .into_iter()
            .find(|d| d.instance_name.eq_ignore_ascii_case(instance_name))
            .map(|d| d.current_brightness)
            .ok_or_else(|| DisplayError::MonitorNotFound(instance_name.to_string()))
    }

    pub fn set_brightness(&self, instance_name: &str, percent: u8) -> Result<(), DisplayError> {
        let tx = self.tx.as_ref().ok_or_else(|| {
            DisplayError::BackendFailure("WMI worker has already shut down".to_string())
        })?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(WmiWorkerMsg::SetBrightness {
            instance_name: instance_name.to_string(),
            percent: percent.min(100),
            reply: reply_tx,
        })
        .map_err(|_| DisplayError::BackendFailure("WMI worker disconnected".to_string()))?;

        reply_rx
            .recv()
            .map_err(|_| DisplayError::BackendFailure("WMI worker failed to reply".to_string()))?
    }
}

impl Drop for WmiBacklightWorker {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WmiWorkerMsg::Shutdown);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn worker_loop(rx: Receiver<WmiWorkerMsg>) {
    let _com = match ComGuard::init_mta() {
        Ok(guard) => guard,
        Err(err) => {
            debug!(error = %err, "Failed to initialize COM on WMI worker thread");
            while let Ok(msg) = rx.recv() {
                match msg {
                    WmiWorkerMsg::ListDevices { reply } => {
                        let _ = reply.send(Ok(Vec::new()));
                    }
                    WmiWorkerMsg::SetBrightness { reply, .. } => {
                        let _ = reply.send(Err(DisplayError::Unsupported(err.to_string())));
                    }
                    WmiWorkerMsg::Shutdown => break,
                }
            }
            return;
        }
    };

    let mut services: Option<IWbemServices> = None;

    while let Ok(msg) = rx.recv() {
        match msg {
            WmiWorkerMsg::ListDevices { reply } => {
                let res = ensure_services(&mut services).and_then(query_brightness_devices);
                if res.is_err() {
                    services = None;
                }
                let _ = reply.send(res);
            }
            WmiWorkerMsg::SetBrightness {
                instance_name,
                percent,
                reply,
            } => {
                let res = ensure_services(&mut services)
                    .and_then(|svc| set_wmi_brightness(svc, &instance_name, percent));
                if res.is_err() {
                    services = None;
                }
                let _ = reply.send(res);
            }
            WmiWorkerMsg::Shutdown => break,
        }
    }
}

fn ensure_services(slot: &mut Option<IWbemServices>) -> Result<&IWbemServices, DisplayError> {
    if slot.is_none() {
        *slot = Some(connect_root_wmi()?);
    }
    slot.as_ref()
        .ok_or_else(|| DisplayError::BackendFailure("WMI services missing".to_string()))
}

fn connect_root_wmi() -> Result<IWbemServices, DisplayError> {
    // SAFETY: COM is initialized on this worker thread.
    let locator: IWbemLocator = unsafe {
        CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).map_err(|e| {
            DisplayError::BackendFailure(format!("CoCreateInstance(WbemLocator) failed: {e}"))
        })
    }?;

    let ns = BSTR::from(r"ROOT\WMI");
    let empty = BSTR::new();
    // SAFETY: Valid BSTR parameters and null optional context.
    let services = unsafe {
        locator
            .ConnectServer(
                &ns,
                &empty,
                &empty,
                &empty,
                0,
                &empty,
                None::<&IWbemContext>,
            )
            .map_err(|e| {
                DisplayError::BackendFailure(format!("IWbemLocator::ConnectServer failed: {e}"))
            })?
    };

    // SAFETY: Setting standard impersonation security blanket for local WMI calls.
    unsafe {
        CoSetProxyBlanket(
            &services,
            RPC_C_AUTHN_WINNT,
            RPC_C_AUTHZ_NONE,
            PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )
        .map_err(|e| DisplayError::BackendFailure(format!("CoSetProxyBlanket failed: {e}")))?;
    }

    Ok(services)
}

fn query_brightness_devices(
    services: &IWbemServices,
) -> Result<Vec<WmiBacklightDevice>, DisplayError> {
    let wql = BSTR::from("WQL");
    let query = BSTR::from(
        "SELECT InstanceName, CurrentBrightness, Levels, Active FROM WmiMonitorBrightness",
    );

    // SAFETY: `services` has proxy blanket configured; query returns forward-only enumerator.
    let enumerator = match unsafe {
        services.ExecQuery(
            &wql,
            &query,
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None::<&IWbemContext>,
        )
    } {
        Ok(e) => e,
        Err(err) => {
            debug!(error = %err, "WmiMonitorBrightness query unavailable (expected on desktops)");
            return Ok(Vec::new());
        }
    };

    let mut devices = Vec::new();
    loop {
        let mut objs: [Option<IWbemClassObject>; 1] = [None];
        let mut returned = 0u32;
        // SAFETY: Single-element stack buffer for enumerator Next.
        let hr = unsafe { enumerator.Next(WBEM_INFINITE, &mut objs, &mut returned) };
        if hr.is_err() || returned == 0 {
            break;
        }
        let Some(obj) = objs[0].take() else {
            break;
        };

        if read_bool_prop(&obj, w!("Active")) == Some(false) {
            continue;
        }
        let Some(instance_name) = read_bstr_prop(&obj, w!("InstanceName")) else {
            continue;
        };
        let Some(current_brightness) = read_u8_prop(&obj, w!("CurrentBrightness")) else {
            continue;
        };
        let levels = read_u8_array_prop(&obj, w!("Levels")).unwrap_or_default();
        devices.push(WmiBacklightDevice {
            instance_name,
            current_brightness: current_brightness.min(100),
            levels,
        });
    }

    Ok(devices)
}

fn set_wmi_brightness(
    services: &IWbemServices,
    instance_name: &str,
    percent: u8,
) -> Result<(), DisplayError> {
    let devices = query_brightness_devices(services)?;
    if devices.is_empty() {
        return Err(DisplayError::Unsupported(
            "no active WmiMonitorBrightness instances available".to_string(),
        ));
    }
    let device = devices
        .iter()
        .find(|d| d.instance_name.eq_ignore_ascii_case(instance_name))
        .ok_or_else(|| DisplayError::MonitorNotFound(instance_name.to_string()))?;
    let target_level = snap_wmi_level(percent, &device.levels);

    let class_path = BSTR::from("WmiMonitorBrightnessMethods");
    let mut class_obj: Option<IWbemClassObject> = None;
    // SAFETY: Fetching WMI class definition to obtain `WmiSetBrightness` parameter signature.
    unsafe {
        services
            .GetObject(
                &class_path,
                Default::default(),
                None::<&IWbemContext>,
                Some(&mut class_obj),
                None,
            )
            .map_err(|e| {
                DisplayError::Unsupported(format!("WmiMonitorBrightnessMethods unavailable: {e}"))
            })?;
    }
    let class_obj = class_obj.ok_or_else(|| {
        DisplayError::Unsupported("WmiMonitorBrightnessMethods class object was null".to_string())
    })?;

    let mut in_sig: Option<IWbemClassObject> = None;
    // SAFETY: Querying input parameter schema for `WmiSetBrightness`.
    unsafe {
        class_obj
            .GetMethod(w!("WmiSetBrightness"), 0, &mut in_sig, std::ptr::null_mut())
            .map_err(|e| {
                DisplayError::BackendFailure(format!("GetMethod(WmiSetBrightness) failed: {e}"))
            })?;
    }
    let in_sig = in_sig.ok_or_else(|| {
        DisplayError::BackendFailure("WmiSetBrightness input signature was null".to_string())
    })?;

    // SAFETY: Spawning an input parameter instance for `ExecMethod`.
    let in_params = unsafe {
        in_sig.SpawnInstance(0).map_err(|e| {
            DisplayError::BackendFailure(format!("SpawnInstance(WmiSetBrightness) failed: {e}"))
        })?
    };

    let mut timeout_var = VariantGuard::default();
    let mut brightness_var = VariantGuard::default();
    // SAFETY: Populating `VT_I4` (`Timeout = 1`) and `VT_UI1` (`Brightness = target_level`) variants.
    unsafe {
        let tv = &mut *timeout_var.0.Anonymous.Anonymous;
        tv.vt = VT_I4;
        tv.Anonymous.lVal = 1;

        let bv = &mut *brightness_var.0.Anonymous.Anonymous;
        bv.vt = VT_UI1;
        bv.Anonymous.bVal = target_level;

        in_params
            .Put(w!("Timeout"), 0, &timeout_var.0, 0)
            .map_err(|e| DisplayError::BackendFailure(format!("Put(Timeout) failed: {e}")))?;
        in_params
            .Put(w!("Brightness"), 0, &brightness_var.0, 0)
            .map_err(|e| DisplayError::BackendFailure(format!("Put(Brightness) failed: {e}")))?;
    }

    let escaped = escape_wmi_path_value(instance_name);
    let obj_path = BSTR::from(format!(
        "WmiMonitorBrightnessMethods.InstanceName='{escaped}'"
    ));
    let method_name = BSTR::from("WmiSetBrightness");

    // SAFETY: Executing `WmiSetBrightness` on the target instance path.
    unsafe {
        services
            .ExecMethod(
                &obj_path,
                &method_name,
                Default::default(),
                None::<&IWbemContext>,
                &in_params,
                None,
                None,
            )
            .map_err(|e| {
                DisplayError::BackendFailure(format!(
                    "ExecMethod(WmiSetBrightness) failed for '{instance_name}': {e}"
                ))
            })?;
    }

    Ok(())
}

fn read_bool_prop(obj: &IWbemClassObject, name: PCWSTR) -> Option<bool> {
    let mut guard = VariantGuard::default();
    // SAFETY: `obj` is valid; `guard` ensures `VariantClear` on exit.
    unsafe {
        obj.Get(name, 0, &mut guard.0, None, None).ok()?;
        let inner = &*guard.0.Anonymous.Anonymous;
        if inner.vt != VT_BOOL {
            return None;
        }
        Some(inner.Anonymous.boolVal.as_bool())
    }
}

fn read_bstr_prop(obj: &IWbemClassObject, name: PCWSTR) -> Option<String> {
    let mut guard = VariantGuard::default();
    // SAFETY: `obj` is valid; `guard` ensures `VariantClear` on exit.
    unsafe {
        obj.Get(name, 0, &mut guard.0, None, None).ok()?;
        let inner = &*guard.0.Anonymous.Anonymous;
        if inner.vt != VT_BSTR {
            return None;
        }
        let s = inner.Anonymous.bstrVal.to_string();
        if s.is_empty() { None } else { Some(s) }
    }
}

fn read_u8_prop(obj: &IWbemClassObject, name: PCWSTR) -> Option<u8> {
    let mut guard = VariantGuard::default();
    // SAFETY: `obj` is valid; `guard` ensures `VariantClear` on exit.
    unsafe {
        obj.Get(name, 0, &mut guard.0, None, None).ok()?;
        let inner = &*guard.0.Anonymous.Anonymous;
        match inner.vt {
            VT_UI1 => Some(inner.Anonymous.bVal),
            VT_UI2 => u8::try_from(inner.Anonymous.uiVal).ok(),
            VT_I4 => u8::try_from(inner.Anonymous.lVal).ok(),
            VT_UI4 => u8::try_from(inner.Anonymous.ulVal).ok(),
            _ => None,
        }
    }
}

fn read_u8_array_prop(obj: &IWbemClassObject, name: PCWSTR) -> Option<Vec<u8>> {
    let mut guard = VariantGuard::default();
    // SAFETY: `obj` is valid; `guard` owns the returned `SAFEARRAY` inside `VARIANT`.
    unsafe {
        obj.Get(name, 0, &mut guard.0, None, None).ok()?;
        let inner = &*guard.0.Anonymous.Anonymous;
        let expected_vt = VT_ARRAY.0 | VT_UI1.0;
        if inner.vt.0 != expected_vt || inner.Anonymous.parray.is_null() {
            return None;
        }
        let psa = inner.Anonymous.parray;
        let lbound = SafeArrayGetLBound(psa, 1).ok()?;
        let ubound = SafeArrayGetUBound(psa, 1).ok()?;
        if ubound < lbound {
            return Some(Vec::new());
        }
        let count = ubound.checked_sub(lbound)?.checked_add(1)?;
        let len = usize::try_from(count).ok()?;
        if len == 0 {
            return Some(Vec::new());
        }
        let access = SafeArrayAccessGuard::lock(psa).ok()?;
        if access.data.is_null() {
            return None;
        }
        let slice = std::slice::from_raw_parts(access.data, len);
        Some(slice.to_vec())
    }
}

/// Escapes backslashes and single quotes for WMI object path single-quoted literals.
pub(crate) fn escape_wmi_path_value(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Associates a WMI `InstanceName` (`DISPLAY\LGD05E6\4&..._0`) with a Win32 `monitorDevicePath`
/// (`\\?\DISPLAY#LGD05E6#4&...#{...}`).
pub(crate) fn matches_wmi_instance(device_path: &str, wmi_instance: &str) -> bool {
    let Some((model, instance)) = crate::edid::parse_display_device_path(device_path) else {
        return false;
    };
    let expected_prefix = format!(r"DISPLAY\{model}\{instance}").to_ascii_uppercase();
    let actual_upper = wmi_instance.to_ascii_uppercase();
    actual_upper == expected_prefix || actual_upper.starts_with(&format!("{expected_prefix}_"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_wmi_instance_to_displayconfig_device_path() {
        let dev_path =
            r"\\?\DISPLAY#AOC2403#7&1467512c&1&UID268#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        assert!(matches_wmi_instance(
            dev_path,
            r"DISPLAY\AOC2403\7&1467512c&1&UID268_0"
        ));
        assert!(!matches_wmi_instance(
            dev_path,
            r"DISPLAY\DEL41A2\7&1467512c&1&UID268_0"
        ));
        assert_eq!(
            escape_wmi_path_value(r"DISPLAY\LGD05E6\4&1234'5_0"),
            r"DISPLAY\\LGD05E6\\4&1234\'5_0"
        );
    }

    #[test]
    fn wmi_worker_lists_devices_without_panicking_on_desktop_or_laptop() {
        let worker = WmiBacklightWorker::spawn().expect("spawn WMI worker");
        let devices = worker
            .list_devices()
            .expect("WMI query degrades gracefully");
        for dev in devices {
            assert!(!dev.instance_name.is_empty());
            assert!(dev.current_brightness <= 100);
        }

        let err = worker
            .set_brightness(r"DISPLAY\NONEXISTENT_999\0_0", 50)
            .unwrap_err();
        assert!(matches!(
            err,
            DisplayError::Unsupported(_) | DisplayError::MonitorNotFound(_)
        ));
    }
}
