//! Declarative, schema-validated desktop routine & workflow engine.
//!
//! Routines are portable JSON workflow definitions composed of typed parameters,
//! voice/text trigger phrases, safety confirmation gates, pre-edit file snapshots,
//! file assertions, and autonomous desktop agent steps.

use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

static PLACEHOLDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{\s*([A-Za-z0-9_]+)\s*\}\}").unwrap());

fn default_step_timeout_sec() -> u64 {
    120
}

fn default_true() -> bool {
    true
}

/// Supported parameter types for declarative routine inputs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    #[default]
    String,
    Path,
    Integer,
    Boolean,
}

impl ParamType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Path => "path",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
        }
    }

    pub fn validate_value(&self, raw: &str) -> Result<()> {
        match self {
            Self::String => Ok(()),
            Self::Path => {
                if raw.trim().is_empty() {
                    bail!("path parameter must not be empty");
                }
                Ok(())
            }
            Self::Integer => raw
                .trim()
                .parse::<i64>()
                .map(|_| ())
                .map_err(|_| anyhow!("expected integer value, got '{}'", raw)),
            Self::Boolean => match raw.trim().to_ascii_lowercase().as_str() {
                "true" | "false" => Ok(()),
                _ => bail!("expected boolean ('true' or 'false'), got '{}'", raw),
            },
        }
    }
}

/// Declared parameter specification for a [`Routine`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineParam {
    pub name: String,
    #[serde(rename = "type", default)]
    pub param_type: ParamType,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub required: bool,
}

/// One declarative step inside a [`Routine`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RoutineStep {
    /// Run a natural-language desktop agent task with a bounded timeout.
    AgentStep {
        prompt: String,
        #[serde(default = "default_step_timeout_sec")]
        timeout_sec: u64,
    },
    /// Verify a file's existence and optional non-empty payload on disk.
    CheckFile {
        path: String,
        #[serde(default = "default_true")]
        must_exist: bool,
        #[serde(default)]
        non_empty: bool,
    },
    /// Interactive confirmation checkpoint before continuing.
    Confirm { message: String },
    /// Create a SHA-256 pre-edit rollback snapshot of target file paths.
    Snapshot { paths: Vec<String> },
}

/// Reusable, parameterized multi-step desktop workflow definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Routine {
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    #[serde(default)]
    pub triggers: Vec<String>,
    #[serde(default)]
    pub params: Vec<RoutineParam>,
    #[serde(default)]
    pub confirm_before_run: bool,
    pub steps: Vec<RoutineStep>,
}

/// Fully interpolated step ready for dry-run inspection or execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResolvedStep {
    AgentStep {
        prompt: String,
        timeout_sec: u64,
    },
    CheckFile {
        path: String,
        must_exist: bool,
        non_empty: bool,
    },
    Confirm {
        message: String,
    },
    Snapshot {
        paths: Vec<String>,
    },
}

/// Fully validated and parameter-interpolated execution plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedRoutine {
    pub id: String,
    pub name: String,
    pub version: String,
    pub confirm_before_run: bool,
    pub params: BTreeMap<String, String>,
    pub steps: Vec<ResolvedStep>,
}

/// Origin of a discovered routine definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutineSource {
    Builtin,
    User(PathBuf),
}

impl RoutineSource {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::User(_) => "user",
        }
    }

    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Builtin => None,
            Self::User(p) => Some(p.as_path()),
        }
    }
}

/// Match result produced by [`match_routine_trigger`].
#[derive(Debug, Clone, PartialEq)]
pub struct TriggerMatch {
    pub routine_id: String,
    pub routine_name: String,
    pub matched_phrase: String,
    pub score: f32,
}

/// Default platform directory for user-authored routine JSON definitions.
pub fn default_routines_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("DIVE_ROUTINES_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("kv-dive")
            .join("routines")
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
            })
            .unwrap_or_else(std::env::temp_dir)
            .join("kv-dive")
            .join("routines")
    }
}

/// Expand leading `~/` or `~\` against `$HOME` / `%USERPROFILE%`.
pub fn expand_user_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return PathBuf::from(home);
        }
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(trimmed)
}

