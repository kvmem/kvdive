//! Unified foundational working + episodic memory for multi-turn desktop sessions.
//!
//! Tracks two complementary, app-agnostic memory stores owned by `DesktopEngine`:
//! 1. **Working Entity Memory (`entities`)**: automatically records desktop objects
//!    (files with ground-truth OS paths, folders, URLs, windows, worker deliverables)
//!    observed across snapshots and tool executions, transitioning disappeared objects
//!    from `Active`/`Open` to `Closed` while retaining their exact locator.
//! 2. **Unified Episodic Ledger (`episodes`)**: records factual outcomes across ALL
//!    execution tiers (`fast`, `controls`, `agent`, `worker`), including objective
//!    before -> after foreground transitions and concise executed actions.
//!
//! Designed strictly for KV-cache friendliness: renderers are injected only into
//! per-turn dynamic `user` payloads, never into static system prompts or prefilled
//! `turn 1` screen anchors.

use crate::types::WindowInfo;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::path::Path;

const MAX_ENTITIES: usize = 24;
const MAX_EPISODES: usize = 10;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    File,
    Folder,
    Window,
    Url,
    WorkerOutput,
}

impl EntityKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Folder => "folder",
            Self::Window => "window",
            Self::Url => "url",
            Self::WorkerOutput => "artifact",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntityStatus {
    Active,
    Open,
    Closed,
    Produced,
}

impl EntityStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Produced => "produced",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryEntity {
    pub kind: EntityKind,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    pub status: EntityStatus,
    pub first_turn: u64,
    pub last_turn: u64,
    pub seen_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodeEntry {
    pub turn_id: u64,
    pub spoken: String,
    pub route: String,
    pub before_focus: Option<String>,
    pub after_focus: Option<String>,
    pub actions: Vec<String>,
    pub reply: String,
}

/// Structured, privacy-filtered short-term desktop context handed off from KV-Dive
/// to any external slow-brain harness (DSH, Claude Code, Codex, Antigravity, OpenCode).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContextHandoff {
    pub resumed_session: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_desktop: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_objects: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_desktop_turns: Vec<String>,
}

impl ContextHandoff {
    pub fn is_empty(&self) -> bool {
        self.active_desktop.is_none()
            && self.recent_objects.is_empty()
            && self.recent_desktop_turns.is_empty()
    }

    /// Render a strictly bounded compact text envelope suitable for CLI prompt prefixes.
    pub fn render_compact(&self, max_chars: usize) -> String {
        let mut lines = Vec::new();
        if let Some(ref active) = self.active_desktop {
            lines.push(active.clone());
        }
        if !self.recent_objects.is_empty() {
            lines.push("Recent desktop files/URLs:".into());
            lines.extend(self.recent_objects.iter().cloned());
        }
        if !self.recent_desktop_turns.is_empty() {
            lines.push("Recent desktop turns:".into());
            lines.extend(self.recent_desktop_turns.iter().cloned());
        }
        let header = if self.resumed_session {
            "[KV-Dive live desktop context (resumed slow-brain session)]"
        } else {
            "[KV-Dive live desktop context]"
        };
        let mut body = format!("{}\n{}", header, lines.join("\n"));
        if max_chars > 1 && body.chars().count() > max_chars {
            body = body.chars().take(max_chars - 1).collect();
            body.push('…');
        }
        body
    }
}

#[derive(Debug, Default)]
pub struct SessionMemory {
    turn_counter: u64,
    entities: Vec<MemoryEntity>,
    episodes: VecDeque<EpisodeEntry>,
}

fn clip_clean(s: &str, max_chars: usize) -> String {
    let clean = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = clean.chars().take(max_chars).collect();
    if clean.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn locator_basename(loc: &str) -> String {
    let trimmed = loc.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return String::new();
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| trimmed.to_string())
}

fn normalize_key(s: &str) -> String {
    s.trim().to_lowercase()
}

pub fn describe_focus(rows: &[WindowInfo]) -> Option<String> {
    let fg = rows
        .iter()
        .find(|w| w.active && !w.min && !w.is_self_window())?;
    let title = clip_clean(&fg.title, 64);
    if let Some(p) = fg.doc_path.as_deref().filter(|s| !s.trim().is_empty()) {
        let base = locator_basename(p);
        if !base.is_empty() && !title.to_lowercase().contains(&base.to_lowercase()) {
            return Some(format!("{} ({})", title, base));
        }
    }
    if !title.is_empty() {
        Some(title)
    } else if !fg.name.trim().is_empty() {
        Some(fg.name.trim().to_string())
    } else {
        None
    }
}

