//! 浏览器抓取接收端（0.1.300）。
//!
//! 和 Eagle 浏览器扩展同一套思路：扩展把网页上的图片 / SVG / 音频 / 视频地址
//! POST 到本机 `127.0.0.1` 的一个小 HTTP 服务，这里负责下载、起名、去重，
//! 落到「下载」收藏夹对应的真实目录里。
//!
//! 约束：
//! - 只监听 `127.0.0.1`，并校验 `Host`（防 DNS rebinding）与 `Origin`
//!   （只接受扩展来源 / 无 Origin 的本机调用），网页脚本不能借浏览器往这里塞文件。
//! - 不引第三方 HTTP 客户端：下载走 Windows 自带的 WinHTTP（`windows` crate），
//!   JSON 走 `serde_json`，base64 / data URL 自己解。
//! - 文件先写同目录 `.part` 临时文件，成功后再改名；同名同内容视为重复（不重复落盘），
//!   同名不同内容自动加 `_1`、`_2` 后缀，绝不覆盖用户已有文件。

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

/// 默认端口。Eagle 用 41595，这里避开它用 41596；被占用时顺序往后试。
pub const DEFAULT_PORT: u16 = 41596;
/// 端口被占用时最多往后试几个。
pub const PORT_TRIES: u16 = 10;
/// 收藏夹里的分类名 / 默认下载子目录名。
pub const FOLDER_NAME: &str = "下载";
/// 单次请求体上限（base64 视频可能很大，但也要有个顶）。
const MAX_BODY: usize = 512 * 1024 * 1024;
/// 临时文件序号。
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 下载完成 / 失败后发给界面线程的事件。
#[derive(Debug, Clone)]
pub enum Event {
    Progress(u64, Transfer),
    Finished(u64),
    Saved { path: PathBuf, kind: String, bytes: u64, dedup: bool },
    Failed { name: String, error: String },
}

// 传递帖子编号而非任意命令行或用户登录凭据。下载仍走 Cubby 的临时文件与去重流程。
#[derive(Clone, Debug)]
pub struct Transfer {
    pub control: std::sync::Arc<crate::control::Control>,
    pub name: String,
    pub received: u64,
    pub total: Option<u64>,
}

impl Transfer {
    pub fn ratio(&self) -> Option<f32> {
        self.total.filter(|n| *n > 0).map(|n| (self.received as f32 / n as f32).min(1.0))
    }

    pub fn label(&self) -> String {
        match self.ratio() {
            Some(r) => format!("{:.0}%", r * 100.0),
            None if self.received > 0 => human_size(self.received),
            None => "…".into(),
        }
    }
}

struct Report<'a> {
    control: std::sync::Arc<crate::control::Control>,
    tx: &'a Sender<Event>,
    id: u64,
    name: String,
    last: Option<std::time::Instant>,
}

impl<'a> Report<'a> {
    fn new(tx: &'a Sender<Event>, name: String) -> Self {
        let mut task = Self { control:Default::default(), tx, id: TEMP_SEQ.fetch_add(1, Ordering::Relaxed), name, last: None };
        task.update(0, None);
        task
    }
    fn update(&mut self, received: u64, total: Option<u64>) {
        if received != 0 && total != Some(received)
            && self.last.is_some_and(|at| at.elapsed() < Duration::from_millis(100)) { return; }
        self.last = Some(std::time::Instant::now());
        let _ = self.tx.send(Event::Progress(self.id, Transfer { control:self.control.clone(), name: self.name.clone(), received, total }));
    }
}

impl Drop for Report<'_> {
    fn drop(&mut self) { let _ = self.tx.send(Event::Finished(self.id)); }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct XVideo {
    status: String,
    index: u8,
}

impl XVideo {
    fn url(&self) -> Option<String> {
        if !(1..=4).contains(&self.index) || self.status.starts_with('0')
            || !self.status.bytes().all(|c| c.is_ascii_digit()) || self.status.parse::<u64>().is_err() {
            return None;
        }
        Some(format!("https://x.com/i/status/{}/video/{}", self.status, self.index))
    }
}

fn yt_dlp_path() -> Option<PathBuf> {
    let app = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_owned));
    let local = std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("Cubby"));
    let venv = local.as_ref().map(|dir| dir.join("tools/yt-dlp-env/Scripts/yt-dlp.exe"));
    [local, app].into_iter().flatten().map(|d| d.join("tools").join("yt-dlp.exe"))
        .chain(venv).find(|p| p.is_absolute() && p.is_file())
}

fn x_media_url(value: &str) -> bool {
    value.starts_with("https://video.twimg.com/") && !value.contains(['\r', '\n', '\\', ' '])
        && value.split('?').next().is_some_and(|path| path.ends_with(".mp4"))
}

fn resolve_x(tool: &Path, url: &str, control:&std::sync::Arc<crate::control::Control>) -> Result<String, String> {
    use std::process::{Command, Stdio};
    let mut command = Command::new(tool);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command.args([
        "--ignore-config", "--no-plugin-dirs", "--no-playlist", "--no-cache-dir",
        "--socket-timeout", "15", "--extractor-retries", "1", "--retries", "1",
        "--no-warnings", "--get-url", "-f", "best[ext=mp4][protocol=https]", "--", url,
    ]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().map_err(|e| format!("无法启动 yt-dlp：{e}"))?;
    #[cfg(windows)]
    let _monitor=crate::control::monitor(&child,control);
    let mut start = std::time::Instant::now();
    let status = loop {
        let since=std::time::Instant::now();
        if !control.wait() {
            let _=child.kill();
            let _=child.wait();
            return Err("已取消下载".into());
        }
        start+=since.elapsed();
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < Duration::from_secs(70) => std::thread::sleep(Duration::from_millis(100)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("解析 X 视频超时，请检查网络".into());
            }
        }
    };
    let mut out = String::new();
    if let Some(pipe) = child.stdout.take() {
        pipe.take(16384).read_to_string(&mut out).map_err(|e| e.to_string())?;
    }
    let direct = out.trim();
    if status.success() && x_media_url(direct) {
        Ok(direct.to_owned())
    } else {
        Err("未找到公开 MP4，请检查帖子是否需要登录、网络连接或更新 yt-dlp".into())
    }
}

// 在响应插件前登记任务，下载不受浏览器弹窗和服务工作线程生命周期影响。
fn queue_x(body: &[u8], folder: &Path, tx: &Sender<Event>) -> (u16, String) {
    static ACTIVE: std::sync::Mutex<Vec<(String, u8)>> = std::sync::Mutex::new(Vec::new());
    let Some((post, url)) = serde_json::from_slice::<XVideo>(body).ok()
        .and_then(|p| p.url().map(|u| (p, u))) else {
        return (400, json!({"ok":false,"error":"缺少有效的 X 帖子编号或视频序号"}).to_string());
    };
    let Some(tool) = yt_dlp_path() else {
        return (400, json!({"ok":false,"error":"未找到 yt-dlp，请将官方 yt-dlp.exe 放到 Cubby 程序旁的 tools 文件夹"}).to_string());
    };
    let name = format!("X_{}_{}.mp4", post.status, post.index);
    let key = (post.status, post.index);
    {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if active.contains(&key) {
            return (200, json!({"ok":true,"queued":true,"name":name,"note":"已在 Cubby 任务进度中"}).to_string());
        }
        if active.len() >= 6 {
            return (400, json!({"ok":false,"error":"已有 6 个 X 视频正在下载，请稍后再试"}).to_string());
        }
        active.push(key.clone());
    }
    struct Slot((String, u8));
    impl Drop for Slot {
        fn drop(&mut self) { ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).retain(|k| k != &self.0); }
    }
    let slot = Slot(key);
    let dest = folder.to_owned();
    let label = name.clone();
    let sender = tx.clone();
    let task = std::thread::Builder::new().name("cubby-x-video".into()).spawn(move || {
        let _slot = slot;
        let mut report = Report::new(&sender, format!("解析 {label}"));
        let result = resolve_x(&tool, &url,&report.control).and_then(|source| {
            report.name = label.clone();
            report.update(0, None);
            let req = AddRequest { url: source, kind: "video".into(), name: label.clone(),
                referer: "https://x.com/".into(), ..Default::default() };
            receive_file(&req, &dest, &sender, Some(&mut report))
        });
        if let Err(error) = result { let _ = sender.send(Event::Failed { name: label, error }); }
    });
    match task {
        Ok(_) => (200, json!({"ok":true,"queued":true,"name":name,"note":"已提交到 Cubby 任务进度"}).to_string()),
        Err(e) => error_response(tx, &name, e.to_string()),
    }
}


