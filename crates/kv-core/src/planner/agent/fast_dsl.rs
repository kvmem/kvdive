//! Streaming line-by-line Action DSL Fast-Lane (`DIVE_FAST_DSL=auto|force`).
//!
//! Designed for pure-visual / `<canvas>` / WebGL / real-time interactive GUI tasks where
//! standard OpenAI JSON tool calling adds ~4.5K schema tokens + 45–130 decode tokens per step
//! and blocks execution until the full JSON closes.
//!
//! Key guarantees:
//! - **7–10x fewer output tokens**: `click 420 310` (~6 tok) / `drag 420 310 210 180` (~10 tok).
//! - **True streaming pipelining**: each line executes via `tokio::join!` the exact millisecond
//!   its newline `\n` arrives over SSE while subsequent tokens are still decoding.
//! - **Full safety & grounding parity**: every mutating action checks `SecurityPolicy`,
//!   `TurnTelemetry::gate_action` (barge-in / takeover), destructive shortcut guards,
//!   self-window isolation, post-action `PointerOverlay` (red crosshair + emerald drag/stroke
//!   trajectory), and background 640px motion-frame capture.
//! - **Zero-risk fallback**: Office/file/UIA tasks skip Fast-DSL in <1ms; any task inside
//!   Fast-DSL can emit `escalate "reason"` (or auto-escalate on stall/parse error) to hand off
//!   seamlessly to full structured `AgentSession` in the exact same turn.

use super::classify_visual_canvas_snap;
use super::guardrails::spoken_requests_destructive_or_outbound;
use super::motion_buffer::{
    observe_window_motion_duration, thumb_from_gray, MotionBufferConfig, MotionRingBuffer,
};
use super::reanchor::{frame_visual_diff_mad, LastVisualFrame, REANCHOR_WORK_WIDTH};
use super::visual_annotate::{capture_and_process_window_with_som, PointerOverlay};
use crate::planner::loop_engine::{PrewarmedScreen, PrewarmedVisual};
use crate::policy::SecurityPolicy;
use crate::runtime::engine::TurnTelemetry;
use crate::types::{
    DesktopBackend, EngineConfig, FastDslMode, HaloStyle, HaloTarget, MouseButton,
    SystemAudioProvider, UiaTreeSnapshot, WindowAction, WindowInfo,
};
use kv_client::{KvMemClient, ServerCapabilities};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Maximum 4 stop sequences (OpenAI API / KVMem hard limit is 4 strings) to halt
/// Fast-DSL decoding the instant the model tries to append comments, fences, or prose.
pub const FAST_DSL_STOP_SEQUENCES: [&str; 4] = ["\n\n", "\n#", "\n```", "\nNote:"];

/// Optional GBNF grammar for llama.cpp-compatible servers that support grammar-constrained
/// decoding (`DIVE_FAST_DSL_GRAMMAR=1`), guaranteeing 100% syntactically valid single/combo
/// Action DSL lines with zero wasted prose tokens.
pub const FAST_DSL_GBNF_GRAMMAR: &str = r#"root ::= line ("\n" line){0,2}
line ::= click | dclick | rclick | hover | drag | stroke | type | key | scroll | wait | highlight | escalate | done
click ::= "click " num " " num
dclick ::= "dclick " num " " num
rclick ::= "rclick " num " " num
hover ::= "hover " num " " num
drag ::= "drag " num " " num " " num " " num
stroke ::= "stroke " num " " num " " num " " num (" " num " " num){0,8}
type ::= "type " qstr
key ::= "key " keytok
scroll ::= "scroll " (num " " num " ")? snum
wait ::= "wait " num
highlight ::= "highlight " num " " num " " num " " num " " qstr
escalate ::= "escalate " qstr
done ::= "done " qstr
num ::= [0-9]{1,4}
snum ::= "-"? [0-9]{1,2}
keytok ::= [a-zA-Z0-9+_]+
qstr ::= "\"" [^"\n\\]{0,160} "\""
"#;

/// Compact immutable system prompt (~520 tokens, zero JSON tool schema) dedicated to the
/// `dive-dsl` KV lane. Kept byte-for-byte identical across steps for 95%+ KV prefix hit.
pub const FAST_DSL_SYSTEM_PROMPT: &str = r#"You are KV-Dive Fast-DSL, a real-time visual desktop executor.
Output ONLY raw executable plain-text DSL command lines — NO prose, NO comments (`#`), NO markdown code fences, NO JSON, NO XML tags.
All (X, Y) coordinates are normalized 0..1000 relative to the focused window, read strictly from the 100..900 dashed border rulers of the LATEST screenshot (red dashed lines = 500,500; NEVER raw JPEG pixels).
After pointer actions, the updated screenshot marks where your last action landed (red crosshair = click/end, green ring + dashed line = drag/stroke start -> end). If offset, correct coordinates immediately.

Commands (one per line):
  click X Y                    left click at (X, Y)
  dclick X Y                   double-click at (X, Y)
  rclick X Y                   right-click at (X, Y) to open a context menu
  hover X Y                    move pointer to (X, Y)
  drag X1 Y1 X2 Y2             smooth left-drag from (X1, Y1) to (X2, Y2)
  stroke X1 Y1 X2 Y2 [X3 Y3..] continuous smooth freehand stroke (use 3-6 concise waypoints, never long coordinate lists)
  type "text"                  type or paste text into the focused element
  key COMBO                    press key or chord (e.g. enter, escape, backspace, 1, ctrl+z, ctrl+a)
  scroll X Y DY                scroll at (X, Y) (DY < 0 = up, DY > 0 = down; or `scroll DY`)
  wait MS                      wait 300..2500 ms and capture intermediate motion frames (ONLY when mid-animation with no action possible yet)
  highlight X1 Y1 X2 Y2 "txt"  zero-click visual highlight box on screen (read-only pointing)
  escalate "reason"            hand off immediately to full desktop agent (for local files, Office docs, DOM/UIA controls, zoom, or multi-app tasks)
  done "concise summary"       finish task and reply concisely in the user's language

Rules:
- Fast closed loop: emit ONE action line (or a tight combo like `click X Y` + `type "..."` + `key enter`), then STOP immediately so you see the updated screenshot.
- NEVER emit explanations, plans, or `#` notes — every line MUST be a valid DSL command.
- Before emitting `done "..."`, visually verify EVERY requested item (including status dropdowns, toggles, right-click menu selections, and final Save/Submit/Apply buttons) is visibly completed on the latest screenshot.
- Ignore non-blocking corner browser popups/bubbles; only dismiss an overlay if it physically blocks your click target.
- Never call `wait` when you can already click, drag, draw, or press a key right now.
- If a right-click menu, fine slider, dense grid, or multi-app flow stalls after 2 tries, emit `escalate "reason"` so full zoom/UIA tools finish cleanly.
- Safety: never permanently delete files, enter passwords/credentials, or perform payments/transfers; emit `done "安全限制，未执行操作。"` if asked."#;

/// Parsed single line of the streaming Action DSL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DslAction {
    Click(i32, i32),
    DoubleClick(i32, i32),
    RightClick(i32, i32),
    Hover(i32, i32),
    Drag(i32, i32, i32, i32),
    Stroke(Vec<[i32; 2]>),
    TypeText(String),
    Key(String),
    Scroll {
        point: Option<(i32, i32)>,
        delta: i32,
    },
    Wait(u64),
    Highlight {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        label: String,
    },
    Say(String),
    Escalate(String),
    Done(String),
}

