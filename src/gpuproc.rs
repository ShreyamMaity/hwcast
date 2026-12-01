//! Which process holds how much GPU memory and how busy it keeps each card.
//!
//! The numbers come from the Windows GPU performance counters (the ones Task Manager
//! reads), so they work for any vendor, need no driver of their own, and cover every
//! API: Direct3D, Vulkan, OpenGL and CUDA. Each counter instance names its adapter by
//! LUID; the adapter's PCI bus number ties it to the card NVML or ADL reported.

use crate::live::Live;
use crate::procinfo::{Cache, GB};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::ffi::c_void;

#[repr(C)]
#[derive(Clone, Copy)]
union Num {
    large: i64,
    double: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Fmt {
    status: u32,
    v: Num,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Item {
    name: *const u16,
    v: Fmt,
}

#[link(name = "pdh")]
extern "system" {
    fn PdhOpenQueryW(source: *const u16, user: usize, query: *mut isize) -> u32;
    fn PdhAddEnglishCounterW(query: isize, path: *const u16, user: usize, counter: *mut isize) -> u32;
    fn PdhCollectQueryData(query: isize) -> u32;
    fn PdhGetFormattedCounterArrayW(counter: isize, format: u32, size: *mut u32, count: *mut u32, items: *mut Item) -> u32;
    fn PdhCloseQuery(query: isize) -> u32;
}

const PDH_FMT_DOUBLE: u32 = 0x200;
const PDH_FMT_LARGE: u32 = 0x400;
const PDH_FMT_NOCAP100: u32 = 0x8000;
const PDH_MORE_DATA: u32 = 0x8000_07D2;

#[repr(C)]
struct OpenFromLuid {
    low: u32,
    high: i32,
    handle: u32,
}

#[repr(C)]
struct QueryAdapterInfo {
    handle: u32,
    kind: u32,
    data: *mut c_void,
    size: u32,
}

#[link(name = "gdi32")]
extern "system" {
    fn D3DKMTOpenAdapterFromLuid(arg: *mut OpenFromLuid) -> i32;
    fn D3DKMTQueryAdapterInfo(arg: *mut QueryAdapterInfo) -> i32;
    fn D3DKMTCloseAdapter(arg: *const u32) -> i32;
}

/// PCI bus number of the adapter behind a LUID, or None for software and virtual adapters.
fn luid_bus(luid: u64) -> Option<u32> {
    const ADAPTER_ADDRESS: u32 = 6;
    unsafe {
        let mut open = OpenFromLuid { low: luid as u32, high: (luid >> 32) as i32, handle: 0 };
        if D3DKMTOpenAdapterFromLuid(&mut open) < 0 {
            return None;
        }
        let mut addr = [u32::MAX; 3]; // bus, device, function
        let mut q = QueryAdapterInfo { handle: open.handle, kind: ADAPTER_ADDRESS, data: addr.as_mut_ptr() as _, size: 12 };
        let rc = D3DKMTQueryAdapterInfo(&mut q);
        D3DKMTCloseAdapter(&open.handle);
        (rc >= 0 && addr[0] != u32::MAX).then_some(addr[0])
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct Query {
    q: isize,
    local: isize,
    nonlocal: isize,
    commit: isize,
    engine: isize,
    adapter: isize,
    /// The preferred per-process counters were missing, so the older ones are in use.
    /// Those count surfaces shared between processes more than once.
    overlap: bool,
    buf: Vec<u64>,
}

impl Query {
    fn open() -> Option<Self> {
        let mut q = 0isize;
        if unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut q) } != 0 {
            return None;
        }
        let add = |path: &str| {
            let mut c = 0isize;
            (unsafe { PdhAddEnglishCounterW(q, wide(path).as_ptr(), 0, &mut c) } == 0).then_some(c)
        };
        let local = add(r"\GPU Process Memory(*)\Local Usage");
        let nonlocal = add(r"\GPU Process Memory(*)\Non Local Usage");
        let overlap = local.is_none();
        let me = Query {
            q,
            local: local.or_else(|| add(r"\GPU Process Memory(*)\Dedicated Usage")).unwrap_or(0),
            nonlocal: nonlocal.or_else(|| add(r"\GPU Process Memory(*)\Shared Usage")).unwrap_or(0),
            commit: add(r"\GPU Process Memory(*)\Total Committed").unwrap_or(0),
            engine: add(r"\GPU Engine(*)\Utilization Percentage").unwrap_or(0),
            adapter: add(r"\GPU Adapter Memory(*)\Dedicated Usage").unwrap_or(0),
            overlap,
            buf: vec![0; 1 << 14],
        };
        if me.local == 0 {
            return None; // no GPU counters on this Windows (older than 10 1709, or no WDDM 2 driver)
        }
        unsafe { PdhCollectQueryData(q) };
        Some(me)
    }

    fn read(&mut self, counter: isize, format: u32) -> Vec<(String, f64)> {
        let mut out = Vec::new();
        if counter == 0 {
            return out;
        }
        let mut count = 0u32;
        loop {
            let mut size = (self.buf.len() * 8) as u32;
            let rc = unsafe { PdhGetFormattedCounterArrayW(counter, format, &mut size, &mut count, self.buf.as_mut_ptr() as _) };
            if rc == PDH_MORE_DATA {
                self.buf.resize(size as usize / 8 + 64, 0);
                continue;
            }
            if rc != 0 {
                return out;
            }
            break;
        }
        let items = unsafe { std::slice::from_raw_parts(self.buf.as_ptr() as *const Item, count as usize) };
        for it in items {
            if it.v.status > 1 || it.name.is_null() {
                continue;
            }
            let name = unsafe {
                let mut n = 0;
                while *it.name.add(n) != 0 {
                    n += 1;
                }
                String::from_utf16_lossy(std::slice::from_raw_parts(it.name, n))
            };
            let v = unsafe { if format & PDH_FMT_DOUBLE != 0 { it.v.v.double } else { it.v.v.large as f64 } };
            out.push((name, v));
        }
        out
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.q) };
    }
}

