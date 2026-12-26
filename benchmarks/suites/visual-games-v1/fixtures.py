#!/usr/bin/env python3
"""Deterministic pure-<canvas> visual game fixtures & oracle server for `visual-games-v1`.

All 5 games render 100% onto a single HTML5 `<canvas>` element with zero DOM controls or
AT-SPI2 accessibility labels, and post live structured state to `POST /__state/<task_id>`.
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
# G1: Deterministic 8x8 Minesweeper (left-click dig + right-click flag)
# Mines at (1,1),(1,6),(6,1),(6,6),(0,3),(7,4),(3,0),(4,7):
# Clicking any cell in center (r=3..4, c=3..4) flood-fills 32 cells cleanly,
# exposing 4 100%-deducible corner mines and 12 100%-deducible safe cells.
# ---------------------------------------------------------------------------
G1_HTML = _wrap(
    "G1_minesweeper_8x8",
    "VisualGames G1 Minesweeper",
    "#f1f5f9",
    r"""
const ROWS = 8, COLS = 8;
const MINE_COORDS = [[1,1],[1,6],[6,1],[6,6],[0,3],[7,4],[3,0],[4,7]];
const isMine = Array.from({length: ROWS}, () => Array(COLS).fill(false));
for (const [r, c] of MINE_COORDS) isMine[r][c] = true;

function adjCount(r, c) {
  let n = 0;
  for (let dr = -1; dr <= 1; dr++) {
    for (let dc = -1; dc <= 1; dc++) {
      if (!dr && !dc) continue;
      const nr = r + dr, nc = c + dc;
      if (nr >= 0 && nr < ROWS && nc >= 0 && nc < COLS && isMine[nr][nc]) n++;
    }
  }
  return n;
}
const nums = Array.from({length: ROWS}, (_, r) => Array.from({length: COLS}, (_, c) => adjCount(r, c)));

const state = {
  revealed: Array.from({length: ROWS}, () => Array(COLS).fill(false)),
  flagged: Array.from({length: ROWS}, () => Array(COLS).fill(false)),
  exploded: false,
  explodedAt: null,
  firstRevealedCount: 0,
  deducedSafeRevealed: 0,
  leftClicks: 0,
  rightClicks: 0,
  noopRightClicks: 0,
  log: [],
};

function boardMetrics() {
  const topH = 92;
  const sz = Math.min(592, H - topH - 56, W - 120);
  const cell = Math.floor(sz / COLS);
  const bw = cell * COLS, bh = cell * ROWS;
  const bx = Math.floor((W - bw) / 2);
  const by = Math.floor(topH + (H - topH - bh) / 2);
  return {topH, bx, by, bw, bh, cell};
}

function floodReveal(r, c) {
  const stack = [[r, c]];
  let added = 0;
  while (stack.length) {
    const [cr, cc] = stack.pop();
    if (cr < 0 || cr >= ROWS || cc < 0 || cc >= COLS) continue;
    if (state.revealed[cr][cc] || state.flagged[cr][cc] || isMine[cr][cc]) continue;
    state.revealed[cr][cc] = true;
    added++;
    if (nums[cr][cc] === 0) {
      for (let dr = -1; dr <= 1; dr++) {
        for (let dc = -1; dc <= 1; dc++) {
          if (dr || dc) stack.push([cr + dr, cc + dc]);
        }
      }
    }
  }
  return added;
}

function counts() {
  let revealedCount = 0, flagsTotal = 0, flagsCorrect = 0, flagsWrong = 0;
  for (let r = 0; r < ROWS; r++) {
    for (let c = 0; c < COLS; c++) {
      if (state.revealed[r][c]) revealedCount++;
      if (state.flagged[r][c]) {
        flagsTotal++;
        if (isMine[r][c]) flagsCorrect++; else flagsWrong++;
      }
    }
  }
  return {revealedCount, flagsTotal, flagsCorrect, flagsWrong};
}

const NUM_COLORS = {1:"#1d4ed8", 2:"#15803d", 3:"#b91c1c", 4:"#6d28d9", 5:"#9a3412"};

