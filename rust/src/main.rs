//! mb-bridged v2.0 — Ultra-lightweight (<2MB RSS), zero-dependency Rust MCP Gateway,
//! Root/Shizuku Device Controller, Thorium CDP Proxy & Self-Healing Android Supervisor.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// ============================================================================
// 1. Minimal Zero-Dependency JSON Parser & Serializer
// ============================================================================
#[derive(Clone, Debug)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        if let Json::Obj(pairs) = self {
            for (k, v) in pairs {
                if k == key {
                    return Some(v);
                }
            }
        }
        None
    }
    fn as_str(&self) -> Option<&str> {
        if let Json::Str(s) = self { Some(s.as_str()) } else { None }
    }
    fn as_bool(&self) -> Option<bool> {
        if let Json::Bool(b) = self { Some(*b) } else { None }
    }
    fn as_u64(&self) -> Option<u64> {
        if let Json::Num(n) = self { Some(*n as u64) } else { None }
    }
    fn to_json_string(&self) -> String {
        let mut out = String::new();
        self.write_to(&mut out);
        out
    }
    fn write_to(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Num(n) => {
                if n.fract() == 0.0 && n.abs() < 1e15 {
                    out.push_str(&format!("{}", *n as i64));
                } else {
                    out.push_str(&format!("{}", n));
                }
            }
            Json::Str(s) => write_json_str(s, out),
            Json::Arr(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 { out.push(','); }
                    v.write_to(out);
                }
                out.push(']');
            }
            Json::Obj(pairs) => {
                out.push('{');
                for (i, (k, v)) in pairs.iter().enumerate() {
                    if i > 0 { out.push(','); }
                    write_json_str(k, out);
                    out.push(':');
                    v.write_to(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

const MAX_JSON_DEPTH: usize = 64;

struct JsonParser<'a> {
    b: &'a [u8],
    i: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    fn parse(s: &'a str) -> Result<Json, String> {
        let mut p = JsonParser { b: s.as_bytes(), i: 0, depth: 0 };
        p.skip_ws();
        p.parse_val()
    }
    fn skip_ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\n' | b'\r' | b'\t') {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn parse_val(&mut self) -> Result<Json, String> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err("Max JSON nesting depth exceeded".into());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_obj(),
            Some(b'[') => self.parse_arr(),
            Some(b'"') => self.parse_str().map(Json::Str),
            Some(b't') if self.b[self.i..].starts_with(b"true") => { self.i += 4; Ok(Json::Bool(true)) }
            Some(b'f') if self.b[self.i..].starts_with(b"false") => { self.i += 5; Ok(Json::Bool(false)) }
            Some(b'n') if self.b[self.i..].starts_with(b"null") => { self.i += 4; Ok(Json::Null) }
            Some(c) if c == b'-' || c.is_ascii_digit() => self.parse_num(),
            _ => Err(format!("Unexpected token at {}", self.i)),
        }
    }
    fn parse_str(&mut self) -> Result<String, String> {
        self.i += 1; // skip '"'
        let mut s = String::new();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            self.i += 1;
            if c == b'"' { return Ok(s); }
            if c == b'\\' {
                if self.i >= self.b.len() { return Err("EOF in escape".into()); }
                let e = self.b[self.i];
                self.i += 1;
                match e {
                    b'"' => s.push('"'),
                    b'\\' => s.push('\\'),
                    b'/' => s.push('/'),
                    b'n' => s.push('\n'),
                    b'r' => s.push('\r'),
                    b't' => s.push('\t'),
                    b'b' => s.push('\x08'),
                    b'f' => s.push('\x0c'),
                    b'u' => {
                        if self.i + 4 > self.b.len() { return Err("Bad \\u".into()); }
                        let hex = std::str::from_utf8(&self.b[self.i..self.i + 4]).unwrap_or("0000");
                        self.i += 4;
                        if let Ok(code) = u32::from_str_radix(hex, 16) {
                            if let Some(ch) = char::from_u32(code) { s.push(ch); }
                        }
                    }
                    _ => s.push(e as char),
                }
            } else {
                let start = self.i - 1;
                let mut end = self.i;
                while end < self.b.len() && (self.b[end] & 0xC0) == 0x80 {
                    end += 1;
                }
                if let Ok(ch_str) = std::str::from_utf8(&self.b[start..end]) {
                    s.push_str(ch_str);
                }
                self.i = end;
            }
        }
        Err("Unterminated string".into())
    }
    fn parse_num(&mut self) -> Result<Json, String> {
        let start = self.i;
        while self.i < self.b.len() && matches!(self.b[self.i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
            self.i += 1;
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).map_err(|_| "Bad num")?;
        s.parse::<f64>().map(Json::Num).map_err(|_| "Bad num".into())
    }
    fn parse_arr(&mut self) -> Result<Json, String> {
        self.depth += 1;
        self.i += 1;
        let mut arr = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(b']') { self.i += 1; self.depth -= 1; return Ok(Json::Arr(arr)); }
            arr.push(self.parse_val()?);
            self.skip_ws();
            if self.peek() == Some(b',') { self.i += 1; }
            else if self.peek() == Some(b']') { self.i += 1; self.depth -= 1; return Ok(Json::Arr(arr)); }
            else { self.depth -= 1; return Err("Expected , or ]".into()); }
        }
    }
    fn parse_obj(&mut self) -> Result<Json, String> {
        self.depth += 1;
        self.i += 1;
        let mut pairs = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(b'}') { self.i += 1; self.depth -= 1; return Ok(Json::Obj(pairs)); }
            if self.peek() != Some(b'"') { self.depth -= 1; return Err("Expected string key".into()); }
            let k = self.parse_str()?;
            self.skip_ws();
            if self.peek() != Some(b':') { self.depth -= 1; return Err("Expected :".into()); }
            self.i += 1;
            let v = self.parse_val()?;
            pairs.push((k, v));
            self.skip_ws();
            if self.peek() == Some(b',') { self.i += 1; }
            else if self.peek() == Some(b'}') { self.i += 1; self.depth -= 1; return Ok(Json::Obj(pairs)); }
            else { self.depth -= 1; return Err("Expected , or }".into()); }
        }
    }
}

