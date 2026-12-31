//! Main shell webview, embedded site webview and their navigation / zoom /
//! fullscreen / theme / keyboard handling.

use std::cell::RefCell;
use std::rc::Weak;

use serde::Serialize;
use serde_json::{json, Value};
use tao::dpi::{PhysicalPosition, PhysicalSize};
use tao::window::{Fullscreen, Window};
use url::Url;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    HistoryChangedEventHandler, NavigationCompletedEventHandler, NavigationStartingEventHandler,
    ProcessFailedEventHandler, SourceChangedEventHandler,
};
use windows::core::Interface;
use wry::http::Request;
use wry::{
    BackgroundThrottlingPolicy, NewWindowResponse, PermissionKind, PermissionResponse, Rect,
    WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows,
};

use crate::win::{
    describe_site_error, is_site_url, open_external, site_nav_policy, SiteNav, APP_VERSION,
    SITE_URL, TITLEBAR_HEIGHT, UNOFFICIAL_NOTICE,
};
use crate::{app_mut, log, pages, App, SiteError};

pub const SITE_BACKGROUND_DARK: (u8, u8, u8, u8) = (0, 0, 0, 255);
pub const SITE_BACKGROUND_LIGHT: (u8, u8, u8, u8) = (255, 255, 255, 255);

fn shell_bounds(width: i32, titlebar: i32) -> Rect {
    Rect {
        position: PhysicalPosition::new(0, 0).into(),
        size: PhysicalSize::new(width.max(0) as u32, titlebar.max(0) as u32).into(),
    }
}

fn site_bounds(width: i32, height: i32, top: i32) -> Rect {
    Rect {
        position: PhysicalPosition::new(0, top).into(),
        size: PhysicalSize::new(width.max(0) as u32, (height - top).max(0) as u32).into(),
    }
}

fn site_ipc_origin_ok(uri: &str) -> bool {
    if uri.starts_with("about:") || uri.starts_with("data:") || uri.starts_with("blob:") {
        return true;
    }
    is_site_url(uri)
}

fn theme_rgba(theme: &str) -> (u8, u8, u8, u8) {
    if theme == "light" {
        SITE_BACKGROUND_LIGHT
    } else {
        SITE_BACKGROUND_DARK
    }
}

fn trim_error_prefix(text: String) -> String {
    text.replace("COREWEBVIEW2_WEB_ERROR_STATUS_", "")
        .replace("WEB_ERROR_STATUS_", "")
}

/// Общий разбор NavigationCompleted для основного сайта и окна входа.
pub(crate) fn navigation_completed_info(
    args: &ICoreWebView2NavigationCompletedEventArgs,
) -> (bool, COREWEBVIEW2_WEB_ERROR_STATUS, i32) {
    unsafe {
        let mut success = windows::core::BOOL(0);
        let _ = args.IsSuccess(&mut success);
        let mut status = COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN;
        let _ = args.WebErrorStatus(&mut status);
        let http = args
            .cast::<ICoreWebView2NavigationCompletedEventArgs2>()
            .ok()
            .map(|args2| {
                let mut value = 0;
                let _ = args2.HttpStatusCode(&mut value);
                value
            })
            .unwrap_or(0);
        (success.as_bool(), status, http)
    }
}

fn shell_arg_bounds(inner: PhysicalSize<u32>, scale: f64) -> (Rect, Rect, i32) {
    let w = inner.width as i32;
    let h = inner.height as i32;
    let top = ((TITLEBAR_HEIGHT * scale).round() as i32).min(h.max(0));
    (shell_bounds(w, top), site_bounds(w, h, top), top)
}

