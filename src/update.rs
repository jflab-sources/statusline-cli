// Built-in cross-platform self-updater (`statusline update`).
// Downloads release archives from GitHub Releases, verifies SHA-256,
// atomically replaces the running binary (with rename-swap on Windows), and stops the daemon.

use std::fs::{self, File};
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use semver::Version;
use sha2::{Digest, Sha256};

use crate::{paths, platform};

const DEFAULT_REPO: &str = "jflab-sources/statusline-cli";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
#[cfg(unix)]
const MAX_UNPACK_BYTES: usize = 128 * 1024 * 1024;
const MAX_BIN_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
struct UpdateOpts {
    version: Option<String>,
    check_only: bool,
    force: bool,
}

fn parse_opts(args: &[String]) -> Result<UpdateOpts, String> {
    let mut opts = UpdateOpts::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--check" => opts.check_only = true,
            "--force" => opts.force = true,
            "--version" => {
                let v = it.next().ok_or("--version requires a tag (e.g. v0.2.0)")?;
                opts.version = Some(normalize_tag(v));
            }
            other => {
                if let Some(v) = other.strip_prefix("--version=") {
                    if v.is_empty() {
                        return Err("--version requires a tag (e.g. v0.2.0)".into());
                    }
                    opts.version = Some(normalize_tag(v));
                } else {
                    return Err(format!("update: unknown option '{other}' (expected --check, --force, --version <tag>)"));
                }
            }
        }
    }
    if opts.version.is_none()
        && let Ok(env_ver) = std::env::var("JFLAB_STATUSLINE_VERSION")
        && !env_ver.trim().is_empty()
    {
        opts.version = Some(normalize_tag(env_ver.trim()));
    }
    Ok(opts)
}

fn normalize_tag(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('v') { trimmed.to_owned() } else { format!("v{trimmed}") }
}

fn parse_semver(tag: &str) -> Option<Version> {
    Version::parse(tag.trim().trim_start_matches('v')).ok()
}

/// Returns true if `current_tag` is already up to date relative to `target_tag`
/// (same version, or current is newer when not forced / explicitly pinned).
fn already_up_to_date(current_tag: &str, target_tag: &str, explicit_version: bool, force: bool) -> bool {
    if force {
        return false;
    }
    if current_tag == target_tag {
        return true;
    }
    if !explicit_version
        && let (Some(cur), Some(tgt)) = (parse_semver(current_tag), parse_semver(target_tag))
    {
        return cur.cmp_precedence(&tgt).is_ge();
    }
    false
}

fn current_target_triple() -> Option<&'static str> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return Some("aarch64-apple-darwin");
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    return Some("x86_64-apple-darwin");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return Some("x86_64-unknown-linux-musl");
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    return Some("aarch64-unknown-linux-musl");
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    return Some("x86_64-pc-windows-msvc");
    #[allow(unreachable_code)]
    None
}

fn archive_name(triple: &str) -> String {
    if cfg!(windows) {
        format!("statusline-{triple}.zip")
    } else {
        format!("statusline-{triple}.tar.xz")
    }
}

fn repo_slug() -> String {
    std::env::var("JFLAB_STATUSLINE_REPO")
        .ok()
        .map(|s| s.trim().trim_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_REPO.to_owned())
}

fn tag_from_location(location: &str) -> Option<String> {
    let (_, tail) = location.rsplit_once("/tag/")?;
    let tag = tail.split(['?', '#']).next()?.trim();
    (!tag.is_empty()).then(|| normalize_tag(tag))
}

fn resolve_latest_tag(repo: &str) -> Result<String, String> {
    let url = format!("https://github.com/{repo}/releases/latest");
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .max_redirects(0)
        .http_status_as_error(false)
        .build();
    let agent: ureq::Agent = config.into();
    let resp = agent
        .get(&url)
        .header("User-Agent", &format!("statusline/{}", crate::VERSION))
        .call()
        .map_err(|e| format!("failed to check latest release ({url}): {e}"))?;

    if let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok())
        && let Some(tag) = tag_from_location(loc)
    {
        return Ok(tag);
    }
    Err(format!(
        "failed to resolve latest release tag from {url} (HTTP {})",
        resp.status().as_u16()
    ))
}

