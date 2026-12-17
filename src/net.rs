//! Network: live upload and download speed per physical adapter (Ethernet, Wi-Fi, mobile broadband).
//!
//! Byte counters come from `GetIfTable2` (the same counters Task Manager uses). Only hardware adapters are
//! listed: virtual ones (Hyper-V switches, VPNs such as Tailscale, WSL) carry traffic that also passes through
//! a physical adapter, so counting them would show the same bytes twice. Wi-Fi adapters also get the network
//! name, signal and link rate from the WLAN service, loaded at run time so hwcast still starts on systems
//! without it.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Instant;
use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_ROW2, MIB_IF_TABLE2};
use windows_sys::Win32::NetworkManagement::WiFi::{WLAN_CONNECTION_ATTRIBUTES, WLAN_INTERFACE_INFO_LIST};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

const IF_TYPE_ETHERNET: u32 = 6;
const IF_TYPE_WIFI: u32 = 71;
const IF_TYPE_WWAN: u32 = 243;
const IF_TYPE_WWAN_CDMA: u32 = 244;
const FLAG_HARDWARE: u8 = 0x01;
const FLAG_FILTER: u8 = 0x02;
const OPER_UP: i32 = 1;
/// Hardware that was removed (old Wi-Fi cards, unplugged USB adapters) stays in the table as not present.
const OPER_NOT_PRESENT: i32 = 6;

/// Seconds between Wi-Fi signal reads.
const WIFI_EVERY: f64 = 5.0;
/// Upload faster than this (megabits per second) counts as "an upload is running" for the quiet timer.
const ACTIVE_MBPS: f64 = 1.0;

fn text(w: &[u16]) -> String {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n]).trim().to_string()
}

fn r1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn r2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

struct Row {
    index: u32,
    guid: GUID,
    name: String,
    desc: String,
    kind: &'static str,
    up: bool,
    link_rx: u64,
    link_tx: u64,
    rx: u64,
    tx: u64,
    rx_err: u64,
    tx_err: u64,
}

fn read_table() -> Vec<Row> {
    let mut out = Vec::new();
    let mut t: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    if unsafe { GetIfTable2(&mut t) } != 0 || t.is_null() {
        return out;
    }
    unsafe {
        let n = (*t).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*t).Table.as_ptr(), n);
        for r in rows {
            let r: &MIB_IF_ROW2 = r;
            let flags = r.InterfaceAndOperStatusFlags._bitfield;
            if flags & FLAG_HARDWARE == 0 || flags & FLAG_FILTER != 0 || r.OperStatus == OPER_NOT_PRESENT {
                continue;
            }
            let kind = match r.Type {
                IF_TYPE_ETHERNET => "ethernet",
                IF_TYPE_WIFI => "wifi",
                IF_TYPE_WWAN | IF_TYPE_WWAN_CDMA => "mobile",
                _ => continue,
            };
            out.push(Row {
                index: r.InterfaceIndex,
                guid: r.InterfaceGuid,
                name: text(&r.Alias),
                desc: text(&r.Description),
                kind,
                up: r.OperStatus == OPER_UP,
                link_rx: r.ReceiveLinkSpeed,
                link_tx: r.TransmitLinkSpeed,
                rx: r.InOctets,
                tx: r.OutOctets,
                rx_err: r.InErrors + r.InDiscards,
                tx_err: r.OutErrors + r.OutDiscards,
            });
        }
        FreeMibTable(t as *const _);
    }
    out
}