/// Create the title bar webview inside the shared WebView2 environment.
/// Must be the first webview created: it owns the environment / data folder.
pub fn build_shell(
    window: &Window,
    app_weak: Weak<RefCell<App>>,
    data_dir: &std::path::Path,
    dev: bool,
    bounds: Rect,
) -> wry::Result<WebView> {
    let mut context = WebContext::new(Some(data_dir.to_path_buf()));
    let app_ipc = app_weak.clone();
    let webview = WebViewBuilder::new_with_web_context(&mut context)
        .with_html(pages::shell_html())
        .with_bounds(bounds)
        .with_background_color(SITE_BACKGROUND_DARK)
        .with_devtools(dev)
        .with_default_context_menus(false)
        .with_additional_browser_args(
            "--disable-features=HardwareMediaKeyHandling,msWebOOUI,msPdfOOUI,msSmartScreenProtection --autoplay-policy=no-user-gesture-required",
        )
        .with_navigation_handler(move |url: String| {
            if url == "about:blank" || url.starts_with("data:text/html") {
                return true;
            }
            // The shell must never navigate away; open real links externally.
            if url.starts_with("http://") || url.starts_with("https://") {
                open_external(&url);
            }
            false
        })
        .with_new_window_req_handler(move |url, _features| {
            if url.starts_with("http://") || url.starts_with("https://") {
                open_external(&url);
            }
            NewWindowResponse::Deny
        })
        .build_as_child(window)?;
    // wry's high-level IPC handler passes `WebMessageReceived.Source` to
    // `http::Request::builder().uri(...)`. For a page loaded via
    // NavigateToString WebView2 reports the source as "about:blank", which
    // http::Uri rejects, so wry silently drops every message. We therefore
    // attach the raw WebView2 event ourselves. The shell page talks directly
    // to `window.chrome.webview.postMessage` and only ever lives in this one
    // webview, so there is no origin to spoof.
    {
        let raw = webview.webview();
        let handler =
            webview2_com::WebMessageReceivedEventHandler::create(Box::new(move |_sender, args| {
                if let Some(args) = args {
                    let mut js = windows::core::PWSTR::null();
                    if unsafe { args.TryGetWebMessageAsString(&mut js) }.is_ok() {
                        let body = unsafe { crate::win::take_pwstr(js) };
                        app_mut(&app_ipc, |app| app.on_shell_ipc(&body));
                    }
                }
                Ok(())
            }));
        unsafe {
            let mut token = 0i64;
            if let Err(err) = raw.add_WebMessageReceived(&handler, &mut token) {
                log(&format!("[shell] add_WebMessageReceived failed: {err}"));
            }
        }
    }
    Ok(webview)
}

