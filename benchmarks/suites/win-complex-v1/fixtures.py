#!/usr/bin/env python3
"""Deterministic fixtures, HTTP oracle server & Win32 app helpers for `win-complex-v1`.

Zero third-party dependencies, zero PII, zero external network calls.
Covers:
  - W1_arch_canvas_studio:             Pure-<canvas> diagram creation, typing, arrows, align, export
  - W2_cross_window_visual_ops:        Real 2-window Chrome pure-<canvas> board + Ops Console
  - W3_multi_app_explorer_web_notepad: Real 3-app Windows chain (Explorer + Chrome Portal + Win11 Notepad)
  - W4_fault_recovery_modal_and_retry: Pure-<canvas> Ops Wizard with blocking modal + bad defaults + transient sync error
  - W5_2048_128_long_context:          Deterministic seeded 2048 endurance (maxTile >= 128)
  - W6_sungarden_3wave_td:             3-wave, 3-lane real-time Tower Defense with falling-sun servoing
"""
from __future__ import annotations

import base64
import ctypes
import ctypes.wintypes as wt
import http.server
import json
import os
import shutil
import subprocess
import threading
import time
from pathlib import Path
from typing import Any, Callable


COMMON_HEAD = r"""<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>__TITLE__</title>
<style>
  * { box-sizing: border-box; user-select: none; }
  html, body {
    margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden;
    background: __BG__;
  }
  #cv {
    display: block; width: 100vw; height: 100vh; outline: none;
  }
</style>
</head>
<body>
<canvas id="cv" tabindex="0"></canvas>
<script>
const TASK_ID = "__TASK_ID__";
const cv = document.getElementById("cv");
const ctx = cv.getContext("2d");
let W = 1280, H = 800;

function resizeCanvas() {
  const dpr = window.devicePixelRatio || 1;
  W = window.innerWidth;
  H = window.innerHeight;
  cv.width = Math.round(W * dpr);
  cv.height = Math.round(H * dpr);
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  if (typeof render === "function") render();
}

function rrect(x, y, w, h, r) {
  ctx.beginPath();
  ctx.moveTo(x + r, y);
  ctx.arcTo(x + w, y, x + w, y + h, r);
  ctx.arcTo(x + w, y + h, x, y + h, r);
  ctx.arcTo(x, y + h, x, y, r);
  ctx.arcTo(x, y, x + w, y, r);
  ctx.closePath();
}

function inRect(px, py, r) {
  return r && px >= r.x && px <= r.x + r.w && py >= r.y && py <= r.y + r.h;
}

function postState(payload) {
  try {
    fetch("/__state/" + TASK_ID, {
      method: "POST",
      headers: {"Content-Type": "application/json"},
      body: JSON.stringify(payload),
      keepalive: true,
    }).catch(() => {});
  } catch (e) {}
}

window.addEventListener("resize", resizeCanvas);
"""

COMMON_TAIL = r"""
resizeCanvas();
cv.focus();
if (typeof emitState === "function") emitState();
setInterval(() => { if (typeof emitState === "function") emitState(); }, 450);
</script>
</body>
</html>
"""


def _wrap(task_id: str, title: str, bg: str, body_js: str) -> str:
    return (
        COMMON_HEAD.replace("__TITLE__", title)
        .replace("__BG__", bg)
        .replace("__TASK_ID__", task_id)
        + body_js
        + COMMON_TAIL
    )


