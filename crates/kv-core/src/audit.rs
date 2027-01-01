//! Append-only structured JSONL audit trail with automatic secret redaction and a
//! bounded, SHA-256-verified pre-edit workspace file snapshot & rollback manager.

use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// Default maximum number of retained snapshots before oldest entries are pruned.
pub const DEFAULT_MAX_SNAPSHOTS: usize = 50;
/// Default maximum cumulative snapshot payload size (100 MiB) before oldest entries are pruned.
pub const DEFAULT_MAX_SNAPSHOT_BYTES: u64 = 100 * 1024 * 1024;

static SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(0);

static RE_BEARER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(Bearer\s+)[A-Za-z0-9._~+/=-]{8,}").unwrap());
static RE_AUTH_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b(authorization\s*[:=]\s*)(?:basic|token|digest)\s+[^\s,;'"}\]]+"#).unwrap()
});
static RE_URL_CREDS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(https?://[^/\s:@]+:)([^/\s@]+)(@)").unwrap());
static RE_SK_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bsk-(?:proj-|ant-[A-Za-z0-9_-]*|live-|test-)?[A-Za-z0-9_-]{12,}\b").unwrap()
});
static RE_GH_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{16,}|github_pat_[A-Za-z0-9_]{20,})\b")
        .unwrap()
});
static RE_CLOUD_KEYS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:AIza[0-9A-Za-z_-]{20,}|xox[baprs]-[0-9A-Za-z-]{10,}|AKIA[0-9A-Z]{16})\b")
        .unwrap()
});
static RE_KV_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(api[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|secret[_-]?key|client[_-]?secret|private[_-]?key|password|passwd|pwd)\s*([:=])\s*("[^"]*"|'[^']*'|[^\s,;}\]]+)"#,
    )
    .unwrap()
});

/// Automatically redact API keys, bearer tokens, authorization headers, URL credentials,
/// and password/secret key-value pairs before text is written to the audit log.
pub fn sanitize_audit_text(input: &str) -> String {
    let s = RE_URL_CREDS.replace_all(input, "${1}[REDACTED]${3}");
    let s = RE_BEARER.replace_all(&s, "${1}[REDACTED]");
    let s = RE_AUTH_HEADER.replace_all(&s, "${1}[REDACTED]");
    let s = RE_SK_KEY.replace_all(&s, "[REDACTED_KEY]");
    let s = RE_GH_TOKEN.replace_all(&s, "[REDACTED_TOKEN]");
    let s = RE_CLOUD_KEYS.replace_all(&s, "[REDACTED_KEY]");
    let s = RE_KV_SECRET.replace_all(&s, "${1}${2}[REDACTED]");
    s.into_owned()
}

/// Current wall-clock time in milliseconds since UNIX epoch.
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Format an epoch-millisecond timestamp as a compact RFC 3339 / ISO-8601 UTC string
/// (`YYYY-MM-DDTHH:MM:SSZ`) without requiring an external datetime crate.
pub fn format_utc_iso8601(epoch_ms: u64) -> String {
    let total_secs = epoch_ms / 1000;
    let days = (total_secs / 86_400) as i64;
    let rem_secs = total_secs % 86_400;
    let hour = rem_secs / 3_600;
    let min = (rem_secs % 3_600) / 60;
    let sec = rem_secs % 60;

    // Howard Hinnant's civil_from_days algorithm (Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + i64::from(month <= 2);

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hour, min, sec
    )
}

fn default_data_root() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("KV-Dive")
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("share"))
            })
            .unwrap_or_else(std::env::temp_dir)
            .join("kv-dive")
    }
}

/// Default platform path for the append-only audit JSONL file.
pub fn default_audit_log_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("DIVE_AUDIT_LOG") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    default_data_root().join("audit.jsonl")
}

/// Default platform directory for pre-edit workspace snapshots.
pub fn default_snapshot_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("DIVE_SNAPSHOT_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    default_data_root().join("snapshots")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditActionKind {
    RoutineStart,
    RoutineStep,
    RoutineComplete,
    SnapshotCreate,
    SnapshotRestore,
    FileMutation,
    McpInstall,
    ConfirmGate,
    DesktopAction,
}

impl AuditActionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::RoutineStart => "routine_start",
            Self::RoutineStep => "routine_step",
            Self::RoutineComplete => "routine_complete",
            Self::SnapshotCreate => "snapshot_create",
            Self::SnapshotRestore => "snapshot_restore",
            Self::FileMutation => "file_mutation",
            Self::McpInstall => "mcp_install",
            Self::ConfirmGate => "confirm_gate",
            Self::DesktopAction => "desktop_action",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditOutcome {
    Ok,
    Denied,
    Failed,
    DryRun,
    Skipped,
}

impl AuditOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Denied => "denied",
            Self::Failed => "failed",
            Self::DryRun => "dry_run",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub ts_epoch_ms: u64,
    pub ts_utc: String,
    pub action: AuditActionKind,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub outcome: AuditOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

impl AuditEntry {
    pub fn new(
        action: AuditActionKind,
        summary: impl Into<String>,
        target: Option<String>,
        outcome: AuditOutcome,
        snapshot_id: Option<String>,
    ) -> Self {
        let ts = now_epoch_ms();
        Self {
            ts_epoch_ms: ts,
            ts_utc: format_utc_iso8601(ts),
            action,
            summary: summary.into(),
            target,
            outcome,
            snapshot_id,
            metadata: BTreeMap::new(),
        }
    }

    pub fn with_meta(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), val.into());
        self
    }

    /// Return a copy with all free-form string fields scrubbed by [`sanitize_audit_text`].
    pub fn sanitized(&self) -> Self {
        let metadata = self
            .metadata
            .iter()
            .map(|(k, v)| (k.clone(), sanitize_audit_text(v)))
            .collect();
        Self {
            ts_epoch_ms: self.ts_epoch_ms,
            ts_utc: self.ts_utc.clone(),
            action: self.action.clone(),
            summary: sanitize_audit_text(&self.summary),
            target: self.target.as_deref().map(sanitize_audit_text),
            outcome: self.outcome.clone(),
            snapshot_id: self.snapshot_id.clone(),
            metadata,
        }
    }
}

