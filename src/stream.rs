// Stream segment: long-lived child process pushing state snapshots over stdout.
// Contract for stream authors: docs/stream-api.md.
//
//   { "id": "index", "width": 15,
//     "stream": "\"${PLUGIN_ROOT}/bin/ai-index\" watch",
//     "key": "{workspace.current_dir ?? cwd}", "idleMs": 300000, "template": "{data}" }

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{ChildStdin, Command as Process, Stdio};
use std::sync::{Arc, Condvar, Mutex, Once, Weak};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::command::{FIRST_WAIT, millis, parse_key, plugin_root, render_key, session_cwd};
use crate::hosts::{AgentProviderProgram, HostAdapter, HostEnv};
use crate::platform::{self, ProcessGroup};
use crate::template::{Ctx, Template};

const DEFAULT_IDLE: Duration = Duration::from_secs(5 * 60);
const KILL_GRACE: Duration = Duration::from_secs(2);
const STABLE: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const MAX_SWEEP: Duration = Duration::from_secs(10);
/// Мёртвый ключ без запросов — забыть вместе со счётчиком неудач.
const FORGET: Duration = Duration::from_secs(10 * 60);
/// Снимок длиннее — отбрасывается целиком.
pub(crate) const MAX_LINE: usize = 64 * 1024;

/// All live stream process groups: daemon terminates them on exit.
static RUNNING: Mutex<Vec<ProcessGroup>> = Mutex::new(Vec::new());

/// Terminate all live stream processes (daemon exit).
pub fn stop_all() {
    for pg in RUNNING.lock().unwrap().iter() {
        pg.terminate();
    }
}

pub struct Stream {
    label: String,
    program: AgentProviderProgram,
    key: Option<Template>,
    idle: Duration,
    host_env: HostEnv,
    env: Vec<(String, String)>,
    shared: Arc<Shared>,
    reaper: Once,
}

#[derive(Default)]
struct Shared {
    procs: Mutex<HashMap<String, Proc>>,
    changed: Condvar,
}

struct Proc {
    value: Option<Value>,
    /// Текущий процесс уже прислал снимок (или вышел) — первого ждать нечего.
    first: bool,
    seen: Instant,
    /// Номер запуска: события прежнего процесса не трогают нового.
    generation: u64,
    running: Option<Running>,
    stopping: bool,
    failures: u32,
    retry_at: Option<Instant>,
}

struct Running {
    pg: ProcessGroup,
    started: Instant,
    /// Kept open: closes with daemon so child observes EOF.
    _stdin: ChildStdin,
}

fn backoff(failures: u32) -> Duration {
    Duration::from_secs(1u64 << failures.saturating_sub(1).min(6)).min(MAX_BACKOFF)
}

/// Строка stdout → снимок: JSON (null, {}, "" — пусто) или текст как есть.
fn parse_line(line: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(line);
    let text = text.trim_end_matches(['\n', '\r']);
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Null) => None,
        Ok(Value::Object(m)) if m.is_empty() => None,
        Ok(Value::String(s)) if s.is_empty() => None,
        Ok(v) => Some(v),
        Err(_) if text.trim().is_empty() => None,
        Err(_) => Some(Value::String(text.to_owned())),
    }
}

impl Stream {
    /// Stream from segment definition; `None` if this is not a stream segment.
    pub fn from_json(
        v: &Value,
        label: &str,
        root: Option<&Path>,
        root_aliases: &[String],
        host_env: &HostEnv,
    ) -> Result<Option<Stream>, String> {
        let Some(shell) = v.get("stream") else { return Ok(None) };
        let (shell, env) = plugin_root(shell.as_str().ok_or("stream must be a string")?, root, root_aliases);
        Ok(Some(Self::new(
            label,
            AgentProviderProgram::Shell(shell),
            host_env.clone(),
            env,
            parse_key(v)?,
            millis(v, "idleMs", DEFAULT_IDLE)?,
        )))
    }