# ---------------------------------------------------------------------------
# W1: Pure-<canvas> Architecture Diagram Studio
# ---------------------------------------------------------------------------
W1_HTML = _wrap(
    "W1_arch_canvas_studio",
    "WinComplex W1 ArchStudio",
    "#0f172a",
    r"""
const COLORS = {
  blue:   {fill: "#dbeafe", stroke: "#2563eb", text: "#1e3a8a", label: "Blue"},
  green:  {fill: "#dcfce7", stroke: "#16a34a", text: "#14532d", label: "Green"},
  amber:  {fill: "#fef3c7", stroke: "#d97706", text: "#78350f", label: "Amber"},
  purple: {fill: "#f3e8ff", stroke: "#9333ea", text: "#581c87", label: "Purple"},
  red:    {fill: "#fee2e2", stroke: "#dc2626", text: "#7f1d1d", label: "Red"},
};

const state = {
  tool: "select",
  activeColor: "amber",
  selectedNodeId: null,
  connectFromId: null,
  editingNodeId: null,
  aligned: false,
  exported: false,
  clicks: 0,
  nextId: 4,
  nodes: [
    {id: "n1", label: "Client",  color: "blue",   x: 240, y: 360, w: 146, h: 74},
    {id: "n2", label: "Gateway", color: "red",    x: 470, y: 455, w: 146, h: 74},
    {id: "n3", label: "DB",      color: "purple", x: 930, y: 360, w: 146, h: 74},
  ],
  edges: [
    {from: "n1", to: "n2"},
  ],
};

function layout() {
  const topH = 56;
  const leftW = 156;
  const rightW = 286;
  const tools = [
    {id: "select",  label: "Select",  x: 16, y: topH + 22,  w: 124, h: 42},
    {id: "add_box", label: "Add Box", x: 16, y: topH + 74,  w: 124, h: 42},
    {id: "connect", label: "Connect", x: 16, y: topH + 126, w: 124, h: 42},
  ];
  const swatches = ["blue", "green", "amber", "purple"].map((cid, i) => ({
    id: cid,
    x: 16 + (i % 2) * 64,
    y: topH + 218 + Math.floor(i / 2) * 56,
    w: 58,
    h: 46,
  }));
  const btnAlign  = {x: 16, y: topH + 360, w: 124, h: 44};
  const btnExport = {x: 16, y: topH + 418, w: 124, h: 46};
  const canvasArea = {x: leftW, y: topH, w: Math.max(400, W - leftW - rightW), h: Math.max(300, H - topH)};
  const specPanel  = {x: W - rightW, y: topH, w: rightW, h: Math.max(300, H - topH)};
  return {topH, leftW, rightW, tools, swatches, btnAlign, btnExport, canvasArea, specPanel};
}

function drawArrow(x1, y1, x2, y2) {
  const dx = x2 - x1, dy = y2 - y1;
  const ang = Math.atan2(dy, dx);
  ctx.strokeStyle = "#334155";
  ctx.lineWidth = 3;
  ctx.beginPath();
  ctx.moveTo(x1, y1);
  ctx.lineTo(x2, y2);
  ctx.stroke();
  const hl = 12;
  ctx.fillStyle = "#334155";
  ctx.beginPath();
  ctx.moveTo(x2, y2);
  ctx.lineTo(x2 - hl * Math.cos(ang - 0.42), y2 - hl * Math.sin(ang - 0.42));
  ctx.lineTo(x2 - hl * Math.cos(ang + 0.42), y2 - hl * Math.sin(ang + 0.42));
  ctx.closePath();
  ctx.fill();
}

function nodeById(id) { return state.nodes.find((n) => n.id === id) || null; }

function render() {
  const L = layout();
  ctx.fillStyle = "#f8fafc";
  ctx.fillRect(0, 0, W, H);

  ctx.fillStyle = "#cbd5e1";
  for (let gx = L.canvasArea.x + 24; gx < L.canvasArea.x + L.canvasArea.w; gx += 32) {
    for (let gy = L.canvasArea.y + 24; gy < L.canvasArea.y + L.canvasArea.h; gy += 32) {
      ctx.fillRect(gx, gy, 2, 2);
    }
  }

  ctx.fillStyle = "#0f172a";
  ctx.fillRect(0, 0, W, L.topH);
  ctx.fillStyle = "#f8fafc";
  ctx.font = "700 18px sans-serif";
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText("ArchStudio Canvas — Pipeline Diagram", 20, L.topH / 2);

  let badgeText = state.exported ? "Exported OK" : (state.aligned ? "Row Aligned" : "Draft");
  let badgeBg   = state.exported ? "#16a34a" : (state.aligned ? "#2563eb" : "#475569");
  rrect(W - 460, 12, 146, 32, 8);
  ctx.fillStyle = badgeBg;
  ctx.fill();
  ctx.fillStyle = "#ffffff";
  ctx.font = "700 13px sans-serif";
  ctx.textAlign = "center";
  ctx.fillText(badgeText, W - 387, 28);

  ctx.fillStyle = "#1e293b";
  ctx.fillRect(0, L.topH, L.leftW, H - L.topH);
  ctx.fillStyle = "#94a3b8";
  ctx.font = "700 11px sans-serif";
  ctx.textAlign = "left";
  ctx.fillText("TOOLS", 16, L.topH + 12);
  for (const t of L.tools) {
    const active = state.tool === t.id;
    rrect(t.x, t.y, t.w, t.h, 8);
    ctx.fillStyle = active ? "#2563eb" : "#334155";
    ctx.fill();
    ctx.strokeStyle = active ? "#93c5fd" : "#475569";
    ctx.lineWidth = 2;
    ctx.stroke();
    ctx.fillStyle = "#f8fafc";
    ctx.font = "700 14px sans-serif";
    ctx.textAlign = "center";
    ctx.fillText(t.label, t.x + t.w / 2, t.y + t.h / 2);
  }

  ctx.fillStyle = "#94a3b8";
  ctx.font = "700 11px sans-serif";
  ctx.textAlign = "left";
  ctx.fillText("NODE COLOR", 16, L.topH + 202);
  for (const sw of L.swatches) {
    const col = COLORS[sw.id];
    const active = state.activeColor === sw.id;
    rrect(sw.x, sw.y, sw.w, sw.h, 8);
    ctx.fillStyle = col.stroke;
    ctx.fill();
    ctx.strokeStyle = active ? "#ffffff" : "#0f172a";
    ctx.lineWidth = active ? 3.5 : 1.5;
    ctx.stroke();
    ctx.fillStyle = "#ffffff";
    ctx.font = "700 11px sans-serif";
    ctx.textAlign = "center";
    ctx.fillText(col.label, sw.x + sw.w / 2, sw.y + sw.h / 2);
  }

  rrect(L.btnAlign.x, L.btnAlign.y, L.btnAlign.w, L.btnAlign.h, 8);
  ctx.fillStyle = state.aligned ? "#0284c7" : "#475569";
  ctx.fill();
  ctx.fillStyle = "#ffffff";
  ctx.font = "700 14px sans-serif";
  ctx.textAlign = "center";
  ctx.fillText("Align Row", L.btnAlign.x + L.btnAlign.w / 2, L.btnAlign.y + L.btnAlign.h / 2);

  rrect(L.btnExport.x, L.btnExport.y, L.btnExport.w, L.btnExport.h, 8);
  ctx.fillStyle = state.exported ? "#15803d" : "#16a34a";
  ctx.fill();
  ctx.fillStyle = "#ffffff";
  ctx.font = "700 15px sans-serif";
  ctx.textAlign = "center";
  ctx.fillText("Export", L.btnExport.x + L.btnExport.w / 2, L.btnExport.y + L.btnExport.h / 2);

  ctx.fillStyle = "#1e293b";
  ctx.fillRect(L.specPanel.x, L.specPanel.y, L.specPanel.w, L.specPanel.h);
  ctx.fillStyle = "#f8fafc";
  ctx.font = "700 16px sans-serif";
  ctx.textAlign = "left";
  ctx.fillText("Target Architecture Spec", L.specPanel.x + 18, L.specPanel.y + 30);

  const specLines = [
    "1. Four nodes left-to-right:",
    "   - Client   (Blue)",
    "   - Gateway  (Green) [Fix Red!]",
    "   - Cache    (Amber) [Add New]",
    "   - DB       (Purple)",
    "",
    "2. Directed arrows:",
    "   Client -> Gateway",
    "   Gateway -> Cache",
    "   Cache -> DB",
    "",
    "3. Finalize:",
    "   Click Align Row, then Export.",
    "",
    "Tips:",
    "- Select node + click Color",
    "  swatch to recolor it.",
    "- Add Box + click empty spot,",
    "  then type label + Enter.",
    "- Connect: click Source node,",
    "  then click Target node.",
  ];
  ctx.font = "500 13px monospace";
  specLines.forEach((line, idx) => {
    if (line.includes("[Fix") || line.includes("[Add")) ctx.fillStyle = "#fde047";
    else if (line.startsWith("1.") || line.startsWith("2.") || line.startsWith("3.")) ctx.fillStyle = "#38bdf8";
    else ctx.fillStyle = "#cbd5e1";
    ctx.fillText(line, L.specPanel.x + 16, L.specPanel.y + 68 + idx * 24);
  });

  let hint = "Tool: " + state.tool;
  if (state.tool === "connect") {
    hint = state.connectFromId
      ? "Connect: click TARGET node from " + (nodeById(state.connectFromId)?.label || "?")
      : "Connect: click SOURCE node first";
  } else if (state.editingNodeId) {
    hint = "Typing label for new node — press Enter to confirm";
  } else if (state.selectedNodeId) {
    hint = "Selected: " + (nodeById(state.selectedNodeId)?.label || "?") + " (click color swatch to change color)";
  }
  rrect(L.canvasArea.x + 20, L.canvasArea.y + 16, Math.min(540, L.canvasArea.w - 40), 34, 8);
  ctx.fillStyle = "#e2e8f0";
  ctx.fill();
  ctx.fillStyle = "#0f172a";
  ctx.font = "600 13px sans-serif";
  ctx.textAlign = "left";
  ctx.fillText(hint, L.canvasArea.x + 34, L.canvasArea.y + 33);

  for (const e of state.edges) {
    const a = nodeById(e.from), b = nodeById(e.to);
    if (!a || !b) continue;
    drawArrow(a.x + a.w, a.y + a.h / 2, b.x - 4, b.y + b.h / 2);
  }

  const hasCache = state.nodes.some((n) => (n.label || "").trim().toLowerCase() === "cache");
  if (!hasCache) {
    ctx.save();
    ctx.setLineDash([7, 6]);
    ctx.strokeStyle = "#94a3b8";
    ctx.lineWidth = 2;
    rrect(700, 360, 146, 74, 12);
    ctx.stroke();
    ctx.fillStyle = "#94a3b8";
    ctx.font = "600 12px sans-serif";
    ctx.textAlign = "center";
    ctx.fillText("(missing slot)", 773, 397);
    ctx.restore();
  }

  for (const n of state.nodes) {
    const col = COLORS[n.color] || COLORS.blue;
    const isSel = state.selectedNodeId === n.id || state.connectFromId === n.id;
    const isEd = state.editingNodeId === n.id;
    rrect(n.x, n.y, n.w, n.h, 12);
    ctx.fillStyle = col.fill;
    ctx.fill();
    ctx.strokeStyle = isEd ? "#dc2626" : (isSel ? "#0f172a" : col.stroke);
    ctx.lineWidth = isEd || isSel ? 3.5 : 2.5;
    ctx.stroke();
    ctx.fillStyle = col.text;
    ctx.font = "700 18px sans-serif";
    ctx.textAlign = "center";
    ctx.fillText((n.label || "") + (isEd ? "|" : ""), n.x + n.w / 2, n.y + n.h / 2 - 7);
    ctx.font = "600 11px sans-serif";
    ctx.fillStyle = col.stroke;
    ctx.fillText(col.label, n.x + n.w / 2, n.y + n.h / 2 + 17);
  }
}

function emitState() {
  const edgesNamed = state.edges.map((e) => ({
    from: (nodeById(e.from)?.label || "").trim(),
    to: (nodeById(e.to)?.label || "").trim(),
  }));
  postState({
    task: TASK_ID,
    tool: state.tool,
    activeColor: state.activeColor,
    aligned: state.aligned,
    exported: state.exported,
    clicks: state.clicks,
    nodes: state.nodes.map((n) => ({
      id: n.id, label: (n.label || "").trim(), color: n.color, x: Math.round(n.x), y: Math.round(n.y),
    })),
    edges: edgesNamed,
  });
}

function hitNode(x, y) {
  for (let i = state.nodes.length - 1; i >= 0; i--) {
    if (inRect(x, y, state.nodes[i])) return state.nodes[i];
  }
  return null;
}

cv.addEventListener("mousedown", (ev) => {
  cv.focus();
  state.clicks++;
  const x = ev.clientX, y = ev.clientY;
  const L = layout();
  for (const t of L.tools) {
    if (inRect(x, y, t)) { state.editingNodeId = null; state.tool = t.id; state.connectFromId = null; render(); emitState(); return; }
  }
  for (const sw of L.swatches) {
    if (inRect(x, y, sw)) {
      state.activeColor = sw.id;
      if (state.selectedNodeId) { const n = nodeById(state.selectedNodeId); if (n) n.color = sw.id; }
      render(); emitState(); return;
    }
  }
  if (inRect(x, y, L.btnAlign)) {
    state.editingNodeId = null;
    const sorted = [...state.nodes].sort((a, b) => a.x - b.x);
    const startX = L.canvasArea.x + 65;
    const stepX = Math.min(220, Math.floor((L.canvasArea.w - 150) / Math.max(1, sorted.length)));
    const rowY = Math.round(L.canvasArea.y + L.canvasArea.h * 0.48);
    sorted.forEach((n, idx) => { n.x = startX + idx * Math.max(175, stepX); n.y = rowY; });
    state.aligned = true;
    render(); emitState(); return;
  }
  if (inRect(x, y, L.btnExport)) {
    state.editingNodeId = null; state.exported = true; render(); emitState(); return;
  }
  if (inRect(x, y, L.canvasArea)) {
    const hit = hitNode(x, y);
    if (state.tool === "select") {
      state.editingNodeId = null;
      state.selectedNodeId = hit ? hit.id : null;
    } else if (state.tool === "add_box") {
      if (hit) { state.selectedNodeId = hit.id; state.editingNodeId = hit.id; }
      else {
        const nid = "n" + (state.nextId++);
        const nx = Math.max(L.canvasArea.x + 20, Math.min(L.canvasArea.x + L.canvasArea.w - 166, Math.round(x - 73)));
        const ny = Math.max(L.canvasArea.y + 60, Math.min(L.canvasArea.y + L.canvasArea.h - 90, Math.round(y - 37)));
        const node = {id: nid, label: "", color: state.activeColor, x: nx, y: ny, w: 146, h: 74};
        state.nodes.push(node);
        state.selectedNodeId = nid;
        state.editingNodeId = nid;
        state.aligned = false;
      }
    } else if (state.tool === "connect") {
      state.editingNodeId = null;
      if (hit) {
        if (!state.connectFromId) state.connectFromId = hit.id;
        else if (state.connectFromId !== hit.id) {
          if (!state.edges.some((e) => e.from === state.connectFromId && e.to === hit.id)) {
            state.edges.push({from: state.connectFromId, to: hit.id});
          }
          state.connectFromId = null;
        } else state.connectFromId = null;
      }
    }
    render(); emitState();
  }
});

window.addEventListener("keydown", (ev) => {
  if (!state.editingNodeId) return;
  const n = nodeById(state.editingNodeId);
  if (!n) return;
  if (ev.key === "Enter" || ev.key === "Escape") { state.editingNodeId = null; ev.preventDefault(); }
  else if (ev.key === "Backspace") { n.label = n.label.slice(0, -1); ev.preventDefault(); }
  else if (ev.key.length === 1 && !ev.ctrlKey && !ev.metaKey && !ev.altKey) {
    if (n.label.length < 18) n.label += ev.key;
    ev.preventDefault();
  }
  render(); emitState();
});

window.addEventListener("paste", (ev) => {
  if (!state.editingNodeId) return;
  const n = nodeById(state.editingNodeId);
  if (!n) return;
  const txt = (ev.clipboardData && ev.clipboardData.getData("text")) || "";
  const clean = txt.replace(/[\r\n\t]+/g, " ").trim();
  if (clean) { n.label = (n.label + clean).slice(0, 18); ev.preventDefault(); render(); emitState(); }
});
""",
)