fn same_guid(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

type WlanOpen = unsafe extern "system" fn(u32, *const core::ffi::c_void, *mut u32, *mut HANDLE) -> u32;
type WlanClose = unsafe extern "system" fn(HANDLE, *const core::ffi::c_void) -> u32;
type WlanEnum = unsafe extern "system" fn(HANDLE, *const core::ffi::c_void, *mut *mut WLAN_INTERFACE_INFO_LIST) -> u32;
type WlanQuery = unsafe extern "system" fn(
    HANDLE,
    *const GUID,
    i32,
    *const core::ffi::c_void,
    *mut u32,
    *mut *mut core::ffi::c_void,
    *mut i32,
) -> u32;
type WlanFree = unsafe extern "system" fn(*const core::ffi::c_void);

/// The WLAN client API, loaded on first use.
struct Wlan {
    h: HANDLE,
    close: WlanClose,
    enumerate: WlanEnum,
    query: WlanQuery,
    free: WlanFree,
}
// Used only from the sampler thread.
unsafe impl Send for Wlan {}

impl Wlan {
    fn open() -> Option<Wlan> {
        unsafe {
            let dll = LoadLibraryA(b"wlanapi.dll\0".as_ptr());
            if dll.is_null() {
                return None;
            }
            let f = |n: &[u8]| GetProcAddress(dll, n.as_ptr());
            let open: WlanOpen = std::mem::transmute(f(b"WlanOpenHandle\0")?);
            let close: WlanClose = std::mem::transmute(f(b"WlanCloseHandle\0")?);
            let enumerate: WlanEnum = std::mem::transmute(f(b"WlanEnumInterfaces\0")?);
            let query: WlanQuery = std::mem::transmute(f(b"WlanQueryInterface\0")?);
            let free: WlanFree = std::mem::transmute(f(b"WlanFreeMemory\0")?);
            let mut ver = 0u32;
            let mut h: HANDLE = std::ptr::null_mut();
            if open(2, std::ptr::null(), &mut ver, &mut h) != 0 {
                return None;
            }
            Some(Wlan { h, close, enumerate, query, free })
        }
    }

    /// Connection details for every Wi-Fi adapter that is connected, or the Windows
    /// error code when it refuses (5 = access denied: Location is off).
    fn read(&self) -> Vec<(GUID, Result<Wifi, u32>)> {
        let mut out = Vec::new();
        unsafe {
            let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
            if (self.enumerate)(self.h, std::ptr::null(), &mut list) != 0 || list.is_null() {
                return out;
            }
            let n = (*list).dwNumberOfItems as usize;
            let items = std::slice::from_raw_parts((*list).InterfaceInfo.as_ptr(), n);
            for it in items {
                let mut size = 0u32;
                let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
                let mut vt = 0i32;
                // 7 = wlan_intf_opcode_current_connection
                let err = (self.query)(self.h, &it.InterfaceGuid, 7, std::ptr::null(), &mut size, &mut data, &mut vt);
                if err != 0 || data.is_null() {
                    // Not connected (5023) is not worth reporting; a refusal is.
                    if err == ERROR_ACCESS_DENIED {
                        out.push((it.InterfaceGuid, Err(err)));
                    }
                    continue;
                }
                if size as usize >= std::mem::size_of::<WLAN_CONNECTION_ATTRIBUTES>() {
                    let c = &*(data as *const WLAN_CONNECTION_ATTRIBUTES);
                    let a = &c.wlanAssociationAttributes;
                    let len = (a.dot11Ssid.uSSIDLength as usize).min(32);
                    out.push((
                        it.InterfaceGuid,
                        Ok(Wifi {
                            ssid: String::from_utf8_lossy(&a.dot11Ssid.ucSSID[..len]).into_owned(),
                            signal: a.wlanSignalQuality,
                            rx_mbps: a.ulRxRate as f64 / 1000.0,
                            tx_mbps: a.ulTxRate as f64 / 1000.0,
                            standard: phy_name(a.dot11PhyType),
                        }),
                    ));
                }
                (self.free)(data);
            }
            (self.free)(list as *const _);
        }
        out
    }
}

impl Drop for Wlan {
    fn drop(&mut self) {
        unsafe { (self.close)(self.h, std::ptr::null()) };
    }
}

/// Windows 11 24H2 and later refuse Wi-Fi connection details with this code when
/// Location is off, because the network name counts as location data.
const ERROR_ACCESS_DENIED: u32 = 5;
/// How long to wait before trying to open the WLAN API again after it failed.
const WLAN_RETRY: f64 = 60.0;

fn phy_name(p: i32) -> &'static str {
    match p {
        11 => "Wi-Fi 7",
        10 => "Wi-Fi 6",
        8 => "Wi-Fi 5",
        7 => "Wi-Fi 4",
        4 | 6 => "802.11a/g",
        5 => "802.11b",
        _ => "",
    }
}

#[derive(Clone)]
struct Wifi {
    ssid: String,
    signal: u32,
    rx_mbps: f64,
    tx_mbps: f64,
    standard: &'static str,
}

struct Prev {
    rx: u64,
    tx: u64,
    at: Instant,
}

pub struct Net {
    prev: HashMap<u32, Prev>,
    wlan: Option<Wlan>,
    wlan_tried_at: Option<Instant>,
    wifi: Vec<(GUID, Result<Wifi, u32>)>,
    wifi_at: Option<Instant>,
    /// When the total upload was last above ACTIVE_MBPS, and since when it has been below.
    up_active_at: Option<Instant>,
    down_active_at: Option<Instant>,
}

impl Net {
    pub fn new() -> Self {
        Net { prev: HashMap::new(), wlan: None, wlan_tried_at: None, wifi: Vec::new(), wifi_at: None, up_active_at: None, down_active_at: None }
    }

    /// Drop the WLAN handle when nobody is watching; speeds restart from the next read.
    pub fn release(&mut self) {
        self.wlan = None;
        self.wlan_tried_at = None;
        self.wifi.clear();
        self.wifi_at = None;
        self.prev.clear();
    }