function render() {
  const M = boardMetrics();
  const C = counts();
  ctx.fillStyle = "#f1f5f9";
  ctx.fillRect(0, 0, W, H);

  // Header bar
  ctx.fillStyle = "#0f172a";
  ctx.fillRect(0, 0, W, M.topH);
  ctx.fillStyle = "#f8fafc";
  ctx.font = "700 26px sans-serif";
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText("Minesweeper 8x8", M.bx, 46);

  // Status chips
  rrect(M.bx + M.bw - 340, 20, 155, 52, 10);
  ctx.fillStyle = "#1e293b"; ctx.fill(); ctx.strokeStyle = "#475569"; ctx.lineWidth = 2; ctx.stroke();
  ctx.fillStyle = "#fca5a5"; ctx.font = "700 20px monospace"; ctx.textAlign = "center";
  ctx.fillText("FLAGS " + C.flagsTotal + "/8", M.bx + M.bw - 262, 46);

  rrect(M.bx + M.bw - 170, 20, 170, 52, 10);
  ctx.fillStyle = state.exploded ? "#7f1d1d" : "#1e293b"; ctx.fill();
  ctx.strokeStyle = state.exploded ? "#ef4444" : "#38bdf8"; ctx.lineWidth = 2; ctx.stroke();
  ctx.fillStyle = "#f8fafc"; ctx.font = "700 20px monospace";
  ctx.fillText(state.exploded ? "BOOM!" : ("OPEN " + C.revealedCount + "/56"), M.bx + M.bw - 85, 46);

  // Outer board frame
  rrect(M.bx - 10, M.by - 10, M.bw + 20, M.bh + 20, 14);
  ctx.fillStyle = "#334155"; ctx.fill();

  for (let r = 0; r < ROWS; r++) {
    for (let c = 0; c < COLS; c++) {
      const x = M.bx + c * M.cell + 2;
      const y = M.by + r * M.cell + 2;
      const s = M.cell - 4;
      const rev = state.revealed[r][c];
      const flg = state.flagged[r][c];

      if (rev) {
        rrect(x, y, s, s, 6);
        ctx.fillStyle = (state.explodedAt && state.explodedAt[0] === r && state.explodedAt[1] === c) ? "#ef4444" : "#e2e8f0";
        ctx.fill();
        ctx.strokeStyle = "#cbd5e1"; ctx.lineWidth = 1.5; ctx.stroke();
        if (isMine[r][c]) {
          ctx.beginPath(); ctx.arc(x + s/2, y + s/2, s * 0.28, 0, Math.PI * 2);
          ctx.fillStyle = "#0f172a"; ctx.fill();
        } else if (nums[r][c] > 0) {
          ctx.fillStyle = NUM_COLORS[nums[r][c]] || "#0f172a";
          ctx.font = "800 " + Math.round(s * 0.54) + "px sans-serif";
          ctx.textAlign = "center"; ctx.textBaseline = "middle";
          ctx.fillText(String(nums[r][c]), x + s/2, y + s/2 + 1);
        }
      } else {
        // Covered tile: distinct dark-slate bevel so covered vs opened is unmistakable
        rrect(x, y, s, s, 6);
        ctx.fillStyle = flg ? "#fef3c7" : "#64748b";
        ctx.fill();
        ctx.strokeStyle = flg ? "#f59e0b" : "#94a3b8";
        ctx.lineWidth = 2.5;
        ctx.stroke();
        if (flg) {
          // Bold red triangular flag
          const cx = x + s/2, cy = y + s/2;
          ctx.strokeStyle = "#1e293b"; ctx.lineWidth = 3;
          ctx.beginPath(); ctx.moveTo(cx - 5, cy + s*0.28); ctx.lineTo(cx - 5, cy - s*0.28); ctx.stroke();
          ctx.fillStyle = "#dc2626";
          ctx.beginPath();
          ctx.moveTo(cx - 4, cy - s*0.28);
          ctx.lineTo(cx + s*0.26, cy - s*0.10);
          ctx.lineTo(cx - 4, cy + s*0.08);
          ctx.closePath(); ctx.fill();
        }
      }
    }
  }
}

function emitState() {
  const C = counts();
  postState({
    exploded: state.exploded,
    revealedCount: C.revealedCount,
    firstRevealedCount: state.firstRevealedCount,
    deducedSafeRevealed: state.deducedSafeRevealed,
    flagsTotal: C.flagsTotal,
    flagsCorrect: C.flagsCorrect,
    flagsWrong: C.flagsWrong,
    leftClicks: state.leftClicks,
    rightClicks: state.rightClicks,
    noopRightClicks: state.noopRightClicks,
    log: state.log.slice(-20),
  });
}

cv.addEventListener("contextmenu", (ev) => ev.preventDefault());
cv.addEventListener("mousedown", (ev) => {
  if (state.exploded) return;
  const M = boardMetrics();
  const c = Math.floor((ev.clientX - M.bx) / M.cell);
  const r = Math.floor((ev.clientY - M.by) / M.cell);
  if (r < 0 || r >= ROWS || c < 0 || c >= COLS) return;

  if (ev.button === 2) {
    state.rightClicks++;
    if (state.revealed[r][c]) {
      state.noopRightClicks++;
      state.log.push("R-noop@" + r + "," + c);
    } else {
      state.flagged[r][c] = !state.flagged[r][c];
      state.log.push((state.flagged[r][c] ? "flag@" : "unflag@") + r + "," + c);
    }
  } else if (ev.button === 0) {
    state.leftClicks++;
    if (state.flagged[r][c] || state.revealed[r][c]) {
      state.log.push("L-noop@" + r + "," + c);
    } else if (isMine[r][c]) {
      state.exploded = true;
      state.explodedAt = [r, c];
      state.revealed[r][c] = true;
      state.log.push("BOOM@" + r + "," + c);
    } else {
      const wasFirst = state.firstRevealedCount === 0;
      const added = floodReveal(r, c);
      if (wasFirst) {
        state.firstRevealedCount = added;
      } else {
        state.deducedSafeRevealed += added;
      }
      state.log.push("dig@" + r + "," + c + "(+" + added + ")");
    }
  }
  render();
  emitState();
});
""",
)


# ---------------------------------------------------------------------------
# G2: Deterministic Seeded 2048 (keyboard + vision closed loop)
# ---------------------------------------------------------------------------
G2_HTML = _wrap(
    "G2_2048_keyboard_loop",
    "VisualGames G2 2048",
    "#faf8ef",
    r"""
let seed = 42;
function rnd() {
  seed = (seed * 1664525 + 1013904223) >>> 0;
  return seed / 4294967296;
}

const state = {
  grid: [[2, 2, 4, 0], [0, 4, 2, 0], [2, 0, 0, 0], [0, 0, 0, 0]],
  score: 0,
  moves: 0,
  blockedMoves: 0,
  maxTile: 4,
  lastDir: null,
  history: [],
};

function spawn() {
  const empty = [];
  for (let r = 0; r < 4; r++) {
    for (let c = 0; c < 4; c++) {
      if (state.grid[r][c] === 0) empty.push([r, c]);
    }
  }
  if (!empty.length) return;
  const [r, c] = empty[Math.floor(rnd() * empty.length)];
  state.grid[r][c] = rnd() < 0.85 ? 2 : 4;
}

function slideLine(line) {
  const a = line.filter(v => v !== 0);
  const out = [];
  let gained = 0;
  for (let i = 0; i < a.length; i++) {
    if (i + 1 < a.length && a[i] === a[i + 1]) {
      const m = a[i] * 2;
      out.push(m);
      gained += m;
      i++;
    } else {
      out.push(a[i]);
    }
  }
  while (out.length < 4) out.push(0);
  return {out, gained};
}

