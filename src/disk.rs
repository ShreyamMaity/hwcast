//! Drives: temperature, health (NVMe health log or ATA SMART), space per volume and live I/O.
//!
//! Everything is read with plain Windows storage IOCTLs on `\\.\PhysicalDriveN`. Health needs read/write
//! access to the device, which the service has as LocalSystem; without it only names, size and I/O show.
//! Sleeping hard drives are never queried (a SMART read would spin them up).

use serde_json::{json, Value};
use std::time::Instant;
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;
const IOCTL_DISK_PERFORMANCE: u32 = 0x0007_0020;
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;
const SMART_RCV_DRIVE_DATA: u32 = 0x0007_C088;

const PROP_DEVICE: u32 = 0;
const PROP_SEEK_PENALTY: u32 = 7;
const PROP_TEMPERATURE: u32 = 10;
const PROP_ADAPTER_PROTOCOL: u32 = 49;
const PROP_DEVICE_PROTOCOL: u32 = 50;

/// Seconds between health reads (SMART / NVMe log) and between temperature reads.
const HEALTH_EVERY: f64 = 60.0;
const TEMP_EVERY: f64 = 10.0;
const VOLS_EVERY: f64 = 30.0;

#[link(name = "kernel32")]
extern "system" {
    fn GetDevicePowerState(h: HANDLE, on: *mut i32) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct Handle(HANDLE);
// Device handles are only used from the sampler thread that owns them.
unsafe impl Send for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn open(path: &str, access: u32) -> Option<Handle> {
    let w = wide(path);
    let h = unsafe {
        CreateFileW(w.as_ptr(), access, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut())
    };
    if h == INVALID_HANDLE_VALUE || h.is_null() {
        None
    } else {
        Some(Handle(h))
    }
}

/// DeviceIoControl with one buffer used for input and output. Returns bytes written.
fn ioctl(h: &Handle, code: u32, input: &[u8], out: &mut [u8]) -> Option<usize> {
    let mut got = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            code,
            if input.is_empty() { std::ptr::null() } else { input.as_ptr().cast() },
            input.len() as u32,
            out.as_mut_ptr().cast(),
            out.len() as u32,
            &mut got,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(got as usize)
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn i16le(b: &[u8], o: usize) -> i16 {
    i16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn query(h: &Handle, prop: u32, out: &mut [u8]) -> Option<usize> {
    let mut q = [0u8; 12];
    q[0..4].copy_from_slice(&prop.to_le_bytes());
    ioctl(h, IOCTL_STORAGE_QUERY_PROPERTY, &q, out)
}

fn cstr_at(b: &[u8], off: u32) -> String {
    let o = off as usize;
    if o == 0 || o >= b.len() {
        return String::new();
    }
    let end = b[o..].iter().position(|&c| c == 0).map_or(b.len(), |p| o + p);
    String::from_utf8_lossy(&b[o..end]).trim().to_string()
}

fn bus_name(t: u32) -> &'static str {
    match t {
        1 => "SCSI",
        3 | 11 => "SATA",
        7 => "USB",
        8 => "RAID",
        10 => "SAS",
        12 => "SD",
        13 => "MMC",
        16 => "Storage Spaces",
        17 => "NVMe",
        _ => "Disk",
    }
}

#[derive(Default, Clone)]
struct Health {
    pct: Option<f64>,
    status: Option<&'static str>,
    issues: Vec<String>,
    hours: Option<u64>,
    written_tb: Option<f64>,
    read_tb: Option<f64>,
    temp: Option<f64>,
    spare: Option<u8>,
    source: &'static str,
}

/// NVMe SMART / Health Information log page (0x02), asked through the storage stack.
fn nvme_health(h: &Handle) -> Option<Health> {
    for prop in [PROP_DEVICE_PROTOCOL, PROP_ADAPTER_PROTOCOL] {
        // STORAGE_PROPERTY_QUERY (8) + STORAGE_PROTOCOL_SPECIFIC_DATA (40) + 512 bytes of log.
        let mut buf = vec![0u8; 8 + 40 + 512];
        buf[0..4].copy_from_slice(&prop.to_le_bytes());
        let sd = 8;
        buf[sd..sd + 4].copy_from_slice(&3u32.to_le_bytes()); // ProtocolTypeNvme
        buf[sd + 4..sd + 8].copy_from_slice(&2u32.to_le_bytes()); // NVMeDataTypeLogPage
        buf[sd + 8..sd + 12].copy_from_slice(&2u32.to_le_bytes()); // log page 2: SMART / Health
        buf[sd + 16..sd + 20].copy_from_slice(&40u32.to_le_bytes()); // ProtocolDataOffset
        buf[sd + 20..sd + 24].copy_from_slice(&512u32.to_le_bytes()); // ProtocolDataLength
        let input = buf.clone();
        if ioctl(h, IOCTL_STORAGE_QUERY_PROPERTY, &input, &mut buf).is_none() {
            continue;
        }
        // Output: STORAGE_PROTOCOL_DATA_DESCRIPTOR = Version, Size, then the protocol data block.
        let off = u32le(&buf, sd + 16) as usize;
        let len = u32le(&buf, sd + 20) as usize;
        let at = sd + off;
        if len < 512 || at + 512 > buf.len() {
            continue;
        }
        let l = &buf[at..at + 512];
        let warn = l[0];
        let kelvin = u16le(l, 1) as f64;
        let spare = l[3];
        let spare_thresh = l[4];
        let used = l[5] as f64;
        let units = |o: usize| u64le(l, o) as f64 * 512_000.0 / 1e12;
        let media_err = u64le(l, 160);
        let mut issues = Vec::new();
        if warn & 0x01 != 0 || (spare_thresh > 0 && spare < spare_thresh) {
            issues.push(format!("spare blocks low ({spare}% left)"));
        }
        if warn & 0x02 != 0 {
            issues.push("temperature over its limit".into());
        }
        if warn & 0x04 != 0 {
            issues.push("reliability degraded".into());
        }
        if warn & 0x08 != 0 {
            issues.push("switched to read-only".into());
        }
        if media_err > 0 {
            issues.push(format!("{media_err} media errors"));
        }
        let pct = (100.0 - used).max(0.0);
        let status = if warn & 0x0C != 0 {
            "bad"
        } else if !issues.is_empty() || pct <= 10.0 {
            "caution"
        } else {
            "good"
        };
        return Some(Health {
            pct: Some(pct),
            status: Some(status),
            issues,
            hours: Some(u64le(l, 128)),
            written_tb: Some(units(48)),
            read_tb: Some(units(32)),
            temp: (kelvin > 200.0).then_some(kelvin - 273.15),
            spare: Some(spare),
            source: "nvme",
        });
    }
    None
}

/// One ATA SMART read through SMART_RCV_DRIVE_DATA. `feature` 0xD0 = values, 0xD1 = thresholds.
fn smart_read(h: &Handle, drive: u32, feature: u8) -> Option<[u8; 512]> {
    // SENDCMDINPARAMS (packed, 33 bytes): cBufferSize, IDEREGS[8], bDriveNumber, 3 + 16 reserved, bBuffer[1].
    let mut inp = [0u8; 33];
    inp[0..4].copy_from_slice(&512u32.to_le_bytes());
    inp[4] = feature; // features
    inp[5] = 1; // sector count
    inp[6] = 1; // sector number
    inp[7] = 0x4F; // cyl low
    inp[8] = 0xC2; // cyl high
    inp[9] = 0xA0 | (((drive & 1) as u8) << 4); // drive/head
    inp[10] = 0xB0; // SMART
    inp[12] = drive as u8;
    // SENDCMDOUTPARAMS: cBufferSize (4) + DRIVERSTATUS (12) + 512 data.
    let mut out = vec![0u8; 16 + 512];
    ioctl(h, SMART_RCV_DRIVE_DATA, &inp, &mut out)?;
    if out[4] != 0 {
        return None;
    }
    let mut d = [0u8; 512];
    d.copy_from_slice(&out[16..528]);
    Some(d)
}

struct Attr {
    id: u8,
    cur: u8,
    raw: u64,
}

fn attrs(d: &[u8; 512]) -> Vec<Attr> {
    (0..30)
        .filter_map(|i| {
            let o = 2 + i * 12;
            let id = d[o];
            if id == 0 {
                return None;
            }
            let mut raw = [0u8; 8];
            raw[..6].copy_from_slice(&d[o + 5..o + 11]);
            Some(Attr { id, cur: d[o + 3], raw: u64::from_le_bytes(raw) })
        })
        .collect()
}

fn ata_health(h: &Handle, drive: u32, ssd: bool) -> Option<Health> {
    let vals = smart_read(h, drive, 0xD0)?;
    let a = attrs(&vals);
    if a.is_empty() {
        return None;
    }
    let thr: Vec<(u8, u8)> = smart_read(h, drive, 0xD1)
        .map(|t| (0..30).map(|i| (t[2 + i * 12], t[3 + i * 12])).filter(|(id, _)| *id != 0).collect())
        .unwrap_or_default();
    let get = |id: u8| a.iter().find(|x| x.id == id);
    let mut issues = Vec::new();
    let mut failing = false;
    for x in &a {
        if let Some((_, t)) = thr.iter().find(|(id, _)| *id == x.id) {
            if *t > 0 && x.cur > 0 && x.cur <= *t {
                failing = true;
                issues.push(format!("SMART attribute {} is past its failure threshold", x.id));
            }
        }
    }
    for (id, what) in [(5u8, "reallocated sectors"), (197, "sectors waiting to be remapped"), (198, "unreadable sectors")] {
        if let Some(x) = get(id) {
            let n = x.raw & 0xFFFF_FFFF;
            if n > 0 {
                issues.push(format!("{n} {what}"));
            }
        }
    }
    // Remaining life for SSDs: the first wear attribute the drive has, as its normalised value (100 = new).
    let pct = if ssd {
        [231u8, 169, 202, 177, 233, 173].iter().find_map(|id| get(*id).map(|x| x.cur.min(100) as f64))
    } else {
        None
    };
    let status = if failing {
        "bad"
    } else if !issues.is_empty() || pct.map_or(false, |p| p <= 10.0) {
        "caution"
    } else {
        "good"
    };
    let temp = [194u8, 190]
        .iter()
        .find_map(|id| get(*id).map(|x| (x.raw & 0xFF) as f64))
        .filter(|t| *t > 0.0 && *t < 120.0);
    Some(Health {
        pct,
        status: Some(status),
        issues,
        hours: get(9).map(|x| x.raw & 0xFFFF_FFFF),
        written_tb: None,
        read_tb: None,
        temp,
        spare: None,
        source: "smart",
    })
}

struct Disk {
    n: u32,
    h: Handle,
    full: bool,
    model: String,
    bus: &'static str,
    kind: &'static str,
    size_gb: f64,
    health: Option<Health>,
    health_at: Option<Instant>,
    temp: Option<f64>,
    temp_warn: Option<f64>,
    temp_crit: Option<f64>,
    temp_at: Option<Instant>,
    asleep: bool,
    perf: Option<(i64, i64, i64, i64, Instant)>,
    rate: (Option<f64>, Option<f64>, Option<f64>),
}

impl Disk {
    fn open(n: u32) -> Option<Disk> {
        let path = format!(r"\\.\PhysicalDrive{n}");
        let (h, full) = match open(&path, GENERIC_READ | GENERIC_WRITE) {
            Some(h) => (h, true),
            None => (open(&path, 0)?, false),
        };
        let mut b = vec![0u8; 1024];
        let got = query(&h, PROP_DEVICE, &mut b)?;
        if got < 36 {
            return None;
        }
        let bus_t = u32le(&b, 28);
        if bus_t == 14 || bus_t == 15 {
            return None; // virtual and file-backed disks
        }
        let vendor = cstr_at(&b, u32le(&b, 12));
        let product = cstr_at(&b, u32le(&b, 16));
        let model = if vendor.is_empty() || product.starts_with(&vendor) { product } else { format!("{vendor} {product}") };
        let model = model.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut sp = [0u8; 16];
        let seek = query(&h, PROP_SEEK_PENALTY, &mut sp).filter(|g| *g >= 9).map(|_| sp[8] != 0);
        let bus = bus_name(bus_t);
        let kind = if bus_t == 17 {
            "nvme"
        } else if seek == Some(true) {
            "hdd"
        } else if seek == Some(false) {
            "ssd"
        } else {
            "disk"
        };
        let mut len = [0u8; 8];
        let size_gb = ioctl(&h, IOCTL_DISK_GET_LENGTH_INFO, &[], &mut len).map_or(0.0, |_| u64le(&len, 0) as f64 / 1e9);
        Some(Disk {
            n,
            h,
            full,
            model,
            bus,
            kind,
            size_gb,
            health: None,
            health_at: None,
            temp: None,
            temp_warn: None,
            temp_crit: None,
            temp_at: None,
            asleep: false,
            perf: None,
            rate: (None, None, None),
        })
    }

    fn sleeping(&self) -> bool {
        if self.kind != "hdd" {
            return false;
        }
        let mut on = 1i32;
        unsafe { GetDevicePowerState(self.h.0, &mut on) != 0 && on == 0 }
    }

    fn read_temp(&mut self) {
        let mut b = vec![0u8; 512];
        if let Some(got) = query(&self.h, PROP_TEMPERATURE, &mut b).filter(|g| *g >= 24) {
            let crit = i16le(&b, 8);
            let warn = i16le(&b, 10);
            let count = u16le(&b, 12) as usize;
            self.temp_crit = (crit > 0).then_some(crit as f64);
            self.temp_warn = (warn > 0).then_some(warn as f64);
            if count > 0 && got >= 24 + 20 {
                let t = i16le(&b, 24 + 2);
                if t > 0 && t < 150 {
                    self.temp = Some(t as f64);
                    return;
                }
            }
        }
        self.temp = self.health.as_ref().and_then(|h| h.temp);
    }

    fn read_health(&mut self) {
        if !self.full {
            return;
        }
        self.health = if self.kind == "nvme" {
            nvme_health(&self.h)
        } else {
            ata_health(&self.h, self.n, self.kind == "ssd").or_else(|| nvme_health(&self.h))
        };
    }

    fn read_perf(&mut self) {
        let mut b = [0u8; 88];
        if ioctl(&self.h, IOCTL_DISK_PERFORMANCE, &[], &mut b).is_none() {
            self.rate = (None, None, None);
            return;
        }
        let (rd, wr, idle, qt) = (u64le(&b, 0) as i64, u64le(&b, 8) as i64, u64le(&b, 32) as i64, u64le(&b, 56) as i64);
        let now = Instant::now();
        if let Some((prd, pwr, pidle, pqt, at)) = self.perf {
            let dt = now.duration_since(at).as_secs_f64();
            if dt > 0.05 {
                let busy = if qt > pqt { Some((1.0 - (idle - pidle) as f64 / (qt - pqt) as f64).clamp(0.0, 1.0) * 100.0) } else { None };
                self.rate = (Some(((rd - prd).max(0)) as f64 / dt), Some(((wr - pwr).max(0)) as f64 / dt), busy);
            }
        }
        self.perf = Some((rd, wr, idle, qt, now));
    }
}

struct Volume {
    letter: char,
    label: String,
    disk: u32,
    total_gb: f64,
    free_gb: f64,
}

fn volumes() -> Vec<Volume> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = wide(&format!("{letter}:\\"));
        let t = unsafe { GetDriveTypeW(root.as_ptr()) };
        if t != 2 && t != 3 {
            continue; // removable or fixed only
        }
        let Some(h) = open(&format!(r"\\.\{letter}:"), 0) else { continue };
        let mut ext = [0u8; 8 + 24 * 4];
        if ioctl(&h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut ext).is_none() || u32le(&ext, 0) == 0 {
            continue;
        }
        let disk = u32le(&ext, 8);
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        if unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
            continue;
        }
        let mut name = [0u16; 128];
        let ok = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                name.as_mut_ptr(),
                name.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };
        let label = if ok != 0 {
            let n = name.iter().position(|&c| c == 0).unwrap_or(0);
            String::from_utf16_lossy(&name[..n])
        } else {
            String::new()
        };
        out.push(Volume { letter, label, disk, total_gb: total as f64 / 1e9, free_gb: free as f64 / 1e9 });
    }
    out
}