// ============================================================================
// 2. Lazy Self-Healing Stdio MCP Bridge (auto-reaps idle children)
// ============================================================================
struct StdioBridge {
    cmd: String,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<std::process::ChildStdout>>,
    last_used: Instant,
}

impl StdioBridge {
    fn new(cmd: &str) -> Self {
        Self { cmd: cmd.to_string(), child: None, stdin: None, stdout: None, last_used: Instant::now() }
    }
    fn ensure_started(&mut self, cfg: &Config) -> Result<(), String> {
        self.last_used = Instant::now();
        if let Some(ref mut c) = self.child {
            if matches!(c.try_wait(), Ok(None)) {
                return Ok(());
            }
        }
        let mut c = Command::new(&self.cmd)
            .env("HOME", &cfg.home)
            .env("PREFIX", &cfg.prefix)
            .env("LD_LIBRARY_PATH", format!("{}/lib", cfg.prefix))
            .env("PATH", format!("{}/bin:/system/bin:/vendor/bin", cfg.prefix))
            .env("THORIUM_CDP_URL", format!("http://127.0.0.1:{}", cfg.cdp_port))
            .env("CLUSTERX_EXT_ID", "okgcoipohkchfcbgoclmkmochpfbimgo")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to spawn {}: {}", self.cmd, e))?;
        self.stdin = c.stdin.take();
        self.stdout = c.stdout.take().map(BufReader::new);
        self.child = Some(c);
        Ok(())
    }
    fn send(&mut self, cfg: &Config, raw_line: &str, is_notification: bool) -> Result<Option<String>, String> {
        self.ensure_started(cfg)?;
        let write_res = {
            let stdin = self.stdin.as_mut().ok_or("No stdin")?;
            writeln!(stdin, "{}", raw_line.trim()).and_then(|_| stdin.flush())
        };
        if let Err(e) = write_res {
            self.kill();
            return Err(format!("Write failed: {}", e));
        }
        if is_notification {
            return Ok(None);
        }
        let mut resp = String::new();
        let read_res = {
            let stdout = self.stdout.as_mut().ok_or("No stdout")?;
            stdout.read_line(&mut resp)
        };
        match read_res {
            Ok(0) => {
                self.kill();
                Err("MCP server closed stdout".into())
            }
            Ok(_) => Ok(Some(resp)),
            Err(e) => {
                self.kill();
                Err(format!("Read failed: {}", e))
            }
        }
    }
    fn reap_if_idle(&mut self, idle_secs: u64) {
        if self.child.is_some() && self.last_used.elapsed() > Duration::from_secs(idle_secs) {
            self.kill();
        }
    }
    fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.stdin = None;
        self.stdout = None;
    }
}

// ============================================================================
// 3. Config & System Telemetry
// ============================================================================
struct Config {
    home: String,
    prefix: String,
    port: u16,
    cdp_port: u16,
    token: String,
    started_at: Instant,
    bridges: HashMap<String, Mutex<StdioBridge>>,
}

fn read_rss_kb() -> u64 {
    if let Ok(s) = fs::read_to_string("/proc/self/status") {
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(num) = rest.split_whitespace().next() {
                    if let Ok(kb) = num.parse::<u64>() { return kb; }
                }
            }
        }
    }
    0
}

fn protect_from_oom() {
    let _ = fs::write("/proc/self/oom_score_adj", "-1000");
}

fn load_or_create_token(home: &str) -> String {
    if let Ok(t) = env::var("MB_BRIDGE_TOKEN") {
        if !t.is_empty() { return t; }
    }
    let path = format!("{}/mb-bridge/token", home);
    if let Ok(s) = fs::read_to_string(&path) {
        let t = s.trim().to_string();
        if !t.is_empty() { return t; }
    }
    let mut buf = [0u8; 24];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    }
    let mut hex = String::from("agy_");
    for b in buf { hex.push_str(&format!("{:02x}", b)); }
    let _ = fs::create_dir_all(format!("{}/mb-bridge", home));
    let _ = fs::write(&path, format!("{}\n", hex));
    hex
}

