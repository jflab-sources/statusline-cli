// Command segment: external command whose stdout is cached by the daemon.
//
//   { "id": "index", "width": 15,
//     "command": "\"${PLUGIN_ROOT}/bin/ai-index\" statusline",
//     "output": "text", "key": "{workspace.current_dir ?? cwd}",
//     "refreshMs": 2000, "timeoutMs": 800, "template": "{data}" }

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::hosts::HostEnv;
use crate::platform;
use crate::template::{Ctx, Template};

const DEFAULT_REFRESH: Duration = Duration::from_millis(2000);
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(1000);
/// Сколько ждать первое значение для нового ключа (здесь и у потоков).
pub(crate) const FIRST_WAIT: Duration = Duration::from_millis(150);
/// Ключ, который давно не запрашивали (сессия закрыта, каталог сменился), — забыть.
const FORGET: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_millis(5);

/// Как читать вывод команды.
#[derive(Clone, Copy)]
enum Output {
    Text,
    Json,
    Git,
}

impl Output {
    fn parse(self, text: &str) -> Result<Option<Value>, String> {
        match self {
            Output::Text => Ok(Some(Value::String(text.to_owned()))),
            Output::Json if text.trim().is_empty() => Ok(None),
            Output::Json => serde_json::from_str(text).map(Some).map_err(|e| format!("invalid JSON: {e}")),
            Output::Git => Ok(parse_git(text)),
        }
    }
}

#[derive(Clone)]
enum ExecSpec {
    Shell(String),
    Git,
}

/// `git status --porcelain=v2 --branch` → `{ branch, state }`; detached HEAD — `@<sha>`.
fn parse_git(out: &str) -> Option<Value> {
    let (mut head, mut oid, mut dirty, mut conflict) = (None, None, false, false);
    for line in out.lines() {
        if let Some(h) = line.strip_prefix("# branch.head ") {
            head = Some(h);
        } else if let Some(o) = line.strip_prefix("# branch.oid ") {
            oid = Some(o);
        } else if line.starts_with("u ") {
            conflict = true;
        } else if !line.is_empty() && !line.starts_with('#') {
            dirty = true;
        }
    }
    let branch = match head? {
        "(detached)" => match oid {
            Some(o) if o != "(initial)" => format!("@{}", &o[..o.len().min(7)]),
            _ => "@detached".to_owned(),
        },
        h => h.to_owned(),
    };
    let state = if conflict { "conflict" } else if dirty { "dirty" } else { "clean" };
    Some(serde_json::json!({ "branch": branch, "state": state }))
}

pub struct Command {
    label: String,
    spec: ExecSpec,
    output: Output,
    key: Option<Template>,
    refresh: Duration,
    timeout: Duration,
    host_env: HostEnv,
    env: Vec<(String, String)>,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    entries: Mutex<HashMap<String, Entry>>,
    finished: Condvar,
}

struct Entry {
    value: Option<Value>,
    finished: Option<Instant>,
    running: bool,
    seen: Instant,
    error: Option<String>,
}

pub(crate) fn millis(v: &Value, field: &str, default: Duration) -> Result<Duration, String> {
    match v.get(field) {
        None => Ok(default),
        Some(ms) => ms.as_u64().filter(|&ms| ms > 0).map(Duration::from_millis).ok_or(format!("{field} must be an integer > 0")),
    }
}

/// Template `key` from segment definition.
pub(crate) fn parse_key(v: &Value) -> Result<Option<Template>, String> {
    match v.get("key") {
        None => Ok(None),
        Some(k) => Template::parse(k.as_str().ok_or("key must be a template string")?).map(Some).map_err(|e| format!("key: {e}")),
    }
}

/// Rendered key for session; empty if no `key` template.
pub(crate) fn render_key(key: &Option<Template>, ctx: &Ctx) -> String {
    key.as_ref().map(|t| t.render(&Ctx { color: false, ..*ctx })).unwrap_or_default()
}

/// Expand `${PLUGIN_ROOT}` and any host-declared aliases in the command and export them in env.
pub(crate) fn plugin_root(shell: &str, root: Option<&Path>, aliases: &[String]) -> (String, Vec<(String, String)>) {
    match root {
        Some(root) => {
            let root = root.display().to_string();
            let mut expanded = shell.replace("${PLUGIN_ROOT}", &root);
            let mut env = vec![("PLUGIN_ROOT".to_owned(), root.clone())];
            for alias in aliases {
                expanded = expanded.replace(&format!("${{{alias}}}"), &root);
                env.push((alias.clone(), root.clone()));
            }
            (expanded, env)
        }
        None => (shell.to_owned(), Vec::new()),
    }
}

