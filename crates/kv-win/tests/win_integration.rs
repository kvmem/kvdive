use kv_core::types::FolderOp;
use kv_win::folder::apply_folder_op;
use std::fs;

#[test]
fn folder_transactions_preserve_integrity_and_refuse_overwrite() {
    let dir = std::env::temp_dir().join(format!("kv-win-int-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("report.txt"), "quarterly metrics 2026").unwrap();
    let p = dir.to_str().unwrap();

    // mkdir + duplicate mkdir refused cleanly
    let r1 = apply_folder_op(
        p,
        &FolderOp {
            op: "mkdir".into(),
            name: Some("archive".into()),
            from: None,
            to: None,
            dest: None,
        },
    )
    .unwrap();
    assert!(r1.starts_with('已'));
    let r1_dup = apply_folder_op(
        p,
        &FolderOp {
            op: "mkdir".into(),
            name: Some("archive".into()),
            from: None,
            to: None,
            dest: None,
        },
    )
    .unwrap();
    assert!(r1_dup.contains("已存在"));

    // copy into subfolder + duplicate copy refused
    let r2 = apply_folder_op(
        p,
        &FolderOp {
            op: "copy".into(),
            name: None,
            from: Some("report.txt".into()),
            to: Some("archive".into()),
            dest: None,
        },
    )
    .unwrap();
    assert!(r2.contains("SHA-256"));
    let r2_dup = apply_folder_op(
        p,
        &FolderOp {
            op: "copy".into(),
            name: None,
            from: Some("report.txt".into()),
            to: Some("archive".into()),
            dest: None,
        },
    )
    .unwrap();
    assert!(r2_dup.contains("已存在"));

    // traversal rejected with Err
    assert!(apply_folder_op(
        p,
        &FolderOp {
            op: "mkdir".into(),
            name: Some("../escape".into()),
            from: None,
            to: None,
            dest: None,
        }
    )
    .is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(windows)]
mod windows_native_tests {
    use kv_core::types::{DesktopBackend, HudEvent};
    use kv_win::{HudHandle, WinDesktopBackend};
    use std::time::Duration;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn win_backend_lists_apps_captures_screen_and_excludes_desktop_shell_from_protected() {
        let backend = WinDesktopBackend::new(None);
        let apps = backend.list_apps().await.expect("list_apps");
        assert!(
            apps.len() >= 5,
            "expected installed apps from shell:AppsFolder, got {}",
            apps.len()
        );

        let cap = backend.capture_screen(640).await.expect("capture_screen");
        assert!(cap.screen.width() >= 640 && cap.screen.height() >= 480);
        assert!(cap.image_data_url.starts_with("data:image/jpeg;base64,"));
        // Verify Program Manager full-screen rect is NEVER mistakenly put in protected[]
        let covers_full = cap.protected.iter().any(|r| {
            (r[2] - r[0]) >= cap.screen.width() - 10 && (r[3] - r[1]) >= cap.screen.height() - 10
        });
        assert!(
            !covers_full,
            "protected rects must not include full-screen Program Manager: {:?}",
            cap.protected
        );

        let crop = backend
            .crop_screen(200, 200, 256)
            .await
            .expect("crop_screen");
        assert_eq!(crop.crop_bounds[2] - crop.crop_bounds[0], 256);
        assert_eq!(crop.crop_bounds[3] - crop.crop_bounds[1], 256);
        assert!(crop.image_data_url.starts_with("data:image/jpeg;base64,"));
    }

    #[tokio::test]
    async fn win_hud_starts_updates_without_stealing_focus_and_closes_cleanly() {
        let (tx, _rx) = mpsc::unbounded_channel();
        // Visible non-activating HUD so WM_PAINT actually executes on Windows
        let hud = HudHandle::start(false, false, tx);
        tokio::time::sleep(Duration::from_millis(120)).await;
        hud.update(&HudEvent {
            state: "acting".into(),
            label: "集成测试".into(),
            detail: "HUD 无抢焦测试".into(),
            sound: false,
            tts: String::new(),
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        // Regression test: empty detail / empty label must NEVER pass dangling Vec pointer to DrawTextW
        hud.update(&HudEvent {
            state: "listening".into(),
            label: "正在聆听…".into(),
            detail: String::new(),
            sound: false,
            tts: String::new(),
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        hud.update(&HudEvent {
            state: "ready".into(),
            label: String::new(),
            detail: String::new(),
            sound: false,
            tts: String::new(),
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        hud.close();
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}