// ============================================================================
// 4. Built-in "device" MCP Server (shell_exec + root/shizuku + files + stats)
// ============================================================================
const DEVICE_TOOLS_JSON: &str = r#"{"tools":[
{"name":"shell_exec","description":"Execute any shell command on Android (normal, Magisk root via as_root:true, or Shizuku via as_shizuku:true).","inputSchema":{"type":"object","properties":{"command":{"type":"string"},"cwd":{"type":"string"},"as_root":{"type":"boolean"},"as_shizuku":{"type":"boolean"}},"required":["command"]}},
{"name":"ui_tree","description":"[ClosePaw] Dump live Android UI hierarchy XML via root uiautomator.","inputSchema":{"type":"object","properties":{"max_bytes":{"type":"number"}}}},
{"name":"mobile_action","description":"[ClosePaw] Native Android UI input: tap, swipe, type_text, keyevent.","inputSchema":{"type":"object","properties":{"action":{"type":"string","enum":["tap","swipe","type_text","keyevent"]},"x":{"type":"number"},"y":{"type":"number"},"x2":{"type":"number"},"y2":{"type":"number"},"duration_ms":{"type":"number"},"text":{"type":"string"},"key":{"type":"string"}},"required":["action"]}},
{"name":"open_app","description":"[ClosePaw] Launch any Android app by package name.","inputSchema":{"type":"object","properties":{"package":{"type":"string"}},"required":["package"]}},
{"name":"screen_capture","description":"[ClosePaw] Capture live Android screen to PNG via root screencap.","inputSchema":{"type":"object","properties":{"out_path":{"type":"string"}}}},
{"name":"device_doctor","description":"[Shelly] Full self-diagnostic report: cgroup, RSS KB, uptime, battery, memory.","inputSchema":{"type":"object","properties":{}}},
{"name":"memory_note","description":"[ClosePaw] Read/append persistent on-device agent memory (~/mb-bridge/memory.md).","inputSchema":{"type":"object","properties":{"op":{"type":"string","enum":["read","append"]},"note":{"type":"string"}},"required":["op"]}},
{"name":"packages","description":"Manage Android packages: list, force_stop, clear_data, install, uninstall, info.","inputSchema":{"type":"object","properties":{"op":{"type":"string","enum":["list","force_stop","clear_data","install","uninstall","info"]},"target":{"type":"string"}},"required":["op"]}},
{"name":"notify","description":"Read active Android notifications or post a status bar notification.","inputSchema":{"type":"object","properties":{"op":{"type":"string","enum":["list","post"]},"title":{"type":"string"},"text":{"type":"string"}},"required":["op"]}},
{"name":"net_info","description":"Live network forensics: IPs, routes, Tailscale, listening ports.","inputSchema":{"type":"object","properties":{}}},
{"name":"process_ctl","description":"Inspect top processes, cgroups, or kill a PID via root.","inputSchema":{"type":"object","properties":{"op":{"type":"string","enum":["top","ps","kill"]},"pid":{"type":"number"},"filter":{"type":"string"}},"required":["op"]}},
{"name":"logcat_tail","description":"Read last N lines of Android logcat (optional grep filter).","inputSchema":{"type":"object","properties":{"lines":{"type":"number"},"filter":{"type":"string"}}}},
{"name":"settings_ctl","description":"Get or put Android system/secure/global settings.","inputSchema":{"type":"object","properties":{"op":{"type":"string","enum":["get","put"]},"ns":{"type":"string","enum":["system","secure","global"]},"key":{"type":"string"},"value":{"type":"string"}},"required":["op","ns","key"]}},
{"name":"intent_send","description":"Fire an Android Activity or Broadcast intent via am.","inputSchema":{"type":"object","properties":{"kind":{"type":"string","enum":["start","broadcast"]},"args":{"type":"string"}},"required":["kind","args"]}},
{"name":"clipboard","description":"Get or set Android clipboard text.","inputSchema":{"type":"object","properties":{"op":{"type":"string","enum":["get","set"]},"text":{"type":"string"}},"required":["op"]}},
{"name":"read_file","description":"Read a text file from the Android device.","inputSchema":{"type":"object","properties":{"path":{"type":"string"},"max_bytes":{"type":"number"}},"required":["path"]}},
{"name":"write_file","description":"Write or overwrite a text file on the Android device.","inputSchema":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}},
{"name":"list_dir","description":"List files and directories at a given path.","inputSchema":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}},
{"name":"device_stats","description":"Return live mb-bridged RSS memory, uptime, and Android memory stats.","inputSchema":{"type":"object","properties":{}}}
]}"#;

