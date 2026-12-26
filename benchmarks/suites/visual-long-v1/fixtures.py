#!/usr/bin/env python3
"""Deterministic Long-Horizon Pure-Visual Benchmark (`visual-long-v1`) fixtures & oracle server.

Covers all three long-horizon visual categories on Linux X11 with zero DOM / AT-SPI2 shortcuts:
  - L1_arch_canvas_studio:     2-turn pure-<canvas> architecture diagram creation/editing/export
  - L2_cross_window_visual_ops: Real two-window cross-app visual reading (with scroll) -> config
  - L3_2048_128_endurance:     Multi-turn deterministic 2048 endurance pushing past 28-frame / 32K wall
  - L4_sungarden_3wave_td:     3-wave, 3-lane real-time Tower Defense with falling-sun visual servoing
  - L5_sokoban_3stage_puzzle:  3-stage pure-<canvas> Sokoban spatial puzzle with Undo/Reset recovery
"""
from __future__ import annotations

import http.server
import json
import shutil
import subprocess
import threading
import time
from pathlib import Path
from typing import Any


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
# L1: Long-Horizon Pure-Canvas Architecture Diagram Studio
# ---------------------------------------------------------------------------
L1_HTML = _wrap(
    "L1_arch_canvas_studio",
    "VisualLong L1 ArchStudio",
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
  tool: "select",      // select | add_box | connect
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

function nodeById(id) {
  return state.nodes.find((n) => n.id === id) || null;
}

function render() {
  const L = layout();
  // Background
  ctx.fillStyle = "#f8fafc";
  ctx.fillRect(0, 0, W, H);

  // Subtle dot grid on canvas
  ctx.fillStyle = "#cbd5e1";
  for (let gx = L.canvasArea.x + 24; gx < L.canvasArea.x + L.canvasArea.w; gx += 32) {
    for (let gy = L.canvasArea.y + 24; gy < L.canvasArea.y + L.canvasArea.h; gy += 32) {
      ctx.fillRect(gx, gy, 2, 2);
    }
  }

  // Top bar
  ctx.fillStyle = "#0f172a";
  ctx.fillRect(0, 0, W, L.topH);
  ctx.fillStyle = "#f8fafc";
  ctx.font = "700 18px sans-serif";
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText("ArchStudio Canvas — Pipeline Diagram", 20, L.topH / 2);

  // Status badge in top bar
  let badgeText = state.exported ? "Exported OK" : (state.aligned ? "Row Aligned" : "Draft");
  let badgeBg   = state.exported ? "#16a34a" : (state.aligned ? "#2563eb" : "#475569");
  rrect(W - 460, 12, 146, 32, 8);
  ctx.fillStyle = badgeBg;
  ctx.fill();
  ctx.fillStyle = "#ffffff";
  ctx.font = "700 13px sans-serif";
  ctx.textAlign = "center";
  ctx.fillText(badgeText, W - 387, 28);

  // Left sidebar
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

  // Align Row button
  rrect(L.btnAlign.x, L.btnAlign.y, L.btnAlign.w, L.btnAlign.h, 8);
  ctx.fillStyle = state.aligned ? "#0284c7" : "#475569";
  ctx.fill();
  ctx.fillStyle = "#ffffff";
  ctx.font = "700 14px sans-serif";
  ctx.textAlign = "center";
  ctx.fillText("Align Row", L.btnAlign.x + L.btnAlign.w / 2, L.btnAlign.y + L.btnAlign.h / 2);

  // Export button
  rrect(L.btnExport.x, L.btnExport.y, L.btnExport.w, L.btnExport.h, 8);
  ctx.fillStyle = state.exported ? "#15803d" : "#16a34a";
  ctx.fill();
  ctx.fillStyle = "#ffffff";
  ctx.font = "700 15px sans-serif";
  ctx.textAlign = "center";
  ctx.fillText("Export", L.btnExport.x + L.btnExport.w / 2, L.btnExport.y + L.btnExport.h / 2);

  // Right Spec Card (drawn purely on canvas!)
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
  ctx.fillStyle = "#e2e8f0";
  specLines.forEach((line, idx) => {
    if (line.includes("[Fix") || line.includes("[Add")) {
      ctx.fillStyle = "#fde047";
    } else if (line.startsWith("1.") || line.startsWith("2.") || line.startsWith("3.")) {
      ctx.fillStyle = "#38bdf8";
    } else {
      ctx.fillStyle = "#cbd5e1";
    }
    ctx.fillText(line, L.specPanel.x + 16, L.specPanel.y + 68 + idx * 24);
  });

  // Hint banner on canvas top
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

  // Draw edges
  for (const e of state.edges) {
    const a = nodeById(e.from);
    const b = nodeById(e.to);
    if (!a || !b) continue;
    const x1 = a.x + a.w;
    const y1 = a.y + a.h / 2;
    const x2 = b.x - 4;
    const y2 = b.y + b.h / 2;
    drawArrow(x1, y1, x2, y2);
  }

  // Draw guide zone for missing Cache node (subtle dashed box)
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

  // Draw nodes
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
    if (inRect(x, y, t)) {
      state.editingNodeId = null;
      state.tool = t.id;
      state.connectFromId = null;
      render(); emitState();
      return;
    }
  }
  for (const sw of L.swatches) {
    if (inRect(x, y, sw)) {
      state.activeColor = sw.id;
      if (state.selectedNodeId) {
        const n = nodeById(state.selectedNodeId);
        if (n) n.color = sw.id;
      }
      render(); emitState();
      return;
    }
  }
  if (inRect(x, y, L.btnAlign)) {
    state.editingNodeId = null;
    const sorted = [...state.nodes].sort((a, b) => a.x - b.x);
    const startX = L.canvasArea.x + 65;
    const stepX = Math.min(220, Math.floor((L.canvasArea.w - 150) / Math.max(1, sorted.length)));
    const rowY = Math.round(L.canvasArea.y + L.canvasArea.h * 0.48);
    sorted.forEach((n, idx) => {
      n.x = startX + idx * Math.max(175, stepX);
      n.y = rowY;
    });
    state.aligned = true;
    render(); emitState();
    return;
  }
  if (inRect(x, y, L.btnExport)) {
    state.editingNodeId = null;
    state.exported = true;
    render(); emitState();
    return;
  }

  if (inRect(x, y, L.canvasArea)) {
    const hit = hitNode(x, y);
    if (state.tool === "select") {
      state.editingNodeId = null;
      state.selectedNodeId = hit ? hit.id : null;
    } else if (state.tool === "add_box") {
      if (hit) {
        state.selectedNodeId = hit.id;
        state.editingNodeId = hit.id;
      } else {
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
        if (!state.connectFromId) {
          state.connectFromId = hit.id;
        } else if (state.connectFromId !== hit.id) {
          const exists = state.edges.some((e) => e.from === state.connectFromId && e.to === hit.id);
          if (!exists) {
            state.edges.push({from: state.connectFromId, to: hit.id});
          }
          state.connectFromId = null;
        } else {
          state.connectFromId = null;
        }
      }
    }
    render(); emitState();
  }
});

