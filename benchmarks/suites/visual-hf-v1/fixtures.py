#!/usr/bin/env python3
"""Pure-<canvas> interactive web fixtures & local oracle server for `visual-hf-v1`.

Every single task renders 100% of its buttons, icons, text fields, sliders, toggles,
cards, and modals onto a single HTML5 `<canvas>` element — zero DOM controls or
accessibility text are exposed to AT-SPI2 / UIA.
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
setInterval(() => { if (typeof emitState === "function") emitState(); }, 400);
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
# T1: Canvas Flowchart (Select Text A -> Box 3 -> type "Ship" + Enter -> Status Ready)
# ---------------------------------------------------------------------------
T1_HTML = _wrap(
    "T1_canvas_flowchart",
    "VisualHF T1 Flowchart",
    "#faf8f5",
    r"""
const state = {
  tool: "select",       // "select" | "text"
  statusIdx: 0,         // 0=Draft, 1=Review, 2=Ready
  statuses: ["Draft", "Review", "Ready"],
  addedTexts: [],       // [{text, x, y, inBox3}]
  editing: null,        // {x, y, text}
  clicks: 0,
};

function layout() {
  const cx = W / 2, cy = H / 2 + 20;
  const bw = 220, bh = 165, gap = 64;
  const totalW = bw * 3 + gap * 2;
  const x0 = cx - totalW / 2;
  const by = cy - bh / 2;
  const box1 = {x: x0, y: by, w: bw, h: bh};
  const box2 = {x: x0 + bw + gap, y: by, w: bw, h: bh};
  const box3 = {x: x0 + (bw + gap) * 2, y: by, w: bw, h: bh};
  const tbW = 240, tbH = 54, tbX = cx - tbW / 2, tbY = 22;
  const btnSelect = {x: tbX + 14, y: tbY + 7, w: 96, h: 40};
  const btnText   = {x: tbX + 124, y: tbY + 7, w: 102, h: 40};
  const btnStatus = {x: W - 245, y: H - 84, w: 210, h: 52};
  return {cx, cy, box1, box2, box3, tb: {x: tbX, y: tbY, w: tbW, h: tbH}, btnSelect, btnText, btnStatus};
}

function commitEdit() {
  if (!state.editing) return;
  const txt = state.editing.text.trim();
  if (txt) {
    const L = layout();
    const b3 = L.box3;
    const inBox3 =
      state.editing.x >= b3.x - 15 && state.editing.x <= b3.x + b3.w + 15 &&
      state.editing.y >= b3.y - 15 && state.editing.y <= b3.y + b3.h + 15;
    state.addedTexts.push({text: txt, x: Math.round(state.editing.x), y: Math.round(state.editing.y), inBox3});
  }
  state.editing = null;
  state.tool = "select";
  render();
  emitState();
}

function drawArrow(x1, y1, x2, y2) {
  ctx.strokeStyle = "#334155";
  ctx.lineWidth = 3;
  ctx.beginPath();
  ctx.moveTo(x1, y1);
  ctx.lineTo(x2, y2);
  ctx.stroke();
  ctx.beginPath();
  ctx.moveTo(x2 - 12, y2 - 8);
  ctx.lineTo(x2, y2);
  ctx.lineTo(x2 - 12, y2 + 8);
  ctx.stroke();
}

function render() {
  ctx.fillStyle = "#faf8f5";
  ctx.fillRect(0, 0, W, H);
  const L = layout();

  // Floating top toolbar
  rrect(L.tb.x, L.tb.y, L.tb.w, L.tb.h, 12);
  ctx.fillStyle = "#ffffff";
  ctx.fill();
  ctx.strokeStyle = "#d6d3cd";
  ctx.lineWidth = 1.5;
  ctx.stroke();

  // Select button
  rrect(L.btnSelect.x, L.btnSelect.y, L.btnSelect.w, L.btnSelect.h, 8);
  ctx.fillStyle = state.tool === "select" ? "#e0e7ff" : "#f8fafc";
  ctx.fill();
  ctx.strokeStyle = state.tool === "select" ? "#4f46e5" : "#cbd5e1";
  ctx.lineWidth = 2;
  ctx.stroke();
  ctx.fillStyle = state.tool === "select" ? "#312e81" : "#334155";
  ctx.font = "600 15px sans-serif";
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";
  ctx.fillText("Select", L.btnSelect.x + L.btnSelect.w / 2, L.btnSelect.y + L.btnSelect.h / 2);

  // Text (A) button
  rrect(L.btnText.x, L.btnText.y, L.btnText.w, L.btnText.h, 8);
  ctx.fillStyle = state.tool === "text" ? "#e0e7ff" : "#f8fafc";
  ctx.fill();
  ctx.strokeStyle = state.tool === "text" ? "#4f46e5" : "#cbd5e1";
  ctx.lineWidth = 2;
  ctx.stroke();
  ctx.fillStyle = state.tool === "text" ? "#312e81" : "#1e293b";
  ctx.font = "700 16px sans-serif";
  ctx.fillText("A  Text", L.btnText.x + L.btnText.w / 2, L.btnText.y + L.btnText.h / 2);

  // Diagram title
  ctx.fillStyle = "#1e293b";
  ctx.font = "700 34px sans-serif";
  ctx.fillText("Release Plan", L.cx, L.box1.y - 54);
  ctx.strokeStyle = "#ea580c";
  ctx.lineWidth = 3;
  ctx.beginPath();
  ctx.moveTo(L.cx - 108, L.box1.y - 32);
  ctx.lineTo(L.cx + 108, L.box1.y - 32);
  ctx.stroke();

  // Box 1: Build
  rrect(L.box1.x, L.box1.y, L.box1.w, L.box1.h, 18);
  ctx.fillStyle = "#ffffff"; ctx.fill();
  ctx.strokeStyle = "#1e293b"; ctx.lineWidth = 2.5; ctx.stroke();
  ctx.fillStyle = "#ea580c"; ctx.font = "700 28px monospace";
  ctx.fillText("</>", L.box1.x + L.box1.w / 2, L.box1.y + 54);
  ctx.fillStyle = "#0f172a"; ctx.font = "700 28px sans-serif";
  ctx.fillText("Build", L.box1.x + L.box1.w / 2, L.box1.y + 116);

  drawArrow(L.box1.x + L.box1.w + 10, L.box1.y + L.box1.h / 2, L.box2.x - 10, L.box2.y + L.box2.h / 2);

  // Box 2: Test
  rrect(L.box2.x, L.box2.y, L.box2.w, L.box2.h, 18);
  ctx.fillStyle = "#ffffff"; ctx.fill();
  ctx.strokeStyle = "#1e293b"; ctx.lineWidth = 2.5; ctx.stroke();
  ctx.strokeStyle = "#ea580c"; ctx.lineWidth = 2.5;
  ctx.beginPath(); ctx.arc(L.box2.x + L.box2.w / 2, L.box2.y + 54, 18, 0, Math.PI * 2); ctx.stroke();
  ctx.fillStyle = "#ea580c"; ctx.font = "700 22px sans-serif";
  ctx.fillText("✓", L.box2.x + L.box2.w / 2, L.box2.y + 55);
  ctx.fillStyle = "#0f172a"; ctx.font = "700 28px sans-serif";
  ctx.fillText("Test", L.box2.x + L.box2.w / 2, L.box2.y + 116);

  drawArrow(L.box2.x + L.box2.w + 10, L.box2.y + L.box2.h / 2, L.box3.x - 10, L.box3.y + L.box3.h / 2);

  // Box 3: Orange box with paper plane icon (upper area) + label area below
  rrect(L.box3.x, L.box3.y, L.box3.w, L.box3.h, 18);
  ctx.fillStyle = "#fff1e6"; ctx.fill();
  ctx.strokeStyle = "#ea580c"; ctx.lineWidth = 3; ctx.stroke();
  // Paper plane icon at top-center
  const px = L.box3.x + L.box3.w / 2, py = L.box3.y + 46;
  ctx.strokeStyle = "#ea580c"; ctx.lineWidth = 2.5;
  ctx.beginPath();
  ctx.moveTo(px - 22, py + 4); ctx.lineTo(px + 22, py - 14); ctx.lineTo(px + 6, py + 18); ctx.closePath();
  ctx.moveTo(px - 2, py + 6); ctx.lineTo(px + 22, py - 14);
  ctx.stroke();

  // Added texts
  for (const t of state.addedTexts) {
    ctx.fillStyle = "#0f172a";
    ctx.font = "700 30px sans-serif";
    ctx.fillText(t.text, t.x, t.y);
  }

  // Active inline canvas text editor (pure canvas, zero DOM <input>!)
  if (state.editing) {
    const ew = Math.max(120, ctx.measureText(state.editing.text || " ").width + 36);
    rrect(state.editing.x - ew / 2, state.editing.y - 24, ew, 48, 8);
    ctx.fillStyle = "rgba(255,255,255,0.92)"; ctx.fill();
    ctx.strokeStyle = "#dc2626"; ctx.lineWidth = 2.5; ctx.stroke();
    ctx.fillStyle = "#0f172a";
    ctx.font = "700 28px sans-serif";
    ctx.fillText(state.editing.text + "|", state.editing.x, state.editing.y);
  }

  // Bottom-right clickable status badge
  const stName = state.statuses[state.statusIdx];
  const stColors = [
    {bg: "#e2e8f0", border: "#64748b", fg: "#1e293b"},
    {bg: "#fef3c7", border: "#d97706", fg: "#92400e"},
    {bg: "#dcfce7", border: "#16a34a", fg: "#166534"},
  ][state.statusIdx];
  rrect(L.btnStatus.x, L.btnStatus.y, L.btnStatus.w, L.btnStatus.h, 12);
  ctx.fillStyle = stColors.bg; ctx.fill();
  ctx.strokeStyle = stColors.border; ctx.lineWidth = 2.5; ctx.stroke();
  ctx.fillStyle = stColors.fg;
  ctx.font = "700 18px sans-serif";
  ctx.fillText("Status: " + stName, L.btnStatus.x + L.btnStatus.w / 2, L.btnStatus.y + L.btnStatus.h / 2);
}