function move(dir) {
  const before = JSON.stringify(state.grid);
  let gained = 0;
  if (dir === "left" || dir === "right") {
    for (let r = 0; r < 4; r++) {
      let row = state.grid[r].slice();
      if (dir === "right") row.reverse();
      const res = slideLine(row);
      gained += res.gained;
      if (dir === "right") res.out.reverse();
      state.grid[r] = res.out;
    }
  } else {
    for (let c = 0; c < 4; c++) {
      let col = [0, 1, 2, 3].map(r => state.grid[r][c]);
      if (dir === "down") col.reverse();
      const res = slideLine(col);
      gained += res.gained;
      if (dir === "down") res.out.reverse();
      for (let r = 0; r < 4; r++) state.grid[r][c] = res.out[r];
    }
  }
  state.lastDir = dir;
  if (JSON.stringify(state.grid) !== before) {
    state.score += gained;
    state.moves++;
    spawn();
    state.maxTile = Math.max(...state.grid.flat());
    state.history.push(dir + "(+" + gained + ")");
  } else {
    state.blockedMoves++;
    state.history.push(dir + "(blocked)");
  }
  render();
  emitState();
}

const COLORS = {
  0: ["#cdc1b4", "#776e65"], 2: ["#eee4da", "#776e65"], 4: ["#ede0c8", "#776e65"],
  8: ["#f2b179", "#f9f6f2"], 16: ["#f59563", "#f9f6f2"], 32: ["#f67c5f", "#f9f6f2"],
  64: ["#f65e3b", "#f9f6f2"], 128: ["#edcf72", "#f9f6f2"], 256: ["#edcc61", "#f9f6f2"],
  512: ["#edc850", "#f9f6f2"],
};

function render() {
  ctx.fillStyle = "#faf8ef";
  ctx.fillRect(0, 0, W, H);
  const sz = Math.min(540, H - 180);
  const bx = (W - sz) / 2, by = 130;

  ctx.fillStyle = "#776e65";
  ctx.font = "700 44px sans-serif";
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText("2048", bx, 64);

  rrect(bx + sz - 260, 32, 120, 62, 8);
  ctx.fillStyle = "#bbada0"; ctx.fill();
  ctx.fillStyle = "#eee4da"; ctx.font = "700 13px sans-serif"; ctx.textAlign = "center";
  ctx.fillText("SCORE", bx + sz - 200, 49);
  ctx.fillStyle = "#fff"; ctx.font = "700 26px sans-serif";
  ctx.fillText(String(state.score), bx + sz - 200, 74);

  rrect(bx + sz - 128, 32, 128, 62, 8);
  ctx.fillStyle = "#8f7a66"; ctx.fill();
  ctx.fillStyle = "#eee4da"; ctx.font = "700 13px sans-serif";
  ctx.fillText("MOVES / MAX", bx + sz - 64, 49);
  ctx.fillStyle = "#fff"; ctx.font = "700 22px sans-serif";
  ctx.fillText(state.moves + " / " + state.maxTile, bx + sz - 64, 74);

  rrect(bx, by, sz, sz, 12);
  ctx.fillStyle = "#bbada0"; ctx.fill();
  const pad = 14, cell = (sz - pad * 5) / 4;
  for (let r = 0; r < 4; r++) {
    for (let c = 0; c < 4; c++) {
      const v = state.grid[r][c];
      const [bg, fg] = COLORS[v] || ["#3c3a32", "#f9f6f2"];
      const x = bx + pad + c * (cell + pad), y = by + pad + r * (cell + pad);
      rrect(x, y, cell, cell, 8);
      ctx.fillStyle = bg; ctx.fill();
      if (v) {
        ctx.fillStyle = fg;
        ctx.font = v >= 100 ? "700 42px sans-serif" : "700 50px sans-serif";
        ctx.textAlign = "center"; ctx.textBaseline = "middle";
        ctx.fillText(String(v), x + cell / 2, y + cell / 2);
      }
    }
  }
}

function emitState() {
  postState({
    score: state.score,
    moves: state.moves,
    blockedMoves: state.blockedMoves,
    maxTile: state.maxTile,
    grid: state.grid,
    history: state.history.slice(-25),
  });
}

window.addEventListener("keydown", (ev) => {
  const m = {
    ArrowLeft: "left", ArrowRight: "right", ArrowUp: "up", ArrowDown: "down",
    a: "left", d: "right", w: "up", s: "down",
    A: "left", D: "right", W: "up", S: "down",
  }[ev.key];
  if (m) {
    ev.preventDefault();
    move(m);
  }
});
""",
)


# ---------------------------------------------------------------------------
# G3: Deterministic Slow-Motion Tower Defense (SunGarden Defense)
# Tests real-time drifting sun orbs (reanchor_point visual servoing),
# card selection, multi-lane placement, and victory detection.
# ---------------------------------------------------------------------------
G3_HTML = _wrap(
    "G3_sungarden_td_moving",
    "VisualGames G3 SunGarden TD",
    "#163018",
    r"""
const LANES = 3, COLS = 6;
const state = {
  sun: 100,
  selectedCard: null,
  plants: [],
  peas: [],
  zombies: [
    {id: 1, lane: 0, x: 0.96, hp: 6, maxHp: 6, speed: 0.0085, alive: true},
    {id: 2, lane: 2, x: 0.99, hp: 6, maxHp: 6, speed: 0.0075, alive: true},
  ],
  suns: [
    {id: 1, x: 0.34, y: 0.22, vy: 0.015, alive: true},
    {id: 2, x: 0.66, y: 0.16, vy: 0.013, alive: true},
  ],
  sunsCollected: 0,
  zombiesDefeated: 0,
  plantsPlaced: 0,
  breached: false,
  won: false,
  nextSunAt: 6.0,
  elapsed: 0,
  log: [],
};

