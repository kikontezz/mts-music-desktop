//! «Войти через браузер»: opens the official MTS ID page in the user's real
//! Chromium-based browser with a dedicated profile and a local DevTools
//! endpoint. After the user logs in there and MTS ID returns to
//! `music.mts.ru`, the session token (`localStorage.ya_token`) and the
//! `mts.ru` cookies are read through CDP and handed to the app.
//!
//! The password is only ever typed into the browser; the app never sees it.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{connect, Message};
use url::Url;

use crate::log;
use crate::UserEvent;

const PORT_FILE_TIMEOUT: Duration = Duration::from_secs(25);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const POLL_INTERVAL: Duration = Duration::from_millis(800);
const CDP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct BrowserInfo {
    #[allow(dead_code)]
    pub id: &'static str,
    pub name: &'static str,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Serialize)]
pub struct ImportedCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    #[serde(rename = "httpOnly")]
    pub http_only: bool,
    #[serde(rename = "sameSite")]
    pub same_site: String,
    pub expires: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct BrowserLoginResult {
    pub token: String,
    pub uid: String,
    pub href: String,
    pub cookies: Vec<ImportedCookie>,
}

#[derive(Debug, Clone)]
pub enum BrowserLoginEvent {
    Phase { phase: &'static str, message: String },
    Success(BrowserLoginResult),
    Error { code: &'static str, message: String },
}

pub struct BrowserLoginHandle {
    pub cancel: Arc<AtomicBool>,
    pub active: Arc<AtomicBool>,
}

impl BrowserLoginHandle {
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }
}

fn program_files() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Ok(value) = std::env::var(key) {
            if !value.is_empty() {
                roots.push(PathBuf::from(value));
            }
        }
    }
    roots
}

/// Search for an installed Chromium-based browser in the same order as the
/// Electron version: Chrome, Edge, Chromium, Brave, Yandex.
pub fn find_chromium_browser() -> Option<BrowserInfo> {
    let candidates: [(&'static str, &'static str, &str); 5] = [
        ("chrome", "Google Chrome", r"Google\Chrome\Application\chrome.exe"),
        ("edge", "Microsoft Edge", r"Microsoft\Edge\Application\msedge.exe"),
        ("chromium", "Chromium", r"Chromium\Application\chrome.exe"),
        (
            "brave",
            "Brave",
            r"BraveSoftware\Brave-Browser\Application\brave.exe",
        ),
        (
            "yandex",
            "Яндекс Браузер",
            r"Yandex\YandexBrowser\Application\browser.exe",
        ),
    ];
    let roots = program_files();
    for (id, name, rel) in candidates {
        for root in &roots {
            let path = root.join(rel);
            if path.is_file() {
                return Some(BrowserInfo { id, name, path });
            }
        }
    }
    None
}

pub fn map_same_site(value: &str) -> String {
    match value.to_ascii_lowercase().as_str() {
        "strict" => "strict".into(),
        "lax" => "lax".into(),
        "none" | "no_restriction" => "no_restriction".into(),
        _ => "unspecified".into(),
    }
}

fn is_return_url(raw: &str) -> bool {
    Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(crate::win::is_site_host))
        .unwrap_or(false)
}

fn cookie_domain_allowed(domain: &str) -> bool {
    let host = domain.trim_start_matches('.').to_ascii_lowercase();
    host == "mts.ru" || host.ends_with(".mts.ru")
}

fn convert_cookie(value: &Value) -> Option<ImportedCookie> {
    let name = value.get("name").and_then(|v| v.as_str())?.to_string();
    if name.is_empty() {
        return None;
    }
    let domain = value
        .get("domain")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !cookie_domain_allowed(&domain) {
        return None;
    }
    let expires = value
        .get("expires")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0);
    Some(ImportedCookie {
        name,
        value: value
            .get("value")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        domain,
        path: value
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("/")
            .to_string(),
        secure: value.get("secure").and_then(|v| v.as_bool()).unwrap_or(false),
        http_only: value
            .get("httpOnly")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        same_site: map_same_site(
            value
                .get("sameSite")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
        ),
        expires,
    })
}

