//! youstream - Single-Binary Headless Camera Streamer (Pure Rust + Embedded fpgstream)
//! ------------------------------------------------------------------------------------
//! Zero external Cargo crates required. Designed to embed a custom minimal static
//! FFmpeg binary (`fpgstream`) directly inside the executable (`--cfg embed_ffmpeg`).
//!
//! Supported Targets:
//!   - Linux x86_64  (static musl, 0% disk usage via kernel memfd_create)
//!   - Linux aarch64 (Raspberry Pi / ARM64 static, 0% disk usage via memfd_create)
//!   - Windows x86_64 (MinGW-w64, DirectShow capture + Schannel/mbedTLS RTMPS)
//!
//! Compile with embedded fpgstream (Google Colab / CI):
//!   rustc -O -C lto=thin -C strip=symbols --cfg embed_ffmpeg main.rs -o youstream

#![allow(non_camel_case_types, dead_code)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::env;
use std::fmt;
use std::fs;
#[cfg(unix)]
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::raw::{c_char, c_int};
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd};

#[cfg(windows)]
use std::os::windows::process::CommandExt as WinCommandExt;

// ---------------------------------------------------------------------------
// Compile-Time Embedded fpgstream Payload (--cfg embed_ffmpeg)
// ---------------------------------------------------------------------------
#[cfg(all(embed_ffmpeg, not(windows)))]
static EMBEDDED_FPGSTREAM: &[u8] = include_bytes!("ffmpeg_bin");

#[cfg(all(embed_ffmpeg, windows))]
static EMBEDDED_FPGSTREAM: &[u8] = include_bytes!("ffmpeg.exe");

// ---------------------------------------------------------------------------
// Constants & Global Atomic State
// ---------------------------------------------------------------------------
const DEFAULT_YOUTUBE_INGEST_URL: &str = "rtmps://a.rtmps.youtube.com/live2";
const AUTO_MAX_SHUTTER_US: i64 = 20_000;        // 1/50 s
const MANUAL_MAX_SHUTTER_US: i64 = 500_000;     // 1/2 s
const LONG_SHUTTER_THRESHOLD_US: i64 = 33_333;  // > 1/30 s forces 1 FPS capture

#[cfg(unix)]
const CONTROL_SOCKET_NAME: &[u8] = b"\0youstream.active";
#[cfg(windows)]
const WINDOWS_CONTROL_ADDR: &str = "127.0.0.1:49321";

const DEFAULT_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/piboto/Piboto-Regular.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSansBold.ttf",
    "/system/fonts/Roboto-Bold.ttf",
    "/system/fonts/Roboto-Regular.ttf",
    "C:\\Windows\\Fonts\\arialbd.ttf",
    "C:\\Windows\\Fonts\\arial.ttf",
    "C:\\Windows\\Fonts\\segoeui.ttf",
];

static STOP_FLAG: AtomicBool = AtomicBool::new(false);
static RELOAD_FLAG: AtomicBool = AtomicBool::new(false);
static QUIET_LOGS: AtomicBool = AtomicBool::new(false);
static ACTIVE_CHILD_PID: AtomicUsize = AtomicUsize::new(0);

// ---------------------------------------------------------------------------
// OS Syscall FFI (Linux / Unix & Windows)
// ---------------------------------------------------------------------------
#[cfg(unix)]
#[repr(C)]
struct sockaddr_un {
    sun_family: u16,
    sun_path: [c_char; 108],
}

#[cfg(unix)]
const AF_UNIX: c_int = 1;
#[cfg(unix)]
const SOCK_STREAM: c_int = 1;
#[cfg(unix)]
const SIGHUP: c_int = 1;
#[cfg(unix)]
const SIGINT: c_int = 2;
#[cfg(unix)]
const SIGKILL: c_int = 9;
#[cfg(unix)]
const SIGTERM: c_int = 15;
#[cfg(unix)]
const SIG_IGN: usize = 1;
#[cfg(unix)]
const F_GETFL: c_int = 3;
#[cfg(unix)]
const F_SETFL: c_int = 4;
#[cfg(unix)]
const O_NONBLOCK: c_int = 0o4000;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const SYS_MEMFD_CREATE: isize = 279;
#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
const SYS_MEMFD_CREATE: isize = 319;
#[cfg(target_os = "linux")]
const MFD_CLOEXEC: usize = 0x0001;

