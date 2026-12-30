// Agent-agnostic statusline daemon: one per user (flock on daemon.lock), listening on daemon.sock.
// Exits on idle timeout (JFLAB_STATUSLINE_IDLE_SECS, default 30m), `stop`, or mismatched build id.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::discovery::Registry;
use crate::hosts::{HostAdapter, HostEnv};
use crate::platform::{self, IpcListener, IpcStream};
use crate::protocol::RenderRequest;
use crate::{paths, protocol};

const IO_TIMEOUT: Duration = Duration::from_millis(500);
const IDLE_CHECK: Duration = Duration::from_secs(30);
const DEFAULT_IDLE: Duration = Duration::from_secs(30 * 60);

static LAST_REQUEST: Mutex<Option<Instant>> = Mutex::new(None);
static REGISTRIES: OnceLock<Mutex<HashMap<(String, HostEnv), Arc<Registry>>>> = OnceLock::new();

fn registry_for(adapter: &'static dyn HostAdapter, env: &HostEnv) -> Arc<Registry> {
    let map = REGISTRIES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap();
    let key = (adapter.id().to_owned(), env.clone());
    Arc::clone(
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(Registry::new(adapter, paths::root(), env.clone()))),
    )
}

pub fn run() -> i32 {
    platform::daemonize_current_process();

    let dir = paths::dir();
    if let Err(e) = platform::create_private_dir(&dir) {
        eprintln!("statusline daemon: {}: {e}", dir.display());
        return 1;
    }
    let Some(_lock) = acquire_lock() else {
        return 0; // another daemon is already running
    };

    let socket = paths::socket();
    let listener = match IpcListener::bind(&socket) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("statusline daemon: {}: {e}", socket.display());
            return 1;
        }
    };
    log(&format!("started, pid {}", std::process::id()));

    touch();
    thread::spawn(idle_watch);

    let own_build = protocol::build_id();
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        touch();
        let own_build = own_build.clone();
        thread::spawn(move || handle(stream, &own_build));
    }
    0
}

fn handle(mut stream: IpcStream, own_build: &str) {
    let _ = stream.set_timeouts(IO_TIMEOUT);
    let Ok(raw) = stream.read_message() else {
        return;
    };
    let req = match protocol::parse_any(&raw) {
        Some(protocol::Parsed::Current(req)) => req,
        Some(protocol::Parsed::OtherVersion { magic, build_id, command }) => {
            if command == "stop" {
                let _ = stream.write_reply(protocol::STOP_ACK);
            }
            drop(stream);
            shutdown(&format!("client protocol mismatch ({magic}, build {build_id}), exiting"));
        }
        None => return,
    };

    match req.command {
        "render" => {
            let reply = match serde_json::from_slice::<RenderRequest>(req.body) {
                Ok(render_req) => match crate::hosts::by_id(&render_req.host) {
                    Some(adapter) => {
                        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
                        let project = render_req.input.pointer("/workspace/project_dir").and_then(Value::as_str).map(Path::new);
                        let reg = registry_for(adapter, &render_req.env);
                        let resp = reg.line(project).render_structured(
                            render_req.input,
                            now,
                            render_req.color,
                            &adapter.render_options(),
                        );
                        serde_json::to_vec(&resp).unwrap_or_default()
                    }
                    None => Vec::new(),
                },
                Err(_) => Vec::new(),
            };
            let _ = stream.write_reply(&reply);
        }
        "version" => { let _ = stream.write_reply(crate::VERSION.as_bytes()); }
        "stop" => {
            let _ = stream.write_reply(protocol::STOP_ACK);
            drop(stream);
            shutdown("stopped by stop command");
        }
        _ => {}
    }
    drop(stream);

    if req.build_id != own_build {
        shutdown(&format!("client build mismatch ({}), exiting", req.build_id));
    }
}

fn acquire_lock() -> Option<File> {
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(paths::lock()).ok()?;
    platform::try_lock_exclusive(&file).then_some(file)
}

fn touch() {
    *LAST_REQUEST.lock().unwrap() = Some(Instant::now());
}

fn idle_timeout() -> Duration {
    std::env::var("JFLAB_STATUSLINE_IDLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(DEFAULT_IDLE, Duration::from_secs)
}

fn idle_watch() {
    let idle = idle_timeout();
    loop {
        thread::sleep(IDLE_CHECK.min(idle));
        let last = LAST_REQUEST.lock().unwrap().unwrap_or_else(Instant::now);
        if last.elapsed() >= idle {
            shutdown("idle timeout reached, exiting");
        }
    }
}

fn shutdown(reason: &str) -> ! {
    // Remove socket before exiting so the next client immediately spawns a new daemon.
    platform::remove_endpoint(&paths::socket());
    crate::stream::stop_all();
    log(reason);
    std::process::exit(0);
}

fn log(msg: &str) {
    eprintln!("{} statusline daemon: {msg}", unix_time());
}

fn unix_time() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