impl DslAction {
    pub(crate) fn verb(&self) -> &'static str {
        match self {
            Self::Click(..) => "click",
            Self::DoubleClick(..) => "dclick",
            Self::RightClick(..) => "rclick",
            Self::Hover(..) => "hover",
            Self::Drag(..) => "drag",
            Self::Stroke(..) => "stroke",
            Self::TypeText(..) => "type",
            Self::Key(..) => "key",
            Self::Scroll { .. } => "scroll",
            Self::Wait(..) => "wait",
            Self::Highlight { .. } => "highlight",
            Self::Say(..) => "say",
            Self::Escalate(..) => "escalate",
            Self::Done(..) => "done",
        }
    }

    pub(crate) fn is_mutating(&self) -> bool {
        matches!(
            self,
            Self::Click(..)
                | Self::DoubleClick(..)
                | Self::RightClick(..)
                | Self::Drag(..)
                | Self::Stroke(..)
                | Self::TypeText(..)
                | Self::Key(..)
                | Self::Scroll { .. }
        )
    }

    pub(crate) fn to_pointer_overlay(&self) -> Option<PointerOverlay> {
        match self {
            Self::Click(x, y)
            | Self::DoubleClick(x, y)
            | Self::RightClick(x, y)
            | Self::Hover(x, y) => Some(PointerOverlay::Point(*x, *y)),
            Self::Drag(x1, y1, x2, y2) => Some(PointerOverlay::Drag {
                x1: *x1,
                y1: *y1,
                x2: *x2,
                y2: *y2,
            }),
            Self::Stroke(pts) if pts.len() >= 2 => {
                let first = pts[0];
                let last = *pts.last().unwrap();
                Some(PointerOverlay::PathEndpoints(vec![(
                    (first[0], first[1]),
                    (last[0], last[1]),
                )]))
            }
            _ => None,
        }
    }
}

/// Tolerant incremental line-by-line parser for streaming SSE text deltas.
#[derive(Default)]
pub(crate) struct StreamingDslParser {
    buf: String,
    pub(crate) unparsed_lines: usize,
}

impl StreamingDslParser {
    /// Feed an incremental SSE text chunk and immediately yield any complete commands
    /// terminated by `\n`.
    pub(crate) fn feed(&mut self, chunk: &str) -> Vec<DslAction> {
        self.buf.push_str(chunk);
        let mut out = Vec::new();
        while let Some(nl) = self.buf.find('\n') {
            let line = self.buf[..nl].to_string();
            self.buf.drain(..=nl);
            if let Some(act) = self.parse_single_line(&line) {
                out.push(act);
            }
        }
        out
    }

    /// Flush any remaining trailing line once the SSE stream finishes.
    pub(crate) fn flush(&mut self) -> Vec<DslAction> {
        let mut out = Vec::new();
        let rem = std::mem::take(&mut self.buf);
        if !rem.trim().is_empty() {
            if let Some(act) = self.parse_single_line(&rem) {
                out.push(act);
            }
        }
        out
    }

    fn parse_single_line(&mut self, raw: &str) -> Option<DslAction> {
        let mut s = raw.trim();
        if s.is_empty() || s.starts_with("```") || s.starts_with('#') || s.starts_with("//") {
            return None;
        }
        // Tolerate occasional bullet or numbered-list slips from local models.
        if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")) {
            s = rest.trim();
        } else if let Some(dot) = s.find(". ") {
            if dot <= 2 && s[..dot].chars().all(|c| c.is_ascii_digit()) {
                s = s[dot + 2..].trim();
            }
        }
        // Strip inline backticks wrapping a single command.
        if s.starts_with('`') && s.ends_with('`') && s.len() >= 2 {
            s = s[1..s.len() - 1].trim();
        }
        if s.is_empty() || s.starts_with('#') {
            return None;
        }

        // Split verb at whitespace or '(' so both `click 420 310` and `click(420, 310)` parse.
        let split_at = s
            .find(|c: char| c.is_whitespace() || c == '(')
            .unwrap_or(s.len());
        let verb = s[..split_at].to_ascii_lowercase();
        let rest = s[split_at..].trim();
        let rest_clean = rest
            .strip_prefix('(')
            .and_then(|r| r.strip_suffix(')'))
            .unwrap_or(rest)
            .trim();

        let parsed = match verb.as_str() {
            "click" | "tap" => {
                let nums = parse_int_tokens(rest_clean);
                (nums.len() >= 2)
                    .then(|| DslAction::Click(nums[0].clamp(0, 1000), nums[1].clamp(0, 1000)))
            }
            "dclick" | "double_click" | "doubleclick" => {
                let nums = parse_int_tokens(rest_clean);
                (nums.len() >= 2)
                    .then(|| DslAction::DoubleClick(nums[0].clamp(0, 1000), nums[1].clamp(0, 1000)))
            }
            "rclick" | "right_click" | "rightclick" => {
                let nums = parse_int_tokens(rest_clean);
                (nums.len() >= 2)
                    .then(|| DslAction::RightClick(nums[0].clamp(0, 1000), nums[1].clamp(0, 1000)))
            }
            "hover" | "move" => {
                let nums = parse_int_tokens(rest_clean);
                (nums.len() >= 2)
                    .then(|| DslAction::Hover(nums[0].clamp(0, 1000), nums[1].clamp(0, 1000)))
            }
            "drag" => {
                let nums = parse_int_tokens(rest_clean);
                (nums.len() >= 4).then(|| {
                    DslAction::Drag(
                        nums[0].clamp(0, 1000),
                        nums[1].clamp(0, 1000),
                        nums[2].clamp(0, 1000),
                        nums[3].clamp(0, 1000),
                    )
                })
            }
            "stroke" | "draw" => {
                let nums = parse_int_tokens(rest_clean);
                if nums.len() >= 4 {
                    let pairs = nums.len() / 2;
                    let pts: Vec<[i32; 2]> = (0..pairs.min(64))
                        .map(|i| [nums[2 * i].clamp(0, 1000), nums[2 * i + 1].clamp(0, 1000)])
                        .collect();
                    Some(DslAction::Stroke(pts))
                } else {
                    None
                }
            }
            "type" | "paste" => parse_string_arg(rest_clean)
                .filter(|t| !t.is_empty())
                .map(DslAction::TypeText),
            "key" | "press" | "hotkey" => parse_string_arg(rest_clean)
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
                .map(DslAction::Key),
            "scroll" => {
                let nums = parse_int_tokens(rest_clean);
                if nums.len() >= 3 {
                    Some(DslAction::Scroll {
                        point: Some((nums[0].clamp(0, 1000), nums[1].clamp(0, 1000))),
                        delta: nums[2].clamp(-30, 30),
                    })
                } else if nums.len() == 1 {
                    Some(DslAction::Scroll {
                        point: None,
                        delta: nums[0].clamp(-30, 30),
                    })
                } else {
                    None
                }
            }
            "wait" | "sleep" => {
                let nums = parse_int_tokens(rest_clean);
                let ms = nums.first().copied().unwrap_or(800).clamp(100, 2500) as u64;
                Some(DslAction::Wait(ms))
            }
            "highlight" | "circle" | "point" => {
                let nums = parse_int_tokens(rest_clean);
                let label = rest_clean
                    .find(['"', '\''])
                    .and_then(|idx| parse_string_arg(&rest_clean[idx..]))
                    .unwrap_or_else(|| "标记位置".into());
                if nums.len() >= 4 {
                    Some(DslAction::Highlight {
                        x1: nums[0].min(nums[2]).clamp(0, 1000),
                        y1: nums[1].min(nums[3]).clamp(0, 1000),
                        x2: nums[0].max(nums[2]).clamp(0, 1000),
                        y2: nums[1].max(nums[3]).clamp(0, 1000),
                        label,
                    })
                } else if nums.len() >= 2 {
                    let cx = nums[0].clamp(0, 1000);
                    let cy = nums[1].clamp(0, 1000);
                    Some(DslAction::Highlight {
                        x1: (cx - 35).max(0),
                        y1: (cy - 25).max(0),
                        x2: (cx + 35).min(1000),
                        y2: (cy + 25).min(1000),
                        label,
                    })
                } else {
                    None
                }
            }
            "say" => parse_string_arg(rest_clean)
                .filter(|t| !t.is_empty())
                .map(DslAction::Say),
            "escalate" => Some(DslAction::Escalate(
                parse_string_arg(rest_clean).unwrap_or_else(|| "needs structured agent".into()),
            )),
            "done" | "finish" => Some(DslAction::Done(
                parse_string_arg(rest_clean).unwrap_or_else(|| "已完成。".into()),
            )),
            "noop" => None,
            _ => {
                self.unparsed_lines += 1;
                None
            }
        };
        if parsed.is_none() && verb != "noop" {
            self.unparsed_lines += 1;
        }
        parsed
    }
}

