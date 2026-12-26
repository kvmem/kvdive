//! Opt-in test against a fresh local Chromium headless shell, never a user's profile.
//! Set KVDIVE_TEST_HEADLESS_SHELL and run cargo test -p kv-core --test dom_privacy -- --ignored.
use kv_core::grounding::dom::inspect_browser_dom_on_ports;
use kv_core::types::WindowInfo;
use serde_json::Value;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct Browser(Child, std::path::PathBuf);
impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

#[tokio::test]
#[ignore = "requires KVDIVE_TEST_HEADLESS_SHELL pointing to a Chromium headless shell"]
async fn dom_filters_private_controls_and_keeps_geometry() {
    let bin = std::env::var_os("KVDIVE_TEST_HEADLESS_SHELL").expect("set headless shell path");
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", server.local_addr().unwrap());
    tokio::spawn(async move {
        let html = r#"<!doctype html><title>Privacy Fixture</title>
        <div data-testid="wrap">
        <input type="password" aria-label="fixture-private-label" id="fixture-private-id" value="fixture-private-password">
        <input autocomplete="one-time-code" value="fixture-private-otp">
        <input type="text" value="fixture-private-text">
        <textarea>fixture-private-note</textarea>
        <select><option>fixture-private-option</option></select>
        <div contenteditable><span>fixture-private-editor</span></div>
        <div role="textbox">fixture-private-widget</div></div>
        <input type="range" min="0" max="100" value="37">
        <button>Continue</button>"#;
        while let Ok((mut socket, _)) = server.accept().await {
            let mut buf = [0; 2048];
            let _ = socket.read(&mut buf).await;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}", html.len());
            let _ = socket.write_all(resp.as_bytes()).await;
        }
    });
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&dir).unwrap();
    let browser = Browser(
        Command::new(bin)
            .arg(format!("--user-data-dir={}", dir.display()))
            .args([
                "--remote-debugging-port=0",
                "--disable-background-networking",
                "--no-proxy-server",
            ])
            .arg(format!(
                "{origin}/fixture-private-path?q=fixture-private-query#fixture-private-fragment"
            ))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
        dir,
    );
    let target = WindowInfo {
        title: "Privacy Fixture - Browser".into(),
        active: true,
        ..Default::default()
    };
    let (port, result) = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let Ok(info) = std::fs::read_to_string(browser.1.join("DevToolsActivePort")) else {
                continue;
            };
            let Some(port) = info.lines().next().and_then(|p| p.parse::<u16>().ok()) else {
                continue;
            };
            let (out, _) = inspect_browser_dom_on_ports(&target, "", "", 60, &[port]).await;
            let v: Value = serde_json::from_str(&out).unwrap();
            // CDP can be ready while the first navigation is still on about:blank.
            if v["ok"] == true
                && v["dom"]["elements"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|el| el["text"] == "Continue"))
            {
                break (port, v);
            }
        }
    })
    .await
    .expect("no matching headless page");
    let serialized = result.to_string();
    assert!(!serialized.contains("fixture-private-password"));
    assert!(!serialized.contains("fixture-private"));
    assert_eq!(result["dom"]["url"], origin);
    let elements = result["dom"]["elements"].as_array().unwrap();
    assert!(elements
        .iter()
        .any(|e| e["text"] == "Continue" && e["win_pt"].is_array()));
    assert!(elements
        .iter()
        .any(|e| e["input_type"] == "range" && e["value"] == "37"));
    assert!(elements.iter().filter(|e| e["tag"] == "input").count() >= 4);
    assert!(elements
        .iter()
        .any(|e| e["input_type"] == "password" && e.get("value").is_none()));
    for filter in ["", "fixture-private"] {
        let (out, _) = inspect_browser_dom_on_ports(
            &target,
            filter,
            "body, div, span, input, textarea, select, option",
            60,
            &[port],
        )
        .await;
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["ok"], true);
        assert!(!out.contains("fixture-private"));
        if !filter.is_empty() {
            assert_eq!(v["dom"]["total_matched"], 0);
        }
    }
}
