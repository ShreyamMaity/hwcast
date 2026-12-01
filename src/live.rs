//! Live model stats: what a running model server says about itself (requests in
//! progress, speed, context fill). Off unless the user turns it on in the dashboard.
//!
//! This is the only part of hwcast that talks to other programs. The rules:
//!   - only GET requests, only to 127.0.0.1, only to a port the GPU process itself
//!     (or, for an Ollama runner, its parent) is listening on; no port scanning
//!   - known status endpoints only; never an inference request, never a redirect
//!   - no credentials are ever sent; a server that wants a key is reported as locked
//!   - a server set to unload its model when idle is only asked `/props`, because
//!     llama-server counts `/slots` as activity and would never go to sleep
//!   - short timeouts and a small response cap, on its own thread, every few seconds

use crate::procinfo::{Info, GB};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const EVERY: Duration = Duration::from_secs(5);
const CAP: usize = 2 << 20;

#[derive(Clone)]
struct Target {
    pid: u32,
    exe: String,
    runner: bool,
    parent: u32,
    sleep_idle: bool,
}

#[derive(Default)]
struct State {
    targets: HashMap<u32, Target>,
    results: HashMap<u32, Value>,
}

pub struct Live {
    on: AtomicBool,
    st: Mutex<State>,
}

impl Live {
    pub fn start(on: bool) -> Arc<Live> {
        let live = Arc::new(Live { on: AtomicBool::new(on), st: Mutex::new(State::default()) });
        let me = live.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(EVERY);
            if !me.is_on() {
                me.st.lock().unwrap().results.clear();
                continue;
            }
            let targets: Vec<Target> = me.st.lock().unwrap().targets.values().cloned().collect();
            for t in targets {
                let r = probe(&t);
                let mut st = me.st.lock().unwrap();
                match r {
                    Some(v) if me.is_on() => st.results.insert(t.pid, v),
                    _ => st.results.remove(&t.pid),
                };
            }
        });
        live
    }

    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    pub fn set(&self, on: bool) {
        self.on.store(on, Ordering::Relaxed);
        if !on {
            self.st.lock().unwrap().results.clear();
        }
    }

    /// Note a model process as worth asking, and return what it last said.
    pub fn result(&self, pid: u32, info: &Info) -> Option<Value> {
        let mut st = self.st.lock().unwrap();
        st.targets.entry(pid).or_insert_with(|| Target { pid, exe: info.exe.clone(), runner: info.runner, parent: info.parent, sleep_idle: info.sleep_idle });
        if self.is_on() { st.results.get(&pid).cloned() } else { None }
    }

    /// Forget processes that no longer use a GPU.
    pub fn keep(&self, alive: &[u32]) {
        let mut st = self.st.lock().unwrap();
        st.targets.retain(|pid, _| alive.contains(pid));
        st.results.retain(|pid, _| alive.contains(pid));
    }
}

fn probe(t: &Target) -> Option<Value> {
    let owner = if t.runner && t.parent != 0 { t.parent } else { t.pid };
    for port in listening_ports(owner).into_iter().take(4) {
        if t.runner || t.exe.starts_with("ollama") {
            if let Some(v) = ollama(port) {
                return Some(v);
            }
        }
        if !t.runner {
            if let Some(v) = llama_server(port, t.sleep_idle) {
                return Some(v);
            }
        }
    }
    None
}

fn llama_server(port: u16, sleep_idle: bool) -> Option<Value> {
    let (status, body) = get(port, "/props")?;
    if status == 401 || status == 403 {
        return Some(json!({"via": "llama-server", "locked": true}));
    }
    let props: Value = serde_json::from_slice(&body).ok()?;
    if props.get("default_generation_settings").is_none() && props.get("total_slots").is_none() {
        return None; // something else is listening here
    }
    let sleeping = props["is_sleeping"].as_bool().unwrap_or(false);
    let mut out = json!({
        "via": "llama-server",
        "sleeping": sleeping,
        "ctx": props["default_generation_settings"]["n_ctx"].as_u64(),
        "slots": props["total_slots"].as_u64(),
        "limited": sleep_idle && !sleeping,
    });
    if sleeping || sleep_idle {
        return Some(out);
    }
    if let Some((200, body)) = get(port, "/slots") {
        if let Ok(Value::Array(slots)) = serde_json::from_slice::<Value>(&body) {
            out["busy"] = json!(slots.iter().filter(|s| s["is_processing"].as_bool().unwrap_or(false)).count());
        }
    }
    // Only there when the server was started with --metrics.
    if let Some((200, body)) = get(port, "/metrics") {
        let text = String::from_utf8_lossy(&body);
        let gauge = |name: &str| text.lines().find(|l| l.starts_with(name) && !l.starts_with('#')).and_then(|l| l.rsplit(' ').next()).and_then(|v| v.parse::<f64>().ok());
        out["tok_s"] = json!(gauge("llamacpp:predicted_tokens_seconds"));
        out["waiting"] = json!(gauge("llamacpp:requests_deferred"));
        out["kv_pct"] = json!(gauge("llamacpp:kv_cache_usage_ratio").filter(|v| (0.0..=1.0).contains(v)).map(|v| (v * 100.0).round()));
        if out["busy"].is_null() {
            out["busy"] = json!(gauge("llamacpp:requests_processing"));
        }
    }
    Some(out)
}

