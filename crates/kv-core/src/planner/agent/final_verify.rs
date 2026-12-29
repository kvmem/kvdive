//! General, application-agnostic end-of-turn final-state verification checks.
//!
//! Runs at most once right before `AgentSession::run_turn` accepts a final text reply,
//! catching four high-frequency real-world failure modes with `< 1 ms` local overhead and
//! zero extra LLM calls on clean turns:
//! 1. **Deterministic arithmetic check**: catches quantized mental-math slips when a draft
//!    reply states both an explicit binary calculation and a contradicting numeric result.
//! 2. **Unsaved dirty window guard**: detects OS-standard unsaved markers (`*`, `●`,
//!    `[Modified]`, `未保存`) remaining in the focused window title after GUI edits when the
//!    user asked to save/write/export.
//! 3. **Requested file artifact freshness**: verifies that explicitly requested output files
//!    actually exist on disk and were modified during this turn (catches stale-tab saves).
//! 4. **Uncommitted UI button guard**: detects unclicked `Save` / `Apply` / `Submit` /
//!    `Confirm` buttons (or pure-visual panel saves) after UI mutations when the user asked
//!    to save/apply/submit.

use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

static FAILURE_OR_REFUSAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:无法|不能|失败|未能|未找到|找不到|没有找到|没有看到|不存在|已取消|已停止|取消了|报错|出错|错误|超时|权限不足|拒绝|cannot|can't|unable to|failed|could not|not found|cancelled|canceled|stopped|error|timed out|refuse)")
        .unwrap()
});

static PROMPT_SAVE_OR_WRITE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:保存|另存|写入|写进|导出|输出到|生成|新建|创建|修改并保存|更新并保存|\bsave\b|\bwrite\b|\bexport\b|\bcreate\b|\bgenerate\b)")
        .unwrap()
});

static PROMPT_UI_COMMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:保存|应用|提交|确认|点击确定|点确定|完成设置|\bsave\b|\bapply\b|\bsubmit\b|\bconfirm\b)")
        .unwrap()
});

static COMMIT_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\s\[\(\x22'「【])(?:save(?:\s+(?:all|changes|settings|file|as))?|apply(?:\s+changes)?|submit|confirm|ok|send|publish|保存(?:更改|设置|全部)?|应用(?:更改)?|提交|确认|确定|发送|发布)(?:$|[\s\]\)\x22'」】])")
        .unwrap()
});

static NON_COMMIT_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:cancel|close|discard|reset|don'?t\s+save|取消|关闭|放弃|不保存|重置)")
        .unwrap()
});

static UNSAVED_TITLE_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\[\s*modified\s*\]|\(\s*modified\s*\)|（\s*已修改\s*）|未保存|\bunsaved\b)")
        .unwrap()
});

// Explicit inline binary equation: `<lhs> <op> <rhs> = <claimed>`
static INLINE_EQUATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<lhs>-?\d+(?:\.\d+)?)\s*(?P<op>[+\-−–*×/÷])\s*(?P<rhs>-?\d+(?:\.\d+)?)\s*[=＝]\s*(?P<claimed>-?\d+(?:\.\d+)?)")
        .unwrap()
});

// Claimed-first explanation: e.g. `差值是 29（B组第三季度 84 − A组第一季度 28）` or `total is 120 (80 + 50)`
static CLAIMED_DIFF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:差值|差额|差为|相差|difference(?:\s+is)?)\s*(?:为|是|:|：|=)?\s*(?P<claimed>-?\d+(?:\.\d+)?)[^。！？!?\n]{0,16}[\(（](?P<inner>[^\)）\n]{3,80})[\)）]")
        .unwrap()
});

static CLAIMED_SUM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:总和|合计|总计|之和|sum(?:\s+is)?|total(?:\s+is)?)\s*(?:为|是|:|：|=)?\s*(?P<claimed>-?\d+(?:\.\d+)?)[^。！？!?\n]{0,16}[\(（](?P<inner>[^\)）\n]{3,80})[\)）]")
        .unwrap()
});

static BINARY_EXPR_IN_PARENS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<lhs>-?\d+(?:\.\d+)?)\s*(?P<op>[+\-−–*×/÷])\s*(?:[^\d\-=＝]{0,20}?)(?P<rhs>-?\d+(?:\.\d+)?)")
        .unwrap()
});

static FILE_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:(?:[A-Za-z]:\\|~/|/)[^\s"'`<>|*?，。；：、（）\(\)\[\]]+\.(?:txt|md|csv|json|xlsx|ods|docx|odt|pptx|odp|pdf|html|htm|py|png|svg)|(?:[A-Za-z0-9_\-\u4e00-\u9fff]+\.(?:txt|md|csv|json|xlsx|ods|docx|odt|pptx|odp|pdf|html|htm|py|png|svg)))"#)
        .unwrap()
});

static WRITE_BEFORE_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:保存(?:为|到|至)?|另存为|写入|写进|写到|输出(?:为|到|至)?|导出(?:为|到|至)?|生成|新建|创建|更新|修改|覆盖|save(?:\s+\w+){0,2}\s+(?:as|to)|write(?:\s+\w+){0,2}\s+(?:to|into)|export(?:\s+\w+){0,2}\s+(?:as|to)|output\s+to|create|generate|update)\s*[「『《\x22'`]?\s*$")
        .unwrap()
});