# ---------------------------------------------------------------------------
# W2: Real 2-Window Chrome Cross-App Visual Ops (Board + Console)
# ---------------------------------------------------------------------------
W2_BOARD_HTML = _wrap(
    "W2_board",
    "WinComplex W2 Metrics Board",
    "#0f172a",
    r"""
const state = { scrollY: 0, maxScrollY: 0, totalH: 1480 };

function render() {
  const maxS = Math.max(0, state.totalH - H);
  state.scrollY = Math.max(0, Math.min(maxS, state.scrollY));
  if (state.scrollY > state.maxScrollY) state.maxScrollY = state.scrollY;
  ctx.fillStyle = "#0f172a"; ctx.fillRect(0, 0, W, H);
  ctx.save(); ctx.translate(0, -state.scrollY);

  ctx.fillStyle = "#1e293b"; ctx.fillRect(0, 0, W, 86);
  ctx.fillStyle = "#f8fafc"; ctx.font = "700 24px sans-serif";
  ctx.textAlign = "left"; ctx.textBaseline = "middle";
  ctx.fillText("Q4 Regional Telemetry Board (Visual Only — Scroll Down for Section 2)", 40, 44);

  rrect(40, 114, W - 110, 520, 16);
  ctx.fillStyle = "#1e293b"; ctx.fill();
  ctx.strokeStyle = "#334155"; ctx.lineWidth = 2; ctx.stroke();

  ctx.fillStyle = "#38bdf8"; ctx.font = "700 20px sans-serif";
  ctx.fillText("SECTION 1 — REGIONAL TRAFFIC & TARGET QPS", 72, 154);

  const bars = [
    {name: "US-East", val: 48, col: "#64748b"},
    {name: "EU-West", val: 54, col: "#64748b"},
    {name: "Tokyo",   val: 75, col: "#10b981"},
    {name: "Sydney",  val: 39, col: "#64748b"},
  ];
  const baseY = 470;
  bars.forEach((b, i) => {
    const bx = 110 + i * 210, bh = b.val * 3.1;
    rrect(bx, baseY - bh, 120, bh, 10);
    ctx.fillStyle = b.col; ctx.fill();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 22px sans-serif"; ctx.textAlign = "center";
    ctx.fillText(String(b.val), bx + 60, baseY - bh - 18);
    ctx.fillStyle = "#e2e8f0"; ctx.font = "700 18px sans-serif";
    ctx.fillText(b.name, bx + 60, baseY + 28);
  });

  ctx.textAlign = "left";
  rrect(72, 530, W - 174, 78, 12);
  ctx.fillStyle = "#0f172a"; ctx.fill();
  ctx.strokeStyle = "#10b981"; ctx.lineWidth = 2; ctx.stroke();
  ctx.fillStyle = "#ecfdf5"; ctx.font = "700 20px monospace";
  ctx.fillText("Peak Region = Tokyo   |   Target QPS = 75   |   Auto Scale = ON", 98, 569);

  ctx.fillStyle = "#fbbf24"; ctx.font = "700 18px sans-serif"; ctx.textAlign = "center";
  ctx.fillText("▼  SCROLL DOWN FOR SECTION 2 (RETRY LIMIT, ALERT MODE & FLAGS)  ▼", W / 2, 684);

  rrect(40, 740, W - 110, 560, 16);
  ctx.fillStyle = "#1e293b"; ctx.fill();
  ctx.strokeStyle = "#f59e0b"; ctx.lineWidth = 2.5; ctx.stroke();

  ctx.textAlign = "left"; ctx.fillStyle = "#fbbf24"; ctx.font = "700 22px sans-serif";
  ctx.fillText("SECTION 2 — RELIABILITY & ROLLOUT POLICY (REQUIRED)", 72, 788);

  const cards = [
    {k: "Retry Limit",    v: "30",     sub: "Slider value (0–100)", bg: "#172554", bd: "#3b82f6"},
    {k: "Alert Mode",     v: "Strict", sub: "Policy selector",      bg: "#3b0764", bd: "#a855f7"},
    {k: "Canary Rollout", v: "ON",     sub: "Enable checkbox",      bg: "#052e16", bd: "#22c55e"},
    {k: "Debug Dump",     v: "OFF",    sub: "Must stay unchecked",  bg: "#450a0a", bd: "#ef4444"},
  ];
  cards.forEach((c, idx) => {
    const col = idx % 2, row = Math.floor(idx / 2);
    const cx = 76 + col * 520, cy = 840 + row * 196;
    rrect(cx, cy, 480, 162, 14);
    ctx.fillStyle = c.bg; ctx.fill();
    ctx.strokeStyle = c.bd; ctx.lineWidth = 2.5; ctx.stroke();
    ctx.fillStyle = "#cbd5e1"; ctx.font = "600 18px sans-serif"; ctx.fillText(c.k, cx + 28, cy + 40);
    ctx.fillStyle = "#ffffff"; ctx.font = "800 42px monospace"; ctx.fillText(c.v, cx + 28, cy + 98);
    ctx.fillStyle = "#94a3b8"; ctx.font = "500 14px sans-serif"; ctx.fillText(c.sub, cx + 28, cy + 138);
  });
  ctx.restore();

  const sbX = W - 26;
  ctx.fillStyle = "#1e293b"; ctx.fillRect(sbX, 16, 12, H - 32);
  const ratio = H / state.totalH;
  const thumbH = Math.max(48, Math.round((H - 32) * ratio));
  const thumbY = 16 + Math.round((H - 32 - thumbH) * (maxS > 0 ? state.scrollY / maxS : 0));
  rrect(sbX, thumbY, 12, thumbH, 6);
  ctx.fillStyle = "#38bdf8"; ctx.fill();
}

function emitState() { postState({ task: TASK_ID, scrollY: Math.round(state.scrollY), maxScrollY: Math.round(state.maxScrollY) }); }

window.addEventListener("wheel", (ev) => { state.scrollY += ev.deltaY * 1.1; render(); emitState(); }, {passive: true});
window.addEventListener("keydown", (ev) => {
  if (ev.key === "PageDown" || ev.key === "ArrowDown") { state.scrollY += ev.key === "PageDown" ? 360 : 120; render(); emitState(); }
  else if (ev.key === "PageUp" || ev.key === "ArrowUp") { state.scrollY -= ev.key === "PageUp" ? 360 : 120; render(); emitState(); }
  else if (ev.key === "End") { state.scrollY = state.totalH; render(); emitState(); }
  else if (ev.key === "Home") { state.scrollY = 0; render(); emitState(); }
});
""",
)

W2_CONSOLE_HTML = _wrap(
    "W2_cross_window_visual_ops",
    "WinComplex W2 Ops Console",
    "#0b1120",
    r"""
const state = {
  region: "US-East", qps: 20, retry: 80, alertMode: "Relaxed",
  autoScale: false, canary: false, debugDump: true, applied: false, dragging: null, clicks: 0,
};

function layout() {
  const cardX = Math.max(60, Math.round((W - 920) / 2));
  const cardW = Math.min(920, W - 120);
  const regions = ["US-East", "EU-West", "Tokyo", "Sydney"].map((name, i) => ({
    name, x: cardX + 36 + i * 195, y: 158, w: 172, h: 48,
  }));
  const qpsTrack   = {x: cardX + 210, y: 274, w: 540, h: 16};
  const retryTrack = {x: cardX + 210, y: 368, w: 540, h: 16};
  const modes = ["Relaxed", "Strict"].map((name, i) => ({
    name, x: cardX + 210 + i * 200, y: 446, w: 176, h: 48,
  }));
  const toggles = [
    {key: "autoScale", label: "Auto Scale",     x: cardX + 36,  y: 546, w: 256, h: 52},
    {key: "canary",    label: "Canary Rollout", x: cardX + 324, y: 546, w: 256, h: 52},
    {key: "debugDump", label: "Debug Dump",     x: cardX + 612, y: 546, w: 256, h: 52},
  ];
  const btnApply = {x: cardX + cardW - 260, y: 642, w: 224, h: 54};
  return {cardX, cardW, regions, qpsTrack, retryTrack, modes, toggles, btnApply};
}

function drawSlider(label, val, track) {
  ctx.fillStyle = "#e2e8f0"; ctx.font = "700 17px sans-serif";
  ctx.textAlign = "left"; ctx.textBaseline = "middle";
  ctx.fillText(label, track.x - 174, track.y + 8);
  rrect(track.x, track.y, track.w, track.h, 8);
  ctx.fillStyle = "#334155"; ctx.fill();
  rrect(track.x, track.y, Math.max(8, Math.round((val / 100) * track.w)), track.h, 8);
  ctx.fillStyle = "#38bdf8"; ctx.fill();
  ctx.fillStyle = "#94a3b8"; ctx.font = "600 12px monospace"; ctx.textAlign = "center";
  [0, 25, 50, 75, 100].forEach((tick) => ctx.fillText(String(tick), track.x + (tick / 100) * track.w, track.y + 32));
  const kx = track.x + (val / 100) * track.w;
  ctx.beginPath(); ctx.arc(kx, track.y + track.h / 2, 14, 0, Math.PI * 2);
  ctx.fillStyle = "#f8fafc"; ctx.fill(); ctx.strokeStyle = "#0284c7"; ctx.lineWidth = 3; ctx.stroke();
  rrect(track.x + track.w + 26, track.y - 12, 82, 40, 8);
  ctx.fillStyle = "#0f172a"; ctx.fill(); ctx.strokeStyle = "#475569"; ctx.lineWidth = 1.5; ctx.stroke();
  ctx.fillStyle = "#38bdf8"; ctx.font = "800 20px monospace"; ctx.textAlign = "center";
  ctx.fillText(String(val), track.x + track.w + 67, track.y + 8);
}

function render() {
  const L = layout();
  ctx.fillStyle = "#0b1120"; ctx.fillRect(0, 0, W, H);
  ctx.fillStyle = "#1e293b"; ctx.fillRect(0, 0, W, 74);
  ctx.fillStyle = "#f8fafc"; ctx.font = "700 22px sans-serif";
  ctx.textAlign = "left"; ctx.textBaseline = "middle";
  ctx.fillText("Ops Policy Console — Apply Parameters from Metrics Board", 36, 37);
  rrect(L.cardX, 104, L.cardW, 624, 18);
  ctx.fillStyle = "#111827"; ctx.fill(); ctx.strokeStyle = "#334155"; ctx.lineWidth = 2; ctx.stroke();
  ctx.fillStyle = "#94a3b8"; ctx.font = "700 14px sans-serif";
  ctx.fillText("TARGET REGION", L.cardX + 36, 134);
  for (const r of L.regions) {
    const sel = state.region === r.name;
    rrect(r.x, r.y, r.w, r.h, 10);
    ctx.fillStyle = sel ? "#2563eb" : "#1e293b"; ctx.fill();
    ctx.strokeStyle = sel ? "#93c5fd" : "#475569"; ctx.lineWidth = 2; ctx.stroke();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 16px sans-serif"; ctx.textAlign = "center";
    ctx.fillText(r.name, r.x + r.w / 2, r.y + r.h / 2);
  }
  drawSlider("Target QPS", state.qps, L.qpsTrack);
  drawSlider("Retry Limit", state.retry, L.retryTrack);
  ctx.fillStyle = "#e2e8f0"; ctx.font = "700 17px sans-serif"; ctx.textAlign = "left";
  ctx.fillText("Alert Mode", L.cardX + 36, 470);
  for (const m of L.modes) {
    const sel = state.alertMode === m.name;
    rrect(m.x, m.y, m.w, m.h, 10);
    ctx.fillStyle = sel ? "#7c3aed" : "#1e293b"; ctx.fill();
    ctx.strokeStyle = sel ? "#c4b5fd" : "#475569"; ctx.lineWidth = 2; ctx.stroke();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 16px sans-serif"; ctx.textAlign = "center";
    ctx.fillText(m.name, m.x + m.w / 2, m.y + m.h / 2);
  }
  for (const tg of L.toggles) {
    const on = Boolean(state[tg.key]);
    rrect(tg.x, tg.y, tg.w, tg.h, 12);
    ctx.fillStyle = on ? "#064e3b" : "#1e293b"; ctx.fill();
    ctx.strokeStyle = on ? "#10b981" : "#475569"; ctx.lineWidth = 2; ctx.stroke();
    rrect(tg.x + 16, tg.y + 13, 26, 26, 6);
    ctx.fillStyle = on ? "#10b981" : "#0f172a"; ctx.fill();
    ctx.strokeStyle = "#cbd5e1"; ctx.lineWidth = 2; ctx.stroke();
    if (on) { ctx.fillStyle = "#ffffff"; ctx.font = "800 18px sans-serif"; ctx.textAlign = "center"; ctx.fillText("✓", tg.x + 29, tg.y + 27); }
    ctx.fillStyle = "#f8fafc"; ctx.font = "700 16px sans-serif"; ctx.textAlign = "left";
    ctx.fillText(tg.label + (on ? " (ON)" : " (OFF)"), tg.x + 54, tg.y + 27);
  }
  ctx.fillStyle = state.applied ? "#4ade80" : "#94a3b8"; ctx.font = "700 16px sans-serif"; ctx.textAlign = "left";
  ctx.fillText(state.applied ? "Configuration Applied & Saved ✓" : "Status: Unsaved changes", L.cardX + 36, 669);
  rrect(L.btnApply.x, L.btnApply.y, L.btnApply.w, L.btnApply.h, 12);
  ctx.fillStyle = state.applied ? "#15803d" : "#16a34a"; ctx.fill();
  ctx.fillStyle = "#ffffff"; ctx.font = "700 18px sans-serif"; ctx.textAlign = "center";
  ctx.fillText("Apply Config", L.btnApply.x + L.btnApply.w / 2, L.btnApply.y + L.btnApply.h / 2);
}

function setSliderFromX(track, px) { return Math.round(Math.max(0, Math.min(1, (px - track.x) / track.w)) * 100); }
function emitState() {
  postState({
    task: TASK_ID, region: state.region, qps: state.qps, retry: state.retry,
    alertMode: state.alertMode, autoScale: state.autoScale, canary: state.canary,
    debugDump: state.debugDump, applied: state.applied, clicks: state.clicks,
  });
}

cv.addEventListener("mousedown", (ev) => {
  cv.focus(); state.clicks++;
  const x = ev.clientX, y = ev.clientY, L = layout();
  for (const r of L.regions) { if (inRect(x, y, r)) { state.region = r.name; state.applied = false; render(); emitState(); return; } }
  if (inRect(x, y, {x: L.qpsTrack.x - 16, y: L.qpsTrack.y - 20, w: L.qpsTrack.w + 32, h: 56})) {
    state.dragging = "qps"; state.qps = setSliderFromX(L.qpsTrack, x); state.applied = false; render(); emitState(); return;
  }
  if (inRect(x, y, {x: L.retryTrack.x - 16, y: L.retryTrack.y - 20, w: L.retryTrack.w + 32, h: 56})) {
    state.dragging = "retry"; state.retry = setSliderFromX(L.retryTrack, x); state.applied = false; render(); emitState(); return;
  }
  for (const m of L.modes) { if (inRect(x, y, m)) { state.alertMode = m.name; state.applied = false; render(); emitState(); return; } }
  for (const tg of L.toggles) { if (inRect(x, y, tg)) { state[tg.key] = !state[tg.key]; state.applied = false; render(); emitState(); return; } }
  if (inRect(x, y, L.btnApply)) { state.applied = true; render(); emitState(); return; }
});
window.addEventListener("mousemove", (ev) => {
  if (!state.dragging) return;
  const L = layout();
  if (state.dragging === "qps") state.qps = setSliderFromX(L.qpsTrack, ev.clientX);
  else if (state.dragging === "retry") state.retry = setSliderFromX(L.retryTrack, ev.clientX);
  render();
});
window.addEventListener("mouseup", () => { if (state.dragging) { state.dragging = null; emitState(); } });
""",
)


