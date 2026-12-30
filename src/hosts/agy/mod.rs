pub mod quota;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::cli::{command_matches_exe, fail, install_settings, own_exe, uninstall_settings};
use crate::discovery::{Collector, expand_home};
use crate::hosts::{HostAdapter, HostEnv, PluginSource, RenderOptions, insert_env_if_present};
use crate::paths;

const PREV_KEY: &str = "previousAgyStatusLine";
const PROJECT_DIRS: &[&str] = &["_agent", "_agents", ".agent", ".agents"];
const BUNDLED_OVERRIDES: &str = include_str!("../../../segments/agy.json");

pub struct AgyHost;
pub static AGY: AgyHost = AgyHost;

pub(crate) fn config_dir(env: &HostEnv) -> PathBuf {
    if let Some(dir) = env.get("ANTIGRAVITY_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("ANTIGRAVITY_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    paths::home().join(".gemini/config")
}

pub(crate) fn cli_dir(env: &HostEnv) -> PathBuf {
    if let Some(dir) = env.get("ANTIGRAVITY_CLI_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("ANTIGRAVITY_CLI_DIR") {
        return PathBuf::from(dir);
    }
    paths::home().join(".gemini/antigravity-cli")
}

fn plugin_manifest(c: &mut Collector, dir: &Path) -> Option<Value> {
    c.read_json(&dir.join("plugin.json"))
        .or_else(|| c.read_json(&dir.join(".antigravity-plugin/plugin.json")))
        .or_else(|| c.read_json(&dir.join(".gemini-plugin/plugin.json")))
}

fn read_enabled(c: &mut Collector, path: &Path, enabled: &mut HashMap<String, bool>) {
    let Some(plugins) = c.read_json(path).and_then(|v| v.get("plugins").cloned()) else { return };
    let Some(map) = plugins.as_object() else { return };
    for (dir_name, cfg) in map {
        if let Some(flag) = cfg.get("enabled").and_then(Value::as_bool) {
            enabled.insert(dir_name.clone(), flag);
        }
    }
}

fn resolve_path(raw: &str, base: &Path) -> PathBuf {
    let expanded = expand_home(raw);
    if expanded.is_absolute() { expanded } else { base.join(expanded) }
}

fn string_list(obj: &Map<String, Value>, field: &str) -> Option<Vec<String>> {
    let arr = obj.get(field)?.as_array()?;
    Some(arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
}

fn intersect_include(parent: Option<&[String]>, child: Option<Vec<String>>) -> Option<Vec<String>> {
    match (parent, child) {
        (None, child) => child,
        (Some(p), None) => Some(p.to_vec()),
        (Some(p), Some(c)) => Some(c.into_iter().filter(|x| p.contains(x)).collect()),
    }
}

fn matches_filters(name: &str, include_only: Option<&[String]>, exclude: &[String]) -> bool {
    let included = include_only.is_none_or(|list| list.iter().any(|p| p == name));
    let excluded = exclude.iter().any(|p| p == name);
    included && !excluded
}

fn scan_plugins_dir(
    c: &mut Collector,
    dir: &Path,
    enabled_overrides: &HashMap<String, bool>,
    include_only: Option<&[String]>,
    exclude: &[String],
    roots: &mut Vec<PluginSource>,
) {
    c.watch(dir.to_owned());
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .filter_map(|e| {
            let entry = e.ok()?;
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let dir_name = entry.file_name().into_string().ok()?;
            Some((dir_name, path))
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));

    for (dir_name, path) in dirs {
        if !matches_filters(&dir_name, include_only, exclude) {
            continue;
        }
        let Some(manifest) = plugin_manifest(c, &path) else { continue };
        let is_enabled = enabled_overrides
            .get(&dir_name)
            .copied()
            .unwrap_or_else(|| manifest.get("disabled") != Some(&Value::Bool(true)));
        if !is_enabled {
            continue;
        }
        let name = manifest
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&dir_name)
            .to_owned();
        let version = manifest.get("version").and_then(Value::as_str).unwrap_or("?");
        let origin = format!("plugin {name} {version}");
        roots.retain(|p| p.name != name);
        roots.push(PluginSource { name, root: path, origin, root_aliases: Vec::new() });
    }
}

fn load_plugins_json(
    c: &mut Collector,
    manifest_path: &Path,
    base: &Path,
    enabled_overrides: &HashMap<String, bool>,
    parent_include: Option<&[String]>,
    parent_exclude: &[String],
    visited: &mut HashSet<PathBuf>,
    roots: &mut Vec<PluginSource>,
) {
    let key = fs::canonicalize(manifest_path).unwrap_or_else(|_| manifest_path.to_owned());
    if !visited.insert(key) {
        return;
    }
    let Some(Value::Object(obj)) = c.read_json(manifest_path) else { return };

    if let Some(inherits) = obj.get("inherits").and_then(Value::as_array) {
        for item in inherits {
            let Some(item) = item.as_object() else { continue };
            let Some(raw) = item.get("path").and_then(Value::as_str) else { continue };
            let child_path = resolve_path(raw, base);
            let child_base = child_path.parent().unwrap_or(base);
            let merged_include = intersect_include(parent_include, string_list(item, "include_only"));
            let mut merged_exclude = parent_exclude.to_vec();
            if let Some(ex) = string_list(item, "exclude") {
                merged_exclude.extend(ex);
            }
            load_plugins_json(
                c,
                &child_path,
                child_base,
                enabled_overrides,
                merged_include.as_deref(),
                &merged_exclude,
                visited,
                roots,
            );
        }
    }

    if let Some(entries) = obj.get("entries").and_then(Value::as_array) {
        for item in entries {
            let Some(item) = item.as_object() else { continue };
            let Some(raw) = item.get("path").and_then(Value::as_str) else { continue };
            let dir = resolve_path(raw, base);
            let merged_include = intersect_include(parent_include, string_list(item, "include_only"));
            let mut merged_exclude = parent_exclude.to_vec();
            if let Some(ex) = string_list(item, "exclude") {
                merged_exclude.extend(ex);
            }
            scan_plugins_dir(c, &dir, enabled_overrides, merged_include.as_deref(), &merged_exclude, roots);
        }
    }
}

fn permissions(raw: &Value) -> Value {
    let mode = raw
        .get("cycle_mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let sandbox = raw.pointer("/sandbox/enabled").and_then(Value::as_bool);
    let icon = match sandbox {
        Some(true) => Some("\u{f023}"),
        Some(false) => Some("\u{f09c}"),
        None => None,
    };
    let (kind, text) = match mode {
        None => ("default", "default"),
        Some(m) if m.eq_ignore_ascii_case("default") => ("default", "default"),
        Some(m) if m.eq_ignore_ascii_case("plan") => ("plan", "plan"),
        Some(m) if m.eq_ignore_ascii_case("accept-edits") => ("accept-edits", "accept-edits"),
        Some(m) if m.eq_ignore_ascii_case("auto") && sandbox == Some(false) => ("auto-unsafe", "auto"),
        Some(m) if m.eq_ignore_ascii_case("auto") => ("auto", "auto"),
        Some(other) => ("unknown", other),
    };
    let label = match icon {
        Some(icon) => format!("{icon} {text}"),
        None => text.to_owned(),
    };
    json!({ "kind": kind, "label": label })
}

impl HostAdapter for AgyHost {
    fn id(&self) -> &'static str {
        "agy"
    }

    fn normalize_input(&self, raw: Value, env: &HostEnv, now: f64) -> Value {
        let mut out = quota::normalize(&raw, env, now).unwrap_or(raw);
        if out.is_object() {
            let perms = permissions(&out);
            if let Some(obj) = out.as_object_mut() {
                obj.insert("permissions".to_owned(), perms);
            }
        }
        out
    }

    fn render_options(&self) -> RenderOptions {
        RenderOptions {
            bundled_overrides: Some(BUNDLED_OVERRIDES),
            ..RenderOptions::default()
        }
    }

    fn plugin_manifest_paths(&self) -> &'static [&'static str] {
        &[".antigravity-plugin/plugin.json", ".gemini-plugin/plugin.json"]
    }

    fn collect_env(&self) -> HostEnv {
        let mut env = HostEnv::new();
        insert_env_if_present(&mut env, "ANTIGRAVITY_CONFIG_DIR");
        insert_env_if_present(&mut env, "ANTIGRAVITY_CLI_DIR");
        insert_env_if_present(&mut env, "PLUGIN_ROOT");
        env
    }

    fn discover_plugins(&self, c: &mut Collector, env: &HostEnv, project: Option<&Path>) -> Vec<PluginSource> {
        let cfg_dir = config_dir(env);
        let mut enabled_overrides = HashMap::new();
        read_enabled(c, &cfg_dir.join("config.json"), &mut enabled_overrides);
        if let Some(p) = project {
            for dot in PROJECT_DIRS {
                read_enabled(c, &p.join(dot).join("config.json"), &mut enabled_overrides);
            }
        }

        let mut roots = Vec::new();
        let mut visited = HashSet::new();

        // Precedence (lowest to highest, higher overrides by plugin name):
        // 1. global plugins.json -> 2. global plugins/ -> 3. project plugins.json -> 4. project plugins/.
        load_plugins_json(c, &cfg_dir.join("plugins.json"), &cfg_dir, &enabled_overrides, None, &[], &mut visited, &mut roots);
        scan_plugins_dir(c, &cfg_dir.join("plugins"), &enabled_overrides, None, &[], &mut roots);

        if let Some(p) = project {
            for dot in PROJECT_DIRS {
                load_plugins_json(c, &p.join(dot).join("plugins.json"), p, &enabled_overrides, None, &[], &mut visited, &mut roots);
            }
            for dot in PROJECT_DIRS {
                scan_plugins_dir(c, &p.join(dot).join("plugins"), &enabled_overrides, None, &[], &mut roots);
            }
        }
        roots
    }

    fn project_segment_dirs(&self, project: &Path) -> Vec<PathBuf> {
        PROJECT_DIRS.iter().map(|dot| project.join(dot).join("statusline/segments")).collect()
    }

    fn install(&self, args: &[String]) -> i32 {
        for a in args {
            if a == "--refresh" || a.starts_with("--refresh=") {
                return fail("--refresh is only supported for --host=claude (Antigravity CLI controls its own refresh interval)");
            }
            return fail(format!("install: unknown argument '{a}'"));
        }
        let target_dir = cli_dir(&self.collect_env());
        let exe = match own_exe() {
            Ok(e) => e,
            Err(e) => return fail(e),
        };
        install_settings(&target_dir, PREV_KEY, self.id(), |command, existing| {
            let mut line = json!({ "type": "command", "command": command, "enabled": true });
            if let Some(existing) = existing
                && existing.get("command").and_then(Value::as_str).is_some_and(|c| command_matches_exe(c, &exe))
            {
                for field in ["padding", "stack_with_default"] {
                    if let Some(val) = existing.get(field) {
                        line[field] = val.clone();
                    }
                }
            }
            (line, String::new())
        })
    }

    fn uninstall(&self) -> i32 {
        let target_dir = cli_dir(&self.collect_env());
        uninstall_settings(&target_dir, PREV_KEY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{Registry, collect};
    use crate::hosts::claude::CLAUDE;
    use crate::segments::Line;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("statusline-agy-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn permissions_normalization_cases() {
        let env = HostEnv::new();
        let cases = [
            (json!({ "sandbox": { "enabled": true } }), "default", "\u{f023} default"),
            (json!({ "sandbox": { "enabled": false } }), "default", "\u{f09c} default"),
            (json!({}), "default", "default"),
            (json!({ "cycle_mode": "   ", "sandbox": { "enabled": true } }), "default", "\u{f023} default"),
            (json!({ "cycle_mode": "DEFAULT" }), "default", "default"),
            (json!({ "cycle_mode": "plan", "sandbox": { "enabled": true } }), "plan", "\u{f023} plan"),
            (json!({ "cycle_mode": "accept-edits", "sandbox": { "enabled": true } }), "accept-edits", "\u{f023} accept-edits"),
            (json!({ "cycle_mode": "auto", "sandbox": { "enabled": true } }), "auto", "\u{f023} auto"),
            (json!({ "cycle_mode": "auto" }), "auto", "auto"),
            (json!({ "cycle_mode": "auto", "sandbox": { "enabled": false } }), "auto-unsafe", "\u{f09c} auto"),
            (json!({ "cycle_mode": "turbo", "sandbox": { "enabled": false } }), "unknown", "\u{f09c} turbo"),
        ];
        for (raw, expected_kind, expected_label) in cases {
            let normalized = AGY.normalize_input(raw.clone(), &env, 0.0);
            assert_eq!(normalized["permissions"]["kind"], expected_kind, "raw={raw}");
            assert_eq!(normalized["permissions"]["label"], expected_label, "raw={raw}");
        }

        assert_eq!(AGY.normalize_input(Value::Null, &env, 0.0), Value::Null);
    }

    #[test]
    fn permissions_discovery_order_and_colors() {
        let dir = temp_dir("permissions-render");
        let statusline_dir = dir.join("statusline");
        let agy_cfg = dir.join("agy-cfg");
        fs::create_dir_all(&statusline_dir).unwrap();
        fs::create_dir_all(&agy_cfg).unwrap();
        let env = HostEnv::from([("ANTIGRAVITY_CONFIG_DIR".into(), agy_cfg.display().to_string())]);

        let agy_line = Registry::new(&AGY, statusline_dir.clone(), env.clone()).line(None);
        let agy_keys: Vec<_> = agy_line.keys().collect();
        assert_eq!(
            agy_keys,
            [
                "bundled/branch",
                "bundled/model",
                "bundled/effort",
                "bundled/permissions",
                "bundled/context",
                "bundled/cache",
                "bundled/limits",
            ]
        );

        let claude_collected = collect(&CLAUDE, &statusline_dir, &HostEnv::new(), None);
        assert!(!claude_collected.defs.iter().any(|d| d.key == "bundled/permissions"));

        let perm_line = Line::new(vec![agy_line.segments_by_key("bundled/permissions")], " | ".into());
        let render_colored = |raw: Value| {
            let root = AGY.normalize_input(raw, &env, 0.0);
            perm_line.render(&root, 0.0, true)
        };

        assert_eq!(
            render_colored(json!({ "cycle_mode": "plan", "sandbox": { "enabled": true } })),
            "\x1b[32m\u{f023} plan\x1b[0m"
        );
        assert_eq!(
            render_colored(json!({ "sandbox": { "enabled": true } })),
            "\x1b[36m\u{f023} default\x1b[0m"
        );
        assert_eq!(
            render_colored(json!({ "cycle_mode": "accept-edits", "sandbox": { "enabled": true } })),
            "\x1b[33m\u{f023} accept-edits\x1b[0m"
        );
        assert_eq!(
            render_colored(json!({ "cycle_mode": "auto", "sandbox": { "enabled": true } })),
            "\x1b[35m\u{f023} auto\x1b[0m"
        );
        assert_eq!(
            render_colored(json!({ "cycle_mode": "auto" })),
            "\x1b[35mauto\x1b[0m"
        );
        assert_eq!(
            render_colored(json!({ "cycle_mode": "auto", "sandbox": { "enabled": false } })),
            "\x1b[1;97;41m\u{f09c} auto\x1b[0m"
        );
        assert_eq!(
            render_colored(json!({ "cycle_mode": "turbo", "sandbox": { "enabled": false } })),
            "\x1b[2m\u{f09c} turbo\x1b[0m"
        );

        let full_raw = json!({
            "model": { "display_name": "Gemini 4 Neon", "effort": "high" },
            "cycle_mode": "accept-edits",
            "sandbox": { "enabled": true },
            "context_window": {
                "total_input_tokens": 88244,
                "context_window_size": 1048576,
                "used_percentage": 14.24
            }
        });
        let full_norm = AGY.normalize_input(full_raw, &env, 0.0);
        let rendered = agy_line.render(&full_norm, 0.0, false);
        assert!(
            rendered.contains("Gemini 4 Neon    | high | \u{f023} accept-edits |"),
            "rendered={rendered:?}"
        );

        fs::write(
            statusline_dir.join("config.json"),
            json!({ "disabled": ["bundled/permissions"] }).to_string(),
        )
        .unwrap();
        let disabled_line = Registry::new(&AGY, statusline_dir, env).line(None);
        assert!(!disabled_line.keys().any(|k| k == "bundled/permissions"));

        let _ = fs::remove_dir_all(&dir);
    }
}