/// 下载保存在当前资源管理配置根目录中，独立配置互不混用。
pub fn default_download_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CUBBY_CAPTURE_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    crate::backend::config_root().unwrap_or_else(std::env::temp_dir).join(FOLDER_NAME)
}

pub fn human_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1048576.0)
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// 启动本地 HTTP 服务，返回实际绑定的端口。
pub fn start(folder: PathBuf, tx: Sender<Event>) -> std::io::Result<u16> {
    let preferred = std::env::var("CUBBY_CAPTURE_PORT")
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .unwrap_or(DEFAULT_PORT);
    let mut last = None;
    for offset in 0..PORT_TRIES {
        let port = preferred.saturating_add(offset);
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => {
                spawn_server(listener, folder, tx, port);
                return Ok(port);
            }
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("没有可用端口")))
}

fn spawn_server(listener: TcpListener, folder: PathBuf, tx: Sender<Event>, port: u16) {
    let _ = std::thread::Builder::new().name("cubby-capture".into()).spawn(move || {
        for incoming in listener.incoming() {
            let Ok(stream) = incoming else { continue };
            let folder = if crate::backend::config_root().is_some() {
                default_download_dir()
            } else { folder.clone() };
            let tx = tx.clone();
            let _ = std::thread::Builder::new().name("cubby-capture-http".into()).spawn(move || {
                let _ = handle_connection(stream, &folder, &tx, port);
            });
        }
    });
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn handle_connection(mut stream: TcpStream, folder: &Path, tx: &Sender<Event>, port: u16) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut tmp = [0u8; 64 * 1024];
    let head_end;
    loop {
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            head_end = pos + 4;
            break;
        }
        if buf.len() > 128 * 1024 {
            return respond(&mut stream, 431, &json!({"ok": false, "error": "请求头过大"}).to_string());
        }
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/").to_string();
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    // 防 DNS rebinding：Host 必须是本机地址。
    if let Some(host) = headers.get("host") {
        let host = host.split(':').next().unwrap_or("").to_ascii_lowercase();
        if host != "127.0.0.1" && host != "localhost" && host != "[::1]" {
            return respond(&mut stream, 403, &json!({"ok": false, "error": "只接受本机请求"}).to_string());
        }
    }
    // 防网页脚本：带 Origin 的请求只接受浏览器扩展。
    if let Some(origin) = headers.get("origin") {
        let origin = origin.trim();
        let allowed = origin.starts_with("chrome-extension://")
            || origin.starts_with("moz-extension://")
            || origin.starts_with("safari-web-extension://")
            || origin.starts_with("edge-extension://")
            || origin.starts_with("extension://")
            || origin == "null";
        if !allowed {
            return respond(&mut stream, 403, &json!({"ok": false, "error": "只接受浏览器扩展的请求"}).to_string());
        }
    }
    if method == "POST" && path == "/api/item/addFromX"
        && !headers.get("origin").is_some_and(|v| v.starts_with("chrome-extension://") || v.starts_with("moz-extension://") || v.starts_with("edge-extension://")) {
        return respond(&mut stream, 403, &json!({"ok":false,"error":"X 视频仅接受扩展请求"}).to_string());
    }
    if method == "OPTIONS" {
        return respond_empty(&mut stream, 204);
    }
    if headers.get("expect").is_some_and(|value| value.eq_ignore_ascii_case("100-continue")) {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        stream.flush()?;
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    if length > MAX_BODY {
        return respond(&mut stream, 413, &json!({"ok": false, "error": "请求体过大"}).to_string());
    }
    let mut body = buf[head_end..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
        if body.len() > MAX_BODY {
            return respond(&mut stream, 413, &json!({"ok": false, "error": "请求体过大"}).to_string());
        }
    }
    body.truncate(length.min(body.len()));
    let (status, payload) = route(&method, &path, &body, folder, tx, port);
    respond(&mut stream, status, &payload)
}

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    }
}

fn respond(stream: &mut TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nAccess-Control-Max-Age: 600\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        status_text(status),
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

fn respond_empty(stream: &mut TcpStream, status: u16) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: 0\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nAccess-Control-Max-Age: 600\r\nConnection: close\r\n\r\n",
        status_text(status)
    );
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

