#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! «МТС Музыка» — неофициальный нативный клиент на Rust + WebView2.
//!
//! Вся логика приложения живёт на UI-потоке tao. WebView2 вызывает обработчики
//! на том же потоке, поэтому общее состояние хранится в `Rc<RefCell<App>>`.
//! Обработчики webview держат только `Weak`, чтобы не создавать циклических
//! ссылок `App -> WebView -> callback -> App`.

mod ads;
mod auth;
mod browser_login;
mod login;
mod media;
mod pages;
mod store;
mod tray;
mod webview;
mod win;

use std::cell::{OnceCell, RefCell};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use auth::{AuthRuntime, LoginPhase};
use browser_login::{BrowserLoginEvent, BrowserLoginHandle};
use login::LoginState;
use media::{MediaKeys, MediaState, Taskbar};
use serde_json::{json, Value};
use tao::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::monitor::MonitorHandle;
use tao::platform::windows::{EventLoopBuilderExtWindows, MonitorHandleExtWindows, WindowBuilderExtWindows};
use tao::window::{Icon, Theme as TaoTheme, Window, WindowBuilder};
use tray::Tray;
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment;
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{HANDLE, HWND, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows::Win32::UI::Shell::THBN_CLICKED;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, RegisterWindowMessageW, MF_POPUP, MSG, WM_COMMAND, WM_HOTKEY,
};
use wry::{MemoryUsageLevel, WebView, WebViewExtWindows};

pub const APP_ICON_32: &[u8] = include_bytes!("../assets/icon-32.rgba");
pub const APP_ICON_64: &[u8] = include_bytes!("../assets/icon-64.rgba");
pub const APP_ICON_PREV: &[u8] = include_bytes!("../assets/thumb-prev-32.rgba");
pub const APP_ICON_NEXT: &[u8] = include_bytes!("../assets/thumb-next-32.rgba");
pub const APP_ICON_PLAY: &[u8] = include_bytes!("../assets/thumb-play-32.rgba");
pub const APP_ICON_PAUSE: &[u8] = include_bytes!("../assets/thumb-pause-32.rgba");
pub const SITE_SCRIPT: &str = include_str!("site_script.js");

const SINGLE_INSTANCE_MESSAGE: u32 = 0x8000 + 2;
const STORE_SAVE_DELAY: Duration = Duration::from_millis(250);
const BOUNDS_SAVE_DELAY: Duration = Duration::from_millis(400);
const AUTH_POLL_INTERVAL: Duration = Duration::from_secs(120);

/* -------------------------------------------------------------------------- */
/* Logging                                                                    */
/* -------------------------------------------------------------------------- */

fn data_dir() -> PathBuf {
    if let Ok(custom) = env::var("MTS_MUSIC_USER_DATA") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    if let Ok(appdata) = env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("MTS Music");
        }
    }
    env::temp_dir().join("MTS Music")
}

