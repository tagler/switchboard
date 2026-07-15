//! BLE connection monitoring for every paired Nuphy Air75 V3 Bluetooth mode.
//!
//! The keyboard exposes three independent Bluetooth slots named `Air75 V3-1`,
//! `Air75 V3-2`, and `Air75 V3-3`. Each slot has its own Bluetooth address, and
//! re-pairing a slot can replace that address. This module discovers all paired
//! devices with those exact names and subscribes to each device's
//! `ConnectionStatusChanged` event, posting `WM_APP+1` to the message loop on
//! every state transition.
//!
//! `SWITCHBOARD_NUPHY_BD_ADDR` remains an optional compatibility fallback for
//! renamed devices. A stale configured address never blocks devices discovered
//! by name.
//!
//! ## Key Design Decisions
//!
//! - **No polling, no timers, no threads** — pure event-driven. The sanity timer lives in main.rs.
//! - **Exact name allowlist** - Near matches never trigger a keyboard disable.
//! - **Multi-device monitoring** - `is_connected()` returns true when any paired
//!   Air75 slot is connected.
//! - **Optional address fallback** - The runtime MAC configuration is additive,
//!   not required.
//! - **Fresh reads** - `is_connected()` queries each device's
//!   `ConnectionStatus` afresh. Errors are treated as disconnected.
//! - **Event-token lifecycle** - Every token is stored and unsubscribed before
//!   COM is uninitialized.
//! - **HWND passing is sound** - The callback captures `HWND` as `isize` and
//!   reconstructs it before calling thread-safe `PostMessageW`.
//!
//! ## Proven Pattern
//!
//! Validated in Spike 1.6 v4 under requireAdministrator: 11 clean transitions observed during
//! Nuphy power-cycle (OFF ~5s, ON ~10s, OFF ~5s). Event fires reliably on Connected⇄Disconnected.

use log::{error, info, warn};
use std::collections::HashSet;
use std::path::PathBuf;
use windows::core::*;
use windows::Devices::Bluetooth::{BluetoothConnectionStatus, BluetoothLEDevice};
use windows::Devices::Enumeration::DeviceInformation;
use windows::Foundation::TypedEventHandler;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

/// Env var name carrying an optional fallback Bluetooth MAC address.
///
/// Accepted formats (case-insensitive):
///   - Hex with prefix:   `0xAABBCCDDEEFF`
///   - Bare hex (12 hex digits): `AABBCCDDEEFF`
///   - Colon-separated MAC:      `AA:BB:CC:DD:EE:FF`
///   - Hyphen-separated MAC:     `AA-BB-CC-DD-EE-FF`
pub const BD_ADDR_ENV: &str = "SWITCHBOARD_NUPHY_BD_ADDR";

const NUPHY_DEVICE_NAMES: [&str; 3] = ["Air75 V3-1", "Air75 V3-2", "Air75 V3-3"];

fn is_supported_nuphy_name(name: &str) -> bool {
    NUPHY_DEVICE_NAMES.contains(&name)
}

/// Window message for BLE connection state changes (WM_APP+1).
///
/// Fired by the `ConnectionStatusChanged` event handler via PostMessage. The message loop
/// in main.rs receives this and calls `apply_policy()`.
pub const WM_BLE_CONNECTION_CHANGED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;

/// BLE subsystem errors.
#[derive(Debug)]
pub enum BleError {
    /// No paired Air75 V3 Bluetooth mode could be resolved.
    NotPaired,

    /// WinRT call failed. Includes the API name and HRESULT for diagnostics.
    WinRTFailure { api: &'static str, hr: i32 },
}

impl std::fmt::Display for BleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BleError::NotPaired => write!(
                f,
                "no paired Air75 V3-1, Air75 V3-2, or Air75 V3-3 device found"
            ),
            BleError::WinRTFailure { api, hr } => write!(f, "{} failed (HRESULT {:#x})", api, hr),
        }
    }
}

impl std::error::Error for BleError {}

impl From<Error> for BleError {
    fn from(e: Error) -> Self {
        BleError::WinRTFailure {
            api: "WinRT call",
            hr: e.code().0,
        }
    }
}

fn winrt_failure(api: &'static str, error: Error) -> BleError {
    BleError::WinRTFailure {
        api,
        hr: error.code().0,
    }
}

