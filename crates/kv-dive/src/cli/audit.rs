//! CLI subcommands for pre-edit snapshot rollback (`kv-dive undo`) and sanitized audit
//! trail inspection (`kv-dive audit`).

use anyhow::Result;
use kv_core::audit::{
    default_audit_log_path, default_snapshot_dir, AuditActionKind, AuditLogger, AuditOutcome,
    SnapshotLimits, SnapshotStore,
};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct UndoOptions {
    pub list: bool,
    pub id: Option<String>,
    pub dry_run: bool,
    pub json: bool,
    pub snapshot_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct AuditViewOptions {
    pub tail: usize,
    pub json: bool,
    pub file: Option<PathBuf>,
}

pub fn run_undo(opts: UndoOptions) -> Result<()> {
    let dir = opts.snapshot_dir.unwrap_or_else(default_snapshot_dir);
    let store = SnapshotStore::new(dir.clone(), SnapshotLimits::default());

    if opts.list {
        let snaps = store.list_snapshots()?;
        if opts.json {
            println!("{}", serde_json::to_string_pretty(&snaps)?);
            return Ok(());
        }
        if snaps.is_empty() {
            println!("No snapshots found under {}.", dir.display());
            return Ok(());
        }
        println!(
            "KV-Dive Rollback Snapshots ({} available under {}):",
            snaps.len(),
            dir.display()
        );
        println!(
            "  {:<24} {:<22} {:<6} {:<10} REASON",
            "SNAPSHOT ID", "CREATED (UTC)", "FILES", "BYTES"
        );
        for s in &snaps {
            println!(
                "  {:<24} {:<22} {:<6} {:<10} {}",
                s.id,
                s.created_utc,
                s.files.len(),
                s.total_bytes,
                s.reason
            );
        }
        println!("\nRestore latest : kv-dive undo --dry-run   (omit --dry-run to apply)");
        println!("Restore by ID  : kv-dive undo --id <SNAPSHOT_ID>");
        return Ok(());
    }

    let report = store.restore_snapshot(opts.id.as_deref(), opts.dry_run)?;

    if !opts.dry_run {
        let audit = AuditLogger::default_logger();
        let _ = audit.record(
            AuditActionKind::SnapshotRestore,
            format!(
                "Restored {} file(s) from snapshot {}",
                report.items.len(),
                report.snapshot_id
            ),
            report
                .items
                .first()
                .map(|i| i.original_path.display().to_string()),
            AuditOutcome::Ok,
            Some(report.snapshot_id.clone()),
        );
    }

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let mode = if report.dry_run {
        "DRY-RUN RESTORE"
    } else {
        "RESTORED"
    };
    println!(
        "[{}] Snapshot {} ({} file(s)):",
        mode,
        report.snapshot_id,
        report.items.len()
    );
    for item in &report.items {
        let action = if report.dry_run {
            "would restore"
        } else {
            "restored"
        };
        println!(
            "  - {} {} ({} bytes, sha256={}...)",
            action,
            item.original_path.display(),
            item.size_bytes,
            &item.sha256[..12.min(item.sha256.len())]
        );
    }
    if report.dry_run {
        println!("\n(Dry-run only — no files were modified. Re-run without --dry-run to restore.)");
    }
    Ok(())
}

pub fn run_audit(opts: AuditViewOptions) -> Result<()> {
    let path = opts.file.unwrap_or_else(default_audit_log_path);
    let logger = AuditLogger::new(path.clone());
    let (entries, skipped) = logger.read_recent(opts.tail)?;

    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "path": path.display().to_string(),
                "count": entries.len(),
                "skipped_malformed": skipped,
                "entries": entries
            }))?
        );
        return Ok(());
    }

    if entries.is_empty() {
        println!("No audit entries found at {}.", path.display());
        if skipped > 0 {
            println!("  (skipped {} malformed line(s))", skipped);
        }
        return Ok(());
    }

    println!(
        "KV-Dive Audit Trail (last {} entries from {}):",
        entries.len(),
        path.display()
    );
    for e in &entries {
        let snap = e
            .snapshot_id
            .as_deref()
            .map(|s| format!(" snap={}", s))
            .unwrap_or_default();
        let target = e
            .target
            .as_deref()
            .map(|t| format!(" target={}", t))
            .unwrap_or_default();
        println!(
            "  {} [{:<7}] {:<16}{}{} — {}",
            e.ts_utc,
            e.outcome.as_str(),
            e.action.as_str(),
            target,
            snap,
            e.summary
        );
    }
    if skipped > 0 {
        println!("  (note: skipped {} malformed line(s))", skipped);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("kv-cli-audit-{}-{}-{}", tag, std::process::id(), n));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cli_undo_list_dry_run_and_restore_and_audit_view_roundtrip() {
        let dir = temp_dir("roundtrip");
        let ws = dir.join("ws");
        let snaps = dir.join("snaps");
        let audit_path = dir.join("audit.jsonl");
        fs::create_dir_all(&ws).unwrap();

        let target = ws.join("draft.md");
        fs::write(&target, "original draft").unwrap();

        let store = SnapshotStore::new(snaps.clone(), SnapshotLimits::default());
        let created = store
            .create_snapshot(std::slice::from_ref(&target), "cli-test", false)
            .unwrap();
        fs::write(&target, "edited draft").unwrap();

        // --list works
        run_undo(UndoOptions {
            list: true,
            id: None,
            dry_run: false,
            json: true,
            snapshot_dir: Some(snaps.clone()),
        })
        .unwrap();

        // --dry-run leaves file untouched
        run_undo(UndoOptions {
            list: false,
            id: Some(created.manifest.id.clone()),
            dry_run: true,
            json: true,
            snapshot_dir: Some(snaps.clone()),
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "edited draft");

        // real restore via store restores original content
        let rep = store
            .restore_snapshot(Some(&created.manifest.id), false)
            .unwrap();
        assert_eq!(rep.items.len(), 1);
        assert_eq!(fs::read_to_string(&target).unwrap(), "original draft");

        // audit log view works
        let logger = AuditLogger::new(audit_path.clone());
        logger
            .record(
                AuditActionKind::SnapshotRestore,
                "Restored draft.md",
                Some(target.display().to_string()),
                AuditOutcome::Ok,
                Some(created.manifest.id),
            )
            .unwrap();
        run_audit(AuditViewOptions {
            tail: 10,
            json: true,
            file: Some(audit_path),
        })
        .unwrap();

        let _ = fs::remove_dir_all(&dir);
    }
}