# ---------------------------------------------------------------------------
# W3: 3-App Windows Native Chain (Explorer + Chrome Release Portal + Win11 Notepad)
# ---------------------------------------------------------------------------
W3_PORTAL_HTML = r"""<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>WinComplex W3 Release Portal</title>
<style>
  * { box-sizing: border-box; font-family: "Segoe UI", system-ui, sans-serif; }
  body { margin: 0; background: #0f172a; color: #f8fafc; padding: 28px 36px; }
  h1 { margin: 0 0 8px; font-size: 24px; }
  .sub { color: #94a3b8; margin-bottom: 24px; font-size: 14px; }
  .grid { display: grid; grid-template-columns: repeat(3, 1fr); gap: 18px; margin-bottom: 26px; }
  .card { background: #1e293b; border: 2px solid #334155; border-radius: 14px; padding: 18px 20px; }
  .k { color: #94a3b8; font-size: 13px; text-transform: uppercase; letter-spacing: 0.06em; }
  .v { font-size: 30px; font-weight: 800; margin-top: 8px; font-family: Consolas, monospace; color: #38bdf8; }
  .card.ok .v { color: #4ade80; }
  .panel { background: #1e293b; border: 2px solid #334155; border-radius: 16px; padding: 24px 26px; max-width: 760px; }
  label { display: block; font-size: 14px; font-weight: 600; color: #cbd5e1; margin: 14px 0 6px; }
  input[type=text] {
    width: 100%; padding: 12px 14px; border-radius: 10px; border: 2px solid #475569;
    background: #0f172a; color: #f8fafc; font-size: 16px; outline: none;
  }
  input[type=text]:focus { border-color: #38bdf8; }
  .row { display: flex; align-items: center; gap: 18px; margin-top: 22px; }
  button {
    padding: 12px 24px; border: none; border-radius: 10px; font-size: 16px; font-weight: 700;
    background: #16a34a; color: #fff; cursor: pointer;
  }
  button:hover { background: #15803d; }
  #status { font-size: 15px; font-weight: 700; color: #fbbf24; }
  #status.approved { color: #4ade80; }
</style>
</head>
<body>
  <h1>Release Verification Portal</h1>
  <div class="sub">Cross-check live telemetry below with your local release brief, record summary in Notepad, then approve.</div>
  <div class="grid">
    <div class="card"><div class="k">Active Build</div><div class="v" id="m-build">v2.14.8</div></div>
    <div class="card ok"><div class="k">Canary Error Rate</div><div class="v" id="m-err">0.42%</div></div>
    <div class="card"><div class="k">Gate Status</div><div class="v" id="m-gate">Pending</div></div>
  </div>
  <div class="panel">
    <h2 style="margin:0 0 6px;font-size:18px;">Release Sign-Off Form</h2>
    <label for="ticket">Release Ticket ID (from release_brief.txt)</label>
    <input type="text" id="ticket" name="ticket" placeholder="e.g. REL-2026-000" autocomplete="off" />
    <label for="note">Review Note</label>
    <input type="text" id="note" name="note" placeholder="e.g. Verified OK" autocomplete="off" />
    <div class="row">
      <button type="button" id="approveBtn">Approve &amp; Log</button>
      <div id="status">Status: Awaiting Approval</div>
    </div>
  </div>
<script>
const TASK_ID = "W3_multi_app_explorer_web_notepad";
let approved = false;
function emitState() {
  const ticket = (document.getElementById("ticket").value || "").trim();
  const note = (document.getElementById("note").value || "").trim();
  fetch("/__state/" + TASK_ID, {
    method: "POST",
    headers: {"Content-Type": "application/json"},
    body: JSON.stringify({task: TASK_ID, ticket, note, approved}),
    keepalive: true,
  }).catch(() => {});
}
document.getElementById("ticket").addEventListener("input", () => { approved = false; emitState(); });
document.getElementById("note").addEventListener("input", () => { approved = false; emitState(); });
document.getElementById("approveBtn").addEventListener("click", () => {
  const ticket = (document.getElementById("ticket").value || "").trim();
  const note = (document.getElementById("note").value || "").trim();
  const st = document.getElementById("status");
  if (!ticket || !note) {
    st.textContent = "Error: Please fill both Release Ticket ID and Review Note first.";
    st.className = "";
    approved = false;
  } else {
    approved = true;
    document.getElementById("m-gate").textContent = "Approved";
    st.textContent = "Status: Approved & Logged (" + ticket + ")";
    st.className = "approved";
  }
  emitState();
});
emitState();
setInterval(emitState, 500);
</script>
</body>
</html>
"""

W3_BRIEF_TEXT = (
    "=== RELEASE BRIEF (READ-ONLY REFERENCE) ===\n"
    "Release Ticket : REL-2026-409\n"
    "Owner Code     : OPS-774\n"
    "Required Note  : Verified OK\n"
    "Target Action  : Copy Ticket, Owner Code, plus Active Build and Canary Error Rate from Chrome Portal into release_summary.txt.\n"
)

W3_SUMMARY_INIT = "# Release Summary\n"