struct MonitoredDevice {
    device: BluetoothLEDevice,
    token: windows::Foundation::EventRegistrationToken,
    name: String,
}

impl Drop for MonitoredDevice {
    fn drop(&mut self) {
        if let Err(e) = self.device.RemoveConnectionStatusChanged(self.token) {
            error!(
                "BLE: failed to unsubscribe {} ConnectionStatusChanged (HRESULT {:#x})",
                self.name,
                e.code().0
            );
        } else {
            info!("BLE: unsubscribed {} ConnectionStatusChanged", self.name);
        }
    }
}

/// RAII handle for all discovered Air75 V3 BLE subscriptions.
pub struct BleHandle {
    devices: Vec<MonitoredDevice>,
}

impl BleHandle {
    /// Check if any paired Air75 V3 Bluetooth mode is currently connected.
    ///
    /// Each call queries `ConnectionStatus` afresh.
    /// Returns `true` if `ConnectionStatus == Connected`, `false` otherwise (including on error).
    ///
    /// On error, logs at warn and returns `false` (fail-safe: treat as not connected → ENABLE).
    pub fn is_connected(&self) -> bool {
        for monitored in &self.devices {
            match monitored.device.ConnectionStatus() {
                Ok(BluetoothConnectionStatus::Connected) => return true,
                Ok(_) => {}
                Err(e) => {
                    warn!(
                        "BLE: {} ConnectionStatus() failed (HRESULT {:#x}), treating that mode as disconnected",
                        monitored.name,
                        e.code().0
                    );
                }
            }
        }
        false
    }
}

impl Drop for BleHandle {
    fn drop(&mut self) {
        self.devices.clear();
        unsafe { CoUninitialize() };
    }
}

fn resolve_device_from_id(id: &HSTRING) -> std::result::Result<BluetoothLEDevice, BleError> {
    let op = BluetoothLEDevice::FromIdAsync(id)
        .map_err(|e| winrt_failure("BluetoothLEDevice::FromIdAsync", e))?;
    op.get()
        .map_err(|e| winrt_failure("BluetoothLEDevice::FromIdAsync completion", e))
}

fn resolve_device_from_address(bd_addr: u64) -> std::result::Result<BluetoothLEDevice, BleError> {
    let op = BluetoothLEDevice::FromBluetoothAddressAsync(bd_addr)
        .map_err(|e| winrt_failure("BluetoothLEDevice::FromBluetoothAddressAsync", e))?;
    op.get()
        .map_err(|e| winrt_failure("BluetoothLEDevice::FromBluetoothAddressAsync completion", e))
}

fn remember_first_error(slot: &mut Option<BleError>, error: BleError) {
    if slot.is_none() {
        *slot = Some(error);
    }
}

fn add_unique_device(
    devices: &mut Vec<BluetoothLEDevice>,
    seen_addresses: &mut HashSet<u64>,
    device: BluetoothLEDevice,
) -> std::result::Result<bool, BleError> {
    let address = device
        .BluetoothAddress()
        .map_err(|e| winrt_failure("BluetoothLEDevice::BluetoothAddress", e))?;
    if address == 0 {
        return Err(BleError::NotPaired);
    }
    if !seen_addresses.insert(address) {
        return Ok(false);
    }
    devices.push(device);
    Ok(true)
}