/// Append-only structured JSONL audit log writer & reader.
#[derive(Debug, Clone)]
pub struct AuditLogger {
    path: PathBuf,
}

impl AuditLogger {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_logger() -> Self {
        Self::new(default_audit_log_path())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Sanitize and append a single audit record as one JSONL line.
    pub fn log(&self, entry: AuditEntry) -> Result<AuditEntry> {
        let clean = entry.sanitized();
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("create audit log directory '{}'", parent.display())
                })?;
            }
        }
        let line = serde_json::to_string(&clean)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("open audit log '{}'", self.path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
        }
        writeln!(file, "{}", line)?;
        file.flush()?;
        Ok(clean)
    }

    /// Convenience wrapper to build, sanitize, and append an [`AuditEntry`].
    pub fn record(
        &self,
        action: AuditActionKind,
        summary: impl Into<String>,
        target: Option<String>,
        outcome: AuditOutcome,
        snapshot_id: Option<String>,
    ) -> Result<AuditEntry> {
        self.log(AuditEntry::new(
            action,
            summary,
            target,
            outcome,
            snapshot_id,
        ))
    }

    /// Read all valid entries from the JSONL file, skipping malformed lines.
    /// Returns `(entries, skipped_malformed_lines)`.
    pub fn read_all(&self) -> Result<(Vec<AuditEntry>, usize)> {
        if !self.path.is_file() {
            return Ok((Vec::new(), 0));
        }
        let file = fs::File::open(&self.path)
            .with_context(|| format!("read audit log '{}'", self.path.display()))?;
        let reader = BufReader::new(file);
        let mut out = Vec::new();
        let mut skipped = 0usize;
        for line_res in reader.lines() {
            let line = line_res?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<AuditEntry>(trimmed) {
                Ok(entry) => out.push(entry),
                Err(_) => skipped += 1,
            }
        }
        Ok((out, skipped))
    }

    /// Return the last `tail` audit entries (in chronological order) plus skipped malformed count.
    pub fn read_recent(&self, tail: usize) -> Result<(Vec<AuditEntry>, usize)> {
        let (mut all, skipped) = self.read_all()?;
        if tail == 0 {
            return Ok((Vec::new(), skipped));
        }
        if all.len() > tail {
            let drop_n = all.len() - tail;
            all.drain(0..drop_n);
        }
        Ok((all, skipped))
    }
}

/// Retention bounds enforced automatically by [`SnapshotStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotLimits {
    pub max_snapshots: usize,
    pub max_total_bytes: u64,
}

impl Default for SnapshotLimits {
    fn default() -> Self {
        Self {
            max_snapshots: DEFAULT_MAX_SNAPSHOTS,
            max_total_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotFileEntry {
    pub original_path: String,
    pub stored_rel_path: String,
    pub sha256: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unix_mode: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub id: String,
    pub created_epoch_ms: u64,
    pub created_utc: String,
    pub reason: String,
    pub total_bytes: u64,
    pub files: Vec<SnapshotFileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotCreateOutcome {
    pub manifest: SnapshotManifest,
    pub skipped_missing: Vec<PathBuf>,
    pub pruned_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotRestoreItem {
    pub original_path: PathBuf,
    pub size_bytes: u64,
    pub sha256: String,
    pub existed_before: bool,
    pub restored: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotRestoreReport {
    pub snapshot_id: String,
    pub dry_run: bool,
    pub items: Vec<SnapshotRestoreItem>,
}

fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{:02x}", b);
    }
    hex
}

fn sha256_file_hex(path: &Path) -> Result<(String, u64)> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{:02x}", b);
    }
    Ok((hex, total))
}

/// Strictly validate a snapshot identifier so it cannot escape `<store_dir>`.
pub fn validate_snapshot_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 80 {
        bail!("Invalid snapshot id '{}': length must be 1..=80", id);
    }
    if id == "." || id == ".." {
        bail!("Invalid snapshot id '{}'", id);
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        bail!(
            "Invalid snapshot id '{}': only ASCII letters, digits, '-' and '_' are allowed",
            id
        );
    }
    Ok(())
}

fn reject_parent_dir_components(path: &Path, label: &str) -> Result<()> {
    if path.as_os_str().is_empty() {
        bail!("{} path must not be empty", label);
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            bail!(
                "Path traversal ('..') is forbidden in {} path: '{}'",
                label,
                path.display()
            );
        }
    }
    Ok(())
}

fn ensure_path_not_symlink(path: &Path, label: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!(
                    "Symlink is forbidden for {} path: '{}'",
                    label,
                    path.display()
                );
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow!(
            "Unable to inspect {} path '{}': {}",
            label,
            path.display(),
            e
        )),
    }
}

fn validate_stored_rel_path(rel: &str) -> Result<PathBuf> {
    let p = Path::new(rel);
    reject_parent_dir_components(p, "snapshot blob")?;
    if p.is_absolute() {
        bail!("Snapshot blob path must be relative: '{}'", rel);
    }
    let comps: Vec<Component<'_>> = p.components().collect();
    if comps.len() != 2 {
        bail!(
            "Snapshot blob path must be of the form 'files/<name>', got '{}'",
            rel
        );
    }
    match (comps[0], comps[1]) {
        (Component::Normal(dir), Component::Normal(file)) if dir == "files" && !file.is_empty() => {
            Ok(PathBuf::from(dir).join(file))
        }
        _ => bail!(
            "Snapshot blob path must stay directly under 'files/', got '{}'",
            rel
        ),
    }
}

