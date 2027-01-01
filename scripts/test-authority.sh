#!/usr/bin/env bash
# Fetches the certificate authority that scripts/system-test.sh runs on
# this computer with ACME_TEST=yes: Pebble, the small ACME server Let's
# Encrypt publishes for tests, and the DNS server that goes with it.
#
#   scripts/test-authority.sh DIR
#
# puts `pebble` and `pebble-challtestsrv` into DIR; put DIR on the PATH
# of the test. Each file is checked against the checksum of the release
# it is from. For Linux on x86-64 and ARM64.
set -euo pipefail

dir="${1:?where to put the programs}"
version=v2.10.3
case "$(uname -m)" in
    x86_64 | amd64)
        arch=amd64
        sum_pebble=7e33cf3e426b67e9e647c44e8cc91683caa8ab331f7a99e5e27fcee291c4c7e2
        sum_dns=00b2c5ef525cd8ad56cda898a7cac6169a10b0fd3f2a7456fe0cec92e7b36cb6
        ;;
    aarch64 | arm64)
        arch=arm64
        sum_pebble=1dc8fa9b1dd68529eb62fe685d3a40d5929cea8a17fefbff0940aed0901a1a47
        sum_dns=3e8af6b09afbe06f8274caeeabccf4972fd433226d6592e6cc7bf90006cc1982
        ;;
    *)
        echo "no test authority is published for $(uname -m)" >&2
        exit 1
        ;;
esac
mkdir -p "$dir"

fetch() {
    local program="$1" sum="$2" archive="$dir/$1.tar.gz" unpacked="$dir/unpacked-$1" found
    curl -fsSL --retry 3 --retry-delay 5 -o "$archive" \
        "https://github.com/letsencrypt/pebble/releases/download/$version/$program-linux-$arch.tar.gz"
    echo "$sum  $archive" | sha256sum -c - >/dev/null || {
        echo "$program-linux-$arch.tar.gz is not the file that was published as $version" >&2
        exit 1
    }
    rm -rf "$unpacked"
    mkdir -p "$unpacked"
    tar -xzf "$archive" -C "$unpacked"
    found="$(find "$unpacked" -type f \( -name "$program" -o -name "$program-linux-$arch" \) | head -n 1)"
    [ -n "$found" ] || {
        echo "$program is not in $program-linux-$arch.tar.gz" >&2
        exit 1
    }
    install -m 755 "$found" "$dir/$program"
    rm -rf "$archive" "$unpacked"
}
fetch pebble "$sum_pebble"
fetch pebble-challtestsrv "$sum_dns"
"$dir/pebble" -version >/dev/null 2>&1 || {
    echo "pebble does not run on this computer" >&2
    exit 1
}
echo "The test authority ($version) is in $dir"
