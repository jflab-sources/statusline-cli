use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

#[test]
fn daemon_render_restart_stop_and_install_work_cross_platform() {
    let bin = env!("CARGO_BIN_EXE_statusline");
    let test_dir = std::env::temp_dir().join(format!("sl-xplat-{}", std::process::id()));
    let _ = fs::remove_dir_all(&test_dir);
    let run_dir = test_dir.join("run");
    let claude_dir = test_dir.join("claude");
    fs::create_dir_all(&run_dir).unwrap();

    // 1. Render via daemon (auto-starts daemon)
    let mut child = Command::new(bin)
        .args(["--host=claude"])
        .env("HOME", &test_dir)
        .env("USERPROFILE", &test_dir)
        .env("JFLAB_STATUSLINE_DIR", &run_dir)
        .env("JFLAB_STATUSLINE_IDLE_SECS", "10")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let payload = json!({
        "model": { "display_name": "Claude Opus" },
        "context_window": {
            "total_input_tokens": 50000,
            "context_window_size": 100000,
            "used_percentage": 50
        }
    });
    child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Opus"), "unexpected render output: {stdout:?}");
    assert!(stdout.contains("50k/100k"), "unexpected render output: {stdout:?}");
    assert!(run_dir.join("daemon.lock").exists());

    // 2. Restart & stop daemon
    let restart = Command::new(bin)
        .args(["restart"])
        .env("HOME", &test_dir)
        .env("USERPROFILE", &test_dir)
        .env("JFLAB_STATUSLINE_DIR", &run_dir)
        .output()
        .unwrap();
    assert!(restart.status.success(), "restart failed: {}", String::from_utf8_lossy(&restart.stderr));

    let stop = Command::new(bin)
        .args(["stop"])
        .env("HOME", &test_dir)
        .env("USERPROFILE", &test_dir)
        .env("JFLAB_STATUSLINE_DIR", &run_dir)
        .output()
        .unwrap();
    assert!(stop.status.success(), "stop failed: {}", String::from_utf8_lossy(&stop.stderr));

    // 3. Install & uninstall Claude host settings
    let install = Command::new(bin)
        .args(["--host=claude", "install"])
        .env("HOME", &test_dir)
        .env("USERPROFILE", &test_dir)
        .env("CLAUDE_CONFIG_DIR", &claude_dir)
        .output()
        .unwrap();
    assert!(install.status.success(), "install failed: {}", String::from_utf8_lossy(&install.stderr));
    let settings: Value = serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap()).unwrap();
    let cmd = settings["statusLine"]["command"].as_str().unwrap();
    assert!(cmd.contains("--host=claude"), "{cmd:?}");
    assert!(!cmd.starts_with(r"\\?\"), "UNC prefix leaked into settings.json: {cmd:?}");
    #[cfg(windows)]
    assert!(!cmd.contains('\\'), "backslashes break Git Bash statusLine execution on Windows: {cmd:?}");

    let uninstall = Command::new(bin)
        .args(["--host=claude", "uninstall"])
        .env("HOME", &test_dir)
        .env("USERPROFILE", &test_dir)
        .env("CLAUDE_CONFIG_DIR", &claude_dir)
        .output()
        .unwrap();
    assert!(uninstall.status.success(), "uninstall failed: {}", String::from_utf8_lossy(&uninstall.stderr));

    let _ = fs::remove_dir_all(&test_dir);
}
