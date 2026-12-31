/*
 * Injected at document start into the main world of the embedded music.mts.ru
 * page (WebView2 AddScriptToExecuteOnDocumentCreated). It never exposes any
 * native capability to the page; it only:
 *   1) removes Buzzoola ad slots from the DOM (network blocking is native),
 *   2) bridges the page's own MediaSession handlers to the Rust shell,
 *   3) reports the site's current dark/light theme to the shell title bar,
 *   4) forwards keyboard shortcuts that the shell handles natively,
 *   5) runs same-origin auth API calls on behalf of the shell (MTS ID cookies
 *      are only available to fetch() inside the music.mts.ru origin).
 */
(function () {
  'use strict';

  if (window.top !== window) return;
  var proto = location.protocol;
  if (proto !== 'https:' && proto !== 'http:') return;
  if (window.__mtsDesktopScriptLoaded) return;
  window.__mtsDesktopScriptLoaded = true;

  function post(msg) {
    try {
      if (window.ipc && typeof window.ipc.postMessage === 'function') {
        window.ipc.postMessage(JSON.stringify(msg));
      }
    } catch (e) {
      /* ignore */
    }
  }

  function str(value, max) {
    return typeof value === 'string' ? value.slice(0, max) : '';
  }

  /* ---------------------------------------------------------------------- */
  /* Media bridge                                                           */
  /* ---------------------------------------------------------------------- */

  function sanitizeMedia(payload) {
    var p = payload && typeof payload === 'object' ? payload : {};
    var m = p.metadata && typeof p.metadata === 'object' ? p.metadata : null;
    var metadata = m
      ? {
          title: str(m.title, 300),
          artist: str(m.artist, 300),
          album: str(m.album, 300),
          artwork: Array.isArray(m.artwork)
            ? m.artwork
                .slice(0, 6)
                .map(function (a) {
                  return {
                    src: str(a && a.src, 2000),
                    sizes: str(a && a.sizes, 40),
                    type: str(a && a.type, 60),
                  };
                })
                .filter(function (a) {
                  return /^https?:\/\//i.test(a.src);
                })
            : [],
        }
      : null;
    return {
      playbackState: ['none', 'paused', 'playing'].indexOf(p.playbackState) >= 0 ? p.playbackState : 'none',
      metadata: metadata,
      actions: Array.isArray(p.actions)
        ? p.actions
            .filter(function (a) {
              return typeof a === 'string' && a.length < 40;
            })
            .slice(0, 12)
        : [],
    };
  }

  function installMediaHookInPage() {
    if (window.__mtsDesktopMediaHook) return;
    window.__mtsDesktopMediaHook = true;

    var handlers = Object.create(null);
    var msProto = window.MediaSession && window.MediaSession.prototype;
    if (msProto && typeof msProto.setActionHandler === 'function') {
      var original = msProto.setActionHandler;
      msProto.setActionHandler = function patchedSetActionHandler(action, handler) {
        try {
          if (typeof handler === 'function') handlers[action] = handler;
          else delete handlers[action];
        } catch (e) {
          /* ignore */
        }
        return original.call(this, action, handler);
      };
    } else {
      try {
        var ms = navigator.mediaSession;
        if (ms && typeof ms.setActionHandler === 'function') {
          var originalMs = ms.setActionHandler.bind(ms);
          ms.setActionHandler = function patchedSetActionHandler(action, handler) {
            if (typeof handler === 'function') handlers[action] = handler;
            else delete handlers[action];
            return originalMs(action, handler);
          };
        }
      } catch (e) {
        /* ignore */
      }
    }

    var lastKey = '';
    function report() {
      try {
        var session = navigator.mediaSession;
        var meta = session && session.metadata;
        var payload = {
          playbackState: (session && session.playbackState) || 'none',
          actions: Object.keys(handlers),
          metadata: meta
            ? {
                title: meta.title || '',
                artist: meta.artist || '',
                album: meta.album || '',
                artwork: Array.prototype.map.call(meta.artwork || [], function (a) {
                  return { src: (a && a.src) || '', sizes: (a && a.sizes) || '', type: (a && a.type) || '' };
                }),
              }
            : null,
        };
        var key = JSON.stringify(payload);
        if (key === lastKey) return;
        lastKey = key;
        post({ type: 'media-state', payload: sanitizeMedia(payload) });
      } catch (e) {
        /* ignore */
      }
    }

    window.__mtsDesktopMediaInvoke = function invokeMediaAction(action) {
      try {
        var ms = navigator.mediaSession;
        var state = (ms && ms.playbackState) || 'none';
        var fn = null;
        if (action === 'toggle') {
          fn = state === 'playing' ? handlers.pause || handlers.play : handlers.play || handlers.pause;
        } else if (action === 'next') {
          fn = handlers.nexttrack;
        } else if (action === 'prev') {
          fn = handlers.previoustrack;
        } else if (action === 'stop') {
          fn = handlers.pause || handlers.stop;
        }
        if (typeof fn === 'function') {
          fn({ action: String(action) });
          setTimeout(report, 150);
          return true;
        }
        report();
      } catch (e) {
        /* ignore */
      }
      return false;
    };

    setInterval(report, 500);
    document.addEventListener('DOMContentLoaded', report);
    window.addEventListener('load', report);
    report();
  }

  function installAdSinkInPage() {
    try {
      var sink = [];
      Object.defineProperty(sink, 'push', {
        value: function push() {
          return 0;
        },
        writable: false,
        configurable: false,
      });
      Object.defineProperty(window, 'buzzoolaAdUnits', {
        configurable: false,
        enumerable: false,
        get: function () {
          return sink;
        },
        set: function () {
          /* ignore assignments from the site */
        },
      });
    } catch (e) {
      /* ignore */
    }
  }

  /* ---------------------------------------------------------------------- */
  /* Ads: cosmetic cleanup (in addition to native network blocking)         */
  /* ---------------------------------------------------------------------- */

  var AD_SELECTOR = [
    '#top_buzzoola_banner',
    '#sidebar_buzzoola_banner',
    '[id^="buzzframe_"]',
    '[id^="buzzoola__"]',
    '[id^="buzzplayer-"]',
    '[class*="buzzplayer-"]',
    '.buzz_code',
    '.buzz_widget',
    '.buzz-container',
    '.buzz-ad-wrap',
  ].join(', ');

  var AD_CLASS_TOKENS = ['header_with_buzzoola_banner', 'sidebar_with_top_buzzoola_banner', 'sidebar_buzzoola_banner'];

  var AD_CSS =
    AD_SELECTOR +
    ' { display: none !important; visibility: hidden !important; height: 0 !important; min-height: 0 !important; ' +
    'max-height: 0 !important; margin: 0 !important; padding: 0 !important; overflow: hidden !important; ' +
    'pointer-events: none !important; }';

  function stripAdClasses(el) {
    if (!el || !el.classList) return;
    for (var i = 0; i < AD_CLASS_TOKENS.length; i++) {
      if (el.classList.contains(AD_CLASS_TOKENS[i])) el.classList.remove(AD_CLASS_TOKENS[i]);
    }
  }

  function sweepAds() {
    var removed = 0;
    try {
      var nodes = document.querySelectorAll(AD_SELECTOR);
      for (var i = 0; i < nodes.length; i++) {
        nodes[i].remove();
        removed++;
      }
      var marked = document.querySelectorAll(AD_CLASS_TOKENS.map(function (t) { return '.' + t; }).join(', '));
      for (var j = 0; j < marked.length; j++) stripAdClasses(marked[j]);
    } catch (e) {
      /* ignore */
    }
    return removed;
  }

  function installAdCleanup() {
    try {
      var style = document.createElement('style');
      style.id = 'mts-desktop-adblock';
      try {
        var meta = document.querySelector('meta[property="csp-nonce"], meta[name="csp-nonce"]');
        var nonce = meta && meta.getAttribute('content');
        if (nonce) style.setAttribute('nonce', nonce);
      } catch (e) {
        /* ignore */
      }
      style.textContent = AD_CSS;
      var attachStyle = function () {
        try {
          if (!style.isConnected) (document.head || document.documentElement).appendChild(style);
        } catch (e) {
          /* ignore */
        }
        sweepAds();
      };
      if (document.documentElement) attachStyle();
      else document.addEventListener('DOMContentLoaded', attachStyle, { once: true });
      document.addEventListener('DOMContentLoaded', sweepAds, { once: true });
      window.addEventListener('load', sweepAds, { once: true });

      var observer = new MutationObserver(function (mutations) {
        var needsSweep = false;
        for (var i = 0; i < mutations.length; i++) {
          var mutation = mutations[i];
          if (mutation.type === 'attributes') {
            stripAdClasses(mutation.target);
            continue;
          }
          for (var j = 0; j < mutation.addedNodes.length; j++) {
            var node = mutation.addedNodes[j];
            if (node.nodeType !== 1) continue;
            if (node.matches && node.matches(AD_SELECTOR)) {
              node.remove();
              continue;
            }
            if (node.querySelector && node.querySelector(AD_SELECTOR)) needsSweep = true;
            if (node.classList) stripAdClasses(node);
          }
        }
        if (needsSweep) sweepAds();
      });
      var startObserving = function () {
        observer.observe(document.documentElement, {
          childList: true,
          subtree: true,
          attributes: true,
          attributeFilter: ['class', 'id'],
        });
        sweepAds();
      };
      if (document.documentElement) startObserving();
      else document.addEventListener('DOMContentLoaded', startObserving, { once: true });
    } catch (e) {
      /* ignore */
    }
  }

  /* ---------------------------------------------------------------------- */
  /* Theme sync                                                             */
  /* ---------------------------------------------------------------------- */

  function readTheme() {
    try {
      var html = document.documentElement;
      var cls = String((html && html.className) || '');
      if (/\bmts-theme-dark\b|dark[-_]?theme|theme[-_]?dark/i.test(cls)) return 'dark';
      if (/\bmts-theme-light\b|light[-_]?theme|theme[-_]?light/i.test(cls)) return 'light';
      var bg = getComputedStyle(html).backgroundColor;
      var m = /rgba?\(\s*(\d+)[,\s]+(\d+)[,\s]+(\d+)/.exec(bg || '');
      if (m) {
        var luminance = 0.2126 * Number(m[1]) + 0.7152 * Number(m[2]) + 0.0722 * Number(m[3]);
        return luminance < 128 ? 'dark' : 'light';
      }
    } catch (e) {
      /* ignore */
    }
    return 'dark';
  }

  function watchTheme() {
    var last = '';
    var report = function () {
      var theme = readTheme();
      if (theme === last) return;
      last = theme;
      post({ type: 'theme', payload: { theme: theme } });
    };
    report();

    var observer = new MutationObserver(report);
    var start = function () {
      try {
        observer.observe(document.documentElement, {
          attributes: true,
          attributeFilter: ['class', 'style', 'data-theme'],
        });
        if (document.body) {
          observer.observe(document.body, { attributes: true, attributeFilter: ['class', 'style', 'data-theme'] });
        }
      } catch (e) {
        /* ignore */
      }
      report();
    };
    if (document.documentElement) start();
    else document.addEventListener('DOMContentLoaded', start, { once: true });
    document.addEventListener('DOMContentLoaded', report);
    window.addEventListener('load', report);
    try {
      matchMedia('(prefers-color-scheme: dark)').addEventListener('change', report);
    } catch (e) {
      /* ignore */
    }
    setInterval(report, 2000);
  }

  /* ---------------------------------------------------------------------- */
  /* Keyboard shortcuts forwarded to the native shell                       */
  /* ---------------------------------------------------------------------- */

  window.addEventListener(
    'keydown',
    function (event) {
      try {
        var key = event.key || '';
        var lower = key.length === 1 ? key.toLowerCase() : key;
        var ctrl = !!(event.ctrlKey || event.metaKey);
        var alt = !!event.altKey;
        var shift = !!event.shiftKey;
        var action = '';
        if (key === 'F5' || (ctrl && !shift && lower === 'r')) action = 'reload';
        else if (ctrl && shift && lower === 'r') action = 'hardReload';
        else if (key === 'F11') action = 'toggleFullscreen';
        else if (key === 'Escape' && window.__mtsDesktopFullscreen) action = 'exitFullscreen';
        else if (alt && !ctrl && key === 'ArrowLeft') action = 'back';
        else if (alt && !ctrl && key === 'ArrowRight') action = 'forward';
        else if (ctrl && (key === '=' || key === '+')) action = 'zoomIn';
        else if (ctrl && (key === '-' || key === '_')) action = 'zoomOut';
        else if (ctrl && key === '0') action = 'zoomReset';
        else if (key === 'F12' && window.__mtsDesktopDev) action = 'devtools';
        if (action) {
          event.preventDefault();
          event.stopPropagation();
          post({ type: 'key', action: action });
        }
      } catch (e) {
        /* ignore */
      }
    },
    true
  );

  window.__mtsDesktopSetFullscreen = function (value) {
    window.__mtsDesktopFullscreen = !!value;
  };
  window.__mtsDesktopSetDev = function (value) {
    window.__mtsDesktopDev = !!value;
  };

  /* ---------------------------------------------------------------------- */
  /* Auth bridge: same-origin API calls (cookies are sent by the browser)   */
  /* ---------------------------------------------------------------------- */

  var API_BASE = 'https://api.music.mts.ru';
  var CLIENT_HEADER_VALUE = 'MTSMusicWebPremium/2.29.2-hotfix-21645395';
  var AUTH_HEADERS = {
    Accept: 'application/json',
    'X-Music-Client': 'web',
    'X-Yandex-Music-Client': CLIENT_HEADER_VALUE,
  };

  function formatPhone(raw) {
    var digits = String(raw == null ? '' : raw).replace(/\D/g, '');
    if (digits.length === 10) {
      return '+7 ' + digits.slice(0, 3) + ' ' + digits.slice(3, 6) + '-' + digits.slice(6, 8) + '-' + digits.slice(8, 10);
    }
    if (digits.length === 11 && digits.charAt(0) === '7') {
      return '+7 ' + digits.slice(1, 4) + ' ' + digits.slice(4, 7) + '-' + digits.slice(7, 9) + '-' + digits.slice(9, 11);
    }
    return '';
  }

  function normalizeUser(info) {
    if (!info || typeof info !== 'object') return null;
    var raw = info.user_info && typeof info.user_info === 'object' ? info.user_info : info;
    var phone = formatPhone(raw.phone != null ? raw.phone : raw.msisdn != null ? raw.msisdn : raw.phone_number != null ? raw.phone_number : raw.phoneNumber);
    var email = typeof raw.email === 'string' ? raw.email : '';
    var fullName =
      [raw.first_name, raw.last_name]
        .filter(function (v) {
          return typeof v === 'string' && v;
        })
        .join(' ') ||
      (typeof raw.name === 'string' && raw.name) ||
      (typeof raw.display_name === 'string' && raw.display_name) ||
      (typeof raw.login === 'string' && raw.login) ||
      '';
    var name = fullName || phone || email || 'Аккаунт';
    return {
      name: name,
      phone: phone,
      email: email,
      guid: raw.guid != null ? String(raw.guid) : '',
    };
  }

  function authFetch(path, init) {
    var opts = init || {};
    opts.credentials = 'include';
    opts.cache = 'no-store';
    return fetch(API_BASE + path, opts);
  }

  function reply(payload) {
    post({ type: 'auth', payload: payload });
  }

  window.__mtsAuth = {
    probe: function (reqId) {
      (function () {
        authFetch('/auth/v1/status', { method: 'GET', headers: AUTH_HEADERS })
          .then(function (res) {
            if (res.status === 200) {
              return authFetch('/auth/v1/oauth2/user_info', { method: 'GET', headers: AUTH_HEADERS })
                .then(function (r2) {
                  if (!r2.ok) return null;
                  return r2
                    .json()
                    .then(normalizeUser)
                    .catch(function () {
                      return null;
                    });
                })
                .catch(function () {
                  return null;
                })
                .then(function (user) {
                  reply({ reqId: reqId, kind: 'probe', ok: true, result: { reachable: true, authorized: true, user: user } });
                });
            }
            if (res.status === 401 || res.status === 403) {
              reply({
                reqId: reqId,
                kind: 'probe',
                ok: true,
                result: { reachable: true, authorized: false, user: null },
              });
              return;
            }
            reply({
              reqId: reqId,
              kind: 'probe',
              ok: true,
              result: { reachable: false, authorized: false, user: null, httpStatus: res.status },
            });
          })
          .catch(function () {
            reply({
              reqId: reqId,
              kind: 'probe',
              ok: true,
              result: { reachable: false, authorized: false, user: null, networkError: true },
            });
          });
      })();
    },

    authorize: function (reqId, referenceUri, stateValue) {
      (function () {
        var query = 'reference_uri=' + encodeURIComponent(referenceUri) + '&state=' + encodeURIComponent(stateValue);
        authFetch('/auth/v1/web/auth_settings?' + query, {
          method: 'GET',
          headers: { Accept: 'application/json', 'x-yandex-music-client': CLIENT_HEADER_VALUE },
        })
          .then(function (res) {
            if (!res.ok) throw new Error('auth_settings HTTP ' + res.status);
            return res.json();
          })
          .then(function (json) {
            if (!json || typeof json.web_sso_authorize_uri !== 'string' || !/^https:\/\//i.test(json.web_sso_authorize_uri)) {
              throw new Error('auth_settings: web_sso_authorize_uri is missing');
            }
            reply({ reqId: reqId, kind: 'authorize', ok: true, url: json.web_sso_authorize_uri });
          })
          .catch(function (e) {
            reply({ reqId: reqId, kind: 'authorize', ok: false, error: String((e && e.message) || e) });
          });
      })();
    },

    logout: function (reqId) {
      (function () {
        var headers = Object.assign({}, AUTH_HEADERS, { 'Content-Type': 'application/json' });
        var finish = function () {
          // Wipe every local trace of the session available to the page.
          try {
            localStorage.clear();
            sessionStorage.clear();
          } catch (e) {
            /* ignore */
          }
          var jobs = [];
          try {
            if (window.caches && caches.keys) {
              jobs.push(
                caches.keys().then(function (keys) {
                  return Promise.all(keys.map(function (k) { return caches.delete(k); }));
                })
              );
            }
          } catch (e) {
            /* ignore */
          }
          try {
            if (navigator.serviceWorker && navigator.serviceWorker.getRegistrations) {
              jobs.push(
                navigator.serviceWorker.getRegistrations().then(function (regs) {
                  return Promise.all(regs.map(function (r) { return r.unregister(); }));
                })
              );
            }
          } catch (e) {
            /* ignore */
          }
          Promise.all(jobs.map(function (p) { return p.catch(function () {}); })).then(function () {
            reply({ reqId: reqId, kind: 'logout', ok: true });
          });
        };
        authFetch('/auth/v1/oauth2/logout', { method: 'POST', headers: headers, body: '' }).then(finish, finish);
      })();
    },
  };

  /* ---------------------------------------------------------------------- */
  /* Bootstrap                                                              */
  /* ---------------------------------------------------------------------- */

  installAdCleanup();
  installAdSinkInPage();
  installMediaHookInPage();
  watchTheme();
})();