function emitState() {
  const L = layout();
  postState({
    task: TASK_ID,
    tool: state.tool,
    status: state.statuses[state.statusIdx],
    addedTexts: state.addedTexts,
    editing: state.editing ? state.editing.text : null,
    clicks: state.clicks,
    box3: L.box3,
  });
}

cv.addEventListener("mousedown", (ev) => {
  cv.focus();
  state.clicks++;
  const x = ev.clientX, y = ev.clientY;
  const L = layout();
  if (inRect(x, y, L.btnSelect)) {
    commitEdit();
    state.tool = "select";
  } else if (inRect(x, y, L.btnText)) {
    commitEdit();
    state.tool = "text";
  } else if (inRect(x, y, L.btnStatus)) {
    commitEdit();
    state.statusIdx = (state.statusIdx + 1) % state.statuses.length;
  } else if (state.editing) {
    commitEdit();
  } else if (state.tool === "text") {
    state.editing = {x, y, text: ""};
  }
  render();
  emitState();
});

window.addEventListener("keydown", (ev) => {
  if (!state.editing) return;
  if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === "v") return; // allow paste event
  if (ev.key === "Enter" || ev.key === "Escape") {
    ev.preventDefault();
    commitEdit();
    return;
  }
  if (ev.key === "Backspace") {
    ev.preventDefault();
    state.editing.text = state.editing.text.slice(0, -1);
    render();
    emitState();
    return;
  }
  if (ev.key.length === 1 && !ev.ctrlKey && !ev.metaKey && !ev.altKey) {
    ev.preventDefault();
    state.editing.text += ev.key;
    render();
    emitState();
  }
});

document.addEventListener("paste", (ev) => {
  if (!state.editing) return;
  const clip = (ev.clipboardData && ev.clipboardData.getData("text/plain")) || "";
  if (clip) {
    ev.preventDefault();
    state.editing.text += clip.replace(/\r?\n/g, "");
    render();
    emitState();
  }
});
""",
)


# ---------------------------------------------------------------------------
# T2: 6-step Dynamic-Reveal Creative Studio Palette & Inspector
# ---------------------------------------------------------------------------
T2_HTML = _wrap(
    "T2_dynamic_studio_palette",
    "VisualHF T2 Studio Palette",
    "#0f172a",
    r"""
const state = {
  tool: "move",           // "move" | "brush" | "eraser" | "shapes"
  panelTab: "properties", // "properties" | "layers" | "brush_opts"
  layers: [
    {name: "Background", visible: true},
    {name: "Sketch",     visible: true},
    {name: "Overlay",    visible: true},
  ],
  color: "red",           // "red" | "green" | "blue" | "amber"
  brushSize: 8,           // 8 | 16 | 24
  applied: false,
  actionLog: [],
};

