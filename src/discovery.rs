// Agent-agnostic segment discovery and mtime-cached Registry.
//
// Sources (in order):
//   0. bundled  — segments/bundled.json (+ optional host overrides), key `bundled/<name>`
//   1. plugins  — discovered via HostAdapter::discover_plugins, key `<plugin>/<id>`
//   2. pluginDirs — local plugin checkouts in config.json (override installed plugins by name)
//   3. user     — ~/.jflab-ai/statusline/segments/*.json, key `user/<id>`
//   4. project  — HostAdapter::project_segment_dirs(project)/*.json, key `project/<id>`
//   5. config   — ~/.jflab-ai/statusline/config.json: `disabled`, `separator`, `segments` overrides

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::hosts::{HostAdapter, HostEnv};
use crate::segments::{BUNDLED, DEFAULT_SEPARATOR, Line, Segment, manifest_palettes, manifest_segments};

const CHECK: Duration = Duration::from_secs(1);
/// Key prefix for built-in segments: `bundled/<name>`.
const BUNDLED_SCOPE: &str = "bundled";

/// Segment definition after collection and config overrides.
pub struct Def {
    pub key: String,
    pub value: Value,
    pub root: Option<PathBuf>,
    pub root_aliases: Vec<String>,
    pub palettes: Value,
    pub origin: String,
    pub enabled: bool,
}

impl Def {
    fn identity(&self) -> String {
        serde_json::to_string(&(&self.key, &self.value, &self.root, &self.root_aliases, &self.palettes))
            .unwrap_or_default()
    }

    pub fn palettes(&self) -> Result<crate::style::Palettes, String> {
        manifest_palettes(&serde_json::json!({ "palettes": self.palettes }))
    }

    pub fn kind(&self) -> &'static str {
        let has = |f: &str| self.value.get(f).is_some();
        match self.value.get("builtin").and_then(Value::as_str) {
            Some("git") => "git",
            Some("cache") => "cache",
            Some(_) => "builtin?",
            None if has("agentProvider") => "agentProvider",
            None if has("stream") => "stream",
            None if has("command") => "command",
            None if has("template") => "template",
            None => "?",
        }
    }

    pub fn check(&self, adapter: &dyn HostAdapter, host_env: &HostEnv) -> Result<(), String> {
        let palettes = Arc::new(self.palettes()?);
        Segment::from_json(
            &self.key,
            &self.value,
            adapter,
            self.root.as_deref(),
            &self.root_aliases,
            host_env,
            palettes,
        )
        .map(|_| ())
    }
}

pub struct Collected {
    pub defs: Vec<Def>,
    pub separator: String,
    pub watched: Vec<PathBuf>,
    pub errors: Vec<String>,
}

pub struct Collector {
    defs: Vec<Def>,
    watched: Vec<PathBuf>,
    errors: Vec<String>,
}

impl Collector {
    pub(crate) fn watch(&mut self, path: PathBuf) {
        self.watched.push(path);
    }

    pub(crate) fn push_error(&mut self, err: String) {
        self.errors.push(err);
    }

    pub(crate) fn read_json(&mut self, path: &Path) -> Option<Value> {
        self.watched.push(path.to_owned());
        let src = fs::read_to_string(path).ok()?;
        match serde_json::from_str(&src) {
            Ok(v) => Some(v),
            Err(e) => {
                self.errors.push(format!("{}: {e}", path.display()));
                None
            }
        }
    }

    fn add_manifest(
        &mut self,
        manifest: &Value,
        prefix: &str,
        default_id: Option<&str>,
        root: Option<&Path>,
        root_aliases: &[String],
        origin: &str,
    ) {
        let palettes = manifest.get("palettes").cloned().unwrap_or(Value::Null);
        for found in manifest_segments(manifest, default_id) {
            let (id, v) = match found {
                Ok(found) => found,
                Err(e) => {
                    self.errors.push(format!("{origin}: {e}"));
                    continue;
                }
            };
            self.defs.push(Def {
                key: format!("{prefix}{id}"),
                value: v.clone(),
                root: root.map(Path::to_owned),
                root_aliases: root_aliases.to_vec(),
                palettes: palettes.clone(),
                origin: origin.to_owned(),
                enabled: true,
            });
        }
    }