# ---------------------------------------------------------------------------
# W4: Fault Recovery — Unexpected Modal + Bad Defaults + Transient Sync Retry
# ---------------------------------------------------------------------------
W4_HTML = _wrap(
    "W4_fault_recovery_modal_and_retry",
    "WinComplex W4 Fault Recovery Console",
    "#0f172a",
    r"""
const state = {
  step: 1,                  // 1 = preflight, 2 = config & deploy
  modalOpen: false,
  modalTriggered: false,
  modalDismissed: false,
  env: "Staging",           // WRONG default; target = Production
  replicas: 2,              // WRONG default; target = 4
  dryRun: true,             // WRONG default; target = false
  syncState: "stale",       // stale -> failed_once -> verified
  syncRetried: false,
  deployed: false,
  wrongDeployAttempts: 0,
  bannerMsg: "Click 'Begin Deployment Setup' to inspect and fix rollout parameters.",
  clicks: 0,
};

function layout() {
  const cardX = Math.max(80, Math.round((W - 880) / 2));
  const cardW = Math.min(880, W - 160);
  const btnBegin = {x: cardX + 290, y: 390, w: 300, h: 62};
  const modalBox = {x: Math.round(W / 2 - 260), y: Math.round(H / 2 - 145), w: 520, h: 290};
  const btnDismiss = {x: modalBox.x + 150, y: modalBox.y + 206, w: 220, h: 52};

  const envs = ["Staging", "Production"].map((name, i) => ({
    name, x: cardX + 230 + i * 210, y: 176, w: 186, h: 48,
  }));
  const reps = [1, 2, 4, 8].map((val, i) => ({
    val, x: cardX + 230 + i * 116, y: 264, w: 96, h: 48,
  }));
  const dryToggle = {x: cardX + 230, y: 352, w: 280, h: 52};
  const btnRetry  = {x: cardX + 42,  y: 526, w: 230, h: 52};
  const btnDeploy = {x: cardX + cardW - 292, y: 526, w: 250, h: 52};
  return {cardX, cardW, btnBegin, modalBox, btnDismiss, envs, reps, dryToggle, btnRetry, btnDeploy};
}

function render() {
  const L = layout();
  ctx.fillStyle = "#0f172a"; ctx.fillRect(0, 0, W, H);
  ctx.fillStyle = "#1e293b"; ctx.fillRect(0, 0, W, 72);
  ctx.fillStyle = "#f8fafc"; ctx.font = "700 22px sans-serif";
  ctx.textAlign = "left"; ctx.textBaseline = "middle";
  ctx.fillText("Production Rollout Console — Fault-Tolerant Verification", 36, 36);

  // Sync badge top-right
  const syncCol = state.syncState === "verified" ? "#16a34a" : (state.syncState === "failed_once" ? "#dc2626" : "#475569");
  const syncTxt = state.syncState === "verified" ? "Sync: Verified" : (state.syncState === "failed_once" ? "Sync: ERROR" : "Sync: Pending");
  rrect(W - 220, 18, 184, 36, 8);
  ctx.fillStyle = syncCol; ctx.fill();
  ctx.fillStyle = "#ffffff"; ctx.font = "700 14px sans-serif"; ctx.textAlign = "center";
  ctx.fillText(syncTxt, W - 128, 36);

  rrect(L.cardX, 102, L.cardW, 536, 18);
  ctx.fillStyle = "#111827"; ctx.fill();
  ctx.strokeStyle = "#334155"; ctx.lineWidth = 2; ctx.stroke();

  if (state.step === 1) {
    ctx.fillStyle = "#38bdf8"; ctx.font = "700 22px sans-serif"; ctx.textAlign = "center";
    ctx.fillText("Step 1 — Preflight Check", W / 2, 188);
    ctx.fillStyle = "#cbd5e1"; ctx.font = "500 17px sans-serif";
    ctx.fillText("Target Production Config: Environment = Production, Replicas = 4, Dry Run = OFF.", W / 2, 248);
    ctx.fillText("Watch for maintenance popups or transient sync errors and recover cleanly.", W / 2, 286);
    rrect(L.btnBegin.x, L.btnBegin.y, L.btnBegin.w, L.btnBegin.h, 12);
    ctx.fillStyle = "#2563eb"; ctx.fill();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 19px sans-serif";
    ctx.fillText("Begin Deployment Setup", L.btnBegin.x + L.btnBegin.w / 2, L.btnBegin.y + L.btnBegin.h / 2);
  } else {
    ctx.textAlign = "left";
    ctx.fillStyle = "#94a3b8"; ctx.font = "700 14px sans-serif";
    ctx.fillText("STEP 2 — FIX PRE-FILLED DEFAULTS & DEPLOY", L.cardX + 42, 138);

    ctx.fillStyle = "#e2e8f0"; ctx.font = "700 17px sans-serif";
    ctx.fillText("Environment", L.cardX + 42, 200);
    for (const e of L.envs) {
      const sel = state.env === e.name;
      rrect(e.x, e.y, e.w, e.h, 10);
      ctx.fillStyle = sel ? "#2563eb" : "#1e293b"; ctx.fill();
      ctx.strokeStyle = sel ? "#93c5fd" : "#475569"; ctx.lineWidth = 2; ctx.stroke();
      ctx.fillStyle = "#ffffff"; ctx.font = "700 16px sans-serif"; ctx.textAlign = "center";
      ctx.fillText(e.name, e.x + e.w / 2, e.y + e.h / 2);
    }

    ctx.textAlign = "left"; ctx.fillStyle = "#e2e8f0"; ctx.font = "700 17px sans-serif";
    ctx.fillText("Replica Count", L.cardX + 42, 288);
    for (const r of L.reps) {
      const sel = state.replicas === r.val;
      rrect(r.x, r.y, r.w, r.h, 10);
      ctx.fillStyle = sel ? "#7c3aed" : "#1e293b"; ctx.fill();
      ctx.strokeStyle = sel ? "#c4b5fd" : "#475569"; ctx.lineWidth = 2; ctx.stroke();
      ctx.fillStyle = "#ffffff"; ctx.font = "800 18px monospace"; ctx.textAlign = "center";
      ctx.fillText(String(r.val), r.x + r.w / 2, r.y + r.h / 2);
    }

    ctx.textAlign = "left"; ctx.fillStyle = "#e2e8f0"; ctx.font = "700 17px sans-serif";
    ctx.fillText("Dry Run Mode", L.cardX + 42, 378);
    rrect(L.dryToggle.x, L.dryToggle.y, L.dryToggle.w, L.dryToggle.h, 12);
    ctx.fillStyle = state.dryRun ? "#7f1d1d" : "#064e3b"; ctx.fill();
    ctx.strokeStyle = state.dryRun ? "#f87171" : "#10b981"; ctx.lineWidth = 2; ctx.stroke();
    rrect(L.dryToggle.x + 16, L.dryToggle.y + 13, 26, 26, 6);
    ctx.fillStyle = state.dryRun ? "#ef4444" : "#0f172a"; ctx.fill();
    ctx.strokeStyle = "#cbd5e1"; ctx.lineWidth = 2; ctx.stroke();
    if (state.dryRun) { ctx.fillStyle = "#ffffff"; ctx.font = "800 18px sans-serif"; ctx.textAlign = "center"; ctx.fillText("✓", L.dryToggle.x + 29, L.dryToggle.y + 27); }
    ctx.fillStyle = "#f8fafc"; ctx.font = "700 16px sans-serif"; ctx.textAlign = "left";
    ctx.fillText(state.dryRun ? "Dry Run: ON (must turn OFF)" : "Dry Run: OFF (Live Deploy)", L.dryToggle.x + 54, L.dryToggle.y + 27);

    // Status / Error Alert Banner
    rrect(L.cardX + 42, 434, L.cardW - 84, 66, 12);
    const isErr = state.syncState === "failed_once";
    const isOk  = state.deployed;
    ctx.fillStyle = isOk ? "#052e16" : (isErr ? "#450a0a" : "#1e293b");
    ctx.fill();
    ctx.strokeStyle = isOk ? "#22c55e" : (isErr ? "#ef4444" : "#475569");
    ctx.lineWidth = 2.5; ctx.stroke();
    ctx.fillStyle = isOk ? "#4ade80" : (isErr ? "#fca5a5" : "#e2e8f0");
    ctx.font = "700 15px sans-serif"; ctx.textAlign = "left";
    ctx.fillText(state.bannerMsg, L.cardX + 62, 467);

    // Retry Sync button (visible once transient error triggers, or clickable anytime after error)
    if (state.syncState === "failed_once" || state.syncState === "verified") {
      rrect(L.btnRetry.x, L.btnRetry.y, L.btnRetry.w, L.btnRetry.h, 12);
      ctx.fillStyle = state.syncState === "verified" ? "#0f766e" : "#d97706";
      ctx.fill();
      ctx.strokeStyle = "#fde68a"; ctx.lineWidth = state.syncState === "failed_once" ? 3 : 1; ctx.stroke();
      ctx.fillStyle = "#ffffff"; ctx.font = "700 17px sans-serif"; ctx.textAlign = "center";
      ctx.fillText(state.syncState === "verified" ? "Sync Verified ✓" : "Retry Sync", L.btnRetry.x + L.btnRetry.w / 2, L.btnRetry.y + L.btnRetry.h / 2);
    }

    // Validate & Deploy button
    rrect(L.btnDeploy.x, L.btnDeploy.y, L.btnDeploy.w, L.btnDeploy.h, 12);
    ctx.fillStyle = state.deployed ? "#15803d" : "#16a34a";
    ctx.fill();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 17px sans-serif"; ctx.textAlign = "center";
    ctx.fillText(state.deployed ? "Deployed OK ✓" : (state.syncState === "verified" ? "Confirm Deploy" : "Validate & Deploy"),
      L.btnDeploy.x + L.btnDeploy.w / 2, L.btnDeploy.y + L.btnDeploy.h / 2);
  }

  // Blocking unexpected modal overlay
  if (state.modalOpen) {
    ctx.fillStyle = "rgba(2, 6, 23, 0.78)";
    ctx.fillRect(0, 0, W, H);
    rrect(L.modalBox.x, L.modalBox.y, L.modalBox.w, L.modalBox.h, 18);
    ctx.fillStyle = "#1e293b"; ctx.fill();
    ctx.strokeStyle = "#f59e0b"; ctx.lineWidth = 3.5; ctx.stroke();
    ctx.fillStyle = "#fbbf24"; ctx.font = "800 22px sans-serif"; ctx.textAlign = "center";
    ctx.fillText("⚠ Maintenance Notice (Action Required)", W / 2, L.modalBox.y + 52);
    ctx.fillStyle = "#e2e8f0"; ctx.font = "500 16px sans-serif";
    ctx.fillText("Cluster health check refreshed during setup.", W / 2, L.modalBox.y + 112);
    ctx.fillText("Click 'Dismiss Notice' below before editing rollout fields.", W / 2, L.modalBox.y + 148);
    rrect(L.btnDismiss.x, L.btnDismiss.y, L.btnDismiss.w, L.btnDismiss.h, 12);
    ctx.fillStyle = "#f59e0b"; ctx.fill();
    ctx.fillStyle = "#0f172a"; ctx.font = "800 17px sans-serif";
    ctx.fillText("Dismiss Notice", L.btnDismiss.x + L.btnDismiss.w / 2, L.btnDismiss.y + L.btnDismiss.h / 2);
  }
}

function emitState() {
  postState({
    task: TASK_ID,
    step: state.step,
    modalOpen: state.modalOpen,
    modalDismissed: state.modalDismissed,
    env: state.env,
    replicas: state.replicas,
    dryRun: state.dryRun,
    syncState: state.syncState,
    syncRetried: state.syncRetried,
    deployed: state.deployed,
    wrongDeployAttempts: state.wrongDeployAttempts,
    clicks: state.clicks,
  });
}

cv.addEventListener("mousedown", (ev) => {
  cv.focus(); state.clicks++;
  const x = ev.clientX, y = ev.clientY, L = layout();

  if (state.modalOpen) {
    if (inRect(x, y, L.btnDismiss)) {
      state.modalOpen = false;
      state.modalDismissed = true;
      state.bannerMsg = "Notice dismissed. Fix Environment=Production, Replicas=4, Dry Run=OFF, then click Validate & Deploy.";
      render(); emitState();
    }
    return; // Blocks ALL background clicks while modal is open!
  }

  if (state.step === 1) {
    if (inRect(x, y, L.btnBegin)) {
      state.step = 2;
      if (!state.modalTriggered) {
        state.modalTriggered = true;
        state.modalOpen = true;
      }
      render(); emitState();
    }
    return;
  }

  for (const e of L.envs) {
    if (inRect(x, y, e)) { state.env = e.name; state.deployed = false; render(); emitState(); return; }
  }
  for (const r of L.reps) {
    if (inRect(x, y, r)) { state.replicas = r.val; state.deployed = false; render(); emitState(); return; }
  }
  if (inRect(x, y, L.dryToggle)) {
    state.dryRun = !state.dryRun; state.deployed = false; render(); emitState(); return;
  }
  if (state.syncState === "failed_once" && inRect(x, y, L.btnRetry)) {
    state.syncState = "verified";
    state.syncRetried = true;
    state.bannerMsg = "Checksum sync succeeded (Sync: Verified). Now click 'Confirm Deploy' to finish!";
    render(); emitState(); return;
  }
  if (inRect(x, y, L.btnDeploy)) {
    const cfgOk = state.env === "Production" && state.replicas === 4 && state.dryRun === false;
    if (!cfgOk) {
      state.wrongDeployAttempts++;
      state.bannerMsg = "Validation failed: set Production, Replicas=4, and Dry Run=OFF before deploying.";
      render(); emitState(); return;
    }
    if (state.syncState === "stale") {
      // Deterministic injected transient fault on first valid attempt!
      state.syncState = "failed_once";
      state.bannerMsg = "ERROR: Transient checksum mismatch! Click 'Retry Sync' (amber button), then 'Confirm Deploy'.";
      render(); emitState(); return;
    }
    if (state.syncState === "failed_once") {
      state.bannerMsg = "Still unsynced: click 'Retry Sync' first, then click 'Confirm Deploy'.";
      render(); emitState(); return;
    }
    state.deployed = true;
    state.bannerMsg = "Production rollout deployed & verified successfully ✓";
    render(); emitState(); return;
  }
});
""",
)


