//! Display brightness reading, setting, and event-driven watching.
//!
//! Internal laptop panels expose `WmiMonitorBrightness`,
//! `WmiMonitorBrightnessMethods` and `WmiMonitorBrightnessEvent` in `root\WMI`
//! for standard (non-admin) users. When no WMI internal panel exists (such as
//! a desktop PC), reading and setting fall back to DDC/CI via `dxva2.dll` on
//! the primary monitor.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;

use windows::{
    Win32::{
        Devices::Display::{
            DestroyPhysicalMonitors, GetMonitorBrightness, GetNumberOfPhysicalMonitorsFromHMONITOR,
            GetPhysicalMonitorsFromHMONITOR, PHYSICAL_MONITOR, SetMonitorBrightness,
        },
        Foundation::{HWND, LPARAM, POINT, WPARAM},
        Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoSetProxyBlanket, CoUninitialize, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
            },
            Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE},
            Variant::{VARIANT, VT_UI1},
            Wmi::{
                IWbemClassObject, IWbemLocator, IWbemServices, WBEM_FLAG_FORWARD_ONLY,
                WBEM_FLAG_RETURN_IMMEDIATELY, WbemLocator,
            },
        },
        UI::WindowsAndMessaging::PostMessageW,
    },
    core::{BSTR, PCWSTR, w},
};

struct ComGuard(bool);

impl ComGuard {
    fn enter() -> Self {
        // SAFETY: Initializes COM on the current thread for WMI calls.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Balances our own successful CoInitializeEx on this thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn connect_wmi() -> Option<IWbemServices> {
    // SAFETY: Standard WMI COM connection to `root\WMI` with default user token.
    unsafe {
        let locator: IWbemLocator =
            CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).ok()?;
        let services = locator
            .ConnectServer(
                &BSTR::from("ROOT\\WMI"),
                &BSTR::new(),
                &BSTR::new(),
                &BSTR::new(),
                0,
                &BSTR::new(),
                None,
            )
            .ok()?;
        let _ = CoSetProxyBlanket(
            &services,
            RPC_C_AUTHN_WINNT,
            RPC_C_AUTHZ_NONE,
            PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        );
        Some(services)
    }
}

fn variant_to_u8(val: &VARIANT) -> Option<u8> {
    if val.vt() == VT_UI1 {
        // SAFETY: Variant tag was just verified to be VT_UI1 (bVal).
        let byte = unsafe { val.Anonymous.Anonymous.Anonymous.bVal };
        return Some(byte.min(100));
    }
    if let Ok(v) = i32::try_from(val) {
        return u8::try_from(v.clamp(0, 100)).ok();
    }
    if let Ok(v) = u32::try_from(val) {
        return u8::try_from(v.min(100)).ok();
    }
    None
}

fn get_wmi() -> Option<u8> {
    let _com = ComGuard::enter();
    let services = connect_wmi()?;
    // SAFETY: Queries WmiMonitorBrightness for the active internal display.
    unsafe {
        let enumerator = services
            .ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from("SELECT CurrentBrightness FROM WmiMonitorBrightness WHERE Active=TRUE"),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
            .ok()?;
        let mut objects: [Option<IWbemClassObject>; 1] = [None];
        let mut returned = 0u32;
        enumerator
            .Next(1500, &mut objects, &mut returned)
            .ok()
            .ok()?;
        if returned == 0 {
            return None;
        }
        let obj = objects[0].as_ref()?;
        let mut val = VARIANT::default();
        obj.Get(w!("CurrentBrightness"), 0, &mut val, None, None)
            .ok()?;
        variant_to_u8(&val)
    }
}

fn set_wmi(percent: u8) -> bool {
    let _com = ComGuard::enter();
    let Some(services) = connect_wmi() else {
        return false;
    };
    let clamped = percent.min(100);
    // SAFETY: Invokes WmiMonitorBrightnessMethods::WmiSetBrightness on the active panel.
    unsafe {
        let Ok(enumerator) = services.ExecQuery(
            &BSTR::from("WQL"),
            &BSTR::from("SELECT __RELPATH FROM WmiMonitorBrightnessMethods WHERE Active=TRUE"),
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None,
        ) else {
            return false;
        };
        let mut objects: [Option<IWbemClassObject>; 1] = [None];
        let mut returned = 0u32;
        if enumerator.Next(1500, &mut objects, &mut returned).is_err() || returned == 0 {
            return false;
        }
        let Some(instance) = objects[0].as_ref() else {
            return false;
        };
        let mut path_var = VARIANT::default();
        if instance
            .Get(w!("__RELPATH"), 0, &mut path_var, None, None)
            .is_err()
        {
            return false;
        }
        let Ok(relpath) = BSTR::try_from(&path_var) else {
            return false;
        };

        let mut class_obj: Option<IWbemClassObject> = None;
        if services
            .GetObject(
                &BSTR::from("WmiMonitorBrightnessMethods"),
                Default::default(),
                None,
                Some(&mut class_obj),
                None,
            )
            .is_err()
        {
            return false;
        }
        let Some(class_obj) = class_obj else {
            return false;
        };
        let mut in_params_def: Option<IWbemClassObject> = None;
        if class_obj
            .GetMethod(
                w!("WmiSetBrightness"),
                0,
                &mut in_params_def,
                std::ptr::null_mut(),
            )
            .is_err()
        {
            return false;
        }
        let Some(in_params_def) = in_params_def else {
            return false;
        };
        let Ok(in_params) = in_params_def.SpawnInstance(0) else {
            return false;
        };
        // WMI Automation maps CIM uint32 -> VT_I4 (i32) and CIM uint8 -> VT_UI1 (u8).
        let timeout = VARIANT::from(0i32);
        let brightness = VARIANT::from(clamped);
        if in_params.Put(w!("Timeout"), 0, &timeout, 0).is_err()
            || in_params.Put(w!("Brightness"), 0, &brightness, 0).is_err()
        {
            return false;
        }
        services
            .ExecMethod(
                &relpath,
                &BSTR::from("WmiSetBrightness"),
                Default::default(),
                None,
                &in_params,
                None,
                None,
            )
            .is_ok()
    }
}

