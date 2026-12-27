#!/usr/bin/env bash
# Installs, reconfigures or upgrades merkeb on a Linux server with systemd.
#
# `merkeb setup`, `merkeb server add` and `merkeb server upgrade` send this script
# over SSH with the settings below placed in front of it. It can also be run
# by hand as root:
#
#   ROLE=agent SERVER_URL=https://merkeb.example.com:8443 API_KEY=... \
#     DOWNLOAD_URL=https://.../merkeb-linux-x86_64.tar.gz bash server-install.sh
#
# Running it again is safe: it replaces binaries and configuration in place.
set -euo pipefail

ROLE="${ROLE:-}"                  # control | agent | upgrade
BIN_DIR="${BIN_DIR:-}"            # directory holding already uploaded binaries, or
DOWNLOAD_URL="${DOWNLOAD_URL:-}"  # archive to download them from
PUBLIC_HOST="${PUBLIC_HOST:-}"    # control: name or address clients connect to
API_PORT="${API_PORT:-8443}"      # control: port merkebd listens on
SERVER_URL="${SERVER_URL:-}"      # agent: where merkebd is
API_KEY="${API_KEY:-}"            # agent: key from `merkeb server create`
CA_CERT="${CA_CERT:-}"            # agent: certificate of merkebd, when self-signed
WITH_PROXY="${WITH_PROXY:-yes}"   # agent: install Caddy so apps can have domains
WITH_SWAP="${WITH_SWAP:-yes}"     # agent: add swap space when memory is short

PREFIX=/usr/local/bin
ETC=/etc/merkeb
DATA=/var/lib/merkeb
RUN_USER=merkeb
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
        command -v curl >/dev/null || fail "curl is needed to download merkeb"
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
        /tmp/merkeb-*) rm -rf "$BIN_DIR" ;;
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
    install_binaries merkebd

    cat > "$ETC/merkebd.env" <<EOF
# Written by the merkeb installer.
MERKEB_BIND=0.0.0.0:$API_PORT
MERKEB_DATA_DIR=$DATA/server
MERKEB_TLS=auto
MERKEB_TLS_HOSTS=$PUBLIC_HOST
EOF
    chown "root:$RUN_USER" "$ETC/merkebd.env"
    chmod 640 "$ETC/merkebd.env"

    cat > /etc/systemd/system/merkebd.service <<EOF
[Unit]
Description=merkeb control server
After=network-online.target
Wants=network-online.target

[Service]
User=$RUN_USER
WorkingDirectory=$DATA
EnvironmentFile=$ETC/merkebd.env
ExecStart=$PREFIX/merkebd
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF

    systemctl daemon-reload
    systemctl enable --quiet merkebd
    systemctl restart merkebd
    if ! wait_for_port "$API_PORT"; then
        journalctl -u merkebd -n 20 --no-pager >&2 || true
        fail "merkebd did not start"
    fi
    say "merkebd is running on port $API_PORT"

    # The client pins this certificate, so hand it back.
    echo "-----MERKEB-CERTIFICATE-----"
    cat "$DATA/server/tls/server.crt"
    echo "-----MERKEB-CERTIFICATE-END-----"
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
        printf '\n# Sites of apps deployed with merkeb.\n%s\n' "$import_line" >> /etc/caddy/Caddyfile
    fi

    systemctl enable --quiet caddy 2>/dev/null || true
    systemctl restart caddy || { echo "warning: Caddy did not start; check 'journalctl -u caddy'" >&2; return 1; }
    say "Caddy is running and serves app domains"
}

# Builds need far more memory than running an app does. On a small server,
# add swap space so `npm run build` and the like are not killed halfway.
ensure_swap() {
    [ "$WITH_SWAP" = "yes" ] || return 0
    local memory swap free
    memory="$(awk '/^MemTotal:/ {print int($2 / 1024)}' /proc/meminfo)"
    swap="$(awk '/^SwapTotal:/ {print int($2 / 1024)}' /proc/meminfo)"
    [ "$memory" -lt 2000 ] || return 0
    [ "$swap" -lt 500 ] || return 0
    [ ! -e /swapfile ] || return 0
    free="$(df -Pm / | awk 'NR == 2 {print $4}')"
    if [ "$free" -lt 6000 ]; then
        echo "warning: this server has ${memory} MB of memory and too little free disk for swap space. Large builds may run out of memory." >&2
        return 0
    fi

    # fallocate is instant, but some filesystems cannot swap on such a file.
    fallocate -l 2G /swapfile 2>/dev/null \
        || dd if=/dev/zero of=/swapfile bs=1M count=2048 status=none
    chmod 600 /swapfile
    if mkswap /swapfile >/dev/null 2>&1 && swapon /swapfile 2>/dev/null; then
        grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >> /etc/fstab
        say "Small server (${memory} MB of memory): added 2 GB of swap space for builds"
    else
        rm -f /swapfile
        echo "warning: swap space could not be turned on. Large builds may run out of memory." >&2
    fi
}