fn parse_int_tokens(s: &str) -> Vec<i32> {
    let mut out = Vec::new();
    for tok in s.split(|c: char| c.is_whitespace() || matches!(c, ',' | '[' | ']' | '(' | ')')) {
        let t = tok.split_once('=').map(|(_, v)| v).unwrap_or(tok).trim();
        if t.is_empty() {
            continue;
        }
        // Stop at optional trailing keyword arguments (e.g. `left`, `right`, `ms`).
        if let Ok(n) = t.parse::<i32>() {
            out.push(n);
        } else if let Ok(f) = t.parse::<f64>() {
            if f.is_finite() {
                out.push(f.round() as i32);
            }
        }
    }
    out
}

fn parse_string_arg(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let quote = t.chars().next()?;
    if quote == '"' || quote == '\'' {
        let mut out = String::new();
        let mut escaped = false;
        let mut chars = t[quote.len_utf8()..].chars();
        for ch in chars.by_ref() {
            if escaped {
                match ch {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote {
                break;
            } else {
                out.push(ch);
            }
        }
        return Some(out);
    }
    Some(t.to_string())
}

/// Parse a compact key/chord string (`"ctrl+z"`, `"enter"`, `"shift+tab"`, `"1"`) into
/// `DesktopBackend::send_keys` chord format `(key, mods)`.
pub(crate) fn parse_dsl_key_chord(raw: &str) -> Option<(String, Vec<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let mut mods = Vec::new();
    for p in &parts[..parts.len() - 1] {
        let m = match p.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => "ctrl",
            "alt" | "option" => "alt",
            "shift" => "shift",
            "win" | "meta" | "super" | "cmd" | "command" => "meta",
            _ => return None,
        };
        if !mods.iter().any(|x| x == m) {
            mods.push(m.to_string());
        }
    }
    let key_raw = parts.last()?.to_ascii_lowercase();
    let key = match key_raw.as_str() {
        "return" => "enter".to_string(),
        "esc" => "escape".to_string(),
        "del" => "delete".to_string(),
        "bs" => "backspace".to_string(),
        "spacebar" | " " => "space".to_string(),
        other => other.to_string(),
    };
    Some((key, mods))
}

/// Block high-risk OS key chords inside Fast-DSL so destructive shortcuts always escalate to
/// the full structured agent confirmation gate.
pub(crate) fn is_blocked_dsl_key(key: &str, mods: &[String]) -> bool {
    let has_alt = mods.iter().any(|m| m == "alt");
    let has_ctrl = mods.iter().any(|m| m == "ctrl");
    let has_shift = mods.iter().any(|m| m == "shift");
    let has_meta = mods.iter().any(|m| m == "meta");
    (has_alt && key == "f4")
        || (has_ctrl && has_alt && key == "delete")
        || (has_shift && key == "delete")
        || (has_meta && matches!(key, "r" | "l" | "x"))
}

/// Returns true when the prompt explicitly mentions local files, office documents, code/shell
/// workflows, or multi-app file creation — tasks that belong on full structured `AgentSession`.
pub(crate) fn has_local_file_or_doc_intent(prompt: &str) -> bool {
    let low = prompt.to_ascii_lowercase();
    let file_exts = [
        ".xlsx", ".xls", ".csv", ".docx", ".doc", ".pptx", ".ppt", ".pdf", ".txt", ".md", ".json",
        ".yaml", ".yml", ".toml", ".py", ".rs", ".js", ".ts", ".html", ".zip", ".log", ".ods",
        ".odt",
    ];
    if file_exts.iter().any(|ext| low.contains(ext)) {
        return true;
    }
    if low.contains("c:\\") || low.contains("d:\\") || low.contains("~/") {
        return true;
    }
    let structured_keywords = [
        "spreadsheet",
        "worksheet",
        "presentation",
        "formula",
        "sum(",
        "save as",
        "export pdf",
        "export to pdf",
        "terminal",
        "shell script",
        "command line",
        "git ",
        "cargo ",
        "python ",
        "单元格",
        "公式",
        "导出 pdf",
        "导出pdf",
        "另存为",
        "本地文件",
        "文件夹",
        "桌面目录",
    ];
    structured_keywords.iter().any(|kw| low.contains(kw))
}

fn has_dense_editable_form_or_grid(snap: &UiaTreeSnapshot) -> bool {
    let editable_cnt = snap
        .elements
        .iter()
        .filter(|e| {
            e.enabled
                && !e.password
                && (matches!(e.kind.as_str(), "Edit" | "DataItem" | "Table" | "ComboBox")
                    || crate::grounding::surface::is_fillable_document(e))
        })
        .count();
    editable_cnt >= 3
}

/// Determine whether a turn should enter the Streaming Action DSL Fast-Lane.
pub(crate) fn should_route_fast_dsl(
    cfg: &EngineConfig,
    caps: &ServerCapabilities,
    prompt: &str,
    focused: Option<&WindowInfo>,
    snap: Option<&UiaTreeSnapshot>,
) -> bool {
    if !cfg.fast_dsl_mode.is_enabled() || !cfg.visual_enabled || !caps.vision_supported() {
        return false;
    }
    if spoken_requests_destructive_or_outbound(prompt) || has_local_file_or_doc_intent(prompt) {
        return false;
    }
    let Some(win) = focused else {
        return false;
    };
    if win.id.is_empty() || win.min || win.is_self_window() || win.folder.is_some() {
        return false;
    }
    if win.doc_path.as_deref().is_some_and(|p| {
        let l = p.to_ascii_lowercase();
        l.ends_with(".xlsx")
            || l.ends_with(".docx")
            || l.ends_with(".pptx")
            || l.ends_with(".ods")
            || l.ends_with(".odt")
    }) {
        return false;
    }
    match cfg.fast_dsl_mode {
        FastDslMode::Off => false,
        FastDslMode::Force => true,
        FastDslMode::Auto => {
            let Some(s) = snap else {
                // If UIA timed out/unavailable on a live window, it is likely a busy visual canvas.
                return !cfg.shell_actions && !cfg.folder_actions;
            };
            let (is_vis_only, is_vis_canvas) = classify_visual_canvas_snap(s, Some(win));
            if is_vis_only || is_vis_canvas {
                return true;
            }
            // In pure-GUI visual mode (no shell/file tools), also accelerate non-form visual
            // browser/app stages (e.g., interactive games / canvases with outer frame buttons).
            !cfg.shell_actions && !cfg.folder_actions && !has_dense_editable_form_or_grid(s)
        }
    }
}

pub(crate) enum FastDslOutcome {
    /// Task is better handled by full structured `AgentSession` (zero overhead).
    Skip,
    /// Task completed cleanly via streaming DSL fast-lane.
    Completed {
        reply: String,
        steps: Vec<String>,
        calls: usize,
    },
    /// Task escalated (explicit `escalate` or auto-recovery) to full `AgentSession` in same turn.
    Escalate {
        reason: String,
        handoff: String,
        handoff_image: Option<PrewarmedVisual>,
        steps: Vec<String>,
        calls: usize,
    },
}

#[derive(Default)]
struct StepExecState {
    parsed_actions: usize,
    executed_verbs: Vec<String>,
    executed_lines: Vec<String>,
    last_overlay: Option<PointerOverlay>,
    last_say: Option<String>,
    done_reply: Option<String>,
    escalate_reason: Option<String>,
    mutated: bool,
    wait_motion: Option<MotionRingBuffer>,
    errors: Vec<String>,
    blocked_security: Option<String>,
}

impl StepExecState {
    fn should_stop_step(&self) -> bool {
        self.done_reply.is_some()
            || self.escalate_reason.is_some()
            || self.blocked_security.is_some()
    }
}

pub(crate) fn is_not_foreground_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("not in foreground")
        || msg.contains("not foreground")
        || msg.contains("focus the target window")
}

async fn refocus_target_once(
    backend: &dyn DesktopBackend,
    win: &WindowInfo,
    telemetry: &TurnTelemetry,
    cancel: &CancellationToken,
) -> bool {
    if cancel.is_cancelled() || telemetry.is_soft_held() {
        return false;
    }
    if backend
        .window_action(win, WindowAction::Focus)
        .await
        .unwrap_or(false)
    {
        tokio::select! {
            _ = cancel.cancelled() => return false,
            _ = tokio::time::sleep(Duration::from_millis(60)) => {}
        }
        return !cancel.is_cancelled() && !telemetry.is_soft_held();
    }
    false
}