/// Рабочий каталог команды: каталог сессии, если он есть на диске.
pub(crate) fn session_cwd(root: &Value) -> Option<PathBuf> {
    ["/workspace/current_dir", "/cwd"]
        .iter()
        .find_map(|p| root.pointer(p)?.as_str())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
}

impl Command {
    /// Command from segment definition; `None` if this is not a command segment.
    pub fn from_json(
        v: &Value,
        label: &str,
        root: Option<&Path>,
        root_aliases: &[String],
        host_env: &HostEnv,
    ) -> Result<Option<Command>, String> {
        let Some(shell) = v.get("command") else { return Ok(None) };
        let (shell, env) = plugin_root(shell.as_str().ok_or("command must be a string")?, root, root_aliases);
        let output = match v.get("output").map(|o| o.as_str()) {
            None | Some(Some("text")) => Output::Text,
            Some(Some("json")) => Output::Json,
            Some(other) => return Err(format!("output must be 'text' or 'json', got {other:?}")),
        };
        Ok(Some(Command {
            label: label.to_owned(),
            spec: ExecSpec::Shell(shell),
            output,
            key: parse_key(v)?,
            refresh: millis(v, "refreshMs", DEFAULT_REFRESH)?,
            timeout: millis(v, "timeoutMs", DEFAULT_TIMEOUT)?,
            host_env: host_env.clone(),
            env,
            shared: Arc::default(),
        }))
    }

