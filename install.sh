#!/bin/sh
# Installs the `merkeb` command on Linux or macOS.
#
#   curl -fsSL https://raw.githubusercontent.com/Yeabsirashimelis/merkeb/master/install.sh | sh
#
# Settings (environment variables):
#   MERKEB_INSTALL_DIR   where to put the program (default: /usr/local/bin when
#                      writable, otherwise ~/.local/bin)
#   MERKEB_VERSION       install this version (e.g. 1.2.0) instead of the newest
#   MERKEB_RELEASES_URL  download from a mirror of the GitHub releases
#
# The download is checked against the SHA-256 published with the release.
# To check where it was built as well, with the GitHub CLI:
#   gh attestation verify merkeb-<os>-<arch>.tar.gz --repo Yeabsirashimelis/merkeb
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

if [ -n "${MERKEB_VERSION:-}" ]; then
    from="$BASE/download/v${MERKEB_VERSION#v}"
else
    from="$BASE/latest/download"
fi

echo "Downloading $asset"
curl -fsSL --retry 3 "$from/$asset" -o "$tmp/$asset" \
    || fail "could not download $from/$asset"
curl -fsSL --retry 3 "$from/$asset.sha256" -o "$tmp/$asset.sha256" \
    || fail "could not download the checksum $from/$asset.sha256"

# A download that was cut short or changed on the way is not installed.
expected="$(awk '{print $1; exit}' "$tmp/$asset.sha256")"
if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$tmp/$asset" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$tmp/$asset" | awk '{print $1}')"
elif command -v openssl >/dev/null 2>&1; then
    actual="$(openssl dgst -sha256 "$tmp/$asset" | awk '{print $NF}')"
else
    fail "no program to check the download with: install sha256sum, shasum or openssl"
fi
[ -n "$expected" ] && [ "$expected" = "$actual" ] \
    || fail "the download does not match its published checksum (expected ${expected:-nothing}, got $actual). Nothing was installed."

tar -xzf "$tmp/$asset" -C "$tmp"
[ -f "$tmp/merkeb" ] || fail "the downloaded archive does not contain merkeb"
chmod 755 "$tmp/merkeb"
"$tmp/merkeb" --version >/dev/null 2>&1 \
    || fail "the downloaded merkeb does not run on this machine. Nothing was installed."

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