#[allow(clippy::too_many_arguments)]
async fn execute_dsl_action(
    backend: &dyn DesktopBackend,
    win: &WindowInfo,
    action: DslAction,
    st: &mut StepExecState,
    motion_cfg: MotionBufferConfig,
    telemetry: &TurnTelemetry,
    cancel: &CancellationToken,
) {
    if cancel.is_cancelled() {
        return;
    }
    st.parsed_actions += 1;
    if action.is_mutating() {
        if let Err(err) = SecurityPolicy::from_env().check_gui_mutation(action.verb()) {
            st.blocked_security = Some(err.to_string());
            return;
        }
        if !telemetry.gate_action(cancel).await {
            return;
        }
    }
    let verb = action.verb().to_string();
    match action {
        DslAction::Click(x, y) => {
            telemetry.record_action();
            let mut res = backend.click_window_relative(win, x, y).await;
            if let Err(ref e) = res {
                if is_not_foreground_error(e)
                    && refocus_target_once(backend, win, telemetry, cancel).await
                {
                    res = backend.click_window_relative(win, x, y).await;
                }
            }
            match res {
                Ok(true) => {
                    st.executed_verbs.push(verb);
                    st.executed_lines.push(format!("click {} {}", x, y));
                    st.last_overlay = Some(PointerOverlay::Point(x, y));
                    st.mutated = true;
                }
                Ok(false) => st.errors.push(format!("click({},{}) returned false", x, y)),
                Err(e) => st.errors.push(format!("click({},{}) error: {}", x, y, e)),
            }
        }
        DslAction::DoubleClick(x, y) => {
            telemetry.record_action();
            let mut res = backend
                .click_window_relative_button(win, x, y, MouseButton::Double)
                .await;
            if let Err(ref e) = res {
                if is_not_foreground_error(e)
                    && refocus_target_once(backend, win, telemetry, cancel).await
                {
                    res = backend
                        .click_window_relative_button(win, x, y, MouseButton::Double)
                        .await;
                }
            }
            match res {
                Ok(true) => {
                    st.executed_verbs.push(verb);
                    st.executed_lines.push(format!("dclick {} {}", x, y));
                    st.last_overlay = Some(PointerOverlay::Point(x, y));
                    st.mutated = true;
                }
                Ok(false) => st.errors.push(format!("dclick({},{}) returned false", x, y)),
                Err(e) => st.errors.push(format!("dclick({},{}) error: {}", x, y, e)),
            }
        }
        DslAction::RightClick(x, y) => {
            telemetry.record_action();
            let mut res = backend
                .click_window_relative_button(win, x, y, MouseButton::Right)
                .await;
            if let Err(ref e) = res {
                if is_not_foreground_error(e)
                    && refocus_target_once(backend, win, telemetry, cancel).await
                {
                    res = backend
                        .click_window_relative_button(win, x, y, MouseButton::Right)
                        .await;
                }
            }
            match res {
                Ok(true) => {
                    st.executed_verbs.push(verb);
                    st.executed_lines.push(format!("rclick {} {}", x, y));
                    st.last_overlay = Some(PointerOverlay::Point(x, y));
                    st.mutated = true;
                }
                Ok(false) => st.errors.push(format!("rclick({},{}) returned false", x, y)),
                Err(e) => st.errors.push(format!("rclick({},{}) error: {}", x, y, e)),
            }
        }
        DslAction::Hover(x, y) => {
            telemetry.record_action();
            let _ = backend
                .click_window_relative_button(win, x, y, MouseButton::Hover)
                .await;
            st.executed_verbs.push(verb);
            st.executed_lines.push(format!("hover {} {}", x, y));
            st.last_overlay = Some(PointerOverlay::Point(x, y));
        }
        DslAction::Drag(x1, y1, x2, y2) => {
            telemetry.record_action();
            let mut res = backend.drag_window_relative(win, x1, y1, x2, y2).await;
            if let Err(ref e) = res {
                if is_not_foreground_error(e)
                    && refocus_target_once(backend, win, telemetry, cancel).await
                {
                    res = backend.drag_window_relative(win, x1, y1, x2, y2).await;
                }
            }
            match res {
                Ok(true) => {
                    st.executed_verbs.push(verb);
                    st.executed_lines
                        .push(format!("drag {} {} {} {}", x1, y1, x2, y2));
                    st.last_overlay = Some(PointerOverlay::Drag { x1, y1, x2, y2 });
                    st.mutated = true;
                }
                Ok(false) => st
                    .errors
                    .push(format!("drag({},{})->({},{}) returned false", x1, y1, x2, y2)),
                Err(e) => st
                    .errors
                    .push(format!("drag({},{})->({},{}) error: {}", x1, y1, x2, y2, e)),
            }
        }
        DslAction::Stroke(pts) => {
            telemetry.record_action();
            let overlay = DslAction::Stroke(pts.clone()).to_pointer_overlay();
            let mut res = backend.stroke_paths(win, std::slice::from_ref(&pts)).await;
            if let Err(ref e) = res {
                if is_not_foreground_error(e)
                    && refocus_target_once(backend, win, telemetry, cancel).await
                {
                    res = backend.stroke_paths(win, std::slice::from_ref(&pts)).await;
                }
            }
            match res {
                Ok(true) => {
                    let coords: Vec<String> =
                        pts.iter().map(|p| format!("{} {}", p[0], p[1])).collect();
                    st.executed_verbs.push(verb);
                    st.executed_lines
                        .push(format!("stroke {}", coords.join(" ")));
                    st.last_overlay = overlay;
                    st.mutated = true;
                }
                Ok(false) => st.errors.push("stroke returned false".into()),
                Err(e) => st.errors.push(format!("stroke error: {}", e)),
            }
        }
        DslAction::TypeText(text) => {
            telemetry.record_action();
            let mut res = backend.paste_text(win, &text).await;
            if let Err(ref e) = res {
                if is_not_foreground_error(e)
                    && refocus_target_once(backend, win, telemetry, cancel).await
                {
                    res = backend.paste_text(win, &text).await;
                }
            }
            match res {
                Ok(true) => {
                    st.executed_verbs.push(verb);
                    st.executed_lines.push(format!("type {:?}", text));
                    st.mutated = true;
                }
                Ok(false) => st.errors.push("type returned false".into()),
                Err(e) => st.errors.push(format!("type error: {}", e)),
            }
        }
        DslAction::Key(raw_combo) => {
            let Some((key, mods)) = parse_dsl_key_chord(&raw_combo) else {
                st.errors.push(format!("invalid key combo '{}'", raw_combo));
                return;
            };
            if is_blocked_dsl_key(&key, &mods) {
                st.escalate_reason = Some(format!(
                    "high-risk key combo '{}' requires structured safety confirmation",
                    raw_combo
                ));
                return;
            }
            telemetry.record_action();
            let pair = [(key, mods)];
            let mut res = backend.send_keys(win, &pair).await;
            if let Err(ref e) = res {
                if is_not_foreground_error(e)
                    && refocus_target_once(backend, win, telemetry, cancel).await
                {
                    res = backend.send_keys(win, &pair).await;
                }
            }
            match res {
                Ok(true) => {
                    st.executed_verbs.push(verb);
                    st.executed_lines.push(format!("key {}", raw_combo));
                    st.mutated = true;
                }
                Ok(false) => st.errors.push(format!("key({}) returned false", raw_combo)),
                Err(e) => st.errors.push(format!("key({}) error: {}", raw_combo, e)),
            }
        }
        DslAction::Scroll { point, delta } => {
            telemetry.record_action();
            if let Some((x, y)) = point {
                let _ = backend
                    .click_window_relative_button(win, x, y, MouseButton::Hover)
                    .await;
            }
            let mut res = backend.scroll_window(win, delta).await;
            if let Err(ref e) = res {
                if is_not_foreground_error(e)
                    && refocus_target_once(backend, win, telemetry, cancel).await
                {
                    res = backend.scroll_window(win, delta).await;
                }
            }
            match res {
                Ok(true) => {
                    st.executed_verbs.push(verb);
                    match point {
                        Some((x, y)) => st.executed_lines.push(format!("scroll {} {} {}", x, y, delta)),
                        None => st.executed_lines.push(format!("scroll {}", delta)),
                    }
                    st.mutated = true;
                }
                Ok(false) => st.errors.push("scroll returned false".into()),
                Err(e) => st.errors.push(format!("scroll error: {}", e)),
            }
        }
        DslAction::Wait(ms) => {
            if motion_cfg.enabled && ms >= 300 {
                let mut wait_cfg = motion_cfg;
                wait_cfg.max_frames = wait_cfg.max_frames.min(2);
                let buf = observe_window_motion_duration(
                    backend,
                    win,
                    None,
                    ms,
                    wait_cfg,
                    cancel.clone(),
                )
                .await;
                st.wait_motion = Some(buf);
            } else {
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
                }
            }
            st.executed_verbs.push(verb);
            st.executed_lines.push(format!("wait {}", ms));
        }
        DslAction::Highlight {
            x1,
            y1,
            x2,
            y2,
            label,
        } => {
            if let Some(bounds) = win.bounds.as_deref() {
                let parts: Vec<i32> = bounds
                    .split(',')
                    .filter_map(|p| p.trim().parse::<i32>().ok())
                    .collect();
                if parts.len() == 4 && parts[2] > parts[0] && parts[3] > parts[1] {
                    let ww = (parts[2] - parts[0]) as f64;
                    let wh = (parts[3] - parts[1]) as f64;
                    let sx = parts[0] + (((x1 + x2) as f64 / 2000.0) * ww).round() as i32;
                    let sy = parts[1] + (((y1 + y2) as f64 / 2000.0) * wh).round() as i32;
                    let sw = (((x2 - x1).max(30) as f64 / 1000.0) * ww).round() as i32;
                    let sh = (((y2 - y1).max(24) as f64 / 1000.0) * wh).round() as i32;
                    backend.emit_halo(&HaloTarget {
                        x: sx,
                        y: sy,
                        width: Some(sw),
                        height: Some(sh),
                        label: label.chars().take(24).collect(),
                        style: HaloStyle::Annotate,
                    });
                }
            }
            st.executed_verbs.push(verb);
            st.executed_lines.push(format!(
                "highlight {} {} {} {} {:?}",
                x1, y1, x2, y2, label
            ));
        }
        DslAction::Say(msg) => {
            telemetry.info(msg.clone());
            st.last_say = Some(msg.clone());
            st.executed_verbs.push(verb);
            st.executed_lines.push(format!("say {:?}", msg));
        }
        DslAction::Escalate(reason) => {
            st.escalate_reason = Some(reason);
        }
        DslAction::Done(summary) => {
            st.done_reply = Some(summary);
        }
    }
}