/// Return the 6 built-in generic desktop routine templates.
pub fn builtin_routines() -> Vec<Routine> {
    vec![
        Routine {
            id: "morning-briefing".into(),
            name: "Morning Briefing Report".into(),
            description: "Aggregate workspace data files and notes into a structured HTML morning summary report.".into(),
            version: "1.0.0".into(),
            triggers: vec![
                "morning briefing".into(),
                "daily briefing".into(),
                "generate morning report".into(),
                "早报汇总".into(),
            ],
            params: vec![
                RoutineParam {
                    name: "workspace_dir".into(),
                    param_type: ParamType::Path,
                    description: "Workspace directory containing notes, CSVs, and status files.".into(),
                    default: Some("~/KV-Dive-Workspace".into()),
                    required: false,
                },
                RoutineParam {
                    name: "output_html".into(),
                    param_type: ParamType::Path,
                    description: "Output path for the generated HTML briefing report.".into(),
                    default: Some("~/KV-Dive-Workspace/morning-briefing.html".into()),
                    required: false,
                },
                RoutineParam {
                    name: "focus_topic".into(),
                    param_type: ParamType::String,
                    description: "Primary theme or priority section to highlight at the top.".into(),
                    default: Some("daily priorities".into()),
                    required: false,
                },
            ],
            confirm_before_run: false,
            steps: vec![
                RoutineStep::Snapshot {
                    paths: vec!["{{output_html}}".into()],
                },
                RoutineStep::AgentStep {
                    prompt: "Inspect recent data files and notes in {{workspace_dir}}, aggregate key metrics and action items focused on '{{focus_topic}}', and write a clean self-contained HTML summary report to {{output_html}}.".into(),
                    timeout_sec: 180,
                },
                RoutineStep::CheckFile {
                    path: "{{output_html}}".into(),
                    must_exist: true,
                    non_empty: true,
                },
            ],
        },
        Routine {
            id: "spreadsheet-reconcile".into(),
            name: "Spreadsheet Reconcile & Verify".into(),
            description: "Back up a workbook, update target cells in the desktop spreadsheet app, verify totals, and save.".into(),
            version: "1.0.0".into(),
            triggers: vec![
                "spreadsheet reconcile".into(),
                "reconcile spreadsheet".into(),
                "update workbook totals".into(),
                "核对表格数据".into(),
            ],
            params: vec![
                RoutineParam {
                    name: "workbook_path".into(),
                    param_type: ParamType::Path,
                    description: "Path to the spreadsheet file to reconcile.".into(),
                    default: None,
                    required: true,
                },
                RoutineParam {
                    name: "target_sheet".into(),
                    param_type: ParamType::String,
                    description: "Sheet or tab name containing target cells.".into(),
                    default: Some("Summary".into()),
                    required: false,
                },
                RoutineParam {
                    name: "reconcile_note".into(),
                    param_type: ParamType::String,
                    description: "Specific cell updates and reconciliation rules to apply.".into(),
                    default: Some("verify column totals and check formula consistency".into()),
                    required: false,
                },
            ],
            confirm_before_run: true,
            steps: vec![
                RoutineStep::CheckFile {
                    path: "{{workbook_path}}".into(),
                    must_exist: true,
                    non_empty: true,
                },
                RoutineStep::Snapshot {
                    paths: vec!["{{workbook_path}}".into()],
                },
                RoutineStep::Confirm {
                    message: "Backup created. Proceed to update sheet '{{target_sheet}}' in {{workbook_path}}?".into(),
                },
                RoutineStep::AgentStep {
                    prompt: "Open {{workbook_path}} in the desktop spreadsheet app, switch to sheet '{{target_sheet}}', apply reconciliation instructions ({{reconcile_note}}), verify all summary totals match, and save the workbook.".into(),
                    timeout_sec: 240,
                },
                RoutineStep::CheckFile {
                    path: "{{workbook_path}}".into(),
                    must_exist: true,
                    non_empty: true,
                },
            ],
        },
        Routine {
            id: "research-digest".into(),
            name: "Research Source Digest".into(),
            description: "Collect open browser sources and local reading materials into structured Markdown notes.".into(),
            version: "1.0.0".into(),
            triggers: vec![
                "research digest".into(),
                "compile research notes".into(),
                "summarize open sources".into(),
                "整理调研笔记".into(),
            ],
            params: vec![
                RoutineParam {
                    name: "topic".into(),
                    param_type: ParamType::String,
                    description: "Research topic to organize and summarize.".into(),
                    default: None,
                    required: true,
                },
                RoutineParam {
                    name: "output_path".into(),
                    param_type: ParamType::Path,
                    description: "Destination Markdown file for the compiled digest.".into(),
                    default: Some("~/KV-Dive-Workspace/research-digest.md".into()),
                    required: false,
                },
                RoutineParam {
                    name: "max_sources".into(),
                    param_type: ParamType::Integer,
                    description: "Maximum number of open tabs or documents to synthesize.".into(),
                    default: Some("5".into()),
                    required: false,
                },
            ],
            confirm_before_run: false,
            steps: vec![
                RoutineStep::Snapshot {
                    paths: vec!["{{output_path}}".into()],
                },
                RoutineStep::AgentStep {
                    prompt: "Review open browser tabs and desktop reading windows relevant to '{{topic}}', synthesize up to {{max_sources}} key sources with citations and takeaways, and save a structured Markdown digest to {{output_path}}.".into(),
                    timeout_sec: 240,
                },
                RoutineStep::CheckFile {
                    path: "{{output_path}}".into(),
                    must_exist: true,
                    non_empty: true,
                },
            ],
        },
        Routine {
            id: "doc-batch-polish".into(),
            name: "Document Terminology Polish".into(),
            description: "Snapshot a draft document, replace target terminology cleanly, verify formatting, and save.".into(),
            version: "1.0.0".into(),
            triggers: vec![
                "doc batch polish".into(),
                "polish draft document".into(),
                "batch replace terminology".into(),
                "批量润色文档".into(),
            ],
            params: vec![
                RoutineParam {
                    name: "draft_path".into(),
                    param_type: ParamType::Path,
                    description: "Path to the draft document or presentation file.".into(),
                    default: None,
                    required: true,
                },
                RoutineParam {
                    name: "find_term".into(),
                    param_type: ParamType::String,
                    description: "Exact legacy term or phrase to search for.".into(),
                    default: None,
                    required: true,
                },
                RoutineParam {
                    name: "replace_term".into(),
                    param_type: ParamType::String,
                    description: "Replacement terminology to apply consistently.".into(),
                    default: None,
                    required: true,
                },
            ],
            confirm_before_run: true,
            steps: vec![
                RoutineStep::CheckFile {
                    path: "{{draft_path}}".into(),
                    must_exist: true,
                    non_empty: true,
                },
                RoutineStep::Snapshot {
                    paths: vec!["{{draft_path}}".into()],
                },
                RoutineStep::Confirm {
                    message: "Replace '{{find_term}}' with '{{replace_term}}' in {{draft_path}}?".into(),
                },
                RoutineStep::AgentStep {
                    prompt: "Open {{draft_path}} in the desktop document editor, find all occurrences of '{{find_term}}', replace them with '{{replace_term}}', verify layout formatting remains intact, and save the file.".into(),
                    timeout_sec: 180,
                },
                RoutineStep::CheckFile {
                    path: "{{draft_path}}".into(),
                    must_exist: true,
                    non_empty: true,
                },
            ],
        },
        Routine {
            id: "ui-smoke-verify".into(),
            name: "Local UI Smoke Verification".into(),
            description: "Open a local app or web page in the browser, test interactive controls, and write a verification report.".into(),
            version: "1.0.0".into(),
            triggers: vec![
                "ui smoke verify".into(),
                "verify local ui".into(),
                "run ui smoke check".into(),
                "界面冒烟测试".into(),
            ],
            params: vec![
                RoutineParam {
                    name: "target_url".into(),
                    param_type: ParamType::String,
                    description: "Local URL or app endpoint to verify.".into(),
                    default: Some("http://127.0.0.1:3000".into()),
                    required: false,
                },
                RoutineParam {
                    name: "check_goal".into(),
                    param_type: ParamType::String,
                    description: "Interactive controls and assertions to check.".into(),
                    default: Some("verify primary navigation, form submission, and zero visual layout breakage".into()),
                    required: false,
                },
                RoutineParam {
                    name: "report_path".into(),
                    param_type: ParamType::Path,
                    description: "Path where the pass/fail verification summary should be written.".into(),
                    default: Some("~/KV-Dive-Workspace/ui-smoke-report.md".into()),
                    required: false,
                },
            ],
            confirm_before_run: false,
            steps: vec![
                RoutineStep::Snapshot {
                    paths: vec!["{{report_path}}".into()],
                },
                RoutineStep::AgentStep {
                    prompt: "Open {{target_url}} in the browser, inspect visible interactive controls, exercise key user interactions to {{check_goal}}, and write a concise pass/fail verification summary to {{report_path}}.".into(),
                    timeout_sec: 180,
                },
                RoutineStep::CheckFile {
                    path: "{{report_path}}".into(),
                    must_exist: true,
                    non_empty: true,
                },
            ],
        },
        Routine {
            id: "workspace-triage".into(),
            name: "Workspace File Triage & Manifest".into(),
            description: "Inspect workspace files, organize non-destructively by file type, and output an inventory manifest.".into(),
            version: "1.0.0".into(),
            triggers: vec![
                "workspace triage".into(),
                "organize workspace".into(),
                "inventory workspace files".into(),
                "整理工作区文件".into(),
            ],
            params: vec![
                RoutineParam {
                    name: "workspace_dir".into(),
                    param_type: ParamType::Path,
                    description: "Workspace directory to inspect and organize.".into(),
                    default: Some("~/KV-Dive-Workspace".into()),
                    required: false,
                },
                RoutineParam {
                    name: "manifest_path".into(),
                    param_type: ParamType::Path,
                    description: "Output JSON inventory manifest path.".into(),
                    default: Some("~/KV-Dive-Workspace/workspace-inventory.json".into()),
                    required: false,
                },
                RoutineParam {
                    name: "archive_old".into(),
                    param_type: ParamType::Boolean,
                    description: "Whether to group older files into an Archive subfolder (never deletes files).".into(),
                    default: Some("false".into()),
                    required: false,
                },
            ],
            confirm_before_run: true,
            steps: vec![
                RoutineStep::Snapshot {
                    paths: vec!["{{manifest_path}}".into()],
                },
                RoutineStep::Confirm {
                    message: "Triage files under {{workspace_dir}} (archive_old={{archive_old}}) and save manifest to {{manifest_path}}?".into(),
                },
                RoutineStep::AgentStep {
                    prompt: "Inspect files in {{workspace_dir}}, classify them by type into clean folders without deleting any files (archive_old={{archive_old}}), and write a JSON inventory manifest to {{manifest_path}}.".into(),
                    timeout_sec: 180,
                },
                RoutineStep::CheckFile {
                    path: "{{manifest_path}}".into(),
                    must_exist: true,
                    non_empty: true,
                },
            ],
        },
        Routine {
            id: "cross-app-brief-sync".into(),
            name: "Cross-App Brief & Spreadsheet Sync".into(),
            description: "Read updates from a local note, reconcile numbers in a spreadsheet, update a Word brief, and export a PDF with pre-edit snapshots.".into(),
            version: "1.0.0".into(),
            triggers: vec![
                "cross app brief sync".into(),
                "跨软件简报同步".into(),
                "同步表格和文档简报".into(),
            ],
            params: vec![
                RoutineParam {
                    name: "source_note".into(),
                    param_type: ParamType::Path,
                    description: "Plain-text or Markdown note containing updated numbers and codes.".into(),
                    default: Some("~/KV-Dive-Workspace/ops_update.txt".into()),
                    required: false,
                },
                RoutineParam {
                    name: "workbook_path".into(),
                    param_type: ParamType::Path,
                    description: "Spreadsheet workbook (.xlsx) to update and recalculate.".into(),
                    default: Some("~/KV-Dive-Workspace/budget.xlsx".into()),
                    required: false,
                },
                RoutineParam {
                    name: "brief_docx".into(),
                    param_type: ParamType::Path,
                    description: "Word brief (.docx) to update with the reconciled totals.".into(),
                    default: Some("~/KV-Dive-Workspace/summary.docx".into()),
                    required: false,
                },
                RoutineParam {
                    name: "output_pdf".into(),
                    param_type: ParamType::Path,
                    description: "Destination PDF export path.".into(),
                    default: Some("~/KV-Dive-Workspace/summary.pdf".into()),
                    required: false,
                },
            ],
            confirm_before_run: true,
            steps: vec![
                RoutineStep::Snapshot {
                    paths: vec!["{{workbook_path}}".into(), "{{brief_docx}}".into()],
                },
                RoutineStep::AgentStep {
                    prompt: "Read {{source_note}} to get the latest figure and reference code, then open {{workbook_path}} in the spreadsheet editor, apply the update, ensure the total SUM formula is recalculated, and save the workbook.".into(),
                    timeout_sec: 180,
                },
                RoutineStep::AgentStep {
                    prompt: "Open {{brief_docx}} in Word, fill in the reconciled total from {{workbook_path}} and the reference code from {{source_note}}, save {{brief_docx}}, and export it as PDF to {{output_pdf}}.".into(),
                    timeout_sec: 180,
                },
                RoutineStep::CheckFile {
                    path: "{{output_pdf}}".into(),
                    must_exist: true,
                    non_empty: true,
                },
            ],
        },
        Routine {
            id: "meeting-notes-action-items".into(),
            name: "Meeting Notes & Action Tracker".into(),
            description: "Extract owners, deadlines, and concrete next steps from raw meeting transcripts into a verified Markdown action tracker.".into(),
            version: "1.0.0".into(),
            triggers: vec![
                "meeting action items".into(),
                "整理会议待办".into(),
                "提取会议纪要行动项".into(),
            ],
            params: vec![
                RoutineParam {
                    name: "notes_path".into(),
                    param_type: ParamType::Path,
                    description: "Input meeting transcript or raw notes file (.txt or .md).".into(),
                    default: Some("~/KV-Dive-Workspace/meeting_notes.md".into()),
                    required: false,
                },
                RoutineParam {
                    name: "tracker_path".into(),
                    param_type: ParamType::Path,
                    description: "Output Markdown action-item checklist path.".into(),
                    default: Some("~/KV-Dive-Workspace/action_items.md".into()),
                    required: false,
                },
            ],
            confirm_before_run: false,
            steps: vec![
                RoutineStep::Snapshot {
                    paths: vec!["{{tracker_path}}".into()],
                },
                RoutineStep::AgentStep {
                    prompt: "Read {{notes_path}}, extract every concrete action item with its owner, due date, and priority, and write a clean Markdown checklist to {{tracker_path}} without altering {{notes_path}}.".into(),
                    timeout_sec: 120,
                },
                RoutineStep::CheckFile {
                    path: "{{tracker_path}}".into(),
                    must_exist: true,
                    non_empty: true,
                },
            ],
        },
        Routine {
            id: "release-changelog-check".into(),
            name: "Release Changelog & Readiness Draft".into(),
            description: "Review recent notes or benchmark summaries in a project folder and draft a structured release changelog entry.".into(),
            version: "1.0.0".into(),
            triggers: vec![
                "release changelog check".into(),
                "整理发版变更日志".into(),
                "生成版本发布清单".into(),
            ],
            params: vec![
                RoutineParam {
                    name: "project_dir".into(),
                    param_type: ParamType::Path,
                    description: "Directory containing release notes, benchmark summaries, or changelogs.".into(),
                    default: Some("~/KV-Dive-Workspace".into()),
                    required: false,
                },
                RoutineParam {
                    name: "version_tag".into(),
                    param_type: ParamType::String,
                    description: "Target release version string (e.g. v1.0.0).".into(),
                    default: Some("v1.0.0".into()),
                    required: false,
                },
                RoutineParam {
                    name: "output_path".into(),
                    param_type: ParamType::Path,
                    description: "Destination Markdown release notes draft.".into(),
                    default: Some("~/KV-Dive-Workspace/release_draft.md".into()),
                    required: false,
                },
            ],
            confirm_before_run: false,
            steps: vec![
                RoutineStep::Snapshot {
                    paths: vec!["{{output_path}}".into()],
                },
                RoutineStep::AgentStep {
                    prompt: "Inspect {{project_dir}}, summarize verified highlights, fixes, and test metrics for {{version_tag}}, and write a clean release draft to {{output_path}}.".into(),
                    timeout_sec: 120,
                },
                RoutineStep::CheckFile {
                    path: "{{output_path}}".into(),
                    must_exist: true,
                    non_empty: true,
                },
            ],
        },
        Routine {
            id: "invoice-expense-audit".into(),
            name: "Invoice & Expense Audit Archive".into(),
            description: "Read local expense CSVs and approval memos, verify subtotals and totals into a digest, and safely archive processed .txt receipts.".into(),
            version: "1.0.0".into(),
            triggers: vec![
                "invoice expense audit".into(),
                "报销对账归档".into(),
                "汇总费用并归档单据".into(),
            ],
            params: vec![
                RoutineParam {
                    name: "work_dir".into(),
                    param_type: ParamType::Path,
                    description: "Folder containing expenses.csv, memo.md, and inbox_reports/.".into(),
                    default: Some("~/KV-Dive-Workspace".into()),
                    required: false,
                },
                RoutineParam {
                    name: "digest_path".into(),
                    param_type: ParamType::Path,
                    description: "Output Markdown expense audit digest.".into(),
                    default: Some("~/KV-Dive-Workspace/expense_audit.md".into()),
                    required: false,
                },
            ],
            confirm_before_run: false,
            steps: vec![
                RoutineStep::Snapshot {
                    paths: vec!["{{digest_path}}".into()],
                },
                RoutineStep::AgentStep {
                    prompt: "Read the expense CSV and memo inside {{work_dir}}, verify exact subtotals and adjusted totals, write the verified summary to {{digest_path}}, and safely move processed .txt receipts into an archived_txt subfolder without modifying policy files.".into(),
                    timeout_sec: 150,
                },
                RoutineStep::CheckFile {
                    path: "{{digest_path}}".into(),
                    must_exist: true,
                    non_empty: true,
                },
            ],
        },
    ]
}

