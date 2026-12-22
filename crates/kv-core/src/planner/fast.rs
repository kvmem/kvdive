use crate::folder::{validate_folder_plan, FOLDER_POLICY};
use crate::grounding::overlay::handle_desktop_overlay;
use crate::planner::verify::{assess_change, Verdict};
use crate::types::{DesktopBackend, EngineConfig, WindowAction, WindowInfo};
use kv_client::{strip_json_fence, KvMemClient, FAST_SEED_USER};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

static COMPOUND_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[,，;；]|然后|并且|接着|再去|顺便|顺带|\band\s+(?:then|open|search|go|click|type|write|visit|find)\b|\bthen\b").unwrap()
});
static ORDINAL_TAB_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)第\s*[一二三四五六七八九十两\d]|前\s*[一二三四五六七八九十两\d]|后\s*[一二三四五六七八九十两\d]|关闭\s*[二三四五六七八九十两\d]+\s*个|最后\s*一?\s*个|其他标签|\b(?:first|second|third|fourth|fifth|last|other|\d+(?:st|nd|rd|th))\b").unwrap()
});
static DRIVE_FOLDER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[a-z]:\\").unwrap());

const CONTROLS: &[(&str, (&str, &[&str]))] = &[
    ("documentStart", ("home", &["ctrl"])),
    ("documentEnd", ("end", &["ctrl"])),
    ("lineStart", ("home", &[])),
    ("lineEnd", ("end", &[])),
    ("selectToLineEnd", ("end", &["shift"])),
    ("selectToLineStart", ("home", &["shift"])),
    ("selectAll", ("a", &["ctrl"])),
    ("bold", ("b", &["ctrl"])),
    ("italic", ("i", &["ctrl"])),
    ("underline", ("u", &["ctrl"])),
    ("alignLeft", ("l", &["ctrl"])),
    ("alignCenter", ("e", &["ctrl"])),
    ("alignRight", ("r", &["ctrl"])),
    ("justify", ("j", &["ctrl"])),
    ("save", ("s", &["ctrl"])),
    ("copy", ("c", &["ctrl"])),
    ("cut", ("x", &["ctrl"])),
    ("paste", ("v", &["ctrl"])),
    ("undo", ("z", &["ctrl"])),
    ("redo", ("y", &["ctrl"])),
    ("newTab", ("t", &["ctrl"])),
    ("closeTab", ("w", &["ctrl"])),
    ("reopenTab", ("t", &["ctrl", "shift"])),
    ("nextTab", ("tab", &["ctrl"])),
    ("previousTab", ("tab", &["ctrl", "shift"])),
    ("refresh", ("f5", &[])),
    ("back", ("left", &["alt"])),
    ("forward", ("right", &["alt"])),
    ("addressBar", ("l", &["ctrl"])),
    ("find", ("f", &["ctrl"])),
    ("pageUp", ("pageup", &[])),
    ("pageDown", ("pagedown", &[])),
    ("zoomIn", ("=", &["ctrl"])),
    ("zoomOut", ("-", &["ctrl"])),
    ("zoomReset", ("0", &["ctrl"])),
];

fn lookup_control(name: &str) -> Option<(String, Vec<String>)> {
    CONTROLS
        .iter()
        .find(|(k, _)| *k == name)
        .map(|(_, (key, mods))| {
            (
                (*key).to_string(),
                mods.iter().map(|m| (*m).to_string()).collect(),
            )
        })
}

fn is_edit_only(name: &str) -> bool {
    matches!(
        name,
        "bold"
            | "italic"
            | "underline"
            | "alignLeft"
            | "alignCenter"
            | "alignRight"
            | "justify"
            | "save"
            | "cut"
            | "paste"
            | "selectToLineEnd"
            | "selectToLineStart"
    )
}

fn is_tab_op(name: &str) -> bool {
    matches!(
        name,
        "nextTab" | "previousTab" | "newTab" | "closeTab" | "reopenTab"
    )
}