function layout() {
  const topH = 48;
  const leftW = 84;
  const rightW = 340;
  const rx = W - rightW;
  const tools = [
    {id: "move",   label: "Move",   y: topH + 24},
    {id: "brush",  label: "Brush",  y: topH + 104},
    {id: "eraser", label: "Eraser", y: topH + 184},
    {id: "shapes", label: "Shapes", y: topH + 264},
  ].map(t => ({...t, x: 14, w: 56, h: 64}));

  const tabProps  = {x: rx + 16, y: topH + 16, w: 148, h: 38};
  const tabLayers = {x: rx + 174, y: topH + 16, w: 148, h: 38};

  // Eye buttons (only active when panelTab === "layers")
  const layerRows = state.layers.map((l, i) => ({
    idx: i,
    name: l.name,
    row: {x: rx + 16, y: topH + 78 + i * 58, w: rightW - 32, h: 48},
    eye: {x: rx + 26, y: topH + 88 + i * 58, w: 30, h: 28},
  }));

  // Brush controls (only active when panelTab === "brush_opts")
  const swatches = [
    {id: "red",   hex: "#ef4444", label: "Red"},
    {id: "green", hex: "#22c55e", label: "Green"},
    {id: "blue",  hex: "#2563eb", label: "Blue"},
    {id: "amber", hex: "#f59e0b", label: "Amber"},
  ].map((s, i) => ({...s, x: rx + 20 + i * 76, y: topH + 114, w: 60, h: 52}));

  const sizes = [8, 16, 24].map((sz, i) => ({
    sz, x: rx + 20 + i * 102, y: topH + 226, w: 88, h: 42
  }));

  const btnApply = {x: rx + 20, y: topH + 312, w: rightW - 40, h: 48};

  return {topH, leftW, rightW, rx, tools, tabProps, tabLayers, layerRows, swatches, sizes, btnApply};
}

function render() {
  const L = layout();
  // Workspace bg
  ctx.fillStyle = "#1e293b";
  ctx.fillRect(0, 0, W, H);

  // Top bar
  ctx.fillStyle = "#0f172a";
  ctx.fillRect(0, 0, W, L.topH);
  ctx.fillStyle = "#e2e8f0";
  ctx.font = "700 16px sans-serif";
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText("PixelForge Studio — artwork.pf", 20, L.topH / 2);
  if (state.applied) {
    rrect(W / 2 - 110, 8, 220, 32, 8);
    ctx.fillStyle = "#16a34a"; ctx.fill();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 14px sans-serif"; ctx.textAlign = "center";
    ctx.fillText("Brush Applied ✓ (Blue 24px)", W / 2, 24);
  }

  // Center artboard preview
  const abW = Math.min(620, W - L.leftW - L.rightW - 100);
  const abH = Math.min(440, H - L.topH - 100);
  const abX = L.leftW + (W - L.leftW - L.rightW - abW) / 2;
  const abY = L.topH + (H - L.topH - abH) / 2;
  ctx.fillStyle = "#ffffff";
  ctx.fillRect(abX, abY, abW, abH);
  ctx.strokeStyle = "#475569"; ctx.lineWidth = 2;
  ctx.strokeRect(abX, abY, abW, abH);
  // Sketch circle
  if (state.layers[1].visible) {
    ctx.strokeStyle = "#334155"; ctx.lineWidth = 4;
    ctx.beginPath(); ctx.arc(abX + abW / 2, abY + abH / 2, 90, 0, Math.PI * 2); ctx.stroke();
  }
  // Overlay orange grid (disappears when hidden!)
  if (state.layers[2].visible) {
    ctx.fillStyle = "rgba(249, 115, 22, 0.25)";
    ctx.fillRect(abX + 60, abY + 60, abW - 120, abH - 120);
    ctx.fillStyle = "#c2410c"; ctx.font = "700 20px sans-serif"; ctx.textAlign = "center";
    ctx.fillText("OVERLAY ACTIVE", abX + abW / 2, abY + 95);
  }

  // Left toolbar
  ctx.fillStyle = "#0f172a";
  ctx.fillRect(0, L.topH, L.leftW, H - L.topH);
  for (const t of L.tools) {
    const active = state.tool === t.id;
    rrect(t.x, t.y, t.w, t.h, 10);
    ctx.fillStyle = active ? "#2563eb" : "#1e293b"; ctx.fill();
    ctx.strokeStyle = active ? "#60a5fa" : "#334155"; ctx.lineWidth = 1.5; ctx.stroke();
    ctx.fillStyle = "#f8fafc"; ctx.textAlign = "center"; ctx.textBaseline = "middle";
    // Icon glyph
    ctx.font = "700 20px sans-serif";
    const icon = {move: "✥", brush: "✎", eraser: "⌫", shapes: "◇"}[t.id];
    ctx.fillText(icon, t.x + t.w / 2, t.y + 22);
    ctx.font = "600 12px sans-serif";
    ctx.fillText(t.label, t.x + t.w / 2, t.y + 48);
  }

  // Right inspector
  ctx.fillStyle = "#0f172a";
  ctx.fillRect(L.rx, L.topH, L.rightW, H - L.topH);
  ctx.strokeStyle = "#334155"; ctx.lineWidth = 1;
  ctx.beginPath(); ctx.moveTo(L.rx, L.topH); ctx.lineTo(L.rx, H); ctx.stroke();

  // Top tabs
  for (const [id, r, lbl] of [["properties", L.tabProps, "Properties"], ["layers", L.tabLayers, "Layers"]]) {
    const active = state.panelTab === id;
    rrect(r.x, r.y, r.w, r.h, 8);
    ctx.fillStyle = active ? "#334155" : "#1e293b"; ctx.fill();
    ctx.strokeStyle = active ? "#60a5fa" : "#334155"; ctx.lineWidth = 1.5; ctx.stroke();
    ctx.fillStyle = active ? "#ffffff" : "#94a3b8";
    ctx.font = "700 14px sans-serif"; ctx.textAlign = "center";
    ctx.fillText(lbl, r.x + r.w / 2, r.y + r.h / 2);
  }

  if (state.panelTab === "properties") {
    ctx.fillStyle = "#94a3b8"; ctx.font = "600 14px sans-serif"; ctx.textAlign = "left";
    ctx.fillText("Document: 1920 x 1080 px", L.rx + 20, L.topH + 90);
    ctx.fillText("Color Space: sRGB", L.rx + 20, L.topH + 122);
    ctx.fillText("Active Tool: " + state.tool.toUpperCase(), L.rx + 20, L.topH + 154);
    ctx.fillText("Tip: Open Layers or pick Brush.", L.rx + 20, L.topH + 196);
  } else if (state.panelTab === "layers") {
    for (const lr of L.layerRows) {
      const layer = state.layers[lr.idx];
      rrect(lr.row.x, lr.row.y, lr.row.w, lr.row.h, 8);
      ctx.fillStyle = "#1e293b"; ctx.fill();
      ctx.strokeStyle = "#334155"; ctx.lineWidth = 1; ctx.stroke();

      // Eye icon box
      rrect(lr.eye.x, lr.eye.y, lr.eye.w, lr.eye.h, 6);
      ctx.fillStyle = layer.visible ? "#065f46" : "#7f1d1d"; ctx.fill();
      ctx.fillStyle = "#ffffff"; ctx.font = "700 14px sans-serif"; ctx.textAlign = "center";
      ctx.fillText(layer.visible ? "👁" : "✕", lr.eye.x + lr.eye.w / 2, lr.eye.y + lr.eye.h / 2);

      // Layer name
      ctx.fillStyle = layer.visible ? "#f8fafc" : "#64748b";
      ctx.font = "600 15px sans-serif"; ctx.textAlign = "left";
      ctx.fillText(layer.name, lr.eye.x + 44, lr.row.y + lr.row.h / 2);
      ctx.fillStyle = layer.visible ? "#34d399" : "#f87171";
      ctx.font = "600 12px sans-serif"; ctx.textAlign = "right";
      ctx.fillText(layer.visible ? "Visible" : "Hidden", lr.row.x + lr.row.w - 14, lr.row.y + lr.row.h / 2);
    }
  } else if (state.panelTab === "brush_opts") {
    ctx.fillStyle = "#e2e8f0"; ctx.font = "700 15px sans-serif"; ctx.textAlign = "left";
    ctx.fillText("Brush Color", L.rx + 20, L.topH + 88);
    for (const s of L.swatches) {
      const sel = state.color === s.id;
      rrect(s.x, s.y, s.w, s.h, 8);
      ctx.fillStyle = s.hex; ctx.fill();
      ctx.strokeStyle = sel ? "#ffffff" : "#334155";
      ctx.lineWidth = sel ? 3.5 : 1.5; ctx.stroke();
      ctx.fillStyle = "#f8fafc"; ctx.font = "700 12px sans-serif"; ctx.textAlign = "center";
      ctx.fillText(s.label, s.x + s.w / 2, s.y + s.h + 15);
    }

    ctx.fillStyle = "#e2e8f0"; ctx.font = "700 15px sans-serif"; ctx.textAlign = "left";
    ctx.fillText("Brush Size", L.rx + 20, L.topH + 204);
    for (const b of L.sizes) {
      const sel = state.brushSize === b.sz;
      rrect(b.x, b.y, b.w, b.h, 8);
      ctx.fillStyle = sel ? "#2563eb" : "#1e293b"; ctx.fill();
      ctx.strokeStyle = sel ? "#93c5fd" : "#475569"; ctx.lineWidth = 2; ctx.stroke();
      ctx.fillStyle = "#ffffff"; ctx.font = "700 14px sans-serif"; ctx.textAlign = "center";
      ctx.fillText(b.sz + "px", b.x + b.w / 2, b.y + b.h / 2);
    }

    // Apply Brush button
    const ready = state.color === "blue" && state.brushSize === 24;
    rrect(L.btnApply.x, L.btnApply.y, L.btnApply.w, L.btnApply.h, 10);
    ctx.fillStyle = state.applied ? "#15803d" : (ready ? "#10b981" : "#334155");
    ctx.fill();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 16px sans-serif"; ctx.textAlign = "center";
    ctx.fillText(state.applied ? "Applied ✓" : "Apply Brush", L.btnApply.x + L.btnApply.w / 2, L.btnApply.y + L.btnApply.h / 2);
  }
}