fn download_bytes(url: &str) -> Result<Vec<u8>, String> {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .build();
    let agent: ureq::Agent = config.into();
    let resp = agent
        .get(url)
        .header("User-Agent", &format!("statusline/{}", crate::VERSION))
        .call()
        .map_err(|e| format!("download failed ({url}): {e}"))?;
    let mut bytes = Vec::new();
    resp.into_body()
        .into_reader()
        .take(MAX_DOWNLOAD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed reading response ({url}): {e}"))?;
    if bytes.len() as u64 > MAX_DOWNLOAD_BYTES {
        return Err(format!("download exceeded {} MiB limit ({url})", MAX_DOWNLOAD_BYTES / (1024 * 1024)));
    }
    Ok(bytes)
}

fn parse_sha256_file(text: &str) -> Option<String> {
    let hash = text.split_whitespace().next()?.trim().to_ascii_lowercase();
    (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hash)
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(any(unix, test))]
struct LimitedWriter {
    buf: Vec<u8>,
    limit: usize,
}

#[cfg(any(unix, test))]
impl LimitedWriter {
    fn new(limit: usize) -> Self {
        Self { buf: Vec::new(), limit }
    }
}

#[cfg(any(unix, test))]
impl Write for LimitedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.limit {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "decompressed archive exceeds safety limit"));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
fn extract_binary(archive_bytes: &[u8], triple: &str) -> Result<Vec<u8>, String> {
    let expected_rel = PathBuf::from(format!("statusline-{triple}")).join("statusline");
    let mut out = LimitedWriter::new(MAX_UNPACK_BYTES);
    lzma_rs::xz_decompress(&mut Cursor::new(archive_bytes), &mut out)
        .map_err(|e| format!("failed to decompress .tar.xz archive: {e}"))?;
    let mut archive = tar::Archive::new(Cursor::new(out.buf));
    let entries = archive.entries().map_err(|e| format!("failed to read tar archive: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("corrupt tar entry: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path().map_err(|e| format!("invalid tar entry path: {e}"))?;
        let norm = path.strip_prefix("./").unwrap_or(&path);
        if norm == expected_rel {
            let mut bin = Vec::new();
            entry
                .take(MAX_BIN_BYTES as u64 + 1)
                .read_to_end(&mut bin)
                .map_err(|e| format!("failed to extract binary: {e}"))?;
            if bin.is_empty() {
                return Err("extracted 'statusline' binary is empty".into());
            }
            if bin.len() > MAX_BIN_BYTES {
                return Err("extracted 'statusline' binary exceeds size limit".into());
            }
            return Ok(bin);
        }
    }
    Err(format!("regular file '{}' not found in release archive", expected_rel.display()))
}

#[cfg(windows)]
fn extract_binary(archive_bytes: &[u8], triple: &str) -> Result<Vec<u8>, String> {
    let expected = format!("statusline-{triple}/statusline.exe");
    let mut archive = zip::ZipArchive::new(Cursor::new(archive_bytes))
        .map_err(|e| format!("failed to open .zip archive: {e}"))?;
    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|e| format!("corrupt zip entry: {e}"))?;
        if !entry.is_file() {
            continue;
        }
        let norm = entry.name().replace('\\', "/");
        let norm = norm.strip_prefix("./").unwrap_or(&norm);
        if norm.eq_ignore_ascii_case(&expected) {
            let mut bin = Vec::new();
            entry
                .take(MAX_BIN_BYTES as u64 + 1)
                .read_to_end(&mut bin)
                .map_err(|e| format!("failed to extract binary: {e}"))?;
            if bin.is_empty() {
                return Err("extracted 'statusline.exe' binary is empty".into());
            }
            if bin.len() > MAX_BIN_BYTES {
                return Err("extracted 'statusline.exe' binary exceeds size limit".into());
            }
            return Ok(bin);
        }
    }
    Err(format!("regular file '{expected}' not found in release archive"))
}

fn replace_binary(exe: &Path, bin_bytes: &[u8]) -> io::Result<()> {
    let dir = exe.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(".statusline-update-{}.tmp", std::process::id()));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bin_bytes)?;
        f.sync_all()?;
    }
    platform::set_executable(&tmp)?;

    #[cfg(unix)]
    {
        fs::rename(&tmp, exe).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })?;
    }

    #[cfg(windows)]
    {
        let old = old_exe_path(exe);
        let _ = fs::remove_file(&old);
        if let Err(e) = fs::rename(exe, &old) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&tmp, exe) {
            let _ = fs::rename(&old, exe);
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }

    Ok(())
}

#[cfg(windows)]
fn old_exe_path(exe: &Path) -> PathBuf {
    let mut os = exe.as_os_str().to_os_string();
    os.push(".statusline-update.old");
    PathBuf::from(os)
}

/// Best-effort cleanup of leftover `.statusline-update.old` binary after a Windows self-update.
pub fn cleanup_old_binary() {
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        let old = old_exe_path(&exe);
        if old.exists() {
            let _ = fs::remove_file(old);
        }
    }
}