#[cfg(unix)]
extern "C" {
    fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
    fn bind(sockfd: c_int, addr: *const sockaddr_un, addrlen: u32) -> c_int;
    fn listen(sockfd: c_int, backlog: c_int) -> c_int;
    fn accept(sockfd: c_int, addr: *mut sockaddr_un, addrlen: *mut u32) -> c_int;
    fn connect(sockfd: c_int, addr: *const sockaddr_un, addrlen: u32) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn pipe(fds: *mut c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn fork() -> c_int;
    fn setsid() -> c_int;
    fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
    fn _exit(status: c_int) -> !;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn getpid() -> c_int;
    #[cfg(target_os = "linux")]
    fn syscall(number: isize, ...) -> isize;
}

#[cfg(unix)]
extern "C" fn handle_exit_signal(_sig: c_int) {
    STOP_FLAG.store(true, Ordering::SeqCst);
    terminate_active_child();
}

#[cfg(windows)]
extern "system" {
    fn SetConsoleCtrlHandler(
        handler: Option<extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
}

#[cfg(windows)]
extern "system" fn win_ctrl_handler(_ctrl_type: u32) -> i32 {
    STOP_FLAG.store(true, Ordering::SeqCst);
    terminate_active_child();
    1
}

fn terminate_active_child() {
    let pid = ACTIVE_CHILD_PID.load(Ordering::SeqCst);
    if pid > 0 {
        #[cfg(unix)]
        unsafe {
            kill(pid as c_int, SIGTERM);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
    }
}

fn install_signal_handlers(#[allow(unused_variables)] ignore_hup: bool) {
    #[cfg(unix)]
    unsafe {
        signal(SIGINT, handle_exit_signal as usize);
        signal(SIGTERM, handle_exit_signal as usize);
        if ignore_hup {
            signal(SIGHUP, SIG_IGN);
        }
    }
    #[cfg(windows)]
    unsafe {
        SetConsoleCtrlHandler(Some(win_ctrl_handler), 1);
    }
}

// ---------------------------------------------------------------------------
// Error & Logging Helpers
// ---------------------------------------------------------------------------
#[derive(Debug)]
struct StreamError(String);

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<io::Error> for StreamError {
    fn from(err: io::Error) -> Self {
        StreamError(err.to_string())
    }
}

type Result<T> = std::result::Result<T, StreamError>;

fn log_msg(msg: &str) {
    if !QUIET_LOGS.load(Ordering::Relaxed) {
        println!("[youstream] {}", msg);
        let _ = io::stdout().flush();
    }
}

// ---------------------------------------------------------------------------
// Zero-Dependency JSON Parser & Escapers
// ---------------------------------------------------------------------------
#[derive(Clone, Debug)]
enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(BTreeMap<String, JsonVal>),
}

impl JsonVal {
    fn as_obj(&self) -> Option<&BTreeMap<String, JsonVal>> {
        if let JsonVal::Obj(m) = self { Some(m) } else { None }
    }
    fn as_str(&self) -> Option<&str> {
        if let JsonVal::Str(s) = self { Some(s) } else { None }
    }
    fn as_i64(&self) -> Option<i64> {
        match self {
            JsonVal::Num(n) if n.fract() == 0.0 => Some(*n as i64),
            JsonVal::Str(s) => s
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|n| n.fract() == 0.0)
                .map(|n| n as i64),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    src: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self { src: input.as_bytes(), pos: 0 }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn parse(&mut self) -> Result<JsonVal> {
        self.skip_ws();
        let val = self.parse_value()?;
        self.skip_ws();
        if self.pos != self.src.len() {
            return Err(StreamError("Trailing characters in JSON".into()));
        }
        Ok(val)
    }

    fn parse_value(&mut self) -> Result<JsonVal> {
        self.skip_ws();
        if self.pos >= self.src.len() {
            return Err(StreamError("Unexpected end of JSON".into()));
        }
        match self.src[self.pos] {
            b'{' => self.parse_obj(),
            b'[' => self.parse_arr(),
            b'"' => self.parse_str().map(JsonVal::Str),
            b't' if self.src[self.pos..].starts_with(b"true") => {
                self.pos += 4;
                Ok(JsonVal::Bool(true))
            }
            b'f' if self.src[self.pos..].starts_with(b"false") => {
                self.pos += 5;
                Ok(JsonVal::Bool(false))
            }
            b'n' if self.src[self.pos..].starts_with(b"null") => {
                self.pos += 4;
                Ok(JsonVal::Null)
            }
            b'-' | b'0'..=b'9' => self.parse_num(),
            c => Err(StreamError(format!("Unexpected JSON token: '{}'", c as char))),
        }
    }

    fn parse_obj(&mut self) -> Result<JsonVal> {
        self.pos += 1;
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.pos < self.src.len() && self.src[self.pos] == b'}' {
            self.pos += 1;
            return Ok(JsonVal::Obj(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_str()?;
            self.skip_ws();
            if self.pos >= self.src.len() || self.src[self.pos] != b':' {
                return Err(StreamError("Expected ':' in JSON object".into()));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            if self.pos >= self.src.len() {
                return Err(StreamError("Unterminated JSON object".into()));
            }
            match self.src[self.pos] {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(map));
                }
                _ => return Err(StreamError("Expected ',' or '}' in JSON object".into())),
            }
        }
    }

    fn parse_arr(&mut self) -> Result<JsonVal> {
        self.pos += 1;
        let mut arr = Vec::new();
        self.skip_ws();
        if self.pos < self.src.len() && self.src[self.pos] == b']' {
            self.pos += 1;
            return Ok(JsonVal::Arr(arr));
        }
        loop {
            arr.push(self.parse_value()?);
            self.skip_ws();
            if self.pos >= self.src.len() {
                return Err(StreamError("Unterminated JSON array".into()));
            }
            match self.src[self.pos] {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(arr));
                }
                _ => return Err(StreamError("Expected ',' or ']' in JSON array".into())),
            }
        }
    }

    fn parse_str(&mut self) -> Result<String> {
        if self.pos >= self.src.len() || self.src[self.pos] != b'"' {
            return Err(StreamError("Expected '\"' for JSON string".into()));
        }
        self.pos += 1;
        let mut out: Vec<u8> = Vec::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            self.pos += 1;
            if b == b'"' {
                return Ok(String::from_utf8_lossy(&out).into_owned());
            }
            if b == b'\\' {
                if self.pos >= self.src.len() {
                    return Err(StreamError("Unterminated string escape".into()));
                }
                let esc = self.src[self.pos];
                self.pos += 1;
                match esc {
                    b'"' => out.push(b'"'),
                    b'\\' => out.push(b'\\'),
                    b'/' => out.push(b'/'),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'u' => {
                        if self.pos + 4 > self.src.len() {
                            return Err(StreamError("Invalid \\u escape".into()));
                        }
                        let hex = std::str::from_utf8(&self.src[self.pos..self.pos + 4])
                            .map_err(|_| StreamError("Invalid UTF-8 in \\u".into()))?;
                        let code = u32::from_str_radix(hex, 16)
                            .map_err(|_| StreamError("Invalid hex in \\u".into()))?;
                        if let Some(ch) = char::from_u32(code) {
                            out.extend_from_slice(ch.encode_utf8(&mut [0u8; 4]).as_bytes());
                        }
                        self.pos += 4;
                    }
                    _ => out.push(esc),
                }
            } else {
                out.push(b);
            }
        }
        Err(StreamError("Unterminated JSON string".into()))
    }

    fn parse_num(&mut self) -> Result<JsonVal> {
        let start = self.pos;
        while self.pos < self.src.len()
            && matches!(self.src[self.pos], b'-' | b'+' | b'0'..=b'9' | b'.' | b'e' | b'E')
        {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.src[start..self.pos])
            .map_err(|_| StreamError("Invalid number UTF-8".into()))?;
        let num = s.parse::<f64>().map_err(|_| StreamError(format!("Invalid JSON number: {}", s)))?;
        Ok(JsonVal::Num(num))
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ---------------------------------------------------------------------------
// Configuration, CLI Arguments & Overlay Settings
// ---------------------------------------------------------------------------
#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetMode {
    Youtube,
    LocalHttp,
}

impl TargetMode {
    fn as_str(&self) -> &'static str {
        match self {
            TargetMode::Youtube => "youtube",
            TargetMode::LocalHttp => "local-http",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OverlayPos {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl OverlayPos {
    fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "top-left" => Ok(Self::TopLeft),
            "top-right" => Ok(Self::TopRight),
            "bottom-left" => Ok(Self::BottomLeft),
            "bottom-right" => Ok(Self::BottomRight),
            _ => Err(StreamError(format!(
                "Invalid position '{}'. Use top-left, top-right, bottom-left, or bottom-right.",
                s
            ))),
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            Self::TopLeft => "top-left",
            Self::TopRight => "top-right",
            Self::BottomLeft => "bottom-left",
            Self::BottomRight => "bottom-right",
        }
    }

    fn coords(&self) -> (&'static str, &'static str) {
        match self {
            Self::TopLeft => ("16", "16"),
            Self::TopRight => ("w-tw-16", "16"),
            Self::BottomLeft => ("16", "h-th-16"),
            Self::BottomRight => ("w-tw-16", "h-th-16"),
        }
    }
}

#[derive(Clone)]
struct StreamSettings {
    name: String,
    device: String,
    format_label: String,
    ffmpeg_input_format: String,
    width: u32,
    height: u32,
    capture_fps: u32,
    exposure_mode: String,
    shutter_us: i64,
    gain_mode: String,
    gain_value: Option<i64>,
    wb_mode: String,
    wb_temperature: Option<i64>,
    image: BTreeMap<String, Option<i64>>,
    output_width: u32,
    output_height: u32,
    output_fps: u32,
    bitrate_kbps: u32,
    watermark_text: Option<String>,
    watermark_pos: OverlayPos,
    timestamp_enabled: bool,
    timestamp_pos: OverlayPos,
    timestamp_format: String,
    font_file: Option<String>,
    font_size: u32,
}

impl StreamSettings {
    fn to_json(&self) -> String {
        let opt_i64 = |v: Option<i64>| match v {
            Some(n) => n.to_string(),
            None => "null".to_string(),
        };
        let opt_str = |v: Option<&String>| match v {
            Some(s) => format!("\"{}\"", json_escape(s)),
            None => "null".to_string(),
        };
        format!(
            concat!(
                "{{\n",
                "  \"name\": \"{}\",\n",
                "  \"camera\": {{\n",
                "    \"device\": \"{}\",\n",
                "    \"format\": \"{}\",\n",
                "    \"width\": {},\n",
                "    \"height\": {},\n",
                "    \"fps\": {}\n",
                "  }},\n",
                "  \"exposure\": {{\n",
                "    \"mode\": \"{}\",\n",
                "    \"shutter_us\": {}\n",
                "  }},\n",
                "  \"gain\": {{\n",
                "    \"mode\": \"{}\",\n",
                "    \"value\": {}\n",
                "  }},\n",
                "  \"white_balance\": {{\n",
                "    \"mode\": \"{}\",\n",
                "    \"temperature\": {}\n",
                "  }},\n",
                "  \"image\": {{\n",
                "    \"brightness\": {},\n",
                "    \"contrast\": {},\n",
                "    \"saturation\": {},\n",
                "    \"sharpness\": {},\n",
                "    \"gamma\": {}\n",
                "  }},\n",
                "  \"streaming\": {{\n",
                "    \"resolution\": \"{}x{}\",\n",
                "    \"fps\": {},\n",
                "    \"bitrate_kbps\": {}\n",
                "  }},\n",
                "  \"overlay\": {{\n",
                "    \"watermark\": {},\n",
                "    \"watermark_pos\": \"{}\",\n",
                "    \"timestamp\": {},\n",
                "    \"timestamp_pos\": \"{}\",\n",
                "    \"timestamp_format\": \"{}\",\n",
                "    \"font_file\": {},\n",
                "    \"font_size\": {}\n",
                "  }}\n",
                "}}"
            ),
            json_escape(&self.name),
            json_escape(&self.device),
            json_escape(&self.format_label),
            self.width,
            self.height,
            self.capture_fps,
            json_escape(&self.exposure_mode),
            self.shutter_us,
            json_escape(&self.gain_mode),
            opt_i64(self.gain_value),
            json_escape(&self.wb_mode),
            opt_i64(self.wb_temperature),
            opt_i64(self.image.get("brightness").copied().flatten()),
            opt_i64(self.image.get("contrast").copied().flatten()),
            opt_i64(self.image.get("saturation").copied().flatten()),
            opt_i64(self.image.get("sharpness").copied().flatten()),
            opt_i64(self.image.get("gamma").copied().flatten()),
            self.output_width,
            self.output_height,
            self.output_fps,
            self.bitrate_kbps,
            opt_str(self.watermark_text.as_ref()),
            self.watermark_pos.as_str(),
            if self.timestamp_enabled { "true" } else { "false" },
            self.timestamp_pos.as_str(),
            json_escape(&self.timestamp_format),
            opt_str(self.font_file.as_ref()),
            self.font_size,
        )
    }
}

struct CliArgs {
    profile: Option<String>,
    config: Option<String>,
    fpgstream_bin: Option<String>,
    validate: bool,
    self_test: bool,
    show_config: bool,
    stop: bool,
    status: bool,
    target: TargetMode,
    stream_key: Option<String>,
    ingest_url: String,
    http_host: String,
    http_port: u16,
    background: bool,
    exposure: String,
    shutter: Option<String>,
    capture_fps: Option<u32>,
    output_fps: Option<u32>,
    watermark: Option<String>,
    watermark_pos: OverlayPos,
    timestamp: bool,
    timestamp_pos: OverlayPos,
    timestamp_format: String,
    font_file: Option<String>,
    font_size: u32,
    preset: String,
    threads: u32,
    reconnect_delay: u64,
    max_restarts: usize,
}

fn print_help() {
    println!(
        "youstream — Single-Binary Headless Camera Streamer (Embedded fpgstream)\n\n\
        USAGE:\n  youstream [OPTIONS]\n\n\
        OPTIONS:\n\
          --profile <NAME>           Permanent profile name (config/permanent/<NAME>.json)\n\
          --config <PATH>            Explicit JSON configuration file path\n\
          --fpgstream-bin <PATH>     Override path to fpgstream/ffmpeg executable\n\
          --youtube                  Stream directly to YouTube Live RTMPS (default)\n\
          --stream-key <KEY_OR_URL>  YouTube stream key or full rtmps:// URL (or env YOUSTREAM_STREAM_KEY)\n\
          --ingest-url <URL>         Custom RTMP/RTMPS ingest base URL (default: rtmps://a.rtmps.youtube.com/live2)\n\
          --local-http               Stream over local LAN HTTP\n\
          --http-host <IP>           Bind host for --local-http (default: 0.0.0.0)\n\
          --http-port <PORT>         Bind port for --local-http (default: 8080)\n\
          --background, --bg         Run detached in background daemon mode\n\
          --status                   Show status of active youstream instance\n\
          --stop                     Stop active youstream instance\n\
          --validate                 Validate profile, fpgstream capabilities, and camera controls\n\
          --show-config              Print resolved settings without streaming\n\
          --exposure <MODE>          profile | auto | manual (default: profile)\n\
          --shutter <VAL>            Shutter override (e.g. 1/50, 1/2, 0.5s, 20ms, 500000us)\n\
          --capture-fps <1..60>      Override camera capture FPS\n\
          --output-fps <1..60>       Override output stream FPS\n\
          --watermark <TEXT>         Overlay watermark text on every frame\n\
          --watermark-pos <POS>      top-left | top-right | bottom-left | bottom-right (default: bottom-left)\n\
          --timestamp                Overlay live timestamp on every frame\n\
          --timestamp-pos <POS>      top-left | top-right | bottom-left | bottom-right (default: top-left)\n\
          --timestamp-format <FMT>   strftime format (default: \"%Y-%m-%d %H:%M:%S\")\n\
          --font-file <PATH>         Path to .ttf/.otf font file for watermark/timestamp\n\
          --font-size <8..144>       Overlay font size in pixels (default: 22)\n\
          --preset <PRESET>          ultrafast | superfast | veryfast (default: ultrafast)\n\
          --threads <1..8>           x264 encoder threads (default: 2)\n\
          --reconnect-delay <1..300> Seconds between auto-restarts (default: 5)\n\
          --max-restarts <N>         Max auto-restarts; 0 = unlimited (default: 0)\n\
          --self-test                Check the embedded fpgstream (no camera needed)\n\
          -h, --help                 Show this help message"
    );
}

fn parse_cli() -> Result<CliArgs> {
    let env_key = env::var("YOUSTREAM_STREAM_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env::var("ASTROSTREAM_STREAM_KEY").ok().filter(|s| !s.trim().is_empty()));

    let mut args = CliArgs {
        profile: None,
        config: None,
        fpgstream_bin: None,
        validate: false,
        self_test: false,
        show_config: false,
        stop: false,
        status: false,
        target: TargetMode::Youtube,
        stream_key: env_key,
        ingest_url: env::var("YOUSTREAM_INGEST_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_YOUTUBE_INGEST_URL.to_string()),
        http_host: "0.0.0.0".into(),
        http_port: 8080,
        background: false,
        exposure: "profile".into(),
        shutter: None,
        capture_fps: None,
        output_fps: None,
        watermark: None,
        watermark_pos: OverlayPos::BottomLeft,
        timestamp: false,
        timestamp_pos: OverlayPos::TopLeft,
        timestamp_format: "%Y-%m-%d %H:%M:%S".into(),
        font_file: None,
        font_size: 22,
        preset: "ultrafast".into(),
        threads: 2,
        reconnect_delay: 5,
        max_restarts: 0,
    };

    let raw: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    let next_val = |idx: &mut usize, flag: &str| -> Result<String> {
        *idx += 1;
        raw.get(*idx)
            .cloned()
            .ok_or_else(|| StreamError(format!("Option {} requires a value", flag)))
    };

    let mut target_set = false;
    let mut action_count = 0;

    while i < raw.len() {
        let arg = raw[i].as_str();
        if let Some((flag, val)) = arg.split_once('=') {
            match flag {
                "--profile" => args.profile = Some(val.into()),
                "--config" => args.config = Some(val.into()),
                "--fpgstream-bin" | "--ffmpeg-bin" => args.fpgstream_bin = Some(val.into()),
                "--stream-key" => args.stream_key = Some(val.into()),
                "--ingest-url" => args.ingest_url = val.into(),
                "--http-host" => args.http_host = val.into(),
                "--http-port" => args.http_port = val.parse().map_err(|_| StreamError("Invalid --http-port".into()))?,
                "--exposure" => args.exposure = val.into(),
                "--shutter" => args.shutter = Some(val.into()),
                "--capture-fps" => args.capture_fps = Some(val.parse().map_err(|_| StreamError("Invalid --capture-fps".into()))?),
                "--output-fps" => args.output_fps = Some(val.parse().map_err(|_| StreamError("Invalid --output-fps".into()))?),
                "--watermark" => args.watermark = Some(val.into()),
                "--watermark-pos" => args.watermark_pos = OverlayPos::parse(val)?,
                "--timestamp-pos" => args.timestamp_pos = OverlayPos::parse(val)?,
                "--timestamp-format" => args.timestamp_format = val.into(),
                "--font-file" => args.font_file = Some(val.into()),
                "--font-size" => args.font_size = val.parse().map_err(|_| StreamError("Invalid --font-size".into()))?,
                "--preset" => args.preset = val.into(),
                "--threads" => args.threads = val.parse().map_err(|_| StreamError("Invalid --threads".into()))?,
                "--reconnect-delay" => args.reconnect_delay = val.parse().map_err(|_| StreamError("Invalid --reconnect-delay".into()))?,
                "--max-restarts" => args.max_restarts = val.parse().map_err(|_| StreamError("Invalid --max-restarts".into()))?,
                _ => return Err(StreamError(format!("Unknown option: {}", flag))),
            }
        } else {
            match arg {
                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                "--profile" => args.profile = Some(next_val(&mut i, arg)?),
                "--config" => args.config = Some(next_val(&mut i, arg)?),
                "--fpgstream-bin" | "--ffmpeg-bin" => args.fpgstream_bin = Some(next_val(&mut i, arg)?),
                "--stream-key" => args.stream_key = Some(next_val(&mut i, arg)?),
                "--ingest-url" => args.ingest_url = next_val(&mut i, arg)?,
                "--validate" => { args.validate = true; action_count += 1; }
                "--self-test" => args.self_test = true,
                "--show-config" => { args.show_config = true; action_count += 1; }
                "--stop" => { args.stop = true; action_count += 1; }
                "--status" => { args.status = true; action_count += 1; }
                "--youtube" => {
                    if target_set && args.target != TargetMode::Youtube {
                        return Err(StreamError("Cannot combine --youtube and --local-http".into()));
                    }
                    args.target = TargetMode::Youtube;
                    target_set = true;
                }
                "--local-http" => {
                    if target_set && args.target != TargetMode::LocalHttp {
                        return Err(StreamError("Cannot combine --youtube and --local-http".into()));
                    }
                    args.target = TargetMode::LocalHttp;
                    target_set = true;
                }
                "--http-host" => args.http_host = next_val(&mut i, arg)?,
                "--http-port" => {
                    let v = next_val(&mut i, arg)?;
                    args.http_port = v.parse().map_err(|_| StreamError("Invalid --http-port".into()))?;
                }
                "--background" | "--bg" => args.background = true,
                "--exposure" => args.exposure = next_val(&mut i, arg)?,
                "--shutter" => args.shutter = Some(next_val(&mut i, arg)?),
                "--capture-fps" => {
                    let v = next_val(&mut i, arg)?;
                    args.capture_fps = Some(v.parse().map_err(|_| StreamError("Invalid --capture-fps".into()))?);
                }
                "--output-fps" => {
                    let v = next_val(&mut i, arg)?;
                    args.output_fps = Some(v.parse().map_err(|_| StreamError("Invalid --output-fps".into()))?);
                }
                "--watermark" => args.watermark = Some(next_val(&mut i, arg)?),
                "--watermark-pos" => args.watermark_pos = OverlayPos::parse(&next_val(&mut i, arg)?)?,
                "--timestamp" => args.timestamp = true,
                "--timestamp-pos" => args.timestamp_pos = OverlayPos::parse(&next_val(&mut i, arg)?)?,
                "--timestamp-format" => args.timestamp_format = next_val(&mut i, arg)?,
                "--font-file" => args.font_file = Some(next_val(&mut i, arg)?),
                "--font-size" => {
                    let v = next_val(&mut i, arg)?;
                    args.font_size = v.parse().map_err(|_| StreamError("Invalid --font-size".into()))?;
                }
                "--preset" => args.preset = next_val(&mut i, arg)?,
                "--threads" => {
                    let v = next_val(&mut i, arg)?;
                    args.threads = v.parse().map_err(|_| StreamError("Invalid --threads".into()))?;
                }
                "--reconnect-delay" => {
                    let v = next_val(&mut i, arg)?;
                    args.reconnect_delay = v.parse().map_err(|_| StreamError("Invalid --reconnect-delay".into()))?;
                }
                "--max-restarts" => {
                    let v = next_val(&mut i, arg)?;
                    args.max_restarts = v.parse().map_err(|_| StreamError("Invalid --max-restarts".into()))?;
                }
                _ => return Err(StreamError(format!("Unknown argument: {}", arg))),
            }
        }
        i += 1;
    }

    if args.profile.is_some() && args.config.is_some() {
        return Err(StreamError("Cannot specify both --profile and --config".into()));
    }
    if action_count > 1 {
        return Err(StreamError("Only one of --validate, --show-config, --stop, or --status may be used".into()));
    }
    if (args.stop || args.status)
        && (args.background
            || target_set
            || args.profile.is_some()
            || args.config.is_some()
            || args.exposure != "profile"
            || args.shutter.is_some()
            || args.capture_fps.is_some()
            || args.output_fps.is_some()
            || args.watermark.is_some()
            || args.timestamp)
    {
        return Err(StreamError("--stop / --status cannot be combined with streaming options".into()));
    }
    if args.background && (args.validate || args.show_config) {
        return Err(StreamError("--background cannot be combined with --validate or --show-config".into()));
    }
    if !matches!(args.exposure.as_str(), "profile" | "auto" | "manual") {
        return Err(StreamError("--exposure must be profile, auto, or manual".into()));
    }
    if !matches!(args.preset.as_str(), "ultrafast" | "superfast" | "veryfast") {
        return Err(StreamError("--preset must be ultrafast, superfast, or veryfast".into()));
    }
    if args.http_port == 0 {
        return Err(StreamError("--http-port must be between 1 and 65535".into()));
    }
    if let Some(fps) = args.capture_fps {
        if !(1..=60).contains(&fps) {
            return Err(StreamError("--capture-fps must be between 1 and 60".into()));
        }
    }
    if let Some(fps) = args.output_fps {
        if !(1..=60).contains(&fps) {
            return Err(StreamError("--output-fps must be between 1 and 60".into()));
        }
    }
    if !(8..=144).contains(&args.font_size) {
        return Err(StreamError("--font-size must be between 8 and 144".into()));
    }
    if !(1..=8).contains(&args.threads) {
        return Err(StreamError("--threads must be between 1 and 8".into()));
    }
    if !(1..=300).contains(&args.reconnect_delay) {
        return Err(StreamError("--reconnect-delay must be between 1 and 300".into()));
    }

    Ok(args)
}

// ---------------------------------------------------------------------------
// Embedded fpgstream Runtime Loader (0% Disk Usage on Linux via memfd_create)
// ---------------------------------------------------------------------------
struct FpgstreamRuntime {
    bin_path: PathBuf,
    source_label: &'static str,
    #[cfg(target_os = "linux")]
    _memfd_owner: Option<File>,
}

fn load_fpgstream_runtime(explicit_bin: Option<&str>) -> Result<FpgstreamRuntime> {
    if let Some(path_str) = explicit_bin {
        let p = PathBuf::from(path_str);
        if !p.is_file() {
            return Err(StreamError(format!("Specified --fpgstream-bin not found: {}", p.display())));
        }
        return Ok(FpgstreamRuntime {
            bin_path: p,
            source_label: "external (--fpgstream-bin)",
            #[cfg(target_os = "linux")]
            _memfd_owner: None,
        });
    }

    #[cfg(embed_ffmpeg)]
    {
        #[cfg(target_os = "linux")]
        {
            // Load embedded fpgstream directly into kernel RAM (0% disk writes)
            let name = b"fpgstream\0";
            let fd = unsafe { syscall(SYS_MEMFD_CREATE, name.as_ptr(), MFD_CLOEXEC) } as c_int;
            if fd >= 0 {
                let mut file = unsafe { File::from_raw_fd(fd) };
                file.write_all(EMBEDDED_FPGSTREAM)
                    .map_err(|e| StreamError(format!("Failed writing fpgstream to memfd: {}", e)))?;
                let proc_path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
                return Ok(FpgstreamRuntime {
                    bin_path: proc_path,
                    source_label: "embedded-memfd (0% disk usage)",
                    _memfd_owner: Some(file),
                });
            }
            return Err(StreamError(format!(
                "memfd_create failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        // Windows: unpack once to the OS temp directory
        #[cfg(not(target_os = "linux"))]
        {
        let bin_name = if cfg!(windows) {
            format!("fpgstream_{}.exe", EMBEDDED_FPGSTREAM.len())
        } else {
            format!("fpgstream_{}", EMBEDDED_FPGSTREAM.len())
        };
        let out_path = env::temp_dir().join(bin_name);
        let needs_write = fs::read(&out_path).map_or(true, |d| d != EMBEDDED_FPGSTREAM);
        if needs_write {
            let tmp_path = env::temp_dir().join(format!("fpgstream_tmp_{}", std::process::id()));
            fs::write(&tmp_path, EMBEDDED_FPGSTREAM)
                .map_err(|e| StreamError(format!("Failed unpacking embedded fpgstream: {}", e)))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755));
            }
            fs::rename(&tmp_path, &out_path)
                .map_err(|e| StreamError(format!("Failed installing fpgstream: {}", e)))?;
        }
        return Ok(FpgstreamRuntime {
            bin_path: out_path,
            source_label: "embedded-temp",
            #[cfg(target_os = "linux")]
            _memfd_owner: None,
        });
        }
    }

    #[cfg(not(embed_ffmpeg))]
    {
        let exe_dir = get_base_dir();
        let candidates = if cfg!(windows) {
            vec![
                exe_dir.join("fpgstream.exe"),
                exe_dir.join("ffmpeg.exe"),
                PathBuf::from("fpgstream.exe"),
                PathBuf::from("ffmpeg.exe"),
            ]
        } else {
            vec![
                exe_dir.join("fpgstream"),
                exe_dir.join("ffmpeg"),
                PathBuf::from("fpgstream"),
                PathBuf::from("ffmpeg"),
            ]
        };
        for cand in candidates {
            if cand.is_file() || run_cmd(&cand, &["-version"]).is_ok() {
                return Ok(FpgstreamRuntime {
                    bin_path: cand,
                    source_label: "system/adjacent binary",
                    #[cfg(target_os = "linux")]
                    _memfd_owner: None,
                });
            }
        }
        Err(StreamError(
            "No fpgstream or ffmpeg executable found. Build with --cfg embed_ffmpeg or pass --fpgstream-bin <PATH>.".into(),
        ))
    }
}

fn run_cmd(bin: &Path, args: &[&str]) -> Result<(i32, String, String)> {
    let mut cmd = Command::new(bin);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd
        .output()
        .map_err(|e| StreamError(format!("Failed executing {}: {}", bin.display(), e)))?;
    Ok((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn parse_shutter_to_us(raw: &str) -> Result<i64> {
    let text = raw.trim().to_ascii_lowercase().replace(' ', "");
    if text.is_empty() {
        return Err(StreamError("Empty --shutter value".into()));
    }
    let us = if let Some(v) = text.strip_suffix("us") {
        v.parse::<f64>().map_err(|_| StreamError("Invalid shutter us".into()))?.round() as i64
    } else if let Some(v) = text.strip_suffix("ms") {
        (v.parse::<f64>().map_err(|_| StreamError("Invalid shutter ms".into()))? * 1000.0).round() as i64
    } else {
        let has_s = text.ends_with('s');
        let clean = text.strip_suffix('s').unwrap_or(&text);
        if let Some((num_s, den_s)) = clean.split_once('/') {
            let num: f64 = num_s.parse().map_err(|_| StreamError("Invalid shutter fraction".into()))?;
            let den: f64 = den_s.parse().map_err(|_| StreamError("Invalid shutter fraction".into()))?;
            if num <= 0.0 || den <= 0.0 {
                return Err(StreamError("Shutter fraction values must be positive".into()));
            }
            ((num / den) * 1_000_000.0).round().max(1.0) as i64
        } else if clean.contains('.') || has_s {
            let sec: f64 = clean.parse().map_err(|_| StreamError("Invalid shutter seconds".into()))?;
            (sec * 1_000_000.0).round().max(1.0) as i64
        } else {
            let val: i64 = clean.parse().map_err(|_| StreamError("Invalid shutter integer".into()))?;
            if val < 100 {
                return Err(StreamError(
                    "Ambiguous shutter value. Specify units (e.g. '1/2', '0.5s', '20ms', or '500000us').".into(),
                ));
            }
            val
        }
    };
    if us <= 0 {
        return Err(StreamError("Shutter speed must be greater than zero".into()));
    }
    Ok(us)
}

fn format_shutter(us: i64) -> String {
    if us >= 1000 {
        let den = (1_000_000.0 / us as f64).round() as i64;
        if den >= 2 && ((1_000_000.0 / den as f64) - us as f64).abs() <= 50.0 {
            return format!("{} us (~1/{}s)", us, den);
        }
    }
    format!("{} us ({:.4}s)", us, us as f64 / 1_000_000.0)
}

fn get_base_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn discover_camera_devices(fpgstream_bin: &Path) -> Vec<String> {
    let mut devices = Vec::new();
    #[cfg(target_os = "linux")]
    {
        let _ = fpgstream_bin;
        if let Ok(entries) = fs::read_dir("/dev") {
            let mut devs: Vec<String> = entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with("video") {
                        Some(format!("/dev/{}", name))
                    } else {
                        None
                    }
                })
                .collect();
            devs.sort();
            devices.extend(devs);
        }
    }
    #[cfg(windows)]
    {
        if let Ok((_, stdout, stderr)) = run_cmd(
            fpgstream_bin,
            &["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"],
        ) {
            let combined = format!("{}\n{}", stdout, stderr);
            let mut in_video = true;
            for line in combined.lines() {
                if line.contains("DirectShow video devices") {
                    in_video = true;
                    continue;
                }
                if line.contains("DirectShow audio devices") {
                    in_video = false;
                    continue;
                }
                if in_video && !line.contains("Alternative name") && !line.contains("(audio)") {
                    if let (Some(q1), Some(q2)) = (line.find('"'), line.rfind('"')) {
                        if q2 > q1 + 1 {
                            let dev_name = format!("video={}", &line[q1 + 1..q2]);
                            if !devices.contains(&dev_name) {
                                devices.push(dev_name);
                            }
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = fpgstream_bin;
    }
    devices
}

fn default_config_json(fpgstream_bin: &Path) -> String {
    let discovered = discover_camera_devices(fpgstream_bin);
    let default_dev = discovered
        .first()
        .cloned()
        .unwrap_or_else(|| if cfg!(windows) { "auto".into() } else { "/dev/video0".into() });

    format!(
        concat!(
            "{{\n",
            "  \"name\": \"Default Profile\",\n",
            "  \"camera\": {{\n",
            "    \"device\": \"{}\",\n",
            "    \"format\": \"MJPEG\",\n",
            "    \"width\": 1280,\n",
            "    \"height\": 720,\n",
            "    \"fps\": 30\n",
            "  }},\n",
            "  \"exposure\": {{\n",
            "    \"mode\": \"auto\",\n",
            "    \"shutter_us\": 20000\n",
            "  }},\n",
            "  \"gain\": {{\n",
            "    \"mode\": \"auto\",\n",
            "    \"value\": null\n",
            "  }},\n",
            "  \"white_balance\": {{\n",
            "    \"mode\": \"auto\",\n",
            "    \"temperature\": null\n",
            "  }},\n",
            "  \"image\": {{\n",
            "    \"brightness\": null,\n",
            "    \"contrast\": null,\n",
            "    \"saturation\": null,\n",
            "    \"sharpness\": null,\n",
            "    \"gamma\": null\n",
            "  }},\n",
            "  \"streaming\": {{\n",
            "    \"resolution\": \"1280x720\",\n",
            "    \"fps\": 30,\n",
            "    \"bitrate_kbps\": 4000\n",
            "  }},\n",
            "  \"overlay\": {{\n",
            "    \"watermark\": null,\n",
            "    \"watermark_pos\": \"bottom-left\",\n",
            "    \"timestamp\": false,\n",
            "    \"timestamp_pos\": \"top-left\",\n",
            "    \"timestamp_format\": \"%Y-%m-%d %H:%M:%S\",\n",
            "    \"font_file\": null,\n",
            "    \"font_size\": 22\n",
            "  }}\n",
            "}}"
        ),
        json_escape(&default_dev)
    )
}

fn resolve_config_path(args: &CliArgs, fpgstream_bin: &Path) -> Result<PathBuf> {
    if let Some(ref cfg) = args.config {
        let p = PathBuf::from(cfg);
        if !p.is_file() {
            return Err(StreamError(format!("Configuration file not found: {}", p.display())));
        }
        return Ok(p);
    }
    let base_dir = get_base_dir();

    if let Some(ref prof) = args.profile {
        let safe: String = prof
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '.' | '-'))
            .collect::<String>()
            .trim()
            .to_string();
        if safe.is_empty() || safe == "." || safe == ".." {
            return Err(StreamError("Invalid profile name".into()));
        }
        let p = base_dir.join("config").join("permanent").join(format!("{}.json", safe));
        if !p.is_file() {
            return Err(StreamError(format!("Permanent profile not found: {}", p.display())));
        }
        return Ok(p);
    }

    let temp = base_dir.join("config").join("temporary").join("current.json");
    Ok(temp)
}

/// Maps a camera name written for the other OS to something usable here.
fn portable_device(device: String) -> String {
    if cfg!(windows) {
        if device == "auto" || device.starts_with("/dev/") {
            "auto".into()
        } else if device.starts_with("video=") || device.is_empty() {
            device
        } else {
            format!("video={}", device)
        }
    } else if device == "auto" || device.starts_with("video=") {
        "/dev/video0".into()
    } else {
        device
    }
}

fn validate_device_path(device: &str) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        if !device.starts_with("/dev/video") && !device.starts_with("/dev/v4l/") {
            return Err(StreamError(format!("Unsupported Linux camera device path: {}", device)));
        }
        let meta = fs::metadata(device)
            .map_err(|_| StreamError(format!("Camera device does not exist: {}", device)))?;
        if !meta.file_type().is_char_device() {
            return Err(StreamError(format!("Path is not a video character device: {}", device)));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        if device.trim().is_empty() {
            return Err(StreamError("Camera device name cannot be empty".into()));
        }
    }
    Ok(())
}

fn parse_settings_from_json_str(raw_text: &str, args: Option<&CliArgs>) -> Result<StreamSettings> {
    let root = JsonParser::new(raw_text).parse()?;
    let obj = root.as_obj().ok_or_else(|| StreamError("Config root must be a JSON object".into()))?;

    fn section<'a>(obj: &'a BTreeMap<String, JsonVal>, k: &str) -> Option<&'a BTreeMap<String, JsonVal>> {
        obj.get(k).and_then(|v| v.as_obj())
    }

    let camera = section(obj, "camera");
    let exposure = section(obj, "exposure");
    let gain = section(obj, "gain");
    let wb = section(obj, "white_balance");
    let streaming = section(obj, "streaming");
    let raw_img = section(obj, "image");
    let overlay = section(obj, "overlay");

    let default_dev = if cfg!(windows) { "auto" } else { "/dev/video0" };
    let device = camera
        .and_then(|c| c.get("device"))
        .and_then(|v| v.as_str())
        .unwrap_or(default_dev)
        .trim()
        .to_string();
    let device = portable_device(device);
    // --self-test replaces the camera with a test pattern, so none has to exist.
    if !args.map_or(false, |a| a.self_test) {
        validate_device_path(&device)?;
    }

    let fmt = camera
        .and_then(|c| c.get("format"))
        .and_then(|v| v.as_str())
        .unwrap_or("MJPEG")
        .to_ascii_uppercase();
    let (ffmpeg_input_format, format_label) = match fmt.as_str() {
        "MJPEG" | "MJPG" => ("mjpeg".into(), "MJPEG".into()),
        "YUYV" | "YUYV422" | "YUY2" => ("yuyv422".into(), "YUYV".into()),
        _ => return Err(StreamError(format!("Unsupported camera format: {}", fmt))),
    };

    let width = camera.and_then(|c| c.get("width")).and_then(|v| v.as_i64()).unwrap_or(1280) as u32;
    let height = camera.and_then(|c| c.get("height")).and_then(|v| v.as_i64()).unwrap_or(720) as u32;
    let mut capture_fps = camera.and_then(|c| c.get("fps")).and_then(|v| v.as_i64()).unwrap_or(30) as u32;
    if width < 160 || height < 120 || !(1..=60).contains(&capture_fps) {
        return Err(StreamError("Invalid camera capture resolution or FPS".into()));
    }

    let res_str = streaming
        .and_then(|s| s.get("resolution"))
        .and_then(|v| v.as_str())
        .unwrap_or("1280x720")
        .to_ascii_lowercase();
    let (ow_s, oh_s) = res_str
        .split_once('x')
        .ok_or_else(|| StreamError(format!("Invalid output resolution: {}", res_str)))?;
    let output_width: u32 = ow_s.trim().parse().map_err(|_| StreamError("Invalid output width".into()))?;
    let output_height: u32 = oh_s.trim().parse().map_err(|_| StreamError("Invalid output height".into()))?;
    if !(160..=7680).contains(&output_width)
        || !(120..=4320).contains(&output_height)
        || output_width % 2 != 0
        || output_height % 2 != 0
    {
        return Err(StreamError("Output resolution must be even and between 160x120 and 7680x4320".into()));
    }

    let mut output_fps = streaming.and_then(|s| s.get("fps")).and_then(|v| v.as_i64()).unwrap_or(30) as u32;
    let bitrate_kbps = streaming.and_then(|s| s.get("bitrate_kbps")).and_then(|v| v.as_i64()).unwrap_or(4000) as u32;
    if !(1..=60).contains(&output_fps) || !(250..=50000).contains(&bitrate_kbps) {
        return Err(StreamError("Invalid output FPS or bitrate_kbps".into()));
    }

    let mut exposure_mode = exposure
        .and_then(|e| e.get("mode"))
        .and_then(|v| v.as_str())
        .unwrap_or("auto")
        .to_ascii_lowercase();
    if !matches!(exposure_mode.as_str(), "auto" | "manual") {
        return Err(StreamError(format!("Unsupported exposure mode: {}", exposure_mode)));
    }
    let mut shutter_us = exposure.and_then(|e| e.get("shutter_us")).and_then(|v| v.as_i64()).unwrap_or(20_000);
    if shutter_us <= 0 {
        return Err(StreamError("Shutter exposure must be > 0".into()));
    }

    let gain_mode = gain
        .and_then(|g| g.get("mode"))
        .and_then(|v| v.as_str())
        .unwrap_or("auto")
        .to_ascii_lowercase();
    if !matches!(gain_mode.as_str(), "auto" | "manual" | "maximum") {
        return Err(StreamError(format!("Unsupported gain mode: {}", gain_mode)));
    }
    let gain_value = gain.and_then(|g| g.get("value")).and_then(|v| v.as_i64());

    let wb_mode = wb
        .and_then(|w| w.get("mode"))
        .and_then(|v| v.as_str())
        .unwrap_or("auto")
        .to_ascii_lowercase();
    if !matches!(wb_mode.as_str(), "auto" | "manual") {
        return Err(StreamError(format!("Unsupported white balance mode: {}", wb_mode)));
    }
    let wb_temperature = wb.and_then(|w| w.get("temperature")).and_then(|v| v.as_i64());

    let mut image = BTreeMap::new();
    for key in ["brightness", "contrast", "saturation", "sharpness", "gamma"] {
        let val = raw_img.and_then(|m| m.get(key)).and_then(|v| v.as_i64());
        image.insert(key.to_string(), val);
    }

    // Read overlay config from JSON first, then apply CLI overrides if provided
    let mut watermark_text = overlay
        .and_then(|o| o.get("watermark"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut watermark_pos = overlay
        .and_then(|o| o.get("watermark_pos"))
        .and_then(|v| v.as_str())
        .and_then(|s| OverlayPos::parse(s).ok())
        .unwrap_or(OverlayPos::BottomLeft);
    let mut timestamp_enabled = overlay
        .and_then(|o| o.get("timestamp"))
        .map(|v| matches!(v, JsonVal::Bool(true)))
        .unwrap_or(false);
    let mut timestamp_pos = overlay
        .and_then(|o| o.get("timestamp_pos"))
        .and_then(|v| v.as_str())
        .and_then(|s| OverlayPos::parse(s).ok())
        .unwrap_or(OverlayPos::TopLeft);
    let mut timestamp_format = overlay
        .and_then(|o| o.get("timestamp_format"))
        .and_then(|v| v.as_str())
        .unwrap_or("%Y-%m-%d %H:%M:%S")
        .to_string();
    let mut raw_font_file = overlay
        .and_then(|o| o.get("font_file"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut font_size = overlay
        .and_then(|o| o.get("font_size"))
        .and_then(|v| v.as_i64())
        .map(|n| n.clamp(8, 144) as u32)
        .unwrap_or(22);

    if let Some(cli) = args {
        let shutter_override = match &cli.shutter {
            Some(s) => Some(parse_shutter_to_us(s)?),
            None => None,
        };

        if cli.exposure == "auto" {
            exposure_mode = "auto".into();
            if let Some(s) = shutter_override {
                if s > AUTO_MAX_SHUTTER_US {
                    return Err(StreamError(format!(
                        "Auto exposure shutter cap cannot exceed 1/50s ({} us). Use --exposure manual.",
                        AUTO_MAX_SHUTTER_US
                    )));
                }
                shutter_us = s;
            } else {
                shutter_us = AUTO_MAX_SHUTTER_US;
            }
            capture_fps = cli.capture_fps.unwrap_or(30);
            output_fps = cli.output_fps.unwrap_or(30);
        } else {
            if cli.exposure == "manual" {
                exposure_mode = "manual".into();
            }
            if let Some(s) = shutter_override {
                if exposure_mode == "auto" && s > AUTO_MAX_SHUTTER_US {
                    return Err(StreamError("Profile exposure is 'auto' (max 1/50s). Pass --exposure manual.".into()));
                }
                shutter_us = s;
            }
            if exposure_mode == "manual" {
                if shutter_us > MANUAL_MAX_SHUTTER_US {
                    return Err(StreamError(format!(
                        "Manual shutter cannot exceed 1/2s ({} us).",
                        MANUAL_MAX_SHUTTER_US
                    )));
                }
                if cfg!(target_os = "linux") && shutter_us > LONG_SHUTTER_THRESHOLD_US {
                    if let Some(cfps) = cli.capture_fps {
                        if cfps > 1 {
                            return Err(StreamError(
                                "At manual shutter > 1/30s, capture FPS must stay at 1 FPS to prevent overheating.".into(),
                            ));
                        }
                    }
                    capture_fps = 1;
                    if cli.exposure == "manual" && cli.output_fps.is_none() && output_fps < 15 {
                        output_fps = 30;
                    }
                }
            }
            if let Some(cfps) = cli.capture_fps {
                capture_fps = cfps;
            }
            if let Some(ofps) = cli.output_fps {
                output_fps = ofps;
            }
        }

        if let Some(ref wm) = cli.watermark {
            let trimmed = wm.trim();
            watermark_text = if trimmed.is_empty() { None } else { Some(trimmed.to_string()) };
            watermark_pos = cli.watermark_pos;
        }
        if cli.timestamp {
            timestamp_enabled = true;
            timestamp_pos = cli.timestamp_pos;
            timestamp_format = cli.timestamp_format.clone();
        }
        if let Some(ref f) = cli.font_file {
            raw_font_file = Some(f.clone());
        }
        if cli.font_size != 22 {
            font_size = cli.font_size;
        }
    } else if cfg!(target_os = "linux") && exposure_mode == "manual" && shutter_us > LONG_SHUTTER_THRESHOLD_US {
        capture_fps = 1;
    }

    let mut font_file = None;
    if watermark_text.is_some() || timestamp_enabled {
        if let Some(ref fpath) = raw_font_file {
            if !Path::new(fpath).is_file() {
                return Err(StreamError(format!("Font file not found: {}", fpath)));
            }
            font_file = Some(fpath.clone());
        } else {
            for cand in DEFAULT_FONT_CANDIDATES {
                if Path::new(cand).is_file() {
                    font_file = Some((*cand).to_string());
                    break;
                }
            }
        }
        if font_file.is_none() {
            return Err(StreamError(
                "No font found for overlays. Pass --font-file <PATH.ttf> (or install fonts-dejavu).".into(),
            ));
        }
    }

    Ok(StreamSettings {
        name: obj.get("name").and_then(|v| v.as_str()).unwrap_or("Unnamed").to_string(),
        device,
        format_label,
        ffmpeg_input_format,
        width,
        height,
        capture_fps,
        exposure_mode,
        shutter_us,
        gain_mode,
        gain_value,
        wb_mode,
        wb_temperature,
        image,
        output_width,
        output_height,
        output_fps,
        bitrate_kbps,
        watermark_text,
        watermark_pos,
        timestamp_enabled,
        timestamp_pos,
        timestamp_format,
        font_file,
        font_size,
    })
}

fn load_and_validate_settings(path: &Path, args: &CliArgs, fpgstream_bin: &Path) -> Result<StreamSettings> {
    let raw_text = if args.config.is_none() && args.profile.is_none() && !path.is_file() {
        default_config_json(fpgstream_bin)
    } else {
        fs::read_to_string(path)
            .map_err(|e| StreamError(format!("Cannot read config {}: {}", path.display(), e)))?
    };
    let settings = parse_settings_from_json_str(&raw_text, Some(args))?;
    if args.target == TargetMode::Youtube && settings.output_fps < 15 {
        log_msg(&format!(
            "WARNING: output FPS ({}) is below YouTube's typical 30 FPS expectation.",
            settings.output_fps
        ));
    }
    Ok(settings)
}

// ---------------------------------------------------------------------------
// V4L2 Hardware Camera Controls (Linux) + Cross-Platform Fallback
// ---------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[derive(Default)]
struct V4l2Ctrl {
    kind: String,
    min: Option<i64>,
    max: Option<i64>,
    step: i64,
    default_val: Option<i64>,
    read_only: bool,
    inactive: bool,
    menu: BTreeMap<i64, String>,
}

#[cfg(target_os = "linux")]
fn list_v4l2_controls(device: &str) -> Result<HashMap<String, V4l2Ctrl>> {
    let (code, stdout, stderr) = run_cmd(Path::new("v4l2-ctl"), &["-d", device, "--list-ctrls-menus"])?;
    if code != 0 {
        let err = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
        return Err(StreamError(format!("Cannot inspect camera controls: {}", err)));
    }

    let mut ctrls: HashMap<String, V4l2Ctrl> = HashMap::new();
    let mut current: Option<String> = None;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            current = None;
            continue;
        }
        if let Some(ref cur_name) = current {
            if let Some((idx_s, label)) = trimmed.split_once(':') {
                if let Ok(idx) = idx_s.trim().parse::<i64>() {
                    if let Some(c) = ctrls.get_mut(cur_name) {
                        c.menu.insert(idx, label.trim().to_string());
                        continue;
                    }
                }
            }
        }
        if let (Some(lparen), Some(rparen), Some(colon)) =
            (trimmed.find('('), trimmed.find(')'), trimmed.find(':'))
        {
            if lparen < rparen && rparen < colon {
                let name = trimmed[..lparen].split_whitespace().next().unwrap_or("").to_string();
                let kind = trimmed[lparen + 1..rparen].trim().to_ascii_lowercase();
                let details = &trimmed[colon + 1..];
                let mut entry = V4l2Ctrl { kind, step: 1, ..Default::default() };

                for token in details.split_whitespace() {
                    if let Some((k, v)) = token.split_once('=') {
                        match k {
                            "min" => entry.min = v.parse().ok(),
                            "max" => entry.max = v.parse().ok(),
                            "step" => entry.step = v.parse().unwrap_or(1).max(1),
                            "default" => entry.default_val = v.parse().ok(),
                            "flags" => {
                                entry.read_only = v.contains("read-only");
                                entry.inactive = v.contains("inactive");
                            }
                            _ => {}
                        }
                    }
                }
                if !name.is_empty() {
                    ctrls.insert(name.clone(), entry);
                    current = Some(name);
                }
            }
        }
    }
    Ok(ctrls)
}

#[cfg(target_os = "linux")]
fn set_v4l2_ctrl(
    device: &str,
    ctrls: &HashMap<String, V4l2Ctrl>,
    name: &str,
    mut value: i64,
    required: bool,
    retry_busy: bool,
) -> Result<bool> {
    let meta = match ctrls.get(name) {
        Some(m) => m,
        None => {
            if required {
                return Err(StreamError(format!("Camera lacks required control: {}", name)));
            }
            return Ok(false);
        }
    };
    if meta.read_only {
        if required {
            return Err(StreamError(format!("Camera control {} is read-only", name)));
        }
        return Ok(false);
    }
    if let Some(min) = meta.min {
        if value < min {
            return Err(StreamError(format!("{}={} is below camera min {}", name, value, min)));
        }
        if meta.step > 1 {
            let mut snapped = min + ((value - min + meta.step / 2) / meta.step) * meta.step;
            if let Some(max) = meta.max {
                snapped = snapped.min(max);
            }
            value = snapped.max(min);
        }
    }
    if let Some(max) = meta.max {
        if value > max {
            return Err(StreamError(format!("{}={} exceeds camera max {}", name, value, max)));
        }
    }

    let arg = format!("--set-ctrl={}={}", name, value);
    let (mut code, mut stdout, mut stderr) = run_cmd(Path::new("v4l2-ctl"), &["-d", device, &arg])?;
    if code != 0 && retry_busy {
        thread::sleep(Duration::from_millis(100));
        let res = run_cmd(Path::new("v4l2-ctl"), &["-d", device, &arg])?;
        code = res.0;
        stdout = res.1;
        stderr = res.2;
    }
    if code != 0 {
        let msg = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
        return Err(StreamError(format!("Cannot set {}={}: {}", name, value, msg)));
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
fn get_v4l2_ctrl(device: &str, name: &str) -> Option<i64> {
    let arg = format!("--get-ctrl={}", name);
    let (code, stdout, _) = run_cmd(Path::new("v4l2-ctl"), &["-d", device, &arg]).ok()?;
    if code != 0 {
        return None;
    }
    stdout.split_once(':')?.1.trim().parse().ok()
}

#[cfg(target_os = "linux")]
fn find_ctrl<'a>(ctrls: &HashMap<String, V4l2Ctrl>, names: &[&'a str]) -> Option<&'a str> {
    names.iter().copied().find(|n| ctrls.contains_key(*n))
}

#[cfg(target_os = "linux")]
fn apply_camera_profile(settings: &StreamSettings) -> Result<()> {
    let device = &settings.device;
    let Ok(ctrls) = list_v4l2_controls(device) else {
        log_msg("v4l2-ctl not available or camera has no UVC controls; proceeding with driver defaults.");
        return Ok(());
    };
    log_msg(&format!("Applying V4L2 controls on {}", device));

    if let Some(exp_auto) = find_ctrl(&ctrls, &["exposure_auto", "auto_exposure"]) {
        let meta = &ctrls[exp_auto];
        let is_menu = meta.kind == "menu" || meta.kind == "intmenu" || !meta.menu.is_empty();
        let target_val = if settings.exposure_mode == "auto" {
            meta.menu
                .iter()
                .find(|(_, lbl)| {
                    let l = lbl.to_ascii_lowercase();
                    l.contains("auto") || l.contains("aperture") || l.contains("continuous")
                })
                .map(|(k, _)| *k)
                .unwrap_or_else(|| {
                    if !meta.menu.is_empty() {
                        meta.default_val.or(meta.max).unwrap_or(3)
                    } else if is_menu {
                        0
                    } else {
                        1
                    }
                })
        } else {
            meta.menu
                .iter()
                .find(|(_, lbl)| lbl.to_ascii_lowercase().contains("manual"))
                .map(|(k, _)| *k)
                .unwrap_or(if is_menu { 1 } else { 0 })
        };
        set_v4l2_ctrl(device, &ctrls, exp_auto, target_val, false, false)?;
    }

    if settings.exposure_mode == "auto" {
        if let Some(dyn_ctrl) = find_ctrl(&ctrls, &["exposure_dynamic_framerate", "exposure_auto_priority"]) {
            let _ = set_v4l2_ctrl(device, &ctrls, dyn_ctrl, 0, false, false);
        }
        if let Some(cap_ctrl) = find_ctrl(&ctrls, &["auto_exposure_max", "exposure_time_max", "exposure_max"]) {
            let meta = &ctrls[cap_ctrl];
            let mut val = ((settings.shutter_us as f64 / 100.0).round() as i64).max(1);
            if let Some(min) = meta.min { val = val.max(min); }
            if let Some(max) = meta.max { val = val.min(max); }
            let _ = set_v4l2_ctrl(device, &ctrls, cap_ctrl, val, false, false);
        }
    } else {
        let exp_ctrl = find_ctrl(&ctrls, &["exposure_absolute", "exposure_time_absolute"])
            .ok_or_else(|| StreamError("Manual exposure selected, but camera lacks exposure_absolute control.".into()))?;
        let exp_val = ((settings.shutter_us as f64 / 100.0).round() as i64).max(1);
        set_v4l2_ctrl(device, &ctrls, exp_ctrl, exp_val, true, true)?;
    }

    if let Some(gain_auto) = find_ctrl(&ctrls, &["autogain", "gain_auto", "gain_automatic"]) {
        set_v4l2_ctrl(device, &ctrls, gain_auto, if settings.gain_mode == "auto" { 1 } else { 0 }, false, false)?;
    }
    if matches!(settings.gain_mode.as_str(), "manual" | "maximum") {
        let gain_ctrl = find_ctrl(&ctrls, &["gain", "analogue_gain", "analog_gain"])
            .ok_or_else(|| StreamError("Manual/maximum gain selected, but camera has no gain control.".into()))?;
        let gain_val = if settings.gain_mode == "maximum" {
            ctrls[gain_ctrl].max.ok_or_else(|| StreamError("Camera does not report max gain.".into()))?
        } else {
            settings.gain_value.ok_or_else(|| StreamError("Manual gain selected without gain value.".into()))?
        };
        set_v4l2_ctrl(device, &ctrls, gain_ctrl, gain_val, true, true)?;
        if let Some(actual) = get_v4l2_ctrl(device, gain_ctrl) {
            if actual != gain_val {
                return Err(StreamError(format!("Gain validation failed: requested {}, got {}", gain_val, actual)));
            }
        }
    }

    if let Some(wb_auto) = find_ctrl(&ctrls, &["white_balance_temperature_auto", "white_balance_automatic", "white_balance_auto"]) {
        set_v4l2_ctrl(device, &ctrls, wb_auto, if settings.wb_mode == "auto" { 1 } else { 0 }, false, false)?;
    }
    if settings.wb_mode == "manual" {
        let temp = settings.wb_temperature.ok_or_else(|| StreamError("Manual white balance has no temperature value.".into()))?;
        set_v4l2_ctrl(device, &ctrls, "white_balance_temperature", temp, true, true)?;
    }

    for (k, v) in &settings.image {
        if let Some(val) = v {
            if let Some(meta) = ctrls.get(k) {
                if !meta.inactive {
                    set_v4l2_ctrl(device, &ctrls, k, *val, false, false)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn apply_camera_profile(settings: &StreamSettings) -> Result<()> {
    if settings.exposure_mode == "manual" || settings.gain_mode != "auto" || settings.wb_mode != "auto" {
        log_msg("WARNING: manual exposure, gain and white balance are ignored on this OS.");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn check_device_busy_hint(device: &str) -> Result<()> {
    let my_pid = std::process::id().to_string();
    let Ok(entries) = fs::read_dir("/proc") else { return Ok(()) };
    for entry in entries.flatten() {
        let pid_str = entry.file_name();
        let pid_s = pid_str.to_string_lossy();
        if pid_s == my_pid || !pid_s.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if let Ok(fds) = fs::read_dir(entry.path().join("fd")) {
            for fd in fds.flatten() {
                if let Ok(target) = fs::read_link(fd.path()) {
                    if target.to_string_lossy() == device {
                        let comm = fs::read_to_string(entry.path().join("comm"))
                            .unwrap_or_else(|_| "unknown".into());
                        return Err(StreamError(format!(
                            "Camera {} is already in use by PID {} ({}). Stop other camera apps first.",
                            device, pid_s, comm.trim()
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn check_device_busy_hint(_device: &str) -> Result<()> {
    Ok(())
}

// ---------------------------------------------------------------------------
// fpgstream Capability Check & Command Line Builder
// ---------------------------------------------------------------------------
struct FpgstreamCaps {
    supports_fps_mode: bool,
    supports_rw_timeout: bool,
}

fn inspect_fpgstream(bin_path: &Path, target: TargetMode, scheme: &str, needs_drawtext: bool) -> Result<FpgstreamCaps> {
    let (_, encoders, _) = run_cmd(bin_path, &["-hide_banner", "-encoders"])?;
    let (_, filters, _) = run_cmd(bin_path, &["-hide_banner", "-filters"])?;
    let (_, help_long, _) = run_cmd(bin_path, &["-hide_banner", "-h", "long"])?;

    if !encoders.contains("libx264") {
        return Err(StreamError("fpgstream binary lacks libx264 encoder.".into()));
    }
    if !encoders.contains("aac") {
        return Err(StreamError("fpgstream binary lacks aac audio encoder.".into()));
    }
    if !filters.contains("anullsrc") {
        return Err(StreamError("fpgstream binary lacks anullsrc filter.".into()));
    }
    if needs_drawtext && !filters.contains("drawtext") {
        return Err(StreamError(
            "fpgstream binary was built without 'drawtext' (libfreetype). Disable --watermark/--timestamp or rebuild fpgstream with --enable-libfreetype.".into(),
        ));
    }

    let mut supports_rw_timeout = false;
    if target == TargetMode::Youtube {
        let (_, protocols, _) = run_cmd(bin_path, &["-hide_banner", "-protocols"])?;
        if !protocols.lines().any(|l| l.trim().eq_ignore_ascii_case(scheme)) {
            return Err(StreamError(format!(
                "fpgstream binary does not support '{}' protocol (rebuild with --enable-mbedtls or --enable-schannel).",
                scheme
            )));
        }
        let proto_arg = format!("protocol={}", scheme);
        let (_, proto_help, _) = run_cmd(bin_path, &["-hide_banner", "-h", &proto_arg])?;
        supports_rw_timeout = proto_help.contains("rw_timeout");
    }

    Ok(FpgstreamCaps {
        supports_fps_mode: help_long.contains("-fps_mode"),
        supports_rw_timeout,
    })
}

fn escape_drawtext(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace(':', "\\:")
        .replace('\'', "\\'")
        .replace('%', "\\%")
        .replace(['\n', '\r'], " ")
}

fn escape_drawtext_strftime(fmt: &str) -> String {
    // A ':' inside %{localtime:...} needs two levels of escaping.
    fmt.replace('\\', "")
        .replace('\'', "\u{2019}")
        .replace('{', "(")
        .replace('}', ")")
        .replace(':', "\\\\\\:")
        .replace(['\n', '\r'], " ")
}

fn escape_drawtext_literal(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace(':', "\\:")
        .replace('\'', "\u{2019}")
        .replace(['\n', '\r'], " ")
}

fn build_drawtext_filters(settings: &StreamSettings) -> Vec<String> {
    let mut filters = Vec::new();
    let font_opt = settings
        .font_file
        .as_ref()
        .map(|f| format!("fontfile='{}':", escape_drawtext(f)))
        .unwrap_or_default();
    let style = format!(
        "{}fontsize={}:fontcolor=white@0.92:box=1:boxcolor=black@0.48:boxborderw=6",
        font_opt, settings.font_size
    );

    if settings.timestamp_enabled {
        let (x, y) = settings.timestamp_pos.coords();
        let ts_fmt = escape_drawtext_strftime(&settings.timestamp_format);
        filters.push(format!(
            "drawtext={}:text='%{{localtime\\:{}}}':x={}:y={}",
            style, ts_fmt, x, y
        ));
    }

    if let Some(ref wm) = settings.watermark_text {
        let (x, base_y) = settings.watermark_pos.coords();
        let y_expr = if settings.timestamp_enabled && settings.watermark_pos == settings.timestamp_pos {
            let offset = settings.font_size + 18;
            if matches!(settings.timestamp_pos, OverlayPos::TopLeft | OverlayPos::TopRight) {
                format!("{}+{}", base_y, offset)
            } else {
                format!("{}-{}", base_y, offset)
            }
        } else {
            base_y.to_string()
        };
        filters.push(format!(
            "drawtext={}:expansion=none:text='{}':x={}:y={}",
            style,
            escape_drawtext_literal(wm),
            x,
            y_expr
        ));
    }

    filters
}

fn resolve_youtube_stream_url(args: &CliArgs) -> Result<(String, String)> {
    let ingest = args.ingest_url.trim().trim_end_matches('/');
    let key = args
        .stream_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            StreamError(
                "Missing YouTube stream key. Pass --stream-key <YOUR_KEY> (or set YOUSTREAM_STREAM_KEY).".into(),
            )
        })?;

    if key.contains('<') || key.contains('>') {
        return Err(StreamError("Invalid placeholder characters in --stream-key.".into()));
    }
    if key.chars().any(char::is_whitespace) || ingest.chars().any(char::is_whitespace) {
        return Err(StreamError("YouTube ingest URL or stream key contains whitespace.".into()));
    }

    if key.starts_with("rtmps://") || key.starts_with("rtmp://") {
        let sk = key.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
        if sk.is_empty() {
            return Err(StreamError("Stream URL is missing stream key segment.".into()));
        }
        Ok((key.to_string(), sk))
    } else {
        if !ingest.starts_with("rtmps://") && !ingest.starts_with("rtmp://") {
            return Err(StreamError("--ingest-url must begin with rtmps:// or rtmp://".into()));
        }
        let sk = key.trim_matches('/');
        if sk.is_empty() {
            return Err(StreamError("--stream-key cannot be empty.".into()));
        }
        Ok((format!("{}/{}", ingest, sk), sk.to_string()))
    }
}

/// Picks the listed DirectShow mode closest to the profile: size first, then FPS, then format.
/// Returns input options, or None if the camera lists nothing usable.
fn pick_dshow_mode(bin: &Path, settings: &StreamSettings) -> Option<Vec<String>> {
    if !cfg!(windows) {
        return None;
    }
    let (_, _, listing) = run_cmd(
        bin,
        &["-hide_banner", "-f", "dshow", "-list_options", "true", "-i", settings.device.as_str()],
    )
    .ok()?;
    let want_w: i64 = settings.width.to_string().parse().ok()?;
    let want_h: i64 = settings.height.to_string().parse().ok()?;
    let want_fps: f64 = settings.capture_fps.to_string().parse().ok()?;
    let fps_of = |text: &str| -> Option<f64> {
        text.split("fps=").nth(1)?.split_whitespace().next()?.parse().ok()
    };

    let mut best: Option<((i64, i64, bool), Vec<String>)> = None;
    for line in listing.lines() {
        let Some((head, max)) = line.split_once(" max s=") else { continue };
        let (option, value) = if head.contains("vcodec=mjpeg") {
            ("-vcodec", "mjpeg")
        } else if let Some(rest) = head.split("pixel_format=").nth(1) {
            ("-pixel_format", rest.split_whitespace().next().unwrap_or(""))
        } else {
            continue;
        };
        let size = max.split_whitespace().next().unwrap_or("");
        let Some((w, h)) = size.split_once('x') else { continue };
        let (Ok(w), Ok(h)) = (w.parse::<i64>(), h.parse::<i64>()) else { continue };
        let (Some(low), Some(high)) = (fps_of(head), fps_of(max)) else { continue };
        if value.is_empty() || low > high {
            continue;
        }
        let fps = want_fps.clamp(low, high);
        let score = (
            (w - want_w).abs() + (h - want_h).abs(),
            ((want_fps - fps).abs() * 100.0) as i64,
            (value == "mjpeg") != (settings.ffmpeg_input_format == "mjpeg"),
        );
        if best.as_ref().map_or(true, |(s, _)| score < *s) {
            let mode = ["-framerate", &fps.to_string(), "-video_size", size, option, value]
                .iter()
                .map(|a| a.to_string())
                .collect();
            best = Some((score, mode));
        }
    }
    best.map(|(_, mode)| mode)
}

/// Runs the real streaming command for one second, with a test pattern in place of the camera.
fn self_test_pipeline(bin: &Path, args: &CliArgs, caps: &FpgstreamCaps) -> Result<()> {
    let settings = parse_settings_from_json_str(&default_config_json(bin), Some(args))?;
    for (target, url) in [(TargetMode::LocalHttp, None), (TargetMode::Youtube, Some("pipe:1"))] {
        let mut cmd_args = build_fpgstream_args(
            &settings, target, url, &args.preset, args.threads, caps, "pipe:2", None,
        )?;
        let start = cmd_args.iter().position(|a| a == "v4l2" || a == "dshow").map(|i| i - 1);
        let end = cmd_args.iter().position(|a| *a == settings.device);
        let (Some(start), Some(end)) = (start, end) else {
            return Err(StreamError("Self-test could not locate the camera input".into()));
        };
        let source = format!(
            "testsrc2=size={}x{}:rate={}",
            settings.width, settings.height, settings.capture_fps
        );
        cmd_args.splice(start..=end, ["-re", "-f", "lavfi", "-i", source.as_str()].map(String::from));
        let last = cmd_args.len() - 1;
        cmd_args.splice(last..last, ["-t", "1"].map(String::from));
        let refs: Vec<&str> = cmd_args.iter().map(String::as_str).collect();
        let (code, _, stderr) = run_cmd(bin, &refs)?;
        if code != 0 {
            return Err(StreamError(format!("Self-test encode failed (code {}): {}", code, stderr.trim())));
        }
    }
    Ok(())
}

fn find_ca_bundle() -> Option<String> {
    env::var("SSL_CERT_FILE")
        .ok()
        .into_iter()
        .chain(
            [
                "/etc/ssl/certs/ca-certificates.crt",
                "/etc/pki/tls/certs/ca-bundle.crt",
                "/etc/ssl/ca-bundle.pem",
                "/etc/ssl/cert.pem",
            ]
            .iter()
            .map(|p| p.to_string()),
        )
        .find(|p| Path::new(p).is_file())
}

fn build_fpgstream_args(
    settings: &StreamSettings,
    target: TargetMode,
    stream_url: Option<&str>,
    preset: &str,
    threads: u32,
    caps: &FpgstreamCaps,
    progress_target: &str,
    camera_mode: Option<&[String]>,
) -> Result<Vec<String>> {
    let gop = (settings.output_fps * 2).max(2);

    // Render scaling and text overlays at capture_fps BEFORE duplicating frames to output_fps
    let mut vf_chain = vec![
        format!("scale={}:{}:force_original_aspect_ratio=decrease", settings.output_width, settings.output_height),
        format!("pad={}:{}:(ow-iw)/2:(oh-ih)/2", settings.output_width, settings.output_height),
        "setsar=1".into(),
        "format=yuv420p".into(),
    ];
    vf_chain.extend(build_drawtext_filters(settings));
    vf_chain.push(format!("fps={}", settings.output_fps));

    let fps_flag = if caps.supports_fps_mode { "-fps_mode" } else { "-vsync" };

    let mut args = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-loglevel".into(), "info".into(),
        "-nostats".into(),
        "-stats_period".into(), "5".into(),
        "-progress".into(), progress_target.to_string(),
        "-use_wallclock_as_timestamps".into(), "1".into(),
    ];

    if cfg!(windows) {
        args.extend([
            "-f".into(), "dshow".into(),
            "-rtbufsize".into(), "32M".into(),
        ]);
        if let Some(mode) = camera_mode {
            args.extend_from_slice(mode);
        } else {
            args.extend([
            "-framerate".into(), settings.capture_fps.to_string(),
            "-video_size".into(), format!("{}x{}", settings.width, settings.height),
        ]);
        if settings.ffmpeg_input_format == "mjpeg" {
            args.extend(["-vcodec".into(), "mjpeg".into()]);
        } else {
            args.extend(["-pixel_format".into(), settings.ffmpeg_input_format.clone()]);
        }
        }
        args.extend(["-i".into(), settings.device.clone()]);
    } else {
        args.extend([
            "-f".into(), "v4l2".into(),
            "-input_format".into(), settings.ffmpeg_input_format.clone(),
            "-framerate".into(), settings.capture_fps.to_string(),
            "-video_size".into(), format!("{}x{}", settings.width, settings.height),
            "-i".into(), settings.device.clone(),
        ]);
    }

    args.extend([
        "-re".into(),
        "-f".into(), "lavfi".into(),
        "-i".into(), "anullsrc=channel_layout=stereo:sample_rate=44100,aformat=sample_fmts=s16".into(),

        "-map".into(), "0:v:0".into(),
        "-map".into(), "1:a:0".into(),
        "-vf".into(), vf_chain.join(","),
        fps_flag.into(), "cfr".into(),

        "-c:v".into(), "libx264".into(),
        "-preset".into(), preset.into(),
        "-tune".into(), "zerolatency".into(),
        "-threads".into(), threads.to_string(),
        "-pix_fmt".into(), "yuv420p".into(),
        "-profile:v".into(), "high".into(),
        "-r".into(), settings.output_fps.to_string(),
        "-g".into(), gop.to_string(),
        "-keyint_min".into(), gop.to_string(),
        "-sc_threshold".into(), "0".into(),
        "-b:v".into(), format!("{}k", settings.bitrate_kbps),
        "-maxrate".into(), format!("{}k", settings.bitrate_kbps),
        "-bufsize".into(), format!("{}k", settings.bitrate_kbps * 2),

        "-c:a".into(), "aac".into(),
        "-b:a".into(), "128k".into(),
        "-ar".into(), "44100".into(),
        "-ac".into(), "2".into(),

        "-avoid_negative_ts".into(), "make_zero".into(),
        "-max_muxing_queue_size".into(), "2048".into(),
        "-flush_packets".into(), "1".into(),
    ]);

    if target == TargetMode::LocalHttp {
        args.extend([
            "-f".into(), "mp4".into(),
            "-movflags".into(), "+frag_keyframe+empty_moov+default_base_moof".into(),
            "pipe:1".into(),
        ]);
    } else {
        let url = stream_url.ok_or_else(|| StreamError("Missing YouTube stream URL".into()))?;
        args.extend(["-f".into(), "flv".into(), "-flvflags".into(), "no_duration_filesize".into()]);
        if caps.supports_rw_timeout {
            args.extend(["-rw_timeout".into(), "15000000".into()]);
        }
        // Windows fpgstream uses Schannel and the system certificate store.
        if !cfg!(windows) && url.starts_with("rtmps://") {
            let ca = find_ca_bundle().ok_or_else(|| {
                StreamError("No CA certificates found. Install ca-certificates or set SSL_CERT_FILE.".into())
            })?;
            args.extend(["-tls_verify".into(), "1".into(), "-ca_file".into(), ca]);
        }
        args.push(url.to_string());
    }

    Ok(args)
}

// ---------------------------------------------------------------------------
// In-Memory fMP4 Broadcast Hub & Local HTTP Server
// ---------------------------------------------------------------------------
struct StreamStats {
    frame: String,
    fps: String,
    bitrate: String,
    out_time: String,
    speed: String,
    last_frame: Option<u64>,
    last_frame_change: Instant,
    last_error: String,
}

impl StreamStats {
    fn new() -> Self {
        Self {
            frame: "0".into(),
            fps: "0".into(),
            bitrate: "0".into(),
            out_time: "00:00:00".into(),
            speed: "0x".into(),
            last_frame: None,
            last_frame_change: Instant::now(),
            last_error: String::new(),
        }
    }
}

struct ClientQueue {
    items: VecDeque<Option<Arc<Vec<u8>>>>,
}

struct HubInner {
    init_segment: Option<Vec<u8>>,
    latest_fragment: Option<Arc<Vec<u8>>>,
    generation: u64,
    closed: bool,
    clients: HashMap<u64, Arc<(Mutex<ClientQueue>, Condvar)>>,
    next_cid: u64,
}

struct Fmp4Hub {
    state: Mutex<HubInner>,
    cond: Condvar,
}

impl Fmp4Hub {
    fn new() -> Self {
        Self {
            state: Mutex::new(HubInner {
                init_segment: None,
                latest_fragment: None,
                generation: 0,
                closed: false,
                clients: HashMap::new(),
                next_cid: 1,
            }),
            cond: Condvar::new(),
        }
    }

    fn reset(&self) {
        let mut st = self.state.lock().unwrap();
        st.init_segment = None;
        st.latest_fragment = None;
        st.generation += 1;
        for client in st.clients.values() {
            let (m, cv) = &**client;
            let mut q = m.lock().unwrap();
            q.items.clear();
            q.items.push_back(None);
            cv.notify_all();
        }
        st.clients.clear();
        self.cond.notify_all();
    }

    fn close(&self) {
        let mut st = self.state.lock().unwrap();
        st.closed = true;
        for client in st.clients.values() {
            let (m, cv) = &**client;
            let mut q = m.lock().unwrap();
            q.items.clear();
            q.items.push_back(None);
            cv.notify_all();
        }
        st.clients.clear();
        self.cond.notify_all();
    }

    fn set_init(&self, data: Vec<u8>) {
        let mut st = self.state.lock().unwrap();
        st.init_segment = Some(data);
        self.cond.notify_all();
    }

    fn publish_fragment(&self, frag: Vec<u8>) {
        let frag = Arc::new(frag);
        let mut st = self.state.lock().unwrap();
        st.latest_fragment = Some(frag.clone());
        for client in st.clients.values() {
            let (m, cv) = &**client;
            let mut q = m.lock().unwrap();
            while q.items.len() >= 8 {
                q.items.pop_front();
            }
            q.items.push_back(Some(frag.clone()));
            cv.notify_one();
        }
        self.cond.notify_all();
    }

    fn subscribe(
        &self,
        timeout: Duration,
    ) -> Option<(u64, Vec<u8>, Option<Arc<Vec<u8>>>, Arc<(Mutex<ClientQueue>, Condvar)>, u64)> {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while !st.closed && !STOP_FLAG.load(Ordering::Relaxed) {
            if let (Some(init), Some(latest)) = (st.init_segment.clone(), st.latest_fragment.clone()) {
                let cid = st.next_cid;
                st.next_cid += 1;
                let cq = Arc::new((Mutex::new(ClientQueue { items: VecDeque::with_capacity(8) }), Condvar::new()));
                st.clients.insert(cid, cq.clone());
                return Some((cid, init, Some(latest), cq, st.generation));
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait_for = (deadline - now).min(Duration::from_millis(500));
            let (guard, _) = self.cond.wait_timeout(st, wait_for).unwrap();
            st = guard;
        }
        None
    }

    fn unsubscribe(&self, cid: u64, gen: u64) {
        let mut st = self.state.lock().unwrap();
        if st.generation == gen {
            st.clients.remove(&cid);
        }
    }

    fn client_count(&self) -> usize {
        self.state.lock().unwrap().clients.len()
    }
}

fn spawn_fmp4_reader<R: Read + Send + 'static>(mut reader: R, hub: Arc<Fmp4Hub>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buf: Vec<u8> = Vec::with_capacity(131072);
        let mut init_boxes: Vec<u8> = Vec::new();
        let mut pre_moof: Vec<u8> = Vec::new();
        let mut pending_frag: Vec<u8> = Vec::new();
        let mut init_ready = false;
        let mut in_frag = false;
        let mut chunk = [0u8; 65536];

        while !STOP_FLAG.load(Ordering::Relaxed) {
            let n = match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            buf.extend_from_slice(&chunk[..n]);

            while buf.len() >= 8 {
                let mut box_size = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
                let box_type = [buf[4], buf[5], buf[6], buf[7]];
                let mut hdr_len = 8usize;

                if box_size == 1 {
                    if buf.len() < 16 {
                        break;
                    }
                    box_size = u64::from_be_bytes([
                        buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
                    ]) as usize;
                    hdr_len = 16;
                }
                if box_size < hdr_len {
                    return;
                }
                if buf.len() < box_size {
                    break;
                }

                let box_bytes: Vec<u8> = buf.drain(..box_size).collect();
                if !init_ready {
                    init_boxes.extend_from_slice(&box_bytes);
                    if &box_type == b"moov" {
                        hub.set_init(std::mem::take(&mut init_boxes));
                        init_ready = true;
                    }
                } else if &box_type == b"moof" {
                    pending_frag.clear();
                    pending_frag.extend_from_slice(&pre_moof);
                    pre_moof.clear();
                    pending_frag.extend_from_slice(&box_bytes);
                    in_frag = true;
                } else if &box_type == b"mdat" && in_frag {
                    pending_frag.extend_from_slice(&box_bytes);
                    hub.publish_fragment(std::mem::take(&mut pending_frag));
                    in_frag = false;
                } else if in_frag {
                    pending_frag.extend_from_slice(&box_bytes);
                } else if matches!(&box_type, b"prft" | b"sidx" | b"emsg") {
                    pre_moof.extend_from_slice(&box_bytes);
                }
            }
        }
    })
}

fn detect_lan_ip() -> String {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("10.255.255.255:1").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                let ip = addr.ip().to_string();
                if !ip.starts_with("127.") {
                    return ip;
                }
            }
        }
    }
    "127.0.0.1".into()
}

fn format_http_urls(host: &str, port: u16) -> (String, String) {
    let display_host = if matches!(host, "0.0.0.0" | "::" | "") {
        detect_lan_ip()
    } else {
        host.to_string()
    };
    let base = format!("http://{}:{}", display_host, port);
    (format!("{}/", base), format!("{}/stream.mp4", base))
}

fn start_http_server(
    host: &str,
    port: u16,
    hub: Arc<Fmp4Hub>,
    live_settings: Arc<Mutex<StreamSettings>>,
    stats: Arc<Mutex<StreamStats>>,
    config_path: PathBuf,
    fpgstream_bin: PathBuf,
) -> Result<()> {
    let listener = TcpListener::bind((host, port))
        .map_err(|e| StreamError(format!("Cannot bind Local HTTP server on {}:{}: {}", host, port, e)))?;
    listener.set_nonblocking(true)?;

    thread::spawn(move || {
        while !STOP_FLAG.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let h = hub.clone();
                    let s = live_settings.clone();
                    let st = stats.clone();
                    let cp = config_path.clone();
                    let fb = fpgstream_bin.clone();
                    thread::spawn(move || handle_http_client(stream, h, s, st, cp, fb));
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
    });
    Ok(())
}

fn read_full_http_request(stream: &mut TcpStream) -> Option<(String, String, String, HashMap<String, String>, Vec<u8>)> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));

    let mut buf = Vec::with_capacity(8192);
    let mut temp = [0u8; 4096];
    let header_end;

    loop {
        let n = stream.read(&mut temp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&temp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > 65536 {
            return None;
        }
    }

    let hdr_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = hdr_str.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let raw_target = parts.next().unwrap_or("/");
    let (path, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));

    let mut headers = HashMap::new();
    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vt = v.trim().to_string();
            if kl == "content-length" {
                content_len = vt.parse().unwrap_or(0);
            }
            headers.insert(kl, vt);
        }
    }

    if content_len > 262_144 {
        return None;
    }
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut temp).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&temp[..n]);
    }
    let body = buf[header_end..buf.len().min(header_end + content_len)].to_vec();
    Some((method, path.to_string(), query.to_string(), headers, body))
}

fn send_json_response(stream: &mut TcpStream, status: &str, json_body: &str) {
    let hdr = format!(
        "HTTP/1.1 {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
        status,
        json_body.len()
    );
    let _ = stream.write_all(hdr.as_bytes());
    let _ = stream.write_all(json_body.as_bytes());
}

fn list_saved_profiles() -> Vec<String> {
    let perm_dir = get_base_dir().join("config").join("permanent");
    let mut names = Vec::new();
    if let Ok(entries) = fs::read_dir(perm_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    names.push(stem.to_string());
                }
            }
        }
    }
    names.sort();
    names
}

fn handle_http_client(
    mut stream: TcpStream,
    hub: Arc<Fmp4Hub>,
    live_settings: Arc<Mutex<StreamSettings>>,
    stats: Arc<Mutex<StreamStats>>,
    config_path: PathBuf,
    fpgstream_bin: PathBuf,
) {
    let Some((method, path, query, headers, body)) = read_full_http_request(&mut stream) else {
        return;
    };

    let host_hdr = headers.get("host").cloned().unwrap_or_else(|| "localhost".into());
    let accept_html = headers
        .get("accept")
        .map(|v| v.to_ascii_lowercase().contains("text/html"))
        .unwrap_or(false);

    if method == "OPTIONS" {
        let _ = stream.write_all(
            b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nConnection: close\r\n\r\n",
        );
        return;
    }

    // API: Get current active config, discovered devices, and saved profiles
    if method == "GET" && path == "/api/config" {
        let cfg_json = live_settings.lock().unwrap().to_json();
        let devs = discover_camera_devices(&fpgstream_bin);
        let profiles = list_saved_profiles();
        let devs_json: Vec<String> = devs.iter().map(|d| format!("\"{}\"", json_escape(d))).collect();
        let profs_json: Vec<String> = profiles.iter().map(|p| format!("\"{}\"", json_escape(p))).collect();
        let os_label = if cfg!(windows) { "windows" } else if cfg!(target_os = "linux") { "linux" } else { "unix" };
        let payload = format!(
            "{{\"os\":\"{}\",\"config_path\":\"{}\",\"devices\":[{}],\"profiles\":[{}],\"config\":{}}}",
            os_label,
            json_escape(&config_path.display().to_string()),
            devs_json.join(","),
            profs_json.join(","),
            cfg_json
        );
        send_json_response(&mut stream, "200 OK", &payload);
        return;
    }

    // API: Load a permanent profile JSON
    if method == "GET" && path == "/api/profile" {
        let name = query
            .split('&')
            .find_map(|kv| kv.strip_prefix("name="))
            .unwrap_or("")
            .replace("%20", " ");
        let safe: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '.' | '-'))
            .collect::<String>()
            .trim()
            .to_string();
        if safe.is_empty() || safe == "." || safe == ".." {
            send_json_response(&mut stream, "400 Bad Request", "{\"ok\":false,\"error\":\"Invalid profile name\"}");
            return;
        }
        let prof_path = get_base_dir().join("config").join("permanent").join(format!("{}.json", safe));
        match fs::read_to_string(&prof_path).and_then(|txt| {
            parse_settings_from_json_str(&txt, None)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.0))
        }) {
            Ok(parsed) => {
                let payload = format!("{{\"ok\":true,\"config\":{}}}", parsed.to_json());
                send_json_response(&mut stream, "200 OK", &payload);
            }
            Err(e) => {
                let err = format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string()));
                send_json_response(&mut stream, "404 Not Found", &err);
            }
        }
        return;
    }

    // API: Apply config live (updates disk + live stream + restarts fpgstream immediately)
    if method == "POST" && (path == "/api/apply" || path == "/api/save") {
        let body_str = String::from_utf8_lossy(&body);
        let parsed = match parse_settings_from_json_str(&body_str, None) {
            Ok(s) => s,
            Err(e) => {
                let err = format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.0));
                send_json_response(&mut stream, "400 Bad Request", &err);
                return;
            }
        };

        let save_permanent = query.contains("permanent=1");
        let saved_to = if save_permanent {
            let safe: String = parsed
                .name
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '.' | '-'))
                .collect::<String>()
                .trim()
                .to_string();
            if safe.is_empty() || safe == "." || safe == ".." {
                send_json_response(&mut stream, "400 Bad Request", "{\"ok\":false,\"error\":\"Invalid profile name\"}");
                return;
            }
            let perm_path = get_base_dir().join("config").join("permanent").join(format!("{}.json", safe));
            if let Some(parent) = perm_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Err(e) = fs::write(&perm_path, parsed.to_json()) {
                let err = format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(&e.to_string()));
                send_json_response(&mut stream, "500 Internal Server Error", &err);
                return;
            }
            perm_path
        } else {
            PathBuf::from("memory only (not written to disk)")
        };

        // Update live settings and trigger instant fpgstream pipeline reload
        {
            let mut guard = live_settings.lock().unwrap();
            *guard = parsed.clone();
        }
        RELOAD_FLAG.store(true, Ordering::SeqCst);
        terminate_active_child();

        let resp = format!(
            "{{\"ok\":true,\"saved_to\":\"{}\",\"config\":{}}}",
            json_escape(&saved_to.display().to_string()),
            parsed.to_json()
        );
        send_json_response(&mut stream, "200 OK", &resp);
        return;
    }

    if (method == "GET" || method == "HEAD") && (path == "/health" || path == "/status") {
        let cur = live_settings.lock().unwrap().clone();
        let st = stats.lock().unwrap();
        let body = format!(
            "{{\"status\":\"streaming\",\"profile\":\"{}\",\"output\":\"{}x{}@{}\",\"capture_fps\":{},\"exposure\":\"{}\",\"shutter_us\":{},\"bitrate_kbps\":{},\"viewers\":{},\"frame\":\"{}\",\"encoder_fps\":\"{}\"}}",
            json_escape(&cur.name),
            cur.output_width,
            cur.output_height,
            cur.output_fps,
            cur.capture_fps,
            json_escape(&cur.exposure_mode),
            cur.shutter_us,
            cur.bitrate_kbps,
            hub.client_count(),
            json_escape(&st.frame),
            json_escape(&st.fps),
        );
        if method == "HEAD" {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
        } else {
            send_json_response(&mut stream, "200 OK", &body);
        }
        return;
    }

    if (method == "GET" || method == "HEAD") && path == "/" && accept_html && !query.contains("raw=1") {
        let safe_host = html_escape(&host_hdr);
        let html_body = render_configurator_html(&safe_host);
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            html_body.len()
        );
        let _ = stream.write_all(hdr.as_bytes());
        if method == "GET" {
            let _ = stream.write_all(html_body.as_bytes());
        }
        return;
    }

    if (method == "GET" || method == "HEAD") && matches!(path.as_str(), "/stream.mp4" | "/stream" | "/") {
        if method == "HEAD" {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
            );
            return;
        }
        let Some((cid, init_seg, first_frag, cq, gen)) = hub.subscribe(Duration::from_secs(15)) else {
            let _ = stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\nStream initializing");
            return;
        };
        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

        let hdr = b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nCache-Control: no-store, no-cache, must-revalidate, max-age=0\r\nPragma: no-cache\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n";
        if stream.write_all(hdr).is_err() || stream.write_all(&init_seg).is_err() {
            hub.unsubscribe(cid, gen);
            return;
        }
        if let Some(frag) = first_frag {
            if stream.write_all(&frag).is_err() {
                hub.unsubscribe(cid, gen);
                return;
            }
        }
        let _ = stream.flush();

        let (m, cv) = &*cq;
        while !STOP_FLAG.load(Ordering::Relaxed) {
            let next_item = {
                let mut q = m.lock().unwrap();
                while q.items.is_empty() && !STOP_FLAG.load(Ordering::Relaxed) {
                    let (guard, _) = cv.wait_timeout(q, Duration::from_secs(1)).unwrap();
                    q = guard;
                }
                q.items.pop_front()
            };
            match next_item {
                Some(Some(frag)) => {
                    if stream.write_all(&frag).is_err() || stream.flush().is_err() {
                        break;
                    }
                }
                Some(None) => break,
                None => continue,
            }
        }
        hub.unsubscribe(cid, gen);
        return;
    }

    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\nNot Found");
}

