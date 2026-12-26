#!/bin/sh
# Installs the `paas` command on Linux or macOS.
#
#   curl -fsSL https://raw.githubusercontent.com/Yeabsirashimelis/oxide-paas/master/install.sh | sh
#
# Settings (environment variables):
#   PAAS_INSTALL_DIR   where to put the program (default: /usr/local/bin when
#                      writable, otherwise ~/.local/bin)
#   PAAS_RELEASES_URL  download from a mirror of the GitHub releases
set -eu

BASE="${PAAS_RELEASES_URL:-https://github.com/Yeabsirashimelis/oxide-paas/releases}"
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
asset="oxide-paas-$os-$arch.tar.gz"

if [ -n "${PAAS_INSTALL_DIR:-}" ]; then
    dir="$PAAS_INSTALL_DIR"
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
[ -f "$tmp/paas" ] || fail "the downloaded archive does not contain paas"

chmod 755 "$tmp/paas"
mv -f "$tmp/paas" "$dir/paas" || fail "cannot write to $dir"

echo "Installed $("$dir/paas" --version) to $dir/paas"
case ":$PATH:" in
    *":$dir:"*) ;;
    *)
        echo
        echo "$dir is not on your PATH. Add this line to your shell profile:"
        echo "  export PATH=\"$dir:\$PATH\""
        ;;
esac
echo
echo "Next: paas setup root@your-server   (installs oxide-paas on your server)"