pub fn run(args: &[String]) -> i32 {
    let opts = match parse_opts(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("statusline: {e}");
            return 2;
        }
    };
    let Some(triple) = current_target_triple() else {
        eprintln!(
            "statusline: no prebuilt release binary for {}/{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        return 1;
    };

    let repo = repo_slug();
    let explicit_version = opts.version.is_some();
    let target_tag = match opts.version {
        Some(v) => v,
        None => match resolve_latest_tag(&repo) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("statusline: {e}");
                return 1;
            }
        },
    };
    let current_tag = normalize_tag(crate::VERSION);

    if opts.check_only {
        if already_up_to_date(&current_tag, &target_tag, explicit_version, false) {
            println!("statusline {current_tag} is up to date (latest: {target_tag})");
        } else {
            println!("statusline update available: {current_tag} -> {target_tag} (https://github.com/{repo}/releases/tag/{target_tag})");
        }
        return 0;
    }

    if already_up_to_date(&current_tag, &target_tag, explicit_version, opts.force) {
        println!("statusline {current_tag} is already up to date (latest: {target_tag})");
        return 0;
    }

    let asset = archive_name(triple);
    let base = format!("https://github.com/{repo}/releases/download/{target_tag}");
    let archive_url = format!("{base}/{asset}");
    let sha_url = format!("{archive_url}.sha256");

    let archive_bytes = match download_bytes(&archive_url) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("statusline: {e}");
            return 1;
        }
    };
    let sha_bytes = match download_bytes(&sha_url) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("statusline: {e}");
            return 1;
        }
    };
    let sha_text = String::from_utf8_lossy(&sha_bytes);
    let Some(expected_sha) = parse_sha256_file(&sha_text) else {
        eprintln!("statusline: invalid checksum file at {sha_url}");
        return 1;
    };
    let actual_sha = sha256_hex(&archive_bytes);
    if actual_sha != expected_sha {
        eprintln!("statusline: checksum mismatch for {asset} (expected {expected_sha}, got {actual_sha})");
        return 1;
    }

    let bin_bytes = match extract_binary(&archive_bytes, triple) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("statusline: {e}");
            return 1;
        }
    };

    let exe: PathBuf = match crate::cli::own_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("statusline: {e}");
            return 1;
        }
    };

    if let Err(e) = replace_binary(&exe, &bin_bytes) {
        eprintln!("statusline: failed to replace {}: {e}", exe.display());
        return 1;
    }

    // Only touch VERSION marker inside the managed ~/.jflab-ai/statusline/bin directory.
    let managed_bin = paths::root().join("bin");
    if let Some(dir) = exe.parent()
        && (dir == managed_bin
            || fs::canonicalize(&managed_bin)
                .map(platform::strip_verbatim_prefix)
                .is_ok_and(|m| m == dir))
    {
        let _ = fs::write(dir.join("VERSION"), format!("{target_tag}\n"));
    }

    let _ = crate::client::stop();
    println!("statusline updated: {current_tag} -> {target_tag} ({})", exe.display());
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_update_flags() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_opts(&s(&["--check"])).unwrap(), UpdateOpts { check_only: true, ..Default::default() });
        assert_eq!(
            parse_opts(&s(&["--force", "--version", "0.2.1"])).unwrap(),
            UpdateOpts { version: Some("v0.2.1".into()), check_only: false, force: true }
        );
        assert_eq!(
            parse_opts(&s(&["--version=v0.3.0"])).unwrap(),
            UpdateOpts { version: Some("v0.3.0".into()), check_only: false, force: false }
        );
        assert!(parse_opts(&s(&["--bogus"])).is_err());
        assert!(parse_opts(&s(&["--version"])).is_err());
    }

    #[test]
    fn prevents_silent_downgrade_and_caps_unpack() {
        assert!(already_up_to_date("v0.2.0", "v0.2.0", false, false));
        assert!(already_up_to_date("v0.3.0", "v0.2.0", false, false));
        assert!(!already_up_to_date("v0.2.0", "v0.2.1", false, false));
        assert!(!already_up_to_date("v0.3.0", "v0.2.0", true, false));
        assert!(!already_up_to_date("v0.3.0", "v0.2.0", false, true));

        let mut w = LimitedWriter::new(4);
        assert!(w.write_all(b"abcd").is_ok());
        assert!(w.write_all(b"e").is_err());
    }

    #[test]
    fn parses_release_location_and_checksum() {
        assert_eq!(
            tag_from_location("https://github.com/jflab-sources/statusline-cli/releases/tag/v0.2.0"),
            Some("v0.2.0".into())
        );
        assert_eq!(tag_from_location("https://github.com/jflab-sources/statusline-cli/releases"), None);

        let digest = sha256_hex(b"hello");
        assert_eq!(digest, "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
        assert_eq!(
            parse_sha256_file(&format!("{digest}  statusline-aarch64-apple-darwin.tar.xz\n")),
            Some(digest)
        );
        assert_eq!(parse_sha256_file("not-a-hash file.tar.xz"), None);
    }
}
