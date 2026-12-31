//! Persistent configuration stored as JSON in `%APPDATA%\MTS Music\config.json`.
//! The file format is compatible with the Electron version of the app.

use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowConfig {
    pub width: i32,
    pub height: i32,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub maximized: bool,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            width: 1440,
            height: 900,
            x: None,
            y: None,
            maximized: false,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub window: WindowConfig,
    pub close_to_tray: bool,
    pub tray_hint_shown: bool,
    pub track_notifications: bool,
    pub media_keys: bool,
    pub zoom_factor: f64,
    pub theme: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            window: WindowConfig::default(),
            close_to_tray: true,
            tray_hint_shown: false,
            track_notifications: true,
            media_keys: true,
            zoom_factor: 1.0,
            theme: "dark".into(),
        }
    }
}

fn round_num(v: Option<&Value>, fallback: i32) -> i32 {
    match v.and_then(|x| x.as_f64()) {
        Some(n) if n.is_finite() => n.round() as i32,
        _ => fallback,
    }
}

fn opt_num(v: Option<&Value>) -> Option<i32> {
    match v.and_then(|x| x.as_f64()) {
        Some(n) if n.is_finite() => Some(n.round() as i32),
        _ => None,
    }
}

pub fn sanitize_window(raw: Option<&Value>) -> WindowConfig {
    let obj = raw.and_then(|v| v.as_object());
    let get = |key: &str| obj.and_then(|o| o.get(key));
    WindowConfig {
        width: round_num(get("width"), 1440).max(600),
        height: round_num(get("height"), 900).max(400),
        x: opt_num(get("x")),
        y: opt_num(get("y")),
        maximized: get("maximized").and_then(|v| v.as_bool()).unwrap_or(false),
    }
}

pub fn sanitize(raw: Option<&Value>) -> Config {
    let mut cfg = Config::default();
    let Some(obj) = raw.and_then(|v| v.as_object()) else {
        return cfg;
    };
    cfg.window = sanitize_window(obj.get("window"));
    if let Some(v) = obj.get("closeToTray").and_then(|v| v.as_bool()) {
        cfg.close_to_tray = v;
    }
    if let Some(v) = obj.get("trayHintShown").and_then(|v| v.as_bool()) {
        cfg.tray_hint_shown = v;
    }
    if let Some(v) = obj.get("trackNotifications").and_then(|v| v.as_bool()) {
        cfg.track_notifications = v;
    }
    if let Some(v) = obj.get("mediaKeys").and_then(|v| v.as_bool()) {
        cfg.media_keys = v;
    }
    if let Some(v) = obj.get("zoomFactor").and_then(|v| v.as_f64()) {
        if v.is_finite() {
            cfg.zoom_factor = (((v * 100.0).round() / 100.0).clamp(0.5, 2.0) * 100.0).round() / 100.0;
        }
    }
    if let Some(v) = obj.get("theme").and_then(|v| v.as_str()) {
        if v == "light" || v == "dark" {
            cfg.theme = v.to_string();
        }
    }
    cfg
}

pub fn load(path: &Path) -> Config {
    match fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(value) => sanitize(Some(&value)),
            Err(_) => Config::default(),
        },
        Err(_) => Config::default(),
    }
}

pub fn save(path: &Path, cfg: &Config) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    match serde_json::to_string_pretty(cfg) {
        Ok(json) => {
            // Write to a temporary file first so a crash cannot corrupt the config.
            let tmp: PathBuf = path.with_extension("json.tmp");
            if fs::write(&tmp, json.as_bytes()).is_ok() {
                if fs::rename(&tmp, path).is_err() {
                    let _ = fs::write(path, json.as_bytes());
                    let _ = fs::remove_file(&tmp);
                }
            }
        }
        Err(_) => {}
    }
}