pub struct Disks {
    disks: Vec<Disk>,
    vols: Vec<Volume>,
    vols_at: Option<Instant>,
    found: bool,
}

fn due(at: Option<Instant>, every: f64) -> bool {
    at.map_or(true, |t| t.elapsed().as_secs_f64() >= every)
}

fn r1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

impl Disks {
    pub fn new() -> Self {
        Disks { disks: Vec::new(), vols: Vec::new(), vols_at: None, found: false }
    }

    /// Close every device handle (the sampler is idle). Health and temperatures are read again on wake.
    pub fn release(&mut self) {
        self.disks.clear();
        self.found = false;
    }

    fn discover(&mut self) {
        self.disks = (0..32).filter_map(Disk::open).collect();
        self.found = true;
    }

    pub fn read(&mut self) -> Value {
        if !self.found {
            self.discover();
        }
        if due(self.vols_at, VOLS_EVERY) {
            self.vols = volumes();
            self.vols_at = Some(Instant::now());
        }
        let mut list = Vec::new();
        for d in &mut self.disks {
            d.read_perf();
            d.asleep = d.sleeping();
            if !d.asleep {
                if due(d.health_at, HEALTH_EVERY) {
                    d.read_health();
                    d.health_at = Some(Instant::now());
                }
                if due(d.temp_at, TEMP_EVERY) {
                    d.read_temp();
                    d.temp_at = Some(Instant::now());
                }
            }
            let h = d.health.clone().unwrap_or_default();
            let vols: Vec<Value> = self
                .vols
                .iter()
                .filter(|v| v.disk == d.n)
                .map(|v| json!({"letter": v.letter.to_string(), "label": v.label, "total_gb": r1(v.total_gb), "free_gb": r1(v.free_gb)}))
                .collect();
            list.push(json!({
                "n": d.n,
                "model": d.model,
                "bus": d.bus,
                "kind": d.kind,
                "size_gb": r1(d.size_gb),
                "temp": d.temp.map(r1),
                "temp_warn": d.temp_warn,
                "temp_crit": d.temp_crit,
                "asleep": d.asleep,
                "health_pct": h.pct.map(r1),
                "status": h.status,
                "issues": h.issues,
                "hours": h.hours,
                "written_tb": h.written_tb.map(|v| (v * 100.0).round() / 100.0),
                "read_tb": h.read_tb.map(|v| (v * 100.0).round() / 100.0),
                "spare_pct": h.spare,
                "health_source": if d.full { Some(h.source).filter(|s| !s.is_empty()) } else { None },
                "read_bps": d.rate.0.map(|v| v.round()),
                "write_bps": d.rate.1.map(|v| v.round()),
                "busy_pct": d.rate.2.map(r1),
                "vols": vols,
            }));
        }
        Value::Array(list)
    }
}