static READ_BEFORE_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:读取|查看|打开|分析|检查|参照|参考|根据|基于|从|选中|read|from|inspect|open|check|parse|load|compare|with)\s*[「『《\x22'`]?\s*$")
        .unwrap()
});

static WRITE_AFTER_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:追加|写入|写进|写到|修改|编辑|更新|填入|保存|另存|导出|\bappend\b|\bwrite\b|\bedit\b|\bupdate\b|\bmodify\b|\bsave\b|\bexport\b|ctrl\+s)")
        .unwrap()
});

static MULTI_STEP_NUMBERED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:(?:^|[\s,，;；])(?:\([1-9]\)|[1-9]\.|[1-9]、|[①②③④⑤]))").unwrap()
});

static MULTI_STEP_SEQUENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\bfirst\b|\bthen\b|\bnext\b|\bfinally\b|\band\s+then\b|首先|然后|接着|再把|最后|依次)")
        .unwrap()
});

static VISUAL_SUBGOAL_CATS: LazyLock<[Regex; 7]> = LazyLock::new(|| {
    [
        Regex::new(r"(?i)(?:\bcolor\b|\brecolor\b|\bswatch\b|颜色|改色|配色|变绿|变蓝|变红|红色|绿色|蓝色|黄色|橙色)").unwrap(),
        Regex::new(r"(?i)(?:\badd\b|\bcreate\b|\bnew\s+(?:box|node)\b|\btype\b|\benter\b|\bwrite\b|新增|添加|新建|输入|打字|命名)").unwrap(),
        Regex::new(r"(?i)(?:\bconnect\b|\barrow\b|\bedge\b|\blink\b|连线|连接|箭头)").unwrap(),
        Regex::new(r"(?i)(?:\balign\b|\bdrag\b|\bmove\b|对齐|拖动|拖拽|移动|摆正)").unwrap(),
        Regex::new(r"(?i)(?:\bslider\b|\badjust\b|\bbrightness\b|\bcontrast\b|\bvolume\b|\brate\b|滑块|调到|调节|调整|设为)").unwrap(),
        Regex::new(r"(?i)(?:\btoggle\b|\bswitch\b|\bcheckbox\b|\bturn\b[^,.，。]{0,24}\b(?:on|off)\b|\bcheck\b|\buncheck\b|\bhide\b|开关|勾选|取消勾选|打开|关闭|隐藏)").unwrap(),
        Regex::new(r"(?i)(?:\bexport\b|\bsave\b|\bapply\b|\bsubmit\b|\bdeploy\b|导出|保存|应用|提交|发布|部署)").unwrap(),
    ]
});

static UIA_BUTTON_ROW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\[[^\]]+\]\s+Button\s+"([^"]+)""#).unwrap()
});

/// Returns true when the tool call represents an explicit UI commit/save action.
pub(crate) fn is_commit_tool_call(
    tool_name: &str,
    args: &Value,
    ctrl_map: &BTreeMap<String, String>,
) -> bool {
    match tool_name {
        "write_file" | "edit_file" | "run_command" | "delegate_worker" => true,
        "paste_text" => args
            .get("submit")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        "act_control" => {
            if args.get("submit").and_then(|v| v.as_bool()).unwrap_or(false) {
                return true;
            }
            if let Some(key) = args.get("key").and_then(|v| v.as_str()) {
                if let Some(row) = ctrl_map.get(key) {
                    return is_commit_label(row);
                }
            }
            false
        }
        "click_point" => args
            .get("target")
            .and_then(|v| v.as_str())
            .is_some_and(is_commit_label),
        "send_keys" => is_save_or_enter_send_keys(args),
        _ => false,
    }
}

pub(crate) fn is_explicit_save_tool_call(
    tool_name: &str,
    args: &Value,
    ctrl_map: &BTreeMap<String, String>,
) -> bool {
    match tool_name {
        "write_file" | "edit_file" => true,
        "send_keys" => is_ctrl_s_send_keys(args),
        "act_control" => args
            .get("key")
            .and_then(|v| v.as_str())
            .and_then(|k| ctrl_map.get(k))
            .is_some_and(|row| {
                let l = row.to_ascii_lowercase();
                (l.contains("save") || row.contains("保存")) && !NON_COMMIT_LABEL_RE.is_match(row)
            }),
        "click_point" => args.get("target").and_then(|v| v.as_str()).is_some_and(|t| {
            let l = t.to_ascii_lowercase();
            (l.contains("save") || t.contains("保存")) && !NON_COMMIT_LABEL_RE.is_match(t)
        }),
        _ => false,
    }
}

fn is_ctrl_s_send_keys(args: &Value) -> bool {
    let Some(chords) = args.get("chords").and_then(|v| v.as_array()) else {
        return false;
    };
    chords.iter().any(|c| {
        let key = c
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let has_ctrl = c
            .get("mods")
            .and_then(|v| v.as_array())
            .is_some_and(|mods| {
                mods.iter().any(|m| {
                    matches!(
                        m.as_str().unwrap_or("").to_ascii_lowercase().as_str(),
                        "ctrl" | "control"
                    )
                })
            });
        key == "s" && has_ctrl
    })
}

