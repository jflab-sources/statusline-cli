// Segment parsing and line assembly: each segment renders via template + optional source,
// collapses to a single line, fits declared width, sorts by weight, and joins with separator.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use crate::command::Command;
use crate::filters::{BarConfig, BarStyle, MAX_BAR_WIDTH};
use crate::hosts::{HostAdapter, HostEnv, RenderOptions};
use crate::protocol::RenderResponse;
use crate::stream::Stream;
use crate::style::{self, Palettes};
use crate::template::{Ctx, Template};
use crate::width::fit;

pub const DEFAULT_SEPARATOR: &str = " | ";
/// Built-in segments shipped with the binary (`bundled/<name>` keys).
pub const BUNDLED: &str = include_str!("../segments/bundled.json");
const DEFAULT_WEIGHT: i64 = 50;

pub struct Segment {
    pub key: String,
    weight: i64,
    width: Option<usize>,
    right: bool,
    bar: BarConfig,
    color: Option<String>,
    template: Template,
    source: Option<Source>,
    palettes: Arc<Palettes>,
}

/// Откуда сегмент берёт `data`.
enum Source {
    Command(Command),
    Stream(Stream),
    AgentProvider(Stream),
    Cache,
}

impl Source {
    fn from_json(
        v: &Value,
        key: &str,
        adapter: &dyn HostAdapter,
        root: Option<&Path>,
        root_aliases: &[String],
        host_env: &HostEnv,
    ) -> Result<Option<Source>, String> {
        if let Some(provider) = v.get("agentProvider") {
            return Stream::agent_provider(provider, key, adapter, root, root_aliases, host_env)
                .map(|s| Some(Source::AgentProvider(s)));
        }
        match v.get("builtin").map(Value::as_str) {
            None => {}
            Some(Some("git")) => return Command::git(v, key, host_env).map(|c| Some(Source::Command(c))),
            Some(Some("cache")) => return Ok(Some(Source::Cache)),
            Some(other) => return Err(format!("builtin must be 'git' or 'cache', got {other:?}")),
        }
        if let Some(stream) = Stream::from_json(v, key, root, root_aliases, host_env)? {
            return Ok(Some(Source::Stream(stream)));
        }
        Ok(Command::from_json(v, key, root, root_aliases, host_env)?.map(Source::Command))
    }

    fn current(&self, ctx: &Ctx, width: Option<usize>, opts: &RenderOptions) -> Option<Value> {
        if opts.require_session_cwd && !matches!(self, Source::Cache) && crate::command::session_cwd(ctx.root).is_none() {
            return None;
        }
        match self {
            Source::Command(c) => c.current(ctx, width, opts.skip_blocking_first_wait),
            Source::AgentProvider(_) => None,
            Source::Stream(s) => s.current(ctx, width, opts.skip_blocking_first_wait),
            Source::Cache => crate::cache::data(ctx.root, ctx.now),
        }
    }
}

