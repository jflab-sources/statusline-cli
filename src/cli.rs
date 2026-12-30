// Configuration commands executed in-process (the daemon picks up file changes within 1s).

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::discovery::collect;
use crate::hosts::HostAdapter;
use crate::paths;
use crate::width::text_width;

fn read_config() -> Result<Map<String, Value>, String> {
    read_object(&paths::config_path())
}

fn read_object(path: &Path) -> Result<Map<String, Value>, String> {
    let src = match fs::read_to_string(path) {
        Ok(src) => src,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    match serde_json::from_str(&src) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(format!("{}: expected JSON object", path.display())),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn write_object(path: &Path, obj: &Map<String, Value>) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(err)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut text = serde_json::to_string_pretty(obj).expect("JSON");
    text.push('\n');
    fs::write(&tmp, text).map_err(err)?;
    fs::rename(&tmp, path).map_err(err)
}

pub(crate) fn fail(msg: impl AsRef<str>) -> i32 {
    eprintln!("statusline: {}", msg.as_ref());
    1
}

fn common_args(args: &[String]) -> Result<(Option<PathBuf>, Vec<String>), String> {
    let mut project = std::env::current_dir().ok();
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--project" {
            project = Some(PathBuf::from(it.next().ok_or("--project requires a directory path")?));
        } else if let Some(dir) = a.strip_prefix("--project=") {
            project = Some(PathBuf::from(dir));
        } else {
            rest.push(a.clone());
        }
    }
    Ok((project, rest))
}

fn pad(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(text_width(s))))
}

pub fn segments(adapter: &dyn HostAdapter, args: &[String]) -> i32 {
    let (project, rest) = match common_args(args) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    if let Some(a) = rest.first() {
        return fail(format!("segments: unexpected argument '{a}'"));
    }
    let env = adapter.collect_env();
    let collected = collect(adapter, &paths::root(), &env, project.as_deref());

    let mut defs: Vec<_> = collected.defs.iter().collect();
    let weight = |d: &&crate::discovery::Def| d.value.get("weight").and_then(Value::as_i64).unwrap_or(50);
    defs.sort_by(|a, b| weight(a).cmp(&weight(b)).then_with(|| a.key.cmp(&b.key)));

    let rows: Vec<[String; 6]> = defs
        .iter()
        .map(|d| {
            let state = match (d.enabled, d.check(adapter, &env)) {
                (_, Err(_)) => "error",
                (true, Ok(())) => "on",
                (false, Ok(())) => "off",
            };
            let width = d.value.get("width").map_or("-".to_owned(), Value::to_string);
            [d.key.clone(), state.into(), d.kind().into(), weight(d).to_string(), width, d.origin.clone()]
        })
        .collect();
    let head = ["SEGMENT", "", "KIND", "WEIGHT", "WIDTH", "SOURCE"];
    let widths: Vec<usize> =
        (0..6).map(|i| rows.iter().map(|r| text_width(&r[i])).chain([text_width(head[i])]).max().unwrap_or(0)).collect();
    let line = |cells: [&str; 6]| {
        let out: Vec<String> = cells.iter().zip(&widths).map(|(c, &w)| pad(c, w)).collect();
        println!("{}", out.join("  ").trim_end());
    };
    line(head);
    for (row, d) in rows.iter().zip(&defs) {
        line([&row[0], &row[1], &row[2], &row[3], &row[4], &row[5]]);
        if let Err(e) = d.check(adapter, &env) {
            println!("    └ {e}");
        }
    }
    for e in &collected.errors {
        println!("! {e}");
    }
    println!(
        "\nhost: {}, project: {}",
        adapter.id(),
        project.map_or("-".into(), |p| p.display().to_string())
    );
    println!("disable: statusline --host={} disable <segment>, config: {}", adapter.id(), paths::config_path().display());
    0
}