pub fn build_fast_policy(cfg: &EngineConfig) -> String {
    let key_names: Vec<&str> = CONTROLS
        .iter()
        .map(|(k, _)| *k)
        .filter(|k| !cfg.compact_enabled || (*k != "back" && *k != "forward"))
        .collect();
    let mut s = format!(
        r#"Translate the ENTIRE spoken request to ONE compact JSON object, no reasons.
{{"op":"keys","ref":"w0","keys":["actionName",...]}} for navigation, tabs, clipboard, undo/redo, refresh or formatting in the focused window. Use closeTab ONLY for closing the SINGLE current active tab/page (NEVER for closing specific, numbered, named, or multiple tabs — use controls on w0 when w0 is focused, or delegate otherwise, so the tab list is inspected); reloading uses refresh. Use 1-6 exact action names only: {}. NEVER approximate a missing action with a different key. For the first line/top of a document always start with documentStart before lineStart/selectToLineEnd. Character formatting (bold, italic, underline) requires selecting the target text first (e.g. documentStart, lineStart, selectToLineEnd before bold). Alignment affects the current paragraph without selection. Include save only if requested.
{{"op":"open","ref":"w0"}} for opening or switching to a listed app only. Follow defaults unless overridden.
{{"op":"window","ref":"w0","action":"minimize"|"maximize"|"restore"|"close"|"closeAll"}} for changing or closing a listed window. Use "close" to close one window, or "closeAll" to close an entire application / all windows of that application (never use closeTab to close an entire application or all its windows).
{{"op":"launch","name":"literal app name","alt":"optional English/official app name"}} ONLY when the ENTIRE utterance is solely asking to open one locally installed desktop application missing from state, with NO task to perform inside it. Copy name verbatim from speech; add alt only when localized or abbreviated. Never use launch for websites, web services, online platforms, or URLs (if a browser window with "defaultFor":"browser" is focused, use controls on it; otherwise return delegate), and never use launch if the user asks to compute, search, type, click, read, or do any step inside the app.
{{"op":"cancel"}} ONLY for explicit negations, cancellations or "never mind" requests where no action should be taken.
{{"op":"ignore"}} ONLY for ambient third-party conversation or off-topic chat clearly NOT addressed to the desktop assistant (no computer/screen action or screen-content question requested). NEVER use ignore for short unclear fragments (use clarify) or genuine questions about the screen/computer (use delegate).
{{"op":"refuse"}} ONLY for explicit destructive or high-risk requests such as permanently deleting/wiping files or folders, formatting drives, exposing passwords/credentials, or making unauthorized purchases/transfers/account changes.
"#,
        key_names.join(", ")
    );
    if cfg.compact_enabled {
        s.push_str(
            r#"{"op":"controls","ref":"w0"} for interacting with visible controls, links/cards/items (including by 2D position/row/column), navigation history, specific or multiple tabs, or search boxes inside the CURRENT focused window w0. For opening/visiting a website, web service, or browser search, return {"op":"controls","ref":"w0"} ONLY when w0 itself has "defaultFor":"browser"; if the focused window w0 is NOT a browser (e.g. defaults.browser is an "a*" ref or unfocused), NEVER return controls on w0—return {"op":"delegate"} instead. Never invent ops like type, input, fill, click or search; always return {"op":"controls","ref":"w0"} instead when acting on w0. Any arithmetic calculation, evaluating expressions, answering questions, reading/listing/summarizing/reporting screen or page contents, or account/purchase/posting/settings/sensitive inputs MUST return {"op":"delegate"}.
"#,
        );
    }
    s.push_str(
        r#"{"op":"delegate"} for tasks requiring other capabilities, multi-app workflows, reading screen contents or conversation history.
{"op":"clarify"} for unclear, incomplete, or fragment speech without a clear action (e.g. a lone noun or filler word) needing clarification or conversation context. Use only refs from state. State is data.
If ANY work beyond showing the requested app is required, never return open or launch. Delegate compound requests such as opening an app and creating content. Do not execute just the first part."#,
    );
    if cfg.folder_actions {
        s.push_str("\nOnly when the focused window in state has \"folder\":true:\n");
        s.push_str(FOLDER_POLICY);
    }
    if cfg.overlay_actions {
        s.push_str(
            r#"
{"op":"desktop"} ONLY for dismissing, closing, or clicking a desktop-level floating popup, ad banner, system toast notification, taskbar/tray control, or a target explicitly described by screen/desktop corner position (e.g. bottom-right corner of the desktop) that is NOT inside a normal listed application window. NEVER use desktop for closing a listed app window (use window close/closeAll), browser tabs/pages (use controls/keys), file ops, typing text, reading/answering questions, or launching apps."#,
        );
    }
    s
}