impl SessionMemory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.turn_counter = 0;
        self.entities.clear();
        self.episodes.clear();
    }

    pub fn next_turn_id(&mut self) -> u64 {
        self.turn_counter += 1;
        self.turn_counter
    }

    pub fn current_turn_id(&self) -> u64 {
        self.turn_counter
    }

    pub fn entities(&self) -> &[MemoryEntity] {
        &self.entities
    }

    pub fn episodes(&self) -> &VecDeque<EpisodeEntry> {
        &self.episodes
    }

    /// Observe a full desktop window snapshot. Automatically records files (via `doc_path`),
    /// folders (via `folder`), and windows, and transitions previously open/active objects
    /// that disappeared from the snapshot to `EntityStatus::Closed` while preserving their
    /// exact locator path and app metadata.
    pub fn observe_windows(&mut self, rows: &[WindowInfo], turn_id: u64) {
        let mut live_locators: HashSet<(EntityKind, String)> = HashSet::new();
        let mut live_windows: HashSet<(String, String)> = HashSet::new();

        for w in rows {
            if w.is_self_window() {
                continue;
            }
            let status = if w.active && !w.min {
                EntityStatus::Active
            } else {
                EntityStatus::Open
            };
            let app = non_empty(&w.name).map(|s| s.to_string());
            let wid = non_empty(&w.id).map(|s| s.to_string());

            if let Some(doc_path) = w.doc_path.as_deref().and_then(non_empty) {
                let norm = normalize_key(doc_path);
                live_locators.insert((EntityKind::File, norm));
                let label = {
                    let b = locator_basename(doc_path);
                    if !b.is_empty() {
                        clip_clean(&b, 80)
                    } else {
                        clip_clean(&w.title, 80)
                    }
                };
                self.upsert_entity(
                    EntityKind::File,
                    label,
                    Some(doc_path.to_string()),
                    app,
                    wid,
                    status,
                    turn_id,
                );
            } else if let Some(folder) = w.folder.as_deref().and_then(non_empty) {
                let norm = normalize_key(folder);
                live_locators.insert((EntityKind::Folder, norm));
                let label = {
                    let b = locator_basename(folder);
                    if !b.is_empty() {
                        clip_clean(&b, 80)
                    } else {
                        clip_clean(&w.title, 80)
                    }
                };
                self.upsert_entity(
                    EntityKind::Folder,
                    label,
                    Some(folder.to_string()),
                    app,
                    wid,
                    status,
                    turn_id,
                );
            } else if let Some(title) = non_empty(&w.title) {
                let label = clip_clean(title, 80);
                let wid_key = wid.clone().unwrap_or_default();
                live_windows.insert((wid_key, normalize_key(&label)));
                self.upsert_entity(EntityKind::Window, label, None, app, wid, status, turn_id);
            }
        }

        // Transition previously Open/Active entities that are no longer present to Closed.
        for e in &mut self.entities {
            if !matches!(e.status, EntityStatus::Active | EntityStatus::Open) {
                continue;
            }
            let still_present = match e.kind {
                EntityKind::File | EntityKind::Folder => e
                    .locator
                    .as_deref()
                    .map(|l| live_locators.contains(&(e.kind, normalize_key(l))))
                    .unwrap_or(false),
                EntityKind::Window => {
                    let wid_key = e.window_id.clone().unwrap_or_default();
                    live_windows.contains(&(wid_key, normalize_key(&e.label)))
                }
                EntityKind::Url | EntityKind::WorkerOutput => true,
            };
            if !still_present {
                e.status = EntityStatus::Closed;
                e.last_turn = e.last_turn.max(turn_id);
            }
        }

        self.trim_entities();
    }

    /// Record a file or folder touched via tools (`open_file`, `read_file`, `write_file`,
    /// `edit_file`) or produced by a background slow-brain worker.
    pub fn observe_path(
        &mut self,
        path: &str,
        kind: EntityKind,
        app: Option<&str>,
        status: EntityStatus,
        turn_id: u64,
    ) {
        let Some(clean_path) = non_empty(path) else {
            return;
        };
        let label = clip_clean(&locator_basename(clean_path), 80);
        if label.is_empty() {
            return;
        }
        self.upsert_entity(
            kind,
            label,
            Some(clean_path.to_string()),
            app.and_then(non_empty).map(|s| s.to_string()),
            None,
            status,
            turn_id,
        );
        self.trim_entities();
    }

    pub fn observe_url(&mut self, url: &str, label: Option<&str>, turn_id: u64) {
        let Some(clean_url) = non_empty(url) else {
            return;
        };
        let display = label
            .and_then(non_empty)
            .map(|s| clip_clean(s, 80))
            .unwrap_or_else(|| clip_clean(clean_url, 80));
        self.upsert_entity(
            EntityKind::Url,
            display,
            Some(clean_url.to_string()),
            None,
            None,
            EntityStatus::Open,
            turn_id,
        );
        self.trim_entities();
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_entity(
        &mut self,
        kind: EntityKind,
        label: String,
        locator: Option<String>,
        app: Option<String>,
        window_id: Option<String>,
        status: EntityStatus,
        turn_id: u64,
    ) {
        let loc_norm = locator.as_deref().map(normalize_key);
        let lbl_norm = normalize_key(&label);

        let existing = self.entities.iter_mut().find(|e| {
            if let (Some(a), Some(b)) = (&loc_norm, e.locator.as_deref().map(normalize_key)) {
                if a == &b {
                    return true;
                }
            }
            e.kind == kind
                && loc_norm.is_none()
                && e.locator.is_none()
                && normalize_key(&e.label) == lbl_norm
                && (e.window_id == window_id || e.app == app)
        });

        if let Some(e) = existing {
            if !label.is_empty() {
                e.label = label;
            }
            if locator.is_some() {
                e.locator = locator;
            }
            if app.is_some() {
                e.app = app;
            }
            if window_id.is_some() {
                e.window_id = window_id;
            }
            // Prefer keeping File/Folder over generic WorkerOutput if upgraded by live window
            if matches!(kind, EntityKind::File | EntityKind::Folder) {
                e.kind = kind;
            }
            e.status = status;
            e.last_turn = e.last_turn.max(turn_id);
            e.seen_count = e.seen_count.saturating_add(1);
        } else {
            self.entities.push(MemoryEntity {
                kind,
                label,
                locator,
                app,
                window_id,
                status,
                first_turn: turn_id,
                last_turn: turn_id,
                seen_count: 1,
            });
        }
    }

    fn trim_entities(&mut self) {
        if self.entities.len() <= MAX_ENTITIES {
            return;
        }
        // Sort by priority so eviction drops oldest ephemeral windows first, preserving
        // active items and entities with concrete file/folder/URL locators.
        self.entities.sort_by(|a, b| {
            let score = |e: &MemoryEntity| -> (u8, u64) {
                let tier = match (e.status, e.locator.is_some()) {
                    (EntityStatus::Active, true) => 5,
                    (EntityStatus::Closed | EntityStatus::Produced, true) => 4,
                    (EntityStatus::Open, true) => 3,
                    (EntityStatus::Active | EntityStatus::Open, false) => 2,
                    _ => 1,
                };
                (tier, e.last_turn)
            };
            score(b).cmp(&score(a))
        });
        self.entities.truncate(MAX_ENTITIES);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_episode(
        &mut self,
        turn_id: u64,
        spoken: &str,
        route: &str,
        before_focus: Option<String>,
        after_focus: Option<String>,
        actions: Vec<String>,
        reply: &str,
    ) {
        if self.episodes.len() >= MAX_EPISODES {
            self.episodes.pop_front();
        }
        let clean_actions: Vec<String> = actions
            .into_iter()
            .filter(|a| !a.trim().is_empty())
            .take(4)
            .map(|a| clip_clean(&a, 60))
            .collect();
        self.episodes.push_back(EpisodeEntry {
            turn_id,
            spoken: clip_clean(spoken, 96),
            route: route.to_string(),
            before_focus,
            after_focus,
            actions: clean_actions,
            reply: clip_clean(reply, 140),
        });
    }

    fn ranked_objects(&self, limit: usize) -> Vec<&MemoryEntity> {
        let mut refs: Vec<&MemoryEntity> = self.entities.iter().collect();
        refs.sort_by(|a, b| {
            // Prioritize: (1) entities with concrete locators (files/folders/urls),
            // especially recently closed/produced/active ones; (2) recency (last_turn).
            let key = |e: &MemoryEntity| -> (u8, u64, u32) {
                let loc_prio = match (e.locator.is_some(), e.status) {
                    (true, EntityStatus::Closed | EntityStatus::Produced) => 4,
                    (true, EntityStatus::Active) => 3,
                    (true, EntityStatus::Open) => 2,
                    (false, EntityStatus::Closed) => 1,
                    _ => 0,
                };
                (loc_prio, e.last_turn, e.seen_count)
            };
            key(b).cmp(&key(a))
        });
        refs.truncate(limit);
        refs
    }

    /// Compact JSON memory block for Tier 1 `FastRouter` (injected only in dynamic `user`
    /// JSON, preserving static system prompt KV prefix cache). Returns `None` when empty
    /// on turn 1 so cold single-turn requests incur zero extra tokens.
    pub fn render_for_fast(&self) -> Option<Value> {
        let interesting_objects: Vec<Value> = self
            .ranked_objects(6)
            .into_iter()
            .filter(|e| {
                e.locator.is_some() || matches!(e.status, EntityStatus::Closed | EntityStatus::Produced)
            })
            .map(|e| {
                let mut m = serde_json::Map::new();
                m.insert("kind".into(), json!(e.kind.as_str()));
                m.insert("status".into(), json!(e.status.as_str()));
                m.insert("name".into(), json!(e.label));
                if let Some(ref loc) = e.locator {
                    m.insert("path".into(), json!(loc));
                }
                if let Some(ref app) = e.app {
                    m.insert("app".into(), json!(app));
                }
                Value::Object(m)
            })
            .collect();

        let recent_turns: Vec<String> = self
            .episodes
            .iter()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|ep| {
                let focus_note = format_focus_delta(ep.before_focus.as_deref(), ep.after_focus.as_deref());
                if focus_note.is_empty() {
                    format!("#{} \"{}\" -> [{}] {}", ep.turn_id, ep.spoken, ep.route, clip_clean(&ep.reply, 64))
                } else {
                    format!("#{} \"{}\" -> [{}] {}", ep.turn_id, ep.spoken, ep.route, focus_note)
                }
            })
            .collect();

        if interesting_objects.is_empty() && recent_turns.is_empty() {
            return None;
        }
        let mut obj = serde_json::Map::new();
        if !interesting_objects.is_empty() {
            obj.insert("objects".into(), Value::Array(interesting_objects));
        }
        if !recent_turns.is_empty() {
            obj.insert("recent_turns".into(), json!(recent_turns));
        }
        Some(Value::Object(obj))
    }

    /// Rich structured memory summary for Tier 2 `CompactLoop` and Tier 3 `AgentSession`
    /// (injected strictly in dynamic user task messages, never in static system prompts or
    /// `turn 1` prefilled screen anchors).
    pub fn render_for_planner(&self) -> Option<String> {
        let objects = self.ranked_objects(10);
        let has_meaningful_objects = objects
            .iter()
            .any(|e| e.locator.is_some() || matches!(e.status, EntityStatus::Closed | EntityStatus::Produced));
        if !has_meaningful_objects && self.episodes.is_empty() {
            return None;
        }

        let mut lines = vec!["[Session memory]".to_string()];
        if has_meaningful_objects {
            lines.push("[Desktop objects]".to_string());
            for e in objects {
                // Skip generic currently-open windows without locators (already in Desktop context)
                if e.locator.is_none() && matches!(e.status, EntityStatus::Active | EntityStatus::Open) {
                    continue;
                }
                let mut parts = vec![format!("- [{} {}] {}", e.status.as_str(), e.kind.as_str(), e.label)];
                if let Some(ref loc) = e.locator {
                    parts.push(format!("path={:?}", loc));
                }
                if let Some(ref app) = e.app {
                    parts.push(format!("app={}", app));
                }
                parts.push(format!("(turn #{})", e.last_turn));
                lines.push(parts.join(" | "));
            }
        }
        if !self.episodes.is_empty() {
            lines.push("[Recent session turns]".to_string());
            let skip = self.episodes.len().saturating_sub(8);
            for ep in self.episodes.iter().skip(skip) {
                let mut detail = Vec::new();
                let focus_note = format_focus_delta(ep.before_focus.as_deref(), ep.after_focus.as_deref());
                if !focus_note.is_empty() {
                    detail.push(focus_note);
                }
                if !ep.actions.is_empty() {
                    detail.push(format!("actions=[{}]", ep.actions.join(", ")));
                }
                if !ep.reply.is_empty() {
                    detail.push(ep.reply.clone());
                }
                lines.push(format!(
                    "- #{} User: \"{}\" -> [{}] {}",
                    ep.turn_id,
                    ep.spoken,
                    ep.route,
                    detail.join(" | ")
                ));
            }
        }
        if lines.len() <= 1 {
            None
        } else {
            Some(lines.join("\n"))
        }
    }

    /// Build a structured, privacy-safe `ContextHandoff` envelope from KV-Dive's short-term
    /// memory for an external persistent slow-brain harness.
    pub fn build_worker_handoff(&self, resumed_session: bool) -> Option<ContextHandoff> {
        let active_obj = self
            .entities
            .iter()
            .filter(|e| e.status == EntityStatus::Active)
            .max_by_key(|e| (e.locator.is_some(), e.last_turn));
        let active_desktop = active_obj.map(|e| {
            let mut seg = format!("Active desktop: {} ({})", e.label, e.kind.as_str());
            if let Some(ref loc) = e.locator {
                seg.push_str(&format!(" path={:?}", loc));
            }
            if let Some(ref app) = e.app {
                seg.push_str(&format!(" app={}", app));
            }
            seg
        });

        let mut recent_objects = Vec::new();
        for e in self.ranked_objects(8) {
            let Some(ref loc) = e.locator else {
                continue;
            };
            if active_obj.is_some_and(|a| a.locator.as_deref() == Some(loc.as_str())) {
                continue;
            }
            recent_objects.push(format!(
                "- [{} {}] {} ({})",
                e.status.as_str(),
                e.kind.as_str(),
                e.label,
                loc
            ));
            if recent_objects.len() >= 4 {
                break;
            }
        }

        let recent_desktop_turns: Vec<String> = self
            .episodes
            .iter()
            .rev()
            .filter(|ep| ep.route != "worker")
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|ep| {
                let focus_note =
                    format_focus_delta(ep.before_focus.as_deref(), ep.after_focus.as_deref());
                let detail = if !focus_note.is_empty() {
                    focus_note
                } else {
                    clip_clean(&ep.reply, 64)
                };
                format!("- #{} \"{}\" -> {}", ep.turn_id, ep.spoken, detail)
            })
            .collect();

        let env = ContextHandoff {
            resumed_session,
            active_desktop,
            recent_objects,
            recent_desktop_turns,
        };
        if env.is_empty() {
            None
        } else {
            Some(env)
        }
    }

    /// Compact, privacy-safe live desktop context handed off from KV-Dive's short-term
    /// memory to an external persistent slow-brain worker (DSH / Claude Code / Codex /
    /// Antigravity / OpenCode).
    pub fn render_for_worker_handoff(&self, resumed_session: bool) -> Option<String> {
        self.build_worker_handoff(resumed_session)
            .map(|h| h.render_compact(750))
    }
}