pub fn toggle(adapter: &dyn HostAdapter, args: &[String], enable: bool) -> i32 {
    let (project, keys) = match common_args(args) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let verb = if enable { "enable" } else { "disable" };
    if keys.is_empty() {
        return fail(format!("{verb}: specify segment key(s) (see: statusline --host={} segments)", adapter.id()));
    }
    let env = adapter.collect_env();
    let known: Vec<String> = collect(adapter, &paths::root(), &env, project.as_deref())
        .defs
        .into_iter()
        .map(|d| d.key)
        .collect();
    let path = paths::config_path();
    let mut config = match read_config() {
        Ok(c) => c,
        Err(e) => return fail(e),
    };

    let mut disabled: Vec<Value> = config.get("disabled").and_then(Value::as_array).cloned().unwrap_or_default();
    for key in &keys {
        if !known.contains(key) {
            eprintln!("statusline: {key}: segment not currently found (writing anyway)");
        }
        disabled.retain(|v| v.as_str() != Some(key));
        if !enable {
            disabled.push(json!(key));
        }
    }
    if disabled.is_empty() {
        config.remove("disabled");
    } else {
        config.insert("disabled".into(), Value::Array(disabled));
    }
    if let Err(e) = write_object(&path, &config) {
        return fail(e);
    }
    let what = if enable { "enabled" } else { "disabled" };
    println!("{what}: {} ({})", keys.join(", "), path.display());
    0
}

pub(crate) fn own_exe() -> Result<PathBuf, String> {
    std::env::current_exe()
        .and_then(fs::canonicalize)
        .map(crate::platform::strip_verbatim_prefix)
        .map_err(|e| format!("binary path: {e}"))
}

fn binary_command(exe: &Path) -> String {
    // Use forward slashes on Windows so hosts running commands via Git Bash (`sh -c`)
    // do not strip backslashes as shell escape characters; PowerShell and Win32 accept `/` too.
    let exe = if cfg!(windows) {
        exe.display().to_string().replace('\\', "/")
    } else {
        exe.display().to_string()
    };
    if exe.contains(char::is_whitespace) { format!("\"{exe}\"") } else { exe }
}

pub(crate) fn own_command_for_host(exe: &Path, host_id: &str) -> String {
    format!("{} --host={host_id}", binary_command(exe))
}

fn split_command_exe(raw: &str) -> &str {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix('"') {
        rest.split_once('"').map_or(rest, |(head, _)| head)
    } else if let Some(rest) = s.strip_prefix('\'') {
        rest.split_once('\'').map_or(rest, |(head, _)| head)
    } else {
        s.split_whitespace().next().unwrap_or("")
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return crate::paths::home().join(rest);
    }
    PathBuf::from(raw)
}

pub(crate) fn command_matches_exe(current: &str, own_exe: &Path) -> bool {
    let exe_part = split_command_exe(current);
    exe_part == own_exe.to_string_lossy()
        || fs::canonicalize(expand_tilde(exe_part))
            .map(crate::platform::strip_verbatim_prefix)
            .is_ok_and(|canon| canon == own_exe)
}

pub(crate) fn install_settings(
    target_dir: &Path,
    prev_key: &str,
    host_id: &str,
    build_line: impl FnOnce(&str, Option<&Map<String, Value>>) -> (Value, String),
) -> i32 {
    let exe = match own_exe() {
        Ok(e) => e,
        Err(e) => return fail(e),
    };
    let command = own_command_for_host(&exe, host_id);
    let settings_path = target_dir.join("settings.json");
    let mut settings = match read_object(&settings_path) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let config_path = paths::config_path();
    let mut config = match read_config() {
        Ok(c) => c,
        Err(e) => return fail(e),
    };

    if let Some(prev) = settings.get("statusLine").filter(|line| {
        line.get("command").and_then(Value::as_str).is_none_or(|current| !command_matches_exe(current, &exe))
    }) {
        if config.contains_key(prev_key) {
            println!("previous statusLine already saved in {}, keeping existing backup", config_path.display());
        } else {
            config.insert(prev_key.into(), prev.clone());
            if let Err(e) = write_object(&config_path, &config) {
                return fail(e);
            }
            println!("previous statusLine saved in {} (restore with uninstall)", config_path.display());
        }
    }

    let backup = target_dir.join("settings.json.statusline-backup");
    if settings_path.exists() && !backup.exists() {
        if let Err(e) = fs::copy(&settings_path, &backup) {
            return fail(format!("{}: {e}", backup.display()));
        }
        println!("settings backup: {}", backup.display());
    }

    let existing = settings.get("statusLine").and_then(Value::as_object);
    let (line, note) = build_line(&command, existing);
    settings.insert("statusLine".into(), line);
    if let Err(e) = write_object(&settings_path, &settings) {
        return fail(e);
    }
    println!("statusLine -> {command}{note} ({})", settings_path.display());
    0
}

