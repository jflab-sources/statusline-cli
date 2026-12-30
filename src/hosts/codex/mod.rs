pub mod agents;
pub mod ui;

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use semver::Version;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::cli::fail;
use crate::discovery::Collector;
use crate::hosts::{AgentProviderProgram, HostAdapter, HostEnv, PluginSource, RenderOptions, insert_env_if_present};
use crate::paths;
use crate::protocol::RenderRequest;

const URI: &str = "ui://jflab-statusline/footer";
const TITLE: &str = "JFLab Statusline";
const TOOL: &str = "statusline";
const STATE: &str = "com.openai/codex-statusline-state";
const BUNDLED_OVERRIDES: &str = include_str!("../../../segments/codex.json");

pub struct CodexHost;
pub static CODEX: CodexHost = CodexHost;

pub(crate) fn codex_home(env: &HostEnv) -> PathBuf {
    if let Some(dir) = env.get("CODEX_HOME") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("CODEX_HOME") {
        return PathBuf::from(dir);
    }
    paths::home().join(".codex")
}

#[derive(Deserialize)]
struct CodexConfig {
    #[serde(default)]
    plugins: HashMap<String, CodexPlugin>,
}

#[derive(Deserialize)]
struct CodexPlugin {
    enabled: Option<bool>,
}

fn cache_component(name: &str, version: bool) -> bool {
    !matches!(name, "" | "." | "..") && name.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') || (version && byte == b'+')
    })
}

fn active_version(root: &Path) -> Option<String> {
    // Codex CLI prioritizes `local`, then the highest semver/lexicographic version in cache.
    let mut versions: Vec<_> = fs::read_dir(root).ok()?.filter_map(|entry| {
        let entry = entry.ok()?;
        entry.file_type().ok().filter(fs::FileType::is_dir)?;
        entry.file_name().into_string().ok()
    }).filter(|name| cache_component(name, true)).collect();
    if versions.iter().any(|version| version == "local") {
        return Some("local".into());
    }
    versions.sort_unstable_by(|left, right| match (Version::parse(left), Version::parse(right)) {
        (Ok(left), Ok(right)) => left.cmp(&right),
        _ => left.cmp(right),
    });
    versions.pop()
}

fn permissions(value: &Value) -> Value {
    let name = value["display_name"].as_str().unwrap_or("").trim();
    let (kind, icon) = match value["type"].as_str() {
        Some("disabled") => ("full", "\u{f09c}"),
        Some("external") => ("external", "\u{f023}"),
        Some("managed") if name.eq_ignore_ascii_case("read only") || name.eq_ignore_ascii_case("read-only") => ("read", "\u{f023}"),
        Some("managed") => ("managed", "\u{f023}"),
        _ => return json!({"kind":"unknown", "label":"Permissions ?"}),
    };
    let label = if name.is_empty() { "Permissions ?" } else { name };
    json!({"kind":kind, "label":format!("{icon} {label}")})
}

fn codex_cache(state: &Value) -> Option<Value> {
    let total = state.pointer("/thread/usage/total")?;
    let inputs = total["total_input_tokens"].as_u64().filter(|&n| n > 0)?;
    let read = total["cache_read_input_tokens"].as_u64()?;
    let ratio = (1000.0 * read as f64 / inputs as f64).round() / 10.0;
    let mut data = json!({"ratio": ratio, "thread_ratio": ratio});
    if read > 0 {
        data["read"] = json!(read);
    }
    if let Some(write) = total["cache_write_input_tokens"].as_u64().filter(|&n| n > 0) {
        data["write"] = json!(write);
    }
    Some(data)
}

fn session(state: &Value) -> Value {
    let thread = &state["thread"];
    let cwd = &thread["workspace"]["cwd"];
    let context = &thread["usage"]["context"];
    let used = &context["used_tokens"];
    let size = &context["context_window_size"];
    let percent = context["used_percentage"].as_f64().or_else(|| {
        let size = size.as_f64()?;
        (size > 0.0).then_some(100.0 * used.as_f64()? / size)
    });
    let mut limits = json!({});
    if let Some(groups) = state["account"]["rate_limits"].as_array() {
        let group = groups.iter().find(|g| g["limit_id"] == "codex")
            .or_else(|| if let [only] = groups.as_slice() { Some(only) } else { None });
        if let Some(group) = group {
            for window in [&group["primary_limit"], &group["secondary_limit"]] {
                let key = match window["window_minutes"].as_u64() {
                    Some(300) => "five_hour",
                    Some(10080) => "seven_day",
                    _ => continue,
                };
                limits[key] = json!({"used_percentage": window["used_percent"], "resets_at": window["resets_at"]});
            }
        }
    }
    let mut out = json!({
        "permissions": permissions(&thread["permissions"]),
        "codex": state, "session_id": thread["id"], "model": thread["model"], "cwd": cwd,
        "workspace": {"current_dir": cwd, "project_dir": cwd},
        "context_window": {
            "context_window_size": size,
            "used_tokens": used,
            "total_input_tokens": thread["usage"]["total"]["total_input_tokens"],
            "used_percentage": percent,
            "usage_unknown": percent.is_none(),
        },
        "rate_limits": limits,
    });
    if let Some(cache) = codex_cache(state) {
        out["cache"] = cache;
    }
    out
}