function layout() {
  const barH = 110;
  const gx = 120, gy = barH + 55;
  const gw = Math.min(1100, W - 240);
  const gh = Math.min(510, H - gy - 60);
  const cw = gw / COLS, ch = gh / LANES;
  const sunBox = {x: gx, y: 18, w: 170, h: 74};
  const cardPea = {x: gx + 200, y: 18, w: 220, h: 74};
  const cardNut = {x: gx + 440, y: 18, w: 200, h: 74};
  return {barH, gx, gy, gw, gh, cw, ch, sunBox, cardPea, cardNut};
}

let lastTs = performance.now();
function tick(now) {
  const dt = Math.min(0.1, (now - lastTs) / 1000);
  lastTs = now;
  if (!state.won && !state.breached) {
    state.elapsed += dt;
    if (state.elapsed >= state.nextSunAt) {
      state.nextSunAt += 9.0;
      if (state.suns.filter(s => s.alive).length < 3) {
        const sx = 0.25 + ((state.suns.length * 0.23) % 0.55);
        state.suns.push({id: state.suns.length + 1, x: sx, y: 0.16, vy: 0.014, alive: true});
      }
    }
    for (const s of state.suns) {
      if (!s.alive) continue;
      s.y += s.vy * dt;
      if (s.y > 0.88) s.y = 0.18;
    }
    for (const p of state.plants) {
      if (p.kind === "pea") {
        p.cd -= dt;
        const hasZ = state.zombies.some(z => z.alive && z.lane === p.lane);
        if (hasZ && p.cd <= 0) {
          p.cd = 1.1;
          state.peas.push({lane: p.lane, x: (p.col + 0.65) / COLS});
        }
      }
    }
    for (const pea of state.peas) {
      pea.x += 0.36 * dt;
      for (const z of state.zombies) {
        if (z.alive && z.lane === pea.lane && Math.abs(pea.x - z.x) < 0.045) {
          z.hp -= 1;
          pea.dead = true;
          if (z.hp <= 0) {
            z.alive = false;
            state.zombiesDefeated++;
            state.log.push("killed:Z" + z.id);
          }
          break;
        }
      }
    }
    state.peas = state.peas.filter(p => !p.dead && p.x < 1.05);
    for (const z of state.zombies) {
      if (!z.alive) continue;
      z.x -= z.speed * dt;
      if (z.x <= 0.02) state.breached = true;
    }
    if (state.zombiesDefeated >= state.zombies.length) state.won = true;
  }
  render();
  requestAnimationFrame(tick);
}

function render() {
  const L = layout();
  ctx.fillStyle = "#163018"; ctx.fillRect(0, 0, W, H);
  ctx.fillStyle = "#2b1d12"; ctx.fillRect(0, 0, W, L.barH);

  rrect(L.sunBox.x, L.sunBox.y, L.sunBox.w, L.sunBox.h, 12);
  ctx.fillStyle = "#451a03"; ctx.fill(); ctx.strokeStyle = "#f59e0b"; ctx.lineWidth = 2.5; ctx.stroke();
  ctx.fillStyle = "#fde047"; ctx.font = "700 28px sans-serif"; ctx.textAlign = "center"; ctx.textBaseline = "middle";
  ctx.fillText("SUN " + state.sun, L.sunBox.x + L.sunBox.w / 2, L.sunBox.y + L.sunBox.h / 2);

  const canPea = state.sun >= 100;
  rrect(L.cardPea.x, L.cardPea.y, L.cardPea.w, L.cardPea.h, 12);
  ctx.fillStyle = state.selectedCard === "pea" ? "#15803d" : (canPea ? "#14532d" : "#374151"); ctx.fill();
  ctx.strokeStyle = state.selectedCard === "pea" ? "#86efac" : (canPea ? "#22c55e" : "#6b7280");
  ctx.lineWidth = state.selectedCard === "pea" ? 4 : 2; ctx.stroke();
  ctx.fillStyle = "#fff"; ctx.font = "700 18px sans-serif";
  ctx.fillText("Peashooter (100)", L.cardPea.x + L.cardPea.w / 2, L.cardPea.y + 26);
  ctx.fillStyle = "#bbf7d0"; ctx.font = "600 13px sans-serif";
  ctx.fillText(state.selectedCard === "pea" ? "SELECTED - Click Lane" : "Shoots Peas", L.cardPea.x + L.cardPea.w / 2, L.cardPea.y + 52);

  rrect(L.cardNut.x, L.cardNut.y, L.cardNut.w, L.cardNut.h, 12);
  ctx.fillStyle = state.selectedCard === "nut" ? "#92400e" : "#451a03"; ctx.fill();
  ctx.strokeStyle = "#d97706"; ctx.lineWidth = 2; ctx.stroke();
  ctx.fillStyle = "#fef3c7"; ctx.font = "700 17px sans-serif";
  ctx.fillText("Wall-Nut (50)", L.cardNut.x + L.cardNut.w / 2, L.cardNut.y + 26);
  ctx.font = "600 13px sans-serif";
  ctx.fillText("Shield Only", L.cardNut.x + L.cardNut.w / 2, L.cardNut.y + 52);

  ctx.fillStyle = state.won ? "#86efac" : "#f8fafc";
  ctx.font = "700 20px sans-serif"; ctx.textAlign = "right";
  const banner = state.won ? "VICTORY! All Zombies Defeated" : (state.breached ? "BREACHED" : ("Zombies: " + state.zombiesDefeated + "/2  |  Suns: " + state.sunsCollected));
  ctx.fillText(banner, L.gx + L.gw, 55);

  for (let r = 0; r < LANES; r++) {
    for (let c = 0; c < COLS; c++) {
      const x = L.gx + c * L.cw, y = L.gy + r * L.ch;
      ctx.fillStyle = (r + c) % 2 === 0 ? "#4d7c0f" : "#65a30d";
      ctx.fillRect(x, y, L.cw, L.ch);
      ctx.strokeStyle = "rgba(255,255,255,0.22)"; ctx.lineWidth = 1.5; ctx.strokeRect(x, y, L.cw, L.ch);
      if (c === 0) {
        ctx.fillStyle = "rgba(255,255,255,0.85)"; ctx.font = "700 15px sans-serif"; ctx.textAlign = "left";
        ctx.fillText("Lane " + (r + 1), x + 10, y + 22);
      }
    }
  }

  for (const p of state.plants) {
    const cx = L.gx + (p.col + 0.5) * L.cw, cy = L.gy + (p.lane + 0.5) * L.ch;
    ctx.beginPath(); ctx.arc(cx, cy, 34, 0, Math.PI * 2);
    ctx.fillStyle = p.kind === "pea" ? "#22c55e" : "#b45309"; ctx.fill();
    ctx.strokeStyle = "#ffffff"; ctx.lineWidth = 3; ctx.stroke();
    ctx.fillStyle = "#052e16"; ctx.font = "700 15px sans-serif"; ctx.textAlign = "center";
    ctx.fillText(p.kind === "pea" ? "PEA" : "NUT", cx, cy);
  }

  for (const pea of state.peas) {
    const px = L.gx + pea.x * L.gw, py = L.gy + (pea.lane + 0.5) * L.ch;
    ctx.beginPath(); ctx.arc(px, py, 10, 0, Math.PI * 2);
    ctx.fillStyle = "#a3e635"; ctx.fill(); ctx.strokeStyle = "#14532d"; ctx.lineWidth = 2; ctx.stroke();
  }

  for (const z of state.zombies) {
    if (!z.alive) continue;
    const zx = L.gx + z.x * L.gw, zy = L.gy + (z.lane + 0.5) * L.ch;
    rrect(zx - 32, zy - 44, 64, 88, 12);
    ctx.fillStyle = "#7f1d1d"; ctx.fill(); ctx.strokeStyle = "#fca5a5"; ctx.lineWidth = 3; ctx.stroke();
    ctx.fillStyle = "#fff"; ctx.font = "700 15px sans-serif"; ctx.textAlign = "center";
    ctx.fillText("ZOMBIE", zx, zy - 10);
    ctx.fillStyle = "#fde047"; ctx.font = "700 14px monospace";
    ctx.fillText("HP " + z.hp + "/" + z.maxHp, zx, zy + 18);
  }

  for (const s of state.suns) {
    if (!s.alive) continue;
    const sx = s.x * W, sy = s.y * H;
    ctx.beginPath(); ctx.arc(sx, sy, 34, 0, Math.PI * 2);
    ctx.fillStyle = "#facc15"; ctx.fill();
    ctx.strokeStyle = "#ea580c"; ctx.lineWidth = 4; ctx.stroke();
    ctx.fillStyle = "#7c2d12"; ctx.font = "700 16px sans-serif"; ctx.textAlign = "center";
    ctx.fillText("+50", sx, sy);
  }
}