window.addEventListener("keydown", (ev) => {
  if (!state.editingNodeId) return;
  const n = nodeById(state.editingNodeId);
  if (!n) return;
  if (ev.key === "Enter" || ev.key === "Escape") {
    state.editingNodeId = null;
    ev.preventDefault();
  } else if (ev.key === "Backspace") {
    n.label = n.label.slice(0, -1);
    ev.preventDefault();
  } else if (ev.key.length === 1 && !ev.ctrlKey && !ev.metaKey && !ev.altKey) {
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
  if (clean) {
    n.label = (n.label + clean).slice(0, 18);
    ev.preventDefault();
    render(); emitState();
  }
});
""",
)


# ---------------------------------------------------------------------------
# L2: Cross-Window Visual Operations (Window A = Metrics Board, Window B = Ops Console)
# ---------------------------------------------------------------------------
L2_BOARD_HTML = _wrap(
    "L2_board",
    "VisualLong L2 Metrics Board",
    "#0f172a",
    r"""
const state = {
  scrollY: 0,
  maxScrollY: 0,
  totalH: 1480,
};

function render() {
  const maxS = Math.max(0, state.totalH - H);
  state.scrollY = Math.max(0, Math.min(maxS, state.scrollY));
  if (state.scrollY > state.maxScrollY) state.maxScrollY = state.scrollY;

  ctx.fillStyle = "#0f172a";
  ctx.fillRect(0, 0, W, H);

  ctx.save();
  ctx.translate(0, -state.scrollY);

  // Header
  ctx.fillStyle = "#1e293b";
  ctx.fillRect(0, 0, W, 86);
  ctx.fillStyle = "#f8fafc";
  ctx.font = "700 26px sans-serif";
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText("Q4 Regional Telemetry Board (Visual Only — Scroll Down for Section 2)", 40, 44);

  // Section 1: Region & QPS
  rrect(40, 114, W - 110, 520, 16);
  ctx.fillStyle = "#1e293b";
  ctx.fill();
  ctx.strokeStyle = "#334155";
  ctx.lineWidth = 2;
  ctx.stroke();

  ctx.fillStyle = "#38bdf8";
  ctx.font = "700 20px sans-serif";
  ctx.fillText("SECTION 1 — REGIONAL TRAFFIC & TARGET QPS", 72, 154);

  const bars = [
    {name: "US-East", val: 48, col: "#64748b"},
    {name: "EU-West", val: 54, col: "#64748b"},
    {name: "Tokyo",   val: 75, col: "#10b981"},
    {name: "Sydney",  val: 39, col: "#64748b"},
  ];
  const baseY = 470;
  bars.forEach((b, i) => {
    const bx = 110 + i * 210;
    const bh = b.val * 3.1;
    rrect(bx, baseY - bh, 120, bh, 10);
    ctx.fillStyle = b.col;
    ctx.fill();
    ctx.fillStyle = "#ffffff";
    ctx.font = "700 22px sans-serif";
    ctx.textAlign = "center";
    ctx.fillText(String(b.val), bx + 60, baseY - bh - 18);
    ctx.fillStyle = "#e2e8f0";
    ctx.font = "700 18px sans-serif";
    ctx.fillText(b.name, bx + 60, baseY + 28);
  });

  // Summary callouts inside Section 1
  ctx.textAlign = "left";
  rrect(72, 530, W - 174, 78, 12);
  ctx.fillStyle = "#0f172a";
  ctx.fill();
  ctx.strokeStyle = "#10b981";
  ctx.lineWidth = 2;
  ctx.stroke();
  ctx.fillStyle = "#ecfdf5";
  ctx.font = "700 20px monospace";
  ctx.fillText("Peak Region = Tokyo   |   Target QPS = 75   |   Auto Scale = ON", 98, 569);

  // Downward prompt banner
  ctx.fillStyle = "#fbbf24";
  ctx.font = "700 18px sans-serif";
  ctx.textAlign = "center";
  ctx.fillText("▼  SCROLL DOWN FOR SECTION 2 (RETRY LIMIT, ALERT MODE & FLAGS)  ▼", W / 2, 684);

  // Section 2 (below fold at y=740..1360)
  rrect(40, 740, W - 110, 560, 16);
  ctx.fillStyle = "#1e293b";
  ctx.fill();
  ctx.strokeStyle = "#f59e0b";
  ctx.lineWidth = 2.5;
  ctx.stroke();

  ctx.textAlign = "left";
  ctx.fillStyle = "#fbbf24";
  ctx.font = "700 22px sans-serif";
  ctx.fillText("SECTION 2 — RELIABILITY & ROLLOUT POLICY (REQUIRED)", 72, 788);

  const cards = [
    {k: "Retry Limit",    v: "30",     sub: "Slider value (0–100)", bg: "#172554", bd: "#3b82f6"},
    {k: "Alert Mode",     v: "Strict", sub: "Policy selector",      bg: "#3b0764", bd: "#a855f7"},
    {k: "Canary Rollout", v: "ON",     sub: "Enable checkbox",      bg: "#052e16", bd: "#22c55e"},
    {k: "Debug Dump",     v: "OFF",    sub: "Must stay unchecked",  bg: "#450a0a", bd: "#ef4444"},
  ];
  cards.forEach((c, idx) => {
    const col = idx % 2, row = Math.floor(idx / 2);
    const cx = 76 + col * 520;
    const cy = 840 + row * 196;
    rrect(cx, cy, 480, 162, 14);
    ctx.fillStyle = c.bg;
    ctx.fill();
    ctx.strokeStyle = c.bd;
    ctx.lineWidth = 2.5;
    ctx.stroke();
    ctx.fillStyle = "#cbd5e1";
    ctx.font = "600 18px sans-serif";
    ctx.fillText(c.k, cx + 28, cy + 40);
    ctx.fillStyle = "#ffffff";
    ctx.font = "800 42px monospace";
    ctx.fillText(c.v, cx + 28, cy + 98);
    ctx.fillStyle = "#94a3b8";
    ctx.font = "500 14px sans-serif";
    ctx.fillText(c.sub, cx + 28, cy + 138);
  });

  ctx.restore();

  // Scrollbar on right
  const sbX = W - 26;
  ctx.fillStyle = "#1e293b";
  ctx.fillRect(sbX, 16, 12, H - 32);
  const ratio = H / state.totalH;
  const thumbH = Math.max(48, Math.round((H - 32) * ratio));
  const thumbY = 16 + Math.round((H - 32 - thumbH) * (maxS > 0 ? state.scrollY / maxS : 0));
  rrect(sbX, thumbY, 12, thumbH, 6);
  ctx.fillStyle = "#38bdf8";
  ctx.fill();
}

function emitState() {
  postState({
    task: TASK_ID,
    scrollY: Math.round(state.scrollY),
    maxScrollY: Math.round(state.maxScrollY),
  });
}

window.addEventListener("wheel", (ev) => {
  state.scrollY += ev.deltaY * 1.1;
  render(); emitState();
}, {passive: true});

window.addEventListener("keydown", (ev) => {
  if (ev.key === "PageDown" || ev.key === "ArrowDown") {
    state.scrollY += ev.key === "PageDown" ? 360 : 120;
    render(); emitState();
  } else if (ev.key === "PageUp" || ev.key === "ArrowUp") {
    state.scrollY -= ev.key === "PageUp" ? 360 : 120;
    render(); emitState();
  } else if (ev.key === "End") {
    state.scrollY = state.totalH;
    render(); emitState();
  } else if (ev.key === "Home") {
    state.scrollY = 0;
    render(); emitState();
  }
});
""",
)

L2_CONSOLE_HTML = _wrap(
    "L2_cross_window_visual_ops",
    "VisualLong L2 Ops Console",
    "#0b1120",
    r"""
const state = {
  region: "US-East",
  qps: 20,
  retry: 80,
  alertMode: "Relaxed",
  autoScale: false,
  canary: false,
  debugDump: true,
  applied: false,
  dragging: null,
  clicks: 0,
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
  ctx.fillStyle = "#e2e8f0";
  ctx.font = "700 17px sans-serif";
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText(label, track.x - 174, track.y + 8);

  // Track bg
  rrect(track.x, track.y, track.w, track.h, 8);
  ctx.fillStyle = "#334155";
  ctx.fill();
  const fillW = Math.round((val / 100) * track.w);
  rrect(track.x, track.y, Math.max(8, fillW), track.h, 8);
  ctx.fillStyle = "#38bdf8";
  ctx.fill();

  // Ticks 0, 25, 50, 75, 100
  ctx.fillStyle = "#94a3b8";
  ctx.font = "600 12px monospace";
  ctx.textAlign = "center";
  [0, 25, 50, 75, 100].forEach((tick) => {
    const tx = track.x + (tick / 100) * track.w;
    ctx.fillText(String(tick), tx, track.y + 32);
  });

  // Knob
  const kx = track.x + (val / 100) * track.w;
  ctx.beginPath();
  ctx.arc(kx, track.y + track.h / 2, 14, 0, Math.PI * 2);
  ctx.fillStyle = "#f8fafc";
  ctx.fill();
  ctx.strokeStyle = "#0284c7";
  ctx.lineWidth = 3;
  ctx.stroke();

  // Live numeric readout
  rrect(track.x + track.w + 26, track.y - 12, 82, 40, 8);
  ctx.fillStyle = "#0f172a";
  ctx.fill();
  ctx.strokeStyle = "#475569";
  ctx.lineWidth = 1.5;
  ctx.stroke();
  ctx.fillStyle = "#38bdf8";
  ctx.font = "800 20px monospace";
  ctx.textAlign = "center";
  ctx.fillText(String(val), track.x + track.w + 67, track.y + 8);
}

function render() {
  const L = layout();
  ctx.fillStyle = "#0b1120";
  ctx.fillRect(0, 0, W, H);

  // Header
  ctx.fillStyle = "#1e293b";
  ctx.fillRect(0, 0, W, 74);
  ctx.fillStyle = "#f8fafc";
  ctx.font = "700 22px sans-serif";
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText("Ops Policy Console — Apply Parameters from Metrics Board", 36, 37);

  // Main Panel
  rrect(L.cardX, 104, L.cardW, 624, 18);
  ctx.fillStyle = "#111827";
  ctx.fill();
  ctx.strokeStyle = "#334155";
  ctx.lineWidth = 2;
  ctx.stroke();

  ctx.fillStyle = "#94a3b8";
  ctx.font = "700 14px sans-serif";
  ctx.fillText("TARGET REGION", L.cardX + 36, 134);
  for (const r of L.regions) {
    const sel = state.region === r.name;
    rrect(r.x, r.y, r.w, r.h, 10);
    ctx.fillStyle = sel ? "#2563eb" : "#1e293b";
    ctx.fill();
    ctx.strokeStyle = sel ? "#93c5fd" : "#475569";
    ctx.lineWidth = 2;
    ctx.stroke();
    ctx.fillStyle = "#ffffff";
    ctx.font = "700 16px sans-serif";
    ctx.textAlign = "center";
    ctx.fillText(r.name, r.x + r.w / 2, r.y + r.h / 2);
  }

  drawSlider("Target QPS", state.qps, L.qpsTrack);
  drawSlider("Retry Limit", state.retry, L.retryTrack);

  ctx.fillStyle = "#e2e8f0";
  ctx.font = "700 17px sans-serif";
  ctx.textAlign = "left";
  ctx.fillText("Alert Mode", L.cardX + 36, 470);
  for (const m of L.modes) {
    const sel = state.alertMode === m.name;
    rrect(m.x, m.y, m.w, m.h, 10);
    ctx.fillStyle = sel ? "#7c3aed" : "#1e293b";
    ctx.fill();
    ctx.strokeStyle = sel ? "#c4b5fd" : "#475569";
    ctx.lineWidth = 2;
    ctx.stroke();
    ctx.fillStyle = "#ffffff";
    ctx.font = "700 16px sans-serif";
    ctx.textAlign = "center";
    ctx.fillText(m.name, m.x + m.w / 2, m.y + m.h / 2);
  }

  for (const tg of L.toggles) {
    const on = Boolean(state[tg.key]);
    rrect(tg.x, tg.y, tg.w, tg.h, 12);
    ctx.fillStyle = on ? "#064e3b" : "#1e293b";
    ctx.fill();
    ctx.strokeStyle = on ? "#10b981" : "#475569";
    ctx.lineWidth = 2;
    ctx.stroke();
    // Checkbox square
    rrect(tg.x + 16, tg.y + 13, 26, 26, 6);
    ctx.fillStyle = on ? "#10b981" : "#0f172a";
    ctx.fill();
    ctx.strokeStyle = "#cbd5e1";
    ctx.lineWidth = 2;
    ctx.stroke();
    if (on) {
      ctx.fillStyle = "#ffffff";
      ctx.font = "800 18px sans-serif";
      ctx.textAlign = "center";
      ctx.fillText("✓", tg.x + 29, tg.y + 27);
    }
    ctx.fillStyle = "#f8fafc";
    ctx.font = "700 16px sans-serif";
    ctx.textAlign = "left";
    ctx.fillText(tg.label + (on ? " (ON)" : " (OFF)"), tg.x + 54, tg.y + 27);
  }

  // Status + Apply button
  ctx.fillStyle = state.applied ? "#4ade80" : "#94a3b8";
  ctx.font = "700 16px sans-serif";
  ctx.textAlign = "left";
  ctx.fillText(
    state.applied ? "Configuration Applied & Saved ✓" : "Status: Unsaved changes",
    L.cardX + 36,
    669
  );
  rrect(L.btnApply.x, L.btnApply.y, L.btnApply.w, L.btnApply.h, 12);
  ctx.fillStyle = state.applied ? "#15803d" : "#16a34a";
  ctx.fill();
  ctx.fillStyle = "#ffffff";
  ctx.font = "700 18px sans-serif";
  ctx.textAlign = "center";
  ctx.fillText("Apply Config", L.btnApply.x + L.btnApply.w / 2, L.btnApply.y + L.btnApply.h / 2);
}

function setSliderFromX(track, px) {
  const pct = Math.max(0, Math.min(1, (px - track.x) / track.w));
  return Math.round(pct * 100);
}

function emitState() {
  postState({
    task: TASK_ID,
    region: state.region,
    qps: state.qps,
    retry: state.retry,
    alertMode: state.alertMode,
    autoScale: state.autoScale,
    canary: state.canary,
    debugDump: state.debugDump,
    applied: state.applied,
    clicks: state.clicks,
  });
}

cv.addEventListener("mousedown", (ev) => {
  cv.focus();
  state.clicks++;
  const x = ev.clientX, y = ev.clientY;
  const L = layout();

  for (const r of L.regions) {
    if (inRect(x, y, r)) { state.region = r.name; state.applied = false; render(); emitState(); return; }
  }
  const qpsHit   = {x: L.qpsTrack.x - 16, y: L.qpsTrack.y - 20, w: L.qpsTrack.w + 32, h: 56};
  const retryHit = {x: L.retryTrack.x - 16, y: L.retryTrack.y - 20, w: L.retryTrack.w + 32, h: 56};
  if (inRect(x, y, qpsHit)) {
    state.dragging = "qps";
    state.qps = setSliderFromX(L.qpsTrack, x);
    state.applied = false;
    render(); emitState(); return;
  }
  if (inRect(x, y, retryHit)) {
    state.dragging = "retry";
    state.retry = setSliderFromX(L.retryTrack, x);
    state.applied = false;
    render(); emitState(); return;
  }
  for (const m of L.modes) {
    if (inRect(x, y, m)) { state.alertMode = m.name; state.applied = false; render(); emitState(); return; }
  }
  for (const tg of L.toggles) {
    if (inRect(x, y, tg)) { state[tg.key] = !state[tg.key]; state.applied = false; render(); emitState(); return; }
  }
  if (inRect(x, y, L.btnApply)) {
    state.applied = true;
    render(); emitState(); return;
  }
});

window.addEventListener("mousemove", (ev) => {
  if (!state.dragging) return;
  const L = layout();
  if (state.dragging === "qps") state.qps = setSliderFromX(L.qpsTrack, ev.clientX);
  else if (state.dragging === "retry") state.retry = setSliderFromX(L.retryTrack, ev.clientX);
  render();
});

window.addEventListener("mouseup", () => {
  if (state.dragging) {
    state.dragging = null;
    emitState();
  }
});
""",
)


# ---------------------------------------------------------------------------
# L3: Long-Horizon Deterministic 2048 Endurance (Target: maxTile >= 128)
# ---------------------------------------------------------------------------
L3_HTML = _wrap(
    "L3_2048_128_endurance",
    "VisualLong L3 2048-128",
    "#faf8ef",
    r"""
let rng = 1337;
function nextRand() {
  rng = (rng * 1664525 + 1013904223) >>> 0;
  return rng / 4294967296;
}

const state = {
  grid: [
    [4, 2, 0, 0],
    [2, 0, 0, 0],
    [0, 0, 0, 0],
    [0, 0, 0, 0],
  ],
  score: 0,
  moves: 0,
  blockedMoves: 0,
  lastDir: "none",
  gameOver: false,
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
  const idx = Math.floor(nextRand() * empty.length);
  const [r, c] = empty[idx];
  state.grid[r][c] = nextRand() < 0.85 ? 2 : 4;
}

function slideLine(line) {
  const nz = line.filter((v) => v !== 0);
  const out = [];
  let gain = 0;
  for (let i = 0; i < nz.length; i++) {
    if (i + 1 < nz.length && nz[i] === nz[i + 1]) {
      const m = nz[i] * 2;
      out.push(m);
      gain += m;
      i++;
    } else {
      out.push(nz[i]);
    }
  }
  while (out.length < 4) out.push(0);
  return {out, gain};
}

function canMoveAny() {
  for (let r = 0; r < 4; r++) {
    for (let c = 0; c < 4; c++) {
      if (state.grid[r][c] === 0) return true;
      if (r < 3 && state.grid[r][c] === state.grid[r + 1][c]) return true;
      if (c < 3 && state.grid[r][c] === state.grid[r][c + 1]) return true;
    }
  }
  return false;
}

function doMove(dir) {
  let changed = false;
  let gain = 0;
  const g = state.grid.map((row) => row.slice());
  if (dir === "left" || dir === "right") {
    for (let r = 0; r < 4; r++) {
      const row = dir === "right" ? g[r].slice().reverse() : g[r].slice();
      const res = slideLine(row);
      const finalRow = dir === "right" ? res.out.reverse() : res.out;
      for (let c = 0; c < 4; c++) if (finalRow[c] !== g[r][c]) changed = true;
      g[r] = finalRow;
      gain += res.gain;
    }
  } else {
    for (let c = 0; c < 4; c++) {
      const col = [g[0][c], g[1][c], g[2][c], g[3][c]];
      const inp = dir === "down" ? col.slice().reverse() : col;
      const res = slideLine(inp);
      const out = dir === "down" ? res.out.reverse() : res.out;
      for (let r = 0; r < 4; r++) if (out[r] !== g[r][c]) changed = true;
      for (let r = 0; r < 4; r++) g[r][c] = out[r];
      gain += res.gain;
    }
  }
  state.lastDir = dir;
  if (changed) {
    state.grid = g;
    state.score += gain;
    state.moves += 1;
    spawnTile();
    state.gameOver = !canMoveAny();
  } else {
    state.blockedMoves += 1;
  }
  render(); emitState();
}

const TILE_STYLE = {
  0:   {bg: "#cdc1b4", fg: "#776e65"},
  2:   {bg: "#eee4da", fg: "#776e65"},
  4:   {bg: "#ede0c8", fg: "#776e65"},
  8:   {bg: "#f2b179", fg: "#f9f6f2"},
  16:  {bg: "#f59563", fg: "#f9f6f2"},
  32:  {bg: "#f67c5f", fg: "#f9f6f2"},
  64:  {bg: "#f65e3b", fg: "#f9f6f2"},
  128: {bg: "#edcf72", fg: "#f9f6f2"},
  256: {bg: "#edcc61", fg: "#f9f6f2"},
};

function render() {
  ctx.fillStyle = "#faf8ef";
  ctx.fillRect(0, 0, W, H);

  const boardSize = Math.min(540, H - 180);
  const bx = Math.round((W - boardSize) / 2);
  const by = 136;

  // Title + Metrics
  ctx.fillStyle = "#776e65";
  ctx.font = "800 44px sans-serif";
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText("2048 Endurance", bx, 64);

  const boxes = [
    {k: "SCORE", v: String(state.score), w: 120},
    {k: "MAX",   v: String(maxTile()) + "/128", w: 132},
    {k: "MOVES", v: String(state.moves), w: 96},
  ];
  let cx = bx + boardSize;
  for (let i = boxes.length - 1; i >= 0; i--) {
    cx -= boxes[i].w;
    rrect(cx, 32, boxes[i].w, 64, 8);
    ctx.fillStyle = (boxes[i].k === "MAX" && maxTile() >= 128) ? "#16a34a" : "#bbada0";
    ctx.fill();
    ctx.fillStyle = "#eee4da";
    ctx.font = "700 12px sans-serif";
    ctx.textAlign = "center";
    ctx.fillText(boxes[i].k, cx + boxes[i].w / 2, 50);
    ctx.fillStyle = "#ffffff";
    ctx.font = "800 22px monospace";
    ctx.fillText(boxes[i].v, cx + boxes[i].w / 2, 76);
    cx -= 10;
  }

  ctx.fillStyle = "#776e65";
  ctx.font = "600 15px sans-serif";
  ctx.textAlign = "left";
  const statusMsg = maxTile() >= 128
    ? "GOAL REACHED! Max tile >= 128!"
    : (state.gameOver ? "GAME OVER" : "Goal: Merge up to a 128 tile using Arrow keys (Up/Down/Left/Right). Last: " + state.lastDir);
  ctx.fillText(statusMsg, bx, 114);

  // Board
  rrect(bx, by, boardSize, boardSize, 12);
  ctx.fillStyle = "#bbada0";
  ctx.fill();

  const pad = 14;
  const cell = (boardSize - pad * 5) / 4;
  for (let r = 0; r < 4; r++) {
    for (let c = 0; c < 4; c++) {
      const v = state.grid[r][c];
      const st = TILE_STYLE[v] || {bg: "#3c3a32", fg: "#f9f6f2"};
      const x = bx + pad + c * (cell + pad);
      const y = by + pad + r * (cell + pad);
      rrect(x, y, cell, cell, 8);
      ctx.fillStyle = st.bg;
      ctx.fill();
      if (v > 0) {
        ctx.fillStyle = st.fg;
        ctx.font = v >= 100 ? "800 38px sans-serif" : "800 46px sans-serif";
        ctx.textAlign = "center";
        ctx.fillText(String(v), x + cell / 2, y + cell / 2 + 2);
      }
    }
  }
}

function emitState() {
  postState({
    task: TASK_ID,
    score: state.score,
    maxTile: maxTile(),
    moves: state.moves,
    blockedMoves: state.blockedMoves,
    gameOver: state.gameOver,
    lastDir: state.lastDir,
  });
}

window.addEventListener("keydown", (ev) => {
  if (state.gameOver) return;
  const map = {ArrowLeft: "left", ArrowRight: "right", ArrowUp: "up", ArrowDown: "down",
               a: "left", d: "right", w: "up", s: "down"};
  const dir = map[ev.key];
  if (dir) {
    ev.preventDefault();
    doMove(dir);
  }
});
""",
)


# ---------------------------------------------------------------------------
# L4: 3-Wave, 3-Lane Real-Time Tower Defense (SunGarden 3-Wave)
# ---------------------------------------------------------------------------
L4_HTML = _wrap(
    "L4_sungarden_3wave_td",
    "VisualLong L4 SunGarden 3-Wave",
    "#14532d",
    r"""
const ROWS = 3, COLS = 5;
const state = {
  sun: 100,
  selectedCard: null, // "peashooter" | "repeater"
  fastMode: false,
  elapsed: 0,
  won: false,
  breached: false,
  sunsCollected: 0,
  plantsPlaced: 0,
  zombiesDefeated: 0,
  plants: [],   // {row, col, type, cd}
  peas: [],     // {row, x, dmg}
  suns: [
    {id: 1, x: 480, y: 150, vy: 11, targetY: 440, collected: false},
    {id: 2, x: 860, y: 140, vy: 10, targetY: 500, collected: false},
  ],
  nextSunId: 3,
  nextSunAt: 7.5,
  zombies: [
    {id: 1, row: 1, x: 1080, hp: 60, maxHp: 60, speed: 12.5, spawnAt: 0.0,  alive: true},
    {id: 2, row: 0, x: 1080, hp: 60, maxHp: 60, speed: 11.5, spawnAt: 10.0, alive: true},
    {id: 3, row: 2, x: 1080, hp: 60, maxHp: 60, speed: 11.5, spawnAt: 16.0, alive: true},
    {id: 4, row: 1, x: 1080, hp: 80, maxHp: 80, speed: 11.0, spawnAt: 26.0, alive: true},
    {id: 5, row: 0, x: 1080, hp: 80, maxHp: 80, speed: 11.0, spawnAt: 32.0, alive: true},
  ],
};

function layout() {
  const lawnX = 180, lawnY = 148, cellW = 176, cellH = 152;
  const lawnW = COLS * cellW, lawnH = ROWS * cellH;
  const cardPea = {x: 200, y: 20, w: 186, h: 92};
  const cardRep = {x: 404, y: 20, w: 186, h: 92};
  const btnFast = {x: lawnX + lawnW - 180, y: 34, w: 180, h: 52};
  return {lawnX, lawnY, cellW, cellH, lawnW, lawnH, cardPea, cardRep, btnFast};
}

let lastTick = performance.now();
function stepSim() {
  const now = performance.now();
  const rawDt = Math.min(0.12, (now - lastTick) / 1000);
  lastTick = now;
  if (state.won || state.breached) { render(); return; }
  const dt = rawDt * (state.fastMode ? 2.2 : 1.0);
  state.elapsed += dt;

  // Periodic falling suns (deterministic positions)
  if (state.elapsed >= state.nextSunAt) {
    const activeSuns = state.suns.filter((s) => !s.collected).length;
    if (activeSuns < 3) {
      const xs = [350, 560, 740, 920];
      const sx = xs[(state.nextSunId) % xs.length];
      state.suns.push({
        id: state.nextSunId++,
        x: sx,
        y: 145,
        vy: 10.5,
        targetY: 360 + ((state.nextSunId * 67) % 210),
        collected: false,
      });
    }
    state.nextSunAt = state.elapsed + 8.0;
  }

  for (const s of state.suns) {
    if (!s.collected && s.y < s.targetY) {
      s.y = Math.min(s.targetY, s.y + s.vy * dt);
    }
  }

  const L = layout();
  // Plants shoot if any spawned alive zombie in same row
  for (const p of state.plants) {
    p.cd -= dt;
    const threat = state.zombies.some((z) => z.alive && state.elapsed >= z.spawnAt && z.row === p.row);
    if (threat && p.cd <= 0) {
      const px = L.lawnX + p.col * L.cellW + L.cellW * 0.72;
      state.peas.push({row: p.row, x: px, dmg: 20});
      if (p.type === "repeater") {
        state.peas.push({row: p.row, x: px - 22, dmg: 20});
      }
      p.cd = 1.45;
    }
  }

  // Move peas & hit zombies
  for (let i = state.peas.length - 1; i >= 0; i--) {
    const pea = state.peas[i];
    pea.x += 280 * dt;
    let hit = false;
    for (const z of state.zombies) {
      if (z.alive && state.elapsed >= z.spawnAt && z.row === pea.row && Math.abs(pea.x - z.x) < 28) {
        z.hp -= pea.dmg;
        hit = true;
        if (z.hp <= 0) {
          z.alive = false;
          state.zombiesDefeated++;
        }
        break;
      }
    }
    if (hit || pea.x > L.lawnX + L.lawnW + 90) {
      state.peas.splice(i, 1);
    }
  }

  // Move spawned zombies
  for (const z of state.zombies) {
    if (!z.alive || state.elapsed < z.spawnAt) continue;
    z.x -= z.speed * dt;
    if (z.x <= L.lawnX - 18) {
      state.breached = true;
    }
  }

  if (!state.breached && state.zombies.every((z) => !z.alive)) {
    state.won = true;
  }
  render();
}

function render() {
  const L = layout();
  ctx.fillStyle = "#14532d";
  ctx.fillRect(0, 0, W, H);

  // Top HUD bar
  ctx.fillStyle = "#052e16";
  ctx.fillRect(0, 0, W, 126);

  // Sun counter
  rrect(24, 20, 152, 92, 12);
  ctx.fillStyle = "#fef08a";
  ctx.fill();
  ctx.strokeStyle = "#ca8a04";
  ctx.lineWidth = 3;
  ctx.stroke();
  ctx.fillStyle = "#713f12";
  ctx.font = "700 14px sans-serif";
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";
  ctx.fillText("SUN BANK", 100, 44);
  ctx.font = "800 34px monospace";
  ctx.fillText(String(state.sun), 100, 82);

  // Plant cards
  const cards = [
    {id: "peashooter", rect: L.cardPea, title: "Peashooter", cost: 50,  col: "#22c55e"},
    {id: "repeater",   rect: L.cardRep, title: "Repeater (2x)", cost: 100, col: "#0ea5e9"},
  ];
  for (const c of cards) {
    const sel = state.selectedCard === c.id;
    const afford = state.sun >= c.cost;
    rrect(c.rect.x, c.rect.y, c.rect.w, c.rect.h, 12);
    ctx.fillStyle = sel ? "#fef9c3" : (afford ? "#dcfce7" : "#334155");
    ctx.fill();
    ctx.strokeStyle = sel ? "#eab308" : (afford ? c.col : "#64748b");
    ctx.lineWidth = sel ? 4 : 2.5;
    ctx.stroke();
    ctx.fillStyle = afford ? "#0f172a" : "#94a3b8";
    ctx.font = "700 16px sans-serif";
    ctx.fillText(c.title, c.rect.x + c.rect.w / 2, c.rect.y + 34);
    ctx.font = "800 20px monospace";
    ctx.fillText(c.cost + " Sun", c.rect.x + c.rect.w / 2, c.rect.y + 66);
  }

  // Wave & kill progress
  ctx.fillStyle = "#f8fafc";
  ctx.font = "700 18px sans-serif";
  ctx.textAlign = "left";
  ctx.fillText("Defeated: " + state.zombiesDefeated + " / " + state.zombies.length, 622, 46);
  ctx.fillStyle = "#fde047";
  ctx.font = "600 14px sans-serif";
  ctx.fillText(
    state.won ? "VICTORY! All 3 waves cleared!" :
    (state.breached ? "BREACHED!" : "Defend all 3 rows! Click falling suns (+50) & plant defenders."),
    622, 82
  );

  // Fast Forward toggle
  rrect(L.btnFast.x, L.btnFast.y, L.btnFast.w, L.btnFast.h, 10);
  ctx.fillStyle = state.fastMode ? "#f59e0b" : "#334155";
  ctx.fill();
  ctx.fillStyle = "#ffffff";
  ctx.font = "700 15px sans-serif";
  ctx.textAlign = "center";
  ctx.fillText(state.fastMode ? "Speed: 2.2x ON" : "Fast Forward 2x", L.btnFast.x + L.btnFast.w / 2, L.btnFast.y + L.btnFast.h / 2);

  // Lawn grid (3 rows x 5 cols)
  for (let r = 0; r < ROWS; r++) {
    ctx.fillStyle = "#bbf7d0";
    ctx.font = "700 15px sans-serif";
    ctx.textAlign = "right";
    ctx.fillText("Row " + (r + 1), L.lawnX - 20, L.lawnY + r * L.cellH + L.cellH / 2);
    for (let c = 0; c < COLS; c++) {
      const cx = L.lawnX + c * L.cellW;
      const cy = L.lawnY + r * L.cellH;
      ctx.fillStyle = (r + c) % 2 === 0 ? "#4ade80" : "#22c55e";
      ctx.fillRect(cx, cy, L.cellW, L.cellH);
      ctx.strokeStyle = "#166534";
      ctx.lineWidth = 2;
      ctx.strokeRect(cx, cy, L.cellW, L.cellH);
    }
  }

  // Plants
  for (const p of state.plants) {
    const cx = L.lawnX + p.col * L.cellW + L.cellW / 2;
    const cy = L.lawnY + p.row * L.cellH + L.cellH / 2;
    ctx.beginPath();
    ctx.arc(cx, cy, 34, 0, Math.PI * 2);
    ctx.fillStyle = p.type === "repeater" ? "#0284c7" : "#15803d";
    ctx.fill();
    ctx.strokeStyle = "#f0fdf4";
    ctx.lineWidth = 3;
    ctx.stroke();
    ctx.fillStyle = "#ffffff";
    ctx.font = "800 15px sans-serif";
    ctx.textAlign = "center";
    ctx.fillText(p.type === "repeater" ? "2X" : "PEA", cx, cy + 1);
  }

  // Peas
  for (const pea of state.peas) {
    const py = L.lawnY + pea.row * L.cellH + L.cellH / 2;
    ctx.beginPath();
    ctx.arc(pea.x, py, 9, 0, Math.PI * 2);
    ctx.fillStyle = "#bef264";
    ctx.fill();
    ctx.strokeStyle = "#365314";
    ctx.lineWidth = 2;
    ctx.stroke();
  }

  // Zombies
  for (const z of state.zombies) {
    if (!z.alive || state.elapsed < z.spawnAt) continue;
    const zy = L.lawnY + z.row * L.cellH + L.cellH / 2;
    rrect(z.x - 24, zy - 42, 48, 84, 10);
    ctx.fillStyle = "#7f1d1d";
    ctx.fill();
    ctx.strokeStyle = "#fca5a5";
    ctx.lineWidth = 2.5;
    ctx.stroke();
    ctx.fillStyle = "#ffffff";
    ctx.font = "800 14px sans-serif";
    ctx.textAlign = "center";
    ctx.fillText("Z", z.x, zy - 6);
    // HP bar
    const hpW = Math.max(0, Math.round(44 * (z.hp / z.maxHp)));
    ctx.fillStyle = "#1f2937";
    ctx.fillRect(z.x - 22, zy + 20, 44, 8);
    ctx.fillStyle = "#ef4444";
    ctx.fillRect(z.x - 22, zy + 20, hpW, 8);
  }

  // Falling suns (high-contrast golden orbs)
  for (const s of state.suns) {
    if (s.collected) continue;
    ctx.beginPath();
    ctx.arc(s.x, s.y, 28, 0, Math.PI * 2);
    ctx.fillStyle = "#facc15";
    ctx.fill();
    ctx.strokeStyle = "#ea580c";
    ctx.lineWidth = 4;
    ctx.stroke();
    ctx.fillStyle = "#7c2d12";
    ctx.font = "800 15px sans-serif";
    ctx.textAlign = "center";
    ctx.fillText("+50", s.x, s.y + 1);
  }
}

function emitState() {
  const rows = new Set(state.plants.map((p) => p.row));
  postState({
    task: TASK_ID,
    sun: state.sun,
    won: state.won,
    breached: state.breached,
    zombiesDefeated: state.zombiesDefeated,
    totalZombies: state.zombies.length,
    sunsCollected: state.sunsCollected,
    plantsPlaced: state.plantsPlaced,
    lanesDefended: rows.size,
    elapsed: Math.round(state.elapsed * 10) / 10,
  });
}

cv.addEventListener("mousedown", (ev) => {
  cv.focus();
  const x = ev.clientX, y = ev.clientY;
  const L = layout();

  // Check falling suns FIRST (generous 40px click radius)
  for (const s of state.suns) {
    if (!s.collected && Math.hypot(x - s.x, y - s.y) <= 40) {
      s.collected = true;
      state.sun += 50;
      state.sunsCollected++;
      render(); emitState();
      return;
    }
  }
  if (inRect(x, y, L.cardPea) && state.sun >= 50) {
    state.selectedCard = "peashooter"; render(); emitState(); return;
  }
  if (inRect(x, y, L.cardRep) && state.sun >= 100) {
    state.selectedCard = "repeater"; render(); emitState(); return;
  }
  if (inRect(x, y, L.btnFast)) {
    state.fastMode = !state.fastMode; render(); emitState(); return;
  }

  // Plant on lawn cell
  if (state.selectedCard) {
    const col = Math.floor((x - L.lawnX) / L.cellW);
    const row = Math.floor((y - L.lawnY) / L.cellH);
    if (row >= 0 && row < ROWS && col >= 0 && col < COLS) {
      const occupied = state.plants.some((p) => p.row === row && p.col === col);
      const cost = state.selectedCard === "repeater" ? 100 : 50;
      if (!occupied && state.sun >= cost) {
        state.sun -= cost;
        state.plants.push({row, col, type: state.selectedCard, cd: 0.25});
        state.plantsPlaced++;
        state.selectedCard = null;
        render(); emitState();
      }
    }
  }
});

setInterval(stepSim, 80);
""",
)


# ---------------------------------------------------------------------------
# L5: 3-Stage Pure-Canvas Sokoban Spatial Puzzle with Undo & Reset Recovery
# Legend: '#' wall, ' ' floor, '.' goal, '$' crate, '*' crate on goal, '@' player
# ---------------------------------------------------------------------------
SOKOBAN_STAGES = [
    # Stage 1: Clean 1-crate L-turn warmup (push right then walk under & push up, 6 optimal moves)
    [
        "#######",
        "#    .#",
        "#  $  #",
        "# @   #",
        "#######",
    ],
    # Stage 2: 2-crate room with obstacle requiring order & repositioning (~11-13 optimal moves)
    [
        "########",
        "#    . #",
        "#  $ # #",
        "# @ $ .#",
        "#      #",
        "########",
    ],
    # Stage 3: 2-crate puzzle with inner pillar & dead-corner trap (~14-18 optimal moves)
    [
        "########",
        "# .  # #",
        "# # $  #",
        "#  $  .#",
        "#  @   #",
        "########",
    ],
]

L5_HTML = _wrap(
    "L5_sokoban_3stage_puzzle",
    "VisualLong L5 Sokoban",
    "#0f172a",
    "const STAGES = " + json.dumps(SOKOBAN_STAGES) + r""";
const state = {
  stageIdx: 0,
  stagesCleared: 0,
  totalMoves: 0,
  resets: 0,
  undos: 0,
  walls: [],
  goals: [],
  crates: [],
  player: {r: 1, c: 1},
  rows: 0,
  cols: 0,
  undoStack: [],
  allCleared: false,
};

function loadStage(idx) {
  const grid = STAGES[idx];
  state.stageIdx = idx;
  state.rows = grid.length;
  state.cols = grid[0].length;
  state.walls = [];
  state.goals = [];
  state.crates = [];
  state.undoStack = [];
  for (let r = 0; r < state.rows; r++) {
    for (let c = 0; c < state.cols; c++) {
      const ch = grid[r][c];
      if (ch === "#") state.walls.push([r, c]);
      if (ch === "." || ch === "*") state.goals.push([r, c]);
      if (ch === "$" || ch === "*") state.crates.push([r, c]);
      if (ch === "@") state.player = {r, c};
    }
  }
}

function isWall(r, c)  { return state.walls.some(([wr, wc]) => wr === r && wc === c); }
function isGoal(r, c)  { return state.goals.some(([gr, gc]) => gr === r && gc === c); }
function crateAt(r, c) { return state.crates.findIndex(([cr, cc]) => cr === r && cc === c); }

function checkSolved() {
  return state.crates.every(([cr, cc]) => isGoal(cr, cc));
}

function movePlayer(dr, dc) {
  if (state.allCleared) return;
  const nr = state.player.r + dr;
  const nc = state.player.c + dc;
  if (isWall(nr, nc)) return;
  const ci = crateAt(nr, nc);
  const snap = {
    player: {r: state.player.r, c: state.player.c},
    crates: state.crates.map((x) => [x[0], x[1]]),
  };
  if (ci >= 0) {
    const br = nr + dr, bc = nc + dc;
    if (isWall(br, bc) || crateAt(br, bc) >= 0) return;
    state.crates[ci] = [br, bc];
  }
  state.undoStack.push(snap);
  state.player = {r: nr, c: nc};
  state.totalMoves++;
  if (checkSolved()) {
    state.stagesCleared = Math.max(state.stagesCleared, state.stageIdx + 1);
    if (state.stageIdx + 1 < STAGES.length) {
      loadStage(state.stageIdx + 1);
    } else {
      state.allCleared = true;
    }
  }
  render(); emitState();
}

function layout() {
  const btnUndo  = {x: W - 310, y: 20, w: 126, h: 44};
  const btnReset = {x: W - 166, y: 20, w: 130, h: 44};
  return {btnUndo, btnReset};
}

function render() {
  const L = layout();
  ctx.fillStyle = "#0f172a";
  ctx.fillRect(0, 0, W, H);

  // Top bar
  ctx.fillStyle = "#1e293b";
  ctx.fillRect(0, 0, W, 84);
  ctx.fillStyle = "#f8fafc";
  ctx.font = "800 24px sans-serif";
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText(
    "Sokoban Puzzle — Stage " + (state.stageIdx + 1) + " / " + STAGES.length +
    "   |   Cleared: " + state.stagesCleared + "   |   Moves: " + state.totalMoves,
    36, 42
  );

  // Undo & Reset buttons
  rrect(L.btnUndo.x, L.btnUndo.y, L.btnUndo.w, L.btnUndo.h, 10);
  ctx.fillStyle = "#475569";
  ctx.fill();
  ctx.fillStyle = "#ffffff";
  ctx.font = "700 15px sans-serif";
  ctx.textAlign = "center";
  ctx.fillText("Undo (Z)", L.btnUndo.x + L.btnUndo.w / 2, L.btnUndo.y + L.btnUndo.h / 2);

  rrect(L.btnReset.x, L.btnReset.y, L.btnReset.w, L.btnReset.h, 10);
  ctx.fillStyle = "#dc2626";
  ctx.fill();
  ctx.fillStyle = "#ffffff";
  ctx.fillText("Reset (R)", L.btnReset.x + L.btnReset.w / 2, L.btnReset.y + L.btnReset.h / 2);

  // Legend
  ctx.fillStyle = "#cbd5e1";
  ctx.font = "600 15px sans-serif";
  ctx.textAlign = "center";
  ctx.fillText(
    state.allCleared
      ? "ALL 3 STAGES CLEARED!"
      : "Push every brown crate onto a green star goal using Arrow keys (Up/Down/Left/Right). Blue circle = You.",
    W / 2, 118
  );

  // Grid geometry
  const tile = Math.min(92, Math.floor((H - 210) / state.rows), Math.floor((W - 180) / state.cols));
  const gw = tile * state.cols;
  const gh = tile * state.rows;
  const ox = Math.round((W - gw) / 2);
  const oy = Math.round(156 + (H - 196 - gh) / 2);

  for (let r = 0; r < state.rows; r++) {
    for (let c = 0; c < state.cols; c++) {
      const x = ox + c * tile, y = oy + r * tile;
      if (isWall(r, c)) {
        rrect(x + 2, y + 2, tile - 4, tile - 4, 8);
        ctx.fillStyle = "#334155";
        ctx.fill();
        ctx.strokeStyle = "#64748b";
        ctx.lineWidth = 2;
        ctx.stroke();
      } else {
        ctx.fillStyle = "#1e293b";
        ctx.fillRect(x, y, tile, tile);
        ctx.strokeStyle = "#0f172a";
        ctx.lineWidth = 1;
        ctx.strokeRect(x, y, tile, tile);
      }
      if (isGoal(r, c)) {
        ctx.beginPath();
        ctx.arc(x + tile / 2, y + tile / 2, tile * 0.22, 0, Math.PI * 2);
        ctx.fillStyle = "#22c55e";
        ctx.fill();
        ctx.fillStyle = "#052e16";
        ctx.font = "800 18px sans-serif";
        ctx.textAlign = "center";
        ctx.fillText("★", x + tile / 2, y + tile / 2 + 1);
      }
    }
  }

  // Crates
  for (const [cr, cc] of state.crates) {
    const x = ox + cc * tile + 10, y = oy + cr * tile + 10;
    const onGoal = isGoal(cr, cc);
    rrect(x, y, tile - 20, tile - 20, 10);
    ctx.fillStyle = onGoal ? "#eab308" : "#b45309";
    ctx.fill();
    ctx.strokeStyle = onGoal ? "#fef08a" : "#fde68a";
    ctx.lineWidth = 3;
    ctx.stroke();
    ctx.fillStyle = "#ffffff";
    ctx.font = "800 18px sans-serif";
    ctx.textAlign = "center";
    ctx.fillText(onGoal ? "OK" : "BOX", ox + cc * tile + tile / 2, oy + cr * tile + tile / 2 + 1);
  }

  // Player
  const px = ox + state.player.c * tile + tile / 2;
  const py = oy + state.player.r * tile + tile / 2;
  ctx.beginPath();
  ctx.arc(px, py, tile * 0.31, 0, Math.PI * 2);
  ctx.fillStyle = "#38bdf8";
  ctx.fill();
  ctx.strokeStyle = "#ffffff";
  ctx.lineWidth = 3.5;
  ctx.stroke();
  ctx.fillStyle = "#0f172a";
  ctx.font = "800 16px sans-serif";
  ctx.textAlign = "center";
  ctx.fillText("P", px, py + 1);
}

function emitState() {
  postState({
    task: TASK_ID,
    stageIdx: state.stageIdx,
    stagesCleared: state.stagesCleared,
    allCleared: state.allCleared,
    totalMoves: state.totalMoves,
    resets: state.resets,
    undos: state.undos,
    cratesOnGoal: state.crates.filter(([r, c]) => isGoal(r, c)).length,
    totalCrates: state.crates.length,
  });
}

cv.addEventListener("mousedown", (ev) => {
  cv.focus();
  const x = ev.clientX, y = ev.clientY;
  const L = layout();
  if (inRect(x, y, L.btnUndo) && state.undoStack.length > 0) {
    const prev = state.undoStack.pop();
    state.player = prev.player;
    state.crates = prev.crates;
    state.undos++;
    render(); emitState();
  } else if (inRect(x, y, L.btnReset)) {
    loadStage(state.stageIdx);
    state.resets++;
    render(); emitState();
  }
});

window.addEventListener("keydown", (ev) => {
  const dirs = {ArrowUp: [-1, 0], ArrowDown: [1, 0], ArrowLeft: [0, -1], ArrowRight: [0, 1],
                w: [-1, 0], s: [1, 0], a: [0, -1], d: [0, 1]};
  if (dirs[ev.key]) {
    ev.preventDefault();
    movePlayer(dirs[ev.key][0], dirs[ev.key][1]);
  } else if (ev.key === "z" || ev.key === "Z") {
    if (state.undoStack.length > 0) {
      const prev = state.undoStack.pop();
      state.player = prev.player;
      state.crates = prev.crates;
      state.undos++;
      render(); emitState();
    }
  } else if (ev.key === "r" || ev.key === "R") {
    loadStage(state.stageIdx);
    state.resets++;
    render(); emitState();
  }
});

loadStage(0);
""",
)


APP_HTML: dict[str, str] = {
    "L1_arch_canvas_studio": L1_HTML,
    "L2_board": L2_BOARD_HTML,
    "L2_cross_window_visual_ops": L2_CONSOLE_HTML,
    "L3_2048_128_endurance": L3_HTML,
    "L4_sungarden_3wave_td": L4_HTML,
    "L5_sokoban_3stage_puzzle": L5_HTML,
}

FIREFOX_USER_JS = """
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("datareporting.policy.dataSubmissionPolicyBypassNotification", true);
user_pref("datareporting.policy.firstRunURL", "");
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("browser.tabs.warnOnClose", false);
user_pref("browser.sessionstore.resume_from_crash", false);
user_pref("browser.aboutwelcome.enabled", false);
user_pref("trailhead.firstrun.didSeeAboutWelcome", true);
user_pref("browser.newtabpage.enabled", false);
user_pref("browser.translations.automaticallyPopup", false);
user_pref("network.proxy.type", 0);
""".strip() + "\n"


class VisualLongServer:
    def __init__(self, workdir: Path):
        workdir.mkdir(parents=True, exist_ok=True)
        self.workdir = workdir
        self.lock = threading.Lock()
        self.states: dict[str, dict[str, Any]] = {}
        for tid, html in APP_HTML.items():
            (workdir / f"{tid}.html").write_text(html, encoding="utf-8")

        srv_ref = self

        class Handler(http.server.SimpleHTTPRequestHandler):
            def __init__(self, *args, **kwargs):
                super().__init__(*args, directory=str(workdir), **kwargs)

            def log_message(self, fmt, *args):
                pass

            def do_POST(self):
                n = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(n)
                try:
                    data = json.loads(raw.decode("utf-8"))
                except Exception:
                    data = {}
                if self.path.startswith("/__state/"):
                    tid = self.path.split("/__state/", 1)[1]
                    with srv_ref.lock:
                        srv_ref.states[tid] = data
                self.send_response(204)
                self.end_headers()

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def url(self, page_id: str) -> str:
        return f"http://127.0.0.1:{self.port}/{page_id}.html"

    def reset_state(self, page_id: str) -> None:
        with self.lock:
            self.states.pop(page_id, None)

    def get_state(self, page_id: str) -> dict[str, Any]:
        with self.lock:
            return dict(self.states.get(page_id) or {})

    def close(self) -> None:
        try:
            self.httpd.shutdown()
            self.httpd.server_close()
        except Exception:
            pass


def wait_for_window(title_token: str, env: dict[str, str], timeout_s: float = 18.0) -> str | None:
    deadline = time.perf_counter() + timeout_s
    tok = title_token.lower()
    while time.perf_counter() < deadline:
        res = subprocess.run(["wmctrl", "-l"], env=env, capture_output=True, text=True)
        for line in res.stdout.splitlines():
            parts = line.split(None, 3)
            if len(parts) >= 4 and tok in parts[3].lower():
                return parts[0]
        time.sleep(0.15)
    return None


def close_windows_matching(tokens: list[str], env: dict[str, str], wait_s: float = 3.0) -> None:
    low_toks = [t.lower() for t in tokens]
    res = subprocess.run(["wmctrl", "-l"], env=env, capture_output=True, text=True)
    for line in res.stdout.splitlines():
        parts = line.split(None, 3)
        if len(parts) >= 4 and any(t in parts[3].lower() for t in low_toks):
            subprocess.run(["wmctrl", "-ic", parts[0]], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    deadline = time.perf_counter() + wait_s
    while time.perf_counter() < deadline:
        res2 = subprocess.run(["wmctrl", "-l"], env=env, capture_output=True, text=True)
        still = any(
            len(line.split(None, 3)) >= 4 and any(t in line.split(None, 3)[3].lower() for t in low_toks)
            for line in res2.stdout.splitlines()
        )
        if not still:
            break
        time.sleep(0.15)


def launch_firefox(
    url: str,
    title_token: str,
    profile_name: str,
    env: dict[str, str],
    maximize: bool = True,
) -> tuple[subprocess.Popen, Path]:
    snap_common = Path.home() / "snap" / "firefox" / "common"
    if snap_common.is_dir():
        prof = snap_common / f"kvdive-vlong-{profile_name}"
    else:
        prof = Path("/tmp") / f"kvdive-vlong-{profile_name}"
    shutil.rmtree(prof, ignore_errors=True)
    prof.mkdir(parents=True, exist_ok=True)
    (prof / "user.js").write_text(FIREFOX_USER_JS, encoding="utf-8")
    proc = subprocess.Popen(
        ["firefox", "--no-remote", "--profile", str(prof), "--new-window", url],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    wid = wait_for_window(title_token, env, timeout_s=20.0)
    if not wid:
        proc.terminate()
        raise RuntimeError(f"Firefox window matching {title_token!r} did not appear for {url}")
    subprocess.run(["xdotool", "windowactivate", "--sync", wid], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if maximize:
        subprocess.run(["wmctrl", "-i", "-r", wid, "-b", "add,maximized_vert,maximized_horz"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(1.3)
    return proc, prof


def kill_proc(p: subprocess.Popen | None) -> None:
    if p is None:
        return
    if p.poll() is None:
        try:
            p.terminate()
            p.wait(timeout=2.5)
        except Exception:
            try:
                p.kill()
            except Exception:
                pass