fn non_empty(s: &str) -> Option<&str> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

fn format_focus_delta(before: Option<&str>, after: Option<&str>) -> String {
    match (before, after) {
        (Some(b), Some(a)) if b != a => format!("window: {} -> {}", b, a),
        (None, Some(a)) => format!("window: -> {}", a),
        (Some(b), None) => format!("window: {} -> (none)", b),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_win(id: &str, name: &str, title: &str, active: bool, doc_path: Option<&str>) -> WindowInfo {
        WindowInfo {
            id: id.into(),
            pid: 100,
            name: name.into(),
            title: title.into(),
            active,
            doc_path: doc_path.map(|s| s.into()),
            ..Default::default()
        }
    }

    #[test]
    fn entity_transitions_from_active_to_closed_preserving_exact_path() {
        let mut mem = SessionMemory::new();
        assert!(mem.render_for_fast().is_none());
        assert!(mem.render_for_planner().is_none());

        let t1 = mem.next_turn_id();
        mem.observe_windows(
            &[mk_win(
                "w1",
                "soffice.bin",
                "20261225-KV-Dive.pptx - LibreOffice Impress",
                true,
                Some("/home/user/Desktop/20261225-KV-Dive.pptx"),
            )],
            t1,
        );
        assert_eq!(mem.entities().len(), 1);
        assert_eq!(mem.entities()[0].status, EntityStatus::Active);

        // Turn 6: document closed, app returned to Start Center (no doc_path)
        let t6 = mem.next_turn_id();
        mem.observe_windows(&[mk_win("w1", "soffice.bin", "LibreOffice 7.3", true, None)], t6);
        mem.record_episode(
            t6,
            "关闭这个PPT",
            "controls",
            Some("20261225-KV-Dive.pptx - LibreOffice Impress".into()),
            Some("LibreOffice 7.3".into()),
            vec!["click(关闭文档)".into()],
            "已完成操作",
        );

        let closed_file = mem
            .entities()
            .iter()
            .find(|e| e.kind == EntityKind::File)
            .expect("closed file entity retained");
        assert_eq!(closed_file.status, EntityStatus::Closed);
        assert_eq!(
            closed_file.locator.as_deref(),
            Some("/home/user/Desktop/20261225-KV-Dive.pptx")
        );

        let fast = mem.render_for_fast().expect("fast memory populated");
        let fast_s = fast.to_string();
        assert!(fast_s.contains("20261225-KV-Dive.pptx"));
        assert!(fast_s.contains("/home/user/Desktop/20261225-KV-Dive.pptx"));
        assert!(fast_s.contains("closed"));

        let planner = mem.render_for_planner().expect("planner memory populated");
        assert!(planner.contains("[closed file] 20261225-KV-Dive.pptx"));
        assert!(planner.contains("/home/user/Desktop/20261225-KV-Dive.pptx"));
        assert!(planner.contains("window: 20261225-KV-Dive.pptx - LibreOffice Impress -> LibreOffice 7.3"));
    }

    #[test]
    fn closed_located_file_survives_many_ephemeral_window_observations() {
        let mut mem = SessionMemory::new();
        let t1 = mem.next_turn_id();
        mem.observe_windows(
            &[mk_win("w1", "evince", "paper.pdf", true, Some("/tmp/paper.pdf"))],
            t1,
        );
        let t2 = mem.next_turn_id();
        mem.observe_windows(&[], t2);

        for i in 0..35 {
            let tn = mem.next_turn_id();
            mem.observe_windows(
                &[mk_win(&format!("ephem-{}", i), "app", &format!("Win {}", i), true, None)],
                tn,
            );
        }

        assert!(mem.entities().len() <= MAX_ENTITIES);
        assert!(
            mem.entities()
                .iter()
                .any(|e| e.locator.as_deref() == Some("/tmp/paper.pdf") && e.status == EntityStatus::Closed),
            "closed file with real path should outlive noisy unlocated windows"
        );
    }

    #[test]
    fn worker_handoff_is_compact_bounded_and_excludes_worker_echo() {
        let mut mem = SessionMemory::new();
        assert!(mem.render_for_worker_handoff(false).is_none());

        let t1 = mem.next_turn_id();
        mem.observe_windows(
            &[mk_win(
                "w1",
                "soffice.bin",
                "budget.xlsx - LibreOffice Calc",
                true,
                Some("/home/user/docs/budget.xlsx"),
            )],
            t1,
        );
        mem.record_episode(
            t1,
            "打开预算表",
            "fast",
            None,
            Some("budget.xlsx - LibreOffice Calc".into()),
            vec!["launch_app".into()],
            "已打开",
        );
        let t2 = mem.next_turn_id();
        mem.record_episode(
            t2,
            "生成季度报告",
            "worker",
            None,
            None,
            vec!["worker bg-1 completed".into()],
            "已生成 report.md",
        );

        let handoff = mem
            .render_for_worker_handoff(true)
            .expect("handoff should be populated");
        assert!(handoff.contains("[KV-Dive live desktop context (resumed slow-brain session)]"));
        assert!(handoff.contains("/home/user/docs/budget.xlsx"));
        assert!(handoff.contains("打开预算表"));
        assert!(
            !handoff.contains("生成季度报告"),
            "worker handoff should not echo prior worker turns back into the worker"
        );
        assert!(handoff.chars().count() <= 750);
    }
}
