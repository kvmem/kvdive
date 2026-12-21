use anyhow::{anyhow, Result};
use kv_core::folder::is_safe_child_name;
use kv_core::types::FolderOp;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::Path;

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
                Ok(format!("已将「{}」复制到「{}」（SHA-256 核验一致）。", from, to))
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

    #[test]
    fn mkdir_rename_copy_verified_transactionally() {
        let dir = std::env::temp_dir().join(format!("kv-win-folder-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("draft.txt"), "hello world").unwrap();
        let p = dir.to_str().unwrap();

        let r1 = apply_folder_op(
            p,
            &FolderOp {
                op: "mkdir".into(),
                name: Some("reports".into()),
                from: None,
                to: None,
                dest: None,
            },
        )
        .unwrap();
        assert!(r1.starts_with('已'));
        assert!(dir.join("reports").is_dir());

        let r2 = apply_folder_op(
            p,
            &FolderOp {
                op: "rename".into(),
                name: None,
                from: Some("draft.txt".into()),
                to: Some("final_draft.txt".into()),
                dest: None,
            },
        )
        .unwrap();
        assert!(r2.starts_with('已'));
        assert!(dir.join("final_draft.txt").is_file());
        assert!(!dir.join("draft.txt").exists());

        let r3 = apply_folder_op(
            p,
            &FolderOp {
                op: "copy".into(),
                name: None,
                from: Some("final_draft.txt".into()),
                to: Some("reports".into()),
                dest: None,
            },
        )
        .unwrap();
        assert!(r3.starts_with('已'));
        assert_eq!(
            fs::read_to_string(dir.join("reports").join("final_draft.txt")).unwrap(),
            "hello world"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
