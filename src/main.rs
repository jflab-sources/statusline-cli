// statusline — multi-agent statusline daemon and host clients (Claude Code, Antigravity CLI, Codex CLI).

mod agents;
mod cache;
mod cli;
mod client;
mod command;
mod daemon;
mod discovery;
mod filters;
mod hosts;
mod paths;
mod platform;
mod protocol;
mod segments;
mod stream;
mod style;
mod template;
mod update;
mod width;

/// Binary version: release tag (build.sh: JFLAB_STATUSLINE_VERSION), otherwise Cargo.toml.
pub const VERSION: &str = match option_env!("JFLAB_STATUSLINE_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};

const USAGE: &str = "\
statusline — multi-agent status line for Claude Code, Antigravity CLI (agy), and Codex CLI

Usage:
  statusline --host=<claude|agy|codex>                     render status line for session JSON on stdin
  statusline --mcp --host=codex                            run stdio MCP server backed by the shared daemon
  statusline --host=<claude|agy> install [--refresh N]     register statusLine in host settings.json (claude default refresh: 2s, 0 disables)
  statusline --host=<claude|agy> uninstall                 restore previous statusLine in host settings.json
  statusline --host=<claude|agy|codex> segments [--project DIR]
  statusline --host=<claude|agy|codex> enable <key>...
  statusline --host=<claude|agy|codex> disable <key>...
  statusline daemon                                        run the shared background daemon
  statusline restart                                       restart daemon and verify version
  statusline stop                                          stop daemon (auto-starts on next render)
  statusline update [--check] [--force] [--version TAG]    update binary from GitHub Releases
  statusline --version                                     print version
  statusline --help                                        print this help

Environment variables:
  JFLAB_STATUSLINE_DIR         override daemon runtime dir (default: ~/.jflab-ai/statusline/run)
  JFLAB_STATUSLINE_IDLE_SECS   daemon idle exit timeout in seconds (default: 1800)
  JFLAB_STATUSLINE_REPO        override GitHub repo for updates (default: jflab-sources/statusline-cli)
";

struct ParsedArgs {
    host: Option<String>,
    mcp: bool,
    rest: Vec<String>,
}

fn parse_args(raw: impl Iterator<Item = String>) -> Result<ParsedArgs, String> {
    let mut host = None;
    let mut mcp = false;
    let mut rest = Vec::new();
    let mut it = raw.peekable();
    while let Some(arg) = it.next() {
        if let Some(val) = arg.strip_prefix("--host=") {
            if val.is_empty() {
                return Err(format!("--host requires a value ({})", hosts::HOST_NAMES));
            }
            host = Some(val.to_owned());
        } else if arg == "--host" {
            let val = it.next().ok_or_else(|| format!("--host requires a value ({})", hosts::HOST_NAMES))?;
            host = Some(val);
        } else if arg == "--mcp" {
            mcp = true;
        } else {
            rest.push(arg);
        }
    }
    Ok(ParsedArgs { host, mcp, rest })
}

fn require_host(host: Option<&str>) -> Result<&'static dyn hosts::HostAdapter, i32> {
    let Some(id) = host else {
        eprintln!("statusline: --host=<{}> is required", hosts::HOST_NAMES);
        return Err(2);
    };
    hosts::by_id(id).ok_or_else(|| {
        eprintln!("statusline: unknown host '{id}' (expected {})", hosts::HOST_NAMES);
        2
    })
}

fn main() {
    update::cleanup_old_binary();
    let parsed = match parse_args(std::env::args().skip(1)) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("statusline: {e}");
            std::process::exit(2);
        }
    };

    let cmd = parsed.rest.first().map(String::as_str);
    let sub_args = parsed.rest.get(1..).unwrap_or_default();

    let code = match cmd {
        Some("--help" | "-h" | "help") => {
            print!("{USAGE}");
            0
        }
        Some("--version" | "-V") => {
            println!("statusline {VERSION}");
            0
        }
        Some("daemon") if !parsed.mcp && sub_args.is_empty() => daemon::run(),
        Some("restart") if !parsed.mcp && sub_args.is_empty() => client::restart(),
        Some("stop") if !parsed.mcp && sub_args.is_empty() => client::stop(),
        Some("update") if !parsed.mcp => update::run(sub_args),
        None if parsed.mcp => match require_host(parsed.host.as_deref()) {
            Ok(adapter) => match adapter.run_mcp() {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("statusline: {e}");
                    2
                }
            },
            Err(code) => code,
        },
        None => match require_host(parsed.host.as_deref()) {
            Ok(adapter) => client::run(adapter),
            Err(code) => code,
        },
        Some("segments") if !parsed.mcp => match require_host(parsed.host.as_deref()) {
            Ok(adapter) => cli::segments(adapter, sub_args),
            Err(code) => code,
        },
        Some("enable") if !parsed.mcp => match require_host(parsed.host.as_deref()) {
            Ok(adapter) => cli::toggle(adapter, sub_args, true),
            Err(code) => code,
        },
        Some("disable") if !parsed.mcp => match require_host(parsed.host.as_deref()) {
            Ok(adapter) => cli::toggle(adapter, sub_args, false),
            Err(code) => code,
        },
        Some("install") if !parsed.mcp => match require_host(parsed.host.as_deref()) {
            Ok(adapter) => adapter.install(sub_args),
            Err(code) => code,
        },
        Some("uninstall") if !parsed.mcp => match require_host(parsed.host.as_deref()) {
            Ok(adapter) => adapter.uninstall(),
            Err(code) => code,
        },
        Some(other) if !parsed.mcp => {
            if let Some(code) = hosts::dispatch_subcommand(other, sub_args) {
                code
            } else {
                eprintln!("statusline: unknown command '{other}' (run --help)");
                2
            }
        }
        Some(other) => {
            eprintln!("statusline: unknown command '{other}' (run --help)");
            2
        }
    };
    std::process::exit(code);
}
