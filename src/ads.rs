//! Network-level ad blocking for the embedded `music.mts.ru` webview.
//!
//! Requests to known advertising networks (Buzzoola and common RTB/exchange
//! hosts) are answered with an empty `403 Blocked` response through WebView2's
//! `WebResourceRequested` event. Top-level document navigations are never
//! blocked. Cosmetic cleanup of the leftover ad slots is done by the injected
//! site script, so no empty gaps remain in the page layout.

use std::sync::atomic::{AtomicU64, Ordering};
use url::Url;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::WebResourceRequestedEventHandler;
use windows::core::{HSTRING, PWSTR};
use wry::{WebView, WebViewExtWindows};

use crate::log;

pub const AD_HOST_SUFFIXES: &[&str] = &[
    // Buzzoola (the network actually used by music.mts.ru)
    "buzzoola.com",
    "buzzoola.net",
    "buzzoola.ru",
    "buzzoola.io",
    "buzzoola.tv",
    // Common ad exchanges / RTB networks
    "adfox.ru",
    "adriver.ru",
    "adform.net",
    "an.yandex.ru",
    "advertising.yandex.ru",
    "googleads.g.doubleclick.net",
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "adservice.google.com",
    "ads.vk.com",
    "ad.mail.ru",
    "top-fwz1.mail.ru",
    "criteo.com",
    "criteo.net",
    "betweenx.com",
];

pub fn is_ad_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    if url.scheme() != "http" && url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    for suffix in AD_HOST_SUFFIXES {
        if host == *suffix || host.ends_with(&format!(".{suffix}")) {
            return true;
        }
    }
    // Yandex adfox / RTB endpoints occasionally live on yandex.ru itself.
    if host == "yandex.ru" || host.ends_with(".yandex.ru") {
        let path = url.path();
        if path == "/ads"
            || path.starts_with("/ads/")
            || path == "/adfox"
            || path.starts_with("/adfox/")
            || path == "/an"
            || path.starts_with("/an/")
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::is_ad_url;

    #[test]
    fn blocks_buzzoola_and_adriver() {
        assert!(is_ad_url("https://tube.buzzoola.com/build/buzzlibrary.js"));
        assert!(is_ad_url("https://content.adriver.ru/AdRiverFPS.js"));
        assert!(is_ad_url(
            "https://ad.adriver.ru/cgi-bin/rle.cgi?sid=224412&bt=62"
        ));
        assert!(is_ad_url("https://buzzoola.com/player.js"));
    }

    #[test]
    fn blocks_yandex_ad_endpoints_only() {
        assert!(is_ad_url("https://an.yandex.ru/meta/123"));
        assert!(is_ad_url("https://yandex.ru/ads/system/context.js"));
        assert!(is_ad_url("https://yandex.ru/adfox/123/banner.js"));
        assert!(!is_ad_url("https://yandex.ru/music/"));
        assert!(!is_ad_url("https://yandex.ru/images/"));
    }

    #[test]
    fn does_not_touch_the_site_itself() {
        assert!(!is_ad_url("https://music.mts.ru/"));
        assert!(!is_ad_url("https://music.mts.ru/api/v1/catalog?ad=1"));
        assert!(!is_ad_url("https://cdn.mts.ru/player.js"));
        assert!(!is_ad_url("https://api.music.mts.ru/auth/v1/web/settings"));
    }

    #[test]
    fn ignores_lookalike_hosts_and_non_http_urls() {
        assert!(!is_ad_url("https://notbuzzoola.com/script.js"));
        assert!(!is_ad_url("https://buzzoola.com.example.org/a.js"));
        assert!(!is_ad_url("data:text/javascript,alert(1)"));
        assert!(!is_ad_url("not a url"));
    }
}

static BLOCKED_COUNT: AtomicU64 = AtomicU64::new(0);

pub fn blocked_count() -> u64 {
    BLOCKED_COUNT.load(Ordering::Relaxed)
}

/// Attach the request filter to the site webview. The filter stays active for
/// the whole lifetime of the webview.
pub fn install_ad_blocker(webview: &WebView, env: &ICoreWebView2Environment) {
    let raw = webview.webview().clone();
    let env = env.clone();
    unsafe {
        if let Err(err) =
            raw.AddWebResourceRequestedFilter(&HSTRING::from("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)
        {
            log(&format!("[ads] AddWebResourceRequestedFilter failed: {err}"));
            return;
        }
        let mut token = 0i64;
        let handler = WebResourceRequestedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
            if args.ResourceContext(&mut context).is_err() {
                return Ok(());
            }
            // Never block top-level documents, only subresources and ad iframes.
            if context == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT {
                return Ok(());
            }
            let Ok(request) = args.Request() else {
                return Ok(());
            };
            let mut raw_uri = PWSTR::null();
            if request.Uri(&mut raw_uri).is_err() {
                return Ok(());
            }
            let uri = crate::win::take_pwstr(raw_uri);
            if !is_ad_url(&uri) {
                return Ok(());
            }
            let count = BLOCKED_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
            if count <= 5 || count % 50 == 0 {
                log(&format!("[ads] blocked ({count}): {uri}"));
            }
            if let Ok(response) = env.CreateWebResourceResponse(
                None,
                403,
                &HSTRING::from("Blocked"),
                &HSTRING::from(""),
            ) {
                let _ = args.SetResponse(&response);
            }
            Ok(())
        }));
        if let Err(err) = raw.add_WebResourceRequested(&handler, &mut token) {
            log(&format!("[ads] add_WebResourceRequested failed: {err}"));
        }
    }
}