    fn add_dir(&mut self, dir: &Path, prefix: &str) {
        self.watched.push(dir.to_owned());
        let Ok(entries) = fs::read_dir(dir) else { return };
        let mut files: Vec<PathBuf> =
            entries.filter_map(|e| Some(e.ok()?.path())).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
        files.sort();
        for file in files {
            let Some(manifest) = self.read_json(&file) else { continue };
            let stem = file.file_stem().map(|s| s.to_string_lossy().into_owned());
            self.add_manifest(&manifest, prefix, stem.as_deref(), Some(dir), &[], &file.display().to_string());
        }
    }
}

pub(crate) fn expand_home(p: &str) -> PathBuf {
    match p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        Some(rest) => crate::paths::home().join(rest),
        None => PathBuf::from(p),
    }
}

pub fn collect(adapter: &dyn HostAdapter, statusline: &Path, env: &HostEnv, project: Option<&Path>) -> Collected {
    let mut c = Collector { defs: Vec::new(), watched: Vec::new(), errors: Vec::new() };
    let config_path = statusline.join("config.json");
    let user_segments = statusline.join("segments");
    c.watched.extend([config_path.clone(), user_segments.clone()]);
    let config = c.read_json(&config_path).unwrap_or(Value::Null);

    let mut bundled: Value = serde_json::from_str(BUNDLED).expect("segments/bundled.json");
    if let Some(raw_overrides) = adapter.render_options().bundled_overrides {
        let overrides: Value = serde_json::from_str(raw_overrides).expect("bundled overrides");
        for field in ["segments", "palettes"] {
            if let (Some(base), Some(over)) = (bundled[field].as_object_mut(), overrides[field].as_object()) {
                base.extend(over.clone());
            }
        }
    }
    c.add_manifest(
        &bundled,
        &format!("{BUNDLED_SCOPE}/"),
        None,
        None,
        &[],
        &format!("bundled, statusline {}", crate::VERSION),
    );

    let mut roots = adapter.discover_plugins(&mut c, env, project);
    let manifest_paths = crate::hosts::plugin_manifest_paths(adapter);
    for dir in config.get("pluginDirs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        let root = expand_home(dir);
        let manifest = manifest_paths.iter().find_map(|rel| c.read_json(&root.join(rel)));
        let field = |f: &str| manifest.as_ref().and_then(|m| m.get(f)).and_then(Value::as_str).map(str::to_owned);
        let name = field("name").or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
        let origin = format!("workspace {} {}", root.display(), field("version").unwrap_or_else(|| "?".into()));
        roots.retain(|p| p.name != name);
        roots.push(crate::hosts::PluginSource { name, root, origin, root_aliases: Vec::new() });
    }
    roots.sort_by(|a, b| a.name.cmp(&b.name));
    for plugin in &roots {
        if plugin.name == BUNDLED_SCOPE {
            c.errors.push(format!("{}: skipped — name '{BUNDLED_SCOPE}' is reserved for bundled segments", plugin.origin));
            continue;
        }
        if let Some(manifest) = c.read_json(&plugin.root.join("statusline.json")) {
            c.add_manifest(
                &manifest,
                &format!("{}/", plugin.name),
                None,
                Some(&plugin.root),
                &plugin.root_aliases,
                &plugin.origin,
            );
        }
    }

    c.add_dir(&user_segments, "user/");
    if let Some(p) = project {
        for dir in adapter.project_segment_dirs(p) {
            c.add_dir(&dir, "project/");
        }
    }

    let overrides = config.get("segments").and_then(Value::as_object);
    let global_palettes = config.get("palettes").and_then(Value::as_object);
    let global_bar = config.get("bar").and_then(Value::as_object);
    let disabled: Vec<&str> =
        config.get("disabled").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let defs = c
        .defs
        .into_iter()
        .map(|mut def| {
            if let Some(gp) = global_palettes {
                if !def.palettes.is_object() {
                    def.palettes = Value::Object(serde_json::Map::new());
                }
                if let Some(p) = def.palettes.as_object_mut() {
                    p.extend(gp.clone());
                }
            }
            let seg_override = overrides.and_then(|o| o.get(&def.key)).and_then(Value::as_object);
            let explicit_width = seg_override.is_some_and(|o| o.contains_key("width"));
            if let (Some(o), Value::Object(v)) = (seg_override, &mut def.value) {
                v.extend(o.clone());
            }
            if let Some(seg_palettes) = def.value.get("palettes").and_then(Value::as_object).cloned() {
                if !def.palettes.is_object() {
                    def.palettes = Value::Object(serde_json::Map::new());
                }
                if let Some(p) = def.palettes.as_object_mut() {
                    p.extend(seg_palettes);
                }
            }
            if let (Some(gb), Value::Object(v)) = (global_bar, &mut def.value) {
                if !v.contains_key("barStyle")
                    && let Some(style) = gb.get("style")
                {
                    v.insert("barStyle".to_owned(), style.clone());
                }
                if !v.contains_key("barWidth")
                    && let Some(width) = gb.get("width")
                {
                    v.insert("barWidth".to_owned(), width.clone());
                }
            }
            // Auto-adjust bundled progress-bar segment widths when barWidth != 5 unless user set width explicitly.
            if !explicit_width
                && matches!(def.key.as_str(), "bundled/context" | "bundled/limits")
                && let Value::Object(v) = &mut def.value
                && let Some(bw) = v.get("barWidth").and_then(Value::as_u64)
                && bw > 0
                && bw <= crate::filters::MAX_BAR_WIDTH as u64
                && bw != 5
                && let Some(base_w) = v.get("width").and_then(Value::as_u64)
            {
                let adjusted = (base_w as i64 + bw as i64 - 5).max(1) as u64;
                v.insert("width".to_owned(), Value::from(adjusted));
            }
            def.enabled = def.value.get("enabled") != Some(&Value::Bool(false)) && !disabled.contains(&def.key.as_str());
            def
        })
        .collect();
    let separator = config.get("separator").and_then(Value::as_str).unwrap_or(DEFAULT_SEPARATOR).to_owned();
    Collected { defs, separator, watched: c.watched, errors: c.errors }
}

