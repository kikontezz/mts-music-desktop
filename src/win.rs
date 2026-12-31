//! Small Win32 helpers shared by the rest of the application.

use std::ffi::c_void;
use tao::window::Window;
use url::Url;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HGDIOBJ,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{SetCurrentProcessExplicitAppUserModelID, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    MessageBoxW, PostMessageW, SetForegroundWindow, SetWindowLongPtrW,
    TrackPopupMenuEx, GWLP_HWNDPARENT, HICON, HMENU, HWND_BROADCAST, ICONINFO, MB_ICONINFORMATION,
    MB_ICONWARNING, MB_OK, MENU_ITEM_FLAGS, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_NULL,
};
use wry::raw_window_handle::{HasWindowHandle, RawWindowHandle};

pub const SITE_URL: &str = "https://music.mts.ru/";
pub const SITE_HOST: &str = "music.mts.ru";
pub const AUTH_HOST: &str = "login.mts.ru";
pub const APP_TITLE: &str = "МТС Музыка";
pub const APP_VERSION: &str = "1.0.0";
pub const TITLEBAR_HEIGHT: f64 = 40.0;
pub const UNOFFICIAL_NOTICE: &str = "Неофициальный десктопный клиент сервиса «МТС Музыка» (КИОН Музыка). Не является продуктом или официальным приложением ПАО «МТС» / «КИОН».";

pub fn hwnd_of(window: &Window) -> HWND {
    match window.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => HWND(handle.hwnd.get() as *mut c_void),
        _ => HWND::default(),
    }
}

pub fn set_owner(window: &Window, owner: HWND) {
    if owner.0.is_null() {
        return;
    }
    unsafe {
        SetWindowLongPtrW(hwnd_of(window), GWLP_HWNDPARENT, owner.0 as isize);
    }
}

/// Truncate to at most `max` characters (Unicode scalar values), appending an
/// ellipsis when something was cut off.
pub fn truncate(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub fn utf16_fixed<const N: usize>(text: &str) -> [u16; N] {
    let mut buf = [0u16; N];
    for (slot, unit) in buf.iter_mut().take(N.saturating_sub(1)).zip(text.encode_utf16()) {
        *slot = unit;
    }
    buf
}

/// Копирует строку, выделенную WebView2 через CoTaskMemAlloc, и сразу
/// освобождает исходный буфер.
pub unsafe fn take_pwstr(value: PWSTR) -> String {
    if value.is_null() {
        return String::new();
    }
    let text = unsafe { value.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(value.0 as *const c_void)) };
    text
}

/* -------------------------------------------------------------------------- */
/* URLs / navigation policy                                                   */
/* -------------------------------------------------------------------------- */

pub fn is_site_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == SITE_HOST || host == "www.music.mts.ru"
}

pub fn is_site_url(raw: &str) -> bool {
    match Url::parse(raw) {
        Ok(u) => {
            matches!(u.scheme(), "http" | "https") && u.host_str().map(is_site_host).unwrap_or(false)
        }
        Err(_) => false,
    }
}

pub fn is_allowed_login_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "mts.ru" || host.ends_with(".mts.ru")
}

pub fn is_logout_url(u: &Url) -> bool {
    u.host_str().map(|h| h.eq_ignore_ascii_case(AUTH_HOST)).unwrap_or(false)
        && u.path().to_ascii_lowercase().contains("/ui/logout")
}