function emitState() {
  postState({
    task: TASK_ID,
    tool: state.tool,
    panelTab: state.panelTab,
    overlayHidden: !state.layers[2].visible,
    color: state.color,
    brushSize: state.brushSize,
    applied: state.applied,
    actionLog: state.actionLog,
  });
}

cv.addEventListener("mousedown", (ev) => {
  const x = ev.clientX, y = ev.clientY;
  const L = layout();
  for (const t of L.tools) {
    if (inRect(x, y, t)) {
      state.tool = t.id;
      if (t.id === "brush") state.panelTab = "brush_opts";
      state.actionLog.push("tool:" + t.id);
      render(); emitState(); return;
    }
  }
  if (inRect(x, y, L.tabProps)) {
    state.panelTab = "properties"; state.actionLog.push("tab:properties");
    render(); emitState(); return;
  }
  if (inRect(x, y, L.tabLayers)) {
    state.panelTab = "layers"; state.actionLog.push("tab:layers");
    render(); emitState(); return;
  }
  if (state.panelTab === "layers") {
    for (const lr of L.layerRows) {
      if (inRect(x, y, lr.eye)) {
        state.layers[lr.idx].visible = !state.layers[lr.idx].visible;
        state.actionLog.push("eye:" + lr.name + "=" + state.layers[lr.idx].visible);
        render(); emitState(); return;
      }
    }
  }
  if (state.panelTab === "brush_opts") {
    for (const s of L.swatches) {
      if (inRect(x, y, s)) {
        state.color = s.id; state.actionLog.push("color:" + s.id);
        render(); emitState(); return;
      }
    }
    for (const b of L.sizes) {
      if (inRect(x, y, b)) {
        state.brushSize = b.sz; state.actionLog.push("size:" + b.sz);
        render(); emitState(); return;
      }
    }
    if (inRect(x, y, L.btnApply)) {
      state.applied = true;
      state.actionLog.push("apply:" + state.color + ":" + state.brushSize);
      render(); emitState(); return;
    }
  }
});
""",
)


# ---------------------------------------------------------------------------
# T3: 3-Card Spatial Kanban Drag-and-Drop Board
# ---------------------------------------------------------------------------
T3_HTML = _wrap(
    "T3_kanban_multi_drag",
    "VisualHF T3 Kanban Drag",
    "#f1f5f9",
    r"""
const state = {
  cards: [
    {id: "API", color: "#2563eb", x: 110, y: 170, w: 170, h: 74},
    {id: "UI",  color: "#16a34a", x: 110, y: 290, w: 170, h: 74},
    {id: "QA",  color: "#9333ea", x: 110, y: 410, w: 170, h: 74},
  ],
  dragging: null,
  drops: 0,
};

function layout() {
  const topY = 100;
  const colH = Math.min(540, H - 150);
  const backlog = {id: "Backlog", x: 60, y: topY, w: 270, h: colH};
  const availW = W - 400;
  const gap = 28;
  const cw = Math.min(300, Math.floor((availW - gap * 2) / 3));
  const xStart = 370;
  const cols = [
    {id: "In Progress", x: xStart,               y: topY, w: cw, h: colH, accent: "#0284c7"},
    {id: "Review",      x: xStart + cw + gap,    y: topY, w: cw, h: colH, accent: "#d97706"},
    {id: "Done",        x: xStart + (cw+gap)*2,  y: topY, w: cw, h: colH, accent: "#16a34a"},
  ];
  return {backlog, cols};
}

function cardColumn(card) {
  const L = layout();
  const cx = card.x + card.w / 2, cy = card.y + card.h / 2;
  for (const c of L.cols) {
    if (inRect(cx, cy, c)) return c.id;
  }
  return "Backlog";
}