/// Attempt to run the current turn on the Streaming Action DSL Fast-Lane.
/// Returns `Skip` immediately if the turn is not eligible, `Completed` on success, or
/// `Escalate` with the latest visual screenshot + step handoff for seamless continuation
/// inside full `AgentSession`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_run_fast_dsl(
    backend: &dyn DesktopBackend,
    kv: &KvMemClient,
    cfg: &EngineConfig,
    prompt: &str,
    focused: Option<&WindowInfo>,
    prewarm: Option<&PrewarmedScreen>,
    system_audio: Option<&dyn SystemAudioProvider>,
    telemetry: &TurnTelemetry,
    cancel: CancellationToken,
) -> FastDslOutcome {
    if !cfg.fast_dsl_mode.is_enabled() {
        return FastDslOutcome::Skip;
    }
    let caps = kv.capabilities().await;
    // Fast pre-check before touching UIA.
    if !cfg.visual_enabled
        || !caps.vision_supported()
        || spoken_requests_destructive_or_outbound(prompt)
        || has_local_file_or_doc_intent(prompt)
    {
        return FastDslOutcome::Skip;
    }
    let Some(win) = focused.filter(|w| !w.id.is_empty() && !w.min && !w.is_self_window()) else {
        return FastDslOutcome::Skip;
    };
    let probe_snap: Option<UiaTreeSnapshot> = if cfg.fast_dsl_mode == FastDslMode::Auto {
        if let Some(pw) = prewarm.filter(|p| p.window_id == win.id) {
            Some(pw.snap.clone())
        } else {
            backend.read_uia(win, 80, 10, false).await.ok()
        }
    } else {
        None
    };
    if !should_route_fast_dsl(cfg, &caps, prompt, Some(win), probe_snap.as_ref()) {
        return FastDslOutcome::Skip;
    }

    let mut target_win = win.clone();
    if !target_win.active {
        let _ = backend
            .window_action(&target_win, WindowAction::Focus)
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        target_win.active = true;
    }

    let initial_edge = if caps.tight_vram_moe {
        896
    } else {
        cfg.visual_max_edge.clamp(768, 1024)
    };
    let followup_edge: u32 = if caps.tight_vram_moe { 768 } else { 896 };
    let initial_visual = prewarm
        .filter(|p| p.window_id == target_win.id)
        .and_then(|p| p.visual.as_ref())
        .filter(|v| !v.data_url.is_empty())
        .map(|v| (v.data_url.clone(), v.gray.clone()));

    let (first_url, first_gray) = match initial_visual {
        Some(v) => v,
        None => {
            let Some((url, gray, _, _, _)) = capture_and_process_window_with_som(
                backend,
                &target_win,
                initial_edge,
                None,
                REANCHOR_WORK_WIDTH,
                false,
            )
            .await
            else {
                return FastDslOutcome::Skip;
            };
            (url, gray)
        }
    };

    let mut last_visual: Option<LastVisualFrame> = first_gray.map(|(w, h, gray)| LastVisualFrame {
        window_id: target_win.id.clone(),
        width: w,
        height: h,
        gray,
        captured_at: Instant::now(),
    });
    let mut latest_url = first_url.clone();

    let mut last_sys_audio_seq: u64 = 0;
    let init_audio_note = system_audio
        .map(|sa| {
            let segs = sa.poll_transcripts_since(0);
            if let Some(ms) = segs.iter().map(|s| s.seq).max() {
                last_sys_audio_seq = ms;
            }
            if segs.is_empty() {
                String::new()
            } else {
                format!("\n{}", super::format_system_audio_block(&segs))
            }
        })
        .unwrap_or_default();

    let mut history: Vec<Value> = vec![
        json!({"role": "system", "content": FAST_DSL_SYSTEM_PROMPT}),
        json!({
            "role": "user",
            "content": [
                {
                    "type": "text",
                    "text": format!(
                        "[Window: {} (id={}) | normalized 0..1000 border rulers]\nTask: {}{}\nEmit your first DSL action line now (or `escalate \"reason\"` if full tools are needed).",
                        target_win.title, target_win.id, prompt, init_audio_note
                    )
                },
                {"type": "image_url", "image_url": {"url": first_url}}
            ]
        }),
    ];

    let motion_cfg = MotionBufferConfig::from_env();
    let max_vision_msgs: usize = if caps.effective_max_context() >= 60_000 {
        44
    } else {
        24
    };
    let mut steps_log: Vec<String> = Vec::new();
    let mut executed_summary: Vec<String> = Vec::new();
    let mut calls = 0usize;
    let mut parse_miss_streak = 0usize;
    let mut backend_err_streak = 0usize;
    let mut no_change_streak = 0usize;
    let mut last_action_sig: Option<String> = None;
    let mut identical_repeat_streak = 0usize;
    let mut unparsed_step_count = 0usize;
    let mut done_verify_nudged = false;
    let needs_final_verify = prompt_needs_final_visual_check(prompt);
    let mut max_steps: usize = if cfg.fast_dsl_mode == FastDslMode::Auto {
        22
    } else {
        36
    };
    let mut verified_progress_steps = 0usize;
    let use_grammar = std::env::var("DIVE_FAST_DSL_GRAMMAR")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));

    tracing::info!(
        "fast_dsl lane entered (mode={}, window='{}' id={}, edge={}/{}, grammar={})",
        cfg.fast_dsl_mode.as_str(),
        target_win.title,
        target_win.id,
        initial_edge,
        followup_edge,
        use_grammar
    );

    let mut step = 0usize;
    while step < max_steps {
        step += 1;
        if cancel.is_cancelled() {
            return FastDslOutcome::Completed {
                reply: "已停止。".into(),
                steps: steps_log,
                calls,
            };
        }

        // Bound multimodal history if very long, pruning oldest images while preserving text.
        prune_dsl_images_if_needed(&mut history, max_vision_msgs);

        let mut payload = json!({
            "model": cfg.model,
            "temperature": 0.0,
            "max_tokens": 96,
            "stop": FAST_DSL_STOP_SEQUENCES,
            "chat_template_kwargs": {"enable_thinking": false},
            "messages": history,
        });
        if use_grammar {
            payload["grammar"] = Value::String(FAST_DSL_GBNF_GRAMMAR.to_string());
        }
        if let Some(k) = kv.lane_key("dsl").await {
            payload["prompt_cache_key"] = Value::String(k);
        }

        telemetry.thinking(format!("快动作第 {} 步…", step));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();

        let kv_fut = async {
            let tx_c = tx;
            kv.complete_stream_with_deltas(
                &payload,
                Duration::from_secs(60),
                cancel.clone(),
                |prog| {
                    if prog.content_bytes >= 20 {
                        telemetry.thinking(format!(
                            "流式执行中 ({:.1}s)…",
                            prog.elapsed_ms as f64 / 1000.0
                        ));
                    }
                },
                move |delta| {
                    let _ = tx_c.send(delta.to_string());
                },
            )
            .await
        };

        let exec_fut = async {
            let mut parser = StreamingDslParser::default();
            let mut st = StepExecState::default();
            while let Some(chunk) = rx.recv().await {
                for act in parser.feed(&chunk) {
                    execute_dsl_action(
                        backend,
                        &target_win,
                        act,
                        &mut st,
                        motion_cfg,
                        telemetry,
                        &cancel,
                    )
                    .await;
                    if st.should_stop_step() {
                        break;
                    }
                }
                if st.should_stop_step() {
                    break;
                }
            }
            if !st.should_stop_step() {
                for act in parser.flush() {
                    execute_dsl_action(
                        backend,
                        &target_win,
                        act,
                        &mut st,
                        motion_cfg,
                        telemetry,
                        &cancel,
                    )
                    .await;
                    if st.should_stop_step() {
                        break;
                    }
                }
            }
            (st, parser.unparsed_lines)
        };

        let (llm_res, (mut exec_state, unparsed_lines)) = tokio::join!(kv_fut, exec_fut);

        let res = match llm_res {
            Ok(r) => r,
            Err(e) => {
                if cancel.is_cancelled() {
                    return FastDslOutcome::Completed {
                        reply: "已停止。".into(),
                        steps: steps_log,
                        calls,
                    };
                }
                tracing::warn!("fast_dsl LLM error on step {}: {}; escalating", step, e);
                return build_escalate(
                    format!("fast_dsl LLM error: {}", e),
                    &executed_summary,
                    latest_url,
                    last_visual,
                    steps_log,
                    calls,
                );
            }
        };

        calls += 1;
        telemetry.record_llm_call("dsl", calls, &res);
        if exec_state.errors.is_empty() {
            tracing::info!(
                "fast_dsl step {} (ttft={}ms, elapsed={}ms, out_tok={}, cached={}/{}, verbs={:?}, unparsed={})",
                step,
                res.ttft_ms,
                res.elapsed_ms,
                res.usage.completion_tokens,
                res.usage.cached_tokens,
                res.usage.prompt_tokens,
                exec_state.executed_verbs,
                unparsed_lines
            );
        } else {
            tracing::info!(
                "fast_dsl step {} (ttft={}ms, elapsed={}ms, out_tok={}, cached={}/{}, verbs={:?}, unparsed={}, errors={:?})",
                step,
                res.ttft_ms,
                res.elapsed_ms,
                res.usage.completion_tokens,
                res.usage.cached_tokens,
                res.usage.prompt_tokens,
                exec_state.executed_verbs,
                unparsed_lines,
                exec_state.errors
            );
        }

        steps_log.extend(exec_state.executed_verbs.iter().cloned());
        executed_summary.extend(exec_state.executed_lines.iter().cloned());

        if let Some(sec_err) = exec_state.blocked_security.take() {
            return FastDslOutcome::Completed {
                reply: format!("安全限制已拦截：{}", sec_err),
                steps: steps_log,
                calls,
            };
        }

        if let Some(done_msg) = exec_state.done_reply.take() {
            if needs_final_verify
                && !done_verify_nudged
                && step <= max_steps.saturating_sub(2)
                && !executed_summary.is_empty()
            {
                done_verify_nudged = true;
                let canonical = if exec_state.executed_lines.is_empty() {
                    format!("done {:?}", done_msg)
                } else {
                    format!(
                        "{}\ndone {:?}",
                        exec_state.executed_lines.join("\n"),
                        done_msg
                    )
                };
                history.push(json!({"role": "assistant", "content": canonical}));
                // Capture a fresh final frame if actions executed right before `done`.
                if exec_state.mutated {
                    if let Some((fresh_url, fresh_gray, _, _, _)) =
                        capture_and_process_window_with_som(
                            backend,
                            &target_win,
                            followup_edge,
                            exec_state.last_overlay.as_ref(),
                            REANCHOR_WORK_WIDTH,
                            false,
                        )
                        .await
                    {
                        if let Some((w, h, gray)) = fresh_gray {
                            last_visual = Some(LastVisualFrame {
                                window_id: target_win.id.clone(),
                                width: w,
                                height: h,
                                gray,
                                captured_at: Instant::now(),
                            });
                        }
                        latest_url = fresh_url.clone();
                        history.push(json!({
                            "role": "user",
                            "content": [
                                {"type": "text", "text": "VERIFY BEFORE DONE: Check the LATEST screenshot item-by-item against EVERY requested requirement (including any status/dropdown/toggle, context-menu action, and final Save/Submit/Apply button). If anything is still pending, emit the missing DSL action line now; if 100% visibly complete, repeat `done \"...\"`."},
                                {"type": "image_url", "image_url": {"url": fresh_url}}
                            ]
                        }));
                    } else {
                        history.push(json!({
                            "role": "user",
                            "content": "VERIFY BEFORE DONE: Check your latest screenshot item-by-item against EVERY requested requirement (including status/dropdown/toggle and final Save/Submit/Apply button). If anything is missing, emit the missing DSL line now; otherwise repeat `done \"...\"`."
                        }));
                    }
                } else {
                    history.push(json!({
                        "role": "user",
                        "content": "VERIFY BEFORE DONE: Check your latest screenshot item-by-item against EVERY requested requirement (including status/dropdown/toggle and final Save/Submit/Apply button). If anything is missing, emit the missing DSL line now; otherwise repeat `done \"...\"`."
                    }));
                }
                tracing::info!("fast_dsl triggered 1-time pre-done visual verification nudge (step={})", step);
                continue;
            }
            let reply = if done_msg.trim().is_empty() {
                exec_state
                    .last_say
                    .unwrap_or_else(|| "已完成。".to_string())
            } else {
                done_msg
            };
            return FastDslOutcome::Completed {
                reply,
                steps: steps_log,
                calls,
            };
        }

        if let Some(reason) = exec_state.escalate_reason.take() {
            tracing::info!("fast_dsl explicit escalate on step {}: {}", step, reason);
            return build_escalate(
                reason,
                &executed_summary,
                latest_url,
                last_visual,
                steps_log,
                calls,
            );
        }

        if exec_state.parsed_actions == 0 {
            parse_miss_streak += 1;
            if parse_miss_streak >= 2 {
                tracing::warn!(
                    "fast_dsl escalating after {} unparseable steps (raw={:?})",
                    parse_miss_streak,
                    res.content.chars().take(120).collect::<String>()
                );
                return build_escalate(
                    "fast_dsl model output did not follow DSL format".into(),
                    &executed_summary,
                    latest_url,
                    last_visual,
                    steps_log,
                    calls,
                );
            }
            history.push(json!({"role": "assistant", "content": res.content}));
            history.push(json!({
                "role": "user",
                "content": "FORMAT ERROR: output ONLY raw executable DSL lines (e.g. `click 500 500`, `drag 200 400 600 400`, `escalate \"reason\"`, or `done \"summary\"`). Never output only comments or prose."
            }));
            continue;
        }
        parse_miss_streak = 0;

        if exec_state.executed_verbs.is_empty() {
            backend_err_streak += 1;
            if backend_err_streak >= 2 {
                let err_summary = exec_state.errors.join("; ");
                tracing::warn!(
                    "fast_dsl escalating after {} consecutive backend action failures ({})",
                    backend_err_streak,
                    err_summary
                );
                return build_escalate(
                    format!("fast_dsl backend action failed: {}", err_summary),
                    &executed_summary,
                    latest_url,
                    last_visual,
                    steps_log,
                    calls,
                );
            }
        } else {
            backend_err_streak = 0;
        }

        // Brief settle after mutating action before grabbing post-action screenshot.
        if exec_state.mutated && !cancel.is_cancelled() {
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = tokio::time::sleep(Duration::from_millis(90)) => {}
            }
        }

        let Some((decorated, gray_opt, ptr_marked, _, _)) = capture_and_process_window_with_som(
            backend,
            &target_win,
            followup_edge,
            exec_state.last_overlay.as_ref(),
            REANCHOR_WORK_WIDTH,
            false,
        )
        .await
        else {
            return build_escalate(
                "window capture failed during fast_dsl".into(),
                &executed_summary,
                latest_url,
                last_visual,
                steps_log,
                calls,
            );
        };

        let visual_changed = match (&last_visual, &gray_opt) {
            (Some(prev), Some((w, h, gray))) if prev.window_id == target_win.id => {
                frame_visual_diff_mad(prev, gray, *w, *h) >= 0.35
            }
            _ => true,
        };
        if let Some((w, h, gray)) = gray_opt {
            last_visual = Some(LastVisualFrame {
                window_id: target_win.id.clone(),
                width: w,
                height: h,
                gray,
                captured_at: Instant::now(),
            });
        }
        latest_url = decorated.clone();

        if unparsed_lines > 0 {
            unparsed_step_count += 1;
            if cfg.fast_dsl_mode == FastDslMode::Auto && unparsed_step_count >= 4 {
                tracing::warn!(
                    "fast_dsl auto-escalating after {} steps with unparsed prose drift",
                    unparsed_step_count
                );
                return build_escalate(
                    "fast_dsl output drifted from strict DSL syntax".into(),
                    &executed_summary,
                    latest_url,
                    last_visual,
                    steps_log,
                    calls,
                );
            }
        }

        if exec_state.mutated {
            let sig = exec_state.executed_lines.join(" ; ");
            if !sig.is_empty() && last_action_sig.as_deref() == Some(sig.as_str()) {
                identical_repeat_streak += 1;
            } else {
                identical_repeat_streak = 1;
                last_action_sig = Some(sig);
            }
            if identical_repeat_streak >= 3 {
                tracing::warn!(
                    "fast_dsl auto-escalating after {} identical repeated actions",
                    identical_repeat_streak
                );
                return build_escalate(
                    "fast_dsl repeated the exact same action 3 times".into(),
                    &executed_summary,
                    latest_url,
                    last_visual,
                    steps_log,
                    calls,
                );
            }
            if visual_changed {
                no_change_streak = 0;
                verified_progress_steps += 1;
                if cfg.fast_dsl_mode == FastDslMode::Force && verified_progress_steps >= 6 && max_steps < 46 {
                    max_steps = 46;
                }
            } else {
                no_change_streak += 1;
                if no_change_streak >= 3 {
                    tracing::warn!(
                        "fast_dsl auto-escalating after {} consecutive no-visual-change steps",
                        no_change_streak
                    );
                    return build_escalate(
                        "3 consecutive fast_dsl actions produced no visual change".into(),
                        &executed_summary,
                        latest_url,
                        last_visual,
                        steps_log,
                        calls,
                    );
                }
            }
        } else {
            identical_repeat_streak = 0;
            last_action_sig = None;
        }

        // Attach motion frames ONLY when explicitly collected during `wait MS` so normal
        // closed-loop click/drag/stroke steps stay single-frame (~400 tok, ~1.3-1.7s/step).
        let final_thumb = last_visual
            .as_ref()
            .and_then(|lv| thumb_from_gray(lv.width, lv.height, &lv.gray));
        let motion_frames = exec_state
            .wait_motion
            .take()
            .filter(|b| !b.is_empty())
            .map(|mb| mb.sample_distinct(final_thumb.as_ref(), Instant::now()))
            .unwrap_or_default();

        // Canonicalize assistant history to clean executed DSL lines only so any accidental
        // unparsed prose never snowballs into future turns.
        let assistant_content = if !exec_state.executed_lines.is_empty() {
            exec_state.executed_lines.join("\n")
        } else {
            res.content.trim().to_string()
        };
        history.push(json!({"role": "assistant", "content": assistant_content}));

        let marker_hint = if ptr_marked {
            match exec_state.last_overlay.as_ref() {
                Some(PointerOverlay::Drag { .. }) | Some(PointerOverlay::PathEndpoints(_)) => {
                    " | green ring=start, red crosshair=end"
                }
                Some(PointerOverlay::Point(x, y)) => {
                    let _ = (x, y);
                    " | red crosshair=last click"
                }
                None => "",
            }
        } else {
            ""
        };
        let err_hint = if exec_state.errors.is_empty() {
            String::new()
        } else {
            format!(" | errors: {}", exec_state.errors.join("; "))
        };
        let repeat_hint = if identical_repeat_streak >= 2 {
            " | NOTE: repeated identical action; adjust coordinates/strategy or emit `done \"...\"` if finished"
        } else {
            ""
        };
        let audio_note = system_audio
            .map(|sa| {
                let segs = sa.poll_transcripts_since(last_sys_audio_seq);
                if let Some(ms) = segs.iter().map(|s| s.seq).max() {
                    last_sys_audio_seq = last_sys_audio_seq.max(ms);
                }
                if segs.is_empty() {
                    String::new()
                } else {
                    format!("\n{}", super::format_system_audio_block(&segs))
                }
            })
            .unwrap_or_default();
        let obs_line = format!(
            "[Step {} | visual_changed={}{}{}{} | emit next DSL line or `done \"...\"`]{}",
            step, visual_changed, marker_hint, err_hint, repeat_hint, audio_note
        );
        let mut parts: Vec<Value> = Vec::with_capacity(motion_frames.len() * 2 + 2);
        let mut captions: Vec<String> = Vec::with_capacity(motion_frames.len() + 1);
        for mf in motion_frames {
            parts.push(json!({"type": "image_url", "image_url": {"url": mf.data_url}}));
            captions.push(mf.caption);
        }
        parts.push(json!({"type": "image_url", "image_url": {"url": decorated}}));
        captions.push(obs_line);
        parts.push(json!({"type": "text", "text": captions.join("\n")}));
        history.push(json!({"role": "user", "content": parts}));
    }

    // Step budget reached: escalate cleanly so structured agent can inspect & finish if needed.
    build_escalate(
        format!("fast_dsl reached {} steps without `done`", max_steps),
        &executed_summary,
        latest_url,
        last_visual,
        steps_log,
        calls,
    )
}