type RpcError = (i32, &'static str);

fn respond(host: &CodexHost, env: &HostEnv, method: &str, params: &Value) -> Result<Value, RpcError> {
    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}, "resources": {}},
            "serverInfo": {"name": "jflab-statusline", "version": crate::VERSION},
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": [{
            "name": TOOL,
            "title": TITLE,
            "description": "Show the status line for the displayed Codex thread.",
            "inputSchema": {"type": "object", "properties": {}},
            "_meta": {"openai/ui": {"entrypoints": [{"type": "statusline", "resourceUri": URI}]}},
        }]}),
        "tools/call" if params["name"] == TOOL => json!({"content": [{"type": "text", "text": URI}]}),
        "tools/call" => return Err((-32602, "Unknown tool")),
        "resources/templates/list" => json!({"resourceTemplates": []}),
        "resources/list" => json!({"resources": [{"uri": URI, "name": "footer", "mimeType": "application/json"}]}),
        "resources/read" => {
            if params["uri"] != URI {
                return Err((-32002, "Resource not found"));
            }
            let state = &params["_meta"][STATE];
            let tree = if state["thread"].is_object() {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
                let color = std::env::var_os("NO_COLOR").is_none();
                let input = host.normalize_input(state.clone(), env, now);
                let req = RenderRequest {
                    host: host.id().to_owned(),
                    input,
                    color,
                    env: env.clone(),
                };
                match crate::client::render_via_daemon(&req) {
                    Some(resp) => {
                        let lines = crate::agents::lines(resp.agents, (now * 1000.0) as i64, color);
                        ui::footer(resp.parts.into_iter(), &resp.separator, &lines)
                    }
                    None => Value::Null,
                }
            } else {
                Value::Null
            };
            json!({"contents": [{"uri": URI, "mimeType": "application/json", "text": tree.to_string()}]})
        }
        _ => return Err((-32601, "Method not found")),
    };
    Ok(result)
}

fn reply(host: &CodexHost, env: &HostEnv, line: &str) -> Option<Value> {
    let mut id = Value::Null;
    let result = match serde_json::from_str::<Value>(line) {
        Err(_) => Err((-32700, "Parse error")),
        Ok(msg) => match (msg["jsonrpc"].as_str(), msg["method"].as_str()) {
            (Some("2.0"), Some(method)) => {
                id = msg.get("id")?.clone(); // notifications do not include an id
                respond(host, env, method, &msg["params"])
            }
            _ => Err((-32600, "Invalid Request")),
        },
    };
    Some(match result {
        Ok(value) => json!({"jsonrpc":"2.0", "id":id, "result":value}),
        Err((code, message)) => json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message}}),
    })
}

impl HostAdapter for CodexHost {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn normalize_input(&self, raw: Value, _env: &HostEnv, _now: f64) -> Value {
        session(&raw)
    }

    fn render_options(&self) -> RenderOptions {
        RenderOptions {
            skip_fixed_width_padding: true,
            skip_blocking_first_wait: true,
            require_session_cwd: true,
            collect_agents: true,
            bundled_overrides: Some(BUNDLED_OVERRIDES),
        }
    }

    fn plugin_manifest_paths(&self) -> &'static [&'static str] {
        &[".codex-plugin/plugin.json"]
    }

    fn dispatch_subcommand(&self, cmd: &str, args: &[String]) -> Option<i32> {
        if cmd == "codex-agents" && args.is_empty() {
            Some(agents::watch())
        } else {
            None
        }
    }

    fn collect_env(&self) -> HostEnv {
        let mut env = HostEnv::new();
        insert_env_if_present(&mut env, "CODEX_HOME");
        insert_env_if_present(&mut env, "CODEX_SQLITE_HOME");
        insert_env_if_present(&mut env, "PLUGIN_ROOT");
        env
    }

    fn discover_plugins(&self, c: &mut Collector, env: &HostEnv, _project: Option<&Path>) -> Vec<PluginSource> {
        let home = codex_home(env);
        let config_path = home.join("config.toml");
        c.watch(config_path.clone());
        let Ok(source) = fs::read_to_string(&config_path) else { return Vec::new() };
        let Ok(config) = toml::from_str::<CodexConfig>(&source) else {
            c.push_error(format!("{}: failed to parse Codex plugin configuration", config_path.display()));
            return Vec::new();
        };
        let default_enabled = config.plugins.get("_default").and_then(|plugin| plugin.enabled).unwrap_or(true);
        let cache = home.join("plugins/cache");
        let mut roots = Vec::new();
        for (id, plugin) in config.plugins {
            let Some((name, marketplace)) = id.split_once('@') else { continue };
            if !plugin.enabled.unwrap_or(default_enabled) || !cache_component(name, false) || !cache_component(marketplace, false) {
                continue;
            }
            let root = cache.join(marketplace).join(name);
            c.watch(root.clone());
            if let Some(version) = active_version(&root) {
                roots.push(PluginSource {
                    name: name.to_owned(),
                    root: root.join(&version),
                    origin: format!("plugin {id} {version}"),
                    root_aliases: Vec::new(),
                });
            }
        }
        roots
    }

    fn builtin_agent_provider(&self, name: &str) -> Option<Result<(AgentProviderProgram, Vec<(String, String)>), String>> {
        if name != "codex" {
            return None;
        }
        Some(std::env::current_exe().map_err(|e| e.to_string()).map(|exe| {
            (
                AgentProviderProgram::Direct { exe, args: vec!["codex-agents".to_owned()] },
                Vec::new(),
            )
        }))
    }

    fn install(&self, _args: &[String]) -> i32 {
        fail("install: Codex CLI connects statusline as an MCP provider via the Codex plugin (not through settings.json)")
    }

    fn uninstall(&self) -> i32 {
        fail("uninstall: Codex CLI disables statusline in Codex settings (/statusline) or by removing the plugin")
    }

    fn run_mcp(&self) -> Result<i32, String> {
        let env = self.collect_env();
        let mut stdout = io::stdout().lock();
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { return Ok(1) };
            if let Some(response) = reply(self, &env, &line)
                && (writeln!(stdout, "{response}").is_err() || stdout.flush().is_err())
            {
                return Ok(1);
            }
        }
        Ok(0)
    }
}