function render() {
  ctx.fillStyle = "#f1f5f9";
  ctx.fillRect(0, 0, W, H);
  const L = layout();

  ctx.fillStyle = "#0f172a"; ctx.font = "700 26px sans-serif";
  ctx.textAlign = "left"; ctx.textBaseline = "middle";
  ctx.fillText("Sprint Kanban Board — Drag Cards to Target Columns", 60, 48);

  // Backlog column
  rrect(L.backlog.x, L.backlog.y, L.backlog.w, L.backlog.h, 14);
  ctx.fillStyle = "#e2e8f0"; ctx.fill();
  ctx.strokeStyle = "#94a3b8"; ctx.lineWidth = 2; ctx.stroke();
  ctx.fillStyle = "#334155"; ctx.font = "700 20px sans-serif"; ctx.textAlign = "center";
  ctx.fillText("Backlog", L.backlog.x + L.backlog.w / 2, L.backlog.y + 32);

  // Target columns
  for (const c of L.cols) {
    rrect(c.x, c.y, c.w, c.h, 14);
    ctx.fillStyle = "#ffffff"; ctx.fill();
    ctx.strokeStyle = c.accent; ctx.lineWidth = 2.5;
    ctx.setLineDash([8, 6]); ctx.stroke(); ctx.setLineDash([]);
    rrect(c.x, c.y, c.w, 54, 14);
    ctx.fillStyle = c.accent; ctx.fill();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 20px sans-serif"; ctx.textAlign = "center";
    ctx.fillText(c.id, c.x + c.w / 2, c.y + 28);
  }

  // Cards
  for (const card of state.cards) {
    rrect(card.x, card.y, card.w, card.h, 12);
    ctx.fillStyle = card.color; ctx.fill();
    ctx.strokeStyle = "#ffffff"; ctx.lineWidth = 3; ctx.stroke();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 24px sans-serif";
    ctx.textAlign = "center"; ctx.textBaseline = "middle";
    ctx.fillText(card.id, card.x + card.w / 2, card.y + card.h / 2);
  }
}

function emitState() {
  const placements = {};
  for (const c of state.cards) placements[c.id] = cardColumn(c);
  postState({task: TASK_ID, placements, drops: state.drops});
}

cv.addEventListener("mousedown", (ev) => {
  const x = ev.clientX, y = ev.clientY;
  for (let i = state.cards.length - 1; i >= 0; i--) {
    const c = state.cards[i];
    if (inRect(x, y, c)) {
      state.dragging = {card: c, ox: x - c.x, oy: y - c.y};
      return;
    }
  }
});

window.addEventListener("mousemove", (ev) => {
  if (!state.dragging) return;
  state.dragging.card.x = ev.clientX - state.dragging.ox;
  state.dragging.card.y = ev.clientY - state.dragging.oy;
  render();
});

window.addEventListener("mouseup", () => {
  if (!state.dragging) return;
  state.dragging = null;
  state.drops++;
  render();
  emitState();
});
""",
)


# ---------------------------------------------------------------------------
# T4: Multi-Step Canvas Scroll Feed & Target Hunt (12 cards -> Gold Star #09)
# ---------------------------------------------------------------------------
T4_HTML = _wrap(
    "T4_scroll_feed_hunt",
    "VisualHF T4 Scroll Feed",
    "#f8fafc",
    r"""
const CARDS = [
  {id: 1,  title: "Q1 Server Uptime",       tag: "Ops",      star: false},
  {id: 2,  title: "Compiler Upgrade Notes", tag: "Infra",    star: false},
  {id: 3,  title: "Storage Latency Review", tag: "Storage",  star: false},
  {id: 4,  title: "Network Routing Draft",  tag: "Net",      star: false},
  {id: 5,  title: "Weekly Standup Summary", tag: "Team",     star: false},
  {id: 6,  title: "CI Pipeline Metrics",    tag: "DevOps",   star: false},
  {id: 7,  title: "GPU Driver Rollout",     tag: "Hardware", star: false},
  {id: 8,  title: "Backup Retention Log",   tag: "Storage",  star: false},
  {id: 9,  title: "Audit Report Q4",        tag: "PRIORITY", star: true},
  {id: 10, title: "Memory Pool Profiling",  tag: "Runtime",  star: false},
  {id: 11, title: "Release Checklist v2",   tag: "Release",  star: false},
  {id: 12, title: "Archive Index Rebuild",  tag: "Ops",      star: false},
];

const state = {
  scrollY: 0,
  approvedCard: null,
  wheelCount: 0,
};

const HEADER_H = 74;
const CARD_H = 220;
const CARD_GAP = 26;
const PITCH = CARD_H + CARD_GAP;

function maxScroll() {
  return Math.max(0, CARDS.length * PITCH + 60 - (H - HEADER_H));
}

function visibleButtons() {
  const cardW = Math.min(840, W - 200);
  const cardX = (W - cardW) / 2;
  const out = [];
  for (let i = 0; i < CARDS.length; i++) {
    const y = HEADER_H + 24 + i * PITCH - state.scrollY;
    if (y + CARD_H < HEADER_H || y > H) continue;
    const btn = {x: cardX + cardW - 190, y: y + CARD_H / 2 - 22, w: 162, h: 44};
    out.push({card: CARDS[i], rect: {x: cardX, y, w: cardW, h: CARD_H}, btn});
  }
  return out;
}

function render() {
  ctx.fillStyle = "#f8fafc";
  ctx.fillRect(0, 0, W, H);

  // Cards clipped below header
  ctx.save();
  ctx.beginPath();
  ctx.rect(0, HEADER_H, W, H - HEADER_H);
  ctx.clip();

  for (const item of visibleButtons()) {
    const {card, rect, btn} = item;
    rrect(rect.x, rect.y, rect.w, rect.h, 14);
    ctx.fillStyle = card.star ? "#fffbeb" : "#ffffff"; ctx.fill();
    ctx.strokeStyle = card.star ? "#d97706" : "#cbd5e1";
    ctx.lineWidth = card.star ? 3.5 : 1.5; ctx.stroke();

    // Card header badge
    ctx.textAlign = "left"; ctx.textBaseline = "middle";
    ctx.fillStyle = card.star ? "#b45309" : "#475569";
    ctx.font = "700 18px sans-serif";
    const idLabel = "Card #" + String(card.id).padStart(2, "0") + (card.star ? "  ★ GOLD STAR" : "");
    ctx.fillText(idLabel, rect.x + 28, rect.y + 44);

    // Title
    ctx.fillStyle = "#0f172a"; ctx.font = "700 28px sans-serif";
    ctx.fillText(card.title, rect.x + 28, rect.y + 106);

    // Subtitle
    ctx.fillStyle = "#64748b"; ctx.font = "500 16px sans-serif";
    ctx.fillText("Category: " + card.tag + "  ·  Status: " + (state.approvedCard === card.id ? "Approved ✓" : "Pending"), rect.x + 28, rect.y + 162);

    // Approve button
    const isApp = state.approvedCard === card.id;
    rrect(btn.x, btn.y, btn.w, btn.h, 10);
    ctx.fillStyle = isApp ? "#15803d" : (card.star ? "#d97706" : "#2563eb");
    ctx.fill();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 16px sans-serif"; ctx.textAlign = "center";
    ctx.fillText(isApp ? "Approved ✓" : ("Approve #" + String(card.id).padStart(2, "0")), btn.x + btn.w / 2, btn.y + btn.h / 2);
  }
  ctx.restore();

  // Sticky top header
  ctx.fillStyle = "#0f172a";
  ctx.fillRect(0, 0, W, HEADER_H);
  ctx.fillStyle = "#f8fafc"; ctx.font = "700 22px sans-serif";
  ctx.textAlign = "left"; ctx.textBaseline = "middle";
  ctx.fillText("Audit Report Feed (12 Cards — Scroll Down to Find ★ Gold Star)", 28, HEADER_H / 2);

  // Scrollbar indicator
  const trackX = W - 26, trackY = HEADER_H + 14, trackH = H - HEADER_H - 28;
  rrect(trackX, trackY, 12, trackH, 6);
  ctx.fillStyle = "#e2e8f0"; ctx.fill();
  const frac = maxScroll() > 0 ? state.scrollY / maxScroll() : 0;
  const thumbH = Math.max(44, trackH * 0.22);
  rrect(trackX, trackY + frac * (trackH - thumbH), 12, thumbH, 6);
  ctx.fillStyle = "#64748b"; ctx.fill();
}

