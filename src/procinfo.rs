//! What a GPU process is: its name, which graphics and AI runtimes it has loaded, and
//! which model file it holds. Everything here is read from outside the process (module
//! list, command line, memory-mapped files, the model file's own header); nothing is
//! read out of the process's memory. Results are cached per process.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

pub const GB: f64 = 1073741824.0;
const MIB: u64 = 1 << 20;

type Handle = *mut c_void;

#[repr(C)]
struct MemInfo {
    base: usize,
    alloc_base: usize,
    alloc_protect: u32,
    partition: u16,
    size: usize,
    state: u32,
    protect: u32,
    kind: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn CloseHandle(h: Handle) -> i32;
    fn QueryFullProcessImageNameW(h: Handle, flags: u32, name: *mut u16, size: *mut u32) -> i32;
    fn VirtualQueryEx(h: Handle, addr: *const c_void, info: *mut MemInfo, len: usize) -> usize;
    fn QueryDosDeviceW(device: *const u16, target: *mut u16, max: u32) -> u32;
    fn K32EnumProcessModulesEx(h: Handle, mods: *mut Handle, cb: u32, needed: *mut u32, filter: u32) -> i32;
    fn K32GetModuleBaseNameW(h: Handle, module: Handle, name: *mut u16, size: u32) -> u32;
    fn K32GetMappedFileNameW(h: Handle, addr: *const c_void, name: *mut u16, size: u32) -> u32;
}

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryInformationProcess(h: Handle, class: u32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
}

const QUERY_INFORMATION: u32 = 0x0400;
const VM_READ: u32 = 0x0010;
const QUERY_LIMITED: u32 = 0x1000;
const MEM_COMMIT: u32 = 0x1000;
const MEM_MAPPED: u32 = 0x40000;

/// File types that hold model weights.
const MODEL_EXT: [&str; 11] = ["gguf", "ggml", "safetensors", "onnx", "pt", "pth", "bin", "engine", "plan", "tflite", "ckpt"];

pub struct Gguf {
    pub arch: String,
    pub name: Option<String>,
    pub quant: Option<String>,
    pub layers: Option<u64>,
    pub kind: &'static str,
    /// Bytes of KV cache one context token costs at f16, when the header allows the maths.
    pub kv_per_token: Option<f64>,
}

pub struct Model {
    pub name: String,
    pub confirmed: bool,
    pub how: String,
    pub file_gb: f64,
    pub gguf: Option<Gguf>,
}

pub struct Info {
    pub name: String,
    /// Lower-case executable name without ".exe".
    pub exe: String,
    pub kind: &'static str,
    pub tags: Vec<&'static str>,
    pub model: Option<Model>,
    pub more_models: usize,
    pub ctx: Option<u64>,
    pub gpu_layers: Option<u64>,
    /// The server unloads its model when idle; some status requests would keep it awake.
    pub sleep_idle: bool,
    /// An Ollama runner: its parent process answers status questions.
    pub runner: bool,
    pub parent: u32,
    scanned: Option<Instant>,
    vram_at_scan: f64,
}