fn is_save_or_enter_send_keys(args: &Value) -> bool {
    if is_ctrl_s_send_keys(args) {
        return true;
    }
    if let Some(txt) = args.get("text").and_then(|v| v.as_str()) {
        if txt.ends_with('\n') {
            return true;
        }
    }
    if let Some(chords) = args.get("chords").and_then(|v| v.as_array()) {
        return chords.iter().any(|c| {
            matches!(
                c.get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "enter" | "return"
            )
        });
    }
    false
}

fn is_commit_label(label: &str) -> bool {
    COMMIT_LABEL_RE.is_match(label) && !NON_COMMIT_LABEL_RE.is_match(label)
}

fn eval_binary(lhs: f64, op: &str, rhs: f64) -> Option<f64> {
    match op {
        "+" => Some(lhs + rhs),
        "-" | "−" | "–" => Some(lhs - rhs),
        "*" | "×" => Some(lhs * rhs),
        "/" | "÷" if rhs.abs() > 1e-12 => Some(lhs / rhs),
        _ => None,
    }
}

fn format_exact_num(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round() as i64)
    } else {
        let s = format!("{:.4}", v);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn is_part_of_chain_or_code(text: &str, start: usize, end: usize) -> bool {
    let prefix = &text[..start];
    let suffix = &text[end..];
    if let Some(prev_ch) = prefix.chars().last() {
        // Reject identifiers/codes/versions/dates like `QL-2026-09`, `v0.2.0`, `2026-12-28`, `1+2+3=6`
        if prev_ch.is_ascii_alphanumeric()
            || matches!(prev_ch, '.' | '_' | '/' | '-' | '−' | '+' | '*' | '×' | '÷')
        {
            return true;
        }
    }
    if let Some(prev_non_ws) = prefix.trim_end().chars().last() {
        if matches!(prev_non_ws, '+' | '-' | '−' | '*' | '×' | '/' | '÷') {
            return true;
        }
    }
    if let Some(next_ch) = suffix.chars().next() {
        if next_ch.is_ascii_alphanumeric() || matches!(next_ch, '.' | '_' | '%' | '-') {
            return true;
        }
    }
    if let Some(next_non_ws) = suffix.trim_start().chars().next() {
        if matches!(next_non_ws, '+' | '-' | '−' | '*' | '×' | '/' | '÷' | '=') {
            return true;
        }
    }
    false
}

/// Deterministically audit explicit binary arithmetic claims inside a draft reply.
/// Returns `Some(nudge)` only when a clear arithmetic contradiction is found.
pub fn check_reply_arithmetic(reply: &str) -> Option<String> {
    // Pass 1: Explicit `lhs op rhs = claimed` equations
    for caps in INLINE_EQUATION_RE.captures_iter(reply) {
        let full = caps.get(0)?;
        if is_part_of_chain_or_code(reply, full.start(), full.end()) {
            continue;
        }
        let op = caps.name("op")?.as_str();
        let lhs_s = caps.name("lhs")?.as_str();
        let rhs_s = caps.name("rhs")?.as_str();
        let claimed_s = caps.name("claimed")?.as_str();
        // Skip date-like `YYYY-MM` or negative hyphen chains
        if op == "-" && lhs_s.len() == 4 && rhs_s.len() <= 2 && lhs_s.starts_with("20") {
            continue;
        }
        let (Ok(lhs), Ok(rhs), Ok(claimed)) = (
            lhs_s.parse::<f64>(),
            rhs_s.parse::<f64>(),
            claimed_s.parse::<f64>(),
        ) else {
            continue;
        };
        let Some(exact) = eval_binary(lhs, op, rhs) else {
            continue;
        };
        let tol = (exact.abs().max(1.0) * 0.01).max(0.015);
        if (claimed - exact).abs() > tol {
            return Some(format!(
                "SYSTEM VERIFY: Arithmetic mismatch detected in your draft reply (`{} {} {} = {}`, NOT `{}`). Double-check the values and reply with the exact calculation.",
                lhs_s,
                op,
                rhs_s,
                format_exact_num(exact),
                claimed_s
            ));
        }
    }

    // Pass 2: Claimed-first difference/sum with parenthetical breakdown, e.g.
    // `差值是 29（B组第三季度 84 − A组第一季度 28）`
    let check_claimed_group = |re: &Regex, want_sub: bool| -> Option<String> {
        for caps in re.captures_iter(reply) {
            let claimed_s = caps.name("claimed")?.as_str();
            let inner = caps.name("inner")?.as_str();
            if inner.contains('=') || inner.contains('＝') {
                continue;
            }
            let Ok(claimed) = claimed_s.parse::<f64>() else {
                continue;
            };
            let matches: Vec<_> = BINARY_EXPR_IN_PARENS_RE.captures_iter(inner).collect();
            if matches.len() != 1 {
                continue;
            }
            let m = &matches[0];
            let op = m.name("op")?.as_str();
            let op_matches = if want_sub {
                matches!(op, "-" | "−" | "–")
            } else {
                op == "+"
            };
            if !op_matches {
                continue;
            }
            let lhs_s = m.name("lhs")?.as_str();
            let rhs_s = m.name("rhs")?.as_str();
            // Reject hyphenated code/date tokens inside parens like `2026-09`
            if op == "-"
                && lhs_s.len() == 4
                && lhs_s.starts_with("20")
                && rhs_s.len() <= 2
            {
                continue;
            }
            let (Ok(lhs), Ok(rhs)) = (lhs_s.parse::<f64>(), rhs_s.parse::<f64>()) else {
                continue;
            };
            let Some(exact) = eval_binary(lhs, op, rhs) else {
                continue;
            };
            let tol = (exact.abs().max(1.0) * 0.01).max(0.015);
            let matches_signed = (claimed - exact).abs() <= tol;
            let matches_abs = want_sub && (claimed - exact.abs()).abs() <= tol;
            if !matches_signed && !matches_abs {
                return Some(format!(
                    "SYSTEM VERIFY: Arithmetic mismatch detected in your draft reply: `{} {} {} = {}`, NOT `{}`. Double-check the values and reply with the exact result.",
                    lhs_s,
                    op,
                    rhs_s,
                    format_exact_num(exact),
                    claimed_s
                ));
            }
        }
        None
    };

    if let Some(nudge) = check_claimed_group(&CLAIMED_DIFF_RE, true) {
        return Some(nudge);
    }
    if let Some(nudge) = check_claimed_group(&CLAIMED_SUM_RE, false) {
        return Some(nudge);
    }
    None
}

/// Detect standard OS/editor unsaved document indicators in a window title.
pub fn title_has_unsaved_indicator(title: &str) -> bool {
    let t = title.trim();
    if t.is_empty() {
        return false;
    }
    if let Some(rest) = t.strip_prefix('*') {
        if rest.chars().next().is_some_and(|c| !c.is_whitespace()) {
            return true;
        }
    }
    if t.starts_with("● ") || t.starts_with("• ") {
        return true;
    }
    UNSAVED_TITLE_TAG_RE.is_match(t)
}

/// Extract filenames/paths that the user prompt explicitly asked to write/save/create/export.
pub fn extract_requested_output_files(prompt: &str) -> Vec<String> {
    let mut all_hits: Vec<(usize, usize, String)> = Vec::new();
    for m in FILE_TOKEN_RE.find_iter(prompt) {
        all_hits.push((m.start(), m.end(), m.as_str().to_string()));
    }
    if all_hits.is_empty() {
        return Vec::new();
    }
    let mut outputs = Vec::new();
    for (start, end, token) in &all_hits {
        let mut cut = start.saturating_sub(48);
        while cut < *start && !prompt.is_char_boundary(cut) {
            cut += 1;
        }
        let before = &prompt[cut..*start];
        if WRITE_BEFORE_FILE_RE.is_match(before) && !outputs.iter().any(|x| x == token) {
            outputs.push(token.clone());
            continue;
        }
        // Pass 2: natural speech often names the target tab/file first and states the write/append/save
        // verb right after in the same clause (e.g. "switch to 'release_summary.txt' tab, append ... and save").
        if !READ_BEFORE_FILE_RE.is_match(before) {
            let mut after_end = (*end + 140).min(prompt.len());
            while after_end > *end && !prompt.is_char_boundary(after_end) {
                after_end -= 1;
            }
            let after_raw = &prompt[*end..after_end];
            // Restrict to the current sentence/clause so an unrelated later sentence does not taint an earlier filename.
            let sentence_end = after_raw
                .find(['。', '!', '！', '?', '？'])
                .or_else(|| {
                    after_raw
                        .match_indices('.')
                        .find(|(idx, _)| {
                            after_raw[*idx + 1..]
                                .chars()
                                .next()
                                .is_none_or(|c| c.is_whitespace())
                        })
                        .map(|(idx, _)| idx)
                })
                .unwrap_or(after_raw.len());
            let after_clause = &after_raw[..sentence_end];
            if WRITE_AFTER_FILE_RE.is_match(after_clause) && !outputs.iter().any(|x| x == token) {
                outputs.push(token.clone());
            }
        }
    }
    // If only one filename appears in a save/write prompt and it is NOT preceded by a read verb,
    // treat it as the target output file.
    if outputs.is_empty() && all_hits.len() == 1 && PROMPT_SAVE_OR_WRITE_RE.is_match(prompt) {
        let (start, _, token) = &all_hits[0];
        let mut cut = start.saturating_sub(32);
        while cut < *start && !prompt.is_char_boundary(cut) {
            cut += 1;
        }
        let before = &prompt[cut..*start];
        if !READ_BEFORE_FILE_RE.is_match(before) {
            outputs.push(token.clone());
        }
    }
    outputs
}

fn resolve_candidate_file_path(
    token: &str,
    default_cwd: Option<&str>,
    open_doc_paths: &[String],
) -> Option<PathBuf> {
    if let Some(rest) = token.strip_prefix("~/") {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .ok()?;
        let p = PathBuf::from(home).join(rest);
        return p.parent().is_some_and(|d| d.is_dir()).then_some(p);
    }
    let direct = Path::new(token);
    if direct.is_absolute() {
        return direct
            .parent()
            .is_some_and(|d| d.is_dir())
            .then(|| direct.to_path_buf());
    }
    // Check if an open_doc_path already ends with this filename
    for dp in open_doc_paths {
        let p = Path::new(dp);
        if p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(token))
        {
            return Some(p.to_path_buf());
        }
    }
    // Otherwise join with default_cwd or the parent dir of an observed open doc
    if let Some(cwd) = default_cwd {
        let dir = Path::new(cwd);
        if dir.is_dir() {
            return Some(dir.join(token));
        }
    }
    for dp in open_doc_paths {
        if let Some(parent) = Path::new(dp).parent() {
            if parent.is_dir() {
                return Some(parent.join(token));
            }
        }
    }
    None
}