fn discover_devices(
    configured_bd_addr: Option<u64>,
) -> std::result::Result<Vec<BluetoothLEDevice>, BleError> {
    let selector = BluetoothLEDevice::GetDeviceSelectorFromPairingState(true)
        .map_err(|e| winrt_failure("BluetoothLEDevice::GetDeviceSelectorFromPairingState", e))?;
    let find_op = DeviceInformation::FindAllAsyncAqsFilter(&selector)
        .map_err(|e| winrt_failure("DeviceInformation::FindAllAsyncAqsFilter", e))?;
    let paired_devices = find_op
        .get()
        .map_err(|e| winrt_failure("DeviceInformation::FindAllAsyncAqsFilter completion", e))?;

    let mut devices = Vec::new();
    let mut seen_addresses = HashSet::new();
    let mut first_error = None;
    let count = paired_devices
        .Size()
        .map_err(|e| winrt_failure("DeviceInformationCollection::Size", e))?;

    for index in 0..count {
        let device_info = paired_devices
            .GetAt(index)
            .map_err(|e| winrt_failure("DeviceInformationCollection::GetAt", e))?;
        let name = match device_info.Name() {
            Ok(name) => name.to_string_lossy(),
            Err(e) => {
                warn!(
                    "BLE: paired device name read failed (HRESULT {:#x}); skipping device",
                    e.code().0
                );
                continue;
            }
        };
        if !is_supported_nuphy_name(&name) {
            continue;
        }

        let id = match device_info.Id() {
            Ok(id) => id,
            Err(e) => {
                let error = winrt_failure("DeviceInformation::Id", e);
                warn!("BLE: failed to read ID for {name}: {error}");
                remember_first_error(&mut first_error, error);
                continue;
            }
        };
        let device = match resolve_device_from_id(&id) {
            Ok(device) => device,
            Err(error) => {
                warn!("BLE: failed to resolve paired {name}: {error}");
                remember_first_error(&mut first_error, error);
                continue;
            }
        };
        match add_unique_device(&mut devices, &mut seen_addresses, device) {
            Ok(true) => info!("BLE: discovered paired {name}"),
            Ok(false) => info!("BLE: ignored duplicate paired {name}"),
            Err(error) => {
                warn!("BLE: failed to validate paired {name}: {error}");
                remember_first_error(&mut first_error, error);
            }
        }
    }

    if let Some(bd_addr) = configured_bd_addr {
        if seen_addresses.contains(&bd_addr) {
            info!("BLE: optional configured device already discovered by name");
        } else {
            info!("BLE: resolving optional configured device fallback");
            match resolve_device_from_address(bd_addr) {
                Ok(device) => match add_unique_device(&mut devices, &mut seen_addresses, device) {
                    Ok(true) => info!("BLE: added optional configured device fallback"),
                    Ok(false) => {}
                    Err(error) => {
                        warn!("BLE: optional configured device is invalid: {error}");
                        remember_first_error(&mut first_error, error);
                    }
                },
                Err(error) => {
                    warn!(
                        "BLE: optional configured device could not be resolved; continuing with name-discovered devices: {error}"
                    );
                    remember_first_error(&mut first_error, error);
                }
            }
        }
    }

    if devices.is_empty() {
        return Err(first_error.unwrap_or(BleError::NotPaired));
    }

    Ok(devices)
}

fn subscribe_device(
    device: BluetoothLEDevice,
    hwnd: HWND,
) -> std::result::Result<MonitoredDevice, BleError> {
    let name = device
        .Name()
        .ok()
        .map(|h| h.to_string_lossy())
        .unwrap_or_else(|| "(configured device)".to_string());
    let initial_status = match device.ConnectionStatus() {
        Ok(status) => status,
        Err(e) => {
            warn!(
                "BLE: {name} initial ConnectionStatus() failed (HRESULT {:#x}); treating as disconnected",
                e.code().0
            );
            BluetoothConnectionStatus::Disconnected
        }
    };
    info!(
        "BLE: monitoring name={:?}, initial_status={:?}",
        name,
        status_str(initial_status)
    );

    let hwnd_raw = hwnd.0 as isize;
    let event_name = name.clone();
    let token = device
        .ConnectionStatusChanged(&TypedEventHandler::new(
            move |dev: &Option<BluetoothLEDevice>, _args: &Option<IInspectable>| {
                if let Some(device) = dev.as_ref() {
                    match device.ConnectionStatus() {
                        Ok(status) => info!(
                            "BLE: {} ConnectionStatusChanged => {}",
                            event_name,
                            status_str(status)
                        ),
                        Err(e) => warn!(
                            "BLE: {} ConnectionStatusChanged read failed (HRESULT {:#x})",
                            event_name,
                            e.code().0
                        ),
                    }

                    let hwnd = HWND(hwnd_raw as *mut _);
                    unsafe {
                        let _ = PostMessageW(hwnd, WM_BLE_CONNECTION_CHANGED, None, None);
                    }
                } else {
                    warn!(
                        "BLE: {} ConnectionStatusChanged fired with null sender",
                        event_name
                    );
                }
                Ok(())
            },
        ))
        .map_err(|e| winrt_failure("BluetoothLEDevice::ConnectionStatusChanged", e))?;

    info!("BLE: subscribed to {name} ConnectionStatusChanged");
    Ok(MonitoredDevice {
        device,
        token,
        name,
    })
}