fn validate_restore_target(target: &Path, allowed_root: Option<&Path>) -> Result<()> {
    reject_parent_dir_components(target, "restore target")?;
    if !target.is_absolute() {
        bail!(
            "Restore target path must be absolute: '{}'",
            target.display()
        );
    }
    ensure_path_not_symlink(target, "restore target")?;
    if let Ok(meta) = fs::symlink_metadata(target) {
        if meta.is_dir() {
            bail!(
                "Restore target is a directory, not a file: '{}'",
                target.display()
            );
        }
    }

    let parent = target.parent().ok_or_else(|| {
        anyhow!(
            "Restore target has no parent directory: '{}'",
            target.display()
        )
    })?;
    ensure_path_not_symlink(parent, "restore target parent")?;

    // Inspect nearest existing ancestor (and ensure no existing path segment below allowed_root is a symlink).
    if let Some(root) = allowed_root {
        let canon_root = fs::canonicalize(root)
            .with_context(|| format!("canonicalize allowed rollback root '{}'", root.display()))?;
        // Walk existing ancestors starting at `parent` until we hit an existing directory.
        let mut cursor = Some(parent);
        let mut nearest_existing: Option<&Path> = None;
        while let Some(dir) = cursor {
            if let Ok(meta) = fs::symlink_metadata(dir) {
                if meta.file_type().is_symlink() {
                    bail!(
                        "Symlink ancestor '{}' detected during restore of '{}'",
                        dir.display(),
                        target.display()
                    );
                }
                if nearest_existing.is_none() {
                    nearest_existing = Some(dir);
                }
                if let Ok(canon_dir) = fs::canonicalize(dir) {
                    if canon_dir == canon_root {
                        break;
                    }
                }
            }
            cursor = dir.parent();
        }
        let existing = nearest_existing.ok_or_else(|| {
            anyhow!(
                "No existing ancestor directory found for restore target '{}'",
                target.display()
            )
        })?;
        let canon_existing = fs::canonicalize(existing)
            .with_context(|| format!("canonicalize restore ancestor '{}'", existing.display()))?;
        if !canon_existing.starts_with(&canon_root) {
            bail!(
                "Restore target '{}' escapes allowed root '{}'",
                target.display(),
                canon_root.display()
            );
        }
    }

    Ok(())
}

/// Bounded pre-edit workspace file snapshot and rollback manager.
#[derive(Debug, Clone)]
pub struct SnapshotStore {
    root_dir: PathBuf,
    limits: SnapshotLimits,
}

impl SnapshotStore {
    pub fn new(root_dir: PathBuf, limits: SnapshotLimits) -> Self {
        Self { root_dir, limits }
    }

    pub fn default_store() -> Self {
        Self::new(default_snapshot_dir(), SnapshotLimits::default())
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn limits(&self) -> SnapshotLimits {
        self.limits
    }

    fn next_snapshot_id(&self, epoch_ms: u64) -> String {
        let seq = SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
        format!("snap-{}-{:04}", epoch_ms, seq % 10_000)
    }

    /// Snapshot one or more target files with a SHA-256 manifest before modification.
    ///
    /// - Rejects path traversal (`..`) and symlinks (both file and immediate parent).
    /// - When `skip_missing` is `true`, non-existent paths (e.g. an output report not yet
    ///   created) are recorded in `skipped_missing` rather than failing.
    /// - Enforces retention bounds (`max_snapshots`, `max_total_bytes`) via oldest-first pruning.
    pub fn create_snapshot(
        &self,
        paths: &[PathBuf],
        reason: &str,
        skip_missing: bool,
    ) -> Result<SnapshotCreateOutcome> {
        if paths.is_empty() {
            bail!("Cannot create snapshot with an empty file list");
        }

        let mut resolved_targets: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut skipped_missing = Vec::new();

        for raw in paths {
            reject_parent_dir_components(raw, "snapshot source")?;
            let abs = if raw.is_absolute() {
                raw.clone()
            } else {
                std::env::current_dir()?.join(raw)
            };
            reject_parent_dir_components(&abs, "snapshot source")?;

            let meta = match fs::symlink_metadata(&abs) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && skip_missing => {
                    skipped_missing.push(abs);
                    continue;
                }
                Err(e) => {
                    return Err(anyhow!("Cannot snapshot '{}': {}", abs.display(), e));
                }
            };
            if meta.file_type().is_symlink() {
                bail!("Refusing to snapshot symlink: '{}'", abs.display());
            }
            if !meta.is_file() {
                bail!("Refusing to snapshot non-regular file: '{}'", abs.display());
            }
            let parent = abs
                .parent()
                .ok_or_else(|| anyhow!("Snapshot source has no parent: '{}'", abs.display()))?;
            ensure_path_not_symlink(parent, "snapshot source parent")?;
            let canon_parent = fs::canonicalize(parent).with_context(|| {
                format!("canonicalize snapshot source parent '{}'", parent.display())
            })?;
            let file_name = abs
                .file_name()
                .ok_or_else(|| anyhow!("Snapshot source has no file name: '{}'", abs.display()))?;
            let canonical_path = canon_parent.join(file_name);
            if !resolved_targets.iter().any(|(_, c)| c == &canonical_path) {
                resolved_targets.push((abs, canonical_path));
            }
        }

        if resolved_targets.is_empty() {
            bail!(
                "No existing regular files to snapshot (skipped {} missing path(s))",
                skipped_missing.len()
            );
        }

        let created_epoch_ms = now_epoch_ms();
        let id = self.next_snapshot_id(created_epoch_ms);
        validate_snapshot_id(&id)?;

        let snap_dir = self.root_dir.join(&id);
        let files_dir = snap_dir.join("files");
        fs::create_dir_all(&files_dir)
            .with_context(|| format!("create snapshot directory '{}'", files_dir.display()))?;

        let mut entries = Vec::with_capacity(resolved_targets.len());
        let mut total_bytes = 0u64;

        let build_result: Result<()> = (|| {
            for (idx, (src_path, canon_path)) in resolved_targets.iter().enumerate() {
                let (sha256, size_bytes) = sha256_file_hex(src_path)?;
                let blob_name = format!("{:04}_{}.blob", idx, &sha256[..16]);
                let stored_rel_path = format!("files/{}", blob_name);
                let blob_dest = files_dir.join(&blob_name);
                fs::copy(src_path, &blob_dest).with_context(|| {
                    format!(
                        "copy '{}' into snapshot blob '{}'",
                        src_path.display(),
                        blob_dest.display()
                    )
                })?;

                #[cfg(unix)]
                let unix_mode = {
                    use std::os::unix::fs::PermissionsExt;
                    fs::metadata(src_path)
                        .ok()
                        .map(|m| m.permissions().mode() & 0o7777)
                };
                #[cfg(not(unix))]
                let unix_mode = None;

                total_bytes = total_bytes.saturating_add(size_bytes);
                entries.push(SnapshotFileEntry {
                    original_path: canon_path.to_string_lossy().into_owned(),
                    stored_rel_path,
                    sha256,
                    size_bytes,
                    unix_mode,
                });
            }
            Ok(())
        })();

        if let Err(err) = build_result {
            let _ = fs::remove_dir_all(&snap_dir);
            return Err(err);
        }

        let manifest = SnapshotManifest {
            id: id.clone(),
            created_epoch_ms,
            created_utc: format_utc_iso8601(created_epoch_ms),
            reason: sanitize_audit_text(reason),
            total_bytes,
            files: entries,
        };

        let manifest_path = snap_dir.join("manifest.json");
        let pretty = serde_json::to_string_pretty(&manifest)?;
        fs::write(&manifest_path, format!("{}\n", pretty))
            .with_context(|| format!("write snapshot manifest '{}'", manifest_path.display()))?;

        let pruned_ids = self.prune_to_limits(Some(&id))?;
        Ok(SnapshotCreateOutcome {
            manifest,
            skipped_missing,
            pruned_ids,
        })
    }