fn route(method: &str, path: &str, body: &[u8], folder: &Path, tx: &Sender<Event>, port: u16) -> (u16, String) {
    match (method, path) {
        ("GET", "/") | ("GET", "/api/ping") | ("GET", "/api/info") => {
            let payload = json!({
                "ok": true,
                "app": "cubby",
                "name": "Cubby",
                "version": env!("CARGO_PKG_VERSION"),
                "port": port,
                "folder": plain_path(folder),
                "folder_name": FOLDER_NAME,
            });
            (200, payload.to_string())
        }
        ("GET", "/api/folder") => (200, json!({"ok": true, "folder": plain_path(folder)}).to_string()),
        ("POST", "/api/item/addFromX") => queue_x(body, folder, tx),
        ("POST", "/api/item/addFromURL") => match parse_request(body) {
            Ok(req) => handle_add_url(req, folder, tx),
            Err(error) => (400, json!({"ok": false, "error": error}).to_string()),
        },
        ("POST", "/api/item/addFromText") => match parse_request(body) {
            Ok(req) => handle_add_text(req, folder, tx),
            Err(error) => (400, json!({"ok": false, "error": error}).to_string()),
        },
        ("POST", "/api/item/addFromBase64") => match parse_request(body) {
            Ok(req) => handle_add_base64(req, folder, tx),
            Err(error) => (400, json!({"ok": false, "error": error}).to_string()),
        },
        ("POST", "/api/item/add") => match parse_request(body) {
            Ok(req) => {
                if !req.data.is_empty() {
                    handle_add_base64(req, folder, tx)
                } else if !req.content.is_empty() {
                    handle_add_text(req, folder, tx)
                } else {
                    handle_add_url(req, folder, tx)
                }
            }
            Err(error) => (400, json!({"ok": false, "error": error}).to_string()),
        },
        (_, "/api/ping") | (_, "/api/info") | (_, "/api/folder") => {
            (405, json!({"ok": false, "error": "请求方法不对"}).to_string())
        }
        _ => (404, json!({"ok": false, "error": "未知接口"}).to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AddRequest {
    url: String,
    name: String,
    kind: String,
    content: String,
    data: String,
    referer: String,
    website: String,
    cookie: String,
    #[serde(rename = "userAgent", alias = "user_agent")]
    user_agent: String,
    #[serde(rename = "pageUrl", alias = "page_url")]
    page_url: String,
    mime: String,
    #[serde(rename = "type")]
    typ: String,
    headers: HashMap<String, String>,
}

fn parse_request(body: &[u8]) -> Result<AddRequest, String> {
    let req: AddRequest = serde_json::from_slice(body).map_err(|error| format!("请求不是合法 JSON：{error}"))?;
    if req.url.trim().is_empty()
        && req.data.trim().is_empty()
        && req.content.is_empty()
        && req.name.trim().is_empty()
    {
        return Err("请求里没有 url / data / content".into());
    }
    Ok(req)
}

impl AddRequest {
    fn mime_hint(&self) -> String {
        if !self.mime.trim().is_empty() {
            self.mime.trim().to_ascii_lowercase()
        } else {
            self.typ.trim().to_ascii_lowercase()
        }
    }
    fn kind_hint(&self) -> String {
        let kind = self.kind.trim().to_ascii_lowercase();
        if kind.is_empty() || kind == "auto" {
            kind_from_mime(&self.mime_hint())
        } else {
            kind
        }
    }
    fn display_name(&self) -> String {
        if !self.name.trim().is_empty() {
            self.name.trim().to_string()
        } else if !self.url.trim().is_empty() {
            url_label(&self.url)
        } else {
            "抓取".to_string()
        }
    }
}

#[derive(Debug, Clone)]
struct Saved {
    path: PathBuf,
    name: String,
    bytes: u64,
    dedup: bool,
}

/// 对外显示用的路径：剥掉 Windows 规范化产生的 `\\?\` 前缀。
fn plain_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
}

fn ok_json(saved: &Saved) -> String {
    json!({
        "ok": true,
        "path": plain_path(&saved.path),
        "name": saved.name,
        "size": saved.bytes,
        "dedup": saved.dedup,
    })
    .to_string()
}

fn error_response(tx: &Sender<Event>, name: &str, message: String) -> (u16, String) {
    let _ = tx.send(Event::Failed { name: name.to_string(), error: message.clone() });
    (400, json!({"ok": false, "error": message}).to_string())
}

fn handle_add_url(req: AddRequest, folder: &Path, tx: &Sender<Event>) -> (u16, String) {
    let label = req.display_name();
    match add_from_url(&req, folder, tx) {
        Ok(saved) => (200, ok_json(&saved)),
        Err(error) => error_response(tx, &label, error),
    }
}

fn handle_add_text(req: AddRequest, folder: &Path, tx: &Sender<Event>) -> (u16, String) {
    let label = req.display_name();
    match add_from_text(&req, folder, tx) {
        Ok(saved) => (200, ok_json(&saved)),
        Err(error) => error_response(tx, &label, error),
    }
}

fn handle_add_base64(req: AddRequest, folder: &Path, tx: &Sender<Event>) -> (u16, String) {
    let label = req.display_name();
    match add_from_base64(&req, folder, tx) {
        Ok(saved) => (200, ok_json(&saved)),
        Err(error) => error_response(tx, &label, error),
    }
}

fn add_from_url(req: &AddRequest, folder: &Path, tx: &Sender<Event>) -> Result<Saved, String> {
    let url = req.url.trim();
    if url.is_empty() {
        return Err("缺少 url".into());
    }
    if url.starts_with("data:") {
        let (mime, bytes) = decode_data_url(url)?;
        let kind = {
            let hint = req.kind_hint();
            if hint.is_empty() || hint == "auto" { kind_from_mime(&mime) } else { hint }
        };
        let file_name = resolve_file_name(&req.name, None, "", &mime, &kind);
        return store_bytes(folder, &file_name, &bytes, &kind, tx);
    }
    if url.starts_with("blob:") {
        return Err("blob: 链接只能由浏览器扩展读取后上传".into());
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("只支持 http / https / data 链接".into());
    }
    let mut report = Some(Report::new(tx, req.display_name()));
    receive_file(req, folder, tx, report.as_mut())
}

fn receive_file(req: &AddRequest, folder: &Path, tx: &Sender<Event>, report: Option<&mut Report<'_>>) -> Result<Saved, String> {
    let url = req.url.trim();
    fs::create_dir_all(folder).map_err(|error| format!("无法创建下载文件夹：{error}"))?;
    let downloaded = download_url(req, folder, report)?;
    if req.kind == "video" && (downloaded.mime.contains("mpegurl") || downloaded.mime.contains("dash+xml")
        || downloaded.mime.contains("json") || downloaded.mime.starts_with("text/")) {
        let _ = fs::remove_file(&downloaded.temp);
        return Err("服务器未返回视频文件，请尝试录片段或存帧".into());
    }
    if is_html_mime(&downloaded.mime) {
        let _ = fs::remove_file(&downloaded.temp);
        return Err("链接指向的是网页（HTML），不是图片、SVG、音频或视频文件".into());
    }
    let kind = {
        let hint = req.kind_hint();
        if hint.is_empty() || hint == "auto" { kind_from_mime(&downloaded.mime) } else { hint }
    };
    let file_name = resolve_file_name(&req.name, downloaded.disposition.as_deref(), url, &downloaded.mime, &kind);
    let result = store_temp(folder, &file_name, &downloaded.temp, &kind, tx);
    if result.is_err() {
        let _ = fs::remove_file(&downloaded.temp);
    }
    result
}

fn add_from_text(req: &AddRequest, folder: &Path, tx: &Sender<Event>) -> Result<Saved, String> {
    if req.content.is_empty() {
        return Err("缺少 content".into());
    }
    let hint = req.kind_hint();
    let lower = req.content.trim_start().to_ascii_lowercase();
    let mime = if !req.mime_hint().is_empty() {
        req.mime_hint()
    } else if hint == "svg" || lower.starts_with("<svg") || lower.starts_with("<?xml") && lower.contains("<svg") {
        "image/svg+xml".to_string()
    } else {
        "text/plain".to_string()
    };
    let kind = if mime.contains("svg") || hint == "svg" {
        "svg".to_string()
    } else if hint.is_empty() || hint == "auto" {
        "text".to_string()
    } else {
        hint
    };
    let file_name = resolve_file_name(&req.name, None, "", &mime, &kind);
    store_bytes(folder, &file_name, req.content.as_bytes(), &kind, tx)
}

fn add_from_base64(req: &AddRequest, folder: &Path, tx: &Sender<Event>) -> Result<Saved, String> {
    let data = req.data.trim();
    if data.is_empty() {
        return Err("缺少 data".into());
    }
    let (mime, bytes) = if data.starts_with("data:") {
        decode_data_url(data)?
    } else {
        let mime = {
            let hint = req.mime_hint();
            if !hint.is_empty() {
                hint
            } else {
                match req.kind_hint().as_str() {
                    "svg" => "image/svg+xml".to_string(),
                    "video" => "video/mp4".to_string(),
                    "audio" => "audio/mpeg".to_string(),
                    "image" => "image/png".to_string(),
                    _ => "application/octet-stream".to_string(),
                }
            }
        };
        (mime, decode_base64(data)?)
    };
    let hint = req.kind_hint();
    let kind = if hint.is_empty() || hint == "auto" { kind_from_mime(&mime) } else { hint };
    let file_name = resolve_file_name(&req.name, None, "", &mime, &kind);
    store_bytes(folder, &file_name, &bytes, &kind, tx)
}

fn url_label(url: &str) -> String {
    let without_fragment = url.split('#').next().unwrap_or(url);
    let without_query = without_fragment.split('?').next().unwrap_or(without_fragment);
    let segment = without_query.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let decoded = percent_decode(segment);
    if decoded.trim().is_empty() || decoded.contains(':') {
        "抓取".to_string()
    } else {
        decoded
    }
}

fn is_html_mime(mime: &str) -> bool {
    let mime = mime.trim().to_ascii_lowercase();
    mime.starts_with("text/html") || mime.starts_with("application/xhtml")
}

fn kind_from_mime(mime: &str) -> String {
    let mime = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if mime.contains("svg") {
        "svg".into()
    } else if mime.starts_with("image/") {
        "image".into()
    } else if mime.starts_with("video/") {
        "video".into()
    } else if mime.starts_with("audio/") {
        "audio".into()
    } else {
        "auto".into()
    }
}

fn extension_for_mime(mime: &str, kind: &str) -> &'static str {
    let mime = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match mime.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" | "image/pjpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/bmp" | "image/x-ms-bmp" => "bmp",
        "image/tiff" => "tiff",
        "image/avif" => "avif",
        "image/apng" => "apng",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "video/x-matroska" => "mkv",
        "video/x-msvideo" => "avi",
        "video/mpeg" => "mpg",
        "video/ogg" => "ogv",
        "video/x-flv" => "flv",
        "video/mp2t" => "ts",
        "video/3gpp" => "3gp",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/ogg" | "application/ogg" => "ogg",
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" => "m4a",
        "audio/aac" => "aac",
        "audio/webm" => "weba",
        "audio/opus" => "opus",
        "audio/x-ms-wma" => "wma",
        "text/html" | "application/xhtml+xml" => "html",
        "application/json" => "json",
        "text/plain" => "txt",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        _ => match kind {
            "svg" => "svg",
            "video" => "mp4",
            "audio" => "mp3",
            "image" => "png",
            "text" => "txt",
            _ => "bin",
        },
    }
}