/* -------------------------------------------------------------------------- */
/* Minimal HTTP client for the local DevTools endpoint                        */
/* -------------------------------------------------------------------------- */

fn decode_chunked(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    loop {
        let Some((size_line, after)) = rest.split_once("\r\n") else {
            break;
        };
        let size = usize::from_str_radix(size_line.trim().split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let bytes = after.as_bytes();
        if bytes.len() < size {
            break;
        }
        out.push_str(&String::from_utf8_lossy(&bytes[..size]));
        rest = after.get(size + 2..).unwrap_or("");
    }
    out
}

fn http_get(port: u16, path: &str) -> Option<String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(1500)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 8 * 1024 * 1024 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head.lines().next()?;
    if !status.contains(" 200") {
        return None;
    }
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        Some(decode_chunked(body))
    } else {
        Some(body.to_string())
    }
}

fn http_json(port: u16, path: &str) -> Option<Value> {
    let text = http_get(port, path)?;
    serde_json::from_str(&text).ok()
}

fn read_port_file(profile_dir: &Path) -> Option<u16> {
    let text = fs::read_to_string(profile_dir.join("DevToolsActivePort")).ok()?;
    let first = text.lines().next()?.trim();
    let port = first.parse::<u16>().ok()?;
    if port > 0 {
        Some(port)
    } else {
        None
    }
}

/* -------------------------------------------------------------------------- */
/* Minimal CDP client over a WebSocket                                        */
/* -------------------------------------------------------------------------- */

fn cdp_call(ws_url: &str, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
    let (mut ws, _response) = connect(ws_url).map_err(|e| format!("CDP connect failed: {e}"))?;
    match ws.get_mut() {
        MaybeTlsStream::Plain(tcp) => {
            let _ = tcp.set_read_timeout(Some(timeout + Duration::from_secs(2)));
            let _ = tcp.set_write_timeout(Some(timeout));
        }
        #[allow(unreachable_patterns)]
        _ => {}
    }
    let payload = json!({ "id": 1, "method": method, "params": params }).to_string();
    ws.send(Message::Text(payload.into()))
        .map_err(|e| format!("CDP send failed: {e}"))?;
    let deadline = Instant::now() + timeout + Duration::from_secs(2);
    loop {
        if Instant::now() > deadline {
            return Err(format!("CDP {method} timed out"));
        }
        let message = ws.read().map_err(|e| format!("CDP read failed: {e}"))?;
        let text = match message {
            Message::Text(text) => text.to_string(),
            Message::Binary(bytes) => String::from_utf8_lossy(&bytes).to_string(),
            Message::Close(_) => return Err("CDP socket closed".into()),
            _ => continue,
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if value.get("id").and_then(|v| v.as_i64()) == Some(1) {
            if let Some(error) = value.get("error") {
                let message = error
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown error");
                return Err(format!("CDP error: {message}"));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

fn extract_cookies(page_ws: &str, port: u16) -> Vec<ImportedCookie> {
    if let Ok(result) = cdp_call(page_ws, "Network.getAllCookies", json!({}), CDP_TIMEOUT) {
        if let Some(items) = result.get("cookies").and_then(|v| v.as_array()) {
            return items.iter().filter_map(convert_cookie).collect();
        }
    }
    log("[browser-login] Network.getAllCookies failed, trying Storage.getCookies");
    let Some(version) = http_json(port, "/json/version") else {
        return Vec::new();
    };
    let Some(ws) = version.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
        return Vec::new();
    };
    match cdp_call(ws, "Storage.getCookies", json!({}), CDP_TIMEOUT) {
        Ok(result) => result
            .get("cookies")
            .and_then(|v| v.as_array())
            .map(|items| items.iter().filter_map(convert_cookie).collect())
            .unwrap_or_default(),
        Err(err) => {
            log(&format!("[browser-login] Storage.getCookies failed: {err}"));
            Vec::new()
        }
    }
}

enum Extraction {
    Success(BrowserLoginResult),
    AuthError,
    Retry,
}

fn extract_session(ws_url: &str, port: u16, target_url: &str) -> Extraction {
    let expression = r#"(() => {
      let token = '';
      let uid = '';
      try { token = localStorage.getItem('ya_token') || ''; } catch (e) {}
      try { uid = localStorage.getItem('ya_uid') || ''; } catch (e) {}
      return JSON.stringify({ href: String(location.href), token, uid });
    })()"#;
    let result = match cdp_call(
        ws_url,
        "Runtime.evaluate",
        json!({ "expression": expression, "returnByValue": true }),
        CDP_TIMEOUT,
    ) {
        Ok(result) => result,
        Err(err) => {
            log(&format!("[browser-login] evaluate failed: {err}"));
            return Extraction::Retry;
        }
    };
    let raw = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let info: Value = serde_json::from_str(raw).unwrap_or_else(|_| json!({}));
    let href_raw = info
        .get("href")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(target_url);
    let href_url = Url::parse(href_raw).ok();
    let token = info
        .get("token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            href_url.as_ref().and_then(|u| {
                u.query_pairs()
                    .find(|(k, _)| k == "yatoken")
                    .map(|(_, v)| v.into_owned())
            })
        })
        .unwrap_or_default();
    let status = href_url.as_ref().and_then(|u| {
        u.query_pairs()
            .find(|(k, _)| k == "status")
            .map(|(_, v)| v.into_owned())
    });
    if status.as_deref() == Some("error") {
        return Extraction::AuthError;
    }
    if token.is_empty() {
        return Extraction::Retry;
    }
    let cookies = extract_cookies(ws_url, port);
    let href = href_url
        .map(|u| u.to_string())
        .unwrap_or_else(|| target_url.to_string());
    Extraction::Success(BrowserLoginResult {
        token,
        uid: info
            .get("uid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        href,
        cookies,
    })
}