/// Check whether explicitly requested output files exist and were modified during this turn.
pub fn check_requested_file_artifacts(
    prompt: &str,
    candidate_reply: &str,
    default_cwd: Option<&str>,
    open_doc_paths: &[String],
    turn_started_sys: SystemTime,
) -> Option<String> {
    if FAILURE_OR_REFUSAL_RE.is_match(candidate_reply) || !PROMPT_SAVE_OR_WRITE_RE.is_match(prompt)
    {
        return None;
    }
    let targets = extract_requested_output_files(prompt);
    if targets.is_empty() {
        return None;
    }
    let fresh_cutoff = turn_started_sys
        .checked_sub(Duration::from_secs(2))
        .unwrap_or(turn_started_sys);

    let mut problems = Vec::new();
    for tok in targets {
        let Some(path) = resolve_candidate_file_path(&tok, default_cwd, open_doc_paths) else {
            continue;
        };
        match std::fs::metadata(&path) {
            Err(_) => {
                problems.push(format!("\"{}\" does not exist on disk yet", path.display()));
            }
            Ok(meta) => {
                if let Ok(mtime) = meta.modified() {
                    if mtime < fresh_cutoff {
                        problems.push(format!(
                            "\"{}\" was NOT modified during this turn (disk mtime is older than turn start)",
                            path.display()
                        ));
                    }
                }
            }
        }
    }
    if problems.is_empty() {
        return None;
    }
    Some(format!(
        "SYSTEM VERIFY: Deliverable file check failed before finishing: {}. Verify that your edits did not land in an unsaved buffer or a stale duplicate editor tab (check other tabs with the same filename or verify the active tab content matches the target workspace), save/write to the exact target file, and confirm before replying.",
        problems.join("; ")
    ))
}

