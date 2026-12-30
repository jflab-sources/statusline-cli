#!/bin/sh
# Standalone installer for statusline on macOS and Linux.
# Usage:
#   curl -fsSL https://github.com/jflab-sources/statusline-cli/releases/latest/download/install.sh | sh
# Environment overrides:
#   JFLAB_STATUSLINE_REPO     GitHub repository (default: jflab-sources/statusline-cli)
#   JFLAB_STATUSLINE_VERSION  Pin release tag (e.g. v0.2.0)
#   JFLAB_STATUSLINE_INSTALL_DIR  Destination directory (default: ~/.jflab-ai/statusline/bin)
set -eu

repo=${JFLAB_STATUSLINE_REPO:-jflab-sources/statusline-cli}
dest=${JFLAB_STATUSLINE_INSTALL_DIR:-$HOME/.jflab-ai/statusline/bin}
pin=${JFLAB_STATUSLINE_VERSION:-}

say() { echo "statusline: $*" >&2; }
fail() { say "$*"; exit 1; }

case "$(uname -s)/$(uname -m)" in
Darwin/arm64) triple=aarch64-apple-darwin ;;
Darwin/x86_64) triple=x86_64-apple-darwin ;;
Linux/x86_64) triple=x86_64-unknown-linux-musl ;;
Linux/aarch64 | Linux/arm64) triple=aarch64-unknown-linux-musl ;;
*) fail "unsupported platform: $(uname -s)/$(uname -m)" ;;
esac

if [ -n "$pin" ]; then
	ver=v${pin#v}
else
	loc=$(curl -fsSI "https://github.com/$repo/releases/latest" | tr -d '\r' | sed -n 's/^[Ll]ocation: *//p' | tail -n1)
	case "$loc" in
	*/releases/tag/*) ver=${loc##*/tag/} ;;
	*) ver="" ;;
	esac
	[ -n "$ver" ] || fail "no published release found at https://github.com/$repo/releases"
fi

archive="statusline-$triple.tar.xz"
base="https://github.com/$repo/releases/download/$ver"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

say "downloading $archive ($ver)..."
curl -fsSL -o "$tmp/$archive" "$base/$archive" || fail "failed to download $base/$archive"
curl -fsSL -o "$tmp/$archive.sha256" "$base/$archive.sha256" || fail "failed to download $base/$archive.sha256"

expected=$(awk '{print $1}' "$tmp/$archive.sha256")
if command -v sha256sum >/dev/null 2>&1; then
	actual=$(sha256sum "$tmp/$archive" | awk '{print $1}')
else
	actual=$(shasum -a 256 "$tmp/$archive" | awk '{print $1}')
fi
[ -n "$expected" ] && [ "$expected" = "$actual" ] || fail "checksum mismatch for $archive"

tar -xJf "$tmp/$archive" -C "$tmp" || fail "failed to extract $archive"
bin_src="$tmp/statusline-$triple/statusline"
[ -f "$bin_src" ] || fail "binary not found in archive"

mkdir -p "$dest"
chmod +x "$bin_src"
mv -f "$bin_src" "$dest/statusline"
echo "$ver" >"$dest/VERSION"

"$dest/statusline" stop >/dev/null 2>&1 || true
echo "statusline $ver installed to $dest/statusline"
case ":${PATH:-}:" in
*":$dest:"*) ;;
*) echo "Add $dest to your PATH, or run $dest/statusline --host=claude install" ;;
esac