pub fn is_mts_auth_url(u: &Url) -> bool {
    let Some(host) = u.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    if host == AUTH_HOST {
        return true;
    }
    if !host.ends_with(".mts.ru") || is_site_host(&host) {
        return false;
    }
    let path = u.path().to_ascii_lowercase();
    path.contains("/amserver/") || path.contains("/oauth/") || path.contains("/oauth2/")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiteNav {
    Allow,
    Deny,
    External(String),
    Login(String),
    Logout,
}

/// Policy for main-frame navigations of the embedded site view.
pub fn site_nav_policy(raw: &str) -> SiteNav {
    let Ok(u) = Url::parse(raw) else {
        // about:blank and friends are harmless internal states.
        return if raw.starts_with("about:") || raw.starts_with("data:") || raw.starts_with("blob:") {
            SiteNav::Allow
        } else {
            SiteNav::Deny
        };
    };
    if u.scheme() == "about" {
        return SiteNav::Allow;
    }
    if u.scheme() != "http" && u.scheme() != "https" {
        return SiteNav::Deny;
    }
    if is_logout_url(&u) {
        return SiteNav::Logout;
    }
    if is_mts_auth_url(&u) {
        return SiteNav::Login(raw.to_string());
    }
    if u.host_str().map(is_site_host).unwrap_or(false) {
        return SiteNav::Allow;
    }
    SiteNav::External(raw.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginNav {
    Allow,
    Deny,
    External(String),
}

/// Policy for navigations of the MTS ID login window.
pub fn login_nav_policy(raw: &str) -> LoginNav {
    let Ok(u) = Url::parse(raw) else {
        return LoginNav::Deny;
    };
    if u.scheme() == "about" || u.scheme() == "data" || u.scheme() == "blob" {
        return LoginNav::Allow;
    }
    if u.scheme() != "http" && u.scheme() != "https" {
        return LoginNav::Deny;
    }
    if u.host_str().map(is_allowed_login_host).unwrap_or(false) {
        LoginNav::Allow
    } else {
        LoginNav::External(raw.to_string())
    }
}

pub fn url_search_param(raw: &str, key: &str) -> Option<String> {
    Url::parse(raw)
        .ok()
        .and_then(|u| u.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned()))
}

pub fn url_has_search_param(raw: &str, key: &str) -> bool {
    Url::parse(raw)
        .ok()
        .map(|u| u.query_pairs().any(|(k, _)| k == key))
        .unwrap_or(false)
}

pub fn url_host(raw: &str) -> String {
    Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_pages_are_allowed_in_the_site_view() {
        assert_eq!(site_nav_policy("https://music.mts.ru/"), SiteNav::Allow);
        assert_eq!(
            site_nav_policy("https://www.music.mts.ru/playlist/123"),
            SiteNav::Allow
        );
    }

    #[test]
    fn mts_auth_pages_open_the_login_window() {
        let authorize = "https://login.mts.ru/amserver/oauth2/authorize?client_id=MTS_Music";
        assert!(matches!(site_nav_policy(authorize), SiteNav::Login(url) if url == authorize));
        assert!(matches!(
            site_nav_policy("https://sso.mts.ru/oauth2/token"),
            SiteNav::Login(_)
        ));
    }

    #[test]
    fn logout_goes_through_the_session_cleanup() {
        assert_eq!(
            site_nav_policy("https://login.mts.ru/amserver/UI/Logout"),
            SiteNav::Logout
        );
    }

    #[test]
    fn third_party_links_are_opened_externally() {
        assert_eq!(
            site_nav_policy("https://example.com/page"),
            SiteNav::External("https://example.com/page".to_string())
        );
        assert_eq!(site_nav_policy("javascript:alert(1)"), SiteNav::Deny);
        assert_eq!(site_nav_policy("about:blank"), SiteNav::Allow);
    }

    #[test]
    fn login_window_allows_only_mts_hosts() {
        assert_eq!(
            login_nav_policy("https://login.mts.ru/amserver/NUI/"),
            LoginNav::Allow
        );
        assert_eq!(
            login_nav_policy("https://music.mts.ru/"),
            LoginNav::Allow,
            "the site is allowed so the flow can return to it"
        );
        assert_eq!(
            login_nav_policy("https://evil.example/login.mts.ru"),
            LoginNav::External("https://evil.example/login.mts.ru".to_string())
        );
        assert_eq!(login_nav_policy("file:///C:/Windows/win.ini"), LoginNav::Deny);
    }

    #[test]
    fn url_helpers_parse_query_and_host() {
        assert_eq!(
            url_search_param("https://music.mts.ru/?status=error&x=1", "status").as_deref(),
            Some("error")
        );
        assert!(url_has_search_param(
            "https://music.mts.ru/?yatoken=abc",
            "yatoken"
        ));
        assert_eq!(url_host("https://Music.MTS.ru/"), "music.mts.ru");
        assert_eq!(url_host("not a url"), "");
    }

    #[test]
    fn truncation_respects_unicode() {
        assert_eq!(truncate("Привет, мир", 7), "Привет…");
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abc", 0), "");
    }
}

/* -------------------------------------------------------------------------- */
/* Shell integration                                                          */
/* -------------------------------------------------------------------------- */

pub fn init_process() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _ = SetCurrentProcessExplicitAppUserModelID(w!("app.mtsmusic.desktop"));
    }
}

/// Try to become the only running instance. Returns `None` when another
/// instance already owns the mutex (after asking it to show its window), or
/// the mutex handle that must stay alive for the lifetime of the process.
pub fn acquire_single_instance(show_message: u32) -> Option<HANDLE> {
    unsafe {
        match CreateMutexW(None, true, w!("Local\\MTSMusicDesktopRustSingleInstance")) {
            Ok(handle) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = PostMessageW(Some(HWND_BROADCAST), show_message, WPARAM(0), LPARAM(0));
                    None
                } else {
                    Some(handle)
                }
            }
            Err(_) => Some(HANDLE::default()),
        }
    }
}

pub fn open_external(url: &str) {
    if !(url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:")) {
        return;
    }
    let verb = w!("open");
    let target = HSTRING::from(url);
    unsafe {
        let _ = ShellExecuteW(
            None,
            verb,
            &target,
            PCWSTR::null(),
            PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        );
    }
}