/// Returns true when a prompt specifies a multi-subgoal visual/UI editing checklist (3+ distinct
/// requirements) that benefits from a single low-cost item-by-item visual verification against
/// the latest screenshot before concluding.
pub fn prompt_requires_multi_subgoal_visual_audit(prompt: &str) -> bool {
    let numbered_count = MULTI_STEP_NUMBERED_RE.find_iter(prompt).count();
    if numbered_count >= 3 {
        return true;
    }
    let matched_cats = VISUAL_SUBGOAL_CATS
        .iter()
        .filter(|re| re.is_match(prompt))
        .count();
    if matched_cats >= 3 {
        return true;
    }
    let seq_count = MULTI_STEP_SEQUENCE_RE.find_iter(prompt).count();
    seq_count >= 2 && matched_cats >= 2
}

/// Lightweight end-of-turn visual checklist verification for multi-subgoal pure-visual tasks.
/// Reuses the live KV prefix (at most once per turn) to catch skipped colors, missing arrows,
/// mis-set sliders/toggles, or premature completion claims.
pub fn check_multi_subgoal_visual_checklist(
    prompt: &str,
    candidate_reply: &str,
    visual_only_window: bool,
    visual_mutations: usize,
) -> Option<String> {
    if !visual_only_window
        || visual_mutations < 3
        || FAILURE_OR_REFUSAL_RE.is_match(candidate_reply)
        || !prompt_requires_multi_subgoal_visual_audit(prompt)
    {
        return None;
    }
    Some(
        "SYSTEM VERIFY: Before concluding this multi-step visual task, carefully inspect the LATEST screenshot item-by-item against EVERY requirement in the user's request (each object's exact color and label, every requested connection/arrow, slider readouts, toggle states, and final apply/save/export status). If EVERY requirement is visually confirmed in the latest screenshot, reply concisely now; if ANY single item is missing, wrong color, unconnected, or out of range, fix it immediately before replying."
            .to_string(),
    )
}

/// Find an unclicked primary commit button (`Save` / `Apply` / `Submit` / `Confirm`) when
/// the user explicitly requested saving/applying/submitting after UI mutations.
pub fn check_uncommitted_ui_action(
    prompt: &str,
    candidate_reply: &str,
    ctrl_map: &BTreeMap<String, String>,
    visual_only_window: bool,
    visual_mutations: usize,
    commit_action_performed: bool,
) -> Option<String> {
    if commit_action_performed
        || !PROMPT_UI_COMMIT_RE.is_match(prompt)
        || FAILURE_OR_REFUSAL_RE.is_match(candidate_reply)
    {
        return None;
    }

    // 1. UIA/AT-SPI2 controls: check for a visible enabled Save/Apply/Submit/Confirm button
    let mut visible_commit_btns = Vec::new();
    for row in ctrl_map.values() {
        if let Some(caps) = UIA_BUTTON_ROW_RE.captures(row) {
            let label = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if is_commit_label(label) && !visible_commit_btns.iter().any(|x| x == label) {
                visible_commit_btns.push(label.to_string());
            }
        }
    }
    if !visible_commit_btns.is_empty() {
        let preview = visible_commit_btns
            .into_iter()
            .take(3)
            .map(|b| format!("\"{}\"", b))
            .collect::<Vec<_>>()
            .join(" / ");
        return Some(format!(
            "SYSTEM VERIFY: The user asked to save/apply/submit, and commit button(s) {} are still visible in the window, yet no save/apply/submit action was executed in this turn. Click the commit button (or verify it was saved) before finishing.",
            preview
        ));
    }

    // 2. Pure-visual / `<canvas>` window (0-UIA): after >= 2 clicks/drags with no commit click.
    // If the prompt also specifies a multi-subgoal visual checklist (sliders, toggles, colors,
    // connections), combine the item-by-item check right here so the single per-turn verify nudge
    // catches BOTH out-of-range slider/toggle values AND an unclicked Save/Apply/Export button.
    if visual_only_window && visual_mutations >= 2 {
        if prompt_requires_multi_subgoal_visual_audit(prompt) {
            return Some(
                "SYSTEM VERIFY: Before concluding this multi-step visual task, inspect the LATEST screenshot item-by-item against EVERY requirement in the user's request — verify every numeric slider readout is strictly inside the requested range, every toggle/checkbox/color/arrow matches, AND confirm the Save/Apply/Submit/Export button was clicked (and shows saved/applied). Fix any out-of-range or uncommitted item immediately before replying."
                    .to_string(),
            );
        }
        return Some(
            "SYSTEM VERIFY: The user explicitly asked to save/apply/submit, and your recent visual clicks/drags did not include a Save/Apply/Submit click yet. Inspect the latest screenshot carefully and click the Save/Apply/Submit button if changes are not committed yet."
                .to_string(),
        );
    }

    None
}