fn run_root_cmd(cmd: &str) -> Result<String, String> {
    let out = Command::new("/system/bin/su")
        .args(["-c", cmd])
        .output()
        .map_err(|e| format!("su error: {}", e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "exit={}: {}{}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

fn handle_device_mcp(cfg: &Config, req: &Json) -> Option<String> {
    let id = req.get("id");
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id_str = id.map(|v| v.to_json_string()).unwrap_or_else(|| "null".into());

    match method {
        "notifications/initialized" => None,
        "ping" => Some(format!(r#"{{"jsonrpc":"2.0","id":{},"result":{{}}}}"#, id_str)),
        "initialize" => Some(format!(
            r#"{{"jsonrpc":"2.0","id":{},"result":{{"protocolVersion":"2024-11-05","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"mb-bridged","version":"4.0.0"}}}}}}"#,
            id_str
        )),
        "tools/list" => Some(format!(r#"{{"jsonrpc":"2.0","id":{},"result":{}}}"#, id_str, DEVICE_TOOLS_JSON)),
        "tools/call" => {
            let params = req.get("params");
            let name = params.and_then(|p| p.get("name")).and_then(|v| v.as_str()).unwrap_or("");
            let args = params.and_then(|p| p.get("arguments"));
            let (is_err, text) = match name {
                "shell_exec" => {
                    let cmd = args.and_then(|a| a.get("command")).and_then(|v| v.as_str()).unwrap_or("");
                    let cwd = args.and_then(|a| a.get("cwd")).and_then(|v| v.as_str()).unwrap_or(&cfg.home);
                    let as_root = args.and_then(|a| a.get("as_root")).and_then(|v| v.as_bool()).unwrap_or(false);
                    let as_shizuku = args.and_then(|a| a.get("as_shizuku")).and_then(|v| v.as_bool()).unwrap_or(false);
                    let mut c = if as_root {
                        let mut x = Command::new("/system/bin/su");
                        x.args(["-c", cmd]);
                        x
                    } else if as_shizuku {
                        let mut x = Command::new(format!("{}/bin/rish", cfg.prefix));
                        x.args(["-c", cmd]);
                        x
                    } else {
                        let mut x = Command::new("/system/bin/sh");
                        x.args(["-c", cmd]);
                        x
                    };
                    c.current_dir(cwd)
                        .env("HOME", &cfg.home)
                        .env("PREFIX", &cfg.prefix)
                        .env("LD_LIBRARY_PATH", format!("{}/lib", cfg.prefix))
                        .env("PATH", format!("{}/bin:/system/bin:/vendor/bin", cfg.prefix));
                    match c.output() {
                        Ok(out) => {
                            let res = Json::Obj(vec![
                                ("exitCode".into(), Json::Num(out.status.code().unwrap_or(-1) as f64)),
                                ("stdout".into(), Json::Str(String::from_utf8_lossy(&out.stdout).into_owned())),
                                ("stderr".into(), Json::Str(String::from_utf8_lossy(&out.stderr).into_owned())),
                            ]);
                            (false, res.to_json_string())
                        }
                        Err(e) => (true, format!("Exec error: {}", e)),
                    }
                }
                "ui_tree" => {
                    let max_b = args.and_then(|a| a.get("max_bytes")).and_then(|v| v.as_u64()).unwrap_or(120_000) as usize;
                    match run_root_cmd("uiautomator dump /data/local/tmp/agy_ui.xml >/dev/null && cat /data/local/tmp/agy_ui.xml") {
                        Ok(xml) => (false, xml.chars().take(max_b).collect()),
                        Err(e) => (true, e),
                    }
                }
                "mobile_action" => {
                    let action = args.and_then(|a| a.get("action")).and_then(|v| v.as_str()).unwrap_or("");
                    let cmd = match action {
                        "tap" => {
                            let x = args.and_then(|a| a.get("x")).and_then(|v| v.as_u64()).unwrap_or(0);
                            let y = args.and_then(|a| a.get("y")).and_then(|v| v.as_u64()).unwrap_or(0);
                            format!("input tap {} {}", x, y)
                        }
                        "swipe" => {
                            let x = args.and_then(|a| a.get("x")).and_then(|v| v.as_u64()).unwrap_or(0);
                            let y = args.and_then(|a| a.get("y")).and_then(|v| v.as_u64()).unwrap_or(0);
                            let x2 = args.and_then(|a| a.get("x2")).and_then(|v| v.as_u64()).unwrap_or(0);
                            let y2 = args.and_then(|a| a.get("y2")).and_then(|v| v.as_u64()).unwrap_or(0);
                            let dur = args.and_then(|a| a.get("duration_ms")).and_then(|v| v.as_u64()).unwrap_or(300);
                            format!("input swipe {} {} {} {} {}", x, y, x2, y2, dur)
                        }
                        "type_text" => {
                            let txt = args.and_then(|a| a.get("text")).and_then(|v| v.as_str()).unwrap_or("");
                            let safe = txt.replace('\'', "'\\''").replace(' ', "%s");
                            format!("input text '{}'", safe)
                        }
                        "keyevent" => {
                            let k = args.and_then(|a| a.get("key")).and_then(|v| v.as_str()).unwrap_or("HOME");
                            let code = match k.to_ascii_uppercase().as_str() {
                                "HOME" => "3", "BACK" => "4", "ENTER" => "66", "RECENTS" => "187",
                                "POWER" => "26", "VOLUME_UP" => "24", "VOLUME_DOWN" => "25", _ => k,
                            };
                            format!("input keyevent {}", code)
                        }
                        _ => String::new(),
                    };
                    if cmd.is_empty() { (true, "Invalid mobile_action".into()) }
                    else { match run_root_cmd(&cmd) { Ok(_) => (false, format!("OK: {}", cmd)), Err(e) => (true, e) } }
                }
                "open_app" => {
                    let pkg = args.and_then(|a| a.get("package")).and_then(|v| v.as_str()).unwrap_or("");
                    if pkg.is_empty() { (true, "Missing package".into()) }
                    else {
                        match run_root_cmd(&format!("monkey -p '{}' -c android.intent.category.LAUNCHER 1", pkg.replace('\'', ""))) {
                            Ok(s) => (false, s),
                            Err(e) => (true, e),
                        }
                    }
                }
                "screen_capture" => {
                    let out = args.and_then(|a| a.get("out_path")).and_then(|v| v.as_str()).unwrap_or("/storage/emulated/0/Download/agy_screen.png");
                    match run_root_cmd(&format!("screencap -p '{}'", out.replace('\'', ""))) {
                        Ok(_) => (false, format!("Saved screenshot to {}", out)),
                        Err(e) => (true, e),
                    }
                }
                "device_doctor" => {
                    let cgroup = fs::read_to_string("/proc/self/cgroup").unwrap_or_default().replace('\n', " | ");
                    let mem = fs::read_to_string("/proc/meminfo").unwrap_or_default().lines().take(3).collect::<Vec<_>>().join(" | ");
                    let bat = fs::read_to_string("/sys/class/power_supply/battery/capacity").unwrap_or_else(|_| "?".into()).trim().to_string();
                    let doc = Json::Obj(vec![
                        ("version".into(), Json::Str("4.0.0".into())),
                        ("pid".into(), Json::Num(std::process::id() as f64)),
                        ("rss_kb".into(), Json::Num(read_rss_kb() as f64)),
                        ("uptime_s".into(), Json::Num(cfg.started_at.elapsed().as_secs() as f64)),
                        ("cgroup".into(), Json::Str(cgroup)),
                        ("battery_pct".into(), Json::Str(bat)),
                        ("meminfo".into(), Json::Str(mem)),
                    ]);
                    (false, doc.to_json_string())
                }
                "memory_note" => {
                    let mem_path = format!("{}/mb-bridge/memory.md", cfg.home);
                    let op = args.and_then(|a| a.get("op")).and_then(|v| v.as_str()).unwrap_or("read");
                    if op == "append" {
                        let note = args.and_then(|a| a.get("note")).and_then(|v| v.as_str()).unwrap_or("");
                        match fs::OpenOptions::new().create(true).append(true).open(&mem_path)
                            .and_then(|mut f| writeln!(f, "- {}", note))
                        {
                            Ok(_) => (false, format!("Appended to {}", mem_path)),
                            Err(e) => (true, format!("Write error: {}", e)),
                        }
                    } else {
                        (false, fs::read_to_string(&mem_path).unwrap_or_default())
                    }
                }
                "packages" => {
                    let op = args.and_then(|a| a.get("op")).and_then(|v| v.as_str()).unwrap_or("list");
                    let t = args.and_then(|a| a.get("target")).and_then(|v| v.as_str()).unwrap_or("").replace('\'', "");
                    let cmd = match op {
                        "list" => if t.is_empty() { "pm list packages -3".into() } else { format!("pm list packages | grep -i '{}'", t) },
                        "force_stop" => format!("am force-stop '{}'", t),
                        "clear_data" => format!("pm clear '{}'", t),
                        "install" => format!("pm install -r '{}'", t),
                        "uninstall" => format!("pm uninstall '{}'", t),
                        "info" => format!("dumpsys package '{}' | head -n 60", t),
                        _ => String::new(),
                    };
                    if cmd.is_empty() { (true, "Invalid op".into()) }
                    else { match run_root_cmd(&cmd) { Ok(s) => (false, s), Err(e) => (true, e) } }
                }
                "notify" => {
                    let op = args.and_then(|a| a.get("op")).and_then(|v| v.as_str()).unwrap_or("list");
                    let cmd = if op == "post" {
                        let title = args.and_then(|a| a.get("title")).and_then(|v| v.as_str()).unwrap_or("mb-bridge").replace('\'', "");
                        let text = args.and_then(|a| a.get("text")).and_then(|v| v.as_str()).unwrap_or("").replace('\'', "");
                        format!("cmd notification post -t '{}' agy_tag '{}'", title, text)
                    } else {
                        "dumpsys notification --noredact | grep -E 'pkg=|android.title=|android.text=' | head -n 80".into()
                    };
                    match run_root_cmd(&cmd) { Ok(s) => (false, s), Err(e) => (true, e) }
                }
                "net_info" => {
                    match run_root_cmd("ip -4 addr show | grep -E '^[0-9]+:|inet '; echo '---PORTS---'; ss -tlnp 2>/dev/null || netstat -tlnp 2>/dev/null") {
                        Ok(s) => (false, s), Err(e) => (true, e)
                    }
                }
                "process_ctl" => {
                    let op = args.and_then(|a| a.get("op")).and_then(|v| v.as_str()).unwrap_or("top");
                    let cmd = match op {
                        "top" => "top -b -n 1 | head -n 25".into(),
                        "ps" => {
                            let f = args.and_then(|a| a.get("filter")).and_then(|v| v.as_str()).unwrap_or("").replace('\'', "");
                            if f.is_empty() { "ps -A -o PID,USER,RSS,NAME | head -n 60".into() }
                            else { format!("ps -A -o PID,USER,RSS,NAME | grep -i '{}'", f) }
                        }
                        "kill" => {
                            let p = args.and_then(|a| a.get("pid")).and_then(|v| v.as_u64()).unwrap_or(0);
                            format!("kill -9 {}", p)
                        }
                        _ => String::new(),
                    };
                    if cmd.is_empty() { (true, "Invalid op".into()) }
                    else { match run_root_cmd(&cmd) { Ok(s) => (false, s), Err(e) => (true, e) } }
                }
                "logcat_tail" => {
                    let n = args.and_then(|a| a.get("lines")).and_then(|v| v.as_u64()).unwrap_or(80).min(500);
                    let f = args.and_then(|a| a.get("filter")).and_then(|v| v.as_str()).unwrap_or("").replace('\'', "");
                    let cmd = if f.is_empty() { format!("logcat -d -t {}", n) } else { format!("logcat -d -t {} | grep -i '{}'", n, f) };
                    match run_root_cmd(&cmd) { Ok(s) => (false, s), Err(e) => (true, e) }
                }
                "settings_ctl" => {
                    let op = args.and_then(|a| a.get("op")).and_then(|v| v.as_str()).unwrap_or("get");
                    let ns = args.and_then(|a| a.get("ns")).and_then(|v| v.as_str()).unwrap_or("global").replace('\'', "");
                    let k = args.and_then(|a| a.get("key")).and_then(|v| v.as_str()).unwrap_or("").replace('\'', "");
                    let cmd = if op == "put" {
                        let v = args.and_then(|a| a.get("value")).and_then(|v| v.as_str()).unwrap_or("").replace('\'', "");
                        format!("settings put '{}' '{}' '{}'", ns, k, v)
                    } else {
                        format!("settings get '{}' '{}'", ns, k)
                    };
                    match run_root_cmd(&cmd) { Ok(s) => (false, s), Err(e) => (true, e) }
                }
                "intent_send" => {
                    let kind = args.and_then(|a| a.get("kind")).and_then(|v| v.as_str()).unwrap_or("start");
                    let a = args.and_then(|a| a.get("args")).and_then(|v| v.as_str()).unwrap_or("");
                    let cmd = if kind == "broadcast" { format!("am broadcast {}", a) } else { format!("am start {}", a) };
                    match run_root_cmd(&cmd) { Ok(s) => (false, s), Err(e) => (true, e) }
                }
                "clipboard" => {
                    let op = args.and_then(|a| a.get("op")).and_then(|v| v.as_str()).unwrap_or("get");
                    let cmd = if op == "set" {
                        let t = args.and_then(|a| a.get("text")).and_then(|v| v.as_str()).unwrap_or("").replace('\'', "'\\''");
                        format!("cmd clipboard set '{}'", t)
                    } else {
                        "cmd clipboard get".into()
                    };
                    match run_root_cmd(&cmd) { Ok(s) => (false, s), Err(e) => (true, e) }
                }
                "read_file" => {
                    let path = args.and_then(|a| a.get("path")).and_then(|v| v.as_str()).unwrap_or("");
                    let max_b = args.and_then(|a| a.get("max_bytes")).and_then(|v| v.as_u64()).unwrap_or(100_000) as usize;
                    match fs::read(path) {
                        Ok(bytes) => {
                            let slice = &bytes[..bytes.len().min(max_b)];
                            (false, String::from_utf8_lossy(slice).into_owned())
                        }
                        Err(e) => (true, format!("Read error: {}", e)),
                    }
                }
                "write_file" => {
                    let path = args.and_then(|a| a.get("path")).and_then(|v| v.as_str()).unwrap_or("");
                    let content = args.and_then(|a| a.get("content")).and_then(|v| v.as_str()).unwrap_or("");
                    if let Some(parent) = Path::new(path).parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    match fs::write(path, content) {
                        Ok(_) => (false, format!("Wrote {} bytes to {}", content.len(), path)),
                        Err(e) => (true, format!("Write error: {}", e)),
                    }
                }
                "list_dir" => {
                    let path = args.and_then(|a| a.get("path")).and_then(|v| v.as_str()).unwrap_or(&cfg.home);
                    match fs::read_dir(path) {
                        Ok(entries) => {
                            let mut arr = Vec::new();
                            for e in entries.flatten() {
                                let name = e.file_name().to_string_lossy().into_owned();
                                let kind = match e.file_type() {
                                    Ok(ft) if ft.is_dir() => "dir",
                                    Ok(ft) if ft.is_symlink() => "symlink",
                                    _ => "file",
                                };
                                arr.push(Json::Obj(vec![
                                    ("name".into(), Json::Str(name)),
                                    ("type".into(), Json::Str(kind.into())),
                                ]));
                            }
                            (false, Json::Arr(arr).to_json_string())
                        }
                        Err(e) => (true, format!("List error: {}", e)),
                    }
                }
                "device_stats" => {
                    let mem = fs::read_to_string("/proc/meminfo").unwrap_or_default()
                        .lines().take(3).collect::<Vec<_>>().join(" | ");
                    let stats = Json::Obj(vec![
                        ("pid".into(), Json::Num(std::process::id() as f64)),
                        ("rss_kb".into(), Json::Num(read_rss_kb() as f64)),
                        ("uptime_s".into(), Json::Num(cfg.started_at.elapsed().as_secs() as f64)),
                        ("meminfo".into(), Json::Str(mem)),
                    ]);
                    (false, stats.to_json_string())
                }
                _ => return Some(format!(r#"{{"jsonrpc":"2.0","id":{},"error":{{"code":-32601,"message":"Unknown tool"}}}}"#, id_str)),
            };
            let mut esc = String::new();
            write_json_str(&text, &mut esc);
            Some(format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{{"content":[{{"type":"text","text":{}}}],"isError":{}}}}}"#,
                id_str, esc, is_err
            ))
        }
        _ => Some(format!(r#"{{"jsonrpc":"2.0","id":{},"error":{{"code":-32601,"message":"Method not found"}}}}"#, id_str)),
    }
}

// ============================================================================
// 5. HTTP/1.1 + WebSocket CDP Proxy Handler
// ============================================================================
fn write_http(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: Authorization, Content-Type, X-API-Key, Mcp-Session-Id\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nConnection: close\r\n\r\n{}",
        status, content_type, body.len(), body
    );
    let _ = stream.write_all(resp.as_bytes());
}

fn check_auth(headers: &HashMap<String, String>, query: &str, token: &str) -> bool {
    if let Some(a) = headers.get("authorization") {
        if a == &format!("Bearer {}", token) { return true; }
    }
    if let Some(k) = headers.get("x-api-key") {
        if k == token { return true; }
    }
    for pair in query.split('&') {
        if let Some(val) = pair.strip_prefix("token=") {
            if val == token { return true; }
        }
    }
    false
}

fn thorium_socket_present() -> bool {
    fs::read_to_string("/proc/net/unix")
        .map(|s| s.contains("chrome_devtools_remote"))
        .unwrap_or(false)
}

/// True when a deploy of the bridge is in flight.
///
/// `mb-bridge start` holds the lock while it installs the scripts and restarts
/// the gateway: the supervisor must not touch the browser during that window, or
/// it would undo the deploy of the owner.  A deploy that died does not block the
/// CDP for ever: the lock is ignored after the grace period.
fn deploy_in_flight(home: &str) -> bool {
    let path = format!("{}/mb-bridge/deploy.lock", home);
    match fs::metadata(&path) {
        Ok(meta) => match meta.modified().ok().and_then(|t| t.elapsed().ok()) {
            Some(age) => age.as_secs() < 900,
            None => false,
        },
        Err(_) => false,
    }
}

/// Ask the CDP (through the proxy, i.e. through the DevTools socket) for the
/// version of the browser.  `None` means the CDP is down.
///
/// This is the health of the CDP: the proxy forwards to the abstract socket, so
/// an answer here proves that the socket is there AND that the browser is
/// serving it.  The TCP port of the proxy alone proves nothing (the proxy
/// outlives the browser and answers HTTP 503 forever).
fn cdp_version(cfg: &Config) -> Option<String> {
    let addr = format!("127.0.0.1:{}", cfg.cdp_port);
    let mut sock = TcpStream::connect(&addr).ok()?;
    let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
    let req = format!(
        "GET /json/version HTTP/1.1\r\nHost: {}\r\nUser-Agent: mb-bridged\r\nConnection: close\r\n\r\n",
        addr
    );
    if sock.write_all(req.as_bytes()).is_err() {
        return None;
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = sock.read(&mut chunk) {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 64 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    if text.contains(" 200 ") && text.contains("\"Browser\"") {
        Some(text)
    } else {
        None
    }
}

fn heal_thorium_cdp(cfg: &Config) -> bool {
    let status = Command::new("/system/bin/sh")
        .args(["-c", &format!("LD_LIBRARY_PATH={}/lib {}/bin/thorium-cdp-ctl heal", cfg.prefix, cfg.prefix)])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    matches!(status, Ok(s) if s.success())
}

fn proxy_cdp(mut client: TcpStream, cfg: &Config, method: &str, target_path: &str, headers: &HashMap<String, String>, body: &[u8]) {
    let addr = format!("127.0.0.1:{}", cfg.cdp_port);
    let mut last_err = "connection refused".to_string();
    let mut upstream = match TcpStream::connect(&addr) {
        Ok(s) => Some(s),
        Err(e) => { last_err = e.to_string(); None }
    };
    if upstream.is_none() {
        // The proxy is down, or it is up but the browser behind it is dead (the
        // phone freezes the cached apps and the browser is not OOM-protected):
        // heal both and wait for the socket to be back.
        if !deploy_in_flight(&cfg.home) {
            let _ = heal_thorium_cdp(cfg);
        }
        for _ in 0..6 {
            thread::sleep(Duration::from_millis(500));
            match TcpStream::connect(&addr) {
                Ok(s) => { upstream = Some(s); break; }
                Err(e) => last_err = e.to_string(),
            }
        }
    }
    let mut up = match upstream {
        Some(s) => s,
        None => {
            write_http(&mut client, "503 Service Unavailable", "application/json", &format!(
                r#"{{"error":"Thorium CDP unavailable: {}","socket":{},"hint":"thorium-cdp-ctl heal"}}"#,
                last_err, thorium_socket_present()));
            return;
        }
    };
    let mut req_head = format!("{} {} HTTP/1.1\r\nHost: {}\r\n", method, target_path, addr);
    for (k, v) in headers {
        if k != "host" {
            req_head.push_str(&format!("{}: {}\r\n", k, v));
        }
    }
    req_head.push_str("\r\n");
    if up.write_all(req_head.as_bytes()).is_err() || (!body.is_empty() && up.write_all(body).is_err()) {
        return;
    }
    let _ = client.set_read_timeout(None);
    let _ = up.set_read_timeout(None);
    if let (Ok(mut c2), Ok(mut u2)) = (client.try_clone(), up.try_clone()) {
        let t = thread::spawn(move || { let _ = std::io::copy(&mut c2, &mut u2); });
        let _ = std::io::copy(&mut up, &mut client);
        let _ = t.join();
    }
}

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static REQ_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Last known state of the Thorium CDP (the DevTools socket answering).
static CDP_OK: AtomicBool = AtomicBool::new(false);
static REQ_ERR: AtomicU64 = AtomicU64::new(0);
static ACTIVE_CONNS: AtomicU64 = AtomicU64::new(0);

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 512 * 1024;
const MAX_CONCURRENT: u64 = 8;

fn handle_client(mut stream: TcpStream, cfg: Arc<Config>) {
    ACTIVE_CONNS.fetch_add(1, Ordering::Relaxed);
    REQ_TOTAL.fetch_add(1, Ordering::Relaxed);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let mut raw = Vec::with_capacity(2048);
    let mut buf = [0u8; 2048];
    let header_end;
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => { ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed); return; }
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
                if raw.len() > MAX_HEADER_BYTES {
                    REQ_ERR.fetch_add(1, Ordering::Relaxed);
                    ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
                    return;
                }
            }
        }
    }

    let head_str = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head_str.lines();
    let req_line = match lines.next() {
        Some(l) => l,
        None => { ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed); return; }
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let full_path = parts.next().unwrap_or("/");
    let (path, query) = full_path.split_once('?').unwrap_or((full_path, ""));

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    if method == "OPTIONS" {
        write_http(&mut stream, "204 No Content", "text/plain", "");
        ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
        return;
    }

    if path == "/health" {
        let body = format!(
            r#"{{"ok":true,"service":"mb-bridged","version":"5.4.0","pid":{},"rss_kb":{},"uptime_s":{},"req_total":{},"req_err":{},"active_conns":{},"cdp_socket":{},"cdp_ok":{}}}"#,
            std::process::id(),
            read_rss_kb(),
            cfg.started_at.elapsed().as_secs(),
            REQ_TOTAL.load(Ordering::Relaxed),
            REQ_ERR.load(Ordering::Relaxed),
            ACTIVE_CONNS.load(Ordering::Relaxed),
            thorium_socket_present(),
            CDP_OK.load(Ordering::Relaxed)
        );
        write_http(&mut stream, "200 OK", "application/json", &body);
        ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
        return;
    }

    if !check_auth(&headers, query, &cfg.token) {
        REQ_ERR.fetch_add(1, Ordering::Relaxed);
        write_http(&mut stream, "401 Unauthorized", "application/json", r#"{"error":"Unauthorized"}"#);
        ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
        return;
    }

    let raw_cl: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if raw_cl > MAX_BODY_BYTES {
        REQ_ERR.fetch_add(1, Ordering::Relaxed);
        write_http(&mut stream, "413 Payload Too Large", "application/json", r#"{"error":"Payload too large"}"#);
        ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
        return;
    }
    let mut body = raw[header_end..].to_vec();
    while body.len() < raw_cl {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&buf[..n]),
        }
    }

    if path == "/info" {
        let info = format!(
            r#"{{"ok":true,"service":"mb-bridged","version":"5.3.0","rss_kb":{},"uptime_s":{},"max_concurrent":{},"servers":["device","thorium-devtools","thorium-superpowers"],"endpoints":{{"streamableHttp":"/mcp/<server>","cdp":"/cdp/json/version"}},"cdp":{{"socket":{},"ok":{},"port":{}}},"sshPort":8022,"adbPort":5555}}"#,
            read_rss_kb(), cfg.started_at.elapsed().as_secs(), MAX_CONCURRENT,
            thorium_socket_present(), CDP_OK.load(Ordering::Relaxed), cfg.cdp_port
        );
        write_http(&mut stream, "200 OK", "application/json", &info);
        ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
        return;
    }

    if let Some(rest) = path.strip_prefix("/cdp") {
        let target = if rest.is_empty() { "/".to_string() } else { rest.to_string() };
        proxy_cdp(stream, &cfg, method, &target, &headers, &body);
        ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
        return;
    }

    if let Some(server_name) = path.strip_prefix("/mcp/") {
        if method != "POST" {
            write_http(&mut stream, "405 Method Not Allowed", "application/json", r#"{"error":"Use POST"}"#);
            ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        let server_name = server_name.trim_end_matches('/');
        let body_str = String::from_utf8_lossy(&body);
        let parsed = match JsonParser::parse(&body_str) {
            Ok(j) => j,
            Err(e) => {
                REQ_ERR.fetch_add(1, Ordering::Relaxed);
                write_http(&mut stream, "400 Bad Request", "application/json", &format!(r#"{{"error":"Invalid JSON: {}"}}"#, e));
                ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
                return;
            }
        };
        if server_name == "device" {
            match handle_device_mcp(&cfg, &parsed) {
                Some(resp) => write_http(&mut stream, "200 OK", "application/json", &resp),
                None => write_http(&mut stream, "202 Accepted", "application/json", ""),
            }
            ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        if let Some(mtx) = cfg.bridges.get(server_name) {
            let is_notif = parsed.get("id").is_none();
            let mut bridge = mtx.lock().unwrap_or_else(|e| e.into_inner());
            match bridge.send(&cfg, &body_str, is_notif) {
                Ok(Some(resp)) => write_http(&mut stream, "200 OK", "application/json", resp.trim()),
                Ok(None) => write_http(&mut stream, "202 Accepted", "application/json", ""),
                Err(e) => {
                    REQ_ERR.fetch_add(1, Ordering::Relaxed);
                    write_http(&mut stream, "502 Bad Gateway", "application/json", &format!(r#"{{"error":"{}"}}"#, e));
                }
            }
            ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        write_http(&mut stream, "404 Not Found", "application/json", r#"{"error":"Unknown MCP server"}"#);
        ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
        return;
    }

    write_http(&mut stream, "404 Not Found", "application/json", r#"{"error":"Not found"}"#);
    ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
}

fn main() {
    let home = env::var("HOME").unwrap_or_else(|_| "/data/data/com.termux/files/home".into());
    let prefix = env::var("PREFIX").unwrap_or_else(|_| format!("{}/usr", home));
    let port: u16 = env::var("MB_BRIDGE_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(8787);
    let cdp_port: u16 = env::var("THORIUM_CDP_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(9222);
    let token = load_or_create_token(&home);

    protect_from_oom();

    let mut bridges = HashMap::new();
    bridges.insert("thorium-devtools".into(), Mutex::new(StdioBridge::new(&format!("{}/bin/thorium-devtools-mcp", prefix))));
    bridges.insert("thorium-superpowers".into(), Mutex::new(StdioBridge::new(&format!("{}/bin/thorium-superpowers-mcp-sh", prefix))));

    let cfg = Arc::new(Config {
        home, prefix, port, cdp_port, token,
        started_at: Instant::now(),
        bridges,
    });

    // Supervisor of the Thorium CDP (64KB stack, wakes once per 30s).
    //
    // The phone freezes the cached apps under memory pressure and the browser is
    // NOT OOM-protected (the bridge is): the browser dies or stops answering,
    // the DevTools socket stops working and every /cdp route answers 503.  This
    // thread watches the CDP (the socket answering, end to end) and heals it.
    let cfg_sup = Arc::clone(&cfg);
    let _ = thread::Builder::new().name("cdp-sup".into()).stack_size(64 * 1024).spawn(move || {
        let mut fails: u32 = 0;
        loop {
            match cdp_version(&cfg_sup) {
                Some(_) => {
                    CDP_OK.store(true, Ordering::Relaxed);
                    fails = 0;
                }
                None => {
                    fails += 1;
                    // One miss can be a busy moment: heal only when it repeats.
                    if fails < 2 {
                        thread::sleep(Duration::from_secs(30));
                        continue;
                    }
                    CDP_OK.store(false, Ordering::Relaxed);
                    // A deploy of the owner is in flight: do not touch the browser,
                    // or the supervisor would undo the deploy.
                    if !deploy_in_flight(&cfg_sup.home) {
                        heal_thorium_cdp(&cfg_sup);
                    }
                    fails = 0;
                }
            }
            thread::sleep(Duration::from_secs(30));
        }
    });

    // Unkillable root-cgroup prompt refresher (runs every 180s even if agy-daemon/app dies)
    let home_bg = cfg.home.clone();
    let prefix_bg = cfg.prefix.clone();
    let _ = thread::Builder::new()
        .name("prompt-sync".into())
        .stack_size(64 * 1024)
        .spawn(move || loop {
            let _ = Command::new("/system/bin/sh")
                .args(["-c", &format!(
                    "HOME={} PREFIX={} LD_LIBRARY_PATH={}/lib PATH={}/bin:/system/bin {}/bin/mb-bridge export-prompt >/dev/null 2>&1",
                    home_bg, prefix_bg, prefix_bg, prefix_bg, prefix_bg
                )])
                .status();
            thread::sleep(Duration::from_secs(180));
        });

    let listener = TcpListener::bind(format!("0.0.0.0:{}", cfg.port))
        .expect("Failed to bind mb-bridged port");
    let mut last_reap = Instant::now();
    eprintln!("[mb-bridged] v5.2 hybrid-nonblocking listening on 0.0.0.0:{} (PID {}, RSS {} KB)", cfg.port, std::process::id(), read_rss_kb());

    for stream in listener.incoming().flatten() {
        if ACTIVE_CONNS.load(Ordering::Relaxed) >= 8 {
            drop(stream);
            continue;
        }
        let c = Arc::clone(&cfg);
        let _ = thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || handle_client(stream, c));
        if last_reap.elapsed() >= Duration::from_secs(60) {
            last_reap = Instant::now();
            for mtx in cfg.bridges.values() {
                if let Ok(mut b) = mtx.lock() {
                    b.reap_if_idle(600);
                }
            }
        }
    }
}

#[cfg(test)]
mod fuzz_tests {
    use super::*;

    #[test]
    fn fuzz_json_parser_10000_adversarial_cases() {
        // 1. Deep nesting stack-overflow bomb (5000 levels)
        let deep_arr = "[".repeat(5000) + &"]".repeat(5000);
        assert!(JsonParser::parse(&deep_arr).is_err());
        let deep_obj = "{\"a\":".repeat(200) + "1" + &"}".repeat(200);
        assert!(JsonParser::parse(&deep_obj).is_err());

        // 2. Malformed & edge-case corpus
        let corpus = [
            "", " ", "{", "}", "[", "]", "\"", "\"\\", "\"\\u\"", "\"\\uZZZZ\"",
            "{\"a\":}", "{1:2}", "[1,2,]", "{\"a\":1,}", "truefalse", "nul",
            "-", "1e999999", "0.0.0", "{\"a\":\"\\n\\r\\t\\b\\f\\\"\\\\\"}",
            "\x00\x01\x02", "[\"🚀\",{\"k\":\"ñáéíóú\"}]",
        ];
        for c in &corpus {
            let _ = JsonParser::parse(c);
        }

        // 3. 10,000 deterministic Xorshift64 fuzz mutations
        let mut seed: u64 = 0xdead_beef_cafe_babe;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let alphabet = b"{}[]:,\"\\0123456789-eE.truefalsn \n\t\x00\x7f";
        let mut s = String::with_capacity(256);
        for _ in 0..10_000 {
            s.clear();
            let len = (next_u64() % 180) as usize;
            for _ in 0..len {
                let idx = (next_u64() as usize) % alphabet.len();
                s.push(alphabet[idx] as char);
            }
            if let Ok(parsed) = JsonParser::parse(&s) {
                let _ = parsed.to_json_string();
            }
        }
    }
}
