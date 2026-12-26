use crate::types::FolderOp;
use anyhow::{anyhow, Result};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

static RESERVED_WIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])(?:\.|$)").unwrap());

pub const FOLDER_POLICY: &str = r#"{"op":"mkdir","name":"exact folder name"} create one direct subfolder in the focused folder.
{"op":"rename","from":"exact existing filename","to":"exact new filename"} rename one direct child file (same extension, never overwrite).
{"op":"copy","from":"exact existing filename","to":"exact target filename or subfolder"} copy one direct child file into a new name or existing subfolder (never overwrite).
Use exact literal names from the user's speech only. Never use paths with slashes or '..'."#;

pub fn is_safe_child_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed != name || trimmed.len() > 120 {
        return false;
    }
    if trimmed == "." || trimmed == ".." || trimmed.ends_with('.') || trimmed.ends_with(' ') {
        return false;
    }
    if trimmed
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c < ' ')
    {
        return false;
    }
    !RESERVED_WIN_RE.is_match(trimmed)
}

pub fn validate_folder_plan(plan: &serde_json::Value, spoken: &str) -> Option<FolderOp> {
    let op = plan.get("op")?.as_str()?;
    let low_spoken = spoken.to_lowercase();
    let spoken_has = |name: &str| {
        let low = name.to_lowercase();
        low_spoken.contains(&low) || low_spoken.replace(' ', "").contains(&low.replace(' ', ""))
    };
    match op {
        "mkdir" => {
            let name = plan.get("name")?.as_str()?;
            if !is_safe_child_name(name) || !spoken_has(name) {
                return None;
            }
            Some(FolderOp {
                op: "mkdir".into(),
                name: Some(name.into()),
                from: None,
                to: None,
                dest: None,
            })
        }
        "rename" => {
            let from = plan.get("from")?.as_str()?;
            let to = plan.get("to")?.as_str()?;
            if !is_safe_child_name(from) || !is_safe_child_name(to) || from.eq_ignore_ascii_case(to)
            {
                return None;
            }
            // Prevent silent extension changes
            let ext_a = Path::new(from)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            let ext_b = Path::new(to)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            if !ext_a.eq_ignore_ascii_case(ext_b) {
                return None;
            }
            if !spoken_has(from) || !spoken_has(to) {
                return None;
            }
            Some(FolderOp {
                op: "rename".into(),
                name: None,
                from: Some(from.into()),
                to: Some(to.into()),
                dest: None,
            })
        }
        "copy" => {
            let from = plan.get("from")?.as_str()?;
            let to = plan
                .get("to")
                .or_else(|| plan.get("dest"))
                .and_then(|v| v.as_str())?;
            if !is_safe_child_name(from) || !is_safe_child_name(to) || from.eq_ignore_ascii_case(to)
            {
                return None;
            }
            if !spoken_has(from) || !spoken_has(to) {
                return None;
            }
            Some(FolderOp {
                op: "copy".into(),
                name: None,
                from: Some(from.into()),
                to: Some(to.into()),
                dest: None,
            })
        }
        _ => None,
    }
}

fn file_sha256(path: &Path) -> Result<[u8; 32]> {
    let mut f = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// Cross-platform transactional direct-child folder operation (`mkdir`, `rename`, `copy`)
/// with SHA-256 copy verification and strict no-overwrite safety.
pub fn apply_folder_op(folder_path: &str, op: &FolderOp) -> Result<String> {
    let base = Path::new(folder_path);
    if !base.is_dir() {
        return Err(anyhow!("目标文件夹不存在"));
    }
    match op.op.as_str() {
        "mkdir" => {
            let name = op.name.as_deref().unwrap_or("");
            if !is_safe_child_name(name) {
                return Err(anyhow!("非法文件夹名"));
            }
            let target = base.join(name);
            if target.exists() {
                return Ok(format!("文件夹「{}」已存在，未覆盖。", name));
            }
            fs::create_dir(&target)?;
            if target.is_dir() {
                Ok(format!("已在当前文件夹新建「{}」。", name))
            } else {
                Err(anyhow!("创建文件夹后核验失败"))
            }
        }
        "rename" => {
            let from = op.from.as_deref().unwrap_or("");
            let to = op.to.as_deref().unwrap_or("");
            if !is_safe_child_name(from) || !is_safe_child_name(to) {
                return Err(anyhow!("非法文件名"));
            }
            let ext_a = Path::new(from)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            let ext_b = Path::new(to)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            if !ext_a.eq_ignore_ascii_case(ext_b) {
                return Err(anyhow!("安全限制：禁止在重命名时更改文件扩展名"));
            }
            let src = base.join(from);
            let dst = base.join(to);
            if !src.is_file() {
                return Ok(format!("未找到文件「{}」，未执行重命名。", from));
            }
            if dst.exists() {
                return Ok(format!("目标文件「{}」已存在，未覆盖。", to));
            }
            fs::rename(&src, &dst)?;
            if dst.is_file() && !src.exists() {
                Ok(format!("已将「{}」重命名为「{}」。", from, to))
            } else {
                Err(anyhow!("重命名后核验失败"))
            }
        }
        "copy" => {
            let from = op.from.as_deref().unwrap_or("");
            let to = op.to.as_deref().or(op.dest.as_deref()).unwrap_or("");
            if !is_safe_child_name(from) || !is_safe_child_name(to) {
                return Err(anyhow!("非法文件名"));
            }
            let src = base.join(from);
            if !src.is_file() {
                return Ok(format!("未找到文件「{}」，未执行复制。", from));
            }
            let raw_dst = base.join(to);
            let dst = if raw_dst.is_dir() {
                raw_dst.join(from)
            } else {
                raw_dst
            };
            if dst.exists() {
                return Ok(format!("目标位置「{}」已存在同名文件，未覆盖。", to));
            }
            let h1 = file_sha256(&src)?;
            fs::copy(&src, &dst)?;
            let h2 = file_sha256(&dst)?;
            if h1 == h2 {
                Ok(format!(
                    "已将「{}」复制到「{}」（SHA-256 核验一致）。",
                    from, to
                ))
            } else {
                let _ = fs::remove_file(&dst);
                Err(anyhow!("复制文件校验不一致"))
            }
        }
        other => Err(anyhow!("不支持的文件夹操作：{}", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn blocks_traversal_reserved_names_and_extension_changes() {
        assert!(!is_safe_child_name("../evil.txt"));
        assert!(!is_safe_child_name("CON.txt"));
        assert!(!is_safe_child_name("a/b"));
        assert!(is_safe_child_name("final_draft.txt"));

        assert!(validate_folder_plan(
            &json!({"op":"rename","from":"a.txt","to":"a.exe"}),
            "把 a.txt 改成 a.exe"
        )
        .is_none());
        let ok = validate_folder_plan(
            &json!({"op":"copy","from":"final_draft.txt","to":"reports"}),
            "把 final_draft.txt 复制到 reports 文件夹里",
        );
        assert!(ok.is_some());
    }
}