/// "pid_1234_luid_0x00000000_0x0001ADC1_phys_0_eng_3_engtype_VideoDecode" ->
/// (pid, luid, engine node, engine type). Adapter instances have no pid (None).
fn parse(name: &str) -> Option<(Option<u32>, u64, u32, &str)> {
    let hex = |s: &str| u64::from_str_radix(s.trim_start_matches("0x").trim_start_matches("0X"), 16).ok();
    let at = name.find("luid_")?;
    let mut parts = name[at + 5..].splitn(3, '_');
    let luid = hex(parts.next()?)? << 32 | hex(parts.next()?)?;
    let pid = name.strip_prefix("pid_").and_then(|r| r.split('_').next()).and_then(|p| p.parse().ok());
    let node = name.find("_eng_").and_then(|i| name[i + 5..].split('_').next()).and_then(|n| n.parse().ok()).unwrap_or(0);
    let kind = name.find("engtype_").map(|i| &name[i + 8..]).unwrap_or("");
    Some((pid, luid, node, kind))
}

fn engine_label(kind: &str) -> String {
    match kind.to_ascii_lowercase().as_str() {
        "3d" => "3D".into(),
        "videodecode" => "video decode".into(),
        "videoencode" => "video encode".into(),
        "videoprocessing" => "video processing".into(),
        "cuda" => "CUDA".into(),
        "" => "engine".into(),
        other => other.trim_end_matches(|c: char| c == '_' || c.is_ascii_digit()).replace('_', " "),
    }
}

#[derive(Default)]
struct Proc {
    local: f64,
    nonlocal: f64,
    commit: Option<f64>,
    nodes: HashMap<u32, (String, f64)>,
}

pub struct GpuProcs {
    q: Option<Query>,
    failed: bool,
    bus: HashMap<u64, Option<u32>>,
    cache: Cache,
    /// The process fields of the last reading, per GPU index, reused between readings.
    last: Vec<(Value, Map<String, Value>)>,
    /// Milliseconds the last reading took.
    pub cost_ms: f64,
}

const FIELDS: [&str; 5] = ["procs", "proc_kinds", "procs_vram_gb", "procs_shared_gb", "procs_note"];

fn round(v: f64, places: i32) -> f64 {
    let m = 10f64.powi(places);
    (v * m).round() / m
}

impl GpuProcs {
    pub fn new() -> Self {
        GpuProcs { q: None, failed: false, bus: HashMap::new(), cache: Cache::new(), last: Vec::new(), cost_ms: 0.0 }
    }

    /// Close the counter query and drop cached process details while nobody is watching.
    pub fn release(&mut self) {
        self.q = None;
        self.failed = false;
        self.bus.clear();
        self.cache = Cache::new();
        self.last.clear();
    }

    /// Start the counters so the first real sample has a rate to report.
    pub fn prime(&mut self) {
        if self.q.is_none() && !self.failed {
            self.q = Query::open();
            self.failed = self.q.is_none();
        }
    }

    /// Add `procs` and its totals to each GPU entry the counters can be matched to.
    /// The counters are read when `fresh` is set (or nothing is held yet); in between,
    /// the previous reading is repeated, which keeps the cost per second low.
    pub fn attach(&mut self, gpus: &mut [Value], names: &HashMap<u32, String>, live: &Live, fresh: bool) {
        if gpus.is_empty() {
            return;
        }
        if !fresh && !self.last.is_empty() {
            for g in gpus.iter_mut() {
                if let Some((_, fields)) = self.last.iter().find(|(i, _)| *i == g["index"]) {
                    for (k, v) in fields {
                        g[k.as_str()] = v.clone();
                    }
                }
            }
            return;
        }
        let started = std::time::Instant::now();
        self.read(gpus, names, live);
        self.last = gpus
            .iter()
            .map(|g| (g["index"].clone(), FIELDS.iter().filter(|k| !g[**k].is_null()).map(|k| (k.to_string(), g[*k].clone())).collect()))
            .collect();
        self.cost_ms = started.elapsed().as_secs_f64() * 1000.0;
    }