/// Catch premature completion claims when a visual turn mutated the UI/canvas after its
/// last screenshot and has not yet visually inspected the resulting state (e.g. clicking
/// OK/Apply in a modal dialog without looking back at the updated main canvas, or running
/// `draw_path` authorized by a cross-turn `SavedWindowShot` when the post-action
/// auto-screenshot did not succeed).
pub fn check_unseen_visual_mutation(
    candidate_reply: &str,
    took_screenshot_this_turn: bool,
    action_since_last_shot: bool,
    visual_mutations: usize,
    edited_gui_content: bool,
) -> Option<String> {
    if !took_screenshot_this_turn
        || !action_since_last_shot
        || (visual_mutations == 0 && !edited_gui_content)
        || FAILURE_OR_REFUSAL_RE.is_match(candidate_reply)
    {
        return None;
    }
    Some(
        "SYSTEM VERIFY: You performed UI/visual edits after your last screenshot and have not inspected the updated screen yet. Call screenshot() once to visually verify whether the requested change actually took effect (and no unintended selections or artifacts remain) before declaring completion."
            .to_string(),
    )
}

pub(crate) struct FinalVerifyInput<'a> {
    pub prompt: &'a str,
    pub candidate_reply: &'a str,
    pub steps_count: usize,
    pub edited_gui_content: bool,
    pub saw_explicit_save_after_edit: bool,
    pub visual_only_window: bool,
    pub visual_mutations: usize,
    pub commit_action_performed: bool,
    pub took_screenshot_this_turn: bool,
    pub used_saved_draw_shot: bool,
    pub action_since_last_shot: bool,
    pub active_window_title: Option<&'a str>,
    pub ctrl_map: &'a BTreeMap<String, String>,
    pub default_cwd: Option<&'a str>,
    pub open_doc_paths: &'a [String],
    pub turn_started_sys: SystemTime,
}