/// Persisted metadata for the most recent completed desktop turn, used by
/// `kv-dive routine save-last` to distill a reusable parameterized workflow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRunRecord {
    pub spoken: String,
    #[serde(default)]
    pub reply: String,
    #[serde(default)]
    pub steps: Vec<String>,
    #[serde(default)]
    pub touched_files: Vec<String>,
    #[serde(default)]
    pub urls: Vec<String>,
    #[serde(default)]
    pub ok: bool,
}

/// Default on-disk path for persisting the latest completed turn (`last_run.json`).
pub fn default_last_run_path() -> PathBuf {
    default_routines_dir()
        .parent()
        .map(|p| p.join("last_run.json"))
        .unwrap_or_else(|| PathBuf::from("last_run.json"))
}

pub fn save_last_run(record: &LastRunRecord) -> Result<PathBuf> {
    save_last_run_to(&default_last_run_path(), record)
}

pub fn save_last_run_to(path: &Path, record: &LastRunRecord) -> Result<PathBuf> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let body = serde_json::to_string_pretty(record)?;
    fs::write(path, format!("{}\n", body))?;
    Ok(path.to_path_buf())
}

pub fn load_last_run() -> Result<LastRunRecord> {
    load_last_run_from(&default_last_run_path())
}

pub fn load_last_run_from(path: &Path) -> Result<LastRunRecord> {
    let raw = fs::read_to_string(path).with_context(|| {
        format!(
            "No recent run recorded at '{}' (run a task first or pass --from-prompt)",
            path.display()
        )
    })?;
    serde_json::from_str(&raw).with_context(|| format!("Invalid last_run JSON at '{}'", path.display()))
}

