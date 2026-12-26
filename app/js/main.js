import {
  api,
  state,
  hasTauri,
  tauriListen,
  safeInvoke,
  callbacks,
  VIEW_TITLES,
  switchView,
} from './core.js';
import { render } from './renderers.js';
import { loadSettings, openQuickClassifyDrawer } from './settings.js';
import { initPhase2Ui, onViewActivatedPhase2 } from './xray-ui.js';
import { initEcosystemUi, onViewActivatedEcosystem } from './ecosystem-ui.js';
import { initGatewayAndPluginsUi, onViewActivatedGateway } from './gateway-ui.js';
import { initWrappedUi, onViewActivatedWrapped } from './wrapped-ui.js';

async function loadData(force = false) {
  const btn = document.getElementById('btnScan');
  if (force) { btn.disabled = true; btn.textContent = '扫描中…'; }
  try {
    const d = await api.getData(force);
    render(d);
  } catch (err) {
    document.getElementById('syncText').textContent = '连接失败';
    document.getElementById('healthDot').className = 'brand-badge err';
  } finally {
    btn.disabled = false;
    btn.textContent = '立即扫描';
  }
}


callbacks.loadData = loadData;
callbacks.render = render;
callbacks.loadSettings = loadSettings;
callbacks.openQuickClassifyDrawer = openQuickClassifyDrawer;
callbacks.onViewSwitch = view => {
  onViewActivatedPhase2(view);
  onViewActivatedEcosystem(view);
  onViewActivatedGateway(view);
  onViewActivatedWrapped(view);
};
initPhase2Ui();
initEcosystemUi();
initGatewayAndPluginsUi();
initWrappedUi();

// Tauri frameless controls & live event bus
(function initTauriWindow() {
  const t = window.__TAURI__;
  if (!t || !t.window || typeof t.window.getCurrentWindow !== 'function') return;
  document.body.classList.add('tauri-frameless');
  const win = t.window.getCurrentWindow();
  const runWindowAction = async (action, fallback) => {
    if (hasTauri) {
      const r = await safeInvoke('cmd_window_action', { action });
      if (r?.ok) return;
    }
    try { await fallback?.(); } catch (_) {}
  };
  const bindDrag = el => {
    if (!el) return;
    el.addEventListener('mousedown', e => {
      if (e.button === 0 && e.detail === 1) runWindowAction('start-dragging', () => win.startDragging());
    });
    el.addEventListener('dblclick', () => runWindowAction('toggle-maximize', () => win.toggleMaximize()));
  };
  if (!window.__TM_WIN_BOUND__) {
    bindDrag(document.getElementById('toolbarDrag'));
    bindDrag(document.getElementById('sidebarDrag'));
    document.getElementById('winMin')?.addEventListener('click', () => runWindowAction('minimize', () => win.minimize()));
    document.getElementById('winMax')?.addEventListener('click', () => runWindowAction('toggle-maximize', () => win.toggleMaximize()));
    document.getElementById('winClose')?.addEventListener('click', () => runWindowAction('hide', () => win.hide().catch(() => win.close())));
  }

  const startupCfgPromise = hasTauri ? api.getConfig() : null;
  const hudBtn = document.getElementById('btnToggleHud');
  if (hudBtn && hasTauri) {
    hudBtn.style.display = 'inline-flex';
    startupCfgPromise.then(c => {
      if (c?.ok) hudBtn.classList.toggle('active-pill', Boolean(c.hudVisible));
    });
    hudBtn.addEventListener('click', async () => {
      const r = await api.toggleHud(null);
      if (r?.ok) hudBtn.classList.toggle('active-pill', Boolean(r.visible));
    });
  }
  window.__TM_STARTUP_CFG_PROMISE__ = startupCfgPromise;

  if (typeof tauriListen === 'function') {
    tauriListen('scan-updated', ev => {
      if (!ev?.payload) return;
      if (document.hidden) {
        state.pendingData = ev.payload;
      } else {
        state.pendingData = null;
        render(ev.payload);
      }
    });
    document.addEventListener('visibilitychange', () => {
      if (!document.hidden && state.pendingData) {
        const pending = state.pendingData;
        state.pendingData = null;
        render(pending);
      }
    });
    tauriListen('hud-visibility', ev => {
      document.getElementById('btnToggleHud')?.classList.toggle('active-pill', Boolean(ev?.payload));
    });
    tauriListen('navigate-tab', ev => {
      if (ev?.payload && VIEW_TITLES[ev.payload]) switchView(ev.payload);
    });
  }
})();

// Appearance toggle
(function initAppearance() {
  const saved = localStorage.getItem('tm-appearance') || 'dark';
  const apply = (mode, syncBackend = false) => {
    document.documentElement.setAttribute('data-appearance', mode);
    localStorage.setItem('tm-appearance', mode);
    document.querySelectorAll('#appearanceSeg button').forEach(b => b.classList.toggle('active', b.dataset.mode === mode));
    if (syncBackend) api.setAppearance(mode);
  };
  apply(saved, false);
  if (hasTauri) {
    (window.__TM_STARTUP_CFG_PROMISE__ || api.getConfig()).then(c => {
      if (c?.appearance && (c.appearance === 'dark' || c.appearance === 'light')) {
        apply(c.appearance, false);
      }
    });
  }
  document.getElementById('appearanceSeg').addEventListener('click', e => {
    const btn = e.target.closest('button[data-mode]');
    if (btn) apply(btn.dataset.mode, true);
  });
})();


loadData(false);
if (!hasTauri) {
  setInterval(() => { if (!document.hidden) loadData(false); }, 30000);
}