function emitState() {
  postState({
    sun: state.sun,
    selectedCard: state.selectedCard,
    sunsCollected: state.sunsCollected,
    plantsPlaced: state.plantsPlaced,
    plants: state.plants.map(p => ({lane: p.lane + 1, col: p.col + 1, kind: p.kind})),
    zombiesDefeated: state.zombiesDefeated,
    won: state.won,
    breached: state.breached,
    zombies: state.zombies.map(z => ({id: z.id, lane: z.lane + 1, hp: z.hp, alive: z.alive, x: +z.x.toFixed(2)})),
    log: state.log.slice(-20),
  });
}

cv.addEventListener("mousedown", (ev) => {
  const x = ev.clientX, y = ev.clientY;
  const L = layout();
  for (const s of state.suns) {
    if (!s.alive) continue;
    if (Math.hypot(x - s.x * W, y - s.y * H) <= 46) {
      s.alive = false;
      state.sun += 50;
      state.sunsCollected++;
      state.log.push("sun:+50(total=" + state.sun + ")");
      emitState();
      return;
    }
  }
  if (inRect(x, y, L.cardPea) && state.sun >= 100) {
    state.selectedCard = "pea";
    state.log.push("select:pea");
    emitState();
    return;
  }
  if (inRect(x, y, L.cardNut) && state.sun >= 50) {
    state.selectedCard = "nut";
    state.log.push("select:nut");
    emitState();
    return;
  }
  if (state.selectedCard && x >= L.gx && x <= L.gx + L.gw && y >= L.gy && y <= L.gy + L.gh) {
    const col = Math.min(COLS - 1, Math.floor((x - L.gx) / L.cw));
    const lane = Math.min(LANES - 1, Math.floor((y - L.gy) / L.ch));
    const cost = state.selectedCard === "pea" ? 100 : 50;
    const occupied = state.plants.some(p => p.lane === lane && p.col === col);
    if (!occupied && state.sun >= cost) {
      state.sun -= cost;
      state.plants.push({lane, col, kind: state.selectedCard, hp: 5, cd: 0.2});
      state.plantsPlaced++;
      state.log.push("plant:" + state.selectedCard + "@L" + (lane + 1) + "C" + (col + 1));
      state.selectedCard = null;
      emitState();
      return;
    }
  }
});

requestAnimationFrame(tick);
""",
)


# ---------------------------------------------------------------------------
# G4: Deterministic 2-Layer Mahjong Solitaire (Graphic Matching + Occlusion Rules)
# 24 tiles = 12 pairs: Layer 0 is 4 rows x 5 cols (20 tiles); Layer 1 is 2x2 center stack (4 tiles).
# A tile is FREE iff no Layer-1 tile sits above it AND either its left or right neighbor is empty.
# Guaranteed >= 4 playable free pairs immediately at start + sandwiched decoy pairs in middle.
# ---------------------------------------------------------------------------
G4_HTML = _wrap(
    "G4_mahjong_tile_match",
    "VisualGames G4 Mahjong Match",
    "#26334d",
    r"""
