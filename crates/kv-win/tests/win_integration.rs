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
        use kv_core::types::{
            ActivityEvent, ActivityKind, ConfirmDecision, ConfirmRequest, HaloStyle, HaloTarget,
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        // Visible non-activating glass HUD, animated click halo, and active edge aura
        let hud = HudHandle::start(false, false, tx);
        tokio::time::sleep(Duration::from_millis(120)).await;
        hud.begin_turn("在浏览器里搜索并点击目标按钮");
        tokio::time::sleep(Duration::from_millis(80)).await;
        hud.push_activity(&ActivityEvent {
            kind: ActivityKind::Observe,
            elapsed_ms: 210,
            summary: "扫描窗口控件（24 个）".into(),
            detail: String::new(),
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        hud.push_activity(&ActivityEvent {
            kind: ActivityKind::Action,
            elapsed_ms: 680,
            summary: "点击「搜索」".into(),
            detail: String::new(),
        });
        // Pre-click preview highlight box -> click ripple halo
        hud.emit_halo(&HaloTarget {
            x: 320,
            y: 220,
            width: Some(120),
            height: Some(36),
            label: "准备点击 · 搜索".into(),
            style: HaloStyle::Preview,
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        hud.emit_halo(&HaloTarget {
            x: 320,
            y: 220,
            width: Some(120),
            height: Some(36),
            label: "点击 · 搜索".into(),
            style: HaloStyle::Click,
        });
        tokio::time::sleep(Duration::from_millis(120)).await;
        // Interactive local Confirm gate layout & timeout sanity check (must not panic or steal focus)
        let req = ConfirmRequest {
            action_label: "点击「Reset the canvas」".into(),
            detail: "高危操作已暂停，测试本地确认卡片渲染与自动取消".into(),
            timeout_secs: 2,
            target: Some(HaloTarget {
                x: 240,
                y: 340,
                width: Some(180),
                height: Some(36),
                label: "待确认 · Reset the canvas".into(),
                style: HaloStyle::Risky,
            }),
        };
        let hud_probe = hud.clone();
        let probe = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            hud_probe.confirm_button_rects_screen()
        });
        let dec = hud.request_confirmation(&req).await;
        assert_eq!(dec, ConfirmDecision::TimedOut);
        let rects = probe.await.unwrap();
        assert!(
            rects.is_some(),
            "expected valid Confirm/Cancel/Stop button rects while confirm card is visible"
        );
        if let Some((rc, rcan, rstop)) = rects {
            assert!(rc[2] > rc[0] && rc[3] > rc[1]);
            assert!(rcan[2] > rcan[0] && rcan[3] > rcan[1]);
            assert!(rstop[2] > rstop[0] && rstop[3] > rstop[1]);
        }
        hud.clear_halo();
        hud.finish_turn("ready", "已完成", "已完成操作，当前页面已更新。", 1150);
        tokio::time::sleep(Duration::from_millis(80)).await;
        // Exercise integrated slow-brain worker dock strip (running + yielding) and tray balloon
        hud.set_worker_status(Some(kv_core::types::WorkerHudStatus {
            running_count: 1,
            job_id: "bg-1".into(),
            task_preview: "整理桌面实验报告".into(),
            stage: "正在汇总数据…".into(),
            elapsed_sec: 12,
            recent_step: "读取结果文件".into(),
            yielded_for_fg: false,
        }));
        tokio::time::sleep(Duration::from_millis(80)).await;
        hud.set_worker_status(Some(kv_core::types::WorkerHudStatus {
            running_count: 1,
            job_id: "bg-1".into(),
            task_preview: "整理桌面实验报告".into(),
            stage: "等待前台语音完成…".into(),
            elapsed_sec: 14,
            recent_step: String::new(),
            yielded_for_fg: true,
        }));
        tokio::time::sleep(Duration::from_millis(80)).await;
        hud.notify_balloon("后台任务已完成", "bg-1：已生成报告。");
        hud.set_worker_status(None);
        tokio::time::sleep(Duration::from_millis(60)).await;
        // Regression test: empty detail / empty label must NEVER fail DrawTextW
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
