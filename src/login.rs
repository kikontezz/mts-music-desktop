//! Embedded MTS ID login window and the browser-login hand-off.
//!
//! «Вход через сайт» opens the official MTS ID page (`login.mts.ru`) in a
//! separate tao window whose WebView2 shares the environment (cookies /
//! localStorage) with the embedded site. Credentials are only ever entered on
//! the official page and are never seen by the app.

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::dpi::LogicalSize;
use tao::event_loop::EventLoopWindowTarget;
use tao::window::{Icon, Window, WindowBuilder, WindowId};
use url::Url;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{NavigationCompletedEventHandler, NavigationStartingEventHandler, ProcessFailedEventHandler};
use wry::cookie::SameSite;
use wry::http::Request;
use wry::{PageLoadEvent, WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows};

use crate::auth::{js_string, AuthThen, LoginPhase};
use crate::browser_login::{
    find_chromium_browser, start_browser_login, BrowserLoginEvent, BrowserLoginHandle,
    BrowserLoginResult,
};
use crate::win::{
    is_allowed_login_host, is_site_host, is_site_url, login_nav_policy, url_has_search_param,
    url_host, url_search_param, LoginNav, APP_TITLE, SITE_URL,
};
use crate::{app_mut, log, pages, TimerKey, UserEvent};

pub const POLL_INTERVAL: Duration = Duration::from_millis(700);
pub const RETURN_TIMEOUT: Duration = Duration::from_secs(30);
pub const CHALLENGE_GRACE: Duration = Duration::from_millis(700);
pub const CHALLENGE_POLL: Duration = Duration::from_millis(800);
pub const CHALLENGE_TIMEOUT_MS: u128 = 20_000;
pub const LOGIN_TITLE: &str = "Вход в МТС Музыка";

pub struct PendingHttp {
    pub code: u16,
    pub at: Instant,
    pub id: u32,
}

pub struct LoginState {
    pub window: Option<Window>,
    pub webview: Option<WebView>,
    pub window_id: Option<WindowId>,
    pub start_url: String,
    pub current_url: String,
    pub returned: bool,
    pub finished: bool,
    pub showing_error: bool,
    pub polling: bool,
    pub poll_started_at: Option<Instant>,
    pub poll_token: u32,
    pub pending_http: Option<PendingHttp>,
    pub http_seq: u32,
}

impl LoginState {
    fn new(start_url: String) -> Self {
        Self {
            window: None,
            webview: None,
            window_id: None,
            start_url: start_url.clone(),
            current_url: start_url,
            returned: false,
            finished: false,
            showing_error: false,
            polling: false,
            poll_started_at: None,
            poll_token: 0,
            pending_http: None,
            http_seq: 0,
        }
    }
}

fn login_ipc_origin_ok(uri: &str) -> bool {
    if uri.starts_with("about:") || uri.starts_with("data:") || uri.starts_with("blob:") {
        return true;
    }
    match Url::parse(uri) {
        Ok(u) => match u.host_str() {
            Some(host) => is_allowed_login_host(host) || is_site_host(host),
            None => false,
        },
        Err(_) => false,
    }
}

fn token_inject_script(token: &str, uid: &str) -> String {
    let mut js = format!(
        "(function(){{try{{localStorage.setItem('ya_token', {});",
        js_string(token)
    );
    if !uid.is_empty() {
        js.push_str(&format!("localStorage.setItem('ya_uid', {});", js_string(uid)));
    }
    js.push_str("return true;}catch(e){return String(e&&e.message?e.message:e);}})()");
    js
}

fn is_http_code_title(title: &str) -> bool {
    let t = title.trim();
    if t.len() != 8 {
        return false;
    }
    let bytes = t.as_bytes();
    bytes[..5].eq_ignore_ascii_case(b"HTTP ") && bytes[5..].iter().all(|b| b.is_ascii_digit())
}

fn blocked_phrase(text_lower: &str) -> bool {
    if let Some(pos) = text_lower.find("доступ к сайту ") {
        let rest = &text_lower[pos + "доступ к сайту ".len()..];
        if let Some(end) = rest.find("запрещ") {
            return end > 0;
        }
    }
    false
}

fn text_is_blocked(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("guru meditation") || lower.contains("request id:") || blocked_phrase(&lower)
}

fn extract_ip(text: &str) -> String {
    let Some(pos) = text.find("IP:") else {
        return String::new();
    };
    let rest = &text[pos + 3..];
    let trimmed = rest.trim_start();
    let digits: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_hexdigit() || *c == '.' || *c == ':')
        .collect();
    digits.trim_end_matches(|c| c == '.' || c == ':').to_string()
}

impl crate::App {
    pub fn login_is_open(&self) -> bool {
        self.login
            .as_ref()
            .map(|l| l.window.is_some() && l.webview.is_some())
            .unwrap_or(false)
    }