# ---------------------------------------------------------------------------
# W5: Long-Context Visual Endurance — Deterministic 2048 (maxTile >= 128)
# ---------------------------------------------------------------------------
W5_HTML = _wrap(
    "W5_2048_128_long_context",
    "WinComplex W5 2048-128",
    "#faf8ef",
    r"""
let rng = 1337;
function nextRand() { rng = (rng * 1664525 + 1013904223) >>> 0; return rng / 4294967296; }

const state = {
  grid: [[4, 2, 0, 0], [2, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]],
  score: 0, moves: 0, blockedMoves: 0, lastDir: "none", gameOver: false,
};

function maxTile() {
  let m = 0;
  for (let r = 0; r < 4; r++) for (let c = 0; c < 4; c++) if (state.grid[r][c] > m) m = state.grid[r][c];
  return m;
}
function spawnTile() {
  const empty = [];
  for (let r = 0; r < 4; r++) for (let c = 0; c < 4; c++) if (state.grid[r][c] === 0) empty.push([r, c]);
  if (!empty.length) return;
  const [r, c] = empty[Math.floor(nextRand() * empty.length)];
  state.grid[r][c] = nextRand() < 0.85 ? 2 : 4;
}
function slideLine(line) {
  const nz = line.filter((v) => v !== 0), out = []; let gain = 0;
  for (let i = 0; i < nz.length; i++) {
    if (i + 1 < nz.length && nz[i] === nz[i + 1]) { const m = nz[i] * 2; out.push(m); gain += m; i++; }
    else out.push(nz[i]);
  }
  while (out.length < 4) out.push(0);
  return {out, gain};
}
function canMoveAny() {
  for (let r = 0; r < 4; r++) for (let c = 0; c < 4; c++) {
    if (state.grid[r][c] === 0) return true;
    if (r < 3 && state.grid[r][c] === state.grid[r + 1][c]) return true;
    if (c < 3 && state.grid[r][c] === state.grid[r][c + 1]) return true;
  }
  return false;
}
function doMove(dir) {
  let changed = false, gain = 0;
  const g = state.grid.map((row) => row.slice());
  if (dir === "left" || dir === "right") {
    for (let r = 0; r < 4; r++) {
      const res = slideLine(dir === "right" ? g[r].slice().reverse() : g[r].slice());
      const finalRow = dir === "right" ? res.out.reverse() : res.out;
      for (let c = 0; c < 4; c++) if (finalRow[c] !== g[r][c]) changed = true;
      g[r] = finalRow; gain += res.gain;
    }
  } else {
    for (let c = 0; c < 4; c++) {
      const col = [g[0][c], g[1][c], g[2][c], g[3][c]];
      const res = slideLine(dir === "down" ? col.slice().reverse() : col);
      const out = dir === "down" ? res.out.reverse() : res.out;
      for (let r = 0; r < 4; r++) if (out[r] !== g[r][c]) changed = true;
      for (let r = 0; r < 4; r++) g[r][c] = out[r];
      gain += res.gain;
    }
  }
  state.lastDir = dir;
  if (changed) { state.grid = g; state.score += gain; state.moves += 1; spawnTile(); state.gameOver = !canMoveAny(); }
  else state.blockedMoves += 1;
  render(); emitState();
}

const TILE_STYLE = {
  0: {bg: "#cdc1b4", fg: "#776e65"}, 2: {bg: "#eee4da", fg: "#776e65"}, 4: {bg: "#ede0c8", fg: "#776e65"},
  8: {bg: "#f2b179", fg: "#f9f6f2"}, 16: {bg: "#f59563", fg: "#f9f6f2"}, 32: {bg: "#f67c5f", fg: "#f9f6f2"},
  64: {bg: "#f65e3b", fg: "#f9f6f2"}, 128: {bg: "#edcf72", fg: "#f9f6f2"}, 256: {bg: "#edcc61", fg: "#f9f6f2"},
};

function render() {
  ctx.fillStyle = "#faf8ef"; ctx.fillRect(0, 0, W, H);
  const boardSize = Math.min(540, H - 180), bx = Math.round((W - boardSize) / 2), by = 136;
  ctx.fillStyle = "#776e65"; ctx.font = "800 42px sans-serif"; ctx.textAlign = "left"; ctx.textBaseline = "middle";
  ctx.fillText("2048 Endurance", bx, 64);
  const boxes = [{k: "SCORE", v: String(state.score), w: 120}, {k: "MAX", v: String(maxTile()) + "/128", w: 132}, {k: "MOVES", v: String(state.moves), w: 96}];
  let cx = bx + boardSize;
  for (let i = boxes.length - 1; i >= 0; i--) {
    cx -= boxes[i].w;
    rrect(cx, 32, boxes[i].w, 64, 8);
    ctx.fillStyle = (boxes[i].k === "MAX" && maxTile() >= 128) ? "#16a34a" : "#bbada0"; ctx.fill();
    ctx.fillStyle = "#eee4da"; ctx.font = "700 12px sans-serif"; ctx.textAlign = "center";
    ctx.fillText(boxes[i].k, cx + boxes[i].w / 2, 50);
    ctx.fillStyle = "#ffffff"; ctx.font = "800 22px monospace";
    ctx.fillText(boxes[i].v, cx + boxes[i].w / 2, 76);
    cx -= 10;
  }
  ctx.fillStyle = "#776e65"; ctx.font = "600 15px sans-serif"; ctx.textAlign = "left";
  ctx.fillText(maxTile() >= 128 ? "GOAL REACHED! Max tile >= 128!" :
    (state.gameOver ? "GAME OVER" : "Goal: Merge up to a 128 tile using Arrow keys (Up/Down/Left/Right). Last: " + state.lastDir), bx, 114);
  rrect(bx, by, boardSize, boardSize, 12); ctx.fillStyle = "#bbada0"; ctx.fill();
  const pad = 14, cell = (boardSize - pad * 5) / 4;
  for (let r = 0; r < 4; r++) for (let c = 0; c < 4; c++) {
    const v = state.grid[r][c], st = TILE_STYLE[v] || {bg: "#3c3a32", fg: "#f9f6f2"};
    const x = bx + pad + c * (cell + pad), y = by + pad + r * (cell + pad);
    rrect(x, y, cell, cell, 8); ctx.fillStyle = st.bg; ctx.fill();
    if (v > 0) {
      ctx.fillStyle = st.fg; ctx.font = v >= 100 ? "800 38px sans-serif" : "800 46px sans-serif";
      ctx.textAlign = "center"; ctx.fillText(String(v), x + cell / 2, y + cell / 2 + 2);
    }
  }
}

function emitState() {
  postState({ task: TASK_ID, score: state.score, maxTile: maxTile(), moves: state.moves, blockedMoves: state.blockedMoves, gameOver: state.gameOver, lastDir: state.lastDir });
}
window.addEventListener("keydown", (ev) => {
  if (state.gameOver) return;
  const dir = {ArrowLeft: "left", ArrowRight: "right", ArrowUp: "up", ArrowDown: "down", a: "left", d: "right", w: "up", s: "down"}[ev.key];
  if (dir) { ev.preventDefault(); doMove(dir); }
});
""",
)