    /// Snapshot a single target file from pre-captured in-memory bytes (e.g. captured right
    /// before launching a GUI editor that acquires an exclusive OS lock on the file).
    /// Applies the exact same path-traversal, symlink, SHA-256, and retention guarantees as
    /// [`Self::create_snapshot`].
    pub fn create_snapshot_from_bytes(
        &self,
        path: &Path,
        bytes: &[u8],
        reason: &str,
    ) -> Result<SnapshotCreateOutcome> {
        reject_parent_dir_components(path, "snapshot source")?;
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        reject_parent_dir_components(&abs, "snapshot source")?;
        ensure_path_not_symlink(&abs, "snapshot source")?;

        let parent = abs
            .parent()
            .ok_or_else(|| anyhow!("Snapshot source has no parent: '{}'", abs.display()))?;
        ensure_path_not_symlink(parent, "snapshot source parent")?;
        let canon_parent = fs::canonicalize(parent).with_context(|| {
            format!("canonicalize snapshot source parent '{}'", parent.display())
        })?;
        let file_name = abs
            .file_name()
            .ok_or_else(|| anyhow!("Snapshot source has no file name: '{}'", abs.display()))?;
        let canon_path = canon_parent.join(file_name);

        let created_epoch_ms = now_epoch_ms();
        let id = self.next_snapshot_id(created_epoch_ms);
        validate_snapshot_id(&id)?;

        let snap_dir = self.root_dir.join(&id);
        let files_dir = snap_dir.join("files");
        fs::create_dir_all(&files_dir)
            .with_context(|| format!("create snapshot directory '{}'", files_dir.display()))?;

        let sha256 = sha256_bytes_hex(bytes);
        let size_bytes = bytes.len() as u64;
        let blob_name = format!("0000_{}.blob", &sha256[..16]);
        let stored_rel_path = format!("files/{}", blob_name);
        let blob_dest = files_dir.join(&blob_name);
        if let Err(err) = fs::write(&blob_dest, bytes).with_context(|| {
            format!(
                "write snapshot bytes for '{}' into '{}'",
                abs.display(),
                blob_dest.display()
            )
        }) {
            let _ = fs::remove_dir_all(&snap_dir);
            return Err(err);
        }

        #[cfg(unix)]
        let unix_mode = {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(&abs)
                .ok()
                .map(|m| m.permissions().mode() & 0o7777)
        };
        #[cfg(not(unix))]
        let unix_mode = None;

        let manifest = SnapshotManifest {
            id: id.clone(),
            created_epoch_ms,
            created_utc: format_utc_iso8601(created_epoch_ms),
            reason: sanitize_audit_text(reason),
            total_bytes: size_bytes,
            files: vec![SnapshotFileEntry {
                original_path: canon_path.to_string_lossy().into_owned(),
                stored_rel_path,
                sha256,
                size_bytes,
                unix_mode,
            }],
        };

        let manifest_path = snap_dir.join("manifest.json");
        let pretty = serde_json::to_string_pretty(&manifest)?;
        if let Err(err) = fs::write(&manifest_path, format!("{}\n", pretty))
            .with_context(|| format!("write snapshot manifest '{}'", manifest_path.display()))
        {
            let _ = fs::remove_dir_all(&snap_dir);
            return Err(err);
        }

        let pruned_ids = self.prune_to_limits(Some(&id))?;
        Ok(SnapshotCreateOutcome {
            manifest,
            skipped_missing: Vec::new(),
            pruned_ids,
        })
    }

