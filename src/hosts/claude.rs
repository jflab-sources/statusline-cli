use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::cli::{fail, install_settings, uninstall_settings};
use crate::discovery::Collector;
use crate::hosts::{HostAdapter, HostEnv, PluginSource, insert_env_if_present};
use crate::paths;

const DEFAULT_REFRESH: u64 = 2;
const PREV_KEY: &str = "previousStatusLine";

pub struct ClaudeHost;
pub static CLAUDE: ClaudeHost = ClaudeHost;

pub(crate) fn claude_dir(env: &HostEnv) -> PathBuf {
    if let Some(dir) = env.get("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    paths::home().join(".claude")
}

impl HostAdapter for ClaudeHost {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn collect_env(&self) -> HostEnv {
        let mut env = HostEnv::new();
        insert_env_if_present(&mut env, "CLAUDE_CONFIG_DIR");
        insert_env_if_present(&mut env, "CLAUDE_PLUGIN_ROOT");
        insert_env_if_present(&mut env, "PLUGIN_ROOT");
        if let Some(root) = env.get("CLAUDE_PLUGIN_ROOT").cloned() {
            env.entry("PLUGIN_ROOT".to_owned()).or_insert(root);
        }
        env
    }

    fn discover_plugins(&self, c: &mut Collector, env: &HostEnv, project: Option<&Path>) -> Vec<PluginSource> {
        let claude = claude_dir(env);
        let mut settings = vec![claude.join("settings.json")];
        if let Some(p) = project {
            settings.push(p.join(".claude/settings.json"));
            settings.push(p.join(".claude/settings.local.json"));
        }
        let mut enabled = Map::new();
        for file in settings {
            if let Some(Value::Object(e)) = c.read_json(&file).and_then(|s| s.get("enabledPlugins").cloned()) {
                enabled.extend(e);
            }
        }

        let mut roots = Vec::new();
        let installed = c.read_json(&claude.join("plugins/installed_plugins.json")).unwrap_or(Value::Null);
        if let Some(plugins) = installed.get("plugins").and_then(Value::as_object) {
            for (key, entries) in plugins {
                if enabled.get(key) != Some(&Value::Bool(true)) {
                    continue;
                }
                let Some(entries) = entries.as_array() else { continue };
                let for_project = project.and_then(|p| {
                    entries.iter().find(|e| e.get("projectPath").and_then(Value::as_str) == Some(&*p.to_string_lossy()))
                });
                let entry = for_project.or_else(|| entries.iter().find(|e| e.get("scope").and_then(Value::as_str) == Some("user")));
                if let Some(path) = entry.and_then(|e| e.get("installPath")).and_then(Value::as_str) {
                    let name = key.split('@').next().unwrap_or(key);
                    let version = entry.and_then(|e| e.get("version")).and_then(Value::as_str).unwrap_or("?");
                    roots.push(PluginSource {
                        name: name.to_owned(),
                        root: PathBuf::from(path),
                        origin: format!("plugin {key} {version}"),
                        root_aliases: vec!["CLAUDE_PLUGIN_ROOT".to_owned()],
                    });
                }
            }
        }
        roots
    }

    fn project_segment_dirs(&self, project: &Path) -> Vec<PathBuf> {
        vec![project.join(".claude/statusline/segments")]
    }

    fn plugin_manifest_paths(&self) -> &'static [&'static str] {
        &[".claude-plugin/plugin.json"]
    }

    fn install(&self, args: &[String]) -> i32 {
        let mut refresh: Option<u64> = None;
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if a == "--refresh" {
                match it.next().and_then(|n| n.parse().ok()) {
                    Some(n) => refresh = Some(n),
                    None => return fail("--refresh requires a non-negative integer in seconds (0 disables polling)"),
                }
            } else if let Some(val) = a.strip_prefix("--refresh=") {
                match val.parse().ok() {
                    Some(n) => refresh = Some(n),
                    None => return fail("--refresh requires a non-negative integer in seconds (0 disables polling)"),
                }
            } else {
                return fail(format!("install: unknown argument '{a}'"));
            }
        }
        let target_dir = claude_dir(&self.collect_env());
        install_settings(&target_dir, PREV_KEY, self.id(), |command, _existing| {
            let refresh = refresh.unwrap_or(DEFAULT_REFRESH);
            let mut line = json!({ "type": "command", "command": command });
            if refresh > 0 {
                line["refreshInterval"] = json!(refresh);
            }
            let note = if refresh > 0 { format!(" (refresh every {refresh}s)") } else { String::new() };
            (line, note)
        })
    }

    fn uninstall(&self) -> i32 {
        let target_dir = claude_dir(&self.collect_env());
        uninstall_settings(&target_dir, PREV_KEY)
    }
}