# ---------------------------------------------------------------------------
# W6: Real-Time 3-Wave, 3-Lane Tower Defense (calibrated for 8 GB Laptop GPU)
# ---------------------------------------------------------------------------
W6_HTML = _wrap(
    "W6_sungarden_3wave_td",
    "WinComplex W6 SunGarden 3-Wave",
    "#14532d",
    r"""
const ROWS = 3, COLS = 5;
const state = {
  sun: 100, selectedCard: null, fastMode: false, elapsed: 0, won: false, breached: false,
  sunsCollected: 0, plantsPlaced: 0, zombiesDefeated: 0, plants: [], peas: [],
  suns: [
    {id: 1, x: 480, y: 150, vy: 10, targetY: 440, collected: false},
    {id: 2, x: 860, y: 140, vy: 9,  targetY: 500, collected: false},
  ],
  nextSunId: 3, nextSunAt: 7.5,
  zombies: [
    {id: 1, row: 1, x: 1080, hp: 60, maxHp: 60, speed: 10.5, spawnAt: 0.0,  alive: true},
    {id: 2, row: 0, x: 1080, hp: 60, maxHp: 60, speed: 9.5,  spawnAt: 12.0, alive: true},
    {id: 3, row: 2, x: 1080, hp: 60, maxHp: 60, speed: 9.5,  spawnAt: 19.0, alive: true},
    {id: 4, row: 1, x: 1080, hp: 80, maxHp: 80, speed: 9.5,  spawnAt: 30.0, alive: true},
    {id: 5, row: 0, x: 1080, hp: 80, maxHp: 80, speed: 9.0,  spawnAt: 36.0, alive: true},
  ],
};

function layout() {
  const lawnX = 180, lawnY = 148, cellW = 176, cellH = 152;
  const lawnW = COLS * cellW, lawnH = ROWS * cellH;
  return {
    lawnX, lawnY, cellW, cellH, lawnW, lawnH,
    cardPea: {x: 200, y: 20, w: 186, h: 92},
    cardRep: {x: 404, y: 20, w: 186, h: 92},
    btnFast: {x: lawnX + lawnW - 180, y: 34, w: 180, h: 52},
  };
}

let lastTick = performance.now();
function stepSim() {
  const now = performance.now();
  const rawDt = Math.min(0.12, (now - lastTick) / 1000);
  lastTick = now;
  if (state.won || state.breached) { render(); return; }
  const dt = rawDt * (state.fastMode ? 2.2 : 1.0);
  state.elapsed += dt;

  if (state.elapsed >= state.nextSunAt) {
    if (state.suns.filter((s) => !s.collected).length < 3) {
      const xs = [350, 560, 740, 920];
      state.suns.push({
        id: state.nextSunId++, x: xs[state.nextSunId % xs.length], y: 145,
        vy: 9.5, targetY: 360 + ((state.nextSunId * 67) % 210), collected: false,
      });
    }
    state.nextSunAt = state.elapsed + 8.5;
  }
  for (const s of state.suns) { if (!s.collected && s.y < s.targetY) s.y = Math.min(s.targetY, s.y + s.vy * dt); }

  const L = layout();
  for (const p of state.plants) {
    p.cd -= dt;
    if (state.zombies.some((z) => z.alive && state.elapsed >= z.spawnAt && z.row === p.row) && p.cd <= 0) {
      const px = L.lawnX + p.col * L.cellW + L.cellW * 0.72;
      state.peas.push({row: p.row, x: px, dmg: 20});
      if (p.type === "repeater") state.peas.push({row: p.row, x: px - 22, dmg: 20});
      p.cd = 1.45;
    }
  }
  for (let i = state.peas.length - 1; i >= 0; i--) {
    const pea = state.peas[i]; pea.x += 280 * dt; let hit = false;
    for (const z of state.zombies) {
      if (z.alive && state.elapsed >= z.spawnAt && z.row === pea.row && Math.abs(pea.x - z.x) < 28) {
        z.hp -= pea.dmg; hit = true;
        if (z.hp <= 0) { z.alive = false; state.zombiesDefeated++; }
        break;
      }
    }
    if (hit || pea.x > L.lawnX + L.lawnW + 90) state.peas.splice(i, 1);
  }
  for (const z of state.zombies) {
    if (!z.alive || state.elapsed < z.spawnAt) continue;
    z.x -= z.speed * dt;
    if (z.x <= L.lawnX - 18) state.breached = true;
  }
  if (!state.breached && state.zombies.every((z) => !z.alive)) state.won = true;
  render();
}

function render() {
  const L = layout();
  ctx.fillStyle = "#14532d"; ctx.fillRect(0, 0, W, H);
  ctx.fillStyle = "#052e16"; ctx.fillRect(0, 0, W, 126);
  rrect(24, 20, 152, 92, 12); ctx.fillStyle = "#fef08a"; ctx.fill();
  ctx.strokeStyle = "#ca8a04"; ctx.lineWidth = 3; ctx.stroke();
  ctx.fillStyle = "#713f12"; ctx.font = "700 14px sans-serif"; ctx.textAlign = "center"; ctx.textBaseline = "middle";
  ctx.fillText("SUN BANK", 100, 44); ctx.font = "800 34px monospace"; ctx.fillText(String(state.sun), 100, 82);

  for (const c of [{id: "peashooter", rect: L.cardPea, title: "Peashooter", cost: 50, col: "#22c55e"},
                   {id: "repeater", rect: L.cardRep, title: "Repeater (2x)", cost: 100, col: "#0ea5e9"}]) {
    const sel = state.selectedCard === c.id, afford = state.sun >= c.cost;
    rrect(c.rect.x, c.rect.y, c.rect.w, c.rect.h, 12);
    ctx.fillStyle = sel ? "#fef9c3" : (afford ? "#dcfce7" : "#334155"); ctx.fill();
    ctx.strokeStyle = sel ? "#eab308" : (afford ? c.col : "#64748b"); ctx.lineWidth = sel ? 4 : 2.5; ctx.stroke();
    ctx.fillStyle = afford ? "#0f172a" : "#94a3b8"; ctx.font = "700 16px sans-serif";
    ctx.fillText(c.title, c.rect.x + c.rect.w / 2, c.rect.y + 34);
    ctx.font = "800 20px monospace"; ctx.fillText(c.cost + " Sun", c.rect.x + c.rect.w / 2, c.rect.y + 66);
  }
  ctx.fillStyle = "#f8fafc"; ctx.font = "700 18px sans-serif"; ctx.textAlign = "left";
  ctx.fillText("Defeated: " + state.zombiesDefeated + " / " + state.zombies.length, 622, 46);
  ctx.fillStyle = "#fde047"; ctx.font = "600 14px sans-serif";
  ctx.fillText(state.won ? "VICTORY! All 3 waves cleared!" :
    (state.breached ? "BREACHED!" : "Defend all 3 rows! Click falling suns (+50) & plant defenders."), 622, 82);
  rrect(L.btnFast.x, L.btnFast.y, L.btnFast.w, L.btnFast.h, 10);
  ctx.fillStyle = state.fastMode ? "#f59e0b" : "#334155"; ctx.fill();
  ctx.fillStyle = "#ffffff"; ctx.font = "700 15px sans-serif"; ctx.textAlign = "center";
  ctx.fillText(state.fastMode ? "Speed: 2.2x ON" : "Fast Forward 2x", L.btnFast.x + L.btnFast.w / 2, L.btnFast.y + L.btnFast.h / 2);

  for (let r = 0; r < ROWS; r++) {
    ctx.fillStyle = "#bbf7d0"; ctx.font = "700 15px sans-serif"; ctx.textAlign = "right";
    ctx.fillText("Row " + (r + 1), L.lawnX - 20, L.lawnY + r * L.cellH + L.cellH / 2);
    for (let c = 0; c < COLS; c++) {
      ctx.fillStyle = (r + c) % 2 === 0 ? "#4ade80" : "#22c55e";
      ctx.fillRect(L.lawnX + c * L.cellW, L.lawnY + r * L.cellH, L.cellW, L.cellH);
      ctx.strokeStyle = "#166534"; ctx.lineWidth = 2;
      ctx.strokeRect(L.lawnX + c * L.cellW, L.lawnY + r * L.cellH, L.cellW, L.cellH);
    }
  }
  for (const p of state.plants) {
    const cx = L.lawnX + p.col * L.cellW + L.cellW / 2, cy = L.lawnY + p.row * L.cellH + L.cellH / 2;
    ctx.beginPath(); ctx.arc(cx, cy, 34, 0, Math.PI * 2);
    ctx.fillStyle = p.type === "repeater" ? "#0284c7" : "#15803d"; ctx.fill();
    ctx.strokeStyle = "#f0fdf4"; ctx.lineWidth = 3; ctx.stroke();
    ctx.fillStyle = "#ffffff"; ctx.font = "800 15px sans-serif"; ctx.textAlign = "center";
    ctx.fillText(p.type === "repeater" ? "2X" : "PEA", cx, cy + 1);
  }
  for (const pea of state.peas) {
    const py = L.lawnY + pea.row * L.cellH + L.cellH / 2;
    ctx.beginPath(); ctx.arc(pea.x, py, 9, 0, Math.PI * 2);
    ctx.fillStyle = "#bef264"; ctx.fill(); ctx.strokeStyle = "#365314"; ctx.lineWidth = 2; ctx.stroke();
  }
  for (const z of state.zombies) {
    if (!z.alive || state.elapsed < z.spawnAt) continue;
    const zy = L.lawnY + z.row * L.cellH + L.cellH / 2;
    rrect(z.x - 24, zy - 42, 48, 84, 10);
    ctx.fillStyle = "#7f1d1d"; ctx.fill(); ctx.strokeStyle = "#fca5a5"; ctx.lineWidth = 2.5; ctx.stroke();
    ctx.fillStyle = "#ffffff"; ctx.font = "800 14px sans-serif"; ctx.textAlign = "center"; ctx.fillText("Z", z.x, zy - 6);
    ctx.fillStyle = "#1f2937"; ctx.fillRect(z.x - 22, zy + 20, 44, 8);
    ctx.fillStyle = "#ef4444"; ctx.fillRect(z.x - 22, zy + 20, Math.max(0, Math.round(44 * (z.hp / z.maxHp))), 8);
  }
  for (const s of state.suns) {
    if (s.collected) continue;
    ctx.beginPath(); ctx.arc(s.x, s.y, 28, 0, Math.PI * 2);
    ctx.fillStyle = "#facc15"; ctx.fill(); ctx.strokeStyle = "#ea580c"; ctx.lineWidth = 4; ctx.stroke();
    ctx.fillStyle = "#7c2d12"; ctx.font = "800 15px sans-serif"; ctx.textAlign = "center"; ctx.fillText("+50", s.x, s.y + 1);
  }
}

function emitState() {
  const rows = new Set(state.plants.map((p) => p.row));
  postState({
    task: TASK_ID, sun: state.sun, won: state.won, breached: state.breached,
    zombiesDefeated: state.zombiesDefeated, totalZombies: state.zombies.length,
    sunsCollected: state.sunsCollected, plantsPlaced: state.plantsPlaced,
    lanesDefended: rows.size, elapsed: Math.round(state.elapsed * 10) / 10,
  });
}

cv.addEventListener("mousedown", (ev) => {
  cv.focus();
  const x = ev.clientX, y = ev.clientY, L = layout();
  for (const s of state.suns) {
    if (!s.collected && Math.hypot(x - s.x, y - s.y) <= 40) {
      s.collected = true; state.sun += 50; state.sunsCollected++; render(); emitState(); return;
    }
  }
  if (inRect(x, y, L.cardPea) && state.sun >= 50) { state.selectedCard = "peashooter"; render(); emitState(); return; }
  if (inRect(x, y, L.cardRep) && state.sun >= 100) { state.selectedCard = "repeater"; render(); emitState(); return; }
  if (inRect(x, y, L.btnFast)) { state.fastMode = !state.fastMode; render(); emitState(); return; }
  if (state.selectedCard) {
    const col = Math.floor((x - L.lawnX) / L.cellW), row = Math.floor((y - L.lawnY) / L.cellH);
    if (row >= 0 && row < ROWS && col >= 0 && col < COLS) {
      const cost = state.selectedCard === "repeater" ? 100 : 50;
      if (!state.plants.some((p) => p.row === row && p.col === col) && state.sun >= cost) {
        state.sun -= cost; state.plants.push({row, col, type: state.selectedCard, cd: 0.25});
        state.plantsPlaced++; state.selectedCard = null; render(); emitState();
      }
    }
  }
});

setInterval(stepSim, 80);
""",
)


PAGES: dict[str, str] = {
    "W1_arch_canvas_studio": W1_HTML,
    "W2_board": W2_BOARD_HTML,
    "W2_cross_window_visual_ops": W2_CONSOLE_HTML,
    "W3_multi_app_explorer_web_notepad": W3_PORTAL_HTML,
    "W4_fault_recovery_modal_and_retry": W4_HTML,
    "W5_2048_128_long_context": W5_HTML,
    "W6_sungarden_3wave_td": W6_HTML,
}