/// Initialize BLE monitoring for every paired Air75 V3 Bluetooth mode.
///
/// Returns a `BleHandle` that stays subscribed to every resolved mode until dropped.
/// On every connection state transition, posts `WM_BLE_CONNECTION_CHANGED` to `hwnd`.
///
/// ## Errors
///
/// - `BleError::NotPaired` if no paired exact-name mode or configured fallback resolves.
/// - `BleError::WinRTFailure` on any other WinRT call failure (COM init, async wait, subscribe).
///
/// ## Threading
///
/// This function initializes COM (`CoInitializeEx`) on the calling thread with `COINIT_APARTMENTTHREADED`.
/// If `CoInitializeEx` itself fails there is nothing to balance, so the function returns immediately.
/// If init succeeds but a later step (discover, resolve, or subscribe) fails, the function
/// calls `CoUninitialize` before returning the error. On success COM stays initialized for the
/// lifetime of the returned `BleHandle` (the handle's Drop uninitializes it), because the device
/// and event subscription require COM on this thread to remain live.
pub fn start(hwnd: HWND) -> std::result::Result<BleHandle, BleError> {
    let configured_bd_addr = load_bd_addr();

    // Initialize COM for WinRT (STA). Paired with CoUninitialize on every error-return
    // path below, and with BleHandle::drop on success.
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if hr.is_err() {
            return Err(BleError::WinRTFailure {
                api: "CoInitializeEx",
                hr: hr.0,
            });
        }
    }

    info!("BLE: discovering paired Air75 V3 Bluetooth modes");
    let devices = match discover_devices(configured_bd_addr) {
        Ok(devices) => devices,
        Err(error) => {
            unsafe { CoUninitialize() };
            return Err(error);
        }
    };

    let discovered_count = devices.len();
    let mut monitored = Vec::with_capacity(discovered_count);
    let mut first_error = None;
    for device in devices {
        match subscribe_device(device, hwnd) {
            Ok(device) => monitored.push(device),
            Err(error) => {
                warn!("BLE: failed to subscribe discovered device: {error}");
                remember_first_error(&mut first_error, error);
            }
        }
    }

    if monitored.is_empty() {
        unsafe { CoUninitialize() };
        return Err(first_error.unwrap_or(BleError::NotPaired));
    }

    info!(
        "BLE: monitoring {} of {} discovered Air75 V3 device(s)",
        monitored.len(),
        discovered_count
    );
    Ok(BleHandle { devices: monitored })
}

/// Helper to stringify BluetoothConnectionStatus for logging (Spike 1.6 pattern).
fn status_str(s: BluetoothConnectionStatus) -> &'static str {
    match s {
        BluetoothConnectionStatus::Connected => "Connected",
        BluetoothConnectionStatus::Disconnected => "Disconnected",
        _ => "Unknown",
    }
}

/// Resolve the optional fallback BD_ADDR from environment, then from a `.env`
/// file next to the exe or in the current working directory.
///
/// Returns `None` if no source supplies a parseable value. Automatic exact-name
/// discovery remains active without this fallback.
fn load_bd_addr() -> Option<u64> {
    // 1) Process env (highest precedence)
    if let Ok(val) = std::env::var(BD_ADDR_ENV) {
        if let Some(addr) = parse_bd_addr(&val) {
            return Some(addr);
        }
        warn!(
            "BLE: {} is set but could not be parsed as a Bluetooth MAC",
            BD_ADDR_ENV
        );
    }

    // 2) .env file next to the exe (typical install layout)
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
    {
        if let Some(addr) = read_env_file_for_addr(&exe_dir.join(".env")) {
            return Some(addr);
        }
    }

    // 3) .env in current working directory (dev convenience)
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(addr) = read_env_file_for_addr(&cwd.join(".env")) {
            return Some(addr);
        }
    }

    None
}