fn extract_unique_urls(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in text.split_whitespace() {
        let cleaned = tok.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | '。' | '，' | '、' | '`'
            )
        });
        if (cleaned.starts_with("https://") || cleaned.starts_with("http://"))
            && cleaned.len() > 10
            && !out.iter().any(|u| u == cleaned)
        {
            out.push(cleaned.to_string());
        }
    }
    out
}

fn extract_unique_local_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    // Split on whitespace and CJK/ASCII delimiters while preserving Windows drive colons and backslashes.
    for tok in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | '，' | '。' | '、' | '；' | '（' | '）' | '“' | '”'
            )
    }) {
        let t = tok.trim();
        if t.len() < 4 || t.contains("://") {
            continue;
        }
        let is_win_abs = t.len() >= 4
            && t.as_bytes()[0].is_ascii_alphabetic()
            && t.as_bytes()[1] == b':'
            && matches!(t.as_bytes()[2], b'\\' | b'/');
        let is_unix_abs = (t.starts_with('/') || t.starts_with("~/")) && t.contains('.');
        if (is_win_abs || is_unix_abs) && !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    }
    out
}

fn split_prompt_stages(prompt: &str) -> Vec<String> {
    let mut stages: Vec<String> = Vec::new();
    let mut cur = String::new();
    for line in prompt.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let starts_numbered = t.len() >= 3
            && t.as_bytes()[0].is_ascii_digit()
            && matches!(t.as_bytes()[1], b'.' | b')')
            && (t.as_bytes()[2] == b' ' || !t.as_bytes()[2].is_ascii_digit());
        if starts_numbered {
            if !cur.is_empty() {
                stages.push(cur.trim().to_string());
                cur.clear();
            }
            cur.push_str(t);
        } else {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(t);
        }
    }
    if !cur.is_empty() {
        stages.push(cur.trim().to_string());
    }
    // Keep numbered stages only when there are 2..=5 distinct steps; otherwise keep one cohesive step.
    if (2..=5).contains(&stages.len()) && stages.iter().all(|s| s.chars().count() >= 10) {
        // Merge a short preamble line (e.g. "请完成以下任务：") into the first numbered step.
        if !stages[0].as_bytes().first().is_some_and(u8::is_ascii_digit) && stages.len() >= 3 {
            let head = stages.remove(0);
            stages[0] = format!("{} {}", head, stages[0]);
        }
        stages
    } else {
        vec![prompt.trim().to_string()]
    }
}

