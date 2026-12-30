use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
#[cfg(unix)]
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn visible(tree: &Value) -> String {
    match tree {
        Value::String(text) => text.clone(),
        _ => tree["children"].as_array().into_iter().flatten().map(visible).collect::<Vec<_>>()
            .join(&match tree["props"]["gap"].as_u64() {
                Some(65535) => "\n".into(),
                gap => " ".repeat(gap.unwrap_or(0) as usize),
            }),
    }
}

#[test]
fn stdio_provider_uses_shared_daemon_and_formats_snapshot() {
    let test_dir = std::env::temp_dir().join(format!("statusline-mcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&test_dir);
    let run_dir = test_dir.join("run");
    let mut child = Command::new(env!("CARGO_BIN_EXE_statusline"))
        .args(["--mcp", "--host=codex"])
        .env_remove("NO_COLOR")
        .env_remove("CODEX_HOME")
        .env("HOME", &test_dir)
        .env("JFLAB_STATUSLINE_DIR", &run_dir)
        .env("JFLAB_STATUSLINE_IDLE_SECS", "5")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut request = |method: &str, params: Value| {
        writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":42,"method":method,"params":params})).unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], 42);
        reply
    };
    assert!(request("initialize", json!({}))["result"]["capabilities"]["resources"].is_object());
    let list = request("tools/list", json!({}));
    let entry = &list["result"]["tools"][0]["_meta"]["openai/ui"]["entrypoints"][0];
    assert_eq!(entry["type"], "statusline");
    let uri = &entry["resourceUri"];
    assert!(request("resources/read", json!({"uri":"unknown"}))["error"].is_object());
    let mut read = |state: Value| {
        let reply = request("resources/read", json!({"uri":uri, "_meta":{"com.openai/codex-statusline-state":state}}));
        let content = &reply["result"]["contents"][0];
        assert_eq!(&content["uri"], uri);
        assert_eq!(content["mimeType"], "application/json");
        serde_json::from_str::<Value>(content["text"].as_str().unwrap()).unwrap()
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let tree = read(json!({
        "thread":{"permissions":{"type":"disabled","display_name":"Full Access"},"model":{"display_name":"GPT-6.2-Astra","reasoning_level":"xhigh"}, "usage":{
            "context":{"context_window_size":200000, "used_tokens":20000},
            "total":{"total_input_tokens":120000, "cache_read_input_tokens":90000}
        }},
        "account":{"rate_limits":[
            {"limit_id":"another", "primary_limit":{"window_minutes":10080,"used_percent":99}},
            {"limit_id":"codex", "primary_limit":{"window_minutes":10080,"used_percent":33,"resets_at":now + 183630},
                                 "secondary_limit":{"window_minutes":300,"used_percent":0,"resets_at":now + 5430}}
        ]}
    }));
    // Verify Codex MCP communicated through the shared daemon socket.
    #[cfg(unix)]
    assert!(std::fs::metadata(run_dir.join("daemon.sock")).unwrap().file_type().is_socket());
    assert!(run_dir.join("daemon.lock").exists());

    let text = visible(&tree);
    for expected in ["GPT-6.2-Astra | xhigh |", "20k/200k", "Σ75%", "\u{f09c} Full Access", "5h ⣀⣀⣀⣀⣀ 1h | 7d 33% 2d"] {
        assert!(text.contains(expected), "{expected:?} missing in {text:?}");
    }
    fn has_colored_text(node: &Value, color: &str, text: &str) -> bool {
        (node["props"]["color"] == color && visible(node) == text)
            || node["children"].as_array().into_iter().flatten().any(|child| has_colored_text(child, color, text))
    }
    assert!(has_colored_text(&tree, "magenta", "xhigh"));
    fn has_weekly_background(node: &Value) -> bool {
        (node["props"]["background"] == "#1e3a64" && visible(node) == "7d 33% 2d")
            || node["children"].as_array().into_iter().flatten().any(has_weekly_background)
    }
    assert!(has_weekly_background(&tree));
    assert!(!text.contains("99%") && !text.contains("↓") && !text.contains("↻"));
    assert_eq!(visible(&read(json!({"thread":{"model":{"display_name":"Model B"}}}))).trim(), "Model B | Permissions ?");
    assert_eq!(visible(&read(json!({"thread":{"model":{"id":"model-c","reasoning_level":"low"}}}))).trim(), "model-c | low | Permissions ?");
    let weekly = read(json!({
        "thread": {}, "account": {"rate_limits": [{"limit_id": "codex",
            "secondary_limit": {"window_minutes": 10080, "used_percent": 0}}]}
    }));
    assert_eq!(visible(&weekly).trim(), "Permissions ? | 7d 0%");
    assert!(read(Value::Null).is_null());

    drop(stdin);
    assert!(child.wait().unwrap().success());

    let stop = Command::new(env!("CARGO_BIN_EXE_statusline"))
        .arg("stop")
        .env("HOME", &test_dir)
        .env("JFLAB_STATUSLINE_DIR", &run_dir)
        .output()
        .unwrap();
    assert!(stop.status.success());
    assert!(!run_dir.join("daemon.sock").exists());
    let _ = std::fs::remove_dir_all(&test_dir);
}

#[cfg(unix)]
#[test]
fn plugin_and_codex_agents_share_the_footer_and_follow_the_displayed_thread() {
    use rusqlite::Connection;
    use std::fs;
    use std::time::{Duration, Instant};

    let dir = std::env::temp_dir().join(format!("statusline-agent-providers-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let run_dir = dir.join("run");
    let codex = dir.join("codex home");
    let cache = codex.join("plugins/cache/test-market");
    let plugin = cache.join("runner/1.10.0");
    for (root, name) in [
        (plugin.clone(), "runner"),
        (cache.join("runner/1.9.0"), "runner"),
        (cache.join("disabled/1.0.0"), "disabled"),
        (cache.join("unconfigured/local"), "unconfigured"),
    ] {
        fs::create_dir_all(root.join(".codex-plugin")).unwrap();
        fs::write(root.join(".codex-plugin/plugin.json"), json!({"name":name}).to_string()).unwrap();
        fs::write(root.join("statusline.json"), json!({"id":"extra","template":"unexpected segment"}).to_string()).unwrap();
    }
    fs::write(
        codex.join("config.toml"),
        r#"
[plugins."runner@test-market"]
[plugins."disabled@test-market"]
enabled = false
"#,
    )
    .unwrap();
    let claude = dir.join("claude plugin");
    fs::create_dir_all(&claude).unwrap();
    fs::write(claude.join("statusline.json"), r#"{"id":"extra","template":"unexpected segment"}"#).unwrap();
    fs::create_dir_all(dir.join("plugins")).unwrap();
    fs::write(
        dir.join("plugins/installed_plugins.json"),
        json!({"plugins":{
            "claude-only@test-market":[{"scope":"user","installPath":claude}]
        }})
        .to_string(),
    )
    .unwrap();
    fs::write(dir.join("settings.json"), r#"{"enabledPlugins":{"claude-only@test-market":true}}"#).unwrap();
    fs::write(
        plugin.join("statusline.json"),
        json!({"segments":{"workers":{"agentProvider":{
            "stream": r#"while cat "$PLUGIN_ROOT/snapshot"; do sleep 0.05; done"#
        }}}})
        .to_string(),
    )
    .unwrap();
    let publish = |rows: Value| {
        let value = json!({"version":1, "threadId":"parent", "agents":rows});
        fs::write(plugin.join("next"), format!("{value}\n")).unwrap();
        fs::rename(plugin.join("next"), plugin.join("snapshot")).unwrap();
    };
    publish(json!([{"id":"child","subject":"plugin worker","status":"inProgress","startedAtMs":2000,
        "usedTokens":12500,"contextWindow":200000}]));

    let db = Connection::open(dir.join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads(id, name, title, agent_path, agent_nickname, model,
        reasoning_effort, rollout_path, created_at_ms);
        CREATE TABLE thread_spawn_edges(parent_thread_id, child_thread_id);
        INSERT INTO threads VALUES ('child',NULL,'native worker','/root/review',NULL,'sol','low','',1);
        INSERT INTO thread_spawn_edges VALUES ('parent','child');",
    )
    .unwrap();
    let history = Connection::open(dir.join("thread_history_1.sqlite")).unwrap();
    history
        .execute_batch(
            "CREATE TABLE thread_turns(thread_id,rollout_ordinal,status,started_at,completed_at,duration_ms);
        INSERT INTO thread_turns VALUES ('child',1,'inProgress',1,NULL,NULL);",
        )
        .unwrap();

    // Launch via the Codex plugin wrapper (injects --host=codex) with JFLAB_STATUSLINE_BIN.
    let wrapper = Path::new(env!("CARGO_MANIFEST_DIR")).join("integrations/codex/bin/statusline");
    let mut child = Command::new(&wrapper)
        .arg("--mcp")
        .env("HOME", &dir)
        .env("CLAUDE_CONFIG_DIR", &dir)
        .env("CODEX_HOME", &codex)
        .env("CODEX_SQLITE_HOME", &dir)
        .env("JFLAB_STATUSLINE_BIN", env!("CARGO_BIN_EXE_statusline"))
        .env("JFLAB_STATUSLINE_DIR", &run_dir)
        .env("JFLAB_STATUSLINE_IDLE_SECS", "5")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut read = |parent: &str| {
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"resources/read","params":{
                "uri":"ui://jflab-statusline/footer",
                "_meta":{"com.openai/codex-statusline-state":{"thread":{"id":parent}}}
            }})
        )
        .unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        visible(&serde_json::from_str(reply["result"]["contents"][0]["text"].as_str().unwrap()).unwrap())
    };
    let mut wait_for = |parent: &str, ready: &dyn Fn(&str) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let text = read(parent);
            if ready(&text) {
                break text;
            }
            assert!(Instant::now() < deadline, "{text}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let text = wait_for("parent", &|s| s.contains("agent 2: plugin worker"));
    assert!(!text.contains("unexpected segment"), "{text}");
    assert!(text.contains("review: native worker ● [sol/low]"), "{text}");
    assert!(text.contains("13k/200k"), "{text}");
    assert!(fs::metadata(run_dir.join("daemon.sock")).unwrap().file_type().is_socket());

    publish(json!([
        {"id":"earlier","name":"earlier worker","subject":"","status":"inProgress","startedAtMs":1500},
        {"id":"done","name":"developer_c_1","subject":"Review","status":"completed","startedAtMs":1750,"endedAtMs":1900},
        {"id":"active","name":"developer_a_1","subject":"","status":"inProgress","startedAtMs":2000}
    ]));
    let text = wait_for("parent", &|s| s.contains("└── 󰭆 developer_a_1 ●"));
    let rows: Vec<_> = text.lines().collect();
    assert_eq!(rows.len(), 3, "{text}");
    assert!(rows[0].contains("󰭆 3"), "{text}");
    assert!(rows[1].starts_with("├── 󰭆 earlier worker ●"), "{text}");
    assert!(rows[2].starts_with("└── 󰭆 developer_a_1 ●"), "{text}");

    let other = wait_for("other", &|_| true);
    assert!(!other.contains("worker"), "{other}");
    assert!(!other.contains("󰭆"), "{other}");
    publish(json!([]));
    wait_for("parent", &|s| s.contains("native worker") && !s.contains("plugin worker"));

    let local = cache.join("runner/local");
    fs::create_dir(&local).unwrap();
    fs::write(local.join("statusline.json"), r#"{"id":"local","template":"local runner"}"#).unwrap();
    wait_for("parent", &|s| s.contains("local runner"));
    fs::write(
        codex.join("config.toml"),
        r#"[plugins."runner@test-market"]
enabled = false
"#,
    )
    .unwrap();
    wait_for("parent", &|s| !s.contains("local runner"));
    assert!(!read("other").contains("worker"));

    drop(stdin);
    assert!(child.wait().unwrap().success());

    let stop = Command::new(env!("CARGO_BIN_EXE_statusline"))
        .arg("stop")
        .env("HOME", &dir)
        .env("JFLAB_STATUSLINE_DIR", &run_dir)
        .output()
        .unwrap();
    assert!(stop.status.success());
    assert!(!run_dir.join("daemon.sock").exists());
    fs::remove_dir_all(dir).unwrap();
}
