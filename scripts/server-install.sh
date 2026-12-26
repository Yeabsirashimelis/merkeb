#!/usr/bin/env bash
# Installs, reconfigures or upgrades oxide-paas on a Linux server with systemd.
#
# `paas setup`, `paas server add` and `paas server upgrade` send this script
# over SSH with the settings below placed in front of it. It can also be run
# by hand as root:
#
#   ROLE=agent SERVER_URL=https://paas.example.com:8443 API_KEY=... \
#     DOWNLOAD_URL=https://.../oxide-paas-linux-x86_64.tar.gz bash server-install.sh
#
# Running it again is safe: it replaces binaries and configuration in place.
set -euo pipefail

ROLE="${ROLE:-}"                  # control | agent | upgrade
BIN_DIR="${BIN_DIR:-}"            # directory holding already uploaded binaries, or
DOWNLOAD_URL="${DOWNLOAD_URL:-}"  # archive to download them from
PUBLIC_HOST="${PUBLIC_HOST:-}"    # control: name or address clients connect to
API_PORT="${API_PORT:-8443}"      # control: port paasd listens on
SERVER_URL="${SERVER_URL:-}"      # agent: where paasd is
API_KEY="${API_KEY:-}"            # agent: key from `paas server create`
CA_CERT="${CA_CERT:-}"            # agent: certificate of paasd, when self-signed
WITH_PROXY="${WITH_PROXY:-yes}"   # agent: install Caddy so apps can have domains

PREFIX=/usr/local/bin
ETC=/etc/oxide-paas
DATA=/var/lib/oxide-paas
RUN_USER=oxide-paas
CADDY_DIR="$ETC/caddy"

say() { echo "==> $*"; }
fail() { echo "error: $*" >&2; exit 1; }

[ "$(id -u)" = "0" ] || fail "this script must run as root"
[ "$(uname -s)" = "Linux" ] || fail "only Linux servers are supported"
[ -d /run/systemd/system ] || fail "systemd is required, and it is not running on this server"

# Copy the named binaries into place. A running service keeps its old file
# until it is restarted, because the new one is moved over it in one step.
install_binaries() {
    local work src file
    work="$(mktemp -d)"
    if [ -n "$BIN_DIR" ]; then
        src="$BIN_DIR"
    elif [ -n "$DOWNLOAD_URL" ]; then
        command -v curl >/dev/null || fail "curl is needed to download oxide-paas"
        say "Downloading $DOWNLOAD_URL"
        curl -fsSL --retry 3 "$DOWNLOAD_URL" -o "$work/release.tar.gz" \
            || fail "could not download $DOWNLOAD_URL"
        tar -xzf "$work/release.tar.gz" -C "$work"
        src="$work"
    else
        fail "no binaries given: set BIN_DIR or DOWNLOAD_URL"
    fi

    for name in "$@"; do
        file="$(find "$src" -maxdepth 2 -type f -name "$name" | head -n 1)"
        [ -n "$file" ] || fail "$name is missing from the uploaded files"
        install -m 0755 "$file" "$PREFIX/.$name.new"
        mv -f "$PREFIX/.$name.new" "$PREFIX/$name"
        say "Installed $PREFIX/$name ($(timeout 5 "$PREFIX/$name" --version 2>/dev/null </dev/null || echo "version unknown"))"
    done

    rm -rf "$work"
    # Only ever delete the upload directory the CLI created.
    case "$BIN_DIR" in
        /tmp/oxide-paas-*) rm -rf "$BIN_DIR" ;;
    esac
}

ensure_user() {
    if ! id -u "$RUN_USER" >/dev/null 2>&1; then
        useradd --system --home-dir "$DATA" --shell /usr/sbin/nologin "$RUN_USER"
        say "Created user $RUN_USER"
    fi
    mkdir -p "$ETC" "$DATA"
    chown "$RUN_USER:$RUN_USER" "$DATA"
    chmod 750 "$DATA"
    chmod 755 "$ETC"
}

