// KV-Dive Browser DOM Bridge (Manifest V3 Service Worker)
// Connects exclusively to localhost ws://127.0.0.1:<port>/ws and serves read-only,
// privacy-hardened DOM geometry (withholding form values, passwords, and full URLs).

const DEFAULT_PORT = 18203;
const RECONNECT_ALARM = "kvdive-bridge-reconnect";
const PING_INTERVAL_MS = 20000;

let ws = null;
let pingTimer = null;
let reconnectTimer = null;
let backoffMs = 1500;
let bridgeState = {
  connected: false,
  port: DEFAULT_PORT,
  lastError: "",
  lastConnectedAt: 0,
  inspectCount: 0,
};

async function loadConfig() {
  const res = await chrome.storage.local.get(["bridgePort", "bridgeToken"]);
  const port = Number(res.bridgePort) > 0 && Number(res.bridgePort) <= 65535
    ? Number(res.bridgePort)
    : DEFAULT_PORT;
  const token = typeof res.bridgeToken === "string" ? res.bridgeToken.trim() : "";
  return { port, token };
}

function setBadge(connected) {
  chrome.action.setBadgeText({ text: connected ? "ON" : "OFF" });
  chrome.action.setBadgeBackgroundColor({
    color: connected ? "#10b981" : "#64748b",
  });
}

function candidateTitleVariants(rawTitle) {
  const full = String(rawTitle || "").trim().toLowerCase();
  let stripped = full;
  const dashIdx = Math.max(full.lastIndexOf(" - "), full.lastIndexOf(" — "));
  if (dashIdx > 0) {
    const head = full.slice(0, dashIdx).trim();
    if (head) stripped = head;
  }
  return [full, stripped];
}