fn is_usable_ext(ext: &str) -> bool {
    let ext = ext.trim_start_matches('.');
    if ext.is_empty() || ext.len() > 8 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    // 动态脚本扩展名不当作真实媒体后缀：`image.php?id=1` 这种要按 Content-Type 补。
    !matches!(
        ext.to_ascii_lowercase().as_str(),
        "php" | "asp" | "aspx" | "jsp" | "cgi" | "do" | "action" | "ashx" | "html" | "htm"
    )
}

fn sanitize_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim().trim_matches('.').trim();
    let mut result: String = trimmed.chars().take(100).collect();
    // Windows 保留设备名（CON / PRN / AUX / NUL / COM1..9 / LPT1..9）：加前缀避免创建失败。
    let upper = result.to_ascii_uppercase();
    let base = upper.split('.').next().unwrap_or("");
    let reserved = matches!(base, "CON" | "PRN" | "AUX" | "NUL")
        || (base.len() == 4
            && (base.starts_with("COM") || base.starts_with("LPT"))
            && base.as_bytes()[3].is_ascii_digit());
    if reserved {
        result.insert(0, '_');
    }
    if result.is_empty() {
        result.push_str("capture");
    }
    result
}

fn split_name(name: &str) -> (String, String) {
    if let Some(index) = name.rfind('.') {
        if index > 0 && index + 1 < name.len() {
            let ext = &name[index + 1..];
            if is_usable_ext(ext) {
                return (name[..index].to_string(), ext.to_ascii_lowercase());
            }
            // `pic.php` 这类动态后缀不保留，按 MIME 重新补真实后缀。
            return (name[..index].to_string(), String::new());
        }
    }
    (name.to_string(), String::new())
}

fn generated_stem() -> String {
    format!("capture_{}", chrono::Local::now().format("%Y%m%d_%H%M%S"))
}

/// 决定最终文件名（含扩展名）。
///
/// 优先级：显式 `name` → Content-Disposition → URL 最后一段 → `capture_<时间>`。
/// 后缀不可用（缺失 / `.php` 这类动态后缀）时按 MIME 补；SVG 强制 `.svg`。
fn resolve_file_name(explicit: &str, disposition: Option<&str>, url: &str, mime: &str, kind: &str) -> String {
    let mut raw = String::new();
    for candidate in [explicit.trim(), disposition.unwrap_or("").trim(), url_label(url).as_str()] {
        if !candidate.is_empty() && candidate != "抓取" {
            raw = candidate.to_string();
            break;
        }
    }
    // 去掉可能的路径部分，只留文件名。
    if let Some(index) = raw.rfind(['/', '\\']) {
        raw = raw[index + 1..].to_string();
    }
    raw = raw.trim().to_string();
    if raw.is_empty() {
        raw = generated_stem();
    }
    let (mut stem, mut ext) = split_name(&raw);
    let mime = mime.trim().to_ascii_lowercase();
    let force_svg = kind == "svg" || mime.contains("svg");
    if force_svg {
        ext = "svg".to_string();
    } else if ext.is_empty() {
        ext = extension_for_mime(&mime, kind).to_string();
    }
    stem = sanitize_component(&stem);
    if ext.is_empty() {
        ext = "bin".to_string();
    }
    format!("{stem}.{ext}")
}

