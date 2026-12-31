//! Native notification-area icon (Shell_NotifyIconW) with balloon support.

use windows::core::HSTRING;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO,
    NIIF_NOSOUND, NIIF_RESPECT_QUIET_TIME, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NIN_BALLOONUSERCLICK, NIN_SELECT, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::{HICON, WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP};

use crate::win::{destroy_icon, icon_from_rgba, truncate, utf16_fixed};

pub const TRAY_CALLBACK_MESSAGE: u32 = 0x8000 + 1; // WM_APP + 1
pub const TRAY_ICON_ID: u32 = 1;
const NIN_KEYSELECT: u32 = 1025;

pub struct Tray {
    hwnd: HWND,
    icon: HICON,
    available: bool,
    tooltip: String,
}

impl Tray {
    pub fn create(hwnd: HWND, icon_rgba: &[u8], tooltip: &str) -> Self {
        let icon = icon_from_rgba(icon_rgba, 32).or_else(|| icon_from_rgba(icon_rgba, 64));
        let mut tray = Self {
            hwnd,
            icon: icon.unwrap_or_default(),
            available: false,
            tooltip: tooltip.to_string(),
        };
        if tray.icon.0.is_null() || hwnd.0.is_null() {
            return tray;
        }
        let mut nid = tray.base_icon();
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        nid.uCallbackMessage = TRAY_CALLBACK_MESSAGE;
        nid.szTip = utf16_fixed(&truncate(tooltip, 120));
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
        if !added.as_bool() {
            return tray;
        }
        // Switch to version 4 so click events carry the cursor position and
        // balloon clicks arrive as NIN_BALLOONUSERCLICK.
        let mut version = tray.base_icon();
        version.uCallbackMessage = TRAY_CALLBACK_MESSAGE;
        version.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        unsafe {
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &version);
        }
        tray.available = true;
        tray
    }

    fn base_icon(&self) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW::default();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = self.hwnd;
        nid.uID = TRAY_ICON_ID;
        nid.hIcon = self.icon;
        nid
    }

    pub fn is_available(&self) -> bool {
        self.available
    }

    pub fn set_tooltip(&mut self, tip: &str) {
        if !self.available || tip == self.tooltip {
            return;
        }
        self.tooltip = tip.to_string();
        let mut nid = self.base_icon();
        nid.uFlags = NIF_TIP | NIF_SHOWTIP;
        nid.szTip = utf16_fixed(&truncate(tip, 120));
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    /// Show a native balloon notification. Used for "still running in tray"
    /// hints and for now-playing announcements (silent, with the app icon).
    pub fn balloon(&self, title: &str, body: &str) {
        if !self.available {
            return;
        }
        let mut nid = self.base_icon();
        nid.uFlags = NIF_INFO;
        nid.szInfoTitle = utf16_fixed::<64>(&truncate(title, 120));
        nid.szInfo = utf16_fixed::<256>(&truncate(body, 200));
        nid.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME;
        nid.Anonymous.uTimeout = 10_000;
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if self.available {
            let nid = self.base_icon();
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.available = false;
        }
        if !self.icon.0.is_null() {
            destroy_icon(self.icon);
            self.icon = HICON::default();
        }
    }
}

/// Returns true when a tray callback event should bring the main window up.
pub fn is_activate_event(event: u32) -> bool {
    event == NIN_SELECT
        || event == NIN_KEYSELECT
        || event == NIN_BALLOONUSERCLICK
        || event == WM_LBUTTONUP
        || event == WM_LBUTTONDBLCLK
}

/// Returns true when a tray callback event should open the context menu.
pub fn is_menu_event(event: u32) -> bool {
    event == WM_CONTEXTMENU || event == WM_RBUTTONUP
}

// Keep the wide-string helper referenced in case future balloon code needs it.
#[allow(dead_code)]
fn _wide(s: &str) -> HSTRING {
    HSTRING::from(s)
}