# A compiler, make and git: packages with native parts (many npm and pip
# packages, anything in Rust or Go with C code) cannot be built without them.
ensure_build_tools() {
    if command -v cc >/dev/null && command -v make >/dev/null && command -v git >/dev/null; then
        return 0
    fi
    say "Installing build tools (compiler, make, git)"
    if command -v apt-get >/dev/null; then
        DEBIAN_FRONTEND=noninteractive apt-get update -qq >/dev/null 2>&1 || true
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq build-essential git >/dev/null 2>&1 || true
    elif command -v dnf >/dev/null; then
        dnf install -y -q gcc gcc-c++ make git >/dev/null 2>&1 || true
    elif command -v pacman >/dev/null; then
        pacman -S --noconfirm --quiet --needed base-devel git >/dev/null 2>&1 || true
    fi
    if ! command -v cc >/dev/null; then
        echo "warning: build tools could not be installed. Apps whose packages compile native code will fail to build." >&2
    fi
}

# Let the agent install PostgreSQL the first time a database is asked for.
# The agent has no privileges: it may run this one script as root, which
# takes no arguments, and afterwards creates databases as a PostgreSQL role
# that can do nothing else.
ensure_database_installer() {
    local dir=/usr/local/lib/merkeb
    mkdir -p "$dir"
    cat > "$dir/install-postgres" <<'INSTALLER'
#!/bin/sh
# Installs PostgreSQL and gives the merkeb agent a role in it that may
# create databases. Written by the merkeb installer; run by the agent.
set -eu
cd /
export DEBIAN_FRONTEND=noninteractive

if ! command -v psql >/dev/null 2>&1 || ! command -v pg_dump >/dev/null 2>&1; then
    if command -v apt-get >/dev/null 2>&1; then
        apt-get update -qq >/dev/null 2>&1 || true
        apt-get install -y -qq postgresql >/dev/null
    elif command -v dnf >/dev/null 2>&1; then
        dnf install -y -q postgresql-server >/dev/null
        [ -f /var/lib/pgsql/data/PG_VERSION ] || postgresql-setup --initdb >/dev/null
    elif command -v pacman >/dev/null 2>&1; then
        pacman -S --noconfirm --quiet --needed postgresql >/dev/null
        [ -f /var/lib/postgres/data/PG_VERSION ] || su postgres -s /bin/sh -c "initdb -D /var/lib/postgres/data" >/dev/null
    else
        echo "PostgreSQL cannot be installed here: no apt-get, dnf or pacman" >&2
        exit 1
    fi
fi
systemctl enable --now postgresql >/dev/null 2>&1 || true

run_sql() { su postgres -s /bin/sh -c "psql -X -q -tA -v ON_ERROR_STOP=1"; }

tries=0
until echo "SELECT 1" | run_sql >/dev/null 2>&1; do
    tries=$((tries + 1))
    if [ "$tries" -ge 60 ]; then
        echo "PostgreSQL did not start" >&2
        exit 1
    fi
    sleep 1
done

if [ "$(echo "SELECT 1 FROM pg_roles WHERE rolname = 'RUN_USER'" | run_sql)" != "1" ]; then
    echo "CREATE ROLE RUN_USER LOGIN CREATEROLE CREATEDB" | run_sql
fi

# Apps connect over localhost with a password. Some systems only allow the
# system user of the same name there.
hba="$(echo "SHOW hba_file" | run_sql)"
if [ -f "$hba" ] && ! grep -Eq '^host[[:space:]]+all[[:space:]]+all[[:space:]]+127\.0\.0\.1/32[[:space:]]+(scram-sha-256|md5)' "$hba"; then
    new="$(mktemp)"
    {
        echo "# Added by merkeb: apps connect over localhost with a password."
        echo "host all all 127.0.0.1/32 md5"
        echo "host all all ::1/128 md5"
        cat "$hba"
    } > "$new"
    cat "$new" > "$hba"
    rm -f "$new"
    echo "SELECT pg_reload_conf()" | run_sql >/dev/null
fi
INSTALLER
    sed -i "s/RUN_USER/$RUN_USER/g" "$dir/install-postgres"
    chown root:root "$dir/install-postgres"
    chmod 755 "$dir/install-postgres"

    if ! command -v sudo >/dev/null; then
        if command -v apt-get >/dev/null; then
            DEBIAN_FRONTEND=noninteractive apt-get install -y -qq sudo >/dev/null 2>&1 || true
        elif command -v dnf >/dev/null; then
            dnf install -y -q sudo >/dev/null 2>&1 || true
        elif command -v pacman >/dev/null; then
            pacman -S --noconfirm --quiet --needed sudo >/dev/null 2>&1 || true
        fi
    fi
    if [ -d /etc/sudoers.d ]; then
        local rule=/etc/sudoers.d/merkeb-databases
        echo "$RUN_USER ALL=(root) NOPASSWD: $dir/install-postgres \"\"" > "$rule.new"
        chmod 440 "$rule.new"
        if visudo -cf "$rule.new" >/dev/null 2>&1; then
            mv "$rule.new" "$rule"
        else
            rm -f "$rule.new"
            echo "warning: could not allow the agent to install PostgreSQL. \`merkeb db create\` will not work on this server." >&2
        fi
    else
        echo "warning: sudo is not available. \`merkeb db create\` will not work on this server." >&2
    fi
}