// Executed inside the target tab via chrome.scripting.executeScript (zero eval, CSP-safe).
// Mirrors crates/kv-core/src/grounding/dom.rs + dom_privacy.rs security invariants.
function inspectPageDomInTab(expectedTitle, wb, filterRaw, customSelRaw, maxItems) {
  if (document.visibilityState !== "visible") {
    return { error: "Target tab is not visible" };
  }
  const actualTitle = (document.title || "").trim().toLowerCase();
  const exp = String(expectedTitle || "").trim().toLowerCase();
  if (exp && actualTitle !== exp) {
    return { error: "Browser target title changed" };
  }
  const filter = String(filterRaw || "").trim().toLowerCase();
  const customSel = String(customSelRaw || "").trim();
  const vw = window.innerWidth || 1;
  const vh = window.innerHeight || 1;
  const dpr = window.devicePixelRatio || 1;
  const ow = window.outerWidth || vw;
  const oh = window.outerHeight || vh;
  let winCssW = ow;
  let winCssH = oh;
  if (Array.isArray(wb) && wb.length === 4 && wb[2] > wb[0] && wb[3] > wb[1]) {
    winCssW = (wb[2] - wb[0]) / dpr;
    winCssH = (wb[3] - wb[1]) / dpr;
  }
  const offX = Math.max(0, (winCssW - vw) / 2);
  const bottomBorder = Math.min(offX, 12);
  const offY = Math.max(0, winCssH - vh - bottomBorder);
  const toWinX = (x) =>
    Math.max(0, Math.min(1000, Math.round(((offX + x) * 1000) / Math.max(1, winCssW))));
  const toWinY = (y) =>
    Math.max(0, Math.min(1000, Math.round(((offY + y) * 1000) / Math.max(1, winCssH))));

  const cssPath = (el) => {
    if (el.id) return "#" + el.id;
    const tag = el.tagName.toLowerCase();
    const cls = typeof el.className === "string"
      ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join(".")
      : "";
    return cls ? `${tag}.${cls}` : tag;
  };

  const fields =
    'input, textarea, select, option, [contenteditable], [role~="textbox" i], [role~="searchbox" i], [role~="combobox" i]';
  const defaultSel =
    'button, a, input, textarea, select, [role="button"], [role="tab"], [role="menuitem"], ' +
    '[role="slider"], [role="separator"], [role="switch"], [role="checkbox"], [role="radio"], ' +
    '[role="option"], [role="list"], [role="listbox"], [role="combobox"], [role="searchbox"], ' +
    '[role="textbox"], [draggable="true"], [contenteditable="true"], h1, h2, h3, h4, label, ' +
    "[data-testid], [data-card], [data-tool]";

  const collectDeep = (root, sel, ox, oy, depth, state, out, seen) => {
    if (!root || depth > 6 || state.roots >= 80) return;
    state.roots++;
    let matched = [];
    try {
      matched = root.querySelectorAll(sel);
    } catch (e) {
      if (depth === 0) throw e;
      return;
    }
    for (const el of matched) {
      if (!seen.has(el)) {
        seen.add(el);
        out.push({ el, ox, oy, root });
      }
    }
    let allNodes = [];
    try {
      allNodes = root.querySelectorAll("*");
    } catch (_e) {
      return;
    }
    const cap = Math.min(allNodes.length, 2500);
    for (let i = 0; i < cap && state.roots < 80; i++) {
      const ch = allNodes[i];
      if (ch.shadowRoot) {
        collectDeep(ch.shadowRoot, sel, ox, oy, depth + 1, state, out, seen);
      } else if (ch.tagName === "IFRAME") {
        try {
          const idoc = ch.contentDocument;
          if (idoc) {
            const ir = ch.getBoundingClientRect();
            if (ir.width >= 8 && ir.height >= 8) {
              collectDeep(idoc, sel, ox + ir.left, oy + ir.top, depth + 1, state, out, seen);
            }
          }
        } catch (_e) {}
      }
    }
  };

  const isInsideFieldDeep = (el) => {
    let cur = el;
    let hops = 0;
    while (cur && hops < 24) {
      hops++;
      if (cur.nodeType === 1) {
        if (cur.isContentEditable) return true;
        try {
          if (cur.matches && cur.matches(fields)) return true;
        } catch (_e) {}
      }
      if (cur.parentElement) {
        cur = cur.parentElement;
      } else {
        const rn = cur.getRootNode ? cur.getRootNode() : null;
        cur = rn && rn.host ? rn.host : null;
      }
    }
    return false;
  };

  const containsFieldDeep = (el, depth) => {
    if (!el || depth > 4) return false;
    try {
      if (el.querySelector && el.querySelector(fields)) return true;
    } catch (_e) {}
    if (el.shadowRoot) {
      try {
        if (el.shadowRoot.querySelector(fields)) return true;
      } catch (_e) {}
      let sub = [];
      try {
        sub = el.shadowRoot.querySelectorAll("*");
      } catch (_e) {}
      const lim = Math.min(sub.length, 200);
      for (let i = 0; i < lim; i++) {
        if (sub[i].shadowRoot && containsFieldDeep(sub[i], depth + 1)) return true;
      }
    }
    return false;
  };

  const deepElementFromPoint = (root, rx, ry) => {
    if (!root || typeof root.elementFromPoint !== "function") return null;
    let hit = root.elementFromPoint(rx, ry);
    let hops = 0;
    while (hit && hit.shadowRoot && typeof hit.shadowRoot.elementFromPoint === "function" && hops < 8) {
      hops++;
      const inner = hit.shadowRoot.elementFromPoint(rx, ry);
      if (!inner || inner === hit) break;
      hit = inner;
    }
    return hit;
  };

  const canvasRefs = [];
  collectDeep(document, "canvas", 0, 0, 0, { roots: 0 }, canvasRefs, new Set());
  const canvases = [];
  for (const { el: c, ox, oy } of canvasRefs) {
    const r = c.getBoundingClientRect();
    const l = r.left + ox;
    const t = r.top + oy;
    const rt = r.right + ox;
    const b = r.bottom + oy;
    if (r.width >= 40 && r.height >= 40 && b > 0 && t < vh && rt > 0 && l < vw) {
      canvases.push({
        id: c.id || "",
        win_box: [toWinX(l), toWinY(t), toWinX(rt), toWinY(b)],
      });
    }
  }

  const nodeRefs = [];
  try {
    collectDeep(document, customSel || defaultSel, 0, 0, 0, { roots: 0 }, nodeRefs, new Set());
  } catch (_e) {
    return { error: "invalid CSS selector" };
  }

  // Strictly redact user-entered form values, labels, and ancestor text on input fields
  // (including across Shadow DOM boundaries).
  const items = [];
  for (const { el, ox, oy, root } of nodeRefs) {
    const r = el.getBoundingClientRect();
    const l = r.left + ox;
    const t = r.top + oy;
    const rt = r.right + ox;
    const b = r.bottom + oy;
    if (r.width < 4 || r.height < 4 || b <= 0 || t >= vh || rt <= 0 || l >= vw) {
      continue;
    }
    const st = getComputedStyle(el);
    if (st.display === "none" || st.visibility === "hidden" || parseFloat(st.opacity) < 0.05) {
      continue;
    }
    const tag = el.tagName.toLowerCase();
    const role = el.getAttribute("role") || "";
    const field = isInsideFieldDeep(el);
    const slider = tag === "input" && el.type === "range";
    const mutableText = field || containsFieldDeep(el, 0);
    const text = mutableText ? "" : (el.innerText || "").replace(/\s+/g, " ").trim().slice(0, 64);
    const label = mutableText && !slider
      ? ""
      : (el.getAttribute("aria-label") || el.getAttribute("title") || "").trim().slice(0, 64);
    const val = slider && Number.isFinite(el.valueAsNumber) ? String(el.valueAsNumber) : "";
    const sel = mutableText && !slider ? tag : cssPath(el);
    if (filter) {
      const hay = `${tag} ${role} ${text} ${label} ${val} ${sel}`.toLowerCase();
      if (!hay.includes(filter)) continue;
    }
    const cx = l + r.width / 2;
    const cy = t + r.height / 2;
    const hitRoot = root && root.nodeType === 9 ? root : el.ownerDocument || document;
    const topHit = deepElementFromPoint(hitRoot, cx - ox, cy - oy);
    const occluded = !!(topHit && topHit !== el && !el.contains(topHit) && !topHit.contains(el));
    const entry = {
      tag,
      sel,
      win_pt: [toWinX(cx), toWinY(cy)],
      win_box: [toWinX(l), toWinY(t), toWinX(rt), toWinY(b)],
    };
    if (role) entry.role = role;
    if (text) entry.text = text;
    if (label && label !== text) entry.label = label;
    if (val) entry.value = val;
    if (tag === "input") entry.input_type = el.type;
    if (slider) {
      entry.range = [Number(el.min || 0), Number(el.max || 100)];
    } else if (!field && (role === "slider" || role === "separator")) {
      const vmin = el.getAttribute("aria-valuemin");
      const vmax = el.getAttribute("aria-valuemax");
      const vnow = el.getAttribute("aria-valuenow");
      if (vmin !== null && vmax !== null && vmin !== "" && vmax !== "") {
        const nmin = Number(vmin);
        const nmax = Number(vmax);
        if (!Number.isNaN(nmin) && !Number.isNaN(nmax)) entry.range = [nmin, nmax];
      }
      if (vnow !== null && vnow.trim() && Number.isFinite(Number(vnow))) {
        entry.value = String(Number(vnow));
      }
    }
    if (occluded) entry.occluded = true;
    if (el.disabled) entry.disabled = true;
    if (el.getAttribute("draggable") === "true") entry.draggable = true;
    if (el.classList && el.classList.contains("active")) entry.active = true;
    if (
      el.getAttribute("aria-pressed") === "true" ||
      el.getAttribute("aria-selected") === "true" ||
      el.getAttribute("aria-checked") === "true" ||
      el.checked
    ) {
      entry.selected = true;
    }
    items.push({ row: Math.floor(t / 24), left: Math.round(l), entry });
  }
  items.sort((a, b) => a.row - b.row || a.left - b.left);
  return {
    url: ["http:", "https:"].includes(location.protocol) ? location.origin : "",
    viewport: {
      w: vw,
      h: vh,
      dpr,
      scrollX: Math.round(scrollX),
      scrollY: Math.round(scrollY),
      scrollH: document.documentElement.scrollHeight,
    },
    canvases,
    total_matched: items.length,
    elements: items.slice(0, maxItems).map((it) => it.entry),
  };
}