# Wait until something accepts connections on a local port.
wait_for_port() {
    local port="$1" tries=0
    until (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; do
        tries=$((tries + 1))
        [ "$tries" -lt 60 ] || return 1
        sleep 0.5
    done
}

install_control() {
    [ -n "$PUBLIC_HOST" ] || fail "PUBLIC_HOST is required for the control server"
    ensure_user
    install_binaries paasd

    cat > "$ETC/paasd.env" <<EOF
# Written by the oxide-paas installer.
PAAS_BIND=0.0.0.0:$API_PORT
PAAS_DATA_DIR=$DATA/server
PAAS_TLS=auto
PAAS_TLS_HOSTS=$PUBLIC_HOST
EOF
    chown "root:$RUN_USER" "$ETC/paasd.env"
    chmod 640 "$ETC/paasd.env"

    cat > /etc/systemd/system/oxide-paasd.service <<EOF
[Unit]
Description=oxide-paas control server
After=network-online.target
Wants=network-online.target

[Service]
User=$RUN_USER
WorkingDirectory=$DATA
EnvironmentFile=$ETC/paasd.env
ExecStart=$PREFIX/paasd
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF

    systemctl daemon-reload
    systemctl enable --quiet oxide-paasd
    systemctl restart oxide-paasd
    if ! wait_for_port "$API_PORT"; then
        journalctl -u oxide-paasd -n 20 --no-pager >&2 || true
        fail "paasd did not start"
    fi
    say "paasd is running on port $API_PORT"

    # The client pins this certificate, so hand it back.
    echo "-----OXIDE-PAAS-CERTIFICATE-----"
    cat "$DATA/server/tls/server.crt"
    echo "-----OXIDE-PAAS-CERTIFICATE-END-----"
}

# Install Caddy and make it load the site files the agent writes.
setup_proxy() {
    if ! command -v caddy >/dev/null; then
        say "Installing Caddy"
        if command -v apt-get >/dev/null; then
            DEBIAN_FRONTEND=noninteractive apt-get update -qq >/dev/null 2>&1 || true
            DEBIAN_FRONTEND=noninteractive apt-get install -y -qq caddy >/dev/null 2>&1 || true
        elif command -v dnf >/dev/null; then
            dnf install -y -q caddy >/dev/null 2>&1 || true
        elif command -v pacman >/dev/null; then
            pacman -S --noconfirm --quiet caddy >/dev/null 2>&1 || true
        fi
    fi
    if ! command -v caddy >/dev/null; then
        echo "warning: Caddy could not be installed automatically. Apps will run, but domains" >&2
        echo "warning: will not be served. Install Caddy and run the installer again." >&2
        return 1
    fi

    mkdir -p "$CADDY_DIR" /etc/caddy
    chown "$RUN_USER:$RUN_USER" "$CADDY_DIR"
    chmod 755 "$CADDY_DIR"
    [ -f "$CADDY_DIR/apps.caddy" ] || echo "# No apps yet." > "$CADDY_DIR/apps.caddy"
    chown "$RUN_USER:$RUN_USER" "$CADDY_DIR/apps.caddy"

    # Keep whatever the server already serves and add our sites to it.
    local import_line="import $CADDY_DIR/*.caddy"
    if ! grep -qF "$import_line" /etc/caddy/Caddyfile 2>/dev/null; then
        printf '\n# Sites of apps deployed with oxide-paas.\n%s\n' "$import_line" >> /etc/caddy/Caddyfile
    fi

    systemctl enable --quiet caddy 2>/dev/null || true
    systemctl restart caddy || { echo "warning: Caddy did not start; check 'journalctl -u caddy'" >&2; return 1; }
    say "Caddy is running and serves app domains"
}

install_agent() {
    [ -n "$SERVER_URL" ] || fail "SERVER_URL is required for the agent"
    [ -n "$API_KEY" ] || fail "API_KEY is required for the agent"
    ensure_user
    install_binaries paas-agent

    local proxy_lines=""
    if [ "$WITH_PROXY" = "yes" ] && setup_proxy; then
        proxy_lines="caddy_dir = \"$CADDY_DIR\""
    fi

    local ca_line=""
    if [ -n "$CA_CERT" ]; then
        printf '%s\n' "$CA_CERT" > "$ETC/ca.crt"
        chmod 644 "$ETC/ca.crt"
        ca_line="ca_cert = \"$ETC/ca.crt\""
    fi

    cat > "$ETC/agent.toml" <<EOF
# Written by the oxide-paas installer.
server = "$SERVER_URL"
api_key = "$API_KEY"
data_dir = "$DATA/agent"
$ca_line
$proxy_lines
EOF
    chown "root:$RUN_USER" "$ETC/agent.toml"
    chmod 640 "$ETC/agent.toml"

    # KillMode=mixed: the agent gets SIGTERM and stops its apps gracefully;
    # anything still alive after the timeout is killed.
    cat > /etc/systemd/system/oxide-paas-agent.service <<EOF
[Unit]
Description=oxide-paas agent (runs deployed apps)
After=network-online.target oxide-paasd.service
Wants=network-online.target

[Service]
User=$RUN_USER
WorkingDirectory=$DATA
Environment=HOME=$DATA
Environment=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=$PREFIX/paas-agent --config $ETC/agent.toml
Restart=always
RestartSec=2
KillMode=mixed
TimeoutStopSec=45

[Install]
WantedBy=multi-user.target
EOF

    systemctl daemon-reload
    systemctl enable --quiet oxide-paas-agent
    systemctl restart oxide-paas-agent
    sleep 1
    if ! systemctl is-active --quiet oxide-paas-agent; then
        journalctl -u oxide-paas-agent -n 20 --no-pager >&2 || true
        fail "the agent did not start"
    fi
    say "The agent is running"
}

# Replace the binaries of whatever is installed here and restart it.
upgrade() {
    local found=0
    if [ -f /etc/systemd/system/oxide-paasd.service ]; then
        found=1
        if [ -f /etc/systemd/system/oxide-paas-agent.service ]; then
            # Both live here: install both before the upload directory is removed.
            install_binaries paasd paas-agent
            systemctl restart oxide-paasd
            wait_for_port "$(sed -n 's/^PAAS_BIND=.*:\([0-9]*\)$/\1/p' "$ETC/paasd.env")" || fail "paasd did not come back"
            systemctl restart oxide-paas-agent
            say "Upgraded paasd and the agent"
            return
        fi
        install_binaries paasd
        systemctl restart oxide-paasd
        say "Upgraded paasd"
    fi
    if [ -f /etc/systemd/system/oxide-paas-agent.service ]; then
        found=1
        install_binaries paas-agent
        systemctl restart oxide-paas-agent
        say "Upgraded the agent"
    fi
    [ "$found" = "1" ] || fail "oxide-paas is not installed on this server"
}

case "$ROLE" in
    control) install_control ;;
    agent) install_agent ;;
    upgrade) upgrade ;;
    *) fail "ROLE must be control, agent or upgrade" ;;
esac

echo "-----OXIDE-PAAS-DONE-----"
