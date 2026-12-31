//! Authentication state and the same-origin JS bridge to the MTS auth API.
//!
//! The page script (`site_script.js`) exposes `window.__mtsAuth` which runs
//! `fetch()` calls from inside the `music.mts.ru` origin (so the session
//! cookies are sent by the browser). This module keeps the high-level state
//! machine: refresh (with silent throttle), login probing, authorize URL
//! requests and logout.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::core::Interface;
use wry::WebViewExtWindows;

use crate::win::{is_site_url, SITE_URL};

pub const SILENT_REFRESH_THROTTLE: Duration = Duration::from_millis(4000);
pub const AUTH_REQUEST_TIMEOUT: Duration = Duration::from_millis(8000);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct User {
    pub name: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub guid: String,
}

impl Default for User {
    fn default() -> Self {
        Self {
            name: "Аккаунт".into(),
            phone: String::new(),
            email: String::new(),
            guid: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct AuthState {
    pub status: String,
    pub user: Option<User>,
}

impl Default for AuthState {
    fn default() -> Self {
        Self {
            status: "checking".into(),
            user: None,
        }
    }
}

impl AuthState {
    pub fn logged_in(&self) -> bool {
        self.status == "loggedIn"
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LoginPhase {
    pub phase: String,
    pub message: String,
}

impl LoginPhase {
    pub fn idle() -> Self {
        Self {
            phase: "idle".into(),
            message: String::new(),
        }
    }
    pub fn new(phase: &str, message: &str) -> Self {
        Self {
            phase: phase.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub reachable: bool,
    pub authorized: bool,
    pub user: Option<User>,
}

fn parse_user(value: &Value) -> Option<User> {
    let obj = value.as_object()?;
    let name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let name = if name.is_empty() {
        "Аккаунт".into()
    } else {
        name
    };
    Some(User {
        name,
        phone: obj
            .get("phone")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        email: obj
            .get("email")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        guid: obj
            .get("guid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

/// Parse the `result` object of a `kind: "probe"` reply from the page bridge.
pub fn parse_probe(payload: &Value) -> Option<ProbeResult> {
    let result = payload.get("result")?.as_object()?;
    let reachable = result.get("reachable").and_then(|v| v.as_bool()).unwrap_or(false);
    let authorized = result.get("authorized").and_then(|v| v.as_bool()).unwrap_or(false);
    let user = result.get("user").and_then(parse_user);
    Some(ProbeResult {
        reachable,
        authorized,
        user,
    })
}

/// 16 hex characters for the OAuth `state` parameter. Not used as a secret.
pub fn random_hex16() -> String {
    let mut hasher = RandomState::new().build_hasher();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    hasher.write_u64(nanos);
    hasher.write_u32(std::process::id());
    hasher.write_usize(&nanos as *const u64 as usize);
    format!("{:016x}", hasher.finish())
}

#[derive(Debug, Clone)]
pub enum AuthThen {
    /// Login window poll asked us to confirm the session.
    LoginProbe,
    /// Full refresh after a successful embedded login.
    LoginSuccess,
    /// Full refresh after importing a session captured from a real browser.
    BrowserApply { token: String, uid: String },
    /// Pre-check before opening the login window.
    StartLogin,
    /// Pre-check before opening the external browser login.
    StartBrowserLogin,
    /// Complete the local logout once the server call finished or failed.
    EndLogout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizePurpose {
    Login,
    BrowserLogin,
}

pub struct InflightProbe {
    pub req_id: u32,
    pub silent: bool,
    pub then: Vec<AuthThen>,
    pub deadline: Instant,
}

pub struct InflightAuthorize {
    pub req_id: u32,
    pub purpose: AuthorizePurpose,
    pub deadline: Instant,
}

pub struct InflightLogout {
    pub req_id: u32,
    pub deadline: Instant,
}

pub struct AuthRuntime {
    pub state: AuthState,
    pub last_probe_at: Option<Instant>,
    pub inflight: Option<InflightProbe>,
    pub authorize: Option<InflightAuthorize>,
    pub logout: Option<InflightLogout>,
    pub logout_busy: bool,
    pub bootstrapped: bool,
    pub req_seq: u32,
}

impl Default for AuthRuntime {
    fn default() -> Self {
        Self {
            state: AuthState::default(),
            last_probe_at: None,
            inflight: None,
            authorize: None,
            logout: None,
            logout_busy: false,
            bootstrapped: false,
            req_seq: 0,
        }
    }
}

impl AuthRuntime {
    pub fn next_req(&mut self) -> u32 {
        self.req_seq = self.req_seq.wrapping_add(1).max(1);
        self.req_seq
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let mut best: Option<Instant> = None;
        let mut consider = |d: Instant| {
            best = Some(match best {
                Some(b) if b <= d => b,
                _ => d,
            });
        };
        if let Some(p) = &self.inflight {
            consider(p.deadline);
        }
        if let Some(a) = &self.authorize {
            consider(a.deadline);
        }
        if let Some(l) = &self.logout {
            consider(l.deadline);
        }
        best
    }
}

impl crate::App {
    pub fn site_bridge_ready(&self) -> bool {
        let url = self.site_wv.url().unwrap_or_default();
        is_site_url(&url) && self.site_error.is_none()
    }

    pub fn eval_site(&self, js: &str) {
        if let Err(err) = self.site_wv.evaluate_script(js) {
            crate::log(&format!("[site] evaluate_script failed: {err}"));
        }
    }

    pub fn publish_auth(&mut self) {
        let state = self.auth.state.clone();
        self.send_shell("shell:auth", &state);
        self.sync_tray();
    }

    pub fn set_auth_state(&mut self, next: AuthState) {
        if next == self.auth.state {
            return;
        }
        self.auth.state = next;
        self.publish_auth();
    }

    fn note_auth_deadline(&mut self) {
        if let Some(deadline) = self.auth.next_deadline() {
            let delay = deadline.saturating_duration_since(Instant::now());
            self.schedule_timer(crate::TimerKey::AuthSweep, delay);
        }
    }

    /// Start (or join) an auth probe. `silent` keeps the current chip state
    /// and is throttled to one request per 4 seconds.
    pub fn auth_refresh(&mut self, silent: bool, then: Option<AuthThen>) {
        if let Some(inflight) = &mut self.auth.inflight {
            if let Some(then) = then {
                inflight.then.push(then);
            }
            return;
        }
        if silent {
            if let Some(at) = self.auth.last_probe_at {
                if at.elapsed() < SILENT_REFRESH_THROTTLE {
                    if let Some(then) = then {
                        self.run_auth_then(then);
                    }
                    return;
                }
            }
        }
        if !silent && self.auth.state.status != "loggedIn" && self.auth.state.status != "checking" {
            self.set_auth_state(AuthState {
                status: "checking".into(),
                user: None,
            });
        } else if !silent && self.auth.state.status == "checking" {
            // Already in the checking state; nothing to publish.
        }
        if !self.site_bridge_ready() {
            // The page bridge is unavailable (error page or still starting):
            // behave as if the API was unreachable.
            if !silent || self.auth.state.status == "checking" {
                if self.auth.state.status == "checking" {
                    self.set_auth_state(AuthState {
                        status: "loggedOut".into(),
                        user: None,
                    });
                }
            }
            if let Some(then) = then {
                self.run_auth_then(then);
            }
            return;
        }
        let req_id = self.auth.next_req();
        crate::log(&format!("[auth] probe #{req_id} (silent={silent})"));
        self.auth.last_probe_at = Some(Instant::now());
        self.auth.inflight = Some(InflightProbe {
            req_id,
            silent,
            then: then.into_iter().collect(),
            deadline: Instant::now() + AUTH_REQUEST_TIMEOUT,
        });
        self.eval_site(&format!(
            "window.__mtsAuth && window.__mtsAuth.probe({req_id})"
        ));
        self.note_auth_deadline();
    }

    fn run_auth_then(&mut self, then: AuthThen) {
        match then {
            AuthThen::LoginProbe => {
                if self.auth.state.logged_in() {
                    self.login_probe_succeeded();
                } else {
                    self.schedule_login_poll();
                }
            }
            AuthThen::LoginSuccess => {
                let logged = self.auth.state.logged_in();
                self.set_login_phase("idle", "");
                if logged {
                    self.reload_site_after_auth();
                }
                self.show_main_window();
                self.sync_tray();
            }
            AuthThen::BrowserApply { token, uid } => {
                let logged = self.auth.state.logged_in();
                crate::log(&format!(
                    "[browser-login] session applied, loggedIn={logged} (token {})",
                    if token.is_empty() { "missing" } else { "present" }
                ));
                let _ = uid;
                self.reload_site_after_auth();
                self.set_login_phase(if logged { "success" } else { "idle" }, "");
                self.show_main_window();
                self.sync_tray();
            }
            AuthThen::StartLogin => {
                if self.auth.state.logged_in() {
                    self.show_main_window();
                } else {
                    self.request_authorize(AuthorizePurpose::Login);
                }
            }
            AuthThen::StartBrowserLogin => {
                if self.auth.state.logged_in() {
                    self.show_main_window();
                } else {
                    self.request_authorize(AuthorizePurpose::BrowserLogin);
                }
            }
            AuthThen::EndLogout => {
                self.finish_logout();
            }
        }
    }

    /// Called from site IPC when a `kind: "auth"` reply arrives.
    pub fn on_auth_reply(&mut self, payload: &Value) {
        let Some(req_id) = payload.get("reqId").and_then(|v| v.as_u64()).map(|v| v as u32) else {
            return;
        };
        let kind = payload.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "probe" => {
                let Some(inflight) = self.auth.inflight.take() else {
                    return;
                };
                if inflight.req_id != req_id {
                    // A stale reply; put the current inflight back.
                    self.auth.inflight = Some(inflight);
                    return;
                }
                let result = parse_probe(payload);
                self.finish_probe(inflight, result);
            }
            "authorize" => {
                let Some(inflight) = &self.auth.authorize else {
                    return;
                };
                if inflight.req_id != req_id {
                    return;
                }
                let purpose = inflight.purpose;
                self.auth.authorize = None;
                let ok = payload.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                let url = payload.get("url").and_then(|v| v.as_str()).unwrap_or("");
                if ok && url.starts_with("https://") {
                    self.finish_authorize(purpose, Ok(url.to_string()));
                } else {
                    let err = payload
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("auth_settings: web_sso_authorize_uri is missing")
                        .to_string();
                    self.finish_authorize(purpose, Err(err));
                }
            }
            "logout" => {
                if self
                    .auth
                    .logout
                    .as_ref()
                    .map(|l| l.req_id == req_id)
                    .unwrap_or(false)
                {
                    self.auth.logout = None;
                    self.run_auth_then(AuthThen::EndLogout);
                }
            }
            _ => {}
        }
    }

    /// Runs when the auth sweep timer fires: expire timed-out requests.
    pub fn auth_sweep(&mut self) {
        let now = Instant::now();
        if self
            .auth
            .inflight
            .as_ref()
            .map(|p| p.deadline <= now)
            .unwrap_or(false)
        {
            if let Some(inflight) = self.auth.inflight.take() {
                crate::log("[auth] probe timed out");
                self.finish_probe(inflight, None);
            }
        }
        if self
            .auth
            .authorize
            .as_ref()
            .map(|a| a.deadline <= now)
            .unwrap_or(false)
        {
            if let Some(inflight) = self.auth.authorize.take() {
                crate::log("[auth] authorize request timed out");
                self.finish_authorize(
                    inflight.purpose,
                    Err("Превышено время ожидания ответа сервера".into()),
                );
            }
        }
        if self
            .auth
            .logout
            .as_ref()
            .map(|l| l.deadline <= now)
            .unwrap_or(false)
        {
            if let Some(inflight) = self.auth.logout.take() {
                crate::log(&format!(
                    "[auth] logout request #{} timed out",
                    inflight.req_id
                ));
                self.run_auth_then(AuthThen::EndLogout);
            }
        }
        if self.auth.next_deadline().is_some() {
            self.note_auth_deadline();
        }
    }

    fn finish_probe(&mut self, inflight: InflightProbe, result: Option<ProbeResult>) {
        let mut next = self.auth.state.clone();
        match result {
            None => {
                // Timeout: treat as a network problem.
                if next.status == "checking" {
                    next = AuthState {
                        status: "loggedOut".into(),
                        user: None,
                    };
                }
            }
            Some(probe) => {
                if !probe.reachable {
                    if next.status == "checking" {
                        next = AuthState {
                            status: "loggedOut".into(),
                            user: None,
                        };
                    }
                } else if !probe.authorized {
                    next = AuthState {
                        status: "loggedOut".into(),
                        user: None,
                    };
                } else {
                    next = AuthState {
                        status: "loggedIn".into(),
                        user: Some(probe.user.unwrap_or_default()),
                    };
                }
            }
        }
        crate::log(&format!(
            "[auth] state {} -> {} (silent={})",
            self.auth.state.status, next.status, inflight.silent
        ));
        self.set_auth_state(next);
        for then in inflight.then {
            self.run_auth_then(then);
        }
    }

    /// Request the official MTS ID authorize URL through the page bridge.
    pub fn request_authorize(&mut self, purpose: AuthorizePurpose) {
        if self.auth.authorize.is_some() {
            return;
        }
        let reference = {
            let url = self.site_wv.url().unwrap_or_default();
            if is_site_url(&url) {
                url
            } else {
                SITE_URL.to_string()
            }
        };
        let state_value = random_hex16();
        let req_id = self.auth.next_req();
        self.auth.authorize = Some(InflightAuthorize {
            req_id,
            purpose,
            deadline: Instant::now() + AUTH_REQUEST_TIMEOUT,
        });
        if self.site_bridge_ready() {
            self.eval_site(&format!(
                "window.__mtsAuth && window.__mtsAuth.authorize({req_id}, {}, {})",
                js_string(&reference),
                js_string(&state_value)
            ));
        }
        // The sweep timer also covers the case where the bridge is missing.
        self.note_auth_deadline();
    }

    fn finish_authorize(&mut self, purpose: AuthorizePurpose, result: Result<String, String>) {
        match purpose {
            AuthorizePurpose::Login => match result {
                Ok(url) => self.request_open_login(url),
                Err(err) => {
                    crate::log(&format!("[login] authorize URL failed: {err}"));
                    self.start_login_fallback(&err);
                }
            },
            AuthorizePurpose::BrowserLogin => match result {
                Ok(url) => self.launch_browser_login(url),
                Err(err) => {
                    crate::log(&format!("[browser-login] authorize URL failed: {err}"));
                    self.set_login_phase("idle", "");
                    let detail = format!(
                        "Проверьте подключение к интернету и попробуйте ещё раз.\n\n{err}"
                    );
                    crate::win::message_box(
                        self.main_hwnd,
                        "Вход через браузер",
                        &format!(
                            "Не удалось получить ссылку на страницу входа МТС ID\n\n{detail}"
                        ),
                        true,
                    );
                }
            },
        }
    }

    /// «Выйти из аккаунта»: server logout (best effort) + local cleanup.
    pub fn do_logout(&mut self) {
        if self.auth.logout_busy {
            return;
        }
        self.auth.logout_busy = true;
        self.close_login_flow();
        self.cancel_browser_login();
        self.reset_media_state();

        if !self.site_bridge_ready() {
            self.run_auth_then(AuthThen::EndLogout);
            return;
        }
        let req_id = self.auth.next_req();
        self.auth.logout = Some(InflightLogout {
            req_id,
            deadline: Instant::now() + AUTH_REQUEST_TIMEOUT,
        });
        self.eval_site(&format!(
            "window.__mtsAuth && window.__mtsAuth.logout({req_id})"
        ));
        self.note_auth_deadline();
    }

    fn finish_logout(&mut self) {
        // Wipe the WebView2 cookies natively, in addition to the page's own
        // localStorage / cache / service-worker cleanup.
        let raw = self.site_wv.webview().clone();
        if let Ok(webview) = raw.cast::<ICoreWebView2_2>() {
            match unsafe { webview.CookieManager() } {
                Ok(manager) => {
                    if let Err(err) = unsafe { manager.DeleteAllCookies() } {
                        crate::log(&format!("[auth] DeleteAllCookies failed: {err}"));
                    }
                }
                Err(err) => crate::log(&format!("[auth] CookieManager unavailable: {err}")),
            }
        }
        self.eval_site(
            "(function(){try{localStorage.clear();sessionStorage.clear();}catch(e){}try{if(window.caches&&caches.keys){caches.keys().then(function(k){k.forEach(function(n){caches.delete(n);});});}}catch(e){}})()",
        );
        self.auth.last_probe_at = None;
        self.auth.bootstrapped = true;
        self.set_auth_state(AuthState {
            status: "loggedOut".into(),
            user: None,
        });
        self.set_login_phase("idle", "");
        self.reload_site_home();
        self.auth.logout_busy = false;
        self.sync_tray();
    }
}

/// JSON string literal for embedding in JS source (serde_json output is valid JS).
pub fn js_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
}

#[allow(dead_code)]
pub fn auth_headers_json() -> Value {
    json!({
        "Accept": "application/json",
        "X-Music-Client": "web",
        "X-Yandex-Music-Client": "MTSMusicWebPremium/2.29.2-hotfix-21645395"
    })
}