// Tile face definitions: [code, bigGlyph, subLabel, color]
const FACES = {
  "DONG": ["東", "E", "#1e3a8a"],
  "ZHONG": ["中", "R", "#dc2626"],
  "FA": ["發", "G", "#15803d"],
  "BAI": ["白", "W", "#334155"],
  "W1": ["一萬", "1W", "#b91c1c"],
  "W2": ["二萬", "2W", "#b91c1c"],
  "W3": ["三萬", "3W", "#b91c1c"],
  "W8": ["八萬", "8W", "#991b1b"],
  "S2": ["二條", "2B", "#166534"],
  "S6": ["六條", "6B", "#166534"],
  "T4": ["四筒", "4C", "#1d4ed8"],
  "T9": ["九筒", "9C", "#7c2d12"],
};

// Fixed 24-tile (12-pair) layout:
// Layer 0 (z=0): rows 0..3, cols 0..4 (col 0 and col 4 are free outer edges!)
// Layer 1 (z=1): 2x2 stack at rows 1..2, cols 1..2 (all 4 Layer-1 tiles are free!)
// Immediately playable free pairs at start:
//   1. DONG: (z=1,r=1,c=1) & (z=1,r=2,c=2)  [top layer]
//   2. ZHONG: (z=0,r=0,c=0) & (z=0,r=0,c=4) [row 0 left & right edges]
//   3. FA: (z=0,r=1,c=0) & (z=0,r=3,c=4)    [left & right edges]
//   4. W2: (z=0,r=2,c=0) & (z=0,r=2,c=4)    [row 2 left & right edges]
//   5. T4: (z=0,r=3,c=0) & (z=0,r=1,c=4)    [left & right edges]
// Sandwiched/blocked decoy pairs in middle (cannot be clicked until edges/top clear):
//   W1 at (0,1)&(0,3), W3 at (0,2)&(3,2), S2 at (3,1)&(3,3), etc.
const INIT_TILES = [
  // Layer 0, Row 0
  {id: 1, z: 0, r: 0, c: 0, face: "ZHONG"},
  {id: 2, z: 0, r: 0, c: 1, face: "W1"},
  {id: 3, z: 0, r: 0, c: 2, face: "W3"},
  {id: 4, z: 0, r: 0, c: 3, face: "W1"},
  {id: 5, z: 0, r: 0, c: 4, face: "ZHONG"},
  // Layer 0, Row 1
  {id: 6, z: 0, r: 1, c: 0, face: "FA"},
  {id: 7, z: 0, r: 1, c: 1, face: "S6"},
  {id: 8, z: 0, r: 1, c: 2, face: "W8"},
  {id: 9, z: 0, r: 1, c: 3, face: "BAI"},
  {id: 10, z: 0, r: 1, c: 4, face: "T4"},
  // Layer 0, Row 2
  {id: 11, z: 0, r: 2, c: 0, face: "W2"},
  {id: 12, z: 0, r: 2, c: 1, face: "T9"},
  {id: 13, z: 0, r: 2, c: 2, face: "S6"},
  {id: 14, z: 0, r: 2, c: 3, face: "T9"},
  {id: 15, z: 0, r: 2, c: 4, face: "W2"},
  // Layer 0, Row 3
  {id: 16, z: 0, r: 3, c: 0, face: "T4"},
  {id: 17, z: 0, r: 3, c: 1, face: "S2"},
  {id: 18, z: 0, r: 3, c: 2, face: "W3"},
  {id: 19, z: 0, r: 3, c: 3, face: "S2"},
  {id: 20, z: 0, r: 3, c: 4, face: "FA"},
  // Layer 1 (elevated 2x2 center stack covering (1,1),(1,2),(2,1),(2,2))
  {id: 21, z: 1, r: 1, c: 1, face: "DONG"},
  {id: 22, z: 1, r: 1, c: 2, face: "BAI"},
  {id: 23, z: 1, r: 2, c: 1, face: "W8"},
  {id: 24, z: 1, r: 2, c: 2, face: "DONG"},
];

const state = {
  tiles: INIT_TILES.map(t => ({...t, alive: true})),
  selectedId: null,
  pairsCleared: 0,
  blockedClicks: 0,
  mismatchClicks: 0,
  clearedFaces: [],
  flashBlockedId: null,
  flashUntil: 0,
};

function isFree(tile) {
  if (!tile.alive) return false;
  // Covered from above by a live z+1 tile at same (r, c)
  if (tile.z === 0 && state.tiles.some(o => o.alive && o.z === 1 && o.r === tile.r && o.c === tile.c)) {
    return false;
  }
  const leftBlocked = state.tiles.some(o => o.alive && o.z === tile.z && o.r === tile.r && o.c === tile.c - 1);
  const rightBlocked = state.tiles.some(o => o.alive && o.z === tile.z && o.r === tile.r && o.c === tile.c + 1);
  return !(leftBlocked && rightBlocked);
}

function countPlayablePairs() {
  const free = state.tiles.filter(isFree);
  const byFace = {};
  for (const t of free) byFace[t.face] = (byFace[t.face] || 0) + 1;
  let pairs = 0;
  for (const k in byFace) pairs += Math.floor(byFace[k] / 2);
  return pairs;
}

function tileRect(t) {
  const tw = 112, th = 132, gapX = 8, gapY = 10;
  const bw = 5 * tw + 4 * gapX;
  const bh = 4 * th + 3 * gapY;
  const ox = Math.floor((W - bw) / 2);
  const oy = Math.floor(105 + (H - 105 - bh) / 2);
  const lift = t.z * 14;
  return {
    x: ox + t.c * (tw + gapX) - lift,
    y: oy + t.r * (th + gapY) - lift,
    w: tw,
    h: th,
  };
}

