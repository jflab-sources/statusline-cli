#![cfg(unix)]

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[test]
fn wrappers_use_strict_binary_and_inject_host() {
    let test_dir = Path::new("/tmp").join(format!("sl-install-{}", std::process::id()));
    let _ = fs::remove_dir_all(&test_dir);
    let claude = test_dir.join("claude settings");
    let agy_dir = test_dir.join(".gemini/antigravity-cli");
    let root = test_dir.join(".jflab-ai/statusline");
    let bin = root.join("bin/statusline");
    let fake_path = test_dir.join("fake-path");
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));

    fs::create_dir_all(root.join("bin")).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_statusline"), &bin).unwrap();
    fs::write(root.join("bin/VERSION"), "v0.2.0\n").unwrap();

    // Decoys in ~/.local/bin and PATH must be ignored by all wrappers.
    for decoy_dir in [test_dir.join(".local/bin"), fake_path.clone()] {
        fs::create_dir_all(&decoy_dir).unwrap();
        let decoy = decoy_dir.join("statusline");
        fs::write(&decoy, "#!/bin/sh\necho DECOY >&2\nexit 99\n").unwrap();
        fs::set_permissions(&decoy, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let path_env = format!("{}:{}", fake_path.display(), std::env::var("PATH").unwrap_or_default());
    let run_raw = |program: &Path, args: &[&str], extra_env: &[(&str, &str)]| {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env("HOME", &test_dir)
            .env("PATH", &path_env)
            .env("CLAUDE_CONFIG_DIR", &claude)
            .env("JFLAB_STATUSLINE_VERSION", "v0.2.0")
            .env("JFLAB_STATUSLINE_IDLE_SECS", "10")
            .env_remove("JFLAB_STATUSLINE_BIN")
            .env_remove("JFLAB_STATUSLINE_FORCE_DOWNLOAD")
            .env_remove("JFLAB_STATUSLINE_DIR");
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    };
    let run_ok = |program: &Path, args: &[&str], extra_env: &[(&str, &str)]| {
        let out = run_raw(program, args, extra_env);
        assert!(out.status.success(), "{program:?} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };

    let claude_wrapper = repo.join("integrations/claude-code/bin/statusline");
    let agy_wrapper = repo.join("integrations/agy/bin/statusline");
    let codex_wrapper = repo.join("integrations/codex/bin/statusline");

    assert_eq!(run_ok(&codex_wrapper, &["--version"], &[]), run_ok(&bin, &["--version"], &[]));
    assert_eq!(run_ok(&claude_wrapper, &["--version"], &[]), run_ok(&bin, &["--version"], &[]));
    assert_eq!(run_ok(&agy_wrapper, &["--version"], &[]), run_ok(&bin, &["--version"], &[]));

    // Calling binary directly without --host must fail for host-scoped commands.
    for args in [&["install"][..], &["uninstall"], &["segments"], &["enable", "x"], &["disable", "x"], &["--mcp"]] {
        assert!(!run_raw(&bin, args, &[]).status.success(), "expected failure without --host for {args:?}");
    }
    let no_host_render = Command::new(&bin).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    assert!(!no_host_render.wait_with_output().unwrap().status.success());

    // Legacy ~/.claude/statusline/{config.json,segments} must NOT be used as fallback.
    fs::create_dir_all(claude.join("statusline/segments")).unwrap();
    fs::write(claude.join("statusline/config.json"), r#"{"separator":" / "}"#).unwrap();
    fs::write(claude.join("statusline/segments/legacy.json"), r#"{"template":"LEGACY"}"#).unwrap();

    // Wrappers inject --host=<agent> automatically, while explicit --host overrides it.
    let claude_segs = run_ok(&claude_wrapper, &["segments"], &[]);
    assert!(claude_segs.contains("host: claude"), "{claude_segs}");
    assert!(!claude_segs.contains("user/legacy"), "{claude_segs}");
    let override_segs = run_ok(&agy_wrapper, &["segments", "--host=claude"], &[]);
    assert!(override_segs.contains("host: claude"), "{override_segs}");

    // Install via wrappers (without specifying --host).
    fs::create_dir_all(&claude).unwrap();
    fs::create_dir_all(&agy_dir).unwrap();
    let claude_prev = json!({"type": "command", "command": "old-claude-bar"});
    let agy_prev = json!({"type": "command", "command": "old-agy-bar"});
    fs::write(claude.join("settings.json"), json!({"statusLine": claude_prev, "other": 1}).to_string()).unwrap();
    fs::write(agy_dir.join("settings.json"), json!({"statusLine": agy_prev, "theme": "dark"}).to_string()).unwrap();

    run_ok(&claude_wrapper, &["install", "--refresh", "5"], &[]);
    run_ok(&agy_wrapper, &["install"], &[]);

    let canon = fs::canonicalize(&bin).unwrap();
    let read_json = |path: &Path| serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        read_json(&claude.join("settings.json")),
        json!({
            "statusLine": {
                "type": "command",
                "command": format!("{} --host=claude", canon.display()),
                "refreshInterval": 5
            },
            "other": 1
        })
    );
    assert_eq!(
        read_json(&agy_dir.join("settings.json")),
        json!({
            "statusLine": {
                "type": "command",
                "command": format!("{} --host=agy", canon.display()),
                "enabled": true
            },
            "theme": "dark"
        })
    );

    // Render via shared daemon using JFLAB_STATUSLINE_DIR and explicit --host.
    let run_dir = test_dir.join("custom-run");
    let mut child = Command::new(&bin)
        .arg("--host=claude")
        .env("HOME", &test_dir)
        .env("CLAUDE_CONFIG_DIR", &claude)
        .env("JFLAB_STATUSLINE_DIR", &run_dir)
        .env("JFLAB_STATUSLINE_IDLE_SECS", "10")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(br#"{"model":{"display_name":"Claude Test"}}"#).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let rendered = String::from_utf8(out.stdout).unwrap();
    assert!(rendered.contains("Test"), "{rendered:?}");
    assert!(!rendered.contains("LEGACY"), "{rendered:?}");
    assert!(fs::metadata(run_dir.join("daemon.sock")).unwrap().file_type().is_socket());
    assert!(run_dir.join("daemon.log").exists());

    // Stopping daemon removes socket.
    run_ok(&bin, &["stop"], &[("JFLAB_STATUSLINE_DIR", run_dir.to_str().unwrap())]);
    assert!(!run_dir.join("daemon.sock").exists());

    // JFLAB_STATUSLINE_BIN overrides binary path cleanly even without ~/.jflab-ai/statusline/bin/statusline.
    let isolated_home = test_dir.join("isolated-home");
    fs::create_dir_all(&isolated_home).unwrap();
    let custom_out = Command::new(&agy_wrapper)
        .arg("--version")
        .env("HOME", &isolated_home)
        .env("JFLAB_STATUSLINE_BIN", env!("CARGO_BIN_EXE_statusline"))
        .output()
        .unwrap();
    assert!(custom_out.status.success());
    assert_eq!(String::from_utf8(custom_out.stdout).unwrap(), run_ok(&bin, &["--version"], &[]));

    // Uninstall via wrappers restores each host's previous statusLine independently.
    run_ok(&claude_wrapper, &["uninstall"], &[]);
    assert_eq!(read_json(&claude.join("settings.json"))["statusLine"], claude_prev);
    assert!(read_json(&root.join("config.json")).get("previousAgyStatusLine").is_some());

    run_ok(&agy_wrapper, &["uninstall"], &[]);
    assert_eq!(read_json(&agy_dir.join("settings.json"))["statusLine"], agy_prev);
    assert!(read_json(&root.join("config.json")).get("previousAgyStatusLine").is_none());

    fs::remove_dir_all(test_dir).unwrap();
}

#[test]
fn agy_launcher_hook_and_install_lifecycle() {
    let test_dir = Path::new("/tmp").join(format!("sl-agy-{}", std::process::id()));
    let _ = fs::remove_dir_all(&test_dir);
    let root = test_dir.join(".jflab-ai/statusline");
    let new_bin = root.join("bin/statusline");
    let agy_dir = test_dir.join(".gemini/antigravity-cli");
    let custom_agy_dir = test_dir.join("custom-agy");
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));

    fs::create_dir_all(root.join("bin")).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_statusline"), &new_bin).unwrap();
    fs::write(root.join("bin/VERSION"), "v0.2.0\n").unwrap();

    let run_cmd = |program: &Path, args: &[&str], custom_dir: Option<&Path>| {
        let mut command = Command::new(program);
        command
            .args(args)
            .env("HOME", &test_dir)
            .env("JFLAB_STATUSLINE_VERSION", "v0.2.0")
            .env_remove("JFLAB_STATUSLINE_BIN")
            .env_remove("JFLAB_STATUSLINE_FORCE_DOWNLOAD")
            .env_remove("JFLAB_STATUSLINE_DIR")
            .env_remove("ANTIGRAVITY_CLI_DIR");
        if let Some(dir) = custom_dir {
            command.env("ANTIGRAVITY_CLI_DIR", dir);
        }
        command.output().unwrap()
    };
    let run_ok = |program: &Path, args: &[&str], custom_dir: Option<&Path>| {
        let output = run_cmd(program, args, custom_dir);
        assert!(output.status.success(), "{program:?} {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    };

    let agy_launcher = repo.join("integrations/agy/bin/statusline");
    let agy_hook = repo.join("integrations/agy/bin/statusline-hook");
    let codex_launcher = repo.join("integrations/codex/bin/statusline");
    let read_json = |path: &Path| serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap();

    assert_eq!(run_ok(&agy_launcher, &["--version"], None), run_ok(&new_bin, &["--version"], None));
    run_ok(&agy_launcher, &["update"], None);

    let hook_out = run_ok(&agy_hook, &["session-start"], None);
    assert_eq!(serde_json::from_str::<Value>(hook_out.trim()).unwrap(), json!({}));

    fs::create_dir_all(&agy_dir).unwrap();
    let default_settings = agy_dir.join("settings.json");
    let third_party = json!({"type": "command", "command": "other-agy-bar", "padding": 2});
    fs::write(&default_settings, json!({"statusLine": third_party, "theme": "dark"}).to_string()).unwrap();
    let claude_prev = json!({"type": "command", "command": "claude-bar"});
    fs::write(root.join("config.json"), json!({"previousStatusLine": claude_prev}).to_string()).unwrap();

    run_ok(&agy_launcher, &["install"], None);

    let canon_bin = fs::canonicalize(&new_bin).unwrap();
    let expected_cmd = format!("{} --host=agy", canon_bin.display());
    assert_eq!(
        read_json(&default_settings),
        json!({
            "statusLine": {"type": "command", "command": expected_cmd, "enabled": true},
            "theme": "dark"
        })
    );
    assert!(agy_dir.join("settings.json.statusline-backup").exists());
    let cfg = read_json(&root.join("config.json"));
    assert_eq!(cfg["previousStatusLine"], claude_prev);
    assert_eq!(cfg["previousAgyStatusLine"], third_party);

    // Re-install recognizes tilde path, preserves padding and stack_with_default, and does not overwrite backup.
    fs::write(
        &default_settings,
        json!({
            "statusLine": {
                "type": "command",
                "command": "~/.jflab-ai/statusline/bin/statusline --host=agy",
                "enabled": false,
                "padding": 1,
                "stack_with_default": true
            },
            "theme": "dark"
        })
        .to_string(),
    )
    .unwrap();
    run_ok(&agy_launcher, &["install"], None);
    assert_eq!(
        read_json(&default_settings),
        json!({
            "statusLine": {
                "type": "command",
                "command": expected_cmd,
                "enabled": true,
                "padding": 1,
                "stack_with_default": true
            },
            "theme": "dark"
        })
    );
    assert_eq!(read_json(&root.join("config.json"))["previousAgyStatusLine"], third_party);

    // Invalid flag/host combinations are rejected.
    assert!(!run_cmd(&agy_launcher, &["install", "--refresh", "2"], None).status.success());
    assert!(!run_cmd(&codex_launcher, &["install"], None).status.success());
    assert!(!run_cmd(&codex_launcher, &["uninstall"], None).status.success());

    // Uninstall restores previousAgyStatusLine and leaves previousStatusLine intact.
    run_ok(&agy_launcher, &["uninstall"], None);
    assert_eq!(read_json(&default_settings), json!({"statusLine": third_party, "theme": "dark"}));
    let cfg_after = read_json(&root.join("config.json"));
    assert_eq!(cfg_after["previousStatusLine"], claude_prev);
    assert!(cfg_after.get("previousAgyStatusLine").is_none());
    assert!(!run_cmd(&agy_launcher, &["uninstall"], None).status.success());
    assert_eq!(read_json(&default_settings), json!({"statusLine": third_party, "theme": "dark"}));

    // ANTIGRAVITY_CLI_DIR clean install & uninstall.
    fs::create_dir_all(&custom_agy_dir).unwrap();
    let custom_settings = custom_agy_dir.join("settings.json");
    fs::write(&custom_settings, json!({"keep": 1}).to_string()).unwrap();
    run_ok(&agy_launcher, &["install"], Some(&custom_agy_dir));
    assert_eq!(
        read_json(&custom_settings),
        json!({"keep": 1, "statusLine": {"type": "command", "command": expected_cmd, "enabled": true}})
    );
    run_ok(&agy_launcher, &["uninstall"], Some(&custom_agy_dir));
    assert_eq!(read_json(&custom_settings), json!({"keep": 1}));

    fs::remove_dir_all(&test_dir).unwrap();
}

fn spawn_legacy_v1_mock(socket: &Path) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(socket).unwrap();
    let sock_path = socket.to_path_buf();
    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { break };
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf);
            let head = buf.split(|&b| b == b'\n').next().unwrap_or(&[]);
            let mut parts = std::str::from_utf8(head).unwrap_or("").split(' ');
            if parts.next() == Some("statusline/1") && parts.nth(1) == Some("stop") {
                let _ = fs::remove_file(&sock_path);
                break;
            }
        }
    })
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    pred()
}