pub fn message_box(hwnd: HWND, title: &str, text: &str, warning: bool) {
    let text = HSTRING::from(text);
    let caption = HSTRING::from(title);
    let flags = if warning {
        MB_OK | MB_ICONWARNING
    } else {
        MB_OK | MB_ICONINFORMATION
    };
    unsafe {
        MessageBoxW(Some(hwnd), &text, &caption, flags);
    }
}

pub fn show_about(hwnd: HWND) {
    let detail = format!(
        "{}\n\nВход выполняется только на официальной странице МТС ID (login.mts.ru). Приложение не запрашивает и не хранит логин и пароль — сохраняется только сессия сайта.\n\nПрава на сервис, контент и товарные знаки принадлежат их правообладателям.",
        UNOFFICIAL_NOTICE
    );
    message_box(hwnd, "О приложении", &format!("{APP_TITLE} {APP_VERSION}\n\n{detail}"), false);
}

/* -------------------------------------------------------------------------- */
/* Icons                                                                      */
/* -------------------------------------------------------------------------- */

pub fn icon_from_rgba(rgba: &[u8], size: u32) -> Option<HICON> {
    if rgba.len() < (size * size * 4) as usize || size == 0 {
        return None;
    }
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: -(size as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(dib.0));
            return None;
        }
        std::ptr::copy_nonoverlapping(rgba.as_ptr(), bits as *mut u8, (size * size * 4) as usize);
        let mask = CreateBitmap(size as i32, size as i32, 1, 1, None);
        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: dib,
        };
        let icon = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteObject(HGDIOBJ(mask.0));
        icon
    }
}

pub fn destroy_icon(icon: HICON) {
    if !icon.0.is_null() {
        unsafe {
            let _ = DestroyIcon(icon);
        }
    }
}

/* -------------------------------------------------------------------------- */
/* Menus                                                                      */
/* -------------------------------------------------------------------------- */

pub fn new_popup_menu() -> Option<HMENU> {
    unsafe { CreatePopupMenu().ok() }
}

pub fn append_menu_item(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, label: &str) {
    let text = HSTRING::from(label);
    unsafe {
        let _ = AppendMenuW(menu, flags, id, &text);
    }
}

pub fn append_separator(menu: HMENU) {
    unsafe {
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    }
}

pub fn item_flags(enabled: bool, checked: bool) -> MENU_ITEM_FLAGS {
    let mut flags = MF_STRING;
    if !enabled {
        flags |= MF_GRAYED;
    }
    if checked {
        flags |= MF_CHECKED;
    }
    flags
}

/// Pop up a menu at screen coordinates and return the chosen command id
/// (`0` when the menu was dismissed).
pub fn popup_menu(menu: HMENU, hwnd: HWND, x: i32, y: i32) -> u32 {
    unsafe {
        let _ = SetForegroundWindow(hwnd);
        let result = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY).0,
            x,
            y,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        result.0 as u32
    }
}

pub fn menu_at_cursor(menu: HMENU, hwnd: HWND) -> u32 {
    let mut point = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut point);
    }
    popup_menu(menu, hwnd, point.x, point.y)
}

/* -------------------------------------------------------------------------- */
/* Error descriptions                                                         */
/* -------------------------------------------------------------------------- */

/// Human-readable description for a WebView2 navigation failure.
pub fn describe_site_error(status: COREWEBVIEW2_WEB_ERROR_STATUS) -> (&'static str, String) {
    if status == COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED
    {
        return (
            "Нет подключения к интернету",
            "Не удалось связаться с music.mts.ru. Проверьте подключение к интернету и попробуйте снова.".into(),
        );
    }
    if status == COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_ERROR_HTTP_INVALID_SERVER_RESPONSE
    {
        return (
            "Сервер недоступен",
            "Не удалось подключиться к music.mts.ru. Возможно, сервер временно недоступен или соединение блокируется.".into(),
        );
    }
    if status == COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_CLIENT_CERTIFICATE_CONTAINS_ERRORS
    {
        return (
            "Ошибка защищённого соединения",
            "Не удалось установить защищённое соединение с music.mts.ru. Проверьте дату и время на компьютере.".into(),
        );
    }
    (
        "Не удалось загрузить страницу",
        "Проверьте подключение к интернету и попробуйте снова.".into(),
    )
}

/// Message for a failed load of an MTS ID login page.
pub fn describe_login_error(status: COREWEBVIEW2_WEB_ERROR_STATUS) -> String {
    if status == COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED
    {
        "Нет подключения к интернету. Проверьте подключение и попробуйте снова.".into()
    } else if status == COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED
        || status == COREWEBVIEW2_WEB_ERROR_STATUS_ERROR_HTTP_INVALID_SERVER_RESPONSE
    {
        "Не удалось подключиться к серверу МТС. Проверьте подключение и попробуйте ещё раз.".into()
    } else {
        "Не удалось загрузить страницу входа. Проверьте подключение к интернету и попробуйте ещё раз.".into()
    }
}