    /// Built-in `git` source: repository status in the session working directory.
    pub fn git(v: &Value, label: &str, host_env: &HostEnv) -> Result<Command, String> {
        let key = match parse_key(v)? {
            Some(k) => k,
            None => Template::parse("{workspace.current_dir ?? cwd}").expect("git key"),
        };
        Ok(Command {
            label: label.to_owned(),
            spec: ExecSpec::Git,
            output: Output::Git,
            key: Some(key),
            refresh: millis(v, "refreshMs", DEFAULT_REFRESH)?,
            timeout: millis(v, "timeoutMs", DEFAULT_TIMEOUT)?,
            host_env: host_env.clone(),
            env: vec![("LC_ALL".to_owned(), "C".to_owned()), ("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned())],
            shared: Arc::default(),
        })
    }

    /// Latest cached value for this session's key; refreshes in the background if stale.
    pub fn current(&self, ctx: &Ctx, width: Option<usize>, skip_blocking_first_wait: bool) -> Option<Value> {
        let key = render_key(&self.key, ctx);
        let now = Instant::now();
        let mut entries = self.shared.entries.lock().unwrap();
        entries.retain(|_, e| now.duration_since(e.seen) < FORGET);

        let e = entries.entry(key.clone()).or_insert_with(|| Entry {
            value: None,
            finished: None,
            running: false,
            seen: now,
            error: None,
        });
        e.seen = now;
        let stale = e.finished.is_none_or(|t| now.duration_since(t) >= self.refresh);
        if stale && !e.running {
            e.running = true;
            self.spawn(key.clone(), ctx, width);
        }

        if !skip_blocking_first_wait && e.finished.is_none() {
            let deadline = now + FIRST_WAIT.min(self.timeout);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                entries = self.shared.finished.wait_timeout(entries, left).unwrap().0;
                if entries.get(&key).is_none_or(|e| e.finished.is_some()) {
                    break;
                }
            }
        }
        entries.get(&key).and_then(|e| e.value.clone())
    }

    fn spawn(&self, key: String, ctx: &Ctx, width: Option<usize>) {
        let input = serde_json::to_vec(ctx.root).unwrap_or_default();
        let cwd = session_cwd(ctx.root);
        let mut env: Vec<(String, String)> = self.host_env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        env.extend(self.env.iter().cloned());
        if let Some(w) = width {
            env.push(("STATUSLINE_WIDTH".to_owned(), w.to_string()));
        }
        let (label, spec, timeout, shared) = (self.label.clone(), self.spec.clone(), self.timeout, Arc::clone(&self.shared));
        let output = self.output;

        thread::spawn(move || {
            let result = run(&spec, cwd.as_deref(), &input, &env, timeout).and_then(|text| output.parse(&text));
            let mut entries = shared.entries.lock().unwrap();
            if let Some(e) = entries.get_mut(&key) {
                e.running = false;
                e.finished = Some(Instant::now());
                match result {
                    Ok(value) => {
                        e.value = value;
                        e.error = None;
                    }
                    Err(err) => {
                        if e.error.as_deref() != Some(&err) {
                            eprintln!("statusline: {label} [{key}]: {err}");
                        }
                        e.value = None;
                        e.error = Some(err);
                    }
                }
            }
            shared.finished.notify_all();
        });
    }
}

/// Run shell or built-in git command with stdin; kills the whole process tree on timeout.
fn run(spec: &ExecSpec, cwd: Option<&Path>, input: &[u8], env: &[(String, String)], timeout: Duration) -> Result<String, String> {
    let mut cmd = match spec {
        ExecSpec::Shell(shell) => platform::shell_command(shell),
        ExecSpec::Git => {
            let mut c = Process::new("git");
            c.args(["--no-optional-locks", "status", "--porcelain=v2", "--branch", "--untracked-files=normal"]);
            c
        }
    };
    cmd.envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let (mut child, pg) = platform::spawn_in_group(&mut cmd).map_err(|e| format!("spawn failed: {e}"))?;

    let mut stdin = child.stdin.take().expect("stdin");
    let input = input.to_vec();
    thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let mut stdout = child.stdout.take().expect("stdout");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        let _ = tx.send(out);
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
            Ok(None) => {
                pg.kill();
                let _ = child.wait();
                return Err(format!("timed out after {} ms", timeout.as_millis()));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    let out = rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| "stdout was not closed: command left a background process holding stdout".to_owned())?;
    if !status.success() {
        if matches!(spec, ExecSpec::Git) {
            return Ok(String::new());
        }
        return Err(status.code().map_or_else(|| format!("{status}"), |c| format!("exit code {c}")));
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::Palettes;
    use serde_json::json;

    fn cmd(v: Value) -> Command {
        Command::from_json(&v, "test/cmd", None, &[], &HostEnv::new()).unwrap().unwrap()
    }

    fn current(c: &Command, root: &Value) -> Option<String> {
        let palettes = Palettes::builtin();
        let ctx = Ctx { root, data: None, now: 0.0, color: true, palettes: &palettes, bar: Default::default() };
        c.current(&ctx, Some(7), false).map(|v| v.as_str().unwrap().to_owned())
    }

    fn settle(c: &Command) {
        for _ in 0..1600 {
            if c.shared.entries.lock().unwrap().values().all(|e| !e.running) {
                return;
            }
            thread::sleep(POLL);
        }
        panic!("command did not finish");
    }

    #[test]
    fn output_stdin_env_and_cwd() {
        let dir = std::env::temp_dir();
        let root = json!({ "session_id": "s1", "cwd": dir });
        let script = if cfg!(windows) {
            "powershell -NoProfile -Command \"$in = [Console]::In.ReadToEnd(); $m = if ($in -match 's1') {'s1'} else {''}; Write-Output ($env:STATUSLINE_WIDTH + ' ' + (Get-Location).Path + ' ' + $m)\""
        } else {
            "printf '%s %s ' \"$STATUSLINE_WIDTH\" \"$(pwd -P)\"; grep -o s1"
        };
        let c = cmd(json!({ "command": script, "timeoutMs": 5000 }));
        let _ = current(&c, &root);
        settle(&c);
        let got = current(&c, &root).unwrap();
        let real = crate::platform::strip_verbatim_prefix(dir.canonicalize().unwrap());
        assert_eq!(got.trim_end(), format!("7 {} s1", real.display()));
    }

    #[test]
    fn cached_between_refreshes_and_per_key() {
        let counter = std::env::temp_dir().join(format!("statusline-count-{}", std::process::id()));
        let _ = std::fs::remove_file(&counter);
        let script = if cfg!(windows) {
            format!(
                "powershell -NoProfile -Command \"Add-Content -Path '{}' -Value x; (Get-Content -Path '{}').Count\"",
                counter.display(),
                counter.display()
            )
        } else {
            format!("echo x >> {0}; wc -l < {0} | tr -d ' '", counter.display())
        };
        let c = cmd(json!({
            "command": script,
            "key": "{k}", "refreshMs": 100000, "timeoutMs": 5000
        }));
        let a = json!({ "k": "a" });
        let _ = current(&c, &a);
        settle(&c);
        assert_eq!(current(&c, &a).as_deref().map(str::trim), Some("1"));
        assert_eq!(current(&c, &a).as_deref().map(str::trim), Some("1"));
        let b = json!({ "k": "b" });
        let _ = current(&c, &b);
        settle(&c);
        assert_eq!(current(&c, &b).as_deref().map(str::trim), Some("2"));
        let _ = std::fs::remove_file(&counter);
    }

    #[test]
    fn refreshes_in_background_returning_stale() {
        let script = if cfg!(windows) {
            "powershell -NoProfile -Command \"[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()\""
        } else {
            "date +%s%N"
        };
        let c = cmd(json!({ "command": script, "refreshMs": 20, "timeoutMs": 5000 }));
        let root = json!({});
        let _ = current(&c, &root);
        settle(&c);
        let first = current(&c, &root).unwrap();
        thread::sleep(Duration::from_millis(30));
        assert_eq!(current(&c, &root).unwrap(), first, "stale value returned during refresh");
        settle(&c);
        assert_ne!(current(&c, &root).unwrap(), first);
    }

    #[test]
    fn failures_are_empty_and_fast() {
        let root = json!({});
        let fail_cmd = if cfg!(windows) { "echo boom & exit /b 3" } else { "echo boom; exit 3" };
        assert_eq!(current(&cmd(json!({ "command": fail_cmd })), &root), None);

        let slow_cmd = if cfg!(windows) { "ping -n 6 127.0.0.1 >nul & echo late" } else { "sleep 5; echo late" };
        let slow = cmd(json!({ "command": slow_cmd, "timeoutMs": 300 }));
        let started = Instant::now();
        assert_eq!(current(&slow, &root), None);
        assert!(started.elapsed() < Duration::from_millis(250), "first request waits at most FIRST_WAIT");
        settle(&slow);
        assert!(started.elapsed() < Duration::from_millis(1500), "timed out command is killed");
        assert_eq!(current(&slow, &root), None);
    }

    #[test]
    fn json_output() {
        let root = json!({});
        let ok_cmd = if cfg!(windows) { "echo {\"a\":1}" } else { "echo '{\"a\":1}'" };
        let c = cmd(json!({ "command": ok_cmd, "output": "json" }));
        let palettes = Palettes::builtin();
        let ctx = Ctx { root: &root, data: None, now: 0.0, color: false, palettes: &palettes, bar: Default::default() };
        assert_eq!(c.current(&ctx, None, false), Some(json!({ "a": 1 })));
        let bad = cmd(json!({ "command": "echo nope", "output": "json" }));
        assert_eq!(bad.current(&ctx, None, false), None);
    }

    #[test]
    fn git_status_parsing() {
        let clean = "# branch.oid abc\n# branch.head main\n";
        assert_eq!(parse_git(clean), Some(json!({ "branch": "main", "state": "clean" })));
        let dirty = "# branch.head feat\n1 .M N... 100644 100644 100644 a b f.txt\n? new.txt\n";
        assert_eq!(parse_git(dirty), Some(json!({ "branch": "feat", "state": "dirty" })));
        let conflict = "# branch.head x\nu UU N... 1 2 3 4 a b c f\n";
        assert_eq!(parse_git(conflict).unwrap()["state"], "conflict");
        let detached = "# branch.oid 0123456789abcdef\n# branch.head (detached)\n";
        assert_eq!(parse_git(detached).unwrap()["branch"], "@0123456");
        assert_eq!(parse_git("# branch.oid (initial)\n# branch.head (detached)\n").unwrap()["branch"], "@detached");
        assert_eq!(parse_git(""), None, "not a repository");
    }

    #[test]
    fn git_in_a_real_repo() {
        let dir = std::env::temp_dir().join(format!("statusline-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| Process::new("git").args(args).current_dir(&dir).output().unwrap();
        git(&["init", "-q", "-b", "trunk"]);
        let c = Command::git(&json!({}), "t", &HostEnv::new()).unwrap();
        let root = json!({ "cwd": dir });
        let palettes = Palettes::builtin();
        let ctx = Ctx { root: &root, data: None, now: 0.0, color: false, palettes: &palettes, bar: Default::default() };
        assert_eq!(c.current(&ctx, None, false), Some(json!({ "branch": "trunk", "state": "clean" })));
        let other = json!({ "cwd": std::env::temp_dir() });
        assert_eq!(c.current(&Ctx { root: &other, ..ctx }, None, false), None, "not a repository -> empty");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plugin_root_and_config_errors() {
        let aliases = vec!["CUSTOM_ROOT".to_owned()];
        let c = Command::from_json(
            &json!({ "command": "echo ${PLUGIN_ROOT} ${CUSTOM_ROOT}" }),
            "t",
            Some(Path::new("/p")),
            &aliases,
            &HostEnv::new(),
        ).unwrap().unwrap();
        assert!(matches!(c.spec, ExecSpec::Shell(ref s) if s == "echo /p /p"));
        assert!(c.env.iter().any(|(k, v)| k == "PLUGIN_ROOT" && v == "/p"));
        assert!(c.env.iter().any(|(k, v)| k == "CUSTOM_ROOT" && v == "/p"));
        assert!(Command::from_json(&json!({ "template": "x" }), "t", None, &[], &HostEnv::new()).unwrap().is_none());
        for bad in [
            json!({ "command": 1 }),
            json!({ "command": "x", "output": "yaml" }),
            json!({ "command": "x", "refreshMs": 0 }),
            json!({ "command": "x", "key": "{a" }),
        ] {
            assert!(Command::from_json(&bad, "t", None, &[], &HostEnv::new()).is_err(), "{bad}");
        }
    }
}