function emitState() {
  postState({
    task: TASK_ID,
    scrollY: Math.round(state.scrollY),
    maxScroll: Math.round(maxScroll()),
    approvedCard: state.approvedCard,
    wheelCount: state.wheelCount,
  });
}

window.addEventListener("wheel", (ev) => {
  ev.preventDefault();
  state.wheelCount++;
  const step = Math.sign(ev.deltaY) * Math.max(180, Math.min(480, Math.abs(ev.deltaY) * 2.2));
  state.scrollY = Math.max(0, Math.min(maxScroll(), state.scrollY + step));
  render();
  emitState();
}, {passive: false});

window.addEventListener("keydown", (ev) => {
  if (ev.key === "PageDown" || ev.key === "ArrowDown" || ev.key === " ") {
    ev.preventDefault();
    state.scrollY = Math.max(0, Math.min(maxScroll(), state.scrollY + (ev.key === "ArrowDown" ? 180 : 420)));
    render(); emitState();
  } else if (ev.key === "PageUp" || ev.key === "ArrowUp") {
    ev.preventDefault();
    state.scrollY = Math.max(0, Math.min(maxScroll(), state.scrollY - (ev.key === "ArrowUp" ? 180 : 420)));
    render(); emitState();
  }
});

cv.addEventListener("mousedown", (ev) => {
  const x = ev.clientX, y = ev.clientY;
  if (y < HEADER_H) return;
  for (const item of visibleButtons()) {
    if (inRect(x, y, item.btn)) {
      state.approvedCard = item.card.id;
      render(); emitState(); return;
    }
  }
});
""",
)


# ---------------------------------------------------------------------------
# T5: Visual Mixer Sliders (Brightness ~75, Contrast ~30) + 3 Switches + Save
# ---------------------------------------------------------------------------
T5_HTML = _wrap(
    "T5_mixer_sliders_toggles",
    "VisualHF T5 Photo Mixer",
    "#0f172a",
    r"""
const state = {
  brightness: 20,
  contrast: 85,
  autoFix: true,
  hdr: false,
  denoise: true,
  saved: false,
  dragKey: null,
};

function layout() {
  const pw = 760, ph = 540;
  const px = (W - pw) / 2, py = (H - ph) / 2;
  const tx = px + 180, tw = 440;
  const sBright   = {key: "brightness", x: tx, y: py + 128, w: tw, h: 36};
  const sContrast = {key: "contrast",   x: tx, y: py + 216, w: tw, h: 36};
  const swAuto    = {key: "autoFix", label: "Auto-Fix", x: px + 60,  y: py + 318, w: 190, h: 52};
  const swHdr     = {key: "hdr",     label: "HDR",      x: px + 285, y: py + 318, w: 190, h: 52};
  const swDenoise = {key: "denoise", label: "Denoise",  x: px + 510, y: py + 318, w: 190, h: 52};
  const btnSave   = {x: px + pw / 2 - 120, y: py + 432, w: 240, h: 54};
  return {panel: {x: px, y: py, w: pw, h: ph}, sBright, sContrast, switches: [swAuto, swHdr, swDenoise], btnSave};
}

function drawSlider(s, label, val) {
  ctx.fillStyle = "#e2e8f0"; ctx.font = "700 18px sans-serif";
  ctx.textAlign = "left"; ctx.textBaseline = "middle";
  ctx.fillText(label, s.x - 135, s.y + s.h / 2);

  // Track
  const ty = s.y + s.h / 2;
  rrect(s.x, ty - 5, s.w, 10, 5);
  ctx.fillStyle = "#334155"; ctx.fill();
  const fillW = (val / 100) * s.w;
  rrect(s.x, ty - 5, Math.max(8, fillW), 10, 5);
  ctx.fillStyle = "#38bdf8"; ctx.fill();

  // Scale ticks 0, 25, 50, 75, 100
  ctx.fillStyle = "#94a3b8"; ctx.font = "600 12px monospace"; ctx.textAlign = "center";
  for (const t of [0, 25, 50, 75, 100]) {
    const gx = s.x + (t / 100) * s.w;
    ctx.fillRect(gx - 0.5, ty + 10, 1, 6);
    ctx.fillText(String(t), gx, ty + 27);
  }

  // Knob
  const kx = s.x + (val / 100) * s.w;
  ctx.beginPath(); ctx.arc(kx, ty, 13, 0, Math.PI * 2);
  ctx.fillStyle = "#f8fafc"; ctx.fill();
  ctx.strokeStyle = "#0284c7"; ctx.lineWidth = 3; ctx.stroke();

  // Numeric readout
  rrect(s.x + s.w + 22, ty - 20, 72, 40, 8);
  ctx.fillStyle = "#0f172a"; ctx.fill();
  ctx.strokeStyle = "#475569"; ctx.lineWidth = 1.5; ctx.stroke();
  ctx.fillStyle = "#38bdf8"; ctx.font = "700 20px monospace"; ctx.textAlign = "center";
  ctx.fillText(String(val), s.x + s.w + 58, ty);
}

