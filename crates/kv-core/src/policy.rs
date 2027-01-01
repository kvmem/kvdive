//! Fine-grained runtime security policy engine (read-only mode, writable directory allowlists,
//! and domain allow/deny rules for network fetches).
//!
//! All checks default to backwards-compatible permissive settings unless the user explicitly
//! enables `DIVE_READ_ONLY`, `DIVE_WRITABLE_ROOTS`, `DIVE_ALLOWED_DOMAINS`, or
//! `DIVE_BLOCKED_DOMAINS` (or sets the matching fields in `settings.json`).

use std::path::{Component, Path, PathBuf};

/// Runtime security policy enforced across local file mutations, shell commands, and HTTP fetches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecurityPolicy {
    pub read_only_mode: bool,
    pub writable_roots: Vec<PathBuf>,
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
}

impl SecurityPolicy {
    /// Load effective runtime policy from environment variables (`DIVE_READ_ONLY`,
    /// `DIVE_WRITABLE_ROOTS`, `DIVE_ALLOWED_DOMAINS`, `DIVE_BLOCKED_DOMAINS`).
    pub fn from_env() -> Self {
        let read_only_mode = std::env::var("DIVE_READ_ONLY")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));

        let sep = if cfg!(windows) { ';' } else { ':' };
        let writable_roots = std::env::var("DIVE_WRITABLE_ROOTS")
            .ok()
            .map(|raw| {
                raw.split(sep)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(expand_home_prefix)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let parse_domains = |key: &str| -> Vec<String> {
            std::env::var(key)
                .ok()
                .map(|raw| {
                    raw.split([',', ';', ' ', '\n'])
                        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default()
        };

        Self {
            read_only_mode,
            writable_roots,
            allowed_domains: parse_domains("DIVE_ALLOWED_DOMAINS"),
            blocked_domains: parse_domains("DIVE_BLOCKED_DOMAINS"),
        }
    }

    /// Check whether mutating `path` (write, edit, move destination/source) is allowed.
    pub fn check_file_mutation(&self, path: &Path, action: &str) -> Result<(), String> {
        if self.read_only_mode {
            return Err(format!(
                "refused by security policy: read-only mode (`DIVE_READ_ONLY=1`) blocks {action} on {}",
                path.display()
            ));
        }
        if self.writable_roots.is_empty() {
            return Ok(());
        }
        let target_norm = canonicalize_or_normalize_target(path);
        for root in &self.writable_roots {
            let root_norm = canonicalize_or_normalize_target(root);
            if path_starts_with_ci(&target_norm, &root_norm) {
                return Ok(());
            }
        }
        Err(format!(
            "refused by security policy: {} target '{}' is outside allowed writable roots (`DIVE_WRITABLE_ROOTS`)",
            action,
            path.display()
        ))
    }

    /// Check whether shell command execution is allowed under the current policy.
    pub fn check_shell_execution(&self) -> Result<(), String> {
        if self.read_only_mode {
            return Err(
                "refused by security policy: read-only mode (`DIVE_READ_ONLY=1`) blocks run_command"
                    .into(),
            );
        }
        if !self.writable_roots.is_empty() {
            return Err(
                "refused by security policy: run_command is blocked while `DIVE_WRITABLE_ROOTS` confinement is active; use built-in file tools instead"
                    .into(),
            );
        }
        Ok(())
    }

    /// Check whether delegating to an external coding-agent CLI worker is allowed.
    /// External workers have their own shell/file tools outside KV-Dive's path sandbox, so
    /// delegation is blocked when `read_only_mode` or `writable_roots` confinement is active.
    pub fn check_worker_delegation(&self) -> Result<(), String> {
        if self.read_only_mode {
            return Err(
                "refused by security policy: read-only mode (`DIVE_READ_ONLY=1`) blocks delegate_worker"
                    .into(),
            );
        }
        if !self.writable_roots.is_empty() {
            return Err(
                "refused by security policy: delegate_worker is blocked while `DIVE_WRITABLE_ROOTS` confinement is active; use built-in file tools instead"
                    .into(),
            );
        }
        Ok(())
    }

    /// Check whether mutating desktop GUI actuation (`launch_app`, `open_file`, `send_keys`,
    /// `paste_text`, `act_control`, `click_point`, `drag_point`, `draw_path`, `window_action`,
    /// `desktop_overlay`) is allowed. Strict read-only mode (`DIVE_READ_ONLY=1`) blocks all
    /// GUI mutations so the agent cannot bypass read-only file policies by editing and saving
    /// through a desktop editor.
    pub fn check_gui_mutation(&self, action: &str) -> Result<(), String> {
        if self.read_only_mode {
            return Err(format!(
                "refused by security policy: read-only mode (`DIVE_READ_ONLY=1`) blocks desktop mutation tool `{action}`"
            ));
        }
        Ok(())
    }

    /// Check whether an HTTP/HTTPS fetch to `host` is permitted by `blocked_domains` / `allowed_domains`.
    pub fn check_fetch_host(&self, host: &str) -> Result<(), String> {
        let low = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if low.is_empty() {
            return Err("refused by security policy: empty fetch host".into());
        }
        for blocked in &self.blocked_domains {
            if host_matches_domain(&low, blocked) {
                return Err(format!(
                    "refused by security policy: host '{}' matches blocked domain '{}'",
                    host, blocked
                ));
            }
        }
        if !self.allowed_domains.is_empty()
            && !self
                .allowed_domains
                .iter()
                .any(|allowed| host_matches_domain(&low, allowed))
        {
            return Err(format!(
                "refused by security policy: host '{}' is not in allowed domains (`DIVE_ALLOWED_DOMAINS`)",
                host
            ));
        }
        Ok(())
    }
}

fn expand_home_prefix(raw: &str) -> PathBuf {
    if raw == "~" || raw.starts_with("~/") || raw.starts_with("~\\") {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        if let Some(h) = home {
            if raw == "~" {
                return h;
            }
            return h.join(&raw[2..]);
        }
    }
    PathBuf::from(raw)
}

/// Match `host` against `domain` strictly by exact equality or dot-bounded subdomain
/// (`example.com` matches `example.com` and `api.example.com`, never `badexample.com`).
pub fn host_matches_domain(host_lower: &str, domain_lower: &str) -> bool {
    let d = domain_lower.trim().trim_matches('.');
    if d.is_empty() {
        return false;
    }
    if host_lower == d {
        return true;
    }
    host_lower
        .strip_suffix(d)
        .is_some_and(|prefix| prefix.ends_with('.'))
}

/// Resolve `path` to a clean absolute path without failing on not-yet-created leaf files:
/// canonicalize the deepest existing ancestor, then lexically apply remaining components
/// so `..` traversal cannot escape a writable root.
pub fn canonicalize_or_normalize_target(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut existing = abs.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        if !existing.pop() {
            break;
        }
    }
    let mut base = std::fs::canonicalize(&existing).unwrap_or(existing);
    for seg in tail.into_iter().rev() {
        base.push(seg);
    }
    lexical_normalize(&base)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn path_starts_with_ci(path: &Path, root: &Path) -> bool {
    if cfg!(windows) {
        let mut p_it = path.components();
        for rc in root.components() {
            let Some(pc) = p_it.next() else {
                return false;
            };
            if !pc
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&rc.as_os_str().to_string_lossy())
            {
                return false;
            }
        }
        true
    } else {
        path.starts_with(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_policy_blocks_mutations_and_shell() {
        let p = SecurityPolicy {
            read_only_mode: true,
            ..Default::default()
        };
        assert!(p.check_file_mutation(Path::new("/tmp/a.txt"), "write_file").is_err());
        assert!(p.check_shell_execution().is_err());
        assert!(p.check_worker_delegation().is_err());
        assert!(p.check_gui_mutation("launch_app").is_err());
        assert!(p.check_gui_mutation("send_keys").is_err());
        assert!(p.check_fetch_host("example.org").is_ok());

        let permissive = SecurityPolicy::default();
        assert!(permissive.check_gui_mutation("launch_app").is_ok());
    }

    #[test]
    fn writable_roots_allows_nested_new_files_and_blocks_traversal_escape() {
        let dir = std::env::temp_dir().join(format!("kv_policy_root_{}", std::process::id()));
        let allowed = dir.join("workspace");
        let outside = dir.join("secrets");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let p = SecurityPolicy {
            writable_roots: vec![allowed.clone()],
            ..Default::default()
        };
        assert!(p
            .check_file_mutation(&allowed.join("sub/new_report.md"), "write_file")
            .is_ok());
        assert!(p
            .check_file_mutation(&outside.join("cred.txt"), "write_file")
            .is_err());
        assert!(p
            .check_file_mutation(&allowed.join("../secrets/cred.txt"), "edit_file")
            .is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn domain_allow_and_block_rules_match_exact_and_subdomains_only() {
        let p = SecurityPolicy {
            allowed_domains: vec!["example.org".into(), "docs.rs".into()],
            blocked_domains: vec!["evil.example.org".into()],
            ..Default::default()
        };
        assert!(p.check_fetch_host("example.org").is_ok());
        assert!(p.check_fetch_host("api.example.org").is_ok());
        assert!(p.check_fetch_host("docs.rs").is_ok());
        assert!(p.check_fetch_host("evil.example.org").is_err());
        assert!(p.check_fetch_host("sub.evil.example.org").is_err());
        assert!(p.check_fetch_host("notexample.org").is_err());
        assert!(p.check_fetch_host("other.com").is_err());
    }
}