    /// List all valid snapshots sorted newest-first.
    pub fn list_snapshots(&self) -> Result<Vec<SnapshotManifest>> {
        if !self.root_dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut manifests = Vec::new();
        for entry in fs::read_dir(&self.root_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let manifest_path = path.join("manifest.json");
            if !manifest_path.is_file() {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&manifest_path) {
                if let Ok(manifest) = serde_json::from_str::<SnapshotManifest>(&raw) {
                    if validate_snapshot_id(&manifest.id).is_ok() {
                        manifests.push(manifest);
                    }
                }
            }
        }
        manifests.sort_by(|a, b| {
            b.created_epoch_ms
                .cmp(&a.created_epoch_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(manifests)
    }

    /// Load a single snapshot manifest by ID (rejecting traversal IDs).
    pub fn get_snapshot(&self, snapshot_id: &str) -> Result<SnapshotManifest> {
        validate_snapshot_id(snapshot_id)?;
        let manifest_path = self.root_dir.join(snapshot_id).join("manifest.json");
        if !manifest_path.is_file() {
            bail!("Snapshot '{}' not found", snapshot_id);
        }
        let raw = fs::read_to_string(&manifest_path)
            .with_context(|| format!("read manifest '{}'", manifest_path.display()))?;
        let manifest: SnapshotManifest = serde_json::from_str(&raw)
            .with_context(|| format!("parse manifest '{}'", manifest_path.display()))?;
        validate_snapshot_id(&manifest.id)?;
        if manifest.id != snapshot_id {
            bail!(
                "Snapshot manifest id '{}' does not match directory '{}'",
                manifest.id,
                snapshot_id
            );
        }
        Ok(manifest)
    }

    /// Prune oldest snapshots until count <= `max_snapshots` and cumulative bytes <= `max_total_bytes`.
    /// Never deletes `protect_id` when it is the only remaining snapshot.
    pub fn prune_to_limits(&self, protect_id: Option<&str>) -> Result<Vec<String>> {
        let mut manifests = self.list_snapshots()?;
        if manifests.is_empty() {
            return Ok(Vec::new());
        }
        // `manifests` is newest-first; oldest entries live at the tail.
        let mut total_bytes: u64 = manifests.iter().map(|m| m.total_bytes).sum();
        let mut pruned = Vec::new();

        while manifests.len() > self.limits.max_snapshots
            || (total_bytes > self.limits.max_total_bytes && manifests.len() > 1)
        {
            // Pick the oldest candidate that isn't protected (or oldest overall if > max_snapshots).
            let remove_idx = manifests
                .iter()
                .rposition(|m| protect_id != Some(m.id.as_str()));
            let Some(idx) = remove_idx else {
                break;
            };
            let victim = manifests.remove(idx);
            total_bytes = total_bytes.saturating_sub(victim.total_bytes);
            let victim_dir = self.root_dir.join(&victim.id);
            if victim_dir.is_dir() {
                let _ = fs::remove_dir_all(&victim_dir);
            }
            pruned.push(victim.id);
        }
        Ok(pruned)
    }

    /// Restore a snapshot (latest if `snapshot_id` is `None`).
    pub fn restore_snapshot(
        &self,
        snapshot_id: Option<&str>,
        dry_run: bool,
    ) -> Result<SnapshotRestoreReport> {
        self.restore_snapshot_within(snapshot_id, None, dry_run)
    }

    /// Restore a snapshot while optionally jailing every restored target under `allowed_root`.
    ///
    /// Performs full validation (snapshot ID safety, blob path safety, SHA-256 verification,
    /// target path traversal & symlink escape refusal) on ALL entries before writing any file.
    pub fn restore_snapshot_within(
        &self,
        snapshot_id: Option<&str>,
        allowed_root: Option<&Path>,
        dry_run: bool,
    ) -> Result<SnapshotRestoreReport> {
        let manifest = match snapshot_id {
            Some(id) => self.get_snapshot(id)?,
            None => self
                .list_snapshots()?
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("No snapshots available to restore"))?,
        };

        let snap_dir = self.root_dir.join(&manifest.id);
        let files_dir = snap_dir.join("files");
        let canon_files_dir = fs::canonicalize(&files_dir).with_context(|| {
            format!(
                "snapshot files directory missing: '{}'",
                files_dir.display()
            )
        })?;

        // Phase 1: validate every file & verify SHA-256 before mutating anything on disk.
        let mut verified: Vec<(&SnapshotFileEntry, PathBuf, Vec<u8>, bool)> =
            Vec::with_capacity(manifest.files.len());
        for entry in &manifest.files {
            let rel = validate_stored_rel_path(&entry.stored_rel_path)?;
            let blob_path = snap_dir.join(&rel);
            ensure_path_not_symlink(&blob_path, "snapshot blob")?;
            let canon_blob = fs::canonicalize(&blob_path)
                .with_context(|| format!("snapshot blob missing: '{}'", blob_path.display()))?;
            if !canon_blob.starts_with(&canon_files_dir) {
                bail!(
                    "Snapshot blob '{}' escapes snapshot directory",
                    entry.stored_rel_path
                );
            }

            let target = PathBuf::from(&entry.original_path);
            validate_restore_target(&target, allowed_root)?;

            let bytes = fs::read(&canon_blob)
                .with_context(|| format!("read snapshot blob '{}'", canon_blob.display()))?;
            let actual_sha = sha256_bytes_hex(&bytes);
            if actual_sha != entry.sha256 {
                bail!(
                    "Snapshot blob integrity check failed for '{}' (expected {}, got {})",
                    entry.original_path,
                    entry.sha256,
                    actual_sha
                );
            }
            let existed_before = fs::symlink_metadata(&target).is_ok();
            verified.push((entry, target, bytes, existed_before));
        }

        // Phase 2: write back (unless dry_run).
        let mut items = Vec::with_capacity(verified.len());
        for (entry, target, bytes, existed_before) in verified {
            if !dry_run {
                if let Some(parent) = target.parent() {
                    if !parent.exists() {
                        fs::create_dir_all(parent).with_context(|| {
                            format!("create restore parent directory '{}'", parent.display())
                        })?;
                    }
                    ensure_path_not_symlink(parent, "restore target parent")?;
                }
                ensure_path_not_symlink(&target, "restore target")?;

                let tmp_name = format!(
                    ".kvdive-restore-{}-{}.tmp",
                    std::process::id(),
                    SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed)
                );
                let tmp_path = target
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(tmp_name);
                fs::write(&tmp_path, &bytes)
                    .with_context(|| format!("write restore temp file '{}'", tmp_path.display()))?;

                #[cfg(unix)]
                if let Some(mode) = entry.unix_mode {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode));
                }

                if fs::rename(&tmp_path, &target).is_err() {
                    fs::write(&target, &bytes)
                        .with_context(|| format!("write restored file '{}'", target.display()))?;
                    let _ = fs::remove_file(&tmp_path);
                    #[cfg(unix)]
                    if let Some(mode) = entry.unix_mode {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode));
                    }
                }
            }

            items.push(SnapshotRestoreItem {
                original_path: target,
                size_bytes: entry.size_bytes,
                sha256: entry.sha256.clone(),
                existed_before,
                restored: !dry_run,
            });
        }

        Ok(SnapshotRestoreReport {
            snapshot_id: manifest.id,
            dry_run,
            items,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kv-audit-{}-{}", tag, uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sanitize_redacts_sk_api_keys() {
        let fake_key = format!("{}{}", "sk-", "abc123DEF456ghi789JKL012");
        let fake_proj = format!("{}{}", "sk-proj-", "xyz987UVW654rst321QPO098");
        let text = format!("Using key {} and {}", fake_key, fake_proj);
        let out = sanitize_audit_text(&text);
        assert!(!out.contains("abc123DEF456"));
        assert!(!out.contains("xyz987UVW654"));
        assert_eq!(out.matches("[REDACTED_KEY]").count(), 2);
    }

    #[test]
    fn sanitize_redacts_github_tokens() {
        let fake_ghp = format!("{}{}", "ghp_", "0123456789abcdefghijKLMN");
        let fake_pat = format!("{}{}", "github_pat_", "11AAAAAA_0123456789abcdef");
        let out = sanitize_audit_text(&format!("tokens {} and {}", fake_ghp, fake_pat));
        assert!(!out.contains("0123456789abcdefghij"));
        assert!(!out.contains("11AAAAAA"));
        assert_eq!(out.matches("[REDACTED_TOKEN]").count(), 2);
    }

    #[test]
    fn sanitize_redacts_bearer_and_authorization_headers() {
        let text =
            "Header Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig and Authorization: Basic dXNlcjpwYXNz";
        let out = sanitize_audit_text(text);
        assert!(!out.contains("eyJhbGciOi"));
        assert!(!out.contains("dXNlcjpwYXNz"));
        assert!(out.contains("Bearer [REDACTED]"));
        assert!(out.contains("Authorization: [REDACTED]"));
    }

    #[test]
    fn sanitize_redacts_password_and_secret_kv_pairs() {
        let text = r#"password="superSecret!1" api_key=my_secret_val client_secret:'top-secret'"#;
        let out = sanitize_audit_text(text);
        assert!(!out.contains("superSecret"));
        assert!(!out.contains("my_secret_val"));
        assert!(!out.contains("top-secret"));
        assert_eq!(out.matches("[REDACTED]").count(), 3);
    }

    #[test]
    fn sanitize_redacts_url_credentials() {
        let text = "Connecting to https://deploy:p4ssw0rd123@registry.example.com/v2";
        let out = sanitize_audit_text(text);
        assert!(!out.contains("p4ssw0rd123"));
        assert!(out.contains("https://deploy:[REDACTED]@registry.example.com/v2"));
    }

    #[test]
    fn sanitize_redacts_cloud_and_slack_keys() {
        let fake_aws = format!("{}{}", "AKIA", "IOSFODNN7EXAMPLE");
        let fake_slack = format!("{}{}", "xoxb-", "1234567890-abcdef");
        let out = sanitize_audit_text(&format!("{} {}", fake_aws, fake_slack));
        assert!(!out.contains("IOSFODNN7"));
        assert!(!out.contains("1234567890"));
        assert_eq!(out.matches("[REDACTED_KEY]").count(), 2);
    }

    #[test]
    fn sanitize_preserves_benign_text_and_paths() {
        let text = "Restored 3 files in workspace/report.html (status=ok, elapsed=42ms)";
        assert_eq!(sanitize_audit_text(text), text);
    }

    #[test]
    fn format_utc_iso8601_matches_known_timestamps() {
        assert_eq!(format_utc_iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_utc_iso8601(1_700_000_000_000),
            "2023-11-14T22:13:20Z"
        );
    }

    #[test]
    fn audit_logger_appends_sanitized_jsonl_and_reads_tail() {
        let dir = temp_dir("log");
        let log_path = dir.join("nested").join("audit.jsonl");
        let logger = AuditLogger::new(log_path.clone());

        let fake_key = format!("{}{}", "sk-", "secretValue1234567890");
        let e1 = AuditEntry::new(
            AuditActionKind::RoutineStart,
            format!("Started routine with Bearer tok123456789 and {}", fake_key),
            Some("https://user:pass99@host.example/api".into()),
            AuditOutcome::Ok,
            None,
        )
        .with_meta("auth", format!("password={}", "hunter2"));
        let logged1 = logger.log(e1).unwrap();
        assert!(!logged1.summary.contains("secretValue"));
        assert!(!logged1.summary.contains("tok123456789"));
        assert!(!logged1.target.as_deref().unwrap().contains("pass99"));
        assert!(!logged1.metadata["auth"].contains("hunter2"));

        logger
            .record(
                AuditActionKind::SnapshotCreate,
                "Created snapshot",
                Some("report.md".into()),
                AuditOutcome::Ok,
                Some("snap-1".into()),
            )
            .unwrap();
        logger
            .record(
                AuditActionKind::RoutineComplete,
                "Completed routine",
                None,
                AuditOutcome::Ok,
                Some("snap-1".into()),
            )
            .unwrap();

        let (all, skipped) = logger.read_all().unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(skipped, 0);

        let (tail2, _) = logger.read_recent(2).unwrap();
        assert_eq!(tail2.len(), 2);
        assert_eq!(tail2[0].action, AuditActionKind::SnapshotCreate);
        assert_eq!(tail2[1].action, AuditActionKind::RoutineComplete);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_logger_skips_malformed_lines() {
        let dir = temp_dir("malformed");
        let log_path = dir.join("audit.jsonl");
        let logger = AuditLogger::new(log_path.clone());
        logger
            .record(
                AuditActionKind::DesktopAction,
                "Step 1",
                None,
                AuditOutcome::Ok,
                None,
            )
            .unwrap();
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        writeln!(f, "{{not valid json").unwrap();
        writeln!(f, "   ").unwrap();
        drop(f);
        logger
            .record(
                AuditActionKind::DesktopAction,
                "Step 2",
                None,
                AuditOutcome::Failed,
                None,
            )
            .unwrap();

        let (entries, skipped) = logger.read_all().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(skipped, 1);
        assert_eq!(entries[1].outcome, AuditOutcome::Failed);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn audit_logger_sets_0600_permissions_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perm");
        let log_path = dir.join("audit.jsonl");
        let logger = AuditLogger::new(log_path.clone());
        logger
            .record(
                AuditActionKind::McpInstall,
                "Installed config",
                None,
                AuditOutcome::Ok,
                None,
            )
            .unwrap();
        let mode = fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_create_modify_and_restore_roundtrip() {
        let dir = temp_dir("roundtrip");
        let ws = dir.join("ws");
        let store_dir = dir.join("snapshots");
        fs::create_dir_all(&ws).unwrap();

        let f1 = ws.join("notes.md");
        let f2 = ws.join("data.csv");
        fs::write(&f1, "original notes v1\n").unwrap();
        fs::write(&f2, "col1,col2\n1,2\n").unwrap();

        let store = SnapshotStore::new(store_dir, SnapshotLimits::default());
        let created = store
            .create_snapshot(&[f1.clone(), f2.clone()], "pre-edit test", false)
            .unwrap();
        assert_eq!(created.manifest.files.len(), 2);
        assert!(created.manifest.total_bytes > 0);
        assert!(created.skipped_missing.is_empty());

        // Mutate both files
        fs::write(&f1, "corrupted overwrite").unwrap();
        fs::remove_file(&f2).unwrap();

        let report = store
            .restore_snapshot_within(Some(&created.manifest.id), Some(&ws), false)
            .unwrap();
        assert_eq!(report.snapshot_id, created.manifest.id);
        assert!(!report.dry_run);
        assert_eq!(report.items.len(), 2);
        assert!(report.items.iter().all(|i| i.restored));
        assert_eq!(fs::read_to_string(&f1).unwrap(), "original notes v1\n");
        assert_eq!(fs::read_to_string(&f2).unwrap(), "col1,col2\n1,2\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_restore_dry_run_does_not_modify_files() {
        let dir = temp_dir("dryrun");
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let file = ws.join("doc.txt");
        fs::write(&file, "before").unwrap();

        let store = SnapshotStore::new(dir.join("snaps"), SnapshotLimits::default());
        let created = store
            .create_snapshot(std::slice::from_ref(&file), "backup", false)
            .unwrap();
        fs::write(&file, "after").unwrap();

        let report = store
            .restore_snapshot(Some(&created.manifest.id), true)
            .unwrap();
        assert!(report.dry_run);
        assert_eq!(report.items.len(), 1);
        assert!(!report.items[0].restored);
        assert_eq!(fs::read_to_string(&file).unwrap(), "after");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_restore_defaults_to_latest_snapshot() {
        let dir = temp_dir("latest");
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let file = ws.join("plan.txt");
        fs::write(&file, "version-1").unwrap();

        let store = SnapshotStore::new(dir.join("snaps"), SnapshotLimits::default());
        let s1 = store
            .create_snapshot(std::slice::from_ref(&file), "first", false)
            .unwrap();
        fs::write(&file, "version-2").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let s2 = store
            .create_snapshot(std::slice::from_ref(&file), "second", false)
            .unwrap();
        fs::write(&file, "version-3").unwrap();

        let list = store.list_snapshots().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, s2.manifest.id);
        assert_eq!(list[1].id, s1.manifest.id);

        let restored = store.restore_snapshot(None, false).unwrap();
        assert_eq!(restored.snapshot_id, s2.manifest.id);
        assert_eq!(fs::read_to_string(&file).unwrap(), "version-2");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_restore_rejects_tampered_blob_sha256() {
        let dir = temp_dir("tamper");
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let file = ws.join("important.txt");
        fs::write(&file, "trusted content").unwrap();

        let store_dir = dir.join("snaps");
        let store = SnapshotStore::new(store_dir.clone(), SnapshotLimits::default());
        let created = store
            .create_snapshot(std::slice::from_ref(&file), "backup", false)
            .unwrap();
        let blob_path = store_dir
            .join(&created.manifest.id)
            .join(&created.manifest.files[0].stored_rel_path);
        fs::write(&blob_path, "tampered bytes").unwrap();

        let err = store
            .restore_snapshot(Some(&created.manifest.id), false)
            .unwrap_err();
        assert!(err.to_string().contains("integrity check failed"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "trusted content");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_rejects_path_traversal_in_snapshot_id() {
        let dir = temp_dir("badid");
        let store = SnapshotStore::new(dir.join("snaps"), SnapshotLimits::default());
        for bad in ["../escape", "a/b", r"a\b", "..", ".", "", "snap with space"] {
            assert!(
                store.get_snapshot(bad).is_err(),
                "expected error for snapshot id '{}'",
                bad
            );
            assert!(
                store.restore_snapshot(Some(bad), true).is_err(),
                "expected restore error for snapshot id '{}'",
                bad
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_rejects_path_traversal_in_manifest_stored_rel_path() {
        let dir = temp_dir("badrel");
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let file = ws.join("ok.txt");
        fs::write(&file, "ok").unwrap();

        let store_dir = dir.join("snaps");
        let store = SnapshotStore::new(store_dir.clone(), SnapshotLimits::default());
        let created = store
            .create_snapshot(std::slice::from_ref(&file), "backup", false)
            .unwrap();

        let manifest_path = store_dir.join(&created.manifest.id).join("manifest.json");
        let mut manifest: SnapshotManifest =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        manifest.files[0].stored_rel_path = "../../outside.txt".into();
        fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let err = store
            .restore_snapshot(Some(&created.manifest.id), true)
            .unwrap_err();
        assert!(err.to_string().contains("Path traversal"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_rejects_path_traversal_in_manifest_original_path() {
        let dir = temp_dir("badorig");
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let file = ws.join("ok.txt");
        fs::write(&file, "ok").unwrap();

        let store_dir = dir.join("snaps");
        let store = SnapshotStore::new(store_dir.clone(), SnapshotLimits::default());
        let created = store
            .create_snapshot(std::slice::from_ref(&file), "backup", false)
            .unwrap();

        let manifest_path = store_dir.join(&created.manifest.id).join("manifest.json");
        let mut manifest: SnapshotManifest =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        manifest.files[0].original_path = format!("{}/../escaped.txt", ws.display());
        fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let err = store
            .restore_snapshot(Some(&created.manifest.id), true)
            .unwrap_err();
        assert!(err.to_string().contains("Path traversal"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_create_rejects_parent_dir_traversal_input() {
        let dir = temp_dir("create-trav");
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let store = SnapshotStore::new(dir.join("snaps"), SnapshotLimits::default());
        let tricky = ws.join("..").join("ws").join("a.txt");
        let err = store.create_snapshot(&[tricky], "bad", false).unwrap_err();
        assert!(err.to_string().contains("Path traversal"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_rejects_symlink_on_create_and_restore() {
        use std::os::unix::fs::symlink;
        let dir = temp_dir("symlink-file");
        let ws = dir.join("ws");
        let outside = dir.join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let real_file = ws.join("real.txt");
        let outside_file = outside.join("secret.txt");
        fs::write(&real_file, "real").unwrap();
        fs::write(&outside_file, "outside-secret").unwrap();

        let link_file = ws.join("link.txt");
        symlink(&outside_file, &link_file).unwrap();

        let store = SnapshotStore::new(dir.join("snaps"), SnapshotLimits::default());
        // Create must refuse symlink source
        let err = store
            .create_snapshot(std::slice::from_ref(&link_file), "sym", false)
            .unwrap_err();
        assert!(err.to_string().contains("symlink"));

        // Snapshot real file, then replace it with a symlink -> restore must refuse!
        let created = store
            .create_snapshot(std::slice::from_ref(&real_file), "real", false)
            .unwrap();
        fs::remove_file(&real_file).unwrap();
        symlink(&outside_file, &real_file).unwrap();

        let err2 = store
            .restore_snapshot(Some(&created.manifest.id), false)
            .unwrap_err();
        assert!(err2.to_string().contains("Symlink"));
        assert_eq!(fs::read_to_string(&outside_file).unwrap(), "outside-secret");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_rejects_symlink_parent_and_allowed_root_escape() {
        use std::os::unix::fs::symlink;
        let dir = temp_dir("symlink-parent");
        let ws = dir.join("ws");
        let sub = ws.join("sub");
        let outside = dir.join("outside");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let target = sub.join("report.txt");
        fs::write(&target, "safe").unwrap();

        let store = SnapshotStore::new(dir.join("snaps"), SnapshotLimits::default());
        let created = store
            .create_snapshot(std::slice::from_ref(&target), "safe", false)
            .unwrap();

        // Replace `sub` directory with a symlink pointing outside workspace
        fs::remove_dir_all(&sub).unwrap();
        symlink(&outside, &sub).unwrap();

        let err = store
            .restore_snapshot_within(Some(&created.manifest.id), Some(&ws), false)
            .unwrap_err();
        assert!(err.to_string().contains("Symlink"));
        assert!(!outside.join("report.txt").exists());

        // Also test allowed_root jail rejection without symlinks
        fs::remove_file(&sub).unwrap();
        fs::create_dir_all(&sub).unwrap();
        let jail_err = store
            .restore_snapshot_within(Some(&created.manifest.id), Some(&outside), false)
            .unwrap_err();
        assert!(jail_err.to_string().contains("escapes allowed root"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_prunes_oldest_when_exceeding_max_count() {
        let dir = temp_dir("prune-count");
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let file = ws.join("f.txt");

        let store = SnapshotStore::new(
            dir.join("snaps"),
            SnapshotLimits {
                max_snapshots: 3,
                max_total_bytes: 1024 * 1024,
            },
        );
        let mut ids = Vec::new();
        for i in 0..5 {
            fs::write(&file, format!("payload-{}", i)).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(3));
            let res = store
                .create_snapshot(std::slice::from_ref(&file), &format!("s{}", i), false)
                .unwrap();
            ids.push(res.manifest.id);
        }

        let remaining = store.list_snapshots().unwrap();
        assert_eq!(remaining.len(), 3);
        let rem_ids: Vec<&str> = remaining.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            rem_ids,
            vec![ids[4].as_str(), ids[3].as_str(), ids[2].as_str()]
        );
        assert!(!dir.join("snaps").join(&ids[0]).exists());
        assert!(!dir.join("snaps").join(&ids[1]).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_prunes_oldest_when_exceeding_max_total_bytes() {
        let dir = temp_dir("prune-bytes");
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let file = ws.join("blob.bin");

        let store = SnapshotStore::new(
            dir.join("snaps"),
            SnapshotLimits {
                max_snapshots: 50,
                max_total_bytes: 250,
            },
        );
        let mut ids = Vec::new();
        for i in 0..4u8 {
            fs::write(&file, vec![b'A' + i; 100]).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(3));
            let res = store
                .create_snapshot(std::slice::from_ref(&file), &format!("b{}", i), false)
                .unwrap();
            ids.push(res.manifest.id);
        }

        let remaining = store.list_snapshots().unwrap();
        assert_eq!(remaining.len(), 2);
        let total: u64 = remaining.iter().map(|m| m.total_bytes).sum();
        assert!(total <= 250);
        assert_eq!(remaining[0].id, ids[3]);
        assert_eq!(remaining[1].id, ids[2]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_skip_missing_handles_partial_and_all_missing() {
        let dir = temp_dir("skip-missing");
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let existing = ws.join("exists.txt");
        let missing = ws.join("not-yet.txt");
        fs::write(&existing, "hello").unwrap();

        let store = SnapshotStore::new(dir.join("snaps"), SnapshotLimits::default());
        let out = store
            .create_snapshot(&[existing.clone(), missing.clone()], "partial", true)
            .unwrap();
        assert_eq!(out.manifest.files.len(), 1);
        assert_eq!(out.skipped_missing.len(), 1);

        let err = store.create_snapshot(&[missing], "none", true).unwrap_err();
        assert!(err.to_string().contains("No existing regular files"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_from_bytes_restores_exact_original_after_overwrite() {
        let dir = temp_dir("from-bytes");
        let ws = dir.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let doc = ws.join("draft.docx");
        let orig = b"PK\x03\x04original-content-12345";
        fs::write(&doc, orig).unwrap();

        let store = SnapshotStore::new(dir.join("snaps"), SnapshotLimits::default());
        let out = store
            .create_snapshot_from_bytes(&doc, orig, "auto:launch_app")
            .unwrap();
        assert_eq!(out.manifest.files.len(), 1);
        assert_eq!(out.manifest.total_bytes, orig.len() as u64);

        fs::write(&doc, b"corrupted-by-editor").unwrap();
        let restored = store.restore_snapshot(Some(&out.manifest.id), false).unwrap();
        assert_eq!(restored.items.len(), 1);
        assert_eq!(fs::read(&doc).unwrap(), orig);

        let _ = fs::remove_dir_all(&dir);
    }
}