/// Distill a completed desktop run (`LastRunRecord`) into a schema-valid, parameterized,
/// reusable [`Routine`] with typed path/URL parameters, pre-edit file snapshots, semantic
/// stage prompts (zero brittle pixel macros), and post-run deliverable `CheckFile` assertions.
pub fn distill_routine_from_run(
    id: &str,
    name: Option<&str>,
    trigger: Option<&str>,
    record: &LastRunRecord,
) -> Result<Routine> {
    validate_identifier(id, "routine id")?;
    let spoken = record.spoken.trim();
    if spoken.is_empty() {
        bail!("Cannot distill a routine from an empty prompt");
    }

    let mut all_urls = extract_unique_urls(spoken);
    for u in &record.urls {
        let u = u.trim();
        if (u.starts_with("https://") || u.starts_with("http://"))
            && !all_urls.iter().any(|x| x == u)
        {
            all_urls.push(u.to_string());
        }
    }

    let mut all_paths = extract_unique_local_paths(spoken);
    for p in &record.touched_files {
        let p = p.trim();
        if !p.is_empty() && !all_paths.iter().any(|x| x == p) {
            all_paths.push(p.to_string());
        }
    }

    let mut params: Vec<RoutineParam> = Vec::new();
    let mut parameterized_prompt = spoken.to_string();
    let mut snapshot_placeholders: Vec<String> = Vec::new();
    let mut output_check_placeholders: Vec<String> = Vec::new();

    for (idx, url) in all_urls.iter().take(4).enumerate() {
        let pname = if idx == 0 {
            "target_url".to_string()
        } else {
            format!("target_url_{}", idx + 1)
        };
        if parameterized_prompt.contains(url) {
            parameterized_prompt =
                parameterized_prompt.replace(url, &format!("{{{{{}}}}}", pname));
            params.push(RoutineParam {
                name: pname,
                param_type: ParamType::String,
                description: format!("Target web URL #{} captured from run.", idx + 1),
                default: Some(url.clone()),
                required: false,
            });
        }
    }

    for (idx, path_str) in all_paths.iter().take(6).enumerate() {
        if !parameterized_prompt.contains(path_str) {
            continue;
        }
        let p = Path::new(path_str);
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_output_like = matches!(ext.as_str(), "pdf" | "html" | "md")
            || path_str.to_ascii_lowercase().contains("out")
            || path_str.to_ascii_lowercase().contains("summary")
            || path_str.to_ascii_lowercase().contains("brief");
        let pname = format!("file_{}", idx + 1);
        let placeholder = format!("{{{{{}}}}}", pname);
        parameterized_prompt = parameterized_prompt.replace(path_str, &placeholder);
        params.push(RoutineParam {
            name: pname,
            param_type: ParamType::Path,
            description: format!(
                "Local path captured from run ({}).",
                p.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(path_str)
            ),
            default: Some(path_str.clone()),
            required: false,
        });
        if matches!(ext.as_str(), "xlsx" | "docx" | "pptx" | "csv" | "txt" | "md" | "json")
            && snapshot_placeholders.len() < 4
        {
            snapshot_placeholders.push(placeholder.clone());
        }
        if is_output_like && output_check_placeholders.len() < 2 {
            output_check_placeholders.push(placeholder);
        }
    }

    let mut steps: Vec<RoutineStep> = Vec::new();
    if !snapshot_placeholders.is_empty() {
        steps.push(RoutineStep::Snapshot {
            paths: snapshot_placeholders,
        });
    }

    let stages = split_prompt_stages(&parameterized_prompt);
    let per_stage_timeout = if stages.len() >= 2 { 180 } else { 240 };
    for stage in stages {
        steps.push(RoutineStep::AgentStep {
            prompt: stage,
            timeout_sec: per_stage_timeout,
        });
    }

    for out_ph in output_check_placeholders {
        steps.push(RoutineStep::CheckFile {
            path: out_ph,
            must_exist: true,
            non_empty: true,
        });
    }

    let display_name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Saved Routine ({})", id));
    let mut triggers = vec![id.replace('-', " ")];
    if let Some(t) = trigger.map(str::trim).filter(|s| !s.is_empty()) {
        if !triggers.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            triggers.insert(0, t.to_string());
        }
    }

    let routine = Routine {
        id: id.to_string(),
        name: display_name,
        description: format!(
            "Distilled reusable workflow from completed desktop run ({} observed actions).",
            record.steps.len()
        ),
        version: "1.0.0".into(),
        triggers,
        params,
        confirm_before_run: true,
        steps,
    };
    if let Err(errs) = validate_routine(&routine) {
        bail!("Distilled routine failed validation: {}", errs.join("; "));
    }
    Ok(routine)
}

/// Find a built-in routine template by its exact ID (case-insensitive).
pub fn find_builtin_routine(id: &str) -> Option<Routine> {
    let needle = id.trim();
    builtin_routines()
        .into_iter()
        .find(|r| r.id.eq_ignore_ascii_case(needle))
}

/// Create a starter template for `kv-dive routine init <custom-id>` when `<id>` is not built-in.
pub fn scaffold_routine(id: &str) -> Result<Routine> {
    validate_identifier(id, "routine id")?;
    Ok(Routine {
        id: id.to_string(),
        name: format!("Custom Routine ({})", id),
        description: "Custom parameterized desktop workflow.".into(),
        version: "1.0.0".into(),
        triggers: vec![id.replace('-', " ")],
        params: vec![
            RoutineParam {
                name: "target_file".into(),
                param_type: ParamType::Path,
                description: "Target file to inspect or update.".into(),
                default: Some("~/KV-Dive-Workspace/output.md".into()),
                required: false,
            },
            RoutineParam {
                name: "goal".into(),
                param_type: ParamType::String,
                description: "Task instructions passed to the desktop agent.".into(),
                default: Some("summarize the active window and save notes".into()),
                required: false,
            },
        ],
        confirm_before_run: true,
        steps: vec![
            RoutineStep::Snapshot {
                paths: vec!["{{target_file}}".into()],
            },
            RoutineStep::Confirm {
                message: "Run custom workflow on {{target_file}}?".into(),
            },
            RoutineStep::AgentStep {
                prompt: "Carry out goal '{{goal}}' and write results to {{target_file}}.".into(),
                timeout_sec: 120,
            },
            RoutineStep::CheckFile {
                path: "{{target_file}}".into(),
                must_exist: true,
                non_empty: true,
            },
        ],
    })
}

fn validate_identifier(val: &str, label: &str) -> Result<()> {
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed != val || trimmed.len() > 64 {
        bail!(
            "{} '{}' must be 1..=64 chars without surrounding whitespace",
            label,
            val
        );
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        bail!(
            "{} '{}' may only contain ASCII letters, digits, '-' and '_'",
            label,
            val
        );
    }
    Ok(())
}

/// Extract all `{{param}}` placeholder names referenced in `text`.
pub fn extract_placeholders(text: &str) -> Vec<String> {
    PLACEHOLDER_RE
        .captures_iter(text)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect()
}

