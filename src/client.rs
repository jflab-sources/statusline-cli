// Thin client: normalizes host input, sends RenderRequest over daemon socket, formats output.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::hosts::HostAdapter;
use crate::platform::{self, IpcStream};
use crate::protocol::{RenderRequest, RenderResponse};
use crate::{paths, protocol};

const IO_TIMEOUT: Duration = Duration::from_millis(300);
const START_WAIT: Duration = Duration::from_millis(500);
const START_POLL: Duration = Duration::from_millis(5);
const STOP_WAIT: Duration = Duration::from_millis(500);
const LEGACY_PROBE_WAIT: Duration = Duration::from_millis(120);

pub fn render_via_daemon(req: &RenderRequest) -> Option<RenderResponse> {
    let body = serde_json::to_vec(req).ok()?;
    let socket = paths::socket();
    let stream = IpcStream::connect(&socket).ok().or_else(|| start_and_connect(&socket))?;
    let reply = exchange(stream, "render", &body).ok()?;
    if !reply.is_empty() {
        return serde_json::from_slice(&reply).ok();
    }
    if !stop_legacy_v1(&socket, STOP_WAIT) {
        return None;
    }
    let stream = start_and_connect(&socket)?;
    let reply = exchange(stream, "render", &body).ok()?;
    if reply.is_empty() {
        return None;
    }
    serde_json::from_slice(&reply).ok()
}

pub fn run(adapter: &'static dyn HostAdapter) -> i32 {
    let mut raw_bytes = Vec::new();
    let _ = io::stdin().read_to_end(&mut raw_bytes);
    let Ok(raw) = serde_json::from_slice::<Value>(&raw_bytes) else {
        return 0;
    };

    let env = adapter.collect_env();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let input = adapter.normalize_input(raw, &env, now);
    let color = std::env::var_os("NO_COLOR").is_none();
    let req = RenderRequest { host: adapter.id().to_owned(), input, color, env };

    if let Some(resp) = render_via_daemon(&req) {
        let mut line = resp.parts.join(&resp.separator).into_bytes();
        line.push(b'\n');
        let _ = io::stdout().write_all(&line);
    }
    0
}

pub fn stop() -> i32 {
    stop_at(&paths::socket())
}

pub fn stop_at(socket: &Path) -> i32 {
    match IpcStream::connect(socket) {
        Ok(stream) => match exchange(stream, "stop", &[]) {
            Ok(reply) => {
                let stopped = if reply == protocol::STOP_ACK {
                    wait_stopped(socket, STOP_WAIT)
                } else {
                    wait_stopped(socket, LEGACY_PROBE_WAIT) || stop_legacy_v1(socket, STOP_WAIT)
                };
                if stopped {
                    0
                } else {
                    eprintln!("statusline: daemon did not stop");
                    1
                }
            }
            Err(e) => {
                eprintln!("statusline: {e}");
                1
            }
        },
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
            eprintln!("statusline: daemon is not running");
            0
        }
        Err(e) => {
            eprintln!("statusline: {e}");
            1
        }
    }
}

pub fn restart() -> i32 {
    if stop() != 0 {
        return 1;
    }
    let socket = paths::socket();
    for _ in 0..2 {
        if let Some(stream) = start_and_connect(&socket)
            && let Ok(reply) = exchange(stream, "version", &[])
            && reply == crate::VERSION.as_bytes()
        {
            println!("statusline daemon {} started", crate::VERSION);
            return 0;
        }
    }
    eprintln!("statusline: daemon did not respond after restart");
    1
}

fn exchange(stream: IpcStream, command: &str, body: &[u8]) -> io::Result<Vec<u8>> {
    exchange_header(stream, &protocol::header(command), body)
}

fn exchange_header(mut stream: IpcStream, header: &str, body: &[u8]) -> io::Result<Vec<u8>> {
    stream.set_timeouts(IO_TIMEOUT)?;
    let mut request = header.as_bytes().to_vec();
    request.extend_from_slice(body);
    stream.write_request(&request)?;
    stream.read_message()
}

fn lock_is_free(socket: &Path) -> bool {
    let lock_path = socket.with_extension("lock");
    if !lock_path.exists() {
        return true;
    }
    let Ok(file) = OpenOptions::new().write(true).open(&lock_path) else {
        return true;
    };
    platform::try_lock_exclusive(&file)
}

fn is_socket_down(socket: &Path) -> bool {
    !platform::endpoint_exists(socket)
        || matches!(
            IpcStream::connect(socket),
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
        )
}

fn wait_stopped(socket: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !platform::endpoint_exists(socket) && lock_is_free(socket) {
            return true;
        }
        sleep(START_POLL);
    }
    is_socket_down(socket) && lock_is_free(socket)
}

fn stop_legacy_v1(socket: &Path, timeout: Duration) -> bool {
    match IpcStream::connect(socket) {
        Ok(stream) => {
            let _ = exchange_header(stream, &protocol::legacy_v1_header("stop"), &[]);
            wait_stopped(socket, timeout)
        }
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
            wait_stopped(socket, timeout)
        }
        Err(_) => false,
    }
}

fn start_and_connect(socket: &Path) -> Option<IpcStream> {
    let exe = std::env::current_exe().ok()?;
    let _ = std::fs::create_dir_all(paths::dir());
    let log = OpenOptions::new().create(true).append(true).open(paths::log()).ok();
    let mut cmd = Command::new(exe);
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log.map_or_else(Stdio::null, Stdio::from));
    platform::detach_daemon_process(&mut cmd);
    cmd.spawn().ok()?;

    let deadline = Instant::now() + START_WAIT;
    loop {
        if let Ok(stream) = IpcStream::connect(socket) {
            return Some(stream);
        }
        if Instant::now() >= deadline {
            return None;
        }
        sleep(START_POLL);
    }
}
