pub use kv_core::folder::apply_folder_op;

#[cfg(test)]
mod tests {
    use super::*;
    use kv_core::types::FolderOp;
    use std::fs;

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