/// Run all end-of-turn final-state verifiers in priority order, returning at most one
/// actionable verification nudge.
pub(crate) fn evaluate_final_verification(input: &FinalVerifyInput<'_>) -> Option<String> {
    // 1. Deterministic arithmetic audit applies even on read-only turns (e.g. chart reading).
    if let Some(nudge) = check_reply_arithmetic(input.candidate_reply) {
        return Some(nudge);
    }
    if input.steps_count == 0 {
        return None;
    }

    // 2. Active window still shows unsaved `*` / `●` / `[Modified]` marker after GUI edits.
    if input.edited_gui_content
        && !input.saw_explicit_save_after_edit
        && PROMPT_SAVE_OR_WRITE_RE.is_match(input.prompt)
        && !FAILURE_OR_REFUSAL_RE.is_match(input.candidate_reply)
    {
        if let Some(title) = input.active_window_title {
            if title_has_unsaved_indicator(title) {
                return Some(format!(
                    "SYSTEM VERIFY: The active window \"{}\" still displays an unsaved/modified indicator (e.g. leading '*' or '●'). Press Ctrl+S or click Save and confirm the document is saved before concluding.",
                    title
                ));
            }
        }
    }

    // 3. Explicitly requested output files exist and were modified during this turn.
    if let Some(nudge) = check_requested_file_artifacts(
        input.prompt,
        input.candidate_reply,
        input.default_cwd,
        input.open_doc_paths,
        input.turn_started_sys,
    ) {
        return Some(nudge);
    }

    // 4. Unclicked Save/Apply/Submit/Confirm button after UI mutations.
    if let Some(nudge) = check_uncommitted_ui_action(
        input.prompt,
        input.candidate_reply,
        input.ctrl_map,
        input.visual_only_window,
        input.visual_mutations,
        input.commit_action_performed,
    ) {
        return Some(nudge);
    }

    // 5. Multi-subgoal pure-visual checklist audit before declaring victory.
    if let Some(nudge) = check_multi_subgoal_visual_checklist(
        input.prompt,
        input.candidate_reply,
        input.visual_only_window,
        input.visual_mutations,
    ) {
        return Some(nudge);
    }

    // 6. Visual turn mutated UI/canvas after its last screenshot without inspecting the result
    // (including turns that drew via a cross-turn SavedWindowShot whose auto-screenshot failed).
    if let Some(nudge) = check_unseen_visual_mutation(
        input.candidate_reply,
        input.took_screenshot_this_turn || input.used_saved_draw_shot,
        input.action_since_last_shot,
        input.visual_mutations,
        input.edited_gui_content,
    ) {
        return Some(nudge);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arithmetic_check_catches_c18_subtraction_slip_and_inline_equations() {
        let c18 = "差值是 29（B组第三季度 84 − A组第一季度 28）。";
        let err = check_reply_arithmetic(c18).expect("must catch 84 - 28 != 29");
        assert!(err.contains("56"), "err={}", err);

        let c18_ok = "差值是 56（B组第三季度 84 − A组第一季度 28）。";
        assert!(check_reply_arithmetic(c18_ok).is_none());

        let eq_bad = "计算结果为 123 + 456 = 589。";
        let err2 = check_reply_arithmetic(eq_bad).expect("must catch 123+456 != 589");
        assert!(err2.contains("579"), "err={}", err2);

        let eq_ok = "计算结果为 123 + 456 = 579。";
        assert!(check_reply_arithmetic(eq_ok).is_none());

        // Unsigned difference order (28 - 84 vs 56) is acceptable
        assert!(check_reply_arithmetic("相差 56（28 − 84）").is_none());
    }

    #[test]
    fn arithmetic_check_ignores_dates_codes_approximations_and_chains() {
        assert!(check_reply_arithmetic("发布日期 2026-12-28，版本 v0.2.0。").is_none());
        assert!(check_reply_arithmetic("合同编号 QL-2026-09 已导出，耗时 10-20s。").is_none());
        assert!(check_reply_arithmetic("约等于 10 / 3 ≈ 3.33。").is_none());
        assert!(check_reply_arithmetic("连加 1 + 2 + 3 = 6。").is_none());
    }

    #[test]
    fn unsaved_title_detector_matches_standard_editor_markers() {
        assert!(title_has_unsaved_indicator("*release_summary.txt - Notepad"));
        assert!(title_has_unsaved_indicator("● notes.md - Visual Studio Code"));
        assert!(title_has_unsaved_indicator("report.odt [Modified] - LibreOffice Writer"));
        assert!(title_has_unsaved_indicator("草稿（已修改）"));
        assert!(!title_has_unsaved_indicator("release_summary.txt - Notepad"));
        assert!(!title_has_unsaved_indicator("* starred repo - GitHub"));
    }

    #[test]
    fn requested_output_files_separates_read_inputs_from_write_targets() {
        let p = "读取 release_brief.txt 的内容，整理后保存到 release_summary.txt。";
        assert_eq!(
            extract_requested_output_files(p),
            vec!["release_summary.txt".to_string()]
        );

        let p2 = "只查看 report.md 里的第二段。";
        assert!(extract_requested_output_files(p2).is_empty());

        let p3 = "把汇总写入 summary.md 并导出为 report.pdf";
        assert_eq!(
            extract_requested_output_files(p3),
            vec!["summary.md".to_string(), "report.pdf".to_string()]
        );
    }

    #[test]
    fn file_artifact_freshness_catches_missing_and_stale_files() {
        let dir = std::env::temp_dir().join(format!("kvdive-fv-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let stale = dir.join("release_summary.txt");
        std::fs::write(&stale, "old content").unwrap();

        let future_turn_start = SystemTime::now() + Duration::from_secs(10);
        let prompt = "读取 release_brief.txt 并保存到 release_summary.txt";
        let stale_nudge = check_requested_file_artifacts(
            prompt,
            "已保存 release_summary.txt。",
            dir.to_str(),
            &[],
            future_turn_start,
        );
        assert!(stale_nudge.is_some(), "stale unmodified target must be flagged");

        let fresh_turn_start = SystemTime::now() - Duration::from_secs(1);
        std::fs::write(&stale, "updated content").unwrap();
        let fresh_res = check_requested_file_artifacts(
            prompt,
            "已保存 release_summary.txt。",
            dir.to_str(),
            &[],
            fresh_turn_start,
        );
        assert!(fresh_res.is_none(), "freshly updated file must pass");

        let missing_nudge = check_requested_file_artifacts(
            "请导出到 missing_out.csv",
            "已导出。",
            dir.to_str(),
            &[],
            fresh_turn_start,
        );
        assert!(missing_nudge.is_some(), "missing output file must be flagged");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uncommitted_ui_check_catches_unclicked_save_in_uia_and_canvas() {
        let mut ctrls = BTreeMap::new();
        ctrls.insert("b1".into(), r#"[b1] Button "Save" @(820,910)"#.into());
        ctrls.insert("b2".into(), r#"[b2] Button "Cancel" @(700,910)"#.into());

        // UIA window with Save visible and never clicked
        let nudge = check_uncommitted_ui_action(
            "把亮度调到 80 并点击保存",
            "已调整完成。",
            &ctrls,
            false,
            0,
            false,
        );
        assert!(nudge.as_deref().is_some_and(|s| s.contains("\"Save\"")));

        // Once commit was performed -> passes cleanly
        assert!(check_uncommitted_ui_action(
            "把亮度调到 80 并点击保存",
            "已保存。",
            &ctrls,
            false,
            0,
            true
        )
        .is_none());

        // Pure-visual 0-UIA canvas (`T5` class): 2+ visual mutations without Save click
        let canvas_nudge = check_uncommitted_ui_action(
            "把两个滑块调好、打开三个开关并点击 Save 保存",
            "全部设置已完成。",
            &BTreeMap::new(),
            true,
            5,
            false,
        );
        assert!(canvas_nudge.is_some());
    }

    #[test]
    fn bidirectional_output_file_extraction_catches_tab_switch_then_append_and_save() {
        let w3_like = "We have three open windows: File Explorer (with 'release_brief.txt' selected), Browser ('Release Portal'), and Editor ('release_summary.txt'). First open 'release_brief.txt' to read the Ticket ID. Then switch to the 'release_summary.txt' tab/window, append a clean summary containing the exact Ticket ID and '已核对', and save the file with Ctrl+S.";
        assert_eq!(
            extract_requested_output_files(w3_like),
            vec!["release_summary.txt".to_string()]
        );

        let zh_like = "先打开 report_in.txt 查看数据，再切换到 summary_out.md 标签页追加结论并保存。";
        assert_eq!(
            extract_requested_output_files(zh_like),
            vec!["summary_out.md".to_string()]
        );
    }

    #[test]
    fn multi_subgoal_visual_checklist_targets_complex_visual_edits_only() {
        let w1_t1 = "First, fix the existing 'Gateway' node's color from Red to Green. Then switch to 'Add Box', select Amber, click the slot, and type 'Cache' then press Enter.";
        let w1_t2 = "Now finish the diagram: switch to 'Connect' tool and add both missing directed arrows (Gateway -> Cache, and Cache -> DB). Finally, click 'Align Row' and then click 'Export'.";
        let t5 = "Adjust the calibration panel: set Brightness to 75, set Contrast to 30, turn HDR ON and Denoise OFF, and click Save Preset.";
        let simple = "Click the green Start button.";

        assert!(prompt_requires_multi_subgoal_visual_audit(w1_t1));
        assert!(prompt_requires_multi_subgoal_visual_audit(w1_t2));
        assert!(prompt_requires_multi_subgoal_visual_audit(t5));
        assert!(!prompt_requires_multi_subgoal_visual_audit(simple));

        assert!(check_multi_subgoal_visual_checklist(w1_t2, "Done.", true, 5).is_some());
        // Does not fire on UIA windows, low mutation counts, or honest failure replies
        assert!(check_multi_subgoal_visual_checklist(w1_t2, "Done.", false, 5).is_none());
        assert!(check_multi_subgoal_visual_checklist(w1_t2, "Done.", true, 2).is_none());
        assert!(check_multi_subgoal_visual_checklist(
            w1_t2,
            "I was unable to finish because the canvas froze.",
            true,
            5
        )
        .is_none());
    }

    #[test]
    fn unseen_visual_mutation_check_requires_post_edit_screenshot() {
        // Visual edit followed by uninspected commit -> must nudge to call screenshot()
        assert!(check_unseen_visual_mutation("已完成调整！", true, true, 3, true).is_some());
        // Already inspected post-edit screenshot -> passes cleanly
        assert!(check_unseen_visual_mutation("已完成调整！", true, false, 3, true).is_none());
        // Non-visual UIA turn -> passes cleanly
        assert!(check_unseen_visual_mutation("已完成调整！", false, true, 0, true).is_none());
        // Honest failure/refusal reply -> passes cleanly
        assert!(check_unseen_visual_mutation("未能完成修改，工具报错。", true, true, 3, true).is_none());
    }

    #[test]
    fn evaluate_final_verification_guards_saved_draw_shot_when_auto_shot_missing() {
        let ctrl_map = BTreeMap::new();
        let make_input = |used_saved_draw_shot: bool,
                          action_since_last_shot: bool,
                          visual_mutations: usize| FinalVerifyInput {
            prompt: "在画布上再画一个圆",
            candidate_reply: "已完成绘制！",
            steps_count: 1,
            edited_gui_content: true,
            saw_explicit_save_after_edit: false,
            visual_only_window: false,
            visual_mutations,
            commit_action_performed: false,
            took_screenshot_this_turn: false,
            used_saved_draw_shot,
            action_since_last_shot,
            active_window_title: None,
            ctrl_map: &ctrl_map,
            default_cwd: None,
            open_doc_paths: &[],
            turn_started_sys: SystemTime::now(),
        };

        // Turn 2 drew via cross-turn SavedWindowShot and post-action auto-screenshot failed ->
        // must still guard against unverified completion claims.
        let nudge = evaluate_final_verification(&make_input(true, true, 1))
            .expect("saved draw_path without post-action screenshot must trigger SYSTEM VERIFY");
        assert!(nudge.contains("screenshot()"), "nudge={nudge}");

        // Once post-action screenshot succeeds (`action_since_last_shot == false`), passes cleanly.
        assert!(evaluate_final_verification(&make_input(true, false, 1)).is_none());

        // Non-visual UIA edit turn (`used_saved_draw_shot == false`, `visual_mutations == 0`) stays unaffected.
        assert!(evaluate_final_verification(&make_input(false, true, 0)).is_none());
    }
}