async function handleInspectDom(msg) {
  const id = msg.id;
  const [full, stripped] = candidateTitleVariants(msg.target_title);
  const tabs = await chrome.tabs.query({ active: true });
  const matches = tabs.filter((t) => {
    if (!t.id || !t.url || !/^https?:\/\//i.test(t.url)) return false;
    const norm = String(t.title || "").trim().toLowerCase();
    return norm && (norm === full || norm === stripped);
  });
  if (matches.length !== 1) {
    return { id, ok: false, error: `Expected 1 matching active tab, found ${matches.length}` };
  }
  const tab = matches[0];
  try {
    const results = await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      func: inspectPageDomInTab,
      args: [
        tab.title || "",
        msg.win_bounds || null,
        msg.filter || "",
        msg.selector || "",
        Number(msg.max_items) || 60,
      ],
    });
    const val = results && results[0] ? results[0].result : null;
    if (!val || val.error) {
      return { id, ok: false, error: (val && val.error) || "empty DOM result" };
    }
    bridgeState.inspectCount += 1;
    return { id, ok: true, dom: val };
  } catch (err) {
    return { id, ok: false, error: String(err && err.message ? err.message : err) };
  }
}

function stopTimers() {
  if (pingTimer) {
    clearInterval(pingTimer);
    pingTimer = null;
  }
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
}

