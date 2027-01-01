//! CLI subcommand implementation for `kv-dive routine` (`list`, `show`, `init`, `validate`, `run`).

use anyhow::{bail, Result};
use clap::Subcommand;
use kv_core::audit::{AuditActionKind, AuditLogger, AuditOutcome, SnapshotStore};
use kv_core::routine::{
    default_routines_dir, distill_routine_from_run, expand_user_path, find_builtin_routine,
    list_all_routines, load_last_run, load_routine_file, parse_param_assignments, resolve_routine,
    resolve_routine_by_id_or_path, scaffold_routine, validate_routine, LastRunRecord, ResolvedStep,
    Routine,
};
use kv_core::runtime::engine::DesktopEngine;
use kv_core::types::EngineConfig;
#[cfg(target_os = "macos")]
use crate::mac::MacDesktopBackend as PlatformBackend;
#[cfg(target_os = "linux")]
use kv_linux::LinuxDesktopBackend as PlatformBackend;
#[cfg(target_os = "windows")]
use kv_win::WinDesktopBackend as PlatformBackend;
use serde::Serialize;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Subcommand)]
pub enum RoutineCommand {
    /// List built-in and user custom desktop routines
    List {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Pretty-print a routine's schema, parameters, triggers, and steps
    Show {
        /// Routine ID or path to a routine JSON file
        id: String,
        /// Output raw routine JSON
        #[arg(long)]
        json: bool,
    },
    /// Export a built-in template or scaffold a new editable routine JSON file
    Init {
        /// Built-in routine ID to export, or a new kebab-case routine ID to scaffold
        id: String,
        /// Output file path (defaults to ~/.config/kv-dive/routines/<id>.json or %LOCALAPPDATA%\kv-dive\routines\<id>.json)
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
        /// Overwrite output file if it already exists
        #[arg(long)]
        force: bool,
    },
    /// Validate a routine JSON file's schema, typed defaults, and parameter placeholders
    Validate {
        /// Path to the routine JSON file to validate
        path: PathBuf,
        /// Output machine-readable JSON validation result
        #[arg(long)]
        json: bool,
    },
    /// Save the most recently completed desktop run as a reusable parameterized routine
    SaveLast {
        /// New kebab-case routine ID (e.g. "weekly-budget-sync"); optional when --name is provided
        id: Option<String>,
        /// Optional human-readable display name (also derives the routine ID if positional <ID> is omitted)
        #[arg(long)]
        name: Option<String>,
        /// Optional voice/text trigger phrase (e.g. "同步本周预算")
        #[arg(long)]
        trigger: Option<String>,
        /// Distill directly from an explicit prompt string instead of reading last_run.json
        #[arg(long)]
        from_prompt: Option<String>,
        /// Output file path (defaults to user routines dir/<id>.json)
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
        /// Overwrite output file if it already exists
        #[arg(long)]
        force: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Execute (or dry-run) a routine by ID or JSON file path
    Run {
        /// Routine ID (built-in or custom) or path to a routine JSON file
        target: String,
        /// Parameter overrides in KEY=VALUE form (repeatable)
        #[arg(long = "param", value_name = "KEY=VAL")]
        params: Vec<String>,
        /// Resolve parameters and print the exact execution plan without running anything
        #[arg(long)]
        dry_run: bool,
        /// Auto-approve confirmation gates (required in non-interactive shells for guarded routines)
        #[arg(long, short = 'y')]
        yes: bool,
        /// Warm KVMem lanes before executing the first desktop agent step
        #[arg(long)]
        warm: bool,
        /// Output machine-readable JSON summary
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Serialize)]
struct RoutineListItem {
    id: String,
    name: String,
    version: String,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_path: Option<String>,
    overrides_builtin: bool,
    confirm_before_run: bool,
    params: usize,
    steps: usize,
    triggers: Vec<String>,
    description: String,
}

#[derive(Debug, Serialize)]
struct StepExecutionRecord {
    index: usize,
    kind: String,
    outcome: String,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct RoutineRunSummary {
    routine_id: String,
    routine_name: String,
    version: String,
    dry_run: bool,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_snapshot_id: Option<String>,
    steps: Vec<StepExecutionRecord>,
}

fn confirm_prompt(message: &str, auto_yes: bool) -> Result<bool> {
    if auto_yes {
        return Ok(true);
    }
    if !io::stdin().is_terminal() {
        bail!(
            "Confirmation required ('{}'), but stdin is non-interactive. Re-run interactively or pass --yes.",
            message
        );
    }
    print!("  [CONFIRM] {} [y/N]: ", message);
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let ans = line.trim().to_ascii_lowercase();
    Ok(matches!(ans.as_str(), "y" | "yes"))
}

fn check_file_assertion(path: &Path, must_exist: bool, non_empty: bool) -> Result<String> {
    let exists = path.exists();
    if must_exist && !exists {
        bail!("Expected file '{}' does not exist", path.display());
    }
    if !must_exist && exists {
        bail!("File '{}' must not exist, but is present", path.display());
    }
    if exists && non_empty {
        let meta = fs::metadata(path)?;
        if meta.len() == 0 {
            bail!("File '{}' exists but is empty (0 bytes)", path.display());
        }
        return Ok(format!(
            "verified '{}' ({} bytes)",
            path.display(),
            meta.len()
        ));
    }
    Ok(format!("verified '{}' (exists={})", path.display(), exists))
}

fn export_routine_to_path(
    id: &str,
    output: Option<PathBuf>,
    force: bool,
) -> Result<(Routine, PathBuf, bool)> {
    let (routine, from_builtin) = match find_builtin_routine(id) {
        Some(r) => (r, true),
        None => (scaffold_routine(id)?, false),
    };
    let dest =
        output.unwrap_or_else(|| default_routines_dir().join(format!("{}.json", routine.id)));
    if dest.exists() && !force {
        bail!(
            "Output file '{}' already exists (pass --force to overwrite)",
            dest.display()
        );
    }
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let pretty = serde_json::to_string_pretty(&routine)?;
    fs::write(&dest, format!("{}\n", pretty))?;
    Ok((routine, dest, from_builtin))
}

pub async fn run_routine_command(cmd: RoutineCommand, cfg: &EngineConfig) -> Result<()> {
    match cmd {
        RoutineCommand::List { json } => {
            let dir = default_routines_dir();
            let entries = list_all_routines(Some(&dir));
            let items: Vec<RoutineListItem> = entries
                .into_iter()
                .map(|(r, src, overrides)| RoutineListItem {
                    id: r.id,
                    name: r.name,
                    version: r.version,
                    source: src.label().into(),
                    source_path: src.path().map(|p| p.display().to_string()),
                    overrides_builtin: overrides,
                    confirm_before_run: r.confirm_before_run,
                    params: r.params.len(),
                    steps: r.steps.len(),
                    triggers: r.triggers,
                    description: r.description,
                })
                .collect();

            if json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else {
                println!("KV-Dive Routines (user dir: {})", dir.display());
                println!(
                    "  {:<22} {:<8} {:<16} {:<6} {:<7} DESCRIPTION",
                    "ID", "VER", "SOURCE", "STEPS", "GUARD"
                );
                for it in &items {
                    let src_lbl = if it.overrides_builtin {
                        "user (override)"
                    } else {
                        it.source.as_str()
                    };
                    let guard = if it.confirm_before_run { "yes" } else { "no" };
                    println!(
                        "  {:<22} {:<8} {:<16} {:<6} {:<7} {}",
                        it.id, it.version, src_lbl, it.steps, guard, it.description
                    );
                }
                println!("\nTip: inspect details with `kv-dive routine show <id>` or test with `--dry-run`.");
            }
            Ok(())
        }
        RoutineCommand::Show { id, json } => {
            let (routine, src) = resolve_routine_by_id_or_path(&id, None)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&routine)?);
                return Ok(());
            }
            println!(
                "Routine: {} ({}) v{}",
                routine.name, routine.id, routine.version
            );
            println!(
                "  Source         : {}{}",
                src.label(),
                src.path()
                    .map(|p| format!(" ({})", p.display()))
                    .unwrap_or_default()
            );
            println!("  Description    : {}", routine.description);
            println!("  Confirm gate   : {}", routine.confirm_before_run);
            if !routine.triggers.is_empty() {
                println!("  Triggers       : {}", routine.triggers.join(" | "));
            }
            println!("\nParameters ({}):", routine.params.len());
            if routine.params.is_empty() {
                println!("  (none)");
            } else {
                for p in &routine.params {
                    let req = if p.required { "required" } else { "optional" };
                    let def = p
                        .default
                        .as_deref()
                        .map(|d| format!(" default={:?}", d))
                        .unwrap_or_default();
                    println!(
                        "  - {} ({}, {}){} — {}",
                        p.name,
                        p.param_type.as_str(),
                        req,
                        def,
                        p.description
                    );
                }
            }
            println!("\nSteps ({}):", routine.steps.len());
            for (idx, step) in routine.steps.iter().enumerate() {
                match step {
                    kv_core::routine::RoutineStep::AgentStep {
                        prompt,
                        timeout_sec,
                    } => {
                        println!("  {}. [agent_step | {}s] {}", idx + 1, timeout_sec, prompt);
                    }
                    kv_core::routine::RoutineStep::CheckFile {
                        path,
                        must_exist,
                        non_empty,
                    } => {
                        println!(
                            "  {}. [check_file] {} (must_exist={}, non_empty={})",
                            idx + 1,
                            path,
                            must_exist,
                            non_empty
                        );
                    }
                    kv_core::routine::RoutineStep::Confirm { message } => {
                        println!("  {}. [confirm] {}", idx + 1, message);
                    }
                    kv_core::routine::RoutineStep::Snapshot { paths } => {
                        println!("  {}. [snapshot] {}", idx + 1, paths.join(", "));
                    }
                }
            }
            Ok(())
        }
        RoutineCommand::Init { id, output, force } => {
            let (routine, dest, from_builtin) = export_routine_to_path(&id, output, force)?;
            let origin = if from_builtin {
                "exported built-in template"
            } else {
                "scaffolded starter routine"
            };
            println!("[OK] {} '{}' -> {}", origin, routine.id, dest.display());
            println!("Next steps:");
            println!(
                "  1. Validate: kv-dive routine validate \"{}\"",
                dest.display()
            );
            println!(
                "  2. Dry-run : kv-dive routine run \"{}\" --dry-run",
                dest.display()
            );
            Ok(())
        }
        RoutineCommand::SaveLast {
            id,
            name,
            trigger,
            from_prompt,
            output,
            force,
            json,
        } => {
            let resolved_id = resolve_save_last_id(id.as_deref(), name.as_deref())?;
            let record = match from_prompt {
                Some(p) => LastRunRecord {
                    spoken: p,
                    ok: true,
                    ..Default::default()
                },
                None => load_last_run()?,
            };
            let routine = distill_routine_from_run(
                &resolved_id,
                name.as_deref(),
                trigger.as_deref(),
                &record,
            )?;
            let dest = output
                .unwrap_or_else(|| default_routines_dir().join(format!("{}.json", routine.id)));
            if dest.exists() && !force {
                bail!(
                    "Output file '{}' already exists (pass --force to overwrite)",
                    dest.display()
                );
            }
            if let Some(parent) = dest.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            let pretty = serde_json::to_string_pretty(&routine)?;
            fs::write(&dest, format!("{}\n", pretty))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "id": routine.id,
                        "name": routine.name,
                        "path": dest.display().to_string(),
                        "params": routine.params.len(),
                        "steps": routine.steps.len(),
                        "triggers": routine.triggers,
                    }))?
                );
            } else {
                println!(
                    "[OK] Saved reusable routine '{}' ({} params, {} steps) -> {}",
                    routine.id,
                    routine.params.len(),
                    routine.steps.len(),
                    dest.display()
                );
                println!(
                    "  Dry-run: kv-dive routine run \"{}\" --dry-run",
                    routine.id
                );
                println!("  Run    : kv-dive routine run \"{}\"", routine.id);
            }
            Ok(())
        }
        RoutineCommand::Validate { path, json } => {
            let routine = load_routine_file(&path)?;
            match validate_routine(&routine) {
                Ok(()) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "valid": true,
                                "path": path.display().to_string(),
                                "id": routine.id,
                                "version": routine.version,
                                "params": routine.params.len(),
                                "steps": routine.steps.len(),
                                "errors": []
                            }))?
                        );
                    } else {
                        println!(
                            "[OK] Routine '{}' v{} ({}) is valid ({} params, {} steps).",
                            routine.id,
                            routine.version,
                            path.display(),
                            routine.params.len(),
                            routine.steps.len()
                        );
                    }
                    Ok(())
                }
                Err(errs) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "valid": false,
                                "path": path.display().to_string(),
                                "id": routine.id,
                                "errors": errs
                            }))?
                        );
                    } else {
                        eprintln!("[FAIL] Routine '{}' failed validation:", path.display());
                        for e in &errs {
                            eprintln!("  - {}", e);
                        }
                    }
                    bail!("Routine validation failed with {} error(s)", errs.len());
                }
            }
        }
        RoutineCommand::Run {
            target,
            params,
            dry_run,
            yes,
            warm,
            json,
        } => {
            let (routine, _) = resolve_routine_by_id_or_path(&target, None)?;
            let supplied = parse_param_assignments(&params)?;
            let resolved = resolve_routine(&routine, &supplied)?;

            if dry_run {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "dry_run": true,
                            "plan": resolved
                        }))?
                    );
                } else {
                    println!(
                        "[DRY-RUN] Routine '{}' ({}) v{}",
                        resolved.id, resolved.name, resolved.version
                    );
                    println!("  Confirm before run: {}", resolved.confirm_before_run);
                    if !resolved.params.is_empty() {
                        println!("  Resolved parameters:");
                        for (k, v) in &resolved.params {
                            println!("    {} = {:?}", k, v);
                        }
                    }
                    println!("  Execution plan ({} steps):", resolved.steps.len());
                    for (idx, step) in resolved.steps.iter().enumerate() {
                        match step {
                            ResolvedStep::AgentStep {
                                prompt,
                                timeout_sec,
                            } => println!(
                                "    {}. [agent_step | {}s] {}",
                                idx + 1,
                                timeout_sec,
                                prompt
                            ),
                            ResolvedStep::CheckFile {
                                path,
                                must_exist,
                                non_empty,
                            } => println!(
                                "    {}. [check_file] {} (must_exist={}, non_empty={})",
                                idx + 1,
                                expand_user_path(path).display(),
                                must_exist,
                                non_empty
                            ),
                            ResolvedStep::Confirm { message } => {
                                println!("    {}. [confirm] {}", idx + 1, message);
                            }
                            ResolvedStep::Snapshot { paths } => {
                                let expanded: Vec<String> = paths
                                    .iter()
                                    .map(|p| expand_user_path(p).display().to_string())
                                    .collect();
                                println!("    {}. [snapshot] {}", idx + 1, expanded.join(", "));
                            }
                        }
                    }
                    println!("\n(No files or desktop windows were modified.)");
                }
                return Ok(());
            }

            let audit = AuditLogger::default_logger();
            let snapshots = SnapshotStore::default_store();

            if resolved.confirm_before_run {
                let msg = format!(
                    "Start routine '{}' ({}) with {} step(s)?",
                    resolved.id,
                    resolved.name,
                    resolved.steps.len()
                );
                let approved = confirm_prompt(&msg, yes)?;
                let _ = audit.record(
                    AuditActionKind::ConfirmGate,
                    msg,
                    Some(resolved.id.clone()),
                    if approved {
                        AuditOutcome::Ok
                    } else {
                        AuditOutcome::Denied
                    },
                    None,
                );
                if !approved {
                    println!("[CANCELLED] Routine '{}' aborted by user.", resolved.id);
                    return Ok(());
                }
            }

            let _ = audit.record(
                AuditActionKind::RoutineStart,
                format!(
                    "Started routine '{}' v{} ({} steps)",
                    resolved.id,
                    resolved.version,
                    resolved.steps.len()
                ),
                Some(resolved.id.clone()),
                AuditOutcome::Ok,
                None,
            );

            let mut engine: Option<Arc<DesktopEngine>> = None;
            let mut step_records = Vec::with_capacity(resolved.steps.len());
            let mut last_snapshot_id: Option<String> = None;

            for (idx, step) in resolved.steps.iter().enumerate() {
                let step_no = idx + 1;
                match step {
                    ResolvedStep::Snapshot { paths } => {
                        let expanded: Vec<PathBuf> =
                            paths.iter().map(|p| expand_user_path(p)).collect();
                        let existing_count = expanded.iter().filter(|p| p.exists()).count();
                        if existing_count == 0 {
                            let detail = format!(
                                "skipped snapshot (none of {} target path(s) exist yet)",
                                expanded.len()
                            );
                            let _ = audit.record(
                                AuditActionKind::SnapshotCreate,
                                detail.clone(),
                                Some(resolved.id.clone()),
                                AuditOutcome::Skipped,
                                None,
                            );
                            if !json {
                                println!(
                                    "  [{}/{}] [snapshot] {}",
                                    step_no,
                                    resolved.steps.len(),
                                    detail
                                );
                            }
                            step_records.push(StepExecutionRecord {
                                index: step_no,
                                kind: "snapshot".into(),
                                outcome: "skipped".into(),
                                detail,
                                snapshot_id: None,
                            });
                        } else {
                            let reason = format!("routine:{}", resolved.id);
                            let created = snapshots.create_snapshot(&expanded, &reason, true)?;
                            let sid = created.manifest.id.clone();
                            let detail = format!(
                                "snapshotted {} file(s) ({} bytes) -> {}",
                                created.manifest.files.len(),
                                created.manifest.total_bytes,
                                sid
                            );
                            let _ = audit.record(
                                AuditActionKind::SnapshotCreate,
                                detail.clone(),
                                Some(resolved.id.clone()),
                                AuditOutcome::Ok,
                                Some(sid.clone()),
                            );
                            if !json {
                                println!(
                                    "  [{}/{}] [snapshot] {}",
                                    step_no,
                                    resolved.steps.len(),
                                    detail
                                );
                            }
                            last_snapshot_id = Some(sid.clone());
                            step_records.push(StepExecutionRecord {
                                index: step_no,
                                kind: "snapshot".into(),
                                outcome: "ok".into(),
                                detail,
                                snapshot_id: Some(sid),
                            });
                        }
                    }
                    ResolvedStep::Confirm { message } => {
                        let approved = confirm_prompt(message, yes)?;
                        let _ = audit.record(
                            AuditActionKind::ConfirmGate,
                            message.clone(),
                            Some(resolved.id.clone()),
                            if approved {
                                AuditOutcome::Ok
                            } else {
                                AuditOutcome::Denied
                            },
                            last_snapshot_id.clone(),
                        );
                        if !approved {
                            let _ = audit.record(
                                AuditActionKind::RoutineComplete,
                                format!("Routine '{}' cancelled at step {}", resolved.id, step_no),
                                Some(resolved.id.clone()),
                                AuditOutcome::Denied,
                                last_snapshot_id.clone(),
                            );
                            println!(
                                "[CANCELLED] Routine '{}' stopped at confirmation step {}.",
                                resolved.id, step_no
                            );
                            return Ok(());
                        }
                        step_records.push(StepExecutionRecord {
                            index: step_no,
                            kind: "confirm".into(),
                            outcome: "ok".into(),
                            detail: "confirmed".into(),
                            snapshot_id: last_snapshot_id.clone(),
                        });
                    }
                    ResolvedStep::CheckFile {
                        path,
                        must_exist,
                        non_empty,
                    } => {
                        let expanded = expand_user_path(path);
                        match check_file_assertion(&expanded, *must_exist, *non_empty) {
                            Ok(detail) => {
                                let _ = audit.record(
                                    AuditActionKind::RoutineStep,
                                    detail.clone(),
                                    Some(expanded.display().to_string()),
                                    AuditOutcome::Ok,
                                    last_snapshot_id.clone(),
                                );
                                if !json {
                                    println!(
                                        "  [{}/{}] [check_file] {}",
                                        step_no,
                                        resolved.steps.len(),
                                        detail
                                    );
                                }
                                step_records.push(StepExecutionRecord {
                                    index: step_no,
                                    kind: "check_file".into(),
                                    outcome: "ok".into(),
                                    detail,
                                    snapshot_id: last_snapshot_id.clone(),
                                });
                            }
                            Err(e) => {
                                let _ = audit.record(
                                    AuditActionKind::RoutineStep,
                                    format!("check_file failed: {}", e),
                                    Some(expanded.display().to_string()),
                                    AuditOutcome::Failed,
                                    last_snapshot_id.clone(),
                                );
                                let _ = audit.record(
                                    AuditActionKind::RoutineComplete,
                                    format!("Routine '{}' failed at step {}", resolved.id, step_no),
                                    Some(resolved.id.clone()),
                                    AuditOutcome::Failed,
                                    last_snapshot_id.clone(),
                                );
                                return Err(e);
                            }
                        }
                    }
                    ResolvedStep::AgentStep {
                        prompt,
                        timeout_sec,
                    } => {
                        if engine.is_none() {
                            let backend = Arc::new(PlatformBackend::new(None));
                            let eng = Arc::new(DesktopEngine::new(backend, cfg.clone()));
                            if warm {
                                let _ = eng.warm().await;
                            }
                            engine = Some(eng);
                        }
                        let eng = engine.as_ref().expect("engine initialized");
                        if !json {
                            println!(
                                "  [{}/{}] [agent_step | {}s] Running desktop task...",
                                step_no,
                                resolved.steps.len(),
                                timeout_sec
                            );
                        }
                        match tokio::time::timeout(
                            Duration::from_secs(*timeout_sec),
                            eng.run(prompt),
                        )
                        .await
                        {
                            Ok(outcome) => {
                                let detail = format!(
                                    "route={} elapsed={}ms reply={}",
                                    outcome.route, outcome.elapsed_ms, outcome.reply
                                );
                                let _ = audit.record(
                                    AuditActionKind::RoutineStep,
                                    detail.clone(),
                                    Some(resolved.id.clone()),
                                    AuditOutcome::Ok,
                                    last_snapshot_id.clone(),
                                );
                                if !json {
                                    println!(
                                        "  [{}/{}] [agent_step] Done ({}ms, route={}): {}",
                                        step_no,
                                        resolved.steps.len(),
                                        outcome.elapsed_ms,
                                        outcome.route,
                                        outcome.reply
                                    );
                                }
                                step_records.push(StepExecutionRecord {
                                    index: step_no,
                                    kind: "agent_step".into(),
                                    outcome: "ok".into(),
                                    detail,
                                    snapshot_id: last_snapshot_id.clone(),
                                });
                            }
                            Err(_) => {
                                let _ = eng.interrupt("routine_step_timeout").await;
                                let msg = format!(
                                    "agent_step {} timed out after {}s",
                                    step_no, timeout_sec
                                );
                                let _ = audit.record(
                                    AuditActionKind::RoutineStep,
                                    msg.clone(),
                                    Some(resolved.id.clone()),
                                    AuditOutcome::Failed,
                                    last_snapshot_id.clone(),
                                );
                                let _ = audit.record(
                                    AuditActionKind::RoutineComplete,
                                    format!("Routine '{}' failed: {}", resolved.id, msg),
                                    Some(resolved.id.clone()),
                                    AuditOutcome::Failed,
                                    last_snapshot_id.clone(),
                                );
                                bail!("{}", msg);
                            }
                        }
                    }
                }
            }

            let _ = audit.record(
                AuditActionKind::RoutineComplete,
                format!("Routine '{}' completed successfully", resolved.id),
                Some(resolved.id.clone()),
                AuditOutcome::Ok,
                last_snapshot_id.clone(),
            );

            let summary = RoutineRunSummary {
                routine_id: resolved.id,
                routine_name: resolved.name,
                version: resolved.version,
                dry_run: false,
                ok: true,
                last_snapshot_id: last_snapshot_id.clone(),
                steps: step_records,
            };

            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!(
                    "\n[DONE] Routine '{}' finished ({} step(s)).",
                    summary.routine_id,
                    summary.steps.len()
                );
                if let Some(ref sid) = last_snapshot_id {
                    println!("  Rollback available: kv-dive undo --id {}", sid);
                }
            }
            Ok(())
        }
    }
}