/// Маленький журнал без внешних зависимостей. Пароли и токены сюда не
/// выводятся; технические ошибки помогают диагностировать WebView2 и сеть.
pub fn log(message: &str) {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("[{stamp}] {message}\n");
    #[cfg(debug_assertions)]
    eprint!("{line}");
    let dir = data_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("app.log");
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > 2 * 1024 * 1024 {
            let _ = fs::remove_file(&path);
        }
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

/* -------------------------------------------------------------------------- */
/* Таймеры: один фоновый поток для всех отложенных действий                   */
/* -------------------------------------------------------------------------- */

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TimerKey {
    BoundsSave,
    StoreSave,
    AuthSweep,
    AuthPeriodic,
    LoginPoll,
    LoginHttpCheck,
    LoginFallback,
}

#[derive(Clone, Copy, Debug)]
struct TimerCmd {
    key: TimerKey,
    seq: u64,
    at: Instant,
}

fn spawn_timer_thread(proxy: EventLoopProxy<UserEvent>) -> Sender<TimerCmd> {
    let (tx, rx) = mpsc::channel::<TimerCmd>();
    thread::Builder::new()
        .name("mts-timers".into())
        .spawn(move || {
            let mut queue: BinaryHeap<Reverse<(Instant, u64, TimerKey)>> = BinaryHeap::new();
            loop {
                let now = Instant::now();
                if queue.peek().map(|Reverse((at, _, _))| *at <= now).unwrap_or(false) {
                    let Some(Reverse((_, seq, key))) = queue.pop() else {
                        continue;
                    };
                    if proxy.send_event(UserEvent::Timer(key, seq)).is_err() {
                        break;
                    }
                    continue;
                }
                let wait = queue
                    .peek()
                    .map(|Reverse((at, _, _))| at.saturating_duration_since(now));
                match wait {
                    Some(delay) => match rx.recv_timeout(delay) {
                        Ok(cmd) => queue.push(Reverse((cmd.at, cmd.seq, cmd.key))),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    },
                    None => match rx.recv() {
                        Ok(cmd) => queue.push(Reverse((cmd.at, cmd.seq, cmd.key))),
                        Err(_) => break,
                    },
                }
            }
        })
        .ok();
    tx
}

/* -------------------------------------------------------------------------- */
/* События собственного цикла                                                 */
/* -------------------------------------------------------------------------- */

#[derive(Debug)]
pub enum UserEvent {
    Timer(TimerKey, u64),
    ShowWindow,
    Tray { event: u32, x: i32, y: i32 },
    Hotkey(i32),
    Thumb(u32),
    TaskbarReady,
    OpenLogin(String),
    BrowserLogin(BrowserLoginEvent),
}

/// Безопасно вызывает замыкание с `&mut App`. Если Windows уже обрабатывает
/// другое действие (например, открыто нативное меню), повторный вход просто
/// пропускается вместо паники `RefCell`.
pub(crate) fn app_mut(weak: &Weak<RefCell<App>>, f: impl FnOnce(&mut App)) {
    let Some(app) = weak.upgrade() else {
        return;
    };
    let Ok(mut borrowed) = app.try_borrow_mut() else {
        return;
    };
    f(&mut borrowed);
}

#[derive(Clone, Debug)]
pub struct SiteError {
    pub code: String,
    #[allow(dead_code)]
    pub title: String,
    #[allow(dead_code)]
    pub message: String,
    pub target: String,
}

pub struct App {
    pub window: Window,
    pub shell_wv: WebView,
    pub site_wv: WebView,
    pub env: ICoreWebView2Environment,
    pub main_hwnd: HWND,
    pub proxy: EventLoopProxy<UserEvent>,
    pub weak: Weak<RefCell<App>>,
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    pub config: store::Config,
    pub dev: bool,

    pub theme: String,
    pub zoom: f64,
    pub fullscreen: bool,
    pub is_quitting: bool,
    pub exit_requested: bool,
    pub shell_ready: bool,
    pub last_maximized: bool,

    pub site_loading: bool,
    pub site_error: Option<SiteError>,
    pub site_pending_url: String,

    pub auth: AuthRuntime,
    pub login: Option<LoginState>,
    pub login_phase: LoginPhase,
    pub login_fallback_error: String,
    pub login_fallback_clicked: bool,
    pub browser_login: Option<BrowserLoginHandle>,
    pub pending_token_inject: Option<(String, String)>,

    pub media: MediaState,
    pub current_track_key: String,
    pub pending_track_notify: bool,
    pub notified_track_key: String,

    pub tray: Option<Tray>,
    pub media_keys: Option<MediaKeys>,
    pub taskbar: Taskbar,

    timer_tx: Sender<TimerCmd>,
    timer_seq: u64,
    timers: HashMap<TimerKey, u64>,
}

impl App {
    pub fn schedule_timer(&mut self, key: TimerKey, delay: Duration) {
        self.timer_seq = self.timer_seq.wrapping_add(1).max(1);
        let seq = self.timer_seq;
        self.timers.insert(key, seq);
        let cmd = TimerCmd {
            key,
            seq,
            at: Instant::now() + delay,
        };
        let _ = self.timer_tx.send(cmd);
    }

    pub fn cancel_timer(&mut self, key: TimerKey) {
        self.timers.remove(&key);
    }

    fn on_timer(&mut self, key: TimerKey, seq: u64) {
        if self.timers.get(&key).copied() != Some(seq) {
            return;
        }
        self.timers.remove(&key);
        match key {
            TimerKey::BoundsSave => self.save_window_state_now(),
            TimerKey::StoreSave => self.save_config_now(),
            TimerKey::AuthSweep => self.auth_sweep(),
            TimerKey::AuthPeriodic => {
                if self.window.is_visible() {
                    self.auth_refresh(true, None);
                }
                self.schedule_timer(TimerKey::AuthPeriodic, AUTH_POLL_INTERVAL);
            }
            TimerKey::LoginPoll => self.login_poll_timer(),
            TimerKey::LoginHttpCheck => self.login_http_check_timer(),
            TimerKey::LoginFallback => self.login_fallback_timer(),
        }
    }

    pub fn schedule_store_save(&mut self) {
        self.schedule_timer(TimerKey::StoreSave, STORE_SAVE_DELAY);
    }

    pub fn save_config_now(&mut self) {
        self.cancel_timer(TimerKey::StoreSave);
        store::save(&self.config_path, &self.config);
    }

    pub fn schedule_save_window_state(&mut self) {
        self.schedule_timer(TimerKey::BoundsSave, BOUNDS_SAVE_DELAY);
    }

    pub fn save_window_state_now(&mut self) {
        self.cancel_timer(TimerKey::BoundsSave);
        self.capture_window_bounds();
        self.save_config_now();
    }

    pub fn tray_available(&self) -> bool {
        self.tray.as_ref().map(Tray::is_available).unwrap_or(false)
    }

    pub fn show_main_window(&mut self) {
        if self.is_quitting {
            return;
        }
        if self.window.is_minimized() {
            self.window.set_minimized(false);
        }
        if !self.window.is_visible() {
            self.window.set_visible(true);
        }
        self.window.set_focus();
        self.layout_webviews();
        self.update_webview_memory_levels();
    }

    pub fn on_main_close_requested(&mut self) {
        if !self.is_quitting && self.config.close_to_tray && self.tray_available() {
            self.save_window_state_now();
            self.window.set_visible(false);
            self.update_webview_memory_levels();
            if !self.config.tray_hint_shown {
                self.config.tray_hint_shown = true;
                self.save_config_now();
                if let Some(tray) = &self.tray {
                    tray.balloon(
                        "МТС Музыка свёрнута в трей",
                        "Приложение продолжает работать. Нажмите на значок в трее, чтобы открыть окно.",
                    );
                }
            }
            return;
        }
        self.request_quit();
    }

    pub fn request_quit(&mut self) {
        if self.is_quitting {
            self.exit_requested = true;
            return;
        }
        self.is_quitting = true;
        log(&format!(
            "[app] quitting (ads blocked: {})",
            crate::ads::blocked_count()
        ));
        self.cancel_browser_login();
        self.save_window_state_now();
        self.close_login_flow();
        self.tray.take();
        self.media_keys.take();
        self.exit_requested = true;
    }

    pub fn update_webview_memory_levels(&mut self) {
        let active = self.window.is_visible() && !self.window.is_minimized();
        let shell_level = if active {
            MemoryUsageLevel::Normal
        } else {
            MemoryUsageLevel::Low
        };
        // Не ужимаем WebView2 во время воспроизведения: экономия памяти не
        // должна влиять на непрерывность аудио.
        let site_level = if active || self.media.is_playing() {
            MemoryUsageLevel::Normal
        } else {
            MemoryUsageLevel::Low
        };
        let _ = self.shell_wv.set_memory_usage_level(shell_level);
        let _ = self.site_wv.set_memory_usage_level(site_level);
    }

    /* ---------------------------------------------------------------------- */
    /* Media Session, мультимедийные клавиши, thumbar и трей                  */
    /* ---------------------------------------------------------------------- */

    pub fn sync_taskbar(&mut self) {
        self.taskbar.sync(&self.media);
    }

    pub fn sync_tray_tooltip(&mut self) {
        let tip = match &self.media.metadata {
            Some(meta) if !meta.title.is_empty() || !meta.artist.is_empty() => {
                let mut parts = Vec::new();
                if !meta.artist.is_empty() {
                    parts.push(meta.artist.as_str());
                }
                if !meta.title.is_empty() {
                    parts.push(meta.title.as_str());
                }
                format!("МТС Музыка — {}", parts.join(" — "))
            }
            _ => "МТС Музыка — неофициальный клиент".into(),
        };
        let tip = win::truncate(&tip, 120);
        if let Some(tray) = self.tray.as_mut() {
            tray.set_tooltip(&tip);
        }
    }

    pub fn sync_tray(&mut self) {
        // Контекстное меню строится заново перед каждым показом, поэтому здесь
        // нужно обновить только tooltip.
        self.sync_tray_tooltip();
    }

    fn should_notify_track(&self) -> bool {
        !self.window.is_visible() || self.window.is_minimized() || !self.window.is_focused()
    }

    fn show_track_notification(&self, meta: &media::MediaMetadata) {
        let title = if meta.title.is_empty() {
            "Сейчас играет".to_string()
        } else {
            meta.title.clone()
        };
        let mut body = Vec::new();
        if !meta.artist.is_empty() {
            body.push(meta.artist.as_str());
        }
        if !meta.album.is_empty() {
            body.push(meta.album.as_str());
        }
        let body = if body.is_empty() {
            "МТС Музыка".to_string()
        } else {
            body.join(" — ")
        };
        if let Some(tray) = &self.tray {
            // Обложку намеренно не скачиваем: это лишний HTTP-трафик и память.
            tray.balloon(&win::truncate(&title, 120), &win::truncate(&body, 200));
        }
    }

    pub fn on_site_media_state(&mut self, payload: &Value) {
        let next = media::normalize_media(payload);
        if next == self.media {
            return;
        }
        let key = next.track_key();
        if key != self.current_track_key {
            self.current_track_key = key.clone();
            self.pending_track_notify = !key.is_empty();
        }
        if next.is_playing() && self.pending_track_notify && !key.is_empty() {
            self.pending_track_notify = false;
            if self.config.track_notifications && self.should_notify_track() {
                self.notified_track_key = key;
                if let Some(meta) = next.metadata.as_ref() {
                    self.show_track_notification(meta);
                }
            }
        }
        self.media = next;
        self.sync_taskbar();
        self.sync_tray_tooltip();
        self.update_webview_memory_levels();
        let media_state = self.media.clone();
        self.send_shell("shell:media", &media_state);
    }

    pub fn reset_media_state(&mut self) {
        self.media = MediaState::default();
        self.current_track_key.clear();
        self.pending_track_notify = false;
        self.notified_track_key.clear();
        self.sync_taskbar();
        self.sync_tray_tooltip();
        self.update_webview_memory_levels();
        let media_state = self.media.clone();
        self.send_shell("shell:media", &media_state);
    }

    pub fn send_media_command(&self, action: &str) {
        if !matches!(action, "toggle" | "next" | "prev" | "stop") || self.site_error.is_some() {
            return;
        }
        self.eval_site(&format!(
            "window.__mtsDesktopMediaInvoke && window.__mtsDesktopMediaInvoke({})",
            auth::js_string(action)
        ));
    }

    fn on_hotkey(&mut self, id: i32) {
        let action = match id {
            media::HOTKEY_TOGGLE => "toggle",
            media::HOTKEY_NEXT => "next",
            media::HOTKEY_PREV => "prev",
            _ => return,
        };
        self.send_media_command(action);
    }

    fn on_thumb_button(&mut self, button: u32) {
        let action = match button {
            1 => "prev",
            2 => "toggle",
            3 => "next",
            _ => return,
        };
        self.send_media_command(action);
    }

    fn on_tray_event(&mut self, event: u32, x: i32, y: i32) {
        if tray::is_activate_event(event) {
            self.show_main_window();
            return;
        }
        if tray::is_menu_event(event) {
            self.popup_tray_menu(x, y);
        }
    }

    /* ---------------------------------------------------------------------- */
    /* Настройки и нативные меню                                              */
    /* ---------------------------------------------------------------------- */

    fn set_close_to_tray(&mut self, value: bool) {
        self.config.close_to_tray = value;
        self.save_config_now();
        self.publish_app_state();
        self.sync_tray();
    }

    fn set_track_notifications(&mut self, value: bool) {
        self.config.track_notifications = value;
        self.save_config_now();
        self.publish_app_state();
        self.sync_tray();
    }

    fn build_main_menu(&self) -> Option<windows::Win32::UI::WindowsAndMessaging::HMENU> {
        let menu = win::new_popup_menu()?;
        let site = self.site_state();
        let can_back = site.get("canGoBack").and_then(Value::as_bool).unwrap_or(false);
        let can_forward = site.get("canGoForward").and_then(Value::as_bool).unwrap_or(false);
        let authorized = self.auth.state.logged_in();
        let tray_available = self.tray_available();

        win::append_menu_item(menu, win::item_flags(true, false), 1001, "Обновить\tF5");
        win::append_menu_item(menu, win::item_flags(can_back, false), 1002, "Назад\tAlt+Left");
        win::append_menu_item(menu, win::item_flags(can_forward, false), 1003, "Вперёд\tAlt+Right");
        win::append_menu_item(menu, win::item_flags(true, false), 1004, "На главную");
        win::append_separator(menu);
        let fullscreen_label = if self.fullscreen {
            "Выйти из полноэкранного режима\tF11"
        } else {
            "Во весь экран\tF11"
        };
        win::append_menu_item(menu, win::item_flags(true, false), 1005, fullscreen_label);

        if let Some(zoom_menu) = win::new_popup_menu() {
            let percent = (self.zoom * 100.0).round() as i32;
            win::append_menu_item(
                zoom_menu,
                win::item_flags(true, false),
                1010,
                &format!("Увеличить (сейчас {percent}%)\tCtrl+="),
            );
            win::append_menu_item(zoom_menu, win::item_flags(true, false), 1011, "Уменьшить\tCtrl+-");
            win::append_menu_item(
                zoom_menu,
                win::item_flags(percent != 100, false),
                1012,
                "Сбросить до 100%\tCtrl+0",
            );
            let text = HSTRING::from("Масштаб");
            unsafe {
                let _ = AppendMenuW(menu, MF_POPUP, zoom_menu.0 as usize, &text);
            }
        }
        win::append_separator(menu);
        win::append_menu_item(
            menu,
            win::item_flags(true, self.config.track_notifications),
            1020,
            "Уведомления о треках",
        );
        win::append_menu_item(
            menu,
            win::item_flags(tray_available, self.config.close_to_tray && tray_available),
            1021,
            "Закрывать в трей",
        );
        if authorized {
            win::append_separator(menu);
            win::append_menu_item(menu, win::item_flags(true, false), 1032, "Выйти из аккаунта");
        } else {
            win::append_separator(menu);
            win::append_menu_item(menu, win::item_flags(true, false), 1030, "Войти в аккаунт…");
            win::append_menu_item(menu, win::item_flags(true, false), 1031, "Войти через браузер…");
        }
        win::append_separator(menu);
        win::append_menu_item(menu, win::item_flags(true, false), 1040, "О приложении");
        Some(menu)
    }

    fn build_account_menu(&self) -> Option<windows::Win32::UI::WindowsAndMessaging::HMENU> {
        let menu = win::new_popup_menu()?;
        if self.auth.state.logged_in() {
            if let Some(user) = &self.auth.state.user {
                let name = if user.name.is_empty() { "Аккаунт" } else { &user.name };
                win::append_menu_item(menu, win::item_flags(false, false), 3000, &win::truncate(name, 40));
                if !user.phone.is_empty() && user.phone != user.name {
                    win::append_menu_item(menu, win::item_flags(false, false), 3000, &user.phone);
                }
                if !user.email.is_empty() && user.email != user.name {
                    win::append_menu_item(menu, win::item_flags(false, false), 3000, &win::truncate(&user.email, 42));
                }
            }
            win::append_separator(menu);
            win::append_menu_item(menu, win::item_flags(true, false), 3001, "Выйти из аккаунта");
        } else {
            win::append_menu_item(menu, win::item_flags(true, false), 3002, "Войти в аккаунт МТС");
            win::append_menu_item(menu, win::item_flags(true, false), 3003, "Войти через браузер…");
            win::append_separator(menu);
            win::append_menu_item(
                menu,
                win::item_flags(false, false),
                3000,
                "Вход выполняется на официальной странице МТС ID",
            );
        }
        Some(menu)
    }

    fn build_tray_menu(&self) -> Option<windows::Win32::UI::WindowsAndMessaging::HMENU> {
        let menu = win::new_popup_menu()?;
        let authorized = self.auth.state.logged_in();
        let tray_available = self.tray_available();
        win::append_menu_item(menu, win::item_flags(true, false), 2001, "Открыть МТС Музыку");
        if let Some(meta) = &self.media.metadata {
            if !meta.title.is_empty() || !meta.artist.is_empty() {
                let mut parts = Vec::new();
                if !meta.artist.is_empty() {
                    parts.push(meta.artist.as_str());
                }
                if !meta.title.is_empty() {
                    parts.push(meta.title.as_str());
                }
                win::append_separator(menu);
                win::append_menu_item(
                    menu,
                    win::item_flags(false, false),
                    2000,
                    &win::truncate(&parts.join(" — "), 64),
                );
            }
        }
        win::append_separator(menu);
        win::append_menu_item(
            menu,
            win::item_flags(self.media.can_toggle(), false),
            2010,
            if self.media.is_playing() { "Пауза" } else { "Воспроизвести" },
        );
        win::append_menu_item(menu, win::item_flags(self.media.can_next(), false), 2011, "Следующий трек");
        win::append_menu_item(menu, win::item_flags(self.media.can_prev(), false), 2012, "Предыдущий трек");
        win::append_separator(menu);
        win::append_menu_item(
            menu,
            win::item_flags(true, false),
            2020,
            if authorized { "Выйти из аккаунта" } else { "Войти в аккаунт…" },
        );
        if !authorized {
            win::append_menu_item(menu, win::item_flags(true, false), 2021, "Войти через браузер…");
        }
        win::append_menu_item(
            menu,
            win::item_flags(tray_available, self.config.close_to_tray && tray_available),
            2022,
            "Закрывать в трей",
        );
        win::append_menu_item(
            menu,
            win::item_flags(true, self.config.track_notifications),
            2023,
            "Уведомления о треках",
        );
        win::append_separator(menu);
        win::append_menu_item(menu, win::item_flags(true, false), 2099, "Выход");
        Some(menu)
    }

    pub fn popup_menu_at(&mut self, kind: &str, rect: &Value) {
        let menu = if kind == "account" {
            self.build_account_menu()
        } else {
            self.build_main_menu()
        };
        let Some(menu) = menu else { return; };

        let scale = self.window.scale_factor();
        let content_width = self.window.inner_size().width as f64 / scale;
        let menu_width = if kind == "account" { 280.0 } else { 300.0 };
        let number = |key: &str| rect.get(key).and_then(Value::as_f64).filter(|v| v.is_finite());
        let anchor_right = number("right").unwrap_or(content_width - 8.0);
        let max_x = (content_width - menu_width - 4.0).max(4.0);
        let x = (anchor_right - menu_width).round().clamp(4.0, max_x);
        let y = number("bottom").map(|v| (v + 2.0).round()).unwrap_or(win::TITLEBAR_HEIGHT);
        let mut origin = POINT::default();
        unsafe {
            let _ = ClientToScreen(self.main_hwnd, &mut origin);
        }
        let screen_x = origin.x + (x * scale).round() as i32;
        let screen_y = origin.y + (y * scale).round() as i32;
        let command = win::popup_menu(menu, self.main_hwnd, screen_x, screen_y);
        self.dispatch_menu_command(command);
    }

    fn popup_tray_menu(&mut self, x: i32, y: i32) {
        let Some(menu) = self.build_tray_menu() else { return; };
        let command = if x == 0 && y == 0 {
            win::menu_at_cursor(menu, self.main_hwnd)
        } else {
            win::popup_menu(menu, self.main_hwnd, x, y)
        };
        self.dispatch_menu_command(command);
    }

    fn dispatch_menu_command(&mut self, id: u32) {
        match id {
            1001 => self.nav_reload(),
            1002 => self.nav_back(),
            1003 => self.nav_forward(),
            1004 => self.nav_home(),
            1005 => self.toggle_fullscreen(),
            1010 => self.zoom_in(),
            1011 => self.zoom_out(),
            1012 => self.zoom_reset(),
            1020 => {
                let value = !self.config.track_notifications;
                self.set_track_notifications(value);
            }
            1021 => {
                let value = !self.config.close_to_tray;
                self.set_close_to_tray(value);
            }
            1030 | 3002 => self.begin_login(),
            1031 | 3003 | 2021 => self.begin_browser_login(),
            1032 | 3001 => self.do_logout(),
            1040 => win::show_about(self.main_hwnd),
            2001 => self.show_main_window(),
            2010 => self.send_media_command("toggle"),
            2011 => self.send_media_command("next"),
            2012 => self.send_media_command("prev"),
            2020 => {
                if self.auth.state.logged_in() {
                    self.do_logout();
                } else {
                    self.begin_login();
                }
            }
            2022 => {
                let value = !self.config.close_to_tray;
                self.set_close_to_tray(value);
            }
            2023 => {
                let value = !self.config.track_notifications;
                self.set_track_notifications(value);
            }
            2099 => self.request_quit(),
            _ => {}
        }
    }

    fn on_window_event(&mut self, event: WindowEvent<'_>) {
        match event {
            WindowEvent::Resized(_) => {
                self.layout_webviews();
                let maximized = self.window.is_maximized();
                if maximized != self.last_maximized {
                    self.last_maximized = maximized;
                    self.publish_window_state();
                }
                self.schedule_save_window_state();
                self.update_webview_memory_levels();
            }
            WindowEvent::Moved(_) => self.schedule_save_window_state(),
            WindowEvent::CloseRequested => self.on_main_close_requested(),
            WindowEvent::Focused(true) => {
                self.update_webview_memory_levels();
                self.auth_refresh(true, None);
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                self.layout_webviews();
                self.schedule_save_window_state();
            }
            _ => {}
        }
    }

    fn on_login_window_event(&mut self, event: WindowEvent<'_>) {
        match event {
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.layout_login_webview();
            }
            WindowEvent::CloseRequested => self.close_login_flow(),
            _ => {}
        }
    }
}