impl Segment {
    pub fn from_json(
        key: &str,
        v: &Value,
        adapter: &dyn HostAdapter,
        root: Option<&Path>,
        root_aliases: &[String],
        host_env: &HostEnv,
        palettes: Arc<Palettes>,
    ) -> Result<Segment, String> {
        let key = key.to_owned();
        let err = |e: String| format!("{key}: {e}");
        let source = Source::from_json(v, &key, adapter, root, root_aliases, host_env).map_err(err)?;
        let template = match v.get("template") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .map(|p| p.as_str().ok_or_else(|| err("template array entries must be strings".into())))
                .collect::<Result<String, _>>()?,
            None if source.is_some() => "{data}".to_owned(),
            _ => return Err(err("missing template (or command, stream)".into())),
        };
        let template = Template::parse(&template).map_err(err)?;
        if let Some(name) = template.palettes().into_iter().find(|p| !palettes.contains(p)) {
            return Err(err(format!("unknown palette '{name}'")));
        }
        let width = match v.get("width") {
            None => None,
            Some(w) => Some(w.as_u64().filter(|&w| w > 0).ok_or_else(|| err("width must be an integer > 0".into()))? as usize),
        };
        let right = match v.get("align").and_then(Value::as_str) {
            None | Some("left") => false,
            Some("right") => true,
            Some(other) => return Err(err(format!("align must be 'left' or 'right', got '{other}'"))),
        };
        let bar_style = match v.get("barStyle") {
            None | Some(Value::Null) => BarStyle::default(),
            Some(Value::String(s)) => BarStyle::parse(s).map_err(err)?,
            Some(_) => return Err(err("barStyle must be a string".into())),
        };
        let bar_width = match v.get("barWidth") {
            None | Some(Value::Null) => BarConfig::default().width,
            Some(w) => w
                .as_u64()
                .filter(|&w| w > 0 && w <= MAX_BAR_WIDTH as u64)
                .ok_or_else(|| err(format!("barWidth must be an integer in 1..={MAX_BAR_WIDTH}")))? as usize,
        };
        let color = match v.get("color") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(style::parse(s).map_err(err)?),
            Some(_) => return Err(err("color must be a string".into())),
        };
        Ok(Segment {
            weight: v.get("weight").and_then(Value::as_i64).unwrap_or(DEFAULT_WEIGHT),
            width,
            right,
            bar: BarConfig { style: bar_style, width: bar_width },
            color,
            template,
            source,
            palettes,
            key,
        })
    }

    fn place(&self, ctx: &Ctx, opts: &RenderOptions) -> Option<String> {
        if matches!(self.source, Some(Source::AgentProvider(_))) {
            return None;
        }
        let data = self.source.as_ref().and_then(|s| s.current(ctx, self.width, opts));
        let ctx = Ctx { data: data.as_ref(), palettes: &self.palettes, bar: self.bar, ..*ctx };
        let rendered = self.template.render_with_style(&ctx, self.color.as_deref());
        let text = normalize(&rendered);
        let text = if self.color.is_some() && text.as_deref().is_some_and(|t| crate::width::text_width(t) == 0) {
            None
        } else {
            text
        };
        if opts.skip_fixed_width_padding && text.is_none() {
            return None;
        }
        match self.width {
            Some(w) => Some(fit(text.as_deref().unwrap_or(""), w, self.right)),
            None => text,
        }
    }
}

/// Одна строка: переводы строк схлопываются в пробел, хвостовые пробелы срезаются,
/// ведущие остаются (ими сегмент выравнивает текст); пустое — `None`.
fn normalize(text: &str) -> Option<String> {
    let mut out = String::new();
    for (i, line) in text.split('\n').enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if i > 0 {
            out.truncate(out.trim_end_matches([' ', '\t']).len());
            out.push(' ');
            out.push_str(line.trim_start());
        } else {
            out.push_str(line);
        }
    }
    out.truncate(out.trim_end().len());
    (!out.trim().is_empty()).then_some(out)
}

/// Описания сегментов манифеста: `{ "segments": [...] }` или один сегмент;
/// `id` по умолчанию — `default_id` (имя файла segments/*.json); нет и его — ошибка.
pub fn manifest_segments<'a>(manifest: &'a Value, default_id: Option<&'a str>) -> Vec<Result<(String, &'a Value), String>> {
    if let Some(Value::Object(named)) = manifest.get("segments") {
        return named.iter().map(|(name, v)| Ok((name.clone(), v))).collect();
    }
    let list: Vec<&Value> = match manifest.get("segments").and_then(Value::as_array) {
        Some(list) => list.iter().collect(),
        None if ["template", "command", "stream", "builtin", "agentProvider"].iter().any(|f| manifest.get(f).is_some()) => {
            vec![manifest]
        }
        None => Vec::new(),
    };
    list.into_iter()
        .map(|v| match v.get("id").and_then(Value::as_str).or(default_id) {
            Some(id) => Ok((id.to_owned(), v)),
            None => Err("segment missing id".to_owned()),
        })
        .collect()
}