    /// Agent provider stream bound to the active parent thread.
    pub fn agent_provider(
        v: &Value,
        label: &str,
        adapter: &dyn HostAdapter,
        root: Option<&Path>,
        root_aliases: &[String],
        host_env: &HostEnv,
    ) -> Result<Self, String> {
        let (program, env) = match (v.get("builtin"), v.get("stream").and_then(Value::as_str)) {
            (Some(builtin), None) => {
                let name = builtin.as_str().ok_or_else(|| format!("{label}: agentProvider.builtin must be a string"))?;
                adapter
                    .builtin_agent_provider(name)
                    .ok_or_else(|| format!("{label}: unknown builtin agentProvider '{name}'"))??
            }
            (None, Some(shell)) if !shell.trim().is_empty() => {
                let (shell, env) = plugin_root(shell, root, root_aliases);
                (AgentProviderProgram::Shell(shell), env)
            }
            _ => return Err(format!("{label}: agentProvider requires 'stream' or a supported 'builtin'")),
        };
        let key = Template::parse("{session_id}").expect("agent provider key");
        Ok(Self::new(label, program, host_env.clone(), env, Some(key), millis(v, "idleMs", Duration::from_secs(10))?))
    }

    fn new(
        label: &str,
        program: AgentProviderProgram,
        host_env: HostEnv,
        env: Vec<(String, String)>,
        key: Option<Template>,
        idle: Duration,
    ) -> Self {
        Stream {
            label: label.to_owned(),
            program,
            key,
            idle,
            host_env,
            env,
            shared: Arc::default(),
            reaper: Once::new(),
        }
    }

    /// Latest snapshot for this session key; starts the process if absent.
    pub fn current(&self, ctx: &Ctx, width: Option<usize>, skip_blocking_first_wait: bool) -> Option<Value> {
        let key = render_key(&self.key, ctx);
        self.start_reaper();
        let now = Instant::now();
        let mut procs = self.shared.procs.lock().unwrap();
        let p = procs.entry(key.clone()).or_insert_with(|| Proc {
            value: None,
            first: false,
            seen: now,
            generation: 0,
            running: None,
            stopping: false,
            failures: 0,
            retry_at: None,
        });
        p.seen = now;
        if p.running.is_none() && p.retry_at.is_none_or(|t| now >= t) {
            self.start(&key, p, ctx, width);
        }

        if !skip_blocking_first_wait && p.running.is_some() && !p.first {
            let deadline = now + FIRST_WAIT;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                procs = self.shared.changed.wait_timeout(procs, left).unwrap().0;
                if procs.get(&key).is_none_or(|p| p.first) {
                    break;
                }
            }
        }
        procs.get(&key).and_then(|p| p.value.clone())
    }

    fn start(&self, key: &str, p: &mut Proc, ctx: &Ctx, width: Option<usize>) {
        p.generation += 1;
        p.value = None;
        p.first = false;
        p.stopping = false;

        let mut cmd = match &self.program {
            AgentProviderProgram::Shell(shell) => platform::shell_command(shell),
            AgentProviderProgram::Direct { exe, args } => {
                let mut c = Process::new(exe);
                c.args(args);
                c
            }
        };
        cmd.envs(self.host_env.iter().map(|(k, v)| (k, v)))
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .env("STATUSLINE_KEY", key)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(w) = width {
            cmd.env("STATUSLINE_WIDTH", w.to_string());
        }
        if let Some(dir) = session_cwd(ctx.root) {
            cmd.current_dir(dir);
        }
        let (mut child, pg) = match platform::spawn_in_group(&mut cmd) {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("statusline: {} [{key}]: spawn failed: {e}", self.label);
                p.failures += 1;
                p.retry_at = Some(Instant::now() + backoff(p.failures));
                return;
            }
        };
        let pg_id = pg.id();
        RUNNING.lock().unwrap().push(pg.clone());
        p.running = Some(Running { pg, started: Instant::now(), _stdin: child.stdin.take().expect("stdin") });

        let stderr = child.stderr.take().expect("stderr");
        let (label, k) = (self.label.clone(), key.to_owned());
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("statusline: {label} [{k}]: {line}");
            }
        });

        let stdout = child.stdout.take().expect("stdout");
        let (label, key, generation, shared) = (self.label.clone(), key.to_owned(), p.generation, Arc::clone(&self.shared));
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            loop {
                line.clear();
                match (&mut reader).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if line.len() > MAX_LINE {
                    let _ = reader.skip_until(b'\n');
                    eprintln!("statusline: {label} [{key}]: dropped snapshot exceeding {MAX_LINE} bytes");
                    continue;
                }
                let snapshot = parse_line(&line);
                let mut procs = shared.procs.lock().unwrap();
                if let Some(p) = procs.get_mut(&key).filter(|p| p.generation == generation) {
                    p.value = snapshot;
                    p.first = true;
                }
                drop(procs);
                shared.changed.notify_all();
            }

            let status = child.wait();
            RUNNING.lock().unwrap().retain(|g| g.id() != pg_id);
            let mut procs = shared.procs.lock().unwrap();
            if let Some(p) = procs.get_mut(&key).filter(|p| p.generation == generation) {
                let lived = p.running.take().map_or(Duration::ZERO, |r| r.started.elapsed());
                if p.stopping {
                    procs.remove(&key);
                } else {
                    let status = status.map_or_else(|e| e.to_string(), |s| s.to_string());
                    if lived >= STABLE {
                        p.failures = 0;
                    }
                    p.failures += 1;
                    let delay = backoff(p.failures);
                    p.retry_at = Some(Instant::now() + delay);
                    p.value = None;
                    p.first = true;
                    eprintln!("statusline: {label} [{key}]: exited ({status}), restarting in {}s", delay.as_secs());
                }
            }
            drop(procs);
            shared.changed.notify_all();
        });
    }

    /// Фоновая уборка: процессы ключей, которые давно не запрашивали, — остановить.
    /// Живёт, пока жив сегмент (слабая ссылка).
    fn start_reaper(&self) {
        self.reaper.call_once(|| {
            let (shared, idle, label) = (Arc::downgrade(&self.shared), self.idle, self.label.clone());
            let period = (idle / 2).clamp(Duration::from_millis(10), MAX_SWEEP);
            thread::spawn(move || {
                loop {
                    thread::sleep(period);
                    let Some(shared) = Weak::upgrade(&shared) else { return };
                    sweep(&shared, idle, &label);
                }
            });
        });
    }
}