/* -------------------------------------------------------------------------- */
/* Геометрия окон                                                             */
/* -------------------------------------------------------------------------- */

#[derive(Clone, Copy)]
struct WorkArea {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

fn monitor_work_area(monitor: &MonitorHandle) -> WorkArea {
    let scale = monitor.scale_factor();
    let pos = monitor.position();
    let size = monitor.size();
    let fallback = RECT {
        left: pos.x,
        top: pos.y,
        right: pos.x + size.width as i32,
        bottom: pos.y + size.height as i32,
    };
    let mut info = MONITORINFO::default();
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let rect = unsafe {
        if GetMonitorInfoW(HMONITOR(monitor.hmonitor() as _), &mut info).as_bool() {
            info.rcWork
        } else {
            fallback
        }
    };
    WorkArea {
        x: (rect.left as f64 / scale).round() as i32,
        y: (rect.top as f64 / scale).round() as i32,
        width: ((rect.right - rect.left) as f64 / scale).round() as i32,
        height: ((rect.bottom - rect.top) as f64 / scale).round() as i32,
    }
}

fn initial_size<T>(target: &EventLoopWindowTarget<T>, config: &store::Config) -> (i32, i32) {
    let work = target.primary_monitor().map(|m| monitor_work_area(&m)).unwrap_or(WorkArea {
        x: 0,
        y: 0,
        width: 1440,
        height: 900,
    });
    let width = config.window.width.max(1024).min(work.width.max(800));
    let height = config.window.height.max(640).min(work.height.max(600));
    (width, height)
}

fn position_main_window(window: &Window, config: &store::Config, width: i32, height: i32) {
    let mut saved_position = None;
    if let (Some(x), Some(y)) = (config.window.x, config.window.y) {
        let visible = window.available_monitors().any(|monitor| {
            let area = monitor_work_area(&monitor);
            let ix = (x + width).min(area.x + area.width) - x.max(area.x);
            let iy = (y + height).min(area.y + area.height) - y.max(area.y);
            ix >= 100 && iy >= 60
        });
        if visible {
            saved_position = Some((x, y));
        }
    }
    let (x, y) = saved_position.unwrap_or_else(|| {
        let work = window.primary_monitor().map(|m| monitor_work_area(&m)).unwrap_or(WorkArea {
            x: 0,
            y: 0,
            width: 1440,
            height: 900,
        });
        (
            work.x + ((work.width - width) / 2).max(0),
            work.y + ((work.height - height) / 2).max(0),
        )
    });
    window.set_outer_position(LogicalPosition::new(x, y));
}

fn child_rects(window: &Window) -> (wry::Rect, wry::Rect) {
    let inner = window.inner_size();
    let scale = window.scale_factor();
    let top = ((win::TITLEBAR_HEIGHT * scale).round() as i32).min(inner.height as i32).max(0);
    let shell = wry::Rect {
        position: PhysicalPosition::new(0, 0).into(),
        size: PhysicalSize::new(inner.width, top as u32).into(),
    };
    let site = wry::Rect {
        position: PhysicalPosition::new(0, top).into(),
        size: PhysicalSize::new(inner.width, (inner.height as i32 - top).max(0) as u32).into(),
    };
    (shell, site)
}

fn fatal(message: &str) -> ! {
    log(&format!("[fatal] {message}"));
    win::message_box(HWND::default(), win::APP_TITLE, message, true);
    std::process::exit(1);
}

/* -------------------------------------------------------------------------- */
/* Точка входа                                                                */
/* -------------------------------------------------------------------------- */

fn main() {
    win::init_process();
    let args: Vec<String> = env::args().collect();
    let hidden = args.iter().any(|arg| arg == "--hidden");
    let no_tray = args.iter().any(|arg| arg == "--no-tray");
    let dev = args.iter().any(|arg| arg == "--dev");

    let Some(_single_instance) = win::acquire_single_instance(SINGLE_INSTANCE_MESSAGE) else {
        return;
    };

    let data_dir = data_dir();
    if let Err(err) = fs::create_dir_all(&data_dir) {
        fatal(&format!("Не удалось создать папку данных приложения:\n{err}"));
    }
    let config_path = data_dir.join("config.json");
    let config = store::load(&config_path);
    log(&format!(
        "[app] starting {} {}, pid={}, hidden={}, no-tray={}, dev={}",
        win::APP_TITLE,
        win::APP_VERSION,
        std::process::id(),
        hidden,
        no_tray,
        dev
    ));

    let mut event_loop_builder = EventLoopBuilder::<UserEvent>::with_user_event();
    let taskbar_message = unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) };
    // tao принимает Win32 message hook до создания цикла, а proxy появляется
    // только после build(). OnceCell связывает эти две фазы без глобального
    // изменяемого состояния.
    let proxy_slot = Rc::new(OnceCell::<EventLoopProxy<UserEvent>>::new());
    let hook_proxy_slot = proxy_slot.clone();
    event_loop_builder.with_msg_hook(move |raw| {
        let Some(proxy) = hook_proxy_slot.get() else {
            return false;
        };
        let msg = unsafe { &*(raw as *const MSG) };
        match msg.message {
            tray::TRAY_CALLBACK_MESSAGE => {
                let event = (msg.lParam.0 as u32) & 0xffff;
                let packed = msg.wParam.0 as u32;
                let x = (packed & 0xffff) as u16 as i16 as i32;
                let y = ((packed >> 16) & 0xffff) as u16 as i16 as i32;
                let _ = proxy.send_event(UserEvent::Tray { event, x, y });
                true
            }
            WM_HOTKEY => {
                let _ = proxy.send_event(UserEvent::Hotkey(msg.wParam.0 as i32));
                true
            }
            WM_COMMAND => {
                let packed = msg.wParam.0 as u32;
                if (packed >> 16) == THBN_CLICKED {
                    let _ = proxy.send_event(UserEvent::Thumb(packed & 0xffff));
                    true
                } else {
                    false
                }
            }
            SINGLE_INSTANCE_MESSAGE => {
                let _ = proxy.send_event(UserEvent::ShowWindow);
                true
            }
            message if message == taskbar_message => {
                let _ = proxy.send_event(UserEvent::TaskbarReady);
                true
            }
            _ => false,
        }
    });
    let event_loop = event_loop_builder.build();
    let proxy = event_loop.create_proxy();
    let _ = proxy_slot.set(proxy.clone());
    let timer_tx = spawn_timer_thread(proxy.clone());

    let (width, height) = initial_size(&event_loop, &config);
    let tao_theme = if config.theme == "light" { TaoTheme::Light } else { TaoTheme::Dark };
    let background = if config.theme == "light" {
        (255, 255, 255, 255)
    } else {
        (0, 0, 0, 255)
    };
    let builder = WindowBuilder::new()
        .with_title(win::APP_TITLE)
        .with_inner_size(LogicalSize::new(width, height))
        .with_min_inner_size(LogicalSize::new(1024, 640))
        .with_visible(false)
        .with_focused(false)
        .with_decorations(false)
        .with_resizable(true)
        .with_undecorated_shadow(true)
        .with_window_icon(Icon::from_rgba(APP_ICON_64.to_vec(), 64, 64).ok())
        .with_background_color(background)
        .with_theme(Some(tao_theme));
    let window = builder.build(&event_loop).unwrap_or_else(|err| {
        fatal(&format!("Не удалось создать главное окно:\n{err}"));
    });
    position_main_window(&window, &config, width, height);
    if config.window.maximized {
        window.set_maximized(true);
    }
    let main_hwnd = win::hwnd_of(&window);
    let webview_data_dir = data_dir.join("webview2");

    let app = Rc::new_cyclic(|weak: &Weak<RefCell<App>>| {
        let (shell_bounds, site_bounds) = child_rects(&window);
        let shell_wv = webview::build_shell(&window, weak.clone(), &webview_data_dir, dev, shell_bounds)
            .unwrap_or_else(|err| fatal(&format!("Не удалось запустить WebView2:\n{err}")));
        let env = shell_wv.environment();
        let site_wv = webview::build_site(
            &window,
            weak.clone(),
            &env,
            dev,
            site_bounds,
            &config.theme,
        )
        .unwrap_or_else(|err| fatal(&format!("Не удалось открыть встроенный сайт:\n{err}")));
        ads::install_ad_blocker(&site_wv, &env);
        let tray = if no_tray {
            None
        } else {
            Some(Tray::create(main_hwnd, APP_ICON_32, "МТС Музыка — неофициальный клиент"))
        };
        let media_keys = if config.media_keys {
            Some(MediaKeys::register(main_hwnd))
        } else {
            None
        };
        RefCell::new(App {
            window,
            shell_wv,
            site_wv,
            env,
            main_hwnd,
            proxy: proxy.clone(),
            weak: weak.clone(),
            data_dir: data_dir.clone(),
            config_path: config_path.clone(),
            theme: config.theme.clone(),
            zoom: config.zoom_factor,
            fullscreen: false,
            is_quitting: false,
            exit_requested: false,
            shell_ready: false,
            last_maximized: config.window.maximized,
            site_loading: true,
            site_error: None,
            site_pending_url: win::SITE_URL.into(),
            auth: AuthRuntime::default(),
            login: None,
            login_phase: LoginPhase::idle(),
            login_fallback_error: String::new(),
            login_fallback_clicked: false,
            browser_login: None,
            pending_token_inject: None,
            media: MediaState::default(),
            current_track_key: String::new(),
            pending_track_notify: false,
            notified_track_key: String::new(),
            tray,
            media_keys,
            taskbar: Taskbar::new(main_hwnd),
            timer_tx,
            timer_seq: 0,
            timers: HashMap::new(),
            config,
            dev,
        })
    });

    {
        let mut app_mut_ref = app.borrow_mut();
        app_mut_ref.sync_tray_tooltip();
        app_mut_ref.update_webview_memory_levels();
        app_mut_ref.schedule_timer(TimerKey::AuthPeriodic, AUTH_POLL_INTERVAL);
        if !hidden {
            app_mut_ref.window.set_visible(true);
            app_mut_ref.window.set_focus();
        }
    }

    let app_for_loop = app.clone();
    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(user_event) => {
                let mut app = app_for_loop.borrow_mut();
                match user_event {
                    UserEvent::Timer(key, seq) => app.on_timer(key, seq),
                    UserEvent::ShowWindow => app.show_main_window(),
                    UserEvent::Tray { event, x, y } => app.on_tray_event(event, x, y),
                    UserEvent::Hotkey(id) => app.on_hotkey(id),
                    UserEvent::Thumb(button) => app.on_thumb_button(button),
                    UserEvent::TaskbarReady => {
                        app.taskbar.on_taskbar_button_created();
                        app.sync_taskbar();
                    }
                    UserEvent::OpenLogin(url) => app.open_login_window(target, url),
                    UserEvent::BrowserLogin(event) => app.on_browser_login_event(event),
                }
            }
            Event::WindowEvent { window_id, event, .. } => {
                let mut app = app_for_loop.borrow_mut();
                if window_id == app.window.id() {
                    app.on_window_event(event);
                } else if app.login_window_id() == Some(window_id) {
                    app.on_login_window_event(event);
                }
            }
            _ => {}
        }
        if app_for_loop.borrow().exit_requested {
            *control_flow = ControlFlow::Exit;
        }
    });
}

// Ссылки на типы, используемые в сигнатурах обработчиков; оставляем импорты
// очевидными для читателя и rustdoc.
#[allow(dead_code)]
fn _type_markers(_: WPARAM, _: HANDLE, _: EventLoopProxy<UserEvent>, _: Rc<RefCell<App>>, _: Value) {
    let _ = json!(null);
}