fn ollama(port: u16) -> Option<Value> {
    let (status, body) = get(port, "/api/ps")?;
    if status != 200 {
        return None;
    }
    let ps: Value = serde_json::from_slice(&body).ok()?;
    let models = ps["models"].as_array()?;
    Some(json!({
        "via": "ollama",
        "models": models.iter().take(8).map(|m| json!({
            "name": m["name"],
            "ctx": m["context_length"].as_u64(),
            "vram_gb": m["size_vram"].as_f64().map(|b| (b / GB * 100.0).round() / 100.0),
            "until": m["expires_at"],
        })).collect::<Vec<_>>(),
    }))
}

/// One GET to this PC. Returns the status and body, or None if nothing usable came back.
fn get(port: u16, path: &str) -> Option<(u16, Vec<u8>)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(300)).ok()?;
    s.set_read_timeout(Some(Duration::from_millis(800))).ok()?;
    s.set_write_timeout(Some(Duration::from_millis(300))).ok()?;
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: */*\r\nUser-Agent: hwcast\r\nConnection: close\r\n\r\n").as_bytes()).ok()?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > CAP {
                    return None;
                }
            }
            Err(_) => break,
        }
    }
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let status: u16 = head.split_whitespace().nth(1)?.parse().ok()?;
    let body = &raw[split + 4..];
    let body = if head.contains("transfer-encoding: chunked") { dechunk(body)? } else { body.to_vec() };
    Some((status, body))
}

fn dechunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n")?;
        let size = usize::from_str_radix(std::str::from_utf8(&b[..eol]).ok()?.split(';').next()?.trim(), 16).ok()?;
        b = &b[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        if b.len() < size {
            return None;
        }
        out.extend_from_slice(&b[..size]);
        b = b.get(size + 2..)?;
    }
}

#[link(name = "iphlpapi")]
extern "system" {
    fn GetExtendedTcpTable(table: *mut c_void, size: *mut u32, order: i32, family: u32, class: u32, reserved: u32) -> u32;
}

/// TCP ports a process listens on, on this PC's loopback or on every address.
fn listening_ports(pid: u32) -> Vec<u16> {
    const AF_INET: u32 = 2;
    const OWNER_PID_LISTENER: u32 = 3;
    let mut size = 0u32;
    unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET, OWNER_PID_LISTENER, 0) };
    let mut buf = vec![0u32; size as usize / 4 + 64];
    size = (buf.len() * 4) as u32;
    if unsafe { GetExtendedTcpTable(buf.as_mut_ptr() as _, &mut size, 0, AF_INET, OWNER_PID_LISTENER, 0) } != 0 {
        return Vec::new();
    }
    // A count, then rows of six u32: state, local address, local port, remote address, remote port, pid.
    let n = (buf[0] as usize).min((buf.len() - 1) / 6);
    let mut out = Vec::new();
    for row in buf[1..1 + n * 6].chunks_exact(6) {
        let first_octet = row[1] & 0xFF;
        if row[5] == pid && (row[1] == 0 || first_octet == 127) {
            let port = u16::from_be((row[2] & 0xFFFF) as u16);
            if !out.contains(&port) {
                out.push(port);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;

    #[test]
    fn dechunks() {
        assert_eq!(dechunk(b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n").unwrap(), b"Wikipedia");
        assert!(dechunk(b"zz\r\n").is_none());
    }

    /// A stand-in llama-server: answers the three status paths and counts the requests.
    fn fake_server(sleeping: bool) -> (u16, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let mut r = std::io::BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                log.lock().unwrap().push(path.clone());
                let body = match path.as_str() {
                    "/props" => format!(r#"{{"total_slots":4,"is_sleeping":{sleeping},"default_generation_settings":{{"n_ctx":8192}}}}"#),
                    "/slots" => r#"[{"is_processing":true},{"is_processing":false}]"#.to_string(),
                    "/metrics" => "# HELP x\nllamacpp:predicted_tokens_seconds 41.5\nllamacpp:kv_cache_usage_ratio 0.25\nllamacpp:requests_deferred 2\n".to_string(),
                    _ => String::new(),
                };
                let mut s = s;
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
            }
        });
        (port, seen)
    }

    #[test]
    fn reads_a_llama_server() {
        let (port, _) = fake_server(false);
        let v = llama_server(port, false).unwrap();
        assert_eq!(v["ctx"], 8192);
        assert_eq!(v["slots"], 4);
        assert_eq!(v["busy"], 1);
        assert_eq!(v["tok_s"], 41.5);
        assert_eq!(v["kv_pct"], 25.0);
        assert_eq!(v["waiting"], 2.0);
    }

    #[test]
    fn leaves_a_sleeping_or_sleep_enabled_server_alone() {
        let (port, seen) = fake_server(true);
        let v = llama_server(port, false).unwrap();
        assert_eq!(v["sleeping"], true);
        assert_eq!(*seen.lock().unwrap(), vec!["/props".to_string()]);
        let (port, seen) = fake_server(false);
        let v = llama_server(port, true).unwrap();
        assert_eq!(v["limited"], true);
        assert_eq!(*seen.lock().unwrap(), vec!["/props".to_string()]);
    }

    #[test]
    fn finds_own_listening_port() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(listening_ports(std::process::id()).contains(&port));
    }
}