fn render_configurator_html(safe_host: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>youstream — Live Configurator &amp; YouTube-Identical Preview</title>
<style>
  :root{{--bg:#0b0f17;--card:#131a26;--border:#243044;--text:#e6edf3;--muted:#8fa3b8;--accent:#2563eb;--accent-hover:#1d4ed8;--ok:#16a34a;--warn:#d97706}}
  *{{box-sizing:border-box}}
  body{{margin:0;background:var(--bg);color:var(--text);font-family:system-ui,-apple-system,sans-serif;line-height:1.4}}
  header{{background:var(--card);border-bottom:1px solid var(--border);padding:12px 20px;display:flex;flex-wrap:wrap;justify-content:space-between;align-items:center;gap:10px}}
  header h1{{font-size:1.05rem;margin:0;display:flex;align-items:center;gap:8px}}
  .badge{{font-size:.72rem;background:#1e293b;color:#93c5fd;padding:3px 8px;border-radius:999px;border:1px solid #334155}}
  .layout{{display:grid;grid-template-columns:1.35fr 1fr;gap:16px;padding:16px;max-width:1540px;margin:0 auto}}
  @media(max-width:1024px){{.layout{{grid-template-columns:1fr}}}}
  .panel{{background:var(--card);border:1px solid var(--border);border-radius:10px;padding:14px}}
  .preview-wrap{{position:sticky;top:16px}}
  video{{width:100%;aspect-ratio:16/9;background:#000;border:1px solid var(--border);border-radius:8px;display:block}}
  .stats-bar{{display:flex;flex-wrap:wrap;gap:12px;margin-top:10px;font-size:.8rem;color:var(--muted);background:#0d131d;padding:8px 12px;border-radius:6px;border:1px solid var(--border)}}
  .stats-bar b{{color:var(--text)}}
  .section-title{{font-size:.82rem;text-transform:uppercase;letter-spacing:.05em;color:#93c5fd;margin:14px 0 8px;padding-bottom:4px;border-bottom:1px solid var(--border)}}
  .section-title:first-child{{margin-top:0}}
  .grid-2{{display:grid;grid-template-columns:1fr 1fr;gap:10px}}
  .grid-3{{display:grid;grid-template-columns:1fr 1fr 1fr;gap:10px}}
  label{{display:block;font-size:.78rem;color:var(--muted);margin-bottom:4px}}
  input,select,textarea{{width:100%;background:#0d131d;color:var(--text);border:1px solid var(--border);border-radius:6px;padding:7px 9px;font-size:.85rem}}
  input:focus,select:focus,textarea:focus{{outline:none;border-color:var(--accent)}}
  .row-check{{display:flex;align-items:center;gap:8px;margin-top:22px;font-size:.85rem;cursor:pointer}}
  .row-check input{{width:auto}}
  .actions{{display:flex;flex-wrap:wrap;gap:8px;margin-top:14px}}
  button{{background:var(--accent);color:#fff;border:0;padding:8px 14px;border-radius:6px;font-size:.84rem;font-weight:600;cursor:pointer}}
  button:hover{{background:var(--accent-hover)}}
  button.sec{{background:#1e293b;border:1px solid var(--border)}}
  button.sec:hover{{background:#283548}}
  button.ok{{background:var(--ok)}}
  .toast{{margin-top:10px;font-size:.82rem;padding:8px 10px;border-radius:6px;display:none}}
  .toast.show{{display:block;background:#0f291e;border:1px solid #166534;color:#86efac}}
  .toast.err{{display:block;background:#2c1215;border:1px solid #991b1b;color:#fca5a5}}
  code{{background:#0d131d;padding:2px 6px;border-radius:4px;font-size:.8rem;color:#cbd5e1}}
</style>
</head>
<body>
<header>
  <h1>youstream Studio <span class="badge" id="osBadge">Loading...</span></h1>
  <div style="font-size:.8rem;color:var(--muted)">100% Identical Pipeline to YouTube Live (<code>libx264</code> + <code>aac</code> + <code>drawtext</code>)</div>
</header>

<div class="layout">
  <div class="preview-wrap">
    <div class="panel">
      <video id="v" src="/stream.mp4" controls autoplay muted playsinline></video>
      <div class="stats-bar">
        <span>Status: <b id="stStatus">Connecting...</b></span>
        <span>Frame: <b id="stFrame">0</b></span>
        <span>Encoder FPS: <b id="stFps">0</b></span>
        <span>Output: <b id="stOut">-</b></span>
        <span>Viewers: <b id="stViewers">1</b></span>
      </div>
      <div class="actions">
        <button class="sec" onclick="reloadStream()">Reload Video</button>
        <button class="sec" onclick="copyJson()">Copy JSON Config</button>
      </div>
      <div style="margin-top:10px;font-size:.78rem;color:var(--muted)">
        Direct fMP4 Stream URL (VLC / mpv / OBS): <code>http://{safe_host}/stream.mp4</code>
      </div>
      <div id="toast" class="toast"></div>
    </div>

    <div class="panel" style="margin-top:14px">
      <div class="section-title">Live JSON Schema Preview</div>
      <textarea id="jsonBox" rows="12" readonly style="font-family:monospace;font-size:.76rem"></textarea>
    </div>
  </div>

  <div class="panel">
    <div class="section-title">Profile Management</div>
    <div class="grid-2">
      <div>
        <label>Profile Name</label>
        <input id="fName" placeholder="NightSky">
      </div>
      <div>
        <label>Load Saved Permanent Profile</label>
        <div style="display:flex;gap:6px">
          <select id="fSavedProfiles"><option value="">-- Select --</option></select>
          <button class="sec" type="button" onclick="loadSelectedProfile()">Load</button>
        </div>
      </div>
    </div>

    <div class="section-title">Camera &amp; Capture</div>
    <div class="grid-2">
      <div>
        <label>Camera Device (Linux /dev/video* or Windows DirectShow)</label>
        <input id="fDevice" list="devList" placeholder="/dev/video0 or video=Integrated Camera">
        <datalist id="devList"></datalist>
      </div>
      <div>
        <label>Pixel Format</label>
        <select id="fFormat">
          <option value="MJPEG">MJPEG</option>
          <option value="YUYV">YUYV</option>
        </select>
      </div>
    </div>
    <div class="grid-3" style="margin-top:8px">
      <div><label>Capture Width</label><input id="fCapW" type="number" min="160" max="7680" step="2"></div>
      <div><label>Capture Height</label><input id="fCapH" type="number" min="120" max="4320" step="2"></div>
      <div><label>Capture FPS</label><input id="fCapFps" type="number" min="1" max="60"></div>
    </div>

    <div class="section-title">Exposure, Gain &amp; White Balance (Linux V4L2)</div>
    <div class="grid-2">
      <div>
        <label>Exposure Mode</label>
        <select id="fExpMode">
          <option value="auto">auto</option>
          <option value="manual">manual</option>
        </select>
      </div>
      <div>
        <label>Shutter Speed (microseconds, e.g. 20000 = 1/50s, 500000 = 1/2s)</label>
        <input id="fShutter" type="number" min="10" max="500000">
      </div>
    </div>
    <div class="grid-3" style="margin-top:8px">
      <div>
        <label>Gain Mode</label>
        <select id="fGainMode">
          <option value="auto">auto</option>
          <option value="manual">manual</option>
          <option value="maximum">maximum</option>
        </select>
      </div>
      <div><label>Gain Value (optional)</label><input id="fGainVal" type="number" placeholder="null"></div>
      <div>
        <label>White Balance</label>
        <select id="fWbMode">
          <option value="auto">auto</option>
          <option value="manual">manual</option>
        </select>
      </div>
    </div>
    <div class="grid-3" style="margin-top:8px">
      <div><label>WB Temp (K, optional)</label><input id="fWbTemp" type="number" placeholder="null"></div>
      <div><label>Brightness (optional)</label><input id="fImgBright" type="number" placeholder="null"></div>
      <div><label>Contrast (optional)</label><input id="fImgContrast" type="number" placeholder="null"></div>
    </div>

    <div class="section-title">YouTube &amp; Stream Output Encoding</div>
    <div class="grid-3">
      <div>
        <label>Output Resolution</label>
        <select id="fOutRes">
          <option value="1920x1080">1920x1080 (1080p)</option>
          <option value="1280x720">1280x720 (720p)</option>
          <option value="854x480">854x480 (480p)</option>
          <option value="640x360">640x360 (360p)</option>
        </select>
      </div>
      <div><label>Output FPS</label><input id="fOutFps" type="number" min="1" max="60"></div>
      <div><label>Video Bitrate (kbps)</label><input id="fBitrate" type="number" min="250" max="50000"></div>
    </div>

    <div class="section-title">Per-Frame Watermark &amp; Timestamp Overlay</div>
    <div class="grid-2">
      <div><label>Watermark Text (leave empty to disable)</label><input id="fWatermark" placeholder="Probolinggo Observatory"></div>
      <div>
        <label>Watermark Position</label>
        <select id="fWmPos">
          <option value="bottom-left">bottom-left</option>
          <option value="bottom-right">bottom-right</option>
          <option value="top-left">top-left</option>
          <option value="top-right">top-right</option>
        </select>
      </div>
    </div>
    <div class="grid-3" style="margin-top:8px">
      <div>
        <label class="row-check"><input id="fTsEnabled" type="checkbox"> Enable Live Timestamp</label>
      </div>
      <div>
        <label>Timestamp Position</label>
        <select id="fTsPos">
          <option value="top-left">top-left</option>
          <option value="top-right">top-right</option>
          <option value="bottom-left">bottom-left</option>
          <option value="bottom-right">bottom-right</option>
        </select>
      </div>
      <div><label>Font Size (px)</label><input id="fFontSize" type="number" min="8" max="144" value="22"></div>
    </div>
    <div class="grid-2" style="margin-top:8px">
      <div><label>Timestamp Format (strftime)</label><input id="fTsFmt" value="%Y-%m-%d %H:%M:%S"></div>
      <div><label>Custom Font File (.ttf/.otf, optional)</label><input id="fFontFile" placeholder="Auto-detected system font"></div>
    </div>

    <div class="actions">
      <button type="button" onclick="applyConfig(false)">Apply &amp; Update Live Preview (Temporary)</button>
      <button type="button" class="ok" onclick="applyConfig(true)">Save Permanent Profile &amp; Apply</button>
    </div>
  </div>
</div>

<script>
const v = document.getElementById('v');
function reloadStream() {{
  v.src = '/stream.mp4?t=' + Date.now();
  v.play().catch(()=>{{}});
}}
v.addEventListener('error', () => setTimeout(reloadStream, 2000));
v.addEventListener('ended', () => setTimeout(reloadStream, 1200));

function showToast(msg, isErr=false) {{
  const t = document.getElementById('toast');
  t.textContent = msg;
  t.className = isErr ? 'toast err' : 'toast show';
  setTimeout(() => {{ t.className = 'toast'; }}, 5000);
}}

function optInt(id) {{
  const val = document.getElementById(id).value.trim();
  return val === '' ? null : parseInt(val, 10);
}}

function buildPayload() {{
  const wm = document.getElementById('fWatermark').value.trim();
  const ff = document.getElementById('fFontFile').value.trim();
  return {{
    name: document.getElementById('fName').value.trim() || 'Unnamed',
    camera: {{
      device: document.getElementById('fDevice').value.trim(),
      format: document.getElementById('fFormat').value,
      width: parseInt(document.getElementById('fCapW').value, 10) || 1280,
      height: parseInt(document.getElementById('fCapH').value, 10) || 720,
      fps: parseInt(document.getElementById('fCapFps').value, 10) || 30
    }},
    exposure: {{
      mode: document.getElementById('fExpMode').value,
      shutter_us: parseInt(document.getElementById('fShutter').value, 10) || 20000
    }},
    gain: {{
      mode: document.getElementById('fGainMode').value,
      value: optInt('fGainVal')
    }},
    white_balance: {{
      mode: document.getElementById('fWbMode').value,
      temperature: optInt('fWbTemp')
    }},
    image: {{
      brightness: optInt('fImgBright'),
      contrast: optInt('fImgContrast'),
      saturation: null,
      sharpness: null,
      gamma: null
    }},
    streaming: {{
      resolution: document.getElementById('fOutRes').value,
      fps: parseInt(document.getElementById('fOutFps').value, 10) || 30,
      bitrate_kbps: parseInt(document.getElementById('fBitrate').value, 10) || 4000
    }},
    overlay: {{
      watermark: wm === '' ? null : wm,
      watermark_pos: document.getElementById('fWmPos').value,
      timestamp: document.getElementById('fTsEnabled').checked,
      timestamp_pos: document.getElementById('fTsPos').value,
      timestamp_format: document.getElementById('fTsFmt').value || '%Y-%m-%d %H:%M:%S',
      font_file: ff === '' ? null : ff,
      font_size: parseInt(document.getElementById('fFontSize').value, 10) || 22
    }}
  }};
}}

function populateForm(cfg) {{
  document.getElementById('fName').value = cfg.name || 'Unnamed';
  document.getElementById('fDevice').value = cfg.camera?.device || '';
  document.getElementById('fFormat').value = cfg.camera?.format || 'MJPEG';
  document.getElementById('fCapW').value = cfg.camera?.width || 1280;
  document.getElementById('fCapH').value = cfg.camera?.height || 720;
  document.getElementById('fCapFps').value = cfg.camera?.fps || 30;
  document.getElementById('fExpMode').value = cfg.exposure?.mode || 'auto';
  document.getElementById('fShutter').value = cfg.exposure?.shutter_us || 20000;
  document.getElementById('fGainMode').value = cfg.gain?.mode || 'auto';
  document.getElementById('fGainVal').value = cfg.gain?.value ?? '';
  document.getElementById('fWbMode').value = cfg.white_balance?.mode || 'auto';
  document.getElementById('fWbTemp').value = cfg.white_balance?.temperature ?? '';
  document.getElementById('fImgBright').value = cfg.image?.brightness ?? '';
  document.getElementById('fImgContrast').value = cfg.image?.contrast ?? '';
  const res = cfg.streaming?.resolution || '1280x720';
  const resSel = document.getElementById('fOutRes');
  if (![...resSel.options].some(o => o.value === res)) {{
    const opt = document.createElement('option');
    opt.value = res; opt.textContent = res;
    resSel.appendChild(opt);
  }}
  resSel.value = res;
  document.getElementById('fOutFps').value = cfg.streaming?.fps || 30;
  document.getElementById('fBitrate').value = cfg.streaming?.bitrate_kbps || 4000;
  document.getElementById('fWatermark').value = cfg.overlay?.watermark || '';
  document.getElementById('fWmPos').value = cfg.overlay?.watermark_pos || 'bottom-left';
  document.getElementById('fTsEnabled').checked = !!cfg.overlay?.timestamp;
  document.getElementById('fTsPos').value = cfg.overlay?.timestamp_pos || 'top-left';
  document.getElementById('fTsFmt').value = cfg.overlay?.timestamp_format || '%Y-%m-%d %H:%M:%S';
  document.getElementById('fFontFile').value = cfg.overlay?.font_file || '';
  document.getElementById('fFontSize').value = cfg.overlay?.font_size || 22;
  document.getElementById('jsonBox').value = JSON.stringify(cfg, null, 2);
}}

document.querySelectorAll('input,select').forEach(el => {{
  el.addEventListener('input', () => {{
    document.getElementById('jsonBox').value = JSON.stringify(buildPayload(), null, 2);
  }});
}});

async function init() {{
  try {{
    const res = await fetch('/api/config');
    const data = await res.json();
    document.getElementById('osBadge').textContent = 'OS: ' + data.os.toUpperCase();
    const dl = document.getElementById('devList');
    dl.innerHTML = '';
    (data.devices || []).forEach(d => {{
      const opt = document.createElement('option');
      opt.value = d;
      dl.appendChild(opt);
    }});
    const ps = document.getElementById('fSavedProfiles');
    ps.innerHTML = '<option value="">-- Select Saved Profile --</option>';
    (data.profiles || []).forEach(p => {{
      const opt = document.createElement('option');
      opt.value = p; opt.textContent = p;
      ps.appendChild(opt);
    }});
    populateForm(data.config);
  }} catch (e) {{
    showToast('Failed to load config: ' + e, true);
  }}
}}

async function loadSelectedProfile() {{
  const name = document.getElementById('fSavedProfiles').value;
  if (!name) return;
  const res = await fetch('/api/profile?name=' + encodeURIComponent(name));
  const data = await res.json();
  if (data.ok) {{
    populateForm(data.config);
    showToast('Loaded profile "' + name + '". Click Apply to preview live.');
  }} else {{
    showToast(data.error || 'Failed to load profile', true);
  }}
}}

async function applyConfig(permanent) {{
  const payload = buildPayload();
  const url = permanent ? '/api/save?permanent=1' : '/api/apply';
  try {{
    const res = await fetch(url, {{
      method: 'POST',
      headers: {{'Content-Type': 'application/json'}},
      body: JSON.stringify(payload)
    }});
    const data = await res.json();
    if (!data.ok) {{
      showToast('Error: ' + (data.error || 'Invalid configuration'), true);
      return;
    }}
    populateForm(data.config);
    showToast((permanent ? 'Saved permanent profile & reloaded stream: ' : 'Applied & reloaded stream: ') + data.saved_to);
    if (permanent) init();
    setTimeout(reloadStream, 900);
  }} catch (e) {{
    showToast('Request failed: ' + e, true);
  }}
}}

function copyJson() {{
  const box = document.getElementById('jsonBox');
  box.select();
  navigator.clipboard?.writeText(box.value);
  showToast('JSON configuration copied to clipboard.');
}}

setInterval(async () => {{
  try {{
    const r = await fetch('/status');
    const s = await r.json();
    document.getElementById('stStatus').textContent = s.status;
    document.getElementById('stFrame').textContent = s.frame;
    document.getElementById('stFps').textContent = s.encoder_fps;
    document.getElementById('stOut').textContent = s.output;
    document.getElementById('stViewers').textContent = s.viewers;
  }} catch (_) {{}}
}}, 2000);

init();
</script>
</body>
</html>"#
    )
}

// ---------------------------------------------------------------------------
// Single-Instance Control Socket (Unix Abstract Socket / Windows Localhost TCP)
// ---------------------------------------------------------------------------
enum ControlListener {
    #[cfg(unix)]
    Unix(c_int),
    #[cfg(windows)]
    Tcp(TcpListener),
}

enum ControlConn {
    #[cfg(unix)]
    Unix(File),
    #[cfg(windows)]
    Tcp(TcpStream),
}

impl Read for ControlConn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            ControlConn::Unix(f) => f.read(buf),
            #[cfg(windows)]
            ControlConn::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for ControlConn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            ControlConn::Unix(f) => f.write(buf),
            #[cfg(windows)]
            ControlConn::Tcp(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            ControlConn::Unix(f) => f.flush(),
            #[cfg(windows)]
            ControlConn::Tcp(s) => s.flush(),
        }
    }
}

impl ControlListener {
    fn accept(&self) -> io::Result<ControlConn> {
        match self {
            #[cfg(unix)]
            ControlListener::Unix(fd) => {
                let cfd = unsafe { accept(*fd, std::ptr::null_mut(), std::ptr::null_mut()) };
                if cfd < 0 {
                    return Err(io::Error::last_os_error());
                }
                let f = unsafe { File::from_raw_fd(cfd) };
                Ok(ControlConn::Unix(f))
            }
            #[cfg(windows)]
            ControlListener::Tcp(l) => {
                let (s, _) = l.accept()?;
                s.set_nonblocking(false)?;
                s.set_read_timeout(Some(Duration::from_secs(2)))?;
                Ok(ControlConn::Tcp(s))
            }
        }
    }
}

#[cfg(unix)]
impl Drop for ControlListener {
    fn drop(&mut self) {
        let ControlListener::Unix(fd) = self;
        unsafe {
            close(*fd);
        }
    }
}

#[cfg(unix)]
fn make_abstract_sockaddr() -> (sockaddr_un, u32) {
    let mut addr = sockaddr_un {
        sun_family: AF_UNIX as u16,
        sun_path: [0; 108],
    };
    for (i, &b) in CONTROL_SOCKET_NAME.iter().enumerate() {
        addr.sun_path[i] = b as c_char;
    }
    let addrlen = (std::mem::size_of::<u16>() + CONTROL_SOCKET_NAME.len()) as u32;
    (addr, addrlen)
}

fn bind_control_listener() -> Result<ControlListener> {
    #[cfg(unix)]
    unsafe {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0);
        if fd < 0 {
            return Err(StreamError("Cannot create Unix control socket".into()));
        }
        let (addr, addrlen) = make_abstract_sockaddr();
        if bind(fd, &addr as *const sockaddr_un, addrlen) < 0 {
            close(fd);
            return Err(StreamError(
                "Another youstream instance is already running. Stop it first with: youstream --stop".into(),
            ));
        }
        if listen(fd, 8) < 0 {
            close(fd);
            return Err(StreamError("Cannot listen on Unix control socket".into()));
        }
        let flags = fcntl(fd, F_GETFL, 0);
        fcntl(fd, F_SETFL, flags | O_NONBLOCK);
        Ok(ControlListener::Unix(fd))
    }

    #[cfg(windows)]
    {
        let listener = TcpListener::bind(WINDOWS_CONTROL_ADDR).map_err(|_| {
            StreamError(
                "Another youstream instance is already running. Stop it first with: youstream.exe --stop".into(),
            )
        })?;
        listener.set_nonblocking(true)?;
        Ok(ControlListener::Tcp(listener))
    }
}

fn send_control_cmd(cmd: &str) -> Option<String> {
    #[cfg(unix)]
    unsafe {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0);
        if fd < 0 {
            return None;
        }
        let (addr, addrlen) = make_abstract_sockaddr();
        if connect(fd, &addr as *const sockaddr_un, addrlen) < 0 {
            close(fd);
            return None;
        }
        let mut file = File::from_raw_fd(fd);
        let _ = file.write_all(cmd.as_bytes());
        let mut resp = String::new();
        let _ = file.read_to_string(&mut resp);
        Some(resp)
    }

    #[cfg(windows)]
    {
        let mut stream = TcpStream::connect(WINDOWS_CONTROL_ADDR).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.write_all(cmd.as_bytes());
        let mut resp = String::new();
        let _ = stream.read_to_string(&mut resp);
        Some(resp)
    }
}

fn handle_status() -> i32 {
    let Some(raw) = send_control_cmd("STATUS\n") else {
        log_msg("Status: stopped (no active youstream instance).");
        return 1;
    };
    let Ok(val) = JsonParser::new(raw.trim()).parse() else {
        log_msg("Status: running.");
        return 0;
    };
    let Some(obj) = val.as_obj() else {
        log_msg("Status: running.");
        return 0;
    };

    let get_s = |k: &str| obj.get(k).and_then(|v| v.as_str()).unwrap_or("?");
    let get_i = |k: &str| obj.get(k).and_then(|v| v.as_i64()).unwrap_or(0);

    let uptime = get_i("uptime_sec");
    let (hrs, rem) = (uptime / 3600, uptime % 3600);
    let (mins, secs) = (rem / 60, rem % 60);

    log_msg(&format!(
        "Status: running ({}) | PID: {} | Uptime: {:02}:{:02}:{:02}",
        get_s("mode"),
        get_i("pid"),
        hrs,
        mins,
        secs
    ));
    log_msg(&format!("Target: {} | Profile: {}", get_s("target"), get_s("profile")));
    let http_url = get_s("http_url");
    if !http_url.is_empty() && http_url != "?" {
        log_msg(&format!(
            "Local HTTP browser: {} | Raw: {} | Viewers: {}",
            http_url,
            get_s("http_stream_url"),
            get_i("viewers")
        ));
    }
    log_msg(&format!(
        "Capture: {} FPS -> Output: {} FPS | Exposure: {} ({} us)",
        get_i("capture_fps"),
        get_i("output_fps"),
        get_s("exposure_mode"),
        get_i("shutter_us")
    ));
    log_msg(&format!(
        "Metrics: frame={}, fps={}, bitrate={}, speed={}",
        get_s("frame"),
        get_s("encoder_fps"),
        get_s("bitrate"),
        get_s("speed")
    ));
    0
}

fn handle_stop() -> i32 {
    let Some(raw) = send_control_cmd("STOP\n") else {
        log_msg("No active youstream stream is currently running.");
        return 0;
    };
    let pid = JsonParser::new(raw.trim())
        .parse()
        .ok()
        .and_then(|v| v.as_obj().and_then(|o| o.get("pid")).and_then(|p| p.as_i64()));

    log_msg(&format!("Stopping active youstream instance (PID {:?})...", pid));
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        if send_control_cmd("STATUS\n").is_none() {
            log_msg("youstream stopped cleanly. Camera released.");
            return 0;
        }
        thread::sleep(Duration::from_millis(200));
    }

    #[cfg(unix)]
    if let Some(p) = pid {
        unsafe {
            kill(p as c_int, SIGTERM);
        }
        thread::sleep(Duration::from_millis(1200));
    }

    if send_control_cmd("STATUS\n").is_none() {
        log_msg("youstream stopped. Camera released.");
        return 0;
    }

    log_msg("WARNING: youstream process did not exit within timeout.");
    2
}

// ---------------------------------------------------------------------------
// fpgstream Process Management & Streaming Session
// ---------------------------------------------------------------------------
fn stop_fpgstream_child(child: &mut Option<Child>) {
    ACTIVE_CHILD_PID.store(0, Ordering::SeqCst);
    if let Some(ref mut proc) = child {
        if proc.try_wait().ok().flatten().is_none() {
            log_msg("Stopping fpgstream...");
            #[cfg(unix)]
            {
                let pid = proc.id() as c_int;
                unsafe {
                    kill(pid, SIGTERM);
                }
                let deadline = Instant::now() + Duration::from_secs(8);
                while Instant::now() < deadline {
                    if proc.try_wait().ok().flatten().is_some() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                unsafe {
                    kill(pid, SIGKILL);
                }
                let _ = proc.wait();
            }
            #[cfg(windows)]
            {
                let _ = proc.kill();
                let _ = proc.wait();
            }
        }
    }
}

fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for s in secrets {
        if !s.is_empty() {
            out = out.replace(s, "[REDACTED]");
        }
    }
    out
}

fn run_streaming_session(
    initial_settings: StreamSettings,
    config_path: &Path,
    args: &CliArgs,
    stream_url: Option<String>,
    stream_key: Option<String>,
    runtime: &FpgstreamRuntime,
    caps: &FpgstreamCaps,
    mode_label: &str,
    mut on_startup_ready: Option<Box<dyn FnMut()>>,
) -> Result<()> {
    let start_time = Instant::now();
    let live_settings = Arc::new(Mutex::new(initial_settings));
    let stats = Arc::new(Mutex::new(StreamStats::new()));
    let hub = if args.target == TargetMode::LocalHttp {
        Some(Arc::new(Fmp4Hub::new()))
    } else {
        None
    };

    let (http_player_url, http_raw_url) = if hub.is_some() {
        format_http_urls(&args.http_host, args.http_port)
    } else {
        (String::new(), String::new())
    };

    let ctrl_listener = bind_control_listener()?;
    let ctrl_settings = live_settings.clone();
    let ctrl_stats = stats.clone();
    let ctrl_hub = hub.clone();
    let ctrl_target = args.target.as_str().to_string();
    let ctrl_mode = mode_label.to_string();
    let ctrl_p_url = http_player_url.clone();
    let ctrl_r_url = http_raw_url.clone();

    thread::spawn(move || {
        while !STOP_FLAG.load(Ordering::Relaxed) {
            match ctrl_listener.accept() {
                Ok(mut stream) => {
                    let mut buf = [0u8; 256];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let cmd = String::from_utf8_lossy(&buf[..n]).trim().to_ascii_uppercase();
                    if cmd == "STOP" {
                        let resp = format!("{{\"stopping\":true,\"pid\":{}}}\n", std::process::id());
                        let _ = stream.write_all(resp.as_bytes());
                        STOP_FLAG.store(true, Ordering::SeqCst);
                        terminate_active_child();
                    } else {
                        let cur = ctrl_settings.lock().unwrap().clone();
                        let st = ctrl_stats.lock().unwrap();
                        let viewers = ctrl_hub.as_ref().map(|h| h.client_count()).unwrap_or(0);
                        let resp = format!(
                            "{{\"pid\":{},\"mode\":\"{}\",\"target\":\"{}\",\"profile\":\"{}\",\"capture_fps\":{},\"output_fps\":{},\"exposure_mode\":\"{}\",\"shutter_us\":{},\"uptime_sec\":{},\"http_url\":\"{}\",\"http_stream_url\":\"{}\",\"viewers\":{},\"frame\":\"{}\",\"encoder_fps\":\"{}\",\"bitrate\":\"{}\",\"speed\":\"{}\"}}\n",
                            std::process::id(),
                            ctrl_mode,
                            ctrl_target,
                            json_escape(&cur.name),
                            cur.capture_fps,
                            cur.output_fps,
                            json_escape(&cur.exposure_mode),
                            cur.shutter_us,
                            start_time.elapsed().as_secs(),
                            json_escape(&ctrl_p_url),
                            json_escape(&ctrl_r_url),
                            viewers,
                            json_escape(&st.frame),
                            json_escape(&st.fps),
                            json_escape(&st.bitrate),
                            json_escape(&st.speed),
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(100));
                }
                Err(_) => break,
            }
        }
    });

    if let Some(ref h) = hub {
        start_http_server(
            &args.http_host,
            args.http_port,
            h.clone(),
            live_settings.clone(),
            stats.clone(),
            config_path.to_path_buf(),
            runtime.bin_path.clone(),
        )?;
        log_msg(&format!("Web Configurator & Live Preview: {}", http_player_url));
        log_msg(&format!("Direct fMP4 Stream (VLC/ffplay):   {}", http_raw_url));
    }

    let mut secrets = Vec::new();
    if let Some(ref u) = stream_url {
        secrets.push(u.clone());
    }
    if let Some(ref k) = stream_key {
        secrets.push(k.clone());
    }

    let mut restart_count = 0usize;
    let mut startup_notified = false;

    while !STOP_FLAG.load(Ordering::Relaxed) {
        let was_reload = RELOAD_FLAG.swap(false, Ordering::SeqCst);
        let mut settings = live_settings.lock().unwrap().clone();
        if cfg!(windows) && settings.device == "auto" {
            // If none is found, "auto" fails in fpgstream and the retry loop looks again.
            if let Some(found) = discover_camera_devices(&runtime.bin_path).into_iter().next() {
                log_msg(&format!("Using camera: {}", found));
                settings.device = found;
            }
        }

        if let Err(e) = apply_camera_profile(&settings) {
            log_msg(&format!("Warning applying camera controls: {}", e));
        }

        {
            let mut st = stats.lock().unwrap();
            *st = StreamStats::new();
        }
        if let Some(ref h) = hub {
            h.reset();
        }

        let prog_listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| StreamError(format!("Failed to bind internal progress socket: {}", e)))?;
        let prog_port = prog_listener.local_addr()?.port();
        let prog_target = format!("tcp://127.0.0.1:{}", prog_port);

        let camera_mode = pick_dshow_mode(&runtime.bin_path, &settings);
        if let Some(mode) = &camera_mode {
            log_msg(&format!("Camera mode: {}", mode.join(" ")));
        }

        let ff_args = build_fpgstream_args(
            &settings,
            args.target,
            stream_url.as_deref(),
            &args.preset,
            args.threads,
            caps,
            &prog_target,
            camera_mode.as_deref(),
        )?;

        log_msg(&format!(
            "{} stream ({}) via fpgstream [{}]: {} | {}x{} @ {} FPS -> {}x{} @ {} FPS",
            if was_reload { "Reloading" } else { "Starting" },
            args.target.as_str(),
            runtime.source_label,
            settings.name,
            settings.width,
            settings.height,
            settings.capture_fps,
            settings.output_width,
            settings.output_height,
            settings.output_fps
        ));

        let mut cmd = Command::new(&runtime.bin_path);
        cmd.args(&ff_args)
            .stdin(Stdio::null())
            .stdout(if args.target == TargetMode::LocalHttp {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::piped());

        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = Some(
            cmd.spawn()
                .map_err(|e| StreamError(format!("Failed to spawn fpgstream: {}", e)))?,
        );
        let child_pid = child.as_ref().unwrap().id() as usize;
        ACTIVE_CHILD_PID.store(child_pid, Ordering::SeqCst);

        let mut workers = Vec::new();

        // Progress reader thread
        let st_prog = stats.clone();
        workers.push(thread::spawn(move || {
            let _ = prog_listener.set_nonblocking(true);
            let deadline = Instant::now() + Duration::from_secs(10);
            let accepted = loop {
                match prog_listener.accept() {
                    Ok((s, _)) => break Some(s),
                    Err(_) if Instant::now() < deadline && !STOP_FLAG.load(Ordering::Relaxed) => {
                        thread::sleep(Duration::from_millis(50))
                    }
                    Err(_) => break None,
                }
            };
            if let Some(stream) = accepted {
                let _ = stream.set_nonblocking(false);
                let reader = BufReader::new(stream);
                let mut kv: HashMap<String, String> = HashMap::new();
                for line in reader.lines().map_while(std::result::Result::ok) {
                    if let Some((k, v)) = line.split_once('=') {
                        kv.insert(k.trim().to_string(), v.trim().to_string());
                        if k.trim() == "progress" {
                            let frame_s = kv.get("frame").cloned().unwrap_or_else(|| "?".into());
                            let fps_s = kv.get("fps").cloned().unwrap_or_else(|| "?".into());
                            let br_s = kv.get("bitrate").cloned().unwrap_or_else(|| "?".into());
                            let time_s = kv.get("out_time").cloned().unwrap_or_else(|| "?".into());
                            let spd_s = kv.get("speed").cloned().unwrap_or_else(|| "?".into());
                            {
                                let mut st = st_prog.lock().unwrap();
                                st.frame = frame_s.clone();
                                st.fps = fps_s.clone();
                                st.bitrate = br_s.clone();
                                st.out_time = time_s.clone();
                                st.speed = spd_s.clone();
                                if let Ok(fnum) = frame_s.parse::<u64>() {
                                    if st.last_frame != Some(fnum) {
                                        st.last_frame = Some(fnum);
                                        st.last_frame_change = Instant::now();
                                    }
                                }
                            }
                            log_msg(&format!(
                                "Encoding: frame={}, fps={}, bitrate={}, time={}, speed={}",
                                frame_s, fps_s, br_s, time_s, spd_s
                            ));
                        }
                    }
                }
            }
        }));

        // Stderr reader thread (with secret redaction)
        if let Some(stderr) = child.as_mut().unwrap().stderr.take() {
            let st_err = stats.clone();
            let sec_clone = secrets.clone();
            workers.push(thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(std::result::Result::ok) {
                    let clean = redact_secrets(line.trim(), &sec_clone);
                    if !clean.is_empty() {
                        {
                            let mut st = st_err.lock().unwrap();
                            st.last_error = clean.chars().take(600).collect();
                        }
                        log_msg(&format!("fpgstream: {}", clean.chars().take(500).collect::<String>()));
                    }
                }
            }));
        }

        // fMP4 stdout reader thread for Local HTTP
        if args.target == TargetMode::LocalHttp {
            if let (Some(stdout), Some(ref h)) = (child.as_mut().unwrap().stdout.take(), &hub) {
                workers.push(spawn_fmp4_reader(stdout, h.clone()));
            }
        }

        // Startup probe (2.0s) so immediate device/network errors fail fast before daemonizing
        if !startup_notified {
            if let Some(ref mut cb) = on_startup_ready {
                let probe_end = Instant::now() + Duration::from_secs(2);
                while !STOP_FLAG.load(Ordering::Relaxed) && Instant::now() < probe_end {
                    if let Some(status) = child.as_mut().unwrap().try_wait()? {
                        for w in workers {
                            let _ = w.join();
                        }
                        let err_msg = stats.lock().unwrap().last_error.clone();
                        return Err(StreamError(format!(
                            "fpgstream failed during startup (exit {:?}): {}",
                            status.code(),
                            if err_msg.is_empty() { "check camera/stream settings" } else { &err_msg }
                        )));
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                startup_notified = true;
                cb();
            }
        }

        // Monitor loop & stall watchdog
        let mut stalled = false;
        let mut exit_code = None;
        while !STOP_FLAG.load(Ordering::Relaxed) {
            if let Some(status) = child.as_mut().unwrap().try_wait()? {
                exit_code = status.code();
                break;
            }
            let idle = stats.lock().unwrap().last_frame_change.elapsed();
            if idle > Duration::from_secs(60) {
                log_msg(&format!(
                    "fpgstream stalled (no frame progress for {}s); restarting stream.",
                    idle.as_secs()
                ));
                stalled = true;
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }

        if STOP_FLAG.load(Ordering::Relaxed) {
            stop_fpgstream_child(&mut child);
            for w in workers {
                let _ = w.join();
            }
            break;
        }

        if stalled {
            stop_fpgstream_child(&mut child);
        }
        ACTIVE_CHILD_PID.store(0, Ordering::SeqCst);
        for w in workers {
            let _ = w.join();
        }

        restart_count += 1;
        log_msg(&format!("fpgstream exited (code {:?}).", exit_code));

        if RELOAD_FLAG.load(Ordering::SeqCst) {
            log_msg("Applying updated Web Configurator settings immediately...");
            restart_count = 0;
            continue;
        }

        if args.max_restarts > 0 && restart_count > args.max_restarts {
            let last_err = stats.lock().unwrap().last_error.clone();
            return Err(StreamError(format!(
                "Maximum restarts ({}) reached. Last error: {}",
                args.max_restarts,
                if last_err.is_empty() { "none" } else { &last_err }
            )));
        }

        if !STOP_FLAG.load(Ordering::Relaxed) {
            log_msg(&format!("Automatic recovery: retrying in {}s...", args.reconnect_delay));
            let wait_end = Instant::now() + Duration::from_secs(args.reconnect_delay);
            while !STOP_FLAG.load(Ordering::Relaxed) && !RELOAD_FLAG.load(Ordering::SeqCst) && Instant::now() < wait_end {
                thread::sleep(Duration::from_millis(200));
            }
        }
    }

    if let Some(ref h) = hub {
        h.close();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Background Daemon Launcher (Unix Double-Fork / Windows Detached Process)
// ---------------------------------------------------------------------------
#[cfg(unix)]
fn start_background_daemon(
    settings: StreamSettings,
    config_path: &Path,
    args: &CliArgs,
    stream_url: Option<String>,
    stream_key: Option<String>,
    runtime: &FpgstreamRuntime,
    caps: &FpgstreamCaps,
) -> Result<i32> {
    let mut fds = [0 as c_int; 2];
    if unsafe { pipe(fds.as_mut_ptr()) } < 0 {
        return Err(StreamError("Failed to create daemon status pipe".into()));
    }
    let (r_fd, w_fd) = (fds[0], fds[1]);

    let pid1 = unsafe { fork() };
    if pid1 < 0 {
        unsafe {
            close(r_fd);
            close(w_fd);
        }
        return Err(StreamError("First fork() failed".into()));
    }

    if pid1 > 0 {
        unsafe {
            close(w_fd);
            let mut status: c_int = 0;
            waitpid(pid1, &mut status, 0);
        }
        let mut reader = unsafe { File::from_raw_fd(r_fd) };
        let mut msg = String::new();
        let _ = reader.read_to_string(&mut msg);
        let msg = msg.trim();

        if let Some(daemon_pid) = msg.strip_prefix("OK:") {
            log_msg(&format!("youstream started in background (PID {}).", daemon_pid));
            if args.target == TargetMode::LocalHttp {
                let (p_url, r_url) = format_http_urls(&args.http_host, args.http_port);
                log_msg(&format!("Local HTTP browser: {} | Raw stream: {}", p_url, r_url));
            }
            log_msg("Check status: youstream --status | Stop: youstream --stop");
            return Ok(0);
        }
        let err_detail = msg
            .strip_prefix("ERR:")
            .unwrap_or("Background daemon exited unexpectedly during startup.");
        return Err(StreamError(err_detail.to_string()));
    }

    // First child: create new session and double-fork
    unsafe {
        close(r_fd);
        setsid();
        signal(SIGHUP, SIG_IGN);
    }

    let pid2 = unsafe { fork() };
    if pid2 < 0 {
        unsafe { _exit(2) };
    }
    if pid2 > 0 {
        unsafe { _exit(0) };
    }

    // Grandchild daemon
    install_signal_handlers(true);
    STOP_FLAG.store(false, Ordering::SeqCst);

    let reported = Arc::new(AtomicBool::new(false));
    let rep_clone = reported.clone();

    let on_ready = Box::new(move || {
        if !rep_clone.swap(true, Ordering::SeqCst) {
            unsafe {
                let ok_msg = format!("OK:{}\n", getpid());
                let mut wf = File::from_raw_fd(w_fd);
                let _ = wf.write_all(ok_msg.as_bytes());
                drop(wf);
            }
            QUIET_LOGS.store(true, Ordering::SeqCst);
            if let Ok(devnull) = fs::OpenOptions::new().read(true).write(true).open("/dev/null") {
                let dn_fd = devnull.as_raw_fd();
                unsafe {
                    dup2(dn_fd, 0);
                    dup2(dn_fd, 1);
                    dup2(dn_fd, 2);
                }
            }
        }
    });

    if let Err(err) = run_streaming_session(
        settings,
        config_path,
        args,
        stream_url,
        stream_key,
        runtime,
        caps,
        "background",
        Some(on_ready),
    ) {
        if !reported.swap(true, Ordering::SeqCst) {
            unsafe {
                let err_msg = format!("ERR:{}\n", err);
                let mut wf = File::from_raw_fd(w_fd);
                let _ = wf.write_all(err_msg.as_bytes());
            }
        }
        unsafe { _exit(2) };
    }

    unsafe { _exit(0) };
}

#[cfg(windows)]
fn start_background_daemon(
    _settings: StreamSettings,
    _config_path: &Path,
    _args: &CliArgs,
    _stream_url: Option<String>,
    _stream_key: Option<String>,
    _runtime: &FpgstreamRuntime,
    _caps: &FpgstreamCaps,
) -> Result<i32> {
    const DETACHED_PROCESS: u32 = 0x00000008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;

    let exe = env::current_exe()?;
    let filtered_args: Vec<String> = env::args()
        .skip(1)
        .filter(|a| a != "--background" && a != "--bg")
        .collect();

    let mut child = Command::new(exe)
        .args(&filtered_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map_err(|e| StreamError(format!("Failed to launch background process: {}", e)))?;

    thread::sleep(Duration::from_secs(4));
    if let Some(status) = child.try_wait()? {
        return Err(StreamError(format!(
            "Background process exited at startup (code {:?}). Run without --bg to see the error.",
            status.code()
        )));
    }
    log_msg(&format!("youstream started in background (PID {}).", child.id()));
    log_msg("Check status: youstream.exe --status | Stop: youstream.exe --stop");
    Ok(0)
}

// ---------------------------------------------------------------------------
// Summary Printer & Main Entry Point
// ---------------------------------------------------------------------------
fn print_settings(settings: &StreamSettings, config_path: &Path, args: &CliArgs, runtime: &FpgstreamRuntime) {
    log_msg(&format!("Configuration: {}", config_path.display()));
    log_msg(&format!("Profile: {} | fpgstream runtime: {}", settings.name, runtime.source_label));
    log_msg(&format!(
        "Target: {}",
        if args.target == TargetMode::LocalHttp { "Local LAN HTTP" } else { "YouTube Live RTMPS" }
    ));
    if args.target == TargetMode::LocalHttp {
        let (p_url, r_url) = format_http_urls(&args.http_host, args.http_port);
        log_msg(&format!("HTTP bind: {}:{} (browser: {} | raw: {})", args.http_host, args.http_port, p_url, r_url));
    }
    log_msg(&format!(
        "Camera: {} | {} {}x{} @ {} FPS",
        settings.device, settings.format_label, settings.width, settings.height, settings.capture_fps
    ));
    log_msg(&format!(
        "Exposure: {} ({}) | Gain: {} | WB: {}",
        settings.exposure_mode,
        format_shutter(settings.shutter_us),
        settings.gain_mode,
        settings.wb_mode
    ));
    log_msg(&format!(
        "Output: {}x{} @ {} FPS ({} kbps)",
        settings.output_width, settings.output_height, settings.output_fps, settings.bitrate_kbps
    ));
    if let Some(ref wm) = settings.watermark_text {
        log_msg(&format!("Watermark: '{}'", wm));
    }
    if settings.timestamp_enabled {
        log_msg(&format!("Timestamp: enabled (format='{}')", settings.timestamp_format));
    }
}

fn run() -> Result<i32> {
    let args = parse_cli()?;

    if args.stop {
        return Ok(handle_stop());
    }
    if args.status {
        return Ok(handle_status());
    }

    install_signal_handlers(false);

    let runtime = load_fpgstream_runtime(args.fpgstream_bin.as_deref())?;
    if args.self_test {
        let caps = inspect_fpgstream(&runtime.bin_path, args.target, "rtmps", true)?;
        self_test_pipeline(&runtime.bin_path, &args, &caps)?;
        log_msg(&format!("Self-test passed: fpgstream from {}", runtime.source_label));
        return Ok(0);
    }
    let config_path = resolve_config_path(&args, &runtime.bin_path)?;
    let settings = load_and_validate_settings(&config_path, &args, &runtime.bin_path)?;

    print_settings(&settings, &config_path, &args, &runtime);
    if args.show_config {
        return Ok(0);
    }

    let (stream_url, stream_key, scheme) = if args.target == TargetMode::Youtube && !args.validate {
        let (u, k) = resolve_youtube_stream_url(&args)?;
        let sch = u.split("://").next().unwrap_or("rtmps").to_ascii_lowercase();
        (Some(u), Some(k), sch)
    } else {
        (None, None, "rtmps".to_string())
    };

    let needs_drawtext = settings.watermark_text.is_some() || settings.timestamp_enabled;
    let caps = inspect_fpgstream(&runtime.bin_path, args.target, &scheme, needs_drawtext)?;

    if args.validate {
        apply_camera_profile(&settings)?;
        log_msg("Validation completed successfully. No stream was started.");
        return Ok(0);
    }

    if send_control_cmd("STATUS\n").is_some() {
        return Err(StreamError(
            "youstream is already streaming. Stop it first with: youstream --stop".into(),
        ));
    }

    check_device_busy_hint(&settings.device)?;

    if args.background {
        return start_background_daemon(settings, &config_path, &args, stream_url, stream_key, &runtime, &caps);
    }

    log_msg("Starting in foreground. Press Ctrl+C (or run --stop) to stop.");
    run_streaming_session(
        settings,
        &config_path,
        &args,
        stream_url,
        stream_key,
        &runtime,
        &caps,
        "foreground",
        None,
    )?;
    log_msg("youstream stopped.");
    Ok(0)
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            log_msg(&format!("ERROR: {}", err));
            std::process::exit(2);
        }
    }
}