    /// Take a baseline after an idle gap so the next read has a speed.
    pub fn prime(&mut self) {
        let _ = self.read();
    }

    pub fn read(&mut self) -> Value {
        let now = Instant::now();
        let rows = read_table();

        let has_wifi = rows.iter().any(|r| r.kind == "wifi" && r.up);
        if has_wifi && self.wifi_at.map_or(true, |t| now.duration_since(t).as_secs_f64() >= WIFI_EVERY) {
            // Open the WLAN API on first use, and try again a minute after a failure
            // (for example when the WLAN service was still starting).
            if self.wlan.is_none() && self.wlan_tried_at.map_or(true, |t| now.duration_since(t).as_secs_f64() >= WLAN_RETRY) {
                self.wlan_tried_at = Some(now);
                self.wlan = Wlan::open();
            }
            self.wifi = self.wlan.as_ref().map(|w| w.read()).unwrap_or_default();
            self.wifi_at = Some(now);
        }

        let (mut tot_rx, mut tot_tx) = (0.0, 0.0);
        let mut any_rate = false;
        let mut adapters = Vec::new();
        let mut seen = Vec::new();
        for r in &rows {
            seen.push(r.index);
            // Speeds in megabits per second from the byte counters since the last read.
            let rate = self.prev.get(&r.index).and_then(|p| {
                let dt = now.duration_since(p.at).as_secs_f64();
                (dt > 0.2 && r.rx >= p.rx && r.tx >= p.tx)
                    .then(|| ((r.rx - p.rx) as f64 * 8.0 / dt / 1e6, (r.tx - p.tx) as f64 * 8.0 / dt / 1e6))
            });
            self.prev.insert(r.index, Prev { rx: r.rx, tx: r.tx, at: now });
            if let Some((d, u)) = rate {
                tot_rx += d;
                tot_tx += u;
                any_rate = true;
            }
            let found = (r.kind == "wifi").then(|| self.wifi.iter().find(|(g, _)| same_guid(g, &r.guid)).map(|(_, w)| w.clone())).flatten();
            let wifi = found.clone().and_then(|w| w.ok());
            // Why the Wi-Fi details are missing, when Windows said so.
            let wifi_hidden = match found {
                Some(Err(ERROR_ACCESS_DENIED)) => Some("location"),
                _ => None,
            };
            let link = |v: u64| (r.up && v > 0 && v != u64::MAX).then(|| v as f64 / 1e6);
            adapters.push(json!({
                "n": r.index,
                "name": r.name,
                "desc": r.desc,
                "kind": r.kind,
                "up": r.up,
                "down_mbps": rate.map(|x| r2(x.0)),
                "up_mbps": rate.map(|x| r2(x.1)),
                "link_down_mbps": link(r.link_rx),
                "link_up_mbps": link(r.link_tx),
                "recv_gb": r2(r.rx as f64 / 1e9),
                "sent_gb": r2(r.tx as f64 / 1e9),
                "errors": r.rx_err + r.tx_err,
                "wifi": wifi.map(|w| json!({
                    "ssid": w.ssid, "signal_pct": w.signal, "standard": w.standard,
                    "rate_down_mbps": r1(w.rx_mbps), "rate_up_mbps": r1(w.tx_mbps),
                })),
                "wifi_hidden": wifi_hidden,
            }));
        }
        self.prev.retain(|k, _| seen.contains(k));

        if any_rate {
            if tot_tx >= ACTIVE_MBPS {
                self.up_active_at = Some(now);
            }
            if tot_rx >= ACTIVE_MBPS {
                self.down_active_at = Some(now);
            }
        }
        let quiet = |t: Option<Instant>| t.map(|t| now.duration_since(t).as_secs());

        json!({
            "down_mbps": any_rate.then(|| r2(tot_rx)),
            "up_mbps": any_rate.then(|| r2(tot_tx)),
            "up_quiet_s": quiet(self.up_active_at),
            "down_quiet_s": quiet(self.down_active_at),
            "adapters": adapters,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_adapters_and_rates() {
        let mut n = Net::new();
        let a = n.read();
        assert!(a["adapters"].is_array());
        assert!(a["up_mbps"].is_null(), "no rate on the first read");
        std::thread::sleep(std::time::Duration::from_millis(400));
        let b = n.read();
        if !b["adapters"].as_array().unwrap().is_empty() {
            assert!(b["up_mbps"].as_f64().is_some());
            assert!(b["down_mbps"].as_f64().unwrap() >= 0.0);
        }
        println!("{}", serde_json::to_string_pretty(&b).unwrap());
    }
}