fn temp_path(folder: &Path) -> PathBuf {
    folder.join(format!(
        ".cubby-capture-{}-{}.part",
        std::process::id(),
        TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

fn file_matches_bytes(path: &Path, bytes: &[u8]) -> bool {
    let Ok(meta) = fs::metadata(path) else { return false };
    if meta.len() != bytes.len() as u64 {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else { return false };
    let mut offset = 0usize;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let Ok(n) = file.read(&mut buf) else { return false };
        if n == 0 {
            return offset == bytes.len();
        }
        if offset + n > bytes.len() || &buf[..n] != &bytes[offset..offset + n] {
            return false;
        }
        offset += n;
    }
}

fn file_matches_file(a: &Path, b: &Path) -> bool {
    let (Ok(meta_a), Ok(meta_b)) = (fs::metadata(a), fs::metadata(b)) else { return false };
    if meta_a.len() != meta_b.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (fs::File::open(a), fs::File::open(b)) else { return false };
    let mut buf_a = [0u8; 64 * 1024];
    let mut buf_b = [0u8; 64 * 1024];
    loop {
        let (Ok(na), Ok(nb)) = (fa.read(&mut buf_a), fb.read(&mut buf_b)) else { return false };
        if na != nb || buf_a[..na] != buf_b[..nb] {
            return false;
        }
        if na == 0 {
            return true;
        }
    }
}

fn next_candidate(file_name: &str, index: usize) -> String {
    if index == 0 {
        return file_name.to_string();
    }
    let (stem, ext) = split_name(file_name);
    if ext.is_empty() {
        format!("{stem}_{index}")
    } else {
        format!("{stem}_{index}.{ext}")
    }
}

fn store_bytes(folder: &Path, file_name: &str, bytes: &[u8], kind: &str, tx: &Sender<Event>) -> Result<Saved, String> {
    fs::create_dir_all(folder).map_err(|error| format!("无法创建下载文件夹：{error}"))?;
    for index in 0..10000 {
        let candidate = next_candidate(file_name, index);
        let path = folder.join(&candidate);
        if path.exists() {
            if file_matches_bytes(&path, bytes) {
                let saved = Saved { path, name: candidate, bytes: bytes.len() as u64, dedup: true };
                let _ = tx.send(Event::Saved { path: saved.path.clone(), kind: kind.to_string(), bytes: saved.bytes, dedup: true });
                return Ok(saved);
            }
            continue;
        }
        let temp = temp_path(folder);
        fs::write(&temp, bytes).map_err(|error| format!("写入临时文件失败：{error}"))?;
        if let Err(error) = fs::rename(&temp, &path) {
            let _ = fs::remove_file(&temp);
            if path.exists() {
                continue;
            }
            return Err(format!("保存文件失败：{error}"));
        }
        let saved = Saved { path, name: candidate, bytes: bytes.len() as u64, dedup: false };
        let _ = tx.send(Event::Saved { path: saved.path.clone(), kind: kind.to_string(), bytes: saved.bytes, dedup: false });
        return Ok(saved);
    }
    Err("同名文件太多，无法保存".into())
}

fn store_temp(folder: &Path, file_name: &str, temp: &Path, kind: &str, tx: &Sender<Event>) -> Result<Saved, String> {
    let bytes = fs::metadata(temp).map(|meta| meta.len()).unwrap_or(0);
    for index in 0..10000 {
        let candidate = next_candidate(file_name, index);
        let path = folder.join(&candidate);
        if path.exists() {
            if file_matches_file(&path, temp) {
                let _ = fs::remove_file(temp);
                let saved = Saved { path, name: candidate, bytes, dedup: true };
                let _ = tx.send(Event::Saved { path: saved.path.clone(), kind: kind.to_string(), bytes: saved.bytes, dedup: true });
                return Ok(saved);
            }
            continue;
        }
        if let Err(error) = fs::rename(temp, &path) {
            if path.exists() {
                continue;
            }
            return Err(format!("保存文件失败：{error}"));
        }
        let saved = Saved { path, name: candidate, bytes, dedup: false };
        let _ = tx.send(Event::Saved { path: saved.path.clone(), kind: kind.to_string(), bytes: saved.bytes, dedup: false });
        return Ok(saved);
    }
    Err("同名文件太多，无法保存".into())
}

// ---------------------------------------------------------------------------
// 名字 / 编码工具
// ---------------------------------------------------------------------------

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_bytes(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                out.push(high * 16 + low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn percent_decode(text: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(text)).into_owned()
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => continue,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return Err(format!("base64 里有非法字符 0x{byte:02x}")),
        };
        buf = (buf << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1u32 << bits) - 1;
        }
    }
    Ok(out)
}

fn decode_data_url(url: &str) -> Result<(String, Vec<u8>), String> {
    let rest = url.strip_prefix("data:").ok_or_else(|| "不是 data URL".to_string())?;
    let (meta, payload) = rest.split_once(',').ok_or_else(|| "data URL 缺少逗号".to_string())?;
    let mut mime = meta.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if mime.is_empty() {
        mime = "text/plain".to_string();
    }
    if meta.to_ascii_lowercase().contains(";base64") {
        Ok((mime, decode_base64(payload)?))
    } else {
        Ok((mime, percent_decode_bytes(payload)))
    }
}

fn parse_content_disposition(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    // 优先 RFC 5987 的 filename*=UTF-8''...
    if let Some(index) = lower.find("filename*=") {
        let rest = &value[index + "filename*=".len()..];
        let rest = rest.split(';').next().unwrap_or(rest).trim().trim_matches('"');
        if let Some((charset, encoded)) = rest.split_once("''") {
            if charset.eq_ignore_ascii_case("utf-8") || charset.eq_ignore_ascii_case("utf8") {
                return Some(percent_decode(encoded));
            }
        }
        return Some(percent_decode(rest));
    }
    if let Some(index) = lower.find("filename=") {
        let rest = value[index + "filename=".len()..].split(';').next().unwrap_or("").trim();
        let name = rest.trim_matches('"').trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

fn sanitize_header(value: &str) -> String {
    value.chars().filter(|ch| *ch != '\r' && *ch != '\n').collect()
}

// ---------------------------------------------------------------------------
// WinHTTP 下载
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct HttpUrl {
    https: bool,
    host: String,
    port: u16,
    path: String,
}

fn encode_url_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        if ch.is_ascii() && !ch.is_ascii_control() && ch != ' ' && ch != '"' && ch != '<' && ch != '>' {
            out.push(ch);
        } else {
            let mut buf = [0u8; 4];
            for byte in ch.encode_utf8(&mut buf).as_bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    out
}

fn parse_http_url(url: &str) -> Option<HttpUrl> {
    let url = url.trim();
    let (https, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else {
        return None;
    };
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']')?;
        let host = format!("[{}]", &stripped[..end]);
        let tail = &stripped[end + 1..];
        let port = if let Some(value) = tail.strip_prefix(':') {
            value.parse().ok()?
        } else {
            default_port
        };
        (host, port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if !port.is_empty() && port.chars().all(|ch| ch.is_ascii_digit()) {
            (host.to_string(), port.parse().ok()?)
        } else {
            (authority.to_string(), default_port)
        }
    } else {
        (authority.to_string(), default_port)
    };
    if host.is_empty() {
        return None;
    }
    let path = path.split('#').next().unwrap_or("/");
    let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
    Some(HttpUrl { https, host, port, path: encode_url_path(&path) })
}

struct Downloaded {
    temp: PathBuf,
    mime: String,
    disposition: Option<String>,
}

#[cfg(windows)]
fn download_url(req: &AddRequest, folder: &Path, mut report: Option<&mut Report<'_>>) -> Result<Downloaded, String> {
    let mut partial = PartialFile::open(req, folder)?;
    let mut ranged = false;
    let mut retries = 0;
    loop {
        if report.as_ref().is_some_and(|t| !t.control.wait()) {
            partial.clear();
            return Err("已取消下载".into());
        }
        let result=download_http(req, folder, report.as_deref_mut(), ranged, &partial);
        if report.as_ref().is_some_and(|t| t.control.cancelled()) {
            if let Ok(file)=result { let _=fs::remove_file(file.temp); }
            partial.clear();
            return Err("已取消下载".into());
        }
        match result {
            Err(ref err) if req.kind=="video" && err=="服务器返回 HTTP 403" && !ranged
                && !req.headers.keys().any(|k|k.eq_ignore_ascii_case("range")) => ranged=true,
            Err(ref err) if err=="断点已失效" && retries==0 => {
                partial.clear();
                retries+=1;
            }
            Err(ref err) if partial.resume().is_some() &&
                ["下载中断","发送请求失败","等待响应失败","无法连接","服务器返回 HTTP 5"].iter().any(|m|err.starts_with(m)) => {
                if retries<2 {
                    retries+=1;
                    std::thread::sleep(Duration::from_millis(300*retries));
                } else if let Some(task)=report.as_deref_mut() {
                    // The UI owns the resume decision after transient retries. Only
                    // keep the original request in memory, never cache cookies on disk.
                    task.control.pause();
                    let label=task.name.clone();
                    task.name=format!("中断 · {label}");
                    task.last=None;
                    if task.tx.send(Event::Progress(task.id,Transfer {
                        name: task.name.clone(),control:task.control.clone(),
                        received:partial.resume().map_or(0,|v|v.0),total:None
                    })).is_err() {return result;}
                    task.control.wait();
                    task.name=label;
                    retries=0;
                } else { return result; }
            }
            _ => return result,
        }
    }
}

// Never persist URLs, headers or login data. Only resume a representation with
// a strong ETag or Last-Modified, and only append after validating Content-Range.
#[cfg(windows)]
struct PartialFile {
    path:PathBuf,
    meta:PathBuf,
    _lock:fs::File,
}
#[cfg(windows)]
impl PartialFile {
    fn open(req:&AddRequest,folder:&Path)->Result<Self,String>{
        use std::os::windows::fs::OpenOptionsExt;
        let key=blake3::hash(req.url.as_bytes()).to_hex();
        let path=folder.join(format!(".cubby-tmp-{key}.part"));
        let lock=fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .share_mode(0).custom_flags(0x04000000).open(path.with_extension("lock"))
            .map_err(|_|"同一资源正在下载或目录不可写")?;
        Ok(Self{meta:path.with_extension("resume"),path,_lock:lock})
    }
    fn clear(&mut self){
        let _=fs::remove_file(&self.path);
        let _=fs::remove_file(&self.meta);
    }
    fn resume(&self)->Option<(u64,String)> {
        let n=fs::symlink_metadata(&self.path).ok().filter(|m|m.is_file())?.len();
        if !fs::symlink_metadata(&self.meta).ok().is_some_and(|m|m.is_file() && m.len()<1024){return None;}
        let tag=fs::read_to_string(&self.meta).ok()?;
        (n>0 && !tag.is_empty() && tag.len()<1024 && !tag.chars().any(char::is_control)).then_some((n,tag))
    }
}

#[cfg(windows)]
fn download_http(req: &AddRequest, folder: &Path, mut report: Option<&mut Report<'_>>, range: bool, partial:&PartialFile) -> Result<Downloaded, String> {
    use windows::core::PCWSTR;
    use windows::Win32::Networking::WinHttp::*;

    struct Handle(*mut core::ffi::c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let parsed = parse_http_url(&req.url).ok_or_else(|| "无法解析链接地址".to_string())?;
    let agent = wide("Cubby-Capture/1.0");
    let mut session = unsafe {
        WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    };
    if session.is_null() {
        session = unsafe {
            WinHttpOpen(
                PCWSTR(agent.as_ptr()),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        };
    }
    if session.is_null() {
        return Err("无法初始化 WinHTTP".into());
    }
    let session = Handle(session);
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, 15000, 15000, 30000, 60000);
    }
    let host_w = wide(&parsed.host);
    let connect = unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), parsed.port, 0) };
    if connect.is_null() {
        return Err(format!("无法连接 {}", parsed.host));
    }
    let connect = Handle(connect);
    let path_w = wide(&parsed.path);
    let verb_w = wide("GET");
    let flags = if parsed.https { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
    let request = unsafe {
        WinHttpOpenRequest(
            connect.0,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        )
    };
    if request.is_null() {
        return Err("无法创建 HTTP 请求".into());
    }
    let request = Handle(request);

    let mut headers = String::new();
    headers.push_str("Accept: */*\r\n");
    let resume=partial.resume().filter(|_|!req.headers.keys().any(|k|k.eq_ignore_ascii_case("range")));
    if let Some((n,tag))=&resume {
        headers.push_str(&format!("Range: bytes={n}-\r\nIf-Range: {tag}\r\n"));
    } else if range { headers.push_str("Range: bytes=0-\r\n"); }
    let user_agent = if req.user_agent.trim().is_empty() {
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36"
    } else {
        req.user_agent.trim()
    };
    headers.push_str(&format!("User-Agent: {}\r\n", sanitize_header(user_agent)));
    let referer = if !req.referer.trim().is_empty() {
        req.referer.trim()
    } else if !req.website.trim().is_empty() {
        req.website.trim()
    } else {
        req.page_url.trim()
    };
    if !referer.is_empty() {
        headers.push_str(&format!("Referer: {}\r\n", sanitize_header(referer)));
    }
    if !req.cookie.trim().is_empty() {
        headers.push_str(&format!("Cookie: {}\r\n", sanitize_header(req.cookie.trim())));
    }
    for (key, value) in &req.headers {
        let key = key.trim();
        if key.is_empty() || key.eq_ignore_ascii_case("cookie") || key.eq_ignore_ascii_case("referer") || key.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        if !key.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')) {
            continue;
        }
        headers.push_str(&format!("{key}: {}\r\n", sanitize_header(value.trim())));
    }
    let headers_w: Vec<u16> = headers.encode_utf16().collect();
    unsafe {
        WinHttpAddRequestHeaders(request.0, &headers_w, WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE)
            .map_err(|error| format!("设置请求头失败：{error}"))?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(|error| format!("发送请求失败：{error}"))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(|error| format!("等待响应失败：{error}"))?;
    }

    let mut status: u32 = 0;
    let mut length = std::mem::size_of::<u32>() as u32;
    let mut index = 0u32;
    unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut core::ffi::c_void),
            &mut length,
            &mut index,
        )
        .map_err(|error| format!("读取响应状态失败：{error}"))?;
    }
    if status==416 && resume.is_some(){ return Err("断点已失效".into()); }
    if !(200..300).contains(&status) {
        return Err(format!("服务器返回 HTTP {status}"));
    }

    // 原始响应头：拿 Content-Type 与 Content-Disposition。
    let mut raw_len = 0u32;
    let mut header_index = 0u32;
    let _ = unsafe {
        WinHttpQueryHeaders(request.0, WINHTTP_QUERY_RAW_HEADERS_CRLF, PCWSTR::null(), None, &mut raw_len, &mut header_index)
    };
    let mut mime = String::new();
    let mut disposition = None;
    let mut expected = None;
    let mut full_range = None;
    let offset=if status==206 { resume.as_ref().map_or(0,|r|r.0) } else {0};
    let mut validator=String::new();
    if raw_len > 0 {
        let mut raw = vec![0u16; (raw_len as usize / 2) + 2];
        let mut raw_bytes = (raw.len() * 2) as u32;
        let mut header_index = 0u32;
        if unsafe {
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_RAW_HEADERS_CRLF,
                PCWSTR::null(),
                Some(raw.as_mut_ptr() as *mut core::ffi::c_void),
                &mut raw_bytes,
                &mut header_index,
            )
        }
        .is_ok()
        {
            raw.truncate((raw_bytes as usize / 2).min(raw.len()));
            let text = String::from_utf16_lossy(&raw);
            for line in text.split("\r\n") {
                if let Some((key, value)) = line.split_once(':') {
                    let key = key.trim().to_ascii_lowercase();
                    if key == "content-type" {
                        mime = value.trim().split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                    } else if key == "content-length" {
                        expected = value.trim().parse::<u64>().ok();
                    } else if (key=="etag" && value.trim().starts_with('"')) || (key=="last-modified" && validator.is_empty()) {
                        validator=value.trim().to_owned();
                    } else if key == "content-range" {
                        full_range = value.trim().to_ascii_lowercase().strip_prefix(&format!("bytes {offset}-"))
                            .and_then(|v| v.split_once('/'))
                            .and_then(|(last, total)| {
                                let n = total.parse::<u64>().ok()?;
                                (last.parse::<u64>().ok()?.checked_add(1)? == n).then_some(n)
                            });
                    } else if key == "content-disposition" {
                        disposition = parse_content_disposition(value.trim());
                    }
                }
            }
        }
    }

    if status==206 {
        if offset>0 && (full_range.is_none() || resume.as_ref().is_some_and(|r|r.1!=validator)) {
            return Err("断点已失效".into());
        }
        let total=full_range.filter(|&t|t>offset).ok_or("服务器只返回部分视频，请刷新页面后重试")?;
        if expected.is_some_and(|len|len!=total-offset){return Err("服务器返回的长度不一致".into());}
        expected=Some(total);
    }
    if req.kind=="video" && (mime.starts_with("text/") || mime.contains("mpegurl")
        || mime.contains("dash+xml") || mime.contains("json")) {
        return Err("服务器未返回视频文件，请尝试录片段或存帧".into());
    }
    let temp=partial.path.clone();
    if offset==0 {
        let _=fs::remove_file(&temp);
        let _=fs::remove_file(&partial.meta);
    }
    let mut file=fs::OpenOptions::new().write(true).append(offset>0).create_new(offset==0)
        .open(&temp).map_err(|e|format!("无法打开下载临时文件：{e}"))?;
    if offset==0 && !validator.is_empty() {
        if let Ok(mut meta)=fs::File::create_new(&partial.meta){let _=meta.write_all(validator.as_bytes());}
    }
    let mut buf = vec![0u8; 64 * 1024];
    let mut total=offset;
    if let Some(task) = report.as_deref_mut() { task.update(offset, expected); }
    loop {
        if report.as_ref().is_some_and(|t| !t.control.wait()) {return Err("已取消下载".into());}
        let mut available = 0u32;
        if let Err(error) = unsafe { WinHttpQueryDataAvailable(request.0, &mut available) } {
            drop(file);
            if validator.is_empty(){let _=fs::remove_file(&temp);}
            return Err(format!("下载中断：{error}"));
        }
        if available == 0 {
            break;
        }
        let want = available.min(buf.len() as u32);
        let mut read = 0u32;
        if let Err(error) = unsafe {
            WinHttpReadData(request.0, buf.as_mut_ptr() as *mut core::ffi::c_void, want, &mut read)
        } {
            drop(file);
            if validator.is_empty(){let _=fs::remove_file(&temp);}
            return Err(format!("下载中断：{error}"));
        }
        if read == 0 {
            break;
        }
        if report.as_ref().is_some_and(|t| !t.control.wait()) {return Err("已取消下载".into());}
        if let Err(error) = file.write_all(&buf[..read as usize]) {
            drop(file);
            if validator.is_empty(){let _=fs::remove_file(&temp);}
            return Err(format!("写入文件失败：{error}"));
        }
        total += read as u64;
        if let Some(task) = report.as_deref_mut() { task.update(total, expected); }
    }
    drop(file);
    if expected.is_some_and(|len| len != total) {
        if validator.is_empty(){let _=fs::remove_file(&temp);}
        return Err("下载中断，重新保存同一链接可尝试续传".into());
    }
    if total == 0 {
        if validator.is_empty(){let _=fs::remove_file(&temp);}
        return Err("下载内容为空".into());
    }
    let _=fs::remove_file(&partial.meta);
    let completed=temp_path(folder);
    fs::rename(&temp,&completed).map_err(|e|e.to_string())?;
    let temp=completed;
    Ok(Downloaded { temp, mime, disposition })
}