install_agent() {
    [ -n "$SERVER_URL" ] || fail "SERVER_URL is required for the agent"
    [ -n "$API_KEY" ] || fail "API_KEY is required for the agent"
    ensure_user
    install_binaries merkeb-agent
    ensure_swap
    ensure_build_tools
    ensure_database_installer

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
# Written by the merkeb installer.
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
    cat > /etc/systemd/system/merkeb-agent.service <<EOF
[Unit]
Description=merkeb agent (runs deployed apps)
After=network-online.target merkebd.service
Wants=network-online.target

[Service]
User=$RUN_USER
WorkingDirectory=$DATA
Environment=HOME=$DATA
Environment=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=$PREFIX/merkeb-agent --config $ETC/agent.toml
Restart=always
RestartSec=2
KillMode=mixed
TimeoutStopSec=45

[Install]
WantedBy=multi-user.target
EOF

    systemctl daemon-reload
    systemctl enable --quiet merkeb-agent
    systemctl restart merkeb-agent
    sleep 1
    if ! systemctl is-active --quiet merkeb-agent; then
        journalctl -u merkeb-agent -n 20 --no-pager >&2 || true
        fail "the agent did not start"
    fi
    say "The agent is running"
}

# Replace the binaries of whatever is installed here and restart it.
upgrade() {
    local found=0
    if [ -f /etc/systemd/system/merkebd.service ]; then
        found=1
        if [ -f /etc/systemd/system/merkeb-agent.service ]; then
            # Both live here: install both before the upload directory is removed.
            install_binaries merkebd merkeb-agent
            ensure_swap
            ensure_build_tools
            ensure_database_installer
            systemctl restart merkebd
            wait_for_port "$(sed -n 's/^MERKEB_BIND=.*:\([0-9]*\)$/\1/p' "$ETC/merkebd.env")" || fail "merkebd did not come back"
            systemctl restart merkeb-agent
            say "Upgraded merkebd and the agent"
            return
        fi
        install_binaries merkebd
        systemctl restart merkebd
        say "Upgraded merkebd"
    fi
    if [ -f /etc/systemd/system/merkeb-agent.service ]; then
        found=1
        install_binaries merkeb-agent
        ensure_swap
        ensure_build_tools
        ensure_database_installer
        systemctl restart merkeb-agent
        say "Upgraded the agent"
    fi
    [ "$found" = "1" ] || fail "merkeb is not installed on this server"
}

case "$ROLE" in
    control) install_control ;;
    agent) install_agent ;;
    upgrade) upgrade ;;
    *) fail "ROLE must be control, agent or upgrade" ;;
esac

echo "-----MERKEB-DONE-----"