    pub fn login_window_id(&self) -> Option<WindowId> {
        self.login.as_ref().and_then(|l| l.window_id)
    }

    pub fn set_login_phase(&mut self, phase: &str, message: &str) {
        self.login_phase = LoginPhase::new(phase, message);
        let phase_value = self.login_phase.clone();
        self.send_shell("shell:login-phase", &phase_value);
    }

    pub fn request_open_login(&mut self, url: String) {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return;
        }
        if self.login_is_open() {
            self.focus_login_window();
            return;
        }
        if let Err(err) = self.proxy.send_event(UserEvent::OpenLogin(url)) {
            log(&format!("[login] cannot post open event: {err:?}"));
        }
    }

    pub fn focus_login_window(&mut self) {
        let Some(login) = &self.login else { return; };
        if let Some(window) = &login.window {
            if window.is_minimized() {
                window.set_minimized(false);
            }
            window.set_visible(true);
            window.set_focus();
        }
        if let Some(webview) = &login.webview {
            let _ = webview.focus();
        }
    }

    /// Open the embedded login window (must run on the event loop thread).
    pub fn open_login_window(&mut self, target: &EventLoopWindowTarget<UserEvent>, start_url: String) {
        if self.login_is_open() {
            self.focus_login_window();
            return;
        }
        if !start_url.starts_with("http://") && !start_url.starts_with("https://") {
            return;
        }
        match Url::parse(&start_url) {
            Ok(u) => log(&format!(
                "[login] opening window for host={} path={}",
                u.host_str().unwrap_or(""),
                u.path()
            )),
            Err(_) => log("[login] opening window for unparsable URL"),
        }
        // Drop any stale state (for example a window that was just destroyed).
        self.login = Some(LoginState::new(start_url.clone()));

        let icon = Icon::from_rgba(crate::APP_ICON_64.to_vec(), 64, 64).ok();
        let builder = WindowBuilder::new()
            .with_title(LOGIN_TITLE)
            .with_inner_size(LogicalSize::new(520.0, 760.0))
            .with_min_inner_size(LogicalSize::new(420.0, 520.0))
            .with_resizable(true)
            .with_maximizable(false)
            .with_minimizable(false)
            .with_visible(false)
            .with_window_icon(icon);
        let window = match builder.build(target) {
            Ok(window) => window,
            Err(err) => {
                log(&format!("[login] cannot create window: {err}"));
                self.login = None;
                self.set_login_phase("error", "Не удалось открыть окно входа");
                self.set_login_phase("idle", "");
                crate::win::message_box(
                    self.main_hwnd,
                    "Вход в аккаунт",
                    "Не удалось открыть окно входа МТС ID. Попробуйте ещё раз.",
                    true,
                );
                return;
            }
        };
        crate::win::set_owner(&window, self.main_hwnd);
        let window_id = window.id();

        let app_weak = self.weak.clone();
        let rc_ipc = app_weak.clone();
        let rc_nav = app_weak.clone();
        let rc_new = app_weak.clone();
        let rc_load = app_weak.clone();

        let initial_size = window.inner_size();
        let initial_bounds = wry::Rect {
            position: tao::dpi::PhysicalPosition::new(0, 0).into(),
            size: tao::dpi::PhysicalSize::new(initial_size.width, initial_size.height).into(),
        };
        let result = WebViewBuilder::new()
            .with_environment(self.env.clone())
            .with_url(start_url.clone())
            .with_bounds(initial_bounds)
            .with_devtools(self.dev)
            .with_ipc_handler(move |request: Request<String>| {
                if !login_ipc_origin_ok(&request.uri().to_string()) {
                    return;
                }
                let body = request.body().clone();
                app_mut(&rc_ipc, |app| app.on_login_ipc(&body));
            })
            .with_navigation_handler(move |url: String| {
                match login_nav_policy(&url) {
                    LoginNav::Allow => {
                        app_mut(&rc_nav, |app| app.login_observe_url(&url));
                        true
                    }
                    LoginNav::External(target) => {
                        crate::win::open_external(&target);
                        false
                    }
                    LoginNav::Deny => false,
                }
            })
            .with_new_window_req_handler(move |url, _features| {
                if let Ok(u) = Url::parse(&url) {
                    if u.scheme() == "http" || u.scheme() == "https" {
                        let host = u.host_str().unwrap_or("").to_ascii_lowercase();
                        if host == crate::win::AUTH_HOST {
                            app_mut(&rc_new, |app| app.login_load_url(&url));
                        } else {
                            crate::win::open_external(&url);
                        }
                    }
                }
                wry::NewWindowResponse::Deny
            })
            .with_on_page_load_handler(move |event, _url| {
                if matches!(event, PageLoadEvent::Finished) {
                    app_mut(&rc_load, |app| app.login_page_loaded());
                }
            })
            .build_as_child(&window);

        let webview = match result {
            Ok(webview) => webview,
            Err(err) => {
                log(&format!("[login] cannot create webview: {err}"));
                drop(window);
                self.login = None;
                self.set_login_phase("error", "Не удалось открыть окно входа");
                self.set_login_phase("idle", "");
                crate::win::message_box(
                    self.main_hwnd,
                    "Вход в аккаунт",
                    "Не удалось открыть окно входа МТС ID. Попробуйте ещё раз.",
                    true,
                );
                return;
            }
        };

        // Raw WebView2 events: navigation completion (HTTP status / network
        // errors) and renderer failure.
        {
            let raw = webview.webview().clone();
            let rc_start = app_weak.clone();
            let start_handler = NavigationStartingEventHandler::create(Box::new(
                move |_sender, _args| {
                    app_mut(&rc_start, |app| app.on_login_navigation_started());
                    Ok(())
                },
            ));
            let rc_done = app_weak.clone();
            let done_handler = NavigationCompletedEventHandler::create(Box::new(move |_sender, args| {
                let Some(args) = args else { return Ok(()); };
                let (success, status, http) = crate::webview::navigation_completed_info(&args);
                if !success || http >= 400 {
                    log(&format!(
                        "[login] navigation completed: success={success} status={status:?} http={http}"
                    ));
                }
                app_mut(&rc_done, |app| {
                    app.on_login_navigation_completed(success, status, http)
                });
                Ok(())
            }));
            let rc_failed = app_weak.clone();
            let failed_handler = ProcessFailedEventHandler::create(Box::new(move |_sender, _args| {
                app_mut(&rc_failed, |app| app.on_login_process_failed());
                Ok(())
            }));
            unsafe {
                let mut token = 0i64;
                if let Err(err) = raw.add_NavigationStarting(&start_handler, &mut token) {
                    log(&format!("[login] add_NavigationStarting failed: {err}"));
                }
                let mut token = 0i64;
                if let Err(err) = raw.add_NavigationCompleted(&done_handler, &mut token) {
                    log(&format!("[login] add_NavigationCompleted failed: {err}"));
                }
                let mut token = 0i64;
                if let Err(err) = raw.add_ProcessFailed(&failed_handler, &mut token) {
                    log(&format!("[login] add_ProcessFailed failed: {err}"));
                }
            }
        }

        if let Some(login) = self.login.as_mut() {
            login.window = Some(window);
            login.webview = Some(webview);
            login.window_id = Some(window_id);
        }
        if let Some(login) = &self.login {
            if let Some(window) = &login.window {
                window.set_visible(true);
                window.set_focus();
            }
            if let Some(webview) = &login.webview {
                let _ = webview.focus();
            }
        }
        self.set_login_phase("opening", "");
    }

    pub fn login_load_url(&mut self, url: &str) {
        let Some(login) = self.login.as_mut() else { return; };
        if login.showing_error || login.finished {
            return;
        }
        if let Some(webview) = &login.webview {
            let _ = webview.load_url(url);
        }
    }

    fn login_observe_url(&mut self, url: &str) {
        let Some(login) = self.login.as_mut() else { return; };
        if login.showing_error || login.finished {
            return;
        }
        let Ok(u) = Url::parse(url) else { return; };
        if u.scheme() != "http" && u.scheme() != "https" {
            return;
        }
        login.current_url = url.to_string();
        let on_site = u.host_str().map(is_site_host).unwrap_or(false);
        if on_site && !login.returned {
            login.returned = true;
            self.set_login_phase("processing", "");
        }
    }

    /// A new main-frame navigation started in the login window. If it is the
    /// Qrator challenge's own reload after an HTTP error, the pending HTTP
    /// probe belongs to the replaced document and must not fire against the
    /// new one while it is still loading.
    pub fn on_login_navigation_started(&mut self) {
        let has_pending = self
            .login
            .as_ref()
            .map(|l| l.pending_http.is_some() && !l.showing_error && !l.finished)
            .unwrap_or(false);
        if has_pending {
            log("[login] new navigation started, clearing pending HTTP probe");
            self.clear_login_http_error();
        }
    }

    pub fn login_page_loaded(&mut self) {
        let should_poll = match &self.login {
            Some(login) => login.returned && !login.finished && !login.showing_error,
            None => false,
        };
        if should_poll {
            self.start_login_polling();
        }
    }

    pub fn on_login_navigation_completed(
        &mut self,
        success: bool,
        status: COREWEBVIEW2_WEB_ERROR_STATUS,
        http_status: i32,
    ) {
        let (open, showing_error, finished) = match &self.login {
            Some(login) => (login.webview.is_some(), login.showing_error, login.finished),
            None => return,
        };
        if !open || showing_error || finished {
            return;
        }
        // A navigation that ends with an HTTP error status still commits and
        // renders the response body: WebView2 reports IsSuccess=false with
        // WebErrorStatus UNKNOWN for such documents (for example Qrator's
        // HTTP 401 JS challenge). Handle HTTP statuses before generic errors.
        if http_status >= 400 {
            let code = http_status.clamp(0, 999) as u16;
            let id = {
                let login = self.login.as_mut().unwrap();
                login.http_seq = login.http_seq.wrapping_add(1);
                login.http_seq
            };
            if let Some(login) = self.login.as_mut() {
                login.pending_http = Some(PendingHttp {
                    code,
                    at: Instant::now(),
                    id,
                });
            }
            log(&format!("[login] HTTP {code} while loading login page"));
            self.schedule_timer(TimerKey::LoginHttpCheck, CHALLENGE_GRACE);
            return;
        }
        if !success {
            // ERR_ABORTED (a newer navigation replaced this one) is reported
            // as OPERATION_CANCELED or CONNECTION_ABORTED depending on the
            // WebView2 version; Qrator's challenge reloads trigger both.
            if status == COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
                || status == COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED
            {
                // A newer navigation superseded this one (ERR_ABORTED).
                self.clear_login_http_error();
                return;
            }
            log(&format!("[login] navigation failed: {:?}", status));
            let message = crate::win::describe_login_error(status);
            self.show_login_error("Не удалось открыть страницу входа", &message, "");
            return;
        }
        // HTTP < 400: a real page loaded.
        self.clear_login_http_error();
        let url = match &self.login {
            Some(login) => login
                .webview
                .as_ref()
                .and_then(|wv| wv.url().ok())
                .unwrap_or_default(),
            None => return,
        };
        if is_site_url(&url) {
            let first_return = match self.login.as_mut() {
                Some(login) => {
                    if !login.returned {
                        login.returned = true;
                        true
                    } else {
                        false
                    }
                }
                None => false,
            };
            if first_return {
                self.set_login_phase("processing", "");
            }
            self.start_login_polling();
        }
    }

    pub fn on_login_process_failed(&mut self) {
        let open = self
            .login
            .as_ref()
            .map(|l| l.webview.is_some() && !l.finished && !l.showing_error)
            .unwrap_or(false);
        if !open {
            return;
        }
        self.show_login_error(
            "Страница входа аварийно завершилась",
            "Перезапустите вход и попробуйте ещё раз.",
            "",
        );
    }

    fn clear_login_http_error(&mut self) {
        if let Some(login) = self.login.as_mut() {
            login.pending_http = None;
        }
        self.cancel_timer(TimerKey::LoginHttpCheck);
    }

    fn start_login_polling(&mut self) {
        let Some(login) = self.login.as_mut() else { return; };
        if login.polling || login.finished || login.showing_error {
            return;
        }
        login.polling = true;
        if login.poll_started_at.is_none() {
            login.poll_started_at = Some(Instant::now());
        }
        self.schedule_timer(TimerKey::LoginPoll, POLL_INTERVAL);
    }

    /// Resume the poll loop after an auth probe that did not confirm the login.
    pub fn schedule_login_poll(&mut self) {
        let Some(login) = self.login.as_mut() else { return; };
        if login.finished || login.showing_error {
            return;
        }
        login.polling = true;
        self.schedule_timer(TimerKey::LoginPoll, POLL_INTERVAL);
    }

    pub fn login_poll_timer(&mut self) {
        let (polling, finished, showing_error, started_at, token, webview) = match &mut self.login {
            Some(login) => {
                login.poll_token = login.poll_token.wrapping_add(1);
                (
                    login.polling,
                    login.finished,
                    login.showing_error,
                    login.poll_started_at,
                    login.poll_token,
                    login.webview.as_ref(),
                )
            }
            None => return,
        };
        if !polling || finished || showing_error {
            return;
        }
        if started_at.map(|t| t.elapsed() > RETURN_TIMEOUT).unwrap_or(false) {
            self.login_fail("Сервер МТС не подтвердил вход за отведённое время. Попробуйте войти ещё раз.");
            return;
        }
        let Some(webview) = webview else { return; };
        let js = format!(
            "(function(){{try{{var t='';try{{t=localStorage.getItem('ya_token')||'';}}catch(e){{}}window.ipc.postMessage(JSON.stringify({{type:'login-poll',token:{token},href:String(location.href),siteToken:t}}));}}catch(e){{}}}})()"
        );
        if let Err(err) = webview.evaluate_script(&js) {
            log(&format!("[login] poll evaluate failed: {err}"));
        }
        self.schedule_timer(TimerKey::LoginPoll, POLL_INTERVAL);
    }

    pub fn login_http_check_timer(&mut self) {
        let (pending, showing_error, finished, webview) = match &self.login {
            Some(login) => (
                login
                    .pending_http
                    .as_ref()
                    .map(|p| (p.id, p.code)),
                login.showing_error,
                login.finished,
                login.webview.as_ref(),
            ),
            None => return,
        };
        let Some((id, _code)) = pending else { return; };
        if showing_error || finished {
            return;
        }
        let Some(webview) = webview else { return; };
        let js = format!(
            r#"(function(){{try{{var title=document.title||'';var text=(document.body&&document.body.innerText)||'';var challenge=!!document.querySelector('script[src*="/__qrator/"]')||/^QRATOR$/i.test(title.trim());var c=document.getElementById('wrapper-captcha');var captcha=!!c&&getComputedStyle(c).display!=='none';var hasForm=Array.prototype.slice.call(document.querySelectorAll('input')).some(function(el){{return el.offsetWidth>0||el.offsetHeight>0;}});window.ipc.postMessage(JSON.stringify({{type:'login-http-info',requestId:{id},info:{{href:String(location.href),title:title,text:text.slice(0,1500),challenge:challenge,captcha:captcha,hasForm:hasForm}}}}));}}catch(e){{}}}})()"#
        );
        if let Err(err) = webview.evaluate_script(&js) {
            log(&format!("[login] http probe evaluate failed: {err}"));
        }
    }

    pub fn on_login_ipc(&mut self, message: &str) {
        let Ok(value) = serde_json::from_str::<Value>(message) else {
            return;
        };
        match value.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "login-poll" => self.on_login_poll_message(&value),
            "login-http-info" => self.on_login_http_info(&value),
            "login-action" => {
                let action = value
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                self.on_login_action(&action);
            }
            _ => {}
        }
    }

    fn on_login_poll_message(&mut self, value: &Value) {
        let (token_ok, finished, showing_error, polling) = match &self.login {
            Some(login) => (
                value.get("token").and_then(|v| v.as_u64()).unwrap_or(0)
                    == login.poll_token as u64,
                login.finished,
                login.showing_error,
                login.polling,
            ),
            None => return,
        };
        if !token_ok || finished || showing_error || !polling {
            return;
        }
        let href = value.get("href").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let site_token = value
            .get("siteToken")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if let Ok(u) = Url::parse(&href) {
            if u.scheme() == "http" || u.scheme() == "https" {
                if let Some(login) = self.login.as_mut() {
                    login.current_url = href.clone();
                }
            }
        }
        let host = url_host(&href);
        let on_site = is_site_host(&host) && (href.starts_with("http://") || href.starts_with("https://"));
        if on_site && url_search_param(&href, "status").as_deref() == Some("error") {
            self.login_fail("МТС ID сообщил об ошибке авторизации. Попробуйте войти ещё раз.");
            return;
        }
        let token_in_url =
            url_has_search_param(&href, "yatoken") || url_has_search_param(&href, "id_token");
        if on_site && !token_in_url && !site_token.is_empty() {
            if let Some(login) = self.login.as_mut() {
                login.polling = false;
            }
            self.cancel_timer(TimerKey::LoginPoll);
            self.auth_refresh(false, Some(AuthThen::LoginProbe));
        }
    }

    fn on_login_http_info(&mut self, value: &Value) {
        let request_id = value.get("requestId").and_then(|v| v.as_u64()).unwrap_or(0);
        let Some(login) = self.login.as_ref() else { return; };
        if login.showing_error || login.finished {
            return;
        }
        let Some(pending) = login.pending_http.as_ref() else { return; };
        if pending.id as u64 != request_id {
            return;
        }
        let code = pending.code;
        let elapsed_ms = pending.at.elapsed().as_millis();
        let info = value.get("info").cloned().unwrap_or(Value::Null);
        let href = info.get("href").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let title = info.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let text = info.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let challenge = info.get("challenge").and_then(|v| v.as_bool()).unwrap_or(false);
        let captcha = info.get("captcha").and_then(|v| v.as_bool()).unwrap_or(false);
        let has_form = info.get("hasForm").and_then(|v| v.as_bool()).unwrap_or(false);

        if !(href.starts_with("http://") || href.starts_with("https://")) {
            self.clear_login_http_error();
            return;
        }
        if challenge {
            if captcha {
                // The user may solve the captcha right in the page; no timeout.
                self.clear_login_http_error();
                if let Some(login) = self.login.as_mut() {
                    login.current_url = href;
                }
                self.set_login_phase("awaiting", "");
                return;
            }
            if elapsed_ms < CHALLENGE_TIMEOUT_MS {
                self.schedule_timer(TimerKey::LoginHttpCheck, CHALLENGE_POLL);
            } else {
                self.clear_login_http_error();
                let message = format!(
                    "Проверка браузера на стороне МТС ID не завершилась (HTTP {code}). Попробуйте ещё раз или подключитесь через другую сеть."
                );
                self.show_login_error("Не удалось открыть страницу входа", &message, &code.to_string());
            }
            return;
        }

        let blocked = text_is_blocked(&text) || is_http_code_title(&title);
        let qrator_error = blocked || title.trim().eq_ignore_ascii_case("QRATOR");

        // The challenge script can replace the document in place. If a real
        // page with a form is now shown, the check has passed.
        if !qrator_error && has_form {
            self.clear_login_http_error();
            if let Some(login) = self.login.as_mut() {
                login.current_url = href;
            }
            self.set_login_phase("awaiting", "");
            return;
        }

        let mut error_title = "Не удалось открыть страницу входа".to_string();
        let message;
        if text_is_blocked(&text) {
            let ip = extract_ip(&text);
            error_title = "МТС ID блокирует доступ с вашего IP-адреса".into();
            message = format!(
                "Защита МТС ID (Qrator) отклонила запрос на открытие страницы входа{} (HTTP {code}). Это ограничение на стороне МТС, а не приложения. Подключитесь к другой сети (например, через мобильный интернет или другую точку доступа) либо повторите попытку позже — блокировка обычно временная.",
                if ip.is_empty() {
                    String::new()
                } else {
                    format!(" с IP-адреса {ip}")
                }
            );
        } else if code == 403 {
            message = "Сервер МТС ID отклонил запрос (HTTP 403). Доступ к странице входа ограничен для вашей сети или IP-адреса. Попробуйте другую сеть или отключите VPN/прокси.".into();
        } else if code == 429 {
            error_title = "Слишком много запросов к МТС ID".into();
            message = "Слишком много запросов к МТС ID (HTTP 429). Подождите немного и попробуйте снова.".into();
        } else if code >= 500 {
            message = format!("Сервер МТС ID временно недоступен (HTTP {code}). Попробуйте ещё раз чуть позже.");
        } else if code == 401 {
            message = "Сервер МТС ID не принял запрос (HTTP 401). Обычно это происходит из-за ограничения доступа к странице входа для вашей сети или IP-адреса. Попробуйте другую сеть или повторите попытку позже.".into();
        } else {
            message = format!("Страница входа вернула ошибку HTTP {code}. Попробуйте ещё раз.");
        }
        self.clear_login_http_error();
        self.show_login_error(&error_title, &message, &code.to_string());
    }

    fn on_login_action(&mut self, action: &str) {
        match action {
            "browser" => {
                if self.login_is_open() {
                    self.begin_browser_login();
                }
            }
            "retry" => {
                let showing_error = self
                    .login
                    .as_ref()
                    .map(|l| l.showing_error && l.webview.is_some())
                    .unwrap_or(false);
                if showing_error {
                    self.login_retry();
                }
            }
            "close" => {
                if self.login_is_open() {
                    self.close_login_flow();
                }
            }
            _ => {}
        }
    }

    fn login_retry(&mut self) {
        self.cancel_timer(TimerKey::LoginPoll);
        self.cancel_timer(TimerKey::LoginHttpCheck);
        let start_url = match self.login.as_mut() {
            Some(login) => {
                login.showing_error = false;
                login.returned = false;
                login.finished = false;
                login.polling = false;
                login.poll_started_at = None;
                login.poll_token = 0;
                login.pending_http = None;
                login.current_url = login.start_url.clone();
                login.start_url.clone()
            }
            None => return,
        };
        self.set_login_phase("awaiting", "");
        if let Some(login) = self.login.as_ref() {
            if let Some(webview) = &login.webview {
                let _ = webview.load_url(&start_url);
            }
        }
    }

    fn login_fail(&mut self, message: &str) {
        self.show_login_error("Не удалось войти", message, "");
    }

    pub fn show_login_error(&mut self, title: &str, message: &str, code: &str) {
        let open = self
            .login
            .as_ref()
            .map(|l| l.webview.is_some())
            .unwrap_or(false);
        if !open {
            return;
        }
        log(&format!("[login] showing error page: {title} — {message} ({code})"));
        self.cancel_timer(TimerKey::LoginPoll);
        self.cancel_timer(TimerKey::LoginHttpCheck);
        if let Some(login) = self.login.as_mut() {
            login.showing_error = true;
            login.polling = false;
            login.pending_http = None;
        }
        self.set_login_phase("error", message);
        let html = pages::login_error_html(title, message, code);
        if let Some(login) = self.login.as_ref() {
            if let Some(webview) = &login.webview {
                if let Err(err) = webview.load_html(&html) {
                    log(&format!("[login] cannot load error page: {err}"));
                }
            }
        }
    }

    /// Close the login window (user action, logout or switching to browser
    /// login). Emits `cancelled` unless the flow already finished.
    pub fn close_login_flow(&mut self) {
        self.cancel_timer(TimerKey::LoginPoll);
        self.cancel_timer(TimerKey::LoginHttpCheck);
        self.cancel_timer(TimerKey::LoginFallback);
        let Some(mut login) = self.login.take() else {
            return;
        };
        // Drop the webview before its parent window.
        login.webview.take();
        login.window.take();
        if !login.finished {
            self.set_login_phase("cancelled", "");
        }
    }

    /// Called when a `LoginProbe` auth request confirmed the session.
    pub fn login_probe_succeeded(&mut self) {
        let Some(login) = self.login.as_mut() else { return; };
        if login.finished {
            return;
        }
        login.finished = true;
        login.polling = false;
        self.cancel_timer(TimerKey::LoginPoll);
        self.cancel_timer(TimerKey::LoginHttpCheck);
        self.set_login_phase("success", "");
        self.close_login_flow();
        self.auth_refresh(false, Some(AuthThen::LoginSuccess));
    }

    /* ---------------------------------------------------------------------- */
    /* Login start fallback (clicking the site's own «Войти» button)          */
    /* ---------------------------------------------------------------------- */

    pub fn start_login_fallback(&mut self, error: &str) {
        self.login_fallback_error = error.to_string();
        let script = r#"(function(){var visible=function(el){return !!(el&&(el.offsetWidth||el.offsetHeight||el.getClientRects().length));};var norm=function(s){return String(s||'').replace(/\s+/g,' ').trim().toLowerCase();};var c=Array.prototype.slice.call(document.querySelectorAll('button, a, [role="button"]')).filter(visible);var t=c.filter(function(el){return norm(el.textContent)==='войти'||norm(el.getAttribute('aria-label'))==='войти';})[0];if(!t)return false;t.click();return true;})()"#;
        self.login_fallback_clicked = self.site_bridge_ready();
        if self.site_bridge_ready() {
            self.eval_site(script);
        }
        self.schedule_timer(TimerKey::LoginFallback, Duration::from_millis(1500));
    }

    pub fn login_fallback_timer(&mut self) {
        if self.login_is_open() || self.auth.state.logged_in() {
            return;
        }
        if self.browser_login.as_ref().map(|h| h.is_active()).unwrap_or(false) {
            return;
        }
        self.set_login_phase("error", "Не удалось открыть страницу входа");
        self.set_login_phase("idle", "");
        let clicked = self.login_fallback_clicked;
        let error = self.login_fallback_error.clone();
        let mut text = String::from(
            "Не удалось открыть страницу входа МТС ID\n\n",
        );
        text.push_str(if clicked {
            "Сайт не предложил перейти на страницу входа. Обновите страницу (F5) и попробуйте снова."
        } else {
            "Проверьте подключение к интернету и попробуйте ещё раз."
        });
        if !error.is_empty() {
            text.push_str(&format!("\n\nТехническая информация: {error}"));
        }
        crate::win::message_box(self.main_hwnd, "Вход в аккаунт", &text, true);
    }

    /* ---------------------------------------------------------------------- */
    /* Embedded login entry point («Войти в аккаунт…»)                        */
    /* ---------------------------------------------------------------------- */

    pub fn begin_login(&mut self) {
        if self.browser_login.as_ref().map(|h| h.is_active()).unwrap_or(false) {
            return;
        }
        if self.login_is_open() {
            self.focus_login_window();
            return;
        }
        self.auth_refresh(true, Some(AuthThen::StartLogin));
    }

    /* ---------------------------------------------------------------------- */
    /* Browser login («Войти через браузер…»)                                 */
    /* ---------------------------------------------------------------------- */

    pub fn browser_login_active(&self) -> bool {
        self.browser_login
            .as_ref()
            .map(|h| h.is_active())
            .unwrap_or(false)
    }

    pub fn cancel_browser_login(&mut self) {
        if let Some(handle) = &self.browser_login {
            if handle.is_active() {
                handle.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    pub fn begin_browser_login(&mut self) {
        if self.browser_login_active() {
            return;
        }
        if find_chromium_browser().is_none() {
            self.set_login_phase("idle", "");
            crate::win::message_box(
                self.main_hwnd,
                "Вход через браузер",
                "Не найден браузер Chrome, Edge или другой Chromium-браузер\n\nУстановите Google Chrome или Microsoft Edge либо войдите во встроенном окне МТС ID.",
                true,
            );
            return;
        }
        self.auth_refresh(true, Some(AuthThen::StartBrowserLogin));
    }

    pub fn launch_browser_login(&mut self, authorize_url: String) {
        self.close_login_flow();
        let Some(browser) = find_chromium_browser() else {
            self.set_login_phase("idle", "");
            crate::win::message_box(
                self.main_hwnd,
                "Вход через браузер",
                "Не найден браузер Chrome, Edge или другой Chromium-браузер\n\nУстановите Google Chrome или Microsoft Edge либо войдите во встроенном окне МТС ID.",
                true,
            );
            return;
        };
        let profile_dir = self.data_dir.join("login-browser");
        let handle: BrowserLoginHandle = start_browser_login(
            authorize_url,
            browser,
            profile_dir,
            self.proxy.clone(),
        );
        self.browser_login = Some(handle);
    }

    pub fn on_browser_login_event(&mut self, event: BrowserLoginEvent) {
        match event {
            BrowserLoginEvent::Phase { phase, message } => {
                self.set_login_phase(phase, &message);
            }
            BrowserLoginEvent::Error { code, message } => {
                self.set_login_phase("idle", "");
                if code == "cancelled" {
                    return;
                }
                log(&format!("[browser-login] {code}: {message}"));
                if code != "closed" {
                    crate::win::message_box(
                        self.main_hwnd,
                        "Вход через браузер",
                        &format!("Не удалось завершить вход через браузер\n\n{message}"),
                        true,
                    );
                }
            }
            BrowserLoginEvent::Success(result) => {
                self.finish_browser_login(result);
            }
        }
    }

    fn import_session_cookies(&mut self, cookies: &[crate::browser_login::ImportedCookie]) -> usize {
        let mut applied = 0usize;
        for item in cookies {
            let host = item.domain.trim_start_matches('.').to_ascii_lowercase();
            if host.is_empty() || item.name.is_empty() {
                continue;
            }
            let mut cookie =
                wry::cookie::Cookie::new(item.name.clone(), item.value.clone());
            if !item.domain.is_empty() {
                cookie.set_domain(item.domain.clone());
            }
            cookie.set_path(if item.path.is_empty() {
                "/".to_string()
            } else {
                item.path.clone()
            });
            cookie.set_secure(item.secure);
            cookie.set_http_only(item.http_only);
            match item.same_site.as_str() {
                "strict" => cookie.set_same_site(SameSite::Strict),
                "lax" => cookie.set_same_site(SameSite::Lax),
                "no_restriction" => cookie.set_same_site(SameSite::None),
                _ => cookie.set_same_site(None),
            }
            if let Some(ts) = item.expires {
                if let Ok(dt) = wry::cookie::time::OffsetDateTime::from_unix_timestamp(ts as i64) {
                    cookie.set_expires(Some(dt));
                }
            }
            match self.site_wv.set_cookie(&cookie) {
                Ok(()) => applied += 1,
                Err(err) => log(&format!(
                    "[browser-login] cookie {} was not imported: {err}",
                    item.name
                )),
            }
        }
        applied
    }

    pub fn finish_browser_login(&mut self, result: BrowserLoginResult) {
        self.set_login_phase("processing", "Переносим сессию в приложение…");
        let applied = self.import_session_cookies(&result.cookies);
        log(&format!("[browser-login] imported {applied} cookies"));
        if result.token.is_empty() {
            self.set_login_phase("idle", "");
            return;
        }
        self.inject_site_token(&result.token, &result.uid);
    }

    /// Store `ya_token` on the music.mts.ru origin and confirm the session.
    pub fn inject_site_token(&mut self, token: &str, uid: &str) {
        if token.is_empty() {
            return;
        }
        let url = self.site_wv.url().unwrap_or_default();
        if !is_site_url(&url) || self.site_error.is_some() {
            self.pending_token_inject = Some((token.to_string(), uid.to_string()));
            let _ = self.site_wv.load_url(SITE_URL);
            return;
        }
        self.eval_site(&token_inject_script(token, uid));
        self.auth_refresh(
            false,
            Some(AuthThen::BrowserApply {
                token: token.to_string(),
                uid: uid.to_string(),
            }),
        );
    }

    /// Called when the site webview finished loading a music.mts.ru document.
    pub fn flush_pending_token_inject(&mut self) {
        let Some((token, uid)) = self.pending_token_inject.take() else {
            return;
        };
        log("[browser-login] injecting stored token after page load");
        self.eval_site(&token_inject_script(&token, &uid));
        self.auth_refresh(
            false,
            Some(AuthThen::BrowserApply {
                token: token.clone(),
                uid,
            }),
        );
    }

    pub fn reload_site_after_auth(&mut self) {
        let url = self.site_wv.url().unwrap_or_default();
        if self.site_error.is_some() || !is_site_url(&url) {
            let _ = self.site_wv.load_url(SITE_URL);
        } else {
            let _ = self.site_wv.reload();
        }
    }

    pub fn reload_site_home(&mut self) {
        let _ = self.site_wv.load_url(SITE_URL);
    }
}

#[allow(dead_code)]
fn _keep_imports() -> (Value, &'static str) {
    (json!({}), APP_TITLE)
}