#[cfg(not(windows))]
fn download_url(_req: &AddRequest, _folder: &Path, _report: Option<&mut Report<'_>>) -> Result<Downloaded, String> {
    Err("当前平台不支持直接下载链接".into())
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cubby-capture-test-{tag}-{}-{}", std::process::id(), TEMP_SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn x_video_accepts_only_post_numbers_and_direct_media() {
        let mut post = XVideo { status: "1600649710662213632".into(), index: 2 };
        assert_eq!(post.url().unwrap(), "https://x.com/i/status/1600649710662213632/video/2");
        post.index = 5;
        assert!(post.url().is_none());
        post.index = 1;
        for value in ["", "0", "+42", "--url", "1/other", "https://example.org", "2\n"] {
            post.status = value.into();
            assert!(post.url().is_none());
        }
        assert!(x_media_url("https://video.twimg.com/path/data.mp4?tag=1"));
        for source in ["https://video.twimg.com.example.com/a.mp4","https://video.twimg.com/playlist.m3u8","https://video.twimg.com/a.mp4\nhttps://example.org/a.mp4"] {
            assert!(!x_media_url(source));
        }
    }

    #[test]
    #[ignore = "requires local yt-dlp and a public X sample"]
    fn x_public_metadata_only() {
        let tool = yt_dlp_path().expect("yt-dlp");
        let post = XVideo { status: "1600649710662213632".into(), index: 2 };
        let direct = resolve_x(&tool, &post.url().unwrap(),&Default::default()).expect("public MP4");
        assert!(x_media_url(&direct));
    }

    #[test]
    fn reports_are_scoped_and_unknown_size_is_not_fake_progress() {
        let (tx, rx) = mpsc::channel();
        let mut a = Report::new(&tx, "a".into());
        let b = Report::new(&tx, "b".into());
        let (first, second) = (a.id, b.id);
        assert_ne!(first,second);
        a.update(54, Some(54));
        drop(b);
        drop(a);
        assert!(matches!(rx.recv().unwrap(),Event::Progress(id,p) if id==first && p.ratio().is_none()));
        assert!(matches!(rx.recv().unwrap(),Event::Progress(id,_) if id==second));
        assert!(matches!(rx.recv().unwrap(),Event::Progress(id,p) if id==first && p.label()=="100%"));
        assert!(matches!(rx.recv().unwrap(),Event::Finished(id) if id==second));
        assert!(matches!(rx.recv().unwrap(),Event::Finished(id) if id==first));
    }

    #[test]
    fn file_names_are_sanitized_and_get_extensions_from_mime() {
        assert_eq!(resolve_file_name("封面图", None, "https://x/a", "image/jpeg", "image"), "封面图.jpg");
        assert_eq!(resolve_file_name("a/b:c*d.png", None, "", "image/png", "image"), "b_c_d.png");
        assert_eq!(resolve_file_name("", None, "https://x/img/photo.webp?token=1", "image/webp", "image"), "photo.webp");
        assert_eq!(resolve_file_name("", None, "https://x/getImage?id=9", "image/png", "image"), "getImage.png");
        assert_eq!(resolve_file_name("logo", None, "", "image/svg+xml", "svg"), "logo.svg");
        assert_eq!(resolve_file_name("logo.png", None, "", "image/svg+xml", "svg"), "logo.svg");
        assert_eq!(resolve_file_name("pic.php", None, "https://x/pic.php", "image/gif", "image"), "pic.gif");
        assert_eq!(resolve_file_name("CON", None, "", "image/png", "image"), "_CON.png");
    }

    #[test]
    fn content_disposition_prefers_rfc5987() {
        assert_eq!(parse_content_disposition("attachment; filename=\"a b.png\""), Some("a b.png".into()));
        assert_eq!(parse_content_disposition("attachment; filename*=UTF-8''%E5%B0%81%E9%9D%A2.jpg"), Some("封面.jpg".into()));
    }

    #[test]
    fn base64_and_data_url_decode() {
        assert_eq!(decode_base64("aGVsbG8=").unwrap(), b"hello");
        let (mime, bytes) = decode_data_url("data:image/svg+xml;base64,PHN2Zy8+").unwrap();
        assert_eq!(mime, "image/svg+xml");
        assert_eq!(bytes, b"<svg/>");
        let (mime, bytes) = decode_data_url("data:image/svg+xml,%3Csvg%2F%3E").unwrap();
        assert_eq!(mime, "image/svg+xml");
        assert_eq!(bytes, b"<svg/>");
    }

    #[test]
    fn store_bytes_dedups_same_content_and_suffixes_different_content() {
        let dir = temp_dir("store");
        let (tx, _rx) = mpsc::channel();
        let first = store_bytes(&dir, "a.png", b"one", "image", &tx).unwrap();
        assert_eq!(first.name, "a.png");
        assert!(!first.dedup);
        let same = store_bytes(&dir, "a.png", b"one", "image", &tx).unwrap();
        assert_eq!(same.name, "a.png");
        assert!(same.dedup);
        let other = store_bytes(&dir, "a.png", b"two", "image", &tx).unwrap();
        assert_eq!(other.name, "a_1.png");
        assert_eq!(fs::read(dir.join("a_1.png")).unwrap(), b"two");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn http_url_parsing() {
        assert_eq!(
            parse_http_url("https://Example.com:8443/a/b.png?x=1#frag"),
            Some(HttpUrl { https: true, host: "Example.com".into(), port: 8443, path: "/a/b.png?x=1".into() })
        );
        assert_eq!(
            parse_http_url("http://example.com"),
            Some(HttpUrl { https: false, host: "example.com".into(), port: 80, path: "/".into() })
        );
        assert!(parse_http_url("ftp://example.com/a").is_none());
    }

    #[test]
    fn server_accepts_extension_post_and_rejects_web_origin() {
        let dir = temp_dir("server");
        let (tx, rx) = mpsc::channel();
        // 直接拿一个空闲端口（bind 0 让系统挑，然后立刻放掉）。
        let probe = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
        spawn_server(listener, dir.clone(), tx, port);
        std::thread::sleep(Duration::from_millis(80));

        // 1) 正常：SVG 文本
        let body = json!({"content": "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>", "name": "icon", "kind": "svg"}).to_string();
        let req = format!(
            "POST /api/item/addFromText HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: chrome-extension://abcdefghijklmnop\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let response = raw_http(port, &req);
        assert!(response.contains("200 OK"), "{response}");
        assert!(response.contains("\"ok\":true"), "{response}");
        assert!(dir.join("icon.svg").is_file());
        let event = rx.try_recv().expect("saved event");
        match event {
            Event::Saved { path, kind, dedup, .. } => {
                assert_eq!(path.file_name().unwrap(), "icon.svg");
                assert_eq!(kind, "svg");
                assert!(!dedup);
            }
            other => panic!("unexpected event {other:?}"),
        }

        // 2) 网页 Origin 被拒
        let req = format!(
            "POST /api/item/addFromText HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let response = raw_http(port, &req);
        assert!(response.contains("403 Forbidden"), "{response}");
        assert!(!dir.join("icon_1.svg").exists());

        let invalid = r#"{"status":"https://example.org","index":1}"#;
        for (origin, status) in [("null", "403"), ("chrome-extension://abcdefghijklmnop", "400")] {
            let req = format!("POST /api/item/addFromX HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {origin}\r\nContent-Length: {}\r\n\r\n{invalid}",invalid.len());
            assert!(raw_http(port, &req).starts_with(&format!("HTTP/1.1 {status}")));
        }
        // 3) ping
        let response = raw_http(port, &format!("GET /api/ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert!(response.contains("\"app\":\"cubby\""), "{response}");
        assert!(response.contains("\"folder_name\":\"下载\""), "{response}");
        assert!(!response.contains(r"\\\\?\\"), "对外路径不应带 \\\\?\\ 前缀：{response}");

        // 4) base64 图片
        let body = json!({"data": "data:image/png;base64,iVBORw0KGgo=", "name": "pixel", "kind": "image"}).to_string();
        let req = format!(
            "POST /api/item/addFromBase64 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let response = raw_http(port, &req);
        assert!(response.contains("\"name\":\"pixel.png\""), "{response}");
        assert_eq!(fs::read(dir.join("pixel.png")).unwrap(), b"\x89PNG\r\n\x1a\n");
        let _ = fs::remove_dir_all(dir);
    }

    fn raw_http(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut out = Vec::new();
        let _ = stream.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }

    #[cfg(windows)]
    #[cfg(windows)]
    #[test]
    fn media_range_after_403_requires_complete_file() {
        let dir = temp_dir("video-range");
        let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = server.local_addr().unwrap();
        let fixture = std::thread::spawn(move || {
            for pass in 0..4 {
                let (mut stream, _) = server.accept().unwrap();
                let mut request = String::new();
                let mut reader = std::io::BufReader::new(&stream);
                while !request.ends_with("\r\n\r\n") {
                    assert!(std::io::BufRead::read_line(&mut reader, &mut request).unwrap() > 0);
                }
                assert!(request.starts_with("GET /movie.mp4?key=a%2Fb&n=1 "));
                assert_eq!(request.to_lowercase().contains("range: bytes=0-"), pass % 2 == 1);
                if pass % 2 == 0 {
                    stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                } else {
                    let total = if pass == 1 { 12 } else { 42 };
                    let response = format!("HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes 0-11/{total}\r\nContent-Length: 12\r\nConnection: close\r\n\r\n\x00\x00\x00\x0cftypisom");
                    stream.write_all(response.as_bytes()).unwrap();
                }
            }
        });
        let (tx, _) = mpsc::channel();
        let req = AddRequest { url: format!("http://{addr}/movie.mp4?key=a%2Fb&n=1"), kind:"video".into(), ..Default::default() };
        assert_eq!(add_from_url(&req, &dir, &tx).unwrap().bytes, 12);
        assert!(add_from_url(&req, &dir, &tx).unwrap_err().contains("部分视频"));
        fixture.join().unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(),1);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn download_resumes_from_validated_offset(){
        let folder=temp_dir("resume");
        let server=TcpListener::bind("127.0.0.1:0").unwrap();
        let url=format!("http://{}/resume",server.local_addr().unwrap());
        let req=AddRequest{url,kind:"video".into(),name:"movie.mp4".into(),..Default::default()};
        {
            let item=PartialFile::open(&req,&folder).unwrap();
            fs::write(&item.path,b"abcd").unwrap();
            fs::write(&item.meta,b"\"v1\"").unwrap();
            assert!(PartialFile::open(&req,&folder).is_err());
        }
        let fixture=std::thread::spawn(move||{
            let(mut socket,_)=server.accept().unwrap();
            let mut buf=[0;4096];
            let n=socket.read(&mut buf).unwrap();
            let headers=String::from_utf8_lossy(&buf[..n]).to_lowercase();
            assert!(headers.contains("range: bytes=4-") && headers.contains("if-range: \"v1\""));
            socket.write_all(b"HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nContent-Type: video/mp4\r\nContent-Length: 4\r\nContent-Range: bytes 4-7/8\r\nConnection: close\r\n\r\nefgh").unwrap();
        });
        let saved=add_from_url(&req,&folder,&mpsc::channel().0).unwrap();
        fixture.join().unwrap();
        assert_eq!(fs::read(saved.path).unwrap(),b"abcdefgh");
        assert_eq!(fs::read_dir(&folder).unwrap().count(),1);
        fs::remove_dir_all(folder).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn interrupted_http_transfer_reconnects_and_replaces_stale_data() {
        for changed in [false,true] {
            let folder=temp_dir("disconnect");
            let server=TcpListener::bind("127.0.0.1:0").unwrap();
            let url=format!("http://{}/asset",server.local_addr().unwrap());
            let req=AddRequest{url,kind:"video".into(),name:"movie.mp4".into(),..Default::default()};
            let fixture=std::thread::spawn(move||{
                for pass in 0..2 {
                    let(mut socket,_)=server.accept().unwrap();
                    let mut buf=[0;4096];
                    let n=socket.read(&mut buf).unwrap();
                    let headers=String::from_utf8_lossy(&buf[..n]).to_lowercase();
                    if pass==0 {
                        socket.write_all(b"HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Type: video/mp4\r\nContent-Length: 8\r\nConnection: close\r\n\r\nabcd").unwrap();
                    } else {
                        assert!(headers.contains("range: bytes=4-") && headers.contains("if-range: \"v1\""));
                        let response=if changed {
                            "HTTP/1.1 200 OK\r\nETag: \"v2\"\r\nContent-Type: video/mp4\r\nContent-Length: 8\r\nConnection: close\r\n\r\nreplaced"
                        } else {
                            "HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nContent-Type: video/mp4\r\nContent-Length: 4\r\nContent-Range: bytes 4-7/8\r\nConnection: close\r\n\r\nefgh"
                        };
                        socket.write_all(response.as_bytes()).unwrap();
                    }
                }
            });
            let file=add_from_url(&req,&folder,&mpsc::channel().0).unwrap();
            fixture.join().unwrap();
            assert_eq!(fs::read(file.path).unwrap(),if changed {b"replaced"}else{b"abcdefgh"});
            fs::remove_dir_all(folder).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn pause_then_resume_or_cancel_http() {
        for cancel in [false,true] {
            let folder=temp_dir("pause");
            let server=TcpListener::bind("127.0.0.1:0").unwrap();
            let req=AddRequest{url:format!("http://{}/demo",server.local_addr().unwrap()),
                kind:"video".into(),name:"test.mp4".into(),..Default::default()};
            let (tx,rx)=mpsc::channel();
            let target=folder.clone();
            let job=std::thread::spawn(move||add_from_url(&req,&target,&tx));
            let (mut socket,_)=server.accept().unwrap();
            let mut buf=[0;4096];
            socket.read(&mut buf).unwrap();
            let Event::Progress(_,p)=rx.recv_timeout(Duration::from_secs(2)).unwrap() else {panic!()};
            p.control.pause();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 8\r\nConnection: close\r\n\r\nabcdefgh").unwrap();
            drop(socket);
            std::thread::sleep(Duration::from_millis(130));
            assert!(!job.is_finished());
            if cancel {
                p.control.cancel();
                assert!(job.join().unwrap().unwrap_err().contains("已取消"));
                assert_eq!(fs::read_dir(&folder).unwrap().count(),0);
            } else {
                p.control.toggle();
                let saved=job.join().unwrap().unwrap();
                assert_eq!(fs::read(saved.path).unwrap(),b"abcdefgh");
            }
            fs::remove_dir_all(folder).unwrap();
        }
    }

    #[test]
    fn downloads_from_local_http_server_with_content_type_and_dedup() {
        let dir = temp_dir("download");
        // 本地起一个极简 HTTP 服务器，返回 PNG 字节。
        let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let http_port = server.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for incoming in server.incoming() {
                let Ok(mut stream) = incoming else { break };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let video = buf.starts_with(b"GET /video ");
                let body: &[u8] = if video { b"\x00\x00\x00\x14ftypisom" } else { b"\x89PNG\r\n\x1a\nhello" };
                let mime = if video { "video/mp4" } else { "image/png" };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Disposition: attachment; filename=\"remote.png\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });
        let (tx, rx) = mpsc::channel();
        let req = AddRequest {
            url: format!("http://127.0.0.1:{http_port}/whatever?id=1"),
            ..Default::default()
        };
        let first = add_from_url(&req, &dir, &tx).unwrap();
        assert_eq!(first.name, "remote.png");
        assert!(!first.dedup);
        assert_eq!(fs::read(dir.join("remote.png")).unwrap(), b"\x89PNG\r\n\x1a\nhello");
        let second = add_from_url(&req, &dir, &tx).unwrap();
        assert_eq!(second.name, "remote.png");
        assert!(second.dedup);
        let mut count = 0;
        while let Ok(event)=rx.try_recv() { if !matches!(event,Event::Saved{..}) {continue;}
            count += 1;
        }
        assert_eq!(count, 2);
        let video = AddRequest { url: format!("http://127.0.0.1:{http_port}/video"), kind: "video".into(), name:"local.mp4".into(), ..req };
        add_from_url(&video, &dir, &tx).unwrap();
        let events: Vec<_> = rx.try_iter().collect();
        assert!(events.iter().any(|e| matches!(e, Event::Progress(_,p) if p.ratio()==Some(1.0))));
        assert!(matches!(events.last(), Some(Event::Finished(_))));
        let _ = fs::remove_dir_all(dir);
    }
}