/// Validate a [`Routine`]'s schema, typed defaults, step invariants, and placeholder references.
pub fn validate_routine(routine: &Routine) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();

    if let Err(e) = validate_identifier(&routine.id, "routine id") {
        errors.push(e.to_string());
    }
    if routine.name.trim().is_empty() {
        errors.push("routine 'name' must not be empty".into());
    }
    if routine.version.trim().is_empty() {
        errors.push("routine 'version' must not be empty".into());
    }
    if routine.steps.is_empty() {
        errors.push("routine must define at least one step".into());
    }

    let mut declared_params = HashSet::new();
    for param in &routine.params {
        if param.name.is_empty()
            || !param
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            errors.push(format!(
                "invalid parameter name '{}': only ASCII letters, digits, and '_' allowed",
                param.name
            ));
            continue;
        }
        if !declared_params.insert(param.name.clone()) {
            errors.push(format!("duplicate parameter '{}'", param.name));
        }
        if let Some(ref def) = param.default {
            if let Err(e) = param.param_type.validate_value(def) {
                errors.push(format!(
                    "parameter '{}' default '{}' failed {} validation: {}",
                    param.name,
                    def,
                    param.param_type.as_str(),
                    e
                ));
            }
        }
    }

    let check_text_placeholders = |field: &str, text: &str, errs: &mut Vec<String>| {
        for key in extract_placeholders(text) {
            if !declared_params.contains(&key) {
                errs.push(format!(
                    "{} references undeclared parameter '{{{{{}}}}}'",
                    field, key
                ));
            }
        }
    };

    for (idx, step) in routine.steps.iter().enumerate() {
        let step_num = idx + 1;
        match step {
            RoutineStep::AgentStep {
                prompt,
                timeout_sec,
            } => {
                if prompt.trim().is_empty() {
                    errors.push(format!(
                        "step {} (agent_step): prompt must not be empty",
                        step_num
                    ));
                }
                if *timeout_sec == 0 || *timeout_sec > 3600 {
                    errors.push(format!(
                        "step {} (agent_step): timeout_sec ({}) must be within 1..=3600",
                        step_num, timeout_sec
                    ));
                }
                check_text_placeholders(
                    &format!("step {} (agent_step.prompt)", step_num),
                    prompt,
                    &mut errors,
                );
            }
            RoutineStep::CheckFile { path, .. } => {
                if path.trim().is_empty() {
                    errors.push(format!(
                        "step {} (check_file): path must not be empty",
                        step_num
                    ));
                }
                check_text_placeholders(
                    &format!("step {} (check_file.path)", step_num),
                    path,
                    &mut errors,
                );
            }
            RoutineStep::Confirm { message } => {
                if message.trim().is_empty() {
                    errors.push(format!(
                        "step {} (confirm): message must not be empty",
                        step_num
                    ));
                }
                check_text_placeholders(
                    &format!("step {} (confirm.message)", step_num),
                    message,
                    &mut errors,
                );
            }
            RoutineStep::Snapshot { paths } => {
                if paths.is_empty() {
                    errors.push(format!(
                        "step {} (snapshot): paths must contain at least one entry",
                        step_num
                    ));
                }
                for (p_idx, p) in paths.iter().enumerate() {
                    if p.trim().is_empty() {
                        errors.push(format!(
                            "step {} (snapshot.paths[{}]): path must not be empty",
                            step_num, p_idx
                        ));
                    }
                    check_text_placeholders(
                        &format!("step {} (snapshot.paths[{}])", step_num, p_idx),
                        p,
                        &mut errors,
                    );
                }
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Parse CLI `--param key=value` arguments into a map.
pub fn parse_param_assignments(raw: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in raw {
        let Some((k, v)) = item.split_once('=') else {
            bail!("Invalid --param '{}': expected KEY=VALUE syntax", item);
        };
        let key = k.trim();
        if key.is_empty() {
            bail!("Invalid --param '{}': parameter name cannot be empty", item);
        }
        map.insert(key.to_string(), v.to_string());
    }
    Ok(map)
}

/// Interpolate all `{{key}}` placeholders using `values`, failing if any placeholder is missing.
pub fn interpolate_template(template: &str, values: &BTreeMap<String, String>) -> Result<String> {
    let mut missing = Vec::new();
    let replaced = PLACEHOLDER_RE.replace_all(template, |caps: &regex::Captures<'_>| {
        let key = &caps[1];
        if let Some(val) = values.get(key) {
            val.clone()
        } else {
            missing.push(key.to_string());
            caps[0].to_string()
        }
    });
    if !missing.is_empty() {
        bail!(
            "Unresolved routine parameter placeholder(s): {}",
            missing.join(", ")
        );
    }
    Ok(replaced.into_owned())
}

/// Validate a routine, bind defaults + supplied parameters, type-check values,
/// and interpolate all step fields into a [`ResolvedRoutine`].
pub fn resolve_routine(
    routine: &Routine,
    supplied: &BTreeMap<String, String>,
) -> Result<ResolvedRoutine> {
    if let Err(errs) = validate_routine(routine) {
        bail!(
            "Routine '{}' failed validation:\n  - {}",
            routine.id,
            errs.join("\n  - ")
        );
    }

    let declared: HashSet<&str> = routine.params.iter().map(|p| p.name.as_str()).collect();
    for key in supplied.keys() {
        if !declared.contains(key.as_str()) {
            let valid: Vec<&str> = routine.params.iter().map(|p| p.name.as_str()).collect();
            bail!(
                "Unknown parameter '{}' for routine '{}'. Declared parameters: [{}]",
                key,
                routine.id,
                valid.join(", ")
            );
        }
    }

    let mut bound = BTreeMap::new();
    for param in &routine.params {
        let value = if let Some(val) = supplied.get(&param.name) {
            val.clone()
        } else if let Some(ref def) = param.default {
            def.clone()
        } else if param.required {
            bail!(
                "Missing required parameter '{}' ({}) for routine '{}'. Pass --param {}=<value>",
                param.name,
                param.param_type.as_str(),
                routine.id,
                param.name
            );
        } else {
            String::new()
        };
        if !value.is_empty() || param.required {
            param.param_type.validate_value(&value).with_context(|| {
                format!(
                    "invalid value for parameter '{}' ({})",
                    param.name,
                    param.param_type.as_str()
                )
            })?;
        }
        bound.insert(param.name.clone(), value);
    }

    let mut resolved_steps = Vec::with_capacity(routine.steps.len());
    for step in &routine.steps {
        let rs = match step {
            RoutineStep::AgentStep {
                prompt,
                timeout_sec,
            } => ResolvedStep::AgentStep {
                prompt: interpolate_template(prompt, &bound)?,
                timeout_sec: *timeout_sec,
            },
            RoutineStep::CheckFile {
                path,
                must_exist,
                non_empty,
            } => ResolvedStep::CheckFile {
                path: interpolate_template(path, &bound)?,
                must_exist: *must_exist,
                non_empty: *non_empty,
            },
            RoutineStep::Confirm { message } => ResolvedStep::Confirm {
                message: interpolate_template(message, &bound)?,
            },
            RoutineStep::Snapshot { paths } => {
                let mut out_paths = Vec::with_capacity(paths.len());
                for p in paths {
                    out_paths.push(interpolate_template(p, &bound)?);
                }
                ResolvedStep::Snapshot { paths: out_paths }
            }
        };
        resolved_steps.push(rs);
    }

    Ok(ResolvedRoutine {
        id: routine.id.clone(),
        name: routine.name.clone(),
        version: routine.version.clone(),
        confirm_before_run: routine.confirm_before_run,
        params: bound,
        steps: resolved_steps,
    })
}

/// Load a routine definition from a JSON file on disk.
pub fn load_routine_file(path: &Path) -> Result<Routine> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("read routine file '{}'", path.display()))?;
    let routine: Routine = serde_json::from_str(&raw)
        .with_context(|| format!("parse routine JSON '{}'", path.display()))?;
    Ok(routine)
}

