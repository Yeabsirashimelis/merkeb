#!/bin/sh
# Installs the `merkeb` command on Linux or macOS.
#
#   curl -fsSL https://raw.githubusercontent.com/Yeabsirashimelis/merkeb/master/install.sh | sh
#
# Settings (environment variables):
#   MERKEB_INSTALL_DIR   where to put the program (default: /usr/local/bin when
#                      writable, otherwise ~/.local/bin)
#   MERKEB_RELEASES_URL  download from a mirror of the GitHub releases
set -eu

BASE="${MERKEB_RELEASES_URL:-https://github.com/Yeabsirashimelis/merkeb/releases}"
BASE="${BASE%/}"

fail() {
    echo "error: $*" >&2
    exit 1
}

case "$(uname -s)" in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    *) fail "this installer supports Linux and macOS. On Windows use install.ps1." ;;
esac
case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) fail "no build for processor type $(uname -m)" ;;
esac
asset="merkeb-$os-$arch.tar.gz"

if [ -n "${MERKEB_INSTALL_DIR:-}" ]; then
    dir="$MERKEB_INSTALL_DIR"
elif [ -w /usr/local/bin ]; then
    dir=/usr/local/bin
else
    dir="$HOME/.local/bin"
fi
mkdir -p "$dir" || fail "cannot create $dir"

command -v curl >/dev/null 2>&1 || fail "curl is required"
command -v tar >/dev/null 2>&1 || fail "tar is required"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "Downloading $asset"
curl -fsSL --retry 3 "$BASE/latest/download/$asset" -o "$tmp/$asset" \
    || fail "could not download $BASE/latest/download/$asset"
tar -xzf "$tmp/$asset" -C "$tmp"
[ -f "$tmp/merkeb" ] || fail "the downloaded archive does not contain merkeb"

chmod 755 "$tmp/merkeb"
mv -f "$tmp/merkeb" "$dir/merkeb" || fail "cannot write to $dir"

echo "Installed $("$dir/merkeb" --version) to $dir/merkeb"
case ":$PATH:" in
    *":$dir:"*) ;;
    *)
        echo
        echo "$dir is not on your PATH. Add this line to your shell profile:"
        echo "  export PATH=\"$dir:\$PATH\""
        ;;
esac
echo
echo "Next: merkeb setup root@your-server   (installs merkeb on your server)"