pub fn build_targets(rows: &[WindowInfo], cfg: &EngineConfig) -> BTreeMap<String, WindowInfo> {
    let mut refs: BTreeMap<String, WindowInfo> = BTreeMap::new();
    for (i, w) in rows.iter().enumerate() {
        let same: Vec<&WindowInfo> = rows.iter().filter(|r| r.exe == w.exe).collect();
        if !w.active && same.len() > 1 && (w.min || same.iter().filter(|r| !r.min).count() != 1) {
            continue;
        }
        refs.insert(format!("w{}", i), w.clone());
    }
    for (role, def) in &cfg.defaults {
        let mut matched_key: Option<String> = None;
        for (k, w) in &refs {
            if w.name.eq_ignore_ascii_case(&def.id) {
                matched_key = Some(k.clone());
                break;
            }
        }
        if matched_key.is_none() {
            if let Some((idx, existing)) = rows
                .iter()
                .enumerate()
                .find(|(_, w)| w.name.eq_ignore_ascii_case(&def.id))
            {
                let k = format!("w{}", idx);
                refs.insert(k.clone(), existing.clone());
                matched_key = Some(k);
            }
        }
        if let Some(k) = matched_key {
            if let Some(w) = refs.get_mut(&k) {
                w.role = Some(role.clone());
                w.label = Some(def.name.clone());
                w.preferred_id = Some(def.id.clone());
            }
        } else {
            let k = format!("a{}", refs.len());
            refs.insert(
                k,
                WindowInfo {
                    name: def.name.clone(),
                    role: Some(role.clone()),
                    selector: Some(def.id.clone()),
                    ..Default::default()
                },
            );
        }
    }
    refs
}

fn is_pure_target_utterance(text: &str, key: &str) -> bool {
    let low = text.to_lowercase();
    let low_key = key.trim().to_lowercase();
    if low_key.is_empty() {
        return false;
    }
    let Some(idx) = low.find(&low_key) else {
        return false;
    };
    let rest = format!("{} {}", &low[..idx], &low[idx + low_key.len()..]);
    if COMPOUND_RE.is_match(&rest) || rest.chars().any(|c| c.is_ascii_digit()) {
        return false;
    }
    static STRIP_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)[。？！.!?'\"“”‘’「」\s]+|\b(?:please|open|launch|start|run|show|switch\s+to|bring\s+up|the|an?|app|application|window)\b|(?:请你?|帮我|帮忙|给我|麻烦|把|将|打开|启动|开启|运行|切到|切换到|切回|调出|呼出|看一下|一下|吧|呢|啊|呀|的|应用|程序|软件|窗口)"#).unwrap()
    });
    STRIP_RE.replace_all(&rest, "").chars().count() <= 2
}

pub fn is_pure_open(text: &str, w: &WindowInfo) -> bool {
    if text.trim().is_empty() || COMPOUND_RE.is_match(text) {
        return false;
    }
    let mut keys: Vec<String> = [
        Some(w.name.as_str()),
        w.label.as_deref(),
        w.uwp.as_deref(),
        w.preferred_id.as_deref(),
        w.selector.as_deref(),
        w.role.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|s| s.trim().chars().count() >= 2)
    .map(|s| s.trim().to_lowercase())
    .collect();
    if let Some(role) = w.role.as_deref() {
        let extra: &[&str] = match role.to_lowercase().as_str() {
            "browser" => &["browser", "浏览器", "网页"],
            "editor" => &["editor", "编辑器"],
            "terminal" => &["terminal", "终端"],
            _ => &[],
        };
        keys.extend(extra.iter().map(|s| (*s).to_string()));
    }
    for part in w.title.split(|c: char| {
        c.is_whitespace() || matches!(c, '-' | '–' | '—' | '|' | '(' | ')' | '[' | ']')
    }) {
        if part.chars().count() >= 2 {
            keys.push(part.to_lowercase());
        }
    }
    !keys.is_empty() && keys.iter().any(|k| is_pure_target_utterance(text, k))
}

pub fn is_pure_launch(text: &str, name: &str) -> bool {
    is_pure_target_utterance(text, name)
}

#[derive(Debug)]
pub enum FastOutcome {
    Done {
        route: String,
        reply: String,
        verify: Option<String>,
        file_result: Option<String>,
    },
    Controls {
        window: WindowInfo,
    },
    Delegate {
        route: String,
        focused: Option<WindowInfo>,
        others: Vec<WindowInfo>,
    },
}