fn prompt_needs_final_visual_check(prompt: &str) -> bool {
    let low = prompt.to_ascii_lowercase();
    const COMMIT_WORDS: &[&str] = &[
        "save",
        "submit",
        "apply",
        "confirm",
        "approve",
        "status",
        "blocked",
        "calibrate",
        "保存",
        "提交",
        "应用",
        "确认",
        "批准",
        "审批",
        "状态",
    ];
    if COMMIT_WORDS.iter().any(|w| low.contains(w)) {
        return true;
    }
    let sep_count = prompt
        .chars()
        .filter(|&c| matches!(c, ',' | '，' | ';' | '；'))
        .count();
    prompt.chars().count() >= 48 && sep_count >= 2
}

fn build_escalate(
    reason: String,
    executed_summary: &[String],
    latest_url: String,
    last_visual: Option<LastVisualFrame>,
    steps: Vec<String>,
    calls: usize,
) -> FastDslOutcome {
    let recent: Vec<&str> = executed_summary
        .iter()
        .rev()
        .take(12)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let handoff = format!(
        "[Fast-DSL handoff: {} actions already executed ({}); escalation reason: {}. Continue from the attached current screenshot without repeating completed steps.]",
        executed_summary.len(),
        if recent.is_empty() {
            "none".to_string()
        } else {
            recent.join(" ; ")
        },
        reason
    );
    let handoff_image = (!latest_url.is_empty()).then(|| PrewarmedVisual {
        data_url: latest_url,
        gray: last_visual.map(|lv| (lv.width, lv.height, lv.gray)),
    });
    FastDslOutcome::Escalate {
        reason,
        handoff,
        handoff_image,
        steps,
        calls,
    }
}