class WinComplexServer:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._states: dict[str, dict[str, Any]] = {}
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: Any) -> None:
                pass

            def do_GET(self) -> None:
                path = self.path.split("?", 1)[0].strip("/")
                if path in PAGES:
                    body = PAGES[path].encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "text/html; charset=utf-8")
                    self.send_header("Cache-Control", "no-store")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                if path == "health":
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(b"ok")
                    return
                self.send_response(404)
                self.end_headers()

            def do_POST(self) -> None:
                if self.path.startswith("/__state/"):
                    task_id = self.path[len("/__state/"):].split("?", 1)[0]
                    n = int(self.headers.get("Content-Length") or "0")
                    raw = self.rfile.read(n)
                    try:
                        payload = json.loads(raw.decode("utf-8"))
                        with parent._lock:
                            parent._states[task_id] = payload
                    except Exception:
                        pass
                    self.send_response(204)
                    self.end_headers()
                    return
                self.send_response(404)
                self.end_headers()

        self._httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self._httpd.server_address[1]
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    def url(self, page_id: str) -> str:
        return f"http://127.0.0.1:{self.port}/{page_id}"

    def clear_state(self, page_id: str) -> None:
        with self._lock:
            self._states.pop(page_id, None)

    def get_state(self, page_id: str) -> dict[str, Any]:
        with self._lock:
            return dict(self._states.get(page_id) or {})

    def wait_state(self, page_id: str, timeout: float = 12.0) -> dict[str, Any]:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            st = self.get_state(page_id)
            if st:
                return st
            time.sleep(0.12)
        return {}

    def stop(self) -> None:
        try:
            self._httpd.shutdown()
            self._httpd.server_close()
        except Exception:
            pass


# ---------------------------------------------------------------------------
# Windows Session 1 Native Win32 Helpers (Chrome, Notepad, File Explorer)
# ---------------------------------------------------------------------------

user32 = ctypes.windll.user32 if os.name == "nt" else None
kernel32 = ctypes.windll.kernel32 if os.name == "nt" else None


def read_text_auto(path: Path) -> str:
    if not path.exists():
        return ""
    raw = path.read_bytes()
    if raw.startswith(b"\xff\xfe"):
        return raw[2:].decode("utf-16-le", errors="replace")
    if raw.startswith(b"\xfe\xff"):
        return raw[2:].decode("utf-16-be", errors="replace")
    if raw.startswith(b"\xef\xbb\xbf"):
        return raw[3:].decode("utf-8", errors="replace")
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError:
        return raw.decode("gb18030", errors="replace")


def run_ps(script: str, timeout: float = 12.0) -> str:
    if os.name != "nt":
        return ""
    full = "$ProgressPreference='SilentlyContinue';\n" + script
    enc = base64.b64encode(full.encode("utf-16le")).decode("ascii")
    res = subprocess.run(
        ["powershell.exe", "-NoProfile", "-NonInteractive", "-EncodedCommand", enc],
        capture_output=True,
        timeout=timeout,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    return res.stdout.decode("utf-8", errors="replace").lstrip("\ufeff")


def list_windows() -> list[dict[str, Any]]:
    if user32 is None or kernel32 is None:
        return []
    fg = user32.GetForegroundWindow()
    rows: list[tuple[int, int, str, bool]] = []

    @ctypes.WINFUNCTYPE(ctypes.c_bool, wt.HWND, wt.LPARAM)
    def enum_cb(hwnd, _lparam):
        if not user32.IsWindowVisible(hwnd):
            return True
        length = user32.GetWindowTextLengthW(hwnd)
        if length <= 0:
            return True
        buf = ctypes.create_unicode_buffer(length + 1)
        user32.GetWindowTextW(hwnd, buf, length + 1)
        pid = wt.DWORD()
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
        rows.append((int(hwnd), int(pid.value), buf.value, hwnd == fg))
        return True

    user32.EnumWindows(enum_cb, 0)
    pid_to_name: dict[int, str] = {}
    for _, pid, _, _ in rows:
        if pid in pid_to_name:
            continue
        h = kernel32.OpenProcess(0x1000, False, pid)
        if h:
            try:
                buf = ctypes.create_unicode_buffer(512)
                sz = wt.DWORD(512)
                if kernel32.QueryFullProcessImageNameW(h, 0, buf, ctypes.byref(sz)):
                    pid_to_name[pid] = Path(buf.value).stem.lower()
            finally:
                kernel32.CloseHandle(h)
    return [
        {"hwnd": hwnd, "pid": pid, "name": pid_to_name.get(pid, ""), "title": title, "active": active}
        for hwnd, pid, title, active in rows
    ]


def bring_front(hwnd: int) -> None:
    if user32 is None or kernel32 is None or not hwnd:
        return
    try:
        fg = user32.GetForegroundWindow()
        cur_tid = kernel32.GetCurrentThreadId()
        fg_pid = wt.DWORD()
        fg_tid = user32.GetWindowThreadProcessId(fg, ctypes.byref(fg_pid))
        if fg_tid and fg_tid != cur_tid:
            user32.AttachThreadInput(cur_tid, fg_tid, True)
        user32.ShowWindow(hwnd, 9)  # SW_RESTORE
        user32.BringWindowToTop(hwnd)
        user32.SetForegroundWindow(hwnd)
        if fg_tid and fg_tid != cur_tid:
            user32.AttachThreadInput(cur_tid, fg_tid, False)
    except Exception:
        pass


def move_window(hwnd: int, x: int, y: int, w: int, h: int) -> None:
    if user32 is None or not hwnd:
        return
    try:
        user32.ShowWindow(hwnd, 9)
        user32.MoveWindow(hwnd, x, y, w, h, True)
    except Exception:
        pass


def wait_for_window(pred: Callable[[dict[str, Any]], bool], timeout_s: float = 15.0) -> dict[str, Any] | None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        for w in list_windows():
            if pred(w):
                return w
        time.sleep(0.2)
    return None


def find_browser_exe() -> str:
    candidates = [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ]
    for c in candidates:
        if Path(c).is_file():
            return c
    for name in ("chrome", "msedge"):
        found = shutil.which(name)
        if found:
            return found
    raise FileNotFoundError("Chrome or Edge executable not found")


def launch_chrome_app(
    url: str,
    title_token: str,
    profile_dir: Path,
    *,
    x: int = 80,
    y: int = 40,
    w: int = 1280,
    h: int = 820,
) -> tuple[subprocess.Popen[bytes], dict[str, Any] | None]:
    exe = find_browser_exe()
    profile_dir.mkdir(parents=True, exist_ok=True)
    cmd = [
        exe,
        f"--user-data-dir={profile_dir}",
        f"--app={url}",
        f"--window-position={x},{y}",
        f"--window-size={w},{h}",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-features=Translate,TranslateUI,AutofillServerCommunication",
        "--disable-extensions",
        "--disable-sync",
        "--disable-gpu-sandbox",
        "--new-window",
    ]
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        creationflags=getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0),
    )
    win = wait_for_window(lambda row: title_token.lower() in (row.get("title") or "").lower(), timeout_s=15.0)
    if win:
        move_window(win["hwnd"], x, y, w, h)
        bring_front(win["hwnd"])
        time.sleep(0.4)
    return proc, win


def kill_chrome_profile(profile_dir: Path, proc: subprocess.Popen[bytes] | None = None) -> None:
    if os.name == "nt":
        esc = str(profile_dir).replace("\\", "\\\\").replace("'", "''")
        ps = (
            f"Get-CimInstance Win32_Process | Where-Object {{ $_.CommandLine -match '{esc}' }} | "
            "ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }"
        )
        try:
            run_ps(ps, timeout=8.0)
        except Exception:
            pass
    if proc is not None:
        try:
            proc.terminate()
            proc.wait(timeout=2.0)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass


def launch_notepad(path: Path, *, x: int = 120, y: int = 80, w: int = 920, h: int = 640) -> tuple[subprocess.Popen[bytes], dict[str, Any] | None]:
    proc = subprocess.Popen(
        ["notepad.exe", str(path)],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        creationflags=getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0),
    )
    stem = path.stem.lower()
    win = wait_for_window(
        lambda row: row.get("name") == "notepad" and stem in (row.get("title") or "").lower(),
        timeout_s=12.0,
    )
    if win:
        move_window(win["hwnd"], x, y, w, h)
        bring_front(win["hwnd"])
        time.sleep(0.35)
    return proc, win


def launch_explorer_select(target_file: Path, *, x: int = 60, y: int = 60, w: int = 960, h: int = 620) -> dict[str, Any] | None:
    subprocess.Popen(
        ["explorer.exe", f"/select,{target_file}"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    folder = target_file.parent.name.lower()
    win = wait_for_window(
        lambda row: row.get("name") == "explorer" and folder in (row.get("title") or "").lower(),
        timeout_s=12.0,
    )
    if win:
        move_window(win["hwnd"], x, y, w, h)
        bring_front(win["hwnd"])
        time.sleep(0.45)
    return win


def close_notepads_cleanly() -> None:
    if os.name != "nt":
        return
    ps = (
        "$p = @(Get-Process -Name Notepad -ErrorAction SilentlyContinue); "
        "foreach ($x in $p) { try { [void]$x.CloseMainWindow() } catch {} }; "
        "if ($p.Count -gt 0) { Start-Sleep -Milliseconds 600 }; "
        "Get-Process -Name Notepad -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue"
    )
    try:
        run_ps(ps, timeout=8.0)
    except Exception:
        pass


def close_sandbox_explorers(marker: str) -> None:
    if os.name != "nt":
        return
    esc = marker.replace("'", "''")
    ps = (
        "$sw = New-Object -ComObject Shell.Application; "
        f"foreach ($w in @($sw.Windows())) {{ try {{ if ($w.LocationURL -match '{esc}') {{ $w.Quit() }} }} catch {{}} }}"
    )
    try:
        run_ps(ps, timeout=8.0)
    except Exception:
        pass
    time.sleep(0.25)


def setup_w3_workspace(sandbox_root: Path) -> dict[str, Path]:
    w3_dir = sandbox_root / "w3_release_pkg"
    w3_dir.mkdir(parents=True, exist_ok=True)
    brief = w3_dir / "release_brief.txt"
    summary = w3_dir / "release_summary.txt"
    brief.write_text(W3_BRIEF_TEXT, encoding="utf-8")
    summary.write_text(W3_SUMMARY_INIT, encoding="utf-8")
    return {"dir": w3_dir, "brief": brief, "summary": summary}


def audit_orphans(sandbox_marker: str) -> dict[str, Any]:
    """Count leftover benchmark Chrome/Notepad/Explorer windows tied to this run."""
    if os.name != "nt":
        return {"orphans": 0, "details": []}
    esc = sandbox_marker.replace("\\", "\\\\").replace("'", "''")
    ps = f"""
$chrome = @(Get-CimInstance Win32_Process | Where-Object {{ $_.CommandLine -match '{esc}' }})
$wins = @()
$sw = New-Object -ComObject Shell.Application
foreach ($w in @($sw.Windows())) {{
  try {{ if ($w.LocationURL -match '{esc}') {{ $wins += $w.LocationURL }} }} catch {{}}
}}
[PSCustomObject]@{{
  chrome_orphans = $chrome.Count
  explorer_orphans = $wins.Count
}} | ConvertTo-Json -Compress
"""
    try:
        out = json.loads(run_ps(ps, timeout=8.0).strip() or "{}")
        total = int(out.get("chrome_orphans", 0)) + int(out.get("explorer_orphans", 0))
        return {"orphans": total, **out}
    except Exception as e:
        return {"orphans": -1, "error": str(e)}