impl Info {
    /// The model as the snapshot shows it. Sizes are estimates from the model file and
    /// the launch settings, and only given when they fit inside what the process holds.
    pub fn model_json(&self, vram_gb: f64) -> Option<Value> {
        let m = self.model.as_ref()?;
        let mut v = json!({
            "name": m.name,
            "confirmed": m.confirmed,
            "how": m.how,
            "file_gb": round3(m.file_gb),
            "more": self.more_models,
        });
        let Some(g) = &m.gguf else {
            v["kind"] = json!("Model");
            return Some(v);
        };
        v["kind"] = json!(g.kind);
        v["arch"] = json!(g.arch);
        v["quant"] = json!(g.quant);
        v["layers"] = json!(g.layers);
        v["gpu_layers"] = json!(self.gpu_layers);
        v["ctx"] = json!(self.ctx);
        // llama.cpp counts the output layer too, so "all layers" is block count + 1.
        let share = match (self.gpu_layers, g.layers) {
            (Some(n), Some(l)) if n < l + 1 => n as f64 / (l + 1) as f64,
            _ => 1.0,
        };
        let weights = m.file_gb * share;
        let kv = match (g.kv_per_token, self.ctx) {
            (Some(per), Some(ctx)) if ctx > 0 => Some(per * ctx as f64 * share / GB),
            _ => None,
        };
        // A KV estimate that cannot fit means the launch settings seen here are not the
        // whole story (another KV type, a context the server chose itself), so it is dropped.
        let kv = kv.filter(|k| weights + k <= vram_gb * 1.05);
        if weights <= vram_gb * 1.05 {
            v["weights_gb"] = json!(round3(weights.min(vram_gb)));
            v["kv_gb"] = json!(kv.map(round3));
            v["other_gb"] = json!(round3((vram_gb - weights - kv.unwrap_or(0.0)).max(0.0)));
        }
        Some(v)
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

pub struct Cache {
    map: HashMap<u32, Info>,
    gguf: HashMap<String, Option<(String, u64)>>,
    drives: Option<(Instant, Vec<(String, String)>)>,
}

impl Cache {
    pub fn new() -> Self {
        Cache { map: HashMap::new(), gguf: HashMap::new(), drives: None }
    }

    /// Details for one process. A new process is examined at most `budget` times per
    /// sample; until its turn comes it is shown by name only.
    pub fn get(&mut self, pid: u32, fallback: Option<&String>, vram: f64, budget: &mut u32) -> &Info {
        let stale = match self.map.get(&pid) {
            None => true,
            Some(i) => match i.scanned {
                None => true,
                Some(at) => at.elapsed() > Duration::from_secs(120) || (vram - i.vram_at_scan).abs() > (64.0 * MIB as f64).max(i.vram_at_scan * 0.1),
            },
        };
        if stale && *budget > 0 {
            *budget -= 1;
            let mut info = self.scan(pid, fallback);
            info.vram_at_scan = vram;
            self.map.insert(pid, info);
        } else if !self.map.contains_key(&pid) {
            let name = fallback.map(|n| n.trim_end_matches(".exe").to_string()).unwrap_or_else(|| format!("pid {pid}"));
            let exe = name.to_ascii_lowercase();
            self.map.insert(pid, Info { kind: kind_of(&exe, &[], false), name, exe, tags: Vec::new(), model: None, more_models: 0, ctx: None, gpu_layers: None, sleep_idle: false, runner: false, parent: 0, scanned: None, vram_at_scan: vram });
        }
        &self.map[&pid]
    }

    pub fn retain(&mut self, alive: &[u32]) {
        self.map.retain(|pid, _| alive.contains(pid));
    }

    fn scan(&mut self, pid: u32, fallback: Option<&String>) -> Info {
        let mut name = fallback.map(|n| n.trim_end_matches(".exe").to_string()).unwrap_or_else(|| format!("pid {pid}"));
        let mut modules = Vec::new();
        let mut cmd = Vec::new();
        let mut mapped = Vec::new();
        let mut parent = 0u32;
        unsafe {
            let full = OpenProcess(QUERY_INFORMATION | VM_READ, 0, pid);
            let h = if full.is_null() { OpenProcess(QUERY_LIMITED, 0, pid) } else { full };
            if !h.is_null() {
                let mut buf = [0u16; 1024];
                let mut len = buf.len() as u32;
                if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 {
                    let path = String::from_utf16_lossy(&buf[..len as usize]);
                    if let Some(stem) = Path::new(&path).file_stem().and_then(|s| s.to_str()) {
                        name = stem.to_string();
                    }
                }
                cmd = split_args(&command_line(h));
                let mut basic = [0usize; 6]; // PROCESS_BASIC_INFORMATION; the parent pid is the last field
                if NtQueryInformationProcess(h, 0, basic.as_mut_ptr() as _, 48, std::ptr::null_mut()) >= 0 {
                    parent = basic[5] as u32;
                }
                if !full.is_null() {
                    modules = module_names(h);
                    let tags = tags_of(&modules);
                    // Walking the address space costs a few milliseconds, so only for
                    // processes that look like they run a model.
                    if tags.iter().any(|t| AI_TAGS.contains(t)) || looks_ai(&name.to_ascii_lowercase()) {
                        let drives = self.drive_map();
                        mapped = mapped_models(h, &drives);
                    }
                }
                CloseHandle(h);
            }
        }
        let exe = name.to_ascii_lowercase();
        let tags = tags_of(&modules);
        let args = Args::read(&cmd);

        // Gather candidate model files with the evidence for each.
        let mut found: Vec<(String, bool, bool, bool)> = Vec::new(); // path, mapped, flag, bare path
        let mut note = |path: &str, kind: u8| {
            let key = path.to_ascii_lowercase();
            let i = match found.iter().position(|f| f.0.to_ascii_lowercase() == key) {
                Some(i) => i,
                None => {
                    found.push((path.to_string(), false, false, false));
                    found.len() - 1
                }
            };
            match kind {
                0 => found[i].1 = true,
                1 => found[i].2 = true,
                _ => found[i].3 = true,
            }
        };
        for p in &mapped {
            note(p, 0);
        }
        for p in &args.models {
            note(p, 1);
        }
        for p in &args.paths {
            note(p, 2);
        }
        // A model saved as "name-00001-of-00003.gguf" parts is one model: fold the parts
        // into the first one, which carries the header.
        let mut merged: Vec<(String, bool, bool, bool, u32)> = Vec::new();
        for (path, is_mapped, is_flag, bare) in found {
            let (first, parts) = split_parts(&path).unwrap_or((path, 1));
            match merged.iter_mut().find(|m| m.0.eq_ignore_ascii_case(&first)) {
                Some(m) => (m.1, m.2, m.3) = (m.1 || is_mapped, m.2 || is_flag, m.3 || bare),
                None => merged.push((first, is_mapped, is_flag, bare, parts)),
            }
        }
        let mut models: Vec<(Model, u8)> = Vec::new();
        for (path, is_mapped, is_flag, _, parts) in &merged {
            let Ok(meta) = std::fs::metadata(path) else { continue };
            if !meta.is_file() {
                continue;
            }
            let all_bytes: u64 = (2..=*parts).filter_map(|n| std::fs::metadata(part_path(path, n, *parts)).ok()).map(|m| m.len()).sum::<u64>() + meta.len();
            let ext = Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            let gguf = self.gguf_of(path, meta.len());
            let ok = match ext.as_str() {
                _ if gguf.is_some() => true,
                "gguf" | "ggml" => false, // named like one but the header says otherwise
                "bin" | "pt" | "pth" | "ckpt" => meta.len() >= 64 * MIB,
                e if MODEL_EXT.contains(&e) => meta.len() >= 4 * MIB,
                _ => false,
            };
            if !ok {
                continue;
            }
            let parsed = gguf.and_then(|_| parse_gguf(path));
            let stem = Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("model");
            let stem = if *parts > 1 { stem[..stem.len() - 15].to_string() } else { stem.to_string() };
            let nice = ollama_name(path).or_else(|| if stem.starts_with("sha256-") { parsed.as_ref().and_then(|g| g.name.clone()) } else { None }).unwrap_or(stem);
            let (how, rank) = match (is_mapped, is_flag) {
                (true, true) => ("mapped file + command line", 3),
                (true, false) => ("mapped file", 2),
                (false, true) => ("command line", 1),
                _ => ("a path on the command line", 0),
            };
            models.push((Model { name: nice, confirmed: *is_mapped, how: how.into(), file_gb: all_bytes as f64 / GB, gguf: parsed }, rank));
        }
        // The best-evidenced model leads; among equals, the largest file.
        models.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.file_gb.total_cmp(&a.0.file_gb)));
        let more = models.len().saturating_sub(1);
        let model = models.into_iter().next().map(|m| m.0);
        let runner = exe.starts_with("ollama") && cmd.iter().any(|a| a == "runner");
        Info {
            kind: kind_of(&exe, &tags, model.is_some()),
            name,
            exe,
            tags,
            model,
            more_models: more,
            ctx: args.ctx,
            gpu_layers: args.gpu_layers,
            sleep_idle: args.sleep_idle,
            runner,
            parent,
            scanned: Some(Instant::now()),
            vram_at_scan: 0.0,
        }
    }

