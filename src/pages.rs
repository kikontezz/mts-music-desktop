/*! Static HTML pages embedded into the binary (shell title bar and the two
    error pages). Keeping them compiled in means the executable is fully
    self-contained and starts without touching the disk for UI assets. */

const SHELL_HTML: &str = include_str!("ui/shell.html");
const SHELL_CSS: &str = include_str!("ui/shell.css");
const SHELL_JS: &str = include_str!("ui/shell.js");
const ERROR_CSS: &str = include_str!("ui/error.css");
const LOGIN_ERROR_CSS: &str = include_str!("ui/login-error.css");

/// URL-encoded SVG app glyph used in the title bar (no external files needed).
const SHELL_ICON: &str = "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20viewBox='0%200%2048%2048'%3E%3Crect%20width='48'%20height='48'%20rx='12'%20fill='%23ff2148'/%3E%3Cpath%20d='M18%2034V16l20-4v18'%20fill='none'%20stroke='%23ffffff'%20stroke-width='3.2'%20stroke-linecap='round'%20stroke-linejoin='round'/%3E%3Ccircle%20cx='14'%20cy='34'%20r='4.2'%20fill='%23ffffff'/%3E%3Ccircle%20cx='34'%20cy='30'%20r='4.2'%20fill='%23ffffff'/%3E%3C/svg%3E";

pub fn shell_html() -> String {
    SHELL_HTML
        .replace("{{CSS}}", SHELL_CSS)
        .replace("{{ICON}}", SHELL_ICON)
        .replace("{{JS}}", SHELL_JS)
}

pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Inline error page shown inside the site webview when the main document
/// cannot be loaded (DNS/network/TLS errors or a crashed renderer).
pub fn site_error_html(theme: &str, title: &str, message: &str, code: &str, target: &str) -> String {
    let theme = if theme == "light" { "light" } else { "dark" };
    let title = escape_html(title);
    let message = escape_html(message);
    let code = escape_html(code);
    let title_json = serde_json::to_string(title.as_str()).unwrap_or_else(|_| "\"\"".into());
    let target = if target.starts_with("https://music.mts.ru") {
        target
    } else {
        "https://music.mts.ru/"
    };
    let target = escape_html(target);

    let mut html = String::with_capacity(ERROR_CSS.len() + 2600);
    html.push_str("<!doctype html>\n<html lang=\"ru\" data-theme=\"");
    html.push_str(theme);
    html.push_str("\">\n  <head>\n    <meta charset=\"utf-8\" />\n");
    html.push_str("    <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'\" />\n");
    html.push_str("    <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\" />\n");
    html.push_str("    <title>МТС Музыка — ошибка загрузки</title>\n    <style>\n");
    html.push_str(ERROR_CSS);
    html.push_str("\n    </style>\n  </head>\n  <body>\n    <main class=\"card\" role=\"alert\">\n");
    html.push_str("      <div class=\"logo\" aria-hidden=\"true\">\n        <svg viewBox=\"0 0 48 48\" width=\"40\" height=\"40\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2.2\" stroke-linecap=\"round\" stroke-linejoin=\"round\">\n          <path d=\"M18 34V16l20-4v18\" />\n          <circle cx=\"14\" cy=\"34\" r=\"4.2\" />\n          <circle cx=\"34\" cy=\"30\" r=\"4.2\" />\n        </svg>\n      </div>\n");
    html.push_str("      <h1 id=\"title\">");
    html.push_str(&title);
    html.push_str("</h1>\n      <p id=\"message\" class=\"message\">");
    html.push_str(&message);
    html.push_str("</p>\n      <p id=\"code\" class=\"code\"");
    if code.is_empty() {
        html.push_str(" hidden");
    }
    html.push_str(">Код ошибки: ");
    html.push_str(&code);
    html.push_str("</p>\n      <div class=\"actions\">\n");
    html.push_str("        <a id=\"retry\" class=\"btn btn--primary\" href=\"");
    html.push_str(&target);
    html.push_str("\">Повторить</a>\n        <a id=\"home\" class=\"btn\" href=\"https://music.mts.ru/\">На главную</a>\n      </div>\n");
    html.push_str("      <p class=\"hint\">Проверьте подключение к интернету. Для работы нужен доступ к music.mts.ru.</p>\n    </main>\n");
    html.push_str("    <script>\n      (function () {\n        var title = ");
    html.push_str(&title_json);
    html.push_str(";\n        document.title = 'МТС Музыка — ' + title;\n        var retry = document.getElementById('retry');\n        if (retry) retry.focus();\n      })();\n    </script>\n  </body>\n</html>\n");
    html
}

/// Inline error page shown in the MTS ID login window. Buttons report back to
/// the native login flow through `window.ipc` (available only in our pages).
pub fn login_error_html(title: &str, message: &str, code: &str) -> String {
    let title = escape_html(title);
    let message = escape_html(message);
    let code = escape_html(code);

    let mut html = String::with_capacity(LOGIN_ERROR_CSS.len() + 2200);
    html.push_str("<!doctype html>\n<html lang=\"ru\" data-theme=\"light\">\n  <head>\n    <meta charset=\"utf-8\" />\n");
    html.push_str("    <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'\" />\n");
    html.push_str("    <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\" />\n    <title>Вход в МТС Музыка</title>\n    <style>\n");
    html.push_str(LOGIN_ERROR_CSS);
    html.push_str("\n    </style>\n  </head>\n  <body>\n    <main class=\"card\" role=\"alert\">\n");
    html.push_str("      <div class=\"badge\" aria-hidden=\"true\">\n        <svg viewBox=\"0 0 24 24\" width=\"28\" height=\"28\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.8\" stroke-linecap=\"round\" stroke-linejoin=\"round\">\n          <path d=\"M12 3.2 2.8 19h18.4L12 3.2Z\" />\n          <path d=\"M12 9.5v4.6\" />\n          <circle cx=\"12\" cy=\"16.7\" r=\"0.6\" fill=\"currentColor\" />\n        </svg>\n      </div>\n");
    html.push_str("      <h1 id=\"title\">");
    html.push_str(&title);
    html.push_str("</h1>\n      <p id=\"message\" class=\"message\">");
    html.push_str(&message);
    html.push_str("</p>\n      <p id=\"code\" class=\"code\"");
    if code.is_empty() {
        html.push_str(" hidden");
    }
    html.push_str(">Код ошибки: ");
    html.push_str(&code);
    html.push_str("</p>\n      <div class=\"actions\">\n");
    html.push_str("        <button id=\"retry\" class=\"btn btn--primary\" type=\"button\">Повторить</button>\n        <button id=\"close\" class=\"btn\" type=\"button\">Закрыть</button>\n        <button id=\"browser\" class=\"btn btn--wide\" type=\"button\">Войти через браузер</button>\n      </div>\n");
    html.push_str("      <p class=\"hint\">Вход выполняется только на официальной странице МТС ID. Приложение не запрашивает и не хранит логин и пароль.</p>\n    </main>\n");
    html.push_str("    <script>\n      (function () {\n        function send(action) {\n          try {\n            window.ipc.postMessage(JSON.stringify({ type: 'login-action', action: action }));\n          } catch (e) { /* ignore */ }\n        }\n        document.getElementById('retry').addEventListener('click', function () { send('retry'); });\n        document.getElementById('close').addEventListener('click', function () { send('close'); });\n        document.getElementById('browser').addEventListener('click', function () { send('browser'); });\n        document.getElementById('retry').focus();\n      })();\n    </script>\n  </body>\n</html>\n");
    html
}