function scheduleReconnect() {
  if (reconnectTimer) return;
  const delay = backoffMs;
  backoffMs = Math.min(backoffMs * 1.5, 15000);
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connectBridge();
  }, delay);
}

async function connectBridge(force = false) {
  if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) {
    if (!force) return;
    try {
      ws.close();
    } catch (_e) {}
  }
  stopTimers();
  const { port, token } = await loadConfig();
  bridgeState.port = port;
  const url = token
    ? `ws://127.0.0.1:${port}/ws?token=${encodeURIComponent(token)}`
    : `ws://127.0.0.1:${port}/ws`;

  try {
    const sock = new WebSocket(url);
    ws = sock;

    sock.onopen = () => {
      if (ws !== sock) return;
      backoffMs = 1500;
      bridgeState.connected = true;
      bridgeState.lastError = "";
      bridgeState.lastConnectedAt = Date.now();
      setBadge(true);
      pingTimer = setInterval(() => {
        if (ws && ws.readyState === WebSocket.OPEN) {
          ws.send(JSON.stringify({ op: "ping" }));
        }
      }, PING_INTERVAL_MS);
    };

    sock.onmessage = async (ev) => {
      try {
        const msg = JSON.parse(ev.data);
        if (msg.op === "pong") return;
        if (msg.op === "inspect_dom" && typeof msg.id === "number") {
          const reply = await handleInspectDom(msg);
          if (ws && ws.readyState === WebSocket.OPEN) {
            ws.send(JSON.stringify(reply));
          }
        }
      } catch (_e) {}
    };

    sock.onerror = () => {
      bridgeState.lastError = `Cannot reach KV-Dive on 127.0.0.1:${port}`;
    };

    sock.onclose = () => {
      if (ws === sock) {
        ws = null;
      }
      stopTimers();
      bridgeState.connected = false;
      setBadge(false);
      scheduleReconnect();
    };
  } catch (err) {
    bridgeState.connected = false;
    bridgeState.lastError = String(err);
    setBadge(false);
    scheduleReconnect();
  }
}

chrome.runtime.onInstalled.addListener(() => {
  setBadge(false);
  chrome.alarms.create(RECONNECT_ALARM, { periodInMinutes: 1 });
  connectBridge();
});

chrome.runtime.onStartup.addListener(() => {
  setBadge(false);
  chrome.alarms.create(RECONNECT_ALARM, { periodInMinutes: 1 });
  connectBridge();
});

chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === RECONNECT_ALARM) {
    connectBridge();
  }
});

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (msg && msg.type === "get_status") {
    loadConfig().then((cfg) => {
      sendResponse({ ...bridgeState, port: cfg.port, hasToken: Boolean(cfg.token) });
    });
    return true;
  }
  if (msg && msg.type === "reconnect") {
    backoffMs = 1500;
    connectBridge(true).then(() => sendResponse({ ok: true }));
    return true;
  }
  return false;
});

setBadge(false);
chrome.alarms.create(RECONNECT_ALARM, { periodInMinutes: 1 });
connectBridge();
