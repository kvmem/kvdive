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
        // Interactive local Confirm gate layout & timeout sanity check on high-risk outbound Send
        // (must not panic or steal focus, and must expose clickable Confirm/Cancel/Stop pills)
        let req = ConfirmRequest {
            action_label: "点击「发送 (Ctrl+Enter)」".into(),
            detail: "此操作将发送内容或执行不可逆修改，请确认是否继续".into(),
            timeout_secs: 2,
            target: Some(HaloTarget {
                x: 240,
                y: 340,
                width: Some(180),
                height: Some(36),
                label: "待确认 · 发送".into(),
                style: HaloStyle::Risky,
            }),
        };
        let hud_probe = hud.clone();
        let probe = tokio::spawn(async move {
            for _ in 0..24 {
                tokio::time::sleep(Duration::from_millis(80)).await;
                if let Some(r) = hud_probe.confirm_button_rects_screen() {
                    return Some(r);
                }
            }
            None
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

        // Exercise voice waveform level + expandable pinned detail drawer + history
        hud.update(&HudEvent {
            state: "listening".into(),
            label: "正在聆听…".into(),
            detail: "请说出指令".into(),
            sound: false,
            tts: String::new(),
        });
        hud.set_audio_level(0.65);
        tokio::time::sleep(Duration::from_millis(60)).await;
        hud.begin_turn("帮我调研国产具身智能机器人的核心赛道与代表公司，并总结成清晰要点。");
        for i in 1..=8 {
            hud.push_activity(&ActivityEvent {
                kind: if i % 2 == 0 {
                    ActivityKind::Action
                } else {
                    ActivityKind::Observe
                },
                elapsed_ms: i * 320,
                summary: format!("步骤 {}：检索并交叉核对核心厂商动态与公开融资信息", i),
                detail: format!("已核对第 {} 组数据来源，确认核心指标、量产节点与开源生态细节", i),
            });
        }
        let long_reply = "调研结论已整理完成，要点如下：\n\n\
            1. 工业与特种场景率先落地：头部企业聚焦汽车总装、物流分拣与巡检，强调双臂协同与端到端抓取稳定性。\n\n\
            2. 核心零部件国产化加速：谐波/行星减速器、空心杯电机、六维力传感器与灵巧手成本在 18 个月内显著下探。\n\n\
            3. 数据与仿真飞轮成为分水岭：真实遥操作数据结合高保真物理仿真已成为 VLA 模型泛化的主要路径。\n\n\
            4. 商业化节奏分化：年内交付仍以科研、展厅与试点产线为主，大规模泛工业交付取决于可靠性与维护成本。\n\n\
            完整 Markdown 报告已写入工作区 `output/embodied_ai_report.md`，可点击上方“工作区”直接打开，或点“复制”粘贴给同事。";
        hud.finish_turn("ready", "已完成", long_reply, 3420);
        hud.set_drawer_pinned(true);
        let mut metrics = (false, 0, 0, 0);
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            metrics = hud.drawer_metrics();
            if metrics.0 && (hud.is_webview_active() || metrics.2 > 0) {
                break;
            }
        }
        let (pinned, scroll_y, max_scroll, hist_len) = metrics;
        assert!(pinned, "drawer should be pinned open");
        assert!(
            hist_len >= 2,
            "expected at least 2 finished turns in drawer history, got {}",
            hist_len
        );
        if !hud.is_webview_active() {
            assert_eq!(scroll_y, 0, "freshly opened native drawer should start at scroll top");
            assert!(
                max_scroll > 0,
                "long reply + 8 detailed steps must exceed viewport and enable scrolling (got max_scroll={})",
                max_scroll
            );
            hud.scroll_drawer_by(160);
            let mut scrolled_metrics = hud.drawer_metrics();
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(40)).await;
                scrolled_metrics = hud.drawer_metrics();
                if scrolled_metrics.1 > 0 {
                    break;
                }
            }
            let (_, scrolled_y, max_scroll_after, _) = scrolled_metrics;
            assert!(
                scrolled_y > 0 && scrolled_y <= max_scroll_after,
                "drawer scroll should advance cleanly: scroll_y={} max_scroll={}",
                scrolled_y,
                max_scroll_after
            );
        } else {
            assert!(
                hud.hud_url().is_some(),
                "expected authenticated localhost HUD URL when WebView2 frontend is active"
            );
        }
        hud.set_drawer_pinned(false);
        tokio::time::sleep(Duration::from_millis(120)).await;
        let (pinned_after, _, _, _) = hud.drawer_metrics();
        assert!(!pinned_after, "drawer should collapse cleanly");

        // Exercise integrated slow-brain worker dock strip (running + yielding) and tray balloon
        hud.set_worker_status(Some(kv_core::types::WorkerHudStatus {
            running_count: 1,
            job_id: "bg-1".into(),
            task_preview: "整理桌面实验报告".into(),
            stage: "正在汇总数据…".into(),
            elapsed_sec: 12,
            recent_step: "读取结果文件".into(),
            recent_steps: vec!["扫描实验目录".into(), "读取结果文件".into()],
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
            recent_steps: vec![],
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

    #[tokio::test]
    async fn win_ime_safe_cjk_literal_typing_preserves_clipboard_in_real_editor() {
        use kv_core::types::WindowAction;
        use std::process::Command;

        let backend = WinDesktopBackend::new(None);
        let prior_clip = "KV_CLIP_KEEP_2026_VERBATIM";
        kv_win::set_clipboard_unicode(prior_clip).expect("seed clipboard");

        // Open a fresh empty temp file in Notepad so Windows 11 modern Notepad never collides
        // with restored tabs; type Chinese + English + BMP/astral emoji and save with Ctrl+S.
        let tmp_file =
            std::env::temp_dir().join(format!("kv-win-ime-test-{}.txt", std::process::id()));
        std::fs::write(&tmp_file, "").expect("create temp txt");
        let file_stem = tmp_file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("kv-win-ime-test");

        let mut child = Command::new("notepad.exe")
            .arg(&tmp_file)
            .spawn()
            .expect("spawn notepad.exe");
        let pid = child.id();

        let mut target_win = None;
        for _ in 0..35 {
            tokio::time::sleep(Duration::from_millis(120)).await;
            if let Ok(rows) = backend.list_windows(false, false).await {
                if let Some(w) = rows.into_iter().find(|w| {
                    w.title.contains(file_stem)
                        || w.pid == pid
                        || w.name.eq_ignore_ascii_case("notepad")
                }) {
                    target_win = Some(w);
                    break;
                }
            }
        }
        let w = target_win.expect("notepad window should open");
        let _ = backend.window_action(&w, WindowAction::Focus).await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        // 1) BMP Chinese + English + symbol via IME-bypassing KEYEVENTF_UNICODE
        let sample_bmp = "明天三点开组会 Hello PPT ✅ ";
        let ok1 = backend
            .send_keys(&w, &[(format!("\0lit:{sample_bmp}"), vec![])])
            .await
            .unwrap_or(false);
        // 2) Astral emoji via VK_LCONTROL clipboard-preserving paste
        let sample_astral = "🚀";
        let ok2 = backend
            .send_keys(&w, &[(format!("\0lit:{sample_astral}"), vec![])])
            .await
            .unwrap_or(false);
        tokio::time::sleep(Duration::from_millis(120)).await;
        // Save with VK_LCONTROL + S and close cleanly
        let ok_save = backend
            .send_keys(&w, &[("s".into(), vec!["ctrl".into()])])
            .await
            .unwrap_or(false);
        tokio::time::sleep(Duration::from_millis(350)).await;
        let clip_after = kv_win::get_clipboard_unicode();

        let _ = backend.window_action(&w, WindowAction::Close).await;
        let _ = child.kill();
        let _ = child.wait();

        let saved_raw = std::fs::read_to_string(&tmp_file).unwrap_or_default();
        let saved = saved_raw
            .trim_start_matches('\u{feff}')
            .trim_end_matches(['\r', '\n']);
        let _ = std::fs::remove_file(&tmp_file);

        assert!(ok1 && ok2 && ok_save, "IME-safe send_keys + Ctrl+S must succeed");
        assert_eq!(
            clip_after.as_deref(),
            Some(prior_clip),
            "prior plain-text clipboard must be restored verbatim after astral paste"
        );
        assert_eq!(
            saved,
            format!("{sample_bmp}{sample_astral}"),
            "Notepad saved UTF-8 content must match CJK + ASCII + BMP + astral emoji verbatim"
        );
    }
}