/// Manifest palettes: builtin plus manifest-defined palettes.
pub fn manifest_palettes(manifest: &Value) -> Result<Palettes, String> {
    let mut palettes = Palettes::builtin();
    if let Some(defs) = manifest.get("palettes").and_then(Value::as_object) {
        for (name, entries) in defs {
            let entries = entries
                .as_array()
                .and_then(|a| a.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
                .ok_or_else(|| format!("palette {name} must be an array of strings"))?;
            palettes.define(name, entries)?;
        }
    }
    Ok(palettes)
}

pub struct Line {
    segments: Vec<Arc<Segment>>,
    separator: String,
}

impl Line {
    /// Строка из сегментов: по весу, при равном — по ключу.
    pub fn new(mut segments: Vec<Arc<Segment>>, separator: String) -> Line {
        segments.sort_by(|a, b| a.weight.cmp(&b.weight).then_with(|| a.key.cmp(&b.key)));
        Line { segments, separator }
    }

    /// Строка из одного манифеста; ключи — `<prefix><id>` (тесты).
    #[cfg(test)]
    pub fn from_json(src: &str, prefix: &str, root: Option<&Path>) -> Result<Line, String> {
        let scope = prefix;
        let v: Value = serde_json::from_str(src).map_err(|e| format!("{scope}: {e}"))?;
        let palettes = Arc::new(manifest_palettes(&v).map_err(|e| format!("{scope}: {e}"))?);
        let adapter = &crate::hosts::claude::CLAUDE;
        let host_env = HostEnv::new();
        let segments = manifest_segments(&v, None)
            .into_iter()
            .map(|found| {
                let (id, s) = found.map_err(|e| format!("{scope}: {e}"))?;
                Segment::from_json(&format!("{prefix}{id}"), s, adapter, root, &[], &host_env, Arc::clone(&palettes))
                    .map(Arc::new)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let separator = v.get("separator").and_then(Value::as_str).unwrap_or(DEFAULT_SEPARATOR).to_owned();
        Ok(Line::new(segments, separator))
    }

    #[cfg(test)]
    pub fn segments_by_key(&self, key: &str) -> Arc<Segment> {
        Arc::clone(self.segments.iter().find(|s| s.key == key).expect(key))
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.segments.iter().map(|s| s.key.as_str())
    }

    #[cfg(test)]
    pub fn render(&self, input: &Value, now: f64, color: bool) -> String {
        let resp = self.render_structured(input.clone(), now, color, &RenderOptions::default());
        resp.parts.join(&resp.separator)
    }

    pub fn render_structured(&self, mut input: Value, now: f64, color: bool, opts: &RenderOptions) -> RenderResponse {
        let palettes = Palettes::builtin();
        let mut agents = Vec::new();
        if opts.collect_agents
            && let Some(parent) = input["session_id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned)
        {
            let ctx = Ctx { root: &input, data: None, now, color, palettes: &palettes, bar: BarConfig::default() };
            for segment in &self.segments {
                if let Some(Source::AgentProvider(stream)) = &segment.source
                    && let Some(snapshot) = stream.current(&ctx, None, opts.skip_blocking_first_wait)
                {
                    agents.extend(crate::agents::read_snapshot(snapshot, &parent));
                }
            }
            input["active_agents"] = agents.iter().filter(|agent| agent.status == "inProgress").count().into();
        }
        let ctx = Ctx { root: &input, data: None, now, color, palettes: &palettes, bar: BarConfig::default() };
        let parts = self.segments.iter().filter_map(|s| s.place(&ctx, opts)).collect();
        RenderResponse { parts, separator: self.separator.clone(), agents }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;


    #[test]
    fn normalize_like_old_host() {
        assert_eq!(normalize("a  \n  b\r\nc  "), Some("a b c".into()));
        assert_eq!(normalize("  lead"), Some("  lead".into()));
        assert_eq!(normalize(" \n "), None);
    }

    #[test]
    fn order_width_and_empty() {
        let line = Line::from_json(
            r#"{ "segments": [
                { "id": "b", "weight": 20, "template": "{b}" },
                { "id": "a", "weight": 10, "width": 4, "template": "{a}" },
                { "id": "c", "weight": 10, "template": ["{", "c}"] }
            ] }"#,
            "t/",
            None,
        )
        .unwrap();
        assert_eq!(line.render(&json!({ "a": "x", "b": "y", "c": "z" }), 0.0, false), "x    | z | y");
        assert_eq!(line.render(&json!({}), 0.0, false), "    ");
    }

    #[test]
    fn config_errors() {
        for bad in [
            r#"{ "segments": [ { "template": "x" } ] }"#,
            r#"{ "segments": [ { "id": "a" } ] }"#,
            r#"{ "segments": [ { "id": "a", "template": "{#nope x}{/}" } ] }"#,
            r#"{ "segments": [ { "id": "a", "width": 0, "template": "x" } ] }"#,
            r#"{ "palettes": { "p": ["green ~1"] } }"#,
        ] {
            assert!(Line::from_json(bad, "t/", None).is_err(), "{bad}");
        }
    }

    #[test]
    fn command_segment() {
        let raw_cmd = if cfg!(windows) { "echo   as is  " } else { "echo '  as is  '" };
        let fail_cmd = if cfg!(windows) { "exit /b 1" } else { "exit 1" };
        let line = Line::from_json(
            &serde_json::json!({ "segments": [
                { "id": "raw", "weight": 1, "command": raw_cmd },
                { "id": "tpl", "weight": 2, "command": "echo ok", "template": "[{data | trim}]" },
                { "id": "fail", "weight": 3, "width": 3, "command": fail_cmd }
            ] })
            .to_string(),
            "t/",
            None,
        )
        .unwrap();
        assert_eq!(line.render(&json!({}), 0.0, false), "  as is | [ok] |    ");
    }

    #[test]
    fn stream_wins_over_command() {
        let stream_cmd = if cfg!(windows) { "echo stream& ping -n 6 127.0.0.1 >nul" } else { "echo stream; exec sleep 5" };
        let line = Line::from_json(
            &serde_json::json!({ "segments": [
                { "id": "b", "weight": 2, "command": "echo cmd", "stream": stream_cmd }
            ] })
            .to_string(),
            "t/",
            None,
        )
        .unwrap();
        assert_eq!(line.render(&json!({}), 0.0, false), "stream");
    }

    #[test]
    fn single_segment_manifest_and_default_id() {
        let v = json!({ "template": "x" });
        let found = manifest_segments(&v, Some("file"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].as_ref().unwrap().0, "file");
        assert!(manifest_segments(&json!({ "template": "x" }), None)[0].is_err(), "missing id and filename should error");
        assert!(manifest_segments(&json!({ "other": 1 }), Some("f")).is_empty());
    }

    #[test]
    fn bundled_loads() {
        let line = Line::from_json(BUNDLED, "bundled/", None).unwrap();
        let keys: Vec<_> = line.keys().collect();
        assert_eq!(keys, ["bundled/branch", "bundled/model", "bundled/effort", "bundled/context", "bundled/cache", "bundled/limits"]);
    }

    #[test]
    fn effort_palette_and_antigravity_limits_render() {
        let line = Line::from_json(BUNDLED, "bundled/", None).unwrap();
        let seg = line.segments_by_key("bundled/effort");
        let opts = RenderOptions::default();
        let render_effort = |model: Value| {
            let palettes = Palettes::builtin();
            let root = json!({ "model": model });
            let ctx = Ctx { root: &root, data: None, now: 0.0, color: true, palettes: &palettes, bar: BarConfig::default() };
            seg.place(&ctx, &opts)
        };
        assert_eq!(render_effort(json!({ "display_name": "Opus" })), None);
        assert_eq!(render_effort(json!({ "effort": "   " })), None);
        assert_eq!(render_effort(json!({ "effort": "low" })), Some("\x1b[32mlow\x1b[0m".into()));
        assert_eq!(render_effort(json!({ "effort": "medium" })), Some("\x1b[36mmedium\x1b[0m".into()));
        assert_eq!(render_effort(json!({ "effort": "high" })), Some("\x1b[33mhigh\x1b[0m".into()));
        assert_eq!(render_effort(json!({ "reasoning_level": "xhigh" })), Some("\x1b[35mxhigh\x1b[0m".into()));
        assert_eq!(render_effort(json!({ "effort": "max" })), Some("\x1b[31mmax\x1b[0m".into()));

        let now = 1_793_350_000.0;
        let agy = json!({
            "product": "antigravity",
            "model": { "id": "Gemini 4 Neon", "display_name": "Gemini 4 Neon", "effort": "high" },
            "context_window": {
                "total_input_tokens": 88244,
                "context_window_size": 1048576,
                "used_percentage": 14.24,
                "current_usage": {
                    "input_tokens": 12000,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 76000
                }
            },
            "quota": {
                "gemini-5h": { "remaining_fraction": 0.58, "reset_in_seconds": 8100 },
                "gemini-weekly": { "remaining_fraction": 0.9378, "reset_in_seconds": 560580 }
            }
        });
        let normalized = crate::hosts::agy::quota::normalize(&agy, &HostEnv::new(), now).unwrap();
        let rendered = line.render(&normalized, now, false);
        assert!(rendered.contains("Gemini 4 Neon    | high |"), "{rendered:?}");
        assert!(rendered.contains("|  ↓76k  86% |"), "{rendered:?}");
        assert!(rendered.contains("2h ⣿⣿⣄⣀⣀ |   6%"), "{rendered:?}");
    }

    #[test]
    fn named_segments_map() {
        let line = Line::from_json(r#"{ "segments": { "b": { "weight": 2, "template": "B" }, "a": { "weight": 1, "template": "A" } } }"#, "t/", None)
            .unwrap();
        assert_eq!(line.keys().collect::<Vec<_>>(), ["t/a", "t/b"]);
        assert_eq!(line.render(&json!({}), 0.0, false), "A | B");
    }

    #[test]
    fn branch_template() {
        let line = Line::from_json(BUNDLED, "bundled/", None).unwrap();
        let seg = line.segments_by_key("bundled/branch");
        let palettes = Palettes::builtin();
        let data = json!({ "branch": "main", "state": "dirty" });
        let root = json!({});
        let ctx = Ctx { root: &root, data: Some(&data), now: 0.0, color: true, palettes: &palettes, bar: BarConfig::default() };
        let ctx = Ctx { palettes: &seg.palettes, ..ctx };
        assert_eq!(seg.template.render(&ctx), "\x1b[33mmain\x1b[0m");
    }
}

#[cfg(test)]
mod golden {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Default)]
    struct Pen {
        fg: Option<u32>,
        bg: Option<u32>,
        dim: bool,
        bold: bool,
    }

    fn cells(s: &str) -> Vec<(char, Pen)> {
        let mut pen = Pen::default();
        let mut out = Vec::new();
        let mut rest = s;
        while let Some(c) = rest.chars().next() {
            if let Some(body) = rest.strip_prefix("\x1b[") {
                let end = body.find('m').expect("SGR only");
                for p in body[..end].split(';') {
                    match p.parse::<u32>().unwrap_or(0) {
                        0 => pen = Pen::default(),
                        1 => pen.bold = true,
                        2 => pen.dim = true,
                        22 => (pen.dim, pen.bold) = (false, false),
                        n @ (30..=37 | 90..=97) => pen.fg = Some(n),
                        39 => pen.fg = None,
                        n @ (40..=47 | 100..=107) => pen.bg = Some(n),
                        49 => pen.bg = None,
                        n => panic!("unexpected SGR {n}"),
                    }
                }
                rest = &body[end + 1..];
                continue;
            }
            let shown = if c == ' ' { Pen { bg: pen.bg, ..Pen::default() } } else { pen };
            out.push((c, shown));
            rest = &rest[c.len_utf8()..];
        }
        out
    }

    #[test]
    fn matches_old_modules() {
        let golden: Value = serde_json::from_str(include_str!("../tests/golden.json")).unwrap();
        let line = Line::from_json(BUNDLED, "bundled/", None).unwrap();
        let opts = RenderOptions::default();
        let mut failures = Vec::new();
        for case in golden["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let ctx = Ctx {
                root: &case["input"],
                data: None,
                now: case["now"].as_f64().unwrap(),
                color: true,
                palettes: &Palettes::builtin(),
                bar: BarConfig::default(),
            };
            for (id, expected) in case["expected"].as_object().unwrap() {
                let seg = line.segments.iter().find(|s| s.key == format!("bundled/{id}")).expect(id);
                let got = seg.place(&ctx, &opts).unwrap_or_default();
                let want = expected.as_str().unwrap();
                if cells(&got) != cells(want) {
                    failures.push(format!("{name}/{id}:\n  want {want:?}\n  got  {got:?}"));
                }
            }
        }
        assert!(failures.is_empty(), "golden mismatches:\n{}", failures.join("\n"));
    }
}