fn prune_dsl_images_if_needed(history: &mut [Value], max_live: usize) {
    let img_indices: Vec<usize> = history
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.get("content")
                .and_then(|c| c.as_array())
                .is_some_and(|arr| arr.iter().any(|p| p["type"] == "image_url"))
        })
        .map(|(i, _)| i)
        .collect();
    if img_indices.len() <= max_live {
        return;
    }
    let keep_tail = 3.min(max_live);
    let drop_cnt = img_indices.len().saturating_sub(keep_tail);
    for &idx in &img_indices[..drop_cnt] {
        if let Some(arr) = history[idx].get("content").and_then(|c| c.as_array()) {
            let kept_text: Vec<&str> = arr
                .iter()
                .filter(|p| p["type"] == "text")
                .filter_map(|p| p["text"].as_str())
                .collect();
            let summary = if kept_text.is_empty() {
                "[earlier screenshot omitted]".to_string()
            } else {
                format!("{} [earlier screenshot omitted]", kept_text.join(" "))
            };
            history[idx]["content"] = Value::String(summary);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::UiaElement;

    #[test]
    fn streaming_parser_handles_partial_chunks_fences_and_all_verbs() {
        let mut p = StreamingDslParser::default();
        assert!(p.feed("```dsl\n# state: ball under cup 2\ncli").is_empty());
        let a1 = p.feed("ck 420 310\ndrag(100, 200, 500, 600)\n");
        assert_eq!(
            a1,
            vec![
                DslAction::Click(420, 310),
                DslAction::Drag(100, 200, 500, 600)
            ]
        );
        let a2 = p.feed(
            "- stroke 100 500 300 450 500 500\ntype \"hello \\\"world\\\"\"\nkey ctrl+z\nscroll 500 500 -4\nwait 1200\n",
        );
        assert_eq!(
            a2,
            vec![
                DslAction::Stroke(vec![[100, 500], [300, 450], [500, 500]]),
                DslAction::TypeText("hello \"world\"".into()),
                DslAction::Key("ctrl+z".into()),
                DslAction::Scroll {
                    point: Some((500, 500)),
                    delta: -4
                },
                DslAction::Wait(1200),
            ]
        );
        let a3 = p.feed("1. done \"已完成海报制作\"");
        assert!(a3.is_empty());
        let flushed = p.flush();
        assert_eq!(flushed, vec![DslAction::Done("已完成海报制作".into())]);
        assert_eq!(p.unparsed_lines, 0);
    }

    #[test]
    fn key_chord_parser_and_destructive_guard() {
        assert_eq!(
            parse_dsl_key_chord("ctrl+shift+z"),
            Some(("z".into(), vec!["ctrl".into(), "shift".into()]))
        );
        assert_eq!(parse_dsl_key_chord("return"), Some(("enter".into(), vec![])));
        assert!(is_blocked_dsl_key("f4", &["alt".into()]));
        assert!(is_blocked_dsl_key("delete", &["shift".into()]));
        assert!(!is_blocked_dsl_key("z", &["ctrl".into()]));
        assert!(is_not_foreground_error(&anyhow::anyhow!(
            "target window 'Demo' (window_id=123) is not in foreground (active foreground window: 'Popup'); focus the target window before sending input"
        )));
        assert!(!is_not_foreground_error(&anyhow::anyhow!(
            "refused to click protected overlay window"
        )));
    }

    #[test]
    fn eligibility_skips_office_and_files_but_accepts_visual_canvas() {
        let caps = ServerCapabilities {
            vision_available: Some(true),
            ..Default::default()
        };
        let mut cfg = EngineConfig {
            visual_enabled: true,
            fast_dsl_mode: FastDslMode::Auto,
            folder_actions: true,
            ..Default::default()
        };
        let browser = WindowInfo {
            id: "100".into(),
            title: "Canvas Game - Google Chrome".into(),
            active: true,
            bounds: Some("0,0,1280,800".into()),
            ..Default::default()
        };
        let empty_snap = UiaTreeSnapshot {
            window_id: "100".into(),
            title: browser.title.clone(),
            bounds: "0,0,1280,800".into(),
            truncated: false,
            elements: vec![],
        };

        // 1) Pure visual 0-UIA canvas -> enters fast_dsl!
        assert!(should_route_fast_dsl(
            &cfg,
            &caps,
            "把太阳拖到左上角并画一座桥",
            Some(&browser),
            Some(&empty_snap),
        ));

        // 2) Prompt mentioning local Excel file -> MUST skip!
        assert!(!should_route_fast_dsl(
            &cfg,
            &caps,
            "Open q4_sales.xlsx in Excel, update C2 to 3995, and add SUM formulas",
            Some(&browser),
            Some(&empty_snap),
        ));

        // 3) Dense editable spreadsheet/form window -> MUST skip!
        cfg.folder_actions = false;
        let form_snap = UiaTreeSnapshot {
            window_id: "100".into(),
            title: "Order Form".into(),
            bounds: "0,0,1280,800".into(),
            truncated: false,
            elements: (0..4)
                .map(|i| UiaElement {
                    key: format!("e{}", i),
                    kind: "Edit".into(),
                    name: format!("Field {}", i),
                    enabled: true,
                    value_writable: true,
                    bounds: Some([100, 200 + i * 50, 400, 235 + i * 50]),
                    ..Default::default()
                })
                .collect(),
        };
        assert!(!should_route_fast_dsl(
            &cfg,
            &caps,
            "填写订单信息",
            Some(&browser),
            Some(&form_snap),
        ));

        // 4) Pure-GUI mode on visual game page with just 2 outer HTML buttons -> enters fast_dsl!
        let game_entry_snap = UiaTreeSnapshot {
            window_id: "100".into(),
            title: "Poster Partners".into(),
            bounds: "0,0,1280,800".into(),
            truncated: false,
            elements: vec![UiaElement {
                key: "b1".into(),
                kind: "Button".into(),
                name: "开始".into(),
                enabled: true,
                invoke_pattern: true,
                bounds: Some([500, 500, 620, 550]),
                ..Default::default()
            }],
        };
        assert!(should_route_fast_dsl(
            &cfg,
            &caps,
            "玩一起做海报游戏",
            Some(&browser),
            Some(&game_entry_snap),
        ));
    }

    #[test]
    fn parser_supports_highlight_kv_coords_and_gbnf_grammar_is_valid() {
        let mut p = StreamingDslParser::default();
        let acts = p.feed("click x=420, y=310\nhighlight 100 200 300 400 \"导出\"\n");
        assert_eq!(
            acts,
            vec![
                DslAction::Click(420, 310),
                DslAction::Highlight {
                    x1: 100,
                    y1: 200,
                    x2: 300,
                    y2: 400,
                    label: "导出".into(),
                }
            ]
        );
        assert_eq!(p.unparsed_lines, 0);
        assert!(FAST_DSL_GBNF_GRAMMAR.contains("root ::="));
        assert!(FAST_DSL_GBNF_GRAMMAR.contains("highlight ::="));
        assert!(FAST_DSL_STOP_SEQUENCES.len() <= 4);
        assert!(prompt_needs_final_visual_check(
            "Double click AST-43, approve it, and click Save Asset"
        ));
        assert!(!prompt_needs_final_visual_check("点一下中间"));
    }
}