    /// Whether a file starts with the GGUF magic, remembered per path and size.
    fn gguf_of(&mut self, path: &str, size: u64) -> Option<()> {
        let key = path.to_ascii_lowercase();
        if let Some(hit) = self.gguf.get(&key) {
            if hit.as_ref().map_or(true, |h| h.1 == size) {
                return hit.as_ref().map(|_| ());
            }
        }
        let mut magic = [0u8; 4];
        let is = File::open(path).and_then(|mut f| f.read_exact(&mut magic)).is_ok() && &magic == b"GGUF";
        if self.gguf.len() > 512 {
            self.gguf.clear();
        }
        self.gguf.insert(key, is.then(|| (path.to_string(), size)));
        is.then_some(())
    }

    /// "\Device\HarddiskVolume3" -> "C:", refreshed once a minute.
    fn drive_map(&mut self) -> Vec<(String, String)> {
        if let Some((at, m)) = &self.drives {
            if at.elapsed() < Duration::from_secs(60) {
                return m.clone();
            }
        }
        let mut out = Vec::new();
        for letter in b'A'..=b'Z' {
            let dev: Vec<u16> = format!("{}:", letter as char).encode_utf16().chain([0]).collect();
            let mut buf = [0u16; 512];
            let n = unsafe { QueryDosDeviceW(dev.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
            if n > 0 {
                let end = buf.iter().position(|c| *c == 0).unwrap_or(0);
                out.push((String::from_utf16_lossy(&buf[..end]), format!("{}:", letter as char)));
            }
        }
        self.drives = Some((Instant::now(), out.clone()));
        out
    }
}

/// "x-00002-of-00003.gguf" -> ("x-00001-of-00003.gguf", 3).
fn split_parts(path: &str) -> Option<(String, u32)> {
    let dot = path.rfind('.')?;
    let stem = &path[..dot];
    // Compared as bytes: a name with non-ASCII characters must not be sliced mid-character.
    let b = stem.as_bytes();
    let b = b.get(b.len().checked_sub(15)?..)?; // "-00002-of-00003"
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    if b[0] != b'-' || &b[6..10] != b"-of-" || !digits(1..6) || !digits(10..15) {
        return None;
    }
    let total: u32 = std::str::from_utf8(&b[10..15]).ok()?.parse().ok().filter(|n| (2..=999).contains(n))?;
    Some((part_path(path, 1, total), total))
}

fn part_path(any_part: &str, n: u32, total: u32) -> String {
    let dot = any_part.rfind('.').unwrap_or(any_part.len());
    format!("{}-{n:05}-of-{total:05}{}", &any_part[..dot - 15], &any_part[dot..])
}

/// Runtimes whose presence suggests the process runs a model on the GPU.
const AI_TAGS: [&str; 6] = ["CUDA", "ggml", "ONNX Runtime", "PyTorch", "TensorRT", "HIP"];

fn looks_ai(exe: &str) -> bool {
    ["llama-", "llama_", "ollama", "koboldcpp", "lm studio", "whisper", "sd-", "sd.", "comfy", "python", "foundrylocal"].iter().any(|p| exe.starts_with(p))
}

fn kind_of(exe: &str, tags: &[&'static str], has_model: bool) -> &'static str {
    const BROWSERS: [&str; 9] = ["chrome", "msedge", "firefox", "brave", "opera", "vivaldi", "arc", "zen", "librewolf"];
    const SYSTEM: [&str; 14] = [
        "csrss", "system", "explorer", "winlogon", "sihost", "shellexperiencehost", "startmenuexperiencehost", "searchhost", "textinputhost", "lockapp",
        "applicationframehost", "systemsettings", "taskmgr", "shellhost",
    ];
    if exe == "dwm" {
        "compositor"
    } else if ["vmwp", "vmmem", "vmmemwsl"].contains(&exe) {
        "vm"
    } else if BROWSERS.contains(&exe) {
        "browser"
    } else if SYSTEM.contains(&exe) {
        "system"
    } else if has_model
        || tags.iter().any(|t| ["ggml", "PyTorch", "TensorRT", "HIP"].contains(t))
        || (tags.contains(&"CUDA") && looks_ai(exe))
        || ["llama-", "ollama", "koboldcpp"].iter().any(|p| exe.starts_with(p))
    {
        "ai"
    } else {
        "app"
    }
}

fn tags_of(modules: &[String]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for m in modules {
        let tag = match m.as_str() {
            "d3d12.dll" | "d3d12core.dll" => "D3D12",
            "d3d11.dll" => "D3D11",
            "vulkan-1.dll" => "Vulkan",
            "opengl32.dll" => "OpenGL",
            "nvcuda.dll" | "nvcuda64.dll" => "CUDA",
            "directml.dll" => "DirectML",
            "llama.dll" => "ggml",
            "c10.dll" => "PyTorch",
            m if m.starts_with("cudart64_") || m.starts_with("cublas64_") => "CUDA",
            m if m.starts_with("ggml") => "ggml",
            m if m.starts_with("onnxruntime") => "ONNX Runtime",
            m if m.starts_with("torch_c") => "PyTorch",
            m if m.starts_with("nvinfer") => "TensorRT",
            m if m.starts_with("amdhip64") => "HIP",
            _ => continue,
        };
        if !out.contains(&tag) {
            out.push(tag);
        }
    }
    // Most relevant first: what runs the maths, then the graphics APIs.
    const ORDER: [&str; 11] = ["CUDA", "HIP", "ggml", "PyTorch", "ONNX Runtime", "TensorRT", "DirectML", "D3D12", "Vulkan", "D3D11", "OpenGL"];
    out.sort_by_key(|t| ORDER.iter().position(|o| o == t).unwrap_or(99));
    out
}

unsafe fn module_names(h: Handle) -> Vec<String> {
    let mut mods: Vec<Handle> = vec![std::ptr::null_mut(); 1024];
    let mut needed = 0u32;
    if K32EnumProcessModulesEx(h, mods.as_mut_ptr(), (mods.len() * 8) as u32, &mut needed, 3) == 0 {
        return Vec::new();
    }
    let n = (needed as usize / 8).min(mods.len());
    let mut buf = [0u16; 260];
    mods[..n]
        .iter()
        .filter_map(|m| {
            let len = K32GetModuleBaseNameW(h, *m, buf.as_mut_ptr(), buf.len() as u32) as usize;
            (len > 0).then(|| String::from_utf16_lossy(&buf[..len]).to_ascii_lowercase())
        })
        .collect()
}

unsafe fn command_line(h: Handle) -> String {
    // ProcessCommandLineInformation: a UNICODE_STRING followed by its characters.
    let mut buf = vec![0u64; 8192];
    let mut ret = 0u32;
    if NtQueryInformationProcess(h, 60, buf.as_mut_ptr() as _, (buf.len() * 8) as u32, &mut ret) < 0 {
        return String::new();
    }
    let len = (buf[0] & 0xFFFF) as usize / 2;
    let ptr = buf[1] as *const u16;
    let (lo, hi) = (buf.as_ptr() as usize, buf.as_ptr() as usize + buf.len() * 8);
    if ptr.is_null() || (ptr as usize) < lo || ptr as usize + len * 2 > hi {
        return String::new();
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

/// Split a Windows command line into arguments (quotes group, no escape handling needed here).
fn split_args(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[derive(Default)]
struct Args {
    models: Vec<String>,
    paths: Vec<String>,
    ctx: Option<u64>,
    gpu_layers: Option<u64>,
    sleep_idle: bool,
}

impl Args {
    fn read(args: &[String]) -> Self {
        let mut a = Args::default();
        let absolute = |p: &str| p.len() > 3 && (p.as_bytes()[1] == b':' || p.starts_with("\\\\"));
        let mut i = 1; // skip the executable
        let limit = args.len().min(257);
        while i < limit {
            let (flag, inline) = match args[i].split_once('=') {
                Some((f, v)) if f.starts_with('-') => (f, Some(v.to_string())),
                _ => (args[i].as_str(), None),
            };
            let value = inline.clone().or_else(|| args.get(i + 1).cloned());
            match flag {
                "-m" | "--model" | "--model-path" | "--model_path" => {
                    if let Some(v) = value.filter(|v| absolute(v)) {
                        a.models.push(v);
                    }
                }
                "-c" | "--ctx-size" | "--ctx_size" | "--n_ctx" | "--n-ctx" => a.ctx = value.and_then(|v| v.parse().ok()),
                "-ngl" | "--gpu-layers" | "--n-gpu-layers" | "--n_gpu_layers" => a.gpu_layers = value.and_then(|v| v.parse().ok()),
                "--sleep-idle-seconds" => a.sleep_idle = value.and_then(|v| v.parse::<i64>().ok()).map_or(true, |v| v >= 0),
                f if !f.starts_with('-') || inline.is_some() => {
                    let p = inline.unwrap_or_else(|| f.to_string());
                    let ext = Path::new(&p).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                    if absolute(&p) && MODEL_EXT.contains(&ext.as_str()) && a.paths.len() < 16 {
                        a.paths.push(p);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        // A path given under a model flag is stronger evidence than the same path seen bare.
        a.paths.retain(|p| !a.models.contains(p));
        a
    }
}

/// Model files memory-mapped into the process right now.
unsafe fn mapped_models(h: Handle, drives: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    let started = Instant::now();
    let mut addr = 0usize;
    let mut info: MemInfo = std::mem::zeroed();
    let mut buf = [0u16; 1024];
    while VirtualQueryEx(h, addr as _, &mut info, std::mem::size_of::<MemInfo>()) != 0 {
        if info.kind == MEM_MAPPED && info.state == MEM_COMMIT && info.base == info.alloc_base {
            let n = K32GetMappedFileNameW(h, info.base as _, buf.as_mut_ptr(), buf.len() as u32) as usize;
            if n > 0 {
                let dev = String::from_utf16_lossy(&buf[..n]);
                let low = dev.to_ascii_lowercase();
                let ext = low.rsplit('.').next().unwrap_or("");
                let wanted = (MODEL_EXT.contains(&ext) && !low.ends_with(".bin")) || low.contains("\\blobs\\sha256-") || (low.ends_with(".bin") && info.size as u64 >= 64 * MIB);
                if wanted {
                    if let Some((d, letter)) = drives.iter().find(|(d, _)| low.starts_with(&d.to_ascii_lowercase()) && dev[d.len()..].starts_with('\\')) {
                        let path = format!("{letter}{}", &dev[d.len()..]);
                        if !out.contains(&path) {
                            out.push(path);
                        }
                    }
                }
            }
        }
        match info.base.checked_add(info.size) {
            Some(next) if next > addr => addr = next,
            _ => break,
        }
        if started.elapsed() > Duration::from_millis(150) || out.len() >= 32 {
            break;
        }
    }
    out
}

/// "qwen3:14b" for an Ollama blob, found by looking its digest up in the manifests.
fn ollama_name(path: &str) -> Option<String> {
    let low = path.to_ascii_lowercase();
    let at = low.find("\\blobs\\sha256-")?;
    let digest = format!("sha256:{}", &low[at + 14..]);
    let root = Path::new(&path[..at]).join("manifests");
    let mut stack = vec![(root.clone(), 0u8)];
    let mut seen = 0;
    while let Some((dir, depth)) = stack.pop() {
        for e in std::fs::read_dir(&dir).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                if depth < 5 {
                    stack.push((p, depth + 1));
                }
                continue;
            }
            seen += 1;
            if seen > 2000 {
                return None;
            }
            if e.metadata().map_or(true, |m| m.len() > 256 * 1024) {
                continue;
            }
            if std::fs::read_to_string(&p).map_or(false, |t| t.to_ascii_lowercase().contains(&digest)) {
                // manifests\<registry>\<namespace>\<model>\<tag>
                let parts: Vec<String> = p.strip_prefix(&root).ok()?.iter().map(|s| s.to_string_lossy().into_owned()).collect();
                let n = parts.len();
                if n >= 3 {
                    let ns = if parts[n - 3] == "library" { String::new() } else { format!("{}/", parts[n - 3]) };
                    return Some(format!("{ns}{}:{}", parts[n - 2], parts[n - 1]));
                }
            }
        }
    }
    None
}

enum Val {
    Num(f64),
    Str(String),
    Other,
}

/// Read the metadata of a GGUF file: architecture, size settings and what kind of model it is.
pub fn parse_gguf(path: &str) -> Option<Gguf> {
    let file = File::open(path).ok()?;
    let mut r = BufReader::with_capacity(1 << 20, file);
    let mut b4 = [0u8; 4];
    r.read_exact(&mut b4).ok()?;
    if &b4 != b"GGUF" {
        return None;
    }
    let version = u32r(&mut r)?;
    if !(2..=3).contains(&version) {
        return None;
    }
    let _tensors = u64r(&mut r)?;
    let count = u64r(&mut r)?;
    if count > 100_000 {
        return None;
    }
    let mut kv: HashMap<String, Val> = HashMap::new();
    for _ in 0..count {
        let key = strr(&mut r, 1024)?;
        let ty = u32r(&mut r)?;
        let v = value(&mut r, ty)?;
        kv.insert(key, v);
        if r.stream_position().ok()? > 512 * MIB {
            return None;
        }
    }
    let s = |k: &str| match kv.get(k) {
        Some(Val::Str(s)) => Some(s.clone()),
        _ => None,
    };
    let arch = s("general.architecture").unwrap_or_else(|| "unknown".into());
    let n = |k: &str| match kv.get(&format!("{arch}.{k}")) {
        Some(Val::Num(v)) => Some(*v),
        _ => None,
    };
    let layers = n("block_count").map(|v| v as u64);
    let stem = Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let quant = quant_in_name(stem).or_else(|| match kv.get("general.file_type") {
        Some(Val::Num(v)) => file_type_name(*v as u32).map(String::from),
        _ => None,
    });
    let kind = if kv.contains_key(&format!("{arch}.pooling_type")) {
        "Embedding"
    } else if layers.is_some() && n("context_length").is_some() {
        "LLM"
    } else {
        "Model"
    };
    // KV cache per token: one key and one value vector per layer and KV head, 2 bytes each (f16).
    let kv_per_token = (kind == "LLM")
        .then(|| {
            let heads = n("attention.head_count")?;
            let kv_heads = n("attention.head_count_kv").unwrap_or(heads);
            let dim = n("embedding_length")? / heads;
            let (k, v) = (n("attention.key_length").unwrap_or(dim), n("attention.value_length").unwrap_or(dim));
            Some(layers? as f64 * (k + v) * kv_heads * 2.0)
        })
        .flatten()
        .filter(|v| v.is_finite() && *v > 0.0);
    Some(Gguf { arch, name: s("general.name"), quant, layers, kind, kv_per_token })
}

fn u32r(r: &mut impl Read) -> Option<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

fn u64r(r: &mut impl Read) -> Option<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).ok()?;
    Some(u64::from_le_bytes(b))
}

fn strr(r: &mut BufReader<File>, keep: u64) -> Option<String> {
    let len = u64r(r)?;
    if len > 64 * MIB {
        return None;
    }
    if len > keep {
        r.seek_relative(len as i64).ok()?;
        return Some(String::new());
    }
    let mut b = vec![0u8; len as usize];
    r.read_exact(&mut b).ok()?;
    Some(String::from_utf8_lossy(&b).into_owned())
}

fn fixed(ty: u32) -> Option<u64> {
    Some(match ty {
        0 | 1 | 7 => 1,
        2 | 3 => 2,
        4 | 5 | 6 => 4,
        10 | 11 | 12 => 8,
        _ => return None,
    })
}

fn value(r: &mut BufReader<File>, ty: u32) -> Option<Val> {
    let mut b = [0u8; 8];
    Some(match ty {
        8 => Val::Str(strr(r, 4096)?),
        9 => {
            let elem = u32r(r)?;
            let n = u64r(r)?;
            if let Some(size) = fixed(elem) {
                r.seek(SeekFrom::Current(n.checked_mul(size)? as i64)).ok()?;
            } else if elem == 8 {
                for _ in 0..n {
                    let len = u64r(r)?;
                    r.seek_relative(len as i64).ok()?;
                }
            } else {
                return None; // nested arrays are not used for anything read here
            }
            Val::Other
        }
        _ => {
            let size = fixed(ty)? as usize;
            r.read_exact(&mut b[..size]).ok()?;
            Val::Num(match ty {
                0 | 7 => b[0] as f64,
                1 => b[0] as i8 as f64,
                2 => u16::from_le_bytes([b[0], b[1]]) as f64,
                3 => i16::from_le_bytes([b[0], b[1]]) as f64,
                4 => u32::from_le_bytes(b[..4].try_into().ok()?) as f64,
                5 => i32::from_le_bytes(b[..4].try_into().ok()?) as f64,
                6 => f32::from_le_bytes(b[..4].try_into().ok()?) as f64,
                10 => u64::from_le_bytes(b) as f64,
                11 => i64::from_le_bytes(b) as f64,
                _ => f64::from_le_bytes(b),
            })
        }
    })
}

/// "Q4_K_M" out of "model-27b-Q4_K_M".
fn quant_in_name(stem: &str) -> Option<String> {
    stem.split(|c: char| c == '-' || c == '.' || c == ' ')
        .map(|t| t.to_ascii_uppercase())
        .find(|t| {
            let b = t.as_bytes();
            matches!(t.as_str(), "F16" | "F32" | "BF16") || (b.len() >= 2 && b[0] == b'Q' && b[1].is_ascii_digit()) || (b.len() >= 3 && t.starts_with("IQ") && b[2].is_ascii_digit())
        })
}

/// llama.cpp's file type numbers.
fn file_type_name(t: u32) -> Option<&'static str> {
    Some(match t {
        0 => "F32",
        1 => "F16",
        2 => "Q4_0",
        3 => "Q4_1",
        7 => "Q8_0",
        8 => "Q5_0",
        9 => "Q5_1",
        10 => "Q2_K",
        11 => "Q3_K_S",
        12 => "Q3_K_M",
        13 => "Q3_K_L",
        14 => "Q4_K_S",
        15 => "Q4_K_M",
        16 => "Q5_K_S",
        17 => "Q5_K_M",
        18 => "Q6_K",
        32 => "BF16",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_command_lines() {
        let a = split_args(r#""C:\Program Files\x\llama-server.exe" -m "D:\my models\a b.gguf" -c 8192 -ngl 99"#);
        assert_eq!(a.len(), 7);
        assert_eq!(a[2], r"D:\my models\a b.gguf");
        let p = Args::read(&a);
        assert_eq!(p.models, vec![r"D:\my models\a b.gguf".to_string()]);
        assert_eq!((p.ctx, p.gpu_layers), (Some(8192), Some(99)));
    }

    #[test]
    fn reads_inline_flags_and_bare_paths() {
        let a = split_args(r"server.exe --model=D:\m\x.gguf --native=D:\m\y.onnx D:\m\z.safetensors relative.gguf --sleep-idle-seconds 300");
        let p = Args::read(&a);
        assert_eq!(p.models, vec![r"D:\m\x.gguf".to_string()]);
        assert_eq!(p.paths, vec![r"D:\m\y.onnx".to_string(), r"D:\m\z.safetensors".to_string()]);
        assert!(p.sleep_idle);
    }

    #[test]
    fn classifies() {
        assert_eq!(kind_of("dwm", &[], false), "compositor");
        assert_eq!(kind_of("chrome", &["D3D11"], false), "browser");
        assert_eq!(kind_of("python", &["CUDA", "PyTorch"], false), "ai");
        assert_eq!(kind_of("game", &["D3D12"], false), "app");
        assert_eq!(kind_of("llama-server", &[], false), "ai");
        assert_eq!(kind_of("vmwp", &[], false), "vm");
        assert_eq!(kind_of("nvidia overlay", &["CUDA", "D3D11"], false), "app");
        assert_eq!(kind_of("mytool", &["CUDA"], true), "ai");
    }

    #[test]
    fn folds_split_models() {
        let (first, n) = split_parts(r"D:\m\big-IQ2_XS-00002-of-00002.gguf").unwrap();
        assert_eq!((first.as_str(), n), (r"D:\m\big-IQ2_XS-00001-of-00002.gguf", 2));
        assert_eq!(part_path(&first, 2, 2), r"D:\m\big-IQ2_XS-00002-of-00002.gguf");
        assert!(split_parts(r"D:\m\plain.gguf").is_none());
        assert!(split_parts(r"D:\m\x-0000a-of-00002.gguf").is_none());
        assert!(split_parts("D:\\m\\-\u{65e5}\u{672c}\u{8a9e}\u{306e}\u{30e2}.gguf").is_none());
    }

    #[test]
    fn finds_quant() {
        assert_eq!(quant_in_name("model-27b-Q4_K_M").as_deref(), Some("Q4_K_M"));
        assert_eq!(quant_in_name("thing.iq4_xs").as_deref(), Some("IQ4_XS"));
        assert_eq!(quant_in_name("qwen3-14b"), None);
    }

    #[test]
    fn kv_estimate_matches_llama_cpp() {
        // Qwen3 0.6B: 28 layers, key and value length 128, 8 KV heads. llama.cpp logs
        // 896 MiB of KV cache for an 8,192 token context at f16.
        let per_token = 28.0 * (128.0 + 128.0) * 8.0 * 2.0;
        assert_eq!(per_token * 8192.0 / (1 << 20) as f64, 896.0);
    }

    #[test]
    fn parses_a_gguf_header() {
        let mut f = Vec::new();
        let s = |f: &mut Vec<u8>, t: &str| {
            f.extend((t.len() as u64).to_le_bytes());
            f.extend(t.as_bytes());
        };
        f.extend(b"GGUF");
        f.extend(3u32.to_le_bytes());
        f.extend(0u64.to_le_bytes());
        f.extend(7u64.to_le_bytes());
        s(&mut f, "general.architecture");
        f.extend(8u32.to_le_bytes());
        s(&mut f, "qwen3");
        s(&mut f, "tokenizer.ggml.tokens");
        f.extend(9u32.to_le_bytes());
        f.extend(8u32.to_le_bytes());
        f.extend(2u64.to_le_bytes());
        s(&mut f, "a");
        s(&mut f, "bc");
        for (k, v) in [("block_count", 28u32), ("context_length", 40960), ("embedding_length", 1024), ("attention.head_count", 16), ("attention.head_count_kv", 8)] {
            s(&mut f, &format!("qwen3.{k}"));
            f.extend(4u32.to_le_bytes());
            f.extend(v.to_le_bytes());
        }
        let path = std::env::temp_dir().join("hwcast-test-Q8_0.gguf");
        std::fs::write(&path, &f).unwrap();
        let g = parse_gguf(path.to_str().unwrap()).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!((g.arch.as_str(), g.layers, g.kind), ("qwen3", Some(28), "LLM"));
        assert_eq!(g.quant.as_deref(), Some("Q8_0"));
        // head dim 1024 / 16 = 64, so (64 + 64) * 8 heads * 2 bytes * 28 layers
        assert_eq!(g.kv_per_token, Some(28.0 * 128.0 * 8.0 * 2.0));
    }
}