pub(crate) fn uninstall_settings(target_dir: &Path, prev_key: &str) -> i32 {
    let exe = match own_exe() {
        Ok(e) => e,
        Err(e) => return fail(e),
    };
    let settings_path = target_dir.join("settings.json");
    let mut settings = match read_object(&settings_path) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let current = settings.get("statusLine").and_then(|s| s.get("command")).and_then(Value::as_str);
    if !current.is_some_and(|c| command_matches_exe(c, &exe)) {
        return fail(format!("statusLine in {} is not managed by this statusline ({current:?}), leaving untouched", settings_path.display()));
    }
    let config_path = paths::config_path();
    let mut config = match read_config() {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let restored = match config.remove(prev_key) {
        Some(prev) => {
            settings.insert("statusLine".into(), prev);
            println!("restored previous statusLine");
            true
        }
        None => {
            settings.remove("statusLine");
            println!("removed statusLine (no previous value saved)");
            false
        }
    };
    if let Err(e) = write_object(&settings_path, &settings) {
        return fail(e);
    }
    if (restored || config_path.exists())
        && let Err(e) = write_object(&config_path, &config)
    {
        return fail(e);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[test]
    fn write_keeps_key_order_and_reads_back() {
        let dir = std::env::temp_dir().join(format!("statusline-cli-{}", std::process::id()));
        let path = dir.join("x/config.json");
        let mut m = Map::new();
        m.insert("z".into(), json!(1));
        m.insert("a".into(), json!({ "k": [1, 2] }));
        write_object(&path, &m).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.find("\"z\"").unwrap() < text.find("\"a\"").unwrap(), "key order preserved");
        assert_eq!(read_object(&path).unwrap(), m);
        assert_eq!(read_object(&dir.join("missing.json")).unwrap(), Map::new());
        fs::write(&path, "{ broken").unwrap();
        assert!(read_object(&path).is_err(), "broken JSON should return error");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_matching_handles_quotes_symlinks_tilde_and_host_flag() {
        assert_eq!(split_command_exe("  \"/path/with space/bin\" --host=agy"), "/path/with space/bin");
        assert_eq!(split_command_exe("'/path/with space/bin' --host=claude"), "/path/with space/bin");
        assert_eq!(split_command_exe("/plain/bin --host=claude"), "/plain/bin");
        assert_eq!(split_command_exe("/plain/bin"), "/plain/bin");
        if let Some(home) = std::env::var_os("HOME") {
            assert_eq!(
                expand_tilde("~/.jflab-ai/statusline/bin/statusline"),
                PathBuf::from(home).join(".jflab-ai/statusline/bin/statusline")
            );
        }
        assert_eq!(expand_tilde("/usr/local/bin/statusline"), PathBuf::from("/usr/local/bin/statusline"));

        let dir = std::env::temp_dir().join(format!("statusline-match-{}", std::process::id()));
        let sub = dir.join("dir with space");
        fs::create_dir_all(&sub).unwrap();
        let target = sub.join("statusline");
        fs::write(&target, b"bin").unwrap();
        let canon = crate::platform::strip_verbatim_prefix(fs::canonicalize(&target).unwrap());

        assert!(command_matches_exe(&own_command_for_host(&target, "agy"), &canon));
        assert!(command_matches_exe(&format!("\"{}\" --host=claude", target.display()), &canon));
        #[cfg(unix)]
        {
            let link = dir.join("link");
            symlink(&target, &link).unwrap();
            assert!(command_matches_exe(&format!("{} --host=agy", link.display()), &canon));
            assert!(command_matches_exe(&link.display().to_string(), &canon));
        }
        assert!(!command_matches_exe("/nonexistent/other --host=agy", &canon));
        let _ = fs::remove_dir_all(&dir);
    }
}