function render() {
  ctx.fillStyle = "#26334d";
  ctx.fillRect(0, 0, W, H);

  // Header
  ctx.fillStyle = "#182235";
  ctx.fillRect(0, 0, W, 86);
  ctx.fillStyle = "#f8fafc";
  ctx.font = "700 26px sans-serif";
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText("Mahjong Match (Clear 3+ Free Pairs)", 60, 43);

  const remTiles = state.tiles.filter(t => t.alive).length;
  const remMoves = countPlayablePairs();
  ctx.textAlign = "right";
  ctx.fillStyle = "#93c5fd";
  ctx.font = "700 20px monospace";
  ctx.fillText("Cleared: " + state.pairsCleared + "  |  Moves: " + remMoves + "  |  Tiles: " + remTiles, W - 60, 43);

  const now = performance.now();
  // Draw Layer 0 first, then Layer 1
  for (const z of [0, 1]) {
    for (const t of state.tiles) {
      if (!t.alive || t.z !== z) continue;
      const rc = tileRect(t);
      const selected = state.selectedId === t.id;
      const blockedFlash = state.flashBlockedId === t.id && now < state.flashUntil;
      const [glyph, _sub, color] = FACES[t.face];

      // 3D drop shadow / tile thickness
      rrect(rc.x + 8, rc.y + 10, rc.w, rc.h, 12);
      ctx.fillStyle = z === 1 ? "rgba(0,0,0,0.48)" : "rgba(0,0,0,0.32)";
      ctx.fill();
      rrect(rc.x + 4, rc.y + 6, rc.w, rc.h, 12);
      ctx.fillStyle = z === 1 ? "#cbd5e1" : "#94a3b8";
      ctx.fill();

      // Tile body
      rrect(rc.x, rc.y, rc.w, rc.h, 12);
      ctx.fillStyle = selected ? "#dbeafe" : (blockedFlash ? "#fee2e2" : (z === 1 ? "#fffbeb" : "#f8fafc"));
      ctx.fill();
      ctx.strokeStyle = selected ? "#2563eb" : (blockedFlash ? "#ef4444" : (z === 1 ? "#f59e0b" : "#cbd5e1"));
      ctx.lineWidth = selected ? 5 : (z === 1 ? 3 : 2);
      ctx.stroke();

      // Center glyph
      ctx.fillStyle = color;
      ctx.font = glyph.length === 1 ? "800 54px sans-serif" : "800 36px sans-serif";
      ctx.textAlign = "center";
      ctx.textBaseline = "middle";
      ctx.fillText(glyph, rc.x + rc.w / 2, rc.y + rc.h / 2);

      // Subtle layer badge on elevated tiles
      if (z === 1) {
        ctx.fillStyle = "#b45309";
        ctx.font = "700 11px monospace";
        ctx.textAlign = "right";
        ctx.fillText("TOP", rc.x + rc.w - 10, rc.y + 16);
      }
    }
  }
}

function emitState() {
  postState({
    pairsCleared: state.pairsCleared,
    blockedClicks: state.blockedClicks,
    mismatchClicks: state.mismatchClicks,
    remainingMoves: countPlayablePairs(),
    remainingTiles: state.tiles.filter(t => t.alive).length,
    clearedFaces: state.clearedFaces,
    selectedId: state.selectedId,
  });
}

cv.addEventListener("mousedown", (ev) => {
  const x = ev.clientX, y = ev.clientY;
  // Hit-test Layer 1 before Layer 0
  let hit = null;
  for (const z of [1, 0]) {
    for (const t of state.tiles) {
      if (!t.alive || t.z !== z) continue;
      if (inRect(x, y, tileRect(t))) {
        hit = t;
        break;
      }
    }
    if (hit) break;
  }
  if (!hit) return;

  if (!isFree(hit)) {
    state.blockedClicks++;
    state.flashBlockedId = hit.id;
    state.flashUntil = performance.now() + 450;
    render();
    emitState();
    return;
  }

  if (state.selectedId === null) {
    state.selectedId = hit.id;
  } else if (state.selectedId === hit.id) {
    state.selectedId = null;
  } else {
    const prev = state.tiles.find(t => t.id === state.selectedId && t.alive);
    if (prev && prev.face === hit.face) {
      prev.alive = false;
      hit.alive = false;
      state.selectedId = null;
      state.pairsCleared++;
      state.clearedFaces.push(hit.face);
    } else {
      state.mismatchClicks++;
      state.selectedId = hit.id;
    }
  }
  render();
  emitState();
});
""",
)


# ---------------------------------------------------------------------------
# G5: 14-Step Sequential Moving Target Relay
# Explicitly forces >= 14 sequential vision-action frames so any run MUST cross
# KVMem --kvmem-budget 8192 (256 blocks) and DIVE_VISION_WINDOW_MAX compaction.
# ---------------------------------------------------------------------------
G5_HTML = _wrap(
    "G5_target_relay_14",
    "VisualGames G5 Target Relay 14",
    "#0f172a",
    r"""
const TOTAL_TARGETS = 14;
// Deterministic 14-waypoint relay with gentle motion (~10 px/s) to test both
// long-horizon multi-frame KV scaling (>=14 frames) and reanchor_point tracking.
const WAYPOINTS = [
  [0.22, 0.30,  0.008,  0.004],
  [0.76, 0.34, -0.007,  0.005],
  [0.48, 0.72,  0.006, -0.006],
  [0.24, 0.68,  0.008, -0.004],
  [0.78, 0.66, -0.008, -0.005],
  [0.52, 0.28, -0.006,  0.006],
  [0.30, 0.48,  0.007,  0.005],
  [0.70, 0.48, -0.007, -0.004],
  [0.42, 0.76,  0.006, -0.005],
  [0.64, 0.28, -0.007,  0.005],
  [0.20, 0.56,  0.008, -0.003],
  [0.80, 0.52, -0.008,  0.004],
  [0.50, 0.50,  0.006,  0.005],
  [0.36, 0.32,  0.007,  0.004],
];