/// Read `BD_ADDR_ENV` from a single `.env`-style file. Tolerant of comments
/// (`#`), blank lines, optional `export ` prefix, and surrounding quotes.
fn read_env_file_for_addr(path: &std::path::Path) -> Option<u64> {
    let contents = std::fs::read_to_string(path).ok()?;
    for raw in contents.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (key, value) = line.split_once('=')?;
        if key.trim() != BD_ADDR_ENV {
            continue;
        }
        // Strip surrounding single or double quotes if present.
        let mut v = value.trim();
        if (v.starts_with('"') && v.ends_with('"') && v.len() >= 2)
            || (v.starts_with('\'') && v.ends_with('\'') && v.len() >= 2)
        {
            v = &v[1..v.len() - 1];
        }
        if let Some(addr) = parse_bd_addr(v) {
            return Some(addr);
        }
    }
    None
}

/// Parse a Bluetooth MAC into a `u64`. Accepts any of:
///   `0xAABBCCDDEEFF`, `AABBCCDDEEFF`, `AA:BB:CC:DD:EE:FF`, `AA-BB-CC-DD-EE-FF`.
/// Case-insensitive. Returns `None` for any malformed input, the all-zero
/// wildcard MAC, or a result outside the 48-bit BD_ADDR range.
fn parse_bd_addr(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    let stripped = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    let cleaned: String = stripped
        .chars()
        .filter(|c| *c != ':' && *c != '-')
        .collect();
    if cleaned.len() != 12 || !cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(&cleaned, 16).ok().filter(|v| *v != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_supported_nuphy_names_include_all_three_modes() {
        for name in ["Air75 V3-1", "Air75 V3-2", "Air75 V3-3"] {
            assert!(
                is_supported_nuphy_name(name),
                "{name} should be discovered automatically"
            );
        }
    }

    #[test]
    fn test_supported_nuphy_name_rejects_near_matches() {
        for name in [
            "Air75 V3",
            "Air75 V3-0",
            "Air75 V3-4",
            "Air75 V3-3 extra",
            "Other Air75 V3-1",
            "air75 v3-1",
        ] {
            assert!(
                !is_supported_nuphy_name(name),
                "{name} must not trigger keyboard disable"
            );
        }
    }

    #[test]
    fn test_ble_error_display_not_paired() {
        let s = format!("{}", BleError::NotPaired);
        // Must NOT leak any literal MAC into runtime output.
        assert!(
            !s.contains("0x"),
            "NotPaired display must not include any hex literal: {}",
            s
        );
        assert!(
            s.contains("paired"),
            "NotPaired display should indicate pairing issue: {}",
            s
        );
    }

    #[test]
    fn test_ble_error_display_winrt_failure() {
        let e = BleError::WinRTFailure {
            api: "FromBluetoothAddressAsync",
            hr: 0x80070002u32 as i32, // ERROR_FILE_NOT_FOUND
        };
        let s = format!("{}", e);
        assert!(
            s.contains("FromBluetoothAddressAsync"),
            "WinRTFailure display should contain API name: {}",
            s
        );
        assert!(
            s.contains("0x80070002"),
            "WinRTFailure display should contain HRESULT: {}",
            s
        );
    }

    #[test]
    fn test_ble_error_from_windows_error() {
        let win_err =
            windows::core::Error::from_hresult(windows::core::HRESULT(0x80004005u32 as i32));
        let ble_err: BleError = win_err.into();
        match ble_err {
            BleError::WinRTFailure { api, hr } => {
                assert_eq!(api, "WinRT call");
                assert_eq!(hr, 0x80004005u32 as i32);
            }
            _ => panic!("From<Error> must produce WinRTFailure"),
        }
    }

    #[test]
    fn test_ble_error_implements_std_error() {
        fn assert_error<E: std::error::Error>(_: &E) {}
        assert_error(&BleError::NotPaired);
        assert_error(&BleError::WinRTFailure { api: "x", hr: 0 });
    }

    // ── parse_bd_addr ──────────────────────────────────────────────────────

    #[test]
    fn test_parse_bd_addr_hex_prefix() {
        assert_eq!(parse_bd_addr("0x0123456789AB"), Some(0x0123_4567_89ABu64));
    }

    #[test]
    fn test_parse_bd_addr_hex_prefix_lowercase() {
        assert_eq!(parse_bd_addr("0x0123456789ab"), Some(0x0123_4567_89ABu64));
    }

    #[test]
    fn test_parse_bd_addr_hex_prefix_uppercase_x() {
        assert_eq!(parse_bd_addr("0X0123456789AB"), Some(0x0123_4567_89ABu64));
    }

    #[test]
    fn test_parse_bd_addr_bare_hex() {
        assert_eq!(parse_bd_addr("0123456789AB"), Some(0x0123_4567_89ABu64));
    }

    #[test]
    fn test_parse_bd_addr_colon_separated() {
        assert_eq!(
            parse_bd_addr("01:23:45:67:89:AB"),
            Some(0x0123_4567_89ABu64)
        );
    }

    #[test]
    fn test_parse_bd_addr_hyphen_separated() {
        assert_eq!(
            parse_bd_addr("01-23-45-67-89-AB"),
            Some(0x0123_4567_89ABu64)
        );
    }

    #[test]
    fn test_parse_bd_addr_strips_whitespace() {
        assert_eq!(parse_bd_addr("  0123456789AB  "), Some(0x0123_4567_89ABu64));
    }

    #[test]
    fn test_parse_bd_addr_too_short() {
        assert_eq!(parse_bd_addr("0123456789A"), None);
    }

    #[test]
    fn test_parse_bd_addr_too_long() {
        assert_eq!(parse_bd_addr("0123456789ABC"), None);
    }

    #[test]
    fn test_parse_bd_addr_empty() {
        assert_eq!(parse_bd_addr(""), None);
    }

    #[test]
    fn test_parse_bd_addr_non_hex() {
        assert_eq!(parse_bd_addr("ZZZZZZZZZZZZ"), None);
    }

    #[test]
    fn test_parse_bd_addr_zero_rejected() {
        // 00:00:00:00:00:00 is the BLE wildcard / null address — reject it
        // so a misconfigured .env can't silently match the "never paired" path.
        assert_eq!(parse_bd_addr("00:00:00:00:00:00"), None);
    }

    // ── read_env_file_for_addr ────────────────────────────────────────────

    fn write_temp(name: &str, contents: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        // (pid, test name) is unique per process — each test passes a distinct `name`.
        p.push(format!(
            "switchboard-bletest-{}-{}.env",
            std::process::id(),
            name
        ));
        std::fs::write(&p, contents).expect("write temp .env");
        p
    }

    #[test]
    fn test_env_file_simple_assignment() {
        let p = write_temp("simple", "SWITCHBOARD_NUPHY_BD_ADDR=0x0123456789AB\n");
        assert_eq!(read_env_file_for_addr(&p), Some(0x0123_4567_89ABu64));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn test_env_file_export_prefix() {
        let p = write_temp("export", "export SWITCHBOARD_NUPHY_BD_ADDR=0123456789AB\n");
        assert_eq!(read_env_file_for_addr(&p), Some(0x0123_4567_89ABu64));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn test_env_file_double_quoted_value() {
        let p = write_temp(
            "dquote",
            "SWITCHBOARD_NUPHY_BD_ADDR=\"01:23:45:67:89:AB\"\n",
        );
        assert_eq!(read_env_file_for_addr(&p), Some(0x0123_4567_89ABu64));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn test_env_file_single_quoted_value() {
        let p = write_temp("squote", "SWITCHBOARD_NUPHY_BD_ADDR='0x0123456789AB'\n");
        assert_eq!(read_env_file_for_addr(&p), Some(0x0123_4567_89ABu64));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn test_env_file_ignores_comments_and_other_keys() {
        let body = "\
            # A comment\n\
            \n\
            UNRELATED=value\n\
            SWITCHBOARD_NUPHY_BD_ADDR=0x0123456789AB\n\
            ANOTHER=value2\n";
        let p = write_temp("mixed", body);
        assert_eq!(read_env_file_for_addr(&p), Some(0x0123_4567_89ABu64));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn test_env_file_missing_key_returns_none() {
        let p = write_temp("nokey", "OTHER=value\n");
        assert_eq!(read_env_file_for_addr(&p), None);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn test_env_file_unparseable_value_returns_none() {
        let p = write_temp("bad", "SWITCHBOARD_NUPHY_BD_ADDR=not-a-mac\n");
        assert_eq!(read_env_file_for_addr(&p), None);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn test_env_file_missing_path_returns_none() {
        let p = std::env::temp_dir().join("switchboard-bletest-does-not-exist.env");
        // Make sure it really doesn't exist.
        let _ = std::fs::remove_file(&p);
        assert_eq!(read_env_file_for_addr(&p), None);
    }
}