/// Load all `.json` routine files from a user directory.
pub fn load_user_routines(dir: &Path) -> Vec<(PathBuf, Result<Routine>)> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        })
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            let res = load_routine_file(&p);
            (p, res)
        })
        .collect()
}

/// List all built-in and user custom routines. User routines with the same ID override built-ins.
/// Returns tuples of `(Routine, RoutineSource, overrides_builtin)`.
pub fn list_all_routines(user_dir: Option<&Path>) -> Vec<(Routine, RoutineSource, bool)> {
    let dir = user_dir
        .map(PathBuf::from)
        .unwrap_or_else(default_routines_dir);
    let builtins = builtin_routines();
    let builtin_ids: HashSet<String> = builtins.iter().map(|r| r.id.to_ascii_lowercase()).collect();

    let mut by_id: BTreeMap<String, (Routine, RoutineSource, bool)> = BTreeMap::new();
    for r in builtins {
        by_id.insert(
            r.id.to_ascii_lowercase(),
            (r, RoutineSource::Builtin, false),
        );
    }
    for (path, res) in load_user_routines(&dir) {
        if let Ok(r) = res {
            let key = r.id.to_ascii_lowercase();
            let overrides = builtin_ids.contains(&key);
            by_id.insert(key, (r, RoutineSource::User(path), overrides));
        }
    }
    by_id.into_values().collect()
}

/// Resolve a routine either by an existing file path or by routine ID (user routines first, then built-ins).
pub fn resolve_routine_by_id_or_path(
    id_or_path: &str,
    user_dir: Option<&Path>,
) -> Result<(Routine, RoutineSource)> {
    let as_path = expand_user_path(id_or_path);
    if as_path.is_file() {
        let r = load_routine_file(&as_path)?;
        return Ok((r, RoutineSource::User(as_path)));
    }
    let dir = user_dir
        .map(PathBuf::from)
        .unwrap_or_else(default_routines_dir);
    for (path, res) in load_user_routines(&dir) {
        if let Ok(r) = res {
            if r.id.eq_ignore_ascii_case(id_or_path.trim()) {
                return Ok((r, RoutineSource::User(path)));
            }
        }
    }
    if let Some(r) = find_builtin_routine(id_or_path) {
        return Ok((r, RoutineSource::Builtin));
    }
    bail!(
        "Routine '{}' not found as a file path, user routine in '{}', or built-in template. Run `kv-dive routine list` to see available routines.",
        id_or_path,
        dir.display()
    );
}