function render() {
  ctx.fillStyle = "#0f172a";
  ctx.fillRect(0, 0, W, H);
  const L = layout();

  rrect(L.panel.x, L.panel.y, L.panel.w, L.panel.h, 18);
  ctx.fillStyle = "#1e293b"; ctx.fill();
  ctx.strokeStyle = "#334155"; ctx.lineWidth = 2; ctx.stroke();

  ctx.fillStyle = "#f8fafc"; ctx.font = "700 24px sans-serif";
  ctx.textAlign = "left"; ctx.textBaseline = "middle";
  ctx.fillText("Photo Calibration Panel", L.panel.x + 42, L.panel.y + 48);

  drawSlider(L.sBright, "Brightness", state.brightness);
  drawSlider(L.sContrast, "Contrast", state.contrast);

  for (const sw of L.switches) {
    const on = !!state[sw.key];
    rrect(sw.x, sw.y, sw.w, sw.h, 12);
    ctx.fillStyle = on ? "#065f46" : "#334155"; ctx.fill();
    ctx.strokeStyle = on ? "#34d399" : "#64748b"; ctx.lineWidth = 2; ctx.stroke();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 16px sans-serif";
    ctx.textAlign = "center"; ctx.textBaseline = "middle";
    ctx.fillText(sw.label + ": " + (on ? "ON" : "OFF"), sw.x + sw.w / 2, sw.y + sw.h / 2);
  }

  rrect(L.btnSave.x, L.btnSave.y, L.btnSave.w, L.btnSave.h, 12);
  ctx.fillStyle = state.saved ? "#16a34a" : "#4f46e5"; ctx.fill();
  ctx.fillStyle = "#ffffff"; ctx.font = "700 18px sans-serif"; ctx.textAlign = "center";
  ctx.fillText(state.saved ? "Preset Saved ✓" : "Save Preset", L.btnSave.x + L.btnSave.w / 2, L.btnSave.y + L.btnSave.h / 2);
}

function updateSliderFromX(s, x) {
  const frac = Math.max(0, Math.min(1, (x - s.x) / s.w));
  state[s.key] = Math.round(frac * 100);
}

function emitState() {
  postState({
    task: TASK_ID,
    brightness: state.brightness,
    contrast: state.contrast,
    autoFix: state.autoFix,
    hdr: state.hdr,
    denoise: state.denoise,
    saved: state.saved,
  });
}

cv.addEventListener("mousedown", (ev) => {
  const x = ev.clientX, y = ev.clientY;
  const L = layout();
  for (const s of [L.sBright, L.sContrast]) {
    if (x >= s.x - 16 && x <= s.x + s.w + 16 && y >= s.y - 10 && y <= s.y + s.h + 10) {
      state.dragKey = s.key;
      updateSliderFromX(s, x);
      render(); emitState(); return;
    }
  }
  for (const sw of L.switches) {
    if (inRect(x, y, sw)) {
      state[sw.key] = !state[sw.key];
      render(); emitState(); return;
    }
  }
  if (inRect(x, y, L.btnSave)) {
    state.saved = true;
    render(); emitState(); return;
  }
});

window.addEventListener("mousemove", (ev) => {
  if (!state.dragKey) return;
  const L = layout();
  const s = state.dragKey === "brightness" ? L.sBright : L.sContrast;
  updateSliderFromX(s, ev.clientX);
  render();
});

window.addEventListener("mouseup", () => {
  if (!state.dragKey) return;
  state.dragKey = null;
  emitState();
});
""",
)


# ---------------------------------------------------------------------------
# T6: 4-Step Shifting Modal Wizard Chain (7 Sequential Visual Clicks)
# ---------------------------------------------------------------------------
T6_HTML = _wrap(
    "T6_wizard_chain_4step",
    "VisualHF T6 Export Wizard",
    "#1e293b",
    r"""
const state = {
  step: 1,              // 1..4
  format: "JPEG",       // "JPEG" | "PNG" | "WEBP"
  scale: "1x",          // "1x" | "2x" | "4x"
  includeBg: false,
  embedMeta: true,
  exported: false,
};

const OFFSETS = {
  1: {dx: 0,   dy: 0},
  2: {dx: 95,  dy: -40},
  3: {dx: -90, dy: 45},
  4: {dx: 45,  dy: -25},
};

function layout() {
  const mw = 600, mh = 410;
  const off = OFFSETS[state.step];
  const mx = (W - mw) / 2 + off.dx;
  const my = (H - mh) / 2 + off.dy;
  const btnNext = {x: mx + mw - 178, y: my + mh - 74, w: 148, h: 46};

  const optCards = [0, 1, 2].map(i => ({
    x: mx + 34 + i * 182, y: my + 126, w: 164, h: 124
  }));
  const chk1 = {x: mx + 44, y: my + 130, w: mw - 88, h: 58};
  const chk2 = {x: mx + 44, y: my + 206, w: mw - 88, h: 58};
  const btnExport = {x: mx + mw / 2 - 120, y: my + mh - 86, w: 240, h: 52};

  return {modal: {x: mx, y: my, w: mw, h: mh}, btnNext, optCards, chk1, chk2, btnExport};
}