/// Create the embedded `music.mts.ru` webview in the shared environment.
pub fn build_site(
    window: &Window,
    app_weak: Weak<RefCell<App>>,
    env: &ICoreWebView2Environment,
    dev: bool,
    bounds: Rect,
    theme: &str,
) -> wry::Result<WebView> {
    let rc_ipc = app_weak.clone();
    let rc_nav = app_weak.clone();
    let rc_new = app_weak.clone();
    let init_script = format!(
        "{}\nwindow.__mtsDesktopDev = {};",
        crate::SITE_SCRIPT,
        if dev { "true" } else { "false" }
    );
    let webview = WebViewBuilder::new()
        .with_environment(env.clone())
        .with_url(SITE_URL)
        .with_bounds(bounds)
        .with_background_color(theme_rgba(theme))
        .with_devtools(dev)
        .with_background_throttling(BackgroundThrottlingPolicy::Disabled)
        .with_initialization_script(init_script)
        .with_permission_handler(|kind: PermissionKind| match kind {
            PermissionKind::PointerLock | PermissionKind::Autoplay => PermissionResponse::Allow,
            _ => PermissionResponse::Deny,
        })
        .with_ipc_handler(move |request: Request<String>| {
            if !site_ipc_origin_ok(&request.uri().to_string()) {
                return;
            }
            let body = request.body().clone();
            app_mut(&rc_ipc, |app| app.on_site_ipc(&body));
        })
        .with_navigation_handler(move |url: String| {
            match site_nav_policy(&url) {
                SiteNav::Allow => true,
                SiteNav::Deny => false,
                SiteNav::External(target) => {
                    open_external(&target);
                    false
                }
                SiteNav::Login(target) => {
                    app_mut(&rc_nav, |app| app.request_open_login(target));
                    false
                }
                SiteNav::Logout => {
                    app_mut(&rc_nav, App::do_logout);
                    false
                }
            }
        })
        .with_new_window_req_handler(move |url: String, _features| {
            if let Ok(u) = Url::parse(&url) {
                if u.scheme() == "http" || u.scheme() == "https" {
                    app_mut(&rc_new, |app| app.on_site_new_window(&url));
                }
            }
            NewWindowResponse::Deny
        })
        .build_as_child(window)?;

    // Raw WebView2 events (main frame).
    {
        let raw = webview.webview().clone();

        let rc_start = app_weak.clone();
        let start_handler = NavigationStartingEventHandler::create(Box::new(move |_sender, args| {
            if let Some(args) = args {
                let mut raw_uri = windows::core::PWSTR::null();
                let uri = if unsafe { args.Uri(&mut raw_uri) }.is_ok() {
                    unsafe { crate::win::take_pwstr(raw_uri) }
                } else {
                    String::new()
                };
                app_mut(&rc_start, |app| app.on_site_navigation_starting(&uri));
            }
            Ok(())
        }));
        let rc_source = app_weak.clone();
        let source_handler = SourceChangedEventHandler::create(Box::new(move |_sender, _args| {
            app_mut(&rc_source, App::publish_site_state);
            Ok(())
        }));
        let rc_history = app_weak.clone();
        let history_handler = HistoryChangedEventHandler::create(Box::new(move |_sender, _args| {
            app_mut(&rc_history, App::publish_site_state);
            Ok(())
        }));
        let rc_done = app_weak.clone();
        let done_handler = NavigationCompletedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else { return Ok(()); };
            let (success, status, http) = navigation_completed_info(&args);
            app_mut(&rc_done, |app| app.on_site_navigation_completed(success, status, http));
            Ok(())
        }));
        let rc_fail = app_weak.clone();
        let fail_handler = ProcessFailedEventHandler::create(Box::new(move |_sender, _args| {
            app_mut(&rc_fail, App::on_site_process_failed);
            Ok(())
        }));
        unsafe {
            let mut token = 0i64;
            if let Err(err) = raw.add_NavigationStarting(&start_handler, &mut token) {
                log(&format!("[site] add_NavigationStarting failed: {err}"));
            }
            let mut token = 0i64;
            if let Err(err) = raw.add_SourceChanged(&source_handler, &mut token) {
                log(&format!("[site] add_SourceChanged failed: {err}"));
            }
            let mut token = 0i64;
            if let Err(err) = raw.add_HistoryChanged(&history_handler, &mut token) {
                log(&format!("[site] add_HistoryChanged failed: {err}"));
            }
            let mut token = 0i64;
            if let Err(err) = raw.add_NavigationCompleted(&done_handler, &mut token) {
                log(&format!("[site] add_NavigationCompleted failed: {err}"));
            }
            let mut token = 0i64;
            if let Err(err) = raw.add_ProcessFailed(&fail_handler, &mut token) {
                log(&format!("[site] add_ProcessFailed failed: {err}"));
            }
        }
    }

    Ok(webview)
}

impl App {
    /* ---------------------------------------------------------------------- */
    /* Layout                                                                 */
    /* ---------------------------------------------------------------------- */

    pub fn layout_webviews(&mut self) {
        let inner = self.window.inner_size();
        let scale = self.window.scale_factor();
        let (shell_rect, site_rect, top) = shell_arg_bounds(inner, scale);
        let _ = self.shell_wv.set_bounds(shell_rect);
        let _ = self.site_wv.set_bounds(site_rect);
        let show_shell = !self.fullscreen;
        let _ = self.shell_wv.set_visible(show_shell);
        let _ = top;
    }