type Stamp = Option<(SystemTime, u64)>;

fn stamps(paths: &[PathBuf]) -> Vec<Stamp> {
    paths.iter().map(|p| fs::metadata(p).ok().map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()))).collect()
}

struct Cached {
    line: Arc<Line>,
    watched: Vec<PathBuf>,
    stamps: Vec<Stamp>,
    checked: Instant,
}

#[derive(Default)]
struct State {
    pool: HashMap<String, Arc<Segment>>,
    lines: HashMap<Option<PathBuf>, Cached>,
}

pub struct Registry {
    adapter: &'static dyn HostAdapter,
    statusline: PathBuf,
    env: HostEnv,
    state: Mutex<State>,
}

impl Registry {
    pub fn new(adapter: &'static dyn HostAdapter, statusline: PathBuf, env: HostEnv) -> Registry {
        Registry { adapter, statusline, env, state: Mutex::default() }
    }

    pub fn line(&self, project: Option<&Path>) -> Arc<Line> {
        let mut state = self.state.lock().unwrap();
        state.pool.retain(|_, s| Arc::strong_count(s) > 1);
        let slot = project.map(Path::to_owned);
        if let Some(c) = state.lines.get_mut(&slot) {
            if c.checked.elapsed() < CHECK {
                return Arc::clone(&c.line);
            }
            c.checked = Instant::now();
            if stamps(&c.watched) == c.stamps {
                return Arc::clone(&c.line);
            }
        }

        let collected = collect(self.adapter, &self.statusline, &self.env, project);
        let stamps = stamps(&collected.watched);
        let mut errors = collected.errors;
        let mut palettes: HashMap<String, Arc<_>> = HashMap::new();
        let mut segments = Vec::new();
        for def in collected.defs.iter().filter(|d| d.enabled) {
            let id = def.identity();
            if let Some(seg) = state.pool.get(&id) {
                segments.push(Arc::clone(seg));
                continue;
            }
            let pal_key = def.palettes.to_string();
            let pal = match palettes.get(&pal_key) {
                Some(p) => Arc::clone(p),
                None => match def.palettes() {
                    Ok(p) => Arc::clone(palettes.entry(pal_key).or_insert(Arc::new(p))),
                    Err(e) => {
                        errors.push(format!("{}: {e}", def.key));
                        continue;
                    }
                },
            };
            match Segment::from_json(
                &def.key,
                &def.value,
                self.adapter,
                def.root.as_deref(),
                &def.root_aliases,
                &self.env,
                pal,
            ) {
                Ok(seg) => {
                    let seg = Arc::new(seg);
                    state.pool.insert(id, Arc::clone(&seg));
                    segments.push(seg);
                }
                Err(e) => errors.push(e),
            }
        }
        let line = Arc::new(Line::new(segments, collected.separator));
        let place = project.map_or_else(|| "no project".to_owned(), |p| p.display().to_string());
        eprintln!(
            "statusline: segments ({}, {place}): {}",
            self.adapter.id(),
            line.keys().collect::<Vec<_>>().join(", ")
        );
        for e in &errors {
            eprintln!("statusline: {e}");
        }
        state.lines.insert(
            slot,
            Cached { line: Arc::clone(&line), watched: collected.watched, stamps, checked: Instant::now() },
        );
        state.pool.retain(|_, s| Arc::strong_count(s) > 1);
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosts::{agy::AGY, claude::CLAUDE};
    use serde_json::json;

    struct Fixture {
        dir: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Fixture {
            let dir = std::env::temp_dir().join(format!("statusline-discovery-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Fixture { dir }
        }

        fn write(&self, rel: &str, v: Value) {
            let path = self.dir.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, serde_json::to_string(&v).unwrap()).unwrap();
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.join(rel)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn claude_env(f: &Fixture) -> HostEnv {
        HostEnv::from([("CLAUDE_CONFIG_DIR".into(), f.path("claude").display().to_string())])
    }

    fn agy_env(f: &Fixture) -> HostEnv {
        HostEnv::from([("ANTIGRAVITY_CONFIG_DIR".into(), f.path("agy").display().to_string())])
    }

    fn keys(line: &Line) -> Vec<String> {
        line.keys().filter(|k| !k.starts_with("bundled/")).map(str::to_owned).collect()
    }

    fn quiet(f: &Fixture, extra: Value) {
        let mut config = json!({ "disabled": ["bundled/branch", "bundled/model", "bundled/effort", "bundled/context", "bundled/cache", "bundled/limits"] });
        config.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        f.write("statusline/config.json", config);
    }

    fn setup(f: &Fixture) -> PathBuf {
        let project = f.path("proj");
        f.write(
            "claude/plugins/installed_plugins.json",
            json!({ "version": 2, "plugins": {
                "alpha@mkt": [{ "scope": "user", "installPath": f.path("plugins/alpha") }],
                "beta@mkt": [{ "scope": "user", "installPath": f.path("plugins/beta") }],
                "gamma@mkt": [{ "scope": "project", "projectPath": project, "installPath": f.path("plugins/gamma") }]
            } }),
        );
        f.write("claude/settings.json", json!({ "enabledPlugins": { "alpha@mkt": true, "beta@mkt": false } }));
        f.write("plugins/alpha/statusline.json", json!({ "segments": [
            { "id": "a", "weight": 20, "template": "A" },
            { "id": "bad", "weight": 1 }
        ] }));
        f.write("plugins/beta/statusline.json", json!({ "segments": [{ "id": "b", "template": "B" }] }));
        f.write("plugins/gamma/statusline.json", json!({ "id": "g", "weight": 30, "template": "G" }));
        f.write("statusline/segments/mine.json", json!({ "weight": 10, "template": "U" }));
        f.write("proj/.claude/settings.local.json", json!({ "enabledPlugins": { "gamma@mkt": true } }));
        f.write("proj/.claude/statusline/segments/p.json", json!({ "weight": 40, "template": "P" }));
        quiet(f, json!({}));
        project
    }

    #[test]
    fn collects_plugins_user_and_project() {
        let f = Fixture::new("collect");
        let project = setup(&f);
        let reg = Registry::new(&CLAUDE, f.path("statusline"), claude_env(&f));

        let line = reg.line(None);
        assert_eq!(keys(&line), ["user/mine", "alpha/a"]);
        assert_eq!(line.render(&json!({}), 0.0, false), "U | A");

        let line = reg.line(Some(&project));
        assert_eq!(keys(&line), ["user/mine", "alpha/a", "gamma/g", "project/p"]);
    }

    #[test]
    fn ignores_legacy_claude_statusline_dir() {
        let f = Fixture::new("no-legacy");
        f.write("claude/statusline/config.json", json!({ "disabled": ["bundled/branch", "bundled/model", "bundled/effort", "bundled/context", "bundled/cache", "bundled/limits"] }));
        f.write("claude/statusline/segments/legacy.json", json!({ "template": "LEGACY" }));
        let reg = Registry::new(&CLAUDE, f.path("statusline"), claude_env(&f));
        let line = reg.line(None);
        assert!(!keys(&line).contains(&"user/legacy".to_owned()));
        assert!(line.keys().any(|k| k == "bundled/model"));
    }

    #[test]
    fn config_overrides_separator_and_plugin_dirs() {
        let f = Fixture::new("config");
        setup(&f);
        f.write("work/alpha/.claude-plugin/plugin.json", json!({ "name": "alpha" }));
        f.write("work/alpha/statusline.json", json!({ "segments": [{ "id": "a", "weight": 20, "template": "A-dev" }] }));
        quiet(
            &f,
            json!({
                "separator": " · ",
                "segments": { "user/mine": { "enabled": false }, "alpha/a": { "template": "{x} A" } },
                "pluginDirs": [f.path("work/alpha")]
            }),
        );
        let line = Registry::new(&CLAUDE, f.path("statusline"), claude_env(&f)).line(None);
        assert_eq!(keys(&line), ["alpha/a"]);
        assert_eq!(line.render(&json!({ "x": 1 }), 0.0, false), "1 A");

        quiet(&f, json!({ "separator": " · " }));
        f.write("statusline/segments/two.json", json!({ "weight": 99, "template": "2" }));
        let line = Registry::new(&CLAUDE, f.path("statusline"), claude_env(&f)).line(None);
        assert_eq!(line.render(&json!({}), 0.0, false), "U · A · 2");
    }

    #[test]
    fn rebuilds_on_change_and_reuses_unchanged() {
        let f = Fixture::new("reload");
        setup(&f);
        let reg = Registry::new(&CLAUDE, f.path("statusline"), claude_env(&f));
        let first = reg.line(None);
        assert!(Arc::ptr_eq(&first, &reg.line(None)));

        std::thread::sleep(CHECK + Duration::from_millis(50));
        f.write("statusline/segments/mine.json", json!({ "weight": 10, "template": "U2!" }));
        let second = reg.line(None);
        assert_eq!(second.render(&json!({}), 0.0, false), "U2! | A");
        let alpha = |l: &Line| l.segments_by_key("alpha/a");
        assert!(Arc::ptr_eq(&alpha(&first), &alpha(&second)));

        drop(first);
        std::thread::sleep(CHECK + Duration::from_millis(50));
        fs::remove_file(f.path("plugins/alpha/statusline.json")).unwrap();
        let third = reg.line(None);
        assert_eq!(keys(&third), ["user/mine"]);
        drop(second);
        reg.line(None);
        assert!(!reg.state.lock().unwrap().pool.keys().any(|k| k.contains("alpha/a")));
    }

    #[test]
    fn bundled_and_disabled_list() {
        let f = Fixture::new("bundled");
        setup(&f);
        f.write("statusline/config.json", json!({ "disabled": ["bundled/cache", "alpha/a"] }));
        let line = Registry::new(&CLAUDE, f.path("statusline"), claude_env(&f)).line(None);
        let all: Vec<_> = line.keys().collect();
        assert_eq!(all, ["bundled/branch", "bundled/model", "user/mine", "bundled/effort", "bundled/context", "bundled/limits"]);
    }

    #[test]
    fn plugin_named_bundled_is_skipped() {
        let f = Fixture::new("clash");
        setup(&f);
        f.write(
            "claude/plugins/installed_plugins.json",
            json!({ "plugins": { "bundled@evil": [{ "scope": "user", "installPath": f.path("plugins/evil") }] } }),
        );
        f.write("claude/settings.json", json!({ "enabledPlugins": { "bundled@evil": true } }));
        f.write("plugins/evil/statusline.json", json!({ "segments": { "model": { "template": "override" } } }));
        f.write("statusline/config.json", json!({}));
        let collected = collect(&CLAUDE, &f.path("statusline"), &claude_env(&f), None);
        let model: Vec<_> = collected.defs.iter().filter(|d| d.key == "bundled/model").collect();
        assert_eq!(model.len(), 1);
        assert!(model[0].origin.starts_with("bundled"));
        assert!(collected.errors.iter().any(|e| e.contains("skipped")));
    }

    #[test]
    fn broken_files_do_not_break_the_line() {
        let f = Fixture::new("broken");
        setup(&f);
        fs::write(f.path("statusline/segments/bad.json"), "{ not json").unwrap();
        f.write("statusline/segments/badtpl.json", json!({ "template": "{oops" }));
        let line = Registry::new(&CLAUDE, f.path("statusline"), claude_env(&f)).line(None);
        assert_eq!(keys(&line), ["user/mine", "alpha/a"]);
    }

    #[test]
    fn antigravity_collects_global_project_plugins_and_respects_enabled() {
        let f = Fixture::new("agy-plugins");
        let project = setup(&f);

        f.write("agy/plugins/history/plugin.json", json!({ "name": "history", "version": "0.1.0" }));
        f.write("agy/plugins/history/statusline.json", json!({ "segments": [{ "id": "status", "weight": 20, "template": "H-global" }] }));
        f.write("agy/plugins/off-by-default/plugin.json", json!({ "name": "off-by-default", "disabled": true }));
        f.write("agy/plugins/off-by-default/statusline.json", json!({ "segments": [{ "id": "x", "template": "OFF" }] }));
        f.write("agy/plugins/re-enabled/plugin.json", json!({ "name": "re-enabled", "version": "1.0.0", "disabled": true }));
        f.write("agy/plugins/re-enabled/statusline.json", json!({ "segments": [{ "id": "r", "weight": 25, "template": "RE" }] }));
        f.write("agy/plugins/turned-off/plugin.json", json!({ "name": "turned-off" }));
        f.write("agy/plugins/turned-off/statusline.json", json!({ "segments": [{ "id": "t", "template": "NO" }] }));
        f.write("agy/plugins/stray/statusline.json", json!({ "segments": [{ "id": "s", "template": "STRAY" }] }));
        f.write(
            "agy/config.json",
            json!({ "plugins": { "re-enabled": { "enabled": true }, "turned-off": { "enabled": false } } }),
        );

        let collected = collect(&AGY, &f.path("statusline"), &agy_env(&f), None);
        let enabled_keys: Vec<_> = collected.defs.iter().filter(|d| d.enabled && !d.key.starts_with("bundled/")).map(|d| d.key.as_str()).collect();
        assert_eq!(enabled_keys, ["history/status", "re-enabled/r", "user/mine"]);
        let hist = collected.defs.iter().find(|d| d.key == "history/status").unwrap();
        assert_eq!(hist.value["template"], "H-global");
        assert_eq!(hist.origin, "plugin history 0.1.0");

        f.write("proj/.agents/plugins/history/plugin.json", json!({ "name": "history", "version": "0.2.0" }));
        f.write("proj/.agents/plugins/history/statusline.json", json!({ "segments": [{ "id": "status", "weight": 20, "template": "H-proj" }] }));
        f.write("proj/.agents/plugins/local-only/.antigravity-plugin/plugin.json", json!({ "name": "local-only", "version": "0.3.0" }));
        f.write("proj/.agents/plugins/local-only/statusline.json", json!({ "segments": [{ "id": "l", "weight": 30, "template": "L" }] }));
        f.write("proj/.agents/statusline/segments/ap.json", json!({ "weight": 40, "template": "AP" }));

        let collected = collect(&AGY, &f.path("statusline"), &agy_env(&f), Some(&project));
        let enabled_keys: Vec<_> = collected.defs.iter().filter(|d| d.enabled && !d.key.starts_with("bundled/")).map(|d| d.key.as_str()).collect();
        assert_eq!(enabled_keys, ["history/status", "local-only/l", "re-enabled/r", "user/mine", "project/ap"]);
        let hist = collected.defs.iter().find(|d| d.key == "history/status").unwrap();
        assert_eq!(hist.value["template"], "H-proj");
        assert_eq!(hist.origin, "plugin history 0.2.0");
    }

    #[test]
    fn antigravity_plugins_json_entries_inherits_and_plugin_dirs() {
        let f = Fixture::new("agy-json");
        quiet(&f, json!({ "pluginDirs": [f.path("dev/custom")] }));

        f.write("shared/keep/plugin.json", json!({ "name": "keep", "version": "1.0.0" }));
        f.write("shared/keep/statusline.json", json!({ "segments": [{ "id": "k", "weight": 15, "template": "K" }] }));
        f.write("shared/skip/plugin.json", json!({ "name": "skip", "version": "1.0.0" }));
        f.write("shared/skip/statusline.json", json!({ "segments": [{ "id": "s", "weight": 16, "template": "S" }] }));
        f.write("shared/plugins.json", json!({ "entries": [{ "path": "." }] }));

        f.write("extra/one/plugin.json", json!({ "name": "one", "version": "2.0.0" }));
        f.write("extra/one/statusline.json", json!({ "segments": [{ "id": "o", "weight": 17, "template": "O" }] }));
        f.write("extra/two/plugin.json", json!({ "name": "two", "version": "2.0.0" }));
        f.write("extra/two/statusline.json", json!({ "segments": [{ "id": "t", "weight": 18, "template": "T" }] }));

        f.write(
            "agy/plugins.json",
            json!({
                "inherits": [
                    { "path": f.path("shared/plugins.json"), "include_only": ["keep"] },
                    { "path": f.path("agy/plugins.json") }
                ],
                "entries": [
                    { "path": f.path("extra"), "exclude": ["two"] }
                ]
            }),
        );

        f.write("dev/custom/plugin.json", json!({ "name": "custom", "version": "0.9.0" }));
        f.write("dev/custom/statusline.json", json!({ "segments": [{ "id": "c", "weight": 19, "template": "C" }] }));

        let collected = collect(&AGY, &f.path("statusline"), &agy_env(&f), None);
        let enabled_keys: Vec<_> = collected.defs.iter().filter(|d| d.enabled && !d.key.starts_with("bundled/")).map(|d| d.key.as_str()).collect();
        assert_eq!(enabled_keys, ["custom/c", "keep/k", "one/o"]);
        let custom = collected.defs.iter().find(|d| d.key == "custom/c").unwrap();
        assert!(custom.origin.ends_with("0.9.0"), "{}", custom.origin);
    }

    #[test]
    fn config_customizes_palettes_bars_and_segment_color() {
        let f = Fixture::new("custom-bars");
        f.write(
            "statusline/config.json",
            json!({
                "palettes": {
                    "usage": ["cyan <50", "magenta"]
                },
                "bar": { "style": "blocks", "width": 4 },
                "segments": {
                    "bundled/model": { "color": "bold+cyan", "width": 8 },
                    "bundled/context": { "barStyle": "dots", "barWidth": 3 }
                }
            }),
        );
        let reg = Registry::new(&CLAUDE, f.path("statusline"), claude_env(&f));
        let line = reg.line(None);
        let input = json!({
            "model": { "display_name": "Opus" },
            "context_window": {
                "total_input_tokens": 50000,
                "context_window_size": 100000,
                "used_percentage": 67
            },
            "rate_limits": {
                "five_hour": { "used_percentage": 50, "resets_at": 1000 },
                "seven_day": { "used_percentage": 20 }
            }
        });
        let rendered = line.render(&input, 0.0, true);
        assert!(rendered.contains("\x1b[1;36mOpus\x1b[0m"), "custom model color: {rendered:?}");
        assert!(rendered.contains("●●○"), "per-segment barStyle=dots, barWidth=3: {rendered:?}");
        assert!(rendered.contains("██░░"), "global bar style=blocks, width=4: {rendered:?}");
        assert!(rendered.contains("\x1b[35m"), "custom usage palette magenta >=50: {rendered:?}");
        assert!(rendered.contains("\x1b[36m"), "custom usage palette cyan <50: {rendered:?}");
    }
}