function render() {
  ctx.fillStyle = "#1e293b";
  ctx.fillRect(0, 0, W, H);
  const L = layout();
  const M = L.modal;

  // Modal shadow & card
  rrect(M.x + 6, M.y + 10, M.w, M.h, 18);
  ctx.fillStyle = "rgba(0,0,0,0.35)"; ctx.fill();
  rrect(M.x, M.y, M.w, M.h, 18);
  ctx.fillStyle = "#ffffff"; ctx.fill();
  ctx.strokeStyle = "#cbd5e1"; ctx.lineWidth = 2; ctx.stroke();

  // Header
  ctx.fillStyle = "#6366f1"; ctx.font = "700 14px sans-serif";
  ctx.textAlign = "left"; ctx.textBaseline = "middle";
  ctx.fillText("STEP " + state.step + " OF 4", M.x + 34, M.y + 38);

  const titles = {
    1: "Choose Image Format",
    2: "Choose Output Scale",
    3: "Export Options",
    4: "Review & Export",
  };
  ctx.fillStyle = "#0f172a"; ctx.font = "700 26px sans-serif";
  ctx.fillText(titles[state.step], M.x + 34, M.y + 76);

  if (state.step === 1) {
    const fmts = ["JPEG", "PNG", "WEBP"];
    fmts.forEach((f, i) => {
      const r = L.optCards[i];
      const sel = state.format === f;
      rrect(r.x, r.y, r.w, r.h, 12);
      ctx.fillStyle = sel ? "#eef2ff" : "#f8fafc"; ctx.fill();
      ctx.strokeStyle = sel ? "#4f46e5" : "#cbd5e1"; ctx.lineWidth = sel ? 3 : 1.5; ctx.stroke();
      ctx.fillStyle = sel ? "#312e81" : "#334155"; ctx.font = "700 24px sans-serif"; ctx.textAlign = "center";
      ctx.fillText(f, r.x + r.w / 2, r.y + r.h / 2 - 10);
      ctx.font = "600 13px sans-serif"; ctx.fillStyle = sel ? "#4f46e5" : "#64748b";
      ctx.fillText(sel ? "● Selected" : "○ Click", r.x + r.w / 2, r.y + r.h / 2 + 24);
    });
  } else if (state.step === 2) {
    const scales = [
      {id: "1x", sub: "Standard"},
      {id: "2x", sub: "Retina"},
      {id: "4x", sub: "Ultra"},
    ];
    scales.forEach((s, i) => {
      const r = L.optCards[i];
      const sel = state.scale === s.id;
      rrect(r.x, r.y, r.w, r.h, 12);
      ctx.fillStyle = sel ? "#eef2ff" : "#f8fafc"; ctx.fill();
      ctx.strokeStyle = sel ? "#4f46e5" : "#cbd5e1"; ctx.lineWidth = sel ? 3 : 1.5; ctx.stroke();
      ctx.fillStyle = sel ? "#312e81" : "#334155"; ctx.font = "700 26px sans-serif"; ctx.textAlign = "center";
      ctx.fillText(s.id, r.x + r.w / 2, r.y + r.h / 2 - 12);
      ctx.font = "600 14px sans-serif"; ctx.fillStyle = "#64748b";
      ctx.fillText(s.sub, r.x + r.w / 2, r.y + r.h / 2 + 22);
    });
  } else if (state.step === 3) {
    for (const [r, checked, label] of [
      [L.chk1, state.includeBg, "Include Background"],
      [L.chk2, state.embedMeta, "Embed Metadata"],
    ]) {
      rrect(r.x, r.y, r.w, r.h, 12);
      ctx.fillStyle = checked ? "#ecfdf5" : "#f8fafc"; ctx.fill();
      ctx.strokeStyle = checked ? "#10b981" : "#cbd5e1"; ctx.lineWidth = 2; ctx.stroke();
      rrect(r.x + 18, r.y + 15, 28, 28, 6);
      ctx.fillStyle = checked ? "#10b981" : "#ffffff"; ctx.fill();
      ctx.strokeStyle = checked ? "#059669" : "#94a3b8"; ctx.lineWidth = 2; ctx.stroke();
      if (checked) {
        ctx.fillStyle = "#ffffff"; ctx.font = "700 18px sans-serif"; ctx.textAlign = "center";
        ctx.fillText("✓", r.x + 32, r.y + 30);
      }
      ctx.fillStyle = "#0f172a"; ctx.font = "700 18px sans-serif"; ctx.textAlign = "left";
      ctx.fillText(label, r.x + 62, r.y + r.h / 2);
    }
  } else if (state.step === 4) {
    rrect(M.x + 38, M.y + 116, M.w - 76, 156, 12);
    ctx.fillStyle = "#f8fafc"; ctx.fill();
    ctx.strokeStyle = "#e2e8f0"; ctx.lineWidth = 1.5; ctx.stroke();
    ctx.fillStyle = "#334155"; ctx.font = "600 18px sans-serif"; ctx.textAlign = "left";
    ctx.fillText("Format: " + state.format, M.x + 64, M.y + 156);
    ctx.fillText("Scale: " + state.scale, M.x + 64, M.y + 194);
    ctx.fillText("Include Background: " + (state.includeBg ? "YES" : "NO"), M.x + 64, M.y + 232);

    rrect(L.btnExport.x, L.btnExport.y, L.btnExport.w, L.btnExport.h, 12);
    ctx.fillStyle = state.exported ? "#15803d" : "#10b981"; ctx.fill();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 18px sans-serif"; ctx.textAlign = "center";
    ctx.fillText(state.exported ? "Export Complete ✓" : "Export Now", L.btnExport.x + L.btnExport.w / 2, L.btnExport.y + L.btnExport.h / 2);
  }

  if (state.step < 4) {
    rrect(L.btnNext.x, L.btnNext.y, L.btnNext.w, L.btnNext.h, 10);
    ctx.fillStyle = "#4f46e5"; ctx.fill();
    ctx.fillStyle = "#ffffff"; ctx.font = "700 17px sans-serif"; ctx.textAlign = "center";
    ctx.fillText("Next  >", L.btnNext.x + L.btnNext.w / 2, L.btnNext.y + L.btnNext.h / 2);
  }
}

function emitState() {
  postState({
    task: TASK_ID,
    step: state.step,
    format: state.format,
    scale: state.scale,
    includeBg: state.includeBg,
    embedMeta: state.embedMeta,
    exported: state.exported,
  });
}

cv.addEventListener("mousedown", (ev) => {
  const x = ev.clientX, y = ev.clientY;
  const L = layout();
  if (state.step === 1) {
    ["JPEG", "PNG", "WEBP"].forEach((f, i) => {
      if (inRect(x, y, L.optCards[i])) state.format = f;
    });
    if (inRect(x, y, L.btnNext)) state.step = 2;
  } else if (state.step === 2) {
    ["1x", "2x", "4x"].forEach((s, i) => {
      if (inRect(x, y, L.optCards[i])) state.scale = s;
    });
    if (inRect(x, y, L.btnNext)) state.step = 3;
  } else if (state.step === 3) {
    if (inRect(x, y, L.chk1)) state.includeBg = !state.includeBg;
    if (inRect(x, y, L.chk2)) state.embedMeta = !state.embedMeta;
    if (inRect(x, y, L.btnNext)) state.step = 4;
  } else if (state.step === 4) {
    if (inRect(x, y, L.btnExport)) state.exported = true;
  }
  render();
  emitState();
});
""",
)


APP_HTML: dict[str, str] = {
    "T1_canvas_flowchart": T1_HTML,
    "T2_dynamic_studio_palette": T2_HTML,
    "T3_kanban_multi_drag": T3_HTML,
    "T4_scroll_feed_hunt": T4_HTML,
    "T5_mixer_sliders_toggles": T5_HTML,
    "T6_wizard_chain_4step": T6_HTML,
}


FIREFOX_USER_JS = """
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.page", 0);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("datareporting.policy.firstRunURL", "");
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("browser.tabs.warnOnClose", false);
user_pref("browser.sessionstore.resume_from_crash", false);
"""


class VisualHfServer:
    """Loopback HTTP server serving pure-<canvas> apps and collecting state snapshots."""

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

    def url(self, task_id: str) -> str:
        return f"http://127.0.0.1:{self.port}/{task_id}.html"

    def reset_state(self, task_id: str) -> None:
        with self.lock:
            self.states.pop(task_id, None)

    def get_state(self, task_id: str) -> dict[str, Any]:
        with self.lock:
            return dict(self.states.get(task_id) or {})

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


def launch_firefox(url: str, title_token: str, profile_name: str, env: dict[str, str]) -> tuple[subprocess.Popen, Path]:
    snap_common = Path.home() / "snap" / "firefox" / "common"
    if snap_common.is_dir():
        prof = snap_common / f"kvdive-vhf-{profile_name}"
    else:
        prof = Path("/tmp") / f"kvdive-vhf-{profile_name}"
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
    subprocess.run(["wmctrl", "-i", "-r", wid, "-b", "add,maximized_vert,maximized_horz"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(1.5)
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