fn shutdown_browser(child: &mut Child, port: u16) {
    if port != 0 {
        if let Some(version) = http_json(port, "/json/version") {
            if let Some(ws) = version.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) {
                let _ = cdp_call(ws, "Browser.close", json!({}), Duration::from_secs(3));
            }
        }
    }
    thread::sleep(Duration::from_millis(1500));
    let _ = child.kill();
    let _ = child.wait();
}

fn run(
    authorize_url: String,
    browser: BrowserInfo,
    profile_dir: PathBuf,
    proxy: EventLoopProxy<UserEvent>,
    cancel: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
) {
    macro_rules! emit {
        ($event:expr) => {
            let _ = proxy.send_event(UserEvent::BrowserLogin($event));
        };
    }
    macro_rules! fail {
        ($child:expr, $port:expr, $code:expr, $message:expr) => {{
            log(&format!("[browser-login] failed: {} {}", $code, $message));
            let _ = proxy.send_event(UserEvent::BrowserLogin(BrowserLoginEvent::Error {
                code: $code,
                message: $message.to_string(),
            }));
            shutdown_browser(&mut $child, $port);
            active.store(false, Ordering::SeqCst);
            return;
        }};
    }

    if let Err(err) = fs::create_dir_all(&profile_dir) {
        log(&format!("[browser-login] cannot create profile dir: {err}"));
    }
    let _ = proxy.send_event(UserEvent::BrowserLogin(BrowserLoginEvent::Phase {
        phase: "opening",
        message: format!("Открываем {}…", browser.name),
    }));

    let args = [
        "--remote-debugging-port=0".to_string(),
        format!("--user-data-dir={}", profile_dir.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-session-crashed-bubble".into(),
        "--hide-crash-restore-bubble".into(),
        "--disable-features=Translate".into(),
        "--new-window".into(),
        authorize_url,
    ];
    let spawned = Command::new(&browser.path)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(err) => {
            let message = format!("Не удалось запустить {}: {err}", browser.name);
            log(&format!("[browser-login] {message}"));
            let _ = proxy.send_event(UserEvent::BrowserLogin(BrowserLoginEvent::Error {
                code: "launch-failed",
                message,
            }));
            active.store(false, Ordering::SeqCst);
            return;
        }
    };

    // Wait for the DevTools port file and a live HTTP endpoint.
    let port_deadline = Instant::now() + PORT_FILE_TIMEOUT;
    let port: u16 = loop {
        if cancel.load(Ordering::SeqCst) {
            fail!(child, 0, "cancelled", "Вход через браузер отменён.");
        }
        if let Ok(Some(_)) = child.try_wait() {
            fail!(
                child,
                0,
                "closed",
                "Окно браузера закрыто до завершения входа."
            );
        }
        if let Some(candidate) = read_port_file(&profile_dir) {
            if http_get(candidate, "/json/version").is_some() {
                break candidate;
            }
        }
        if Instant::now() > port_deadline {
            fail!(
                child,
                0,
                "cdp-unavailable",
                "Браузер не открыл локальный порт отладки: порт не появился за 25 секунд"
            );
        }
        thread::sleep(Duration::from_millis(250));
    };
    log(&format!("[browser-login] CDP port {port}"));
    let _ = proxy.send_event(UserEvent::BrowserLogin(BrowserLoginEvent::Phase {
        phase: "awaiting",
        message: format!("Войдите в аккаунт в окне {}", browser.name),
    }));

    let overall_deadline = Instant::now() + DEFAULT_TIMEOUT;
    loop {
        if cancel.load(Ordering::SeqCst) {
            fail!(child, port, "cancelled", "Вход через браузер отменён.");
        }
        if let Ok(Some(_)) = child.try_wait() {
            fail!(
                child,
                port,
                "closed",
                "Окно браузера закрыто до завершения входа."
            );
        }
        if Instant::now() > overall_deadline {
            fail!(
                child,
                port,
                "timeout",
                "Вход через браузер не завершён за отведённое время. Попробуйте ещё раз."
            );
        }
        let hit = http_json(port, "/json/list")
            .and_then(|value| value.as_array().cloned())
            .and_then(|items| {
                items
                    .into_iter()
                    .find(|target| {
                        target.get("type").and_then(|v| v.as_str()) == Some("page")
                            && is_return_url(
                                target.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                            )
                    })
            });
        if let Some(target) = hit {
            let target_url = target
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            log(&format!(
                "[browser-login] return target found: {}",
                crate::win::truncate(&target_url, 120)
            ));
            let ws_url = target
                .get("webSocketDebuggerUrl")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !ws_url.is_empty() {
                match extract_session(&ws_url, port, &target_url) {
                    Extraction::Success(result) => {
                        log(&format!(
                            "[browser-login] session extracted, cookies: {}",
                            result.cookies.len()
                        ));
                        emit!(BrowserLoginEvent::Phase {
                            phase: "processing",
                            message: "Переносим сессию в приложение…".into(),
                        });
                        let _ = proxy.send_event(UserEvent::BrowserLogin(
                            BrowserLoginEvent::Success(result),
                        ));
                        shutdown_browser(&mut child, port);
                        active.store(false, Ordering::SeqCst);
                        return;
                    }
                    Extraction::AuthError => {
                        fail!(
                            child,
                            port,
                            "auth-error",
                            "МТС ID сообщил об ошибке авторизации. Попробуйте войти ещё раз."
                        );
                    }
                    Extraction::Retry => {}
                }
            }
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// Launch the background browser-login thread. Returns a handle that can be
/// used to cancel the flow; only the browser process spawned here is ever
/// terminated.
pub fn start_browser_login(
    authorize_url: String,
    browser: BrowserInfo,
    profile_dir: PathBuf,
    proxy: EventLoopProxy<UserEvent>,
) -> BrowserLoginHandle {
    let cancel = Arc::new(AtomicBool::new(false));
    let active = Arc::new(AtomicBool::new(true));
    let handle = BrowserLoginHandle {
        cancel: cancel.clone(),
        active: active.clone(),
    };
    thread::Builder::new()
        .name("mts-browser-login".into())
        .spawn(move || run(authorize_url, browser, profile_dir, proxy, cancel, active))
        .ok();
    handle
}