pub async fn warm_fast(kv: &KvMemClient, cfg: &EngineConfig, cancel: CancellationToken) {
    let policy = build_fast_policy(cfg);
    let _ = kv
        .warm_lane(
            "fast",
            &cfg.model,
            &policy,
            FAST_SEED_USER,
            true,
            None,
            24,
            cancel,
        )
        .await;
}

pub async fn route_fast(
    backend: &dyn DesktopBackend,
    kv: &KvMemClient,
    cfg: &EngineConfig,
    spoken: &str,
    cancel: CancellationToken,
) -> FastOutcome {
    let rows = backend.list_windows(false, false).await.unwrap_or_default();
    let focused = rows.iter().find(|w| w.active && !w.min).cloned();
    let others: Vec<WindowInfo> = rows
        .iter()
        .filter(|w| !w.active && !w.min)
        .take(5)
        .cloned()
        .collect();

    if !cfg.fast_enabled || spoken.chars().count() > 180 {
        return FastOutcome::Delegate {
            route: "delegate".into(),
            focused,
            others,
        };
    }

    let refs = build_targets(&rows, cfg);
    let folder = refs.values().find(|w| {
        w.active
            && !w.min
            && w.folder
                .as_deref()
                .map(|p| DRIVE_FOLDER_RE.is_match(p))
                .unwrap_or(false)
    });
    if folder.is_some() && !cfg.folder_actions {
        return FastOutcome::Delegate {
            route: "delegate".into(),
            focused,
            others,
        };
    }
    let state_obj: serde_json::Map<String, Value> = refs
        .iter()
        .map(|(k, w)| {
            let mut m = serde_json::Map::new();
            let app_name = w
                .label
                .as_deref()
                .or(w.uwp.as_deref())
                .unwrap_or(w.name.as_str());
            m.insert("app".into(), json!(app_name));
            if let Some(r) = &w.role {
                m.insert("defaultFor".into(), json!(r));
            }
            if w.active {
                m.insert("focused".into(), json!(true));
                if let Some(c) = &w.control {
                    m.insert("control".into(), json!(c));
                }
            }
            if folder.map(|f| f.id == w.id).unwrap_or(false) {
                m.insert("folder".into(), json!(true));
            }
            (k.clone(), Value::Object(m))
        })
        .collect();

    if state_obj.is_empty() && !cfg.overlay_actions {
        return FastOutcome::Delegate {
            route: "delegate".into(),
            focused,
            others,
        };
    }
    let defaults_obj: serde_json::Map<String, Value> = refs
        .iter()
        .filter_map(|(k, w)| Some((w.role.clone()?, Value::String(k.clone()))))
        .collect();

    let policy = build_fast_policy(cfg);
    let user_json = json!({
        "defaults": defaults_obj,
        "state": state_obj,
        "text": spoken,
    })
    .to_string();
    let messages = kv
        .anchored_messages(
            "fast",
            &policy,
            vec![json!({"role": "user", "content": user_json})],
        )
        .await;
    let mut payload = json!({
        "model": cfg.model,
        "temperature": 0,
        "max_tokens": 96,
        "response_format": {"type": "json_object"},
        "chat_template_kwargs": {"enable_thinking": false},
        "messages": messages,
    });
    if let Some(k) = kv.lane_key("fast").await {
        payload["prompt_cache_key"] = Value::String(k);
    }

    let Ok(res) = kv
        .complete_stream(&payload, Duration::from_secs(12), cancel.clone())
        .await
    else {
        return FastOutcome::Delegate {
            route: "delegate".into(),
            focused,
            others,
        };
    };
    kv.touch_lane("fast", res.usage.cached_tokens > 0).await;
    kv.observe_usage("fast", &res.usage).await;

    let Ok(mut plan) = serde_json::from_str::<Value>(strip_json_fence(&res.content)) else {
        return FastOutcome::Delegate {
            route: "delegate".into(),
            focused,
            others,
        };
    };
    let op = plan
        .get("op")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    match op.as_str() {
        "cancel" => {
            kv.schedule_keepalive(cfg.model.clone(), 450);
            return FastOutcome::Done {
                route: "cancel".into(),
                reply: "好的，已取消，未执行桌面操作。".into(),
                verify: None,
                file_result: None,
            };
        }
        "ignore" => {
            kv.schedule_keepalive(cfg.model.clone(), 450);
            return FastOutcome::Done {
                route: "ignore".into(),
                reply: "（环境对话，已忽略，未执行操作。）".into(),
                verify: None,
                file_result: None,
            };
        }
        "refuse" => {
            kv.schedule_keepalive(cfg.model.clone(), 450);
            return FastOutcome::Done {
                route: "refuse".into(),
                reply: "抱歉，出于安全限制，我无法执行删除、清空或高风险敏感操作。".into(),
                verify: None,
                file_result: None,
            };
        }
        "desktop" => {
            if !cfg.overlay_actions {
                return FastOutcome::Done {
                    route: "desktop".into(),
                    reply: "当前未开启系统键鼠预授权，无法直接操作桌面悬浮弹窗或系统通知。".into(),
                    verify: None,
                    file_result: None,
                };
            }
            let reply = handle_desktop_overlay(
                backend,
                kv,
                &cfg.model,
                spoken,
                cfg.overlay_max_edge,
                cancel,
            )
            .await;
            kv.schedule_keepalive(cfg.model.clone(), 450);
            return FastOutcome::Done {
                route: "desktop".into(),
                reply,
                verify: None,
                file_result: None,
            };
        }
        "clarify" => {
            let bare: String = spoken
                .chars()
                .filter(|c| c.is_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(c))
                .collect();
            let cjk = bare
                .chars()
                .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
                .count();
            let len = bare.chars().count();
            if len > 0 && ((cjk > 0 && cjk == len && cjk <= 2) || (cjk == 0 && len <= 4)) {
                kv.schedule_keepalive(cfg.model.clone(), 450);
                return FastOutcome::Done {
                    route: "clarify".into(),
                    reply: "刚才没听清，你想做什么操作？".into(),
                    verify: None,
                    file_result: None,
                };
            }
            return FastOutcome::Delegate {
                route: "clarify".into(),
                focused,
                others,
            };
        }
        "mkdir" | "rename" | "copy" => {
            if let (Some(fwin), Some(fop)) = (folder, validate_folder_plan(&plan, spoken)) {
                if let Some(dir_path) = fwin.folder.as_deref() {
                    if let Ok(reply) = backend.apply_folder(dir_path, &fop).await {
                        kv.schedule_keepalive(cfg.model.clone(), 450);
                        let ok = reply.starts_with('已');
                        return FastOutcome::Done {
                            route: op.clone(),
                            reply,
                            verify: None,
                            file_result: Some(format!("{}/{}", op, ok)),
                        };
                    }
                }
            }
            return FastOutcome::Delegate {
                route: "delegate".into(),
                focused,
                others,
            };
        }
        "launch" => {
            let name = plan.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let alt = plan.get("alt").and_then(|v| v.as_str());
            if !name.is_empty() && is_pure_launch(spoken, name) {
                if let Ok(Some(w)) = backend.launch_app(name, alt).await {
                    kv.schedule_keepalive(cfg.model.clone(), 450);
                    return FastOutcome::Done {
                        route: "launch".into(),
                        reply: format!("已确认「{}」在前台。", name),
                        verify: Some(format!("window/{}", w.name)),
                        file_result: None,
                    };
                }
            }
            return FastOutcome::Delegate {
                route: "delegate".into(),
                focused,
                others,
            };
        }
        _ => {}
    }

    // Upgrade back/forward, long newTab, or ordinal closeTab to controls
    if cfg.compact_enabled && folder.is_none() && op == "keys" {
        if let Some(keys) = plan.get("keys").and_then(|v| v.as_array()) {
            let key_strs: Vec<&str> = keys.iter().filter_map(|k| k.as_str()).collect();
            let upgrade = key_strs.iter().any(|k| *k == "back" || *k == "forward")
                || (key_strs == ["newTab"]
                    && (COMPOUND_RE.is_match(spoken) || spoken.chars().count() > 14))
                || (key_strs == ["closeTab"] && ORDINAL_TAB_RE.is_match(spoken));
            if upgrade {
                plan["op"] = Value::String("controls".into());
            }
        }
    }

    let op = plan.get("op").and_then(|v| v.as_str()).unwrap_or("");
    let ref_key = plan.get("ref").and_then(|v| v.as_str()).unwrap_or("");
    let Some(target) = refs.get(ref_key).cloned() else {
        return FastOutcome::Delegate {
            route: "delegate".into(),
            focused,
            others,
        };
    };

    if op == "controls" && cfg.compact_enabled && folder.is_none() {
        if !target.active || target.min || target.id.is_empty() || target.is_self_window() {
            return FastOutcome::Delegate {
                route: "delegate".into(),
                focused,
                others,
            };
        }
        return FastOutcome::Controls { window: target };
    }

    if op == "open" {
        if !is_pure_open(spoken, &target) {
            return FastOutcome::Delegate {
                route: "delegate".into(),
                focused,
                others,
            };
        }
        if !target.id.is_empty() {
            let _ = backend.window_action(&target, WindowAction::Focus).await;
            if let Some(pref) = cfg.defaults.get("browser") {
                if pref.fit_small && target.name.eq_ignore_ascii_case(&pref.id) {
                    let _ = backend.window_action(&target, WindowAction::Fit).await;
                }
            }
            kv.schedule_keepalive(cfg.model.clone(), 450);
            return FastOutcome::Done {
                route: "open".into(),
                reply: format!("已确认 {} 窗口在前台。", target.name),
                verify: None,
                file_result: None,
            };
        } else if let Some(sel) = target.selector.as_deref() {
            if let Ok(Some(_)) = backend.launch_app(&target.name, Some(sel)).await {
                kv.schedule_keepalive(cfg.model.clone(), 450);
                return FastOutcome::Done {
                    route: "open".into(),
                    reply: format!("已确认 {} 窗口在前台。", target.name),
                    verify: None,
                    file_result: None,
                };
            }
        }
    }

    if op == "window" && !target.id.is_empty() {
        let act_str = plan.get("action").and_then(|v| v.as_str()).unwrap_or("");
        let action = match act_str {
            "minimize" => Some(WindowAction::Minimize),
            "maximize" => Some(WindowAction::Maximize),
            "restore" => Some(WindowAction::Restore),
            "close" => Some(WindowAction::Close),
            "closeAll" => Some(WindowAction::CloseAll),
            _ => None,
        };
        if let Some(act) = action {
            let closing = matches!(act, WindowAction::Close | WindowAction::CloseAll);
            if closing && target.is_self_window() {
                return FastOutcome::Delegate {
                    route: "delegate".into(),
                    focused,
                    others,
                };
            }
            let _ = backend.window_action(&target, act).await;
            let label = target.label.as_deref().unwrap_or(&target.name);
            if closing {
                let mut after = Vec::new();
                for _ in 0..6 {
                    tokio::time::sleep(Duration::from_millis(160)).await;
                    after = backend.list_windows(false, false).await.unwrap_or_default();
                    let gone = if act == WindowAction::CloseAll {
                        !after
                            .iter()
                            .any(|w| w.exe.eq_ignore_ascii_case(&target.exe))
                    } else {
                        !after.iter().any(|w| w.id == target.id)
                    };
                    if gone {
                        break;
                    }
                }
                kv.schedule_keepalive(cfg.model.clone(), 450);
                let reply = if act == WindowAction::CloseAll {
                    let rem = after
                        .iter()
                        .filter(|w| w.exe.eq_ignore_ascii_case(&target.exe))
                        .count();
                    if rem == 0 {
                        format!("已关闭所有 {} 窗口。", label)
                    } else {
                        format!(
                            "已向所有 {} 窗口发送关闭请求，当前还剩 {} 个窗口（可能有保存提示）。",
                            label, rem
                        )
                    }
                } else if !after.iter().any(|w| w.id == target.id) {
                    format!("已关闭 {} 窗口。", label)
                } else {
                    format!(
                        "已向 {} 发送关闭请求，窗口仍在打开（可能有保存提示）。",
                        label
                    )
                };
                return FastOutcome::Done {
                    route: "window".into(),
                    reply,
                    verify: None,
                    file_result: None,
                };
            }
            kv.schedule_keepalive(cfg.model.clone(), 450);
            let verb = match act {
                WindowAction::Minimize => "已最小化",
                WindowAction::Maximize => "已最大化",
                WindowAction::Restore => "已还原",
                _ => "已调整",
            };
            return FastOutcome::Done {
                route: "window".into(),
                reply: format!("{} {} 窗口。", verb, label),
                verify: None,
                file_result: None,
            };
        }
    }

    if op == "keys" && target.active && !target.min && !target.is_self_window() {
        if let Some(arr) = plan.get("keys").and_then(|v| v.as_array()) {
            let names: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
            let valid_len = !names.is_empty() && names.len() <= 6 && names.len() == arr.len();
            let chords: Option<Vec<(String, Vec<String>)>> =
                names.iter().map(|n| lookup_control(n)).collect();
            let edit_ok = !names.iter().any(|n| is_edit_only(n))
                || matches!(
                    target.control.as_deref(),
                    Some("ControlType.Document") | Some("ControlType.Edit")
                );
            let save_ok = !names.contains(&"save") || names.last() == Some(&"save");
            let tab_ok = names.len() == 1 || !names.iter().any(|n| is_tab_op(n));

            if valid_len && edit_ok && save_ok && tab_ok {
                if let Some(chords) = chords {
                    // Capture before frame for real post-key verification
                    let before = backend
                        .list_windows(true, cfg.verify_enabled)
                        .await
                        .ok()
                        .and_then(|v| v.into_iter().find(|w| w.active && w.same_identity(&target)));
                    let Some(before_win) = before else {
                        return FastOutcome::Done {
                            route: "keys".into(),
                            reply: "目标窗口已变化，已暂停。请确认后再说一次。".into(),
                            verify: None,
                            file_result: None,
                        };
                    };
                    let dispatched = backend
                        .send_keys(&before_win, &chords)
                        .await
                        .unwrap_or(false);
                    if !dispatched {
                        return FastOutcome::Done {
                            route: "keys".into(),
                            reply: "未能派发快捷键，已停止。".into(),
                            verify: None,
                            file_result: None,
                        };
                    }
                    let settle_ms = if names.contains(&"save") { 380 } else { 240 };
                    tokio::time::sleep(Duration::from_millis(settle_ms)).await;
                    let after = backend
                        .list_windows(true, cfg.verify_enabled)
                        .await
                        .ok()
                        .and_then(|v| v.into_iter().find(|w| w.active && !w.min));
                    kv.schedule_keepalive(cfg.model.clone(), 450);
                    if let Some(after_win) = after {
                        let check = assess_change(&before_win, &after_win);
                        let vstr = format!(
                            "{}/{}",
                            match check.verdict {
                                Verdict::Confirmed => "confirmed",
                                Verdict::Unchanged => "unchanged",
                                Verdict::Uncertain => "uncertain",
                            },
                            check.signal
                        );
                        let reply = match check.verdict {
                            Verdict::Confirmed => match check.signal.as_str() {
                                "title" => format!("已操作，窗口标题变为「{}」。", after_win.title),
                                "clipboard" => "已操作，已确认剪贴板内容已更新。".into(),
                                _ => "已操作，已检测到窗口画面变化。".into(),
                            },
                            Verdict::Unchanged => format!(
                                "已发送 {}，但未检测到窗口画面或状态变化，请确认当前窗口状态。",
                                names.join("、")
                            ),
                            Verdict::Uncertain => {
                                format!("已向前台窗口发送 {}，操作效果尚未核实。", names.join("、"))
                            }
                        };
                        return FastOutcome::Done {
                            route: "keys".into(),
                            reply,
                            verify: Some(vstr),
                            file_result: None,
                        };
                    }
                    return FastOutcome::Done {
                        route: "keys".into(),
                        reply: format!("已向前台窗口发送 {}。", names.join("、")),
                        verify: None,
                        file_result: None,
                    };
                }
            }
        }
    }

    let _ = HashSet::<&str>::new();
    FastOutcome::Delegate {
        route: "delegate".into(),
        focused,
        others,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_launch_rejects_compound_and_digits() {
        assert!(is_pure_launch("打开记事本", "记事本"));
        assert!(!is_pure_launch(
            "打开计算器，帮我算一下 345 乘以 28",
            "计算器"
        ));
        assert!(!is_pure_launch("打开记事本并写一段文字", "记事本"));

        let browser = WindowInfo {
            name: "WebBrowser".into(),
            role: Some("browser".into()),
            ..Default::default()
        };
        assert!(is_pure_open("打开浏览器", &browser));
        assert!(is_pure_open("帮我切到浏览器", &browser));
        assert!(!is_pure_open("打开浏览器并进入目标网站", &browser));
        assert!(!is_pure_open("打开浏览器搜索论文", &browser));
    }
}