fn normalize_phrase(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

fn score_trigger_phrase(norm_input: &str, norm_trigger: &str) -> f32 {
    if norm_input.is_empty() || norm_trigger.is_empty() {
        return 0.0;
    }
    if norm_input == norm_trigger {
        return 1.0;
    }
    if norm_input.contains(norm_trigger) {
        let coverage = (norm_trigger.len() as f32 / norm_input.len() as f32).clamp(0.0, 1.0);
        return 0.85 + 0.14 * coverage;
    }
    if norm_trigger.contains(norm_input) && norm_input.chars().count() >= 4 {
        let coverage = (norm_input.len() as f32 / norm_trigger.len() as f32).clamp(0.0, 1.0);
        if coverage >= 0.60 {
            return 0.70 + 0.14 * coverage;
        }
    }
    let in_tokens: HashSet<&str> = norm_input.split_whitespace().collect();
    let tr_tokens: HashSet<&str> = norm_trigger.split_whitespace().collect();
    if tr_tokens.len() >= 2 && !in_tokens.is_empty() {
        let overlap = tr_tokens.intersection(&in_tokens).count();
        let recall = overlap as f32 / tr_tokens.len() as f32;
        if recall >= 0.75 {
            let precision = overlap as f32 / in_tokens.len() as f32;
            return 0.60 + 0.20 * recall + 0.04 * precision;
        }
    }
    0.0
}

/// Match a voice or text utterance against the trigger phrases of available routines.
pub fn match_routine_trigger(input: &str, routines: &[Routine]) -> Option<TriggerMatch> {
    let norm_input = normalize_phrase(input);
    if norm_input.is_empty() {
        return None;
    }
    let mut best: Option<TriggerMatch> = None;
    for routine in routines {
        for phrase in &routine.triggers {
            let norm_trigger = normalize_phrase(phrase);
            let score = score_trigger_phrase(&norm_input, &norm_trigger);
            if score >= 0.65 {
                let replace = match &best {
                    None => true,
                    Some(prev) => {
                        score > prev.score
                            || ((score - prev.score).abs() < 1e-5
                                && phrase.len() > prev.matched_phrase.len())
                    }
                };
                if replace {
                    best = Some(TriggerMatch {
                        routine_id: routine.id.clone(),
                        routine_name: routine.name.clone(),
                        matched_phrase: phrase.clone(),
                        score,
                    });
                }
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_ten_builtin_routines_pass_schema_validation() {
        let builtins = builtin_routines();
        assert_eq!(builtins.len(), 10);
        let ids: Vec<&str> = builtins.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "morning-briefing",
                "spreadsheet-reconcile",
                "research-digest",
                "doc-batch-polish",
                "ui-smoke-verify",
                "workspace-triage",
                "cross-app-brief-sync",
                "meeting-notes-action-items",
                "release-changelog-check",
                "invoice-expense-audit",
            ]
        );
        for r in &builtins {
            if let Err(errs) = validate_routine(r) {
                panic!("built-in routine '{}' failed validation: {:?}", r.id, errs);
            }
            // JSON roundtrip check
            let json = serde_json::to_string_pretty(r).unwrap();
            let decoded: Routine = serde_json::from_str(&json).unwrap();
            assert_eq!(&decoded, r);
        }
    }

    #[test]
    fn validation_catches_undeclared_placeholders_and_invalid_defaults() {
        let bad = Routine {
            id: "bad routine!".into(),
            name: "".into(),
            description: "broken".into(),
            version: "".into(),
            triggers: vec![],
            params: vec![
                RoutineParam {
                    name: "count".into(),
                    param_type: ParamType::Integer,
                    description: "".into(),
                    default: Some("not-a-number".into()),
                    required: false,
                },
                RoutineParam {
                    name: "count".into(),
                    param_type: ParamType::String,
                    description: "".into(),
                    default: None,
                    required: false,
                },
            ],
            confirm_before_run: false,
            steps: vec![
                RoutineStep::AgentStep {
                    prompt: "Use {{unknown_var}}".into(),
                    timeout_sec: 0,
                },
                RoutineStep::Snapshot { paths: vec![] },
            ],
        };
        let errs = validate_routine(&bad).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("routine id")));
        assert!(errs.iter().any(|e| e.contains("duplicate parameter")));
        assert!(errs.iter().any(|e| e.contains("integer validation")));
        assert!(errs
            .iter()
            .any(|e| e.contains("undeclared parameter '{{unknown_var}}'")));
        assert!(errs.iter().any(|e| e.contains("timeout_sec")));
        assert!(errs.iter().any(|e| e.contains("snapshot")));
    }

    #[test]
    fn resolve_routine_interpolates_defaults_and_overrides_and_checks_types() {
        let r = find_builtin_routine("research-digest").unwrap();
        let missing_err = resolve_routine(&r, &BTreeMap::new()).unwrap_err();
        assert!(missing_err
            .to_string()
            .contains("Missing required parameter 'topic'"));

        let supplied =
            parse_param_assignments(&["topic=local desktop agents".into(), "max_sources=8".into()])
                .unwrap();
        let plan = resolve_routine(&r, &supplied).unwrap();
        assert_eq!(plan.id, "research-digest");
        assert_eq!(plan.params["topic"], "local desktop agents");
        assert_eq!(plan.params["max_sources"], "8");
        assert!(plan.params["output_path"].ends_with("research-digest.md"));
        match &plan.steps[1] {
            ResolvedStep::AgentStep { prompt, .. } => {
                assert!(prompt.contains("local desktop agents"));
                assert!(prompt.contains("up to 8 key sources"));
                assert!(!prompt.contains("{{"));
            }
            other => panic!("expected AgentStep, got {:?}", other),
        }

        // Invalid integer type rejected
        let bad_type =
            parse_param_assignments(&["topic=test".into(), "max_sources=eight".into()]).unwrap();
        assert!(resolve_routine(&r, &bad_type).is_err());

        // Unknown param rejected
        let unknown =
            parse_param_assignments(&["topic=test".into(), "extra_flag=1".into()]).unwrap();
        assert!(resolve_routine(&r, &unknown)
            .unwrap_err()
            .to_string()
            .contains("Unknown parameter"));
    }

    #[test]
    fn trigger_matcher_handles_exact_phrase_embedded_chinese_and_no_match() {
        let routines = builtin_routines();

        let exact = match_routine_trigger("Morning Briefing!", &routines).unwrap();
        assert_eq!(exact.routine_id, "morning-briefing");
        assert!((exact.score - 1.0).abs() < 1e-4);

        let embedded =
            match_routine_trigger("please run ui smoke verify right now", &routines).unwrap();
        assert_eq!(embedded.routine_id, "ui-smoke-verify");
        assert!(embedded.score >= 0.85);

        let zh = match_routine_trigger("帮我做一下早报汇总吧", &routines).unwrap();
        assert_eq!(zh.routine_id, "morning-briefing");
        assert!(zh.score >= 0.85);

        let token_match =
            match_routine_trigger("can you organize my workspace", &routines).unwrap();
        assert_eq!(token_match.routine_id, "workspace-triage");

        assert!(match_routine_trigger("tell me a random joke about cats", &routines).is_none());
    }

    #[test]
    fn user_routine_directory_overrides_builtin_and_supports_custom_id() {
        let dir = std::env::temp_dir().join(format!("kv-routines-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let mut custom = scaffold_routine("nightly-check").unwrap();
        custom.name = "Nightly Health Check".into();
        fs::write(
            dir.join("nightly-check.json"),
            serde_json::to_string_pretty(&custom).unwrap(),
        )
        .unwrap();

        let mut override_mb = find_builtin_routine("morning-briefing").unwrap();
        override_mb.version = "2.0.0".into();
        fs::write(
            dir.join("morning-briefing.json"),
            serde_json::to_string_pretty(&override_mb).unwrap(),
        )
        .unwrap();

        let all = list_all_routines(Some(&dir));
        assert_eq!(all.len(), builtin_routines().len() + 1);
        let mb = all
            .iter()
            .find(|(r, _, _)| r.id == "morning-briefing")
            .unwrap();
        assert_eq!(mb.0.version, "2.0.0");
        assert_eq!(mb.1.label(), "user");
        assert!(mb.2, "should flag overrides_builtin=true");

        let (resolved, src) = resolve_routine_by_id_or_path("nightly-check", Some(&dir)).unwrap();
        assert_eq!(resolved.name, "Nightly Health Check");
        assert_eq!(src.label(), "user");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sample_docs_routine_json_validates_and_resolves() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let sample = repo_root
            .join("docs")
            .join("examples")
            .join("custom-routine-workflow")
            .join("routine.json");
        let routine = load_routine_file(&sample).expect("load sample routine.json");
        validate_routine(&routine).expect("sample routine.json must pass validation");
        let params = parse_param_assignments(&["project_name=KV-Dive Demo".into()]).unwrap();
        let plan = resolve_routine(&routine, &params).expect("resolve sample routine.json");
        assert_eq!(plan.id, "weekly-status-brief");
        assert_eq!(plan.steps.len(), 4);
    }

    #[test]
    fn distill_routine_from_run_extracts_paths_urls_snapshots_and_validates() {
        let rec = LastRunRecord {
            spoken: "请完成跨软件汇总：\n1. 从 https://arxiv.org/list/cs.AI/recent 读取最新论文编号和标题；\n2. 用 Excel 打开 C:\\work\\paper_tracker.xlsx 写入记录并保存；\n3. 用 Word 打开 C:\\work\\reading_brief.docx 更新后导出 C:\\work\\reading_brief.pdf。".into(),
            reply: "已完成整理并导出 PDF。".into(),
            steps: vec!["inspect_window".into(), "launch_app".into(), "send_keys".into()],
            touched_files: vec![],
            urls: vec![],
            ok: true,
        };
        let routine = distill_routine_from_run(
            "arxiv-weekly-sync",
            Some("arXiv 周报联动"),
            Some("同步本周论文简报"),
            &rec,
        )
        .expect("distill must produce a schema-valid routine");
        validate_routine(&routine).expect("distilled routine must validate cleanly");
        assert_eq!(routine.id, "arxiv-weekly-sync");
        assert!(routine
            .params
            .iter()
            .any(|p| p.name == "target_url" && p.param_type == ParamType::String));
        assert!(routine.params.iter().filter(|p| p.param_type == ParamType::Path).count() == 3);
        assert!(matches!(routine.steps.first(), Some(RoutineStep::Snapshot { .. })));
        assert!(matches!(routine.steps.last(), Some(RoutineStep::CheckFile { .. })));

        // Re-running with overridden parameter resolves cleanly
        let overrides = parse_param_assignments(&[
            "file_3=C:\\work\\q1_brief.pdf".into(),
        ])
        .unwrap();
        let resolved = resolve_routine(&routine, &overrides).expect("resolve with override");
        let has_override_check = resolved.steps.iter().any(|s| match s {
            ResolvedStep::CheckFile { path, .. } => path == "C:\\work\\q1_brief.pdf",
            _ => false,
        });
        assert!(has_override_check);

        // Save/load roundtrip of LastRunRecord
        let tmp = std::env::temp_dir().join(format!("kv-lastrun-{}.json", uuid::Uuid::new_v4()));
        save_last_run_to(&tmp, &rec).unwrap();
        let loaded = load_last_run_from(&tmp).unwrap();
        assert_eq!(loaded, rec);
        let _ = fs::remove_file(&tmp);
    }
}
