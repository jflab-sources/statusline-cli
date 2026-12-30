// Isolated host adapters for multi-agent support (Claude Code, Antigravity CLI, Codex CLI).
// The core daemon and segment engine depend only on this trait and never branch on host identity.

pub mod agy;
pub mod claude;
pub mod codex;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::discovery::Collector;

pub type HostEnv = BTreeMap<String, String>;

pub const HOST_NAMES: &str = "claude|agy|codex";

/// Discovered plugin root along with host-specific variable aliases (e.g. `CLAUDE_PLUGIN_ROOT`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSource {
    pub name: String,
    pub root: PathBuf,
    pub origin: String,
    pub root_aliases: Vec<String>,
}

/// Program specification for built-in agent providers (direct executable or shell command).
#[derive(Clone, Debug)]
pub enum AgentProviderProgram {
    Shell(String),
    Direct { exe: PathBuf, args: Vec<String> },
}

/// Host rendering and execution behavior flags passed to the agent-agnostic engine.
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderOptions {
    pub skip_fixed_width_padding: bool,
    pub skip_blocking_first_wait: bool,
    pub require_session_cwd: bool,
    pub collect_agents: bool,
    pub bundled_overrides: Option<&'static str>,
}

pub trait HostAdapter: Send + Sync {
    fn id(&self) -> &'static str;

    /// Transform raw host session JSON into the canonical session schema before sending to daemon.
    fn normalize_input(&self, raw: Value, env: &HostEnv, now: f64) -> Value {
        let _ = (env, now);
        raw
    }

    fn render_options(&self) -> RenderOptions {
        RenderOptions::default()
    }

    /// Capture host-relevant environment variables from the client process.
    fn collect_env(&self) -> HostEnv;

    fn discover_plugins(&self, c: &mut Collector, env: &HostEnv, project: Option<&Path>) -> Vec<PluginSource>;

    fn project_segment_dirs(&self, _project: &Path) -> Vec<PathBuf> {
        Vec::new()
    }

    fn plugin_manifest_paths(&self) -> &'static [&'static str] {
        &[]
    }

    fn dispatch_subcommand(&self, _cmd: &str, _args: &[String]) -> Option<i32> {
        None
    }

    fn builtin_agent_provider(&self, _name: &str) -> Option<Result<(AgentProviderProgram, Vec<(String, String)>), String>> {
        None
    }

    fn install(&self, args: &[String]) -> i32;

    fn uninstall(&self) -> i32;

    fn run_mcp(&self) -> Result<i32, String> {
        Err(format!("--mcp is not supported for host '{}'", self.id()))
    }
}

// Keep legacy fallback priority: agy -> codex -> claude (with active host checked first).
const ALL_HOSTS: &[&'static dyn HostAdapter] = &[&agy::AGY, &codex::CODEX, &claude::CLAUDE];

pub fn by_id(id: &str) -> Option<&'static dyn HostAdapter> {
    match id.to_ascii_lowercase().as_str() {
        "claude" => Some(&claude::CLAUDE),
        "agy" | "antigravity" => Some(&agy::AGY),
        "codex" => Some(&codex::CODEX),
        _ => None,
    }
}

pub fn plugin_manifest_paths(active: &dyn HostAdapter) -> Vec<&'static str> {
    let mut paths = vec!["plugin.json"];
    for p in active.plugin_manifest_paths() {
        if !paths.contains(p) {
            paths.push(p);
        }
    }
    for host in ALL_HOSTS {
        for p in host.plugin_manifest_paths() {
            if !paths.contains(p) {
                paths.push(p);
            }
        }
    }
    paths
}

pub fn dispatch_subcommand(cmd: &str, args: &[String]) -> Option<i32> {
    ALL_HOSTS.iter().find_map(|host| host.dispatch_subcommand(cmd, args))
}

pub(crate) fn insert_env_if_present(env: &mut HostEnv, key: &str) {
    if let Ok(val) = std::env::var(key)
        && !val.is_empty()
    {
        env.insert(key.to_owned(), val);
    }
}