    pub fn layout_login_webview(&mut self) {
        let Some(login) = self.login.as_ref() else { return; };
        let Some(window) = &login.window else { return; };
        let Some(webview) = &login.webview else { return; };
        let hwnd = crate::win::hwnd_of(window);
        let mut rect = windows::Win32::Foundation::RECT::default();
        if unsafe { windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rect) }.is_err() {
            return;
        }
        let bounds = Rect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new((rect.right - rect.left).max(0) as u32, (rect.bottom - rect.top).max(0) as u32).into(),
        };
        let _ = webview.set_bounds(bounds);
    }

    /* ---------------------------------------------------------------------- */
    /* Shell bridge                                                           */
    /* ---------------------------------------------------------------------- */

    pub fn send_shell<T: Serialize>(&self, event: &str, data: &T) {
        if !self.shell_ready {
            return;
        }
        let payload = serde_json::to_string(data).unwrap_or_else(|_| "null".into());
        let js = format!(
            "window.__mtsShellDispatch && window.__mtsShellDispatch({}, {})",
            crate::auth::js_string(event),
            payload
        );
        if let Err(err) = self.shell_wv.evaluate_script(&js) {
            log(&format!("[shell] evaluate failed: {err}"));
        }
    }

    fn shell_resolve(&self, id: &Value, response: &Value) {
        let id_text = match id {
            Value::Number(n) => n.to_string(),
            _ => return,
        };
        let payload = serde_json::to_string(response).unwrap_or_else(|_| "null".into());
        let js = format!(
            "window.__mtsShellResolve && window.__mtsShellResolve({id_text}, {payload})"
        );
        let _ = self.shell_wv.evaluate_script(&js);
    }

    pub fn on_shell_ipc(&mut self, body: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(body) else {
            return;
        };
        if msg.get("kind").and_then(|v| v.as_str()) != Some("action") {
            return;
        }
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let action = msg
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let payload = msg.get("payload").cloned().unwrap_or(Value::Null);
        let response = self.handle_shell_action(&action, &payload);
        self.shell_resolve(&id, &response);
    }

    fn handle_shell_action(&mut self, action: &str, payload: &Value) -> Value {
        match action {
            "ready" => {
                self.shell_ready = true;
                log("[shell] ready");
                self.sync_taskbar();
                let snapshot = self.snapshot();
                json!({ "ok": true, "snapshot": snapshot })
            }
            "beginDrag" => {
                let _ = self.window.drag_window();
                json!({ "ok": true })
            }
            "minimize" => {
                self.window.set_minimized(true);
                json!({ "ok": true })
            }
            "toggleMaximize" => {
                if self.window.is_maximized() {
                    self.window.set_maximized(false);
                } else {
                    self.window.set_maximized(true);
                }
                json!({ "ok": true })
            }
            "close" => {
                self.on_main_close_requested();
                json!({ "ok": true })
            }
            "quit" => {
                self.request_quit();
                json!({ "ok": true })
            }
            "back" => {
                self.nav_back();
                json!({ "ok": true })
            }
            "forward" => {
                self.nav_forward();
                json!({ "ok": true })
            }
            "reload" => {
                self.nav_reload();
                json!({ "ok": true })
            }
            "home" => {
                self.nav_home();
                json!({ "ok": true })
            }
            "login" => {
                self.begin_login();
                json!({ "ok": true })
            }
            "loginBrowser" => {
                self.begin_browser_login();
                json!({ "ok": true })
            }
            "logout" => {
                self.do_logout();
                json!({ "ok": true })
            }
            "popupMenu" => {
                let kind = if payload.get("type").and_then(|v| v.as_str()) == Some("account") {
                    "account"
                } else {
                    "main"
                };
                let rect = payload.get("rect").cloned().unwrap_or(Value::Null);
                self.popup_menu_at(kind, &rect);
                json!({ "ok": true })
            }
            "toggleFullscreen" => {
                self.toggle_fullscreen();
                json!({ "ok": true })
            }
            "zoomIn" => {
                self.zoom_in();
                json!({ "ok": true })
            }
            "zoomOut" => {
                self.zoom_out();
                json!({ "ok": true })
            }
            "zoomReset" => {
                self.zoom_reset();
                json!({ "ok": true })
            }
            "openExternal" => {
                if let Some(url) = payload.get("url").and_then(|v| v.as_str()) {
                    if url.starts_with("https://") {
                        open_external(url);
                    }
                }
                json!({ "ok": true })
            }
            _ => json!({ "ok": false }),
        }
    }

    /* ---------------------------------------------------------------------- */
    /* State snapshots                                                        */
    /* ---------------------------------------------------------------------- */

    pub fn window_state(&self) -> Value {
        json!({
            "maximized": self.window.is_maximized(),
            "fullscreen": self.fullscreen,
        })
    }

    pub fn site_state(&self) -> Value {
        json!({
            "loading": self.site_loading,
            "error": self.site_error.is_some(),
            "canGoBack": self.site_wv.can_go_back().unwrap_or(false),
            "canGoForward": self.site_wv.can_go_forward().unwrap_or(false),
        })
    }

    pub fn app_state(&self) -> Value {
        json!({
            "closeToTray": self.config.close_to_tray,
            "trackNotifications": self.config.track_notifications,
            "mediaKeys": self.config.media_keys,
            "zoom": (self.zoom * 100.0).round() as i64,
            "trayAvailable": self.tray.as_ref().map(|t| t.is_available()).unwrap_or(false),
        })
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "version": APP_VERSION,
            "notice": UNOFFICIAL_NOTICE,
            "theme": self.theme,
            "auth": self.auth.state.clone(),
            "loginPhase": self.login_phase.clone(),
            "app": self.app_state(),
            "window": self.window_state(),
            "site": self.site_state(),
            "media": self.media.clone(),
        })
    }

    pub fn publish_site_state(&mut self) {
        let state = self.site_state();
        self.send_shell("shell:site", &state);
    }

    pub fn publish_window_state(&mut self) {
        let state = self.window_state();
        self.send_shell("shell:window", &state);
    }

    pub fn publish_app_state(&mut self) {
        let state = self.app_state();
        self.send_shell("shell:app", &state);
    }

    /* ---------------------------------------------------------------------- */
    /* Site webview events                                                    */
    /* ---------------------------------------------------------------------- */

    pub fn on_site_navigation_starting(&mut self, uri: &str) {
        if uri.starts_with("about:") || uri.starts_with("data:") || uri.starts_with("blob:") {
            return;
        }
        self.site_pending_url = uri.to_string();
        if is_site_url(uri) && self.site_error.is_some() {
            self.site_error = None;
        }
        if !self.site_loading {
            self.site_loading = true;
            self.publish_site_state();
        }
    }

    pub fn on_site_new_window(&mut self, url: &str) {
        match site_nav_policy(url) {
            SiteNav::Allow => {
                if is_site_url(url) {
                    let _ = self.site_wv.load_url(url);
                }
            }
            SiteNav::Login(target) => self.request_open_login(target),
            SiteNav::Logout => self.do_logout(),
            SiteNav::External(target) => open_external(&target),
            SiteNav::Deny => {}
        }
    }

    pub fn on_site_navigation_completed(
        &mut self,
        success: bool,
        status: COREWEBVIEW2_WEB_ERROR_STATUS,
        _http_status: i32,
    ) {
        let url = self.site_wv.url().unwrap_or_default();
        if !success {
            if status == COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED {
                return;
            }
            // Ignore failures of the inline error page itself.
            if url.starts_with("about:") || self.site_error.is_some() {
                self.site_loading = false;
                self.publish_site_state();
                return;
            }
            let target = if is_site_url(&self.site_pending_url) {
                self.site_pending_url.clone()
            } else {
                SITE_URL.to_string()
            };
            let (title, message) = describe_site_error(status);
            let code = trim_error_prefix(format!("{status:?}"));
            self.show_site_error(&code, title, &message, &target);
            return;
        }
        self.site_loading = false;
        if is_site_url(&url) {
            self.site_error = None;
            self.apply_zoom();
            self.publish_site_state();
            let theme = self.theme.clone();
            self.send_shell("shell:theme", &json!({ "theme": theme }));
            self.flush_pending_token_inject();
            if self.auth.bootstrapped {
                self.auth_refresh(true, None);
            } else {
                self.auth.bootstrapped = true;
                self.auth_refresh(false, None);
            }
        } else {
            // Inline error page (about:blank) or another internal state.
            self.publish_site_state();
        }
    }

    pub fn on_site_process_failed(&mut self) {
        self.show_site_error(
            "",
            "Страница аварийно завершилась",
            "Встроенная страница неожиданно остановилась. Нажмите «Повторить», чтобы загрузить её снова.",
            SITE_URL,
        );
    }

    pub fn show_site_error(&mut self, code: &str, title: &str, message: &str, target: &str) {
        let safe_target = if is_site_url(target) { target } else { SITE_URL };
        self.site_error = Some(SiteError {
            code: code.to_string(),
            title: title.to_string(),
            message: message.to_string(),
            target: safe_target.to_string(),
        });
        self.site_loading = false;
        self.publish_site_state();
        // The bridge is gone while the error page is shown.
        if !self.auth.bootstrapped && self.auth.state.status == "checking" {
            self.auth.bootstrapped = true;
            let next = crate::auth::AuthState {
                status: "loggedOut".into(),
                user: None,
            };
            self.set_auth_state(next);
        }
        let html = pages::site_error_html(&self.theme, title, message, code, safe_target);
        if let Err(err) = self.site_wv.load_html(&html) {
            log(&format!("[site] cannot load error page: {err}"));
        }
    }

    /* ---------------------------------------------------------------------- */
    /* Site IPC                                                               */
    /* ---------------------------------------------------------------------- */

    pub fn on_site_ipc(&mut self, body: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(body) else {
            return;
        };
        match msg.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "media-state" => {
                let payload = msg.get("payload").cloned().unwrap_or(Value::Null);
                self.on_site_media_state(&payload);
            }
            "theme" => {
                let theme = msg
                    .get("payload")
                    .and_then(|p| p.get("theme"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("dark")
                    .to_string();
                self.on_site_theme(&theme);
            }
            "key" => {
                let action = msg
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                self.on_site_key(&action);
            }
            "auth" => {
                let payload = msg.get("payload").cloned().unwrap_or(Value::Null);
                self.on_auth_reply(&payload);
            }
            _ => {}
        }
    }

    pub fn on_site_theme(&mut self, theme: &str) {
        let theme = if theme == "light" { "light" } else { "dark" };
        if theme == self.theme {
            return;
        }
        self.theme = theme.to_string();
        self.config.theme = theme.to_string();
        self.schedule_store_save();
        let color = theme_rgba(theme);
        self.window.set_background_color(Some(color));
        let _ = self.site_wv.set_background_color(color);
        let wry_theme = if theme == "light" { wry::Theme::Light } else { wry::Theme::Dark };
        let _ = self.shell_wv.set_theme(wry_theme);
        let _ = self.site_wv.set_theme(wry_theme);
        self.send_shell("shell:theme", &json!({ "theme": theme }));
    }

    pub fn on_site_key(&mut self, action: &str) {
        match action {
            "reload" => self.nav_reload(),
            "hardReload" => self.nav_hard_reload(),
            "toggleFullscreen" => self.toggle_fullscreen(),
            "exitFullscreen" => {
                if self.fullscreen {
                    self.set_fullscreen(false);
                }
            }
            "back" => self.nav_back(),
            "forward" => self.nav_forward(),
            "zoomIn" => self.zoom_in(),
            "zoomOut" => self.zoom_out(),
            "zoomReset" => self.zoom_reset(),
            "devtools" => {
                if self.dev {
                    unsafe {
                        let _ = self.site_wv.webview().OpenDevToolsWindow();
                    }
                }
            }
            _ => {}
        }
    }

    /* ---------------------------------------------------------------------- */
    /* Navigation / zoom / fullscreen                                         */
    /* ---------------------------------------------------------------------- */

    pub fn nav_back(&mut self) {
        if self.site_wv.can_go_back().unwrap_or(false) {
            let _ = self.site_wv.go_back();
        }
    }

    pub fn nav_forward(&mut self) {
        if self.site_wv.can_go_forward().unwrap_or(false) {
            let _ = self.site_wv.go_forward();
        }
    }

    pub fn nav_reload(&mut self) {
        if let Some(error) = &self.site_error {
            let target = error.target.clone();
            let _ = self.site_wv.load_url(&target);
            return;
        }
        let url = self.site_wv.url().unwrap_or_default();
        if url.starts_with("about:") || url.is_empty() {
            let _ = self.site_wv.load_url(SITE_URL);
        } else {
            let _ = self.site_wv.reload();
        }
    }

    pub fn nav_hard_reload(&mut self) {
        if self.site_error.is_some() {
            self.nav_reload();
            return;
        }
        // Make sure the HTTP cache is not reused for the main document.
        let cleared = unsafe {
            self.site_wv.webview().CallDevToolsProtocolMethod(
                &windows::core::HSTRING::from("Network.clearBrowserCache"),
                &windows::core::HSTRING::from("{}"),
                &webview2_com::CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
                    |_error, _result| Ok(()),
                )),
            )
        };
        if let Err(err) = cleared {
            log(&format!("[site] clearBrowserCache failed: {err}"));
        }
        let _ = self.site_wv.reload();
    }

    pub fn nav_home(&mut self) {
        let _ = self.site_wv.load_url(SITE_URL);
    }

    pub fn apply_zoom(&mut self) {
        if let Err(err) = self.site_wv.zoom(self.zoom) {
            log(&format!("[site] zoom failed: {err}"));
        }
    }

    pub fn set_zoom(&mut self, value: f64) {
        if !value.is_finite() {
            return;
        }
        let zoom = (((value * 100.0).round() / 100.0).clamp(0.5, 2.0) * 100.0).round() / 100.0;
        self.zoom = zoom;
        self.config.zoom_factor = zoom;
        self.apply_zoom();
        self.schedule_store_save();
        self.publish_app_state();
    }

    pub fn zoom_in(&mut self) {
        let next = self.zoom + 0.1;
        self.set_zoom(next);
    }

    pub fn zoom_out(&mut self) {
        let next = self.zoom - 0.1;
        self.set_zoom(next);
    }

    pub fn zoom_reset(&mut self) {
        self.set_zoom(1.0);
    }

    pub fn toggle_fullscreen(&mut self) {
        self.set_fullscreen(!self.fullscreen);
    }

    pub fn set_fullscreen(&mut self, value: bool) {
        if value == self.fullscreen {
            return;
        }
        self.fullscreen = value;
        if value {
            self.window.set_fullscreen(Some(Fullscreen::Borderless(None)));
        } else {
            self.window.set_fullscreen(None);
        }
        self.layout_webviews();
        self.site_wv
            .evaluate_script(&format!("window.__mtsDesktopSetFullscreen && window.__mtsDesktopSetFullscreen({value})"))
            .ok();
        self.publish_window_state();
        self.update_webview_memory_levels();
        self.sync_taskbar();
        self.sync_tray_tooltip();
        if self.fullscreen {
            let _ = self.site_wv.focus();
        }
    }

    /// Save the current (normal or not) window bounds into the config.
    pub fn capture_window_bounds(&mut self) {
        if self.window.is_maximized() || self.fullscreen {
            self.config.window.maximized = true;
            return;
        }
        let pos = self.window.outer_position().ok();
        let size = self.window.inner_size();
        // Храним внутренний (клиентский) размер: именно он передаётся в
        // with_inner_size при следующем запуске. Внешний GetWindowRect у
        // окна без рамки включает невидимые поля изменения размера, из-за
        // чего окно «росло» бы на 16×8 px при каждом перезапуске.
        let scale = self.window.scale_factor();
        let inner_w = (size.width as f64 / scale).round() as i32;
        let inner_h = (size.height as f64 / scale).round() as i32;
        if inner_w >= 400 && inner_h >= 300 {
            self.config.window.width = inner_w;
            self.config.window.height = inner_h;
        }
        if let Some(p) = pos {
            self.config.window.x = Some((p.x as f64 / scale).round() as i32);
            self.config.window.y = Some((p.y as f64 / scale).round() as i32);
        }
        self.config.window.maximized = false;
    }
}

