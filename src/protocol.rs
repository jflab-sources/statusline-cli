// Client -> daemon socket protocol (one connection per request):
//
//   request:  "statusline/2 <build id> <command>\n" + body, then client closes write half
//   response: command output bytes, then daemon closes connection
//
// Commands:
//   - "render": body is JSON RenderRequest; response is JSON RenderResponse
//   - "version": empty body; response is VERSION string
//   - "stop": empty body; shuts down daemon
//
// Build id is <version>+<exe mtime>: if a daemon sees a mismatched build id,
// it answers and exits so the next call spawns the updated daemon.

use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agents::Agent;
use crate::hosts::HostEnv;

pub const MAGIC: &str = "statusline/2";
pub const MAGIC_PREFIX: &str = "statusline/";
pub const LEGACY_MAGIC_V1: &str = "statusline/1";
pub const STOP_ACK: &[u8] = b"ok";

#[derive(Debug, Serialize, Deserialize)]
pub struct RenderRequest {
    pub host: String,
    pub input: Value,
    pub color: bool,
    pub env: HostEnv,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RenderResponse {
    pub parts: Vec<String>,
    pub separator: String,
    pub agents: Vec<Agent>,
}

pub fn build_id() -> String {
    let mtime = std::env::current_exe()
        .and_then(std::fs::metadata)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    format!("{}+{mtime}", crate::VERSION)
}

pub fn header(command: &str) -> String {
    format!("{MAGIC} {} {command}\n", build_id())
}

pub fn legacy_v1_header(command: &str) -> String {
    format!("{LEGACY_MAGIC_V1} {} {command}\n", build_id())
}

#[derive(Debug, PartialEq)]
pub struct Request<'a> {
    pub build_id: &'a str,
    pub command: &'a str,
    pub body: &'a [u8],
}

#[derive(Debug, PartialEq)]
pub enum Parsed<'a> {
    Current(Request<'a>),
    OtherVersion { magic: &'a str, build_id: &'a str, command: &'a str },
}

pub fn parse_any(raw: &[u8]) -> Option<Parsed<'_>> {
    let nl = raw.iter().position(|&b| b == b'\n')?;
    let head = std::str::from_utf8(&raw[..nl]).ok()?;
    let mut parts = head.split(' ');
    let magic = parts.next()?;
    if !magic.strip_prefix(MAGIC_PREFIX).is_some_and(|v| !v.is_empty()) {
        return None;
    }
    let build_id = parts.next().filter(|s| !s.is_empty())?;
    let command = parts.next().filter(|s| !s.is_empty())?;
    if magic == MAGIC {
        Some(Parsed::Current(Request { build_id, command, body: &raw[nl + 1..] }))
    } else {
        Some(Parsed::OtherVersion { magic, build_id, command })
    }
}

#[cfg(test)]
pub fn parse(raw: &[u8]) -> Option<Request<'_>> {
    match parse_any(raw)? {
        Parsed::Current(req) => Some(req),
        Parsed::OtherVersion { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_header_and_body() {
        let raw = b"statusline/2 0.1.0+42 render\n{\"a\":1}";
        assert_eq!(
            parse(raw),
            Some(Request { build_id: "0.1.0+42", command: "render", body: b"{\"a\":1}" })
        );
        assert_eq!(
            parse_any(raw),
            Some(Parsed::Current(Request { build_id: "0.1.0+42", command: "render", body: b"{\"a\":1}" }))
        );
    }

    #[test]
    fn parses_other_statusline_versions() {
        assert_eq!(
            parse_any(b"statusline/1 0.1.0+42 stop\n"),
            Some(Parsed::OtherVersion { magic: "statusline/1", build_id: "0.1.0+42", command: "stop" })
        );
        assert_eq!(
            parse_any(b"statusline/3 0.2.0+99 render\n{}"),
            Some(Parsed::OtherVersion { magic: "statusline/3", build_id: "0.2.0+99", command: "render" })
        );
    }

    #[test]
    fn rejects_foreign_magic() {
        assert_eq!(parse(b"statusline/1 0.1.0+42 render\n{}"), None);
        assert_eq!(parse_any(b"other/1 x render\n{}"), None);
        assert_eq!(parse_any(b"statusline/ x render\n{}"), None);
        assert_eq!(parse_any(b"statusline/2  render\n{}"), None);
        assert_eq!(parse_any(b"statusline/2 x \n{}"), None);
        assert_eq!(parse_any(b"no newline"), None);
    }
}