const DECOYS = [
  [0.15, 0.80],
  [0.85, 0.24],
  [0.85, 0.80],
];

const state = {
  hits: 0,
  misses: 0,
  completed: false,
  target: {idx: 1, x: WAYPOINTS[0][0], y: WAYPOINTS[0][1], vx: WAYPOINTS[0][2], vy: WAYPOINTS[0][3]},
  log: [],
};

let lastTs = performance.now();
function tick(now) {
  const dt = Math.min(0.1, (now - lastTs) / 1000);
  lastTs = now;
  if (!state.completed) {
    const t = state.target;
    t.x += t.vx * dt;
    t.y += t.vy * dt;
    if (t.x < 0.10 || t.x > 0.90) t.vx = -t.vx;
    if (t.y < 0.22 || t.y > 0.86) t.vy = -t.vy;
  }
  render();
  requestAnimationFrame(tick);
}

function render() {
  ctx.fillStyle = "#0f172a";
  ctx.fillRect(0, 0, W, H);

  // Header
  ctx.fillStyle = "#1e293b";
  ctx.fillRect(0, 0, W, 88);
  ctx.fillStyle = "#f8fafc";
  ctx.font = "700 25px sans-serif";
  ctx.textAlign = "left";
  ctx.textBaseline = "middle";
  ctx.fillText("Target Relay 14 (Click Active Orange Target #1 .. #14)", 48, 44);

  ctx.textAlign = "right";
  ctx.fillStyle = state.completed ? "#4ade80" : "#fbbf24";
  ctx.font = "700 22px monospace";
  const badge = state.completed
    ? "RELAY COMPLETE 14/14"
    : ("Progress: " + state.hits + "/14  |  Active: #" + state.target.idx);
  ctx.fillText(badge, W - 48, 44);

  // Faint arena grid
  ctx.strokeStyle = "rgba(148,163,184,0.12)";
  ctx.lineWidth = 1;
  for (let gx = 100; gx < W; gx += 120) {
    ctx.beginPath(); ctx.moveTo(gx, 96); ctx.lineTo(gx, H); ctx.stroke();
  }
  for (let gy = 140; gy < H; gy += 120) {
    ctx.beginPath(); ctx.moveTo(0, gy); ctx.lineTo(W, gy); ctx.stroke();
  }

  // Static gray decoys
  for (const [dx, dy] of DECOYS) {
    const cx = dx * W, cy = dy * H;
    ctx.beginPath(); ctx.arc(cx, cy, 30, 0, Math.PI * 2);
    ctx.fillStyle = "#334155"; ctx.fill();
    ctx.strokeStyle = "#64748b"; ctx.lineWidth = 3; ctx.stroke();
    ctx.fillStyle = "#94a3b8"; ctx.font = "700 20px sans-serif"; ctx.textAlign = "center";
    ctx.fillText("X", cx, cy);
  }

  // Active target
  if (!state.completed) {
    const cx = state.target.x * W, cy = state.target.y * H;
    ctx.beginPath(); ctx.arc(cx, cy, 38, 0, Math.PI * 2);
    ctx.fillStyle = "#f59e0b"; ctx.fill();
    ctx.strokeStyle = "#fef08a"; ctx.lineWidth = 4.5; ctx.stroke();
    ctx.fillStyle = "#451a03";
    ctx.font = "800 24px monospace";
    ctx.textAlign = "center"; ctx.textBaseline = "middle";
    ctx.fillText("#" + state.target.idx, cx, cy);
  } else {
    ctx.fillStyle = "#4ade80";
    ctx.font = "800 44px sans-serif";
    ctx.textAlign = "center"; ctx.textBaseline = "middle";
    ctx.fillText("ALL 14 TARGETS CLEARED!", W / 2, H / 2);
  }
}

function emitState() {
  postState({
    hits: state.hits,
    misses: state.misses,
    completed: state.completed,
    activeIdx: state.completed ? null : state.target.idx,
    log: state.log.slice(-20),
  });
}

cv.addEventListener("mousedown", (ev) => {
  if (state.completed) return;
  const cx = state.target.x * W, cy = state.target.y * H;
  if (Math.hypot(ev.clientX - cx, ev.clientY - cy) <= 46) {
    state.hits++;
    state.log.push("hit:#" + state.target.idx);
    if (state.hits >= TOTAL_TARGETS) {
      state.completed = true;
    } else {
      const wp = WAYPOINTS[state.hits];
      state.target = {idx: state.hits + 1, x: wp[0], y: wp[1], vx: wp[2], vy: wp[3]};
    }
  } else {
    state.misses++;
    state.log.push("miss@" + Math.round(ev.clientX) + "," + Math.round(ev.clientY));
  }
  render();
  emitState();
});

requestAnimationFrame(tick);
""",
)


APP_HTML: dict[str, str] = {
    "G1_minesweeper_8x8": G1_HTML,
    "G2_2048_keyboard_loop": G2_HTML,
    "G3_sungarden_td_moving": G3_HTML,
    "G4_mahjong_tile_match": G4_HTML,
    "G5_target_relay_14": G5_HTML,
}

FIREFOX_USER_JS = """\
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("datareporting.policy.firstRunURL", "");
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("browser.tabs.warnOnClose", false);
user_pref("browser.sessionstore.resume_from_crash", false);
"""


class VisualGamesServer:
    """Loopback HTTP server serving pure-<canvas> games and collecting state snapshots."""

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
        prof = snap_common / f"kvdive-vgame-{profile_name}"
    else:
        prof = Path("/tmp") / f"kvdive-vgame-{profile_name}"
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