fn with_primary_ddc<T>(
    f: impl FnOnce(windows::Win32::Foundation::HANDLE) -> Option<T>,
) -> Option<T> {
    // SAFETY: Queries the primary monitor's physical handle via dxva2 and always destroys it.
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut count = 0u32;
        if GetNumberOfPhysicalMonitorsFromHMONITOR(hmon, &mut count).is_err() || count == 0 {
            return None;
        }
        let mut monitors = vec![PHYSICAL_MONITOR::default(); count as usize];
        if GetPhysicalMonitorsFromHMONITOR(hmon, &mut monitors).is_err() {
            return None;
        }
        let result = f(monitors[0].hPhysicalMonitor);
        let _ = DestroyPhysicalMonitors(&monitors);
        result
    }
}

fn get_ddc() -> Option<u8> {
    with_primary_ddc(|handle| {
        let (mut min, mut cur, mut max) = (0u32, 0u32, 0u32);
        // SAFETY: Valid physical monitor handle from GetPhysicalMonitorsFromHMONITOR.
        let ok = unsafe { GetMonitorBrightness(handle, &mut min, &mut cur, &mut max) };
        if ok == 0 || max <= min {
            return None;
        }
        let pct = ((cur.saturating_sub(min) as f32 / (max - min) as f32) * 100.0).round() as u8;
        Some(pct.min(100))
    })
}

fn set_ddc(percent: u8) -> bool {
    with_primary_ddc(|handle| {
        let (mut min, mut cur, mut max) = (0u32, 0u32, 0u32);
        // SAFETY: Valid physical monitor handle.
        if unsafe { GetMonitorBrightness(handle, &mut min, &mut cur, &mut max) } == 0 || max <= min
        {
            return None;
        }
        let target =
            min + ((f32::from(percent.min(100)) / 100.0) * (max - min) as f32).round() as u32;
        // SAFETY: Valid physical monitor handle.
        (unsafe { SetMonitorBrightness(handle, target.clamp(min, max)) } != 0).then_some(())
    })
    .is_some()
}

/// Reads the current display brightness (0–100), or `None` if unsupported.
#[must_use]
pub fn get() -> Option<u8> {
    get_wmi().or_else(get_ddc)
}

/// Sets the display brightness (0–100). Returns `true` if a display accepted it.
pub fn set(percent: u8) -> bool {
    set_wmi(percent) || set_ddc(percent)
}

/// Event-driven watcher for WMI internal display brightness changes.
/// Posts `message` with `WPARAM(new_percent as usize)` whenever brightness
/// changes (including laptop Fn+Brightness keys handled by firmware/ACPI).
pub struct BrightnessWatch {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl BrightnessWatch {
    #[must_use]
    pub fn new(window: isize, message: u32) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let join = std::thread::Builder::new()
            .name("muelle-brightness-watch".into())
            .spawn(move || {
                let _com = ComGuard::enter();
                let Some(services) = connect_wmi() else {
                    return;
                };
                // SAFETY: Subscribes to WMI brightness change events on this MTA thread.
                let enumerator = unsafe {
                    services.ExecNotificationQuery(
                        &BSTR::from("WQL"),
                        &BSTR::from("SELECT Brightness FROM WmiMonitorBrightnessEvent"),
                        WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                        None,
                    )
                };
                let Ok(enumerator) = enumerator else {
                    return;
                };
                while !stop_bg.load(Ordering::Acquire) {
                    let mut objects: [Option<IWbemClassObject>; 1] = [None];
                    let mut returned = 0u32;
                    // SAFETY: Waits up to 200ms in kernel for a WMI brightness event.
                    let hr = unsafe { enumerator.Next(200, &mut objects, &mut returned) };
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    if hr.is_ok()
                        && returned > 0
                        && let Some(obj) = objects[0].as_ref()
                    {
                        let mut val = VARIANT::default();
                        // SAFETY: Reads the Brightness byte from the event object.
                        let ok = unsafe { obj.Get(w!("Brightness"), 0, &mut val, None, None) };
                        if ok.is_ok()
                            && let Some(percent) = variant_to_u8(&val)
                        {
                            // SAFETY: Posts to the watching window, which may be gone.
                            unsafe {
                                let _ = PostMessageW(
                                    Some(HWND(window as *mut _)),
                                    message,
                                    WPARAM(usize::from(percent)),
                                    LPARAM(0),
                                );
                            }
                        }
                    }
                }
            })
            .ok()?;
        Some(Self {
            stop,
            join: Some(join),
        })
    }
}

impl Drop for BrightnessWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