    fn read(&mut self, gpus: &mut [Value], names: &HashMap<u32, String>, live: &Live) {
        self.prime();
        let Some(q) = self.q.as_mut() else {
            for g in gpus.iter_mut() {
                g["procs_note"] = json!("Windows GPU performance counters are not available");
            }
            return;
        };
        unsafe { PdhCollectQueryData(q.q) };
        let mut procs: HashMap<u64, HashMap<u32, Proc>> = HashMap::new();
        let (c_local, c_nonlocal, c_commit, c_engine, c_adapter) = (q.local, q.nonlocal, q.commit, q.engine, q.adapter);
        for (name, v) in q.read(c_local, PDH_FMT_LARGE) {
            if let Some((Some(pid), luid, _, _)) = parse(&name) {
                procs.entry(luid).or_default().entry(pid).or_default().local += v;
            }
        }
        for (name, v) in q.read(c_nonlocal, PDH_FMT_LARGE) {
            if let Some((Some(pid), luid, _, _)) = parse(&name) {
                procs.entry(luid).or_default().entry(pid).or_default().nonlocal += v;
            }
        }
        for (name, v) in q.read(c_commit, PDH_FMT_LARGE) {
            if let Some((Some(pid), luid, _, _)) = parse(&name) {
                let p = procs.entry(luid).or_default().entry(pid).or_default();
                p.commit = Some(p.commit.unwrap_or(0.0) + v);
            }
        }
        for (name, v) in q.read(c_engine, PDH_FMT_DOUBLE | PDH_FMT_NOCAP100) {
            if !(0.0..=1000.0).contains(&v) {
                continue;
            }
            if let Some((Some(pid), luid, node, kind)) = parse(&name) {
                let p = procs.entry(luid).or_default().entry(pid).or_default();
                p.nodes.entry(node).or_insert_with(|| (engine_label(kind), 0.0)).1 += v;
            }
        }
        let mut adapters: HashMap<u64, f64> = HashMap::new();
        for (name, v) in q.read(c_adapter, PDH_FMT_LARGE) {
            if let Some((_, luid, _, _)) = parse(&name) {
                *adapters.entry(luid).or_default() += v;
            }
        }
        let overlap = q.overlap;

        // Tie each counter adapter to a card by PCI bus number.
        let mut of_gpu: Vec<Option<u64>> = vec![None; gpus.len()];
        for &luid in adapters.keys().chain(procs.keys()) {
            let bus = *self.bus.entry(luid).or_insert_with(|| luid_bus(luid));
            if let Some(i) = gpus.iter().position(|g| bus.is_some() && g["bus"].as_u64() == bus.map(u64::from)) {
                of_gpu[i] = Some(luid);
            }
        }
        // If Windows would not say where the adapters sit, pair them by memory in use:
        // the adapter counter and the driver's own figure describe the same card.
        if of_gpu.iter().all(Option::is_none) {
            let mut taken = Vec::new();
            for (i, g) in gpus.iter().enumerate() {
                let Some(used) = g["vram_used_gb"].as_f64() else { continue };
                let best = adapters
                    .iter()
                    .filter(|(l, _)| !taken.contains(*l))
                    .map(|(l, b)| (*l, (b / GB - used).abs()))
                    .min_by(|a, b| a.1.total_cmp(&b.1));
                if let Some((luid, diff)) = best {
                    if diff < 0.3 + used * 0.15 {
                        of_gpu[i] = Some(luid);
                        taken.push(luid);
                    }
                }
            }
        }

        // A process can sit on more than one card (a model split across GPUs), so model
        // sizes are judged against what it holds on all of them together.
        let mut whole: HashMap<u32, (f64, u32)> = HashMap::new();
        for luid in of_gpu.iter().flatten() {
            for (&pid, p) in procs.get(luid).into_iter().flatten() {
                if p.local >= 64e6 {
                    let w = whole.entry(pid).or_default();
                    w.0 += p.local;
                    w.1 += 1;
                }
            }
        }

        let mut seen = Vec::new();
        let mut budget = 6u32; // new processes examined per sample, so a busy desktop cannot stall it
        for (i, g) in gpus.iter_mut().enumerate() {
            let Some(luid) = of_gpu[i] else {
                g["procs_note"] = json!("Windows lists no GPU counters for this card");
                continue;
            };
            let total = g["vram_total_gb"].as_f64();
            // Integrated graphics have next to no memory of their own; what they use is system RAM.
            let mut rows = Vec::new();
            let mut kinds: Map<String, Value> = Map::new();
            let (mut sum_local, mut sum_nonlocal) = (0.0, 0.0);
            for (&pid, p) in procs.get(&luid).into_iter().flatten() {
                let util = p.nodes.values().map(|n| n.1).fold(0.0f64, f64::max).min(100.0);
                if p.local < 4e6 && p.nonlocal < 4e6 && util < 1.0 {
                    continue;
                }
                seen.push(pid);
                sum_local += p.local;
                sum_nonlocal += p.nonlocal;
                let (all, cards) = whole.get(&pid).copied().unwrap_or((p.local, 1));
                let info = self.cache.get(pid, names.get(&pid), all, &mut budget);
                let mut engines: HashMap<&str, f64> = HashMap::new();
                for (label, v) in p.nodes.values() {
                    let e = engines.entry(label.as_str()).or_default();
                    *e = e.max(*v);
                }
                let mut engines: Vec<(&str, f64)> = engines.into_iter().filter(|e| e.1 >= 1.0).collect();
                engines.sort_by(|a, b| b.1.total_cmp(&a.1));
                let paged = match p.commit {
                    Some(c) if !overlap => Some((c - p.local - p.nonlocal).max(0.0) / GB),
                    _ => None,
                };
                let vram_gb = p.local / GB;
                *kinds.entry(info.kind).or_insert(json!(0.0)) = json!(kinds.get(info.kind).and_then(Value::as_f64).unwrap_or(0.0) + vram_gb);
                let mut row = json!({
                    "pid": pid,
                    "name": info.name,
                    "kind": info.kind,
                    "tags": info.tags,
                    "vram_gb": round(vram_gb, 3),
                    "shared_gb": round(p.nonlocal / GB, 3),
                    "commit_gb": p.commit.map(|c| round(c / GB, 3)),
                    "paged_gb": paged.map(|v| round(v, 3)),
                    "util": util.round(),
                    "engines": engines.iter().take(3).map(|e| json!([e.0, e.1.min(100.0).round()])).collect::<Vec<_>>(),
                });
                if let Some(mut m) = info.model_json(all / GB) {
                    if cards > 1 {
                        m["gpus"] = json!(cards);
                        m["total_vram_gb"] = json!(round(all / GB, 3));
                    }
                    row["model"] = m;
                }
                if info.kind == "ai" {
                    if let Some(s) = live.result(pid, info) {
                        row["server"] = s;
                    }
                }
                rows.push((p.local, util, row));
            }
            rows.sort_by(|a, b| b.0.total_cmp(&a.0));
            // Keep the list short for the wire: the biggest holders plus anything busy.
            let rows: Vec<Value> = rows.into_iter().enumerate().filter(|(n, r)| *n < 16 || r.1 >= 5.0).map(|(_, r)| r.2).collect();
            for v in kinds.values_mut() {
                *v = json!(round(v.as_f64().unwrap_or(0.0), 3));
            }
            g["procs"] = json!(rows);
            g["proc_kinds"] = Value::Object(kinds);
            g["procs_vram_gb"] = json!(round(sum_local / GB, 3));
            g["procs_shared_gb"] = json!(round(sum_nonlocal / GB, 3));
            if overlap {
                g["procs_note"] = json!("Older Windows counters in use: memory shared between processes is counted once per process, so rows can add up to more than the card holds");
            }
            if let (Some(t), Some(a)) = (total, adapters.get(&luid)) {
                if g["vram_used_gb"].is_null() && t > 0.0 {
                    g["vram_used_gb"] = json!(a / GB);
                }
            }
        }
        self.cache.retain(&seen);
        live.keep(&seen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_instance_names() {
        let p = parse("pid_1234_luid_0x00000000_0x0001ADC1_phys_0").unwrap();
        assert_eq!((p.0, p.1), (Some(1234), 0x1ADC1));
        let e = parse("pid_77_luid_0x00000001_0x0000ed8e_phys_0_eng_3_engtype_VideoDecode").unwrap();
        assert_eq!((e.0, e.1, e.2, e.3), (Some(77), 0x1_0000_ED8E, 3, "VideoDecode"));
        let a = parse("luid_0x00000000_0x0001ADC1_phys_0").unwrap();
        assert_eq!((a.0, a.1), (None, 0x1ADC1));
        assert!(parse("nonsense").is_none());
    }

    #[test]
    fn engine_names() {
        assert_eq!(engine_label("3D"), "3D");
        assert_eq!(engine_label("VideoEncode"), "video encode");
        assert_eq!(engine_label("Security_1"), "security");
        assert_eq!(engine_label("Copy"), "copy");
    }
}