#[test]
fn stop_and_render_recover_from_legacy_v1_daemon() {
    let test_dir = Path::new("/tmp").join(format!("sl-v1-recover-{}", std::process::id()));
    let _ = fs::remove_dir_all(&test_dir);
    let run_dir = test_dir.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let socket = run_dir.join("daemon.sock");
    let bin = Path::new(env!("CARGO_BIN_EXE_statusline"));

    let handle = spawn_legacy_v1_mock(&socket);
    let stop_out = Command::new(bin)
        .arg("stop")
        .env("HOME", &test_dir)
        .env("JFLAB_STATUSLINE_DIR", &run_dir)
        .output()
        .unwrap();
    assert!(stop_out.status.success(), "stop failed: {}", String::from_utf8_lossy(&stop_out.stderr));
    assert!(!socket.exists());
    handle.join().unwrap();

    let handle = spawn_legacy_v1_mock(&socket);
    let mut child = Command::new(bin)
        .arg("--host=agy")
        .env("HOME", &test_dir)
        .env("JFLAB_STATUSLINE_DIR", &run_dir)
        .env("JFLAB_STATUSLINE_IDLE_SECS", "10")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(br#"{"model":{"display_name":"Gemini Test"}}"#).unwrap();
    let render_out = child.wait_with_output().unwrap();
    assert!(render_out.status.success(), "render failed: {}", String::from_utf8_lossy(&render_out.stderr));
    let rendered = String::from_utf8(render_out.stdout).unwrap();
    assert!(rendered.contains("Gemini") || rendered.contains("Test"), "{rendered:?}");
    handle.join().unwrap();

    let stop_new = Command::new(bin)
        .arg("stop")
        .env("HOME", &test_dir)
        .env("JFLAB_STATUSLINE_DIR", &run_dir)
        .output()
        .unwrap();
    assert!(stop_new.status.success(), "stop new daemon failed: {}", String::from_utf8_lossy(&stop_new.stderr));
    assert!(!socket.exists());

    fs::remove_dir_all(&test_dir).unwrap();
}

#[test]
fn stop_fails_when_daemon_refuses_to_exit() {
    let test_dir = Path::new("/tmp").join(format!("sl-stuck-stop-{}", std::process::id()));
    let _ = fs::remove_dir_all(&test_dir);
    let run_dir = test_dir.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let socket = run_dir.join("daemon.sock");
    let bin = Path::new(env!("CARGO_BIN_EXE_statusline"));

    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let done_clone = Arc::clone(&done);
    let handle = thread::spawn(move || {
        while !done_clone.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = Vec::new();
                    let _ = stream.read_to_end(&mut buf);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
    });

    let out = Command::new(bin)
        .arg("stop")
        .env("HOME", &test_dir)
        .env("JFLAB_STATUSLINE_DIR", &run_dir)
        .output()
        .unwrap();
    assert!(!out.status.success(), "expected stop to fail against stuck daemon");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("daemon did not stop"), "stderr: {stderr}");

    done.store(true, Ordering::Relaxed);
    handle.join().unwrap();
    fs::remove_dir_all(&test_dir).unwrap();
}