/// Сегмент убран из конфигов (или изменён) — его процессы больше не нужны.
impl Drop for Stream {
    fn drop(&mut self) {
        let mut procs = self.shared.procs.lock().unwrap();
        for p in procs.values_mut() {
            if let Some(r) = &p.running {
                p.stopping = true;
                r.pg.terminate();
            }
        }
    }
}

fn sweep(shared: &Shared, idle: Duration, label: &str) {
    let now = Instant::now();
    let mut procs = shared.procs.lock().unwrap();
    procs.retain(|_, p| p.running.is_some() || now.duration_since(p.seen) < FORGET);
    for (key, p) in procs.iter_mut() {
        let Some(r) = &p.running else { continue };
        if p.stopping || now.duration_since(p.seen) < idle {
            continue;
        }
        p.stopping = true;
        let pg = r.pg.clone();
        let pg_id = pg.id();
        eprintln!("statusline: {label} [{key}]: idle for {}s, stopping", idle.as_secs());
        pg.terminate();
        thread::spawn(move || {
            thread::sleep(KILL_GRACE);
            if RUNNING.lock().unwrap().iter().any(|g| g.id() == pg_id) {
                pg.kill();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::Palettes;
    use serde_json::json;

    fn stream(v: Value) -> Stream {
        Stream::from_json(&v, "test/stream", None, &[], &HostEnv::new()).unwrap().unwrap()
    }

    fn current(s: &Stream, root: &Value) -> Option<Value> {
        let palettes = Palettes::builtin();
        let ctx = Ctx { root, data: None, now: 0.0, color: false, palettes: &palettes, bar: Default::default() };
        s.current(&ctx, Some(9), false)
    }

    fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        for _ in 0..600 {
            if ok() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for: {what}");
    }

    #[test]
    fn snapshots() {
        assert_eq!(parse_line(b"{\"a\":1}\n"), Some(json!({ "a": 1 })));
        assert_eq!(parse_line(b"  plain text \r\n"), Some(json!("  plain text ")));
        assert_eq!(parse_line(b"\"text\"\n"), Some(json!("text")));
        for empty in [&b"null\n"[..], b"{}\n", b"\"\"\n", b"\n", b"   \n"] {
            assert_eq!(parse_line(empty), None);
        }
    }

    #[test]
    fn latest_snapshot_wins_and_env() {
        let script = if cfg!(windows) {
            "powershell -NoProfile -Command \"Write-Output ('{\\\"n\\\":1,\\\"key\\\":\\\"' + $env:STATUSLINE_KEY + '\\\",\\\"w\\\":' + $env:STATUSLINE_WIDTH + '}'); Start-Sleep -Milliseconds 150; Write-Output '{\\\"n\\\":2}'; Start-Sleep -Seconds 30\""
        } else {
            "echo \"{\\\"n\\\":1,\\\"key\\\":\\\"$STATUSLINE_KEY\\\",\\\"w\\\":$STATUSLINE_WIDTH}\"; sleep 0.1; echo '{\"n\":2}'; exec sleep 30"
        };
        let s = stream(json!({
            "stream": script,
            "key": "{k}"
        }));
        let root = json!({ "k": "a" });
        wait_for("first snapshot", || current(&s, &root) == Some(json!({ "n": 1, "key": "a", "w": 9 })));
        wait_for("second snapshot", || current(&s, &root) == Some(json!({ "n": 2 })));
        assert_eq!(s.shared.procs.lock().unwrap().len(), 1, "one process per key");
        current(&s, &json!({ "k": "b" }));
        assert_eq!(s.shared.procs.lock().unwrap().len(), 2, "separate process for another key");
        stop(&s);
    }

    #[test]
    fn exit_clears_and_restarts_with_backoff() {
        let runs = std::env::temp_dir().join(format!("statusline-stream-{}", std::process::id()));
        let _ = std::fs::remove_file(&runs);
        let script = if cfg!(windows) {
            format!(
                "powershell -NoProfile -Command \"Add-Content -Path '{}' -Value run; Write-Output alive; Start-Sleep -Milliseconds 300\"",
                runs.display()
            )
        } else {
            format!("echo run >> {}; echo alive; sleep 0.3", runs.display())
        };
        let s = stream(json!({ "stream": script }));
        let root = json!({});
        wait_for("initial alive", || current(&s, &root) == Some(json!("alive")));
        wait_for("process exit", || s.shared.procs.lock().unwrap().values().all(|p| p.running.is_none()));
        assert_eq!(current(&s, &root), None, "snapshot cleared on exit");
        assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), 1, "no restart before backoff");
        thread::sleep(Duration::from_millis(1100));
        wait_for("restarts after backoff", || current(&s, &root) == Some(json!("alive")));
        let _ = std::fs::remove_file(&runs);
    }

    #[test]
    fn idle_process_is_stopped() {
        let cmd = if cfg!(windows) { "echo up& ping -n 30 127.0.0.1 >nul" } else { "echo up; exec sleep 30" };
        let s = stream(json!({ "stream": cmd, "idleMs": 100 }));
        let root = json!({});
        assert_eq!(current(&s, &root), Some(json!("up")));
        let pg_id = s.shared.procs.lock().unwrap().values().next().unwrap().running.as_ref().unwrap().pg.id();
        wait_for("idle stop", || s.shared.procs.lock().unwrap().is_empty());
        assert!(!RUNNING.lock().unwrap().iter().any(|g| g.id() == pg_id));
        #[cfg(unix)]
        assert_ne!(unsafe { libc::kill(pg_id as i32, 0) }, 0, "process should be gone");
    }

    #[test]
    fn drop_stops_processes() {
        let cmd = if cfg!(windows) { "echo up& ping -n 30 127.0.0.1 >nul" } else { "echo up; exec sleep 30" };
        let s = stream(json!({ "stream": cmd }));
        assert_eq!(current(&s, &json!({})), Some(json!("up")));
        let pg_id = s.shared.procs.lock().unwrap().values().next().unwrap().running.as_ref().unwrap().pg.id();
        drop(s);
        wait_for("drop stop", || !RUNNING.lock().unwrap().iter().any(|g| g.id() == pg_id));
    }

    #[test]
    fn config() {
        let s = Stream::from_json(&json!({ "stream": "${PLUGIN_ROOT}/x watch" }), "t", Some(Path::new("/p")), &[], &HostEnv::new())
            .unwrap()
            .unwrap();
        assert!(matches!(s.program, AgentProviderProgram::Shell(ref cmd) if cmd == "/p/x watch"));
        assert!(Stream::from_json(&json!({ "command": "x" }), "t", None, &[], &HostEnv::new()).unwrap().is_none());
        assert!(Stream::from_json(&json!({ "stream": "x", "idleMs": 0 }), "t", None, &[], &HostEnv::new()).is_err());
    }

    fn stop(s: &Stream) {
        for p in s.shared.procs.lock().unwrap().values() {
            if let Some(r) = &p.running {
                r.pg.kill();
            }
        }
    }
}
