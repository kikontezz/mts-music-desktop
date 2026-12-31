//! Media-session state mirrored from the page's Media Session API, media key
//! hotkeys and the Windows taskbar thumbnail toolbar (prev / play-pause / next).

use serde::Serialize;
use serde_json::Value;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Controls::{
    ImageList_Create, ImageList_Destroy, ImageList_ReplaceIcon, HIMAGELIST, ILC_COLOR32, ILC_MASK,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE,
    VK_MEDIA_PREV_TRACK,
};
use windows::Win32::UI::Shell::{
    ITaskbarList3, TaskbarList, THUMBBUTTON, THBF_DISABLED,
    THBF_ENABLED, THB_BITMAP, THB_FLAGS, THB_TOOLTIP,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, HICON, SM_CXSMICON, SM_CYSMICON};

use crate::win::{destroy_icon, icon_from_rgba, utf16_fixed};
use crate::{log, APP_ICON_PREV, APP_ICON_NEXT, APP_ICON_PLAY, APP_ICON_PAUSE};

/* -------------------------------------------------------------------------- */
/* Media state                                                                */
/* -------------------------------------------------------------------------- */

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Artwork {
    pub src: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct MediaMetadata {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub artwork: Vec<Artwork>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct MediaState {
    #[serde(rename = "playbackState")]
    pub playback_state: String,
    pub metadata: Option<MediaMetadata>,
    pub actions: Vec<String>,
}

impl Default for MediaState {
    fn default() -> Self {
        Self {
            playback_state: "none".into(),
            metadata: None,
            actions: Vec::new(),
        }
    }
}

impl MediaState {
    pub fn is_playing(&self) -> bool {
        self.playback_state == "playing"
    }

    pub fn can_prev(&self) -> bool {
        self.actions.iter().any(|a| a == "previoustrack")
    }

    pub fn can_next(&self) -> bool {
        self.actions.iter().any(|a| a == "nexttrack")
    }

    pub fn can_toggle(&self) -> bool {
        self.actions.iter().any(|a| a == "play" || a == "pause")
    }

    pub fn track_key(&self) -> String {
        match &self.metadata {
            Some(meta) => format!("{}\u{0}{}", meta.title, meta.artist),
            None => String::new(),
        }
    }
}

fn string_field(obj: &Value, key: &str, max_chars: usize) -> String {
    obj.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.chars().take(max_chars).collect())
        .unwrap_or_default()
}

pub fn normalize_media(payload: &Value) -> MediaState {
    let obj = payload.as_object();
    let metadata = obj
        .and_then(|o| o.get("metadata"))
        .and_then(|v| v.as_object())
        .and_then(|m| {
            let title = string_field(&Value::Object(m.clone()), "title", 300);
            let artist = string_field(&Value::Object(m.clone()), "artist", 300);
            let album = string_field(&Value::Object(m.clone()), "album", 300);
            let artwork = m
                .get("artwork")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.get("src").and_then(|s| s.as_str()))
                        .filter(|src| src.starts_with("http://") || src.starts_with("https://"))
                        .take(6)
                        .map(|src| Artwork {
                            src: src.chars().take(2000).collect(),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if title.is_empty() && artist.is_empty() && album.is_empty() {
                None
            } else {
                Some(MediaMetadata {
                    title,
                    artist,
                    album,
                    artwork,
                })
            }
        });

    let playback_state = match obj
        .and_then(|o| o.get("playbackState"))
        .and_then(|v| v.as_str())
    {
        Some("playing") => "playing",
        Some("paused") => "paused",
        _ => "none",
    }
    .to_string();

    let allowed = ["play", "pause", "previoustrack", "nexttrack", "seekto", "stop"];
    let mut actions: Vec<String> = Vec::new();
    if let Some(items) = obj.and_then(|o| o.get("actions")).and_then(|v| v.as_array()) {
        for item in items {
            if let Some(action) = item.as_str() {
                if allowed.contains(&action) && !actions.iter().any(|a| a == action) {
                    actions.push(action.to_string());
                }
            }
        }
    }

    MediaState {
        playback_state,
        metadata,
        actions,
    }
}

/* -------------------------------------------------------------------------- */
/* Global media keys                                                          */
/* -------------------------------------------------------------------------- */

pub const HOTKEY_TOGGLE: i32 = 1;
pub const HOTKEY_NEXT: i32 = 2;
pub const HOTKEY_PREV: i32 = 3;

pub struct MediaKeys {
    hwnd: HWND,
    registered: Vec<i32>,
}

impl MediaKeys {
    pub fn register(hwnd: HWND) -> Self {
        let mut keys = Self {
            hwnd,
            registered: Vec::new(),
        };
        let bindings = [
            (HOTKEY_TOGGLE, VK_MEDIA_PLAY_PAUSE),
            (HOTKEY_NEXT, VK_MEDIA_NEXT_TRACK),
            (HOTKEY_PREV, VK_MEDIA_PREV_TRACK),
        ];
        for (id, vk) in bindings {
            let ok = unsafe { RegisterHotKey(Some(hwnd), id, HOT_KEY_MODIFIERS(0), vk.0 as u32) };
            if ok.is_ok() {
                keys.registered.push(id);
            }
        }
        if keys.registered.is_empty() {
            log("[hotkeys] media keys are owned by another application");
        }
        keys
    }

    pub fn unregister(&mut self) {
        for id in self.registered.drain(..) {
            unsafe {
                let _ = UnregisterHotKey(Some(self.hwnd), id);
            }
        }
    }
}

impl Drop for MediaKeys {
    fn drop(&mut self) {
        self.unregister();
    }
}

/* -------------------------------------------------------------------------- */
/* Taskbar thumbnail toolbar                                                  */
/* -------------------------------------------------------------------------- */

const THUMB_PREV: u32 = 1;
const THUMB_TOGGLE: u32 = 2;
const THUMB_NEXT: u32 = 3;

// Image indices in the HIMAGELIST.
const IMG_PREV: u32 = 0;
const IMG_NEXT: u32 = 1;
const IMG_PLAY: u32 = 2;
const IMG_PAUSE: u32 = 3;

pub struct Taskbar {
    hwnd: HWND,
    list: Option<ITaskbarList3>,
    image_list: Option<HIMAGELIST>,
    attached: bool,
    ready: bool,
    last_state: Option<(bool, bool, bool, bool)>,
}

impl Taskbar {
    pub fn new(hwnd: HWND) -> Self {
        let list = unsafe {
            CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
                .ok()
                .and_then(|list| {
                    if list.HrInit().is_ok() {
                        Some(list)
                    } else {
                        None
                    }
                })
        };
        if list.is_none() {
            log("[thumbar] ITaskbarList3 is unavailable");
        }
        Self {
            hwnd,
            list,
            image_list: None,
            attached: false,
            ready: false,
            last_state: None,
        }
    }

    /// Called on `TaskbarButtonCreated`. The taskbar button is recreated from
    /// scratch after Explorer restarts, so the buttons have to be added again.
    pub fn on_taskbar_button_created(&mut self) {
        self.attached = false;
        self.ready = true;
        self.last_state = None;
        if let Some(image_list) = self.image_list.take() {
            unsafe {
                let _ = ImageList_Destroy(Some(image_list));
            }
        }
    }

    fn ensure_image_list(&mut self) -> bool {
        if self.image_list.is_some() {
            return true;
        }
        let cx = unsafe { GetSystemMetrics(SM_CXSMICON) };
        let cy = unsafe { GetSystemMetrics(SM_CYSMICON) };
        let images: [(&[u8], u32); 4] = [
            (APP_ICON_PREV, IMG_PREV),
            (APP_ICON_NEXT, IMG_NEXT),
            (APP_ICON_PLAY, IMG_PLAY),
            (APP_ICON_PAUSE, IMG_PAUSE),
        ];
        let list = unsafe { ImageList_Create(cx, cy, ILC_COLOR32 | ILC_MASK, images.len() as i32, 0) };
        if list.is_invalid() {
            return false;
        }
        for (rgba, index) in images {
            let Some(icon) = icon_from_rgba(rgba, 32) else {
                continue;
            };
            unsafe {
                // ImageList_ReplaceIcon copies the icon; index -1 appends.
                let _ = ImageList_ReplaceIcon(list, index as i32, icon);
            }
            destroy_icon(icon);
        }
        self.image_list = Some(list);
        true
    }

    fn make_buttons(media: &MediaState) -> [THUMBBUTTON; 3] {
        let playing = media.is_playing();
        let defs = [
            (THUMB_PREV, IMG_PREV, "Предыдущий трек", media.can_prev()),
            (
                THUMB_TOGGLE,
                if playing { IMG_PAUSE } else { IMG_PLAY },
                if playing { "Пауза" } else { "Воспроизвести" },
                media.can_toggle(),
            ),
            (THUMB_NEXT, IMG_NEXT, "Следующий трек", media.can_next()),
        ];
        defs.map(|(id, bitmap, tip, enabled)| THUMBBUTTON {
            dwMask: THB_BITMAP | THB_TOOLTIP | THB_FLAGS,
            iId: id,
            iBitmap: bitmap,
            hIcon: HICON::default(),
            szTip: utf16_fixed(tip),
            dwFlags: if enabled { THBF_ENABLED } else { THBF_DISABLED },
        })
    }

    /// Update the taskbar buttons for the current media state. Safe to call at
    /// any time; it is a no-op until Windows reports the taskbar button.
    pub fn sync(&mut self, media: &MediaState) {
        if !self.ready {
            return;
        }
        if self.list.is_none() {
            return;
        }
        let state = (media.is_playing(), media.can_prev(), media.can_toggle(), media.can_next());
        if self.attached && self.last_state == Some(state) {
            return;
        }
        if !self.attached && !self.ensure_image_list() {
            return;
        }
        let Some(list) = self.list.as_ref() else {
            return;
        };
        let buttons = Self::make_buttons(media);
        unsafe {
            if !self.attached {
                let Some(images) = self.image_list else {
                    return;
                };
                if list.ThumbBarSetImageList(self.hwnd, images).is_err() {
                    return;
                }
                // Attach once; if adding fails (for example because the taskbar
                // has already been recreated), still allow UpdateButtons below.
                let added = list.ThumbBarAddButtons(self.hwnd, &buttons);
                self.attached = added.is_ok();
                if self.attached {
                    self.last_state = Some(state);
                } else {
                    log("[thumbar] ThumbBarAddButtons failed; trying update");
                }
                if self.attached {
                    return;
                }
            }
            match list.ThumbBarUpdateButtons(self.hwnd, &buttons) {
                Ok(()) => self.last_state = Some(state),
                Err(err) => log(&format!("[thumbar] update failed: {err}")),
            }
        }
    }
}

impl Drop for Taskbar {
    fn drop(&mut self) {
        if let Some(image_list) = self.image_list.take() {
            unsafe {
                let _ = ImageList_Destroy(Some(image_list));
            }
        }
    }
}