fn resolve_save_last_id(id: Option<&str>, name: Option<&str>) -> Result<String> {
    if let Some(raw) = id.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(raw.to_string());
    }
    let Some(raw_name) = name.map(str::trim).filter(|s| !s.is_empty()) else {
        bail!(
            "Missing routine identifier: pass a positional <ID> (e.g. `kv-dive routine save-last weekly-sync`) or `--name <NAME>`"
        );
    };
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw_name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.len() >= 2 && slug.as_bytes()[0].is_ascii_alphanumeric() {
        return Ok(slug);
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok(format!("routine-{}", ts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "kv-cli-routine-{}-{}-{}",
            tag,
            std::process::id(),
            seq
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn export_routine_exports_builtin_and_scaffolds_custom_and_respects_force() {
        let dir = temp_dir("export");
        let out_builtin = dir.join("morning-briefing.json");
        let (r, dest, is_builtin) =
            export_routine_to_path("morning-briefing", Some(out_builtin.clone()), false).unwrap();
        assert!(is_builtin);
        assert_eq!(dest, out_builtin);
        assert_eq!(r.id, "morning-briefing");
        let reloaded = load_routine_file(&out_builtin).unwrap();
        assert!(validate_routine(&reloaded).is_ok());

        // Refuses overwrite without --force
        assert!(
            export_routine_to_path("morning-briefing", Some(out_builtin.clone()), false).is_err()
        );
        // Succeeds with --force
        assert!(export_routine_to_path("morning-briefing", Some(out_builtin), true).is_ok());

        // Scaffolds custom routine
        let out_custom = dir.join("weekly-sync.json");
        let (rc, _, is_b2) =
            export_routine_to_path("weekly-sync", Some(out_custom.clone()), false).unwrap();
        assert!(!is_b2);
        assert_eq!(rc.id, "weekly-sync");
        assert!(validate_routine(&load_routine_file(&out_custom).unwrap()).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_file_assertion_enforces_existence_and_non_empty() {
        let dir = temp_dir("checkfile");
        let f = dir.join("out.txt");
        assert!(check_file_assertion(&f, true, false).is_err());
        assert!(check_file_assertion(&f, false, false).is_ok());

        fs::write(&f, "").unwrap();
        assert!(check_file_assertion(&f, true, false).is_ok());
        assert!(check_file_assertion(&f, true, true).is_err());

        fs::write(&f, "content").unwrap();
        assert!(check_file_assertion(&f, true, true).is_ok());
        assert!(check_file_assertion(&f, false, false).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_save_last_id_supports_positional_and_name_fallback() {
        assert_eq!(
            resolve_save_last_id(Some("weekly-budget-sync"), None).unwrap(),
            "weekly-budget-sync"
        );
        assert_eq!(
            resolve_save_last_id(None, Some("Weekly Budget Sync!")).unwrap(),
            "weekly-budget-sync"
        );
        assert_eq!(
            resolve_save_last_id(None, Some("my_flow_01")).unwrap(),
            "my-flow-01"
        );
        let cjk_id = resolve_save_last_id(None, Some("每周报销汇总")).unwrap();
        assert!(cjk_id.starts_with("routine-"));
        assert!(resolve_save_last_id(None, None).is_err());
    }
}
