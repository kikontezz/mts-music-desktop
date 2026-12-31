'use strict';

/* Title bar controller. Runs inside the lightweight shell WebView2 at the top
   of the main window. Talks to the native shell only through window.ipc. */

(function () {
  const $ = (id) => document.getElementById(id);

  const root = document.documentElement;
  const titlebar = $('titlebar');
  const btnBack = $('btn-back');
  const btnForward = $('btn-forward');
  const btnReload = $('btn-reload');
  const btnHome = $('btn-home');
  const btnAuth = $('btn-auth');
  const btnMenu = $('btn-menu');
  const btnMin = $('btn-min');
  const btnMax = $('btn-max');
  const btnClose = $('btn-close');

  let authState = { status: 'checking', user: null };
  let loginPhase = { phase: 'idle', message: '' };
  let siteState = { loading: false };
  let windowState = { maximized: false, fullscreen: false };

  /* ---------------------------------------------------------------------- */
  /* Native bridge                                                          */
  /* ---------------------------------------------------------------------- */

  const pending = new Map();
  let nextId = 1;

  function post(message) {
    try {
      const payload = JSON.stringify(message);
      // Говорим с WebView2 напрямую: не зависим от того, успел ли wry
      // внедрить свой shim `window.ipc` до первого кадра документа.
      if (window.chrome && window.chrome.webview && window.chrome.webview.postMessage) {
        window.chrome.webview.postMessage(payload);
      } else if (window.ipc && window.ipc.postMessage) {
        window.ipc.postMessage(payload);
      }
    } catch (e) {
      /* IPC is unavailable only if the shell is shutting down. */
    }
  }

  function act(action, payload, timeoutMs) {
    return new Promise((resolve) => {
      const id = nextId++;
      const timer = setTimeout(() => {
        if (pending.has(id)) {
          pending.delete(id);
          resolve(null);
        }
      }, timeoutMs || 5000);
      pending.set(id, (value) => {
        clearTimeout(timer);
        resolve(value);
      });
      post({ kind: 'action', id, action, payload: payload == null ? null : payload });
    });
  }

  window.__mtsShellResolve = function (id, response) {
    const done = pending.get(id);
    if (done) {
      pending.delete(id);
      done(response);
    }
  };

  window.__mtsShellDispatch = function (event, data) {
    switch (event) {
      case 'shell:theme':
        renderTheme(data && data.theme);
        break;
      case 'shell:auth':
        authState = data || { status: 'checking', user: null };
        renderAuth();
        break;
      case 'shell:login-phase':
        loginPhase = data || { phase: 'idle', message: '' };
        renderAuth();
        break;
      case 'shell:window':
        renderWindow(data);
        break;
      case 'shell:site':
        siteState = data || { loading: false };
        renderSite();
        break;
      default:
        break;
    }
  };

  /* ---------------------------------------------------------------------- */
  /* Rendering                                                              */
  /* ---------------------------------------------------------------------- */

  function isLoginBusy() {
    const p = loginPhase && loginPhase.phase;
    return ['opening', 'awaiting', 'processing'].includes(p);
  }

  function initial(name) {
    const s = String(name || 'А').trim();
    return s ? s[0].toUpperCase() : 'А';
  }

  function setChip(className, title, children) {
    btnAuth.className = `auth-chip ${className}`;
    btnAuth.title = title;
    btnAuth.replaceChildren(...children);
  }

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text != null) node.textContent = text;
    return node;
  }

  function chevron() {
    const ns = 'http://www.w3.org/2000/svg';
    const svg = document.createElementNS(ns, 'svg');
    svg.setAttribute('class', 'auth-chevron');
    svg.setAttribute('viewBox', '0 0 12 12');
    svg.setAttribute('aria-hidden', 'true');
    const path = document.createElementNS(ns, 'path');
    path.setAttribute('d', 'M3 4.5 6 7.5l3-3');
    svg.appendChild(path);
    return svg;
  }

  function renderAuth() {
    const status = (authState && authState.status) || 'checking';
    const user = authState && authState.user;

    if (status === 'loggedIn') {
      const name = (user && user.name) || 'Аккаунт';
      setChip('auth-chip--user', `${name} — аккаунт МТС`, [
        el('span', 'auth-avatar', initial(name)),
        el('span', 'auth-name', name),
        chevron(),
      ]);
      return;
    }

    if (isLoginBusy()) {
      const phase = loginPhase.phase;
      const label = phase === 'processing' ? 'Проверка…' : 'Вход…';
      setChip('auth-chip--busy', 'Вход через официальную страницу МТС ID', [
        el('span', 'spinner'),
        el('span', null, label),
      ]);
      return;
    }

    if (status === 'checking') {
      setChip('auth-chip--busy', 'Проверка авторизации', [
        el('span', 'spinner'),
        el('span', null, 'Проверка…'),
      ]);
      return;
    }

    setChip('auth-chip--login', 'Войти в аккаунт МТС', [el('span', null, 'Войти')]);
  }

  function renderSite() {
    const canBack = !!(siteState && siteState.canGoBack);
    const canForward = !!(siteState && siteState.canGoForward);
    const loading = !!(siteState && siteState.loading);
    btnBack.disabled = !canBack;
    btnForward.disabled = !canForward;
    titlebar.classList.toggle('is-loading', loading);
  }

  function renderWindow(state) {
    windowState = state || { maximized: false, fullscreen: false };
    const maximized = !!(windowState.maximized || windowState.fullscreen);
    const fullscreen = !!windowState.fullscreen;
    root.classList.toggle('fullscreen', fullscreen);
    $('ico-max').hidden = maximized;
    $('ico-restore').hidden = !maximized;
    btnMax.title = maximized ? 'Восстановить' : 'Развернуть';
    btnMax.setAttribute('aria-label', btnMax.title);
  }

  function renderTheme(theme) {
    root.dataset.theme = theme === 'light' ? 'light' : 'dark';
  }

  /* ---------------------------------------------------------------------- */
  /* Clicks                                                                 */
  /* ---------------------------------------------------------------------- */

  btnBack.addEventListener('click', () => act('back'));
  btnForward.addEventListener('click', () => act('forward'));
  btnReload.addEventListener('click', () => act('reload'));
  btnHome.addEventListener('click', () => act('home'));

  btnMin.addEventListener('click', () => act('minimize'));
  btnMax.addEventListener('click', () => act('toggleMaximize'));
  btnClose.addEventListener('click', () => act('close'));

  btnMenu.addEventListener('click', (event) => {
    event.stopPropagation();
    const rect = btnMenu.getBoundingClientRect();
    act('popupMenu', { type: 'main', rect: { right: rect.right, bottom: rect.bottom } });
  });

  btnAuth.addEventListener('click', (event) => {
    event.stopPropagation();
    if (isLoginBusy()) return;
    const status = (authState && authState.status) || 'checking';
    if (status === 'loggedIn') {
      const rect = btnAuth.getBoundingClientRect();
      act('popupMenu', { type: 'account', rect: { right: rect.right, bottom: rect.bottom } });
    } else if (status === 'loggedOut') {
      act('login');
    }
  });

  for (const node of titlebar.querySelectorAll('button')) {
    node.addEventListener('mousedown', (event) => event.stopPropagation());
  }

  /* Dragging. WebView2 supports CSS `app-region: drag` (see shell.css) and
     handles both dragging and double-click maximize natively. The JS fallback
     below only runs if the DOM actually receives the mouse events. */
  titlebar.addEventListener('mousedown', (event) => {
    if (event.button !== 0) return;
    if (event.target && event.target.closest && event.target.closest('button, a, input')) return;
    act('beginDrag');
  });

  titlebar.addEventListener('dblclick', (event) => {
    if (event.target && event.target.closest && event.target.closest('button, a, input')) return;
    act('toggleMaximize');
  });

  /* Keyboard shortcuts while focus is on the title bar. */
  window.addEventListener(
    'keydown',
    (event) => {
      const key = event.key || '';
      const lower = key.length === 1 ? key.toLowerCase() : key;
      const ctrl = !!(event.ctrlKey || event.metaKey);
      const alt = !!event.altKey;
      const shift = !!event.shiftKey;
      let action = '';
      if (key === 'F5' || (ctrl && !shift && lower === 'r')) action = 'reload';
      else if (key === 'F11') action = 'toggleFullscreen';
      else if (key === 'Escape' && windowState.fullscreen) action = 'exitFullscreen';
      else if (alt && !ctrl && key === 'ArrowLeft') action = 'back';
      else if (alt && !ctrl && key === 'ArrowRight') action = 'forward';
      else if (ctrl && (key === '=' || key === '+')) action = 'zoomIn';
      else if (ctrl && (key === '-' || key === '_')) action = 'zoomOut';
      else if (ctrl && key === '0') action = 'zoomReset';
      if (action) {
        event.preventDefault();
        act(action);
      }
    },
    true
  );

  /* ---------------------------------------------------------------------- */
  /* Initial snapshot                                                       */
  /* ---------------------------------------------------------------------- */

  renderAuth();
  renderSite();

  // The first "ready" may fire while the native side is still constructing
  // the app (WebView2 can pump messages during startup), in which case nobody
  // answers it. Retry with a short timeout until the snapshot arrives.
  let readyDone = false;
  function requestReady() {
    if (readyDone) return;
    act('ready', null, 350).then((res) => {
      if (readyDone) return;
      const snap = res && res.snapshot;
      if (!snap) {
        setTimeout(requestReady, 150);
        return;
      }
      readyDone = true;
      renderTheme(snap.theme);
      authState = snap.auth || authState;
      loginPhase = snap.loginPhase || loginPhase;
      siteState = snap.site || siteState;
      renderAuth();
      renderSite();
      renderWindow(snap.window);
    });
  }
  requestReady();
})();
