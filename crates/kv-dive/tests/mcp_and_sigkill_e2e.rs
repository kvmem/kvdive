use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
#[cfg(target_os = "linux")]
use std::time::Duration;
use std::time::Instant;

#[test]
fn cold_version_and_help_start_under_25ms() {
    let bin = env!("CARGO_BIN_EXE_kv-dive");
    let mut times_ms = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        let out = Command::new(bin).arg("--version").output().unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(out.status.success());
        let s = String::from_utf8_lossy(&out.stdout);
        assert!(s.contains("kv-dive "), "unexpected --version output: {}", s);
        times_ms.push(ms);
    }
    times_ms.sort_by(|a, b| a.total_cmp(b));
    let p50 = times_ms[times_ms.len() / 2];
    eprintln!(
        "[CLI-BENCH] kv-dive --version p50={:.2}ms (all={:?})",
        p50, times_ms
    );
    assert!(
        p50 < 25.0,
        "cold --version startup must skip Tokio/audio init (<25ms), got {:.2}ms",
        p50
    );

    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    let hs = String::from_utf8_lossy(&help.stdout);
    assert!(hs.contains("--mcp"), "--help must document --mcp mode");
}

#[test]
fn mcp_stdio_real_binary_handshake_tools_and_safety_roundtrip() {
    let bin = env!("CARGO_BIN_EXE_kv-dive");
    let t_spawn = Instant::now();
    let mut child = Command::new(bin)
        .args(["--mcp", "--headless"])
        .env("DIVE_NO_REAPER", "1")
        .env("DIVE_TAKEOVER", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    fn rpc(
        stdin: &mut std::process::ChildStdin,
        stdout: &mut BufReader<std::process::ChildStdout>,
        req: Value,
    ) -> Value {
        writeln!(stdin, "{}", req).unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "MCP server closed stdout unexpectedly");
        serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("non-JSON stdout contamination ({}): {:?}", e, line))
    }

    // 1. Initialize handshake latency
    let init = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "clientInfo": {"name": "e2e"}}
        }),
    );
    let handshake_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "[MCP-BENCH] spawn + initialize handshake = {:.2}ms",
        handshake_ms
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "kv-dive");
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

    // 2. Notification emits nothing; ping responds immediately
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .unwrap();
    stdin.flush().unwrap();
    let ping = rpc(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
    );
    assert_eq!(ping["id"], 2);

    // 3. tools/list returns all 16 tools
    let tl = rpc(
        &mut stdin,
        &mut stdout,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
    );
    assert_eq!(tl["result"]["tools"].as_array().unwrap().len(), 16);

    // 4. session_stop -> paused blocks mutating calls -> session_resume restores
    let stop = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "session_stop", "arguments": {"reason": "test_stop"}}
        }),
    );
    let stop_txt = stop["result"]["content"][0]["text"].as_str().unwrap();
    assert!(stop_txt.contains("\"paused\":true"));

    let blocked = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {"name": "send_keys", "arguments": {"text": "should_be_blocked"}}
        }),
    );
    assert_eq!(blocked["result"]["isError"], true);
    assert!(blocked["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("\"paused\":true"));

    let res = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {"name": "session_resume", "arguments": {}}
        }),
    );
    assert_eq!(res["result"]["isError"], false);

    // Clean EOF shutdown
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "MCP server must exit 0 on stdin EOF");
}

#[cfg(target_os = "linux")]
#[test]
fn sigkill_mid_hold_reaper_recovers_zero_stuck_keys_across_five_cycles() {
    use std::os::unix::io::FromRawFd;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::*;
    use x11rb::protocol::xtest::ConnectionExt as XTestExt;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as WrapperExt;

    if std::env::var("DISPLAY")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .is_none()
        || RustConnection::connect(None).is_err()
    {
        eprintln!("skipping live X11 SIGKILL reaper test: DISPLAY unavailable");
        return;
    }

    let bin = env!("CARGO_BIN_EXE_kv-dive");
    let (conn, _sn) = RustConnection::connect(None).unwrap();
    let find_kc = |sym: u32| -> u8 {
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let rep = conn
            .get_keyboard_mapping(min_kc, max_kc - min_kc + 1)
            .unwrap()
            .reply()
            .unwrap();
        let per = rep.keysyms_per_keycode as usize;
        rep.keysyms
            .chunks(per)
            .enumerate()
            .find(|(_, ch)| ch.first().copied() == Some(sym))
            .map(|(i, _)| min_kc.wrapping_add(i as u8))
            .expect("modifier keycode")
    };
    let shift_kc = find_kc(0xffe1);
    let ctrl_kc = find_kc(0xffe3);

    let mut recovery_ms_samples = Vec::new();
    for cycle in 1..=5 {
        // Create an O_CLOEXEC OS pipe so spawning `reaper` NEVER leaks `fds[1]` into `reaper`
        // itself; only `victim` receives the write end via dup2 onto stdout.
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let read_stdio = unsafe { Stdio::from_raw_fd(fds[0]) };
        let write_stdio = unsafe { Stdio::from_raw_fd(fds[1]) };

        let mut reaper = Command::new(bin)
            .arg("--input-reaper")
            .stdin(read_stdio)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        // Spawn a doomed process holding the ONLY remaining copy of the pipe's write end.
        let mut victim = Command::new("sleep")
            .arg("30")
            .stdout(write_stdio)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        // Give reaper 30ms to block on stdin read()
        std::thread::sleep(Duration::from_millis(30));

        // Inject stuck Shift_L + Control_L + Button1 right before SIGKILL
        conn.xtest_fake_input(
            KEY_PRESS_EVENT,
            shift_kc,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        )
        .unwrap();
        conn.xtest_fake_input(
            KEY_PRESS_EVENT,
            ctrl_kc,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        )
        .unwrap();
        conn.xtest_fake_input(
            BUTTON_PRESS_EVENT,
            1,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        )
        .unwrap();
        conn.sync().unwrap();

        let (k0, b0) = kv_linux::query_active_x11_inputs().unwrap();
        assert!(k0.contains(&shift_kc) && k0.contains(&ctrl_kc) && b0.contains(&1));

        // Hard SIGKILL (kill -9) — kernel closes write_fd -> reaper wakes and cleans X11!
        let t_kill = Instant::now();
        unsafe {
            libc::kill(victim.id() as libc::pid_t, libc::SIGKILL);
        }
        let _ = victim.wait();

        let mut recovered = false;
        let mut elapsed_ms = 0.0;
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            let (k, b) = kv_linux::query_active_x11_inputs().unwrap();
            if !k.contains(&shift_kc) && !k.contains(&ctrl_kc) && !b.contains(&1) {
                elapsed_ms = t_kill.elapsed().as_secs_f64() * 1000.0;
                recovered = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let reaper_status = reaper.wait().unwrap();
        assert!(reaper_status.success());
        assert!(
            recovered,
            "cycle {}: SIGKILL reaper failed to release stuck keys/buttons within 500ms",
            cycle
        );
        recovery_ms_samples.push(elapsed_ms);
    }

    let (final_keys, final_btns) = kv_linux::query_active_x11_inputs().unwrap();
    eprintln!(
        "[OS-BENCH] 5/5 SIGKILL recovery times (ms): {:?} | final KEYS={:?} BTNS={:?}",
        recovery_ms_samples, final_keys, final_btns
    );
    assert!(
        final_btns.is_empty(),
        "stuck buttons left: {:?}",
        final_btns
    );
}