#[test]
fn daemon_v2_acks_stop_and_exits_on_future_protocol() {
    let test_dir = Path::new("/tmp").join(format!("sl-future-proto-{}", std::process::id()));
    let _ = fs::remove_dir_all(&test_dir);
    let run_dir = test_dir.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let socket = run_dir.join("daemon.sock");
    let bin = Path::new(env!("CARGO_BIN_EXE_statusline"));

    let start_daemon = || {
        let mut child = Command::new(bin)
            .arg("--host=agy")
            .env("HOME", &test_dir)
            .env("JFLAB_STATUSLINE_DIR", &run_dir)
            .env("JFLAB_STATUSLINE_IDLE_SECS", "10")
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(br#"{"model":{"display_name":"Gemini Test"}}"#).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert!(socket.exists());
    };

    start_daemon();
    let mut stream = UnixStream::connect(&socket).unwrap();
    stream.write_all(b"statusline/3 0.9.0+1 stop\n").unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    assert_eq!(reply, b"ok");
    assert!(wait_until(Duration::from_secs(1), || !socket.exists()), "socket remained after future stop");

    start_daemon();
    let mut stream = UnixStream::connect(&socket).unwrap();
    stream.write_all(b"statusline/3 0.9.0+1 render\n{}").unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    assert!(reply.is_empty());
    assert!(wait_until(Duration::from_secs(1), || !socket.exists()), "socket remained after future render");

    fs::remove_dir_all(&test_dir).unwrap();
}

#[test]
fn wrappers_update_binary_before_install_with_offline_fallback() {
    let test_dir = Path::new("/tmp").join(format!("sl-wrap-install-{}", std::process::id()));
    let _ = fs::remove_dir_all(&test_dir);
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let real_bin = Path::new(env!("CARGO_BIN_EXE_statusline"));

    for (host, rel_wrapper, settings_rel) in [
        ("agy", "integrations/agy/bin/statusline", ".gemini/antigravity-cli/settings.json"),
        ("claude", "integrations/claude-code/bin/statusline", ".claude/settings.json"),
    ] {
        let case_dir = test_dir.join(host);
        let home = case_dir.join("home");
        let mock_dir = case_dir.join("plugin-bin");
        let installed = home.join(".jflab-ai/statusline/bin/statusline");
        let marker = case_dir.join("update.marker");
        let mode_file = case_dir.join("installer.mode");
        let wrapper = mock_dir.join("statusline");
        let installer = mock_dir.join("statusline-install");
        let settings = home.join(settings_rel);

        fs::create_dir_all(&mock_dir).unwrap();
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        symlink(repo.join(rel_wrapper), &wrapper).unwrap();

        let installer_script = format!(
            "#!/bin/sh\nset -eu\nmode=$(cat '{mode}')\nif [ \"$mode\" = fail ]; then\n  exit 1\nfi\n[ \"${{1:-}}\" = --update ]\ntouch '{marker}'\nmkdir -p \"$(dirname '{installed}')\"\ncp '{real_bin}' '{installed}.tmp'\nchmod 0755 '{installed}.tmp'\nmv -f '{installed}.tmp' '{installed}'\n",
            mode = mode_file.display(),
            marker = marker.display(),
            installed = installed.display(),
            real_bin = real_bin.display(),
        );
        let installer_tmp = mock_dir.join("statusline-install.tmp");
        fs::write(&installer_tmp, installer_script).unwrap();
        fs::set_permissions(&installer_tmp, fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(&installer_tmp, &installer).unwrap();

        // 1. Successful update before install (works with explicit `--host <host>` or implicit host).
        fs::write(&mode_file, "ok").unwrap();
        let args: Vec<&str> = if host == "agy" { vec!["install", "--host", "agy"] } else { vec!["install"] };
        let out = Command::new(&wrapper)
            .args(&args)
            .env("HOME", &home)
            .env_remove("JFLAB_STATUSLINE_BIN")
            .output()
            .unwrap();
        assert!(out.status.success(), "{host} install failed: {}", String::from_utf8_lossy(&out.stderr));
        assert!(marker.exists(), "{host}: statusline-install --update was not called");
        let parsed: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        let cmd = parsed["statusLine"]["command"].as_str().unwrap();
        assert!(cmd.ends_with(&format!(" --host={host}")), "{host}: unexpected command {cmd:?}");

        // 2. Update fails when binary already exists -> warning on stderr and install still succeeds.
        fs::write(&mode_file, "fail").unwrap();
        fs::remove_file(&settings).unwrap();
        let out_offline = Command::new(&wrapper)
            .arg("install")
            .env("HOME", &home)
            .env_remove("JFLAB_STATUSLINE_BIN")
            .output()
            .unwrap();
        assert!(out_offline.status.success(), "{host} offline install failed: {}", String::from_utf8_lossy(&out_offline.stderr));
        let stderr = String::from_utf8_lossy(&out_offline.stderr);
        assert!(stderr.contains("warning:"), "{host} stderr missing warning: {stderr}");
        assert!(settings.exists(), "{host}: settings.json was not written");

        // 3. Update fails when binary does not exist -> non-zero exit.
        fs::remove_file(&installed).unwrap();
        let out_missing = Command::new(&wrapper)
            .arg("install")
            .env("HOME", &home)
            .env_remove("JFLAB_STATUSLINE_BIN")
            .output()
            .unwrap();
        assert!(!out_missing.status.success(), "{host}: expected failure when update fails without existing binary");
    }

    fs::remove_dir_all(&test_dir).unwrap();
}
